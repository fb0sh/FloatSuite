//! Cross-platform self-updater engine for FloatSuite (Magpie-inspired reliability + Winc UX).
//!
//! Design highlights:
//! - Reads GitHub Releases (`fb0sh/FloatSuite`) via GitHub API with automatic 302 `/releases/latest`
//!   redirect fallback when anonymous API requests hit 403/429 rate limits.
//! - Always fetches `SHA256SUMS.txt` from the canonical GitHub release (never trusting a mirror for
//!   checksums); optional `mirror_url` only accelerates asset downloads and is rejected if a single
//!   byte differs from the canonical SHA-256.
//! - Streams downloads directly to disk with `Range` resume, 45s per-read stall detection (no total
//!   timeout cap), automatic retries on 5xx / transient drops, `sync_all()` before verification,
//!   and safe archive extraction (Zip-Slip / Tar-Slip / symlink rejection).
//! - Platform-native atomic replacement & post-exit relaunch:
//!   - Linux: same-volume hidden staging -> `0755` -> atomic `rename` + dir `fsync` -> detached `exec`.
//!   - macOS: `.app` bundle unpacked as non-`.app` `payload` (prevents LaunchServices/Spotlight
//!     duplicate registration), swapped via APFS `renamex_np(RENAME_SWAP)` (or two-step rename with
//!     rollback) moving the running copy to `.retired` (never deleting a running bundle on macOS 13+),
//!     then detached relaunch with backoff-retried `open -n` and `Contents/MacOS/floatsuite` fallback
//!     logged to `~/.floatsuite/relaunch.log`.
//!   - Windows: moves running `.exe` aside to `.floatsuite.exe.old` via `MoveFileExW(REPLACE_EXISTING
//!     | WRITE_THROUGH)` and atomically moves the verified new `.exe` in place (rollback on error),
//!     then detached post-exit relaunch without requiring UAC or PowerShell `ExecutionPolicy Bypass`.
//! - Safe `DownloadOnly` degradation when running from `cargo run` (`target/debug` / `target/release`)
//!   or a read-only installation directory.

use std::cmp::Ordering as CmpOrdering;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use zip::ZipArchive;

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

/// Canonical GitHub repository hosting FloatSuite releases.
pub const GITHUB_REPO: &str = "fb0sh/FloatSuite";
pub const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_GITHUB_WEB_BASE: &str = "https://github.com";
pub const GITHUB_RELEASES_PAGE: &str = "https://github.com/fb0sh/FloatSuite/releases";

/// Delay after app launch before the first background update check (mirrors Winc's 5s startup grace).
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(5);
/// Per-read stall timeout during large asset download (Magpie pattern: slow links continue, dead links retry).
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(45);
/// Maximum retries on transient HTTP 5xx / network drop while preserving `.part` for `Range` resume.
const MAX_DOWNLOAD_ATTEMPTS: usize = 4;
/// Upper bound on any single release archive (256 MiB).
const MAX_RELEASE_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// Upper bound on small metadata responses (GitHub API JSON / `SHA256SUMS.txt`: 2 MiB).
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on extracted files per release archive.
const MAX_EXTRACT_FILES: usize = 256;
/// Upper bound on total extracted bytes per release archive (384 MiB).
const MAX_EXTRACT_BYTES: u64 = 384 * 1024 * 1024;

/// Persisted state file tracking last automatic check time & post-update error diagnostics.
pub const UPDATE_STATE_FILENAME: &str = "update-state.json";

/// How FloatSuite reacts when a check discovers a newer version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    /// Only highlight the subtle status-bar pill; download starts only when the user clicks.
    Notify,
    /// Download and verify in the background so the status bar jumps straight to "重启以更新" (default).
    #[default]
    Download,
}

impl UpdateMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::Download => "download",
        }
    }
}

/// Which release channel FloatSuite tracks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// Stable GitHub releases only (`prerelease == false`).
    #[default]
    Stable,
    /// Include pre-releases (e.g. `-beta.1`, `-rc.1`).
    Prerelease,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Prerelease => "prerelease",
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_check_interval() -> String {
    "6h".to_owned()
}

/// Persistent update configuration stored in `~/.floatsuite/config/updates.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesFileConfig {
    /// Enable automatic background update checks (5s after launch, then every `check_interval`).
    #[serde(default = "default_true")]
    pub auto_check: bool,
    /// Check cadence: `"30m"`, `"1h"`, `"6h"` (default), or `"24h"`.
    #[serde(default = "default_check_interval")]
    pub check_interval: String,
    /// `"download"` (default: auto-download & verify, prompt to restart) or `"notify"` (prompt only).
    #[serde(default)]
    pub mode: UpdateMode,
    /// `"stable"` (default) or `"prerelease"`.
    #[serde(default)]
    pub channel: UpdateChannel,
    /// Optional `https://` GitHub download mirror prefix (e.g. `https://gh-proxy.com/`).
    /// Only used for release asset downloads; `SHA256SUMS.txt` always comes from canonical GitHub.
    #[serde(default)]
    pub mirror_url: String,
    /// Optional dedicated proxy for updates (`http://...`, `socks5://...`, or `direct`).
    /// Empty string inherits FloatSuite's global upstream proxy rules.
    #[serde(default)]
    pub update_proxy: String,
}

impl Default for UpdatesFileConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            check_interval: default_check_interval(),
            mode: UpdateMode::Download,
            channel: UpdateChannel::Stable,
            mirror_url: String::new(),
            update_proxy: String::new(),
        }
    }
}

impl UpdatesFileConfig {
    /// Returns the check cadence in seconds (defaults to 6h for unknown strings).
    pub fn interval_secs(&self) -> u64 {
        match self.check_interval.trim().to_ascii_lowercase().as_str() {
            "30m" => 30 * 60,
            "1h" => 60 * 60,
            "6h" => 6 * 60 * 60,
            "24h" => 24 * 60 * 60,
            _ => 6 * 60 * 60,
        }
    }

    /// Returns a normalized copy with valid interval and trimmed mirror/proxy strings.
    pub fn normalized(&self) -> Self {
        let interval = match self.check_interval.trim().to_ascii_lowercase().as_str() {
            "30m" => "30m",
            "1h" => "1h",
            "6h" => "6h",
            "24h" => "24h",
            _ => "6h",
        };
        Self {
            auto_check: self.auto_check,
            check_interval: interval.to_owned(),
            mode: self.mode,
            channel: self.channel,
            mirror_url: self.mirror_url.trim().to_owned(),
            update_proxy: self.update_proxy.trim().to_owned(),
        }
    }
}

/// Persistent update check metadata stored in `<config_dir>/update-state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateCheckState {
    pub last_check_epoch_secs: u64,
    pub last_seen_remote_version: Option<String>,
}

impl UpdateCheckState {
    pub fn file_path(config_dir: &Path) -> PathBuf {
        config_dir.join(UPDATE_STATE_FILENAME)
    }

    pub fn load(config_dir: &Path) -> Self {
        fs::read_to_string(Self::file_path(config_dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_dir: &Path) -> io::Result<()> {
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);
        fs::create_dir_all(config_dir)?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let target = Self::file_path(config_dir);
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = config_dir.join(format!(
            ".{UPDATE_STATE_FILENAME}.tmp.{}.{seq}",
            std::process::id()
        ));
        let write_res = (|| -> io::Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &target)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res
    }

    /// Returns `true` when at least `interval_secs` have elapsed since the last automatic check.
    pub fn is_check_due(&self, interval_secs: u64) -> bool {
        let now = now_epoch_secs();
        now.saturating_sub(self.last_check_epoch_secs) >= interval_secs
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Validates a user-configured mirror prefix (`https://host/...`). Empty string is allowed (off).
pub fn validate_mirror_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("镜像前缀不能包含空白或控制字符".to_owned());
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err("镜像前缀必须以 https:// 开头（例如 https://gh-proxy.com/）".to_owned());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') || authority.contains('@') {
        return Err("镜像前缀缺少有效主机名".to_owned());
    }
    parse_host_port(authority, 443)?;
    Ok(())
}

/// Validates a user-configured dedicated update proxy (`http://`, `https://`, `socks5://`, `direct`).
pub fn validate_update_proxy(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("direct") {
        return Ok(());
    }
    let _ = parse_proxy_spec(trimmed)?;
    Ok(())
}

/// Parsed SemVer 2.0 triple + optional prerelease string.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: String,
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let s = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    let s = s.split('+').next().unwrap_or(s);
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, p),
        None => (s, ""),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre: pre.to_owned(),
    })
}

fn compare_pre(a: &str, b: &str) -> CmpOrdering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return CmpOrdering::Equal,
        (true, false) => return CmpOrdering::Greater,
        (false, true) => return CmpOrdering::Less,
        (false, false) => {}
    }
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (Some(pa), Some(pb)) => {
                let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => CmpOrdering::Less,
                    (Err(_), Ok(_)) => CmpOrdering::Greater,
                    (Err(_), Err(_)) => pa.cmp(pb),
                };
                if ord != CmpOrdering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return CmpOrdering::Greater,
            (None, Some(_)) => return CmpOrdering::Less,
            (None, None) => return CmpOrdering::Equal,
        }
    }
}

/// Compares two SemVer version strings (`v0.2.1` > `0.2.1-beta.10` > `0.2.1-beta.9` > `0.2.0`).
pub fn compare_versions(a: &str, b: &str) -> Option<CmpOrdering> {
    let va = parse_semver(a)?;
    let vb = parse_semver(b)?;
    Some(
        (va.major, va.minor, va.patch)
            .cmp(&(vb.major, vb.minor, vb.patch))
            .then_with(|| compare_pre(&va.pre, &vb.pre)),
    )
}

/// Returns `true` when `remote` is strictly newer than `current` per SemVer 2.0.
pub fn is_newer_version(remote: &str, current: &str) -> bool {
    compare_versions(remote, current) == Some(CmpOrdering::Greater)
}

/// Returns the canonical GitHub Release archive filename for the current `(OS, ARCH)`.
pub fn platform_asset_name() -> Option<&'static str> {
    asset_name_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Maps `(os, arch)` to FloatSuite's published GitHub Release asset name.
pub fn asset_name_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("floatsuite-linux-x86_64.tar.gz"),
        ("macos", "aarch64") => Some("floatsuite-macos-aarch64.tar.gz"),
        ("macos", "x86_64") => Some("floatsuite-macos-x86_64.tar.gz"),
        ("windows", "x86_64") => Some("floatsuite-windows-x86_64.zip"),
        _ => None,
    }
}

/// Physical installation layout of the currently running FloatSuite executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// macOS `.app` bundle (`.../FloatSuite.app`).
    MacOsAppBundle(PathBuf),
    /// Standalone executable binary (Linux `floatsuite`, Windows `floatsuite.exe`, bare macOS bin).
    StandaloneBinary(PathBuf),
}

impl InstallTarget {
    /// Directory that contains the installed binary or `.app` bundle (used for same-volume staging).
    pub fn parent_dir(&self) -> Option<&Path> {
        match self {
            Self::MacOsAppBundle(p) | Self::StandaloneBinary(p) => p.parent(),
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::MacOsAppBundle(p) | Self::StandaloneBinary(p) => p,
        }
    }
}

/// How FloatSuite delivers an available update on the current installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateDelivery {
    /// App can download, verify SHA-256, atomically replace itself, and relaunch.
    SelfReplace(InstallTarget),
    /// App notifies the user and opens the release page (e.g. `cargo run` dev build or read-only dir).
    DownloadOnly { reason: String },
}

impl UpdateDelivery {
    pub fn can_self_replace(&self) -> bool {
        matches!(self, Self::SelfReplace(_))
    }
}

/// Determines whether `exe` lives inside a macOS `.app` bundle (`.../Foo.app/Contents/MacOS/foo`).
pub fn detect_install_target(exe: &Path) -> InstallTarget {
    if let Some(macos_dir) = exe.parent()
        && macos_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
        && let Some(contents_dir) = macos_dir.parent()
        && contents_dir.file_name().and_then(|n| n.to_str()) == Some("Contents")
        && let Some(bundle_dir) = contents_dir.parent()
        && bundle_dir
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
    {
        return InstallTarget::MacOsAppBundle(bundle_dir.to_path_buf());
    }
    InstallTarget::StandaloneBinary(exe.to_path_buf())
}

/// Detects whether `exe` is running out of a Cargo build directory (`target/debug` or `target/release`).
fn is_cargo_dev_executable(exe: &Path) -> bool {
    let parts: Vec<String> = exe
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    parts.windows(2).any(|w| {
        w[0] == "target" && matches!(w[1].as_str(), "debug" | "release" | "deps")
    })
}

/// Non-destructively probes whether `dir` is writable by the current user.
fn is_dir_writable(dir: &Path) -> bool {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".floatsuite-write-probe.{}.{seq}",
        std::process::id()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Evaluates whether the running FloatSuite process can self-update in place or must fall back
/// to `DownloadOnly`.
pub fn detect_delivery_for_exe(exe: &Path) -> UpdateDelivery {
    if platform_asset_name().is_none() {
        return UpdateDelivery::DownloadOnly {
            reason: format!(
                "当前平台 ({}/{}) 暂无官方自动更新归档，将打开 GitHub Releases 下载页",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        };
    }
    if is_cargo_dev_executable(exe) {
        return UpdateDelivery::DownloadOnly {
            reason: "当前为源码开发构建（target/），仅检查提醒，点击将打开 GitHub Releases".to_owned(),
        };
    }
    let target = detect_install_target(exe);
    let Some(parent) = target.parent_dir() else {
        return UpdateDelivery::DownloadOnly {
            reason: "无法定位安装目录，点击将打开 GitHub Releases 下载页".to_owned(),
        };
    };
    if !is_dir_writable(parent) {
        return UpdateDelivery::DownloadOnly {
            reason: format!(
                "安装目录（{}）无写入权限，点击将打开 GitHub Releases 下载页",
                parent.display()
            ),
        };
    }
    UpdateDelivery::SelfReplace(target)
}

/// Convenience wrapper for `detect_delivery_for_exe` using `std::env::current_exe()`.
pub fn detect_current_delivery() -> UpdateDelivery {
    match std::env::current_exe() {
        Ok(exe) => detect_delivery_for_exe(&exe),
        Err(_) => UpdateDelivery::DownloadOnly {
            reason: "无法获取当前可执行文件路径，点击将打开 GitHub Releases 下载页".to_owned(),
        },
    }
}

/// Metadata for a discovered remote release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Normalized SemVer without leading `v` (e.g. `"0.2.2"`).
    pub version: String,
    /// Original Git tag (e.g. `"v0.2.2"`).
    pub tag: String,
    /// `true` for pre-releases (`-beta.x`, `-rc.x`).
    pub prerelease: bool,
    /// Markdown release notes body from GitHub (may be empty on 302 rate-limit fallback).
    pub notes: String,
    /// Human-browsable GitHub Release HTML URL.
    pub html_url: String,
    /// Platform-specific archive asset name (e.g. `floatsuite-linux-x86_64.tar.gz`).
    pub asset_name: String,
    /// Canonical direct GitHub download URL for the asset.
    pub asset_url: String,
    /// Expected lowercase hex SHA-256 checksum from canonical `SHA256SUMS.txt`.
    pub asset_sha256: String,
    /// Optional known archive byte size from GitHub API.
    pub asset_size: Option<u64>,
    /// Optional published timestamp (`published_at` ISO-8601).
    pub published_at: Option<String>,
}

/// Structured download/verification error indicating whether a user mirror was used (so UI can
/// offer one-click fallback to direct GitHub).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateDownloadError {
    pub message: String,
    pub used_mirror: Option<String>,
    pub cancelled: bool,
}

/// A fully downloaded, SHA-256-verified, extracted update staged next to the install target and
/// ready for atomic swap + relaunch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    pub target: InstallTarget,
    /// Directory holding the staged payload (`.floatsuite-update/`).
    pub staging_dir: PathBuf,
    /// Extracted payload path inside `staging_dir` (executable binary or renamed `.app` `payload`).
    pub staged_payload: PathBuf,
}

/// Endpoints used by [`fetch_latest_release_with_endpoints`] (overridable in tests).
#[derive(Debug, Clone)]
pub struct UpdateEndpoints {
    pub api_base: String,
    pub web_base: String,
    pub repo: String,
}

impl Default for UpdateEndpoints {
    fn default() -> Self {
        Self {
            api_base: DEFAULT_GITHUB_API_BASE.to_owned(),
            web_base: DEFAULT_GITHUB_WEB_BASE.to_owned(),
            repo: GITHUB_REPO.to_owned(),
        }
    }
}

/// Applies an optional `https://` mirror prefix to GitHub URLs only (Magpie `mirror.go` pattern).
pub fn apply_mirror_url(mirror_prefix: &str, raw_url: &str) -> (String, bool) {
    let prefix = mirror_prefix.trim();
    if prefix.is_empty() {
        return (raw_url.to_owned(), false);
    }
    let Ok(parsed) = parse_url(raw_url) else {
        return (raw_url.to_owned(), false);
    };
    let h = parsed.host.to_ascii_lowercase();
    let is_github = h == "github.com"
        || h.ends_with(".github.com")
        || h.ends_with(".githubusercontent.com");
    if !is_github {
        return (raw_url.to_owned(), false);
    }
    let normalized = if prefix.ends_with('/') {
        prefix.to_owned()
    } else {
        format!("{prefix}/")
    };
    (format!("{normalized}{raw_url}"), true)
}

/// Parses standard `sha256sum` output (`<64-hex>  <filename>` or `<64-hex> *<filename>`).
pub fn parse_sha256sums(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = raw_name.trim_start_matches('*');
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            continue;
        }
        map.insert(name.to_owned(), hash.to_ascii_lowercase());
    }
    map
}

#[derive(Debug, Deserialize)]
struct GhReleaseJson {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GhAssetJson>,
}

#[derive(Debug, Deserialize)]
struct GhAssetJson {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

/// Checks GitHub Releases for a newer version than `current_version`.
///
/// Returns `Ok(Some(release))` if a strictly newer version is available, `Ok(None)` if already
/// up to date, or `Err(msg)` on network/parse/checksum errors.
pub async fn fetch_latest_release(
    current_version: &str,
    cfg: &UpdatesFileConfig,
    global_proxy_rules: &ProxyRuntimeRules,
) -> Result<Option<ReleaseInfo>, String> {
    fetch_latest_release_with_endpoints(
        current_version,
        cfg,
        global_proxy_rules,
        &UpdateEndpoints::default(),
        platform_asset_name(),
    )
    .await
}

/// Endpoint-injectable implementation of [`fetch_latest_release`] for deterministic unit & loopback tests.
pub async fn fetch_latest_release_with_endpoints(
    current_version: &str,
    cfg: &UpdatesFileConfig,
    global_proxy_rules: &ProxyRuntimeRules,
    endpoints: &UpdateEndpoints,
    want_asset: Option<&str>,
) -> Result<Option<ReleaseInfo>, String> {
    let transport = resolve_transport(&cfg.update_proxy, global_proxy_rules)?;
    let api_base = endpoints.api_base.trim_end_matches('/');
    let web_base = endpoints.web_base.trim_end_matches('/');

    let api_url = match cfg.channel {
        UpdateChannel::Stable => format!("{api_base}/repos/{}/releases/latest", endpoints.repo),
        UpdateChannel::Prerelease => {
            format!("{api_base}/repos/{}/releases?per_page=10", endpoints.repo)
        }
    };

    let release_candidate: Option<GhReleaseJson> = match http_get_small(
        &api_url,
        &transport,
        &[("Accept", "application/vnd.github+json")],
        Duration::from_secs(20),
    )
    .await
    {
        Ok((200, bytes)) => match cfg.channel {
            UpdateChannel::Stable => {
                let rel: GhReleaseJson = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("解析 GitHub Release JSON 失败: {e}"))?;
                (!rel.draft).then_some(rel)
            }
            UpdateChannel::Prerelease => {
                let list: Vec<GhReleaseJson> = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("解析 GitHub Releases 列表失败: {e}"))?;
                list.into_iter()
                    .filter(|r| !r.draft && parse_semver(&r.tag_name).is_some())
                    .max_by(|a, b| {
                        compare_versions(&a.tag_name, &b.tag_name).unwrap_or(CmpOrdering::Equal)
                    })
            }
        },
        Ok((404, _)) => return Ok(None),
        Ok((status, _)) if status == 403 || status == 429 => {
            // Magpie fallback: GitHub API rate-limited -> resolve `/releases/latest` 302 redirect!
            let tag = resolve_latest_tag_via_redirect(web_base, &endpoints.repo, &transport).await?;
            Some(GhReleaseJson {
                html_url: Some(format!("{web_base}/{}/releases/tag/{tag}", endpoints.repo)),
                tag_name: tag,
                draft: false,
                prerelease: false,
                body: None,
                published_at: None,
                assets: Vec::new(),
            })
        }
        Err(api_err) if cfg.channel == UpdateChannel::Stable => {
            // Fallback to web redirect when API endpoint is unreachable/blocked.
            match resolve_latest_tag_via_redirect(web_base, &endpoints.repo, &transport).await {
                Ok(tag) => Some(GhReleaseJson {
                    html_url: Some(format!("{web_base}/{}/releases/tag/{tag}", endpoints.repo)),
                    tag_name: tag,
                    draft: false,
                    prerelease: false,
                    body: None,
                    published_at: None,
                    assets: Vec::new(),
                }),
                Err(_) => return Err(api_err),
            }
        }
        Ok((status, _)) => {
            return Err(format!("检查更新失败：GitHub 返回 HTTP {status}"));
        }
        Err(err) => return Err(err),
    };

    let Some(rel) = release_candidate else {
        return Ok(None);
    };

    let version = rel
        .tag_name
        .trim()
        .strip_prefix('v')
        .or_else(|| rel.tag_name.trim().strip_prefix('V'))
        .unwrap_or(rel.tag_name.trim())
        .to_owned();
    if parse_semver(&version).is_none() {
        return Err(format!("远端发布标签不是有效版本号: {}", rel.tag_name));
    }
    if !is_newer_version(&version, current_version) {
        return Ok(None);
    }

    let html_url = rel
        .html_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{web_base}/{}/releases/tag/{}", endpoints.repo, rel.tag_name));
    let notes = rel.body.unwrap_or_default().trim().to_owned();

    // Locate platform asset & fetch canonical SHA256SUMS.txt (always direct, never via mirror).
    let asset_name = want_asset.unwrap_or("").to_owned();
    let mut asset_url = String::new();
    let mut asset_size = None;
    let mut sums_url = format!(
        "{web_base}/{}/releases/download/{}/SHA256SUMS.txt",
        endpoints.repo, rel.tag_name
    );

    for a in &rel.assets {
        if a.name == asset_name {
            asset_url = a.browser_download_url.clone();
            asset_size = a.size;
        } else if a.name == "SHA256SUMS.txt" || a.name == "SHA256SUMS" {
            sums_url = a.browser_download_url.clone();
        }
    }
    if asset_url.is_empty() && !asset_name.is_empty() {
        asset_url = format!(
            "{web_base}/{}/releases/download/{}/{asset_name}",
            endpoints.repo, rel.tag_name
        );
    }

    let asset_sha256 = if !asset_name.is_empty() {
        match http_get_small(&sums_url, &transport, &[], Duration::from_secs(20)).await {
            Ok((200, bytes)) => {
                let text = String::from_utf8_lossy(&bytes);
                let sums = parse_sha256sums(&text);
                sums.get(&asset_name).cloned().unwrap_or_default()
            }
            _ => String::new(),
        }
    } else {
        String::new()
    };

    Ok(Some(ReleaseInfo {
        version,
        tag: rel.tag_name,
        prerelease: rel.prerelease,
        notes,
        html_url,
        asset_name,
        asset_url,
        asset_sha256,
        asset_size,
        published_at: rel.published_at,
    }))
}

/// Resolves the latest release tag via `GET /releases/latest` redirect without touching GitHub API.
///
/// Follows up to 8 intermediate redirects (e.g. `http://` -> `https://` or repository rename)
/// and stops as soon as a `Location` points to `/releases/tag/<semver>`, without downloading HTML.
async fn resolve_latest_tag_via_redirect(
    web_base: &str,
    repo: &str,
    transport: &UpdateTransport,
) -> Result<String, String> {
    let mut url = parse_url(&format!("{web_base}/{repo}/releases/latest"))?;
    for _ in 0..=8 {
        let (_conn, status, headers) =
            open_http_conn(&url, transport, &[], Duration::from_secs(15)).await?;
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = find_header(&headers, "location")
        {
            if let Some((_, after)) = loc.rsplit_once("/releases/tag/") {
                let tag = after.split(['?', '#']).next().unwrap_or("").trim();
                if !tag.is_empty() && parse_semver(tag).is_some() {
                    return Ok(tag.to_owned());
                }
            }
            url = resolve_redirect(&url, loc)?;
            continue;
        }
        return Err(format!("预期 302 重定向，实际收到 HTTP {status}"));
    }
    Err("解析最新版本重定向次数过多".to_owned())
}

/// Downloads `release`, verifies its full-file SHA-256 against `release.asset_sha256`, and extracts
/// it safely into a same-volume staging directory beside `target`.
pub async fn download_and_stage_update<F>(
    release: &ReleaseInfo,
    target: &InstallTarget,
    cfg: &UpdatesFileConfig,
    global_proxy_rules: &ProxyRuntimeRules,
    bypass_mirror: bool,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<StagedUpdate, UpdateDownloadError>
where
    F: FnMut(u64, Option<u64>, &str),
{
    if release.asset_url.is_empty() || release.asset_name.is_empty() {
        return Err(UpdateDownloadError {
            message: "该版本缺少当前平台的安装归档".to_owned(),
            used_mirror: None,
            cancelled: false,
        });
    }
    let Some(parent_dir) = target.parent_dir() else {
        return Err(UpdateDownloadError {
            message: "无法定位目标安装目录".to_owned(),
            used_mirror: None,
            cancelled: false,
        });
    };

    let transport = resolve_transport(&cfg.update_proxy, global_proxy_rules).map_err(|msg| {
        UpdateDownloadError {
            message: msg,
            used_mirror: None,
            cancelled: false,
        }
    })?;

    // If the initial check discovered the release tag but failed transiently while fetching
    // `SHA256SUMS.txt`, retry fetching the canonical checksum file right here before downloading
    // so valid release builds never silently degrade into opening a browser page.
    let expected_sha256 = if release.asset_sha256.len() == 64 {
        release.asset_sha256.clone()
    } else {
        on_progress(0, release.asset_size, "正在获取官方 SHA-256 校验清单...");
        let sums_url = derive_canonical_sums_url(release);
        let (status, bytes) =
            http_get_small(&sums_url, &transport, &[], Duration::from_secs(20))
                .await
                .map_err(|e| UpdateDownloadError {
                    message: format!(
                        "获取官方 SHA256SUMS.txt 失败（可检查网络或配置独立更新代理）: {e}"
                    ),
                    used_mirror: None,
                    cancelled: cancel.load(Ordering::Acquire),
                })?;
        if status != 200 {
            return Err(UpdateDownloadError {
                message: format!("获取官方 SHA256SUMS.txt 失败：HTTP {status}"),
                used_mirror: None,
                cancelled: false,
            });
        }
        let text = String::from_utf8_lossy(&bytes);
        let sums = parse_sha256sums(&text);
        match sums.get(&release.asset_name) {
            Some(h) if h.len() == 64 => h.clone(),
            _ => {
                return Err(UpdateDownloadError {
                    message: format!(
                        "官方 SHA256SUMS.txt 中未包含 {} 的校验摘要，拒绝自动安装",
                        release.asset_name
                    ),
                    used_mirror: None,
                    cancelled: false,
                });
            }
        }
    };

    let (download_url, used_mirror_flag) = if bypass_mirror {
        (release.asset_url.clone(), false)
    } else {
        apply_mirror_url(&cfg.mirror_url, &release.asset_url)
    };
    let used_mirror = used_mirror_flag.then(|| cfg.mirror_url.trim().to_owned());

    let staging_dir = parent_dir.join(".floatsuite-update");
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir).map_err(|e| UpdateDownloadError {
        message: format!("无法创建更新暂存目录 {}: {e}", staging_dir.display()),
        used_mirror: used_mirror.clone(),
        cancelled: false,
    })?;

    let part_path = staging_dir.join(format!("{}.part", release.asset_name));
    let dl_res = download_file_resumable(
        &download_url,
        &part_path,
        release.asset_size,
        &transport,
        Arc::clone(&cancel),
        &mut on_progress,
    )
    .await;

    if let Err(err) = dl_res {
        let cancelled = cancel.load(Ordering::Acquire);
        if cancelled {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        return Err(UpdateDownloadError {
            message: err,
            used_mirror,
            cancelled,
        });
    }

    on_progress(
        release.asset_size.unwrap_or(0),
        release.asset_size,
        "正在校验 SHA-256 完整性...",
    );

    let actual_hash = compute_file_sha256(&part_path).map_err(|e| {
        let _ = fs::remove_dir_all(&staging_dir);
        UpdateDownloadError {
            message: format!("读取下载文件校验失败: {e}"),
            used_mirror: used_mirror.clone(),
            cancelled: false,
        }
    })?;

    if !actual_hash.eq_ignore_ascii_case(&expected_sha256) {
        let _ = fs::remove_dir_all(&staging_dir);
        let msg = if let Some(ref m) = used_mirror {
            format!(
                "镜像 ({m}) 返回的文件 SHA-256 校验不匹配（已拒绝安装，建议直连 GitHub 重试）"
            )
        } else {
            format!(
                "下载文件 SHA-256 校验不匹配（期望 {}，实际 {}），已拒绝安装",
                &expected_sha256[..12],
                &actual_hash[..12.min(actual_hash.len())]
            )
        };
        return Err(UpdateDownloadError {
            message: msg,
            used_mirror,
            cancelled: false,
        });
    }

    on_progress(
        release.asset_size.unwrap_or(0),
        release.asset_size,
        "正在解压更新包...",
    );

    let extract_dir = staging_dir.join("extracted");
    let extract_res = if release.asset_name.ends_with(".tar.gz") {
        extract_tar_gz_safe(&part_path, &extract_dir)
    } else if release.asset_name.ends_with(".zip") {
        extract_zip_safe(&part_path, &extract_dir)
    } else {
        Err(format!("不支持的归档格式: {}", release.asset_name))
    };
    let _ = fs::remove_file(&part_path);

    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(UpdateDownloadError {
            message: err,
            used_mirror,
            cancelled: false,
        });
    }

    let staged_payload = locate_and_stage_payload(&extract_dir, &staging_dir, target).map_err(|e| {
        let _ = fs::remove_dir_all(&staging_dir);
        UpdateDownloadError {
            message: e,
            used_mirror,
            cancelled: false,
        }
    })?;
    let _ = fs::remove_dir_all(&extract_dir);

    Ok(StagedUpdate {
        version: release.version.clone(),
        target: target.clone(),
        staging_dir,
        staged_payload,
    })
}

/// Locates the extracted binary or `.app` bundle and moves it to a non-`.app` staged payload path
/// (`payload` / `floatsuite.new`) inside `staging_dir` so macOS LaunchServices never indexes a
/// duplicate `.app` beside the installed one.
fn locate_and_stage_payload(
    extract_dir: &Path,
    staging_dir: &Path,
    target: &InstallTarget,
) -> Result<PathBuf, String> {
    match target {
        InstallTarget::MacOsAppBundle(_) => {
            let app_src = find_extracted_app_bundle(extract_dir)
                .ok_or_else(|| "更新包中未找到 FloatSuite.app".to_owned())?;
            let bin = app_src.join("Contents/MacOS/floatsuite");
            if !bin.is_file() {
                return Err("更新包中的 FloatSuite.app 缺少 Contents/MacOS/floatsuite".to_owned());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
            }
            let payload = staging_dir.join("payload");
            fs::rename(&app_src, &payload)
                .map_err(|e| format!("移动暂存应用包失败: {e}"))?;
            Ok(payload)
        }
        InstallTarget::StandaloneBinary(_) => {
            let expected_names: &[&str] = if cfg!(windows) {
                &["floatsuite.exe", "floatsuite-app.exe"]
            } else {
                &["floatsuite", "floatsuite-app"]
            };
            let bin_src = find_extracted_binary(extract_dir, expected_names)
                .ok_or_else(|| "更新包中未找到 FloatSuite 可执行文件".to_owned())?;
            let payload_name = if cfg!(windows) {
                "floatsuite.new.exe"
            } else {
                "floatsuite.new"
            };
            let payload = staging_dir.join(payload_name);
            fs::rename(&bin_src, &payload)
                .map_err(|e| format!("移动暂存可执行文件失败: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&payload, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("设置新二进制可执行权限失败: {e}"))?;
            }
            Ok(payload)
        }
    }
}

fn find_extracted_app_bundle(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            return Some(p);
        }
    }
    None
}

fn find_extracted_binary(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    for name in names {
        let direct = dir.join(name);
        if direct.is_file() {
            return Some(direct);
        }
    }
    // Check macOS archive layout (`FloatSuite.app/Contents/MacOS/floatsuite`) if running as bare macOS binary.
    let nested = dir.join("FloatSuite.app/Contents/MacOS/floatsuite");
    if nested.is_file() {
        return Some(nested);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            for name in names {
                let cand = p.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Cleans up any leftover `.floatsuite-retired` / `.floatsuite.exe.old` / `.floatsuite-update`
/// artifacts from a previous successful or interrupted update (call once at app startup).
pub fn cleanup_retired_artifacts(current_exe: &Path) {
    let target = detect_install_target(current_exe);
    let Some(parent) = target.parent_dir() else {
        return;
    };
    let _ = fs::remove_dir_all(parent.join(".floatsuite-retired"));
    let _ = fs::remove_dir_all(parent.join(".floatsuite-update"));
    let _ = fs::remove_file(parent.join(".floatsuite.exe.old"));
    if let Some(name) = current_exe.file_name().and_then(|n| n.to_str()) {
        let _ = fs::remove_file(parent.join(format!(".{name}.old")));
    }
}

/// Atomically replaces the installed binary or macOS `.app` bundle with `staged` without yet
/// exiting the process.
pub fn apply_staged_update(staged: &StagedUpdate) -> Result<(), String> {
    match &staged.target {
        InstallTarget::MacOsAppBundle(bundle) => apply_macos_bundle_swap(&staged.staged_payload, bundle, &staged.staging_dir),
        InstallTarget::StandaloneBinary(bin) => apply_binary_replace(&staged.staged_payload, bin, &staged.staging_dir),
    }
}

/// Atomically swaps `staged` into place and spawns a detached post-exit relaunch helper waiting on
/// the current process PID so the new version starts cleanly as soon as this process exits.
pub fn apply_staged_and_schedule_relaunch(
    staged: &StagedUpdate,
    global_root: &Path,
) -> Result<(), String> {
    apply_staged_update(staged)?;
    spawn_detached_relaunch(&staged.target, global_root)
}

fn apply_binary_replace(staged_bin: &Path, target_bin: &Path, staging_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let parent = target_bin
            .parent()
            .ok_or_else(|| "无法定位目标二进制目录".to_owned())?;
        let fname = target_bin
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("floatsuite.exe");
        let old_path = parent.join(format!(".{fname}.old"));
        let _ = fs::remove_file(&old_path);
        // Windows allows renaming a running executable aside, then atomically moving the new exe in place.
        win32_move_replace(target_bin, &old_path)
            .map_err(|e| format!("无法移开当前运行程序: {e}"))?;
        if let Err(e) = win32_move_replace(staged_bin, target_bin) {
            let _ = win32_move_replace(&old_path, target_bin);
            return Err(format!("写入新版程序失败（已自动回滚）: {e}"));
        }
        let _ = fs::remove_dir_all(staging_dir);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(staged_bin, target_bin)
            .map_err(|e| format!("原子替换可执行文件失败: {e}"))?;
        sync_parent_dir(target_bin);
        let _ = fs::remove_dir_all(staging_dir);
        Ok(())
    }
}

fn apply_macos_bundle_swap(
    staged_payload: &Path,
    bundle: &Path,
    staging_dir: &Path,
) -> Result<(), String> {
    let parent = bundle
        .parent()
        .ok_or_else(|| "无法定位 .app 所在目录".to_owned())?;
    let retired_dir = parent.join(".floatsuite-retired");
    let _ = fs::remove_dir_all(&retired_dir);
    fs::create_dir_all(&retired_dir)
        .map_err(|e| format!("创建旧版本退避目录失败: {e}"))?;
    let retired_slot = retired_dir.join("previous");

    // Prefer APFS/HFS+ single-step atomic RENAME_SWAP so there is never a window without `bundle`.
    #[cfg(target_os = "macos")]
    {
        match macos_rename_swap(staged_payload, bundle) {
            Ok(()) => {
                // `staged_payload` now holds the running old bundle; move it into `.floatsuite-retired`
                // (never delete a running bundle on macOS 13+).
                if fs::rename(staged_payload, &retired_slot).is_ok() {
                    let _ = fs::remove_dir_all(staging_dir);
                }
                sync_parent_dir(bundle);
                return Ok(());
            }
            Err(SwapError::Unsupported) => {}
            Err(SwapError::Io(e)) => {
                let _ = fs::remove_dir_all(&retired_dir);
                return Err(format!("原子互换应用包失败: {e}"));
            }
        }
    }

    // Two-step rename fallback (works on any filesystem, with rollback on step-2 failure).
    fs::rename(bundle, &retired_slot).map_err(|e| {
        let _ = fs::remove_dir_all(&retired_dir);
        format!("移开当前应用包失败: {e}")
    })?;
    if let Err(e) = fs::rename(staged_payload, bundle) {
        let _ = fs::rename(&retired_slot, bundle);
        let _ = fs::remove_dir_all(&retired_dir);
        return Err(format!("写入新版应用包失败（已自动回滚）: {e}"));
    }
    sync_parent_dir(bundle);
    let _ = fs::remove_dir_all(staging_dir);
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    if let Some(dir) = path.parent()
        && let Ok(f) = File::open(dir)
    {
        let _ = f.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

#[cfg(target_os = "macos")]
enum SwapError {
    Unsupported,
    Io(io::Error),
}

#[cfg(target_os = "macos")]
fn macos_rename_swap(a: &Path, b: &Path) -> Result<(), SwapError> {
    use std::ffi::{CString, c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt as _;

    const RENAME_SWAP: c_uint = 0x0000_0002;
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    let ca = CString::new(a.as_os_str().as_bytes())
        .map_err(|e| SwapError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let cb = CString::new(b.as_os_str().as_bytes())
        .map_err(|e| SwapError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    // SAFETY: `ca` and `cb` are valid NUL-terminated C strings passed to standard macOS syscall.
    let rc = unsafe { renamex_np(ca.as_ptr(), cb.as_ptr(), RENAME_SWAP) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(45 | 22 | 78) => Err(SwapError::Unsupported), // ENOTSUP / EINVAL / ENOSYS on macOS
        _ => Err(SwapError::Io(err)),
    }
}

#[cfg(windows)]
fn win32_move_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain([0]).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `from_w` and `to_w` are NUL-terminated UTF-16 strings for Win32 `MoveFileExW`.
    let ok = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Spawns a detached OS helper that waits for this PID to exit and then launches the new binary/bundle.
fn spawn_detached_relaunch(target: &InstallTarget, global_root: &Path) -> Result<(), String> {
    let pid = std::process::id();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let log_path = global_root.join("relaunch.log");
        let _ = fs::create_dir_all(global_root);
        let script = match target {
            InstallTarget::MacOsAppBundle(_) => concat!(
                "pid=\"$1\"; bundle=\"$2\"; exe=\"$3\"; log=\"$4\"; ",
                "i=0; while kill -0 \"$pid\" 2>/dev/null; do ",
                "  i=$((i + 1)); if [ \"$i\" -ge 300 ]; then exit 1; fi; sleep 0.2; ",
                "done; ",
                "for w in 0.5 1 1 2 2 3 4; do ",
                "  if open -n \"$bundle\" >>\"$log\" 2>&1; then exit 0; fi; ",
                "  sleep \"$w\"; ",
                "done; ",
                "echo \"$(date) open -n failed, falling back to exec\" >>\"$log\" 2>&1; ",
                "exec \"$exe\" </dev/null >/dev/null 2>&1"
            ),
            InstallTarget::StandaloneBinary(_) => concat!(
                "pid=\"$1\"; bin=\"$2\"; ",
                "i=0; while kill -0 \"$pid\" 2>/dev/null; do ",
                "  i=$((i + 1)); if [ \"$i\" -ge 300 ]; then exit 1; fi; sleep 0.2; ",
                "done; ",
                "exec \"$bin\" </dev/null >/dev/null 2>&1"
            ),
        };
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh", &pid.to_string()]);
        cmd.arg(target.path());
        if matches!(target, InstallTarget::MacOsAppBundle(_)) {
            cmd.arg(target.path().join("Contents/MacOS/floatsuite"));
            cmd.arg(&log_path);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        cmd.spawn()
            .map_err(|e| format!("启动重启辅助进程失败: {e}"))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = global_root;
        let ps = system_powershell();
        let script = r#"
$pidWait = [int]$env:FLOATSUITE_RELAUNCH_PID
$exe = $env:FLOATSUITE_RELAUNCH_EXE
$exited = $false
for ($i = 0; $i -lt 300; $i++) {
    if (-not (Get-Process -Id $pidWait -ErrorAction SilentlyContinue)) { $exited = $true; break }
    Start-Sleep -Milliseconds 200
}
if ($exited) { Start-Process -FilePath $exe }
"#;
        Command::new(ps)
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("FLOATSUITE_RELAUNCH_PID", pid.to_string())
            .env("FLOATSUITE_RELAUNCH_EXE", target.path())
            .env_remove("PSModulePath")
            .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动 Windows 重启辅助进程失败: {e}"))?;
        Ok(())
    }
}

#[cfg(windows)]
fn system_powershell() -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let cand = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if cand.is_file() {
            return cand;
        }
    }
    PathBuf::from("powershell.exe")
}

// ============================================================================
// HTTP Transport (TLS + Proxy Override + Redirects + Resumable Streaming)
// ============================================================================

#[derive(Debug, Clone)]
enum UpdateTransport {
    Direct,
    ExplicitProxy(ExplicitProxy),
    GlobalRules(ProxyRuntimeRules),
}

#[derive(Debug, Clone)]
struct ExplicitProxy {
    kind: UpstreamProxyKind,
    host: String,
    port: u16,
    username: String,
    password: String,
}

fn derive_canonical_sums_url(release: &ReleaseInfo) -> String {
    if let Some((prefix, _)) = release.asset_url.rsplit_once('/')
        && !prefix.is_empty()
    {
        return format!("{prefix}/SHA256SUMS.txt");
    }
    let tag = if release.tag.trim().is_empty() {
        format!("v{}", release.version.trim())
    } else {
        release.tag.trim().to_owned()
    };
    format!("{DEFAULT_GITHUB_WEB_BASE}/{GITHUB_REPO}/releases/download/{tag}/SHA256SUMS.txt")
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn matches_no_proxy(host: &str, no_proxy_list: &str) -> bool {
    let host_l = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if host_l.is_empty() {
        return false;
    }
    for raw in no_proxy_list.split([',', ';']) {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        if pat == "<local>" {
            if !host_l.contains('.') || is_loopback_host(&host_l) {
                return true;
            }
            continue;
        }
        let pat_host = pat
            .split_once(':')
            .filter(|(h, p)| !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            .map_or(pat.as_str(), |(h, _)| h);
        if let Some(suffix) = pat_host.strip_prefix("*.") {
            if host_l == suffix
                || (host_l.ends_with(suffix)
                    && host_l.as_bytes().get(host_l.len().saturating_sub(suffix.len() + 1))
                        == Some(&b'.'))
            {
                return true;
            }
        } else if let Some(suffix) = pat_host.strip_prefix('.') {
            if host_l == suffix
                || (host_l.ends_with(suffix)
                    && host_l.as_bytes().get(host_l.len().saturating_sub(suffix.len() + 1))
                        == Some(&b'.'))
            {
                return true;
            }
        } else if host_l == pat_host
            || (host_l.ends_with(pat_host)
                && host_l.as_bytes().get(host_l.len().saturating_sub(pat_host.len() + 1))
                    == Some(&b'.'))
        {
            return true;
        }
    }
    false
}

/// Parses a Windows `Internet Settings\ProxyServer` registry value such as:
/// - `127.0.0.1:7890`
/// - `http=127.0.0.1:7890;https=127.0.0.1:7890`
/// - `socks=127.0.0.1:7891`
#[cfg(any(windows, test))]
fn parse_windows_proxy_server(raw: &str, target_scheme: &str) -> Option<ExplicitProxy> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        let with_scheme = if trimmed.contains("://") {
            trimmed.to_owned()
        } else {
            format!("http://{trimmed}")
        };
        return parse_proxy_spec(&with_scheme).ok();
    }
    let mut http_entry = None;
    let mut https_entry = None;
    let mut socks_entry = None;
    for part in trimmed.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "https" => https_entry = Some(v),
            "http" => http_entry = Some(v),
            "socks" | "socks5" => socks_entry = Some(v),
            _ => {}
        }
    }
    let chosen = if target_scheme.eq_ignore_ascii_case("https") {
        https_entry
            .map(|v| ("http://", v))
            .or_else(|| http_entry.map(|v| ("http://", v)))
            .or_else(|| socks_entry.map(|v| ("socks5://", v)))
    } else {
        http_entry
            .map(|v| ("http://", v))
            .or_else(|| socks_entry.map(|v| ("socks5://", v)))
    }?;
    let spec = if chosen.1.contains("://") {
        chosen.1.to_owned()
    } else {
        format!("{}{}", chosen.0, chosen.1)
    };
    parse_proxy_spec(&spec).ok()
}

#[cfg(windows)]
fn read_windows_system_proxy(url: &ParsedUrl) -> Option<ExplicitProxy> {
    const HKEY_CURRENT_USER: isize = -2147483647isize; // 0x80000001
    const KEY_READ: u32 = 0x0002_0019;
    const REG_DWORD: u32 = 4;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn read_dword(hkey: isize, name: &str) -> Option<u32> {
        let wname = to_wide(name);
        let mut ty = 0u32;
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        // SAFETY: `hkey` is an open registry handle; `val` is a valid 4-byte out buffer.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                (&mut val as *mut u32).cast::<u8>(),
                &mut len,
            )
        };
        (rc == 0 && ty == REG_DWORD).then_some(val)
    }

    fn read_string(hkey: isize, name: &str) -> Option<String> {
        let wname = to_wide(name);
        let mut ty = 0u32;
        let mut len = 0u32;
        // SAFETY: first call queries required byte length with null data pointer.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc != 0 || !(ty == REG_SZ || ty == REG_EXPAND_SZ) || len == 0 || len > 8192 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        let mut out_len = (buf.len() * 2) as u32;
        // SAFETY: `buf` is allocated with `out_len` writable bytes.
        let rc2 = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr().cast::<u8>(),
                &mut out_len,
            )
        };
        if rc2 != 0 {
            return None;
        }
        let units = (out_len as usize / 2).min(buf.len());
        let slice = &buf[..units];
        let trimmed = match slice.iter().position(|&c| c == 0) {
            Some(nul) => &slice[..nul],
            None => slice,
        };
        Some(String::from_utf16_lossy(trimmed))
    }

    let sub = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut hkey: isize = 0;
    // SAFETY: `sub` is NUL-terminated UTF-16; `hkey` receives the opened handle on success.
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return None;
    }
    struct KeyGuard(isize);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            // SAFETY: closes handle opened by `RegOpenKeyExW`.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
    let _guard = KeyGuard(hkey);

    if read_dword(hkey, "ProxyEnable").unwrap_or(0) == 0 {
        return None;
    }
    if let Some(bypass) = read_string(hkey, "ProxyOverride")
        && matches_no_proxy(&url.host, &bypass)
    {
        return None;
    }
    let server = read_string(hkey, "ProxyServer")?;
    parse_windows_proxy_server(&server, &url.scheme)
}

fn detect_system_proxy_for_url(url: &ParsedUrl) -> Option<ExplicitProxy> {
    if is_loopback_host(&url.host) {
        return None;
    }
    let no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if !no_proxy.is_empty() && matches_no_proxy(&url.host, &no_proxy) {
        return None;
    }
    let keys: &[&str] = if url.scheme.eq_ignore_ascii_case("https") {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for key in keys {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let normalized = if trimmed.contains("://") {
                trimmed.to_owned()
            } else {
                format!("http://{trimmed}")
            };
            if let Ok(proxy) = parse_proxy_spec(&normalized) {
                return Some(proxy);
            }
        }
    }
    #[cfg(windows)]
    {
        read_windows_system_proxy(url)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn resolve_transport(
    update_proxy: &str,
    global_rules: &ProxyRuntimeRules,
) -> Result<UpdateTransport, String> {
    let trimmed = update_proxy.trim();
    if trimmed.is_empty() {
        return Ok(UpdateTransport::GlobalRules(global_rules.clone()));
    }
    if trimmed.eq_ignore_ascii_case("direct") {
        return Ok(UpdateTransport::Direct);
    }
    Ok(UpdateTransport::ExplicitProxy(parse_proxy_spec(trimmed)?))
}

fn parse_proxy_spec(raw: &str) -> Result<ExplicitProxy, String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("更新代理地址不能包含空白或控制字符".to_owned());
    }
    let (kind, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (UpstreamProxyKind::Http, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (UpstreamProxyKind::Http, r)
    } else if let Some(r) = trimmed
        .strip_prefix("socks5://")
        .or_else(|| trimmed.strip_prefix("socks5h://"))
    {
        (UpstreamProxyKind::Socks5, r)
    } else {
        return Err("更新代理需以 http://、https://、socks5:// 开头，或填 direct".to_owned());
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (creds, host_port) = match authority.rsplit_once('@') {
        Some((c, hp)) => (Some(c), hp),
        None => (None, authority),
    };
    let (username, password) = match creds {
        Some(c) => match c.split_once(':') {
            Some((u, p)) => (u.to_owned(), p.to_owned()),
            None => (c.to_owned(), String::new()),
        },
        None => (String::new(), String::new()),
    };
    let (host, port) = parse_host_port(host_port, match kind {
        UpstreamProxyKind::Http => 8080,
        UpstreamProxyKind::Socks5 => 1080,
        UpstreamProxyKind::Direct => 80,
    })?;
    Ok(ExplicitProxy {
        kind,
        host,
        port,
        username,
        password,
    })
}

#[derive(Debug, Clone)]
struct ParsedUrl {
    scheme: String,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(raw: &str) -> Result<ParsedUrl, String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("更新 URL 包含非法空白或控制字符: {trimmed}"));
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (scheme, rest) = if without_frag.len() >= 8
        && without_frag.as_bytes()[..8].eq_ignore_ascii_case(b"https://")
    {
        ("https".to_owned(), &without_frag[8..])
    } else if without_frag.len() >= 7
        && without_frag.as_bytes()[..7].eq_ignore_ascii_case(b"http://")
    {
        ("http".to_owned(), &without_frag[7..])
    } else {
        return Err(format!("不支持的更新 URL 协议: {trimmed}"));
    };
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
        return Err(format!("更新 URL 不支持内嵌认证信息: {trimmed}"));
    }
    let (host, port) = parse_host_port(authority, default_port)?;
    Ok(ParsedUrl {
        scheme,
        host,
        port,
        path_and_query,
    })
}

fn parse_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    let auth = authority.trim();
    if auth.is_empty() {
        return Err("URL 缺少主机名".to_owned());
    }
    if auth.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("主机地址包含非法字符: {auth}"));
    }
    if let Some(after) = auth.strip_prefix('[') {
        let (h, tail) = after
            .split_once(']')
            .ok_or_else(|| format!("无效 IPv6 主机地址: {auth}"))?;
        if h.is_empty() || h.parse::<std::net::IpAddr>().is_err() {
            return Err(format!("无效 IPv6 主机地址: {auth}"));
        }
        let port = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("无效端口: {auth}"))?
        };
        return Ok((h.to_owned(), port));
    }
    if auth.contains(['[', ']']) {
        return Err(format!("无效主机地址: {auth}"));
    }
    if let Some((h, p)) = auth.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return Err(format!("无效主机地址或端口: {auth}"));
        }
        let port = p
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("无效端口: {auth}"))?;
        return Ok((h.to_owned(), port));
    }
    Ok((auth.to_owned(), default_port))
}

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Result<ParsedUrl, String> {
    let loc = location.trim();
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
        return parse_url(without_frag);
    }
    if let Some(rest) = without_frag.strip_prefix("//") {
        return parse_url(&format!("{}://{rest}", base.scheme));
    }
    let path_and_query = if without_frag.starts_with('/') {
        without_frag.to_owned()
    } else if without_frag.starts_with('?') {
        let base_path = base
            .path_and_query
            .split('?')
            .next()
            .unwrap_or("/");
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
    Ok(ParsedUrl {
        scheme: base.scheme.clone(),
        host: base.host.clone(),
        port: base.port,
        path_and_query,
    })
}

enum ConnStream {
    Plain(BufReader<TcpStream>),
    Tls(Box<BufReader<tokio_rustls::client::TlsStream<TcpStream>>>),
}

async fn open_http_conn(
    url: &ParsedUrl,
    transport: &UpdateTransport,
    extra_headers: &[(&str, &str)],
    connect_timeout: Duration,
) -> Result<(ConnStream, u16, Vec<(String, String)>), String> {
    let use_tls = url.scheme == "https";
    let default_port = if use_tls { 443 } else { 80 };
    let host_hdr = if url.host.contains(':') {
        if url.port == default_port {
            format!("[{}]", url.host)
        } else {
            format!("[{}]:{}", url.host, url.port)
        }
    } else if url.port == default_port {
        url.host.clone()
    } else {
        format!("{}:{}", url.host, url.port)
    };

    let (tcp, is_http_plain_proxy, proxy_auth) = tokio::time::timeout(connect_timeout, async {
        match transport {
            UpdateTransport::Direct => {
                let s = TcpStream::connect((url.host.as_str(), url.port))
                    .await
                    .map_err(|e| format!("连接 {} 失败: {e}", url.host))?;
                Ok::<_, String>((s, false, None))
            }
            UpdateTransport::ExplicitProxy(p) => match p.kind {
                UpstreamProxyKind::Socks5 => {
                    let s = connect_via_socks5_direct(
                        &url.host,
                        url.port,
                        &p.host,
                        p.port,
                        &p.username,
                        &p.password,
                    )
                    .await
                    .map_err(|e| format!("更新 SOCKS5 代理连接失败: {e}"))?;
                    Ok((s, false, None))
                }
                UpstreamProxyKind::Http => {
                    if use_tls {
                        let s = connect_via_http_proxy_direct(
                            &url.host,
                            url.port,
                            &p.host,
                            p.port,
                            &p.username,
                            &p.password,
                        )
                        .await
                        .map_err(|e| format!("更新 HTTP 代理 CONNECT 失败: {e}"))?;
                        Ok((s, false, None))
                    } else {
                        let s = TcpStream::connect((p.host.as_str(), p.port))
                            .await
                            .map_err(|e| format!("更新 HTTP 代理连接失败: {e}"))?;
                        let auth = format_proxy_authorization_basic(&p.username, &p.password);
                        Ok((s, true, auth))
                    }
                }
                UpstreamProxyKind::Direct => {
                    let s = TcpStream::connect((url.host.as_str(), url.port))
                        .await
                        .map_err(|e| format!("连接 {} 失败: {e}", url.host))?;
                    Ok((s, false, None))
                }
            },
            UpdateTransport::GlobalRules(rules) => match rules.resolve_upstream(&url.host) {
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
                    Ok((s, false, None))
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
                    if let Some(sys) = detect_system_proxy_for_url(url) {
                        match sys.kind {
                            UpstreamProxyKind::Socks5 => {
                                let s = connect_via_socks5_direct(
                                    &url.host,
                                    url.port,
                                    &sys.host,
                                    sys.port,
                                    &sys.username,
                                    &sys.password,
                                )
                                .await
                                .map_err(|e| format!("系统 SOCKS5 代理连接失败: {e}"))?;
                                Ok((s, false, None))
                            }
                            UpstreamProxyKind::Http => {
                                if use_tls {
                                    let s = connect_via_http_proxy_direct(
                                        &url.host,
                                        url.port,
                                        &sys.host,
                                        sys.port,
                                        &sys.username,
                                        &sys.password,
                                    )
                                    .await
                                    .map_err(|e| format!("系统 HTTP 代理 CONNECT 失败: {e}"))?;
                                    Ok((s, false, None))
                                } else {
                                    let s = TcpStream::connect((sys.host.as_str(), sys.port))
                                        .await
                                        .map_err(|e| format!("系统 HTTP 代理连接失败: {e}"))?;
                                    let auth = format_proxy_authorization_basic(
                                        &sys.username,
                                        &sys.password,
                                    );
                                    Ok((s, true, auth))
                                }
                            }
                            UpstreamProxyKind::Direct => {
                                let s =
                                    connect_direct_with_overrides(&url.host, url.port, Some(rules))
                                        .await
                                        .map_err(|e| format!("连接 {} 失败: {e}", url.host))?;
                                Ok((s, false, None))
                            }
                        }
                    } else {
                        let s = connect_direct_with_overrides(&url.host, url.port, Some(rules))
                            .await
                            .map_err(|e| format!("连接 {} 失败: {e}", url.host))?;
                        Ok((s, false, None))
                    }
                }
            },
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
    let mut req = format!(
        "GET {target_req} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: FloatSuite/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(auth) = proxy_auth {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    let mut conn = if use_tls {
        let sni = url.host.clone();
        let server_name = rustls::pki_types::ServerName::try_from(sni.clone())
            .map_err(|e| format!("无效 SNI '{sni}': {e}"))?;
        let connector = TlsConnector::from(build_tls_client_config(true));
        let mut tls = tokio::time::timeout(connect_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| format!("TLS 握手超时 ({sni})"))?
            .map_err(|e| format!("TLS 握手失败 ({sni}): {e}"))?;
        tls.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("发送请求失败: {e}"))?;
        tls.flush()
            .await
            .map_err(|e| format!("刷新请求失败: {e}"))?;
        ConnStream::Tls(Box::new(BufReader::with_capacity(64 * 1024, tls)))
    } else {
        let mut tcp = tcp;
        tcp.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("发送请求失败: {e}"))?;
        tcp.flush()
            .await
            .map_err(|e| format!("刷新请求失败: {e}"))?;
        ConnStream::Plain(BufReader::with_capacity(64 * 1024, tcp))
    };

    let (status, headers) = match &mut conn {
        ConnStream::Plain(r) => read_http_head(r, connect_timeout).await?,
        ConnStream::Tls(r) => read_http_head(r, connect_timeout).await?,
    };
    Ok((conn, status, headers))
}

async fn read_http_head<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    timeout: Duration,
) -> Result<(u16, Vec<(String, String)>), String> {
    let mut head = Vec::with_capacity(1024);
    let mut line = Vec::with_capacity(256);
    loop {
        line.clear();
        let n = tokio::time::timeout(timeout, reader.read_until(b'\n', &mut line))
            .await
            .map_err(|_| "等待响应头超时".to_owned())?
            .map_err(|e| format!("读取响应头失败: {e}"))?;
        if n == 0 {
            return Err("服务器提前关闭连接".to_owned());
        }
        head.extend_from_slice(&line);
        if head.len() > 64 * 1024 {
            return Err("响应头过大".to_owned());
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let status_line = lines.next().ok_or_else(|| "缺少 HTTP 状态行".to_owned())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("无效 HTTP 状态行: {status_line}"))?;
    let mut headers = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    Ok((status, headers))
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

async fn drain_chunked_trailers<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    timeout: Duration,
) -> Result<(), String> {
    let mut trailer_bytes = 0usize;
    loop {
        let cap = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
        let line = tokio::time::timeout(
            timeout,
            read_line_crlf_capped(reader, cap, crate::http_wire::WireError::HeaderTooLarge),
        )
        .await
        .map_err(|_| "读取 chunk 尾部超时".to_owned())?
        .map_err(|e| format!("读取 chunk 尾部失败: {e}"))?;
        if line.is_empty() {
            return Ok(());
        }
        trailer_bytes = trailer_bytes.saturating_add(line.len() + 2);
        if trailer_bytes > MAX_HEADER_BYTES {
            return Err("chunk 尾部响应头过大".to_owned());
        }
    }
}

async fn http_get_small(
    initial_url: &str,
    transport: &UpdateTransport,
    extra_headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut url = parse_url(initial_url)?;
    for _ in 0..=8 {
        let (mut conn, status, headers) =
            open_http_conn(&url, transport, extra_headers, timeout).await?;
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = find_header(&headers, "location")
        {
            url = resolve_redirect(&url, loc)?;
            continue;
        }
        let is_chunked = find_header(&headers, "transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let content_len = if is_chunked {
            None
        } else {
            find_header(&headers, "content-length").and_then(|v| v.parse::<usize>().ok())
        };
        let mut out = Vec::new();
        match &mut conn {
            ConnStream::Plain(r) => {
                read_body_into(r, is_chunked, content_len, MAX_METADATA_BYTES, timeout, &mut out)
                    .await?
            }
            ConnStream::Tls(r) => {
                read_body_into(r, is_chunked, content_len, MAX_METADATA_BYTES, timeout, &mut out)
                    .await?
            }
        }
        return Ok((status, out));
    }
    Err("重定向次数过多".to_owned())
}

async fn read_body_into<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    is_chunked: bool,
    content_len: Option<usize>,
    limit: usize,
    timeout: Duration,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if is_chunked {
        loop {
            let size_line = tokio::time::timeout(
                timeout,
                read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large),
            )
            .await
            .map_err(|_| "读取 chunk 大小超时".to_owned())?
            .map_err(|e| format!("读取 chunk 大小失败: {e}"))?;
            let chunk_len =
                parse_chunk_size(&size_line).map_err(|e| format!("无效 chunk 长度: {e}"))?;
            if chunk_len == 0 {
                drain_chunked_trailers(reader, timeout).await?;
                return Ok(());
            }
            if out.len().saturating_add(chunk_len) > limit {
                return Err("响应体超出大小限制".to_owned());
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            tokio::time::timeout(timeout, reader.read_exact(&mut out[start..]))
                .await
                .map_err(|_| "读取 chunk 数据超时".to_owned())?
                .map_err(|e| format!("读取 chunk 数据失败: {e}"))?;
            tokio::time::timeout(timeout, consume_chunk_terminator(reader))
                .await
                .map_err(|_| "读取 chunk 分隔符超时".to_owned())?
                .map_err(|e| format!("chunk 分隔符无效: {e}"))?;
        }
    }
    if let Some(cl) = content_len
        && cl > limit
    {
        return Err("响应体超出大小限制".to_owned());
    }
    let mut buf = [0u8; 16 * 1024];
    let mut remaining = content_len;
    loop {
        if remaining == Some(0) {
            break;
        }
        let max_read = remaining.map_or(buf.len(), |r| r.min(buf.len()));
        let n = tokio::time::timeout(timeout, reader.read(&mut buf[..max_read]))
            .await
            .map_err(|_| "读取响应体超时".to_owned())?
            .map_err(|e| format!("读取响应体失败: {e}"))?;
        if n == 0 {
            if let Some(rem) = remaining
                && rem > 0
            {
                return Err("服务器提前关闭连接，响应体不完整".to_owned());
            }
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err("响应体超出大小限制".to_owned());
        }
        out.extend_from_slice(&buf[..n]);
        if let Some(ref mut r) = remaining {
            *r -= n;
        }
    }
    Ok(())
}

/// Streams an update asset directly to `dest_part` with `Range` resume, 45s per-chunk stall timeout,
/// and automatic retry on transient 5xx/network drops.
async fn download_file_resumable<F>(
    initial_url: &str,
    dest_part: &Path,
    expected_size: Option<u64>,
    transport: &UpdateTransport,
    cancel: Arc<AtomicBool>,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u64, Option<u64>, &str),
{
    let mut last_err = String::new();
    for attempt in 1..=MAX_DOWNLOAD_ATTEMPTS {
        if cancel.load(Ordering::Acquire) {
            return Err("更新下载已取消".to_owned());
        }
        let mut have = fs::metadata(dest_part).map(|m| m.len()).unwrap_or(0);
        if attempt > 1 {
            on_progress(have, expected_size, &format!("网络中断，正在断点续传（第 {attempt} 次）..."));
            tokio::time::sleep(Duration::from_millis(600 * attempt as u64)).await;
        } else {
            on_progress(have, expected_size, "正在连接下载服务器...");
        }

        match download_attempt_once(
            initial_url,
            dest_part,
            &mut have,
            expected_size,
            transport,
            &cancel,
            on_progress,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(AttemptErr::Fatal(e)) => return Err(e),
            Err(AttemptErr::Retryable(e)) => {
                last_err = e;
            }
        }
    }
    Err(format!("下载更新包失败（已重试 {MAX_DOWNLOAD_ATTEMPTS} 次）: {last_err}"))
}

enum AttemptErr {
    Retryable(String),
    Fatal(String),
}

#[allow(clippy::too_many_arguments)]
async fn download_attempt_once<F>(
    initial_url: &str,
    dest_part: &Path,
    have: &mut u64,
    expected_size: Option<u64>,
    transport: &UpdateTransport,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<(), AttemptErr>
where
    F: FnMut(u64, Option<u64>, &str),
{
    let mut url = parse_url(initial_url).map_err(AttemptErr::Fatal)?;
    for _ in 0..=8 {
        if cancel.load(Ordering::Acquire) {
            return Err(AttemptErr::Fatal("更新下载已取消".to_owned()));
        }
        let range_val = format!("bytes={}-", *have);
        let extra: Vec<(&str, &str)> = if *have > 0 {
            vec![("Range", range_val.as_str())]
        } else {
            Vec::new()
        };
        let (mut conn, status, headers) = open_http_conn(&url, transport, &extra, Duration::from_secs(25))
            .await
            .map_err(AttemptErr::Retryable)?;

        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = find_header(&headers, "location")
        {
            url = resolve_redirect(&url, loc).map_err(AttemptErr::Fatal)?;
            continue;
        }

        if matches!(status, 429 | 500 | 502 | 503 | 504) {
            return Err(AttemptErr::Retryable(format!("服务器返回 HTTP {status}")));
        }

        let append = if status == 206 && *have > 0 {
            let range_start = format!("{}-", *have);
            let range_ok = find_header(&headers, "content-range").is_some_and(|cr| {
                let t = cr.trim();
                t.len() >= 6
                    && t.as_bytes()[..6].eq_ignore_ascii_case(b"bytes ")
                    && t[6..].trim_start().starts_with(&range_start)
            });
            if !range_ok {
                // Reject mismatched/missing Content-Range on 206 so we never corrupt the `.part`
                // file by appending or writing an unexpected byte offset at 0.
                let _ = fs::remove_file(dest_part);
                *have = 0;
                return Err(AttemptErr::Retryable(
                    "服务器返回的 Content-Range 与断点位置不匹配，正在重新下载".to_owned(),
                ));
            }
            true
        } else if status == 200 {
            *have = 0;
            false
        } else if status == 416 && *have > 0 {
            // Range not satisfiable (stale `.part` bigger than file) -> restart from byte 0.
            let _ = fs::remove_file(dest_part);
            *have = 0;
            return Err(AttemptErr::Retryable("断点位置过期，正在重新下载".to_owned()));
        } else {
            return Err(AttemptErr::Fatal(format!("下载服务器返回 HTTP {status}")));
        };

        let is_chunked = find_header(&headers, "transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let content_len = if is_chunked {
            None
        } else {
            find_header(&headers, "content-length").and_then(|v| v.parse::<u64>().ok())
        };
        let total = content_len
            .map(|cl| cl.saturating_add(*have))
            .or(expected_size);
        if let Some(t) = total
            && t > MAX_RELEASE_ARCHIVE_BYTES
        {
            return Err(AttemptErr::Fatal(
                "更新包体积超出安全上限 (256 MiB)".to_owned(),
            ));
        }

        let mut file = if append {
            OpenOptions::new()
                .append(true)
                .open(dest_part)
                .map_err(|e| AttemptErr::Fatal(format!("打开续传文件失败: {e}")))?
        } else {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(dest_part)
                .map_err(|e| AttemptErr::Fatal(format!("创建下载文件失败: {e}")))?
        };

        on_progress(*have, total, "正在下载更新包...");
        let stream_res = match &mut conn {
            ConnStream::Plain(r) => {
                stream_to_file(
                    r,
                    &mut file,
                    is_chunked,
                    content_len,
                    expected_size,
                    have,
                    total,
                    cancel,
                    on_progress,
                )
                .await
            }
            ConnStream::Tls(r) => {
                stream_to_file(
                    r,
                    &mut file,
                    is_chunked,
                    content_len,
                    expected_size,
                    have,
                    total,
                    cancel,
                    on_progress,
                )
                .await
            }
        };
        if let Err(e) = stream_res {
            let _ = file.flush();
            return Err(e);
        }
        file.flush()
            .and_then(|()| file.sync_all())
            .map_err(|e| AttemptErr::Fatal(format!("刷新更新包到磁盘失败: {e}")))?;
        return Ok(());
    }
    Err(AttemptErr::Fatal("下载重定向次数过多".to_owned()))
}

#[allow(clippy::too_many_arguments)]
async fn stream_to_file<R, F>(
    reader: &mut BufReader<R>,
    file: &mut File,
    is_chunked: bool,
    content_len: Option<u64>,
    expected_size: Option<u64>,
    have: &mut u64,
    total: Option<u64>,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<(), AttemptErr>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnMut(u64, Option<u64>, &str),
{
    let mut last_report = Instant::now();
    let mut report = |done: u64, force: bool| {
        if force || last_report.elapsed() >= Duration::from_millis(120) {
            on_progress(done, total, "正在下载更新包...");
            last_report = Instant::now();
        }
    };

    if is_chunked {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(AttemptErr::Fatal("更新下载已取消".to_owned()));
            }
            let size_line = tokio::time::timeout(
                DOWNLOAD_STALL_TIMEOUT,
                read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large),
            )
            .await
            .map_err(|_| AttemptErr::Retryable("下载连接长时间无响应".to_owned()))?
            .map_err(|e| AttemptErr::Retryable(format!("读取数据块长度失败: {e}")))?;
            let mut rem = parse_chunk_size(&size_line)
                .map_err(|e| AttemptErr::Retryable(format!("无效 chunk 长度: {e}")))?;
            if rem == 0 {
                let _ = drain_chunked_trailers(reader, DOWNLOAD_STALL_TIMEOUT).await;
                break;
            }
            while rem > 0 {
                if cancel.load(Ordering::Acquire) {
                    return Err(AttemptErr::Fatal("更新下载已取消".to_owned()));
                }
                let want = rem.min(buf.len());
                let got = tokio::time::timeout(DOWNLOAD_STALL_TIMEOUT, reader.read(&mut buf[..want]))
                    .await
                    .map_err(|_| AttemptErr::Retryable("下载连接停滞超时".to_owned()))?
                    .map_err(|e| AttemptErr::Retryable(format!("读取下载流失败: {e}")))?;
                if got == 0 {
                    return Err(AttemptErr::Retryable("下载流提前结束".to_owned()));
                }
                *have = have.saturating_add(got as u64);
                if *have > MAX_RELEASE_ARCHIVE_BYTES {
                    return Err(AttemptErr::Fatal("更新包体积超出安全上限 (256 MiB)".to_owned()));
                }
                file.write_all(&buf[..got])
                    .map_err(|e| AttemptErr::Fatal(format!("写入更新包失败: {e}")))?;
                rem -= got;
                report(*have, false);
            }
            tokio::time::timeout(DOWNLOAD_STALL_TIMEOUT, consume_chunk_terminator(reader))
                .await
                .map_err(|_| AttemptErr::Retryable("下载连接停滞超时".to_owned()))?
                .map_err(|e| AttemptErr::Retryable(format!("chunk 分隔符无效: {e}")))?;
        }
        report(*have, true);
        return Ok(());
    }

    let mut remaining = content_len;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AttemptErr::Fatal("更新下载已取消".to_owned()));
        }
        if remaining == Some(0) {
            break;
        }
        let want = remaining.map_or(buf.len(), |r| (r as usize).min(buf.len()));
        let n = tokio::time::timeout(DOWNLOAD_STALL_TIMEOUT, reader.read(&mut buf[..want]))
            .await
            .map_err(|_| AttemptErr::Retryable("下载连接长时间无响应".to_owned()))?
            .map_err(|e| AttemptErr::Retryable(format!("读取下载流失败: {e}")))?;
        if n == 0 {
            if let Some(rem) = remaining
                && rem > 0
            {
                return Err(AttemptErr::Retryable("连接提前断开，尚未下载完整".to_owned()));
            }
            if remaining.is_none()
                && let Some(exp) = expected_size
                && *have < exp
            {
                return Err(AttemptErr::Retryable(
                    "连接提前断开，已下载字节少于预期".to_owned(),
                ));
            }
            break;
        }
        *have = have.saturating_add(n as u64);
        if *have > MAX_RELEASE_ARCHIVE_BYTES {
            return Err(AttemptErr::Fatal("更新包体积超出安全上限 (256 MiB)".to_owned()));
        }
        file.write_all(&buf[..n])
            .map_err(|e| AttemptErr::Fatal(format!("写入更新包失败: {e}")))?;
        if let Some(ref mut r) = remaining {
            *r -= n as u64;
        }
        report(*have, false);
    }
    report(*have, true);
    Ok(())
}

/// Computes lowercase hex SHA-256 of a file on disk using streaming 64 KiB reads.
pub fn compute_file_sha256(path: &Path) -> io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex_bytes = [0u8; 64];
    for (i, b) in digest.iter().enumerate() {
        hex_bytes[i * 2] = HEX[(b >> 4) as usize];
        hex_bytes[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    Ok(String::from_utf8(hex_bytes.to_vec()).expect("ascii hex"))
}

// ============================================================================
// Safe Archive Extraction (Zip-Slip / Tar-Slip / Symlink Protected)
// ============================================================================

fn sanitize_archive_entry_path(raw: &str) -> Result<Option<PathBuf>, String> {
    let cleaned = raw.replace('\\', "/");
    let mut out = PathBuf::new();
    for comp in Path::new(&cleaned).components() {
        match comp {
            Component::Normal(s) => {
                let st = s.to_string_lossy();
                if st.is_empty() || st.contains('\0') || st.contains(':') {
                    return Err(format!("更新包包含非法路径: '{raw}'"));
                }
                out.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("更新包包含越界路径: '{raw}'"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

fn extract_zip_safe(zip_path: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("创建解压目录失败: {e}"))?;
    let f = File::open(zip_path).map_err(|e| format!("打开 ZIP 更新包失败: {e}"))?;
    let mut archive = ZipArchive::new(f).map_err(|e| format!("解析 ZIP 更新包失败: {e}"))?;
    let mut files = 0usize;
    let mut total_bytes = 0u64;
    let mut buf = [0u8; 32 * 1024];

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("读取 ZIP 条目失败: {e}"))?;
        if entry.is_symlink() {
            return Err(format!("更新包包含不允许的符号链接: {}", entry.name()));
        }
        let Some(rel) = sanitize_archive_entry_path(entry.name())? else {
            continue;
        };
        let target = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|e| format!("创建目录失败: {e}"))?;
            continue;
        }
        files += 1;
        if files > MAX_EXTRACT_FILES {
            return Err("更新包文件数量超出安全上限".to_owned());
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
        }
        let mut out = File::create(&target).map_err(|e| format!("写入文件失败: {e}"))?;
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| format!("解压文件失败: {e}"))?;
            if n == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(n as u64);
            if total_bytes > MAX_EXTRACT_BYTES {
                return Err("更新包解压体积超出安全上限".to_owned());
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("写入解压数据失败: {e}"))?;
        }
        out.sync_all().map_err(|e| format!("落盘解压文件失败: {e}"))?;
    }
    Ok(())
}

fn extract_tar_gz_safe(tar_gz_path: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("创建解压目录失败: {e}"))?;
    let f = File::open(tar_gz_path).map_err(|e| format!("打开 tar.gz 更新包失败: {e}"))?;
    let mut gz = GzDecoder::new(f);
    let mut header = [0u8; 512];
    let mut files = 0usize;
    let mut total_bytes = 0u64;
    let mut pax_long_path: Option<String> = None;
    let mut pax_long_linkpath: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_long_name: Option<String> = None;
    let mut gnu_long_link: Option<String> = None;
    let mut buf = [0u8; 32 * 1024];

    loop {
        if !read_exact_or_eof(&mut gz, &mut header)
            .map_err(|e| format!("读取 tar.gz 头失败: {e}"))?
        {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let raw_size = parse_tar_octal(&header[124..136])
            .ok_or_else(|| "tar.gz 头部长度字段无效".to_owned())?;
        let typeflag = header[156];
        #[cfg(unix)]
        let mode = parse_tar_octal(&header[100..108]).unwrap_or(0o644) as u32;

        // Handle GNU LongName ('L'), GNU LongLink ('K'), and PAX extended header ('x').
        if typeflag == b'L' || typeflag == b'K' || typeflag == b'x' {
            if raw_size > 64 * 1024 {
                return Err("tar 扩展头体积超出安全上限".to_owned());
            }
            let pad = (512 - (raw_size % 512)) % 512;
            let mut data = vec![0u8; raw_size as usize];
            gz.read_exact(&mut data)
                .map_err(|e| format!("读取 tar 扩展头失败: {e}"))?;
            skip_bytes(&mut gz, pad).map_err(|e| format!("跳过 tar 填充失败: {e}"))?;
            let text = String::from_utf8_lossy(&data);
            if typeflag == b'L' {
                gnu_long_name = Some(text.trim_end_matches('\0').to_owned());
            } else if typeflag == b'K' {
                gnu_long_link = Some(text.trim_end_matches('\0').to_owned());
            } else {
                for line in text.lines() {
                    if let Some((_, kv)) = line.split_once(' ') {
                        if let Some(val) = kv.strip_prefix("path=") {
                            pax_long_path = Some(val.to_owned());
                        } else if let Some(val) = kv.strip_prefix("linkpath=") {
                            pax_long_linkpath = Some(val.to_owned());
                        } else if let Some(val) = kv.strip_prefix("size=")
                            && let Ok(sz) = val.parse::<u64>()
                        {
                            pax_size = Some(sz);
                        }
                    }
                }
            }
            continue;
        }

        let size = pax_size.take().unwrap_or(raw_size);
        let pad = (512 - (size % 512)) % 512;

        let raw_name = pax_long_path
            .take()
            .or_else(|| gnu_long_name.take())
            .unwrap_or_else(|| {
                let name = cstr(&header[0..100]);
                let prefix = cstr(&header[345..500]);
                if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                }
            });
        let raw_linkname = pax_long_linkpath
            .take()
            .or_else(|| gnu_long_link.take())
            .unwrap_or_else(|| cstr(&header[157..257]));

        if typeflag == b'g' {
            skip_bytes(&mut gz, size + pad).map_err(|e| format!("跳过 tar 全局扩展头失败: {e}"))?;
            continue;
        }
        if typeflag == b'2' {
            return Err(format!("更新包包含不允许的符号链接: {raw_name}"));
        }

        let Some(rel) = sanitize_archive_entry_path(&raw_name)? else {
            skip_bytes(&mut gz, size + pad).map_err(|e| format!("跳过 tar 条目失败: {e}"))?;
            continue;
        };
        let target = dest.join(&rel);

        // Safely materialize in-archive hardlinks ('1'): FloatSuite's macOS tar.gz hardlinks
        // `FloatSuite.app/Contents/MacOS/floatsuite` and `floatsuite`; depending on APFS/tar
        // traversal order, EITHER entry can be the regular file and the other the hardlink.
        if typeflag == b'1' {
            skip_bytes(&mut gz, size + pad).map_err(|e| format!("跳过 tar 硬链接填充失败: {e}"))?;
            let Some(link_rel) = sanitize_archive_entry_path(&raw_linkname)? else {
                return Err(format!("更新包包含无效硬链接目标: '{raw_linkname}'"));
            };
            let src = dest.join(&link_rel);
            let meta = fs::symlink_metadata(&src)
                .map_err(|_| format!("更新包硬链接目标不存在: '{raw_linkname}'"))?;
            if !meta.file_type().is_file() {
                return Err(format!("更新包硬链接目标不是普通文件: '{raw_linkname}'"));
            }
            if rel == link_rel {
                continue;
            }
            files += 1;
            if files > MAX_EXTRACT_FILES {
                return Err("更新包文件数量超出安全上限".to_owned());
            }
            total_bytes = total_bytes.saturating_add(meta.len());
            if total_bytes > MAX_EXTRACT_BYTES {
                return Err("更新包解压体积超出安全上限".to_owned());
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
            }
            if target.exists() {
                let _ = fs::remove_file(&target);
            }
            if fs::hard_link(&src, &target).is_err() {
                fs::copy(&src, &target)
                    .map_err(|e| format!("复制 tar 硬链接文件失败: {e}"))?;
            }
            continue;
        }

        if typeflag == b'5' {
            fs::create_dir_all(&target).map_err(|e| format!("创建目录失败: {e}"))?;
            skip_bytes(&mut gz, size + pad).map_err(|e| format!("跳过 tar 目录失败: {e}"))?;
            continue;
        }
        if typeflag != 0 && typeflag != b'0' {
            skip_bytes(&mut gz, size + pad).map_err(|e| format!("跳过 tar 特殊条目失败: {e}"))?;
            continue;
        }

        files += 1;
        if files > MAX_EXTRACT_FILES {
            return Err("更新包文件数量超出安全上限".to_owned());
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
        }
        let mut out = File::create(&target).map_err(|e| format!("创建解压文件失败: {e}"))?;
        let mut remaining = size;
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = gz
                .read(&mut buf[..want])
                .map_err(|e| format!("解压 tar.gz 文件失败: {e}"))?;
            if n == 0 {
                return Err("tar.gz 更新包数据不完整".to_owned());
            }
            total_bytes = total_bytes.saturating_add(n as u64);
            if total_bytes > MAX_EXTRACT_BYTES {
                return Err("更新包解压体积超出安全上限".to_owned());
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("写入解压文件失败: {e}"))?;
            remaining -= n as u64;
        }
        out.sync_all().map_err(|e| format!("落盘解压文件失败: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let perm = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(perm));
        }
        skip_bytes(&mut gz, pad).map_err(|e| format!("跳过 tar 填充失败: {e}"))?;
    }
    Ok(())
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated tar header"));
        }
        filled += n;
    }
    Ok(true)
}

fn skip_bytes<R: Read>(r: &mut R, mut count: u64) -> io::Result<()> {
    let mut scratch = [0u8; 4096];
    while count > 0 {
        let want = (count as usize).min(scratch.len());
        let n = r.read(&mut scratch[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while skipping tar padding/entry",
            ));
        }
        count -= n as u64;
    }
    Ok(())
}

fn cstr(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn parse_tar_octal(slice: &[u8]) -> Option<u64> {
    let s = cstr(slice);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(trimmed, 8).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn make_tar_gz_with_file(name: &str, content: &[u8], executable: bool) -> Vec<u8> {
        let mut tar = Vec::new();
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        let mode = if executable { b"0000755\0" } else { b"0000644\0" };
        hdr[100..108].copy_from_slice(mode);
        let size_oct = format!("{:011o}\0", content.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let csum_oct = format!("{csum:06o}\0 ");
        hdr[148..156].copy_from_slice(csum_oct.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(content);
        let pad = (512 - (content.len() % 512)) % 512;
        tar.resize(tar.len() + pad, 0);
        tar.resize(tar.len() + 1024, 0);

        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        enc.finish().unwrap()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn semver_ordering_handles_prereleases_and_prefixes() {
        assert!(is_newer_version("0.2.2", "0.2.1"));
        assert!(is_newer_version("v0.2.2", "0.2.1"));
        assert!(is_newer_version("0.2.1", "0.2.1-beta.10"));
        assert!(is_newer_version("0.2.1-beta.10", "0.2.1-beta.9"));
        assert!(!is_newer_version("0.2.1", "0.2.1"));
        assert!(!is_newer_version("0.2.0", "0.2.1"));
        assert!(!is_newer_version("0.2.1-beta.1", "0.2.1"));
        assert!(!is_newer_version("not-a-version", "0.2.1"));
    }

    #[test]
    fn parse_sha256sums_and_mirror_prefix_rules() {
        let hash = "a".repeat(64);
        let parsed = parse_sha256sums(&format!(
            "{hash}  floatsuite-linux-x86_64.tar.gz\n{hash} *floatsuite-windows-x86_64.zip\ninvalid line\n{hash} ../escape.tar.gz\n"
        ));
        assert_eq!(parsed.get("floatsuite-linux-x86_64.tar.gz"), Some(&hash));
        assert_eq!(parsed.get("floatsuite-windows-x86_64.zip"), Some(&hash));
        assert_eq!(parsed.len(), 2);

        let (m, used) = apply_mirror_url(
            "https://gh-proxy.example",
            "https://github.com/fb0sh/FloatSuite/releases/download/v0.2.2/a.tar.gz",
        );
        assert!(used);
        assert_eq!(
            m,
            "https://gh-proxy.example/https://github.com/fb0sh/FloatSuite/releases/download/v0.2.2/a.tar.gz"
        );
        let (local, used_local) =
            apply_mirror_url("https://gh-proxy.example", "http://127.0.0.1:9999/a.tar.gz");
        assert!(!used_local);
        assert_eq!(local, "http://127.0.0.1:9999/a.tar.gz");

        assert!(validate_mirror_url("").is_ok());
        assert!(validate_mirror_url("https://gh-proxy.example/").is_ok());
        assert!(validate_mirror_url("http://insecure.example/").is_err());
        assert!(validate_update_proxy("direct").is_ok());
        assert!(validate_update_proxy("socks5://127.0.0.1:1080").is_ok());
        assert!(validate_update_proxy("ftp://bad").is_err());
    }

    #[test]
    fn delivery_detects_cargo_dev_and_macos_app_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let dev_bin = tmp.path().join("target/debug/floatsuite-app");
        fs::create_dir_all(dev_bin.parent().unwrap()).unwrap();
        fs::write(&dev_bin, b"dev").unwrap();
        assert!(!detect_delivery_for_exe(&dev_bin).can_self_replace());

        let mac_bin = tmp
            .path()
            .join("Applications/FloatSuite.app/Contents/MacOS/floatsuite");
        fs::create_dir_all(mac_bin.parent().unwrap()).unwrap();
        fs::write(&mac_bin, b"bin").unwrap();
        assert_eq!(
            detect_install_target(&mac_bin),
            InstallTarget::MacOsAppBundle(tmp.path().join("Applications/FloatSuite.app"))
        );
    }

    #[tokio::test]
    async fn fetch_rate_limit_fallback_resumable_download_sha256_and_atomic_replace() {
        let bin_name = if cfg!(windows) {
            "floatsuite.exe"
        } else {
            "floatsuite"
        };
        let archive_bytes = make_tar_gz_with_file(bin_name, b"#!/bin/sh\necho v0.9.9\n", true);
        let archive_hash = sha256_hex(&archive_bytes);
        let sums_body = format!("{archive_hash}  floatsuite-linux-x86_64.tar.gz\n");
        let split_at = archive_bytes.len() / 2;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let archive_srv = archive_bytes.clone();
        let sums_srv = sums_body.clone();
        let first_dl_cut = Arc::new(AtomicBool::new(true));
        let cut_srv = Arc::clone(&first_dl_cut);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let archive_c = archive_srv.clone();
                let sums_c = sums_srv.clone();
                let cut_c = Arc::clone(&cut_srv);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut sock);
                    let mut req_head = String::new();
                    loop {
                        let mut line = String::new();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        req_head.push_str(&line);
                    }
                    let req_line = req_head.lines().next().unwrap_or("");
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let range_start = req_head
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split("bytes=").nth(1))
                        .and_then(|r| r.split('-').next())
                        .and_then(|s| s.trim().parse::<usize>().ok());

                    let w = reader.get_mut();
                    if path == "/repos/fb0sh/FloatSuite/releases/latest" {
                        // Simulate GitHub API 403 rate limit to test automatic 302 fallback!
                        let _ = w
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\nConnection: close\r\n\r\nrate")
                            .await;
                    } else if path == "/fb0sh/FloatSuite/releases/latest" {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/fb0sh/FloatSuite/releases/tag/v0.9.9\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else if path.ends_with("/SHA256SUMS.txt") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sums_c.len(),
                            sums_c
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else if path.ends_with("/floatsuite-linux-x86_64.tar.gz") {
                        if let Some(start) = range_start {
                            let slice = &archive_c[start..];
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                archive_c.len() - 1,
                                archive_c.len(),
                                slice.len()
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                            let _ = w.write_all(slice).await;
                        } else if cut_c.swap(false, Ordering::AcqRel) {
                            // First attempt drops halfway through to verify Range resume!
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                archive_c.len()
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                            let _ = w.write_all(&archive_c[..split_at]).await;
                        } else {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                archive_c.len()
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                            let _ = w.write_all(&archive_c).await;
                        }
                    } else {
                        let _ = w
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    let _ = w.flush().await;
                });
            }
        });

        let endpoints = UpdateEndpoints {
            api_base: format!("http://127.0.0.1:{port}"),
            web_base: format!("http://127.0.0.1:{port}"),
            repo: GITHUB_REPO.to_owned(),
        };
        let cfg = UpdatesFileConfig::default();
        let rules = ProxyRuntimeRules::default();

        let rel = fetch_latest_release_with_endpoints(
            "0.2.1",
            &cfg,
            &rules,
            &endpoints,
            Some("floatsuite-linux-x86_64.tar.gz"),
        )
        .await
        .expect("fallback check must succeed")
        .expect("v0.9.9 must be newer than 0.2.1");

        assert_eq!(rel.version, "0.9.9");
        assert_eq!(rel.asset_sha256, archive_hash);

        let tmp = tempfile::tempdir().unwrap();
        let installed_bin = tmp.path().join(bin_name);
        fs::write(&installed_bin, b"old-binary").unwrap();
        let target = InstallTarget::StandaloneBinary(installed_bin.clone());

        let mut progress_hits = 0usize;
        let staged = download_and_stage_update(
            &rel,
            &target,
            &cfg,
            &rules,
            false,
            Arc::new(AtomicBool::new(false)),
            |_done, _total, _stage| {
                progress_hits += 1;
            },
        )
        .await
        .expect("resumable download & verify must succeed");
        assert!(progress_hits >= 2, "expected live progress callbacks");
        assert!(staged.staged_payload.is_file());

        // Verify SHA-256 mismatch is strictly rejected!
        let mut tampered_rel = rel.clone();
        tampered_rel.asset_sha256 = "0".repeat(64);
        let err = download_and_stage_update(
            &tampered_rel,
            &target,
            &cfg,
            &rules,
            false,
            Arc::new(AtomicBool::new(false)),
            |_, _, _| {},
        )
        .await
        .expect_err("SHA-256 mismatch must be rejected");
        assert!(err.message.contains("SHA-256"));

        // Re-stage & apply atomic binary replacement.
        let staged2 = download_and_stage_update(
            &rel,
            &target,
            &cfg,
            &rules,
            false,
            Arc::new(AtomicBool::new(false)),
            |_, _, _| {},
        )
        .await
        .expect("re-stage");
        apply_staged_update(&staged2).expect("atomic binary replace");
        let replaced = fs::read_to_string(&installed_bin).unwrap();
        assert!(replaced.contains("echo v0.9.9"));

        server.abort();
    }

    #[test]
    fn extract_tar_gz_rejects_path_traversal() {
        let evil = make_tar_gz_with_file("../escape.txt", b"pwn", false);
        let tmp = tempfile::tempdir().unwrap();
        let tgz = tmp.path().join("evil.tar.gz");
        fs::write(&tgz, evil).unwrap();
        let err = extract_tar_gz_safe(&tgz, &tmp.path().join("out")).expect_err("must reject ..");
        assert!(err.contains("越界"));
    }

    #[test]
    fn macos_app_bundle_swap_retires_old_bundle_and_cleanup_removes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let app_bundle = tmp.path().join("FloatSuite.app");
        let old_bin = app_bundle.join("Contents/MacOS/floatsuite");
        fs::create_dir_all(old_bin.parent().unwrap()).unwrap();
        fs::write(&old_bin, b"old-macos-app").unwrap();

        let staging_dir = tmp.path().join(".floatsuite-update");
        let extract_dir = staging_dir.join("extracted");
        let new_app_bin = extract_dir.join("FloatSuite.app/Contents/MacOS/floatsuite");
        fs::create_dir_all(new_app_bin.parent().unwrap()).unwrap();
        fs::write(&new_app_bin, b"new-macos-app-0.9.9").unwrap();

        let target = InstallTarget::MacOsAppBundle(app_bundle.clone());
        let payload = locate_and_stage_payload(&extract_dir, &staging_dir, &target)
            .expect("stage macOS bundle as non-.app payload");
        assert_eq!(payload.file_name().and_then(|n| n.to_str()), Some("payload"));

        let staged = StagedUpdate {
            version: "0.9.9".to_owned(),
            target,
            staging_dir: staging_dir.clone(),
            staged_payload: payload,
        };
        apply_staged_update(&staged).expect("swap macOS bundle");

        assert_eq!(fs::read(&old_bin).unwrap(), b"new-macos-app-0.9.9");
        assert!(
            tmp.path().join(".floatsuite-retired/previous/Contents/MacOS/floatsuite").is_file(),
            "old running bundle must be moved aside into .floatsuite-retired instead of deleted"
        );
        cleanup_retired_artifacts(&old_bin);
        assert!(!tmp.path().join(".floatsuite-retired").exists());
    }

    #[test]
    fn extract_zip_safe_roundtrips_and_blocks_zip_slip() {
        let tmp = tempfile::tempdir().unwrap();
        let good_zip = tmp.path().join("good.zip");
        {
            let f = File::create(&good_zip).unwrap();
            let mut w = zip::ZipWriter::new(f);
            w.start_file("floatsuite.exe", zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"MZ-new-exe").unwrap();
            w.finish().unwrap();
        }
        let out_good = tmp.path().join("out_good");
        extract_zip_safe(&good_zip, &out_good).expect("extract valid zip");
        assert_eq!(fs::read(out_good.join("floatsuite.exe")).unwrap(), b"MZ-new-exe");

        let bad_zip = tmp.path().join("bad.zip");
        {
            let f = File::create(&bad_zip).unwrap();
            let mut w = zip::ZipWriter::new(f);
            w.start_file("../evil.exe", zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"pwn").unwrap();
            w.finish().unwrap();
        }
        let err = extract_zip_safe(&bad_zip, &tmp.path().join("out_bad"))
            .expect_err("Zip-Slip must be rejected");
        assert!(err.contains("越界"));
    }

    fn append_tar_entry(
        tar: &mut Vec<u8>,
        name: &str,
        typeflag: u8,
        linkname: &str,
        content: &[u8],
        executable: bool,
    ) {
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        let mode = if executable { b"0000755\0" } else { b"0000644\0" };
        hdr[100..108].copy_from_slice(mode);
        let size_oct = format!("{:011o}\0", content.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = typeflag;
        if !linkname.is_empty() {
            hdr[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        }
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let csum_oct = format!("{csum:06o}\0 ");
        hdr[148..156].copy_from_slice(csum_oct.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(content);
        let pad = (512 - (content.len() % 512)) % 512;
        tar.resize(tar.len() + pad, 0);
    }

    #[test]
    fn extract_tar_gz_materializes_hardlinks_in_either_order_and_rejects_escaping_hardlink() {
        // Simulate macOS tar where `./floatsuite` is archived FIRST as regular file and
        // `./FloatSuite.app/Contents/MacOS/floatsuite` is stored SECOND as a hardlink ('1').
        let mut tar = Vec::new();
        append_tar_entry(&mut tar, "./floatsuite", b'0', "", b"#!/bin/sh\necho macos-hardlink\n", true);
        append_tar_entry(
            &mut tar,
            "./FloatSuite.app/Contents/MacOS/floatsuite",
            b'1',
            "./floatsuite",
            b"",
            true,
        );
        tar.resize(tar.len() + 1024, 0);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        let gz_bytes = enc.finish().unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let tgz = tmp.path().join("macos.tar.gz");
        fs::write(&tgz, gz_bytes).unwrap();
        let extract_dir = tmp.path().join("extract");
        extract_tar_gz_safe(&tgz, &extract_dir).expect("hardlink inside archive must materialize");

        let staging_dir = tmp.path().join("stage");
        fs::create_dir_all(&staging_dir).unwrap();
        let target = InstallTarget::MacOsAppBundle(tmp.path().join("FloatSuite.app"));
        let payload = locate_and_stage_payload(&extract_dir, &staging_dir, &target)
            .expect("macOS bundle with hardlinked executable must stage cleanly");
        assert_eq!(
            fs::read(payload.join("Contents/MacOS/floatsuite")).unwrap(),
            b"#!/bin/sh\necho macos-hardlink\n"
        );

        // Escaping hardlink target (`../outside`) must be rejected.
        let mut evil_tar = Vec::new();
        append_tar_entry(&mut evil_tar, "bin", b'1', "../outside", b"", false);
        evil_tar.resize(evil_tar.len() + 1024, 0);
        let mut evil_enc = GzEncoder::new(Vec::new(), Compression::default());
        evil_enc.write_all(&evil_tar).unwrap();
        let evil_tgz = tmp.path().join("evil-hardlink.tar.gz");
        fs::write(&evil_tgz, evil_enc.finish().unwrap()).unwrap();
        let err = extract_tar_gz_safe(&evil_tgz, &tmp.path().join("evil_out"))
            .expect_err("escaping hardlink must be rejected");
        assert!(err.contains("越界"));

        // Self-hardlink (`a` -> `a`) must be a safe no-op without deleting the extracted file.
        let mut self_tar = Vec::new();
        append_tar_entry(&mut self_tar, "floatsuite", b'0', "", b"keep-me", true);
        append_tar_entry(&mut self_tar, "floatsuite", b'1', "./floatsuite", b"", true);
        self_tar.resize(self_tar.len() + 1024, 0);
        let mut self_enc = GzEncoder::new(Vec::new(), Compression::default());
        self_enc.write_all(&self_tar).unwrap();
        let self_tgz = tmp.path().join("self-hardlink.tar.gz");
        fs::write(&self_tgz, self_enc.finish().unwrap()).unwrap();
        let self_out = tmp.path().join("self_out");
        extract_tar_gz_safe(&self_tgz, &self_out).expect("self-hardlink must not delete file");
        assert_eq!(fs::read(self_out.join("floatsuite")).unwrap(), b"keep-me");
    }

    #[test]
    fn url_proxy_redirect_and_host_port_validation() {
        // Invalid proxy ports and malformed authorities must be rejected.
        for bad in [
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:abc",
            "http://:8080",
            "socks5://[::1]:0",
            "http://127.0.0.1:8080\r\nX-Injected: 1",
            "http://127.0.0.1:8080/\r\nX-Injected: 1",
            "http://user\r\n:pass@127.0.0.1:8080",
        ] {
            assert!(
                validate_update_proxy(bad).is_err(),
                "must reject invalid update_proxy: {bad:?}"
            );
        }
        assert!(validate_update_proxy("http://[::1]:7890").is_ok());

        for bad_mirror in [
            "https://mirror.example:0/",
            "https://mirror.example:abc/",
            "https://user@mirror.example/",
            "https://mirror.example/\r\nX-Bad: 1",
        ] {
            assert!(
                validate_mirror_url(bad_mirror).is_err(),
                "must reject invalid mirror_url: {bad_mirror:?}"
            );
        }

        // Fragment stripping & IPv6 parsing in parse_url.
        let u = parse_url("https://example.com/a/b?x=1#frag").expect("strip fragment");
        assert_eq!(u.path_and_query, "/a/b?x=1");
        let u_root_frag = parse_url("https://example.com#frag").expect("root fragment");
        assert_eq!(u_root_frag.host, "example.com");
        assert_eq!(u_root_frag.path_and_query, "/");
        let u_v6 = parse_url("https://[::1]/releases").expect("ipv6 url");
        assert_eq!(u_v6.host, "::1");
        assert_eq!(u_v6.port, 443);
        assert!(parse_url("https://example.com/ok\r\nInjected: 1").is_err());

        // RFC 3986 relative redirects (sibling file, query-only, protocol-relative, fragment strip).
        let base = parse_url("https://cdn.example.com/releases/v1/file.tar.gz?old=1").unwrap();
        let sib = resolve_redirect(&base, "mirror.tar.gz#top").unwrap();
        assert_eq!(sib.path_and_query, "/releases/v1/mirror.tar.gz");
        let q_only = resolve_redirect(&base, "?token=abc#sec").unwrap();
        assert_eq!(q_only.path_and_query, "/releases/v1/file.tar.gz?token=abc");
        let proto_rel = resolve_redirect(&base, "//objects.example.com/pkg.zip").unwrap();
        assert_eq!(proto_rel.scheme, "https");
        assert_eq!(proto_rel.host, "objects.example.com");
        assert_eq!(proto_rel.path_and_query, "/pkg.zip");
        assert!(resolve_redirect(&base, "/bad\r\nX: 1").is_err());
    }

    #[tokio::test]
    async fn download_recovers_from_mismatched_206_handles_chunked_lf_multi_hop_and_truncation() {
        let bin_name = if cfg!(windows) {
            "floatsuite.exe"
        } else {
            "floatsuite"
        };
        let archive_bytes = make_tar_gz_with_file(bin_name, b"#!/bin/sh\necho v1.2.3\n", true);
        let archive_hash = sha256_hex(&archive_bytes);
        let sums_body = format!("{archive_hash}  floatsuite-linux-x86_64.tar.gz\n");
        let split_at = archive_bytes.len() / 2;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let archive_srv = archive_bytes.clone();
        let sums_srv = sums_body.clone();
        let dl_attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dl_attempt_srv = Arc::clone(&dl_attempt);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let archive_c = archive_srv.clone();
                let sums_c = sums_srv.clone();
                let attempt_c = Arc::clone(&dl_attempt_srv);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut sock);
                    let mut req_head = String::new();
                    loop {
                        let mut line = String::new();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        req_head.push_str(&line);
                    }
                    let path = req_head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let w = reader.get_mut();

                    if path == "/repos/fb0sh/FloatSuite/releases/latest" {
                        let _ = w
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\nConnection: close\r\n\r\nrate")
                            .await;
                    } else if path == "/fb0sh/FloatSuite/releases/latest" {
                        // Hop 1: intermediate 301 redirect before the final /releases/tag/ redirect.
                        let resp = "HTTP/1.1 301 Moved Permanently\r\nLocation: /fb0sh/FloatSuite/releases/latest-canonical\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else if path == "/fb0sh/FloatSuite/releases/latest-canonical" {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/fb0sh/FloatSuite/releases/tag/v1.2.3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else if path.ends_with("/SHA256SUMS.txt") {
                        // Chunked encoding using bare `\n` chunk terminator (regression check).
                        let half = sums_c.len() / 2;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\n{}\n{:x}\n{}\n0\n\n",
                            half,
                            &sums_c[..half],
                            sums_c.len() - half,
                            &sums_c[half..]
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else if path.ends_with("/floatsuite-linux-x86_64.tar.gz") {
                        let n = attempt_c.fetch_add(1, Ordering::AcqRel);
                        if n == 0 {
                            // Attempt 1: drop halfway through.
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                archive_c.len()
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                            let _ = w.write_all(&archive_c[..split_at]).await;
                        } else if n == 1 {
                            // Attempt 2: return bogus 206 with mismatched Content-Range offset!
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/{}\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
                                archive_c.len()
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                        } else {
                            // Attempt 3: clean full download from byte 0 after 206 reset.
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                archive_c.len()
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                            let _ = w.write_all(&archive_c).await;
                        }
                    } else if path == "/truncated-cl" {
                        let _ = w
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\nshort")
                            .await;
                    } else if path == "/truncated-chunked" {
                        let _ = w
                            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n")
                            .await;
                    } else {
                        let _ = w
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    let _ = w.flush().await;
                });
            }
        });

        let endpoints = UpdateEndpoints {
            api_base: format!("http://127.0.0.1:{port}"),
            web_base: format!("http://127.0.0.1:{port}"),
            repo: GITHUB_REPO.to_owned(),
        };
        let cfg = UpdatesFileConfig::default();
        let rules = ProxyRuntimeRules::default();

        // Multi-hop 301->302 redirect fallback + bare-LF chunked SHA256SUMS.txt.
        let rel = fetch_latest_release_with_endpoints(
            "0.2.1",
            &cfg,
            &rules,
            &endpoints,
            Some("floatsuite-linux-x86_64.tar.gz"),
        )
        .await
        .expect("multi-hop redirect + LF chunked sums must succeed")
        .expect("v1.2.3 must be newer");
        assert_eq!(rel.version, "1.2.3");
        assert_eq!(rel.asset_sha256, archive_hash);

        // Download recovers cleanly from mismatched 206 Content-Range without corrupting file.
        let tmp = tempfile::tempdir().unwrap();
        let installed_bin = tmp.path().join(bin_name);
        fs::write(&installed_bin, b"old").unwrap();
        let target = InstallTarget::StandaloneBinary(installed_bin);
        let staged = download_and_stage_update(
            &rel,
            &target,
            &cfg,
            &rules,
            false,
            Arc::new(AtomicBool::new(false)),
            |_, _, _| {},
        )
        .await
        .expect("download must recover from bogus 206 Content-Range");
        assert!(staged.staged_payload.is_file());
        assert_eq!(dl_attempt.load(Ordering::Acquire), 3);

        // Truncated Content-Length and truncated chunked responses MUST error in http_get_small.
        let transport = UpdateTransport::Direct;
        assert!(
            http_get_small(
                &format!("http://127.0.0.1:{port}/truncated-cl"),
                &transport,
                &[],
                Duration::from_secs(5),
            )
            .await
            .is_err(),
            "truncated Content-Length must error"
        );
        assert!(
            http_get_small(
                &format!("http://127.0.0.1:{port}/truncated-chunked"),
                &transport,
                &[],
                Duration::from_secs(5),
            )
            .await
            .is_err(),
            "truncated chunked body without 0 terminator must error"
        );

        server.abort();
    }

    #[test]
    fn cleanup_removes_stale_staging_dir_and_concurrent_state_saves_and_probes_succeed() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("floatsuite");
        fs::write(&exe, b"bin").unwrap();
        fs::create_dir_all(tmp.path().join(".floatsuite-update")).unwrap();
        fs::write(tmp.path().join(".floatsuite-update/leftover.part"), b"junk").unwrap();
        fs::create_dir_all(tmp.path().join(".floatsuite-retired")).unwrap();
        fs::write(tmp.path().join(".floatsuite.old"), b"old").unwrap();

        cleanup_retired_artifacts(&exe);
        assert!(!tmp.path().join(".floatsuite-update").exists());
        assert!(!tmp.path().join(".floatsuite-retired").exists());
        assert!(!tmp.path().join(".floatsuite.old").exists());

        // Concurrent is_dir_writable and UpdateCheckState::save must not collide on temp names.
        let cfg_dir = tmp.path().join("cfg");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let d = cfg_dir.clone();
                let root = tmp.path().to_path_buf();
                std::thread::spawn(move || {
                    for j in 0..8 {
                        assert!(is_dir_writable(&root));
                        let st = UpdateCheckState {
                            last_check_epoch_secs: (i * 100 + j) as u64,
                            last_seen_remote_version: Some(format!("0.9.{j}")),
                        };
                        st.save(&d).expect("concurrent state save");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let loaded = UpdateCheckState::load(&cfg_dir);
        assert!(loaded.last_seen_remote_version.is_some());
    }

    #[test]
    fn default_update_mode_is_download_and_system_proxy_parsers_work() {
        assert_eq!(UpdateMode::default(), UpdateMode::Download);
        assert_eq!(UpdatesFileConfig::default().mode, UpdateMode::Download);

        // Windows registry ProxyServer formats
        let p1 = parse_windows_proxy_server("127.0.0.1:7890", "https").expect("plain host:port");
        assert_eq!(p1.kind, UpstreamProxyKind::Http);
        assert_eq!(p1.host, "127.0.0.1");
        assert_eq!(p1.port, 7890);

        let p2 = parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891", "https")
            .expect("scheme-mapped https");
        assert_eq!(p2.kind, UpstreamProxyKind::Http);
        assert_eq!(p2.port, 7891);

        let p3 = parse_windows_proxy_server("socks=127.0.0.1:10808", "https")
            .expect("socks fallback");
        assert_eq!(p3.kind, UpstreamProxyKind::Socks5);
        assert_eq!(p3.port, 10808);

        // NO_PROXY / ProxyOverride matching
        assert!(matches_no_proxy("localhost", "<local>;*.corp.internal"));
        assert!(matches_no_proxy("intranet", "<local>;*.corp.internal"));
        assert!(matches_no_proxy("api.corp.internal", "<local>;*.corp.internal"));
        assert!(!matches_no_proxy("github.com", "<local>;*.corp.internal"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("github.com"));
    }

    #[tokio::test]
    async fn download_fetches_sha256sums_on_demand_when_initial_check_missed_it() {
        let bin_name = if cfg!(windows) {
            "floatsuite.exe"
        } else {
            "floatsuite"
        };
        let archive_bytes = make_tar_gz_with_file(bin_name, b"#!/bin/sh\necho v2.0.0\n", true);
        let archive_hash = sha256_hex(&archive_bytes);
        let sums_body = format!("{archive_hash}  floatsuite-linux-x86_64.tar.gz\n");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let archive_srv = archive_bytes.clone();
        let sums_srv = sums_body.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let archive_c = archive_srv.clone();
                let sums_c = sums_srv.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut sock);
                    let mut req_head = String::new();
                    loop {
                        let mut line = String::new();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        req_head.push_str(&line);
                    }
                    let path = req_head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let w = reader.get_mut();
                    if path.ends_with("/SHA256SUMS.txt") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sums_c.len(),
                            sums_c
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                    } else if path.ends_with("/floatsuite-linux-x86_64.tar.gz") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            archive_c.len()
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                        let _ = w.write_all(&archive_c).await;
                    } else {
                        let _ = w
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                    let _ = w.flush().await;
                });
            }
        });

        // Simulate a release where the initial check failed to fetch SHA256SUMS.txt (`asset_sha256` empty).
        let rel = ReleaseInfo {
            version: "2.0.0".to_owned(),
            tag: "v2.0.0".to_owned(),
            prerelease: false,
            notes: String::new(),
            html_url: format!("http://127.0.0.1:{port}/fb0sh/FloatSuite/releases/tag/v2.0.0"),
            asset_name: "floatsuite-linux-x86_64.tar.gz".to_owned(),
            asset_url: format!(
                "http://127.0.0.1:{port}/fb0sh/FloatSuite/releases/download/v2.0.0/floatsuite-linux-x86_64.tar.gz"
            ),
            asset_sha256: String::new(),
            asset_size: Some(archive_bytes.len() as u64),
            published_at: None,
        };

        let tmp = tempfile::tempdir().unwrap();
        let installed_bin = tmp.path().join(bin_name);
        fs::write(&installed_bin, b"old-binary").unwrap();
        let target = InstallTarget::StandaloneBinary(installed_bin);

        let staged = download_and_stage_update(
            &rel,
            &target,
            &UpdatesFileConfig::default(),
            &ProxyRuntimeRules::default(),
            false,
            Arc::new(AtomicBool::new(false)),
            |_, _, _| {},
        )
        .await
        .expect("on-demand SHA256SUMS.txt fetch + download must succeed");
        assert!(staged.staged_payload.is_file());

        server.abort();
    }
}
