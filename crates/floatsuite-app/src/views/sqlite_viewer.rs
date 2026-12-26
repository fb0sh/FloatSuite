//! Winc-style read-only SQLite database previewer tab (`TabKind::Database`), used for
//! `<workspace>/.floatsuite/data.db` and any `.db` / `.sqlite` / `.sqlite3` file in the workspace.

use cpui::{Color, IconName, Tone, Ui};
use floatsuite_core::sqlite_viewer::{SqliteCellValue, SqliteObjectKind, SqlitePageResult, SqliteTableInfo};

use crate::state::{FloatSuiteApp, SqliteViewMode, is_sqlite_system_table};
use crate::views::{active_tab_bg, show_quiet_empty, with_chrome_icons};

enum SqliteViewerAction {
    Refresh,
    SelectTable(String),
    ToggleSystemTables,
    SetMode(SqliteViewMode),
    SearchChanged,
    PrevPage,
    NextPage,
    SelectRow(Option<usize>),
    CopyText(String, &'static str),
}

fn format_byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn try_pretty_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    serde_json::to_string_pretty(&val).ok()
}

/// Renders a read-only Winc SQLite database previewer tab.
pub fn show_sqlite_viewer(
    app: &mut FloatSuiteApp,
    _tab_id: u64,
    db_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let selected_fill = active_tab_bg(is_dark);
    let bar_bg = if is_dark {
        Color::hex(0x1c2029)
    } else {
        Color::hex(0xfafbfc)
    };
    let hdr_bg = if is_dark {
        Color::hex(0x222733)
    } else {
        Color::hex(0xf4f6fa)
    };
    let seg_bg = if is_dark {
        Color::hex(0x252a36)
    } else {
        Color::hex(0xedeff3)
    };
    let seg_active_bg = if is_dark {
        Color::hex(0x323949)
    } else {
        Color::hex(0xffffff)
    };

    let mut action: Option<SqliteViewerAction> = None;

    let global_root = app.global_dir.root.clone();
    let ws_root = app.workspace.as_ref().map(|ws| ws.root.clone());

    let Some(db) = app.databases.get_mut(&db_id) else {
        ui.column().fill().center().children(|ui| {
            show_quiet_empty(ui, IconName::Database, format_args!("未找到数据库标签页: {title}"));
        });
        return;
    };

    let (scope_prefix, display_name) = if let Ok(rel) = db.path.strip_prefix(&global_root) {
        let parent = rel
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| format!("~/.floatsuite/{} /", p.display()))
            .unwrap_or_else(|| "~/.floatsuite /".to_owned());
        let fname = db
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| title.to_owned());
        (Some(parent), fname)
    } else if let Some(rel) = ws_root
        .as_deref()
        .and_then(|root| db.path.strip_prefix(root).ok())
    {
        let parent = rel
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| format!("{} /", p.display()));
        let fname = db
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| title.to_owned());
        (parent, fname)
    } else {
        (None, title.to_owned())
    };

    let schema = db.schema.clone();
    let page = db.page.clone();
    let error = db.error.clone();
    let loading = db.schema_loading || db.page_loading;
    let mode = db.mode;
    let selected_table = db.selected_table.clone();
    let show_system_tables = db.show_system_tables;
    let selected_row = db.selected_row;
    let page_limit = db.page_limit.max(1);
    let page_offset = db.page_offset;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc top bar
        ui.row()
            .w_fill()
            .min_w(0)
            .h(36)
            .px(12)
            .gap(8)
            .items_center()
            .bg(bar_bg)
            .children(|ui| {
                ui.icon(IconName::Database).text_color(t.accent);
                ui.row().gap(4).items_center().children(|ui| {
                    if let Some(prefix) = scope_prefix.as_deref() {
                        ui.text(prefix).text_size(12.0).muted();
                    }
                    ui.text(display_name.as_str()).text_size(12.5);
                });
                ui.badge("只读").tone(Tone::Neutral);
                if let Some(s) = schema.as_ref() {
                    ui.text(format_byte_size(s.file_size_bytes))
                        .text_size(11.0)
                        .tabular_nums(true)
                        .muted();
                }

                ui.spacer();

                let avail_w = ui.available_width();
                if mode == SqliteViewMode::Data && selected_table.is_some() {
                    let search_resp = ui
                        .text_input(&mut db.search_input)
                        .placeholder("搜索表内文本…")
                        .small()
                        .w(if avail_w < 760.0 { 136 } else { 190 })
                        .aria_label("SQLite 搜索框")
                        .response();
                    if search_resp.changed() {
                        action = Some(SqliteViewerAction::SearchChanged);
                    }
                }

                // Segmented pill: 数据 | 结构
                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(7)
                    .bg(seg_bg)
                    .items_center()
                    .children(|ui| {
                        let data_active = mode == SqliteViewMode::Data;
                        let schema_active = mode == SqliteViewMode::Schema;
                        ui.row()
                            .rounded(5)
                            .when(data_active, |r| r.bg(seg_active_bg))
                            .children(|ui| {
                                if ui
                                    .button("数据")
                                    .small()
                                    .ghost()
                                    .aria_label("SQLite 数据视图")
                                    .clicked()
                                {
                                    action = Some(SqliteViewerAction::SetMode(SqliteViewMode::Data));
                                }
                            });
                        ui.row()
                            .rounded(5)
                            .when(schema_active, |r| r.bg(seg_active_bg))
                            .children(|ui| {
                                if ui
                                    .button("结构")
                                    .small()
                                    .ghost()
                                    .aria_label("SQLite 结构视图")
                                    .clicked()
                                {
                                    action =
                                        Some(SqliteViewerAction::SetMode(SqliteViewMode::Schema));
                                }
                            });
                    });

                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("刷新")
                        .icon(IconName::Refresh)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("刷新 SQLite 预览")
                        .tooltip("重新加载表与数据")
                        .clicked()
                    {
                        action = Some(SqliteViewerAction::Refresh);
                    }
                });
            });

        ui.separator();

        if let Some(err) = error.as_deref() {
            ui.column().fill().center().p(24).gap(12).children(|ui| {
                ui.column().w_fill().max_w(520).gap(10).children(|ui| {
                    ui.alert(err).title("无法预览 SQLite 数据库").danger();
                    if ui
                        .button("重试")
                        .icon(IconName::Refresh)
                        .small()
                        .outline()
                        .clicked()
                    {
                        action = Some(SqliteViewerAction::Refresh);
                    }
                });
            });
            return;
        }

        let Some(schema) = schema else {
            ui.column().fill().center().gap(8).children(|ui| {
                ui.spinner();
                ui.text("正在只读加载 SQLite 表结构…").text_sm().muted();
            });
            return;
        };

        if schema.tables.is_empty() {
            ui.column().fill().center().p(24).children(|ui| {
                show_quiet_empty(ui, IconName::Database, "该 SQLite 数据库中尚无用户表或视图");
            });
            return;
        }

        ui.row().fill().min_w(0).gap(1).bg(t.border).children(|ui| {
            // Left: Tables & Views list (user/plugin tables first, internal system tables grouped below)
            let user_tables: Vec<&SqliteTableInfo> = schema
                .tables
                .iter()
                .filter(|tb| !is_sqlite_system_table(&tb.name))
                .collect();
            let system_tables: Vec<&SqliteTableInfo> = schema
                .tables
                .iter()
                .filter(|tb| is_sqlite_system_table(&tb.name))
                .collect();

            let rail_w = if ui.available_width() < 780.0 { 196 } else { 248 };
            ui.scroll()
                .w(rail_w)
                .h_fill()
                .bg(t.background)
                .p(8)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        if !user_tables.is_empty() {
                            let heading = if system_tables.is_empty() {
                                format!("表与视图 ({})", user_tables.len())
                            } else {
                                format!("数据表 ({})", user_tables.len())
                            };
                            ui.text(heading).text_size(11.0).muted().mx(6).my(2);
                            for tbl in &user_tables {
                                render_table_list_item(
                                    ui,
                                    tbl,
                                    selected_table.as_deref(),
                                    selected_fill,
                                    false,
                                    &mut action,
                                );
                            }
                        }

                        if !system_tables.is_empty() {
                            if !user_tables.is_empty() {
                                ui.row().w_fill().py(3).children(|ui| {
                                    ui.separator();
                                });
                            }
                            let toggle_resp = ui
                                .row()
                                .w_fill()
                                .h(24)
                                .px(6)
                                .gap(4)
                                .items_center()
                                .rounded(5)
                                .hover(|s| s.bg(t.muted))
                                .children_with_response(|ui| {
                                    ui.icon(if show_system_tables {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size(12)
                                    .text_color(t.muted_foreground);
                                    ui.text(format_args!("系统表 ({})", system_tables.len()))
                                        .text_size(11.0)
                                        .muted();
                                })
                                .1;
                            if toggle_resp.clicked() {
                                action = Some(SqliteViewerAction::ToggleSystemTables);
                            }
                            if show_system_tables {
                                for tbl in &system_tables {
                                    render_table_list_item(
                                        ui,
                                        tbl,
                                        selected_table.as_deref(),
                                        selected_fill,
                                        true,
                                        &mut action,
                                    );
                                }
                            }
                        }
                    });
                });

            // Right: Data table + row detail inspector OR Schema DDL view
            ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                let active_tbl_info = selected_table
                    .as_deref()
                    .and_then(|name| schema.tables.iter().find(|tb| tb.name == name));

                match mode {
                    SqliteViewMode::Schema => {
                        let Some(tbl) = active_tbl_info else {
                            ui.column().fill().center().children(|ui| {
                                show_quiet_empty(ui, IconName::Table, "在左侧选择一张表查看结构");
                            });
                            return;
                        };
                        ui.scroll()
                            .fill()
                            .min_w(0)
                            .p(16)
                            .scrollbar_gutter()
                            .children(|ui| {
                                ui.column().w_fill().min_w(0).max_w(860).gap(14).children(|ui| {
                                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                                        ui.text(tbl.name.as_str()).text_size(14.5).mono();
                                        ui.badge(match tbl.kind {
                                            SqliteObjectKind::Table => "TABLE",
                                            SqliteObjectKind::View => "VIEW",
                                        })
                                        .tone(Tone::Accent);
                                        if let Some(cnt) = tbl.row_count {
                                            ui.text(format_args!("{cnt} 行"))
                                                .text_size(11.5)
                                                .tabular_nums(true)
                                                .muted();
                                        }
                                        ui.spacer();
                                        if !tbl.sql.is_empty()
                                            && ui
                                                .button("复制 DDL")
                                                .icon(IconName::Copy)
                                                .small()
                                                .outline()
                                                .clicked()
                                        {
                                            action = Some(SqliteViewerAction::CopyText(
                                                tbl.sql.clone(),
                                                "已复制建表 DDL",
                                            ));
                                        }
                                    });

                                    // Column definitions table
                                    ui.column()
                                        .w_fill()
                                        .rounded(8)
                                        .border(1, t.border)
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .h(28)
                                                .px(10)
                                                .gap(8)
                                                .items_center()
                                                .rounded(7)
                                                .bg(hdr_bg)
                                                .children(|ui| {
                                                    ui.row().w_fill().min_w(0).children(|ui| {
                                                        ui.text("列名").text_size(11.5).muted();
                                                    });
                                                    ui.row().w(140).children(|ui| {
                                                        ui.text("类型").text_size(11.5).muted();
                                                    });
                                                    ui.row().w(80).children(|ui| {
                                                        ui.text("非空").text_size(11.5).muted();
                                                    });
                                                    ui.row().w(64).children(|ui| {
                                                        ui.text("主键").text_size(11.5).muted();
                                                    });
                                                });
                                            for col in &tbl.columns {
                                                ui.separator();
                                                ui.row()
                                                    .w_fill()
                                                    .px(10)
                                                    .py(6)
                                                    .gap(8)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.row().w_fill().min_w(0).children(|ui| {
                                                            ui.text(col.name.as_str())
                                                                .text_size(12.0)
                                                                .mono()
                                                                .truncate();
                                                        });
                                                        ui.row().w(140).children(|ui| {
                                                            ui.text(if col.decl_type.is_empty() {
                                                                "ANY"
                                                            } else {
                                                                col.decl_type.as_str()
                                                            })
                                                            .text_size(11.5)
                                                            .mono()
                                                            .muted();
                                                        });
                                                        ui.row().w(80).children(|ui| {
                                                            ui.text(if col.not_null {
                                                                "NOT NULL"
                                                            } else {
                                                                "-"
                                                            })
                                                            .text_size(11.5)
                                                            .muted();
                                                        });
                                                        ui.row().w(64).children(|ui| {
                                                            if col.primary_key {
                                                                ui.badge("PK").tone(Tone::Accent);
                                                            } else {
                                                                ui.text("-")
                                                                    .text_size(11.5)
                                                                    .muted();
                                                            }
                                                        });
                                                    });
                                            }
                                        });

                                    if !tbl.sql.is_empty() {
                                        ui.column()
                                            .w_fill()
                                            .p(12)
                                            .gap(6)
                                            .rounded(8)
                                            .bg(t.surface)
                                            .border(1, t.border)
                                            .children(|ui| {
                                                ui.text("CREATE DDL").text_size(11.0).muted();
                                                ui.rich_text::<()>(|rt| {
                                                    rt.text(&tbl.sql).mono();
                                                })
                                                .w_fill()
                                                .text_size(12.0)
                                                .line_height(18.0)
                                                .selectable();
                                            });
                                    }
                                });
                            });
                    }
                    SqliteViewMode::Data => {
                        let Some(page) = page else {
                            ui.column().fill().center().gap(8).children(|ui| {
                                if loading {
                                    ui.spinner();
                                    ui.text("正在查询表数据…").text_sm().muted();
                                } else {
                                    show_quiet_empty(
                                        ui,
                                        IconName::Table,
                                        "在左侧选择一张表预览数据",
                                    );
                                }
                            });
                            return;
                        };

                        let total_rows = page.total_rows;
                        let total_pages =
                            total_rows.div_ceil(page_limit as u64).max(1);
                        let cur_page = (page_offset / page_limit) as u64 + 1;
                        let can_prev = page_offset > 0;
                        let can_next =
                            (page_offset as u64).saturating_add(page_limit as u64) < total_rows;

                        // Sub-toolbar: table name + pagination
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(30)
                            .px(10)
                            .gap(8)
                            .items_center()
                            .bg(t.surface)
                            .children(|ui| {
                                ui.row()
                                    .min_w(0)
                                    .max_w(360)
                                    .overflow_hidden()
                                    .children(|ui| {
                                        ui.text(page.table.as_str())
                                            .text_size(12.0)
                                            .mono()
                                            .truncate()
                                            .tooltip(page.table.as_str());
                                    });
                                ui.text(format_args!("共 {total_rows} 行"))
                                    .text_size(11.5)
                                    .tabular_nums(true)
                                    .muted();
                                if loading {
                                    ui.spinner();
                                }
                                ui.spacer();
                                if ui
                                    .button("上一页")
                                    .icon(IconName::ChevronLeft)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .disabled(!can_prev)
                                    .aria_label("SQLite 上一页")
                                    .tooltip("上一页")
                                    .clicked()
                                {
                                    action = Some(SqliteViewerAction::PrevPage);
                                }
                                ui.text(format_args!("{cur_page} / {total_pages}"))
                                    .text_size(11.5)
                                    .tabular_nums(true)
                                    .muted();
                                if ui
                                    .button("下一页")
                                    .icon(IconName::ChevronRight)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .disabled(!can_next)
                                    .aria_label("SQLite 下一页")
                                    .tooltip("下一页")
                                    .clicked()
                                {
                                    action = Some(SqliteViewerAction::NextPage);
                                }
                            });
                        ui.separator();

                        if let Some(row) = selected_row.and_then(|i| page.rows.get(i)) {
                            let mut split = db.split_size;
                            ui.resizable(&mut split)
                                .vertical()
                                .min(120)
                                .max(560)
                                .min_rest(110)
                                .first(|ui| {
                                    render_sqlite_rows_table(
                                        ui,
                                        &page,
                                        page_offset,
                                        selected_row,
                                        hdr_bg,
                                        selected_fill,
                                        &mut action,
                                    );
                                })
                                .second(|ui| {
                                    // Lower pane: Selected row detail inspector with JSON pretty-print
                                    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .h(30)
                                            .px(12)
                                            .gap(8)
                                            .items_center()
                                            .bg(t.surface)
                                            .children(|ui| {
                                                let row_no =
                                                    page_offset + selected_row.unwrap_or(0) + 1;
                                                ui.text(format_args!("行详情 #{row_no}"))
                                                    .text_size(12.0);
                                                ui.spacer();
                                                if ui
                                                    .button("复制整行 JSON")
                                                    .icon(IconName::Copy)
                                                    .small()
                                                    .ghost()
                                                    .aria_label("复制整行 JSON")
                                                    .clicked()
                                                {
                                                    let mut obj = serde_json::Map::new();
                                                    for (col, cell) in
                                                        page.columns.iter().zip(row.iter())
                                                    {
                                                        obj.insert(
                                                            col.clone(),
                                                            cell.to_json_value(),
                                                        );
                                                    }
                                                    let pretty = serde_json::to_string_pretty(
                                                        &serde_json::Value::Object(obj),
                                                    )
                                                    .unwrap_or_default();
                                                    action = Some(SqliteViewerAction::CopyText(
                                                        pretty,
                                                        "已复制整行 JSON",
                                                    ));
                                                }
                                                with_chrome_icons(ui, |ui| {
                                                    if ui
                                                        .button("关闭详情")
                                                        .icon(IconName::Close)
                                                        .icon_only()
                                                        .small()
                                                        .ghost()
                                                        .aria_label("关闭行详情")
                                                        .tooltip("关闭行详情")
                                                        .clicked()
                                                    {
                                                        action = Some(
                                                            SqliteViewerAction::SelectRow(None),
                                                        );
                                                    }
                                                });
                                            });
                                        ui.separator();

                                        ui.scroll()
                                            .fill()
                                            .min_w(0)
                                            .p(12)
                                            .scrollbar_gutter()
                                            .children(|ui| {
                                                ui.column()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .gap(10)
                                                    .children(|ui| {
                                                        for (col_idx, (col, cell)) in page
                                                            .columns
                                                            .iter()
                                                            .zip(row.iter())
                                                            .enumerate()
                                                        {
                                                            let full = cell.display_full();
                                                            let truncated_from = match cell {
                                                                SqliteCellValue::Text {
                                                                    truncated_from,
                                                                    ..
                                                                } => *truncated_from,
                                                                _ => None,
                                                            };
                                                            let pretty_json =
                                                                if truncated_from.is_none() {
                                                                    try_pretty_json(&full)
                                                                } else {
                                                                    None
                                                                };
                                                            let display_val = pretty_json
                                                                .as_deref()
                                                                .unwrap_or(full.as_str());
                                                            let copy_payload =
                                                                display_val.to_owned();

                                                            ui.key(("sqlfield", col_idx, col), |ui| {
                                                                ui.column()
                                                                    .w_fill()
                                                                    .min_w(0)
                                                                    .p(10)
                                                                    .gap(5)
                                                                    .rounded(7)
                                                                    .bg(t.surface)
                                                                    .border(1, t.border)
                                                                    .children(|ui| {
                                                                        ui.row()
                                                                            .w_fill()
                                                                            .items_center()
                                                                            .gap(6)
                                                                            .children(|ui| {
                                                                                ui.text(col.as_str())
                                                                                    .text_size(11.5)
                                                                                    .mono();
                                                                                if pretty_json
                                                                                    .is_some()
                                                                                {
                                                                                    ui.badge("JSON")
                                                                                        .tone(Tone::Accent);
                                                                                }
                                                                                if let Some(orig) =
                                                                                    truncated_from
                                                                                {
                                                                                    ui.badge(format_args!(
                                                                                        "已截断 (原长 {})",
                                                                                        format_byte_size(
                                                                                            orig as u64
                                                                                        )
                                                                                    ))
                                                                                    .warning();
                                                                                }
                                                                                ui.spacer();
                                                                                with_chrome_icons(
                                                                                    ui,
                                                                                    |ui| {
                                                                                        if ui
                                                                                            .button("复制")
                                                                                            .icon(
                                                                                                IconName::Copy,
                                                                                            )
                                                                                            .icon_only()
                                                                                            .small()
                                                                                            .ghost()
                                                                                            .aria_label(
                                                                                                format_args!(
                                                                                                    "复制字段 {col}"
                                                                                                ),
                                                                                            )
                                                                                            .tooltip(
                                                                                                "复制字段值",
                                                                                            )
                                                                                            .clicked()
                                                                                        {
                                                                                            action = Some(
                                                                                                SqliteViewerAction::CopyText(
                                                                                                    copy_payload.clone(),
                                                                                                    "已复制字段值",
                                                                                                ),
                                                                                            );
                                                                                        }
                                                                                    },
                                                                                );
                                                                            });
                                                                        ui.rich_text::<()>(|rt| {
                                                                            rt.text(display_val)
                                                                                .mono();
                                                                        })
                                                                        .w_fill()
                                                                        .text_size(11.5)
                                                                        .line_height(17.5)
                                                                        .selectable();
                                                                    });
                                                            });
                                                        }
                                                    });
                                            });
                                    });
                                });
                            db.split_size = split;
                        } else {
                            // Full-height rows table when no row is selected (no empty detail box).
                            render_sqlite_rows_table(
                                ui,
                                &page,
                                page_offset,
                                selected_row,
                                hdr_bg,
                                selected_fill,
                                &mut action,
                            );
                        }
                    }
                }
            });
        });
    });

    if let Some(act) = action {
        match act {
            SqliteViewerAction::Refresh => app.refresh_database_tab(db_id),
            SqliteViewerAction::SelectTable(name) => app.select_database_table(db_id, name),
            SqliteViewerAction::ToggleSystemTables => {
                if let Some(db) = app.databases.get_mut(&db_id) {
                    db.show_system_tables = !db.show_system_tables;
                }
            }
            SqliteViewerAction::SetMode(m) => {
                if let Some(db) = app.databases.get_mut(&db_id) {
                    db.mode = m;
                }
            }
            SqliteViewerAction::SearchChanged => {
                if let Some(db) = app.databases.get_mut(&db_id) {
                    db.page_offset = 0;
                    db.selected_row = None;
                }
                app.query_database_tab_page(db_id);
            }
            SqliteViewerAction::PrevPage => {
                if let Some(db) = app.databases.get_mut(&db_id) {
                    db.page_offset = db.page_offset.saturating_sub(db.page_limit);
                    db.selected_row = None;
                }
                app.query_database_tab_page(db_id);
            }
            SqliteViewerAction::NextPage => {
                if let Some(db) = app.databases.get_mut(&db_id) {
                    db.page_offset = db.page_offset.saturating_add(db.page_limit);
                    db.selected_row = None;
                }
                app.query_database_tab_page(db_id);
            }
            SqliteViewerAction::SelectRow(idx) => {
                if let Some(db) = app.databases.get_mut(&db_id) {
                    db.selected_row = idx;
                }
            }
            SqliteViewerAction::CopyText(text, msg) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(msg.to_owned());
            }
        }
    }
}

fn render_table_list_item(
    ui: &mut Ui<'_>,
    tbl: &SqliteTableInfo,
    selected_table: Option<&str>,
    selected_fill: Color,
    muted_style: bool,
    action: &mut Option<SqliteViewerAction>,
) {
    let t = ui.theme();
    let is_sel = selected_table == Some(tbl.name.as_str());
    let count_label = tbl
        .row_count
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_owned());
    let tbl_name = tbl.name.clone();
    ui.key(("sqltbl", &tbl.name), |ui| {
        let row_resp = ui
            .row()
            .w_fill()
            .h(28)
            .px(8)
            .gap(6)
            .items_center()
            .rounded(6)
            .when(is_sel, |r| r.bg(selected_fill))
            .when(!is_sel, |r| r.hover(|s| s.bg(t.muted)))
            .children_with_response(|ui| {
                let icon = match tbl.kind {
                    SqliteObjectKind::Table => IconName::Table,
                    SqliteObjectKind::View => IconName::Eye,
                };
                ui.icon(icon).size(13).text_color(if is_sel {
                    t.accent
                } else {
                    t.muted_foreground
                });
                ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                    let mut txt = ui
                        .text(tbl.name.as_str())
                        .text_size(12.0)
                        .mono()
                        .truncate()
                        .tooltip(tbl.name.as_str());
                    if muted_style && !is_sel {
                        txt = txt.muted();
                    }
                    drop(txt);
                });
                ui.text(count_label)
                    .text_size(10.5)
                    .tabular_nums(true)
                    .muted();
            })
            .1;
        if row_resp.clicked() {
            *action = Some(SqliteViewerAction::SelectTable(tbl_name));
        }
    });
}

fn render_sqlite_rows_table(
    ui: &mut Ui<'_>,
    page: &SqlitePageResult,
    page_offset: usize,
    selected_row: Option<usize>,
    hdr_bg: Color,
    selected_fill: Color,
    action: &mut Option<SqliteViewerAction>,
) {
    let t = ui.theme();
    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Sticky column header
        ui.row()
            .w_fill()
            .min_w(0)
            .h(28)
            .px(10)
            .gap(8)
            .items_center()
            .bg(hdr_bg)
            .children(|ui| {
                ui.row().w(38).children(|ui| {
                    ui.text("#").text_size(11.0).muted();
                });
                for col in &page.columns {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .children(|ui| {
                            ui.text(col.as_str())
                                .text_size(11.5)
                                .mono()
                                .muted()
                                .truncate();
                        });
                }
            });
        ui.separator();

        if page.rows.is_empty() {
            ui.column().fill().center().children(|ui| {
                show_quiet_empty(ui, IconName::Table, "当前表暂无数据");
            });
        } else {
            ui.scroll()
                .fill()
                .min_w(0)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column().w_fill().min_w(0).children(|ui| {
                        for (row_idx, row) in page.rows.iter().enumerate() {
                            let is_sel = selected_row == Some(row_idx);
                            let abs_row = page_offset + row_idx + 1;
                            ui.key(("sqlrow", abs_row), |ui| {
                                let r = ui
                                    .row()
                                    .w_fill()
                                    .min_w(0)
                                    .px(10)
                                    .py(6)
                                    .gap(8)
                                    .items_center()
                                    .when(is_sel, |el| el.bg(selected_fill))
                                    .when(!is_sel, |el| el.hover(|s| s.bg(t.muted)))
                                    .children_with_response(|ui| {
                                        ui.row().w(38).children(|ui| {
                                            ui.text(format_args!("{abs_row}"))
                                                .text_size(11.0)
                                                .tabular_nums(true)
                                                .muted();
                                        });
                                        for cell in row {
                                            let compact = cell.display_compact();
                                            let muted_cell = matches!(
                                                cell,
                                                SqliteCellValue::Null | SqliteCellValue::Blob(_)
                                            );
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    let mut txt = ui
                                                        .text(compact)
                                                        .text_size(12.0)
                                                        .mono()
                                                        .truncate();
                                                    if muted_cell {
                                                        txt = txt.muted();
                                                    }
                                                    drop(txt);
                                                });
                                        }
                                    })
                                    .1;
                                if r.clicked() {
                                    *action = Some(SqliteViewerAction::SelectRow(Some(row_idx)));
                                }
                                ui.separator();
                            });
                        }
                    });
                });
        }
    });
}
