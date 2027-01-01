//! Incremental W3C Server-Sent Events (SSE) parser and stream text aggregator.
//!
//! Follows the HTML Living Standard EventSource parsing algorithm:
//! - Supports `LF`, `CRLF`, and lone `CR` line terminators across arbitrary chunk boundaries
//! - Strips a single leading UTF-8 BOM (`\u{FEFF}`) at stream start
//! - Parses `event:`, `data:`, `id:` (ignoring values containing NUL), `retry:`, and `:comment`
//! - Dispatches events on empty lines when `data:` has been seen (or optionally comment-only beats)
//! - Tracks per-event sequence index and arrival offset (`elapsed_ms`) for live Postman-style UI

use serde_json::Value;

/// Maximum retained raw bytes per SSE event in memory (matches FloatSuite capture caps).
pub const MAX_SSE_EVENT_DATA_BYTES: usize = 2 * 1024 * 1024;
/// Maximum retained SSE events per live/historical view to bound memory on endless streams.
pub const MAX_SSE_EVENTS: usize = 50_000;

/// Returns `true` when an HTTP `Content-Type` header value denotes an SSE stream
/// (`text/event-stream`, with optional parameters such as `; charset=utf-8`).
pub fn is_sse_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let mime = raw.split(';').next().unwrap_or("").trim();
    mime.eq_ignore_ascii_case("text/event-stream")
}

/// Returns `true` when raw HTTP/1.x response wire bytes carry `Content-Type: text/event-stream`.
pub fn is_sse_raw_response(raw_response: &[u8]) -> bool {
    let head_end = raw_response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw_response.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw_response.len().min(64 * 1024));
    let head = String::from_utf8_lossy(&raw_response[..head_end]);
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-type")
        {
            return is_sse_content_type(Some(val));
        }
    }
    false
}

/// A single dispatched Server-Sent Event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// 1-based sequence index within the stream.
    pub seq: usize,
    /// Elapsed milliseconds since request start when this event completed.
    pub elapsed_ms: u64,
    /// Event type (`event:` field, defaulting to `"message"` per W3C spec).
    pub event_type: String,
    /// Optional `id:` value (`None` when never set or explicitly empty).
    pub id: Option<String>,
    /// Optional `retry:` reconnection delay in milliseconds.
    pub retry_ms: Option<u64>,
    /// Joined `data:` payload lines (separated by `\n`).
    pub data: String,
    /// Raw SSE wire lines belonging to this event (including comments if any).
    pub raw_frame: String,
}

impl SseEvent {
    /// Returns `true` when the payload looks like a standard LLM `[DONE]` sentinel.
    pub fn is_done_sentinel(&self) -> bool {
        self.data.trim() == "[DONE]"
    }

    /// Returns a compact single-line preview suitable for virtualized event tables.
    pub fn single_line_preview(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let mut prev_ws = false;
        let mut count = 0usize;
        for ch in self.data.chars() {
            let mapped = if ch == '\r' || ch == '\n' || ch == '\t' {
                ' '
            } else {
                ch
            };
            if mapped == ' ' {
                if prev_ws || out.is_empty() {
                    continue;
                }
                prev_ws = true;
            } else {
                prev_ws = false;
            }
            if count >= max_chars {
                out.push('…');
                break;
            }
            out.push(mapped);
            count += 1;
        }
        out
    }
}

/// Incremental W3C SSE parser accepting arbitrary UTF-8 or raw byte chunks.
#[derive(Debug, Clone, Default)]
pub struct SseParser {
    pending_bytes: Vec<u8>,
    saw_first_chunk: bool,
    pending_cr: bool,
    next_seq: usize,
    last_event_id: Option<String>,
    cur_event_type: Option<String>,
    cur_data: String,
    has_data: bool,
    cur_retry: Option<u64>,
    cur_raw: String,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw bytes from the network and returns all complete SSE events dispatched so far.
    pub fn push_bytes(&mut self, bytes: &[u8], elapsed_ms: u64) -> Vec<SseEvent> {
        if bytes.is_empty() {
            return Vec::new();
        }
        self.pending_bytes.extend_from_slice(bytes);

        // Decode valid UTF-8 prefix, keeping an incomplete trailing multibyte sequence buffered.
        let mut decoded = String::new();
        loop {
            match std::str::from_utf8(&self.pending_bytes) {
                Ok(valid) => {
                    decoded.push_str(valid);
                    self.pending_bytes.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(prefix) = std::str::from_utf8(&self.pending_bytes[..valid_up_to])
                        {
                            decoded.push_str(prefix);
                        }
                        self.pending_bytes.drain(..valid_up_to);
                    }
                    if let Some(error_len) = err.error_len() {
                        decoded.push('\u{FFFD}');
                        self.pending_bytes.drain(..error_len);
                    } else {
                        // Incomplete UTF-8 codepoint at chunk end; wait for more bytes.
                        break;
                    }
                }
            }
        }

        self.push_str(&decoded, elapsed_ms)
    }

    /// Feeds decoded text and returns all complete SSE events dispatched so far.
    pub fn push_str(&mut self, text: &str, elapsed_ms: u64) -> Vec<SseEvent> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut slice = text;
        if !self.saw_first_chunk {
            self.saw_first_chunk = true;
            if let Some(stripped) = slice.strip_prefix('\u{FEFF}') {
                slice = stripped;
            }
        }

        let mut events = Vec::new();
        let mut line_start = 0usize;
        let bytes = slice.as_bytes();
        let mut i = 0usize;

        // If previous chunk ended with '\r' and this chunk starts with '\n', swallow the '\n'.
        if self.pending_cr {
            self.pending_cr = false;
            if bytes.first() == Some(&b'\n') {
                i = 1;
                line_start = 1;
            }
        }

        while i < bytes.len() {
            match bytes[i] {
                b'\n' => {
                    let line = &slice[line_start..i];
                    self.process_complete_line(line, elapsed_ms, &mut events);
                    i += 1;
                    line_start = i;
                }
                b'\r' => {
                    let line = &slice[line_start..i];
                    self.process_complete_line(line, elapsed_ms, &mut events);
                    if i + 1 < bytes.len() {
                        if bytes[i + 1] == b'\n' {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    } else {
                        self.pending_cr = true;
                        i += 1;
                    }
                    line_start = i;
                }
                _ => i += 1,
            }
        }

        if line_start < slice.len() {
            // Buffer incomplete trailing line across chunks.
            self.pending_bytes
                .splice(0..0, slice.as_bytes()[line_start..].iter().copied());
        }

        events
    }

    /// Flushes any trailing buffered line/event when the stream reaches EOF or is stopped.
    pub fn finish(&mut self, elapsed_ms: u64) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.pending_bytes.is_empty() {
            let tail = String::from_utf8_lossy(&self.pending_bytes).into_owned();
            self.pending_bytes.clear();
            let line = tail.trim_end_matches(['\r', '\n']);
            if !line.is_empty() {
                self.process_complete_line(line, elapsed_ms, &mut events);
            }
        }
        if let Some(ev) = self.dispatch_current(elapsed_ms) {
            events.push(ev);
        }
        events
    }

    fn process_complete_line(&mut self, line: &str, elapsed_ms: u64, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if let Some(ev) = self.dispatch_current(elapsed_ms) {
                out.push(ev);
            }
            return;
        }

        if !self.cur_raw.is_empty() {
            self.cur_raw.push('\n');
        }
        if self.cur_raw.len() < MAX_SSE_EVENT_DATA_BYTES {
            self.cur_raw.push_str(line);
        }

        // Comment line (starts with ':') — ignore per spec but retain in raw frame.
        if line.starts_with(':') {
            return;
        }

        let (field, raw_value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };

        match field {
            "event" => {
                self.cur_event_type = Some(raw_value.to_owned());
            }
            "data" => {
                if self.has_data && self.cur_data.len() < MAX_SSE_EVENT_DATA_BYTES {
                    self.cur_data.push('\n');
                }
                if self.cur_data.len() < MAX_SSE_EVENT_DATA_BYTES {
                    let room = MAX_SSE_EVENT_DATA_BYTES - self.cur_data.len();
                    if raw_value.len() <= room {
                        self.cur_data.push_str(raw_value);
                    } else {
                        let mut end = room;
                        while end > 0 && !raw_value.is_char_boundary(end) {
                            end -= 1;
                        }
                        self.cur_data.push_str(&raw_value[..end]);
                    }
                }
                self.has_data = true;
            }
            "id" => {
                if !raw_value.contains('\0') {
                    self.last_event_id = if raw_value.is_empty() {
                        None
                    } else {
                        Some(raw_value.to_owned())
                    };
                }
            }
            "retry" => {
                if !raw_value.is_empty()
                    && raw_value.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(ms) = raw_value.parse::<u64>()
                {
                    self.cur_retry = Some(ms);
                }
            }
            _ => {}
        }
    }

    fn dispatch_current(&mut self, elapsed_ms: u64) -> Option<SseEvent> {
        let had_data = self.has_data;
        let event_type = self
            .cur_event_type
            .take()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "message".to_owned());
        let data = std::mem::take(&mut self.cur_data);
        let retry_ms = self.cur_retry.take();
        let raw_frame = std::mem::take(&mut self.cur_raw);
        self.has_data = false;

        if !had_data {
            return None;
        }

        self.next_seq += 1;
        Some(SseEvent {
            seq: self.next_seq,
            elapsed_ms,
            event_type,
            id: self.last_event_id.clone(),
            retry_ms,
            data,
            raw_frame,
        })
    }
}

/// Parses an entire SSE body payload into discrete events (for History / static inspection).
pub fn parse_sse_events(body: &[u8]) -> Vec<SseEvent> {
    let mut parser = SseParser::new();
    let mut events = parser.push_bytes(body, 0);
    events.extend(parser.finish(0));
    if events.len() > MAX_SSE_EVENTS {
        events.truncate(MAX_SSE_EVENTS);
    }
    events
}

/// Aggregated view extracted from an SSE event stream (especially useful for LLM streaming APIs
/// such as OpenAI Chat Completions / Responses, Anthropic Messages, Gemini SSE, or plain text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseAggregatedText {
    /// Combined assistant/content text extracted from JSON deltas (or plain non-JSON data lines).
    pub content: String,
    /// Optional combined reasoning/thinking delta text (DeepSeek / OpenAI reasoning / Anthropic thinking).
    pub reasoning: String,
    /// Number of events that contributed structured JSON deltas.
    pub delta_events: usize,
}

/// Extracts human-readable aggregated text & reasoning from a slice of [`SseEvent`]s.
pub fn aggregate_sse_text(events: &[SseEvent]) -> SseAggregatedText {
    let mut out = SseAggregatedText::default();
    let mut saw_structured_delta = false;
    let mut plain_fallback = String::new();

    for ev in events {
        let trimmed = ev.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let mut matched = false;

            // OpenAI Chat Completions: choices[0].delta.{content, reasoning_content, reasoning}
            if let Some(choices) = val.get("choices").and_then(Value::as_array) {
                for ch in choices {
                    if let Some(delta) = ch.get("delta") {
                        if let Some(r) = delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning"))
                            .and_then(Value::as_str)
                        {
                            out.reasoning.push_str(r);
                            matched = true;
                        }
                        if let Some(c) = delta.get("content").and_then(Value::as_str) {
                            out.content.push_str(c);
                            matched = true;
                        }
                    } else if let Some(text) = ch.get("text").and_then(Value::as_str) {
                        out.content.push_str(text);
                        matched = true;
                    }
                }
            }

            // Anthropic Messages SSE: delta.{text, thinking}
            if !matched && let Some(delta) = val.get("delta") {
                if let Some(thinking) = delta.get("thinking").and_then(Value::as_str) {
                    out.reasoning.push_str(thinking);
                    matched = true;
                }
                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                    out.content.push_str(text);
                    matched = true;
                }
                // OpenAI Responses API: type == "response.output_text.delta", delta: "..."
                if let Some(s) = delta.as_str() {
                    let ev_kind = val.get("type").and_then(Value::as_str).unwrap_or("");
                    if ev_kind.contains("reasoning") || ev_kind.contains("thinking") {
                        out.reasoning.push_str(s);
                    } else {
                        out.content.push_str(s);
                    }
                    matched = true;
                }
            }

            // Gemini SSE: candidates[0].content.parts[*].text
            if !matched
                && let Some(parts) = val
                    .get("candidates")
                    .and_then(Value::as_array)
                    .and_then(|c| c.first())
                    .and_then(|c| c.get("content"))
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if part.get("thought").and_then(Value::as_bool) == Some(true) {
                            out.reasoning.push_str(text);
                        } else {
                            out.content.push_str(text);
                        }
                        matched = true;
                    }
                }
            }

            if matched {
                saw_structured_delta = true;
                out.delta_events += 1;
            }
        } else {
            if !plain_fallback.is_empty() {
                plain_fallback.push('\n');
            }
            plain_fallback.push_str(&ev.data);
        }
    }

    if !saw_structured_delta && !plain_fallback.is_empty() {
        out.content = plain_fallback;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sse_content_type_case_insensitively() {
        assert!(is_sse_content_type(Some("text/event-stream")));
        assert!(is_sse_content_type(Some(
            "TEXT/EVENT-STREAM; charset=utf-8"
        )));
        assert!(!is_sse_content_type(Some("application/json")));
        assert!(!is_sse_content_type(None));
    }

    #[test]
    fn parses_chunked_multiline_utf8_and_crlf_sse_events() {
        let mut parser = SseParser::new();
        let full = "\u{FEFF}: keepalive\r\nevent: update\r\nid: 42\r\nretry: 3000\r\ndata: 你好\r\ndata: 世界\r\n\r\ndata: second\n\n";
        let bytes = full.as_bytes();
        // Feed 3 bytes at a time so UTF-8 codepoints and CRLF split across chunk boundaries.
        let mut events = Vec::new();
        let mut t = 10u64;
        for chunk in bytes.chunks(3) {
            events.extend(parser.push_bytes(chunk, t));
            t += 5;
        }
        events.extend(parser.finish(t));

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[0].event_type, "update");
        assert_eq!(events[0].id.as_deref(), Some("42"));
        assert_eq!(events[0].retry_ms, Some(3000));
        assert_eq!(events[0].data, "你好\n世界");

        assert_eq!(events[1].seq, 2);
        assert_eq!(events[1].event_type, "message");
        assert_eq!(events[1].id.as_deref(), Some("42")); // last event ID persists per W3C spec
        assert_eq!(events[1].data, "second");
    }

    #[test]
    fn aggregates_openai_and_anthropic_streaming_deltas() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考中\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" World\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let events = parse_sse_events(body.as_bytes());
        assert_eq!(events.len(), 4);
        assert!(events[3].is_done_sentinel());

        let agg = aggregate_sse_text(&events);
        assert_eq!(agg.reasoning, "思考中");
        assert_eq!(agg.content, "Hello World");
        assert_eq!(agg.delta_events, 3);
    }

    #[test]
    fn aggregates_plain_non_json_sse_data() {
        let body = "data: line 1\n\ndata: line 2\n\n";
        let events = parse_sse_events(body.as_bytes());
        let agg = aggregate_sse_text(&events);
        assert_eq!(agg.content, "line 1\nline 2");
        assert_eq!(agg.delta_events, 0);
    }
}
