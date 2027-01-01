//! Intentionally open local system, process execution (`慎用`), file I/O, environment, and sleep
//! APIs for QuickJS plugins:
//! - `floatsuite.exec(program, args?, opts?)` / `floatsuite.shell(command, opts?)`
//!   (`floatsuite.exec.isAllowed()`, `floatsuite.exec.which(program)`) — controlled by
//!   `plugins.toml` `[runtime].allow_exec` (default `true`, intentionally open; blocked on
//!   `render` / `onSearch` / `onRequest` / `onResponse`)
//! - `fs.file.{readText, readBytes, readLines, readJson, writeText, writeBytes, appendText, exists, stat, list, mkdir, remove}`
//! - `fs.env.{get, all, workspaceDir, pluginDir, proxyAddr, os, arch}`
//! - `fs.sleep(ms)`

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};

use crate::host_api::{
    ActiveInvocationContext, PluginHostEvent, PluginStateStore, bytes_to_js, throw_err,
    value_to_bytes,
};

const DEFAULT_EXEC_TIMEOUT_MS: u64 = 30_000;
const MAX_EXEC_TIMEOUT_MS: u64 = 1_800_000;
const DEFAULT_EXEC_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const HARD_EXEC_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_FILE_IO_BYTES: usize = 64 * 1024 * 1024;

fn opt_string<'js>(obj: &Object<'js>, key: &str) -> Result<Option<String>> {
    let v: Value = obj.get(key)?;
    if v.is_undefined() || v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_string() {
        Ok(Some(s.to_string()?))
    } else {
        Ok(None)
    }
}

fn opt_bool<'js>(obj: &Object<'js>, key: &str, default: bool) -> Result<bool> {
    let v: Value = obj.get(key)?;
    if v.is_undefined() || v.is_null() {
        return Ok(default);
    }
    Ok(v.as_bool().unwrap_or(default))
}

fn opt_u64<'js>(obj: &Object<'js>, key: &str, default: u64) -> Result<u64> {
    let v: Value = obj.get(key)?;
    if v.is_undefined() || v.is_null() {
        return Ok(default);
    }
    if let Some(i) = v.as_int() {
        return Ok(i.max(0) as u64);
    }
    if let Some(f) = v.as_float()
        && f.is_finite()
        && f >= 0.0
    {
        return Ok(f as u64);
    }
    Ok(default)
}

fn expand_tilde(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if raw == "~"
        && let Some(h) = home
    {
        return PathBuf::from(h);
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(h) = home
    {
        return PathBuf::from(h).join(rest);
    }
    PathBuf::from(raw)
}

fn default_base_dir(state: &PluginStateStore, plugin_id: &str) -> PathBuf {
    state
        .workspace_root()
        .or_else(|| state.bundle_root_opt(plugin_id))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_user_path(raw: &str, state: &PluginStateStore, plugin_id: &str) -> PathBuf {
    let trimmed = raw.trim();
    let expanded = expand_tilde(trimmed);
    if expanded.is_absolute() {
        expanded
    } else {
        default_base_dir(state, plugin_id).join(expanded)
    }
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = cap.saturating_sub(out.len());
                if remaining > 0 {
                    out.extend_from_slice(&buf[..n.min(remaining)]);
                }
            }
        }
    }
    out
}

fn resolve_executable_in_path(program: &str) -> Option<String> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }

    let is_exec_file = |p: &Path| -> bool {
        let Ok(meta) = fs::metadata(p) else {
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
    };

    let candidate_names = |base: &str| -> Vec<String> {
        #[cfg(windows)]
        {
            let mut names = vec![base.to_owned()];
            if Path::new(base).extension().is_none() {
                let pathext = std::env::var("PATHEXT")
                    .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
                for ext in pathext.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    names.push(format!("{base}{ext}"));
                }
            }
            names
        }
        #[cfg(not(windows))]
        {
            vec![base.to_owned()]
        }
    };

    let direct = expand_tilde(trimmed);
    if trimmed.contains('/') || trimmed.contains('\\') || direct.is_absolute() {
        for cand in candidate_names(&direct.to_string_lossy()) {
            let p = PathBuf::from(&cand);
            if is_exec_file(&p) {
                return Some(p.to_string_lossy().into_owned());
            }
        }
        return None;
    }

    let path_var = std::env::var_os("PATH")?;
    let names = candidate_names(trimmed);
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in &names {
            let p = dir.join(name);
            if is_exec_file(&p) {
                return Some(p.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn run_command_impl<'js>(
    ctx: &Ctx<'js>,
    program: String,
    args: Vec<String>,
    opts_val: Option<Value<'js>>,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
    if !state.is_dry_run() && !state.runtime_config().allow_exec {
        return Err(throw_err(
            ctx,
            "floatsuite.exec / floatsuite.shell 已被当前配置禁用（请在「设置 → 插件控制」开启 runtime.allow_exec）",
        ));
    }
    if program.trim().is_empty() {
        return Err(throw_err(ctx, "floatsuite.exec: program must not be empty"));
    }

    let opts_obj = match opts_val {
        Some(v) if v.is_object() => Some(v.into_object().expect("checked object")),
        _ => None,
    };
    let pid = inv.get();
    let cwd = match opts_obj
        .as_ref()
        .and_then(|o| opt_string(o, "cwd").ok().flatten())
    {
        Some(raw) if !raw.trim().is_empty() => resolve_user_path(&raw, state, &pid),
        _ => default_base_dir(state, &pid),
    };
    let timeout_ms = opts_obj
        .as_ref()
        .map(|o| opt_u64(o, "timeoutMs", DEFAULT_EXEC_TIMEOUT_MS))
        .transpose()?
        .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
        .clamp(20, MAX_EXEC_TIMEOUT_MS);
    let max_output = (opts_obj
        .as_ref()
        .map(|o| opt_u64(o, "maxOutputBytes", DEFAULT_EXEC_OUTPUT_BYTES as u64))
        .transpose()?
        .unwrap_or(DEFAULT_EXEC_OUTPUT_BYTES as u64) as usize)
        .clamp(1024, HARD_EXEC_OUTPUT_BYTES);

    let mut extra_env: Vec<(String, String)> = Vec::new();
    if let Some(o) = &opts_obj {
        let env_val: Value = o.get("env")?;
        if let Some(env_obj) = env_val.as_object() {
            for prop in env_obj.props::<String, Value>() {
                let (k, v) = prop?;
                if let Some(s) = v.as_string() {
                    extra_env.push((k, s.to_string()?));
                }
            }
        }
    }

    let stdin_bytes: Option<Vec<u8>> = if let Some(o) = &opts_obj {
        let s: Value = o.get("stdin")?;
        if s.is_undefined() || s.is_null() {
            None
        } else {
            Some(value_to_bytes(ctx, s)?)
        }
    } else {
        None
    };

    let eff_timeout = inv
        .remaining_timeout(timeout_ms)
        .map_err(|e| throw_err(ctx, e))?;

    if state.is_dry_run() {
        let cmdline = if args.is_empty() {
            program.clone()
        } else {
            format!("{} {}", program, args.join(" "))
        };
        if let Some(mock) = state.pop_dry_run_exec_mock(&program, &cmdline) {
            if let Some(err) = mock.error.filter(|s| !s.trim().is_empty()) {
                return Err(throw_err(ctx, err));
            }
            let code = mock.code.unwrap_or(if mock.timed_out { -1 } else { 0 });
            let stdout_str = mock.stdout.unwrap_or_default();
            let stderr_str = mock.stderr.unwrap_or_default();
            let out = Object::new(ctx.clone())?;
            out.set("ok", !mock.timed_out && code == 0)?;
            out.set("code", code)?;
            out.set("stdout", stdout_str.as_str())?;
            out.set("stderr", stderr_str.as_str())?;
            out.set("stdoutBytes", bytes_to_js(ctx, stdout_str.as_bytes())?)?;
            out.set("durationMs", 0.0)?;
            out.set("timedOut", mock.timed_out)?;
            out.set("cancelled", false)?;
            out.set("dryRun", true)?;
            return Ok(out.into_value());
        }
        let out = Object::new(ctx.clone())?;
        out.set("ok", true)?;
        out.set("code", 0i32)?;
        out.set("stdout", "")?;
        out.set("stderr", "")?;
        out.set("stdoutBytes", bytes_to_js(ctx, &[])?)?;
        out.set("durationMs", 0.0)?;
        out.set("timedOut", false)?;
        out.set("cancelled", false)?;
        out.set("dryRun", true)?;
        return Ok(out.into_value());
    }

    let started = Instant::now();
    let deadline = started + eff_timeout;
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(&cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // `CREATE_NO_WINDOW`: prevent flashing a black console window when GUI plugins run CLIs.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| throw_err(ctx, format!("failed to spawn '{program}': {e}")))?;

    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = crossbeam_channel::bounded::<Vec<u8>>(1);
    let (err_tx, err_rx) = crossbeam_channel::bounded::<Vec<u8>>(1);
    thread::spawn(move || {
        let data = stdout_pipe
            .map(|r| read_capped(r, max_output))
            .unwrap_or_default();
        let _ = out_tx.send(data);
    });
    thread::spawn(move || {
        let data = stderr_pipe
            .map(|r| read_capped(r, max_output))
            .unwrap_or_default();
        let _ = err_tx.send(data);
    });

    let kill_process_tree = |child: &mut std::process::Child| {
        #[cfg(unix)]
        {
            let pgid = format!("-{}", child.id());
            let _ = Command::new("kill")
                .args(["-9", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let pid = child.id().to_string();
            let _ = Command::new("taskkill")
                .args(["/PID", &pid, "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    let mut timed_out = false;
    let mut cancelled = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if inv.is_cancelled() {
                    cancelled = true;
                    kill_process_tree(&mut child);
                    break -1;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(&mut child);
                    break -1;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                kill_process_tree(&mut child);
                break -1;
            }
        }
    };

    let pipe_wait = if timed_out || cancelled {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(2)
    };
    let stdout_bytes = out_rx.recv_timeout(pipe_wait).unwrap_or_default();
    let stderr_bytes = err_rx.recv_timeout(pipe_wait).unwrap_or_default();
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let out = Object::new(ctx.clone())?;
    out.set("ok", !timed_out && !cancelled && exit_code == 0)?;
    out.set("code", exit_code)?;
    out.set("stdout", String::from_utf8_lossy(&stdout_bytes).as_ref())?;
    out.set("stderr", String::from_utf8_lossy(&stderr_bytes).as_ref())?;
    out.set("stdoutBytes", bytes_to_js(ctx, &stdout_bytes)?)?;
    out.set("durationMs", duration_ms as f64)?;
    out.set("timedOut", timed_out)?;
    out.set("cancelled", cancelled)?;
    Ok(out.into_value())
}

fn read_capped_file(path: &Path, max_bytes: usize) -> std::result::Result<Vec<u8>, String> {
    let file = fs::File::open(path)
        .map_err(|e| format!("fs.file: cannot read '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fs.file: cannot read '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("fs.file: '{}' is not a file", path.display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "fs.file: '{}' exceeds {} MiB limit",
            path.display(),
            max_bytes / (1024 * 1024)
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes).min(64 * 1024));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("fs.file: failed to read '{}': {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "fs.file: '{}' exceeds {} MiB limit",
            path.display(),
            max_bytes / (1024 * 1024)
        ));
    }
    Ok(buf)
}

fn read_file_bytes_with_overlay(
    path: &Path,
    state: &PluginStateStore,
) -> std::result::Result<Vec<u8>, String> {
    if state.is_dry_run() {
        let guard = state
            .dry_run_file_overlay()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(path) {
            return match entry {
                Some(bytes) => Ok(bytes.clone()),
                None => Err(format!("fs.file: '{}' does not exist", path.display())),
            };
        }
    }
    read_capped_file(path, MAX_FILE_IO_BYTES)
}

fn write_file_bytes_with_overlay(
    path: &Path,
    bytes: &[u8],
    append: bool,
    state: &PluginStateStore,
) -> std::result::Result<usize, String> {
    if bytes.len() > MAX_FILE_IO_BYTES {
        return Err(format!(
            "fs.file: write exceeds {} MiB limit",
            MAX_FILE_IO_BYTES / (1024 * 1024)
        ));
    }
    if state.is_dry_run() {
        let mut guard = state
            .dry_run_file_overlay()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let mut next = if append {
            match guard.get(path) {
                Some(Some(prev)) => prev.clone(),
                Some(None) => Vec::new(),
                None => match fs::metadata(path) {
                    Ok(meta) => {
                        if !meta.is_file() {
                            return Err(format!("fs.file: '{}' is not a file", path.display()));
                        }
                        if meta.len() > MAX_FILE_IO_BYTES as u64
                            || meta.len().saturating_add(bytes.len() as u64)
                                > MAX_FILE_IO_BYTES as u64
                        {
                            return Err(format!(
                                "fs.file: '{}' exceeds {} MiB limit",
                                path.display(),
                                MAX_FILE_IO_BYTES / (1024 * 1024)
                            ));
                        }
                        read_capped_file(path, MAX_FILE_IO_BYTES)?
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(e) => {
                        return Err(format!("fs.file: cannot read '{}': {e}", path.display()));
                    }
                },
            }
        } else {
            Vec::new()
        };
        next.extend_from_slice(bytes);
        if next.len() > MAX_FILE_IO_BYTES {
            return Err("fs.file: appended file exceeds limit".to_owned());
        }
        guard.insert(path.to_path_buf(), Some(next));
        return Ok(bytes.len());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("fs.file: failed to create parent directory: {e}"))?;
    }
    if append {
        if let Ok(meta) = fs::metadata(path) {
            if !meta.is_file() {
                return Err(format!("fs.file: '{}' is not a file", path.display()));
            }
            if meta.len().saturating_add(bytes.len() as u64) > MAX_FILE_IO_BYTES as u64 {
                return Err(format!(
                    "fs.file: appended '{}' exceeds {} MiB limit",
                    path.display(),
                    MAX_FILE_IO_BYTES / (1024 * 1024)
                ));
            }
        }
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("fs.file: failed to open '{}' for append: {e}", path.display()))?;
        if let Ok(meta) = f.metadata()
            && meta.len().saturating_add(bytes.len() as u64) > MAX_FILE_IO_BYTES as u64
        {
            return Err(format!(
                "fs.file: appended '{}' exceeds {} MiB limit",
                path.display(),
                MAX_FILE_IO_BYTES / (1024 * 1024)
            ));
        }
        f.write_all(bytes)
            .map_err(|e| format!("fs.file: failed to append '{}': {e}", path.display()))?;
    } else {
        fs::write(path, bytes)
            .map_err(|e| format!("fs.file: failed to write '{}': {e}", path.display()))?;
    }
    Ok(bytes.len())
}

fn build_file_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let file = Object::new(ctx.clone())?;

    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "readText",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<String> {
                let p = resolve_user_path(&raw, &state, &inv.get());
                let bytes = read_file_bytes_with_overlay(&p, &state)
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "readBytes",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<Value<'js>> {
                let p = resolve_user_path(&raw, &state, &inv.get());
                let bytes = read_file_bytes_with_overlay(&p, &state)
                    .map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &bytes)
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "readLines",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<Value<'js>> {
                let p = resolve_user_path(&raw, &state, &inv.get());
                let bytes = read_file_bytes_with_overlay(&p, &state)
                    .map_err(|e| throw_err(&ctx, e))?;
                let text = String::from_utf8_lossy(&bytes);
                let arr = Array::new(ctx.clone())?;
                for (i, line) in text.lines().enumerate() {
                    arr.set(i, line)?;
                }
                Ok(arr.into_value())
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "readJson",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<Value<'js>> {
                let p = resolve_user_path(&raw, &state, &inv.get());
                let bytes = read_file_bytes_with_overlay(&p, &state)
                    .map_err(|e| throw_err(&ctx, e))?;
                let text = String::from_utf8(bytes)
                    .map_err(|e| throw_err(&ctx, format!("fs.file.readJson invalid UTF-8: {e}")))?;
                ctx.json_parse(text)
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "writeText",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, content: String| -> Result<f64> {
                    inv.ensure_not_render("fs.file.writeText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let p = resolve_user_path(&raw, &state, &inv.get());
                    let n = write_file_bytes_with_overlay(&p, content.as_bytes(), false, &state)
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(n as f64)
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "writeBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, data: Value<'js>| -> Result<f64> {
                    inv.ensure_not_render("fs.file.writeBytes")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let bytes = value_to_bytes(&ctx, data)?;
                    let p = resolve_user_path(&raw, &state, &inv.get());
                    let n = write_file_bytes_with_overlay(&p, &bytes, false, &state)
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(n as f64)
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "appendText",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, content: String| -> Result<f64> {
                    inv.ensure_not_render("fs.file.appendText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let p = resolve_user_path(&raw, &state, &inv.get());
                    let n = write_file_bytes_with_overlay(&p, content.as_bytes(), true, &state)
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(n as f64)
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "exists",
            Function::new(ctx.clone(), move |_ctx: Ctx<'js>, raw: String| -> Result<bool> {
                let p = resolve_user_path(&raw, &state, &inv.get());
                if state.is_dry_run() {
                    let guard = state
                        .dry_run_file_overlay()
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = guard.get(&p) {
                        return Ok(entry.is_some());
                    }
                }
                Ok(p.exists())
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "stat",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<Value<'js>> {
                let p = resolve_user_path(&raw, &state, &inv.get());
                let out = Object::new(ctx.clone())?;
                if state.is_dry_run() {
                    let guard = state
                        .dry_run_file_overlay()
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = guard.get(&p) {
                        match entry {
                            Some(bytes) => {
                                out.set("exists", true)?;
                                out.set("isFile", true)?;
                                out.set("isDir", false)?;
                                out.set("size", bytes.len() as f64)?;
                                out.set("modifiedAtMs", 0.0)?;
                                return Ok(out.into_value());
                            }
                            None => {
                                out.set("exists", false)?;
                                out.set("isFile", false)?;
                                out.set("isDir", false)?;
                                out.set("size", 0.0)?;
                                out.set("modifiedAtMs", 0.0)?;
                                return Ok(out.into_value());
                            }
                        }
                    }
                }
                match fs::metadata(&p) {
                    Ok(meta) => {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as f64)
                            .unwrap_or(0.0);
                        out.set("exists", true)?;
                        out.set("isFile", meta.is_file())?;
                        out.set("isDir", meta.is_dir())?;
                        out.set("size", meta.len() as f64)?;
                        out.set("modifiedAtMs", mtime)?;
                    }
                    Err(_) => {
                        out.set("exists", false)?;
                        out.set("isFile", false)?;
                        out.set("isDir", false)?;
                        out.set("size", 0.0)?;
                        out.set("modifiedAtMs", 0.0)?;
                    }
                }
                Ok(out.into_value())
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "list",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: Opt<String>| -> Result<Value<'js>> {
                    let dir = resolve_user_path(raw.0.as_deref().unwrap_or("."), &state, &inv.get());
                    let entries = fs::read_dir(&dir).map_err(|e| {
                        throw_err(&ctx, format!("fs.file.list '{}': {e}", dir.display()))
                    })?;
                    let mut items = Vec::new();
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let meta = entry.metadata().ok();
                        let is_file = meta.as_ref().is_some_and(|m| m.is_file());
                        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                        let size = meta.as_ref().map_or(0, |m| m.len());
                        items.push((name, path.display().to_string(), is_file, is_dir, size));
                    }
                    items.sort_by(|a, b| a.0.cmp(&b.0));
                    let arr = Array::new(ctx.clone())?;
                    for (i, (name, path, is_file, is_dir, size)) in items.into_iter().enumerate() {
                        let o = Object::new(ctx.clone())?;
                        o.set("name", name)?;
                        o.set("path", path)?;
                        o.set("isFile", is_file)?;
                        o.set("isDir", is_dir)?;
                        o.set("size", size as f64)?;
                        arr.set(i, o)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "mkdir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<bool> {
                inv.ensure_not_render("fs.file.mkdir")
                    .map_err(|e| throw_err(&ctx, e))?;
                if state.is_dry_run() {
                    return Ok(true);
                }
                let p = resolve_user_path(&raw, &state, &inv.get());
                fs::create_dir_all(&p)
                    .map_err(|e| throw_err(&ctx, format!("fs.file.mkdir '{}': {e}", p.display())))?;
                Ok(true)
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        file.set(
            "remove",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, opts: Opt<Value<'js>>| -> Result<bool> {
                    inv.ensure_not_render("fs.file.remove")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let recursive = match opts.0 {
                        Some(v) if v.is_object() => {
                            let o = v.into_object().expect("checked object");
                            opt_bool(&o, "recursive", false)?
                        }
                        _ => false,
                    };
                    let p = resolve_user_path(&raw, &state, &inv.get());
                    if state.is_dry_run() {
                        state
                            .dry_run_file_overlay()
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(p, None);
                        return Ok(true);
                    }
                    if !p.exists() {
                        return Ok(false);
                    }
                    let res = if p.is_dir() {
                        if recursive {
                            fs::remove_dir_all(&p)
                        } else {
                            fs::remove_dir(&p)
                        }
                    } else {
                        fs::remove_file(&p)
                    };
                    res.map_err(|e| {
                        throw_err(&ctx, format!("fs.file.remove '{}': {e}", p.display()))
                    })?;
                    Ok(true)
                },
            )?,
        )?;
    }

    Ok(file)
}

fn is_protected_workspace_internal_rel(rel: &str) -> bool {
    let low = rel
        .trim_start_matches("./")
        .trim_end_matches('/')
        .replace('\\', "/")
        .to_ascii_lowercase();
    low == ".floatsuite"
        || low == ".floatsuite/history.flow"
        || low.starts_with(".floatsuite/history.flow-")
        || low == ".floatsuite/history.db"
        || low.starts_with(".floatsuite/history.db-")
        || low == ".floatsuite/stream.proxy"
        || low == ".floatsuite/console.browser"
        || low == ".floatsuite/session.json"
        || low == ".floatsuite/mcp.json"
        || low == ".floatsuite/agents.md"
        || low == ".floatsuite/config"
        || low.starts_with(".floatsuite/config/")
        || low == ".floatsuite/conf"
        || low.starts_with(".floatsuite/conf/")
        || low == ".floatsuite/ca"
        || low.starts_with(".floatsuite/ca/")
        || low == ".floatsuite/chat"
        || low.starts_with(".floatsuite/chat/")
        || low == ".floatsuite/plugins"
        || low.starts_with(".floatsuite/plugins/")
}

/// Resolves a workspace-jailed path (`floatsuite.workspace.*`), blocking `..` / external absolute
/// paths / dangling or escaping symlinks outside the workspace root, and blocking mutations to
/// FloatSuite internal runtime databases/configs/plugins when `for_write` is `true`.
fn resolve_workspace_path(
    raw: &str,
    state: &PluginStateStore,
    allow_root: bool,
    for_write: bool,
) -> std::result::Result<(PathBuf, String), String> {
    let ws_root = state
        .workspace_root()
        .ok_or_else(|| "当前未打开工作区，无法使用 floatsuite.workspace.*".to_owned())?;
    let canon_root = fs::canonicalize(&ws_root).unwrap_or_else(|_| ws_root.clone());

    let trimmed = raw.trim().replace('\\', "/");
    let raw_path = PathBuf::from(&trimmed);
    let rel_path = if raw_path.is_absolute() {
        let stripped = raw_path
            .strip_prefix(&ws_root)
            .or_else(|_| raw_path.strip_prefix(&canon_root))
            .map_err(|_| {
                format!(
                    "工作区路径越界：'{}' 不在当前工作区 '{}' 内",
                    raw.trim(),
                    ws_root.display()
                )
            })?;
        stripped.to_path_buf()
    } else {
        raw_path
    };

    let mut clean_parts: Vec<String> = Vec::new();
    for comp in rel_path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.contains('\0') {
                    return Err("工作区路径包含非法空字符".to_owned());
                }
                clean_parts.push(s.into_owned());
            }
            std::path::Component::ParentDir => {
                return Err(format!(
                    "工作区路径不允许使用 '..' 逃逸：'{}'",
                    raw.trim()
                ));
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!("非法工作区相对路径：'{}'", raw.trim()));
            }
        }
    }

    if clean_parts.is_empty() && !allow_root {
        return Err("工作区文件路径不能为空".to_owned());
    }

    let rel_str = clean_parts.join("/");
    if for_write && !rel_str.is_empty() && is_protected_workspace_internal_rel(&rel_str) {
        return Err(format!(
            "禁止修改 FloatSuite 内部运行文件或敏感目录：'{rel_str}'"
        ));
    }

    // Walk every component with `symlink_metadata` so dangling symlinks (`Path::exists() == false`),
    // symlink escapes outside `canon_root`, and internal symlinks aliasing protected paths are all
    // caught before any read/write.
    let mut resolved = canon_root.clone();
    for (idx, part) in clean_parts.iter().enumerate() {
        resolved.push(part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::canonicalize(&resolved).map_err(|_| {
                    format!(
                        "工作区路径 '{}' 包含悬空或无法解析的符号链接，已拦截",
                        raw.trim()
                    )
                })?;
                if !target.starts_with(&canon_root) {
                    return Err(format!(
                        "工作区路径 '{}' 通过符号链接指向工作区外部，已拦截",
                        raw.trim()
                    ));
                }
                resolved = target;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for rest in &clean_parts[idx + 1..] {
                    resolved.push(rest);
                }
                break;
            }
            Err(e) => {
                return Err(format!("无法检查工作区路径 '{}': {e}", raw.trim()));
            }
        }
    }

    if !resolved.starts_with(&canon_root) {
        return Err(format!(
            "工作区路径 '{}' 通过符号链接指向工作区外部，已拦截",
            raw.trim()
        ));
    }

    let canon_rel = resolved
        .strip_prefix(&canon_root)
        .map_err(|_| format!("工作区路径 '{}' 超出工作区边界，已拦截", raw.trim()))?;
    let canon_rel_str = canon_rel.to_string_lossy().replace('\\', "/");
    if for_write {
        if canon_rel_str.is_empty() && !allow_root {
            return Err("工作区文件路径不能为空".to_owned());
        }
        if !canon_rel_str.is_empty() && is_protected_workspace_internal_rel(&canon_rel_str) {
            return Err(format!(
                "禁止修改 FloatSuite 内部运行文件或敏感目录：'{canon_rel_str}'"
            ));
        }
    }

    Ok((resolved, rel_str))
}

fn write_workspace_bytes_checked(
    path: &PathBuf,
    bytes: &[u8],
    overwrite: bool,
    create_dirs: bool,
    state: &PluginStateStore,
) -> std::result::Result<usize, String> {
    if bytes.len() > 32 * 1024 * 1024 {
        return Err(format!(
            "floatsuite.workspace 单文件写入超出 32 MiB 上限 ({} bytes)",
            bytes.len()
        ));
    }
    if state.is_dry_run() {
        let mut guard = state
            .dry_run_file_overlay()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !overwrite {
            let exists_in_overlay = match guard.get(path) {
                Some(Some(_)) => true,
                Some(None) => false,
                None => path.exists(),
            };
            if exists_in_overlay {
                return Err(format!("文件已存在且 overwrite=false: {}", path.display()));
            }
        }
        guard.insert(path.clone(), Some(bytes.to_vec()));
        return Ok(bytes.len());
    }
    if !overwrite && path.exists() {
        return Err(format!("文件已存在且 overwrite=false: {}", path.display()));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        if create_dirs {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 '{}' 失败: {e}", parent.display()))?;
        } else if !parent.exists() {
            return Err(format!("父目录不存在: {}", parent.display()));
        }
    }
    // Atomic write via sibling temp file + rename to avoid half-written workspace files.
    let tmp_name = format!(
        ".floatsuite-tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes).map_err(|e| format!("写入工作区临时文件失败: {e}"))?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        fs::write(path, bytes)
            .map_err(|e| format!("写入工作区文件 '{}' 失败: {err} / {e}", path.display()))?;
    }
    Ok(bytes.len())
}

fn build_workspace_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let ws = Object::new(ctx.clone())?;

    {
        let state = state.clone();
        ws.set(
            "root",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                match state.workspace_root() {
                    Some(p) => Ok(rquickjs::String::from_str(ctx, &p.display().to_string())?
                        .into_value()),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }
    {
        let state = state.clone();
        ws.set(
            "name",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                match state
                    .workspace_root()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                {
                    Some(name) => Ok(rquickjs::String::from_str(ctx, &name)?.into_value()),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }
    {
        let state = state.clone();
        ws.set(
            "exists",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<bool> {
                let (p, _) = resolve_workspace_path(&raw, &state, true, false)
                    .map_err(|e| throw_err(&ctx, e))?;
                if state.is_dry_run() {
                    let guard = state
                        .dry_run_file_overlay()
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = guard.get(&p) {
                        return Ok(entry.is_some());
                    }
                }
                Ok(p.exists())
            })?,
        )?;
    }
    {
        let state = state.clone();
        ws.set(
            "stat",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: Opt<String>| -> Result<Value<'js>> {
                    let (p, rel) = resolve_workspace_path(
                        raw.0.as_deref().unwrap_or(""),
                        &state,
                        true,
                        false,
                    )
                    .map_err(|e| throw_err(&ctx, e))?;
                    let out = Object::new(ctx.clone())?;
                    out.set("relativePath", rel)?;
                    if state.is_dry_run() {
                        let guard = state
                            .dry_run_file_overlay()
                            .read()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = guard.get(&p) {
                            match entry {
                                Some(bytes) => {
                                    out.set("exists", true)?;
                                    out.set("isFile", true)?;
                                    out.set("isDir", false)?;
                                    out.set("size", bytes.len() as f64)?;
                                    out.set("modifiedAt", 0.0)?;
                                    return Ok(out.into_value());
                                }
                                None => {
                                    return Ok(Value::new_null(ctx));
                                }
                            }
                        }
                    }
                    match fs::metadata(&p) {
                        Ok(meta) => {
                            let mtime = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as f64)
                                .unwrap_or(0.0);
                            out.set("exists", true)?;
                            out.set("isFile", meta.is_file())?;
                            out.set("isDir", meta.is_dir())?;
                            out.set("size", meta.len() as f64)?;
                            out.set("modifiedAt", mtime)?;
                            Ok(out.into_value())
                        }
                        Err(_) => Ok(Value::new_null(ctx)),
                    }
                },
            )?,
        )?;
    }

    // readText / read
    for alias in ["readText", "read"] {
        let state = state.clone();
        ws.set(
            alias,
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<String> {
                let (p, _) = resolve_workspace_path(&raw, &state, false, false)
                    .map_err(|e| throw_err(&ctx, e))?;
                let bytes = read_file_bytes_with_overlay(&p, &state)
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            })?,
        )?;
    }
    {
        let state = state.clone();
        ws.set(
            "readBytes",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<Value<'js>> {
                let (p, _) = resolve_workspace_path(&raw, &state, false, false)
                    .map_err(|e| throw_err(&ctx, e))?;
                let bytes = read_file_bytes_with_overlay(&p, &state)
                    .map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &bytes)
            })?,
        )?;
    }
    {
        let state = state.clone();
        ws.set(
            "readJson",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, default_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    let (p, _) = resolve_workspace_path(&raw, &state, false, false)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let exists = if state.is_dry_run() {
                        let guard = state
                            .dry_run_file_overlay()
                            .read()
                            .unwrap_or_else(|e| e.into_inner());
                        match guard.get(&p) {
                            Some(Some(_)) => true,
                            Some(None) => false,
                            None => p.exists(),
                        }
                    } else {
                        p.exists()
                    };
                    if !exists {
                        if let Some(def) = default_val.0 {
                            return Ok(def);
                        }
                        return Err(throw_err(
                            &ctx,
                            format!("工作区文件不存在: {}", raw.trim()),
                        ));
                    }
                    let bytes = read_file_bytes_with_overlay(&p, &state)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let text = String::from_utf8(bytes).map_err(|e| {
                        throw_err(&ctx, format!("floatsuite.workspace.readJson invalid UTF-8: {e}"))
                    })?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    // writeText / write
    for alias in ["writeText", "write"] {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            alias,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      raw: String,
                      content: String,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("floatsuite.workspace.writeText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let (overwrite, create_dirs) = match opts.0 {
                        Some(v) if v.is_object() => {
                            let o = v.into_object().expect("checked object");
                            (
                                opt_bool(&o, "overwrite", true)?,
                                opt_bool(&o, "createDirs", true)?,
                            )
                        }
                        _ => (true, true),
                    };
                    let (p, rel) = resolve_workspace_path(&raw, &state, false, true)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let n = write_workspace_bytes_checked(
                        &p,
                        content.as_bytes(),
                        overwrite,
                        create_dirs,
                        &state,
                    )
                    .map_err(|e| throw_err(&ctx, e))?;
                    let out = Object::new(ctx.clone())?;
                    out.set("path", p.display().to_string())?;
                    out.set("relativePath", rel)?;
                    out.set("bytes", n as f64)?;
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            "writeBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      raw: String,
                      data: Value<'js>,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("floatsuite.workspace.writeBytes")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let (overwrite, create_dirs) = match opts.0 {
                        Some(v) if v.is_object() => {
                            let o = v.into_object().expect("checked object");
                            (
                                opt_bool(&o, "overwrite", true)?,
                                opt_bool(&o, "createDirs", true)?,
                            )
                        }
                        _ => (true, true),
                    };
                    let bytes = value_to_bytes(&ctx, data)?;
                    let (p, rel) = resolve_workspace_path(&raw, &state, false, true)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let n = write_workspace_bytes_checked(
                        &p,
                        &bytes,
                        overwrite,
                        create_dirs,
                        &state,
                    )
                    .map_err(|e| throw_err(&ctx, e))?;
                    let out = Object::new(ctx.clone())?;
                    out.set("path", p.display().to_string())?;
                    out.set("relativePath", rel)?;
                    out.set("bytes", n as f64)?;
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            "writeJson",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      raw: String,
                      value: Value<'js>,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("floatsuite.workspace.writeJson")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let (pretty, overwrite, create_dirs) = match opts.0 {
                        Some(v) if v.is_object() => {
                            let o = v.into_object().expect("checked object");
                            (
                                opt_bool(&o, "pretty", true)?,
                                opt_bool(&o, "overwrite", true)?,
                                opt_bool(&o, "createDirs", true)?,
                            )
                        }
                        _ => (true, true, true),
                    };
                    let compact = ctx
                        .json_stringify(value)?
                        .and_then(|s| s.to_string().ok())
                        .ok_or_else(|| throw_err(&ctx, "value 无法序列化为 JSON"))?;
                    let serialized = if pretty {
                        let parsed: serde_json::Value = serde_json::from_str(&compact)
                            .map_err(|e| throw_err(&ctx, format!("JSON 解析失败: {e}")))?;
                        serde_json::to_string_pretty(&parsed)
                            .map_err(|e| throw_err(&ctx, format!("JSON 格式化失败: {e}")))?
                    } else {
                        compact
                    };
                    let (p, rel) = resolve_workspace_path(&raw, &state, false, true)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let n = write_workspace_bytes_checked(
                        &p,
                        serialized.as_bytes(),
                        overwrite,
                        create_dirs,
                        &state,
                    )
                    .map_err(|e| throw_err(&ctx, e))?;
                    let out = Object::new(ctx.clone())?;
                    out.set("path", p.display().to_string())?;
                    out.set("relativePath", rel)?;
                    out.set("bytes", n as f64)?;
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    for alias in ["appendText", "append"] {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            alias,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, content: String| -> Result<f64> {
                    inv.ensure_not_render("floatsuite.workspace.appendText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let (p, _) = resolve_workspace_path(&raw, &state, false, true)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let n = write_file_bytes_with_overlay(&p, content.as_bytes(), true, &state)
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(n as f64)
                },
            )?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            "mkdir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<bool> {
                inv.ensure_not_render("floatsuite.workspace.mkdir")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (p, _) = resolve_workspace_path(&raw, &state, false, true)
                    .map_err(|e| throw_err(&ctx, e))?;
                if state.is_dry_run() {
                    return Ok(true);
                }
                fs::create_dir_all(&p)
                    .map_err(|e| throw_err(&ctx, format!("创建工作区目录失败: {e}")))?;
                Ok(true)
            })?,
        )?;
    }

    for alias in ["remove", "delete"] {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            alias,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, raw: String, opts: Opt<Value<'js>>| -> Result<bool> {
                    inv.ensure_not_render("floatsuite.workspace.remove")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let recursive = match opts.0 {
                        Some(v) if v.is_object() => {
                            let o = v.into_object().expect("checked object");
                            opt_bool(&o, "recursive", false)?
                        }
                        _ => false,
                    };
                    let (p, _) = resolve_workspace_path(&raw, &state, false, true)
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        state
                            .dry_run_file_overlay()
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(p, None);
                        return Ok(true);
                    }
                    if !p.exists() {
                        return Ok(false);
                    }
                    let res = if p.is_dir() {
                        if recursive {
                            fs::remove_dir_all(&p)
                        } else {
                            fs::remove_dir(&p)
                        }
                    } else {
                        fs::remove_file(&p)
                    };
                    res.map_err(|e| throw_err(&ctx, format!("删除工作区路径失败: {e}")))?;
                    Ok(true)
                },
            )?,
        )?;
    }

    {
        let state = state.clone();
        ws.set(
            "list",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      raw: Opt<String>,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    let (recursive, max_depth, max_entries) = match opts.0 {
                        Some(v) if v.is_object() => {
                            let o = v.into_object().expect("checked object");
                            (
                                opt_bool(&o, "recursive", false)?,
                                opt_u64(&o, "maxDepth", 6)?.clamp(1, 16) as usize,
                                opt_u64(&o, "maxEntries", 500)?.clamp(1, 5000) as usize,
                            )
                        }
                        _ => (false, 6, 500),
                    };
                    let (dir, base_rel) = resolve_workspace_path(
                        raw.0.as_deref().unwrap_or(""),
                        &state,
                        true,
                        false,
                    )
                    .map_err(|e| throw_err(&ctx, e))?;
                    let ws_root = state
                        .workspace_root()
                        .map(|r| fs::canonicalize(&r).unwrap_or(r))
                        .unwrap_or_else(|| dir.clone());
                    let mut items: Vec<(String, String, String, bool, u64, f64)> = Vec::new();

                    fn walk_dir(
                        cur: &std::path::Path,
                        ws_root: &std::path::Path,
                        depth: usize,
                        recursive: bool,
                        max_depth: usize,
                        max_entries: usize,
                        items: &mut Vec<(String, String, String, bool, u64, f64)>,
                    ) {
                        let Ok(rd) = fs::read_dir(cur) else {
                            return;
                        };
                        let mut children: Vec<_> = rd.flatten().collect();
                        children.sort_by_key(|e| e.file_name());
                        for entry in children {
                            if items.len() >= max_entries {
                                return;
                            }
                            let path = entry.path();
                            let name = entry.file_name().to_string_lossy().into_owned();
                            let meta = entry.metadata().ok();
                            let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                            if recursive
                                && is_dir
                                && matches!(
                                    name.as_str(),
                                    ".git" | "node_modules" | "target" | ".venv" | "__pycache__"
                                )
                            {
                                continue;
                            }
                            let size = meta.as_ref().map_or(0, |m| m.len());
                            let mtime = meta
                                .as_ref()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as f64)
                                .unwrap_or(0.0);
                            let rel = path
                                .strip_prefix(ws_root)
                                .unwrap_or(&path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            items.push((name, path.display().to_string(), rel, is_dir, size, mtime));
                            if recursive && is_dir && depth < max_depth {
                                walk_dir(
                                    &path,
                                    ws_root,
                                    depth + 1,
                                    recursive,
                                    max_depth,
                                    max_entries,
                                    items,
                                );
                            }
                        }
                    }

                    if dir.is_dir() {
                        walk_dir(&dir, &ws_root, 1, recursive, max_depth, max_entries, &mut items);
                    }
                    // Include synthetic dry-run overlay files created under `dir`.
                    if state.is_dry_run() {
                        let guard = state
                            .dry_run_file_overlay()
                            .read()
                            .unwrap_or_else(|e| e.into_inner());
                        for (p, content_opt) in guard.iter() {
                            if items.len() >= max_entries {
                                break;
                            }
                            let Some(bytes) = content_opt else {
                                continue;
                            };
                            let Ok(rel_from_ws) = p.strip_prefix(&ws_root) else {
                                continue;
                            };
                            let rel_str = rel_from_ws.to_string_lossy().replace('\\', "/");
                            let in_dir = if base_rel.is_empty() {
                                recursive || !rel_str.contains('/')
                            } else {
                                let prefix = format!("{base_rel}/");
                                rel_str.strip_prefix(&prefix).is_some_and(|rest| {
                                    recursive || !rest.contains('/')
                                })
                            };
                            if in_dir && !items.iter().any(|it| it.2 == rel_str) {
                                let name = p
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| rel_str.clone());
                                items.push((
                                    name,
                                    p.display().to_string(),
                                    rel_str,
                                    false,
                                    bytes.len() as u64,
                                    0.0,
                                ));
                            }
                        }
                        items.sort_by(|a, b| a.2.cmp(&b.2));
                    }

                    let arr = Array::new(ctx.clone())?;
                    for (i, (name, path, rel, is_dir, size, mtime)) in items.into_iter().enumerate() {
                        let o = Object::new(ctx.clone())?;
                        o.set("name", name)?;
                        o.set("path", path)?;
                        o.set("relativePath", rel)?;
                        o.set("isFile", !is_dir)?;
                        o.set("isDir", is_dir)?;
                        o.set("size", size as f64)?;
                        o.set("modifiedAt", mtime)?;
                        arr.set(i, o)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        ws.set(
            "open",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, raw: String| -> Result<bool> {
                inv.ensure_not_render("floatsuite.workspace.open")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (_, rel) = resolve_workspace_path(&raw, &state, false, false)
                    .map_err(|e| throw_err(&ctx, e))?;
                state.emit_host_event(PluginHostEvent::OpenWorkspaceFile {
                    relative_path: rel,
                });
                Ok(true)
            })?,
        )?;
    }

    Ok(ws)
}

fn build_env_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let env = Object::new(ctx.clone())?;
    env.set(
        "get",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, name: String| -> Result<Value<'js>> {
            match std::env::var(&name) {
                Ok(v) => Ok(rquickjs::String::from_str(ctx, &v)?.into_value()),
                Err(_) => Ok(Value::new_null(ctx)),
            }
        })?,
    )?;
    env.set(
        "all",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> Result<Value<'js>> {
            let obj = Object::new(ctx)?;
            for (k, v) in std::env::vars() {
                let _ = obj.set(k.as_str(), v.as_str());
            }
            Ok(obj.into_value())
        })?,
    )?;
    {
        let state = state.clone();
        env.set(
            "workspaceDir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                match state.workspace_root() {
                    Some(p) => Ok(rquickjs::String::from_str(ctx, &p.display().to_string())?
                        .into_value()),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        env.set(
            "pluginDir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                match state.bundle_root_opt(&inv.get()) {
                    Some(p) => Ok(rquickjs::String::from_str(ctx, &p.display().to_string())?
                        .into_value()),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        env.set(
            "pluginHomeDir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                match state.home_dir_path(&inv.get()) {
                    Ok(p) => Ok(rquickjs::String::from_str(ctx, &p.display().to_string())?
                        .into_value()),
                    Err(_) => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }
    {
        let state = state.clone();
        env.set(
            "proxyAddr",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                match state.proxy_addr() {
                    Some(addr) => Ok(rquickjs::String::from_str(ctx, &addr)?.into_value()),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }
    env.set(
        "os",
        Function::new(ctx.clone(), || -> &'static str { std::env::consts::OS })?,
    )?;
    env.set(
        "arch",
        Function::new(ctx.clone(), || -> &'static str { std::env::consts::ARCH })?,
    )?;
    Ok(env)
}

/// Installs `fs.exec`, `fs.shell`, `fs.file`, `fs.env`, and `fs.sleep`.
pub(crate) fn install_sys_api<'js>(
    ctx: &Ctx<'js>,
    fs_obj: &Object<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<()> {
    // fs.exec(program, args?, opts?) + fs.exec.isAllowed() + fs.exec.which(program)
    {
        let inv_call = inv.clone();
        let state_call = state.clone();
        let exec_fn = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  program: String,
                  args_val: Opt<Value<'js>>,
                  opts_val: Opt<Value<'js>>|
                  -> Result<Value<'js>> {
                inv_call
                    .ensure_exec_hook_allowed("floatsuite.exec")
                    .map_err(|e| throw_err(&ctx, e))?;
                let mut args = Vec::new();
                let mut effective_opts = opts_val.0;
                if let Some(a) = args_val.0 {
                    if let Some(arr) = a.as_array() {
                        for i in 0..arr.len() {
                            let el: Value = arr.get(i)?;
                            if let Some(s) = el.as_string() {
                                args.push(s.to_string()?);
                            } else if let Some(n) = el.as_int() {
                                args.push(n.to_string());
                            } else if let Some(f) = el.as_float() {
                                args.push(f.to_string());
                            }
                        }
                    } else if a.is_object() && effective_opts.is_none() {
                        effective_opts = Some(a);
                    }
                }
                run_command_impl(&ctx, program, args, effective_opts, &inv_call, &state_call)
            },
        )?;
        if let Some(exec_obj) = exec_fn.as_object() {
            let state_allowed = state.clone();
            exec_obj.set(
                "isAllowed",
                Function::new(ctx.clone(), move || -> bool {
                    state_allowed.runtime_config().allow_exec
                })?,
            )?;
            let inv_which = inv.clone();
            let state_which = state.clone();
            exec_obj.set(
                "which",
                Function::new(
                    ctx.clone(),
                    move |ctx: Ctx<'js>, program: String| -> Result<Value<'js>> {
                        inv_which
                            .ensure_not_render("floatsuite.exec.which")
                            .map_err(|e| throw_err(&ctx, e))?;
                        let trimmed = program.trim();
                        if trimmed.is_empty() {
                            return Ok(Value::new_null(ctx));
                        }
                        if state_which.is_dry_run() {
                            let stub = format!("/dry-run/bin/{trimmed}");
                            return Ok(rquickjs::String::from_str(ctx, &stub)?.into_value());
                        }
                        match resolve_executable_in_path(trimmed) {
                            Some(found) => Ok(rquickjs::String::from_str(ctx, &found)?.into_value()),
                            None => Ok(Value::new_null(ctx)),
                        }
                    },
                )?,
            )?;
        }
        fs_obj.set("exec", exec_fn)?;
    }

    // fs.shell(command, opts?) + fs.shell.isAllowed()
    {
        let inv_call = inv.clone();
        let state_call = state.clone();
        let shell_fn = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, command: String, opts_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                inv_call
                    .ensure_exec_hook_allowed("floatsuite.shell")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (prog, args) = if cfg!(target_os = "windows") {
                    ("cmd".to_owned(), vec!["/C".to_owned(), command])
                } else {
                    ("sh".to_owned(), vec!["-c".to_owned(), command])
                };
                run_command_impl(&ctx, prog, args, opts_val.0, &inv_call, &state_call)
            },
        )?;
        if let Some(shell_obj) = shell_fn.as_object() {
            let state_allowed = state.clone();
            shell_obj.set(
                "isAllowed",
                Function::new(ctx.clone(), move || -> bool {
                    state_allowed.runtime_config().allow_exec
                })?,
            )?;
        }
        fs_obj.set("shell", shell_fn)?;
    }

    fs_obj.set("file", build_file_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set("workspace", build_workspace_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set("env", build_env_obj(ctx, inv.clone(), state.clone())?)?;

    // fs.sleep(ms)
    {
        let inv = inv.clone();
        let state = state.clone();
        fs_obj.set(
            "sleep",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, ms: f64| -> Result<bool> {
                inv.ensure_not_render("fs.sleep")
                    .map_err(|e| throw_err(&ctx, e))?;
                if !ms.is_finite() || ms <= 0.0 {
                    return Ok(true);
                }
                if state.is_dry_run() {
                    return Ok(true);
                }
                let req_ms = (ms as u64).min(MAX_EXEC_TIMEOUT_MS);
                let dur = inv
                    .remaining_timeout(req_ms)
                    .map_err(|e| throw_err(&ctx, e))?;
                let deadline = Instant::now() + dur;
                while Instant::now() < deadline {
                    if inv.is_cancelled() {
                        return Err(throw_err(&ctx, "sleep cancelled"));
                    }
                    let step = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(15));
                    thread::sleep(step);
                }
                Ok(true)
            })?,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use rquickjs::{Context, Runtime};

    use crate::host_api::{HookKind, PluginHostMode, install_host_api};

    fn eval_js<T>(
        state: PluginStateStore,
        hook_kind: HookKind,
        timeout_ms: u64,
        cancel: Option<Arc<AtomicBool>>,
        script: &str,
    ) -> std::result::Result<T, String>
    where
        for<'js> T: rquickjs::FromJs<'js>,
    {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("sys-test", hook_kind, timeout_ms, cancel);
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink, state).expect("install");
            c.eval::<T, _>(script).map_err(|e| {
                let exc = c.catch();
                if let Some(obj) = exc.as_object()
                    && let Ok(msg) = obj.get::<_, String>("message")
                {
                    return msg;
                }
                e.to_string()
            })
        })
    }

    #[test]
    fn exec_shell_respects_timeout_kills_child_and_dry_run_mocks() {
        let state = PluginStateStore::new();
        let ok: bool = eval_js(
            state.clone(),
            HookKind::Event,
            5_000,
            None,
            r#"(function() {
                const r = fs.shell("echo hello-plugin");
                if (!r.ok || r.code !== 0 || !r.stdout.includes("hello-plugin")) {
                    throw new Error("shell echo failed: " + JSON.stringify(r));
                }
                const slow = fs.shell("sleep 5", { timeoutMs: 120 });
                if (!slow.timedOut || slow.ok) {
                    throw new Error("expected timeout: " + JSON.stringify(slow));
                }
                const grand = fs.shell("sh -c 'sleep 30'", { timeoutMs: 120 });
                if (!grand.timedOut || grand.ok || grand.durationMs > 1500) {
                    throw new Error("grandchild leaked or blocked worker: " + JSON.stringify(grand));
                }
                return true;
            })()"#,
        )
        .expect("exec/shell ok");
        assert!(ok);

        let dry = PluginStateStore::new();
        dry.set_mode(PluginHostMode::DryRun);
        let dry_ok: bool = eval_js(
            dry,
            HookKind::Event,
            2_000,
            None,
            r#"(function() {
                const r = fs.exec("nonexistent_binary_xyz_123", ["a"]);
                if (!r.ok || !r.dryRun) throw new Error("dryRun exec failed");
                return true;
            })()"#,
        )
        .expect("dry exec ok");
        assert!(dry_ok);
    }

    #[test]
    fn file_and_env_read_write_live_and_isolate_writes_in_dry_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = PluginStateStore::new();
        state.set_workspace_root(Some(dir.path().to_path_buf()));
        state.set_proxy_addr(Some("http://127.0.0.1:8080".to_owned()));

        let ok: bool = eval_js(
            state,
            HookKind::Event,
            5_000,
            None,
            r#"(function() {
                if (!fs.env.workspaceDir() || fs.env.proxyAddr() !== "http://127.0.0.1:8080") {
                    throw new Error("env mismatch");
                }
                fs.file.writeText("notes/test.txt", "line1\n");
                fs.file.appendText("notes/test.txt", "line2\n");
                if (!fs.file.exists("notes/test.txt")) throw new Error("exists failed");
                const lines = fs.file.readLines("notes/test.txt");
                if (lines.length !== 2 || lines[1] !== "line2") throw new Error("readLines failed");
                const st = fs.file.stat("notes/test.txt");
                if (!st.isFile || st.size === 0) throw new Error("stat failed");
                const list = fs.file.list("notes");
                if (list.length !== 1 || list[0].name !== "test.txt") throw new Error("list failed");
                if (!fs.file.remove("notes/test.txt")) throw new Error("remove failed");
                if (fs.file.exists("notes/test.txt")) throw new Error("still exists after remove");
                return true;
            })()"#,
        )
        .expect("live file ok");
        assert!(ok);

        // DryRun writes stay in memory overlay without creating file on disk.
        let dry = PluginStateStore::new();
        dry.set_mode(PluginHostMode::DryRun);
        dry.set_workspace_root(Some(dir.path().to_path_buf()));
        let dry_ok: bool = eval_js(
            dry,
            HookKind::Event,
            5_000,
            None,
            r#"(function() {
                fs.file.writeText("virtual.txt", "in-mem");
                if (fs.file.readText("virtual.txt") !== "in-mem") throw new Error("overlay read");
                return true;
            })()"#,
        )
        .expect("dry file ok");
        assert!(dry_ok);
        assert!(!dir.path().join("virtual.txt").exists());
    }

    #[test]
    fn sleep_aborts_promptly_on_cancel_and_throws_in_render() {
        let state = PluginStateStore::new();
        let err = eval_js::<bool>(state.clone(), HookKind::Render, 500, None, "fs.sleep(10)")
            .expect_err("render must block sleep");
        assert!(err.contains("cannot be called inside render()"));

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            cancel_bg.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let err2 = eval_js::<bool>(state, HookKind::Task, 5_000, Some(cancel), "fs.sleep(4000)")
            .expect_err("cancelled sleep must abort");
        assert!(err2.contains("cancelled"));
        assert!(started.elapsed() < Duration::from_millis(400));
        t.join().expect("join");
    }

    #[test]
    fn dry_run_append_validates_target_before_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("a_dir");
        fs::create_dir_all(&sub).expect("mkdir");

        let dry = PluginStateStore::new();
        dry.set_mode(PluginHostMode::DryRun);

        let err = write_file_bytes_with_overlay(&sub, b"hello", true, &dry)
            .expect_err("appending to directory in DryRun must return an error");
        assert!(err.contains("not a file"), "unexpected err: {err}");

        // Appending to nonexistent file in DryRun succeeds in overlay without touching disk.
        let missing = dir.path().join("new_append.txt");
        write_file_bytes_with_overlay(&missing, b"part1", true, &dry).expect("append 1");
        write_file_bytes_with_overlay(&missing, b"+part2", true, &dry).expect("append 2");
        assert!(!missing.exists());
        assert_eq!(
            read_file_bytes_with_overlay(&missing, &dry).expect("read overlay"),
            b"part1+part2"
        );
    }

    #[test]
    fn live_append_enforces_size_cap_and_read_capped_uses_take_bound() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f = dir.path().join("capped.bin");
        fs::write(&f, b"0123456789").expect("write");

        // read_capped_file enforces explicit cap using Take(cap + 1)
        assert_eq!(read_capped_file(&f, 10).expect("exact cap"), b"0123456789");
        let err = read_capped_file(&f, 9).expect_err("over cap must fail");
        assert!(err.contains("exceeds"), "unexpected err: {err}");

        // Live append enforces MAX_FILE_IO_BYTES total cap without writing a full 64 MiB buffer
        // (sparse file on Unix/NTFS or direct metadata len check).
        let big = dir.path().join("sparse.bin");
        let file = fs::File::create(&big).expect("create");
        file.set_len(MAX_FILE_IO_BYTES as u64).expect("set_len");
        drop(file);

        let live = PluginStateStore::new();
        let append_err = write_file_bytes_with_overlay(&big, b"x", true, &live)
            .expect_err("live append exceeding 64 MiB total must fail");
        assert!(append_err.contains("exceeds"), "unexpected err: {append_err}");
    }

    #[test]
    fn workspace_fs_sdk_read_write_jail_protection_open_and_dry_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = PluginStateStore::new();
        state.set_workspace_root(Some(dir.path().to_path_buf()));
        let opened: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let opened_cb = Arc::clone(&opened);
        state.set_host_event_sink(Some(Arc::new(move |ev| {
            if let PluginHostEvent::OpenWorkspaceFile { relative_path } = ev {
                opened_cb.lock().unwrap().push(relative_path);
            }
        })));

        let ok: bool = eval_js(
            state.clone(),
            HookKind::Task,
            5_000,
            None,
            r##"
            if (!floatsuite.workspace.root() || !floatsuite.workspace.name()) throw new Error("missing root/name");
            const wr = floatsuite.workspace.writeText("reports/api-map.md", "# API Map\n");
            if (wr.relativePath !== "reports/api-map.md") throw new Error("bad rel: " + wr.relativePath);
            floatsuite.workspace.appendText("reports/api-map.md", "- POST /v1/login\n");
            const md = floatsuite.workspace.readText("reports/api-map.md");
            if (!md.includes("POST /v1/login")) throw new Error("bad read: " + md);
            floatsuite.workspace.writeJson("reports/endpoints.json", { count: 1, items: ["/v1/login"] });
            const js = floatsuite.workspace.readJson("reports/endpoints.json");
            if (js.count !== 1) throw new Error("bad json");
            const def = floatsuite.workspace.readJson("reports/missing.json", { empty: true });
            if (!def.empty) throw new Error("bad default json");
            const entries = floatsuite.workspace.list("reports");
            if (entries.length !== 2) throw new Error("bad list len: " + entries.length);
            const st = floatsuite.workspace.stat("reports/api-map.md");
            if (!st || !st.isFile || st.relativePath !== "reports/api-map.md") throw new Error("bad stat");
            floatsuite.workspace.open("reports/api-map.md");
            // Escape and protected internal files must be rejected:
            let escaped = false;
            try { floatsuite.workspace.writeText("../outside.txt", "bad"); } catch (_) { escaped = true; }
            if (!escaped) throw new Error("must block .. escape");
            let protectedBlocked = false;
            try { floatsuite.workspace.writeText(".floatsuite/history.flow", "corrupt"); } catch (_) { protectedBlocked = true; }
            if (!protectedBlocked) throw new Error("must block history.flow write");
            let cfgBlocked = false;
            try { floatsuite.workspace.writeText(".floatsuite/config/ai.toml", "bad"); } catch (_) { cfgBlocked = true; }
            if (!cfgBlocked) throw new Error("must block config write");
            floatsuite.workspace.remove("reports/endpoints.json");
            if (floatsuite.workspace.exists("reports/endpoints.json")) throw new Error("must be removed");
            true
            "##,
        )
        .expect("workspace fs sdk live test must pass");
        assert!(ok);
        assert!(dir.path().join("reports/api-map.md").exists());
        assert_eq!(opened.lock().unwrap().as_slice(), &["reports/api-map.md"]);

        // Write inside render() must be blocked
        let render_err = eval_js::<bool>(
            state.clone(),
            HookKind::Render,
            1_000,
            None,
            r#"floatsuite.workspace.writeText("reports/x.txt", "hi"); true"#,
        )
        .expect_err("workspace write in render() must fail");
        assert!(render_err.contains("render()"));

        // DryRun writes stay strictly in memory overlay without touching disk
        let dry = PluginStateStore::new();
        dry.set_mode(PluginHostMode::DryRun);
        dry.set_workspace_root(Some(dir.path().to_path_buf()));
        let dry_ok: bool = eval_js(
            dry,
            HookKind::Task,
            5_000,
            None,
            r#"
            floatsuite.workspace.writeText("dry/out.txt", "ephemeral");
            const txt = floatsuite.workspace.readText("dry/out.txt");
            const listed = floatsuite.workspace.list("dry");
            txt === "ephemeral" && listed.length === 1 && listed[0].relativePath === "dry/out.txt"
            "#,
        )
        .expect("dry-run workspace overlay must work");
        assert!(dry_ok);
        assert!(!dir.path().join("dry/out.txt").exists());
    }

    #[test]
    fn resolve_workspace_path_protects_plugins_session_mcp_and_agents_md() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = PluginStateStore::new();
        state.set_workspace_root(Some(dir.path().to_path_buf()));

        for protected in [
            ".floatsuite",
            ".floatsuite/plugins",
            ".floatsuite/plugins/evil.js",
            ".floatsuite/session.json",
            ".floatsuite/conf/session.json",
            ".floatsuite/mcp.json",
            ".floatsuite/agents.md",
            ".floatsuite/AGENTS.md",
            ".floatsuite/config/ai.toml",
        ] {
            assert!(
                resolve_workspace_path(protected, &state, false, true).is_err(),
                "expected write to protected path {protected:?} to fail"
            );
        }

        // Normal workspace paths remain writable.
        assert!(resolve_workspace_path("reports/out.md", &state, false, true).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_workspace_path_blocks_internal_protected_alias_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;

        let outer = tempfile::tempdir().expect("outer");
        let ws = outer.path().join("ws");
        fs::create_dir_all(ws.join(".floatsuite/config")).expect("mkdir config");
        fs::create_dir_all(ws.join(".floatsuite/plugins")).expect("mkdir plugins");
        fs::create_dir_all(ws.join("reports")).expect("mkdir reports");

        let outside_nonexistent = outer.path().join("outside_new.txt");
        let outside_dir = outer.path().join("outside_dir");
        fs::create_dir_all(&outside_dir).expect("mkdir outside");

        symlink(ws.join(".floatsuite/config"), ws.join("alias_cfg")).expect("symlink cfg");
        symlink(ws.join(".floatsuite/plugins"), ws.join("alias_plugins")).expect("symlink plugins");
        symlink(&outside_nonexistent, ws.join("dangling_out")).expect("symlink dangling");
        symlink(&outside_dir, ws.join("escape_dir")).expect("symlink escape");
        symlink(ws.join("reports"), ws.join("alias_reports")).expect("symlink benign");

        let state = PluginStateStore::new();
        state.set_workspace_root(Some(ws.clone()));

        assert!(
            resolve_workspace_path("alias_cfg/ai.toml", &state, false, true).is_err(),
            "internal symlink to .floatsuite/config must be blocked for write"
        );
        assert!(
            resolve_workspace_path("alias_plugins/pwn.js", &state, false, true).is_err(),
            "internal symlink to .floatsuite/plugins must be blocked for write"
        );
        assert!(
            resolve_workspace_path("dangling_out", &state, false, true).is_err(),
            "dangling symlink pointing outside workspace must be blocked for write"
        );
        assert!(
            resolve_workspace_path("dangling_out", &state, false, false).is_err(),
            "dangling symlink pointing outside workspace must also be blocked for read"
        );
        assert!(
            resolve_workspace_path("escape_dir/file.txt", &state, false, true).is_err(),
            "escaping directory symlink must be blocked"
        );
        assert!(
            resolve_workspace_path("alias_reports/ok.md", &state, false, true).is_ok(),
            "benign internal symlink inside workspace remains allowed"
        );
        assert!(!outside_nonexistent.exists());
    }

    #[test]
    fn exec_allow_toggle_hot_path_block_which_and_plugin_home_env() {
        let home_root = tempfile::tempdir().expect("home root");
        let state = PluginStateStore::new();
        state.attach_plugin_home_dir(Some(home_root.path().to_path_buf()));

        // Default allow_exec = true; isAllowed() works inside render()!
        let allowed_in_render: bool = eval_js(
            state.clone(),
            HookKind::Render,
            2_000,
            None,
            r#"floatsuite.exec.isAllowed() && floatsuite.shell.isAllowed()"#,
        )
        .expect("isAllowed in render");
        assert!(allowed_in_render);

        // Proxy hot-path onRequest / onResponse must reject exec & shell
        let req_err = eval_js::<bool>(
            state.clone(),
            HookKind::Request,
            2_000,
            None,
            r#"(function() { floatsuite.exec("echo", ["hi"]); return true; })()"#,
        )
        .expect_err("exec in onRequest must fail");
        assert!(req_err.contains("onRequest()/onResponse()"), "got: {req_err}");

        let res_err = eval_js::<bool>(
            state.clone(),
            HookKind::Response,
            2_000,
            None,
            r#"(function() { floatsuite.shell("echo hi"); return true; })()"#,
        )
        .expect_err("shell in onResponse must fail");
        assert!(res_err.contains("onRequest()/onResponse()"), "got: {res_err}");

        // which() finds a real system shell and returns null for nonexistent binaries; env.pluginHomeDir() works
        let which_ok: bool = eval_js(
            state.clone(),
            HookKind::Event,
            2_000,
            None,
            r#"(function() {
                const probe = floatsuite.env.os() === "windows" ? "cmd" : "sh";
                const found = floatsuite.exec.which(probe);
                if (!found || found.length === 0) throw new Error("expected which(" + probe + ")");
                if (floatsuite.exec.which("definitely_nonexistent_bin_987654") !== null) {
                    throw new Error("expected null for nonexistent bin");
                }
                const hd = floatsuite.env.pluginHomeDir();
                if (!hd || !hd.includes("sys-test")) {
                    throw new Error("unexpected pluginHomeDir: " + hd);
                }
                return true;
            })()"#,
        )
        .expect("which & pluginHomeDir ok");
        assert!(which_ok);

        // Disabling runtime.allow_exec blocks both exec and shell immediately
        let cfg = floatsuite_core::workspace::PluginRuntimeConfig {
            allow_exec: false,
            ..Default::default()
        };
        state.set_runtime_config(cfg);

        let allowed_after: bool = eval_js(
            state.clone(),
            HookKind::Render,
            2_000,
            None,
            r#"floatsuite.exec.isAllowed() || floatsuite.shell.isAllowed()"#,
        )
        .expect("isAllowed after disable");
        assert!(!allowed_after);

        let blocked_err = eval_js::<bool>(
            state.clone(),
            HookKind::Task,
            2_000,
            None,
            r#"(function() { floatsuite.exec("echo", ["nope"]); return true; })()"#,
        )
        .expect_err("exec must be blocked when allow_exec = false");
        assert!(blocked_err.contains("runtime.allow_exec"), "got: {blocked_err}");

        // DryRun which() returns deterministic stub without scanning PATH
        let dry = PluginStateStore::new();
        dry.set_mode(PluginHostMode::DryRun);
        let dry_which: String = eval_js(
            dry,
            HookKind::Task,
            2_000,
            None,
            r#"floatsuite.exec.which("java")"#,
        )
        .expect("dry which");
        assert_eq!(dry_which, "/dry-run/bin/java");
    }
}
