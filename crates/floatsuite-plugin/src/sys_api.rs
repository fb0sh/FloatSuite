//! Unrestricted local system, process execution, file I/O, environment, and sleep APIs for
//! QuickJS plugins:
//! - `fs.exec(program, args?, opts?)` / `fs.shell(command, opts?)`
//! - `fs.file.{readText, readBytes, readLines, readJson, writeText, writeBytes, appendText, exists, stat, list, mkdir, remove}`
//! - `fs.env.{get, all, workspaceDir, pluginDir, proxyAddr, os, arch}`
//! - `fs.sleep(ms)`

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};

use crate::host_api::{
    ActiveInvocationContext, PluginStateStore, bytes_to_js, throw_err, value_to_bytes,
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

fn run_command_impl<'js>(
    ctx: &Ctx<'js>,
    program: String,
    args: Vec<String>,
    opts_val: Option<Value<'js>>,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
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
    // fs.exec(program, args?, opts?)
    {
        let inv = inv.clone();
        let state = state.clone();
        fs_obj.set(
            "exec",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      program: String,
                      args_val: Opt<Value<'js>>,
                      opts_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("fs.exec")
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
                    run_command_impl(&ctx, program, args, effective_opts, &inv, &state)
                },
            )?,
        )?;
    }

    // fs.shell(command, opts?)
    {
        let inv = inv.clone();
        let state = state.clone();
        fs_obj.set(
            "shell",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, command: String, opts_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    inv.ensure_not_render("fs.shell")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let (prog, args) = if cfg!(target_os = "windows") {
                        ("cmd".to_owned(), vec!["/C".to_owned(), command])
                    } else {
                        ("sh".to_owned(), vec!["-c".to_owned(), command])
                    };
                    run_command_impl(&ctx, prog, args, opts_val.0, &inv, &state)
                },
            )?,
        )?;
    }

    fs_obj.set("file", build_file_obj(ctx, inv.clone(), state.clone())?)?;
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
}
