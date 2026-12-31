//! End-to-end `cpui-test::Harness` behavioral tests for the FloatSuite Plugin Store UI.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::{FloatSuiteApp, PluginsTabView};
use floatsuite_plugin::{
    InstalledPluginProvenance, REGISTRY_SCHEMA_VERSION, RegistryIndex, RegistryIndexEntry,
    RegistryPluginEntry, install_verified_plugin_atomic,
};

fn pump_until(
    h: &mut Harness<FloatSuiteApp>,
    timeout: Duration,
    mut pred: impl FnMut(&FloatSuiteApp) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        h.app.poll_backend();
        h.frame();
        if pred(&h.app) {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn spawn_one_shot_json_server(body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local mock registry");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let Ok(mut stream) = stream else { break };
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://{addr}/index.json")
}

#[test]
fn plugin_store_tab_fetches_index_filters_detects_updates_validates_github_url_and_uninstalls() {
    let ws_dir = tempfile::tempdir().expect("temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();

    // Pre-install an older version of `jwt-auditor` in global plugins dir with provenance
    let staging = tempfile::tempdir().expect("staging");
    fs::write(
        staging.path().join("package.json"),
        r#"{"name":"jwt-auditor","version":"1.0.0","main":"./index.js","floatsuite":{"id":"jwt-auditor","displayName":"JWT Auditor"}}"#,
    )
    .unwrap();
    fs::write(
        staging.path().join("index.js"),
        r#"export const manifest = { id: "jwt-auditor", version: "1.0.0" }; export function render() { return floatsuite.ui.page("JWT", [floatsuite.ui.text("ok")]); }"#,
    )
    .unwrap();
    let old_prov = InstalledPluginProvenance {
        source: "registry".to_owned(),
        id: "jwt-auditor".to_owned(),
        repo: "acme/floatsuite-jwt-auditor".to_owned(),
        commit: "1111111111111111111111111111111111111111".to_owned(),
        version: "1.0.0".to_owned(),
        sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        subdir: String::new(),
        homepage: "https://github.com/acme/floatsuite-jwt-auditor".to_owned(),
        installed_at_ms: 1_767_141_900_000,
    };
    let installed_path =
        install_verified_plugin_atomic(staging.path(), &h.app.global_dir.plugins_dir(), &old_prov)
            .expect("seed installed plugin");
    assert!(installed_path.is_dir());

    // Serve a live mock registry `index.json` with 2 verified plugins (one has an update!)
    let mock_index = RegistryIndex {
        schema_version: REGISTRY_SCHEMA_VERSION,
        generated_at: "2026-12-31T00:00:00Z".to_owned(),
        plugins: vec![
            RegistryIndexEntry {
                entry: RegistryPluginEntry {
                    id: "jwt-auditor".to_owned(),
                    repo: "acme/floatsuite-jwt-auditor".to_owned(),
                    commit: "2222222222222222222222222222222222222222".to_owned(),
                    version: "2.0.0".to_owned(),
                    display_name: "JWT Auditor".to_owned(),
                    description: "Inspect and audit JWT tokens in live traffic.".to_owned(),
                    author: "acme".to_owned(),
                    homepage: "https://github.com/acme/floatsuite-jwt-auditor".to_owned(),
                    license: "MIT".to_owned(),
                    categories: vec!["auth".to_owned(), "security".to_owned()],
                    min_sdk_version: "2.8".to_owned(),
                    subdir: String::new(),
                },
                sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_owned(),
                capabilities: vec!["ui".to_owned(), "proxy".to_owned()],
                verified_at: "2026-12-31T00:00:00Z".to_owned(),
            },
            RegistryIndexEntry {
                entry: RegistryPluginEntry {
                    id: "graphql-explorer".to_owned(),
                    repo: "acme/floatsuite-graphql-explorer".to_owned(),
                    commit: "3333333333333333333333333333333333333333".to_owned(),
                    version: "0.4.0".to_owned(),
                    display_name: "GraphQL Explorer".to_owned(),
                    description: "Introspect GraphQL schemas and build queries.".to_owned(),
                    author: "acme".to_owned(),
                    homepage: "https://github.com/acme/floatsuite-graphql-explorer".to_owned(),
                    license: "MIT".to_owned(),
                    categories: vec!["api".to_owned()],
                    min_sdk_version: "2.8".to_owned(),
                    subdir: String::new(),
                },
                sha256: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                    .to_owned(),
                capabilities: vec!["ui".to_owned(), "http".to_owned()],
                verified_at: "2026-12-31T00:00:00Z".to_owned(),
            },
        ],
    };
    let mock_url = spawn_one_shot_json_server(serde_json::to_string(&mock_index).unwrap());
    h.app.global_dir.config.plugin_registry_url = mock_url;

    // 1) Open Plugins tab and click "切换到插件商店"
    h.app.open_plugins_tab();
    h.frame();
    assert_eq!(h.app.plugins.store.view, PluginsTabView::Installed);
    h.click(Role::Button, "切换到插件商店");
    pump_until(&mut h, Duration::from_secs(5), |app| {
        app.plugins.store.index.is_some() && !app.plugins.store.loading
    });
    h.frame();

    assert_eq!(h.app.plugins.store.view, PluginsTabView::Store);
    assert_eq!(h.app.store_updates_available_count(), 1);
    assert!(h.find(Role::Button, "更新插件 jwt-auditor").is_some());
    assert!(h.find(Role::Button, "安装插件 graphql-explorer").is_some());

    // 2) Filter by category "api" -> only graphql-explorer remains visible
    h.click(Role::Button, "筛选分类 api");
    h.frame();
    assert!(h.find(Role::Button, "安装插件 graphql-explorer").is_some());
    assert!(h.find(Role::Button, "更新插件 jwt-auditor").is_none());

    // Reset filter to "全部" and search by keyword
    h.click(Role::Button, "筛选分类 全部");
    h.frame();
    h.click(Role::TextInput, "搜索商店插件");
    h.type_text("jwt");
    h.frame();
    assert!(h.find(Role::Button, "更新插件 jwt-auditor").is_some());
    assert!(h.find(Role::Button, "安装插件 graphql-explorer").is_none());

    // 3) Open "从 GitHub 仓库安装插件" dialog & verify non-GitHub URL is rejected cleanly
    h.click(Role::Button, "从 GitHub 仓库安装插件");
    h.frame();
    assert!(h.app.plugins.store.github_dialog_open);
    h.click(Role::TextInput, "GitHub 插件仓库地址");
    h.type_text("https://evil.example.com/not-github/plugin");
    h.click(Role::Button, "确认从 GitHub 校验并安装插件");
    h.frame();
    assert!(
        h.app
            .plugins
            .store
            .github_error
            .as_deref()
            .is_some_and(|e| e.contains("GitHub"))
    );
    h.click(Role::Button, "取消");
    h.frame();
    assert!(!h.app.plugins.store.github_dialog_open);

    // 4) Uninstall `jwt-auditor` from Store UI and confirm directory & provenance are removed
    h.click(Role::Button, "卸载插件 jwt-auditor");
    pump_until(&mut h, Duration::from_secs(5), |app| {
        app.plugins.store.busy_key.is_none()
            && !app
                .plugins
                .store
                .installed_provenance
                .contains_key("jwt-auditor")
    });
    h.frame();
    assert!(!installed_path.exists());
    assert_eq!(h.app.store_updates_available_count(), 0);
}
