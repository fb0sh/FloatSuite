//! Zero-window CLI subcommands for FloatSuite plugin verification, isolated external JS
//! execution, and headless plugin UI screenshots, plus `~/.floatsuite/runtime.json` discovery.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpui_test::{Harness, Setup};
use floatsuite_plugin::{
    PluginCheckEvent, PluginCheckHttpRequest, PluginCheckHttpResponse, PluginCheckOptions,
    PluginLogLevel, PluginScriptRunOptions, PluginStatus, RequestHookInput, RequestHookMeta,
    ResponseHookInput, check_plugin_dir_with_options, check_plugin_source,
    resolve_any_plugin_entry, run_plugin_script,
};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, ImageEncoder};

use crate::{FloatSuiteApp, ThemeMode, build_theme};

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Writes `~/.floatsuite/runtime.json` atomically so external Agents (Claude Code, Codex,
/// Cursor, Pi, etc.) can discover the exact `floatsuite` executable path and CLI subcommands
/// even when the binary is not on `PATH` (e.g. macOS `.app` bundle or portable Windows `.exe`).
pub fn write_runtime_discovery_file(global_root: &Path) {
    if let Ok(exe) = std::env::current_exe() {
        let _ = write_runtime_discovery_file_for_exe(global_root, &exe);
    }
}

/// Inner testable helper that writes `<global_root>/runtime.json` atomically for `exe`.
pub fn write_runtime_discovery_file_for_exe(global_root: &Path, exe: &Path) -> std::io::Result<()> {
    fs::create_dir_all(global_root)?;
    let exe_str = exe.to_string_lossy().into_owned();
    let updated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let payload = serde_json::json!({
        "exe": exe_str,
        "version": CLI_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "updated_at": updated_at,
        "cli": {
            "plugin_check": format!("\"{}\" plugin check <dir> [--scenario <file.json>] [--json]", exe.display()),
            "plugin_run": format!("\"{}\" plugin run <script.js> [--plugin <dir>] [--scenario <file.json>] [--json]", exe.display()),
            "plugin_screenshot": format!("\"{}\" plugin screenshot <dir> --out <path.png> [--theme light|dark] [--json]", exe.display()),
        }
    });
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| std::io::Error::other(format!("serialize runtime.json: {e}")))?;

    let target = global_root.join("runtime.json");
    let tmp = global_root.join(format!("runtime.json.tmp.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    if let Err(err) = fs::rename(&tmp, &target) {
        // On Windows, `rename` fails if destination already exists; fall back to direct overwrite.
        let _ = fs::remove_file(&target);
        if fs::rename(&tmp, &target).is_err() {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    Ok(())
}

/// Inspects process arguments before GUI startup.
///
/// Returns `None` when FloatSuite should launch the desktop GUI normally, or `Some(exit_code)`
/// when a CLI subcommand (`plugin check`, `plugin run`, `plugin screenshot`, `--help`, `--version`)
/// was handled without opening any window.
pub fn try_run_cli_from_args<I: IntoIterator<Item = String>>(args: I) -> Option<i32> {
    let raw_args: Vec<String> = args.into_iter().collect();
    if should_launch_gui(&raw_args) {
        return None;
    }

    #[cfg(windows)]
    attach_parent_console_windows();

    let (code, stdout, stderr) = run_cli_with_output(raw_args)?;
    if !stdout.is_empty() {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(stdout.as_bytes());
        let _ = out.flush();
    }
    if !stderr.is_empty() {
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(stderr.as_bytes());
        let _ = err.flush();
    }
    Some(code)
}

#[cfg(windows)]
fn attach_parent_console_windows() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // Safe FFI call: attaches to parent cmd/PowerShell console when run interactively in release
    // `windows_subsystem = "windows"` builds; harmless no-op when stdio is already piped.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn should_launch_gui(raw_args: &[String]) -> bool {
    let tail = raw_args.get(1..).unwrap_or(&[]);
    if tail.is_empty() {
        return true;
    }
    // macOS Finder / LaunchServices passes `-psn_0_...` when opening an `.app` bundle.
    tail.iter().all(|a| a.starts_with("-psn_"))
}

/// Pure testable CLI entry point returning `Some((exit_code, stdout, stderr))`, or `None` for
/// normal GUI launch.
pub fn run_cli_with_output<I: IntoIterator<Item = String>>(
    args: I,
) -> Option<(i32, String, String)> {
    let raw_args: Vec<String> = args.into_iter().collect();
    if should_launch_gui(&raw_args) {
        return None;
    }
    let tail = &raw_args[1..];
    match tail[0].as_str() {
        "-h" | "--help" | "help" => Some((0, top_level_help(), String::new())),
        "-V" | "--version" | "version" => {
            Some((0, format!("floatsuite {CLI_VERSION}\n"), String::new()))
        }
        "plugin" => Some(run_plugin_subcommand(&tail[1..])),
        other => Some((
            2,
            String::new(),
            format!("未知子命令 '{other}'。\n\n{}", top_level_help()),
        )),
    }
}

fn top_level_help() -> String {
    format!(
        concat!(
            "FloatSuite {ver} — Rust Winc-style HTTP/HTTPS Debugging IDE & Plugin CLI\n\n",
            "USAGE:\n",
            "  floatsuite                         启动桌面 GUI 工作台\n",
            "  floatsuite plugin <SUBCOMMAND>     无窗口插件测试、脚本运行与截图工具\n",
            "  floatsuite --version               显示版本号\n",
            "  floatsuite --help                  显示帮助\n\n",
            "PLUGIN SUBCOMMANDS:\n",
            "  plugin check <dir|entry> [options]       隔离沙箱校验插件语法、manifest、UI Schema 与钩子\n",
            "  plugin run <script.js | -e code> [opts]  在隔离 QuickJS-NG 沙箱运行外部测试/验证 JS\n",
            "  plugin screenshot <dir> --out <png>      无头 CPU 渲染真实插件 UI 截图（无需显示服务）\n\n",
            "Run `floatsuite plugin --help` for detailed flags.\n"
        ),
        ver = CLI_VERSION
    )
}

fn plugin_help() -> String {
    concat!(
        "FloatSuite Plugin CLI — 隔离 QuickJS-NG 沙箱与无头 UI 渲染工具\n\n",
        "SUBCOMMANDS:\n",
        "  floatsuite plugin check <dir|entry> [--scenario <file.json>] [--test-script <file.js>] [--json]\n",
        "      校验插件目录（支持 .plugin/ 目录包及普通 Git 仓库插件目录）或入口脚本。\n",
        "      --scenario <file.json>     可选，注入 test_request / test_response / test_http / test_ai /\n",
        "                                 test_exec / test_events / test_task / test_script 等模拟数据\n",
        "      --test-script <file.js>    可选，附加运行外部断言脚本（可使用 import * from 'floatsuite:plugin'、\n",
        "                                 globalThis.plugin 与 assert.*）\n",
        "      --json                     输出结构化 JSON 报告\n\n",
        "  floatsuite plugin run (<script.js> | -e <code>) [--plugin <dir>] [--scenario <file.json>]\n",
        "                        [--allow-http] [--allow-exec] [--timeout-ms <ms>] [--json]\n",
        "      在隔离 QuickJS-NG + 临时数据沙箱中运行外部 ESM JS 脚本。\n",
        "      脚本内置完整 floatsuite.* SDK、console.*、assert.*；传入 --plugin <dir> 时额外注入\n",
        "      `import * as p from \"floatsuite:plugin\"` 与 `globalThis.plugin` 助手对象。\n",
        "      --plugin <dir>             可选，挂载目标插件目录\n",
        "      -e, --eval <code>          直接执行内联 JS 代码\n",
        "      --scenario <file.json>     可选，注入 test_http / test_ai / test_exec / test_browser 等桩\n",
        "      --allow-http               允许脚本发出真实 HTTP 请求（默认关闭，仅走模拟桩）\n",
        "      --allow-exec               允许脚本调用真实 floatsuite.exec/shell（默认关闭）\n",
        "      --timeout-ms <ms>          执行超时毫秒数（默认 15000，范围 100..=300000）\n",
        "      --json                     输出结构化 JSON 报告\n\n",
        "  floatsuite plugin screenshot <dir> --out <path.png> [--width 1280] [--height 800]\n",
        "                               [--scale 2] [--theme light|dark] [--sidebar]\n",
        "                               [--scenario <file.json>] [--events '<json>'] [--wait-ms 0] [--json]\n",
        "      在纯 CPU 无头工作台中加载并渲染真实插件 UI，保存高分 PNG 截图（无需 X11/Wayland/屏幕）。\n",
        "      --out <path.png>           必填，输出 PNG 文件路径\n",
        "      --width / --height         逻辑画布尺寸（默认 1280x800）\n",
        "      --scale                    DPI 缩放倍率（默认 2.0）\n",
        "      --theme light|dark         界面主题（默认 light）\n",
        "      --sidebar                  包含左侧工作台文件树（默认隐藏以聚焦插件界面）\n",
        "      --scenario <file.json>     可选，截图前先注入模拟请求/响应、initial_values 与 test_events\n",
        "      --events '<json>'          可选，JSON 事件数组，如 '[{\"id\":\"open-detail\",\"payload\":{}}]'\n",
        "      --wait-ms <ms>             可选，渲染稳定后额外等待毫秒数（默认 0，上限 10000）\n",
        "      --json                     输出结构化 JSON 报告\n"
    )
    .to_owned()
}

fn run_plugin_subcommand(args: &[String]) -> (i32, String, String) {
    let Some(sub) = args.first() else {
        return (0, plugin_help(), String::new());
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => (0, plugin_help(), String::new()),
        "check" => run_plugin_check_cli(&args[1..]),
        "run" => run_plugin_run_cli(&args[1..]),
        "screenshot" => run_plugin_screenshot_cli(&args[1..]),
        other => (
            2,
            String::new(),
            format!("未知 plugin 子命令 '{other}'。\n\n{}", plugin_help()),
        ),
    }
}

fn take_opt_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("参数 {flag} 缺少值"))
}

fn load_scenario_file(path: &Path) -> Result<PluginCheckOptions, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("读取场景文件 '{}' 失败: {e}", path.display()))?;
    serde_json::from_str::<PluginCheckOptions>(&raw)
        .map_err(|e| format!("解析场景文件 '{}' JSON 失败: {e}", path.display()))
}

fn run_plugin_check_cli(args: &[String]) -> (i32, String, String) {
    let mut target: Option<PathBuf> = None;
    let mut scenario_path: Option<PathBuf> = None;
    let mut test_script_path: Option<PathBuf> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return (0, plugin_help(), String::new()),
            "--json" => json_out = true,
            "--scenario" => match take_opt_value(args, &mut i, "--scenario") {
                Ok(v) => scenario_path = Some(PathBuf::from(v)),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--test-script" => match take_opt_value(args, &mut i, "--test-script") {
                Ok(v) => test_script_path = Some(PathBuf::from(v)),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            flag if flag.starts_with('-') => {
                return (2, String::new(), format!("未知参数 '{flag}'\n"));
            }
            pos => {
                if target.is_none() {
                    target = Some(PathBuf::from(pos));
                } else {
                    return (
                        2,
                        String::new(),
                        format!("多余的位置参数 '{pos}'（仅接受一个插件目录或入口路径）\n"),
                    );
                }
            }
        }
        i += 1;
    }

    let Some(target) = target else {
        return (
            2,
            String::new(),
            "缺少插件路径：用法 `floatsuite plugin check <dir|entry> [--scenario <file.json>] [--json]`\n".to_owned(),
        );
    };

    let mut opts = match scenario_path.as_deref() {
        Some(p) => match load_scenario_file(p) {
            Ok(o) => o,
            Err(e) => return (2, String::new(), format!("{e}\n")),
        },
        None => PluginCheckOptions::default(),
    };

    if let Some(sp) = test_script_path.as_deref() {
        match fs::read_to_string(sp) {
            Ok(src) => opts.test_script = Some(src),
            Err(e) => {
                return (
                    2,
                    String::new(),
                    format!("读取 --test-script '{}' 失败: {e}\n", sp.display()),
                );
            }
        }
    }

    let report = if target.is_dir() {
        check_plugin_dir_with_options(&target, opts)
    } else if target.is_file() {
        match fs::read_to_string(&target) {
            Ok(src) => check_plugin_source(target, src, opts),
            Err(e) => {
                return (
                    1,
                    String::new(),
                    format!("读取插件文件 '{}' 失败: {e}\n", target.display()),
                );
            }
        }
    } else {
        return (
            1,
            String::new(),
            format!("插件路径不存在: '{}'\n", target.display()),
        );
    };

    let code = i32::from(!report.ok);
    if json_out {
        let mut s = serde_json::to_string_pretty(&report)
            .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"serialize report: {e}\"}}"));
        s.push('\n');
        return (code, s, String::new());
    }

    let mut out = String::new();
    let status_label = if report.ok { "PASS" } else { "FAIL" };
    let pid = report
        .manifest
        .as_ref()
        .map(|m| m.id.as_str())
        .unwrap_or("<unknown>");
    out.push_str(&format!("[{status_label}] plugin={pid}\n"));
    if let Some(stage) = &report.stage_failed {
        out.push_str(&format!("  stage_failed: {stage}\n"));
    }
    if let Some(rc) = report
        .post_hook_render_check
        .as_ref()
        .or(report.render_check.as_ref())
    {
        out.push_str(&format!(
            "  render: ok={} nodes={} tables={} overlays={:?}\n",
            rc.ok, rc.node_count, rc.table_count, rc.open_overlays
        ));
    }
    if let Some(sc) = &report.script_check {
        out.push_str(&format!(
            "  test_script: ok={} elapsed={}ms\n",
            sc.ok, sc.elapsed_ms
        ));
        if let Some(res) = &sc.result {
            out.push_str(&format!("  test_script.result: {res}\n"));
        }
    }
    if !report.unreached_hooks.is_empty() {
        out.push_str(&format!(
            "  unreached_hooks: {}\n",
            report.unreached_hooks.join(", ")
        ));
    }
    for err in &report.errors {
        out.push_str(&format!("  error: {err}\n"));
    }
    for warn in &report.warnings {
        out.push_str(&format!("  warning: {warn}\n"));
    }
    for log in &report.logs {
        let lvl = match log.level {
            PluginLogLevel::Info => "INFO",
            PluginLogLevel::Warn => "WARN",
            PluginLogLevel::Error => "ERROR",
        };
        out.push_str(&format!("  log[{lvl}]: {}\n", log.message));
    }
    (code, out, String::new())
}

fn run_plugin_run_cli(args: &[String]) -> (i32, String, String) {
    let mut script_path: Option<PathBuf> = None;
    let mut eval_code: Option<String> = None;
    let mut plugin_dir: Option<PathBuf> = None;
    let mut scenario_path: Option<PathBuf> = None;
    let mut allow_http = false;
    let mut allow_exec = false;
    let mut timeout_ms: Option<u64> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return (0, plugin_help(), String::new()),
            "--json" => json_out = true,
            "--allow-http" => allow_http = true,
            "--allow-exec" => allow_exec = true,
            "-e" | "--eval" => match take_opt_value(args, &mut i, "-e/--eval") {
                Ok(v) => eval_code = Some(v),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--plugin" => match take_opt_value(args, &mut i, "--plugin") {
                Ok(v) => plugin_dir = Some(PathBuf::from(v)),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--scenario" => match take_opt_value(args, &mut i, "--scenario") {
                Ok(v) => scenario_path = Some(PathBuf::from(v)),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--timeout-ms" => match take_opt_value(args, &mut i, "--timeout-ms") {
                Ok(v) => match v.parse::<u64>() {
                    Ok(ms) => timeout_ms = Some(ms.clamp(100, 300_000)),
                    Err(_) => {
                        return (
                            2,
                            String::new(),
                            format!("--timeout-ms 必须为正整数，收到 '{v}'\n"),
                        );
                    }
                },
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            flag if flag.starts_with('-') => {
                return (2, String::new(), format!("未知参数 '{flag}'\n"));
            }
            pos => {
                if script_path.is_none() {
                    script_path = Some(PathBuf::from(pos));
                } else {
                    return (2, String::new(), format!("多余的位置参数 '{pos}'\n"));
                }
            }
        }
        i += 1;
    }

    let script_source = match (&eval_code, &script_path) {
        (Some(code), _) => code.clone(),
        (None, Some(path)) => match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                return (
                    1,
                    String::new(),
                    format!("读取脚本 '{}' 失败: {e}\n", path.display()),
                );
            }
        },
        (None, None) => {
            return (
                2,
                String::new(),
                "缺少脚本路径或 -e 代码：用法 `floatsuite plugin run <script.js | -e code> [--plugin <dir>] [--json]`\n".to_owned(),
            );
        }
    };

    let scenario = match scenario_path.as_deref() {
        Some(p) => match load_scenario_file(p) {
            Ok(o) => o,
            Err(e) => return (2, String::new(), format!("{e}\n")),
        },
        None => PluginCheckOptions::default(),
    };

    let report = run_plugin_script(PluginScriptRunOptions {
        plugin_dir,
        script_path,
        script_source,
        timeout_ms,
        allow_live_http: allow_http,
        allow_live_exec: allow_exec,
        test_http: scenario.test_http,
        test_ai: scenario.test_ai,
        test_browser: scenario.test_browser,
        test_exec: scenario.test_exec,
        test_ws: scenario.test_ws,
        test_dialog: scenario.test_dialog,
        initial_values: scenario.initial_values,
    });

    let code = i32::from(!report.ok);
    if json_out {
        let mut s = serde_json::to_string_pretty(&report)
            .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"serialize report: {e}\"}}"));
        s.push('\n');
        return (code, s, String::new());
    }

    let mut out = String::new();
    for log in &report.logs {
        let lvl = match log.level {
            PluginLogLevel::Info => "INFO",
            PluginLogLevel::Warn => "WARN",
            PluginLogLevel::Error => "ERROR",
        };
        out.push_str(&format!("[{lvl}] {}\n", log.message));
    }
    if let Some(res) = &report.result {
        let pretty = serde_json::to_string_pretty(res).unwrap_or_else(|_| res.to_string());
        out.push_str(&pretty);
        out.push('\n');
    }
    let mut err_out = String::new();
    if let Some(err) = &report.error {
        err_out.push_str(&format!("Error: {err}\n"));
    }
    (code, out, err_out)
}

fn copy_dir_for_screenshot(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "target" | ".floatsuite" | ".DS_Store"
        ) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_dir_for_screenshot(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn flatten_json_headers(
    map: &std::collections::HashMap<String, serde_json::Value>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in map {
        match v {
            serde_json::Value::String(s) => out.push((k.clone(), s.clone())),
            serde_json::Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        out.push((k.clone(), s.to_owned()));
                    } else if !item.is_null() {
                        out.push((k.clone(), item.to_string()));
                    }
                }
            }
            serde_json::Value::Null => {}
            other => out.push((k.clone(), other.to_string())),
        }
    }
    out
}

fn build_hook_request_input(req: &PluginCheckHttpRequest) -> RequestHookInput {
    let scheme = req
        .scheme
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https")
        .to_ascii_lowercase();
    let host = req
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("example.com")
        .to_owned();
    let port = req
        .port
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    let method = req
        .method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let path = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_owned();
    let query = req.query.clone().unwrap_or_default();
    let headers = flatten_json_headers(&req.headers);
    let content_type = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone());
    let body_bytes = req.body.as_deref().unwrap_or("").as_bytes().to_vec();
    let body_len = body_bytes.len();
    RequestHookInput {
        meta: RequestHookMeta {
            scheme,
            host,
            port,
            method,
            path,
            query,
            content_type,
            body_len,
        },
        headers,
        body: Arc::from(body_bytes),
    }
}

fn build_hook_response_input(
    req: &RequestHookInput,
    resp: &PluginCheckHttpResponse,
) -> ResponseHookInput {
    let status = resp.status.unwrap_or(200);
    let reason = resp
        .reason
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "OK".to_owned());
    let resp_headers = flatten_json_headers(&resp.headers);
    let content_encoding = resp_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.clone());
    let resp_body = resp.body.as_deref().unwrap_or("").as_bytes().to_vec();
    ResponseHookInput {
        req_meta: req.meta.clone(),
        req_headers: req.headers.clone(),
        req_body: Arc::clone(&req.body),
        status,
        reason,
        resp_headers,
        resp_body: Arc::from(resp_body),
        content_encoding,
    }
}

fn pump_harness_until(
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
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn run_plugin_screenshot_cli(args: &[String]) -> (i32, String, String) {
    let mut plugin_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut width: u32 = 1280;
    let mut height: u32 = 800;
    let mut scale: f32 = 2.0;
    let mut theme = ThemeMode::Light;
    let mut show_sidebar = false;
    let mut scenario_path: Option<PathBuf> = None;
    let mut events_json: Option<String> = None;
    let mut wait_ms: u64 = 0;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return (0, plugin_help(), String::new()),
            "--json" => json_out = true,
            "--sidebar" => show_sidebar = true,
            "-o" | "--out" => match take_opt_value(args, &mut i, "--out") {
                Ok(v) => out_path = Some(PathBuf::from(v)),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--width" => match take_opt_value(args, &mut i, "--width") {
                Ok(v) => match v.parse::<u32>() {
                    Ok(px) => width = px.clamp(480, 3840),
                    Err(_) => {
                        return (2, String::new(), format!("--width 必须为整数，收到 '{v}'\n"));
                    }
                },
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--height" => match take_opt_value(args, &mut i, "--height") {
                Ok(v) => match v.parse::<u32>() {
                    Ok(px) => height = px.clamp(360, 2400),
                    Err(_) => {
                        return (
                            2,
                            String::new(),
                            format!("--height 必须为整数，收到 '{v}'\n"),
                        );
                    }
                },
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--scale" => match take_opt_value(args, &mut i, "--scale") {
                Ok(v) => match v.parse::<f32>() {
                    Ok(s) if s.is_finite() && s > 0.0 => scale = s.clamp(1.0, 3.0),
                    _ => {
                        return (
                            2,
                            String::new(),
                            format!("--scale 必须为 1.0..=3.0 的数值，收到 '{v}'\n"),
                        );
                    }
                },
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--theme" => match take_opt_value(args, &mut i, "--theme") {
                Ok(v) => match v.to_ascii_lowercase().as_str() {
                    "light" => theme = ThemeMode::Light,
                    "dark" => theme = ThemeMode::Dark,
                    _ => {
                        return (
                            2,
                            String::new(),
                            format!("--theme 仅支持 light 或 dark，收到 '{v}'\n"),
                        );
                    }
                },
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--scenario" => match take_opt_value(args, &mut i, "--scenario") {
                Ok(v) => scenario_path = Some(PathBuf::from(v)),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--events" => match take_opt_value(args, &mut i, "--events") {
                Ok(v) => events_json = Some(v),
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            "--wait-ms" => match take_opt_value(args, &mut i, "--wait-ms") {
                Ok(v) => match v.parse::<u64>() {
                    Ok(ms) => wait_ms = ms.min(10_000),
                    Err(_) => {
                        return (
                            2,
                            String::new(),
                            format!("--wait-ms 必须为非负整数，收到 '{v}'\n"),
                        );
                    }
                },
                Err(e) => return (2, String::new(), format!("{e}\n")),
            },
            flag if flag.starts_with('-') => {
                return (2, String::new(), format!("未知参数 '{flag}'\n"));
            }
            pos => {
                if plugin_dir.is_none() {
                    plugin_dir = Some(PathBuf::from(pos));
                } else {
                    return (2, String::new(), format!("多余的位置参数 '{pos}'\n"));
                }
            }
        }
        i += 1;
    }

    let Some(plugin_dir) = plugin_dir else {
        return (
            2,
            String::new(),
            "缺少插件目录：用法 `floatsuite plugin screenshot <dir> --out <path.png> [--theme light|dark] [--json]`\n".to_owned(),
        );
    };
    let Some(out_path) = out_path else {
        return (
            2,
            String::new(),
            "缺少 --out <path.png> 参数\n".to_owned(),
        );
    };
    if !plugin_dir.is_dir() {
        return (
            1,
            String::new(),
            format!("插件目录不存在: '{}'\n", plugin_dir.display()),
        );
    }
    if let Err(err) = resolve_any_plugin_entry(&plugin_dir) {
        return (1, String::new(), format!("{err}\n"));
    }

    let scenario = match scenario_path.as_deref() {
        Some(p) => match load_scenario_file(p) {
            Ok(o) => o,
            Err(e) => return (2, String::new(), format!("{e}\n")),
        },
        None => PluginCheckOptions::default(),
    };

    let mut events_to_run: Vec<PluginCheckEvent> = Vec::new();
    if let Some(ev) = scenario.test_event {
        events_to_run.push(ev);
    }
    events_to_run.extend(scenario.test_events);
    if let Some(raw_ev) = events_json.as_deref() {
        match serde_json::from_str::<Vec<PluginCheckEvent>>(raw_ev) {
            Ok(parsed) => events_to_run.extend(parsed),
            Err(e) => {
                return (
                    2,
                    String::new(),
                    format!("解析 --events JSON 数组失败: {e}\n"),
                );
            }
        }
    }

    let tmp = match tempfile::tempdir() {
        Ok(t) => t,
        Err(e) => return (1, String::new(), format!("创建临时截图工作区失败: {e}\n")),
    };
    let ws = tmp.path().join("plugin-preview");
    let plugins_dir = ws.join(".floatsuite").join("plugins");
    let dir_stem = plugin_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.strip_suffix(".plugin").unwrap_or(s))
        .filter(|s| !s.is_empty())
        .unwrap_or("plugin");
    let staged_bundle = plugins_dir.join(format!("{dir_stem}.plugin"));
    if let Err(e) = copy_dir_for_screenshot(&plugin_dir, &staged_bundle) {
        return (
            1,
            String::new(),
            format!("复制插件到临时沙箱失败: {e}\n"),
        );
    }

    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws));
    app.theme_mode = theme;
    app.sidebar_visible = show_sidebar;
    app.ai_panel_visible = false;
    let mut h = Harness::with(
        Setup::new()
            .size(width, height)
            .scale(scale)
            .theme(build_theme(theme)),
        app,
    );
    h.app.trust_current_workspace();

    // Wait for workspace plugin discovery & compilation to finish.
    pump_harness_until(&mut h, Duration::from_secs(8), |app| {
        app.plugin_info_for_path(&staged_bundle).is_some()
    });

    let plugin_info = h.app.plugin_info_for_path(&staged_bundle).cloned();
    let Some(info) = plugin_info else {
        let msg = format!(
            "插件 '{}' 未能在无头工作台中加载（请先执行 `floatsuite plugin check` 排查错误）",
            plugin_dir.display()
        );
        return emit_screenshot_error(json_out, &out_path, None, msg);
    };
    let plugin_id = info.manifest.id.clone();

    if !matches!(info.status, PluginStatus::Loaded) {
        let err_detail = info
            .last_error
            .clone()
            .unwrap_or_else(|| format!("插件状态异常: {:?}", info.status));
        return emit_screenshot_error(json_out, &out_path, Some(plugin_id), err_detail);
    }

    // Apply optional scenario HTTP request/response hooks before opening the page so traffic-driven
    // plugins populate their workspace SQLite/JSON storage naturally.
    if let Some(req_spec) = scenario.test_request.as_ref() {
        let req_in = build_hook_request_input(req_spec);
        let _ = h.app.backend.plugin_manager().run_request_hooks(req_in.clone());
        if let Some(resp_spec) = scenario.test_response.as_ref() {
            let resp_in = build_hook_response_input(&req_in, resp_spec);
            let _ = h.app.backend.plugin_manager().run_response_hooks(resp_in);
        }
    } else if let Some(resp_spec) = scenario.test_response.as_ref() {
        let req_in = build_hook_request_input(&PluginCheckHttpRequest::default());
        let resp_in = build_hook_response_input(&req_in, resp_spec);
        let _ = h.app.backend.plugin_manager().run_response_hooks(resp_in);
    }

    if !scenario.initial_values.is_empty() {
        h.app
            .plugin_pages
            .entry(plugin_id.clone())
            .or_default()
            .values
            .extend(scenario.initial_values);
    }

    h.app.open_plugin_bundle_tab(staged_bundle);
    pump_harness_until(&mut h, Duration::from_secs(8), |app| {
        app.plugin_pages
            .get(&plugin_id)
            .is_some_and(|st| !st.loading && (st.page.is_some() || st.error.is_some()))
    });

    // Replay any requested UI events in order, waiting for each event + re-render cycle to settle.
    for ev in &events_to_run {
        if !ev.values.is_empty() {
            h.app
                .plugin_pages
                .entry(plugin_id.clone())
                .or_default()
                .values
                .extend(ev.values.clone());
        }
        let prev_seq = h
            .app
            .plugin_pages
            .get(&plugin_id)
            .map(|st| st.in_flight_render_id)
            .unwrap_or(0);
        h.app
            .dispatch_plugin_page_event(&plugin_id, &ev.event_id, ev.payload.clone());
        pump_harness_until(&mut h, Duration::from_secs(8), |app| {
            app.plugin_pages.get(&plugin_id).is_some_and(|st| {
                st.in_flight_render_id > prev_seq
                    && !st.loading
                    && (st.page.is_some() || st.error.is_some())
            })
        });
    }

    if wait_ms > 0 {
        let extra = Duration::from_millis(wait_ms);
        let deadline = Instant::now() + extra;
        while Instant::now() < deadline {
            h.app.poll_backend();
            h.frame();
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    // Two final frames ensure any deferred layout/scroll metrics settle cleanly before capture.
    h.app.poll_backend();
    h.frame();
    h.frame();

    let (render_error, node_count) = h
        .app
        .plugin_pages
        .get(&plugin_id)
        .map(|st| {
            (
                st.error.clone(),
                st.page.as_ref().map(|p| p.body.len()).unwrap_or(0),
            )
        })
        .unwrap_or((None, 0));

    let snap = h.snapshot();
    let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
    for &p in &snap.pixels {
        rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
    }
    let mut png_bytes = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Best, FilterType::Adaptive);
    if let Err(e) = encoder.write_image(&rgba, snap.width, snap.height, ColorType::Rgba8.into()) {
        return emit_screenshot_error(
            json_out,
            &out_path,
            Some(plugin_id),
            format!("编码 PNG 失败: {e}"),
        );
    }
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Err(e) = fs::create_dir_all(parent)
    {
        return emit_screenshot_error(
            json_out,
            &out_path,
            Some(plugin_id),
            format!("创建输出目录 '{}' 失败: {e}", parent.display()),
        );
    }
    if let Err(e) = fs::write(&out_path, &png_bytes) {
        return emit_screenshot_error(
            json_out,
            &out_path,
            Some(plugin_id),
            format!("写入 PNG '{}' 失败: {e}", out_path.display()),
        );
    }

    let ok = render_error.is_none();
    let code = i32::from(!ok);
    if json_out {
        let payload = serde_json::json!({
            "ok": ok,
            "plugin_id": plugin_id,
            "out": out_path.to_string_lossy(),
            "bytes": png_bytes.len(),
            "pixel_width": snap.width,
            "pixel_height": snap.height,
            "logical_width": width,
            "logical_height": height,
            "scale": scale,
            "theme": match theme { ThemeMode::Light => "light", ThemeMode::Dark => "dark" },
            "top_level_nodes": node_count,
            "events_replayed": events_to_run.len(),
            "render_error": render_error,
        });
        let mut s = serde_json::to_string_pretty(&payload).unwrap_or_default();
        s.push('\n');
        return (code, s, String::new());
    }

    let mut out = format!(
        "Saved screenshot: {} ({}x{}, {:.1} KB, plugin={})\n",
        out_path.display(),
        snap.width,
        snap.height,
        png_bytes.len() as f64 / 1024.0,
        plugin_id
    );
    if let Some(err) = render_error {
        out.push_str(&format!("Warning: plugin render error: {err}\n"));
    }
    (code, out, String::new())
}

fn emit_screenshot_error(
    json_out: bool,
    out_path: &Path,
    plugin_id: Option<String>,
    error: String,
) -> (i32, String, String) {
    if json_out {
        let payload = serde_json::json!({
            "ok": false,
            "plugin_id": plugin_id,
            "out": out_path.to_string_lossy(),
            "error": error,
        });
        let mut s = serde_json::to_string_pretty(&payload).unwrap_or_default();
        s.push('\n');
        (1, s, String::new())
    } else {
        (1, String::new(), format!("Error: {error}\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_sample_plugin(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{"name":"cli-demo","version":"0.1.0","main":"index.js"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("index.js"),
            r#"
export const manifest = {
  id: "cli-demo",
  name: "CLI Demo",
  version: "0.1.0",
  ui: { page: true }
};

export function render(ctx) {
  const { ui } = floatsuite;
  const opened = Boolean(ctx.values?.opened);
  const count = floatsuite.data.readJson("hits.json")?.count ?? 0;
  return ui.page({
    title: "CLI Demo Plugin",
    subtitle: "Headless verification & screenshot target",
    body: [
      ui.stat("Hits", String(count)),
      ui.button(opened ? "Opened" : "Open Detail", "toggle"),
      ui.drawer({
        id: "detail-drawer",
        title: "Details",
        open: opened,
        closeEvent: "close",
        body: [ui.text("Drawer content rendered cleanly")]
      })
    ]
  });
}

export function onEvent(id, _payload, ctx) {
  if (id === "toggle") {
    const next = !Boolean(ctx.values?.opened);
    return { setValues: { opened: next }, notify: next ? "opened" : "closed" };
  }
  if (id === "close") {
    return { setValues: { opened: false } };
  }
  return null;
}

export function onRequest(req) {
  if (req.path === "/hit") {
    const prev = floatsuite.data.readJson("hits.json")?.count ?? 0;
    floatsuite.data.writeJson("hits.json", { count: prev + 1 });
  }
  return null;
}
"#,
        )
        .unwrap();
    }

    #[test]
    fn gui_launch_skips_cli_for_empty_and_macos_psn_args() {
        assert!(run_cli_with_output(["floatsuite".to_owned()]).is_none());
        assert!(
            run_cli_with_output(["floatsuite".to_owned(), "-psn_0_12345".to_owned()]).is_none()
        );

        let (code, stdout, stderr) =
            run_cli_with_output(["floatsuite".to_owned(), "--version".to_owned()]).unwrap();
        assert_eq!(code, 0);
        assert!(stdout.contains(CLI_VERSION));
        assert!(stderr.is_empty());
    }

    #[test]
    fn write_runtime_discovery_file_writes_valid_json() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_exe = tmp.path().join("bin").join("floatsuite");
        write_runtime_discovery_file_for_exe(tmp.path(), &fake_exe).unwrap();

        let raw = fs::read_to_string(tmp.path().join("runtime.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["exe"].as_str(), Some(fake_exe.to_string_lossy().as_ref()));
        assert_eq!(parsed["version"].as_str(), Some(CLI_VERSION));
        assert!(parsed["cli"]["plugin_run"].as_str().unwrap().contains("plugin run"));
        assert!(
            parsed["cli"]["plugin_screenshot"]
                .as_str()
                .unwrap()
                .contains("plugin screenshot")
        );
    }

    #[test]
    fn cli_plugin_check_run_and_screenshot_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let pdir = tmp.path().join("cli-demo");
        write_sample_plugin(&pdir);

        // 1) plugin check --json
        let (code, stdout, stderr) = run_cli_with_output([
            "floatsuite".to_owned(),
            "plugin".to_owned(),
            "check".to_owned(),
            pdir.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ])
        .unwrap();
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let chk: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(chk["ok"], true);
        assert_eq!(chk["manifest"]["id"], "cli-demo");

        // 2) plugin run -e ... --plugin <dir> --json
        let (code, stdout, stderr) = run_cli_with_output([
            "floatsuite".to_owned(),
            "plugin".to_owned(),
            "run".to_owned(),
            "-e".to_owned(),
            r#"
const res = plugin.callEvent("toggle", {});
assert.equal(res.notify, "opened");
assert.equal(plugin.values.opened, true);
const uiSnap = plugin.render();
assert.ok(uiSnap.ok);
export default { opened: plugin.values.opened };
"#
            .to_owned(),
            "--plugin".to_owned(),
            pdir.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ])
        .unwrap();
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let run_rep: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(run_rep["ok"], true);
        assert_eq!(run_rep["result"]["opened"], true);

        // 3) plugin screenshot with --scenario + --events producing a real PNG!
        let scenario_file = tmp.path().join("scenario.json");
        fs::write(
            &scenario_file,
            r#"{"test_request":{"method":"GET","host":"api.test","path":"/hit"}}"#,
        )
        .unwrap();
        let png_out = tmp.path().join("shots").join("cli-demo.png");
        let (code, stdout, stderr) = run_cli_with_output([
            "floatsuite".to_owned(),
            "plugin".to_owned(),
            "screenshot".to_owned(),
            pdir.to_string_lossy().into_owned(),
            "--out".to_owned(),
            png_out.to_string_lossy().into_owned(),
            "--width".to_owned(),
            "960".to_owned(),
            "--height".to_owned(),
            "640".to_owned(),
            "--scale".to_owned(),
            "1".to_owned(),
            "--scenario".to_owned(),
            scenario_file.to_string_lossy().into_owned(),
            "--events".to_owned(),
            r#"[{"id":"toggle","payload":{}}]"#.to_owned(),
            "--json".to_owned(),
        ])
        .unwrap();
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let shot_rep: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(shot_rep["ok"], true);
        assert_eq!(shot_rep["plugin_id"], "cli-demo");
        assert_eq!(shot_rep["pixel_width"], 960);
        assert_eq!(shot_rep["pixel_height"], 640);
        assert_eq!(shot_rep["events_replayed"], 1);
        let bytes = fs::read(&png_out).expect("PNG must exist on disk");
        assert!(bytes.len() > 512, "PNG too small: {} bytes", bytes.len());
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "invalid PNG signature");
    }
}
