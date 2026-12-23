//! Plain-text `.http` file parser and serializer with lossless binary body support.

use std::fmt::Write as _;
use std::net::IpAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use thiserror::Error;

use crate::http_wire::{
    MAX_INLINE_EDIT_BYTES, RequestBody, TargetEndpoint, apply_auto_content_length,
    normalize_head_crlf, split_head_and_body,
};

/// Structured document stored in a workspace `.http` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpFileDoc {
    pub target: TargetEndpoint,
    pub auto_content_length: bool,
    pub head_text: String,
    pub body: RequestBody,
}

/// Errors returned while parsing a `.http` document.
#[derive(Debug, Error)]
pub enum HttpFileError {
    #[error("empty .http request document")]
    EmptyRequest,
    #[error("missing target endpoint and Host header")]
    MissingTarget,
    #[error("invalid @target directive: {0}")]
    InvalidTarget(String),
    #[error("invalid @auto-content-length directive: {0}")]
    InvalidAutoContentLength(String),
    #[error("unsupported @body-encoding directive: {0}")]
    UnsupportedBodyEncoding(String),
    #[error("invalid base64 body: {0}")]
    InvalidBase64(#[from] base64::DecodeError),
    #[error("invalid HTTP head encoding")]
    InvalidHeadEncoding,
}

impl HttpFileDoc {
    /// Returns `true` iff the body is UTF-8 and within the inline text editor size cap.
    pub fn is_inline_editable(&self) -> bool {
        matches!(&self.body, RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES)
    }

    /// Encodes the request to raw HTTP/1.1 wire bytes, normalizing header line endings to CRLF.
    ///
    /// When `self.auto_content_length` is enabled, delegates to
    /// `http_wire::apply_auto_content_length`; otherwise header names, casing, order, and
    /// `Content-Length` are preserved verbatim aside from CRLF line endings.
    pub fn to_wire_bytes(&self) -> Vec<u8> {
        let body_bytes = match &self.body {
            RequestBody::Utf8(s) => s.as_bytes(),
            RequestBody::RawBytes(b) => b.as_slice(),
        };
        let head_crlf = if self.auto_content_length {
            apply_auto_content_length(&self.head_text, body_bytes, true)
        } else {
            normalize_head_crlf(&self.head_text)
        };

        let mut out = Vec::with_capacity(head_crlf.len() + 4 + body_bytes.len());
        out.extend_from_slice(head_crlf.as_bytes());
        out.extend_from_slice(b"\r\n\r\n");
        out.extend_from_slice(body_bytes);
        out
    }
}

fn parse_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(after_open) = trimmed.strip_prefix('[') {
        let (host, rest) = after_open.split_once(']')?;
        if host.is_empty() || host.parse::<IpAddr>().is_err() {
            return None;
        }
        let port = if rest.is_empty() {
            default_port
        } else {
            let port_str = rest.strip_prefix(':')?;
            let p = port_str.parse::<u16>().ok()?;
            if p == 0 {
                return None;
            }
            p
        };
        return Some((host.to_string(), port));
    }

    if trimmed.contains(['[', ']']) {
        return None;
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if host.contains(':') || host.is_empty() {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some((host.to_string(), port))
    } else {
        Some((trimmed.to_string(), default_port))
    }
}

fn parse_target_directive(value: &str) -> Result<TargetEndpoint, HttpFileError> {
    let trimmed = value.trim();
    let (raw_scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| HttpFileError::InvalidTarget(trimmed.to_string()))?;
    let scheme = raw_scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return Err(HttpFileError::InvalidTarget(trimmed.to_string())),
    };

    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.contains(['/', '?', '#', '@', '\\'])
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(HttpFileError::InvalidTarget(trimmed.to_string()));
    }

    let (host, port) = parse_host_port(authority, default_port)
        .ok_or_else(|| HttpFileError::InvalidTarget(trimmed.to_string()))?;
    Ok(TargetEndpoint { scheme, host, port })
}

fn target_from_host_header(head_text: &str) -> Option<TargetEndpoint> {
    for raw_line in head_text.split('\n').skip(1) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("host") {
            let trimmed_val = value.trim();
            if trimmed_val.contains(['/', '?', '#', '@', '\\'])
                || trimmed_val.bytes().any(|b| b.is_ascii_whitespace())
            {
                return None;
            }
            let (host, port) = parse_host_port(trimmed_val, 443)?;
            let scheme = if port == 80 { "http" } else { "https" };
            return Some(TargetEndpoint {
                scheme: scheme.to_string(),
                host,
                port,
            });
        }
    }
    None
}

/// Parses a `.http` document, honoring optional leading `# @...` directives.
pub fn parse_http_file(content: &str) -> Result<HttpFileDoc, HttpFileError> {
    let mut target: Option<TargetEndpoint> = None;
    let mut auto_content_length = true;
    let mut body_encoding_base64 = false;

    let mut offset = 0usize;
    while offset < content.len() {
        let remaining = &content[offset..];
        let (raw_line, next_offset) = match remaining.find('\n') {
            Some(pos) => (&remaining[..pos], offset + pos + 1),
            None => (remaining, content.len()),
        };
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();

        if trimmed.is_empty() {
            offset = next_offset;
            continue;
        }

        if let Some(comment) = trimmed.strip_prefix('#') {
            let directive = comment.trim_start();
            if let Some(val) = directive.strip_prefix("@target") {
                if val.is_empty() || val.starts_with(char::is_whitespace) {
                    target = Some(parse_target_directive(val)?);
                }
            } else if let Some(val) = directive.strip_prefix("@auto-content-length") {
                if val.is_empty() || val.starts_with(char::is_whitespace) {
                    let v = val.trim();
                    if v.eq_ignore_ascii_case("true") {
                        auto_content_length = true;
                    } else if v.eq_ignore_ascii_case("false") {
                        auto_content_length = false;
                    } else {
                        return Err(HttpFileError::InvalidAutoContentLength(v.to_string()));
                    }
                }
            } else if let Some(val) = directive.strip_prefix("@body-encoding")
                && (val.is_empty() || val.starts_with(char::is_whitespace))
            {
                let v = val.trim();
                if v.eq_ignore_ascii_case("base64") {
                    body_encoding_base64 = true;
                } else if v.eq_ignore_ascii_case("plain")
                    || v.eq_ignore_ascii_case("utf8")
                    || v.eq_ignore_ascii_case("utf-8")
                {
                    body_encoding_base64 = false;
                } else {
                    return Err(HttpFileError::UnsupportedBodyEncoding(v.to_string()));
                }
            }
            offset = next_offset;
            continue;
        }

        break;
    }

    let rest = &content[offset..];
    if rest.is_empty() {
        return Err(HttpFileError::EmptyRequest);
    }

    let (head_slice, raw_body_slice) = match split_head_and_body(rest.as_bytes()) {
        Some((head_bytes, body_bytes)) => (
            std::str::from_utf8(head_bytes).map_err(|_| HttpFileError::InvalidHeadEncoding)?,
            std::str::from_utf8(body_bytes).map_err(|_| HttpFileError::InvalidHeadEncoding)?,
        ),
        None => (rest.trim_end_matches(['\r', '\n']), ""),
    };

    if head_slice.trim().is_empty() {
        return Err(HttpFileError::EmptyRequest);
    }

    let resolved_target = target
        .or_else(|| target_from_host_header(head_slice))
        .ok_or(HttpFileError::MissingTarget)?;

    let body = if body_encoding_base64 {
        if raw_body_slice.bytes().any(|b| b.is_ascii_whitespace()) {
            let compact: Vec<u8> = raw_body_slice
                .bytes()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            RequestBody::RawBytes(BASE64_STANDARD.decode(compact)?)
        } else {
            RequestBody::RawBytes(BASE64_STANDARD.decode(raw_body_slice.as_bytes())?)
        }
    } else {
        RequestBody::Utf8(raw_body_slice.to_string())
    };

    Ok(HttpFileDoc {
        target: resolved_target,
        auto_content_length,
        head_text: head_slice.to_string(),
        body,
    })
}

/// Serializes an `HttpFileDoc` into a UTF-8 `.http` file representation.
pub fn serialize_http_file(doc: &HttpFileDoc) -> String {
    let head_trimmed = doc.head_text.trim_end_matches(['\r', '\n']);
    let body_est = match &doc.body {
        RequestBody::Utf8(s) => s.len(),
        RequestBody::RawBytes(b) => b.len().div_ceil(3) * 4 + 26,
    };
    let mut out = String::with_capacity(96 + head_trimmed.len() + body_est);

    let needs_brackets = doc.target.host.contains(':') && !doc.target.host.starts_with('[');
    if needs_brackets {
        let _ = writeln!(
            out,
            "# @target {}://[{}]:{}",
            doc.target.scheme, doc.target.host, doc.target.port
        );
    } else {
        let _ = writeln!(
            out,
            "# @target {}://{}:{}",
            doc.target.scheme, doc.target.host, doc.target.port
        );
    }
    let _ = writeln!(out, "# @auto-content-length {}", doc.auto_content_length);

    if matches!(doc.body, RequestBody::RawBytes(_)) {
        out.push_str("# @body-encoding base64\n");
    }

    out.push_str(head_trimmed);
    out.push_str("\n\n");
    match &doc.body {
        RequestBody::Utf8(s) => out.push_str(s),
        RequestBody::RawBytes(bytes) => BASE64_STANDARD.encode_string(bytes, &mut out),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_file_roundtrip_utf8_and_binary_base64() {
        let utf8_doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_string(),
                host: "api.example.com".to_string(),
                port: 8443,
            },
            auto_content_length: false,
            head_text: "POST /v1/login HTTP/1.1\nX-Custom-CaSe: Alpha\nHost: api.example.com\nContent-Type: application/json\nContent-Length: 14".to_string(),
            body: RequestBody::Utf8(r#"{"user":"bob"}"#.to_string()),
        };

        let serialized_utf8 = serialize_http_file(&utf8_doc);
        assert!(serialized_utf8.contains("# @target https://api.example.com:8443"));
        assert!(serialized_utf8.contains("# @auto-content-length false"));
        assert!(!serialized_utf8.contains("# @body-encoding base64"));

        let parsed_utf8 = parse_http_file(&serialized_utf8).expect("parse utf8 .http");
        assert_eq!(parsed_utf8, utf8_doc);
        assert!(parsed_utf8.is_inline_editable());

        let binary_payload = vec![0xFF, 0x00, 0xFE, 0x01];
        let bin_doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_string(),
                host: "upload.example.com".to_string(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "POST /bin HTTP/1.1\nX-Bin: Yes\nHost: upload.example.com".to_string(),
            body: RequestBody::RawBytes(binary_payload.clone()),
        };

        let serialized_bin = serialize_http_file(&bin_doc);
        assert!(std::str::from_utf8(serialized_bin.as_bytes()).is_ok());
        assert!(!serialized_bin.contains('\u{FFFD}'));
        assert!(serialized_bin.contains("# @body-encoding base64"));

        let parsed_bin = parse_http_file(&serialized_bin).expect("parse binary .http");
        assert_eq!(parsed_bin.body, RequestBody::RawBytes(binary_payload.clone()));
        assert_eq!(parsed_bin, bin_doc);
        assert!(!parsed_bin.is_inline_editable());

        let wire = parsed_bin.to_wire_bytes();
        assert!(wire.starts_with(
            b"POST /bin HTTP/1.1\r\nX-Bin: Yes\r\nHost: upload.example.com\r\nContent-Length: 4\r\n\r\n"
        ));
        assert!(wire.ends_with(&binary_payload));

        // When auto_content_length is false, Content-Length stays untouched.
        let manual_wire = parsed_utf8.to_wire_bytes();
        assert!(manual_wire.starts_with(
            b"POST /v1/login HTTP/1.1\r\nX-Custom-CaSe: Alpha\r\nHost: api.example.com\r\nContent-Type: application/json\r\nContent-Length: 14\r\n\r\n"
        ));
        assert!(manual_wire.ends_with(br#"{"user":"bob"}"#));

        // UTF-8 bodies exceeding MAX_INLINE_EDIT_BYTES are not inline-editable.
        let large_doc = HttpFileDoc {
            body: RequestBody::Utf8("a".repeat(MAX_INLINE_EDIT_BYTES + 1)),
            ..utf8_doc
        };
        assert!(!large_doc.is_inline_editable());

        // Host header fallback when # @target is omitted.
        let no_target = "GET /ping HTTP/1.1\r\nHost: fallback.test:9000\r\n\r\n";
        let fallback_doc = parse_http_file(no_target).expect("host fallback");
        assert_eq!(
            fallback_doc.target,
            TargetEndpoint {
                scheme: "https".to_string(),
                host: "fallback.test".to_string(),
                port: 9000,
            }
        );
        assert!(fallback_doc.auto_content_length);
        assert_eq!(fallback_doc.body, RequestBody::Utf8(String::new()));
    }

    #[test]
    fn to_wire_bytes_strips_chunked_only_when_auto_content_length_enabled() {
        let base_head = "POST /upload HTTP/1.1\nX-Custom-CaSe: Keep\nTransfer-Encoding: chunked\nHost: api.example.com";
        let target = TargetEndpoint {
            scheme: "https".to_string(),
            host: "api.example.com".to_string(),
            port: 443,
        };

        let auto_doc = HttpFileDoc {
            target: target.clone(),
            auto_content_length: true,
            head_text: base_head.to_string(),
            body: RequestBody::Utf8("hello".to_string()),
        };
        assert_eq!(
            auto_doc.to_wire_bytes(),
            b"POST /upload HTTP/1.1\r\nX-Custom-CaSe: Keep\r\nHost: api.example.com\r\nContent-Length: 5\r\n\r\nhello"
        );

        let raw_chunked = b"5\r\nhello\r\n0\r\n\r\n".to_vec();
        let manual_doc = HttpFileDoc {
            target,
            auto_content_length: false,
            head_text: base_head.to_string(),
            body: RequestBody::RawBytes(raw_chunked.clone()),
        };
        let mut expected_manual =
            b"POST /upload HTTP/1.1\r\nX-Custom-CaSe: Keep\r\nTransfer-Encoding: chunked\r\nHost: api.example.com\r\n\r\n"
                .to_vec();
        expected_manual.extend_from_slice(&raw_chunked);
        assert_eq!(manual_doc.to_wire_bytes(), expected_manual);
    }

    #[test]
    fn target_directive_rejects_fragments_and_host_port_80_uses_http_scheme() {
        for bad in [
            "# @target https://example.com#frag\nGET / HTTP/1.1\nHost: example.com\n\n",
            "# @target https://example.com:443#section\nGET / HTTP/1.1\nHost: example.com\n\n",
            "# @target https://example.com extra\nGET / HTTP/1.1\nHost: example.com\n\n",
            "# @target https://[not-an-ip]:443\nGET / HTTP/1.1\nHost: example.com\n\n",
        ] {
            assert!(
                matches!(parse_http_file(bad), Err(HttpFileError::InvalidTarget(_))),
                "expected InvalidTarget for {bad:?}"
            );
        }

        let port80 = parse_http_file("GET / HTTP/1.1\r\nHost: foo.test:80\r\n\r\n")
            .expect("host:80 fallback");
        assert_eq!(
            port80.target,
            TargetEndpoint {
                scheme: "http".to_string(),
                host: "foo.test".to_string(),
                port: 80,
            }
        );

        let ipv6_port80 = parse_http_file("GET / HTTP/1.1\r\nHost: [::1]:80\r\n\r\n")
            .expect("ipv6:80 fallback");
        assert_eq!(
            ipv6_port80.target,
            TargetEndpoint {
                scheme: "http".to_string(),
                host: "::1".to_string(),
                port: 80,
            }
        );

        let default_host = parse_http_file("GET / HTTP/1.1\r\nHost: secure.test\r\n\r\n")
            .expect("default host fallback");
        assert_eq!(
            default_host.target,
            TargetEndpoint {
                scheme: "https".to_string(),
                host: "secure.test".to_string(),
                port: 443,
            }
        );
    }
}
