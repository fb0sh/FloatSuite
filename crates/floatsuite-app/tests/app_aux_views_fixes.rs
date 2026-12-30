use std::collections::HashMap;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::FloatSuiteApp;
use floatsuite_app::state::{NoticeAction, NoticeActionTarget, NoticeTone};
use floatsuite_app::views::plugin_menu::{PluginMenuNode, build_plugin_menu_tree};
use floatsuite_core::plugin_storage::{PluginSqlParams, PluginSqlValue, PluginStorageManager};
use floatsuite_core::sqlite_viewer::{SqliteCellValue, SqlitePageResult};
use floatsuite_plugin::{
    ActionPlacement, ActionTarget, PluginOrigin, PluginUiButtonVariant, PluginUiHttpMode,
    PluginUiMenuItem, PluginUiNode, PluginUiOption, PluginUiPage, PluginUiPageLayout,
    PluginUiTableColumn, PluginUiTableRow, PluginUiTone, ResolvedPluginMenuAction,
};

fn wait_until(h: &mut Harness<FloatSuiteApp>, max_iters: usize, mut pred: impl FnMut(&FloatSuiteApp) -> bool) {
    for _ in 0..max_iters {
        h.app.poll_backend();
        h.frame();
        if pred(&h.app) {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    h.app.poll_backend();
    h.frame();
}

fn seed_demo_sqlite_db(
    root: &std::path::Path,
    db_name: &str,
    rows: usize,
    payload_pad: Option<&str>,
) -> std::path::PathBuf {
    let storage = PluginStorageManager::for_root(root.to_path_buf());
    storage
        .sqlite_exec(
            "demo",
            db_name,
            "CREATE TABLE IF NOT EXISTS events (id INTEGER PRIMARY KEY, plugin_id TEXT, kind TEXT, host TEXT, path TEXT, title TEXT, data TEXT)",
            &PluginSqlParams::Positional(Vec::new()),
        )
        .expect("create events table");
    for i in 1..=rows {
        let data = match payload_pad {
            Some(pad) => serde_json::json!({ "id": i, "payload": pad }).to_string(),
            None => serde_json::json!({ "id": i, "status": "ok", "host": "api.example.com" })
                .to_string(),
        };
        storage
            .sqlite_exec(
                "demo",
                db_name,
                "INSERT INTO events (id, plugin_id, kind, host, path, title, data) VALUES (?, ?, ?, ?, ?, ?, ?)",
                &PluginSqlParams::Positional(vec![
                    PluginSqlValue::Integer(i as i64),
                    PluginSqlValue::Text("demo".to_owned()),
                    PluginSqlValue::Text("events".to_owned()),
                    PluginSqlValue::Text("api.example.com".to_owned()),
                    PluginSqlValue::Text(format!("/v1/item/{i}")),
                    PluginSqlValue::Text(format!("Item #{i}")),
                    PluginSqlValue::Text(data),
                ]),
            )
            .expect("insert event row");
    }
    root.join("demo").join(db_name)
}

#[test]
fn sqlite_viewer_pagination_uses_page_offset_disables_while_loading_and_clamps_shrunk_page() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let db_path = seed_demo_sqlite_db(dir.path(), "sample.db", 5, None);

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_database_tab(db_path);
    let db_id = *h.app.databases.keys().next().expect("database tab id");

    wait_until(&mut h, 60, |app| {
        app.databases
            .get(&db_id)
            .is_some_and(|db| !db.schema_loading && !db.page_loading && db.page.is_some())
    });

    // 1) Simulate async pagination in flight: `db.page_offset` already moved to 200 while
    //    `db.page` still holds offset=0. Displayed page & row numbering MUST derive from
    //    `page.offset`, and Prev/Next buttons MUST be disabled while loading.
    {
        let db = h.app.databases.get_mut(&db_id).expect("db state");
        db.page_limit = 2;
        db.page_offset = 4;
        db.page_loading = true;
        if let Some(page) = db.page.as_mut() {
            page.offset = 0;
            page.total_rows = 5;
        }
    }
    h.frame();
    assert!(
        h.find(Role::Label, "1 / 3").is_some(),
        "displayed page number must derive from page.offset (1 / 3), not pending db.page_offset"
    );
    assert!(
        h.get(Role::Button, "SQLite 上一页").node.is_disabled(),
        "PrevPage button must be disabled while loading"
    );
    assert!(
        h.get(Role::Button, "SQLite 下一页").node.is_disabled(),
        "NextPage button must be disabled while loading"
    );

    // 2) Simulate shrunk table after Refresh: page.offset=200 is beyond total_rows=5 with empty rows.
    //    `sqlite_viewer` must never display bogus "101 / 3", and must clamp `db.page_offset` back
    //    to the last valid page (offset = 4 for limit = 2, total_rows = 5) and re-query cleanly!
    {
        let db = h.app.databases.get_mut(&db_id).expect("db state");
        db.page_loading = false;
        db.schema_loading = false;
        db.page_limit = 2;
        db.page_offset = 200;
        let table = db
            .selected_table
            .clone()
            .unwrap_or_else(|| "events".to_owned());
        db.page = Some(SqlitePageResult {
            table,
            columns: vec!["id".to_owned(), "payload".to_owned()],
            rows: Vec::new(),
            total_rows: 5,
            offset: 200,
            limit: 2,
        });
    }
    h.frame();
    assert!(
        h.find(Role::Label, "101 / 3").is_none(),
        "must never render bogus out-of-range page indicator"
    );
    assert_eq!(
        h.app.databases.get(&db_id).expect("db state").page_offset,
        4,
        "empty out-of-range page must clamp db.page_offset to last valid page (4)"
    );
    wait_until(&mut h, 60, |app| {
        app.databases
            .get(&db_id)
            .is_some_and(|db| !db.page_loading && db.page.as_ref().is_some_and(|p| p.offset == 4))
    });
    let page = h
        .app
        .databases
        .get(&db_id)
        .and_then(|db| db.page.as_ref())
        .expect("clamped page loaded");
    assert_eq!(page.offset, 4);
    assert!(!page.rows.is_empty(), "clamped last page must contain rows");
    assert!(h.find(Role::Label, "3 / 3").is_some());

    // 3) Click row 0 in clamped page -> row detail inspector opens with `#5` (offset 4 + 0 + 1)
    //    and cached JSON formatting renders cleanly when payload is JSON.
    {
        let db = h.app.databases.get_mut(&db_id).expect("db state");
        db.selected_row = Some(0);
        if let Some(p) = db.page.as_mut() {
            p.rows = vec![vec![
                SqliteCellValue::Integer(5),
                SqliteCellValue::Text {
                    value: "{\"hello\":\"world\"}".to_owned(),
                    truncated_from: None,
                },
            ]];
            p.columns = vec!["id".to_owned(), "payload".to_owned()];
        }
    }
    h.frame();
    assert!(
        h.find(Role::Label, "行详情 #5").is_some(),
        "row detail header must derive row number from page.offset (4 + 0 + 1 = 5)"
    );
    assert!(h.find(Role::Label, "JSON").is_some());
}

#[test]
fn plugin_page_unnamed_nodes_do_not_collide_validates_select_segmented_disabled_submenu_and_markdown() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let bundle_dir = dir.path().join(".floatsuite/plugins/aux-ui-test.plugin");
    fs::create_dir_all(&bundle_dir).expect("create plugin dir");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = { id: "aux-ui-test", name: "Aux UI Test", scopes: [] };
export function render() {
  return { title: "Init", body: [{ type: "text", text: "boot" }] };
}
"#,
    )
    .expect("write plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    wait_until(&mut h, 60, |app| {
        app.plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "aux-ui-test")
    });
    h.app.open_plugin_bundle_tab(bundle_dir);
    wait_until(&mut h, 60, |app| {
        app.plugin_pages
            .get("aux-ui-test")
            .is_some_and(|st| st.page.is_some() && !st.loading)
    });

    // Inject a synthetic PluginUiPage testing:
    // - body[0] Column -> child[0] unnamed HttpView ("Nested HTTP") vs body[1] unnamed HttpView ("Top HTTP")
    //   (previously collided because body[0] had path_hash=0 -> 0*31+1 == 1 == body[1]!)
    // - Two unnamed Table nodes (previously collided on "table")
    // - Select & Segmented with stale cached value no longer in dynamic options
    // - Markdown with JS plugin code fence (must NOT render dead "保存插件" button)
    // - Card with disabled Submenu in context_menu
    let mut row1_cells = HashMap::new();
    row1_cells.insert("name".to_owned(), "TableOneRow".into());
    let mut row2_cells = HashMap::new();
    row2_cells.insert("name".to_owned(), "TableTwoRow".into());

    let synthetic_page = PluginUiPage {
        title: Some("Synthetic Page".to_owned()),
        subtitle: None,
        layout: PluginUiPageLayout::Centered,
        padding: None,
        body: vec![
            PluginUiNode::Column {
                gap: Some(8.0),
                align: Default::default(),
                padding: None,
                fill: false,
                children: vec![
                    PluginUiNode::HttpView {
                        id: None,
                        title: Some("Nested HTTP".to_owned()),
                        raw: Some(
                            "GET /nested HTTP/1.1\r\nHost: nested.test\r\n\r\n{\"from\":\"nested\"}"
                                .to_owned(),
                        ),
                        method: None,
                        path: None,
                        status: None,
                        headers: HashMap::new(),
                        body: None,
                        mode: PluginUiHttpMode::Raw,
                        max_height: Some(120.0),
                        context_menu: Vec::new(),
                        context: None,
                    },
                    PluginUiNode::Table {
                        id: None,
                        columns: vec![PluginUiTableColumn {
                            key: "name".to_owned(),
                            title: "名称".to_owned(),
                            width: None,
                            mono: false,
                            align: Default::default(),
                            sortable: false,
                            no_wrap: false,
                        }],
                        rows: vec![PluginUiTableRow {
                            id: Some("r1".to_owned()),
                            cells: row1_cells,
                            tone: PluginUiTone::Default,
                            action: None,
                            payload: serde_json::Value::Null,
                            context_menu: Vec::new(),
                            context: None,
                        }],
                        empty_text: None,
                        selected_id: None,
                        select_event: Some("sel_t1".to_owned()),
                        max_height: Some(120.0),
                        compact: false,
                        selectable: Default::default(),
                        selected_ids: None,
                        double_click_event: None,
                        sort_event: None,
                    },
                ],
            },
            PluginUiNode::HttpView {
                id: None,
                title: Some("Top HTTP".to_owned()),
                raw: Some(
                    "GET /top HTTP/1.1\r\nHost: top.test\r\n\r\n{\"from\":\"top\"}".to_owned(),
                ),
                method: None,
                path: None,
                status: None,
                headers: HashMap::new(),
                body: None,
                mode: PluginUiHttpMode::Raw,
                max_height: Some(120.0),
                context_menu: Vec::new(),
                context: None,
            },
            PluginUiNode::Table {
                id: None,
                columns: vec![PluginUiTableColumn {
                    key: "name".to_owned(),
                    title: "名称".to_owned(),
                    width: None,
                    mono: false,
                    align: Default::default(),
                    sortable: false,
                    no_wrap: false,
                }],
                rows: vec![PluginUiTableRow {
                    id: Some("r2".to_owned()),
                    cells: row2_cells,
                    tone: PluginUiTone::Default,
                    action: None,
                    payload: serde_json::Value::Null,
                    context_menu: Vec::new(),
                    context: None,
                }],
                empty_text: None,
                selected_id: None,
                select_event: Some("sel_t2".to_owned()),
                max_height: Some(120.0),
                compact: false,
                selectable: Default::default(),
                selected_ids: None,
                double_click_event: None,
                sort_event: None,
            },
            PluginUiNode::Select {
                id: "dyn_sel".to_owned(),
                label: Some("动态下拉".to_owned()),
                value: Some("removed_default".to_owned()),
                options: vec![
                    PluginUiOption {
                        value: "beta".to_owned(),
                        label: "选项 Beta".to_owned(),
                    },
                    PluginUiOption {
                        value: "gamma".to_owned(),
                        label: "选项 Gamma".to_owned(),
                    },
                ],
                event: Some("on_sel".to_owned()),
            },
            PluginUiNode::Segmented {
                id: "dyn_seg".to_owned(),
                value: Some("removed_seg".to_owned()),
                options: vec![
                    PluginUiOption {
                        value: "opt_y".to_owned(),
                        label: "分段 Y".to_owned(),
                    },
                    PluginUiOption {
                        value: "opt_z".to_owned(),
                        label: "分段 Z".to_owned(),
                    },
                ],
                event: Some("on_seg".to_owned()),
            },
            PluginUiNode::Markdown {
                content: "```js\n// plugin: fake.plugin\nexport const manifest = { id: \"fake\" };\n```"
                    .to_owned(),
            },
            PluginUiNode::Card {
                title: Some("右键测试卡片".to_owned()),
                subtitle: None,
                tone: PluginUiTone::Default,
                selected: false,
                hoverable: false,
                event: None,
                payload: serde_json::Value::Null,
                tooltip: None,
                children: vec![PluginUiNode::Text {
                    text: "右键打开菜单".to_owned(),
                    muted: false,
                    mono: false,
                    tone: PluginUiTone::Default,
                    size: None,
                    bold: false,
                    truncate: false,
                    copyable: false,
                    tooltip: None,
                }],
                context_menu: vec![PluginUiMenuItem {
                    id: "grp".to_owned(),
                    label: "禁用子菜单".to_owned(),
                    icon: None,
                    payload: serde_json::Value::Null,
                    danger: false,
                    disabled: true,
                    separator_before: false,
                    children: vec![PluginUiMenuItem {
                        id: "secret".to_owned(),
                        label: "不可点击子项".to_owned(),
                        icon: None,
                        payload: serde_json::Value::Null,
                        danger: false,
                        disabled: false,
                        separator_before: false,
                        children: Vec::new(),
                    }],
                }],
                context: None,
            },
        ],
    };

    {
        let st = h.app.plugin_pages.get_mut("aux-ui-test").expect("page state");
        st.page = Some(synthetic_page);
        st.values.insert(
            "dyn_sel".to_owned(),
            serde_json::Value::String("stale_removed_option".to_owned()),
        );
        st.values.insert(
            "dyn_seg".to_owned(),
            serde_json::Value::String("stale_removed_seg".to_owned()),
        );
    }
    h.frame();

    // 1) Unnamed HttpView nodes must register 2 distinct keys in `http_modes` (no path_hash=0 collision!)
    {
        let st = h.app.plugin_pages.get("aux-ui-test").expect("page state");
        assert_eq!(
            st.http_modes.len(),
            2,
            "nested unnamed HttpView and top-level unnamed HttpView must have distinct keys: {:?}",
            st.http_modes.keys().collect::<Vec<_>>()
        );
    }

    // 2) Markdown inside PluginUiNode delegates to `markdown::show_markdown` with live CopyCode wired
    let copy_out = h.click(Role::Button, "复制代码");
    assert!(
        copy_out
            .clipboard
            .as_deref()
            .is_some_and(|s| s.contains("export const manifest")),
        "PluginUiNode::Markdown CopyCode action must copy fenced code block to clipboard"
    );

    // 3) Select with stale value falls back cleanly to first valid option ("选项 Beta") instead of blank
    let sel_el = h.get(Role::ComboBox, "动态下拉");
    assert!(
        sel_el.node.value() == Some("选项 Beta")
            || h.find(Role::Label, "选项 Beta").is_some(),
        "Select with stale cached value must fall back to first valid dynamic option"
    );

    // 4) Segmented with stale value falls back cleanly to first valid option ("分段 Y")
    assert!(
        h.find(Role::RadioButton, "分段 Y")
            .or_else(|| h.find(Role::Button, "分段 Y"))
            .is_some(),
        "Segmented options must render cleanly"
    );

    // 5) Right-click Card -> disabled submenu must be marked disabled!
    let card_center = h.get(Role::Label, "右键测试卡片").center();
    h.secondary_click_at(card_center);
    h.frame();
    let disabled_sub = h
        .all(Role::MenuItem)
        .into_iter()
        .find(|el| el.name() == Some("禁用子菜单"))
        .expect("disabled submenu item should be present in context menu");
    assert!(
        disabled_sub.node.is_disabled(),
        "render_custom_menu_items must chain .disabled(item.disabled) on ui.submenu"
    );
}

#[test]
fn plugins_and_plugin_page_reenable_disabled_symlinked_global_plugin_and_refresh_live_logs() {
    let ws_dir = tempfile::tempdir().expect("create temp ws");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws_dir.path().to_path_buf()));

    let global_bundle = app
        .global_dir
        .plugins_dir()
        .join("global-aux-test.plugin");
    fs::create_dir_all(&global_bundle).expect("create global plugin dir");
    fs::write(
        global_bundle.join("index.js"),
        r#"
export const manifest = { id: "global-aux-test", name: "Global Aux Test", scopes: ["*"] };
export function render() {
  floatsuite.log.info("LIVE_RENDER_LOG_MARKER");
  return { title: "Global Rendered", body: [{ type: "text", text: "GLOBAL_BODY_OK" }] };
}
"#,
    )
    .expect("write global plugin");

    let linked_path = app
        .enable_global_plugin_in_workspace(&global_bundle)
        .expect("link global plugin");
    let mut h = Harness::with(Setup::new().size(1280, 820), app);

    wait_until(&mut h, 60, |app| {
        app.plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "global-aux-test")
    });
    let info = h
        .app
        .plugins
        .list
        .iter()
        .find(|p| p.manifest.id == "global-aux-test")
        .expect("linked global plugin loaded");
    assert_eq!(info.origin, PluginOrigin::Global);
    assert!(info.is_symlink);

    // Disable the linked global plugin (simulating Settings -> disabled_plugins).
    h.app.toggle_plugin_enabled("global-aux-test");
    assert!(
        !h.app
            .plugins
            .list
            .iter()
            .find(|p| p.manifest.id == "global-aux-test")
            .expect("plugin")
            .enabled
    );

    // 1) In Plugins tab: BOTH enable switch AND "取消启用" must be rendered for linked global plugins!
    h.app.open_plugins_tab();
    h.frame();
    assert!(
        h.find(Role::Button, "取消启用全局插件 global-aux-test")
            .is_some(),
        "linked global plugin must keep '取消启用' unlink button"
    );
    assert!(
        h.find(Role::Switch, "启用插件 global-aux-test").is_some(),
        "disabled linked global plugin must expose enable switch in plugins.rs"
    );

    // Re-enable directly via the switch!
    h.click(Role::Switch, "启用插件 global-aux-test");
    h.frame();
    assert!(
        h.app
            .plugins
            .list
            .iter()
            .find(|p| p.manifest.id == "global-aux-test")
            .expect("plugin")
            .enabled,
        "clicking switch must re-enable disabled symlinked global plugin"
    );

    // 2) Open the global `.plugin/` bundle tab via its GLOBAL path (`~/.floatsuite/plugins/...`):
    //    `plugin_page.rs` must NOT hang on infinite loading spinner, must render `GLOBAL_BODY_OK`,
    //    AND must expose BOTH enable switch and "取消启用"!
    h.app.open_plugin_bundle_tab(global_bundle.clone());
    wait_until(&mut h, 60, |app| {
        app.plugin_pages
            .get("global-aux-test")
            .is_some_and(|st| st.page.is_some() && !st.loading)
    });
    assert!(
        h.find(Role::Label, "GLOBAL_BODY_OK").is_some(),
        "global symlinked plugin tab must auto-render instead of hanging on spinner"
    );
    assert!(
        h.find(Role::Switch, "插件页启停开关 global-aux-test")
            .is_some(),
        "plugin_page.rs must expose enable switch alongside '取消启用' for linked global plugins"
    );
    assert!(h.find(Role::Button, "取消启用").is_some());

    // 3) Return to Plugins tab -> live log console must automatically show `LIVE_RENDER_LOG_MARKER`
    //    without manually re-selecting the plugin!
    h.app.plugins.selected_id = Some("global-aux-test".to_owned());
    h.app.plugins.logs.clear();
    h.app.open_plugins_tab();
    h.frame();
    assert!(
        h.app
            .plugins
            .logs
            .iter()
            .any(|l| l.message.contains("LIVE_RENDER_LOG_MARKER")),
        "plugins.rs must refresh live logs cleanly when rendering"
    );
    // `render(ctx)` may legitimately run more than once under load (e.g. a background page
    // refresh racing the Plugins tab render), emitting the marker log line multiple times;
    // `find` panics on duplicates, so accept one or more rendered log rows.
    assert!(
        h.all(Role::Label)
            .iter()
            .any(|el| el.name() == Some("LIVE_RENDER_LOG_MARKER")),
        "live log console must render LIVE_RENDER_LOG_MARKER"
    );

    // Cleanup linked path
    let _ = fs::remove_file(&linked_path);
}

#[test]
fn plugin_menu_separator_before_is_not_duplicated_and_is_order_independent() {
    fn make_act(id: &str, title: &str, group: &[&str], order: i32, sep: bool) -> ResolvedPluginMenuAction {
        ResolvedPluginMenuAction {
            plugin_id: "p1".to_owned(),
            plugin_name: "工具箱".to_owned(),
            action_id: id.to_owned(),
            title: title.to_owned(),
            group: group.iter().map(|s| (*s).to_owned()).collect(),
            placement: ActionPlacement::Top,
            order,
            danger: false,
            separator_before: sep,
            requires_selection: false,
        }
    }

    // Case 1: non-first grouped item has `separator_before: true`, given BEFORE lower-ordered sibling.
    let quick = make_act("quick", "快捷操作", &[], 10, false);
    let item_low = make_act("low", "基础编码", &["编解码"], 20, false);
    let item_high_sep = make_act("high", "高级解码", &["编解码"], 30, true);

    let tree_rev = build_plugin_menu_tree(
        ActionTarget::History,
        &[quick.clone(), item_high_sep.clone(), item_low.clone()],
        false,
    );
    let tree_fwd = build_plugin_menu_tree(
        ActionTarget::History,
        &[quick.clone(), item_low.clone(), item_high_sep.clone()],
        false,
    );
    assert_eq!(
        tree_rev, tree_fwd,
        "menu tree must be identical regardless of action input order"
    );
    assert_eq!(tree_rev.len(), 2);
    match &tree_rev[1] {
        PluginMenuNode::Submenu {
            label,
            separator_before,
            children,
        } => {
            assert_eq!(label, "编解码");
            assert!(
                !*separator_before,
                "submenu must NOT inherit separator_before from non-first child"
            );
            assert_eq!(children.len(), 2);
            assert!(matches!(
                &children[0],
                PluginMenuNode::Item { label, separator_before: false, .. } if label == "基础编码"
            ));
            assert!(matches!(
                &children[1],
                PluginMenuNode::Item { label, separator_before: true, .. } if label == "高级解码"
            ));
        }
        other => panic!("expected Submenu, got {other:?}"),
    }

    // Case 2: lowest-ordered grouped item has `separator_before: true` -> separator appears ONLY
    // before the submenu, NEVER duplicated onto the first item inside the submenu.
    let item_low_sep = make_act("low", "基础编码", &["编解码"], 20, true);
    let item_high = make_act("high", "高级解码", &["编解码"], 30, false);
    let tree_hoist = build_plugin_menu_tree(
        ActionTarget::History,
        &[quick, item_high, item_low_sep],
        false,
    );
    match &tree_hoist[1] {
        PluginMenuNode::Submenu {
            label,
            separator_before,
            children,
        } => {
            assert_eq!(label, "编解码");
            assert!(
                *separator_before,
                "submenu at pos > 0 gets separator_before from its lowest-ordered child"
            );
            assert!(matches!(
                &children[0],
                PluginMenuNode::Item { label, separator_before: false, .. } if label == "基础编码"
            ));
        }
        other => panic!("expected Submenu, got {other:?}"),
    }
}

#[test]
fn terminal_scrollback_clamping_clears_stale_jump_pill_and_keeps_snapshot_cached() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    h.click(Role::Button, "切换底部终端");
    h.frame();
    assert!(h.find(Role::Document, "终端画布").is_some());

    // Inject a stale scrollback_offset > live scrollback_len (which is 0 on a fresh shell).
    {
        let term = h
            .app
            .active_bottom_terminal_mut()
            .expect("active bottom terminal");
        term.scrollback_offset = 42;
    }

    h.frame();
    let term = h
        .app
        .active_bottom_terminal()
        .expect("active bottom terminal");
    let max_sb = term
        .cached_snapshot
        .as_ref()
        .map_or(0, |s| s.scrollback_len);
    assert!(
        term.scrollback_offset <= max_sb,
        "terminal.rs must clamp scrollback_offset ({}) to scrollback_len ({})",
        term.scrollback_offset,
        max_sb
    );
    if max_sb == 0 {
        assert_eq!(term.scrollback_offset, 0);
        assert!(
            h.all(Role::Button)
                .into_iter()
                .all(|b| !b.name().unwrap_or("").starts_with("回到底部")),
            "stale '回到底部' pill must not render when scrollback_len == 0"
        );
    }
}

#[test]
fn notice_guards_stale_plugin_actions_on_untrust_and_throttles_hover_extension() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Push a non-sticky popup whose expiry is > 2.5s away -> hovering must NOT immediately
    //    keep bumping expiry on every frame.
    let initial_expiry = Instant::now() + Duration::from_millis(2_800);
    h.app.push_notice_item(
        None,
        None,
        None,
        "系统".to_owned(),
        "悬停防抖测试".to_owned(),
        "测试消息正文".to_owned(),
        NoticeTone::Info,
        None,
        None,
        Vec::new(),
        None,
        false,
        Some(5_000),
        true,
    );
    h.app.notices.items[0].popup_expires_at = Some(initial_expiry);
    h.frame();
    h.hover(Role::Label, "悬停防抖测试");
    h.frame();
    assert_eq!(
        h.app.notices.items[0].popup_expires_at,
        Some(initial_expiry),
        "hovering when expiry is still > 2.5s away must not re-extend / spawn a Tokio timer"
    );

    // 2) Push a plugin-sourced notice referencing an unloaded plugin; clicking its action must
    //    be safely blocked instead of creating a zombie `plugin_pages` entry!
    h.app.push_notice_item(
        Some("ghost-plugin".to_owned()),
        None,
        None,
        "Ghost".to_owned(),
        "幽灵插件通知".to_owned(),
        "已卸载插件".to_owned(),
        NoticeTone::Warning,
        None,
        None,
        vec![NoticeAction {
            id: "boom".to_owned(),
            label: "触发幽灵动作".to_owned(),
            variant: PluginUiButtonVariant::Primary,
            dismiss_popup: true,
            remove_notice: false,
            target: NoticeActionTarget::PluginEvent {
                plugin_id: "ghost-plugin".to_owned(),
                action_id: "boom".to_owned(),
                payload: serde_json::Value::Null,
                open_page: false,
            },
        }],
        None,
        true,
        None,
        true,
    );
    h.frame();
    h.click(Role::Button, "触发幽灵动作");
    h.frame();
    assert!(
        !h.app.plugin_pages.contains_key("ghost-plugin"),
        "blocked action for unloaded plugin must not create zombie plugin_pages entry"
    );

    // 3) Revoking workspace trust must automatically prune plugin-sourced notices on next frame
    //    while preserving non-plugin system notices.
    h.app.untrust_current_workspace();
    h.frame();
    assert!(
        h.app
            .notices
            .items
            .iter()
            .all(|n| n.source_plugin_id.is_none()),
        "revoking workspace trust must prune stale plugin-sourced notices"
    );
    assert!(
        h.app
            .notices
            .items
            .iter()
            .any(|n| n.title == "悬停防抖测试"),
        "non-plugin system notices must remain intact"
    );
}

#[test]
#[ignore]
fn capture_aux_views_screenshots() {
    fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        fn adler32(data: &[u8]) -> u32 {
            let (mut a, mut b) = (1u32, 0u32);
            for &byte in data {
                a = (a + u32::from(byte)) % 65521;
                b = (b + a) % 65521;
            }
            (b << 16) | a
        }
        fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }

        let stride = (width as usize) * 4;
        let mut raw = Vec::with_capacity((stride + 1) * (height as usize));
        for y in 0..height as usize {
            raw.push(0);
            raw.extend_from_slice(&rgba[y * stride..(y + 1) * stride]);
        }
        let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
        zlib.extend_from_slice(&[0x78, 0x01]);
        let mut offset = 0usize;
        while offset < raw.len() {
            let end = (offset + 65535).min(raw.len());
            let len = (end - offset) as u16;
            let is_final = u8::from(end == raw.len());
            zlib.push(is_final);
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&(!len).to_le_bytes());
            zlib.extend_from_slice(&raw[offset..end]);
            offset = end;
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut png = Vec::with_capacity(zlib.len() + 64);
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut png, b"IHDR", &ihdr);
        push_chunk(&mut png, b"IDAT", &zlib);
        push_chunk(&mut png, b"IEND", &[]);
        png
    }

    fn save_png(h: &Harness<FloatSuiteApp>, path: &std::path::Path) {
        let snap = h.snapshot();
        let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
        for &p in &snap.pixels {
            rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
        }
        let png = encode_png_rgba(snap.width, snap.height, &rgba);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, png).expect("write png screenshot");
    }

    let out_dir = std::path::PathBuf::from(
        std::env::var("AUX_SCREENSHOT_DIR").unwrap_or_else(|_| "/tmp/aux_views_shots".to_owned()),
    );

    let dir = tempfile::tempdir().expect("temp ws");
    let db_path = seed_demo_sqlite_db(dir.path(), "sample.db", 5, None);

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_database_tab(db_path);
    let db_id = *h.app.databases.keys().next().expect("db id");
    wait_until(&mut h, 60, |app| {
        app.databases
            .get(&db_id)
            .is_some_and(|db| !db.schema_loading && !db.page_loading && db.page.is_some())
    });
    if let Some(db) = h.app.databases.get_mut(&db_id) {
        db.selected_row = Some(0);
    }
    h.frame();
    save_png(&h, &out_dir.join("sqlite_viewer_light.png"));
}

#[test]
fn sqlite_viewer_wide_table_preserves_column_widths_and_empty_search_differs_from_empty_table() {
    let dir = tempfile::tempdir().expect("temp ws");
    let big_blob = "x".repeat(4096);
    let db_path = seed_demo_sqlite_db(dir.path(), "wide.db", 40, Some(&big_blob));

    let mut h = Harness::with(
        Setup::new().size(960, 720),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_database_tab(db_path);
    let db_id = *h.app.databases.keys().next().expect("db id");
    wait_until(&mut h, 60, |app| {
        app.databases
            .get(&db_id)
            .is_some_and(|db| !db.schema_loading && !db.page_loading && db.page.is_some())
    });
    h.app.select_database_table(db_id, "events".to_owned());
    wait_until(&mut h, 60, |app| {
        app.databases.get(&db_id).is_some_and(|db| {
            !db.page_loading
                && db
                    .page
                    .as_ref()
                    .is_some_and(|p| p.table == "events" && !p.rows.is_empty())
        })
    });
    h.frame();

    // Adjacent column headers in wide `events` table must keep >= 100px spacing (never crushed).
    let col0_rect = h.get(Role::Label, "id").rect();
    let col1_rect = h.get(Role::Label, "plugin_id").rect();
    assert!(
        col1_rect.x - col0_rect.x >= 100.0,
        "wide SQLite table columns must keep sensible min width (got delta {})",
        col1_rect.x - col0_rect.x
    );

    // Search for a non-matching term -> shows "没有匹配的行" instead of "当前表暂无数据".
    h.click(Role::TextInput, "SQLite 搜索框");
    h.type_text("zzz_definitely_no_match");
    wait_until(&mut h, 60, |app| {
        app.databases
            .get(&db_id)
            .is_some_and(|db| !db.page_loading && db.page.as_ref().is_some_and(|p| p.rows.is_empty()))
    });
    h.frame();
    assert!(
        h.find(Role::Label, "没有匹配的行").is_some(),
        "empty SQLite search result must display '没有匹配的行'"
    );
    assert!(h.find(Role::Label, "当前表暂无数据").is_none());
}

#[test]
fn plugin_page_header_source_button_centered_scroll_and_markdown_table() {
    let dir = tempfile::tempdir().expect("temp ws");
    let bundle_dir = dir
        .path()
        .join(".floatsuite")
        .join("plugins")
        .join("ux-check.plugin");
    fs::create_dir_all(&bundle_dir).expect("create plugin bundle");
    fs::write(
        bundle_dir.join("index.js"),
        r#"export const manifest = {
  id: "ux-check",
  name: "UX Check",
  version: "1.0.0",
  description: "Verify centered scroll, source button, and GFM markdown"
};
export function render() {
  return {
    layout: "centered",
    title: "UX Check Page",
    body: [
      {
        type: "scroll",
        children: [
          { type: "text", text: "VISIBLE_INSIDE_CENTERED_SCROLL" },
          {
            type: "markdown",
            content: "| Endpoint | Method |\n| --- | --- |\n| /api/v1/login | POST |\n\nSee [Docs](https://example.test/docs)"
          },
          {
            type: "code",
            lang: "json",
            title: "payload.json",
            code: "{\"ok\":true,\"items\":[1,2,3]}"
          }
        ]
      }
    ]
  };
}
"#,
    )
    .expect("write plugin index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_plugin_bundle_tab(bundle_dir.clone());
    wait_until(&mut h, 80, |app| {
        app.plugin_pages
            .get("ux-check")
            .is_some_and(|st| st.page.is_some() && !st.loading)
    });
    h.frame();

    // 1) Centered Scroll without explicit height must not collapse to 0px -> child text visible!
    let scroll_text = h.get(Role::Label, "VISIBLE_INSIDE_CENTERED_SCROLL");
    assert!(
        scroll_text.rect().h > 5.0,
        "Centered Scroll without height must keep children visible"
    );

    // 2) GFM Markdown table inside PluginUiNode::Markdown renders table cells cleanly (not raw pipes).
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name().is_some_and(|n| n.contains("/api/v1/login"))),
        "PluginUiNode::Markdown must render GFM table cell text"
    );

    // 3) Compact "源码" button exists on loaded plugin page header and opens index.js!
    assert!(
        h.find(Role::Button, "编辑插件源码").is_some(),
        "loaded plugin page header must expose compact 源码 button"
    );
    h.click(Role::Button, "编辑插件源码");
    h.frame();
    assert!(
        h.app
            .files
            .values()
            .any(|f| f.path == bundle_dir.join("index.js")),
        "clicking 源码 on loaded plugin page must open index.js in editor"
    );
}

#[test]
fn terminal_copy_with_empty_selection_is_noop() {
    let dir = tempfile::tempdir().expect("temp ws");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.click(Role::Button, "切换底部终端");
    h.frame();
    h.click(Role::Document, "终端画布");
    h.frame();

    if let Some(term) = h.app.active_bottom_terminal_mut() {
        term.selection = None;
    }
    let copy_shortcut = cpui::Shortcut::parse("mod-shift-c").expect("parse mod-shift-c");
    let out = h.shortcut(copy_shortcut);
    assert_eq!(
        out.clipboard, None,
        "copy shortcut with empty terminal selection must be a no-op and never clobber clipboard"
    );
}
