//! Rust-side pre-compiled fast-path matcher for plugin `scopes`, `methods`, `contentTypes`,
//! and `maxBodyBytes`. Unmatched traffic never touches QuickJS.

use crate::types::{
    HARD_MAX_BODY_BYTES, PluginManifest, RequestHookMeta, ResponseHookMeta,
};

#[derive(Debug, Clone)]
enum HostPattern {
    Any,
    Exact(String),
    /// Matches `example.com` and any `*.example.com` (stored without leading `*.`).
    Suffix(String),
}

impl HostPattern {
    #[inline]
    fn matches(&self, host: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(target) => host.eq_ignore_ascii_case(target),
            Self::Suffix(suffix) => {
                host.eq_ignore_ascii_case(suffix)
                    || (host.len() > suffix.len()
                        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
                        && host.as_bytes()[host.len() - suffix.len()..]
                            .eq_ignore_ascii_case(suffix.as_bytes()))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemeFilter {
    Http,
    Https,
    Ws,
    Wss,
}

impl SchemeFilter {
    #[inline]
    fn matches(self, scheme: &str) -> bool {
        match self {
            Self::Http => {
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("ws")
            }
            Self::Https => {
                scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss")
            }
            Self::Ws => scheme.eq_ignore_ascii_case("ws"),
            Self::Wss => scheme.eq_ignore_ascii_case("wss"),
        }
    }
}

#[derive(Debug, Clone)]
struct ScopeRule {
    scheme: Option<SchemeFilter>,
    host: HostPattern,
    port: Option<u16>,
    path_glob: Option<String>,
}

impl ScopeRule {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed == "*" {
            return Some(Self {
                scheme: None,
                host: HostPattern::Any,
                port: None,
                path_glob: None,
            });
        }
        // Preserve optional http://, https://, ws://, or wss:// scheme filter when specified.
        let (scheme, without_scheme) = if trimmed.len() >= 8
            && trimmed[..8].eq_ignore_ascii_case("https://")
        {
            (Some(SchemeFilter::Https), &trimmed[8..])
        } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
            (Some(SchemeFilter::Http), &trimmed[7..])
        } else if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("wss://") {
            (Some(SchemeFilter::Wss), &trimmed[6..])
        } else if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("ws://") {
            (Some(SchemeFilter::Ws), &trimmed[5..])
        } else {
            (None, trimmed)
        };

        let (authority, path_glob) = match without_scheme.find('/') {
            Some(idx) => {
                let (auth, path) = without_scheme.split_at(idx);
                (auth, Some(path.to_string()))
            }
            None => (without_scheme, None),
        };

        let (host_part, port) = if let Some(rest) = authority.strip_prefix('[') {
            match rest.split_once(']') {
                Some((ipv6, tail)) => {
                    let port = tail
                        .strip_prefix(':')
                        .and_then(|p| p.parse::<u16>().ok());
                    (ipv6, port)
                }
                None => (authority, None),
            }
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            if let Ok(parsed) = p.parse::<u16>() {
                (h, Some(parsed))
            } else {
                (authority, None)
            }
        } else {
            (authority, None)
        };

        let host_lower = host_part.to_ascii_lowercase();
        let host = if host_lower.is_empty() || host_lower == "*" {
            HostPattern::Any
        } else if let Some(suffix) = host_lower.strip_prefix("*.") {
            HostPattern::Suffix(suffix.to_string())
        } else {
            HostPattern::Exact(host_lower)
        };

        Some(Self {
            scheme,
            host,
            port,
            path_glob,
        })
    }

    #[inline]
    fn matches(&self, scheme: &str, host: &str, port: u16, path: &str) -> bool {
        if let Some(expected_scheme) = self.scheme
            && !expected_scheme.matches(scheme)
        {
            return false;
        }
        if !self.host.matches(host) {
            return false;
        }
        if let Some(expected_port) = self.port
            && expected_port != port
        {
            return false;
        }
        if let Some(glob) = &self.path_glob
            && !glob_match(glob, path)
        {
            return false;
        }
        true
    }
}

/// Pre-compiled scope/method/content-type/size matcher built once at plugin load time.
#[derive(Debug, Clone)]
pub struct ScopeMatcher {
    rules: Vec<ScopeRule>,
    methods: Vec<String>,
    any_method: bool,
    content_types: Vec<(String, bool)>,
    any_content_type: bool,
    max_body_bytes: usize,
}

impl ScopeMatcher {
    pub fn from_manifest(manifest: &PluginManifest) -> Self {
        let rules = manifest
            .scopes
            .iter()
            .filter_map(|s| ScopeRule::parse(s))
            .collect();
        let methods: Vec<String> = manifest
            .methods
            .iter()
            .map(|m| m.trim().to_ascii_uppercase())
            .filter(|m| !m.is_empty())
            .collect();
        let any_method = methods.is_empty() || methods.iter().any(|m| m == "*");
        let content_types: Vec<(String, bool)> = manifest
            .content_types
            .iter()
            .map(|ct| ct.trim().to_ascii_lowercase())
            .filter(|ct| !ct.is_empty())
            .map(|ct| {
                let is_glob = ct.contains('*');
                (ct, is_glob)
            })
            .collect();
        let any_content_type = content_types.is_empty()
            || content_types
                .iter()
                .any(|(p, _)| p == "*" || p == "*/*");
        let max_body_bytes = manifest.max_body_bytes.min(HARD_MAX_BODY_BYTES);
        Self {
            rules,
            methods,
            any_method,
            content_types,
            any_content_type,
            max_body_bytes,
        }
    }

    /// Empty scopes never intercept Proxy traffic (safe default per spec §4.1).
    #[inline]
    pub fn has_any_scope(&self) -> bool {
        !self.rules.is_empty()
    }

    #[inline]
    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    /// Zero-allocation fast-path matcher for WebSocket frames (`onWsMessage`): checks scope rules
    /// (`ws://` / `wss://` / `http://` / `https://` / host / port / path) and `max_body_bytes`
    /// without falsely rejecting frames on HTTP-only `methods` or `contentTypes` filters.
    #[inline]
    pub fn matches_ws(
        &self,
        scheme: &str,
        host: &str,
        port: u16,
        path: &str,
        payload_len: usize,
    ) -> bool {
        if self.rules.is_empty() || payload_len > self.max_body_bytes {
            return false;
        }
        self.rules
            .iter()
            .any(|rule| rule.matches(scheme, host, port, path))
    }

    pub fn matches_request(&self, meta: &RequestHookMeta) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        if meta.body_len > self.max_body_bytes {
            return false;
        }
        if !self.matches_method(&meta.method) {
            return false;
        }
        if !self.matches_content_type(meta.content_type.as_deref()) {
            return false;
        }
        self.rules
            .iter()
            .any(|rule| rule.matches(&meta.scheme, &meta.host, meta.port, &meta.path))
    }

    pub fn matches_response(&self, meta: &ResponseHookMeta) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        if let Some(len) = meta.content_length
            && len > self.max_body_bytes
        {
            return false;
        }
        if !self.matches_method(&meta.method) {
            return false;
        }
        if !self.matches_content_type(meta.content_type.as_deref()) {
            return false;
        }
        self.rules
            .iter()
            .any(|rule| rule.matches(&meta.scheme, &meta.host, meta.port, &meta.path))
    }

    #[inline]
    fn matches_method(&self, method: &str) -> bool {
        self.any_method
            || self
                .methods
                .iter()
                .any(|m| m.eq_ignore_ascii_case(method))
    }

    #[inline]
    fn matches_content_type(&self, ct: Option<&str>) -> bool {
        if self.any_content_type {
            return true;
        }
        let Some(raw) = ct else {
            return false;
        };
        let mime = raw.split(';').next().unwrap_or("").trim();
        self.content_types.iter().any(|(pat, is_glob)| {
            if *is_glob {
                glob_match_ascii_icase(pat.as_str(), mime)
            } else {
                mime.eq_ignore_ascii_case(pat.as_str())
            }
        })
    }
}

/// ASCII case-insensitive `*` wildcard glob matcher on byte slices (zero allocation).
fn glob_match_ascii_icase(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi].eq_ignore_ascii_case(&t[ti]) {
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

/// Simple `*` wildcard glob matcher on byte slices (O(N) worst-case via two-pointer backtracking).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DEFAULT_PRIORITY;

    fn manifest_with(
        scopes: &[&str],
        methods: &[&str],
        content_types: &[&str],
        max_body_bytes: usize,
    ) -> PluginManifest {
        PluginManifest {
            id: "test".to_string(),
            name: "Test".to_string(),
            version: "0.1.0".to_string(),
            description: String::new(),
            priority: DEFAULT_PRIORITY,
            scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
            methods: methods.iter().map(|s| (*s).to_string()).collect(),
            content_types: content_types.iter().map(|s| (*s).to_string()).collect(),
            max_body_bytes,
            actions: Vec::new(),
            ignore_self_proxy: true,
            observe_only: false,
            tick_interval_secs: None,
        }
    }

    #[test]
    fn matches_wildcard_host_port_path_method_content_type_and_max_body() {
        let empty = ScopeMatcher::from_manifest(&manifest_with(&[], &[], &[], 1024));
        assert!(!empty.has_any_scope());

        let m = ScopeMatcher::from_manifest(&manifest_with(
            &["*.example.com", "api.local:8443/v1/*"],
            &["post", "PUT"],
            &["application/json"],
            512,
        ));
        assert!(m.has_any_scope());

        let ok_req = RequestHookMeta {
            scheme: "https".to_string(),
            host: "sub.example.com".to_string(),
            port: 443,
            method: "POST".to_string(),
            path: "/anything".to_string(),
            query: String::new(),
            content_type: Some("application/json; charset=utf-8".to_string()),
            body_len: 128,
        };
        assert!(m.matches_request(&ok_req));

        // Exact suffix match without subdomain also matches *.example.com
        let mut root_req = ok_req.clone();
        root_req.host = "example.com".to_string();
        assert!(m.matches_request(&root_req));

        // Prefix trap must NOT match
        let mut fake_req = ok_req.clone();
        fake_req.host = "badexample.com".to_string();
        assert!(!m.matches_request(&fake_req));

        // Host + port + path glob
        let mut local_req = ok_req.clone();
        local_req.host = "api.local".to_string();
        local_req.port = 8443;
        local_req.path = "/v1/orders/42".to_string();
        assert!(m.matches_request(&local_req));

        local_req.port = 443;
        assert!(!m.matches_request(&local_req));

        local_req.port = 8443;
        local_req.path = "/v2/orders".to_string();
        assert!(!m.matches_request(&local_req));

        // Method / content-type / body size filters
        let mut bad_method = ok_req.clone();
        bad_method.method = "GET".to_string();
        assert!(!m.matches_request(&bad_method));

        let mut bad_ct = ok_req.clone();
        bad_ct.content_type = Some("text/plain".to_string());
        assert!(!m.matches_request(&bad_ct));

        let mut too_big = ok_req;
        too_big.body_len = 513;
        assert!(!m.matches_request(&too_big));
    }

    #[test]
    fn wildcard_content_types_and_methods_match_missing_content_type_and_globs() {
        let star = ScopeMatcher::from_manifest(&manifest_with(&["*"], &["*"], &["*"], 1024));
        let get_no_ct = RequestHookMeta {
            scheme: "http".to_string(),
            host: "10.66.66.2".to_string(),
            port: 32772,
            method: "GET".to_string(),
            path: "/login".to_string(),
            query: String::new(),
            content_type: None,
            body_len: 0,
        };
        assert!(star.matches_request(&get_no_ct));

        let resp_html = ResponseHookMeta {
            scheme: "http".to_string(),
            host: "10.66.66.2".to_string(),
            port: 32772,
            method: "GET".to_string(),
            path: "/login".to_string(),
            query: String::new(),
            status: 200,
            content_type: Some("text/html; charset=UTF-8".to_string()),
            content_length: Some(120),
        };
        assert!(star.matches_response(&resp_html));

        let star_slash_star =
            ScopeMatcher::from_manifest(&manifest_with(&["*"], &[], &["*/*"], 1024));
        assert!(star_slash_star.matches_request(&get_no_ct));

        let text_glob =
            ScopeMatcher::from_manifest(&manifest_with(&["*"], &[], &["text/*"], 1024));
        assert!(!text_glob.matches_request(&get_no_ct));
        assert!(text_glob.matches_response(&resp_html));
    }

    #[test]
    fn scheme_filter_and_exact_mime_matching() {
        let https_only = ScopeMatcher::from_manifest(&manifest_with(
            &["https://api.example.com/v1/*"],
            &[],
            &["application/js"],
            1024,
        ));
        let mut req = RequestHookMeta {
            scheme: "https".to_string(),
            host: "api.example.com".to_string(),
            port: 443,
            method: "GET".to_string(),
            path: "/v1/app.js".to_string(),
            query: String::new(),
            content_type: Some("application/js; charset=utf-8".to_string()),
            body_len: 10,
        };
        assert!(https_only.matches_request(&req));

        // http:// must NOT match https:// scope rule
        req.scheme = "http".to_string();
        assert!(!https_only.matches_request(&req));

        // application/json must NOT prefix-match exact application/js content type
        req.scheme = "https".to_string();
        req.content_type = Some("application/json".to_string());
        assert!(!https_only.matches_request(&req));

        // Wildcard application/js* DOES match application/json
        let wild = ScopeMatcher::from_manifest(&manifest_with(
            &["https://api.example.com/*"],
            &[],
            &["application/js*"],
            1024,
        ));
        assert!(wild.matches_request(&req));
    }

    #[test]
    fn matches_ws_ignores_http_methods_and_content_types_and_enforces_scheme_and_size() {
        let m = ScopeMatcher::from_manifest(&manifest_with(
            &["https://ws.example.com/v1/*", "ws://plain.local:9000/*"],
            &["POST"],
            &["application/json"],
            128,
        ));
        // https:// scope matches wss:// upgrade even when HTTP methods/contentTypes are restricted.
        assert!(m.matches_ws("wss", "ws.example.com", 443, "/v1/stream", 64));
        // Plain ws:// must NOT match https:// rule.
        assert!(!m.matches_ws("ws", "ws.example.com", 80, "/v1/stream", 64));
        // Payload exceeding max_body_bytes must NOT match.
        assert!(!m.matches_ws("wss", "ws.example.com", 443, "/v1/stream", 129));
        // Explicit ws:// rule with port matches ws:// on that port only.
        assert!(m.matches_ws("ws", "plain.local", 9000, "/chat", 16));
        assert!(!m.matches_ws("wss", "plain.local", 9000, "/chat", 16));
        assert!(!m.matches_ws("ws", "plain.local", 80, "/chat", 16));
    }
}
