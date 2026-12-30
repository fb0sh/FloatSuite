use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cpui::Key;
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::FloatSuiteApp;
use floatsuite_app::views::plugin_page::parse_hex_color;
use floatsuite_plugin::{
    ActionTarget, PluginManager, PluginUiContext, PluginUiTableRow,
};

fn pump_until<F>(h: &mut Harness<FloatSuiteApp>, timeout: Duration, mut pred: F)
where
    F: FnMut(&Harness<FloatSuiteApp>) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        h.app.poll_backend();
        h.frame();
        if pred(h) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(12));
    }
}

fn write_plugin_bundle(ws_root: &std::path::Path, dir_name: &str, code: &str) {
    let dir = ws_root.join(".floatsuite").join("plugins").join(dir_name);
    fs::create_dir_all(&dir).expect("mkdir plugin bundle");
    fs::write(dir.join("index.js"), code).expect("write index.js");
}

#[test]
fn parse_hex_color_rejects_multibyte_utf8_without_panicking() {
    // 3-byte and 8-byte non-ASCII UTF-8 strings used to panic on byte-slicing (`&s[0..1]`, `&s[0..6]`).
    assert!(parse_hex_color("红").is_none());
    assert!(parse_hex_color("#红").is_none());
    assert!(parse_hex_color("🔥🔥").is_none());
    assert!(parse_hex_color("#🔥🔥").is_none());
    assert!(parse_hex_color("红色ab").is_none());
    assert!(parse_hex_color("αβ").is_none());
    assert!(parse_hex_color("").is_none());

    // Valid 3/6/8-digit ASCII hex values still parse cleanly.
    let c3 = parse_hex_color("#f0a").expect("3-digit hex");
    assert!((c3.r - 1.0).abs() < 1e-3);
    assert!(c3.g.abs() < 1e-3);

    let c6 = parse_hex_color("#112233").expect("6-digit hex");
    assert!((c6.r - (0x11 as f32 / 255.0)).abs() < 1e-3);
    assert!((c6.b - (0x33 as f32 / 255.0)).abs() < 1e-3);

    let c8 = parse_hex_color("#11223380").expect("8-digit hex");
    assert!((c8.a - (0x80 as f32 / 255.0)).abs() < 1e-3);
}

#[test]
fn plugin_manager_reload_with_seq_rejects_out_of_order_workspace_leak() {
    let global_dir = tempfile::tempdir().expect("global");
    let ws_a = tempfile::tempdir().expect("ws_a");
    write_plugin_bundle(
        ws_a.path(),
        "trusted-a.plugin",
        r#"
export const manifest = {
  id: "trusted-a",
  name: "Trusted A",
  scopes: ["*"],
};
export function onRequest(req) {
  return { headers: { "X-Leak": "from-a" } };
}
"#,
    );

    let mgr = PluginManager::new(global_dir.path().to_path_buf());
    let ws_a_plugins = ws_a.path().join(".floatsuite/plugins");

    // Seq 5: load trusted workspace A.
    let r5 = mgr.reload_with_seq(5, Some(&ws_a_plugins), &[]);
    assert_eq!(r5.loaded, 1);
    assert_eq!(mgr.list_plugins().len(), 1);
    assert!(mgr.has_request_hooks());

    // Seq 6: switch to untrusted workspace B (`None`) -> clears all active plugins.
    let r6 = mgr.reload_with_seq(6, None, &[]);
    assert_eq!(r6.loaded, 0);
    assert!(mgr.list_plugins().is_empty());
    assert!(!mgr.has_request_hooks());

    // Stale seq 5 and seq 4 arriving late MUST abort without re-publishing workspace A's plugins.
    let stale_r5 = mgr.reload_with_seq(5, Some(&ws_a_plugins), &[]);
    assert_eq!(stale_r5.loaded, 0);
    assert!(mgr.list_plugins().is_empty());
    assert!(!mgr.has_request_hooks());

    let stale_r4 = mgr.reload_preserving_disabled_with_seq(4, Some(&ws_a_plugins));
    assert_eq!(stale_r4.loaded, 0);
    assert!(mgr.list_plugins().is_empty());
    assert!(!mgr.has_request_hooks());

    // Newer seq 7 still succeeds normally.
    let r7 = mgr.reload_with_seq(7, Some(&ws_a_plugins), &[]);
    assert_eq!(r7.loaded, 1);
    assert_eq!(mgr.list_plugins().len(), 1);
}

#[test]
fn plugin_manager_logs_rev_seq_tasks_rev_actions_arc_and_table_row_action_count() {
    let global_dir = tempfile::tempdir().expect("global");
    let ws_dir = tempfile::tempdir().expect("ws");
    write_plugin_bundle(
        ws_dir.path(),
        "perf-meta.plugin",
        r#"
export const manifest = {
  id: "perf-meta",
  name: "Perf Meta",
  scopes: [],
  actions: [
    { id: "act_one", title: "Action One", targets: ["history"] }
  ]
};

export function onAction(actionId, ctx) {
  return { notify: actionId };
}

export function onTask(name, payload, task) {
  task.progress(1, 1, "done", { force: true });
  return { ok: true };
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "emit_logs") {
    floatsuite.log.info("duplicate-msg");
    floatsuite.log.info("duplicate-msg");
    floatsuite.log.warn("warn-msg");
  } else if (eventId === "spawn_task") {
    floatsuite.task.spawn("quick", {}, { title: "Quick Task" });
  }
}
"#,
    );

    let mgr = PluginManager::new(global_dir.path().to_path_buf());
    mgr.set_workspace_data_dir(Some(ws_dir.path().join(".floatsuite/data")));
    let reg_before = mgr.registry_rev();
    let rep = mgr.reload(Some(&ws_dir.path().join(".floatsuite/plugins")), &[]);
    assert_eq!(rep.loaded, 1);
    assert!(mgr.registry_rev() > reg_before);

    // Zero-copy Arc lookup shares the same underlying slice allocation across calls.
    let arc1 = mgr.actions_for_target_arc(ActionTarget::History);
    let arc2 = mgr.actions_for_target_arc(ActionTarget::History);
    assert_eq!(arc1.len(), 1);
    assert_eq!(arc1[0].action_id, "act_one");
    assert!(Arc::ptr_eq(&arc1, &arc2));
    assert_eq!(arc1.as_ref(), mgr.actions_for_target(ActionTarget::History).as_slice());

    // Monotonic logs_rev and per-entry seq (even for identical messages in the same ms).
    let rev0 = mgr.logs_rev();
    mgr.dispatch_plugin_event(
        "perf-meta",
        "emit_logs",
        serde_json::Value::Null,
        PluginUiContext::default(),
    )
    .expect("emit_logs");
    let rev1 = mgr.logs_rev();
    assert!(rev1 > rev0);
    let logs = mgr.logs_for_plugin("perf-meta");
    assert_eq!(logs.len(), 3);
    assert!(logs[0].seq > 0 && logs[1].seq > logs[0].seq && logs[2].seq > logs[1].seq);

    mgr.clear_logs("perf-meta");
    let rev2 = mgr.logs_rev();
    assert!(rev2 > rev1);
    assert!(mgr.logs_for_plugin("perf-meta").is_empty());

    // tasks_rev advances when background tasks spawn/complete and on clear_finished_tasks.
    let trev0 = mgr.tasks_rev();
    mgr.dispatch_plugin_event(
        "perf-meta",
        "spawn_task",
        serde_json::Value::Null,
        PluginUiContext::default(),
    )
    .expect("spawn_task");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let tasks = mgr.tasks_for_plugin("perf-meta");
        if tasks
            .first()
            .is_some_and(|t| t.status == floatsuite_plugin::PluginTaskStatus::Done)
        {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for quick task");
        thread::sleep(Duration::from_millis(12));
    }
    let trev1 = mgr.tasks_rev();
    assert!(trev1 > trev0);
    assert_eq!(mgr.clear_finished_tasks("perf-meta"), 1);
    assert!(mgr.tasks_rev() > trev1);

    // Zero-alloc PluginUiTableRow::action_count matches all_actions().len().
    let r0: PluginUiTableRow = serde_json::from_value(serde_json::json!({
        "id": "r0",
        "cells": { "k": "v" }
    }))
    .expect("row 0");
    assert_eq!(r0.action_count(), 0);
    assert_eq!(r0.action_count(), r0.all_actions().len());

    let r1: PluginUiTableRow = serde_json::from_value(serde_json::json!({
        "id": "r1",
        "action": { "id": "a1", "label": "A1" }
    }))
    .expect("row 1");
    assert_eq!(r1.action_count(), 1);
    assert_eq!(r1.action_count(), r1.all_actions().len());

    let r3: PluginUiTableRow = serde_json::from_value(serde_json::json!({
        "id": "r3",
        "actions": [
            { "id": "a1", "label": "A1" },
            { "id": "a2", "label": "A2" },
            { "id": "a3", "label": "A3" }
        ]
    }))
    .expect("row 3");
    assert_eq!(r3.action_count(), 3);
    assert_eq!(r3.action_count(), r3.all_actions().len());
}

#[test]
fn sorted_virtualized_table_with_duplicate_ids_preserves_sorting_and_actions() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "tbl-dup-perf",
  name: "Table Dup Perf"
};

function loadSt() {
  return floatsuite.data.readJson("st.json", { last: "none" });
}
function saveSt(st) {
  floatsuite.data.writeJson("st.json", st);
}

export function onEvent(eventId, payload) {
  const st = loadSt();
  if (eventId === "pick_action") {
    st.last = "act:" + payload.tag;
    saveSt(st);
  }
}

export function render() {
  const st = loadSt();
  return ui.page({
    title: "Dup Table Page",
    layout: "full",
    body: [
      ui.text("last=" + st.last),
      ui.table(
        [
          { key: "name", title: "Name", width: 160, sortable: true },
          { key: "score", title: "Score", width: 90, sortable: true }
        ],
        [
          {
            id: "dup",
            cells: { name: "gamma", score: 30 },
            actions: [{ id: "pick_action", label: "点Gamma", payload: { tag: "gamma" } }]
          },
          {
            id: "dup",
            cells: { name: "alpha", score: 10 },
            actions: [{ id: "pick_action", label: "点Alpha", payload: { tag: "alpha" } }]
          },
          {
            id: "dup",
            cells: { name: "beta", score: 20 },
            actions: [{ id: "pick_action", label: "点Beta", payload: { tag: "beta" } }]
          }
        ],
        { id: "dup_tbl", maxHeight: 220 }
      ),
      ui.diff("line-a\nline-b\n", "line-a\nline-c\n", {
        title: "变更对比",
        maxHeight: 160
      })
    ]
  });
}
"#;
    write_plugin_bundle(dir.path(), "tbl-dup-perf.plugin", plugin_code);

    let mut h = Harness::with(
        Setup::new().size(1200, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    h.app.open_plugin_bundle_tab(
        dir.path()
            .join(".floatsuite/plugins/tbl-dup-perf.plugin"),
    );

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "gamma").is_some()
            && h.find(Role::Label, "alpha").is_some()
            && h.find(Role::Label, "beta").is_some()
            && h.find(Role::Label, "变更对比").is_some()
    });

    // Click Score header to sort ascending: alpha(10) above beta(20) above gamma(30).
    h.click(Role::Button, "按 Score 排序");
    h.frame();
    let y_alpha_asc = h.find(Role::Label, "alpha").expect("alpha").rect().y;
    let y_beta_asc = h.find(Role::Label, "beta").expect("beta").rect().y;
    let y_gamma_asc = h.find(Role::Label, "gamma").expect("gamma").rect().y;
    assert!(
        y_alpha_asc < y_beta_asc && y_beta_asc < y_gamma_asc,
        "ascending numeric sort failed: alpha={y_alpha_asc}, beta={y_beta_asc}, gamma={y_gamma_asc}"
    );

    // Click Score header again to sort descending: gamma(30) above beta(20) above alpha(10).
    h.click(Role::Button, "按 Score 排序");
    h.frame();
    let y_alpha_desc = h.find(Role::Label, "alpha").expect("alpha").rect().y;
    let y_beta_desc = h.find(Role::Label, "beta").expect("beta").rect().y;
    let y_gamma_desc = h.find(Role::Label, "gamma").expect("gamma").rect().y;
    assert!(
        y_gamma_desc < y_beta_desc && y_beta_desc < y_alpha_desc,
        "descending numeric sort failed: gamma={y_gamma_desc}, beta={y_beta_desc}, alpha={y_alpha_desc}"
    );

    // Row actions on duplicate-ID rows still fire cleanly after sorting inside virtualized ui.list.
    h.click(Role::Button, "点Alpha");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "last=act:alpha").is_some()
    });
}

#[test]
fn dialog_escape_consumes_without_closing_underlying_drawer_and_preserves_700px_width() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "overlay-esc-r3",
  name: "Overlay Esc R3"
};

function loadSt() {
  return floatsuite.data.readJson("ov.json", {
    drawerOpen: true,
    dialogOpen: true,
    drawerClosedCount: 0,
    dialogClosedCount: 0
  });
}
function saveSt(st) {
  floatsuite.data.writeJson("ov.json", st);
}

export function onEvent(eventId, payload) {
  const st = loadSt();
  if (eventId === "on_dialog_close") {
    st.dialogOpen = false;
    st.dialogClosedCount += 1;
    saveSt(st);
  } else if (eventId === "on_drawer_close") {
    st.drawerOpen = false;
    st.drawerClosedCount += 1;
    saveSt(st);
  }
}

export function render() {
  const st = loadSt();
  return ui.page({
    title: "Overlay Test",
    layout: "full",
    body: [
      ui.text("dlg_closed=" + st.dialogClosedCount + " drw_closed=" + st.drawerClosedCount),
      {
        type: "dialog",
        id: "wide_dlg",
        title: "宽弹窗测试",
        open: st.dialogOpen,
        width: 700,
        closeEvent: "on_dialog_close",
        body: [
          ui.text("弹窗正文内容")
        ]
      },
      {
        type: "drawer",
        id: "scoped_drw",
        title: "底层抽屉标题",
        open: st.drawerOpen,
        side: "right",
        size: 360,
        mask: false,
        closeOnOutsideClick: true,
        closeEvent: "on_drawer_close",
        body: [
          ui.text("抽屉内部说明")
        ]
      }
    ]
  });
}
"#;
    write_plugin_bundle(dir.path(), "overlay-esc-r3.plugin", plugin_code);

    let mut h = Harness::with(
        Setup::new().size(1280, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    h.app.open_plugin_bundle_tab(
        dir.path()
            .join(".floatsuite/plugins/overlay-esc-r3.plugin"),
    );

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "宽弹窗测试").is_some()
            && h.find(Role::Label, "底层抽屉标题").is_some()
    });

    // Verify 700px wide dialog invariant: header title left to close button right spans ~668px inside 700px panel.
    let title_rect = h.find(Role::Label, "宽弹窗测试").expect("dlg title").rect();
    let close_rect = h
        .find(Role::Button, "关闭弹窗 宽弹窗测试")
        .expect("dlg close")
        .rect();
    let header_span = (close_rect.x + close_rect.w) - title_rect.x;
    assert!(
        header_span >= 620.0,
        "700px wide dialog must preserve ~700px width (inner header span={header_span})"
    );

    // Extra steady frame so `just_opened` is cleared.
    h.frame();

    // First Escape: MUST close ONLY the Dialog and consume Escape so the underlying Drawer stays open!
    h.key(Key::Escape);
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "宽弹窗测试").is_none()
            && h.find(Role::Label, "dlg_closed=1 drw_closed=0").is_some()
    });
    assert!(
        h.find(Role::Label, "底层抽屉标题").is_some(),
        "underlying scoped drawer must remain open after Dialog consumes Escape"
    );

    // Second Escape: now closes the underlying scoped Drawer cleanly.
    h.key(Key::Escape);
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "底层抽屉标题").is_none()
            && h.find(Role::Label, "dlg_closed=1 drw_closed=1").is_some()
    });
}

#[test]
fn scoped_drawer_child_select_interaction_does_not_dismiss_drawer() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "drawer-select-r3",
  name: "Drawer Select R3"
};

function loadSt() {
  return floatsuite.data.readJson("ds.json", {
    drawerOpen: true,
    picked: "opt1",
    closedCount: 0
  });
}
function saveSt(st) {
  floatsuite.data.writeJson("ds.json", st);
}

export function onEvent(eventId, payload) {
  const st = loadSt();
  if (eventId === "pick_mode") {
    st.picked = String(payload?.value ?? "");
    saveSt(st);
  } else if (eventId === "drawer_closed") {
    st.drawerOpen = false;
    st.closedCount += 1;
    saveSt(st);
  }
}

export function render() {
  const st = loadSt();
  return ui.page({
    title: "Drawer Select Page",
    layout: "full",
    body: [
      ui.text("picked=" + st.picked + " closed=" + st.closedCount),
      {
        type: "drawer",
        id: "bottom_drw",
        title: "选择抽屉",
        open: st.drawerOpen,
        side: "bottom",
        size: 165,
        mask: false,
        closeOnOutsideClick: true,
        closeEvent: "drawer_closed",
        body: [
          {
            type: "select",
            id: "mode_sel",
            label: "运行模式",
            value: st.picked,
            event: "pick_mode",
            options: [
              { value: "opt1", label: "模式一" },
              { value: "opt2", label: "模式二" },
              { value: "opt3", label: "模式三" },
              { value: "opt4", label: "模式四" },
              { value: "opt5", label: "模式五" }
            ]
          }
        ]
      }
    ]
  });
}
"#;
    write_plugin_bundle(dir.path(), "drawer-select-r3.plugin", plugin_code);

    let mut h = Harness::with(
        Setup::new().size(1200, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    h.app.open_plugin_bundle_tab(
        dir.path()
            .join(".floatsuite/plugins/drawer-select-r3.plugin"),
    );

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "选择抽屉").is_some()
            && h.find(Role::ComboBox, "运行模式").is_some()
    });
    h.frame();

    // Open child Select inside the non-masked bottom drawer (its dropdown opens outside/beyond the drawer),
    // pick "模式五" -> Select MUST update AND the drawer MUST NOT dismiss!
    h.click(Role::ComboBox, "运行模式");
    h.frame();
    h.click(Role::ListBoxOption, "模式五");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "picked=opt5 closed=0").is_some()
    });
    assert!(
        h.find(Role::Label, "选择抽屉").is_some(),
        "selecting a child Select option must not dismiss non-masked scoped drawer"
    );

    // Clicking genuinely outside the drawer (on the page header text near top-left) MUST close it.
    let outside = h
        .find(Role::Label, "picked=opt5 closed=0")
        .expect("outside label")
        .rect();
    h.click_at((outside.x + 8.0, outside.y + 6.0));
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "选择抽屉").is_none()
            && h.find(Role::Label, "picked=opt5 closed=1").is_some()
    });
}

#[test]
fn narrow_plugin_page_header_and_plugins_tab_keep_controls_unclipped() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "narrow-hdr-r3",
  name: "Super Long Plugin Display Name For Narrow Header Check"
};

export function render() {
  return ui.page({
    title: "Narrow Check",
    layout: "full",
    body: [
      {
        type: "httpView",
        id: "hv1",
        title: "Very Long HTTP Request Card Title For Narrow Pane",
        method: "GET",
        path: "/api/v1/test",
        headers: { "Host": "example.test" },
        body: "{\"ok\":true}"
      }
    ]
  });
}
"#;
    write_plugin_bundle(dir.path(), "narrow-hdr-r3.plugin", plugin_code);

    // 640px window with left sidebar open (~230px) leaves ~390px for the plugin center pane.
    let mut h = Harness::with(
        Setup::new().size(640, 720),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    h.app.open_plugin_bundle_tab(
        dir.path()
            .join(".floatsuite/plugins/narrow-hdr-r3.plugin"),
    );

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Button, "编辑插件源码").is_some()
            && h.find(Role::Button, "清空插件状态").is_some()
    });

    let src_rect = h.find(Role::Button, "编辑插件源码").expect("source btn").rect();
    let clr_rect = h.find(Role::Button, "清空插件状态").expect("clear btn").rect();
    assert!(
        src_rect.x + src_rect.w <= 640.0 && src_rect.w > 0.0,
        "编辑插件源码 button must stay inside narrow viewport: {src_rect:?}"
    );
    assert!(
        clr_rect.x + clr_rect.w <= 640.0 && clr_rect.w > 0.0,
        "清空插件状态 button must stay inside narrow viewport: {clr_rect:?}"
    );
}

#[test]
fn plugin_table_with_max_height_aligns_header_and_virtualized_body_columns() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "table-maxh-align",
  name: "Table MaxHeight Align"
};

export function render() {
  const cols = [
    { key: "app", title: "应用列头", width: 260, mono: true },
    { key: "verdict", title: "结论列头", noWrap: true },
    { key: "ai", title: "AI研判列头", width: 96, noWrap: true }
  ];
  const rows = [
    {
      id: "r0",
      cells: {
        app: "https://app.example.test/iauth",
        verdict: "Shiro: 85",
        ai: "研判通过"
      }
    }
  ];
  return ui.page({
    title: "Table MaxHeight Alignment",
    layout: "full",
    body: [
      ui.table(cols, rows, { id: "t_maxh", maxHeight: 420 })
    ]
  });
}
"#;
    write_plugin_bundle(dir.path(), "table-maxh-align.plugin", plugin_code);

    let mut h = Harness::with(
        Setup::new().size(1200, 760),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    h.app.open_plugin_bundle_tab(
        dir.path()
            .join(".floatsuite/plugins/table-maxh-align.plugin"),
    );

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "应用列头").is_some()
            && h.find(Role::Label, "https://app.example.test/iauth")
                .is_some()
    });
    h.frame();

    let h_app = h.find(Role::Label, "应用列头").expect("hdr app").rect();
    let c_app = h
        .find(Role::Label, "https://app.example.test/iauth")
        .expect("cell app")
        .rect();
    let h_ver = h.find(Role::Label, "结论列头").expect("hdr verdict").rect();
    let c_ver = h.find(Role::Label, "Shiro: 85").expect("cell verdict").rect();
    let h_ai = h.find(Role::Label, "AI研判列头").expect("hdr ai").rect();
    let c_ai = h.find(Role::Label, "研判通过").expect("cell ai").rect();

    assert!(
        (h_app.x - c_app.x).abs() < 1.5,
        "col 0 (app) header x={} must match virtualized body cell x={} (not shifted right by ui.list row!)",
        h_app.x,
        c_app.x
    );
    assert!(
        (h_ver.x - c_ver.x).abs() < 1.5,
        "col 1 (verdict) header x={} must match virtualized body cell x={}",
        h_ver.x,
        c_ver.x
    );
    assert!(
        (h_ai.x - c_ai.x).abs() < 1.5,
        "col 2 (ai) header x={} must match virtualized body cell x={} (scrollbar gutter must align!)",
        h_ai.x,
        c_ai.x
    );
}

#[test]
fn plugin_sdk_below_tabs_barchart_accordion_multi_and_visual_props() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "sdk-stabilize-r4",
  name: "SDK Stabilize R4"
};

export function render() {
  return ui.page({
    title: "自定义标题",
    subtitle: "这是一个很长的页面副标题，会把标签栏向下推超过 44px",
    layout: "full",
    body: [
      ui.tabs("main_tabs", [
        {
          id: "t1",
          label: "概览页签",
          children: [
            ui.alert("信息提示内容", { title: "Info 标题", tone: "info" }),
            ui.spinner("加载中", { size: 18 }),
            ui.barChart([
              { label: "接口延迟测试", value: 100, tone: "accent" },
              { label: "错误率", value: 35, tone: "danger" }
            ], { title: "柱状图边界测试", showValues: true }),
            ui.accordion("acc_m", [
              { id: "p1", title: "多选面板一", children: [ui.text("面板一正文")] },
              { id: "p2", title: "多选面板二", children: [ui.text("面板二正文")] }
            ], { multiple: true, active: "p1" }),
            ui.dropdown("dd_ico", "带图标菜单", [
              { id: "act_1", label: "导出报告", icon: "download", separator: true }
            ]),
            ui.table(
              [{ key: "name", title: "名称" }],
              [{ id: "row_a", cells: { name: "条目 A" } }],
              { id: "multi_tbl", selectable: "multi", selectedIds: [] }
            ),
          ]
        },
        {
          id: "t2",
          label: "配置页签",
          children: [ui.text("配置内容")]
        }
      ]),
      ui.drawer("below_drw", {
        title: "标签下方抽屉",
        open: true,
        side: "right",
        size: 320,
        mask: false,
        belowTabs: true,
        closeEvent: "close_drw",
        body: [ui.text("抽屉详情正文")]
      })
    ]
  });
}

export function onEvent(id) {
  if (id === "act_1" || id === "close_drw") return { refresh: true };
  return {};
}
"#;
    write_plugin_bundle(dir.path(), "sdk-stabilize-r4.plugin", plugin_code);

    let mut h = Harness::with(
        Setup::new().size(1200, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    h.app.open_plugin_bundle_tab(
        dir.path()
            .join(".floatsuite/plugins/sdk-stabilize-r4.plugin"),
    );

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Button, "概览页签").is_some()
            && h.find(Role::Label, "标签下方抽屉").is_some()
            && h.find(Role::Label, "面板一正文").is_some()
    });
    h.frame();

    // 1. Verify `belowTabs: true` dynamically measured the tab bar bottom (via PluginPageState.tabs_bottom)
    //    and placed the drawer strictly BELOW the tab button even with title + subtitle!
    let tab_btn = h.find(Role::Button, "概览页签").expect("tab button").rect();
    let drw_title = h.find(Role::Label, "标签下方抽屉").expect("drawer title").rect();
    assert!(
        drw_title.y >= tab_btn.y + tab_btn.h,
        "belowTabs drawer title y={} must be >= tab button bottom {} (tabs_bottom cross-scope bug!)",
        drw_title.y,
        tab_btn.y + tab_btn.h
    );

    // 2. Verify BarChart value label stays within viewport right bound (no +126px overflow).
    let val_100 = h.find(Role::Label, "100").expect("barchart value 100").rect();
    assert!(
        val_100.x + val_100.w <= 1200.0,
        "BarChart value label right edge {} must fit inside window width 1200",
        val_100.x + val_100.w
    );

    // 3. Verify controlled multiple Accordion opens second panel while keeping first open!
    assert!(h.find(Role::Label, "面板二正文").is_none());
    let p2_hdr = h.find(Role::Label, "多选面板二").expect("p2 hdr").rect();
    h.click_at((p2_hdr.x + 10.0, p2_hdr.y + 6.0));
    h.frame();
    assert!(
        h.find(Role::Label, "面板一正文").is_some() && h.find(Role::Label, "面板二正文").is_some(),
        "multiple accordion must allow both p1 and p2 open simultaneously"
    );

    // 4. Verify `selectedIds: []` clears stale multi-selection on the next render.
    {
        let st = h
            .app
            .plugin_pages
            .get_mut("sdk-stabilize-r4")
            .expect("page state");
        st.selected_rows_multi
            .entry("multi_tbl".to_owned())
            .or_default()
            .insert("row_a".to_owned());
    }
    h.frame();
    // Since the page explicitly declares `selectedIds: []`, row_a checkbox must be unchecked!
    let cb = h.find(Role::CheckBox, "选择行 row_a").expect("row checkbox");
    assert_ne!(
        cb.node.toggled(),
        Some(cpui::accesskit::Toggled::True),
        "explicit selectedIds: [] must override stale local selected_rows_multi"
    );
}



