//! Safe cross-platform archive inspection, extraction, and packaging for QuickJS plugins
//! (`floatsuite.archive.{listZip, unzip, untarGz, zip}`).
//!
//! Security & resource invariants:
//! - Strict Zip-Slip / Tar-Slip protection: rejects `..`, absolute paths, Windows drive prefixes,
//!   and symlinks / special device entries.
//! - Hard bounds on extracted file count (default 2,000 / hard max 20,000) and total uncompressed
//!   bytes (default 128 MiB / hard max 512 MiB) to defend against zip bombs.
//! - Extraction & creation are blocked in `render()` / `onSearch()` / `load`, and isolated in
//!   `DryRun` mode (returns deterministic `{ dryRun: true }` without touching disk).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::host_api::{ActiveInvocationContext, PluginStateStore, throw_err};

const DEFAULT_MAX_FILES: usize = 2_000;
const HARD_MAX_FILES: usize = 20_000;
const DEFAULT_MAX_BYTES: u64 = 128 * 1024 * 1024;
const HARD_MAX_BYTES: u64 = 512 * 1024 * 1024;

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

fn resolve_path(raw: &str, state: &PluginStateStore, plugin_id: &str) -> PathBuf {
    let expanded = expand_tilde(raw.trim());
    if expanded.is_absolute() {
        expanded
    } else {
        state
            .workspace_root()
            .or_else(|| state.bundle_root_opt(plugin_id))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
            .join(expanded)
    }
}

fn opt_u64<'js>(opts: &Option<Value<'js>>, key: &str, default: u64) -> Result<u64> {
    let Some(v) = opts.as_ref() else {
        return Ok(default);
    };
    let Some(obj) = v.as_object() else {
        return Ok(default);
    };
    let val: Value = obj.get(key)?;
    if val.is_undefined() || val.is_null() {
        return Ok(default);
    }
    if let Some(i) = val.as_int() {
        return Ok(i.max(0) as u64);
    }
    if let Some(f) = val.as_float()
        && f.is_finite()
        && f >= 0.0
    {
        return Ok(f as u64);
    }
    Ok(default)
}

fn sanitize_archive_rel_path(raw: &str, strip_components: usize) -> std::result::Result<Option<PathBuf>, String> {
    let cleaned = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(&cleaned).components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_string_lossy();
                if s.is_empty() || s.contains('\0') {
                    return Err(format!("invalid archive entry name '{raw}'"));
                }
                if s.contains(':') {
                    return Err(format!("archive entry contains forbidden drive prefix '{raw}'"));
                }
                parts.push(os.to_str().ok_or_else(|| format!("non-UTF8 archive path '{raw}'"))?);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("archive entry escapes destination directory: '{raw}'"));
            }
        }
    }
    if parts.len() <= strip_components {
        return Ok(None);
    }
    let mut out = PathBuf::new();
    for seg in &parts[strip_components..] {
        out.push(seg);
    }
    Ok(Some(out))
}

fn copy_capped<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    remaining_budget: u64,
    entry_name: &str,
) -> std::result::Result<u64, String> {
    let mut written: u64 = 0;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("failed reading archive entry '{entry_name}': {e}"))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > remaining_budget {
            return Err(format!(
                "archive extraction exceeded max uncompressed byte limit while reading '{entry_name}'"
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("failed writing extracted file '{entry_name}': {e}"))?;
    }
    Ok(written)
}

fn ensure_no_symlink_escape(dest_root: &Path, rel: &Path) -> std::result::Result<(), String> {
    let mut cur = dest_root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "archive extraction blocked: destination component '{}' is a symlink",
                    cur.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "archive extraction failed checking '{}': {e}",
                    cur.display()
                ));
            }
        }
    }
    Ok(())
}

fn unzip_impl(
    zip_path: &Path,
    dest_dir: &Path,
    strip_components: usize,
    max_files: usize,
    max_bytes: u64,
) -> std::result::Result<(usize, u64, Vec<String>), String> {
    let file = File::open(zip_path)
        .map_err(|e| format!("archive.unzip: cannot open '{}': {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("archive.unzip: invalid zip '{}': {e}", zip_path.display()))?;
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("archive.unzip: cannot create '{}': {e}", dest_dir.display()))?;
    let dest_canon = fs::canonicalize(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());

    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut entries = Vec::new();

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("archive.unzip: entry #{i} error: {e}"))?;
        let raw_name = entry.name().to_owned();
        if entry.is_symlink() {
            return Err(format!("archive.unzip: symlink entry rejected: '{raw_name}'"));
        }
        let Some(rel) = sanitize_archive_rel_path(&raw_name, strip_components)? else {
            continue;
        };
        ensure_no_symlink_escape(&dest_canon, &rel)?;
        let target = dest_canon.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| format!("archive.unzip: mkdir '{}' failed: {e}", target.display()))?;
            continue;
        }
        file_count += 1;
        if file_count > max_files {
            return Err(format!(
                "archive.unzip: exceeded max file limit ({max_files})"
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("archive.unzip: mkdir '{}' failed: {e}", parent.display()))?;
        }
        let mut out = File::create(&target)
            .map_err(|e| format!("archive.unzip: create '{}' failed: {e}", target.display()))?;
        let budget = max_bytes.saturating_sub(total_bytes);
        let written = match copy_capped(&mut entry, &mut out, budget, &raw_name) {
            Ok(w) => w,
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(&target);
                return Err(e);
            }
        };
        total_bytes = total_bytes.saturating_add(written);
        entries.push(rel.to_string_lossy().replace('\\', "/"));
    }

    Ok((file_count, total_bytes, entries))
}

fn read_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn parse_tar_octal(bytes: &[u8]) -> std::result::Result<u64, String> {
    let s = read_cstr(bytes);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|e| format!("invalid tar octal header '{trimmed}': {e}"))
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> std::result::Result<bool, String> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err("truncated tar.gz stream".to_owned());
            }
            Ok(n) => filled += n,
            Err(e) => return Err(format!("tar.gz read error: {e}")),
        }
    }
    Ok(true)
}

fn skip_exact<R: Read>(r: &mut R, mut n: u64) -> std::result::Result<(), String> {
    let mut discard = [0u8; 8192];
    while n > 0 {
        let chunk = (n as usize).min(discard.len());
        let got = r
            .read(&mut discard[..chunk])
            .map_err(|e| format!("tar.gz skip error: {e}"))?;
        if got == 0 {
            return Err("truncated tar.gz payload".to_owned());
        }
        n -= got as u64;
    }
    Ok(())
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let mut rest = data;
    while !rest.is_empty() {
        let sp = rest.iter().position(|&b| b == b' ')?;
        let len_str = std::str::from_utf8(&rest[..sp]).ok()?;
        let rec_len: usize = len_str.parse().ok()?;
        if rec_len <= sp + 1 || rec_len > rest.len() {
            break;
        }
        let rec = &rest[sp + 1..rec_len];
        let rec_trimmed = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(val) = rec_trimmed.strip_prefix(b"path=") {
            return Some(String::from_utf8_lossy(val).into_owned());
        }
        rest = &rest[rec_len..];
    }
    None
}

fn untar_gz_impl(
    tar_gz_path: &Path,
    dest_dir: &Path,
    strip_components: usize,
    max_files: usize,
    max_bytes: u64,
) -> std::result::Result<(usize, u64, Vec<String>), String> {
    let file = File::open(tar_gz_path)
        .map_err(|e| format!("archive.untarGz: cannot open '{}': {e}", tar_gz_path.display()))?;
    let mut gz = GzDecoder::new(file);
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("archive.untarGz: cannot create '{}': {e}", dest_dir.display()))?;
    let dest_canon = fs::canonicalize(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());

    let mut header = [0u8; 512];
    let mut next_long_name: Option<String> = None;
    let mut next_pax_path: Option<String> = None;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut entries = Vec::new();

    while read_exact_or_eof(&mut gz, &mut header)? {
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let size = parse_tar_octal(&header[124..136])?;
        let pad = (512 - (size % 512)) % 512;
        let padded_skip = size
            .checked_add(pad)
            .ok_or_else(|| "archive.untarGz: tar entry size overflow".to_owned())?;
        let typeflag = header[156];

        match typeflag {
            b'L' => {
                if size > 64 * 1024 {
                    return Err("archive.untarGz: GNU long name exceeds 64 KiB".to_owned());
                }
                let mut buf = vec![0u8; size as usize];
                if size > 0 && !read_exact_or_eof(&mut gz, &mut buf)? {
                    return Err("truncated tar.gz GNU long name".to_owned());
                }
                skip_exact(&mut gz, pad)?;
                next_long_name = Some(read_cstr(&buf));
                continue;
            }
            b'x' => {
                if size > 64 * 1024 {
                    return Err("archive.untarGz: PAX header exceeds 64 KiB".to_owned());
                }
                let mut buf = vec![0u8; size as usize];
                if size > 0 && !read_exact_or_eof(&mut gz, &mut buf)? {
                    return Err("truncated tar.gz PAX header".to_owned());
                }
                skip_exact(&mut gz, pad)?;
                if let Some(p) = parse_pax_path(&buf) {
                    next_pax_path = Some(p);
                }
                continue;
            }
            b'g' => {
                skip_exact(&mut gz, padded_skip)?;
                continue;
            }
            b'1' | b'2' | b'3' | b'4' | b'6' => {
                return Err(format!(
                    "archive.untarGz: symlink or device entry rejected (typeflag={})",
                    typeflag as char
                ));
            }
            b'5' => {
                let raw_name = next_pax_path
                    .take()
                    .or_else(|| next_long_name.take())
                    .unwrap_or_else(|| {
                        let name = read_cstr(&header[0..100]);
                        let prefix = read_cstr(&header[345..500]);
                        if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
                    });
                next_long_name = None;
                if let Some(rel) = sanitize_archive_rel_path(&raw_name, strip_components)? {
                    ensure_no_symlink_escape(&dest_canon, &rel)?;
                    fs::create_dir_all(dest_canon.join(&rel)).map_err(|e| {
                        format!(
                            "archive.untarGz: mkdir '{}' failed: {e}",
                            dest_canon.join(&rel).display()
                        )
                    })?;
                }
                skip_exact(&mut gz, padded_skip)?;
                continue;
            }
            b'0' | 0 => {}
            _ => {
                next_long_name = None;
                next_pax_path = None;
                skip_exact(&mut gz, padded_skip)?;
                continue;
            }
        }

        let raw_name = if let Some(p) = next_pax_path.take() {
            next_long_name = None;
            p
        } else if let Some(p) = next_long_name.take() {
            p
        } else {
            let name = read_cstr(&header[0..100]);
            let prefix = read_cstr(&header[345..500]);
            if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
        };
        let Some(rel) = sanitize_archive_rel_path(&raw_name, strip_components)? else {
            skip_exact(&mut gz, padded_skip)?;
            continue;
        };
        ensure_no_symlink_escape(&dest_canon, &rel)?;

        // Legacy tar archives encode directories with typeflag `0` / `'0'` and a trailing `/`.
        if raw_name.ends_with('/') && size == 0 {
            fs::create_dir_all(dest_canon.join(&rel)).map_err(|e| {
                format!(
                    "archive.untarGz: mkdir '{}' failed: {e}",
                    dest_canon.join(&rel).display()
                )
            })?;
            skip_exact(&mut gz, padded_skip)?;
            continue;
        }

        file_count += 1;
        if file_count > max_files {
            return Err(format!(
                "archive.untarGz: exceeded max file limit ({max_files})"
            ));
        }
        let target = dest_canon.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("archive.untarGz: mkdir '{}' failed: {e}", parent.display()))?;
        }
        let mut out = File::create(&target)
            .map_err(|e| format!("archive.untarGz: create '{}' failed: {e}", target.display()))?;
        let budget = max_bytes.saturating_sub(total_bytes);
        let written = match copy_capped((&mut gz).take(size), &mut out, budget, &raw_name) {
            Ok(w) => w,
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(&target);
                return Err(e);
            }
        };
        if written < size {
            drop(out);
            let _ = fs::remove_file(&target);
            return Err(format!(
                "archive.untarGz: truncated payload for '{raw_name}' (expected {size} bytes, got {written})"
            ));
        }
        total_bytes = total_bytes.saturating_add(written);
        skip_exact(&mut gz, pad)?;
        entries.push(rel.to_string_lossy().replace('\\', "/"));
    }

    Ok((file_count, total_bytes, entries))
}

fn zip_impl(
    src_path: &Path,
    dest_zip_path: &Path,
    max_files: usize,
    max_bytes: u64,
) -> std::result::Result<(usize, u64), String> {
    if !src_path.exists() {
        return Err(format!("archive.zip: source '{}' does not exist", src_path.display()));
    }
    if let Some(parent) = dest_zip_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("archive.zip: mkdir '{}' failed: {e}", parent.display()))?;
    }
    let out_file = File::create(dest_zip_path)
        .map_err(|e| format!("archive.zip: create '{}' failed: {e}", dest_zip_path.display()))?;
    let dest_canon = fs::canonicalize(dest_zip_path).ok();
    let mut writer = ZipWriter::new(out_file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut files_written = 0usize;
    let mut bytes_written = 0u64;

    if src_path.is_file() {
        let name = src_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned());
        writer
            .start_file(&name, options)
            .map_err(|e| format!("archive.zip: start_file failed: {e}"))?;
        let mut f = File::open(src_path)
            .map_err(|e| format!("archive.zip: open '{}' failed: {e}", src_path.display()))?;
        let written = copy_capped(&mut f, &mut writer, max_bytes, &name)?;
        files_written = 1;
        bytes_written = written;
    } else {
        #[allow(clippy::too_many_arguments)]
        fn walk_zip(
            root: &Path,
            cur: &Path,
            dest_canon: Option<&Path>,
            writer: &mut ZipWriter<File>,
            options: SimpleFileOptions,
            max_files: usize,
            max_bytes: u64,
            files_written: &mut usize,
            bytes_written: &mut u64,
        ) -> std::result::Result<(), String> {
            let mut entries: Vec<_> = fs::read_dir(cur)
                .map_err(|e| format!("archive.zip: read_dir '{}' failed: {e}", cur.display()))?
                .flatten()
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let p = entry.path();
                if let Some(dc) = dest_canon
                    && fs::canonicalize(&p).ok().as_deref() == Some(dc)
                {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    walk_zip(
                        root,
                        &p,
                        dest_canon,
                        writer,
                        options,
                        max_files,
                        max_bytes,
                        files_written,
                        bytes_written,
                    )?;
                } else if meta.is_file() {
                    *files_written += 1;
                    if *files_written > max_files {
                        return Err(format!("archive.zip: exceeded max file limit ({max_files})"));
                    }
                    let rel = p
                        .strip_prefix(root)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    writer
                        .start_file(&rel, options)
                        .map_err(|e| format!("archive.zip: start_file '{rel}' failed: {e}"))?;
                    let mut f = File::open(&p)
                        .map_err(|e| format!("archive.zip: open '{}' failed: {e}", p.display()))?;
                    let budget = max_bytes.saturating_sub(*bytes_written);
                    let w = copy_capped(&mut f, &mut *writer, budget, &rel)?;
                    *bytes_written = bytes_written.saturating_add(w);
                }
            }
            Ok(())
        }
        walk_zip(
            src_path,
            src_path,
            dest_canon.as_deref(),
            &mut writer,
            options,
            max_files,
            max_bytes,
            &mut files_written,
            &mut bytes_written,
        )?;
    }

    writer
        .finish()
        .map_err(|e| format!("archive.zip: finish failed: {e}"))?;
    Ok((files_written, bytes_written))
}

/// Installs `floatsuite.archive.{listZip, unzip, untarGz, zip}` onto `fs_obj`.
pub(crate) fn install_archive_api<'js>(
    ctx: &Ctx<'js>,
    fs_obj: &Object<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<()> {
    let archive = Object::new(ctx.clone())?;

    {
        let inv = inv.clone();
        let state = state.clone();
        archive.set(
            "listZip",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, zip_raw: String| -> Result<Value<'js>> {
                let path = resolve_path(&zip_raw, &state, &inv.get());
                if state.is_dry_run() && !path.is_file() {
                    return Ok(Array::new(ctx)?.into_value());
                }
                let file = File::open(&path).map_err(|e| {
                    throw_err(&ctx, format!("archive.listZip: cannot open '{}': {e}", path.display()))
                })?;
                let mut z = ZipArchive::new(file).map_err(|e| {
                    throw_err(&ctx, format!("archive.listZip: invalid zip '{}': {e}", path.display()))
                })?;
                if z.len() > HARD_MAX_FILES {
                    return Err(throw_err(
                        &ctx,
                        format!(
                            "archive.listZip: archive entry count ({}) exceeds limit ({HARD_MAX_FILES})",
                            z.len()
                        ),
                    ));
                }
                let arr = Array::new(ctx.clone())?;
                for i in 0..z.len() {
                    let entry = z
                        .by_index(i)
                        .map_err(|e| throw_err(&ctx, format!("archive.listZip entry #{i}: {e}")))?;
                    let o = Object::new(ctx.clone())?;
                    o.set("name", entry.name())?;
                    o.set("isDir", entry.is_dir())?;
                    o.set("size", entry.size() as f64)?;
                    o.set("compressedSize", entry.compressed_size() as f64)?;
                    arr.set(i, o)?;
                }
                Ok(arr.into_value())
            })?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        archive.set(
            "unzip",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      zip_raw: String,
                      dest_raw: String,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("floatsuite.archive.unzip")
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        let out = Object::new(ctx.clone())?;
                        out.set("files", 0i32)?;
                        out.set("bytes", 0.0)?;
                        out.set("entries", Array::new(ctx)?)?;
                        out.set("dryRun", true)?;
                        return Ok(out.into_value());
                    }
                    let pid = inv.get();
                    let zip_path = resolve_path(&zip_raw, &state, &pid);
                    let dest_dir = resolve_path(&dest_raw, &state, &pid);
                    let strip = opt_u64(&opts.0, "stripComponents", 0)? as usize;
                    let max_files = (opt_u64(&opts.0, "maxFiles", DEFAULT_MAX_FILES as u64)? as usize)
                        .clamp(1, HARD_MAX_FILES);
                    let max_bytes =
                        opt_u64(&opts.0, "maxBytes", DEFAULT_MAX_BYTES)?.clamp(1024, HARD_MAX_BYTES);
                    let (files, bytes, entries) =
                        unzip_impl(&zip_path, &dest_dir, strip, max_files, max_bytes)
                            .map_err(|e| throw_err(&ctx, e))?;
                    let arr = Array::new(ctx.clone())?;
                    for (i, name) in entries.into_iter().enumerate() {
                        arr.set(i, name)?;
                    }
                    let out = Object::new(ctx)?;
                    out.set("files", files as i32)?;
                    out.set("bytes", bytes as f64)?;
                    out.set("entries", arr)?;
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        archive.set(
            "untarGz",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      tar_raw: String,
                      dest_raw: String,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("floatsuite.archive.untarGz")
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        let out = Object::new(ctx.clone())?;
                        out.set("files", 0i32)?;
                        out.set("bytes", 0.0)?;
                        out.set("entries", Array::new(ctx)?)?;
                        out.set("dryRun", true)?;
                        return Ok(out.into_value());
                    }
                    let pid = inv.get();
                    let tar_path = resolve_path(&tar_raw, &state, &pid);
                    let dest_dir = resolve_path(&dest_raw, &state, &pid);
                    let strip = opt_u64(&opts.0, "stripComponents", 0)? as usize;
                    let max_files = (opt_u64(&opts.0, "maxFiles", DEFAULT_MAX_FILES as u64)? as usize)
                        .clamp(1, HARD_MAX_FILES);
                    let max_bytes =
                        opt_u64(&opts.0, "maxBytes", DEFAULT_MAX_BYTES)?.clamp(1024, HARD_MAX_BYTES);
                    let (files, bytes, entries) =
                        untar_gz_impl(&tar_path, &dest_dir, strip, max_files, max_bytes)
                            .map_err(|e| throw_err(&ctx, e))?;
                    let arr = Array::new(ctx.clone())?;
                    for (i, name) in entries.into_iter().enumerate() {
                        arr.set(i, name)?;
                    }
                    let out = Object::new(ctx)?;
                    out.set("files", files as i32)?;
                    out.set("bytes", bytes as f64)?;
                    out.set("entries", arr)?;
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    {
        let inv = inv.clone();
        let state = state.clone();
        archive.set(
            "zip",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      src_raw: String,
                      dest_raw: String,
                      opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("floatsuite.archive.zip")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let pid = inv.get();
                    let dest_path = resolve_path(&dest_raw, &state, &pid);
                    if state.is_dry_run() {
                        let out = Object::new(ctx)?;
                        out.set("files", 0i32)?;
                        out.set("bytes", 0.0)?;
                        out.set("path", dest_path.display().to_string())?;
                        out.set("dryRun", true)?;
                        return Ok(out.into_value());
                    }
                    let src_path = resolve_path(&src_raw, &state, &pid);
                    let max_files = (opt_u64(&opts.0, "maxFiles", DEFAULT_MAX_FILES as u64)? as usize)
                        .clamp(1, HARD_MAX_FILES);
                    let max_bytes =
                        opt_u64(&opts.0, "maxBytes", DEFAULT_MAX_BYTES)?.clamp(1024, HARD_MAX_BYTES);
                    let (files, bytes) = zip_impl(&src_path, &dest_path, max_files, max_bytes)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let out = Object::new(ctx)?;
                    out.set("files", files as i32)?;
                    out.set("bytes", bytes as f64)?;
                    out.set("path", dest_path.display().to_string())?;
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    fs_obj.set("archive", archive)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use flate2::write::GzEncoder;
    use rquickjs::{Context, Runtime};
    use crate::host_api::{HookKind, install_host_api};

    #[test]
    fn zip_unzip_list_zip_and_untar_gz_roundtrip_and_block_zip_slip() {
        let tmp = tempfile::tempdir().expect("tmp");
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::write(src_dir.join("hello.txt"), "hello-archive").unwrap();
        fs::write(src_dir.join("sub/data.json"), "{\"ok\":true}").unwrap();

        // Build a valid tar.gz archive
        let tgz_path = tmp.path().join("sample.tar.gz");
        {
            let mut tar_bytes = Vec::new();
            let mut hdr = [0u8; 512];
            let name = b"top/nested.txt";
            hdr[..name.len()].copy_from_slice(name);
            let payload = b"from-tar-gz";
            let size_oct = format!("{:011o}\0", payload.len());
            hdr[124..136].copy_from_slice(size_oct.as_bytes());
            hdr[156] = b'0';
            hdr[148..156].fill(b' ');
            let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
            let csum_str = format!("{csum:06o}\0 ");
            hdr[148..156].copy_from_slice(csum_str.as_bytes());
            tar_bytes.extend_from_slice(&hdr);
            tar_bytes.extend_from_slice(payload);
            let pad = (512 - (payload.len() % 512)) % 512;
            tar_bytes.resize(tar_bytes.len() + pad + 1024, 0);
            let f = File::create(&tgz_path).unwrap();
            let mut enc = GzEncoder::new(f, flate2::Compression::default());
            enc.write_all(&tar_bytes).unwrap();
            enc.finish().unwrap();
        }

        // Build a malicious Zip-Slip archive
        let evil_zip = tmp.path().join("evil.zip");
        {
            let f = File::create(&evil_zip).unwrap();
            let mut w = ZipWriter::new(f);
            w.start_file("../../escape.txt", SimpleFileOptions::default()).unwrap();
            w.write_all(b"pwned").unwrap();
            w.finish().unwrap();
        }

        let state = PluginStateStore::new();
        state.set_workspace_root(Some(tmp.path().to_path_buf()));
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("arch-test", HookKind::Event, 5_000, None);
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});

        ctx.with(|c| {
            install_host_api(&c, inv, sink, state).expect("install");
            let ok: bool = c
                .eval(
                    r#"(function () {
                        const z = floatsuite.archive.zip("src", "out.zip");
                        if (z.files !== 2) throw new Error("zip files: " + z.files);
                        const list = floatsuite.archive.listZip("out.zip");
                        if (list.length !== 2) throw new Error("listZip len: " + list.length);
                        const uz = floatsuite.archive.unzip("out.zip", "extracted");
                        if (uz.files !== 2) throw new Error("unzip files: " + uz.files);
                        if (floatsuite.file.readText("extracted/hello.txt") !== "hello-archive") {
                            throw new Error("extracted content mismatch");
                        }
                        const tg = floatsuite.archive.untarGz("sample.tar.gz", "tgz_out", { stripComponents: 1 });
                        if (tg.files !== 1 || floatsuite.file.readText("tgz_out/nested.txt") !== "from-tar-gz") {
                            throw new Error("untarGz mismatch: " + JSON.stringify(tg));
                        }
                        let escaped = false;
                        try {
                            floatsuite.archive.unzip("evil.zip", "evil_out");
                            escaped = true;
                        } catch (_) {}
                        if (escaped) throw new Error("zip-slip must be rejected");
                        return true;
                    })()"#,
                )
                .expect("archive eval");
            assert!(ok);
        });
    }

    #[test]
    fn archive_handles_malformed_pax_truncated_tar_legacy_dirs_self_zip_and_symlink_dest() {
        // 1) Malformed PAX records with len <= sp + 1 must never panic.
        assert_eq!(parse_pax_path(b"1 path=evil\n"), None);
        assert_eq!(parse_pax_path(b"0 \n"), None);
        assert_eq!(parse_pax_path(b"2 path=x\n"), None);
        let valid_pax = b"18 path=dir/ok.txt\n";
        assert_eq!(parse_pax_path(valid_pax).as_deref(), Some("dir/ok.txt"));

        let tmp = tempfile::tempdir().expect("tmp");

        // 2) Self-inclusion: zipping a directory into a zip file inside that same directory
        //    must skip the output zip instead of recursing infinitely.
        let self_dir = tmp.path().join("self_src");
        fs::create_dir_all(&self_dir).unwrap();
        fs::write(self_dir.join("a.txt"), "alpha").unwrap();
        let inside_zip = self_dir.join("nested.zip");
        let (files, bytes) = zip_impl(&self_dir, &inside_zip, 100, 1024 * 1024).expect("self zip");
        assert_eq!(files, 1);
        assert_eq!(bytes, 5);

        // 3) Legacy tar directory entry (`typeflag = b'0'` + trailing `/`) followed by nested file.
        let legacy_tgz = tmp.path().join("legacy.tar.gz");
        {
            let mut tar = Vec::new();
            let push_hdr = |tar: &mut Vec<u8>, name: &[u8], size: usize| {
                let mut hdr = [0u8; 512];
                hdr[..name.len()].copy_from_slice(name);
                let size_oct = format!("{size:011o}\0");
                hdr[124..136].copy_from_slice(size_oct.as_bytes());
                hdr[156] = b'0';
                hdr[148..156].fill(b' ');
                let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
                hdr[148..156].copy_from_slice(format!("{csum:06o}\0 ").as_bytes());
                tar.extend_from_slice(&hdr);
            };
            push_hdr(&mut tar, b"legacy/", 0);
            let payload = b"inside-legacy-dir";
            push_hdr(&mut tar, b"legacy/item.txt", payload.len());
            tar.extend_from_slice(payload);
            let pad = (512 - (payload.len() % 512)) % 512;
            tar.resize(tar.len() + pad + 1024, 0);
            let mut enc = GzEncoder::new(File::create(&legacy_tgz).unwrap(), flate2::Compression::default());
            enc.write_all(&tar).unwrap();
            enc.finish().unwrap();
        }
        let legacy_out = tmp.path().join("legacy_out");
        let (n_files, _, entries) =
            untar_gz_impl(&legacy_tgz, &legacy_out, 0, 100, 1024 * 1024).expect("legacy untar");
        assert_eq!(n_files, 1);
        assert_eq!(entries, vec!["legacy/item.txt"]);
        assert_eq!(
            fs::read_to_string(legacy_out.join("legacy/item.txt")).unwrap(),
            "inside-legacy-dir"
        );

        // 4) Truncated tar payload (header claims 512 bytes, stream ends after 10 bytes) must error
        //    and remove the partial file.
        let trunc_tgz = tmp.path().join("trunc.tar.gz");
        {
            let mut tar = Vec::new();
            let mut hdr = [0u8; 512];
            hdr[..9].copy_from_slice(b"short.txt");
            hdr[124..136].copy_from_slice(format!("{:011o}\0", 512).as_bytes());
            hdr[156] = b'0';
            hdr[148..156].fill(b' ');
            let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
            hdr[148..156].copy_from_slice(format!("{csum:06o}\0 ").as_bytes());
            tar.extend_from_slice(&hdr);
            tar.extend_from_slice(b"only10byte");
            let mut enc = GzEncoder::new(File::create(&trunc_tgz).unwrap(), flate2::Compression::default());
            enc.write_all(&tar).unwrap();
            enc.finish().unwrap();
        }
        let trunc_out = tmp.path().join("trunc_out");
        let trunc_err = untar_gz_impl(&trunc_tgz, &trunc_out, 0, 100, 1024 * 1024)
            .expect_err("truncated tar payload must fail");
        assert!(trunc_err.contains("truncated"), "unexpected err: {trunc_err}");
        assert!(
            !trunc_out.join("short.txt").exists(),
            "partial file must be cleaned up on truncated tar failure"
        );

        // 5) Destination containing pre-existing symlink pointing outside dest_dir must be blocked.
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            let sym_dest = tmp.path().join("sym_dest");
            fs::create_dir_all(&sym_dest).unwrap();
            std::os::unix::fs::symlink(&outside, sym_dest.join("legacy")).unwrap();
            let err = untar_gz_impl(&legacy_tgz, &sym_dest, 0, 100, 1024 * 1024)
                .expect_err("symlinked destination component must be rejected");
            assert!(err.contains("symlink"), "unexpected err: {err}");
            assert!(!outside.join("item.txt").exists());
        }
    }
}
