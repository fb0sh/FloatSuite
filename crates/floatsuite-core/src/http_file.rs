//! Plain-text `.http` file parser and serializer with lossless binary body support.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use thiserror::Error;

use crate::http_wire::{
    MAX_INLINE_EDIT_BYTES, RequestBody, TargetEndpoint, WireError, apply_auto_content_length,
    parse_raw_head_bytes,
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

fn normalize_head_crlf(head: &str) -> String {
    head.trim_end_matches(['\r', '\n'])
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn format_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn parse_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(after_open) = trimmed.strip_prefix('[') {
        let (host, rest) = after_open.split_once(']')?;
        if host.is_empty() {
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
    if authority.contains('/') || authority.contains('?') || authority.contains('@') {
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
            let (host, port) = parse_host_port(value, 443)?;
            return Some(TargetEndpoint {
                scheme: "https".to_string(),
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

    let (head_text, raw_body) = match parse_raw_head_bytes(rest.as_bytes()) {
        Ok((head_bytes, body_bytes)) => (
            String::from_utf8(head_bytes).map_err(|_| HttpFileError::InvalidHeadEncoding)?,
            String::from_utf8(body_bytes).map_err(|_| HttpFileError::InvalidHeadEncoding)?,
        ),
        Err(WireError::MissingHeaderTerminator) => {
            (rest.trim_end_matches(['\r', '\n']).to_string(), String::new())
        }
        Err(_) => return Err(HttpFileError::EmptyRequest),
    };

    if head_text.trim().is_empty() {
        return Err(HttpFileError::EmptyRequest);
    }

    let resolved_target = target
        .or_else(|| target_from_host_header(&head_text))
        .ok_or(HttpFileError::MissingTarget)?;

    let body = if body_encoding_base64 {
        let compact: String = raw_body
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        RequestBody::RawBytes(BASE64_STANDARD.decode(compact)?)
    } else {
        RequestBody::Utf8(raw_body)
    };

    Ok(HttpFileDoc {
        target: resolved_target,
        auto_content_length,
        head_text,
        body,
    })
}

/// Serializes an `HttpFileDoc` into a UTF-8 `.http` file representation.
pub fn serialize_http_file(doc: &HttpFileDoc) -> String {
    let host_fmt = format_host_for_url(&doc.target.host);
    let mut out = String::new();
    out.push_str(&format!(
        "# @target {}://{}:{}\n",
        doc.target.scheme, host_fmt, doc.target.port
    ));
    out.push_str(&format!(
        "# @auto-content-length {}\n",
        doc.auto_content_length
    ));

    let body_text = match &doc.body {
        RequestBody::Utf8(s) => s.clone(),
        RequestBody::RawBytes(bytes) => {
            out.push_str("# @body-encoding base64\n");
            BASE64_STANDARD.encode(bytes)
        }
    };

    out.push_str(doc.head_text.trim_end_matches(['\r', '\n']));
    out.push_str("\n\n");
    out.push_str(&body_text);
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
}
