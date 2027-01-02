//! Unified browser engine runtime for FloatSuite:
//! - Cross-platform discovery & isolated proxy-wired launching of system GUI browsers
//!   (Chrome, Edge, Brave, Chromium, Arc, Vivaldi, Opera, or custom path)
//! - On-demand download, version probing, uninstallation, and headless dynamic rendering
//!   via **Moli** (`https://github.com/lexmount/moli`) without bundling it in FloatSuite releases.

use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use flate2::read::{DeflateDecoder, GzDecoder};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::http_wire::{
    MAX_CHUNK_SIZE_LINE_BYTES, MAX_HEADER_BYTES, chunk_size_line_too_large,
    consume_chunk_terminator, parse_chunk_size, read_line_crlf_capped,
};
use crate::proxy_rules::{ProxyRuntimeRules, UpstreamProxyKind};
use crate::repeater::build_tls_client_config;
use crate::upstream::{
    connect_direct_with_overrides, connect_via_http_proxy_direct, connect_via_socks5_direct,
    format_proxy_authorization_basic,
};

pub const DEFAULT_MOLI_RELEASE_BASE_URL: &str =
    "https://github.com/lexmount/moli/releases/latest/download";

static PROFILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_moli_release_base_url() -> String {
    DEFAULT_MOLI_RELEASE_BASE_URL.to_owned()
}

/// Persistent browser settings stored in `~/.floatsuite/config/browser.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserFileConfig {
    /// Preferred GUI browser ID (e.g. `"chrome"`, `"edge"`, `"brave"`, `"chromium"`, `"custom"`,
    /// or `""` to auto-select the first detected browser).
    pub preferred_browser: String,
    /// Optional explicit executable path for a user-supplied Chromium-based GUI browser.
    pub custom_browser_path: String,
    /// Optional explicit executable path for Moli (empty = auto-detect `~/.floatsuite/bin/moli`
    /// -> `~/.local/bin/moli` -> `PATH`).
    pub moli_path: String,
    /// Release base URL used when downloading Moli on demand (supports custom mirrors).
    #[serde(default = "default_moli_release_base_url")]
    pub moli_release_base_url: String,
}

impl Default for BrowserFileConfig {
    fn default() -> Self {
        Self {
            preferred_browser: String::new(),
            custom_browser_path: String::new(),
            moli_path: String::new(),
            moli_release_base_url: default_moli_release_base_url(),
        }
    }
}

/// Kind of browser backend discovered on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserKind {
    Moli,
    Chromium,
}

/// One detected browser binary available for GUI launching or headless rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedBrowser {
    pub id: String,
    pub name: String,
    pub kind: BrowserKind,
    pub path: PathBuf,
    pub version: Option<String>,
    pub supports_gui: bool,
    pub supports_headless: bool,
    /// `true` when installed inside FloatSuite's managed `~/.floatsuite/bin/` directory.
    pub managed: bool,
}

/// Returns the managed Moli binary path inside `<global_root>/bin/`.
pub fn managed_moli_path(global_root: &Path) -> PathBuf {
    let bin_name = if cfg!(windows) { "moli.exe" } else { "moli" };
    global_root.join("bin").join(bin_name)
}

/// Returns the official upstream GitHub release archive filename for the current OS & CPU arch.
pub fn moli_platform_archive_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("moli-x86_64-unknown-linux-gnu.tar.gz"),
        ("linux", "aarch64") => Some("moli-aarch64-unknown-linux-gnu.tar.gz"),
        ("macos", "x86_64") => Some("moli-x86_64-apple-darwin.tar.gz"),
        ("macos", "aarch64") => Some("moli-aarch64-apple-darwin.tar.gz"),
        ("windows", "x86_64") => Some("moli-x86_64-pc-windows-msvc.zip"),
        ("windows", "aarch64") => Some("moli-aarch64-pc-windows-msvc.zip"),
        _ => None,
    }
}

/// Returns `true` if `path` exists as a regular file (and is executable on Unix).
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
            #[cfg(windows)]
            if !name.to_ascii_lowercase().ends_with(".exe") {
                let with_exe = dir.join(format!("{name}.exe"));
                if is_executable_file(&with_exe) {
                    return Some(with_exe);
                }
            }
        }
    }
    None
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Probes `moli --version` with a short bounded timeout (2.5 s) so broken binaries never hang.
pub fn probe_moli_version(path: &Path) -> Option<String> {
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return None;
            }
            let mut out = String::new();
            if let Some(mut stdout) = child.stdout.take() {
                let _ = stdout.read_to_string(&mut out);
            }
            let line = out.lines().next().unwrap_or("").trim().to_owned();
            return (!line.is_empty()).then_some(line);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Resolves the best available Moli binary path (custom -> managed `~/.floatsuite/bin/moli` ->
/// Moli default installer location -> `PATH`).
pub fn resolve_moli_binary(cfg: &BrowserFileConfig, global_root: &Path) -> Option<(PathBuf, bool)> {
    let custom = cfg.moli_path.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if is_executable_file(&p) {
            let managed = p == managed_moli_path(global_root);
            return Some((p, managed));
        }
    }
    let managed_path = managed_moli_path(global_root);
    if is_executable_file(&managed_path) {
        return Some((managed_path, true));
    }
    #[cfg(not(windows))]
    if let Some(home) = home_dir() {
        let local_bin = home.join(".local/bin/moli");
        if is_executable_file(&local_bin) {
            return Some((local_bin, false));
        }
    }
    #[cfg(windows)]
    if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
        let default_win = PathBuf::from(local_app).join("Moli").join("bin").join("moli.exe");
        if is_executable_file(&default_win) {
            return Some((default_win, false));
        }
    }
    find_in_path(&["moli"]).map(|p| (p, false))
}

/// Discovers Moli (if installed) and all available Chromium-based GUI browsers on this host.
pub fn detect_installed_browsers(
    cfg: &BrowserFileConfig,
    global_root: &Path,
) -> Vec<DetectedBrowser> {
    let mut out = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    if let Some((moli_path, managed)) = resolve_moli_binary(cfg, global_root) {
        let canon = fs::canonicalize(&moli_path).unwrap_or_else(|_| moli_path.clone());
        seen_paths.insert(canon);
        let version = probe_moli_version(&moli_path);
        out.push(DetectedBrowser {
            id: "moli".to_owned(),
            name: "Moli 无头引擎".to_owned(),
            kind: BrowserKind::Moli,
            path: moli_path,
            version,
            supports_gui: false,
            supports_headless: true,
            managed,
        });
    }

    let mut push_gui = |id: &str, name: &str, path: PathBuf| {
        if !is_executable_file(&path) {
            return;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen_paths.insert(canon) {
            return;
        }
        out.push(DetectedBrowser {
            id: id.to_owned(),
            name: name.to_owned(),
            kind: BrowserKind::Chromium,
            path,
            version: None,
            supports_gui: true,
            supports_headless: true,
            managed: false,
        });
    };

    let custom_gui = cfg.custom_browser_path.trim();
    if !custom_gui.is_empty() {
        let p = PathBuf::from(custom_gui);
        let custom_name = p
            .file_stem()
            .map(|s| format!("自定义浏览器 ({})", s.to_string_lossy()))
            .unwrap_or_else(|| "自定义浏览器".to_owned());
        push_gui("custom", &custom_name, p);
    }

    #[cfg(target_os = "macos")]
    {
        let mut app_roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = home_dir() {
            app_roots.push(home.join("Applications"));
        }
        let mac_candidates: &[(&str, &str, &str)] = &[
            ("chrome", "Google Chrome", "Google Chrome.app/Contents/MacOS/Google Chrome"),
            ("chrome_canary", "Google Chrome Canary", "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary"),
            ("edge", "Microsoft Edge", "Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            ("brave", "Brave Browser", "Brave Browser.app/Contents/MacOS/Brave Browser"),
            ("arc", "Arc", "Arc.app/Contents/MacOS/Arc"),
            ("chromium", "Chromium", "Chromium.app/Contents/MacOS/Chromium"),
            ("vivaldi", "Vivaldi", "Vivaldi.app/Contents/MacOS/Vivaldi"),
            ("opera", "Opera", "Opera.app/Contents/MacOS/Opera"),
        ];
        for (id, name, rel) in mac_candidates {
            for root in &app_roots {
                let p = root.join(rel);
                if p.exists() {
                    push_gui(id, name, p);
                    break;
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let linux_candidates: &[(&str, &str, &[&str])] = &[
            ("chrome", "Google Chrome", &["google-chrome-stable", "google-chrome"]),
            ("chromium", "Chromium", &["chromium", "chromium-browser"]),
            ("edge", "Microsoft Edge", &["microsoft-edge-stable", "microsoft-edge"]),
            ("brave", "Brave Browser", &["brave-browser", "brave-browser-stable", "brave"]),
            ("vivaldi", "Vivaldi", &["vivaldi", "vivaldi-stable"]),
            ("opera", "Opera", &["opera"]),
        ];
        let extra_dirs = [
            "/usr/bin",
            "/usr/local/bin",
            "/snap/bin",
            "/opt/google/chrome",
            "/opt/microsoft/msedge",
            "/opt/brave.com/brave",
        ];
        for (id, name, bins) in linux_candidates {
            if let Some(found) = find_in_path(bins) {
                push_gui(id, name, found);
                continue;
            }
            'outer: for dir in extra_dirs {
                for bin in *bins {
                    let p = Path::new(dir).join(bin);
                    if is_executable_file(&p) {
                        push_gui(id, name, p);
                        break 'outer;
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut roots = Vec::new();
        for key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Some(v) = std::env::var_os(key) {
                roots.push(PathBuf::from(v));
            }
        }
        let win_candidates: &[(&str, &str, &str)] = &[
            ("chrome", "Google Chrome", r"Google\Chrome\Application\chrome.exe"),
            ("edge", "Microsoft Edge", r"Microsoft\Edge\Application\msedge.exe"),
            ("brave", "Brave Browser", r"BraveSoftware\Brave-Browser\Application\brave.exe"),
            ("chromium", "Chromium", r"Chromium\Application\chrome.exe"),
            ("vivaldi", "Vivaldi", r"Vivaldi\Application\vivaldi.exe"),
        ];
        for (id, name, rel) in win_candidates {
            for root in &roots {
                let p = root.join(rel);
                if p.exists() {
                    push_gui(id, name, p);
                    break;
                }
            }
        }
    }

    out
}

/// Selects the GUI browser to launch based on explicit request (`id`, `name`, or path),
/// user's `preferred_browser`, or the first detected GUI browser.
pub fn pick_gui_browser<'a>(
    browsers: &'a [DetectedBrowser],
    requested: Option<&str>,
    preferred_id: &str,
) -> Option<&'a DetectedBrowser> {
    let gui_list: Vec<&DetectedBrowser> = browsers.iter().filter(|b| b.supports_gui).collect();
    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty())
        && let Some(hit) = gui_list.iter().copied().find(|b| {
            b.id.eq_ignore_ascii_case(req)
                || b.name.eq_ignore_ascii_case(req)
                || b.path.to_string_lossy().eq_ignore_ascii_case(req)
        })
    {
        return Some(hit);
    }
    let pref = preferred_id.trim();
    if !pref.is_empty()
        && let Some(hit) = gui_list
            .iter()
            .copied()
            .find(|b| b.id.eq_ignore_ascii_case(pref) || b.name.eq_ignore_ascii_case(pref))
    {
        return Some(hit);
    }
    gui_list.into_iter().next()
}

/// Normalizes a FloatSuite proxy listen address (`0.0.0.0:8080` -> `http://127.0.0.1:8080`).
pub fn normalize_proxy_url_for_browser(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (scheme, rest) = if let Some((s, r)) = trimmed.split_once("://") {
        (s, r)
    } else {
        ("http", trimmed)
    };
    let normalized = if let Some(port) = rest.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{port}")
    } else if let Some(port) = rest.strip_prefix("[::]:") {
        format!("[::1]:{port}")
    } else if let Some(port) = rest.strip_prefix(":::") {
        format!("[::1]:{port}")
    } else {
        rest.to_owned()
    };
    Some(format!("{scheme}://{normalized}"))
}

/// Options for launching a visible system Chromium-based browser wired to FloatSuite's proxy.
#[derive(Debug, Clone, Default)]
pub struct GuiBrowserLaunchOptions {
    pub url: Option<String>,
    pub proxy_addr: Option<String>,
    pub ignore_cert_errors: bool,
    pub remote_debugging_port: Option<u16>,
    /// When `true` and `remote_debugging_port` is `None`, automatically allocates a free
    /// `127.0.0.1` loopback port so `console.browser` / AI Agent / plugins can attach via CDP.
    pub auto_cdp: bool,
}

/// Metadata about a newly spawned GUI browser window.
#[derive(Debug, Clone)]
pub struct GuiBrowserLaunchInfo {
    pub browser_id: String,
    pub browser_name: String,
    pub browser_path: PathBuf,
    pub profile_dir: PathBuf,
    pub proxy_url: Option<String>,
    pub cdp_http_url: Option<String>,
    pub pid: u32,
}

/// Builds Chromium CLI arguments for an isolated, proxy-wired GUI browser session.
pub fn build_chromium_launch_args(
    profile_dir: &Path,
    opts: &GuiBrowserLaunchOptions,
) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-background-networking".to_owned(),
        "--disable-sync".to_owned(),
        "--disable-component-update".to_owned(),
    ];
    let proxy_url = opts
        .proxy_addr
        .as_deref()
        .and_then(normalize_proxy_url_for_browser);
    if let Some(ref p) = proxy_url {
        args.push(format!("--proxy-server={p}"));
        // Ensure localhost/127.0.0.1 targets can also be captured when needed.
        args.push("--proxy-bypass-list=<-loopback>".to_owned());
    }
    if opts.ignore_cert_errors || proxy_url.is_some() {
        args.push("--ignore-certificate-errors".to_owned());
    }
    if let Some(port) = opts.remote_debugging_port
        && port > 0
    {
        args.push("--remote-debugging-address=127.0.0.1".to_owned());
        args.push(format!("--remote-debugging-port={port}"));
        args.push("--remote-allow-origins=*".to_owned());
    }
    let url = opts
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("about:blank");
    args.push(url.to_owned());
    args
}

/// Spawns a detached GUI browser window using a clean temporary profile pre-configured with
/// FloatSuite's proxy and TLS settings.
pub fn launch_gui_browser(
    browser: &DetectedBrowser,
    opts: &GuiBrowserLaunchOptions,
) -> Result<GuiBrowserLaunchInfo, String> {
    if !browser.supports_gui {
        return Err(format!(
            "'{}' 是无头浏览器引擎，不支持直接打开图形界面窗口",
            browser.name
        ));
    }
    if !browser.path.exists() {
        return Err(format!("浏览器可执行文件不存在: {}", browser.path.display()));
    }
    let seq = PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let profile_dir = std::env::temp_dir().join(format!(
        "floatsuite-browser-{}-{}-{seq}",
        browser.id,
        std::process::id()
    ));
    fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("创建临时浏览器配置目录失败: {e}"))?;

    let mut effective_opts = opts.clone();
    if effective_opts.remote_debugging_port.is_none() && effective_opts.auto_cdp {
        effective_opts.remote_debugging_port = crate::browser_cdp::pick_free_loopback_port().ok();
    }
    let cdp_http_url = effective_opts
        .remote_debugging_port
        .filter(|&p| p > 0)
        .map(|p| format!("http://127.0.0.1:{p}"));

    let args = build_chromium_launch_args(&profile_dir, &effective_opts);
    let proxy_url = effective_opts
        .proxy_addr
        .as_deref()
        .and_then(normalize_proxy_url_for_browser);

    let child = Command::new(&browser.path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", browser.name))?;

    Ok(GuiBrowserLaunchInfo {
        browser_id: browser.id.clone(),
        browser_name: browser.name.clone(),
        browser_path: browser.path.clone(),
        profile_dir,
        proxy_url,
        cdp_http_url,
        pid: child.id(),
    })
}

/// Request specification for headless dynamic rendering via `moli fetch`.
#[derive(Debug, Clone)]
pub struct MoliFetchRequest {
    pub url: String,
    /// `"markdown"` (default) | `"semantic_tree_text"` | `"semantic_tree"` | `"json"` | `"html"`
    /// | `"screenshot"` | `"screenshot_full"`
    pub format: String,
    /// `"done"` | `"networkidle"` | `"domstable"`
    pub wait: Option<String>,
    pub wait_selector: Option<String>,
    pub eval: Option<String>,
    pub trace_network: bool,
    pub headers: Vec<(String, String)>,
    pub proxy_url: Option<String>,
    pub insecure: bool,
    pub timeout_ms: u64,
    pub delay_ms: Option<u64>,
    pub with_frames: bool,
    pub disable_js: bool,
    pub resources: bool,
}

impl Default for MoliFetchRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            format: "markdown".to_owned(),
            wait: Some("done".to_owned()),
            wait_selector: None,
            eval: None,
            trace_network: false,
            headers: Vec::new(),
            proxy_url: None,
            insecure: false,
            timeout_ms: 30_000,
            delay_ms: None,
            with_frames: false,
            disable_js: false,
            resources: false,
        }
    }
}

/// Normalized output returned from [`run_moli_fetch`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoliFetchResult {
    pub ok: bool,
    pub engine: String,
    pub format: String,
    pub status: Option<u16>,
    pub final_url: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub html: Option<String>,
    pub headers: Vec<(String, String)>,
    pub network: Option<serde_json::Value>,
    pub screenshot_base64: Option<String>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// Builds verified CLI arguments for `moli fetch`.
pub fn build_moli_fetch_args(req: &MoliFetchRequest) -> Result<Vec<String>, String> {
    let url = req.url.trim();
    if url.is_empty() {
        return Err("browser.fetch 需要非空 URL".to_owned());
    }
    let low_url = url.to_ascii_lowercase();
    if !low_url.starts_with("http://") && !low_url.starts_with("https://") {
        return Err(format!("仅支持 http:// 或 https:// URL: {url}"));
    }

    let fmt = req.format.trim().to_ascii_lowercase();
    let effective_fmt = match fmt.as_str() {
        "" | "markdown" | "md" => "markdown",
        "semantic_tree_text" | "semantic" | "tree" => "semantic_tree_text",
        "semantic_tree" => "semantic_tree",
        "json" => "json",
        "html" => "html",
        "screenshot" => "screenshot",
        "screenshot_full" => "screenshot_full",
        other => {
            return Err(format!(
                "不支持的 Moli 输出格式 '{other}'（可选: markdown, semantic_tree_text, json, html, screenshot, screenshot_full）"
            ));
        }
    };

    let mut args = vec!["fetch".to_owned()];
    if matches!(effective_fmt, "screenshot" | "screenshot_full") {
        args.push("--layout".to_owned());
    }
    args.push("--dump".to_owned());
    args.push(effective_fmt.to_owned());

    if req.trace_network && effective_fmt == "json" {
        args.push("--trace-network".to_owned());
    }
    if let Some(wait) = req.wait.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let w = wait.to_ascii_lowercase();
        if matches!(w.as_str(), "done" | "networkidle" | "domstable") {
            args.push("--wait".to_owned());
            args.push(w);
        }
    }
    if let Some(sel) = req
        .wait_selector
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--wait-selector".to_owned());
        args.push(sel.to_owned());
    }
    if let Some(ev) = req.eval.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--eval".to_owned());
        args.push(ev.to_owned());
    }
    let clamped_timeout = req.timeout_ms.clamp(2_000, 180_000);
    args.push("--timeout-ms".to_owned());
    args.push(clamped_timeout.to_string());

    if let Some(d) = req.delay_ms.filter(|&v| v > 0) {
        args.push("--delay-ms".to_owned());
        args.push(d.min(30_000).to_string());
    }
    for (k, v) in &req.headers {
        let kk = k.trim();
        if !kk.is_empty() && !kk.contains('\n') && !v.contains('\n') {
            args.push("-H".to_owned());
            args.push(format!("{kk}: {v}"));
        }
    }
    if let Some(proxy) = req
        .proxy_url
        .as_deref()
        .and_then(normalize_proxy_url_for_browser)
    {
        args.push("--http-proxy".to_owned());
        args.push(proxy);
    }
    if req.insecure {
        args.push("--insecure-disable-tls-host-verification".to_owned());
    }
    if req.with_frames {
        args.push("--with-frames".to_owned());
    }
    if req.disable_js {
        args.push("--disable-js".to_owned());
    }
    if req.resources {
        args.push("--resource".to_owned());
    }
    args.push(url.to_owned());
    Ok(args)
}

/// Runs `moli fetch` as a bounded, cooperatively cancellable child process.
pub fn run_moli_fetch(
    moli_path: &Path,
    req: &MoliFetchRequest,
    cancel: Arc<AtomicBool>,
) -> MoliFetchResult {
    let started = Instant::now();
    let format_label = if req.format.trim().is_empty() {
        "markdown".to_owned()
    } else {
        req.format.trim().to_ascii_lowercase()
    };

    let make_err = |msg: String| MoliFetchResult {
        ok: false,
        engine: "moli".to_owned(),
        format: format_label.clone(),
        status: None,
        final_url: Some(req.url.clone()),
        title: None,
        content: String::new(),
        html: None,
        headers: Vec::new(),
        network: None,
        screenshot_base64: None,
        elapsed_ms: started.elapsed().as_millis() as u64,
        error: Some(msg),
    };

    let args = match build_moli_fetch_args(req) {
        Ok(a) => a,
        Err(e) => return make_err(e),
    };
    if !is_executable_file(moli_path) {
        return make_err(format!("未找到可执行的 Moli 二进制: {}", moli_path.display()));
    }

    let mut child = match Command::new(moli_path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return make_err(format!("启动 Moli 失败: {e}")),
    };

    let max_out_bytes: usize = 16 * 1024 * 1024;
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let rem = max_out_bytes.saturating_sub(buf.len());
                if rem > 0 {
                    buf.extend_from_slice(&chunk[..n.min(rem)]);
                }
            }
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let rem = (256 * 1024usize).saturating_sub(buf.len());
                if rem > 0 {
                    buf.extend_from_slice(&chunk[..n.min(rem)]);
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    let overall_budget = Duration::from_millis(req.timeout_ms.clamp(2_000, 180_000) + 5_000);
    let deadline = started + overall_budget;
    let exit_status = loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return make_err("Moli 任务已取消".to_owned());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return make_err(format!("Moli 执行超时 ({}ms)", overall_budget.as_millis()));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return make_err(format!("等待 Moli 退出失败: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_text = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if !exit_status.success() {
        let msg = stderr_text.trim();
        let detail = if msg.is_empty() {
            format!("Moli 退出失败 (exit={:?})", exit_status.code())
        } else {
            format!("Moli 执行失败: {}", msg.chars().take(500).collect::<String>())
        };
        return make_err(detail);
    }

    if matches!(format_label.as_str(), "screenshot" | "screenshot_full") {
        let b64 = B64_STD.encode(&stdout_bytes);
        return MoliFetchResult {
            ok: true,
            engine: "moli".to_owned(),
            format: format_label,
            status: Some(200),
            final_url: Some(req.url.clone()),
            title: None,
            content: String::new(),
            html: None,
            headers: Vec::new(),
            network: None,
            screenshot_base64: Some(b64),
            elapsed_ms,
            error: None,
        };
    }

    let text = String::from_utf8_lossy(&stdout_bytes).into_owned();
    if format_label == "json"
        && let Ok(doc) = serde_json::from_str::<serde_json::Value>(text.trim())
    {
        let status = doc
            .get("status")
            .and_then(serde_json::Value::as_u64)
            .map(|n| n as u16);
        let final_url = doc
            .get("final_url")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| Some(req.url.clone()));
        let title = doc
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let html = doc
            .get("html")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let mut headers = Vec::new();
        if let Some(arr) = doc.get("headers").and_then(serde_json::Value::as_array) {
            for item in arr {
                if let (Some(n), Some(v)) = (
                    item.get("name").and_then(serde_json::Value::as_str),
                    item.get("value").and_then(serde_json::Value::as_str),
                ) {
                    headers.push((n.to_owned(), v.to_owned()));
                }
            }
        }
        let network = doc.get("network").cloned();
        return MoliFetchResult {
            ok: true,
            engine: "moli".to_owned(),
            format: format_label,
            status,
            final_url,
            title,
            content: text,
            html,
            headers,
            network,
            screenshot_base64: None,
            elapsed_ms,
            error: None,
        };
    }

    MoliFetchResult {
        ok: true,
        engine: "moli".to_owned(),
        format: format_label.clone(),
        status: Some(200),
        final_url: Some(req.url.clone()),
        title: None,
        html: (format_label == "html").then(|| text.clone()),
        content: text,
        headers: Vec::new(),
        network: None,
        screenshot_base64: None,
        elapsed_ms,
        error: None,
    }
}

/// Removes FloatSuite's managed Moli binary (`~/.floatsuite/bin/moli(.exe)`).
pub fn uninstall_managed_moli(global_root: &Path) -> Result<bool, String> {
    let path = managed_moli_path(global_root);
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(&path).map_err(|e| format!("卸载 Moli 失败: {e}"))?;
    Ok(true)
}

/// Result returned when downloading & installing Moli on demand.
#[derive(Debug, Clone)]
pub struct MoliInstallResult {
    pub path: PathBuf,
    pub version: Option<String>,
    pub bytes_downloaded: u64,
}

/// Maximum decompressed bytes extracted from a Moli release archive (256 MiB).
const MAX_MOLI_EXTRACT_BYTES: u64 = 256 * 1024 * 1024;

/// Extracts the `moli` (or `moli.exe`) executable bytes from a `.tar.gz` archive (POSIX/USTAR).
pub fn extract_moli_from_tar_gz(archive_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let gz = GzDecoder::new(Cursor::new(archive_bytes));
    let mut tar = Vec::new();
    gz.take(MAX_MOLI_EXTRACT_BYTES + 1)
        .read_to_end(&mut tar)
        .map_err(|e| format!("解压 Moli .tar.gz 失败: {e}"))?;
    if tar.len() as u64 > MAX_MOLI_EXTRACT_BYTES {
        return Err("Moli .tar.gz 解压体积超出安全上限 (256 MiB)".to_owned());
    }

    let mut pos = 0usize;
    let mut long_name: Option<String> = None;
    while pos + 512 <= tar.len() {
        let header = &tar[pos..pos + 512];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let name_field = read_cstr(&header[0..100]);
        let prefix_field = read_cstr(&header[345..500]);
        let raw_name = if let Some(ln) = long_name.take() {
            ln
        } else if !prefix_field.is_empty() {
            format!("{prefix_field}/{name_field}")
        } else {
            name_field
        };
        let size_str = read_cstr(&header[124..136]);
        let size = usize::from_str_radix(size_str.trim(), 8).unwrap_or(0);
        let typeflag = header[156];
        let data_start = pos + 512;
        let data_end = data_start.saturating_add(size);
        if data_end > tar.len() {
            return Err("Moli .tar.gz 归档不完整（截断）".to_owned());
        }
        if typeflag == b'L' {
            // GNU LongLink filename entry for the following header.
            long_name = Some(
                String::from_utf8_lossy(&tar[data_start..data_end])
                    .trim_end_matches('\0')
                    .to_owned(),
            );
        } else if matches!(typeflag, 0 | b'0') {
            let base = raw_name.rsplit('/').next().unwrap_or(&raw_name);
            if base == "moli" || base == "moli.exe" {
                return Ok(tar[data_start..data_end].to_vec());
            }
        }
        let padded = (size + 511) & !511;
        pos = data_start.saturating_add(padded);
    }
    Err("下载的 .tar.gz 归档中未找到 moli 可执行文件".to_owned())
}

fn read_cstr(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

/// Extracts the `moli.exe` (or `moli`) executable bytes from a `.zip` archive (Store / Deflate).
pub fn extract_moli_from_zip(archive_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if archive_bytes.len() < 22 {
        return Err("Moli .zip 归档无效（长度不足）".to_owned());
    }
    // Locate End of Central Directory (PK\x05\x06) searching backwards within the last 66 KiB.
    let search_start = archive_bytes.len().saturating_sub(65_557);
    let eocd_pos = (search_start..=archive_bytes.len() - 22)
        .rev()
        .find(|&i| &archive_bytes[i..i + 4] == b"PK\x05\x06")
        .ok_or_else(|| "Moli .zip 归档缺少 EOCD 记录".to_owned())?;

    let cd_entries = u16::from_le_bytes([archive_bytes[eocd_pos + 10], archive_bytes[eocd_pos + 11]])
        as usize;
    let cd_offset = u32::from_le_bytes([
        archive_bytes[eocd_pos + 16],
        archive_bytes[eocd_pos + 17],
        archive_bytes[eocd_pos + 18],
        archive_bytes[eocd_pos + 19],
    ]) as usize;

    let mut cur = cd_offset;
    for _ in 0..cd_entries {
        if cur + 46 > archive_bytes.len() || &archive_bytes[cur..cur + 4] != b"PK\x01\x02" {
            return Err("Moli .zip 中央目录损坏".to_owned());
        }
        let method = u16::from_le_bytes([archive_bytes[cur + 10], archive_bytes[cur + 11]]);
        let comp_size = u32::from_le_bytes([
            archive_bytes[cur + 20],
            archive_bytes[cur + 21],
            archive_bytes[cur + 22],
            archive_bytes[cur + 23],
        ]) as usize;
        let name_len = u16::from_le_bytes([archive_bytes[cur + 28], archive_bytes[cur + 29]]) as usize;
        let extra_len = u16::from_le_bytes([archive_bytes[cur + 30], archive_bytes[cur + 31]]) as usize;
        let comment_len =
            u16::from_le_bytes([archive_bytes[cur + 32], archive_bytes[cur + 33]]) as usize;
        let local_offset = u32::from_le_bytes([
            archive_bytes[cur + 42],
            archive_bytes[cur + 43],
            archive_bytes[cur + 44],
            archive_bytes[cur + 45],
        ]) as usize;

        if cur + 46 + name_len > archive_bytes.len() {
            return Err("Moli .zip 文件名越界".to_owned());
        }
        let name = String::from_utf8_lossy(&archive_bytes[cur + 46..cur + 46 + name_len]).into_owned();
        cur += 46 + name_len + extra_len + comment_len;

        let base = name.rsplit(['/', '\\']).next().unwrap_or(&name);
        if !base.eq_ignore_ascii_case("moli.exe") && !base.eq_ignore_ascii_case("moli") {
            continue;
        }
        if local_offset + 30 > archive_bytes.len()
            || &archive_bytes[local_offset..local_offset + 4] != b"PK\x03\x04"
        {
            return Err("Moli .zip 本地文件头损坏".to_owned());
        }
        let l_name_len =
            u16::from_le_bytes([archive_bytes[local_offset + 26], archive_bytes[local_offset + 27]])
                as usize;
        let l_extra_len =
            u16::from_le_bytes([archive_bytes[local_offset + 28], archive_bytes[local_offset + 29]])
                as usize;
        let data_start = local_offset + 30 + l_name_len + l_extra_len;
        let data_end = data_start.saturating_add(comp_size);
        if data_end > archive_bytes.len() {
            return Err("Moli .zip 数据区截断".to_owned());
        }
        let payload = &archive_bytes[data_start..data_end];
        return match method {
            0 => {
                if payload.len() as u64 > MAX_MOLI_EXTRACT_BYTES {
                    return Err("Moli .zip 解压体积超出安全上限 (256 MiB)".to_owned());
                }
                Ok(payload.to_vec())
            }
            8 => {
                let dec = DeflateDecoder::new(Cursor::new(payload));
                let mut out = Vec::new();
                dec.take(MAX_MOLI_EXTRACT_BYTES + 1)
                    .read_to_end(&mut out)
                    .map_err(|e| format!("解压 Moli .zip Deflate 失败: {e}"))?;
                if out.len() as u64 > MAX_MOLI_EXTRACT_BYTES {
                    return Err("Moli .zip 解压体积超出安全上限 (256 MiB)".to_owned());
                }
                Ok(out)
            }
            other => Err(format!("不支持的 .zip 压缩方式: {other}")),
        };
    }
    Err("下载的 .zip 归档中未找到 moli.exe 可执行文件".to_owned())
}

#[derive(Debug, Clone)]
struct SimpleUrl {
    scheme: String,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_download_url(raw: &str) -> Result<SimpleUrl, String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("下载地址包含非法字符: {trimmed}"));
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (scheme, rest) = without_frag
        .split_once("://")
        .ok_or_else(|| format!("无效下载地址: {trimmed}"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("仅支持 HTTP/HTTPS 下载: {trimmed}"));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let tail = &rest[idx..];
            let pq = if tail.starts_with('/') {
                tail.to_owned()
            } else {
                format!("/{tail}")
            };
            (&rest[..idx], pq)
        }
        None => (rest, "/".to_owned()),
    };
    if authority.contains('@') {
        return Err(format!("下载地址不支持内嵌认证信息: {trimmed}"));
    }
    let (host, port) = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err(format!("无效 IPv6 地址: {authority}"));
        };
        let inner = &authority[1..end];
        if inner.is_empty() || inner.parse::<std::net::IpAddr>().is_err() {
            return Err(format!("无效 IPv6 地址: {authority}"));
        }
        let h = &authority[..=end];
        let tail = &authority[end + 1..];
        let p = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("无效下载端口: {authority}"))?
        };
        (h.to_owned(), p)
    } else if authority.contains(['[', ']']) {
        return Err(format!("无效主机地址: {authority}"));
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return Err(format!("无效主机或端口: {authority}"));
        }
        let p = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("无效下载端口: {authority}"))?;
        (h.to_owned(), p)
    } else {
        (authority.to_owned(), default_port)
    };
    if host.is_empty() {
        return Err(format!("下载地址缺少主机名: {trimmed}"));
    }
    Ok(SimpleUrl {
        scheme,
        host,
        port,
        path_and_query,
    })
}

fn resolve_download_redirect(base: &SimpleUrl, loc: &str) -> Result<SimpleUrl, String> {
    let loc = loc.trim();
    if loc.is_empty() {
        return Err("重定向 Location 为空".to_owned());
    }
    if loc.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("重定向 Location 包含非法字符: {loc}"));
    }
    let without_frag = loc.split('#').next().unwrap_or(loc);
    if (without_frag.len() >= 7 && without_frag.as_bytes()[..7].eq_ignore_ascii_case(b"http://"))
        || (without_frag.len() >= 8
            && without_frag.as_bytes()[..8].eq_ignore_ascii_case(b"https://"))
    {
        return parse_download_url(without_frag);
    }
    if let Some(rest) = without_frag.strip_prefix("//") {
        return parse_download_url(&format!("{}://{rest}", base.scheme));
    }
    let pq = if without_frag.starts_with('/') {
        without_frag.to_owned()
    } else if without_frag.starts_with('?') {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        format!("{base_path}{without_frag}")
    } else if without_frag.is_empty() {
        base.path_and_query.clone()
    } else {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        format!("{dir}{without_frag}")
    };
    Ok(SimpleUrl {
        scheme: base.scheme.clone(),
        host: base.host.clone(),
        port: base.port,
        path_and_query: pq,
    })
}

/// Downloads bytes from an HTTP/HTTPS URL following up to 8 redirects, honoring FloatSuite's
/// upstream proxy rules, host overrides, byte limit, timeout, and cancellation flag.
pub async fn download_bytes_with_limit<F>(
    initial_url: &str,
    max_bytes: usize,
    timeout: Duration,
    user_agent: &str,
    proxy_rules: &ProxyRuntimeRules,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(u64, Option<u64>, &str),
{
    let mut url = parse_download_url(initial_url)?;
    let overall_deadline = Instant::now() + timeout;

    for hop in 0..=8 {
        if cancel.load(Ordering::Acquire) {
            return Err("下载已取消".to_owned());
        }
        if Instant::now() >= overall_deadline {
            return Err("下载超时".to_owned());
        }
        on_progress(
            0,
            None,
            if hop == 0 {
                "正在连接服务器..."
            } else {
                "正在跟随重定向下载..."
            },
        );

        let use_tls = url.scheme == "https";
        let upstream = proxy_rules.resolve_upstream(&url.host);
        let default_port = if use_tls { 443 } else { 80 };
        let host_hdr = if url.port == default_port {
            url.host.clone()
        } else {
            format!("{}:{}", url.host, url.port)
        };

        let connect_budget = overall_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(30));
        if connect_budget.is_zero() {
            return Err("下载超时".to_owned());
        }
        let (mut tcp, is_http_plain_proxy, proxy_auth) = tokio::time::timeout(connect_budget, async {
            match upstream {
                Some(up) if up.kind == UpstreamProxyKind::Socks5 => {
                    let s = connect_via_socks5_direct(
                        &url.host,
                        url.port,
                        &up.proxy_host,
                        up.proxy_port,
                        &up.username,
                        &up.password,
                    )
                    .await
                    .map_err(|e| format!("SOCKS5 代理连接失败: {e}"))?;
                    Ok::<_, String>((s, false, None))
                }
                Some(up) if up.kind == UpstreamProxyKind::Http => {
                    if use_tls {
                        let s = connect_via_http_proxy_direct(
                            &url.host,
                            url.port,
                            &up.proxy_host,
                            up.proxy_port,
                            &up.username,
                            &up.password,
                        )
                        .await
                        .map_err(|e| format!("HTTP 代理 CONNECT 失败: {e}"))?;
                        Ok((s, false, None))
                    } else {
                        let s = TcpStream::connect((up.proxy_host.as_str(), up.proxy_port))
                            .await
                            .map_err(|e| format!("HTTP 代理连接失败: {e}"))?;
                        let auth = format_proxy_authorization_basic(&up.username, &up.password);
                        Ok((s, true, auth))
                    }
                }
                _ => {
                    let s = connect_direct_with_overrides(&url.host, url.port, Some(proxy_rules))
                        .await
                        .map_err(|e| format!("连接 {} 失败: {e}", url.host))?;
                    Ok((s, false, None))
                }
            }
        })
        .await
        .map_err(|_| format!("连接 {} 超时", url.host))??;
        let _ = tcp.set_nodelay(true);

        let target_req = if is_http_plain_proxy {
            format!("{}://{host_hdr}{}", url.scheme, url.path_and_query)
        } else {
            url.path_and_query.clone()
        };
        let mut req_wire = format!(
            "GET {target_req} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n"
        );
        if let Some(auth) = proxy_auth {
            req_wire.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        req_wire.push_str("\r\n");

        let read_outcome = if use_tls {
            let sni = url
                .host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned();
            let server_name = rustls::pki_types::ServerName::try_from(sni.clone())
                .map_err(|e| format!("无效 SNI '{sni}': {e}"))?;
            let connector = TlsConnector::from(build_tls_client_config(true));
            let tls_budget = overall_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(30));
            if tls_budget.is_zero() {
                return Err("TLS 握手超时".to_owned());
            }
            let mut tls = tokio::time::timeout(tls_budget, connector.connect(server_name, tcp))
                .await
                .map_err(|_| format!("TLS 握手超时 ({sni})"))?
                .map_err(|e| format!("TLS 握手失败 ({sni}): {e}"))?;
            let write_budget = overall_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(30));
            tokio::time::timeout(write_budget, async {
                tls.write_all(req_wire.as_bytes()).await?;
                tls.flush().await
            })
            .await
            .map_err(|_| "发送下载请求超时".to_owned())?
            .map_err(|e| format!("发送下载请求失败: {e}"))?;
            read_download_stream(
                BufReader::with_capacity(64 * 1024, tls),
                max_bytes,
                overall_deadline,
                &cancel,
                &mut on_progress,
            )
            .await?
        } else {
            let write_budget = overall_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(30));
            tokio::time::timeout(write_budget, async {
                tcp.write_all(req_wire.as_bytes()).await?;
                tcp.flush().await
            })
            .await
            .map_err(|_| "发送下载请求超时".to_owned())?
            .map_err(|e| format!("发送下载请求失败: {e}"))?;
            read_download_stream(
                BufReader::with_capacity(64 * 1024, tcp),
                max_bytes,
                overall_deadline,
                &cancel,
                &mut on_progress,
            )
            .await?
        };

        match read_outcome {
            DownloadRead::Redirect(loc) => {
                url = resolve_download_redirect(&url, &loc)?;
                continue;
            }
            DownloadRead::Body(bytes) => return Ok(bytes),
        }
    }
    Err("下载重定向次数过多".to_owned())
}

async fn download_bytes_following_redirects<F>(
    initial_url: &str,
    proxy_rules: &ProxyRuntimeRules,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(u64, Option<u64>, &str),
{
    download_bytes_with_limit(
        initial_url,
        200 * 1024 * 1024,
        Duration::from_secs(300),
        "FloatSuite-Moli-Downloader/1.0",
        proxy_rules,
        cancel,
        on_progress,
    )
    .await
}

enum DownloadRead {
    Redirect(String),
    Body(Vec<u8>),
}

async fn read_download_stream<R, F>(
    mut reader: BufReader<R>,
    max_bytes: usize,
    deadline: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<DownloadRead, String>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnMut(u64, Option<u64>, &str),
{
    let mut head_bytes = Vec::with_capacity(1024);
    let mut line = Vec::with_capacity(256);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("下载已取消".to_owned());
        }
        line.clear();
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("等待下载响应头超时".to_owned());
        }
        let n = tokio::time::timeout(rem.min(Duration::from_secs(30)), reader.read_until(b'\n', &mut line))
            .await
            .map_err(|_| "等待下载响应头超时".to_owned())?
            .map_err(|e| format!("读取下载响应头失败: {e}"))?;
        if n == 0 {
            return Err("下载连接意外断开".to_owned());
        }
        head_bytes.extend_from_slice(&line);
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        if head_bytes.len() > 64 * 1024 {
            return Err("下载响应头过大".to_owned());
        }
    }

    let head_str = String::from_utf8_lossy(&head_bytes);
    let mut lines = head_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("无效 HTTP 响应头: {status_line}"))?;

    let mut location: Option<String> = None;
    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("location") {
            location = Some(val.to_owned());
        } else if key.eq_ignore_ascii_case("content-length") {
            content_length = val.parse::<u64>().ok();
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        }
    }

    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let loc = location.ok_or_else(|| format!("HTTP {status} 缺少 Location 头"))?;
        return Ok(DownloadRead::Redirect(loc));
    }
    if !(200..300).contains(&status) {
        return Err(format!("HTTP 请求失败: HTTP {status}"));
    }

    if is_chunked {
        content_length = None;
    } else if let Some(cl) = content_length
        && cl > max_bytes as u64
    {
        return Err("下载归档超出大小限制 (200 MiB)".to_owned());
    }

    let mut body = Vec::with_capacity(
        content_length
            .map(|n| (n as usize).min(64 * 1024 * 1024))
            .unwrap_or(1024 * 1024),
    );
    let mut last_report = Instant::now() - Duration::from_secs(1);

    if is_chunked {
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("下载已取消".to_owned());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("下载 Moli 分块超时".to_owned());
            }
            let size_line = tokio::time::timeout(
                rem.min(Duration::from_secs(30)),
                read_line_crlf_capped(
                    &mut reader,
                    MAX_CHUNK_SIZE_LINE_BYTES,
                    chunk_size_line_too_large,
                ),
            )
            .await
            .map_err(|_| "下载 Moli 分块超时".to_owned())?
            .map_err(|e| format!("读取下载分块失败: {e}"))?;
            let chunk_len =
                parse_chunk_size(&size_line).map_err(|e| format!("无效分块大小: {e}"))?;
            if chunk_len == 0 {
                let mut trailer_bytes = 0usize;
                loop {
                    let cap = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                    let rem_tr = deadline.saturating_duration_since(Instant::now());
                    if rem_tr.is_zero() {
                        return Err("下载响应尾部超时".to_owned());
                    }
                    match tokio::time::timeout(
                        rem_tr.min(Duration::from_secs(15)),
                        read_line_crlf_capped(
                            &mut reader,
                            cap,
                            crate::http_wire::WireError::HeaderTooLarge,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(line)) if line.is_empty() => break,
                        Ok(Ok(line)) => {
                            trailer_bytes = trailer_bytes.saturating_add(line.len() + 2);
                            if trailer_bytes > MAX_HEADER_BYTES {
                                return Err("下载响应尾部过大".to_owned());
                            }
                        }
                        Ok(Err(crate::http_wire::WireError::HeaderTooLarge(_))) => {
                            return Err("下载响应尾部过大".to_owned());
                        }
                        Ok(Err(crate::http_wire::WireError::UnexpectedEof)) => break,
                        Ok(Err(e)) => return Err(format!("读取下载响应尾部失败: {e}")),
                        Err(_) => return Err("下载响应尾部超时".to_owned()),
                    }
                }
                break;
            }
            if body.len().saturating_add(chunk_len) > max_bytes {
                return Err("下载归档超出大小限制 (200 MiB)".to_owned());
            }
            let old_len = body.len();
            body.resize(old_len + chunk_len, 0);
            let rem2 = deadline.saturating_duration_since(Instant::now());
            if rem2.is_zero() {
                return Err("下载 Moli 超时".to_owned());
            }
            tokio::time::timeout(
                rem2.min(Duration::from_secs(60)),
                reader.read_exact(&mut body[old_len..]),
            )
            .await
            .map_err(|_| "下载 Moli 超时".to_owned())?
            .map_err(|e| format!("读取下载数据失败: {e}"))?;
            let rem3 = deadline.saturating_duration_since(Instant::now());
            tokio::time::timeout(
                rem3.min(Duration::from_secs(30)),
                consume_chunk_terminator(&mut reader),
            )
            .await
            .map_err(|_| "下载 Moli 分块分隔符超时".to_owned())?
            .map_err(|e| format!("下载分块分隔符无效: {e}"))?;
            if last_report.elapsed() >= Duration::from_millis(120) {
                last_report = Instant::now();
                on_progress(body.len() as u64, content_length, "正在下载 Moli...");
            }
        }
    } else {
        let mut buf = [0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("下载已取消".to_owned());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("下载 Moli 超时".to_owned());
            }
            let want = match content_length {
                Some(cl) => {
                    let left = cl.saturating_sub(body.len() as u64);
                    if left == 0 {
                        break;
                    }
                    (left as usize).min(buf.len())
                }
                None => buf.len(),
            };
            let n = tokio::time::timeout(
                rem.min(Duration::from_secs(45)),
                reader.read(&mut buf[..want]),
            )
            .await
            .map_err(|_| "下载 Moli 读取超时".to_owned())?
            .map_err(|e| format!("读取下载数据失败: {e}"))?;
            if n == 0 {
                if let Some(cl) = content_length
                    && (body.len() as u64) < cl
                {
                    return Err(format!(
                        "下载连接提前断开（已接收 {} / {} 字节）",
                        body.len(),
                        cl
                    ));
                }
                break;
            }
            if body.len().saturating_add(n) > max_bytes {
                return Err("下载归档超出大小限制 (200 MiB)".to_owned());
            }
            body.extend_from_slice(&buf[..n]);
            if last_report.elapsed() >= Duration::from_millis(120) {
                last_report = Instant::now();
                on_progress(body.len() as u64, content_length, "正在下载 Moli...");
            }
        }
    }

    on_progress(body.len() as u64, content_length.or(Some(body.len() as u64)), "正在解压安装...");
    Ok(DownloadRead::Body(body))
}

/// Downloads the official prebuilt Moli binary for the current OS/architecture into
/// `<global_root>/bin/moli(.exe)` without bundling it in FloatSuite releases.
pub async fn download_moli_binary<F>(
    global_root: &Path,
    release_base_url: &str,
    proxy_rules: &ProxyRuntimeRules,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<MoliInstallResult, String>
where
    F: FnMut(u64, Option<u64>, &str),
{
    let archive_name = moli_platform_archive_name().ok_or_else(|| {
        format!(
            "当前平台 {}/{} 暂无官方 Moli 预编译包，请手动编译并在设置中指定路径",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let base = release_base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() {
        DEFAULT_MOLI_RELEASE_BASE_URL
    } else {
        base
    };
    let download_url = format!("{base}/{archive_name}");
    let archive_bytes =
        download_bytes_following_redirects(&download_url, proxy_rules, cancel, &mut on_progress)
            .await?;
    let bytes_downloaded = archive_bytes.len() as u64;

    let binary_bytes = if archive_name.ends_with(".zip") {
        extract_moli_from_zip(&archive_bytes)?
    } else {
        extract_moli_from_tar_gz(&archive_bytes)?
    };
    if binary_bytes.is_empty() {
        return Err("解压出的 Moli 二进制为空".to_owned());
    }

    let dest = managed_moli_path(global_root);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录 '{}' 失败: {e}", parent.display()))?;
    }
    let seq = PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_file_name(format!(".moli-download-{}-{seq}.tmp", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("写入临时文件失败: {e}"))?;
        f.write_all(&binary_bytes)
            .map_err(|e| format!("写入 Moli 二进制失败: {e}"))?;
        f.sync_all().map_err(|e| format!("落盘 Moli 二进制失败: {e}"))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&dest);
        if let Err(e) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("安装 Moli 到 '{}' 失败: {err} / {e}", dest.display()));
        }
    }

    let version = probe_moli_version(&dest);
    on_progress(bytes_downloaded, Some(bytes_downloaded), "安装完成");
    Ok(MoliInstallResult {
        path: dest,
        version,
        bytes_downloaded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn build_tar_gz_with_entry(entry_name: &str, content: &[u8]) -> Vec<u8> {
        let mut tar = Vec::new();
        let mut hdr = [0u8; 512];
        hdr[..entry_name.len()].copy_from_slice(entry_name.as_bytes());
        hdr[100..108].copy_from_slice(b"0000755\0");
        let size_oct = format!("{:011o}\0", content.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[148..156].fill(b' ');
        let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let chk = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(chk.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(content);
        let pad = (512 - (content.len() % 512)) % 512;
        tar.resize(tar.len() + pad, 0);
        tar.resize(tar.len() + 1024, 0);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn extracts_moli_binary_from_tar_gz_archive() {
        let payload = b"#!/bin/sh\necho moli 1.2.3\n";
        let archive = build_tar_gz_with_entry("moli-x86_64-unknown-linux-gnu/moli", payload);
        let extracted = extract_moli_from_tar_gz(&archive).expect("extract tar.gz");
        assert_eq!(extracted, payload);
    }

    #[test]
    fn normalizes_proxy_urls_and_builds_chromium_and_moli_args() {
        assert_eq!(
            normalize_proxy_url_for_browser("0.0.0.0:8080").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            normalize_proxy_url_for_browser("[::]:9090").as_deref(),
            Some("http://[::1]:9090")
        );
        let args = build_chromium_launch_args(
            Path::new("/tmp/fs-prof"),
            &GuiBrowserLaunchOptions {
                url: Some("https://target.test".to_owned()),
                proxy_addr: Some("127.0.0.1:8080".to_owned()),
                ignore_cert_errors: true,
                remote_debugging_port: Some(9222),
                auto_cdp: false,
            },
        );
        assert!(args.iter().any(|a| a == "--proxy-server=http://127.0.0.1:8080"));
        assert!(args.iter().any(|a| a == "--ignore-certificate-errors"));
        assert!(args.iter().any(|a| a == "--remote-debugging-port=9222"));
        assert_eq!(args.last().map(String::as_str), Some("https://target.test"));

        let moli_args = build_moli_fetch_args(&MoliFetchRequest {
            url: "https://spa.test".to_owned(),
            format: "json".to_owned(),
            wait: Some("networkidle".to_owned()),
            trace_network: true,
            proxy_url: Some("127.0.0.1:8080".to_owned()),
            insecure: true,
            ..Default::default()
        })
        .expect("build moli args");
        assert!(moli_args.contains(&"--dump".to_owned()));
        assert!(moli_args.contains(&"json".to_owned()));
        assert!(moli_args.contains(&"--trace-network".to_owned()));
        assert!(moli_args.contains(&"--http-proxy".to_owned()));
        assert!(moli_args.contains(&"--insecure-disable-tls-host-verification".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn probes_and_runs_mock_moli_script_end_to_end() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_moli = tmp.path().join("bin/moli");
        fs::create_dir_all(fake_moli.parent().unwrap()).unwrap();
        fs::write(
            &fake_moli,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"moli 1.1.99\"; exit 0; fi\necho '{\"status\":200,\"final_url\":\"https://app.test/\",\"title\":\"Demo SPA\",\"html\":\"<html><body>hi</body></html>\",\"headers\":[{\"name\":\"content-type\",\"value\":\"text/html\"}],\"network\":{\"requests\":[{\"url\":\"https://app.test/api/v1/me\"}]}}'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_moli, fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = BrowserFileConfig::default();
        let found = detect_installed_browsers(&cfg, tmp.path());
        let moli = found
            .iter()
            .find(|b| b.kind == BrowserKind::Moli)
            .expect("must detect managed moli");
        assert!(moli.managed);
        assert_eq!(moli.version.as_deref(), Some("moli 1.1.99"));

        let res = run_moli_fetch(
            &moli.path,
            &MoliFetchRequest {
                url: "https://app.test/".to_owned(),
                format: "json".to_owned(),
                trace_network: true,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        );
        assert!(res.ok, "mock moli fetch must succeed: {res:?}");
        assert_eq!(res.status, Some(200));
        assert_eq!(res.title.as_deref(), Some("Demo SPA"));
        assert!(res.network.is_some());
    }

    #[tokio::test]
    async fn download_bytes_rejects_truncated_bodies_handles_lf_chunked_and_validates_urls() {
        assert!(parse_download_url("http://127.0.0.1:0/a").is_err());
        assert!(parse_download_url("http://127.0.0.1:99999/a").is_err());
        assert!(parse_download_url("http://127.0.0.1:80\r\nX: 1").is_err());
        assert!(parse_download_url("http://[]/a").is_err());
        assert!(parse_download_url("http://[not-ip]/a").is_err());
        assert!(parse_download_url("http://bad]host/a").is_err());
        assert!(parse_download_url("http://user:pass@example.com/a").is_err());
        assert!(parse_download_url("http://[::1]:8080/a").is_ok());
        let stripped = parse_download_url("https://example.com/a?b=1#frag").unwrap();
        assert_eq!(stripped.path_and_query, "/a?b=1");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut sock);
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line).await;
                    loop {
                        let mut l = String::new();
                        let Ok(n) = reader.read_line(&mut l).await else {
                            return;
                        };
                        if n == 0 || l == "\r\n" || l == "\n" {
                            break;
                        }
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let w = reader.get_mut();
                    let resp: &[u8] = match path {
                        "/trunc-cl" => {
                            b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\nonly10byte"
                        }
                        "/trunc-chunked" => {
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n"
                        }
                        "/lf-chunked" => {
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\nhello\n6\n world\n0\n\n"
                        }
                        "/huge-trailer" => {
                            let mut big = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\nX-Pad: ".to_vec();
                            big.resize(big.len() + MAX_HEADER_BYTES + 64, b'a');
                            big.extend_from_slice(b"\r\n\r\n");
                            let _ = w.write_all(&big).await;
                            let _ = w.flush().await;
                            return;
                        }
                        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    };
                    let _ = w.write_all(resp).await;
                    let _ = w.flush().await;
                });
            }
        });

        let rules = ProxyRuntimeRules::default();
        assert!(
            download_bytes_with_limit(
                &format!("http://127.0.0.1:{port}/trunc-cl"),
                1024 * 1024,
                Duration::from_secs(5),
                "test",
                &rules,
                Arc::new(AtomicBool::new(false)),
                |_, _, _| {},
            )
            .await
            .is_err(),
            "truncated Content-Length must fail"
        );
        assert!(
            download_bytes_with_limit(
                &format!("http://127.0.0.1:{port}/trunc-chunked"),
                1024 * 1024,
                Duration::from_secs(5),
                "test",
                &rules,
                Arc::new(AtomicBool::new(false)),
                |_, _, _| {},
            )
            .await
            .is_err(),
            "truncated chunked response must fail"
        );
        let ok = download_bytes_with_limit(
            &format!("http://127.0.0.1:{port}/lf-chunked"),
            1024 * 1024,
            Duration::from_secs(5),
            "test",
            &rules,
            Arc::new(AtomicBool::new(false)),
            |_, _, _| {},
        )
        .await
        .expect("bare-LF chunked response must succeed");
        assert_eq!(ok, b"hello world");

        let huge_tr_err = download_bytes_with_limit(
            &format!("http://127.0.0.1:{port}/huge-trailer"),
            1024 * 1024,
            Duration::from_secs(5),
            "test",
            &rules,
            Arc::new(AtomicBool::new(false)),
            |_, _, _| {},
        )
        .await
        .expect_err("oversized chunked trailer must fail");
        assert!(huge_tr_err.contains("尾部过大"), "unexpected err: {huge_tr_err}");

        srv.abort();
    }
}
