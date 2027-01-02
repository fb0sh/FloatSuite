//! Concurrent HTTP Fuzzer / Intruder core engine (zero UI coupling).
//!
//! Parses `§value§` insertion markers from a raw HTTP request template, expands payload sets
//! under Sniper / Battering Ram / Pitchfork / Cluster Bomb attack modes, applies optional
//! payload transforms, and executes raw-wire HTTP/1.1 & HTTPS requests concurrently via
//! [`crate::repeater::send_raw_request_with_overrides`] with pause, resume, cancellation, and
//! response grep matching.

use std::borrow::Cow;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use regex::Regex;
use thiserror::Error;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::http_wire::{
    RawHttpResponse, TargetEndpoint, apply_auto_content_length, decompress_body,
    normalize_head_crlf, split_head_and_body,
};
use crate::proxy_rules::ProxyRuntimeRules;
use crate::repeater::{SendOptions, send_raw_request_with_overrides};

/// Delimiter wrapping fuzz insertion points inside a raw HTTP request template.
pub const FUZZ_MARKER: &str = "§";

/// Safety cap on total generated requests per fuzz run to prevent accidental memory/traffic blowup.
pub const MAX_FUZZ_REQUESTS: usize = 100_000;

/// Default maximum response body bytes kept per fuzz result row (256 KiB).
pub const DEFAULT_FUZZ_MAX_CAPTURE_BYTES: usize = 256 * 1024;

/// Attack mode controlling how payload sets map onto marked `§...§` insertion positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AttackMode {
    /// Uses payload set 0 and iterates one position at a time; other positions keep base values.
    #[default]
    Sniper,
    /// Uses payload set 0 and places the same payload into every marked position simultaneously.
    BatteringRam,
    /// Uses one payload set per position and zips them in parallel up to the shortest set.
    Pitchfork,
    /// Uses one payload set per position and iterates their Cartesian product.
    ClusterBomb,
}

impl AttackMode {
    pub const OPTIONS: [(AttackMode, &'static str); 4] = [
        (AttackMode::Sniper, "Sniper (单点轮询)"),
        (AttackMode::BatteringRam, "Battering Ram (全点同步)"),
        (AttackMode::Pitchfork, "Pitchfork (并行配对)"),
        (AttackMode::ClusterBomb, "Cluster Bomb (笛卡尔积)"),
    ];

    pub const fn short_label(self) -> &'static str {
        match self {
            AttackMode::Sniper => "Sniper",
            AttackMode::BatteringRam => "Battering Ram",
            AttackMode::Pitchfork => "Pitchfork",
            AttackMode::ClusterBomb => "Cluster Bomb",
        }
    }

    /// Number of independent payload sets needed for `position_count` marked positions.
    pub const fn required_sets(self, position_count: usize) -> usize {
        if position_count == 0 {
            return 1;
        }
        match self {
            AttackMode::Sniper | AttackMode::BatteringRam => 1,
            AttackMode::Pitchfork | AttackMode::ClusterBomb => position_count,
        }
    }
}

/// Built-in benign HTTP/API testing payload presets for quick iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuiltInPreset {
    #[default]
    CommonApiPaths,
    HttpMethods,
    CommonParams,
    BoundaryValues,
    CommonUserAgents,
}

impl BuiltInPreset {
    pub const OPTIONS: [(BuiltInPreset, &'static str); 5] = [
        (BuiltInPreset::CommonApiPaths, "常见 API / 探活路径"),
        (BuiltInPreset::HttpMethods, "HTTP 方法列表"),
        (BuiltInPreset::CommonParams, "常见查询参数名"),
        (BuiltInPreset::BoundaryValues, "边界与类型测试值"),
        (BuiltInPreset::CommonUserAgents, "常见 User-Agent"),
    ];

    pub fn payloads(self) -> Vec<String> {
        match self {
            BuiltInPreset::CommonApiPaths => [
                "health",
                "healthz",
                "ready",
                "status",
                "version",
                "info",
                "metrics",
                "docs",
                "openapi.json",
                "swagger.json",
                "robots.txt",
                "sitemap.xml",
                "api",
                "v1",
                "v2",
                "graphql",
                "config",
                "login",
                "profile",
                "search",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            BuiltInPreset::HttpMethods => [
                "GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            BuiltInPreset::CommonParams => [
                "id", "page", "limit", "offset", "size", "sort", "order", "filter", "q",
                "search", "debug", "format", "lang", "locale", "callback", "next", "redirect",
                "fields", "include", "version",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            BuiltInPreset::BoundaryValues => vec![
                String::new(),
                "0".to_owned(),
                "-1".to_owned(),
                "1".to_owned(),
                "100".to_owned(),
                "999999999".to_owned(),
                "true".to_owned(),
                "false".to_owned(),
                "null".to_owned(),
                "undefined".to_owned(),
                "test".to_owned(),
                "测试".to_owned(),
                "a".repeat(256),
            ],
            BuiltInPreset::CommonUserAgents => [
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0",
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
                "curl/8.7.1",
                "PostmanRuntime/7.43.0",
                "Go-http-client/2.0",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        }
    }
}

/// Source kind for a single payload set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PayloadSourceKind {
    #[default]
    List,
    Numbers,
    BuiltIn,
    WordlistFile,
}

impl PayloadSourceKind {
    pub const OPTIONS: [(PayloadSourceKind, &'static str); 4] = [
        (PayloadSourceKind::List, "手动列表"),
        (PayloadSourceKind::Numbers, "数字序列"),
        (PayloadSourceKind::BuiltIn, "内置预设"),
        (PayloadSourceKind::WordlistFile, "字典文件"),
    ];
}

/// Optional per-payload transforms applied after source generation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PayloadTransform {
    pub url_encode: bool,
    pub base64_encode: bool,
    pub prefix: String,
    pub suffix: String,
    pub skip_empty: bool,
}

impl PayloadTransform {
    pub fn apply(&self, raw: &str) -> String {
        let mut s = if !self.prefix.is_empty() || !self.suffix.is_empty() {
            format!("{}{raw}{}", self.prefix, self.suffix)
        } else {
            raw.to_owned()
        };
        if self.base64_encode {
            s = BASE64_STANDARD.encode(s.as_bytes());
        }
        if self.url_encode {
            s = percent_encode_component(&s);
        }
        s
    }
}

/// Editable configuration for one payload set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadSetConfig {
    pub kind: PayloadSourceKind,
    pub list_text: String,
    pub num_start: String,
    pub num_end: String,
    pub num_step: String,
    pub num_pad: String,
    pub num_hex: bool,
    pub builtin: BuiltInPreset,
    pub file_path: String,
    pub transform: PayloadTransform,
}

impl Default for PayloadSetConfig {
    fn default() -> Self {
        Self {
            kind: PayloadSourceKind::List,
            list_text: String::new(),
            num_start: "1".to_owned(),
            num_end: "20".to_owned(),
            num_step: "1".to_owned(),
            num_pad: "0".to_owned(),
            num_hex: false,
            builtin: BuiltInPreset::CommonApiPaths,
            file_path: String::new(),
            transform: PayloadTransform {
                skip_empty: true,
                ..PayloadTransform::default()
            },
        }
    }
}

impl PayloadSetConfig {
    /// Estimates payload count synchronously without touching the filesystem (returns `None` for
    /// external wordlist files).
    pub fn estimate_count(&self) -> Option<usize> {
        match self.kind {
            PayloadSourceKind::List => {
                let count = self
                    .list_text
                    .lines()
                    .map(|l| l.trim_end_matches('\r'))
                    .filter(|l| !self.transform.skip_empty || !l.is_empty())
                    .count();
                Some(count)
            }
            PayloadSourceKind::Numbers => {
                let start = self.num_start.trim().parse::<i64>().ok()?;
                let end = self.num_end.trim().parse::<i64>().ok()?;
                let step = self.num_step.trim().parse::<i64>().ok()?;
                if step == 0 {
                    return Some(0);
                }
                if (step > 0 && start > end) || (step < 0 && start < end) {
                    return Some(0);
                }
                let span = end.abs_diff(start);
                let step_abs = step.unsigned_abs();
                let count = span / step_abs + 1;
                Some(usize::try_from(count).unwrap_or(MAX_FUZZ_REQUESTS))
            }
            PayloadSourceKind::BuiltIn => {
                let items = self.builtin.payloads();
                Some(
                    items
                        .iter()
                        .filter(|s| !self.transform.skip_empty || !s.is_empty())
                        .count(),
                )
            }
            PayloadSourceKind::WordlistFile => None,
        }
    }

    /// Resolves this payload set into concrete transformed payloads.
    ///
    /// Intended to be called on a background thread when `kind == WordlistFile`.
    pub fn resolve(&self, workspace_root: Option<&std::path::Path>) -> Result<Vec<String>, FuzzError> {
        let raw_items: Vec<String> = match self.kind {
            PayloadSourceKind::List => self
                .list_text
                .lines()
                .map(|l| l.trim_end_matches('\r').to_owned())
                .collect(),
            PayloadSourceKind::Numbers => {
                let start = self
                    .num_start
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| FuzzError::InvalidConfig("数字序列「起始」不是有效整数".to_owned()))?;
                let end = self
                    .num_end
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| FuzzError::InvalidConfig("数字序列「结束」不是有效整数".to_owned()))?;
                let step = self
                    .num_step
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| FuzzError::InvalidConfig("数字序列「步长」不是有效整数".to_owned()))?;
                if step == 0 {
                    return Err(FuzzError::InvalidConfig("数字序列「步长」不能为 0".to_owned()));
                }
                let pad = self.num_pad.trim().parse::<usize>().unwrap_or(0).min(32);
                let mut out = Vec::new();
                let mut cur = start;
                while (step > 0 && cur <= end) || (step < 0 && cur >= end) {
                    if out.len() >= MAX_FUZZ_REQUESTS {
                        return Err(FuzzError::TooManyRequests {
                            total: out.len() + 1,
                            max: MAX_FUZZ_REQUESTS,
                        });
                    }
                    let formatted = if self.num_hex {
                        if pad > 0 {
                            format!("{cur:0pad$x}")
                        } else {
                            format!("{cur:x}")
                        }
                    } else if pad > 0 {
                        format!("{cur:0pad$}")
                    } else {
                        cur.to_string()
                    };
                    out.push(formatted);
                    match cur.checked_add(step) {
                        Some(next) => cur = next,
                        None => break,
                    }
                }
                out
            }
            PayloadSourceKind::BuiltIn => self.builtin.payloads(),
            PayloadSourceKind::WordlistFile => {
                let trimmed = self.file_path.trim();
                if trimmed.is_empty() {
                    return Err(FuzzError::InvalidConfig("请先选择或输入字典文件路径".to_owned()));
                }
                let p = PathBuf::from(trimmed);
                let resolved = if p.is_absolute() {
                    p
                } else if let Some(root) = workspace_root {
                    root.join(p)
                } else {
                    p
                };
                let content = std::fs::read_to_string(&resolved).map_err(|e| {
                    FuzzError::WordlistIo {
                        path: resolved.display().to_string(),
                        error: e.to_string(),
                    }
                })?;
                let mut out = Vec::new();
                for line in content.lines() {
                    let s = line.trim_end_matches('\r');
                    if self.transform.skip_empty && s.is_empty() {
                        continue;
                    }
                    if out.len() >= MAX_FUZZ_REQUESTS {
                        break;
                    }
                    out.push(s.to_owned());
                }
                out
            }
        };

        let mut out = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            if self.transform.skip_empty && item.is_empty() {
                continue;
            }
            out.push(self.transform.apply(&item));
        }
        Ok(out)
    }
}

/// Errors produced when validating or expanding a Fuzz plan.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FuzzError {
    #[error("请求模板中未找到任何 §...§ 注入点，请先选中文本并点击「添加 §」")]
    NoPositions,
    #[error("请求模板中的 § 标记未成对闭合（共发现 {0} 个 §）")]
    UnmatchedMarkers(usize),
    #[error("载荷集 #{0} 为空，请添加至少 1 条载荷")]
    EmptyPayloadSet(usize),
    #[error("预计请求总数 {total} 超过安全上限 {max}，请缩减字典或改用 Sniper/Pitchfork")]
    TooManyRequests { total: usize, max: usize },
    #[error("无效的正则匹配表达式: {0}")]
    InvalidGrepRegex(String),
    #[error("配置无效: {0}")]
    InvalidConfig(String),
    #[error("读取字典文件失败 ({path}): {error}")]
    WordlistIo { path: String, error: String },
}

/// A single `§base_value§` insertion point inside a [`FuzzTemplate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzPosition {
    /// 0-based position index.
    pub index: usize,
    /// Byte span in the original template including both `§` delimiters.
    pub marker_range: Range<usize>,
    /// Original un-delimited value between `§...§`.
    pub base_value: String,
}

/// Parsed request template with alternating literal segments and insertion positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzTemplate {
    /// Always has length `positions.len() + 1`.
    pub segments: Vec<String>,
    pub positions: Vec<FuzzPosition>,
}

impl FuzzTemplate {
    /// Parses `§...§` insertion points from a raw request template.
    pub fn parse(input: &str) -> Result<Self, FuzzError> {
        let marker_len = FUZZ_MARKER.len();
        let mut segments = Vec::new();
        let mut positions = Vec::new();
        let mut cursor = 0usize;
        let mut marker_count = 0usize;

        while let Some(rel_open) = input[cursor..].find(FUZZ_MARKER) {
            let open_start = cursor + rel_open;
            marker_count += 1;
            let content_start = open_start + marker_len;
            let Some(rel_close) = input[content_start..].find(FUZZ_MARKER) else {
                return Err(FuzzError::UnmatchedMarkers(marker_count));
            };
            marker_count += 1;
            let close_start = content_start + rel_close;
            let close_end = close_start + marker_len;

            segments.push(input[cursor..open_start].to_owned());
            positions.push(FuzzPosition {
                index: positions.len(),
                marker_range: open_start..close_end,
                base_value: input[content_start..close_start].to_owned(),
            });
            cursor = close_end;
        }
        segments.push(input[cursor..].to_owned());
        Ok(Self {
            segments,
            positions,
        })
    }

    /// Renders the template by substituting `values[i]` for position `i`.
    pub fn render(&self, values: &[&str]) -> String {
        debug_assert_eq!(values.len(), self.positions.len());
        let cap: usize = self.segments.iter().map(String::len).sum::<usize>()
            + values.iter().map(|v| v.len()).sum::<usize>();
        let mut out = String::with_capacity(cap);
        for (i, seg) in self.segments.iter().enumerate() {
            out.push_str(seg);
            if let Some(v) = values.get(i) {
                out.push_str(v);
            }
        }
        out
    }
}

/// Wraps byte range `range` in `text` with `§...§` (or inserts `§§` when empty), returning the
/// updated string and the new inner selection range.
pub fn wrap_range_with_markers(text: &str, range: Range<usize>) -> (String, Range<usize>) {
    let start = range.start.min(text.len());
    let end = range.end.min(text.len()).max(start);
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return (text.to_owned(), range);
    }
    let selected = &text[start..end];
    // Toggle off if the exact selection is already wrapped with `§...§`.
    if selected.starts_with(FUZZ_MARKER)
        && selected.ends_with(FUZZ_MARKER)
        && selected.len() >= FUZZ_MARKER.len() * 2
    {
        let inner = &selected[FUZZ_MARKER.len()..selected.len() - FUZZ_MARKER.len()];
        let mut out = String::with_capacity(text.len() - FUZZ_MARKER.len() * 2);
        out.push_str(&text[..start]);
        out.push_str(inner);
        out.push_str(&text[end..]);
        return (out, start..start + inner.len());
    }
    let mut out = String::with_capacity(text.len() + FUZZ_MARKER.len() * 2);
    out.push_str(&text[..start]);
    out.push_str(FUZZ_MARKER);
    let inner_start = out.len();
    out.push_str(selected);
    let inner_end = out.len();
    out.push_str(FUZZ_MARKER);
    out.push_str(&text[end..]);
    (out, inner_start..inner_end)
}

/// Removes all `§` delimiters from `text`.
pub fn clear_markers(text: &str) -> String {
    text.replace(FUZZ_MARKER, "")
}

/// Automatically marks common HTTP parameter values (URL query values, `Cookie` values,
/// `application/x-www-form-urlencoded` body values, and top-level JSON primitive values).
///
/// Clears any existing `§` markers first so repeated clicks are idempotent.
pub fn auto_mark_http_params(text: &str) -> String {
    let clean = clear_markers(text);
    let (head_slice, body_opt) = match split_head_and_body(clean.as_bytes()) {
        Some((h, b)) => (
            std::str::from_utf8(h).unwrap_or(&clean),
            Some(std::str::from_utf8(b).unwrap_or("")),
        ),
        None => (clean.as_str(), None),
    };

    let line_sep = if head_slice.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut is_json = false;
    let mut is_form = false;
    let mut out_lines: Vec<String> = Vec::new();
    for (idx, raw_line) in head_slice.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if idx == 0 {
            out_lines.push(mark_request_line_query(line));
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "content-type" {
                let v_low = val.to_ascii_lowercase();
                if v_low.contains("json") {
                    is_json = true;
                } else if v_low.contains("x-www-form-urlencoded") {
                    is_form = true;
                }
            } else if lower == "cookie" {
                let leading_ws: String = val.chars().take_while(|c| c.is_whitespace()).collect();
                let marked_cookie = mark_delimited_pairs(val.trim_start(), "; ", '=');
                out_lines.push(format!("{name}:{leading_ws}{marked_cookie}"));
                continue;
            }
        }
        out_lines.push(line.to_owned());
    }

    let marked_head = out_lines.join(line_sep);
    match body_opt {
        Some(body) if !body.is_empty() => {
            let trimmed_body = body.trim();
            let marked_body = if is_json || trimmed_body.starts_with('{') {
                mark_json_values(body)
            } else if is_form || (body.contains('=') && !body.contains('\n')) {
                mark_delimited_pairs(body, "&", '=')
            } else {
                body.to_owned()
            };
            format!("{marked_head}{line_sep}{line_sep}{marked_body}")
        }
        Some(_) => format!("{marked_head}{line_sep}{line_sep}"),
        None => marked_head,
    }
}

fn mark_request_line_query(line: &str) -> String {
    let parts: Vec<&str> = line.splitn(3, ' ').collect();
    if parts.len() < 2 {
        return line.to_owned();
    }
    let Some((path, query)) = parts[1].split_once('?') else {
        return line.to_owned();
    };
    if query.is_empty() {
        return line.to_owned();
    }
    let marked_q = mark_delimited_pairs(query, "&", '=');
    if parts.len() == 3 {
        format!("{} {path}?{marked_q} {}", parts[0], parts[2])
    } else {
        format!("{} {path}?{marked_q}", parts[0])
    }
}

fn mark_delimited_pairs(input: &str, pair_sep: &str, kv_sep: char) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for (i, part) in input.split(pair_sep).enumerate() {
        if i > 0 {
            out.push_str(pair_sep);
        }
        if let Some((k, v)) = part.split_once(kv_sep) {
            out.push_str(k);
            out.push(kv_sep);
            out.push_str(FUZZ_MARKER);
            out.push_str(v);
            out.push_str(FUZZ_MARKER);
        } else {
            out.push_str(part);
        }
    }
    out
}

fn mark_json_values(body: &str) -> String {
    // Marks scalar string and numeric values after `:` in JSON objects without reformatting.
    static JSON_VAL_RE: OnceLock<Regex> = OnceLock::new();
    let re = JSON_VAL_RE.get_or_init(|| {
        Regex::new(r#"(:\s*)(?:"([^"\\]*(?:\\.[^"\\]*)*)"|(-?\d+(?:\.\d+)?))"#)
            .expect("valid json scalar regex")
    });
    re.replace_all(body, |caps: &regex::Captures<'_>| {
        let prefix = &caps[1];
        if let Some(str_val) = caps.get(2) {
            format!("{prefix}\"{FUZZ_MARKER}{}{FUZZ_MARKER}\"", str_val.as_str())
        } else if let Some(num_val) = caps.get(3) {
            format!("{prefix}{FUZZ_MARKER}{}{FUZZ_MARKER}", num_val.as_str())
        } else {
            caps[0].to_owned()
        }
    })
    .into_owned()
}

/// Percent-encodes a payload for safe inclusion in URL query/form components.
pub fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Validated, compact execution plan that computes any request `index` on demand without
/// pre-allocating Cartesian product vectors.
#[derive(Debug, Clone)]
pub struct FuzzPlan {
    pub template: FuzzTemplate,
    pub mode: AttackMode,
    pub sets: Vec<Vec<String>>,
    pub total_requests: usize,
}

/// Compact wire request produced by [`FuzzPlan::build_wire_request`] for the concurrent
/// execution hot path without retaining `rendered_text` across async `.await` points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzWireRequest {
    pub index: usize,
    pub position_index: Option<usize>,
    pub payloads: Vec<String>,
    pub method: String,
    pub wire_bytes: Vec<u8>,
}

/// One concretized request produced by [`FuzzPlan::build_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzConcreteRequest {
    pub index: usize,
    pub position_index: Option<usize>,
    pub payloads: Vec<String>,
    pub rendered_text: String,
    pub method: String,
    pub wire_bytes: Vec<u8>,
}

impl FuzzPlan {
    /// Builds and validates a [`FuzzPlan`] from template text, mode, and resolved payload sets.
    pub fn build(
        template_text: &str,
        mode: AttackMode,
        sets: Vec<Vec<String>>,
    ) -> Result<Self, FuzzError> {
        let template = FuzzTemplate::parse(template_text)?;
        let pos_count = template.positions.len();
        if pos_count == 0 {
            return Err(FuzzError::NoPositions);
        }

        let needed = mode.required_sets(pos_count);
        let mut active_sets = Vec::with_capacity(needed);
        for i in 0..needed {
            let set = sets.get(i).cloned().unwrap_or_default();
            if set.is_empty() {
                return Err(FuzzError::EmptyPayloadSet(i + 1));
            }
            active_sets.push(set);
        }

        let total_requests: usize = match mode {
            AttackMode::Sniper => pos_count
                .checked_mul(active_sets[0].len())
                .ok_or(FuzzError::TooManyRequests {
                    total: usize::MAX,
                    max: MAX_FUZZ_REQUESTS,
                })?,
            AttackMode::BatteringRam => active_sets[0].len(),
            AttackMode::Pitchfork => active_sets.iter().map(Vec::len).min().unwrap_or(0),
            AttackMode::ClusterBomb => {
                let mut prod = 1usize;
                for s in &active_sets {
                    prod = prod.checked_mul(s.len()).ok_or(FuzzError::TooManyRequests {
                        total: usize::MAX,
                        max: MAX_FUZZ_REQUESTS,
                    })?;
                    if prod > MAX_FUZZ_REQUESTS {
                        return Err(FuzzError::TooManyRequests {
                            total: prod,
                            max: MAX_FUZZ_REQUESTS,
                        });
                    }
                }
                prod
            }
        };

        if total_requests == 0 {
            return Err(FuzzError::EmptyPayloadSet(1));
        }
        if total_requests > MAX_FUZZ_REQUESTS {
            return Err(FuzzError::TooManyRequests {
                total: total_requests,
                max: MAX_FUZZ_REQUESTS,
            });
        }

        Ok(Self {
            template,
            mode,
            sets: active_sets,
            total_requests,
        })
    }

    /// Estimates total requests for UI preview without resolving files.
    pub fn estimate_total(
        pos_count: usize,
        mode: AttackMode,
        set_counts: &[Option<usize>],
    ) -> Option<usize> {
        if pos_count == 0 {
            return Some(0);
        }
        let needed = mode.required_sets(pos_count);
        match mode {
            AttackMode::Sniper => set_counts.first().copied()?.map(|n| pos_count.saturating_mul(n)),
            AttackMode::BatteringRam => set_counts.first().copied()?,
            AttackMode::Pitchfork => {
                let mut min_v: Option<usize> = None;
                for i in 0..needed {
                    let n = set_counts.get(i).copied()??;
                    min_v = Some(min_v.map_or(n, |cur| cur.min(n)));
                }
                min_v
            }
            AttackMode::ClusterBomb => {
                let mut prod = 1usize;
                for i in 0..needed {
                    let n = set_counts.get(i).copied()??;
                    prod = prod.saturating_mul(n);
                }
                Some(prod)
            }
        }
    }

    fn resolve_index<'a>(
        &'a self,
        index: usize,
    ) -> (Option<usize>, Vec<&'a str>, Vec<String>) {
        let pos_count = self.template.positions.len();
        let mut values: Vec<&'a str> = Vec::with_capacity(pos_count);
        let mut payloads: Vec<String> = Vec::new();
        let mut position_index: Option<usize> = None;

        match self.mode {
            AttackMode::Sniper => {
                let set_len = self.sets[0].len();
                let target_pos = index / set_len;
                let payload_idx = index % set_len;
                let payload = &self.sets[0][payload_idx];
                position_index = Some(target_pos);
                payloads.push(payload.clone());
                for (i, pos) in self.template.positions.iter().enumerate() {
                    if i == target_pos {
                        values.push(payload.as_str());
                    } else {
                        values.push(pos.base_value.as_str());
                    }
                }
            }
            AttackMode::BatteringRam => {
                let payload = &self.sets[0][index];
                payloads.push(payload.clone());
                for _ in 0..pos_count {
                    values.push(payload.as_str());
                }
            }
            AttackMode::Pitchfork => {
                payloads.reserve(self.sets.len());
                for set in &self.sets {
                    let p = &set[index];
                    values.push(p.as_str());
                    payloads.push(p.clone());
                }
            }
            AttackMode::ClusterBomb => {
                // Odometer indexing: last position varies fastest (zero extra heap Vec allocation).
                let n = self.sets.len();
                let mut rem = index;
                values.resize(n, "");
                for i in (0..n).rev() {
                    let len = self.sets[i].len();
                    let p_idx = rem % len;
                    rem /= len;
                    values[i] = self.sets[i][p_idx].as_str();
                }
                payloads.reserve(n);
                for &v in &values {
                    payloads.push(v.to_owned());
                }
            }
        }
        (position_index, values, payloads)
    }

    /// Builds the `index`-th concrete HTTP request and wire bytes (`0 <= index < total_requests`).
    pub fn build_request(&self, index: usize, auto_content_length: bool) -> FuzzConcreteRequest {
        let (position_index, values, payloads) = self.resolve_index(index);
        let rendered_text = self.template.render(&values);
        let (method, wire_bytes) = render_http_wire_bytes(&rendered_text, auto_content_length);

        FuzzConcreteRequest {
            index,
            position_index,
            payloads,
            rendered_text,
            method,
            wire_bytes,
        }
    }

    /// Builds only the wire bytes and payload metadata for the `index`-th request, dropping the
    /// intermediate rendered text immediately instead of retaining it across async I/O.
    pub fn build_wire_request(&self, index: usize, auto_content_length: bool) -> FuzzWireRequest {
        let (position_index, values, payloads) = self.resolve_index(index);
        let (method, wire_bytes) = {
            let rendered_text = self.template.render(&values);
            render_http_wire_bytes(&rendered_text, auto_content_length)
        };

        FuzzWireRequest {
            index,
            position_index,
            payloads,
            method,
            wire_bytes,
        }
    }
}

/// Converts a rendered HTTP request text into `(method, raw_wire_bytes)` with CRLF headers and
/// optional `Auto Content-Length`.
pub fn render_http_wire_bytes(rendered_text: &str, auto_content_length: bool) -> (String, Vec<u8>) {
    let (head_text, body_bytes) = match split_head_and_body(rendered_text.as_bytes()) {
        Some((h, b)) => (std::str::from_utf8(h).unwrap_or(rendered_text), b),
        None => (rendered_text.trim_end_matches(['\r', '\n']), &[][..]),
    };

    let method = head_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or("GET")
        .to_owned();

    let head_crlf = if auto_content_length {
        apply_auto_content_length(head_text, body_bytes, true)
    } else {
        normalize_head_crlf(head_text)
    };

    let mut out = Vec::with_capacity(head_crlf.len() + 4 + body_bytes.len());
    out.extend_from_slice(head_crlf.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body_bytes);
    (method, out)
}

/// Live lifecycle control signal for a running fuzz job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuzzControl {
    Running,
    Paused,
    Stopped,
}

/// Runtime options for executing a [`FuzzPlan`].
#[derive(Debug, Clone)]
pub struct FuzzRunConfig {
    pub target: TargetEndpoint,
    pub auto_content_length: bool,
    pub concurrency: usize,
    pub delay_ms: u64,
    pub timeout_ms: u64,
    pub strict_tls: bool,
    pub upstream_rules: Option<ProxyRuntimeRules>,
    pub grep_pattern: String,
    pub grep_regex: bool,
    pub max_capture_bytes: usize,
}

impl Default for FuzzRunConfig {
    fn default() -> Self {
        Self {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: String::new(),
                port: 443,
            },
            auto_content_length: true,
            concurrency: 10,
            delay_ms: 0,
            timeout_ms: 10_000,
            strict_tls: false,
            upstream_rules: None,
            grep_pattern: String::new(),
            grep_regex: false,
            max_capture_bytes: DEFAULT_FUZZ_MAX_CAPTURE_BYTES,
        }
    }
}

/// Result row produced for one fuzzed request.
#[derive(Debug, Clone)]
pub struct FuzzResultItem {
    /// 0-based request index in the plan.
    pub index: usize,
    /// For Sniper mode, which 0-based position was fuzzed.
    pub position_index: Option<usize>,
    /// Concrete payload(s) substituted into this request.
    pub payloads: Vec<String>,
    /// HTTP status code (`0` when the request failed at transport/timeout level).
    pub status_code: u16,
    /// Total raw response length in bytes (headers + body).
    pub response_len: usize,
    /// Word count of decoded response body (for fast anomaly spotting like ffuf/Intruder).
    pub word_count: usize,
    /// Line count of decoded response body.
    pub line_count: usize,
    /// End-to-end wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Whether the configured grep pattern matched response headers or decoded body.
    pub grep_matched: bool,
    /// Transport/timeout error string if the request did not receive a response.
    pub error: Option<String>,
    /// Free-form analyst or plugin/SDK note attached to this fuzz result row.
    pub note: String,
    /// Exact raw wire request bytes sent.
    pub request_raw: Vec<u8>,
    /// Captured response (if received).
    pub response: Option<RawHttpResponse>,
}

enum CompiledGrep {
    None,
    Substring(String),
    Regex(Regex),
}

impl CompiledGrep {
    fn compile(pattern: &str, is_regex: bool) -> Result<Self, FuzzError> {
        if pattern.is_empty() {
            return Ok(Self::None);
        }
        if is_regex {
            Regex::new(pattern)
                .map(Self::Regex)
                .map_err(|e| FuzzError::InvalidGrepRegex(e.to_string()))
        } else {
            Ok(Self::Substring(pattern.to_owned()))
        }
    }

    fn is_enabled(&self) -> bool {
        !matches!(self, CompiledGrep::None)
    }

    fn matches(&self, head_text: &str, body_text: &str) -> bool {
        match self {
            CompiledGrep::None => false,
            CompiledGrep::Substring(needle) => {
                head_text.contains(needle) || body_text.contains(needle)
            }
            CompiledGrep::Regex(re) => re.is_match(head_text) || re.is_match(body_text),
        }
    }
}

async fn wait_if_paused(ctrl: &mut watch::Receiver<FuzzControl>) -> bool {
    loop {
        let state = *ctrl.borrow_and_update();
        match state {
            FuzzControl::Running => return true,
            FuzzControl::Stopped => return false,
            FuzzControl::Paused => {
                if ctrl.changed().await.is_err() {
                    return false;
                }
            }
        }
    }
}

/// Executes a [`FuzzPlan`] concurrently on the active Tokio runtime, invoking `on_item` as each
/// request completes.
///
/// Honors live `Pause` / `Resume` / `Stopped` transitions on `control_rx`. Returns the total
/// number of completed items (may be `< plan.total_requests` if stopped early).
pub async fn run_fuzz_plan<F>(
    plan: Arc<FuzzPlan>,
    config: FuzzRunConfig,
    mut control_rx: watch::Receiver<FuzzControl>,
    on_item: F,
) -> Result<usize, FuzzError>
where
    F: Fn(FuzzResultItem) + Send + Sync + 'static,
{
    let grep = Arc::new(CompiledGrep::compile(
        &config.grep_pattern,
        config.grep_regex,
    )?);
    let concurrency = config.concurrency.clamp(1, 128);
    let delay = Duration::from_millis(config.delay_ms);
    let send_opts = SendOptions {
        timeout: Duration::from_millis(config.timeout_ms.max(200)),
        strict_tls: config.strict_tls,
        upstream_rules: config.upstream_rules.clone(),
    };
    let target = Arc::new(config.target);
    let auto_cl = config.auto_content_length;
    let max_capture = config.max_capture_bytes.max(1024);
    let on_item = Arc::new(on_item);

    // Bridge `FuzzControl::Stopped` into a `watch<bool>` cancel token shared by all in-flight
    // `send_raw_request_with_overrides` calls so Stop cancels sockets immediately.
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut stop_watcher = control_rx.clone();
    let cancel_bridge = tokio::spawn(async move {
        loop {
            if *stop_watcher.borrow_and_update() == FuzzControl::Stopped {
                let _ = cancel_tx.send(true);
                break;
            }
            if stop_watcher.changed().await.is_err() {
                let _ = cancel_tx.send(true);
                break;
            }
        }
    });

    let sem = Arc::new(Semaphore::new(concurrency));
    let completed = Arc::new(AtomicUsize::new(0));
    let mut tasks: JoinSet<()> = JoinSet::new();

    for idx in 0..plan.total_requests {
        while tasks.try_join_next().is_some() {}
        if !wait_if_paused(&mut control_rx).await {
            break;
        }
        let permit = tokio::select! {
            biased;
            res = sem.clone().acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            },
            _ = async {
                while *control_rx.borrow_and_update() != FuzzControl::Stopped {
                    if control_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => break,
        };
        if !wait_if_paused(&mut control_rx).await {
            drop(permit);
            break;
        }

        let plan_c = Arc::clone(&plan);
        let target_c = Arc::clone(&target);
        let opts_c = send_opts.clone();
        let cancel_c = cancel_rx.clone();
        let grep_c = Arc::clone(&grep);
        let on_item_c = Arc::clone(&on_item);
        let completed_c = Arc::clone(&completed);

        tasks.spawn(async move {
            let _permit = permit;
            if *cancel_c.borrow() {
                return;
            }
            let req = plan_c.build_wire_request(idx, auto_cl);
            let outcome = send_raw_request_with_overrides(
                &target_c,
                &req.wire_bytes,
                &req.method,
                opts_c,
                None,
                None,
                max_capture,
                cancel_c.clone(),
            )
            .await;

            if matches!(outcome, Err(crate::repeater::RepeaterError::Cancelled)) {
                return;
            }

            let item = match outcome {
                Ok(ok) => {
                    let resp = ok.response;
                    let decoded_body: Cow<'_, [u8]> =
                        match decompress_body(&resp.body, resp.content_encoding.as_deref()) {
                            Some(decompressed) => Cow::Owned(decompressed),
                            None => Cow::Borrowed(&resp.body),
                        };
                    let (word_count, line_count, grep_matched) =
                        match std::str::from_utf8(&decoded_body) {
                            Ok(body_str) => {
                                let wc = body_str.split_whitespace().count();
                                let lc = if body_str.is_empty() {
                                    0
                                } else {
                                    body_str.lines().count()
                                };
                                let gm = if grep_c.is_enabled() {
                                    let head_str = String::from_utf8_lossy(&resp.raw_head);
                                    grep_c.matches(&head_str, body_str)
                                } else {
                                    false
                                };
                                (wc, lc, gm)
                            }
                            Err(_) if !grep_c.is_enabled() => {
                                // Fast zero-allocation ASCII word/line count for non-UTF-8 binary bodies.
                                let mut wc = 0usize;
                                let mut in_word = false;
                                let mut nl = 0usize;
                                for &b in decoded_body.as_ref() {
                                    if b == b'\n' {
                                        nl += 1;
                                    }
                                    if b.is_ascii_whitespace() {
                                        in_word = false;
                                    } else if !in_word {
                                        wc += 1;
                                        in_word = true;
                                    }
                                }
                                let lc = if decoded_body.is_empty() {
                                    0
                                } else if decoded_body.last() == Some(&b'\n') {
                                    nl
                                } else {
                                    nl + 1
                                };
                                (wc, lc, false)
                            }
                            Err(_) => {
                                let body_str = String::from_utf8_lossy(&decoded_body);
                                let wc = body_str.split_whitespace().count();
                                let lc = if body_str.is_empty() {
                                    0
                                } else {
                                    body_str.lines().count()
                                };
                                let head_str = String::from_utf8_lossy(&resp.raw_head);
                                let gm = grep_c.matches(&head_str, &body_str);
                                (wc, lc, gm)
                            }
                        };
                    let response_len = resp.raw_head.len() + resp.body.len();
                    FuzzResultItem {
                        index: req.index,
                        position_index: req.position_index,
                        payloads: req.payloads,
                        status_code: resp.status_code,
                        response_len,
                        word_count,
                        line_count,
                        duration_ms: ok.duration_ms,
                        grep_matched,
                        error: None,
                        note: String::new(),
                        request_raw: req.wire_bytes,
                        response: Some(resp),
                    }
                }
                Err(err) => FuzzResultItem {
                    index: req.index,
                    position_index: req.position_index,
                    payloads: req.payloads,
                    status_code: 0,
                    response_len: 0,
                    word_count: 0,
                    line_count: 0,
                    duration_ms: 0,
                    grep_matched: false,
                    error: Some(err.to_string()),
                    note: String::new(),
                    request_raw: req.wire_bytes,
                    response: None,
                },
            };

            completed_c.fetch_add(1, Ordering::Relaxed);
            on_item_c(item);

            if !delay.is_zero() && !*cancel_c.borrow() {
                let mut delay_cancel = cancel_c;
                tokio::select! {
                    biased;
                    () = tokio::time::sleep(delay) => {}
                    _ = async {
                        while !*delay_cancel.borrow_and_update() {
                            if delay_cancel.changed().await.is_err() {
                                break;
                            }
                        }
                    } => {}
                }
            }
        });
    }

    while tasks.join_next().await.is_some() {}
    cancel_bridge.abort();
    Ok(completed.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn template_parsing_and_all_four_attack_modes() {
        let tpl = "GET /items/§1§?role=§user§ HTTP/1.1\nHost: api.test";
        let parsed = FuzzTemplate::parse(tpl).expect("parse template");
        assert_eq!(parsed.positions.len(), 2);
        assert_eq!(parsed.positions[0].base_value, "1");
        assert_eq!(parsed.positions[1].base_value, "user");

        // 1) Sniper: 2 positions * 2 payloads = 4 requests
        let sniper = FuzzPlan::build(
            tpl,
            AttackMode::Sniper,
            vec![vec!["A".to_owned(), "B".to_owned()]],
        )
        .expect("sniper plan");
        assert_eq!(sniper.total_requests, 4);
        assert!(sniper.build_request(0, true).rendered_text.contains("/items/A?role=user"));
        assert!(sniper.build_request(1, true).rendered_text.contains("/items/B?role=user"));
        assert!(sniper.build_request(2, true).rendered_text.contains("/items/1?role=A"));
        assert!(sniper.build_request(3, true).rendered_text.contains("/items/1?role=B"));

        // 2) Battering Ram: same payload in all positions
        let ram = FuzzPlan::build(
            tpl,
            AttackMode::BatteringRam,
            vec![vec!["X".to_owned(), "Y".to_owned()]],
        )
        .expect("ram plan");
        assert_eq!(ram.total_requests, 2);
        assert!(ram.build_request(0, true).rendered_text.contains("/items/X?role=X"));
        assert!(ram.build_request(1, true).rendered_text.contains("/items/Y?role=Y"));

        // 3) Pitchfork: zip shortest
        let pitch = FuzzPlan::build(
            tpl,
            AttackMode::Pitchfork,
            vec![
                vec!["10".to_owned(), "20".to_owned(), "30".to_owned()],
                vec!["dev".to_owned(), "ops".to_owned()],
            ],
        )
        .expect("pitchfork plan");
        assert_eq!(pitch.total_requests, 2);
        assert!(pitch.build_request(0, true).rendered_text.contains("/items/10?role=dev"));
        assert!(pitch.build_request(1, true).rendered_text.contains("/items/20?role=ops"));

        // 4) Cluster Bomb: Cartesian product (2 x 3 = 6)
        let cluster = FuzzPlan::build(
            tpl,
            AttackMode::ClusterBomb,
            vec![
                vec!["10".to_owned(), "20".to_owned()],
                vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            ],
        )
        .expect("cluster plan");
        assert_eq!(cluster.total_requests, 6);
        assert!(cluster.build_request(0, true).rendered_text.contains("/items/10?role=a"));
        assert!(cluster.build_request(2, true).rendered_text.contains("/items/10?role=c"));
        assert!(cluster.build_request(5, true).rendered_text.contains("/items/20?role=c"));
    }

    #[test]
    fn wrap_clear_and_auto_mark_http_params() {
        let req = "POST /api/search?q=hello&page=1 HTTP/1.1\nHost: api.test\nCookie: sid=abc; theme=light\nContent-Type: application/json\n\n{\"name\":\"alice\",\"limit\":10}";
        let marked = auto_mark_http_params(req);
        assert!(marked.contains("?q=§hello§&page=§1§"));
        assert!(marked.contains("Cookie: sid=§abc§; theme=§light§"));
        assert!(marked.contains("\"name\":\"§alice§\""));
        assert!(marked.contains("\"limit\":§10§"));
        assert_eq!(clear_markers(&marked), req);

        // Wrapping toggles on & off cleanly
        let src = "GET /users/42 HTTP/1.1";
        let start = src.find("42").unwrap();
        let (wrapped, inner) = wrap_range_with_markers(src, start..start + 2);
        assert_eq!(wrapped, "GET /users/§42§ HTTP/1.1");
        assert_eq!(&wrapped[inner], "42");
        let full_start = wrapped.find("§42§").unwrap();
        let (unwrapped, _) = wrap_range_with_markers(&wrapped, full_start..full_start + "§42§".len());
        assert_eq!(unwrapped, src);
    }

    #[test]
    fn payload_numbers_and_transforms() {
        let cfg = PayloadSetConfig {
            kind: PayloadSourceKind::Numbers,
            num_start: "1".to_owned(),
            num_end: "3".to_owned(),
            num_step: "1".to_owned(),
            num_pad: "3".to_owned(),
            num_hex: false,
            transform: PayloadTransform {
                prefix: "id=".to_owned(),
                url_encode: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let resolved = cfg.resolve(None).expect("resolve numbers");
        assert_eq!(resolved, vec!["id%3D001", "id%3D002", "id%3D003"]);
    }

    #[tokio::test]
    async fn concurrent_fuzz_run_captures_status_length_grep_and_auto_cl() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if req.contains("{\"item\":\"target\"}") {
                        ("200 OK", "FOUND_MATCH_TOKEN hello world")
                    } else {
                        ("404 Not Found", "missing")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        let tpl = format!(
            "POST /check HTTP/1.1\nHost: 127.0.0.1:{port}\nContent-Type: application/json\n\n{{\"item\":\"§base§\"}}"
        );
        let plan = Arc::new(
            FuzzPlan::build(
                &tpl,
                AttackMode::Sniper,
                vec![vec![
                    "alpha".to_owned(),
                    "target".to_owned(),
                    "beta".to_owned(),
                    "gamma".to_owned(),
                ]],
            )
            .expect("build plan"),
        );

        let (_ctrl_tx, ctrl_rx) = watch::channel(FuzzControl::Running);
        let items = Arc::new(Mutex::new(Vec::<FuzzResultItem>::new()));
        let items_cb = Arc::clone(&items);

        let done = run_fuzz_plan(
            plan,
            FuzzRunConfig {
                target: TargetEndpoint {
                    scheme: "http".to_owned(),
                    host: "127.0.0.1".to_owned(),
                    port,
                },
                auto_content_length: true,
                concurrency: 4,
                delay_ms: 0,
                timeout_ms: 5_000,
                strict_tls: false,
                upstream_rules: None,
                grep_pattern: "FOUND_MATCH_TOKEN".to_owned(),
                grep_regex: false,
                max_capture_bytes: DEFAULT_FUZZ_MAX_CAPTURE_BYTES,
            },
            ctrl_rx,
            move |item| {
                items_cb.lock().unwrap().push(item);
            },
        )
        .await
        .expect("run fuzz");

        server.await.expect("server join");
        assert_eq!(done, 4);
        let collected = items.lock().unwrap();
        assert_eq!(collected.len(), 4);
        let hit = collected
            .iter()
            .find(|r| r.payloads == vec!["target".to_owned()])
            .expect("target row");
        assert_eq!(hit.status_code, 200);
        assert!(hit.grep_matched);
        assert_eq!(hit.word_count, 3);
        let req_str = String::from_utf8_lossy(&hit.request_raw);
        assert!(req_str.contains("Content-Length: 17"));
        let miss = collected
            .iter()
            .find(|r| r.payloads == vec!["alpha".to_owned()])
            .expect("alpha row");
        assert_eq!(miss.status_code, 404);
        assert!(!miss.grep_matched);
    }

    #[tokio::test]
    async fn run_fuzz_plan_reaps_tasks_incrementally_and_tears_down_on_early_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();

        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        let payloads: Vec<String> = (0..64).map(|i| format!("p{i}")).collect();
        let tpl = format!("GET /item/§x§ HTTP/1.1\nHost: 127.0.0.1:{port}");
        let plan = Arc::new(
            FuzzPlan::build(&tpl, AttackMode::Sniper, vec![payloads]).expect("plan"),
        );

        // 1) Full 64-request multi-batch run with concurrency=4 completes cleanly.
        let (_tx_full, rx_full) = watch::channel(FuzzControl::Running);
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_cb = Arc::clone(&seen);
        let done = run_fuzz_plan(
            Arc::clone(&plan),
            FuzzRunConfig {
                target: TargetEndpoint {
                    scheme: "http".to_owned(),
                    host: "127.0.0.1".to_owned(),
                    port,
                },
                auto_content_length: true,
                concurrency: 4,
                delay_ms: 0,
                timeout_ms: 5_000,
                strict_tls: false,
                upstream_rules: None,
                grep_pattern: String::new(),
                grep_regex: false,
                max_capture_bytes: DEFAULT_FUZZ_MAX_CAPTURE_BYTES,
            },
            rx_full,
            move |item| {
                assert_eq!(item.status_code, 200);
                seen_cb.fetch_add(1, Ordering::Relaxed);
            },
        )
        .await
        .expect("full run");
        assert_eq!(done, 64);
        assert_eq!(seen.load(Ordering::Relaxed), 64);

        // 2) Early FuzzControl::Stopped tears down promptly before completing all 64 requests.
        let (tx_stop, rx_stop) = watch::channel(FuzzControl::Running);
        let stop_seen = Arc::new(AtomicUsize::new(0));
        let stop_seen_cb = Arc::clone(&stop_seen);
        let done_early = run_fuzz_plan(
            plan,
            FuzzRunConfig {
                target: TargetEndpoint {
                    scheme: "http".to_owned(),
                    host: "127.0.0.1".to_owned(),
                    port,
                },
                auto_content_length: true,
                concurrency: 2,
                delay_ms: 40,
                timeout_ms: 5_000,
                strict_tls: false,
                upstream_rules: None,
                grep_pattern: String::new(),
                grep_regex: false,
                max_capture_bytes: DEFAULT_FUZZ_MAX_CAPTURE_BYTES,
            },
            rx_stop,
            move |_| {
                if stop_seen_cb.fetch_add(1, Ordering::Relaxed) + 1 >= 3 {
                    let _ = tx_stop.send(FuzzControl::Stopped);
                }
            },
        )
        .await
        .expect("early stop run");
        assert!(
            (3..64).contains(&done_early),
            "expected early teardown before all 64 requests, got {done_early}"
        );

        accept_task.abort();
    }

    #[test]
    fn build_wire_request_matches_build_request_across_attack_modes() {
        let tpl = "POST /items/§1§?role=§user§ HTTP/1.1\nHost: api.test\n\n{\"k\":\"§1§\"}";
        for mode in [
            AttackMode::Sniper,
            AttackMode::BatteringRam,
            AttackMode::Pitchfork,
            AttackMode::ClusterBomb,
        ] {
            let sets = vec![
                vec!["a".to_owned(), "b".to_owned()],
                vec!["x".to_owned(), "y".to_owned()],
                vec!["1".to_owned(), "2".to_owned()],
            ];
            let plan = FuzzPlan::build(tpl, mode, sets).expect("plan");
            for idx in 0..plan.total_requests {
                let full = plan.build_request(idx, true);
                let wire = plan.build_wire_request(idx, true);
                assert_eq!(wire.index, full.index);
                assert_eq!(wire.position_index, full.position_index);
                assert_eq!(wire.payloads, full.payloads);
                assert_eq!(wire.method, full.method);
                assert_eq!(wire.wire_bytes, full.wire_bytes);
            }
        }
    }
}
