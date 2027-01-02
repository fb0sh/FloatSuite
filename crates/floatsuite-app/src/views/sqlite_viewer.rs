//! Winc-style read-only SQLite database previewer tab (`TabKind::Database`), used for
//! `<workspace>/.floatsuite/data.db` and any `.db` / `.sqlite` / `.sqlite3` file in the workspace.

use std::sync::Arc;

use cpui::{Color, IconName, Tone, Ui};
use floatsuite_core::sqlite_viewer::{SqliteCellValue, SqliteObjectKind, SqlitePageResult, SqliteTableInfo};

use crate::state::{DatabaseTabState, FloatSuiteApp, SqliteViewMode, is_sqlite_system_table};
use crate::views::{active_tab_bg, show_quiet_empty, with_chrome_icons};

#[derive(Debug, Clone)]
struct CachedSqliteField {
    display_val: String,
    is_json: bool,
    truncated_from: Option<usize>,
}

#[derive(Debug, Default)]
struct SqliteRowDetailCache {
    key: (u64, usize, usize, usize),
    fields: Arc<Vec<CachedSqliteField>>,
}

#[derive(Debug, Default)]
struct SqliteTableDisplayCache {
    key: (u64, u64, u64, usize, usize, usize),
    col_widths: Arc<[f32]>,
    rows: Arc<Vec<Vec<(String, bool)>>>,
}

#[derive(Default)]
struct SqlitePathLabelCache {
    path: std::path::PathBuf,
    ws_root: Option<std::path::PathBuf>,
    scope_prefix: Option<Arc<str>>,
    display_name: Arc<str>,
    full_path_tip: Arc<str>,
    initialized: bool,
}

/// Builds a compact single-line preview of a cell value by scanning at most 121 chars.
/// Never allocates or scans full multi-hundred-KiB text blobs.
fn compact_cell_preview(cell: &SqliteCellValue) -> String {
    match cell {
        SqliteCellValue::Null => "NULL".to_owned(),
        SqliteCellValue::Integer(i) => i.to_string(),
        SqliteCellValue::Real(f) => format!("{f}"),
        SqliteCellValue::Blob(len) => format!("<BLOB {len} B>"),
        SqliteCellValue::Text { value, .. } => {
            let mut out = String::with_capacity(value.len().min(124));
            let mut truncated = false;
            for (count, ch) in value.chars().enumerate() {
                if count >= 120 {
                    truncated = true;
                    break;
                }
                match ch {
                    '\r' | '\n' | '\t' => out.push(' '),
                    other => out.push(other),
                }
            }
            if truncated {
                out.push('…');
            }
            out
        }
    }
}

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
    let hdr_bg = if is_dark {
        Color::hex(0x222733)
    } else {
        Color::hex(0xf4f6fa)
    };
    let seg_bg = t.muted;
    let seg_active_bg = if is_dark {
        Color::hex(0x323949)
    } else {
        t.background
    };

    let mut action: Option<SqliteViewerAction> = None;

    // Handle stale out-of-range empty page (e.g. table shrank after Refresh while on page 3):
    // clamp offset back to the last non-empty page and re-query once asynchronously.
    let clamp_requery = if let Some(db) = app.databases.get_mut(&db_id) {
        if !db.page_loading
            && !db.schema_loading
            && db.error.is_none()
            && let Some(p) = db.page.as_mut()
            && p.offset > 0
            && p.rows.is_empty()
        {
            if p.total_rows > 0 {
                let limit = db.page_limit.max(1);
                let last_page_idx = p.total_rows.saturating_sub(1) / (limit as u64);
                let clamped_offset = (last_page_idx as usize).saturating_mul(limit);
                db.page_offset = clamped_offset;
                db.selected_row = None;
                true
            } else {
                db.page_offset = 0;
                p.offset = 0;
                db.selected_row = None;
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    if clamp_requery {
        app.query_database_tab_page(db_id);
    }

    let global_root = app.global_dir.root.as_path();
    let ws_root = app.workspace.as_ref().map(|ws| ws.root.as_path());

    let Some(db) = app.databases.get_mut(&db_id) else {
        ui.column().fill().center().children(|ui| {
            show_quiet_empty(ui, IconName::Database, format_args!("未找到数据库标签页: {title}"));
        });
        return;
    };

    let DatabaseTabState {
        path,
        mode,
        schema,
        schema_loading,
        selected_table,
        show_system_tables,
        search_input,
        page,
        page_loading,
        page_req_id,
        page_limit,
        selected_row,
        split_size,
        error,
        ..
    } = db;

    let (scope_prefix, display_name, full_path_tip): (Option<Arc<str>>, Arc<str>, Arc<str>) = ui
        .local_mut(
            ("sqlite_path_lbl", db_id),
            SqlitePathLabelCache::default,
            |cache| {
                if !cache.initialized
                    || cache.path.as_path() != path.as_path()
                    || cache.ws_root.as_deref() != ws_root
                {
                    let (scope, fname) = if let Ok(rel) = path.strip_prefix(global_root) {
                        let parent = rel
                            .parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .map(|p| Arc::<str>::from(format!("~/.floatsuite/{} /", p.display())))
                            .unwrap_or_else(|| Arc::<str>::from("~/.floatsuite /"));
                        let fname = path
                            .file_name()
                            .map(|n| Arc::<str>::from(n.to_string_lossy()))
                            .unwrap_or_else(|| Arc::<str>::from(title));
                        (Some(parent), fname)
                    } else if let Some(rel) = ws_root.and_then(|root| path.strip_prefix(root).ok())
                    {
                        let parent = rel
                            .parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .map(|p| Arc::<str>::from(format!("{} /", p.display())));
                        let fname = path
                            .file_name()
                            .map(|n| Arc::<str>::from(n.to_string_lossy()))
                            .unwrap_or_else(|| Arc::<str>::from(title));
                        (parent, fname)
                    } else {
                        (None, Arc::<str>::from(title))
                    };
                    cache.path.clear();
                    cache.path.push(path.as_path());
                    cache.ws_root = ws_root.map(std::path::Path::to_path_buf);
                    cache.scope_prefix = scope;
                    cache.display_name = fname;
                    cache.full_path_tip = Arc::<str>::from(path.display().to_string());
                    cache.initialized = true;
                }
                (
                    cache.scope_prefix.as_ref().map(Arc::clone),
                    Arc::clone(&cache.display_name),
                    Arc::clone(&cache.full_path_tip),
                )
            },
        );

    let loading = *schema_loading || *page_loading;
    let mode = *mode;
    let show_system_tables = *show_system_tables;
    let selected_row = *selected_row;
    let page_limit = (*page_limit).max(1);
    let page_req_id = *page_req_id;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc top bar
        let bar_avail_w = ui.available_width();
        let compact_bar = bar_avail_w < 480.0;
        let show_top_badges = bar_avail_w >= 520.0;
        ui.row()
            .w_fill()
            .min_w(0)
            .h(36)
            .px(if compact_bar { 8 } else { 12 })
            .gap(if compact_bar { 6 } else { 8 })
            .items_center()
            .overflow_hidden()
            .bg(t.background)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(if compact_bar { 5 } else { 8 })
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        ui.icon(IconName::Database).size(14).text_color(t.accent);
                        ui.row()
                            .min_w(0)
                            .gap(4)
                            .items_center()
                            .overflow_hidden()
                            .children(|ui| {
                                if bar_avail_w >= 540.0
                                    && let Some(prefix) = scope_prefix.as_deref()
                                {
                                    ui.row()
                                        .min_w(0)
                                        .max_w(200)
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.text(prefix)
                                                .text_size(12.0)
                                                .muted()
                                                .truncate()
                                                .tooltip(full_path_tip.as_ref());
                                        });
                                }
                                ui.row().min_w(0).overflow_hidden().children(|ui| {
                                    ui.text(display_name.as_ref())
                                        .text_size(12.5)
                                        .truncate()
                                        .tooltip(full_path_tip.as_ref());
                                });
                            });
                        if show_top_badges {
                            ui.badge("只读").tone(Tone::Neutral);
                            if let Some(s) = schema.as_ref() {
                                ui.text(format_byte_size(s.file_size_bytes))
                                    .text_size(11.0)
                                    .tabular_nums(true)
                                    .muted();
                            }
                        }
                    });

                if mode == SqliteViewMode::Data && selected_table.is_some() {
                    let search_w = if bar_avail_w < 460.0 {
                        84
                    } else if bar_avail_w < 560.0 {
                        110
                    } else if bar_avail_w < 760.0 {
                        136
                    } else {
                        190
                    };
                    let search_resp = ui
                        .text_input(search_input)
                        .placeholder("搜索表内文本…")
                        .small()
                        .w(search_w)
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
                            .when(data_active, |r| {
                                let r = r.bg(seg_active_bg);
                                if is_dark { r } else { r.shadow_sm() }
                            })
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
                            .when(schema_active, |r| {
                                let r = r.bg(seg_active_bg);
                                if is_dark { r } else { r.shadow_sm() }
                            })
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

        let Some(schema) = schema.as_ref() else {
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

            let split_avail_w = ui.available_width();
            let rail_w = if split_avail_w < 560.0 {
                140
            } else if split_avail_w < 780.0 {
                196
            } else {
                248
            };
            ui.scroll()
                .w(rail_w)
                .h_fill()
                .bg(t.background)
                .p(8)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        if !user_tables.is_empty() {
                            let heading_label = if system_tables.is_empty() {
                                "表与视图"
                            } else {
                                "数据表"
                            };
                            ui.text(format_args!("{heading_label} ({})", user_tables.len()))
                                .text_size(11.0)
                                .muted()
                                .mx(6)
                                .my(2);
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
                        let schema_avail_w = ui.available_width();
                        let (type_w, nn_w, pk_w) = if schema_avail_w < 320.0 {
                            (64, 44, 34)
                        } else if schema_avail_w < 440.0 {
                            (92, 56, 44)
                        } else {
                            (140, 80, 64)
                        };
                        let compact_schema = schema_avail_w < 360.0;
                        ui.scroll()
                            .fill()
                            .min_w(0)
                            .p(if compact_schema { 10 } else { 16 })
                            .scrollbar_gutter()
                            .children(|ui| {
                                ui.column().w_fill().min_w(0).max_w(860).gap(14).children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .items_center()
                                        .gap(8)
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .items_center()
                                                .gap(6)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.row()
                                                        .min_w(0)
                                                        .overflow_hidden()
                                                        .children(|ui| {
                                                            ui.text(tbl.name.as_str())
                                                                .text_size(14.5)
                                                                .mono()
                                                                .truncate()
                                                                .tooltip(tbl.name.as_str());
                                                        });
                                                    if !compact_schema {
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
                                                    }
                                                });
                                            if !tbl.sql.is_empty()
                                                && ui
                                                    .button("复制 DDL")
                                                    .icon(IconName::Copy)
                                                    .when(compact_schema, |b| {
                                                        b.icon_only().tooltip("复制 DDL")
                                                    })
                                                    .small()
                                                    .outline()
                                                    .aria_label("复制建表 DDL")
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
                                        .min_w(0)
                                        .rounded(8)
                                        .border(1, t.border)
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .h(28)
                                                .px(if compact_schema { 6 } else { 10 })
                                                .gap(if compact_schema { 4 } else { 8 })
                                                .items_center()
                                                .overflow_hidden()
                                                .rounded_t(7)
                                                .bg(hdr_bg)
                                                .children(|ui| {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .overflow_hidden()
                                                        .children(|ui| {
                                                            ui.text("列名")
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                        });
                                                    ui.row()
                                                        .w(type_w)
                                                        .min_w(0)
                                                        .overflow_hidden()
                                                        .children(|ui| {
                                                            ui.text("类型")
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                        });
                                                    ui.row()
                                                        .w(nn_w)
                                                        .min_w(0)
                                                        .overflow_hidden()
                                                        .children(|ui| {
                                                            ui.text("非空")
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                        });
                                                    ui.row()
                                                        .w(pk_w)
                                                        .min_w(0)
                                                        .overflow_hidden()
                                                        .children(|ui| {
                                                            ui.text("主键")
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                        });
                                                });
                                            for col in &tbl.columns {
                                                ui.separator();
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .px(if compact_schema { 6 } else { 10 })
                                                    .py(6)
                                                    .gap(if compact_schema { 4 } else { 8 })
                                                    .items_center()
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.row()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                ui.text(col.name.as_str())
                                                                    .text_size(12.0)
                                                                    .mono()
                                                                    .truncate();
                                                            });
                                                        ui.row()
                                                            .w(type_w)
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                ui.text(if col.decl_type.is_empty() {
                                                                    "ANY"
                                                                } else {
                                                                    col.decl_type.as_str()
                                                                })
                                                                .text_size(11.5)
                                                                .mono()
                                                                .muted()
                                                                .truncate();
                                                            });
                                                        ui.row()
                                                            .w(nn_w)
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                ui.text(if col.not_null {
                                                                    if compact_schema {
                                                                        "NN"
                                                                    } else {
                                                                        "NOT NULL"
                                                                    }
                                                                } else {
                                                                    "-"
                                                                })
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                            });
                                                        ui.row()
                                                            .w(pk_w)
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                if col.primary_key {
                                                                    ui.badge("PK")
                                                                        .tone(Tone::Accent);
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
                        let Some(page) = page.as_ref() else {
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

                        let actual_offset = page.offset;
                        let total_rows = page.total_rows;
                        let total_pages = total_rows.div_ceil(page_limit as u64).max(1);
                        let cur_page = ((actual_offset / page_limit) as u64 + 1).min(total_pages);
                        let can_prev = !loading && actual_offset > 0;
                        let can_next = !loading
                            && (actual_offset as u64).saturating_add(page_limit as u64)
                                < total_rows;

                        // Sub-toolbar: table name + pagination (directly on card bg per Winc no-grey-bar rule)
                        let data_bar_w = ui.available_width();
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(30)
                            .px(10)
                            .gap(6)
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
                                        ui.row().min_w(0).overflow_hidden().children(|ui| {
                                            ui.text(page.table.as_str())
                                                .text_size(12.0)
                                                .mono()
                                                .truncate()
                                                .tooltip(page.table.as_str());
                                        });
                                        if data_bar_w >= 260.0 {
                                            ui.text(format_args!("共 {total_rows} 行"))
                                                .text_size(11.5)
                                                .tabular_nums(true)
                                                .muted();
                                        }
                                        if loading {
                                            ui.spinner();
                                        }
                                    });
                                with_chrome_icons(ui, |ui| {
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
                                });
                                ui.text(format_args!("{cur_page} / {total_pages}"))
                                    .text_size(11.5)
                                    .tabular_nums(true)
                                    .muted();
                                with_chrome_icons(ui, |ui| {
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
                            });
                        ui.separator();

                        if let Some(row_idx) = selected_row
                            && let Some(row) = page.rows.get(row_idx)
                        {
                            // Cache formatted/pretty-printed detail cells across convergence passes.
                            let detail_key = (page_req_id, actual_offset, page.rows.len(), row_idx);
                            let mut cached_fields: Option<Arc<Vec<CachedSqliteField>>> = None;
                            ui.local_mut(
                                ("sqlite_row_detail", db_id),
                                SqliteRowDetailCache::default,
                                |cache| {
                                    if cache.key != detail_key {
                                        let built: Vec<CachedSqliteField> = row
                                            .iter()
                                            .map(|cell| {
                                                let full = cell.display_full();
                                                let truncated_from = match cell {
                                                    SqliteCellValue::Text {
                                                        truncated_from,
                                                        ..
                                                    } => *truncated_from,
                                                    _ => None,
                                                };
                                                let pretty_json = if truncated_from.is_none() {
                                                    try_pretty_json(&full)
                                                } else {
                                                    None
                                                };
                                                let is_json = pretty_json.is_some();
                                                let display_val = pretty_json.unwrap_or(full);
                                                CachedSqliteField {
                                                    display_val,
                                                    is_json,
                                                    truncated_from,
                                                }
                                            })
                                            .collect();
                                        cache.fields = Arc::new(built);
                                        cache.key = detail_key;
                                    }
                                    cached_fields = Some(Arc::clone(&cache.fields));
                                },
                            );
                            let detail_fields =
                                cached_fields.expect("sqlite detail cache populated");

                            let mut split = *split_size;
                            let has_search = !search_input.trim().is_empty();
                            ui.resizable(&mut split)
                                .vertical()
                                .min(120)
                                .max(560)
                                .min_rest(110)
                                .first(|ui| {
                                    render_sqlite_rows_table(
                                        ui,
                                        db_id,
                                        page_req_id,
                                        page,
                                        actual_offset,
                                        has_search,
                                        selected_row,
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
                                            .bg(t.background)
                                            .children(|ui| {
                                                let row_no = actual_offset + row_idx + 1;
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
                                                        for (col_idx, (col, field)) in page
                                                            .columns
                                                            .iter()
                                                            .zip(detail_fields.iter())
                                                            .enumerate()
                                                        {
                                                            let display_val =
                                                                field.display_val.as_str();
                                                            let is_json = field.is_json;
                                                            let truncated_from =
                                                                field.truncated_from;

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
                                                                                if is_json {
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
                                                                                                    display_val.to_owned(),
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
                            *split_size = split;
                        } else {
                            // Full-height rows table when no row is selected (no empty detail box).
                            render_sqlite_rows_table(
                                ui,
                                db_id,
                                page_req_id,
                                page,
                                actual_offset,
                                !search_input.trim().is_empty(),
                                selected_row,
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
                let mut should_query = false;
                if let Some(db) = app.databases.get_mut(&db_id)
                    && !db.page_loading
                    && !db.schema_loading
                {
                    let base = db.page.as_ref().map_or(db.page_offset, |p| p.offset);
                    db.page_offset = base.saturating_sub(db.page_limit.max(1));
                    db.selected_row = None;
                    should_query = true;
                }
                if should_query {
                    app.query_database_tab_page(db_id);
                }
            }
            SqliteViewerAction::NextPage => {
                let mut should_query = false;
                if let Some(db) = app.databases.get_mut(&db_id)
                    && !db.page_loading
                    && !db.schema_loading
                {
                    let base = db.page.as_ref().map_or(db.page_offset, |p| p.offset);
                    db.page_offset = base.saturating_add(db.page_limit.max(1));
                    db.selected_row = None;
                    should_query = true;
                }
                if should_query {
                    app.query_database_tab_page(db_id);
                }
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
                if let Some(c) = tbl.row_count {
                    ui.text(format_args!("{c}"))
                        .text_size(10.5)
                        .tabular_nums(true)
                        .muted();
                } else {
                    ui.text("?")
                        .text_size(10.5)
                        .tabular_nums(true)
                        .muted();
                }
            })
            .1;
        if row_resp.clicked() {
            *action = Some(SqliteViewerAction::SelectTable(tbl.name.clone()));
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn render_sqlite_rows_table(
    ui: &mut Ui<'_>,
    db_id: u64,
    page_req_id: u64,
    page: &SqlitePageResult,
    page_offset: usize,
    has_search: bool,
    selected_row: Option<usize>,
    selected_fill: Color,
    action: &mut Option<SqliteViewerAction>,
) {
    let t = ui.theme();
    let cache_key = (
        db_id,
        page_req_id,
        page.total_rows,
        page_offset,
        page.rows.len(),
        page.columns.len(),
    );
    let (base_col_widths, cached_rows) = ui.local_mut(
        ("sqlite_tbl_cache", db_id),
        SqliteTableDisplayCache::default,
        |cache| {
            if cache.key != cache_key {
                let built_rows: Vec<Vec<(String, bool)>> = page
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|cell| {
                                let muted = matches!(
                                    cell,
                                    SqliteCellValue::Null | SqliteCellValue::Blob(_)
                                );
                                (compact_cell_preview(cell), muted)
                            })
                            .collect()
                    })
                    .collect();
                let mut col_widths: Vec<f32> = page
                    .columns
                    .iter()
                    .map(|col| {
                        let cw: f32 = col
                            .chars()
                            .map(|ch| if ch.is_ascii() { 7.5 } else { 12.5 })
                            .sum();
                        (cw + 20.0).clamp(110.0, 260.0)
                    })
                    .collect();
                for row in built_rows.iter().take(48) {
                    for (ci, (preview, _)) in row.iter().enumerate() {
                        if let Some(w) = col_widths.get_mut(ci) {
                            let cw: f32 = preview
                                .chars()
                                .take(36)
                                .map(|ch| if ch.is_ascii() { 7.4 } else { 12.2 })
                                .sum();
                            *w = (*w).max((cw + 18.0).clamp(110.0, 260.0));
                        }
                    }
                }
                cache.col_widths = Arc::from(col_widths);
                cache.rows = Arc::new(built_rows);
                cache.key = cache_key;
            }
            (Arc::clone(&cache.col_widths), Arc::clone(&cache.rows))
        },
    );

    const ROW_NUM_W: f32 = 42.0;
    const ROW_H: f32 = 29.0;
    const COL_GAP: f32 = 8.0;
    const H_PAD: f32 = 20.0;

    let avail_w = ui.available_width().max(200.0);
    let natural_cols_sum: f32 = base_col_widths.iter().sum();
    let natural_w =
        H_PAD + ROW_NUM_W + natural_cols_sum + (page.columns.len() as f32) * COL_GAP;
    let (col_extra, table_w) = if natural_w < avail_w && !base_col_widths.is_empty() {
        ((avail_w - natural_w) / (base_col_widths.len() as f32), avail_w)
    } else {
        (0.0, natural_w.max(avail_w))
    };

    if page.rows.is_empty() {
        ui.column().fill().min_w(0).bg(t.background).children(|ui| {
            ui.scroll()
                .flex_row()
                .w_fill()
                .h(29)
                .min_w(0)
                .children(|ui| {
                    ui.row()
                        .w(table_w)
                        .h(28)
                        .px(10)
                        .gap(COL_GAP)
                        .items_center()
                        .bg(t.background)
                        .children(|ui| {
                            ui.row().w(ROW_NUM_W).children(|ui| {
                                ui.text("#").text_size(11.0).muted();
                            });
                            for (ci, col) in page.columns.iter().enumerate() {
                                let cw = base_col_widths.get(ci).copied().unwrap_or(110.0) + col_extra;
                                ui.row().w(cw).min_w(0).overflow_hidden().children(|ui| {
                                    ui.text(col.as_str())
                                        .text_size(11.5)
                                        .mono()
                                        .muted()
                                        .truncate();
                                });
                            }
                        });
                });
            ui.separator();
            ui.column().fill().center().children(|ui| {
                let msg = if has_search {
                    "没有匹配的行"
                } else {
                    "当前表暂无数据"
                };
                show_quiet_empty(ui, IconName::Table, msg);
            });
        });
        return;
    }

    // Synchronized horizontal scroll container wrapping both the sticky column header and the
    // virtualized row list so wide 8+ column tables never crush columns and scroll in lockstep.
    ui.scroll()
        .flex_row()
        .fill()
        .min_w(0)
        .bg(t.background)
        .children(|ui| {
            ui.column()
                .w(table_w)
                .h_fill()
                .bg(t.background)
                .children(|ui| {
                    // Sticky column header (directly on card bg per Winc no-grey-bar rule)
                    ui.row()
                        .w(table_w)
                        .h(28)
                        .px(10)
                        .gap(COL_GAP)
                        .items_center()
                        .bg(t.background)
                        .children(|ui| {
                            ui.row().w(ROW_NUM_W).children(|ui| {
                                ui.text("#").text_size(11.0).muted();
                            });
                            for (ci, col) in page.columns.iter().enumerate() {
                                let cw = base_col_widths.get(ci).copied().unwrap_or(110.0) + col_extra;
                                ui.row().w(cw).min_w(0).overflow_hidden().children(|ui| {
                                    ui.text(col.as_str())
                                        .text_size(11.5)
                                        .mono()
                                        .muted()
                                        .truncate();
                                });
                            }
                        });
                    ui.separator();

                    ui.list(cached_rows.len())
                        .row_height(ROW_H)
                        .w(table_w)
                        .h_fill()
                        .show(|ui, row_idx| {
                            let is_sel = selected_row == Some(row_idx);
                            let abs_row = page_offset + row_idx + 1;
                            let row_cells = &cached_rows[row_idx];
                            ui.column().w(table_w).h(ROW_H).children(|ui| {
                                let (_, r) = ui
                                    .row()
                                    .w(table_w)
                                    .h(ROW_H - 1.0)
                                    .px(10)
                                    .gap(COL_GAP)
                                    .items_center()
                                    .when(is_sel, |el| el.bg(selected_fill))
                                    .when(!is_sel, |el| el.hover(|s| s.bg(t.muted)))
                                    .children_with_response(|ui| {
                                        ui.row().w(ROW_NUM_W).children(|ui| {
                                            ui.text(format_args!("{abs_row}"))
                                                .text_size(11.0)
                                                .tabular_nums(true)
                                                .muted();
                                        });
                                        for (ci, (compact, muted_cell)) in
                                            row_cells.iter().enumerate()
                                        {
                                            let cw = base_col_widths
                                                .get(ci)
                                                .copied()
                                                .unwrap_or(110.0)
                                                + col_extra;
                                            ui.row()
                                                .w(cw)
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    let mut txt = ui
                                                        .text(compact.as_str())
                                                        .text_size(12.0)
                                                        .mono()
                                                        .truncate();
                                                    if *muted_cell {
                                                        txt = txt.muted();
                                                    }
                                                    drop(txt);
                                                });
                                        }
                                    });
                                if r.clicked() {
                                    *action = Some(SqliteViewerAction::SelectRow(Some(row_idx)));
                                }
                                ui.separator();
                            });
                        });
                });
        });
}
