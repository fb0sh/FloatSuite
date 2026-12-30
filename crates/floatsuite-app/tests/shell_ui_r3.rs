use std::fs;
use std::time::Duration;

use cpui::{CursorIcon, Key};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::NoticeTone;
use floatsuite_app::{FloatSuiteApp, ThemeMode, build_theme};

fn encode_solid_png(width: u32, height: u32) -> Vec<u8> {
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
    let mut row_bytes = Vec::with_capacity(stride + 1);
    row_bytes.push(0);
    for _ in 0..width as usize {
        row_bytes.extend_from_slice(&[0x25, 0x63, 0xEB, 0xFF]);
    }
    let mut raw = Vec::with_capacity((stride + 1) * (height as usize));
    for _ in 0..height as usize {
        raw.extend_from_slice(&row_bytes);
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

fn tab_titles(app: &FloatSuiteApp) -> Vec<String> {
    app.tabs.iter().map(|t| t.title.clone()).collect()
}

#[test]
fn tab_drag_reorder_unpinned_preserves_active_tab_and_click_interactions() {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["alpha.txt", "beta.txt", "gamma.txt"] {
        fs::write(dir.path().join(name), format!("content of {name}\n")).expect("write file");
    }

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.tabs.clear();
    h.app.active_tab_id = None;
    for name in ["alpha.txt", "beta.txt", "gamma.txt"] {
        h.app.open_path(dir.path().join(name));
    }
    h.frame();

    assert_eq!(tab_titles(&h.app), vec!["alpha.txt", "beta.txt", "gamma.txt"]);
    let gamma_id = h.app.tabs[2].id;
    assert_eq!(h.app.active_tab_id, Some(gamma_id));

    // 1) Normal click (no drag) activates alpha.txt without reordering.
    h.click(Role::Button, "alpha.txt");
    let alpha_id = h.app.tabs[0].id;
    assert_eq!(h.app.active_tab_id, Some(alpha_id));
    assert_eq!(tab_titles(&h.app), vec!["alpha.txt", "beta.txt", "gamma.txt"]);

    // 2) Drag inactive beta.txt past right edge of gamma.txt -> [alpha, gamma, beta],
    //    preserving active_tab_id (alpha.txt).
    let beta_rect = h.get(Role::Button, "beta.txt").rect();
    let gamma_rect = h.get(Role::Button, "gamma.txt").rect();
    let from = (beta_rect.x + beta_rect.w * 0.5, beta_rect.y + beta_rect.h * 0.5);
    let to = (gamma_rect.x + gamma_rect.w + 18.0, gamma_rect.y + gamma_rect.h * 0.5);

    h.press_at(from);
    let mid_out = h.move_to(to);
    assert_eq!(
        mid_out.cursor,
        CursorIcon::Grabbing,
        "dragging tab past 6px threshold must show Grabbing cursor"
    );
    h.release_at(to);
    h.frame();

    assert_eq!(
        tab_titles(&h.app),
        vec!["alpha.txt", "gamma.txt", "beta.txt"],
        "dragging beta.txt past gamma.txt must move it to the end"
    );
    assert_eq!(
        h.app.active_tab_id,
        Some(alpha_id),
        "reordering an inactive tab must preserve active_tab_id"
    );

    // 3) Drag beta.txt back before alpha.txt -> [beta, alpha, gamma], active still alpha.txt.
    let beta_rect2 = h.get(Role::Button, "beta.txt").rect();
    let alpha_rect2 = h.get(Role::Button, "alpha.txt").rect();
    let from2 = (
        beta_rect2.x + beta_rect2.w * 0.5,
        beta_rect2.y + beta_rect2.h * 0.5,
    );
    let to2 = (alpha_rect2.x + 2.0, alpha_rect2.y + alpha_rect2.h * 0.5);
    h.drag_at(from2, to2);
    h.frame();

    assert_eq!(
        tab_titles(&h.app),
        vec!["beta.txt", "alpha.txt", "gamma.txt"]
    );
    assert_eq!(h.app.active_tab_id, Some(alpha_id));

    // 4) Escape cancels an in-progress drag without reordering.
    let gamma_rect3 = h.get(Role::Button, "gamma.txt").rect();
    let beta_rect3 = h.get(Role::Button, "beta.txt").rect();
    h.press_at((
        gamma_rect3.x + gamma_rect3.w * 0.5,
        gamma_rect3.y + gamma_rect3.h * 0.5,
    ));
    h.move_to((beta_rect3.x + 2.0, beta_rect3.y + beta_rect3.h * 0.5));
    h.key(Key::Escape);
    h.release_at((beta_rect3.x + 2.0, beta_rect3.y + beta_rect3.h * 0.5));
    h.frame();
    assert_eq!(
        tab_titles(&h.app),
        vec!["beta.txt", "alpha.txt", "gamma.txt"],
        "Escape must cancel tab drag without reordering"
    );

    // 5) Right-click context menu & active tab close button (`关闭标签页 <name>`) stay intact.
    h.secondary_click(Role::Button, "alpha.txt");
    assert!(h.find(Role::MenuItem, "固定标签页").is_some());
    h.key(Key::Escape);
    h.frame();

    assert!(h.find(Role::Button, "关闭标签页 alpha.txt").is_some());
    h.click(Role::Button, "关闭标签页 alpha.txt");
    h.frame();
    assert_eq!(tab_titles(&h.app), vec!["beta.txt", "gamma.txt"]);
}

#[test]
fn tab_drag_reorder_respects_pinned_and_unpinned_group_boundaries() {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["p1.txt", "p2.txt", "u1.txt", "u2.txt"] {
        fs::write(dir.path().join(name), name).expect("write file");
    }

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.tabs.clear();
    h.app.active_tab_id = None;
    for name in ["p1.txt", "p2.txt", "u1.txt", "u2.txt"] {
        h.app.open_path(dir.path().join(name));
    }
    let p1_id = h.app.tabs[0].id;
    let p2_id = h.app.tabs[1].id;
    h.app.toggle_pin_tab(p1_id);
    h.app.toggle_pin_tab(p2_id);
    h.frame();

    assert_eq!(tab_titles(&h.app), vec!["p1.txt", "p2.txt", "u1.txt", "u2.txt"]);
    assert!(h.app.tabs[0].pinned && h.app.tabs[1].pinned);
    assert!(!h.app.tabs[2].pinned && !h.app.tabs[3].pinned);

    // 1) Drag pinned p1.txt far right past unpinned u2.txt -> clamps inside pinned group:
    //    becomes [p2, p1, u1, u2], never crossing into unpinned tabs.
    let p1_rect = h.get(Role::Button, "p1.txt").rect();
    let u2_rect = h.get(Role::Button, "u2.txt").rect();
    h.drag_at(
        (p1_rect.x + p1_rect.w * 0.5, p1_rect.y + p1_rect.h * 0.5),
        (u2_rect.x + u2_rect.w + 20.0, u2_rect.y + u2_rect.h * 0.5),
    );
    h.frame();
    assert_eq!(
        tab_titles(&h.app),
        vec!["p2.txt", "p1.txt", "u1.txt", "u2.txt"],
        "pinned tab dragged over unpinned tabs must stay within pinned group"
    );
    assert!(h.app.tabs[0].pinned && h.app.tabs[1].pinned);
    assert!(!h.app.tabs[2].pinned && !h.app.tabs[3].pinned);

    // 2) Drag unpinned u2.txt far left before pinned p2.txt -> clamps inside unpinned group:
    //    becomes [p2, p1, u2, u1], never crossing into pinned tabs.
    let u2_rect2 = h.get(Role::Button, "u2.txt").rect();
    let p2_rect2 = h.get(Role::Button, "p2.txt").rect();
    h.drag_at(
        (u2_rect2.x + u2_rect2.w * 0.5, u2_rect2.y + u2_rect2.h * 0.5),
        (p2_rect2.x + 2.0, p2_rect2.y + p2_rect2.h * 0.5),
    );
    h.frame();
    assert_eq!(
        tab_titles(&h.app),
        vec!["p2.txt", "p1.txt", "u2.txt", "u1.txt"],
        "unpinned tab dragged over pinned tabs must stay within unpinned group"
    );
    assert!(h.app.tabs[0].pinned && h.app.tabs[1].pinned);
    assert!(!h.app.tabs[2].pinned && !h.app.tabs[3].pinned);

    // 3) Unpin button aria_label still works cleanly.
    h.click(Role::Button, "取消固定标签页 p1.txt");
    h.frame();
    assert!(h.app.tabs[0].pinned);
    assert!(!h.app.tabs[1].pinned);
}

#[test]
fn sidebar_and_ai_panel_mutual_clamping_preserves_320px_center_at_960px() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new()
            .size(960, 720)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Widen left sidebar to 450px, then open right AI panel (default 340px).
    h.app.sidebar_visible = true;
    h.app.sidebar_width = 450.0;
    h.app.ai_panel_width = 340.0;
    let toggle_before = h.get(Role::Button, "折叠侧栏").rect();

    h.app.ai_panel_visible = true;
    h.advance(Duration::from_millis(260));

    let sb_splitter = h.get(Role::Splitter, "侧栏宽度分隔条").rect();
    let ai_splitter = h.get(Role::Splitter, "AI 面板宽度分隔条").rect();
    let center_w = ai_splitter.x - (sb_splitter.x + sb_splitter.w);
    assert!(
        center_w >= 319.5,
        "center workspace width ({center_w:.1}px) must stay >= 320px when sidebar (450) + AI (340) are both open at 960px"
    );

    // Non-mutating display clamp: saved user preferences stay intact!
    assert_eq!(h.app.sidebar_width, 450.0);
    assert_eq!(h.app.ai_panel_width, 340.0);

    // Top-left sidebar toggle pin invariant (<1px) remains intact.
    let toggle_after = h.get(Role::Button, "折叠侧栏").rect();
    assert!((toggle_after.x - toggle_before.x).abs() < 1.0);
    assert!((toggle_after.y - toggle_before.y).abs() < 1.0);
    h.click(Role::Button, "折叠侧栏");
    h.advance(Duration::from_millis(260));
    let toggle_collapsed = h.get(Role::Button, "展开侧栏").rect();
    assert!((toggle_collapsed.x - toggle_before.x).abs() < 1.0);
    assert!((toggle_collapsed.y - toggle_before.y).abs() < 1.0);
}

#[test]
fn narrow_status_bar_and_restricted_banner_keep_actions_accessible_at_800px() {
    let dir = tempfile::tempdir().expect("tempdir");
    let rs_path = dir.path().join("src_main.rs");
    fs::write(&rs_path, "fn main() {\n    println!(\"hello\");\n}\n").expect("write rs");

    let mut h = Harness::with(
        Setup::new()
            .size(800, 600)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.workspace_trusted = false;
    h.app.proxy.running = true;
    h.app.proxy.bound_addr = Some("127.0.0.1:8080".to_owned());
    h.app.proxy.intercept_enabled = true;
    h.app.history.total_count = 123;
    h.app.open_path(rs_path);
    h.app.ai_panel_visible = true;
    h.app.sidebar_visible = true;
    h.app.push_notice_item(
        None,
        None,
        None,
        "测试插件".to_owned(),
        "高危告警".to_owned(),
        "详情".to_owned(),
        NoticeTone::Danger,
        None,
        None,
        Vec::new(),
        None,
        false,
        None,
        true,
    );
    h.advance(Duration::from_millis(260));

    // Secondary editor metrics are hidden below 980px to protect status-bar actions.
    assert!(h.find(Role::Label, "UTF-8").is_none());
    assert!(h.find(Role::Label, "空格: 2").is_none());

    // Key footer controls stay visible and strictly inside the 800x600 viewport.
    for aria in ["导出 CA 证书", "切换底部终端", "切换 AI 面板", "设置", "通知中心"] {
        let rect = h.get(Role::Button, aria).rect();
        assert!(
            rect.x >= 0.0 && rect.x + rect.w <= 800.0,
            "status bar button {aria:?} overflows 800px window: {rect:?}"
        );
        assert!(
            rect.y >= 574.0 && rect.y + rect.h <= 600.0,
            "status bar button {aria:?} clips footer vertically: {rect:?}"
        );
    }

    // Restricted workspace banner's trust button stays inside the center card even when narrow.
    let ai_splitter = h.get(Role::Splitter, "AI 面板宽度分隔条").rect();
    let trust_btn = h.get(Role::Button, "横幅信任当前工作区").rect();
    assert!(
        trust_btn.x + trust_btn.w <= ai_splitter.x + 1.0,
        "restricted banner trust button {trust_btn:?} must not overflow center pane (ai_splitter.x={})",
        ai_splitter.x
    );
}

#[test]
fn notice_center_clamps_height_on_short_window_and_truncates_long_source_label() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new()
            .size(800, 360)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    let long_source = "extremely_long_enterprise_security_scanner_plugin_display_name_without_breaks";
    let long_title = "发现异常高频接口响应与敏感头信息泄漏需要人工复核确认的告警标题";
    for i in 0..10 {
        h.app.push_notice_item(
            None,
            None,
            None,
            format!("{long_source}_{i}"),
            format!("{long_title} #{i}"),
            "通知详情内容".to_owned(),
            NoticeTone::Warning,
            None,
            None,
            Vec::new(),
            None,
            false,
            None,
            true,
        );
    }
    let newest_id = h.app.notices.items.front().expect("newest notice").id;
    h.frame();

    // 1) Floating popup close button must stay inside 800px viewport despite long source_label.
    let popup_close = h.get(Role::Button, &format!("关闭通知弹窗 {newest_id}")).rect();
    assert!(
        popup_close.x + popup_close.w <= 800.0,
        "popup close button clipped past right edge: {popup_close:?}"
    );

    // 2) Open Notice Center panel on a short 360px window -> top header must stay visible (y >= 0).
    h.click(Role::Button, "通知中心");
    h.frame();
    let header_close = h.get(Role::Button, "关闭通知中心").rect();
    assert!(
        header_close.y >= 0.0,
        "Notice Center header clipped above top of 360px window: {header_close:?}"
    );
    let item_remove = h.get(Role::Button, &format!("移除通知 {newest_id}")).rect();
    assert!(
        item_remove.x + item_remove.w <= 800.0,
        "Notice Center row remove button clipped past right edge: {item_remove:?}"
    );
}

#[test]
fn quick_open_clamps_rows_on_short_window_and_keeps_long_entries_within_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let deep_dir = dir
        .path()
        .join("packages/very_deep_enterprise_module/sub_module_alpha/controllers");
    fs::create_dir_all(&deep_dir).expect("mkdir deep");
    let long_file = "super_long_controller_service_handler_name_for_quick_open_truncation.rs";
    fs::write(deep_dir.join(long_file), "fn main() {}\n").expect("write deep file");
    for i in 0..16 {
        fs::write(dir.path().join(format!("item_{i:02}.txt")), "x").expect("write item");
    }

    let mut h = Harness::with(
        Setup::new()
            .size(800, 320)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_quick_open();
    h.frame();

    // Every rendered Quick Open entry button must fit inside the 320px tall window.
    let open_buttons: Vec<_> = h
        .all(Role::Button)
        .into_iter()
        .filter(|el| el.name().is_some_and(|n| n.starts_with("打开 ")))
        .collect();
    assert!(
        !open_buttons.is_empty(),
        "Quick Open should render visible entries"
    );
    for btn in &open_buttons {
        let r = btn.rect();
        assert!(
            r.y + r.h <= 320.0,
            "Quick Open row {:?} overflows short 320px window: {r:?}",
            btn.name()
        );
    }

    // Filter to the deeply nested long file and verify row stays within card bounds.
    h.app.quick_open.query = "super_long_controller".to_owned();
    h.frame();
    let long_row = h
        .get(Role::Button, &format!("打开 {long_file}"))
        .rect();
    assert!(
        long_row.x >= 0.0 && long_row.x + long_row.w <= 800.0,
        "Quick Open long row overflows viewport: {long_row:?}"
    );
}

#[test]
fn rich_preview_zoomed_image_and_sqlite_narrow_header_stay_in_bounds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let png_path = dir.path().join("wide_banner.png");
    fs::write(&png_path, encode_solid_png(640, 240)).expect("write png");

    // Create a valid SQLite DB in a deeply nested directory using floatsuite-core's HistoryStore.
    let nested_db_dir = dir
        .path()
        .join("very_long_nested_directory_segment/sub_folder_for_database_files");
    fs::create_dir_all(&nested_db_dir).expect("mkdir nested db");
    let db_path = nested_db_dir.join("audit_findings.db");
    {
        let _store =
            floatsuite_core::storage::HistoryStore::open(&db_path).expect("create sqlite db");
    }

    let mut h = Harness::with(
        Setup::new()
            .size(900, 640)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Open wide PNG with both sidebar & AI panel visible (narrow ~360px center pane) and zoom
    //    to 200% inside both-axes scroll container -> wrapped header keeps open button in bounds.
    h.app.ai_panel_visible = true;
    h.app.open_path(png_path);
    h.advance(Duration::from_millis(260));
    h.click(Role::Button, "图片缩放 200%");
    h.frame();
    let ai_splitter_img = h.get(Role::Splitter, "AI 面板宽度分隔条").rect();
    let open_default_btn = h.get(Role::Button, "使用系统默认程序打开").rect();
    assert!(
        open_default_btn.x + open_default_btn.w <= ai_splitter_img.x + 1.0,
        "Rich preview wrapped header open button {open_default_btn:?} must not clip past narrow center pane (ai_splitter.x={})",
        ai_splitter_img.x
    );

    // 2) Open deeply nested SQLite DB with both sidebar & AI panel visible (narrow center pane).
    h.app.open_path(db_path);
    h.advance(Duration::from_millis(260));
    h.app.poll_backend();
    h.frame();

    let ai_splitter = h.get(Role::Splitter, "AI 面板宽度分隔条").rect();
    let refresh_btn = h.get(Role::Button, "刷新 SQLite 预览").rect();
    assert!(
        refresh_btn.x + refresh_btn.w <= ai_splitter.x + 1.0,
        "SQLite header refresh button {refresh_btn:?} must not clip past narrow center pane (ai_splitter.x={})",
        ai_splitter.x
    );
    let schema_btn = h.get(Role::Button, "SQLite 结构视图").rect();
    assert!(
        schema_btn.x + schema_btn.w <= ai_splitter.x + 1.0,
        "SQLite schema toggle {schema_btn:?} must stay in bounds"
    );
    h.click(Role::Button, "SQLite 结构视图");
    h.frame();
    if let Some(copy_ddl) = h.find(Role::Button, "复制建表 DDL") {
        let ddl_rect = copy_ddl.rect();
        assert!(
            ddl_rect.x + ddl_rect.w <= ai_splitter.x + 1.0,
            "SQLite schema DDL copy button {ddl_rect:?} must stay inside narrow pane"
        );
    }
}
