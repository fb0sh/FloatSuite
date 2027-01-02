//! Decentralized 1-repo = 1-plugin Registry & strict QuickJS-NG sandbox verifier.
//!
//! Shared by:
//! - The standalone `floatsuite-plugin-verify` CLI (PR CI gate on the orphan `registry` branch)
//! - The FloatSuite desktop Plugin Store installer (local double verification before install/update)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use floatsuite_core::browser::download_bytes_with_limit;
use floatsuite_core::proxy_rules::ProxyRuntimeRules;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::{PLUGIN_BUNDLE_ENTRY_FILES, PluginLogLevel, resolve_plugin_bundle_entry};
use crate::verify::{PluginCheckOptions, PluginCheckReport, check_plugin_source};

/// Schema version of the aggregated `index.json` file on the `registry` branch.
pub const REGISTRY_SCHEMA_VERSION: u32 = 1;

/// Provenance sidecar stored inside `~/.floatsuite/plugins/<id>.plugin/` for store/GitHub installs.
pub const PROVENANCE_FILENAME: &str = ".floatsuite-source.json";

/// Maximum compressed `.tar.gz` download size accepted for a single plugin repository (16 MiB).
pub const MAX_PLUGIN_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum unpacked total bytes allowed across all files in a plugin bundle (10 MiB).
pub const MAX_PLUGIN_UNPACKED_BYTES: usize = 10 * 1024 * 1024;

/// Maximum unpacked size allowed for a single file inside a plugin bundle (4 MiB).
pub const MAX_PLUGIN_SINGLE_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of files allowed inside a verified plugin bundle.
pub const MAX_PLUGIN_FILE_COUNT: usize = 256;

/// Maximum index.json download size (4 MiB).
pub const MAX_REGISTRY_INDEX_BYTES: usize = 4 * 1024 * 1024;

/// Disallowed executable / native binary extensions inside community QuickJS-NG plugin bundles.
const DISALLOWED_EXTENSIONS: &[&str] = &[
    "exe", "dll", "so", "dylib", "bat", "cmd", "ps1", "sh", "bash", "zsh", "com", "msi", "scr",
    "vbs", "jar", "class", "apk", "dmg", "pkg", "deb", "rpm", "appimage", "wasm",
];

/// Single plugin submission stored as `plugins/<id>.json` on the `registry` branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryPluginEntry {
    pub id: String,
    /// GitHub repository slug in `owner/repo` format (1 repo = 1 plugin).
    pub repo: String,
    /// Exact 40-character lowercase Git commit SHA pinned for immutable verification.
    pub commit: String,
    pub version: String,
    pub display_name: String,
    pub description: String,
    pub author: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub min_sdk_version: String,
    /// Optional relative subdirectory inside the repository (empty = repository root).
    #[serde(default)]
    pub subdir: String,
}

/// Verified entry published inside `index.json` on the `registry` branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryIndexEntry {
    #[serde(flatten)]
    pub entry: RegistryPluginEntry,
    /// Deterministic SHA-256 over all extracted plugin files (excluding provenance/.git).
    #[serde(default)]
    pub sha256: String,
    /// Automatically extracted capability badges (e.g. `ui`, `proxy`, `actions`, `http`, `ai`, `browser`, `sqlite`).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// ISO-8601 / RFC-3339 UTC timestamp when CI verified this entry.
    #[serde(default)]
    pub verified_at: String,
}

/// Top-level aggregated registry index (`index.json`) fetched by FloatSuite Desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryIndex {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub plugins: Vec<RegistryIndexEntry>,
}

fn default_schema_version() -> u32 {
    REGISTRY_SCHEMA_VERSION
}

impl Default for RegistryIndex {
    fn default() -> Self {
        Self {
            schema_version: REGISTRY_SCHEMA_VERSION,
            generated_at: String::new(),
            plugins: Vec::new(),
        }
    }
}

/// Provenance sidecar persisted inside `~/.floatsuite/plugins/<id>.plugin/.floatsuite-source.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPluginProvenance {
    /// `"registry"` or `"github"`.
    pub source: String,
    pub id: String,
    pub repo: String,
    pub commit: String,
    pub version: String,
    pub sha256: String,
    #[serde(default)]
    pub subdir: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub installed_at_ms: u64,
}

/// Parsed user-supplied GitHub repository reference (`owner/repo[@ref]` or full GitHub URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepoSpec {
    pub owner: String,
    pub name: String,
    pub git_ref: Option<String>,
    pub subdir: String,
}

impl GitHubRepoSpec {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// Complete verification outcome returned by [`verify_plugin_dir`].
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginVerificationReport {
    pub ok: bool,
    pub id: String,
    pub version: String,
    pub display_name: String,
    pub description: String,
    pub sha256: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub capabilities: Vec<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub check_report: Option<PluginCheckReport>,
}

/// Validates plugin ID (`^[a-z0-9][a-z0-9_-]{1,63}$`).
pub fn validate_plugin_id(id: &str) -> Result<(), String> {
    let bytes = id.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return Err(format!("插件 ID '{id}' 长度必须在 2–64 字符之间"));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(format!("插件 ID '{id}' 必须以小写字母或数字开头"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(format!(
            "插件 ID '{id}' 仅允许小写字母、数字、连字符(-)与下划线(_)"
        ));
    }
    Ok(())
}

/// Validates a GitHub `owner/repo` slug.
pub fn validate_repo_slug(repo: &str) -> Result<(String, String), String> {
    let mut parts = repo.trim().split('/');
    let Some(owner) = parts.next() else {
        return Err("仓库地址不能为空".to_owned());
    };
    let Some(name) = parts.next() else {
        return Err(format!("仓库 '{repo}' 必须为 owner/repo 格式"));
    };
    if parts.next().is_some() {
        return Err(format!("仓库 '{repo}' 包含多余路径段，必须为 owner/repo 格式"));
    }
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_seg(owner) || !valid_seg(name) {
        return Err(format!("仓库 '{repo}' 包含非法字符"));
    }
    Ok((owner.to_owned(), name.to_owned()))
}

/// Validates an exact 40-character lowercase hex Git commit SHA.
pub fn validate_commit_sha(commit: &str) -> Result<(), String> {
    let c = commit.trim();
    if c.len() != 40 || !c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!(
            "commit '{commit}' 必须为 40 位小写十六进制 Git SHA（用于不可变锁定）"
        ));
    }
    Ok(())
}

/// Validates an optional relative `subdir` inside a repository (rejects `..` or absolute paths).
pub fn validate_subdir(subdir: &str) -> Result<String, String> {
    let trimmed = subdir.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('\\') {
        return Err(format!("subdir '{subdir}' 不能包含反斜杠"));
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("subdir '{subdir}' 包含非法路径段"));
        }
    }
    Ok(trimmed.to_owned())
}

/// Parses a user-supplied GitHub repo input into [`GitHubRepoSpec`].
///
/// Accepts:
/// - `owner/repo`
/// - `owner/repo@v1.0.0` or `owner/repo@<40-char-sha>`
/// - `https://github.com/owner/repo` (with optional `.git` suffix)
/// - `https://github.com/owner/repo/tree/<ref>[/<subdir>]`
pub fn parse_github_repo_spec(raw: &str) -> Result<GitHubRepoSpec, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("请输入 GitHub 仓库地址（如 owner/repo 或 https://github.com/owner/repo）".to_owned());
    }

    let stripped = s
        .strip_prefix("https://github.com/")
        .or_else(|| s.strip_prefix("http://github.com/"))
        .or_else(|| s.strip_prefix("github.com/"))
        .unwrap_or(s);
    if stripped.contains("://") {
        return Err("目前仅支持 GitHub 仓库地址（github.com/owner/repo）".to_owned());
    }

    let stripped = stripped.split(['?', '#']).next().unwrap_or(stripped).trim_matches('/');
    let (path_part, at_ref) = match stripped.split_once('@') {
        Some((p, r)) if !r.trim().is_empty() => (p.trim_end_matches('/'), Some(r.trim().to_owned())),
        _ => (stripped, None),
    };

    let segs: Vec<&str> = path_part.split('/').filter(|p| !p.is_empty()).collect();
    if segs.len() < 2 {
        return Err(format!(
            "无法解析 GitHub 仓库地址 '{raw}'，请使用 owner/repo 或 https://github.com/owner/repo"
        ));
    }

    let owner = segs[0];
    let name = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
    let (owner, name) = validate_repo_slug(&format!("{owner}/{name}"))?;

    let (git_ref, subdir) = if segs.len() >= 4 && segs[2] == "tree" {
        let r = segs[3].to_owned();
        let sub = if segs.len() > 4 {
            validate_subdir(&segs[4..].join("/"))?
        } else {
            String::new()
        };
        (Some(r), sub)
    } else if segs.len() > 2 {
        return Err(format!(
            "无法识别仓库路径 '{raw}'，请使用 owner/repo、owner/repo@ref 或 github.com/owner/repo/tree/<ref>"
        ));
    } else {
        (at_ref, String::new())
    };

    if let Some(ref r) = git_ref
        && (r.is_empty()
            || r.len() > 128
            || r.contains("..")
            || !r
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/')))
    {
        return Err(format!("Git 引用 '{r}' 包含非法字符"));
    }

    Ok(GitHubRepoSpec {
        owner,
        name,
        git_ref,
        subdir,
    })
}

/// Validates static metadata of a [`RegistryPluginEntry`] prior to downloading its repository.
pub fn validate_registry_entry(entry: &RegistryPluginEntry) -> Vec<String> {
    let mut errors = Vec::new();
    if let Err(e) = validate_plugin_id(&entry.id) {
        errors.push(e);
    }
    if let Err(e) = validate_repo_slug(&entry.repo) {
        errors.push(e);
    }
    if let Err(e) = validate_commit_sha(&entry.commit) {
        errors.push(e);
    }
    if entry.version.trim().is_empty() {
        errors.push("version 不能为空".to_owned());
    }
    if entry.display_name.trim().is_empty() {
        errors.push("displayName 不能为空".to_owned());
    }
    if entry.description.trim().is_empty() {
        errors.push("description 不能为空".to_owned());
    }
    if entry.author.trim().is_empty() {
        errors.push("author 不能为空".to_owned());
    }
    if let Err(e) = validate_subdir(&entry.subdir) {
        errors.push(e);
    }
    if !entry.homepage.trim().is_empty()
        && !entry.homepage.starts_with("https://")
        && !entry.homepage.starts_with("http://")
    {
        errors.push(format!("homepage '{}' 必须为 http(s):// URL", entry.homepage));
    }
    errors
}

/// Returns the immutable GitHub tarball URL for `<owner>/<repo>` at `<git_ref>`.
pub fn github_archive_url(repo: &str, git_ref: &str) -> String {
    format!("https://codeload.github.com/{repo}/tar.gz/{git_ref}")
}

const STREAM_IO_BUF_BYTES: usize = 32 * 1024;
const MAX_TAR_STREAM_BYTES: usize = MAX_PLUGIN_UNPACKED_BYTES * 2 + 2 * 1024 * 1024;
const MAX_TAR_METADATA_BYTES: usize = 256 * 1024;

struct BoundedTarReader<'a> {
    decoder: GzDecoder<&'a [u8]>,
    total_read: usize,
    max_bytes: usize,
}

impl<'a> BoundedTarReader<'a> {
    fn new(archive_bytes: &'a [u8], max_bytes: usize) -> Self {
        Self {
            decoder: GzDecoder::new(archive_bytes),
            total_read: 0,
            max_bytes,
        }
    }

    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let n = self
            .decoder
            .read(buf)
            .map_err(|e| format!("解压 gzip 归档失败: {e}"))?;
        if n > 0 {
            self.total_read = self.total_read.saturating_add(n);
            if self.total_read > self.max_bytes {
                return Err("归档解压后体积超过安全上限（疑似压缩炸弹）".to_owned());
            }
        }
        Ok(n)
    }

    fn read_header_block(&mut self, header: &mut [u8; 512]) -> Result<bool, String> {
        let mut filled = 0usize;
        while filled < 512 {
            let n = self.read_chunk(&mut header[filled..])?;
            if n == 0 {
                if filled == 0 {
                    return Ok(false);
                }
                return Err("tar 归档截断或条目长度越界".to_owned());
            }
            filled += n;
        }
        Ok(true)
    }

    fn read_exact_vec(&mut self, len: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; len];
        let mut filled = 0usize;
        while filled < len {
            let n = self.read_chunk(&mut out[filled..])?;
            if n == 0 {
                return Err("tar 归档截断或条目长度越界".to_owned());
            }
            filled += n;
        }
        Ok(out)
    }

    fn skip_exact(&mut self, mut remaining: usize, scratch: &mut [u8]) -> Result<(), String> {
        while remaining > 0 {
            let to_read = remaining.min(scratch.len());
            let n = self.read_chunk(&mut scratch[..to_read])?;
            if n == 0 {
                return Err("tar 归档截断或条目长度越界".to_owned());
            }
            remaining -= n;
        }
        Ok(())
    }

    fn copy_exact_to_file(
        &mut self,
        mut remaining: usize,
        scratch: &mut [u8],
        file: &mut fs::File,
        target: &Path,
    ) -> Result<(), String> {
        while remaining > 0 {
            let to_read = remaining.min(scratch.len());
            let n = self.read_chunk(&mut scratch[..to_read])?;
            if n == 0 {
                return Err("tar 归档截断或条目长度越界".to_owned());
            }
            file.write_all(&scratch[..n])
                .map_err(|e| format!("写入文件 '{}' 失败: {e}", target.display()))?;
            remaining -= n;
        }
        Ok(())
    }
}

/// Extracts a GitHub `.tar.gz` repository archive safely into `dest_dir`.
///
/// Enforces:
/// - Strips GitHub's single top-level `<repo>-<ref>/` directory and optional `subdir`
/// - Rejects symlinks, hardlinks, device nodes, FIFOs, absolute paths, and `..` traversal
/// - Rejects disallowed native/shell executables (`.exe`, `.dll`, `.so`, `.sh`, etc.)
/// - Caps file count ([`MAX_PLUGIN_FILE_COUNT`]), single-file size ([`MAX_PLUGIN_SINGLE_FILE_BYTES`]),
///   and total unpacked bytes ([`MAX_PLUGIN_UNPACKED_BYTES`])
pub fn extract_plugin_tar_gz(
    archive_bytes: &[u8],
    subdir: &str,
    dest_dir: &Path,
) -> Result<(usize, u64), String> {
    let subdir = validate_subdir(subdir)?;
    // Tar headers add overhead above unpacked file payload; allow 2x unpacked limit + 2 MiB.
    let mut reader = BoundedTarReader::new(archive_bytes, MAX_TAR_STREAM_BYTES);

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("创建插件暂存目录 '{}' 失败: {e}", dest_dir.display()))?;

    let mut header = [0u8; 512];
    let mut copy_buf = vec![0u8; STREAM_IO_BUF_BYTES];
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut next_gnu_long_name: Option<String> = None;
    let mut next_pax_path: Option<String> = None;

    while reader.read_header_block(&mut header)? {
        if header.iter().all(|&b| b == 0) {
            break;
        }

        let size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];
        let padded = size
            .checked_add(511)
            .map(|v| (v / 512) * 512)
            .ok_or_else(|| "tar 归档截断或条目长度越界".to_owned())?;
        let pad_len = padded - size;

        match typeflag {
            // GNU LongName extension
            b'L' => {
                if size > MAX_TAR_METADATA_BYTES {
                    return Err("tar 归档截断或条目长度越界".to_owned());
                }
                let data = reader.read_exact_vec(size)?;
                reader.skip_exact(pad_len, &mut copy_buf)?;
                let raw = std::str::from_utf8(&data)
                    .map_err(|_| "tar GNU LongName 非合法 UTF-8".to_owned())?;
                next_gnu_long_name = Some(raw.trim_end_matches('\0').to_owned());
                continue;
            }
            // PAX extended header for next file (`x`) or global (`g`)
            b'x' => {
                if size > MAX_TAR_METADATA_BYTES {
                    return Err("tar 归档截断或条目长度越界".to_owned());
                }
                let data = reader.read_exact_vec(size)?;
                reader.skip_exact(pad_len, &mut copy_buf)?;
                if let Some(p) = parse_pax_path(&data) {
                    next_pax_path = Some(p);
                }
                continue;
            }
            b'g' => {
                reader.skip_exact(padded, &mut copy_buf)?;
                continue;
            }
            // Reject symlinks, hardlinks, char/block devices, FIFOs (fail fast before payload read)
            b'1' | b'2' | b'3' | b'4' | b'6' => {
                return Err(format!(
                    "插件归档包含禁止的链接或特殊设备条目（typeflag={}）",
                    typeflag as char
                ));
            }
            // Directory entry
            b'5' => {
                next_gnu_long_name = None;
                next_pax_path = None;
                reader.skip_exact(padded, &mut copy_buf)?;
                continue;
            }
            // Regular file (0 or NUL)
            b'0' | 0 => {}
            _ => {
                next_gnu_long_name = None;
                next_pax_path = None;
                reader.skip_exact(padded, &mut copy_buf)?;
                continue;
            }
        }

        let entry_name = if let Some(p) = next_pax_path.take() {
            next_gnu_long_name = None;
            p
        } else if let Some(p) = next_gnu_long_name.take() {
            p
        } else {
            let name_raw = read_cstr(&header[0..100]);
            let prefix_raw = read_cstr(&header[345..500]);
            if prefix_raw.is_empty() {
                name_raw
            } else {
                format!("{prefix_raw}/{name_raw}")
            }
        };

        let normalized = entry_name.trim_start_matches("./");
        // Strip single GitHub top-level archive folder `<repo>-<ref>/`
        let Some((_, after_root)) = normalized.split_once('/') else {
            reader.skip_exact(padded, &mut copy_buf)?;
            continue;
        };
        if after_root.is_empty() {
            reader.skip_exact(padded, &mut copy_buf)?;
            continue;
        }

        // Apply optional `subdir` filter
        let rel_str = if subdir.is_empty() {
            after_root
        } else {
            let prefix = format!("{subdir}/");
            let Some(rest) = after_root.strip_prefix(&prefix) else {
                reader.skip_exact(padded, &mut copy_buf)?;
                continue;
            };
            rest
        };
        if rel_str.is_empty() || (entry_name.ends_with('/') && size == 0) {
            reader.skip_exact(padded, &mut copy_buf)?;
            continue;
        }

        // Skip repository metadata files not part of runtime plugin bundle
        if rel_str == ".git"
            || rel_str.starts_with(".git/")
            || rel_str == ".github"
            || rel_str.starts_with(".github/")
            || rel_str == PROVENANCE_FILENAME
        {
            reader.skip_exact(padded, &mut copy_buf)?;
            continue;
        }

        let rel_path = sanitize_relative_tar_path(rel_str)?;
        check_disallowed_file_extension(&rel_path)?;

        if size > MAX_PLUGIN_SINGLE_FILE_BYTES {
            return Err(format!(
                "插件文件 '{}' 大小 ({} B) 超过单文件上限 ({} B)",
                rel_path.display(),
                size,
                MAX_PLUGIN_SINGLE_FILE_BYTES
            ));
        }
        file_count += 1;
        if file_count > MAX_PLUGIN_FILE_COUNT {
            return Err(format!(
                "插件文件数超过上限（最多 {MAX_PLUGIN_FILE_COUNT} 个文件）"
            ));
        }
        total_bytes = total_bytes.saturating_add(size as u64);
        if total_bytes > MAX_PLUGIN_UNPACKED_BYTES as u64 {
            return Err(format!(
                "插件解压后总大小超过上限（最多 {} MiB）",
                MAX_PLUGIN_UNPACKED_BYTES / (1024 * 1024)
            ));
        }

        let target = dest_dir.join(&rel_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 '{}' 失败: {e}", parent.display()))?;
        }
        let mut out_file = fs::File::create(&target)
            .map_err(|e| format!("写入文件 '{}' 失败: {e}", target.display()))?;
        if let Err(err) = reader.copy_exact_to_file(size, &mut copy_buf, &mut out_file, &target) {
            drop(out_file);
            let _ = fs::remove_file(&target);
            return Err(err);
        }
        reader.skip_exact(pad_len, &mut copy_buf)?;
    }

    if file_count == 0 {
        return Err(if subdir.is_empty() {
            "归档中未找到任何有效的插件文件".to_owned()
        } else {
            format!("归档的 subdir '{subdir}' 下未找到任何有效的插件文件")
        });
    }

    Ok((file_count, total_bytes))
}

fn read_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn parse_tar_size(field: &[u8]) -> Result<usize, String> {
    if field.first().copied() == Some(0x80) {
        // GNU base-256 big-endian length
        let mut val: u128 = 0;
        for &b in &field[1..] {
            val = (val << 8) | (b as u128);
        }
        return usize::try_from(val).map_err(|_| "tar 条目大小溢出".to_owned());
    }
    let s = read_cstr(field);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(trimmed, 8).map_err(|e| format!("解析 tar 条目大小 '{trimmed}' 失败: {e}"))
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ')?;
        let len_str = std::str::from_utf8(&rest[..space]).ok()?;
        let len: usize = len_str.parse().ok()?;
        if len <= space + 1 || len > rest.len() {
            break;
        }
        let record = &rest[space + 1..len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(path) = record.strip_prefix(b"path=") {
            return Some(String::from_utf8_lossy(path).into_owned());
        }
        rest = &rest[len..];
    }
    None
}

fn sanitize_relative_tar_path(rel: &str) -> Result<PathBuf, String> {
    if rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(format!("归档包含非法路径 '{rel}'"));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("归档包含路径穿越 '{rel}'"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("归档包含空路径 '{rel}'"));
    }
    Ok(out)
}

fn check_disallowed_file_extension(path: &Path) -> Result<(), String> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if DISALLOWED_EXTENSIONS.contains(&lower.as_str()) {
            return Err(format!(
                "插件包禁止包含原生二进制或脚本可执行文件: '{}'",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Computes a deterministic SHA-256 hex digest over all files inside a plugin bundle directory
/// (ignoring `.floatsuite-source.json`, `.git/`, and `.github/`).
pub fn compute_plugin_dir_sha256(dir: &Path) -> Result<(String, usize, u64), String> {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    collect_bundle_files(dir, dir, &mut files)?;

    let mut hasher = Sha256::new();
    let mut total_bytes = 0u64;
    let mut buf = vec![0u8; STREAM_IO_BUF_BYTES];
    for (rel_unix, abs_path) in &files {
        let mut file = fs::File::open(abs_path)
            .map_err(|e| format!("读取插件文件 '{}' 失败: {e}", abs_path.display()))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("读取插件文件 '{}' 失败: {e}", abs_path.display()))?
            .len();
        hasher.update(rel_unix.as_bytes());
        hasher.update(b"\0");
        hasher.update(file_len.to_be_bytes());
        let mut read_bytes = 0u64;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("读取插件文件 '{}' 失败: {e}", abs_path.display()))?;
            if n == 0 {
                break;
            }
            read_bytes = read_bytes.saturating_add(n as u64);
            hasher.update(&buf[..n]);
        }
        if read_bytes != file_len {
            return Err(format!(
                "插件文件 '{}' 在校验过程中大小发生变化（期望 {} B，实际读取 {} B）",
                abs_path.display(),
                file_len,
                read_bytes
            ));
        }
        total_bytes = total_bytes.saturating_add(read_bytes);
        hasher.update(b"\n");
    }
    Ok((hex::encode(hasher.finalize()), files.len(), total_bytes))
}

fn collect_bundle_files(
    root: &Path,
    cur: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(cur).map_err(|e| format!("遍历目录 '{}' 失败: {e}", cur.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取目录项失败: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取元数据 '{}' 失败: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("插件目录禁止包含符号链接: '{}'", path.display()));
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if cur == root && matches!(name_str.as_ref(), ".git" | ".github" | PROVENANCE_FILENAME) {
            continue;
        }
        if meta.is_dir() {
            collect_bundle_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("计算相对路径失败: {e}"))?;
            check_disallowed_file_extension(rel)?;
            let rel_unix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.insert(rel_unix, path);
        }
    }
    Ok(())
}

/// Inspects manifest + plugin JS sources to extract user-facing capability badges.
pub fn detect_plugin_capabilities(dir: &Path, report: &PluginCheckReport) -> Vec<String> {
    let mut caps = BTreeSet::new();
    if report.hooks.render {
        caps.insert("ui".to_owned());
    }
    if report.hooks.on_request || report.hooks.on_response || report.hooks.on_ws_message {
        caps.insert("proxy".to_owned());
    }
    if report.hooks.on_ws_message {
        caps.insert("ws".to_owned());
    }
    if report.hooks.on_action {
        caps.insert("actions".to_owned());
    }
    if report.hooks.on_task {
        caps.insert("tasks".to_owned());
    }

    let mut files = BTreeMap::new();
    if collect_bundle_files(dir, dir, &mut files).is_ok() {
        for (rel, abs) in files {
            if !rel.ends_with(".js") && !rel.ends_with(".mjs") {
                continue;
            }
            let Ok(src) = fs::read_to_string(&abs) else {
                continue;
            };
            if src.contains("floatsuite.http") || src.contains("fs.http") {
                caps.insert("http".to_owned());
            }
            if src.contains("floatsuite.ws") || src.contains("fs.ws") {
                caps.insert("ws".to_owned());
            }
            if src.contains("floatsuite.ai") || src.contains("fs.ai") {
                caps.insert("ai".to_owned());
            }
            if src.contains("floatsuite.browser") || src.contains("fs.browser") {
                caps.insert("browser".to_owned());
            }
            if src.contains(".sqlite(") {
                caps.insert("sqlite".to_owned());
            }
            if src.contains("floatsuite.workspace") || src.contains("floatsuite.file") {
                caps.insert("workspace".to_owned());
            }
            if src.contains("floatsuite.home") || src.contains("fs.home") {
                caps.insert("home".to_owned());
            }
            if src.contains("floatsuite.exec")
                || src.contains("fs.exec")
                || src.contains("floatsuite.shell")
                || src.contains("fs.shell")
            {
                caps.insert("exec".to_owned());
            }
        }
    }

    caps.into_iter().collect()
}

/// Runs full 5-layer verification on an extracted plugin directory:
/// 1. Directory hygiene (no symlinks, disallowed executables, file/byte limits)
/// 2. `package.json` + entry JS resolution + optional parity against `expected_entry`
/// 3. Deterministic content SHA-256 computation + optional match against `expected_sha256`
/// 4. Live QuickJS-NG sandbox dry-run (`check_plugin_source` with `test_page_mount = true`)
/// 5. Capability badge extraction
pub fn verify_plugin_dir(
    dir: &Path,
    expected_entry: Option<&RegistryPluginEntry>,
    expected_sha256: Option<&str>,
) -> PluginVerificationReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if let Some(entry) = expected_entry {
        errors.extend(validate_registry_entry(entry));
    }

    // 1) Hygiene + deterministic SHA-256
    let (sha256, file_count, total_bytes) = match compute_plugin_dir_sha256(dir) {
        Ok(res) => res,
        Err(e) => {
            errors.push(e);
            (String::new(), 0, 0)
        }
    };

    if file_count == 0 {
        errors.push("插件目录为空".to_owned());
    }
    if file_count > MAX_PLUGIN_FILE_COUNT {
        errors.push(format!(
            "插件文件数量 ({file_count}) 超过上限 ({MAX_PLUGIN_FILE_COUNT})"
        ));
    }
    if total_bytes > MAX_PLUGIN_UNPACKED_BYTES as u64 {
        errors.push(format!(
            "插件总大小 ({total_bytes} B) 超过上限 ({MAX_PLUGIN_UNPACKED_BYTES} B)"
        ));
    }

    if let Some(expected) = expected_sha256.filter(|s| !s.trim().is_empty())
        && !sha256.eq_ignore_ascii_case(expected.trim())
    {
        errors.push(format!(
            "内容 SHA-256 校验失败：期望 {}，实际 {}",
            expected.trim(),
            sha256
        ));
    }

    // 2) Require `package.json` + entry file
    let pkg_path = dir.join("package.json");
    if !pkg_path.is_file() {
        errors.push("缺少必需的 package.json（1-repo 社区插件必须包含 package.json）".to_owned());
    }
    let pkg_json: Option<serde_json::Value> = fs::read_to_string(&pkg_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    if pkg_path.is_file() && pkg_json.is_none() {
        errors.push("package.json 不是合法的 JSON 格式".to_owned());
    }

    // Stage inside a temporary `<name>.plugin/` directory when `dir` does not end with `.plugin`
    // so `resolve_plugin_bundle_entry` & `check_plugin_source` see a genuine `.plugin/` bundle root
    // (enabling `package.json` manifest loading, relative `./lib/*.js` imports, and `floatsuite.bundle`).
    let _ephemeral_sandbox_root: Option<tempfile::TempDir>;
    let bundle_dir: PathBuf = if dir
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("plugin"))
    {
        _ephemeral_sandbox_root = None;
        dir.to_path_buf()
    } else {
        let tmp = match tempfile::tempdir() {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("创建校验临时沙箱目录失败: {e}"));
                return PluginVerificationReport {
                    ok: false,
                    id: expected_entry.map(|e| e.id.clone()).unwrap_or_default(),
                    version: expected_entry.map(|e| e.version.clone()).unwrap_or_default(),
                    display_name: expected_entry
                        .map(|e| e.display_name.clone())
                        .unwrap_or_default(),
                    description: expected_entry
                        .map(|e| e.description.clone())
                        .unwrap_or_default(),
                    sha256,
                    file_count,
                    total_bytes,
                    capabilities: Vec::new(),
                    errors,
                    warnings,
                    check_report: None,
                };
            }
        };
        let bundle_name = expected_entry
            .map(|e| format!("{}.plugin", e.id))
            .or_else(|| {
                pkg_json.as_ref().and_then(|v| {
                    v.get("floatsuite")
                        .and_then(|f| f.get("id"))
                        .and_then(|s| s.as_str())
                        .or_else(|| v.get("name").and_then(|s| s.as_str()))
                        .map(|id| format!("{id}.plugin"))
                })
            })
            .unwrap_or_else(|| "plugin.plugin".to_owned());
        let dst = tmp.path().join(bundle_name);
        if let Err(e) = copy_dir_recursive(dir, &dst) {
            errors.push(format!("准备校验沙箱目录失败: {e}"));
            return PluginVerificationReport {
                ok: false,
                id: expected_entry.map(|e| e.id.clone()).unwrap_or_default(),
                version: expected_entry.map(|e| e.version.clone()).unwrap_or_default(),
                display_name: expected_entry
                    .map(|e| e.display_name.clone())
                    .unwrap_or_default(),
                description: expected_entry
                    .map(|e| e.description.clone())
                    .unwrap_or_default(),
                sha256,
                file_count,
                total_bytes,
                capabilities: Vec::new(),
                errors,
                warnings,
                check_report: None,
            };
        }
        _ephemeral_sandbox_root = Some(tmp);
        dst
    };

    let entry_path = resolve_plugin_bundle_entry(&bundle_dir);
    let Some(entry_path) = entry_path else {
        errors.push(format!(
            "未找到插件入口 JS 文件（需在 package.json 的 main 指定，或包含 {} 之一）",
            PLUGIN_BUNDLE_ENTRY_FILES.join(" / ")
        ));
        return PluginVerificationReport {
            ok: false,
            id: expected_entry.map(|e| e.id.clone()).unwrap_or_default(),
            version: expected_entry.map(|e| e.version.clone()).unwrap_or_default(),
            display_name: expected_entry
                .map(|e| e.display_name.clone())
                .unwrap_or_default(),
            description: expected_entry
                .map(|e| e.description.clone())
                .unwrap_or_default(),
            sha256,
            file_count,
            total_bytes,
            capabilities: Vec::new(),
            errors,
            warnings,
            check_report: None,
        };
    };

    let source = match fs::read_to_string(&entry_path) {
        Ok(s) => s,
        Err(e) => {
            errors.push(format!("读取插件入口 '{}' 失败: {e}", entry_path.display()));
            return PluginVerificationReport {
                ok: false,
                id: expected_entry.map(|e| e.id.clone()).unwrap_or_default(),
                version: expected_entry.map(|e| e.version.clone()).unwrap_or_default(),
                display_name: expected_entry
                    .map(|e| e.display_name.clone())
                    .unwrap_or_default(),
                description: expected_entry
                    .map(|e| e.description.clone())
                    .unwrap_or_default(),
                sha256,
                file_count,
                total_bytes,
                capabilities: Vec::new(),
                errors,
                warnings,
                check_report: None,
            };
        }
    };

    // 3) Live QuickJS-NG sandbox verification
    let check_opts = PluginCheckOptions {
        test_page_mount: true,
        ..Default::default()
    };
    let check_report = check_plugin_source(entry_path.clone(), source, check_opts);

    for err in &check_report.errors {
        errors.push(format!("QuickJS 沙箱校验失败: {err}"));
    }
    if !check_report.ok && check_report.errors.is_empty() {
        errors.push("QuickJS 沙箱 dry-run 校验未通过（请检查 hooks / render 输出）".to_owned());
    }
    for log in &check_report.logs {
        if log.level == PluginLogLevel::Error {
            errors.push(format!("插件启动/渲染产生 error 日志: {}", log.message));
        }
    }
    warnings.extend(check_report.warnings.clone());

    let resolved_id = check_report
        .manifest
        .as_ref()
        .map(|m| m.id.clone())
        .or_else(|| {
            pkg_json.as_ref().and_then(|v| {
                v.get("floatsuite")
                    .and_then(|f| f.get("id"))
                    .and_then(|s| s.as_str())
                    .or_else(|| v.get("name").and_then(|s| s.as_str()))
                    .map(str::to_owned)
            })
        })
        .unwrap_or_default();
    let resolved_version = check_report
        .manifest
        .as_ref()
        .map(|m| m.version.clone())
        .or_else(|| {
            pkg_json
                .as_ref()
                .and_then(|v| v.get("version").and_then(|s| s.as_str()))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let resolved_display_name = check_report
        .manifest
        .as_ref()
        .map(|m| m.name.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| resolved_id.clone());
    let resolved_description = pkg_json
        .as_ref()
        .and_then(|v| v.get("description").and_then(|s| s.as_str()))
        .unwrap_or("")
        .to_owned();

    if let Err(e) = validate_plugin_id(&resolved_id) {
        errors.push(format!("插件 manifest ID 不合法: {e}"));
    }
    if resolved_version.trim().is_empty() {
        errors.push("插件 manifest / package.json 缺少有效的 version".to_owned());
    }

    // Enforce parity with submitted registry entry when provided
    if let Some(entry) = expected_entry {
        if resolved_id != entry.id {
            errors.push(format!(
                "插件 ID 不一致：registry 声明 '{}'，但插件代码解析出 '{}'",
                entry.id, resolved_id
            ));
        }
        if resolved_version != entry.version {
            errors.push(format!(
                "插件版本不一致：registry 声明 '{}'，但 package.json / manifest 为 '{}'",
                entry.version, resolved_version
            ));
        }
    }

    let capabilities = detect_plugin_capabilities(dir, &check_report);
    if capabilities.iter().any(|c| c == "exec") {
        warnings.push(
            "高风险能力提示（慎用 · 故意开放）：该插件调用本机命令执行 API（floatsuite.exec / floatsuite.shell），请务必确认来源可信；如需全局禁用，可在「设置 → 插件控制」关闭 runtime.allow_exec".to_owned(),
        );
    }

    PluginVerificationReport {
        ok: errors.is_empty(),
        id: resolved_id,
        version: resolved_version,
        display_name: resolved_display_name,
        description: resolved_description,
        sha256,
        file_count,
        total_bytes,
        capabilities,
        errors,
        warnings,
        check_report: Some(check_report),
    }
}

/// Downloads and parses a remote [`RegistryIndex`] JSON document.
pub async fn fetch_registry_index(
    url: &str,
    proxy_rules: &ProxyRuntimeRules,
    cancel: Arc<AtomicBool>,
) -> Result<RegistryIndex, String> {
    let bytes = download_bytes_with_limit(
        url,
        MAX_REGISTRY_INDEX_BYTES,
        Duration::from_secs(30),
        "FloatSuite-Plugin-Store/1.0",
        proxy_rules,
        cancel,
        |_, _, _| {},
    )
    .await?;
    let index: RegistryIndex =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析插件商店索引 JSON 失败: {e}"))?;
    if index.schema_version != REGISTRY_SCHEMA_VERSION {
        return Err(format!(
            "不支持的插件商店索引版本: v{}（当前支持 v{}）",
            index.schema_version, REGISTRY_SCHEMA_VERSION
        ));
    }
    Ok(index)
}

/// Downloads a GitHub repo archive at `git_ref`, extracts it into `staging_dir`, and executes full
/// 5-layer QuickJS-NG sandbox verification.
#[allow(clippy::too_many_arguments)]
pub async fn download_and_verify_github_plugin<F>(
    repo: &str,
    git_ref: &str,
    subdir: &str,
    expected_entry: Option<&RegistryPluginEntry>,
    expected_sha256: Option<&str>,
    staging_dir: &Path,
    proxy_rules: &ProxyRuntimeRules,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<PluginVerificationReport, String>
where
    F: FnMut(&str),
{
    let archive_url = github_archive_url(repo, git_ref);
    on_progress(&format!("正在下载 {repo}@{git_ref} ..."));
    let archive_bytes = download_bytes_with_limit(
        &archive_url,
        MAX_PLUGIN_ARCHIVE_BYTES,
        Duration::from_secs(90),
        "FloatSuite-Plugin-Store/1.0",
        proxy_rules,
        cancel,
        |_, _, _| {},
    )
    .await?;

    on_progress("正在解压并检查文件安全边界...");
    extract_plugin_tar_gz(&archive_bytes, subdir, staging_dir)?;

    on_progress("正在 QuickJS-NG 沙箱中验证插件有效性...");
    let report = verify_plugin_dir(staging_dir, expected_entry, expected_sha256);
    Ok(report)
}

/// Resolves the default branch HEAD commit SHA for a GitHub `owner/repo` via the GitHub REST API
/// when a user supplies `owner/repo` without pinning a ref. Falls back to `"HEAD"` if rate-limited.
pub async fn resolve_github_head_ref(
    repo: &str,
    proxy_rules: &ProxyRuntimeRules,
    cancel: Arc<AtomicBool>,
) -> String {
    let api_url = format!("https://api.github.com/repos/{repo}/commits/HEAD");
    if let Ok(bytes) = download_bytes_with_limit(
        &api_url,
        512 * 1024,
        Duration::from_secs(15),
        "FloatSuite-Plugin-Store/1.0",
        proxy_rules,
        cancel,
        |_, _, _| {},
    )
    .await
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(sha) = v.get("sha").and_then(|s| s.as_str())
        && validate_commit_sha(sha).is_ok()
    {
        return sha.to_owned();
    }
    "HEAD".to_owned()
}

/// Atomically installs (or updates) a verified staging directory into
/// `<global_plugins_dir>/<id>.plugin/` and writes `.floatsuite-source.json`.
pub fn install_verified_plugin_atomic(
    staging_dir: &Path,
    global_plugins_dir: &Path,
    provenance: &InstalledPluginProvenance,
) -> Result<PathBuf, String> {
    validate_plugin_id(&provenance.id)?;
    fs::create_dir_all(global_plugins_dir).map_err(|e| {
        format!(
            "创建全局插件目录 '{}' 失败: {e}",
            global_plugins_dir.display()
        )
    })?;

    // Write provenance sidecar inside staging dir before atomic swap
    let prov_path = staging_dir.join(PROVENANCE_FILENAME);
    let prov_json = serde_json::to_string_pretty(provenance)
        .map_err(|e| format!("序列化插件来源元数据失败: {e}"))?;
    fs::write(&prov_path, prov_json)
        .map_err(|e| format!("写入插件来源元数据失败: {e}"))?;

    let final_dir = global_plugins_dir.join(format!("{}.plugin", provenance.id));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let backup_dir = global_plugins_dir.join(format!(".backup-{}-{ts}", provenance.id));
    let had_existing = final_dir.exists();

    if had_existing {
        fs::rename(&final_dir, &backup_dir).map_err(|e| {
            format!(
                "备份旧版插件 '{}' 失败: {e}",
                final_dir.display()
            )
        })?;
    }

    if let Err(move_err) = move_dir_with_fallback(staging_dir, &final_dir) {
        if had_existing && backup_dir.exists() {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        return Err(format!("安装插件到 '{}' 失败: {move_err}", final_dir.display()));
    }

    if had_existing && backup_dir.exists() {
        let _ = fs::remove_dir_all(&backup_dir);
    }

    Ok(final_dir)
}

fn move_dir_with_fallback(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)?;
    let _ = fs::remove_dir_all(src);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("创建目录 '{}' 失败: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("读取 '{}' 失败: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("读取目录项失败: {e}"))?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&p).map_err(|e| format!("读取元数据失败: {e}"))?;
        if meta.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else if meta.is_file() {
            fs::copy(&p, &target).map_err(|e| format!("复制文件 '{}' 失败: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// Removes an installed community plugin from `<global_plugins_dir>/<id>.plugin/`.
pub fn uninstall_global_plugin(global_plugins_dir: &Path, id: &str) -> Result<(), String> {
    validate_plugin_id(id)?;
    let target = global_plugins_dir.join(format!("{id}.plugin"));
    if !target.exists() {
        return Err(format!("未找到已安装插件 '{id}'"));
    }
    fs::remove_dir_all(&target)
        .map_err(|e| format!("卸载插件 '{}' 失败: {e}", target.display()))?;
    Ok(())
}

/// Reads `.floatsuite-source.json` provenance metadata from a plugin bundle directory if present.
pub fn read_plugin_provenance(bundle_dir: &Path) -> Option<InstalledPluginProvenance> {
    let text = fs::read_to_string(bundle_dir.join(PROVENANCE_FILENAME)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Scans `<global_plugins_dir>` and returns a map of `plugin_id -> InstalledPluginProvenance`.
pub fn list_installed_provenance(
    global_plugins_dir: &Path,
) -> BTreeMap<String, InstalledPluginProvenance> {
    let mut map = BTreeMap::new();
    let Ok(entries) = fs::read_dir(global_plugins_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(prov) = read_plugin_provenance(&path)
        {
            map.insert(prov.id.clone(), prov);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn build_tar_gz(files: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(name, typeflag, content) in files {
            let mut hdr = [0u8; 512];
            let name_bytes = name.as_bytes();
            assert!(name_bytes.len() <= 100);
            hdr[..name_bytes.len()].copy_from_slice(name_bytes);
            hdr[100..108].copy_from_slice(b"0000644\0");
            let size_oct = format!("{:011o}\0", content.len());
            hdr[124..136].copy_from_slice(size_oct.as_bytes());
            hdr[156] = typeflag;
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[148..156].fill(b' ');
            let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
            let chk = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(chk.as_bytes());
            tar.extend_from_slice(&hdr);
            if typeflag == b'0' || typeflag == 0 {
                tar.extend_from_slice(content);
                let pad = (512 - (content.len() % 512)) % 512;
                tar.resize(tar.len() + pad, 0);
            }
        }
        tar.resize(tar.len() + 1024, 0);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        enc.finish().unwrap()
    }

    const VALID_PKG_JSON: &str = r#"{
  "name": "demo-probe",
  "version": "1.2.0",
  "main": "./index.js",
  "description": "Demo verification plugin",
  "floatsuite": {
    "id": "demo-probe",
    "displayName": "Demo Probe"
  }
}"#;

    const VALID_INDEX_JS: &str = r#"
export const manifest = {
  id: "demo-probe",
  displayName: "Demo Probe",
  version: "1.2.0",
  description: "Demo verification plugin",
  scopes: ["*"],
};

export function render(ctx) {
  const ui = floatsuite.ui;
  return ui.page("Demo Probe", [
    ui.text("Ready"),
  ]);
}

export function onRequest(req) {
  return null;
}
"#;

    #[test]
    fn parses_github_repo_specs_and_validates_entries() {
        let a = parse_github_repo_spec("fb0sh/floatsuite-demo").unwrap();
        assert_eq!(a.slug(), "fb0sh/floatsuite-demo");
        assert_eq!(a.git_ref, None);
        assert_eq!(a.subdir, "");

        let b = parse_github_repo_spec("https://github.com/fb0sh/floatsuite-demo.git").unwrap();
        assert_eq!(b.slug(), "fb0sh/floatsuite-demo");

        let c = parse_github_repo_spec("fb0sh/floatsuite-demo@v1.2.0").unwrap();
        assert_eq!(c.git_ref.as_deref(), Some("v1.2.0"));

        let d = parse_github_repo_spec(
            "https://github.com/fb0sh/floatsuite-demo/tree/main/packages/demo",
        )
        .unwrap();
        assert_eq!(d.git_ref.as_deref(), Some("main"));
        assert_eq!(d.subdir, "packages/demo");

        assert!(parse_github_repo_spec("https://gitlab.com/a/b").is_err());
        assert!(validate_plugin_id("demo-probe").is_ok());
        assert!(validate_plugin_id("../evil").is_err());
        assert!(validate_commit_sha("0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(validate_commit_sha("main").is_err());
    }

    #[test]
    fn extracts_and_verifies_valid_plugin_bundle_end_to_end() {
        let archive = build_tar_gz(&[
            ("floatsuite-demo-abc123/package.json", b'0', VALID_PKG_JSON.as_bytes()),
            ("floatsuite-demo-abc123/index.js", b'0', VALID_INDEX_JS.as_bytes()),
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let (count, bytes) = extract_plugin_tar_gz(&archive, "", &staging).unwrap();
        assert_eq!(count, 2);
        assert!(bytes > 0);

        let entry = RegistryPluginEntry {
            id: "demo-probe".to_owned(),
            repo: "fb0sh/floatsuite-demo".to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            version: "1.2.0".to_owned(),
            display_name: "Demo Probe".to_owned(),
            description: "Demo verification plugin".to_owned(),
            author: "fb0sh".to_owned(),
            homepage: "https://github.com/fb0sh/floatsuite-demo".to_owned(),
            license: "MIT".to_owned(),
            categories: vec!["security".to_owned()],
            min_sdk_version: "2.8".to_owned(),
            subdir: String::new(),
        };

        let report = verify_plugin_dir(&staging, Some(&entry), None);
        assert!(report.ok, "expected valid plugin, errors={:?}", report.errors);
        assert_eq!(report.id, "demo-probe");
        assert_eq!(report.version, "1.2.0");
        assert_eq!(report.sha256.len(), 64);
        assert!(report.capabilities.contains(&"ui".to_owned()));
        assert!(report.capabilities.contains(&"proxy".to_owned()));

        // Re-verify with matching sha256 passes; tampered sha256 fails
        assert!(verify_plugin_dir(&staging, Some(&entry), Some(&report.sha256)).ok);
        let bad_hash = verify_plugin_dir(&staging, Some(&entry), Some("deadbeef"));
        assert!(!bad_hash.ok);
        assert!(bad_hash.errors.iter().any(|e| e.contains("SHA-256")));

        // Atomic install, provenance read, update, and uninstall
        let global_plugins = tmp.path().join("global-plugins");
        let prov = InstalledPluginProvenance {
            source: "registry".to_owned(),
            id: report.id.clone(),
            repo: entry.repo.clone(),
            commit: entry.commit.clone(),
            version: report.version.clone(),
            sha256: report.sha256.clone(),
            subdir: String::new(),
            homepage: entry.homepage.clone(),
            installed_at_ms: 1_767_141_920_000,
        };
        let installed = install_verified_plugin_atomic(&staging, &global_plugins, &prov).unwrap();
        assert!(installed.join("index.js").is_file());
        let loaded_prov = read_plugin_provenance(&installed).expect("provenance");
        assert_eq!(loaded_prov.commit, entry.commit);
        assert_eq!(list_installed_provenance(&global_plugins).len(), 1);

        uninstall_global_plugin(&global_plugins, "demo-probe").unwrap();
        assert!(!installed.exists());
    }

    #[test]
    fn rejects_broken_js_version_mismatch_symlinks_and_executables() {
        // 1) Tarball containing symlink must be rejected
        let sym_archive = build_tar_gz(&[
            ("repo-sha/package.json", b'0', VALID_PKG_JSON.as_bytes()),
            ("repo-sha/evil-link", b'2', b""),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        assert!(extract_plugin_tar_gz(&sym_archive, "", &tmp.path().join("s1")).is_err());

        // 2) Tarball containing disallowed executable (.sh / .exe) must be rejected
        let exe_archive = build_tar_gz(&[
            ("repo-sha/package.json", b'0', VALID_PKG_JSON.as_bytes()),
            ("repo-sha/payload.exe", b'0', b"MZ"),
        ]);
        assert!(extract_plugin_tar_gz(&exe_archive, "", &tmp.path().join("s2")).is_err());

        // 3) Tarball containing path traversal must be rejected
        let trav_archive = build_tar_gz(&[("repo-sha/../../etc/passwd", b'0', b"root")]);
        assert!(extract_plugin_tar_gz(&trav_archive, "", &tmp.path().join("s3")).is_err());

        // 4) Broken JS syntax must fail QuickJS-NG sandbox verification
        let bad_dir = tmp.path().join("bad-js");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join("package.json"), VALID_PKG_JSON).unwrap();
        fs::write(bad_dir.join("index.js"), "export function render( { syntax error").unwrap();
        let bad_report = verify_plugin_dir(&bad_dir, None, None);
        assert!(!bad_report.ok);
        assert!(bad_report.errors.iter().any(|e| e.contains("QuickJS")));

        // 5) Version mismatch against registry entry must fail
        let good_dir = tmp.path().join("good-js");
        fs::create_dir_all(&good_dir).unwrap();
        fs::write(good_dir.join("package.json"), VALID_PKG_JSON).unwrap();
        fs::write(good_dir.join("index.js"), VALID_INDEX_JS).unwrap();
        let wrong_entry = RegistryPluginEntry {
            id: "demo-probe".to_owned(),
            repo: "fb0sh/floatsuite-demo".to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            version: "9.9.9".to_owned(),
            display_name: "Demo Probe".to_owned(),
            description: "Demo".to_owned(),
            author: "fb0sh".to_owned(),
            ..Default::default()
        };
        let mismatch = verify_plugin_dir(&good_dir, Some(&wrong_entry), None);
        assert!(!mismatch.ok);
        assert!(mismatch.errors.iter().any(|e| e.contains("版本不一致")));
    }

    #[test]
    fn streaming_tar_extract_and_sha256_handle_multi_chunk_files_consistently() {
        let large_js = format!("// {}\n{VALID_INDEX_JS}", "x".repeat(96 * 1024));
        let archive = build_tar_gz(&[
            ("repo-sha/package.json", b'0', VALID_PKG_JSON.as_bytes()),
            ("repo-sha/index.js", b'0', large_js.as_bytes()),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("multi-chunk");
        let (count, bytes) = extract_plugin_tar_gz(&archive, "", &staging).unwrap();
        assert_eq!(count, 2);
        assert_eq!(bytes, (VALID_PKG_JSON.len() + large_js.len()) as u64);
        assert_eq!(fs::read_to_string(staging.join("index.js")).unwrap(), large_js);

        let (sha1, c1, b1) = compute_plugin_dir_sha256(&staging).unwrap();
        let (sha2, c2, b2) = compute_plugin_dir_sha256(&staging).unwrap();
        assert_eq!(sha1, sha2);
        assert_eq!((c1, b1), (c2, b2));
        assert_eq!(c1, 2);
        assert_eq!(b1, bytes);
    }

    #[test]
    fn verify_plugin_dir_flags_exec_and_home_capabilities_with_caution_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cli-runner.plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{
  "name": "cli-runner",
  "version": "1.0.0",
  "description": "Local CLI wrapper",
  "main": "index.js",
  "floatsuite": { "id": "cli-runner", "displayName": "CLI Runner" }
}"#,
        )
        .unwrap();
        fs::write(
            dir.join("index.js"),
            r#"
export function onTask() {
  const p = floatsuite.home.path("tools/run.bin");
  return floatsuite.exec(p, ["--check"]);
}
export function render() {
  return floatsuite.ui.page({ title: "CLI Runner", body: [floatsuite.ui.text(floatsuite.home.dir())] });
}
"#,
        )
        .unwrap();

        let report = verify_plugin_dir(&dir, None, None);
        assert!(report.ok, "exec-capable plugin must still pass verification: {report:?}");
        assert!(
            report.capabilities.iter().any(|c| c == "exec"),
            "expected 'exec' capability, got {:?}",
            report.capabilities
        );
        assert!(
            report.capabilities.iter().any(|c| c == "home"),
            "expected 'home' capability, got {:?}",
            report.capabilities
        );
        assert!(
            report.warnings.iter().any(|w| w.contains("慎用") && w.contains("floatsuite.exec")),
            "expected explicit caution warning for exec usage, got {:?}",
            report.warnings
        );
    }

    #[test]
    fn parse_pax_path_and_extract_handle_malformed_pax_multibyte_and_legacy_dir() {
        // Malformed short PAX lengths & non-UTF8 char boundaries must never panic.
        assert_eq!(parse_pax_path(b"1 path=a\n"), None);
        assert_eq!(parse_pax_path(b"0 \n"), None);
        let utf8_path = "repo/中文.js";
        let rec_body = format!(" path={utf8_path}\n");
        let rec_len = rec_body.len() + 2; // 2-digit length prefix
        let pax_rec = format!("{rec_len}{rec_body}");
        assert_eq!(
            parse_pax_path(pax_rec.as_bytes()).as_deref(),
            Some(utf8_path)
        );
        // Deliberately point `len` into the middle of a multi-byte UTF-8 sequence.
        let bad_boundary = format!("13 path={utf8_path}\n");
        let _ = parse_pax_path(bad_boundary.as_bytes());

        // Legacy tar directory entry (`typeflag = b'0'` + trailing `/`) must not block nested files.
        let tgz = build_tar_gz(&[
            ("repo-main/lib/", b'0', b""),
            ("repo-main/lib/helper.js", b'0', b"export const ok = 1;"),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let (count, _) = extract_plugin_tar_gz(&tgz, "", tmp.path()).expect("extract legacy dir");
        assert_eq!(count, 1);
        assert_eq!(
            fs::read_to_string(tmp.path().join("lib/helper.js")).unwrap(),
            "export const ok = 1;"
        );

        // Truncated partial 512-byte header block must error instead of silently returning EOF.
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[b'x'; 100]).unwrap();
        let bad_gz = enc.finish().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        assert!(extract_plugin_tar_gz(&bad_gz, "", tmp2.path()).is_err());
    }
}
