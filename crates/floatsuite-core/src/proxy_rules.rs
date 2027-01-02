//! Burp-style proxy runtime rules: Intercept filtering, Upstream Proxy (HTTP/SOCKS5),
//! TLS Pass-Through, Hostname Resolution overrides, and Match & Replace.

use serde::{Deserialize, Serialize};

use crate::http_wire::apply_auto_content_length;

/// Default static asset extensions skipped during interception when `ignore_static_assets` is enabled.
pub const DEFAULT_STATIC_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "avif", "css", "woff", "woff2",
    "ttf", "otf", "eot", "map", "mp4", "webm", "mp3", "wav", "ogg",
];

fn default_true() -> bool {
    true
}

/// Intercept filter rules controlling which requests/responses pause in the Intercept queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InterceptPolicy {
    /// Globally intercept HTTP responses (independent of per-request "Do intercept -> Response").
    pub intercept_responses: bool,
    /// Intercept Client→Server WebSocket frames when Proxy Intercept is enabled (Burp default).
    #[serde(default = "default_true")]
    pub intercept_ws_client_to_server: bool,
    /// Intercept Server→Client WebSocket frames when Proxy Intercept is enabled (Burp default).
    #[serde(default = "default_true")]
    pub intercept_ws_server_to_client: bool,
    /// Strip `Sec-WebSocket-Extensions` (e.g. `permessage-deflate`) on MITM WebSocket handshakes
    /// so frames are negotiated as clean plaintext for reliable inspection & tampering.
    #[serde(default = "default_true")]
    pub strip_ws_permessage_deflate: bool,
    /// Skip common static asset extensions (images, fonts, CSS, media) during interception.
    #[serde(default = "default_true")]
    pub ignore_static_assets: bool,
    /// Optional Scope whitelist of host wildcards (e.g. `"*.target.com"`). Empty = all hosts.
    pub include_hosts: Vec<String>,
    /// Host wildcards that are never intercepted (e.g. `"*.google.com"`).
    pub exclude_hosts: Vec<String>,
    /// File extensions (without leading dot) that are never intercepted (e.g. `"js"`, `"css"`).
    pub exclude_extensions: Vec<String>,
}

impl Default for InterceptPolicy {
    fn default() -> Self {
        Self {
            intercept_responses: false,
            intercept_ws_client_to_server: true,
            intercept_ws_server_to_client: true,
            strip_ws_permessage_deflate: true,
            ignore_static_assets: true,
            include_hosts: Vec::new(),
            exclude_hosts: Vec::new(),
            exclude_extensions: Vec::new(),
        }
    }
}

impl InterceptPolicy {
    /// Returns `true` if a WebSocket frame on `(host, path)` in `direction` should pause in Intercept.
    pub fn should_intercept_ws_frame(
        &self,
        host: &str,
        _path: &str,
        direction: crate::ws_wire::WsDirection,
    ) -> bool {
        let dir_enabled = match direction {
            crate::ws_wire::WsDirection::ClientToServer => self.intercept_ws_client_to_server,
            crate::ws_wire::WsDirection::ServerToClient => self.intercept_ws_server_to_client,
        };
        dir_enabled && self.host_allowed(host)
    }
    /// Returns `true` if a request to `(host, path)` passes all Scope / ignore rules for interception.
    pub fn should_intercept_request(&self, host: &str, path: &str) -> bool {
        if !self.host_allowed(host) {
            return false;
        }
        if (self.ignore_static_assets || !self.exclude_extensions.is_empty())
            && let Some(ext) = extract_path_extension_str(path)
        {
            if self.ignore_static_assets
                && DEFAULT_STATIC_EXTENSIONS
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(ext))
            {
                return false;
            }
            if self
                .exclude_extensions
                .iter()
                .map(|e| e.trim().trim_start_matches('.'))
                .filter(|e| !e.is_empty())
                .any(|e| e.eq_ignore_ascii_case(ext))
            {
                return false;
            }
        }
        true
    }

    /// Returns `true` if a response for `(host, path)` should be intercepted under global policy.
    pub fn should_intercept_response(&self, host: &str, path: &str) -> bool {
        self.intercept_responses && self.should_intercept_request(host, path)
    }

    fn host_allowed(&self, host: &str) -> bool {
        let host = strip_brackets(host);
        let mut include_iter = self
            .include_hosts
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .peekable();
        if include_iter.peek().is_some()
            && !include_iter.any(|pat| host_matches_pattern(host, pat))
        {
            return false;
        }
        if self
            .exclude_hosts
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .any(|pat| host_matches_pattern(host, pat))
        {
            return false;
        }
        true
    }
}

/// Transport protocol for an upstream proxy rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamProxyKind {
    /// Bypass upstream proxies and connect directly to the target.
    Direct,
    /// HTTP/HTTPS CONNECT proxy (e.g. Clash, Burp, Squid, mitmproxy).
    #[default]
    Http,
    /// SOCKS5 proxy (RFC 1928 + RFC 1929 username/password auth, e.g. `ssh -D`, chisel).
    Socks5,
}

impl UpstreamProxyKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Direct => "Direct",
            Self::Http => "HTTP",
            Self::Socks5 => "SOCKS5",
        }
    }
}

/// Single Burp-style upstream proxy routing rule (first enabled match wins).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamProxyRule {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Destination host wildcard (e.g. `"*"`, `"*.internal.corp"`, `"10.*"`).
    pub destination_host: String,
    pub kind: UpstreamProxyKind,
    pub proxy_host: String,
    pub proxy_port: u16,
    pub username: String,
    pub password: String,
}

impl Default for UpstreamProxyRule {
    fn default() -> Self {
        Self {
            enabled: true,
            destination_host: "*".to_owned(),
            kind: UpstreamProxyKind::Http,
            proxy_host: "127.0.0.1".to_owned(),
            proxy_port: 7890,
            username: String::new(),
            password: String::new(),
        }
    }
}

/// Transport protocol for a named downstream proxy target (e.g. Xray, Burp, Yak, mitmproxy).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownstreamProxyKind {
    /// HTTP/HTTPS proxy (plain HTTP forwarding & HTTPS CONNECT).
    #[default]
    Http,
    /// SOCKS5 proxy (RFC 1928 + optional RFC 1929 username/password auth).
    Socks5,
}

impl DownstreamProxyKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Socks5 => "SOCKS5",
        }
    }

    pub const fn scheme(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Socks5 => "socks5",
        }
    }
}

/// Named downstream proxy configuration for on-demand UI & plugin traffic hand-off.
///
/// Downstream targets NEVER automatically intercept or mirror main proxy traffic; they are only
/// invoked explicitly via UI context menus or `floatsuite.downstream` plugin APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DownstreamProxyRule {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub kind: DownstreamProxyKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub note: String,
}

impl Default for DownstreamProxyRule {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            kind: DownstreamProxyKind::Http,
            host: "127.0.0.1".to_owned(),
            port: 7777,
            username: String::new(),
            password: String::new(),
            note: String::new(),
        }
    }
}

impl DownstreamProxyRule {
    /// Returns `true` when this downstream entry has a non-empty name, host, and non-zero port.
    pub fn is_valid(&self) -> bool {
        !self.name.trim().is_empty() && !self.host.trim().is_empty() && self.port > 0
    }

    /// Formats the host:port authority (wrapping bare IPv6 literals in `[...]`).
    pub fn authority(&self) -> String {
        let host = self.host.trim();
        if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// Formats a full proxy URL (`http://...` or `socks5://...`, including credentials when set)
    /// suitable for `floatsuite.http.*({ proxy: ds.url })` or external CLI tools (`--proxy`).
    pub fn proxy_url(&self) -> String {
        let scheme = self.kind.scheme();
        let authority = self.authority();
        let user = self.username.trim();
        if !user.is_empty() {
            if self.password.is_empty() {
                format!("{scheme}://{}@{authority}", percent_encode_userinfo(user))
            } else {
                format!(
                    "{scheme}://{}:{}@{authority}",
                    percent_encode_userinfo(user),
                    percent_encode_userinfo(&self.password)
                )
            }
        } else {
            format!("{scheme}://{authority}")
        }
    }

    /// Formats a display-safe address with password masked for UI labels.
    pub fn display_addr(&self) -> String {
        let base = format!("{}://{}", self.kind.scheme(), self.authority());
        let user = self.username.trim();
        if !user.is_empty() {
            format!("{base} ({user}:***)")
        } else {
            base
        }
    }

    /// Converts this downstream target into a single-rule [`ProxyRuntimeRules`] that routes `"*"`
    /// through this downstream proxy, for on-demand forwarding via `send_raw_request`.
    pub fn to_single_target_rules(&self) -> ProxyRuntimeRules {
        let kind = match self.kind {
            DownstreamProxyKind::Http => UpstreamProxyKind::Http,
            DownstreamProxyKind::Socks5 => UpstreamProxyKind::Socks5,
        };
        ProxyRuntimeRules {
            upstream_proxies: vec![UpstreamProxyRule {
                enabled: true,
                destination_host: "*".to_owned(),
                kind,
                proxy_host: self.host.trim().to_owned(),
                proxy_port: self.port,
                username: self.username.clone(),
                password: self.password.clone(),
            }],
            ..Default::default()
        }
    }
}

fn percent_encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if safe {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Burp-style Hostname Resolution override (`host` -> `ip` without modifying `/etc/hosts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostOverrideRule {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub host: String,
    pub ip: String,
}

impl Default for HostOverrideRule {
    fn default() -> Self {
        Self {
            enabled: true,
            host: String::new(),
            ip: "127.0.0.1".to_owned(),
        }
    }
}

/// Target section for a Burp-style Match & Replace rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchReplaceScope {
    RequestFirstLine,
    #[default]
    RequestHeader,
    RequestBody,
    ResponseHeader,
    ResponseBody,
}

impl MatchReplaceScope {
    pub const ALL: [Self; 5] = [
        Self::RequestFirstLine,
        Self::RequestHeader,
        Self::RequestBody,
        Self::ResponseHeader,
        Self::ResponseBody,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::RequestFirstLine => "请求首行",
            Self::RequestHeader => "请求头",
            Self::RequestBody => "请求体",
            Self::ResponseHeader => "响应头",
            Self::ResponseBody => "响应体",
        }
    }
}

/// Single Burp-style Match & Replace rule.
///
/// - For `RequestHeader` / `ResponseHeader`:
///   - Empty `match_pattern` + non-empty `replace` appends a new header line.
///   - Matching header + empty `replace` removes that header line.
///   - Matching header + non-empty `replace` replaces the matched header line (or matched substring).
/// - Supports `*` wildcards (e.g. `User-Agent: *` -> `User-Agent: FloatSuite/1.0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MatchReplaceRule {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub scope: MatchReplaceScope,
    pub match_pattern: String,
    pub replace: String,
    pub case_sensitive: bool,
    pub comment: String,
}

impl Default for MatchReplaceRule {
    fn default() -> Self {
        Self {
            enabled: true,
            scope: MatchReplaceScope::RequestHeader,
            match_pattern: String::new(),
            replace: String::new(),
            case_sensitive: false,
            comment: String::new(),
        }
    }
}

/// Complete live-updatable Burp-style proxy rules bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyRuntimeRules {
    pub intercept: InterceptPolicy,
    pub upstream_proxies: Vec<UpstreamProxyRule>,
    /// Optional name of the default downstream proxy (`None` = no default / do not forward by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_downstream: Option<String>,
    /// Named downstream proxy targets (e.g. Xray, Burp, Yak) for on-demand UI & plugin hand-off.
    #[serde(default)]
    pub downstreams: Vec<DownstreamProxyRule>,
    pub tls_passthrough: Vec<String>,
    pub host_overrides: Vec<HostOverrideRule>,
    pub match_replace: Vec<MatchReplaceRule>,
}

impl ProxyRuntimeRules {
    /// Resolves the active upstream proxy rule for `target_host`, returning `None` when traffic
    /// should connect directly (no matching rule, or first matching rule has `Direct`).
    pub fn resolve_upstream(&self, target_host: &str) -> Option<&UpstreamProxyRule> {
        let host = strip_brackets(target_host);
        for rule in &self.upstream_proxies {
            if !rule.enabled {
                continue;
            }
            let pat = rule.destination_host.trim();
            if pat.is_empty() || !host_matches_pattern(host, pat) {
                continue;
            }
            return match rule.kind {
                UpstreamProxyKind::Direct => None,
                UpstreamProxyKind::Http | UpstreamProxyKind::Socks5 => {
                    if rule.proxy_host.trim().is_empty() || rule.proxy_port == 0 {
                        None
                    } else {
                        Some(rule)
                    }
                }
            };
        }
        None
    }

    /// Resolves a named downstream proxy target (case-insensitive trim match on `name`),
    /// returning it regardless of `enabled` state so callers can inspect status.
    pub fn find_downstream(&self, name: &str) -> Option<&DownstreamProxyRule> {
        let needle = name.trim();
        if needle.is_empty() {
            return None;
        }
        self.downstreams
            .iter()
            .find(|d| d.name.trim().eq_ignore_ascii_case(needle))
    }

    /// Returns `true` if `rule.name` matches the configured `default_downstream`.
    pub fn is_default_downstream(&self, name: &str) -> bool {
        let Some(def) = self.default_downstream.as_deref().map(str::trim) else {
            return false;
        };
        !def.is_empty() && def.eq_ignore_ascii_case(name.trim())
    }

    /// Resolves the active default downstream proxy, or `None` if no default is configured
    /// or the configured default is disabled / invalid.
    pub fn resolve_default_downstream(&self) -> Option<&DownstreamProxyRule> {
        let def = self
            .default_downstream
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        self.find_downstream(def)
            .filter(|d| d.enabled && d.is_valid())
    }

    /// Resolves an enabled, valid downstream target by optional name (`None` = default downstream).
    pub fn resolve_downstream(&self, name: Option<&str>) -> Option<&DownstreamProxyRule> {
        match name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(target) => self
                .find_downstream(target)
                .filter(|d| d.enabled && d.is_valid()),
            None => self.resolve_default_downstream(),
        }
    }

    /// Lists all enabled and valid downstream proxies in configured order.
    pub fn enabled_downstreams(&self) -> Vec<&DownstreamProxyRule> {
        self.downstreams
            .iter()
            .filter(|d| d.enabled && d.is_valid())
            .collect()
    }

    /// Resolves a custom IP address override for `target_host` (Burp Hostname Resolution).
    pub fn resolve_host_override(&self, target_host: &str) -> Option<&str> {
        let host = strip_brackets(target_host);
        for rule in &self.host_overrides {
            if !rule.enabled {
                continue;
            }
            let pat = rule.host.trim();
            let ip = rule.ip.trim();
            if pat.is_empty() || ip.is_empty() {
                continue;
            }
            if host_matches_pattern(host, pat) {
                return Some(ip);
            }
        }
        None
    }

    /// Returns `true` if `CONNECT host:port` should bypass TLS MITM and tunnel raw TCP bytes.
    pub fn matches_tls_passthrough(&self, host: &str, port: u16) -> bool {
        if self.tls_passthrough.is_empty() {
            return false;
        }
        let host = strip_brackets(host);
        let mut port_buf = [0u8; 5];
        let port_str = format_u16_stack(port, &mut port_buf);
        self.tls_passthrough
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .any(|pat| {
                let (pat_host, pat_port) = split_host_port_pattern(pat);
                host_matches_pattern(host, pat_host)
                    && pat_port.is_none_or(|pp| wildcard_match(pp, port_str, false))
            })
    }

    /// Returns `true` if any enabled Match & Replace rule targets responses.
    pub fn has_response_match_replace(&self) -> bool {
        self.match_replace.iter().any(|r| {
            r.enabled
                && matches!(
                    r.scope,
                    MatchReplaceScope::ResponseHeader | MatchReplaceScope::ResponseBody
                )
        })
    }

    /// Applies enabled request Match & Replace rules to `(raw_head, body)`.
    ///
    /// Returns `Some((new_head, new_body))` only when at least one rule actually modified the message.
    pub fn apply_request_match_replace(
        &self,
        raw_head: &[u8],
        body: &[u8],
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        if self.match_replace.is_empty()
            || !self.match_replace.iter().any(|r| {
                r.enabled
                    && matches!(
                        r.scope,
                        MatchReplaceScope::RequestFirstLine
                            | MatchReplaceScope::RequestHeader
                            | MatchReplaceScope::RequestBody
                    )
            })
        {
            return None;
        }
        let active: Vec<&MatchReplaceRule> = self
            .match_replace
            .iter()
            .filter(|r| {
                r.enabled
                    && matches!(
                        r.scope,
                        MatchReplaceScope::RequestFirstLine
                            | MatchReplaceScope::RequestHeader
                            | MatchReplaceScope::RequestBody
                    )
            })
            .collect();
        apply_match_replace_rules(&active, raw_head, body, true)
    }

    /// Applies enabled response Match & Replace rules to `(raw_head, body)`.
    ///
    /// Returns `Some((new_head, new_body))` only when at least one rule actually modified the message.
    pub fn apply_response_match_replace(
        &self,
        raw_head: &[u8],
        body: &[u8],
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        if self.match_replace.is_empty() || !self.has_response_match_replace() {
            return None;
        }
        let active: Vec<&MatchReplaceRule> = self
            .match_replace
            .iter()
            .filter(|r| {
                r.enabled
                    && matches!(
                        r.scope,
                        MatchReplaceScope::ResponseHeader | MatchReplaceScope::ResponseBody
                    )
            })
            .collect();
        apply_match_replace_rules(&active, raw_head, body, false)
    }
}

fn sanitize_header_line(raw: &str) -> String {
    raw.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

fn apply_match_replace_rules(
    rules: &[&MatchReplaceRule],
    raw_head: &[u8],
    body: &[u8],
    is_request: bool,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let head_str = String::from_utf8_lossy(raw_head);
    let mut lines: Vec<String> = head_str
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
        .collect();
    while lines.len() > 1 && lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }

    // Lazily allocate `body_out` only when a body rule actually matches so header-only or
    // non-matching traffic never clones multi-megabyte request/response bodies.
    let mut body_out: Option<Vec<u8>> = None;
    let mut head_changed = false;
    let mut body_changed = false;

    for rule in rules {
        match rule.scope {
            MatchReplaceScope::RequestFirstLine if is_request => {
                if !rule.match_pattern.is_empty()
                    && let Some(replaced) = replace_pattern_in_text(
                        &lines[0],
                        &rule.match_pattern,
                        &rule.replace,
                        rule.case_sensitive,
                    )
                {
                    let clean = sanitize_header_line(&replaced);
                    if clean != lines[0] {
                        lines[0] = clean;
                        head_changed = true;
                    }
                }
            }
            MatchReplaceScope::RequestHeader if is_request => {
                if apply_header_rule(&mut lines, rule) {
                    head_changed = true;
                }
            }
            MatchReplaceScope::ResponseHeader if !is_request => {
                if apply_header_rule(&mut lines, rule) {
                    head_changed = true;
                }
            }
            MatchReplaceScope::RequestBody if is_request => {
                let current_body = body_out.as_deref().unwrap_or(body);
                if !rule.match_pattern.is_empty()
                    && let Ok(text) = std::str::from_utf8(current_body)
                    && let Some(replaced) = replace_pattern_in_text(
                        text,
                        &rule.match_pattern,
                        &rule.replace,
                        rule.case_sensitive,
                    )
                {
                    body_out = Some(replaced.into_bytes());
                    body_changed = true;
                }
            }
            MatchReplaceScope::ResponseBody if !is_request => {
                let current_body = body_out.as_deref().unwrap_or(body);
                if !rule.match_pattern.is_empty()
                    && let Ok(text) = std::str::from_utf8(current_body)
                    && let Some(replaced) = replace_pattern_in_text(
                        text,
                        &rule.match_pattern,
                        &rule.replace,
                        rule.case_sensitive,
                    )
                {
                    body_out = Some(replaced.into_bytes());
                    body_changed = true;
                }
            }
            _ => {}
        }
    }

    if !head_changed && !body_changed {
        return None;
    }

    let final_body = body_out.unwrap_or_else(|| body.to_vec());
    let joined_head = lines.join("\r\n");
    let final_head = if body_changed {
        apply_auto_content_length(&joined_head, &final_body, true)
    } else {
        joined_head
    };
    Some((final_head.into_bytes(), final_body))
}

fn apply_header_rule(lines: &mut Vec<String>, rule: &MatchReplaceRule) -> bool {
    let pat = rule.match_pattern.trim();
    if pat.is_empty() {
        let rep = sanitize_header_line(rule.replace.trim());
        let rep = rep.trim();
        if rep.is_empty() {
            return false;
        }
        lines.push(rep.to_owned());
        return true;
    }

    let clean_replace = sanitize_header_line(&rule.replace);
    let mut changed = false;
    let mut idx = 1; // skip start/status line
    while idx < lines.len() {
        let line = &lines[idx];
        let full_matches = wildcard_match(pat, line, rule.case_sensitive);
        if full_matches {
            if clean_replace.is_empty() {
                lines.remove(idx);
                changed = true;
                continue;
            }
            if lines[idx] != clean_replace {
                lines[idx] = clean_replace.clone();
                changed = true;
            }
        } else if !pat.contains('*')
            && let Some(replaced) =
                replace_pattern_in_text(line, pat, &clean_replace, rule.case_sensitive)
        {
            let clean = sanitize_header_line(&replaced);
            if clean_replace.is_empty() && clean.trim().is_empty() {
                lines.remove(idx);
                changed = true;
                continue;
            }
            if lines[idx] != clean {
                lines[idx] = clean;
                changed = true;
            }
        }
        idx += 1;
    }
    changed
}

/// Replaces literal or `*`-wildcard matches inside `text`. Returns `Some` only if modified.
fn replace_pattern_in_text(
    text: &str,
    pattern: &str,
    replacement: &str,
    case_sensitive: bool,
) -> Option<String> {
    if pattern.is_empty() {
        return None;
    }
    if pattern.contains('*') {
        if wildcard_match(pattern, text, case_sensitive) {
            return (text != replacement).then(|| replacement.to_owned());
        }
        // Line-wise wildcard replacement (useful for multi-line bodies).
        let mut modified = false;
        let mut out = String::with_capacity(text.len());
        for (i, seg) in text.split('\n').enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let (clean, had_cr) = match seg.strip_suffix('\r') {
                Some(s) => (s, true),
                None => (seg, false),
            };
            if wildcard_match(pattern, clean, case_sensitive) {
                out.push_str(replacement);
                if had_cr {
                    out.push('\r');
                }
                modified = true;
            } else {
                out.push_str(seg);
            }
        }
        return modified.then_some(out);
    }

    if case_sensitive {
        if !text.contains(pattern) {
            return None;
        }
        let replaced = text.replace(pattern, replacement);
        (replaced != text).then_some(replaced)
    } else {
        replace_ascii_case_insensitive(text, pattern, replacement)
    }
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || nlen > haystack.len() {
        return None;
    }
    let first = needle[0];
    let first_low = first.to_ascii_lowercase();
    let first_up = first.to_ascii_uppercase();
    let end = haystack.len() - nlen;
    let mut i = 0;
    if first_low == first_up {
        while i <= end {
            if haystack[i] == first
                && haystack[i + 1..i + nlen].eq_ignore_ascii_case(&needle[1..])
            {
                return Some(i);
            }
            i += 1;
        }
    } else {
        while i <= end {
            let b = haystack[i];
            if (b == first_low || b == first_up)
                && haystack[i + 1..i + nlen].eq_ignore_ascii_case(&needle[1..])
            {
                return Some(i);
            }
            i += 1;
        }
    }
    None
}

fn replace_ascii_case_insensitive(
    text: &str,
    needle: &str,
    replacement: &str,
) -> Option<String> {
    let hay = text.as_bytes();
    let ned = needle.as_bytes();
    let first_pos = find_ascii_case_insensitive(hay, ned)?;
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut pos = first_pos;
    loop {
        if pos >= last && text.is_char_boundary(pos) && text.is_char_boundary(pos + ned.len()) {
            out.push_str(&text[last..pos]);
            out.push_str(replacement);
            last = pos + ned.len();
        } else {
            let next = pos.saturating_add(1);
            if next >= hay.len() {
                break;
            }
            match find_ascii_case_insensitive(&hay[next..], ned) {
                Some(rel) => {
                    pos = next + rel;
                    continue;
                }
                None => break,
            }
        }
        match find_ascii_case_insensitive(&hay[last..], ned) {
            Some(rel) => pos = last + rel,
            None => break,
        }
    }
    if last == 0 {
        return None;
    }
    out.push_str(&text[last..]);
    (out != text).then_some(out)
}

#[inline]
fn format_u16_stack(mut v: u16, buf: &mut [u8; 5]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[i..]).expect("ASCII digits")
}

#[inline]
fn extract_path_extension_str(path: &str) -> Option<&str> {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    let last_seg = clean.rsplit('/').next()?;
    let (_, ext) = last_seg.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 16 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext)
}

/// Extracts the lowercase file extension from a request path (stripping query string and fragment).
pub fn extract_path_extension(path: &str) -> Option<String> {
    extract_path_extension_str(path).map(str::to_ascii_lowercase)
}

/// Matches a host against a Burp-style wildcard pattern (e.g. `"*"`, `"*.example.com"` matches
/// both `example.com` and `a.b.example.com`, or `"10.*"`).
pub fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let host = strip_brackets(host).trim();
    let pat = strip_brackets(pattern).trim();
    if pat.is_empty() {
        return false;
    }
    if pat == "*" {
        return true;
    }
    if let Some(root) = pat.strip_prefix("*.") {
        if host.eq_ignore_ascii_case(root) {
            return true;
        }
        return wildcard_match(pat, host, false);
    }
    wildcard_match(pat, host, false)
}

/// Glob wildcard match supporting `*` (0+ chars) and `?` (1 char).
pub fn wildcard_match(pattern: &str, text: &str, case_sensitive: bool) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return wildcard_match_ascii(pattern.as_bytes(), text.as_bytes(), case_sensitive);
    }
    wildcard_match_unicode(pattern, text, case_sensitive)
}

fn wildcard_match_ascii(p: &[u8], s: &[u8], case_sensitive: bool) -> bool {
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;

    while si < s.len() {
        if pi < p.len()
            && (p[pi] == b'?'
                || if case_sensitive {
                    p[pi] == s[si]
                } else {
                    p[pi].eq_ignore_ascii_case(&s[si])
                })
        {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn wildcard_match_unicode(pattern: &str, text: &str, case_sensitive: bool) -> bool {
    let p: Vec<char> = if case_sensitive {
        pattern.chars().collect()
    } else {
        pattern.chars().map(|c| c.to_ascii_lowercase()).collect()
    };
    let s: Vec<char> = if case_sensitive {
        text.chars().collect()
    } else {
        text.chars().map(|c| c.to_ascii_lowercase()).collect()
    };
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;

    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Splits a TLS Pass-Through pattern into `(host_pattern, optional_port_pattern)`.
///
/// Correctly distinguishes:
/// - `[::1]:443` / `[2001:db8::*]:*` -> (`::1`, `Some("443")`)
/// - `[::1]` -> (`::1`, `None`)
/// - `::1` / `2001:db8::1` (bare IPv6 with 2+ colons) -> (`::1`, `None`)
/// - `example.com:443` / `*.apple.com:8443` / `*:443` (single colon) -> (`host`, `Some(port)`)
/// - `example.com` / `*.apple.com` (no colon) -> (`host`, `None`)
fn split_host_port_pattern(pat: &str) -> (&str, Option<&str>) {
    if let Some(after_open) = pat.strip_prefix('[')
        && let Some(close) = after_open.find(']')
    {
        let host_pat = &after_open[..close];
        let rest = &after_open[close + 1..];
        if let Some(port_pat) = rest.strip_prefix(':')
            && !port_pat.is_empty()
        {
            return (host_pat, Some(port_pat));
        }
        return (host_pat, None);
    }

    let colon_count = pat.bytes().filter(|&b| b == b':').count();
    if colon_count == 1
        && let Some((host_pat, port_pat)) = pat.split_once(':')
        && !port_pat.is_empty()
    {
        return (host_pat, Some(port_pat));
    }

    (pat, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intercept_policy_filters_static_assets_scope_and_exclusions() {
        let mut policy = InterceptPolicy::default();
        assert!(policy.should_intercept_request("api.target.com", "/v1/login"));
        assert!(!policy.should_intercept_request("cdn.target.com", "/img/logo.PNG?v=2"));
        assert!(!policy.should_intercept_request("cdn.target.com", "/app.css"));

        policy.ignore_static_assets = false;
        assert!(policy.should_intercept_request("cdn.target.com", "/img/logo.PNG?v=2"));

        policy.include_hosts = vec!["*.target.com".to_owned()];
        policy.exclude_hosts = vec!["analytics.target.com".to_owned()];
        policy.exclude_extensions = vec![".js".to_owned()];
        assert!(policy.should_intercept_request("target.com", "/api"));
        assert!(policy.should_intercept_request("api.target.com", "/api"));
        assert!(!policy.should_intercept_request("analytics.target.com", "/api"));
        assert!(!policy.should_intercept_request("other.org", "/api"));
        assert!(!policy.should_intercept_request("api.target.com", "/bundle.js"));
    }

    #[test]
    fn upstream_host_override_and_tls_passthrough_resolve_in_order() {
        let rules = ProxyRuntimeRules {
            upstream_proxies: vec![
                UpstreamProxyRule {
                    enabled: true,
                    destination_host: "127.0.0.1".to_owned(),
                    kind: UpstreamProxyKind::Direct,
                    ..Default::default()
                },
                UpstreamProxyRule {
                    enabled: true,
                    destination_host: "*.corp.local".to_owned(),
                    kind: UpstreamProxyKind::Socks5,
                    proxy_host: "127.0.0.1".to_owned(),
                    proxy_port: 1080,
                    username: "u".to_owned(),
                    password: "p".to_owned(),
                },
                UpstreamProxyRule {
                    enabled: true,
                    destination_host: "*".to_owned(),
                    kind: UpstreamProxyKind::Http,
                    proxy_host: "127.0.0.1".to_owned(),
                    proxy_port: 7890,
                    ..Default::default()
                },
            ],
            tls_passthrough: vec!["*.apple.com".to_owned(), "pinned.bank.com:8443".to_owned()],
            host_overrides: vec![HostOverrideRule {
                enabled: true,
                host: "api.target.test".to_owned(),
                ip: "10.0.0.5".to_owned(),
            }],
            ..Default::default()
        };

        assert!(rules.resolve_upstream("127.0.0.1").is_none());
        assert_eq!(
            rules.resolve_upstream("git.corp.local").map(|r| r.kind),
            Some(UpstreamProxyKind::Socks5)
        );
        assert_eq!(
            rules.resolve_upstream("example.com").map(|r| r.proxy_port),
            Some(7890)
        );
        assert!(rules.matches_tls_passthrough("gateway.apple.com", 443));
        assert!(rules.matches_tls_passthrough("pinned.bank.com", 8443));
        assert!(!rules.matches_tls_passthrough("pinned.bank.com", 443));
        assert_eq!(rules.resolve_host_override("api.target.test"), Some("10.0.0.5"));
        assert_eq!(rules.resolve_host_override("other.test"), None);
    }

    #[test]
    fn match_replace_edits_headers_appends_removes_and_recalculates_content_length() {
        let rules = ProxyRuntimeRules {
            match_replace: vec![
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::RequestHeader,
                    match_pattern: "User-Agent: *".to_owned(),
                    replace: "User-Agent: FloatSuite/1.0".to_owned(),
                    case_sensitive: false,
                    comment: "Custom UA".to_owned(),
                },
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::RequestHeader,
                    match_pattern: String::new(),
                    replace: "X-Pentest: 1".to_owned(),
                    case_sensitive: false,
                    comment: "Add header".to_owned(),
                },
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::RequestBody,
                    match_pattern: "role=guest".to_owned(),
                    replace: "role=admin_super".to_owned(),
                    case_sensitive: false,
                    comment: "Elevate param".to_owned(),
                },
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::ResponseHeader,
                    match_pattern: "Content-Security-Policy:*".to_owned(),
                    replace: String::new(),
                    case_sensitive: false,
                    comment: "Strip CSP".to_owned(),
                },
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::ResponseBody,
                    match_pattern: "\"isAdmin\":false".to_owned(),
                    replace: "\"isAdmin\":true".to_owned(),
                    case_sensitive: true,
                    comment: "Flip JSON flag".to_owned(),
                },
            ],
            ..Default::default()
        };

        let req_head = b"POST /api HTTP/1.1\r\nHost: target.test\r\nUser-Agent: curl/8.0\r\nContent-Length: 10";
        let req_body = b"role=guest";
        let (new_head, new_body) = rules
            .apply_request_match_replace(req_head, req_body)
            .expect("request modified");
        let new_head_str = String::from_utf8(new_head).unwrap();
        assert!(new_head_str.contains("User-Agent: FloatSuite/1.0"));
        assert!(new_head_str.contains("X-Pentest: 1"));
        assert!(new_head_str.contains("Content-Length: 16"));
        assert_eq!(new_body, b"role=admin_super");

        let resp_head = b"HTTP/1.1 200 OK\r\nContent-Security-Policy: default-src 'self'\r\nContent-Length: 17";
        let resp_body = b"{\"isAdmin\":false}";
        let (new_rh, new_rb) = rules
            .apply_response_match_replace(resp_head, resp_body)
            .expect("response modified");
        let new_rh_str = String::from_utf8(new_rh).unwrap();
        assert!(!new_rh_str.contains("Content-Security-Policy"));
        assert!(new_rh_str.contains("Content-Length: 16"));
        assert_eq!(new_rb, b"{\"isAdmin\":true}");
    }

    #[test]
    fn tls_passthrough_matches_ipv6_literals_and_ports() {
        let rules = ProxyRuntimeRules {
            tls_passthrough: vec![
                "[::1]:443".to_owned(),
                "[2001:db8::1]".to_owned(),
                "fe80::1".to_owned(),
                "*.corp.test:8443".to_owned(),
            ],
            ..Default::default()
        };

        assert!(rules.matches_tls_passthrough("::1", 443));
        assert!(rules.matches_tls_passthrough("[::1]", 443));
        assert!(!rules.matches_tls_passthrough("::1", 8443));

        assert!(rules.matches_tls_passthrough("2001:db8::1", 443));
        assert!(rules.matches_tls_passthrough("[2001:db8::1]", 8443));

        assert!(rules.matches_tls_passthrough("fe80::1", 443));
        assert!(rules.matches_tls_passthrough("[fe80::1]", 9443));

        assert!(rules.matches_tls_passthrough("api.corp.test", 8443));
        assert!(!rules.matches_tls_passthrough("api.corp.test", 443));
    }

    #[test]
    fn blank_include_hosts_entries_do_not_disable_interception() {
        let policy = InterceptPolicy {
            include_hosts: vec!["".to_owned(), "   ".to_owned()],
            ..Default::default()
        };
        assert!(policy.should_intercept_request("api.example.com", "/v1/login"));

        let strict = InterceptPolicy {
            include_hosts: vec!["".to_owned(), "*.target.test".to_owned()],
            ..Default::default()
        };
        assert!(strict.should_intercept_request("api.target.test", "/v1/login"));
        assert!(!strict.should_intercept_request("other.example.com", "/v1/login"));
    }

    #[test]
    fn match_replace_pops_trailing_empty_lines_strips_crlf_and_skips_unmatched_body() {
        let rules = ProxyRuntimeRules {
            match_replace: vec![
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::RequestHeader,
                    match_pattern: String::new(),
                    replace: "X-Injected: safe\r\nEvil-Header: nope".to_owned(),
                    case_sensitive: false,
                    comment: "Add sanitized header".to_owned(),
                },
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::RequestHeader,
                    match_pattern: "X-Orig: *".to_owned(),
                    replace: "X-Orig: ok\nInjected: bad".to_owned(),
                    case_sensitive: false,
                    comment: "Replace sanitized header".to_owned(),
                },
            ],
            ..Default::default()
        };

        // Raw head with trailing CRLF + blank line must NOT push added header after blank line.
        let raw_head = b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Orig: 1\r\n\r\n";
        let (new_head, new_body) = rules
            .apply_request_match_replace(raw_head, b"raw-body")
            .expect("modified");
        let head_str = String::from_utf8(new_head).unwrap();
        assert!(!head_str.contains("\r\n\r\n"));
        assert!(head_str.ends_with("X-Injected: safeEvil-Header: nope"));
        assert!(head_str.contains("X-Orig: okInjected: bad"));
        assert_eq!(new_body, b"raw-body");

        // Unmatched body rule returns None cleanly without modifying body
        let body_only = ProxyRuntimeRules {
            match_replace: vec![MatchReplaceRule {
                enabled: true,
                scope: MatchReplaceScope::ResponseBody,
                match_pattern: "never_matches".to_owned(),
                replace: "x".to_owned(),
                case_sensitive: true,
                comment: String::new(),
            }],
            ..Default::default()
        };
        assert!(
            body_only
                .apply_response_match_replace(b"HTTP/1.1 200 OK\r\nContent-Length: 4", b"test")
                .is_none()
        );
    }

    #[test]
    fn downstream_rules_resolve_default_named_and_none_cleanly() {
        let mut rules = ProxyRuntimeRules {
            default_downstream: None,
            downstreams: vec![
                DownstreamProxyRule {
                    name: "xray".to_owned(),
                    enabled: true,
                    kind: DownstreamProxyKind::Http,
                    host: "127.0.0.1".to_owned(),
                    port: 7777,
                    username: String::new(),
                    password: String::new(),
                    note: "被动扫描".to_owned(),
                },
                DownstreamProxyRule {
                    name: "burp".to_owned(),
                    enabled: true,
                    kind: DownstreamProxyKind::Socks5,
                    host: "::1".to_owned(),
                    port: 1080,
                    username: "sec".to_owned(),
                    password: "p@ss:1".to_owned(),
                    note: String::new(),
                },
                DownstreamProxyRule {
                    name: "offline".to_owned(),
                    enabled: false,
                    kind: DownstreamProxyKind::Http,
                    host: "127.0.0.1".to_owned(),
                    port: 9999,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // No default set -> default resolves to None ("不默认流转").
        assert!(rules.resolve_default_downstream().is_none());
        assert!(rules.resolve_downstream(None).is_none());
        assert_eq!(rules.enabled_downstreams().len(), 2);

        // Named resolution works case-insensitively and ignores disabled entries.
        let xray = rules.resolve_downstream(Some("XRAY")).expect("resolve xray");
        assert_eq!(xray.proxy_url(), "http://127.0.0.1:7777");
        let burp = rules
            .resolve_downstream(Some("burp"))
            .cloned()
            .expect("resolve burp");
        assert_eq!(burp.proxy_url(), "socks5://sec:p%40ss%3A1@[::1]:1080");
        assert_eq!(burp.display_addr(), "socks5://[::1]:1080 (sec:***)");
        assert!(rules.resolve_downstream(Some("offline")).is_none());

        // Setting default_downstream enables default resolution; disabling it yields None.
        rules.default_downstream = Some("xray".to_owned());
        assert_eq!(
            rules.resolve_default_downstream().map(|d| d.name.as_str()),
            Some("xray")
        );
        rules.default_downstream = Some("offline".to_owned());
        assert!(rules.resolve_default_downstream().is_none());

        // Single-target synthetic rules route any host through that downstream.
        let single = burp.to_single_target_rules();
        let resolved = single.resolve_upstream("example.com").expect("routes *");
        assert_eq!(resolved.kind, UpstreamProxyKind::Socks5);
        assert_eq!(resolved.proxy_port, 1080);
    }

    #[test]
    fn wildcard_match_ascii_fast_path_and_unicode_parity() {
        // ASCII fast-path cases
        assert!(wildcard_match("*.example.com", "api.EXAMPLE.com", false));
        assert!(!wildcard_match("*.example.com", "api.EXAMPLE.com", true));
        assert!(wildcard_match("a?c*e", "AbC12345E", false));
        assert!(!wildcard_match("a?c*e", "Ac12345E", false));
        assert!(wildcard_match("***", "", true));
        assert!(wildcard_match("a*b*c", "axxxbyyybzzzbc", true));
        assert!(!wildcard_match("a*b*c", "axxxbyyybzzzb", true));

        // Unicode fallback cases (`?` matches one full Unicode char, not one byte)
        assert!(wildcard_match("你?世界", "你好世界", true));
        assert!(!wildcard_match("你?世界", "你好吗世界", true));
        assert!(wildcard_match("USER-*: 你*!", "user-agent: 你好世界!", false));
        assert!(!wildcard_match("USER-*: 你*!", "user-agent: 你好世界!", true));
    }

    #[test]
    fn replace_ascii_case_insensitive_in_place_handles_misses_multi_hits_and_utf8() {
        assert_eq!(replace_ascii_case_insensitive("hello world", "xyz", "123"), None);
        assert_eq!(replace_ascii_case_insensitive("hello world", "", "123"), None);
        assert_eq!(replace_ascii_case_insensitive("hello", "hello", "hello"), None);
        assert_eq!(
            replace_ascii_case_insensitive("Role=GUEST&role=Guest&ROLE=guest", "role=guest", "role=admin"),
            Some("role=admin&role=admin&role=admin".to_owned())
        );
        // Non-overlapping left-to-right semantics
        assert_eq!(
            replace_ascii_case_insensitive("AAAA", "aa", "b"),
            Some("bb".to_owned())
        );
        // Multi-byte UTF-8 surrounding ASCII needle and inside needle
        assert_eq!(
            replace_ascii_case_insensitive("前缀 Token=ABC 后缀 token=abc", "TOKEN=abc", "TOKEN=ok"),
            Some("前缀 TOKEN=ok 后缀 TOKEN=ok".to_owned())
        );
        assert_eq!(
            replace_ascii_case_insensitive("中文Key=Val结束", "中文key=val", "中文Key=NEW"),
            Some("中文Key=NEW结束".to_owned())
        );
    }
}
