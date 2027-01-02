//! File-first Site Map tree (`.floatsuite/site/`) organized strictly left-to-right by URI:
//! `<site_dir>/<host>/<port>/<path_segments...>/`.
//!
//! Every directory at every depth is a real filesystem directory that FloatSuite renders
//! recursively: parent directories render aggregated child summaries/endpoints, while leaf
//! (or request-bearing) directories render `{METHOD}.http` requests, `{METHOD}.resp` responses,
//! `meta.toml` metadata, optional `notes.md` / `issues.jsonl`, and any user/plugin extra files.

use std::collections::{BTreeMap, BTreeSet};
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::http_file::{HttpFileDoc, serialize_http_file};
use crate::http_wire::{RequestBody, TargetEndpoint, split_head_and_body};
use crate::storage::{HistoryDetail, HistorySummary};

/// Filename of the visual TOML scope & auto-capture policy inside `.floatsuite/site/`.
pub const SITE_SCOPE_FILENAME: &str = "scope.toml";
/// Filename of per-node structured metadata.
pub const SITE_META_FILENAME: &str = "meta.toml";
/// Filename of per-node Markdown notes.
pub const SITE_NOTES_FILENAME: &str = "notes.md";
/// Filename of per-node JSONL findings / issues.
pub const SITE_ISSUES_FILENAME: &str = "issues.jsonl";

const MAX_PATH_NESTING_SEGMENTS: usize = 12;
const MAX_SEGMENT_CHARS: usize = 72;
const MAX_DESCENDANT_ENDPOINTS: usize = 2000;
const MAX_EXTRA_FILES_PER_NODE: usize = 256;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 256 * 1024;
const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    ".css", ".js", ".mjs", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".ico", ".webp", ".woff",
    ".woff2", ".ttf", ".eot", ".map", ".mp4", ".mp3", ".avif", ".bmp",
];

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default `.floatsuite/site/scope.toml` seeded when a workspace is opened, with full FloatSuite
/// `[meta]` + `[layout]` visual TOML metadata.
pub const DEFAULT_SITE_SCOPE_TOML: &str = r#"# FloatSuite 站点树自动收录与 Scope 策略
mode = "all"
include = []
exclude = []
ignore_static = false
fold_dynamic_ids = true
overwrite_existing = true
max_response_bytes = 262144

[meta]
title = "站点收录与 Scope"
subtitle = "控制 .floatsuite/site/ 的自动落盘范围"
description = "默认自动将全部抓包流量（含静态资源）按 host/port/path 层级收录到 .floatsuite/site/；也可按需切换为仅 Scope 内收录或排除特定域名。"
icon = "globe"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["capture", "scope", "storage"]

[layout.groups.capture]
title = "收录策略"
items = ["mode", "ignore_static", "fold_dynamic_ids", "overwrite_existing"]

[layout.groups.scope]
title = "目标范围（Host / 端口通配）"
description = "支持通配符，例如 *.example.com、api.example.com、10.66.66.* 或 10.66.66.2:32772。"
items = ["include", "exclude"]

[layout.groups.storage]
title = "样本落盘上限"
items = ["max_response_bytes"]

[layout.fields.mode]
label = "自动收录模式"
description = "all：默认自动收录全部未排除流量；in_scope：仅收录命中 include 范围的流量；manual：仅通过右键「收录到 Site」手动收录"
widget = "segmented"
options = [
  "全部自动收录 | all",
  "仅 Scope 内 | in_scope",
  "仅手动收录 | manual",
]
locked = true
default = "all"

[layout.fields.include]
label = "包含目标（Include）"
description = "在 in_scope 模式下生效；支持 *.example.com 或 host:port 通配"
placeholder = "*.example.com"
mono = true
locked = true

[layout.fields.exclude]
label = "排除目标（Exclude）"
description = "优先级高于 Include 与全部收录，用于按需屏蔽不关心的域名"
placeholder = "*.googleapis.com"
mono = true
locked = true

[layout.fields.ignore_static]
label = "忽略静态资源"
description = "默认关闭（连同 .js/.css/.png 等静态文件一起记录）；开启后自动跳过常见静态资源"
widget = "switch"
locked = true
default = false

[layout.fields.fold_dynamic_ids]
label = "自动折叠动态 ID 路径"
description = "将纯数字（≥4 位）、UUID 或长十六进制路径段归并为 {id}，防止 /users/10001..99999 撑爆目录"
widget = "switch"
locked = true
default = true

[layout.fields.overwrite_existing]
label = "重复命中时更新最新样本"
description = "开启后同一端点再次抓包会更新最新 .http/.resp；关闭则仅保留首次样本"
widget = "switch"
locked = true
default = true

[layout.fields.max_response_bytes]
label = "单响应落盘上限"
description = "超过上限的响应体在 .resp 中安全截断（完整内容仍保留在 history.flow）"
unit = "Bytes"
min = 4096
max = 4194304
locked = true
default = 262144
"#;

/// Auto-capture mode configured in `.floatsuite/site/scope.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteCaptureMode {
    InScope,
    #[default]
    All,
    Manual,
}

/// Parsed `.floatsuite/site/scope.toml` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteScopeConfig {
    pub mode: SiteCaptureMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub ignore_static: bool,
    pub fold_dynamic_ids: bool,
    pub overwrite_existing: bool,
    pub max_response_bytes: usize,
}

impl Default for SiteScopeConfig {
    fn default() -> Self {
        Self {
            mode: SiteCaptureMode::All,
            include: Vec::new(),
            exclude: Vec::new(),
            ignore_static: false,
            fold_dynamic_ids: true,
            overwrite_existing: true,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

/// Lightweight `(len, mtime_ns)` metadata fingerprint for `.floatsuite/site/scope.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteScopeFingerprint {
    pub len: u64,
    pub modified_ns: Option<u128>,
}

/// Computes a single-`stat` metadata fingerprint for `<site_dir>/scope.toml` (`None` if missing).
pub fn site_scope_fingerprint(site_dir: &Path) -> Option<SiteScopeFingerprint> {
    let meta = fs::metadata(site_dir.join(SITE_SCOPE_FILENAME)).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Some(SiteScopeFingerprint {
        len: meta.len(),
        modified_ns,
    })
}

/// Reusable `scope.toml` cache keyed by `(site_dir, file_len, mtime)` so live proxy sync
/// batches skip re-reading and re-parsing TOML whenever `scope.toml` is unchanged.
#[derive(Debug, Clone, Default)]
pub struct SiteScopeCache {
    site_dir: PathBuf,
    loaded: bool,
    fingerprint: Option<SiteScopeFingerprint>,
    config: SiteScopeConfig,
}

impl SiteScopeCache {
    /// Creates an empty [`SiteScopeCache`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a reference to the cached [`SiteScopeConfig`] for `site_dir`, reloading from disk
    /// only when `site_dir` changes or `scope.toml`'s `(len, mtime)` fingerprint changes.
    pub fn get_or_load(&mut self, site_dir: &Path) -> &SiteScopeConfig {
        let fp = site_scope_fingerprint(site_dir);
        if self.loaded && self.site_dir == site_dir && self.fingerprint == fp {
            return &self.config;
        }
        self.site_dir = site_dir.to_path_buf();
        self.fingerprint = fp;
        self.config = SiteScopeConfig::load_from_site_dir(site_dir);
        self.loaded = true;
        &self.config
    }

    /// Clears the cached entry so the next [`Self::get_or_load`] reads fresh from disk.
    pub fn invalidate(&mut self) {
        self.loaded = false;
        self.fingerprint = None;
    }
}

impl SiteScopeConfig {
    /// Loads `scope.toml` from `site_dir`, falling back to defaults if missing or invalid.
    pub fn load_from_site_dir(site_dir: &Path) -> Self {
        let path = site_dir.join(SITE_SCOPE_FILENAME);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str::<Self>(&raw).unwrap_or_default()
    }

    /// Reloads `scope.toml` only when its `(len, mtime)` fingerprint differs from `prev_fp`.
    /// Returns `(current_fp, Some(config))` on change, or `(current_fp, None)` when unchanged.
    pub fn load_if_changed(
        site_dir: &Path,
        prev_fp: Option<SiteScopeFingerprint>,
    ) -> (Option<SiteScopeFingerprint>, Option<Self>) {
        let cur_fp = site_scope_fingerprint(site_dir);
        if cur_fp == prev_fp {
            return (cur_fp, None);
        }
        (cur_fp, Some(Self::load_from_site_dir(site_dir)))
    }

    /// Pre-checks a lightweight [`HistorySummary`] before callers fetch multi-MB `HistoryDetail`
    /// blobs from `history.flow`: checks host presence, scope rules, and `overwrite_existing`.
    pub fn should_materialize_summary(
        &self,
        site_dir: &Path,
        summary: &HistorySummary,
        force: bool,
    ) -> bool {
        if summary.host.trim().is_empty() {
            return false;
        }
        if !force && !self.should_auto_capture(&summary.host, summary.port, &summary.path) {
            return false;
        }
        if !force && !self.overwrite_existing {
            let (endpoint_dir, _) = endpoint_dir_for_uri(
                site_dir,
                &summary.host,
                summary.port,
                &summary.path,
                self.fold_dynamic_ids,
            );
            let method = sanitize_http_method_filename(&summary.method);
            if endpoint_dir.join(format!("{method}.http")).exists() {
                return false;
            }
        }
        true
    }

    /// Filters a slice of [`HistorySummary`] rows down to only those that need payload loading
    /// and site materialization.
    pub fn filter_summaries_for_capture<'a>(
        &self,
        site_dir: &Path,
        summaries: &'a [HistorySummary],
        force: bool,
    ) -> Vec<&'a HistorySummary> {
        summaries
            .iter()
            .filter(|s| self.should_materialize_summary(site_dir, s, force))
            .collect()
    }

    /// Returns only the history IDs from `summaries` that qualify for materialization, ready to
    /// pass to [`crate::storage::HistoryStore::get_details_by_ids`].
    pub fn filter_ids_for_capture(
        &self,
        site_dir: &Path,
        summaries: &[HistorySummary],
        force: bool,
    ) -> Vec<i64> {
        summaries
            .iter()
            .filter(|s| self.should_materialize_summary(site_dir, s, force))
            .map(|s| s.id)
            .collect()
    }

    /// Returns whether a flow `(host, port, path)` qualifies for automatic site materialization.
    pub fn should_auto_capture(&self, host: &str, port: u16, path: &str) -> bool {
        if self.mode == SiteCaptureMode::Manual {
            return false;
        }
        if self.ignore_static && is_static_path(path) {
            return false;
        }
        if self.is_excluded(host, port) {
            return false;
        }
        match self.mode {
            SiteCaptureMode::All => true,
            SiteCaptureMode::InScope => self.is_included(host, port),
            SiteCaptureMode::Manual => false,
        }
    }

    pub fn is_excluded(&self, host: &str, port: u16) -> bool {
        self.exclude
            .iter()
            .any(|pat| host_port_matches_pattern(host, port, pat))
    }

    pub fn is_included(&self, host: &str, port: u16) -> bool {
        self.include
            .iter()
            .any(|pat| host_port_matches_pattern(host, port, pat))
    }
}

/// Per-method capture summary stored in `meta.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteMethodMeta {
    pub flow_id: Option<i64>,
    pub status_code: u16,
    pub duration_ms: u64,
    pub response_len: usize,
    pub mime_type: String,
    pub timestamp_ms: i64,
    pub query: String,
    pub truncated: bool,
}

/// Structured metadata stored in `<endpoint_dir>/meta.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteNodeMeta {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub tags: Vec<String>,
    pub tech: Vec<String>,
    pub methods: BTreeMap<String, SiteMethodMeta>,
}

/// One structured finding / issue stored as a JSON line in `issues.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteIssue {
    pub title: String,
    #[serde(default = "default_issue_severity")]
    pub severity: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub flow_id: Option<i64>,
    #[serde(default)]
    pub created_at_ms: i64,
}

fn default_issue_severity() -> String {
    "info".to_owned()
}

/// Logical level of a directory inside `.floatsuite/site/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteNodeKind {
    Root,
    Host {
        host: String,
    },
    Port {
        host: String,
        port: u16,
    },
    Path {
        host: String,
        port: u16,
        rel_path: String,
    },
}

/// Loaded `{METHOD}.http` / `{METHOD}.resp` pair directly residing in a site node directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteMethodSample {
    pub method: String,
    pub http_path: Option<PathBuf>,
    pub resp_path: Option<PathBuf>,
    pub request_text: String,
    pub response_raw: Vec<u8>,
    pub meta: SiteMethodMeta,
}

/// Any extra user/plugin/AI file placed inside a site directory (e.g. `poc.py`, `payloads.txt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteExtraFile {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// Aggregated summary of one immediate child folder under the currently inspected site node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteChildSummary {
    pub name: String,
    pub path: PathBuf,
    pub apex_domain: Option<String>,
    pub scheme: Option<String>,
    pub endpoint_count: usize,
    pub methods: Vec<String>,
    pub latest_status: Option<u16>,
    pub issue_count: usize,
    pub has_notes: bool,
    pub extra_file_count: usize,
}

/// One request-bearing endpoint discovered anywhere in the current directory's subtree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteEndpointSummary {
    pub dir_path: PathBuf,
    pub host: String,
    pub apex_domain: String,
    pub port: u16,
    pub scheme: String,
    pub url_path: String,
    pub methods: Vec<String>,
    pub primary_method: String,
    pub status_code: u16,
    pub response_len: usize,
    pub duration_ms: u64,
    pub issue_count: usize,
    pub has_notes: bool,
    pub extra_file_count: usize,
    pub tech: Vec<String>,
    pub flow_id: Option<i64>,
    pub timestamp_ms: i64,
}

/// Complete background-loaded snapshot rendered by `TabKind::SiteNode`.
#[derive(Debug, Clone)]
pub struct SiteNodeSnapshot {
    pub site_dir: PathBuf,
    pub node_dir: PathBuf,
    pub kind: SiteNodeKind,
    pub breadcrumbs: Vec<(String, PathBuf)>,
    pub scope: SiteScopeConfig,
    pub meta: Option<SiteNodeMeta>,
    pub own_methods: Vec<SiteMethodSample>,
    pub notes_path: PathBuf,
    pub notes_content: Option<String>,
    pub issues_path: PathBuf,
    pub issues: Vec<SiteIssue>,
    pub extra_files: Vec<SiteExtraFile>,
    pub direct_children: Vec<SiteChildSummary>,
    pub descendant_endpoints: Vec<SiteEndpointSummary>,
    pub matching_history: Vec<HistorySummary>,
    pub truncated_descendants: bool,
}

/// Returns `true` if `path` ends with a common static asset extension.
pub fn is_static_path(path: &str) -> bool {
    let base = path.split(['?', '#']).next().unwrap_or(path);
    let bytes = base.as_bytes();
    STATIC_ASSET_EXTENSIONS.iter().any(|ext| {
        bytes.len() >= ext.len()
            && bytes[bytes.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

/// Case-insensitive wildcard glob matching for host or `host:port` rules.
pub fn host_port_matches_pattern(host: &str, port: u16, raw_pattern: &str) -> bool {
    let pat = raw_pattern.trim();
    if pat.is_empty() {
        return false;
    }
    let host_trimmed = host.trim();
    if host_trimmed.is_empty() {
        return false;
    }
    if pat.contains(':') {
        let candidate = format!("{host_trimmed}:{port}");
        glob_match_ascii_ci(pat.as_bytes(), candidate.as_bytes())
    } else {
        glob_match_ascii_ci(pat.as_bytes(), host_trimmed.as_bytes())
    }
}

fn glob_match_ascii_ci(p: &[u8], t: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Extracts the apex domain (eTLD+1) for UI grouping of subdomains (returns the host verbatim
/// for IPv4/IPv6 addresses, `localhost`, and single-label internal hostnames).
pub fn extract_apex_domain(host: &str) -> String {
    let trimmed = host.trim().trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.parse::<IpAddr>().is_ok() || !trimmed.contains('.') {
        return trimmed;
    }
    let labels: Vec<&str> = trimmed.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() <= 2 {
        return trimmed;
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    let is_two_part_tld = matches!(
        last_two.as_str(),
        "co.uk"
            | "org.uk"
            | "ac.uk"
            | "gov.uk"
            | "com.cn"
            | "net.cn"
            | "org.cn"
            | "gov.cn"
            | "edu.cn"
            | "com.hk"
            | "com.tw"
            | "com.au"
            | "co.jp"
            | "ne.jp"
            | "or.jp"
            | "co.kr"
            | "com.sg"
            | "com.br"
            | "co.in"
    );
    if is_two_part_tld && labels.len() >= 3 {
        format!(
            "{}.{}.{}",
            labels[labels.len() - 3],
            labels[labels.len() - 2],
            labels[labels.len() - 1]
        )
    } else {
        last_two
    }
}

fn short_hash_hex(input: &str) -> String {
    let mut h = DefaultHasher::new();
    input.hash(&mut h);
    format!("{:08x}", (h.finish() & 0xffff_ffff) as u32)
}

/// Sanitizes a host name into a safe cross-platform directory segment.
pub fn sanitize_host_dir_name(host: &str) -> String {
    let trimmed = host.trim().trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if trimmed.is_empty() {
        return "unknown-host".to_owned();
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let cleaned = out.trim_matches(['.', ' ']);
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("host_{}", short_hash_hex(host))
    } else {
        cleaned.to_owned()
    }
}

fn looks_like_dynamic_id(seg: &str) -> bool {
    let len = seg.len();
    // Pure digits >= 4 chars (e.g. /users/10042, /orders/20261227001)
    if len >= 4 && seg.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    // Standard 36-char UUID (8-4-4-4-12)
    if len == 36
        && seg.as_bytes()[8] == b'-'
        && seg.as_bytes()[13] == b'-'
        && seg.as_bytes()[18] == b'-'
        && seg.as_bytes()[23] == b'-'
        && seg
            .bytes()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
    {
        return true;
    }
    // Mongo ObjectId / SHA-like hex tokens >= 24 chars
    if len >= 24 && seg.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    false
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitizes a single URL path segment into a safe cross-platform folder name.
pub fn sanitize_path_segment(raw_seg: &str, fold_dynamic_ids: bool) -> String {
    if fold_dynamic_ids && looks_like_dynamic_id(raw_seg) {
        return "{id}".to_owned();
    }
    let mut out = String::with_capacity(raw_seg.len().min(MAX_SEGMENT_CHARS));
    let mut needs_hash = false;
    for ch in raw_seg.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            out.push('_');
            needs_hash = true;
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(['.', ' ']).to_owned();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || is_windows_reserved_name(&trimmed)
    {
        return format!("seg_{}", short_hash_hex(raw_seg));
    }
    if trimmed.chars().count() > MAX_SEGMENT_CHARS {
        let prefix: String = trimmed.chars().take(MAX_SEGMENT_CHARS - 9).collect();
        return format!("{prefix}_{}", short_hash_hex(raw_seg));
    }
    if needs_hash {
        format!("{trimmed}_{}", short_hash_hex(raw_seg))
    } else {
        trimmed
    }
}

/// Computes the canonical left-to-right URI folder path inside `site_dir`:
/// `<site_dir>/<host>/<port>/<path_segments...>/`, plus the normalized logical URL path.
///
/// Root path `/` maps directly onto `<site_dir>/<host>/<port>/` (zero synthetic `_root` folder).
pub fn endpoint_dir_for_uri(
    site_dir: &Path,
    host: &str,
    port: u16,
    raw_path: &str,
    fold_dynamic_ids: bool,
) -> (PathBuf, String) {
    let host_dir = sanitize_host_dir_name(host);
    let mut dir = site_dir.join(host_dir).join(port.to_string());

    let path_only = raw_path.split('?').next().unwrap_or(raw_path);
    let raw_segments: Vec<&str> = path_only.split('/').filter(|s| !s.is_empty()).collect();

    if raw_segments.is_empty() {
        return (dir, "/".to_owned());
    }

    let mut logical_segs = Vec::with_capacity(raw_segments.len());
    for (idx, seg) in raw_segments.iter().enumerate() {
        if idx + 1 == MAX_PATH_NESTING_SEGMENTS && raw_segments.len() > MAX_PATH_NESTING_SEGMENTS {
            let tail = raw_segments[idx..].join("/");
            let merged = sanitize_path_segment(&tail, false);
            dir.push(&merged);
            logical_segs.push(tail);
            break;
        }
        let clean = sanitize_path_segment(seg, fold_dynamic_ids);
        dir.push(&clean);
        logical_segs.push(if fold_dynamic_ids && clean == "{id}" {
            "{id}".to_owned()
        } else {
            (*seg).to_owned()
        });
    }

    let logical_path = format!("/{}", logical_segs.join("/"));
    (dir, logical_path)
}

fn sanitize_http_method_filename(method: &str) -> String {
    let upper: String = method
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if upper.is_empty() {
        "REQ".to_owned()
    } else {
        upper
    }
}

fn atomic_write_bytes_in_existing_dir(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sitefile");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn atomic_write_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write_bytes_in_existing_dir(path, data)
}

/// Materializes one captured [`HistoryDetail`] into `.floatsuite/site/<host>/<port>/<path...>/`.
///
/// When `force == false`, respects `scope` (`mode`, `include`/`exclude`, `ignore_static`,
/// `overwrite_existing`). When `force == true` (explicit user "收录到 Site"), always writes
/// regardless of `mode`/`include`/`ignore_static`.
///
/// Returns `Ok(Some(endpoint_dir))` when written/updated, or `Ok(None)` when skipped by policy.
pub fn materialize_record_to_site(
    site_dir: &Path,
    detail: &HistoryDetail,
    scope: &SiteScopeConfig,
    force: bool,
) -> std::io::Result<Option<PathBuf>> {
    let summary = &detail.summary;
    if summary.host.trim().is_empty() {
        return Ok(None);
    }
    if !force && !scope.should_auto_capture(&summary.host, summary.port, &summary.path) {
        return Ok(None);
    }

    let (endpoint_dir, logical_path) = endpoint_dir_for_uri(
        site_dir,
        &summary.host,
        summary.port,
        &summary.path,
        scope.fold_dynamic_ids,
    );
    let method = sanitize_http_method_filename(&summary.method);
    let http_path = endpoint_dir.join(format!("{method}.http"));
    let resp_path = endpoint_dir.join(format!("{method}.resp"));
    let meta_path = endpoint_dir.join(SITE_META_FILENAME);

    if !force && !scope.overwrite_existing && http_path.exists() {
        return Ok(None);
    }

    fs::create_dir_all(&endpoint_dir)?;

    // 1. Write lossless `.http` request file (directly replayable in Repeater!)
    let (head_bytes, body_bytes) =
        split_head_and_body(&detail.request_raw).unwrap_or((detail.request_raw.as_slice(), &[]));
    let head_text = String::from_utf8_lossy(head_bytes).replace("\r\n", "\n");
    let body = match std::str::from_utf8(body_bytes) {
        Ok(text) => RequestBody::Utf8(text.to_owned()),
        Err(_) => RequestBody::RawBytes(body_bytes.to_vec()),
    };
    let scheme = if summary.scheme.trim().is_empty() {
        if summary.tls { "https" } else { "http" }.to_owned()
    } else {
        summary.scheme.to_ascii_lowercase()
    };
    let http_doc = HttpFileDoc {
        target: TargetEndpoint {
            scheme: scheme.clone(),
            host: summary.host.clone(),
            port: summary.port,
        },
        auto_content_length: true,
        head_text,
        body,
    };
    let http_text = serialize_http_file(&http_doc);
    atomic_write_bytes_in_existing_dir(&http_path, http_text.as_bytes())?;

    // 2. Write `{METHOD}.resp` response bytes (clamped to `max_response_bytes`)
    let cap = scope.max_response_bytes.max(4096);
    let mut resp_truncated = summary.truncated;
    if !detail.response_raw.is_empty() {
        let slice = if detail.response_raw.len() > cap {
            resp_truncated = true;
            &detail.response_raw[..cap]
        } else {
            &detail.response_raw[..]
        };
        atomic_write_bytes_in_existing_dir(&resp_path, slice)?;
    }

    // 3. Merge/update `meta.toml` (preserving existing tags, tech, and other HTTP methods)
    let mut meta = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|s| toml::from_str::<SiteNodeMeta>(&s).ok())
        .unwrap_or_default();
    meta.scheme = scheme;
    meta.host = summary.host.clone();
    meta.port = summary.port;
    if meta.path.is_empty() || logical_path == "/" || !meta.path.contains("{id}") {
        meta.path = logical_path;
    }
    for tag in &summary.tags {
        if !tag.is_empty() && !meta.tags.iter().any(|t| t == tag) {
            meta.tags.push(tag.clone());
        }
    }
    meta.methods.insert(
        method,
        SiteMethodMeta {
            flow_id: Some(summary.id),
            status_code: summary.status_code,
            duration_ms: summary.duration_ms,
            response_len: summary.response_len,
            mime_type: summary.mime_type.clone(),
            timestamp_ms: summary.timestamp_ms,
            query: summary.query.clone(),
            truncated: resp_truncated,
        },
    );
    if let Ok(serialized) = toml::to_string_pretty(&meta) {
        atomic_write_bytes_in_existing_dir(&meta_path, serialized.as_bytes())?;
    }

    Ok(Some(endpoint_dir))
}

/// Creates a manual target folder from a user-entered URL or `host[:port][/path]` string
/// (e.g. `https://api.example.com:8443/v1/login` or `10.66.66.2:32772`).
pub fn create_manual_site_target(site_dir: &Path, raw_input: &str) -> Result<PathBuf, String> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err("目标地址不能为空".to_owned());
    }
    let (scheme, rest) = if let Some((s, r)) = trimmed.split_once("://") {
        let lower = s.to_ascii_lowercase();
        if lower != "http" && lower != "https" {
            return Err(format!("不支持的协议: {s}（仅支持 http / https）"));
        }
        (lower, r)
    } else {
        ("https".to_owned(), trimmed)
    };
    let (authority, raw_path) = match rest.find(['/', '?', '#']) {
        Some(idx) => {
            let tail = &rest[idx..];
            let p = if tail.starts_with('/') {
                tail.split('#').next().unwrap_or(tail)
            } else {
                "/"
            };
            (&rest[..idx], p)
        }
        None => (rest, "/"),
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (h, tail) = after_bracket
            .split_once(']')
            .ok_or_else(|| "无效 IPv6 地址格式".to_owned())?;
        let p = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0)
                .ok_or_else(|| "无效端口号".to_owned())?
        };
        (h.to_owned(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.is_empty() {
            return Err("Host 不能为空".to_owned());
        }
        let p = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("无效端口号: {p_str}"))?;
        (h.to_owned(), p)
    } else {
        if authority.is_empty() {
            return Err("Host 不能为空".to_owned());
        }
        (authority.to_owned(), default_port)
    };

    let (dir, logical_path) = endpoint_dir_for_uri(site_dir, &host, port, raw_path, false);
    fs::create_dir_all(&dir).map_err(|e| format!("创建站点目录失败: {e}"))?;
    let meta_path = dir.join(SITE_META_FILENAME);
    if !meta_path.exists() {
        let meta = SiteNodeMeta {
            scheme,
            host,
            port,
            path: logical_path,
            tags: Vec::new(),
            tech: Vec::new(),
            methods: BTreeMap::new(),
        };
        if let Ok(text) = toml::to_string_pretty(&meta) {
            let _ = atomic_write_bytes(&meta_path, text.as_bytes());
        }
    }
    Ok(dir)
}

/// Writes `notes.md` inside `node_dir` atomically.
pub fn write_site_notes(node_dir: &Path, content: &str) -> std::io::Result<PathBuf> {
    let notes_path = node_dir.join(SITE_NOTES_FILENAME);
    atomic_write_bytes(&notes_path, content.as_bytes())?;
    Ok(notes_path)
}

/// Appends one structured [`SiteIssue`] as a JSON line to `<node_dir>/issues.jsonl`.
pub fn append_site_issue(node_dir: &Path, issue: &SiteIssue) -> std::io::Result<PathBuf> {
    fs::create_dir_all(node_dir)?;
    let issues_path = node_dir.join(SITE_ISSUES_FILENAME);
    let mut line = serde_json::to_string(issue).unwrap_or_default();
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&issues_path)?;
    file.write_all(line.as_bytes())?;
    file.flush()?;
    Ok(issues_path)
}

fn read_issues_file(path: &Path) -> Vec<SiteIssue> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<SiteIssue>(line).ok())
        .collect()
}

fn count_issues_file(path: &Path) -> usize {
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    raw.lines().filter(|line| !line.trim().is_empty()).count()
}

/// Classifies `node_dir` relative to `site_dir` along the left-to-right URI hierarchy.
pub fn classify_site_node(site_dir: &Path, node_dir: &Path) -> SiteNodeKind {
    let Ok(rel) = node_dir.strip_prefix(site_dir) else {
        return SiteNodeKind::Root;
    };
    let segs: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    match segs.as_slice() {
        [] => SiteNodeKind::Root,
        [host] => SiteNodeKind::Host { host: host.clone() },
        [host, port_str] => {
            if let Ok(port) = port_str.parse::<u16>() {
                SiteNodeKind::Port {
                    host: host.clone(),
                    port,
                }
            } else {
                SiteNodeKind::Path {
                    host: host.clone(),
                    port: 0,
                    rel_path: format!("/{port_str}"),
                }
            }
        }
        [host, port_str, rest @ ..] => {
            let port = port_str.parse::<u16>().unwrap_or(0);
            SiteNodeKind::Path {
                host: host.clone(),
                port,
                rel_path: format!("/{}", rest.join("/")),
            }
        }
    }
}

fn build_breadcrumbs(site_dir: &Path, node_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut crumbs = vec![("site".to_owned(), site_dir.to_path_buf())];
    if let Ok(rel) = node_dir.strip_prefix(site_dir) {
        let mut acc = site_dir.to_path_buf();
        for comp in rel.components() {
            let label = comp.as_os_str().to_string_lossy().into_owned();
            acc.push(&label);
            crumbs.push((label, acc.clone()));
        }
    }
    crumbs
}

fn is_builtin_site_file(name: &str) -> bool {
    name == SITE_SCOPE_FILENAME
        || name == SITE_META_FILENAME
        || name == SITE_NOTES_FILENAME
        || name == SITE_ISSUES_FILENAME
        || name.ends_with(".http")
        || name.ends_with(".resp")
        || name.starts_with('.')
}

fn load_own_methods_and_extras(
    node_dir: &Path,
    meta: Option<&SiteNodeMeta>,
) -> (Vec<SiteMethodSample>, Vec<SiteExtraFile>) {
    let Ok(rd) = fs::read_dir(node_dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut http_files: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut resp_files: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut extras = Vec::new();

    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if let Some(stem) = name.strip_suffix(".http") {
            let key = stem.to_ascii_uppercase();
            http_files.insert(key, path);
        } else if let Some(stem) = name.strip_suffix(".resp") {
            let key = stem.to_ascii_uppercase();
            resp_files.insert(key, path);
        } else if !is_builtin_site_file(&name) && extras.len() < MAX_EXTRA_FILES_PER_NODE {
            let size_bytes = entry.metadata().map_or(0, |m| m.len());
            extras.push(SiteExtraFile {
                name,
                path,
                size_bytes,
            });
        }
    }
    extras.sort_by(|a, b| a.name.cmp(&b.name));

    let mut all_methods: BTreeSet<String> = BTreeSet::new();
    all_methods.extend(http_files.keys().cloned());
    all_methods.extend(resp_files.keys().cloned());

    let mut samples = Vec::with_capacity(all_methods.len());
    for method in all_methods {
        let http_path = http_files.remove(&method);
        let resp_path = resp_files.remove(&method);
        let request_text = http_path
            .as_deref()
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default();
        let response_raw = resp_path
            .as_deref()
            .and_then(|p| fs::read(p).ok())
            .unwrap_or_default();
        let method_meta = meta
            .and_then(|m| m.methods.get(&method).cloned())
            .unwrap_or_default();
        samples.push(SiteMethodSample {
            method,
            http_path,
            resp_path,
            request_text,
            response_raw,
            meta: method_meta,
        });
    }
    (samples, extras)
}

#[derive(Default)]
struct SubtreeAccum {
    endpoint_count: usize,
    methods: BTreeSet<String>,
    latest_status: Option<(i64, u16)>,
    scheme: Option<String>,
    issue_count: usize,
    has_notes: bool,
    extra_file_count: usize,
}

fn collect_subtree_endpoints(
    site_dir: &Path,
    dir: &Path,
    depth: usize,
    accum: &mut SubtreeAccum,
    endpoints: &mut Vec<SiteEndpointSummary>,
    truncated: &mut bool,
) {
    if depth > 16 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };

    let mut child_dirs = Vec::new();
    let mut http_methods = BTreeSet::new();
    let mut has_notes = false;
    let mut extra_count = 0usize;
    let mut meta_path: Option<PathBuf> = None;
    let mut issues_path: Option<PathBuf> = None;

    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            child_dirs.push(path);
        } else if ft.is_file() {
            if let Some(stem) = name.strip_suffix(".http") {
                http_methods.insert(stem.to_ascii_uppercase());
            } else if name == SITE_META_FILENAME {
                meta_path = Some(path);
            } else if name == SITE_NOTES_FILENAME {
                has_notes = true;
            } else if name == SITE_ISSUES_FILENAME {
                issues_path = Some(path);
            } else if !is_builtin_site_file(&name) {
                extra_count += 1;
            }
        }
    }

    let issue_count = issues_path.as_deref().map_or(0, count_issues_file);
    accum.issue_count += issue_count;
    accum.has_notes |= has_notes;
    accum.extra_file_count += extra_count;

    let meta = meta_path
        .as_deref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| toml::from_str::<SiteNodeMeta>(&s).ok());

    if let Some(m) = meta.as_ref()
        && !m.scheme.is_empty()
        && accum.scheme.is_none()
    {
        accum.scheme = Some(m.scheme.clone());
    }

    if !http_methods.is_empty() || meta.as_ref().is_some_and(|m| !m.methods.is_empty()) {
        accum.endpoint_count += 1;
        for m in &http_methods {
            accum.methods.insert(m.clone());
        }
        let kind = classify_site_node(site_dir, dir);
        let (fallback_host, fallback_port, fallback_path) = match kind {
            SiteNodeKind::Root => (String::new(), 0, "/".to_owned()),
            SiteNodeKind::Host { host } => (host, 0, "/".to_owned()),
            SiteNodeKind::Port { host, port } => (host, port, "/".to_owned()),
            SiteNodeKind::Path {
                host,
                port,
                rel_path,
            } => (host, port, rel_path),
        };
        let host = meta
            .as_ref()
            .filter(|m| !m.host.is_empty())
            .map(|m| m.host.clone())
            .unwrap_or(fallback_host);
        let port = meta
            .as_ref()
            .filter(|m| m.port > 0)
            .map(|m| m.port)
            .unwrap_or(fallback_port);
        let scheme = meta
            .as_ref()
            .filter(|m| !m.scheme.is_empty())
            .map(|m| m.scheme.clone())
            .unwrap_or_else(|| if port == 443 { "https" } else { "http" }.to_owned());
        let url_path = meta
            .as_ref()
            .filter(|m| !m.path.is_empty())
            .map(|m| m.path.clone())
            .unwrap_or(fallback_path);

        let mut methods_vec: Vec<String> = http_methods.into_iter().collect();
        if let Some(m) = meta.as_ref() {
            for k in m.methods.keys() {
                if !methods_vec.iter().any(|x| x == k) {
                    methods_vec.push(k.clone());
                }
            }
        }
        methods_vec.sort();
        let primary_method = methods_vec
            .first()
            .cloned()
            .unwrap_or_else(|| "GET".to_owned());

        let best_method_meta = meta
            .as_ref()
            .and_then(|m| {
                m.methods
                    .values()
                    .max_by_key(|mm| mm.timestamp_ms)
                    .cloned()
            })
            .unwrap_or_default();

        if best_method_meta.status_code > 0 {
            let cand = (best_method_meta.timestamp_ms, best_method_meta.status_code);
            if accum.latest_status.is_none_or(|prev| cand.0 >= prev.0) {
                accum.latest_status = Some(cand);
            }
        }

        if endpoints.len() < MAX_DESCENDANT_ENDPOINTS {
            let apex_domain = extract_apex_domain(&host);
            endpoints.push(SiteEndpointSummary {
                dir_path: dir.to_path_buf(),
                host,
                apex_domain,
                port,
                scheme,
                url_path,
                methods: methods_vec,
                primary_method,
                status_code: best_method_meta.status_code,
                response_len: best_method_meta.response_len,
                duration_ms: best_method_meta.duration_ms,
                issue_count,
                has_notes,
                extra_file_count: extra_count,
                tech: meta.as_ref().map(|m| m.tech.clone()).unwrap_or_default(),
                flow_id: best_method_meta.flow_id,
                timestamp_ms: best_method_meta.timestamp_ms,
            });
        } else {
            *truncated = true;
        }
    }

    child_dirs.sort();
    for child in child_dirs {
        collect_subtree_endpoints(site_dir, &child, depth + 1, accum, endpoints, truncated);
    }
}

/// Loads a full [`SiteNodeSnapshot`] for `node_dir` inside `site_dir` (runs on background thread).
pub fn load_site_node_snapshot(
    site_dir: &Path,
    node_dir: &Path,
    matching_history: Vec<HistorySummary>,
) -> SiteNodeSnapshot {
    let scope = SiteScopeConfig::load_from_site_dir(site_dir);
    let kind = classify_site_node(site_dir, node_dir);
    let breadcrumbs = build_breadcrumbs(site_dir, node_dir);

    let meta_path = node_dir.join(SITE_META_FILENAME);
    let meta = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|s| toml::from_str::<SiteNodeMeta>(&s).ok());
    let (own_methods, extra_files) = load_own_methods_and_extras(node_dir, meta.as_ref());

    let notes_path = node_dir.join(SITE_NOTES_FILENAME);
    let notes_content = fs::read_to_string(&notes_path).ok();
    let issues_path = node_dir.join(SITE_ISSUES_FILENAME);
    let issues = read_issues_file(&issues_path);

    let mut direct_children = Vec::new();
    let mut descendant_endpoints = Vec::new();
    let mut truncated_descendants = false;

    if let Ok(rd) = fs::read_dir(node_dir) {
        let mut child_dirs: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let ft = e.file_type().ok()?;
                if !ft.is_dir() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    return None;
                }
                Some((name, e.path()))
            })
            .collect();
        child_dirs.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, child_path) in child_dirs {
            let mut accum = SubtreeAccum::default();
            collect_subtree_endpoints(
                site_dir,
                &child_path,
                1,
                &mut accum,
                &mut descendant_endpoints,
                &mut truncated_descendants,
            );
            let apex_domain = matches!(kind, SiteNodeKind::Root).then(|| extract_apex_domain(&name));
            direct_children.push(SiteChildSummary {
                name,
                path: child_path,
                apex_domain,
                scheme: accum.scheme,
                endpoint_count: accum.endpoint_count,
                methods: accum.methods.into_iter().collect(),
                latest_status: accum.latest_status.map(|(_, st)| st),
                issue_count: accum.issue_count,
                has_notes: accum.has_notes,
                extra_file_count: accum.extra_file_count,
            });
        }
    }

    descendant_endpoints.sort_by(|a, b| {
        a.apex_domain
            .cmp(&b.apex_domain)
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.port.cmp(&b.port))
            .then_with(|| a.url_path.cmp(&b.url_path))
    });

    SiteNodeSnapshot {
        site_dir: site_dir.to_path_buf(),
        node_dir: node_dir.to_path_buf(),
        kind,
        breadcrumbs,
        scope,
        meta,
        own_methods,
        notes_path,
        notes_content,
        issues_path,
        issues,
        extra_files,
        direct_children,
        descendant_endpoints,
        matching_history,
        truncated_descendants,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_detail(
        id: i64,
        scheme: &str,
        host: &str,
        port: u16,
        method: &str,
        path: &str,
        status: u16,
    ) -> HistoryDetail {
        HistoryDetail {
            summary: HistorySummary {
                id,
                timestamp_ms: 1_700_000_000_000 + id,
                scheme: scheme.to_owned(),
                host: host.to_owned(),
                port,
                method: method.to_owned(),
                path: path.to_owned(),
                query: String::new(),
                status_code: status,
                response_len: 128,
                mime_type: "application/json".to_owned(),
                duration_ms: 42,
                tls: scheme == "https",
                edited: false,
                truncated: false,
                tags: vec!["shiro".to_owned()],
                note: String::new(),
            },
            request_raw: format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
            response_raw: format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n\r\n{{\"ok\":true}}"
            )
            .into_bytes(),
            response_content_encoding: None,
        }
    }

    #[test]
    fn endpoint_dir_follows_left_to_right_uri_order_and_folds_ids() {
        let root = Path::new("/tmp/ws/.floatsuite/site");
        let (dir, logical) =
            endpoint_dir_for_uri(root, "api.example.com", 443, "/v1/users/10042/profile", true);
        assert_eq!(
            dir,
            root.join("api.example.com/443/v1/users/{id}/profile")
        );
        assert_eq!(logical, "/v1/users/{id}/profile");

        // Root path `/` lives directly under the port folder (no synthetic `_root` folder).
        let (root_ep, root_logical) =
            endpoint_dir_for_uri(root, "10.66.66.2", 32772, "/", true);
        assert_eq!(root_ep, root.join("10.66.66.2/32772"));
        assert_eq!(root_logical, "/");

        // UUID folding works cleanly too.
        let (uuid_dir, _) = endpoint_dir_for_uri(
            root,
            "api.example.com",
            8443,
            "/orders/550e8400-e29b-41d4-a716-446655440000",
            true,
        );
        assert_eq!(uuid_dir, root.join("api.example.com/8443/orders/{id}"));
    }

    #[test]
    fn scope_config_matches_wildcards_ports_excludes_and_static_filter() {
        // Default records everything including static assets.
        let default_scope = SiteScopeConfig::default();
        assert!(default_scope.should_auto_capture("any.example.com", 443, "/assets/logo.png"));
        assert!(default_scope.should_auto_capture("10.66.66.2", 32772, "/app.js"));

        let scope = SiteScopeConfig {
            mode: SiteCaptureMode::InScope,
            include: vec!["*.example.com".to_owned(), "10.66.66.2:32772".to_owned()],
            exclude: vec!["cdn.example.com".to_owned()],
            ignore_static: true,
            ..Default::default()
        };
        assert!(scope.should_auto_capture("api.example.com", 443, "/v1/login"));
        assert!(!scope.should_auto_capture("api.example.com", 443, "/assets/logo.png"));
        assert!(!scope.should_auto_capture("cdn.example.com", 443, "/v1/login"));
        assert!(scope.should_auto_capture("10.66.66.2", 32772, "/login"));
        assert!(!scope.should_auto_capture("10.66.66.2", 8080, "/login"));
    }

    #[test]
    fn materialize_and_load_recursive_site_snapshot_supports_parent_leaf_and_extra_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let site_dir = dir.path().join(".floatsuite/site");
        fs::create_dir_all(&site_dir).expect("mkdir site");
        fs::write(site_dir.join(SITE_SCOPE_FILENAME), DEFAULT_SITE_SCOPE_TOML)
            .expect("write scope.toml");

        let scope = SiteScopeConfig {
            mode: SiteCaptureMode::All,
            ..Default::default()
        };
        let d_parent = sample_detail(1, "https", "api.example.com", 443, "GET", "/v1", 200);
        let d_leaf_get =
            sample_detail(2, "https", "api.example.com", 443, "GET", "/v1/login", 200);
        let d_leaf_post =
            sample_detail(3, "https", "api.example.com", 443, "POST", "/v1/login", 302);

        let v1_dir = materialize_record_to_site(&site_dir, &d_parent, &scope, false)
            .unwrap()
            .expect("v1 written");
        let login_dir = materialize_record_to_site(&site_dir, &d_leaf_get, &scope, false)
            .unwrap()
            .expect("login GET written");
        materialize_record_to_site(&site_dir, &d_leaf_post, &scope, false)
            .unwrap()
            .expect("login POST written");

        // User/AI drops arbitrary extra files + notes + issues into leaf folder.
        write_site_notes(&login_dir, "# Login Notes\nCheck Shiro RememberMe cookie.\n")
            .expect("write notes");
        append_site_issue(
            &login_dir,
            &SiteIssue {
                title: "Apache Shiro RememberMe".to_owned(),
                severity: "high".to_owned(),
                detail: "Set-Cookie: rememberMe=deleteMe".to_owned(),
                source: "framework-fingerprint".to_owned(),
                flow_id: Some(3),
                created_at_ms: 1_700_000_000_010,
            },
        )
        .expect("append issue");
        fs::write(login_dir.join("poc.py"), "print('poc')\n").expect("write extra poc.py");

        // Parent `/v1` has BOTH its own `GET.http` AND child endpoint `/v1/login`!
        let v1_snap = load_site_node_snapshot(&site_dir, &v1_dir, Vec::new());
        assert_eq!(v1_snap.own_methods.len(), 1);
        assert_eq!(v1_snap.own_methods[0].method, "GET");
        assert_eq!(v1_snap.direct_children.len(), 1);
        assert_eq!(v1_snap.direct_children[0].name, "login");
        assert_eq!(v1_snap.direct_children[0].issue_count, 1);
        assert_eq!(v1_snap.direct_children[0].extra_file_count, 1);

        // Leaf `/v1/login` shows both GET & POST, notes, issues, AND extra `poc.py`!
        let login_snap = load_site_node_snapshot(&site_dir, &login_dir, Vec::new());
        assert_eq!(login_snap.own_methods.len(), 2);
        assert!(
            login_snap
                .notes_content
                .as_deref()
                .is_some_and(|n| n.contains("Shiro"))
        );
        assert_eq!(login_snap.issues.len(), 1);
        assert_eq!(login_snap.extra_files.len(), 1);
        assert_eq!(login_snap.extra_files[0].name, "poc.py");

        // Root `site/` snapshot aggregates apex domain and all descendants.
        let root_snap = load_site_node_snapshot(&site_dir, &site_dir, Vec::new());
        assert_eq!(root_snap.kind, SiteNodeKind::Root);
        assert_eq!(root_snap.direct_children.len(), 1);
        assert_eq!(
            root_snap.direct_children[0].apex_domain.as_deref(),
            Some("example.com")
        );
        assert_eq!(root_snap.descendant_endpoints.len(), 2);
    }

    #[test]
    fn scope_cache_tracks_changes_and_filters_summaries_before_loading_blobs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let site_dir = dir.path().join(".floatsuite/site");
        fs::create_dir_all(&site_dir).expect("mkdir site");

        let scope_path = site_dir.join(SITE_SCOPE_FILENAME);
        fs::write(
            &scope_path,
            "mode = \"in_scope\"\ninclude = [\"*.example.com\"]\nexclude = [\"cdn.example.com\"]\nignore_static = true\noverwrite_existing = false\n",
        )
        .expect("write scope 1");

        let mut cache = SiteScopeCache::new();
        let cfg1 = cache.get_or_load(&site_dir).clone();
        assert_eq!(cfg1.mode, SiteCaptureMode::InScope);
        assert!(cfg1.ignore_static);
        assert!(!cfg1.overwrite_existing);

        // Second call with unchanged file returns cached config.
        let fp1 = site_scope_fingerprint(&site_dir);
        assert_eq!(SiteScopeConfig::load_if_changed(&site_dir, fp1).1, None);
        assert_eq!(cache.get_or_load(&site_dir), &cfg1);

        // Pre-materialize one endpoint so `overwrite_existing = false` skips it by summary alone.
        let d_existing = sample_detail(10, "https", "api.example.com", 443, "GET", "/v1/old", 200);
        materialize_record_to_site(&site_dir, &d_existing, &cfg1, false)
            .expect("materialize existing");

        let d_new = sample_detail(11, "https", "api.example.com", 443, "POST", "/v1/new", 201);
        let d_static = sample_detail(12, "https", "api.example.com", 443, "GET", "/app.js", 200);
        let d_excluded = sample_detail(13, "https", "cdn.example.com", 443, "GET", "/v1/x", 200);
        let summaries = vec![
            d_existing.summary.clone(),
            d_new.summary.clone(),
            d_static.summary.clone(),
            d_excluded.summary.clone(),
        ];

        assert_eq!(cfg1.filter_ids_for_capture(&site_dir, &summaries, false), vec![11]);
        assert_eq!(
            cfg1.filter_ids_for_capture(&site_dir, &summaries, true),
            vec![10, 11, 12, 13]
        );

        // Changing scope.toml (different len) invalidates cache and reloads cleanly.
        fs::write(&scope_path, "mode = \"manual\"\n").expect("write scope 2");
        let cfg2 = cache.get_or_load(&site_dir);
        assert_eq!(cfg2.mode, SiteCaptureMode::Manual);
        assert!(cfg2.filter_ids_for_capture(&site_dir, &summaries, false).is_empty());
    }

    #[test]
    fn default_site_scope_toml_uses_label_then_value_options_and_manual_target_strips_query() {
        let tbl: toml::Table = toml::from_str(DEFAULT_SITE_SCOPE_TOML).expect("valid scope toml");
        let opts = tbl["layout"]["fields"]["mode"]["options"]
            .as_array()
            .expect("mode options array");
        assert_eq!(opts.len(), 3);
        let parsed_values: Vec<String> = opts
            .iter()
            .map(|v| {
                let s = v.as_str().expect("string option");
                let (_label, val) = s.split_once('|').expect("label | value format");
                val.trim().to_owned()
            })
            .collect();
        assert_eq!(parsed_values, vec!["all", "in_scope", "manual"]);

        // Each option value must deserialize into SiteCaptureMode.
        for val in &parsed_values {
            let parsed: SiteScopeConfig =
                toml::from_str(&format!("mode = \"{val}\"\n")).expect("valid mode value");
            assert_eq!(
                match parsed.mode {
                    SiteCaptureMode::All => "all",
                    SiteCaptureMode::InScope => "in_scope",
                    SiteCaptureMode::Manual => "manual",
                },
                val
            );
        }

        // Manual target without trailing slash before `?` or `#` must not leak query/fragment into host.
        let tmp = tempfile::tempdir().unwrap();
        let site_dir = tmp.path().join("site");
        let target_dir = create_manual_site_target(&site_dir, "https://api.example.com?foo=1#top")
            .expect("create manual target");
        assert_eq!(target_dir, site_dir.join("api.example.com/443"));
    }
}
