//! Plain-text `.ws` WebSocket Repeater file parser and serializer (file-first IDE model).
//!
//! Example `.floatsuite/requests/chat.ws`:
//! ```text
//! # @target wss://echo.example.com:443
//! # @message {"op":"subscribe","room":"general"}
//! # @message-hex 010203ff
//! GET /ws/chat HTTP/1.1
//! Host: echo.example.com
//! Origin: https://echo.example.com
//! Upgrade: websocket
//! Connection: Upgrade
//! Sec-WebSocket-Version: 13
//! ```

use std::fmt::Write as _;

use thiserror::Error;

use crate::http_wire::TargetEndpoint;

/// A reusable message preset stored inside a `.ws` file via `# @message` / `# @message-hex`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsSavedMessage {
    pub is_binary: bool,
    pub payload: String,
}

/// Structured document stored in a workspace `.ws` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFileDoc {
    pub target: TargetEndpoint,
    /// Editable HTTP/1.1 WebSocket Upgrade request head (LF-normalized).
    pub head_text: String,
    /// Optional saved message templates for quick one-click re-sending.
    pub saved_messages: Vec<WsSavedMessage>,
}

/// Errors returned while parsing a `.ws` document.
#[derive(Debug, Error)]
pub enum WsFileError {
    #[error("empty .ws WebSocket document")]
    EmptyDocument,
    #[error("invalid @target directive: {0}")]
    InvalidTarget(String),
    #[error("missing target endpoint and Host header")]
    MissingTarget,
}

/// Builds a clean starter `.ws` document for new WebSocket Repeater tabs.
pub fn default_ws_file_doc() -> WsFileDoc {
    WsFileDoc {
        target: TargetEndpoint {
            scheme: "wss".to_owned(),
            host: "echo.websocket.events".to_owned(),
            port: 443,
        },
        head_text: concat!(
            "GET / HTTP/1.1\n",
            "Host: echo.websocket.events\n",
            "Upgrade: websocket\n",
            "Connection: Upgrade\n",
            "Sec-WebSocket-Version: 13\n",
            "Origin: https://echo.websocket.events"
        )
        .to_owned(),
        saved_messages: vec![WsSavedMessage {
            is_binary: false,
            payload: r#"{"type":"ping"}"#.to_owned(),
        }],
    }
}

/// Converts a captured HTTP/HTTPS WebSocket Upgrade exchange into a ready-to-connect `.ws` doc.
pub fn ws_doc_from_upgrade_exchange(
    scheme: &str,
    host: &str,
    port: u16,
    raw_request_head: &[u8],
    initial_message: Option<WsSavedMessage>,
) -> WsFileDoc {
    let ws_scheme = if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss") {
        "wss".to_owned()
    } else {
        "ws".to_owned()
    };
    let head_raw = String::from_utf8_lossy(raw_request_head);
    // Strip stale Sec-WebSocket-Key / Sec-WebSocket-Extensions so reconnect generates fresh keys.
    let mut kept = Vec::new();
    for (idx, line) in head_raw.replace("\r\n", "\n").lines().enumerate() {
        if line.is_empty() && idx > 0 {
            break;
        }
        if idx > 0
            && let Some((name, _)) = line.split_once(':')
            && (name.trim().eq_ignore_ascii_case("sec-websocket-key")
                || name.trim().eq_ignore_ascii_case("sec-websocket-extensions"))
        {
            continue;
        }
        kept.push(line.to_owned());
    }
    let head_text = if kept.is_empty() {
        format!(
            "GET / HTTP/1.1\nHost: {host}\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Version: 13"
        )
    } else {
        kept.join("\n")
    };
    WsFileDoc {
        target: TargetEndpoint {
            scheme: ws_scheme,
            host: host.to_owned(),
            port,
        },
        head_text,
        saved_messages: initial_message.into_iter().collect(),
    }
}

fn parse_ws_target_directive(value: &str) -> Result<TargetEndpoint, WsFileError> {
    let trimmed = value.trim();
    let (raw_scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| WsFileError::InvalidTarget(trimmed.to_owned()))?;
    let scheme = match raw_scheme.to_ascii_lowercase().as_str() {
        "wss" | "https" => "wss".to_owned(),
        "ws" | "http" => "ws".to_owned(),
        _ => return Err(WsFileError::InvalidTarget(trimmed.to_owned())),
    };
    let default_port = if scheme == "wss" { 443 } else { 80 };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@', '\\'])
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(WsFileError::InvalidTarget(trimmed.to_owned()));
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let (h, tail) = after_open
            .split_once(']')
            .ok_or_else(|| WsFileError::InvalidTarget(trimmed.to_owned()))?;
        let p = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0)
                .ok_or_else(|| WsFileError::InvalidTarget(trimmed.to_owned()))?
        };
        (h.to_owned(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| WsFileError::InvalidTarget(trimmed.to_owned()))?;
        (h.to_owned(), p)
    } else {
        (authority.to_owned(), default_port)
    };
    Ok(TargetEndpoint { scheme, host, port })
}

fn target_from_host_header(head_text: &str) -> Option<TargetEndpoint> {
    for line in head_text.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("host")
        {
            let auth = val.trim();
            if auth.is_empty() {
                continue;
            }
            if let Ok(ep) = parse_ws_target_directive(&format!("wss://{auth}")) {
                return Some(ep);
            }
        }
    }
    None
}

fn escape_directive_payload(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_directive_payload(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn strip_directive_keyword<'a>(directive: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = directive.strip_prefix(keyword)?;
    if rest.is_empty() || rest.starts_with([' ', '\t']) {
        Some(rest)
    } else {
        None
    }
}

/// Parses a plain-text `.ws` file into a [`WsFileDoc`].
pub fn parse_ws_file(content: &str) -> Result<WsFileDoc, WsFileError> {
    let normalized = content.replace("\r\n", "\n");
    let mut target: Option<TargetEndpoint> = None;
    let mut saved_messages = Vec::new();
    let mut head_lines = Vec::new();
    let mut in_head = false;

    for line in normalized.lines() {
        if !in_head {
            let trimmed_start = line.trim_start();
            if trimmed_start.is_empty() {
                continue;
            }
            if let Some(comment) = trimmed_start.strip_prefix('#') {
                let directive = comment.trim_start();
                if let Some(val) = strip_directive_keyword(directive, "@target") {
                    target = Some(parse_ws_target_directive(val)?);
                    continue;
                }
                if let Some(val) = strip_directive_keyword(directive, "@message-hex") {
                    saved_messages.push(WsSavedMessage {
                        is_binary: true,
                        payload: val.trim().to_owned(),
                    });
                    continue;
                }
                if let Some(val) = strip_directive_keyword(directive, "@message") {
                    let raw = val
                        .strip_prefix(' ')
                        .or_else(|| val.strip_prefix('\t'))
                        .unwrap_or(val);
                    saved_messages.push(WsSavedMessage {
                        is_binary: false,
                        payload: unescape_directive_payload(raw),
                    });
                    continue;
                }
                continue;
            }
            in_head = true;
        }
        if line.is_empty() {
            break;
        }
        head_lines.push(line);
    }

    if head_lines.is_empty() {
        return Err(WsFileError::EmptyDocument);
    }

    let head_text = head_lines.join("\n");
    let resolved_target = target
        .or_else(|| target_from_host_header(&head_text))
        .ok_or(WsFileError::MissingTarget)?;

    Ok(WsFileDoc {
        target: resolved_target,
        head_text,
        saved_messages,
    })
}

/// Serializes a [`WsFileDoc`] to clean, Git-friendly plain text.
pub fn serialize_ws_file(doc: &WsFileDoc) -> String {
    let mut out = String::new();
    let host_fmt = if doc.target.host.contains(':') && !doc.target.host.starts_with('[') {
        format!("[{}]", doc.target.host)
    } else {
        doc.target.host.clone()
    };
    let _ = writeln!(
        out,
        "# @target {}://{}:{}",
        doc.target.scheme, host_fmt, doc.target.port
    );
    for msg in &doc.saved_messages {
        if msg.is_binary {
            let _ = writeln!(out, "# @message-hex {}", msg.payload.trim());
        } else {
            let _ = writeln!(out, "# @message {}", escape_directive_payload(&msg.payload));
        }
    }
    let clean_head = doc.head_text.replace("\r\n", "\n");
    out.push_str(clean_head.trim_end_matches('\n'));
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_ws_file_with_target_headers_and_messages() {
        let doc = WsFileDoc {
            target: TargetEndpoint {
                scheme: "wss".to_owned(),
                host: "realtime.example.com".to_owned(),
                port: 8443,
            },
            head_text: "GET /ws/v1?token=abc HTTP/1.1\nHost: realtime.example.com:8443\nOrigin: https://realtime.example.com\nCookie: sid=xyz".to_owned(),
            saved_messages: vec![
                WsSavedMessage {
                    is_binary: false,
                    payload: "{\"op\":\"sub\"}\nline2".to_owned(),
                },
                WsSavedMessage {
                    is_binary: true,
                    payload: "deadbeef".to_owned(),
                },
            ],
        };
        let serialized = serialize_ws_file(&doc);
        let parsed = parse_ws_file(&serialized).expect("parse serialized .ws");
        assert_eq!(parsed, doc);
    }

    #[test]
    fn builds_ws_doc_from_upgrade_exchange_stripping_stale_key_and_extensions() {
        let raw = b"GET /socket HTTP/1.1\r\nHost: app.test\r\nSec-WebSocket-Key: oldkey==\r\nSec-WebSocket-Extensions: permessage-deflate\r\nCookie: a=1\r\n\r\n";
        let doc = ws_doc_from_upgrade_exchange("https", "app.test", 443, raw, None);
        assert_eq!(doc.target.scheme, "wss");
        assert!(doc.head_text.contains("Cookie: a=1"));
        assert!(!doc.head_text.contains("oldkey=="));
        assert!(!doc.head_text.contains("permessage-deflate"));
    }

    #[test]
    fn parse_ws_file_preserves_trailing_whitespace_and_avoids_directive_prefix_collisions() {
        let raw = concat!(
            "# @target wss://ws.example.com:443\n",
            "# @target-note ignored comment\n",
            "# @message-foo not a saved message\n",
            "# @message-hex2 not a binary message\n",
            "# @message trailing spaces   \n",
            "# @message  leading and trailing  \n",
            "GET /live HTTP/1.1\n",
            "Host: ws.example.com\n",
        );
        let parsed = parse_ws_file(raw).expect("parse .ws");
        assert_eq!(parsed.saved_messages.len(), 2);
        assert_eq!(parsed.saved_messages[0].payload, "trailing spaces   ");
        assert_eq!(parsed.saved_messages[1].payload, " leading and trailing  ");

        // Round-trip preserves trailing & leading spaces identically.
        let roundtripped = parse_ws_file(&serialize_ws_file(&parsed)).expect("roundtrip");
        assert_eq!(roundtripped, parsed);
    }
}
