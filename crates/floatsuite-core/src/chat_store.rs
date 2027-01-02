//! File-first JSONL AI chat conversation storage (`.floatsuite/chat/*.chat`).
//!
//! Each `.chat` file is newline-delimited JSON (JSONL):
//! - Line 1: `{"type":"meta","v":1,"id":"...","title":"...","created_at":...,"updated_at":...}`
//! - Line 2+: `{"type":"message","role":"user"|"assistant","content":"...",...}`
//!
//! Benefits:
//! - Human/Git/grep-friendly and naturally indexed line-by-line by the workspace search engine.
//! - Filename directly reflects the conversation title (e.g. `写一个简单的 框架主动识别插件.chat`).

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

static NEXT_CHAT_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_CHAT_TS_MS: AtomicI64 = AtomicI64::new(0);

/// File extension used for FloatSuite AI chat conversation files.
pub const CHAT_FILE_EXT: &str = "chat";

/// Metadata summary for one persisted AI assistant conversation session (`.floatsuite/chat/*.chat`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSessionSummary {
    pub id: i64,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: u64,
}

/// Serializable image attachment stored inside `.chat` message lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAiImage {
    pub id: u64,
    pub label: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: usize,
    pub data_url: String,
}

/// Serializable tool-call step stored inside `.chat` message lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAiToolCall {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub output_preview: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_detail: String,
    pub ok: bool,
    pub done: bool,
}

/// Persisted AI chat message payload hydrated into UI state from `.chat` JSONL files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedAiMessage {
    pub role: String,
    pub content: String,
    pub reasoning: String,
    pub thinking_secs: Option<f32>,
    pub context_label: Option<String>,
    pub wire_content: String,
    #[serde(default)]
    pub images: Vec<PersistedAiImage>,
    #[serde(default)]
    pub tool_calls: Vec<PersistedAiToolCall>,
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub compacted_count: usize,
    #[serde(default)]
    pub compact_tokens_before: u64,
    #[serde(default)]
    pub compact_tokens_after: u64,
    #[serde(default)]
    pub compact_auto: bool,
    #[serde(default)]
    pub created_at: Option<i64>,
}

/// Header metadata written on line 1 of a `.chat` JSONL file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFileMeta {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Single message or compaction checkpoint line stored in a `.chat` JSONL file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatFileMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_secs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_label: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wire_content: String,
    #[serde(default = "default_empty_json_array", skip_serializing_if = "is_empty_json_array")]
    pub images_json: String,
    #[serde(default = "default_empty_json_array", skip_serializing_if = "is_empty_json_array")]
    pub tools_json: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub interrupted: bool,
    /// Number of earlier user/assistant messages summarized by a `role == "compact"` checkpoint.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub compacted_count: usize,
    /// Estimated token count of the compacted span prior to compaction (Pi `tokensBefore`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub compact_tokens_before: u64,
    /// Estimated token count of the generated summary after compaction.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub compact_tokens_after: u64,
    /// Whether this compaction checkpoint was triggered automatically.
    #[serde(default, skip_serializing_if = "is_false")]
    pub compact_auto: bool,
    /// Optional creation timestamp (UNIX ms) for a `role == "compact"` checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

fn default_empty_json_array() -> String {
    "[]".to_owned()
}

fn is_empty_json_array(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || t == "[]"
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Full parsed `.chat` conversation document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatFileDocument {
    pub meta: ChatFileMeta,
    pub messages: Vec<ChatFileMessage>,
}

/// Result of reading a `.chat` JSONL file, including the count of unparseable lines so callers
/// can warn the user or avoid destructively overwriting corrupted transcripts.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatFileReadResult {
    pub doc: ChatFileDocument,
    pub corrupt_lines: usize,
}

/// Lightweight summary of one `.chat` file for sidebar/history listing (parsed without
/// allocating message bodies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFileSummary {
    pub path: PathBuf,
    pub id: String,
    pub title: String,
    pub message_count: usize,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize)]
struct MetaLineOut<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    v: u8,
    #[serde(flatten)]
    meta: &'a ChatFileMeta,
}

#[derive(Serialize)]
struct MessageLineOut<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    msg: &'a ChatFileMessage,
}

#[derive(Serialize)]
struct CompactLineOut<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    summary: &'a str,
    compacted_count: usize,
    #[serde(skip_serializing_if = "is_zero_u64")]
    tokens_before: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    tokens_after: u64,
    #[serde(skip_serializing_if = "is_false")]
    auto: bool,
    created_at: i64,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ChatJsonlLine {
    Meta {
        #[serde(default)]
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        created_at: i64,
        #[serde(default)]
        updated_at: i64,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
    },
    Message(ChatFileMessage),
    Compact {
        #[serde(default)]
        summary: String,
        #[serde(default)]
        compacted_count: usize,
        #[serde(default)]
        tokens_before: u64,
        #[serde(default)]
        tokens_after: u64,
        #[serde(default)]
        auto: bool,
        #[serde(default)]
        created_at: i64,
    },
}

/// Returns a strictly monotonic UNIX timestamp in milliseconds so rapid consecutive saves
/// always sort newest-first deterministically.
pub fn now_unix_secs() -> i64 {
    let raw = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut prev = LAST_CHAT_TS_MS.load(Ordering::Relaxed);
    loop {
        let next = raw.max(prev.saturating_add(1));
        match LAST_CHAT_TS_MS.compare_exchange_weak(
            prev,
            next,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(cur) => prev = cur,
        }
    }
}

/// Generates a unique chat ID string.
pub fn new_chat_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_CHAT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("chat-{nanos:x}-{seq:x}")
}

/// Returns `true` when `path` has a `.chat` extension (case-insensitive).
pub fn is_chat_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(CHAT_FILE_EXT))
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem).trim();
    if base.eq_ignore_ascii_case("CON")
        || base.eq_ignore_ascii_case("PRN")
        || base.eq_ignore_ascii_case("AUX")
        || base.eq_ignore_ascii_case("NUL")
    {
        return true;
    }
    if base.len() == 4 && base.is_ascii() {
        let prefix = &base[..3];
        let last = base.as_bytes()[3];
        if (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
            && (b'1'..=b'9').contains(&last)
        {
            return true;
        }
    }
    false
}

/// Sanitizes a conversation title into a readable, cross-platform-safe filename stem
/// (without the `.chat` suffix), preserving Chinese/Unicode characters and spaces while
/// escaping Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`).
pub fn sanitize_chat_filename(title: &str) -> String {
    let mut out = String::with_capacity(title.len().min(96));
    let mut last_was_space = false;
    for ch in title.trim().chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }
        out.push(ch);
        last_was_space = false;
        if out.chars().count() >= 60 {
            break;
        }
    }
    let trimmed = out.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "新对话".to_owned()
    } else if is_windows_reserved_stem(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Computes a unique `<chat_dir>/<sanitized_title>.chat` path, keeping `self_path` if it
/// already matches the desired path and deduplicating collisions with ` (2)`, ` (3)`, ...
pub fn unique_chat_path(chat_dir: &Path, title: &str, self_path: Option<&Path>) -> PathBuf {
    let stem = sanitize_chat_filename(title);
    let candidate = chat_dir.join(format!("{stem}.{CHAT_FILE_EXT}"));
    if self_path.is_some_and(|p| p == candidate) || !candidate.exists() {
        return candidate;
    }
    for n in 2..=9999 {
        let next = chat_dir.join(format!("{stem} ({n}).{CHAT_FILE_EXT}"));
        if self_path.is_some_and(|p| p == next) || !next.exists() {
            return next;
        }
    }
    chat_dir.join(format!("{stem}-{}.{CHAT_FILE_EXT}", new_chat_id()))
}

/// Derives a fallback display title from a `.chat` file's filename stem.
pub fn title_from_chat_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("新对话")
        .to_owned()
}

/// Reads and parses a `.chat` JSONL file into a [`ChatFileDocument`].
pub fn read_chat_file(path: &Path) -> Result<ChatFileDocument, String> {
    Ok(read_chat_file_checked(path)?.doc)
}

/// Reads and parses a `.chat` JSONL file while also tracking how many non-empty lines failed to
/// parse (`corrupt_lines`), so callers never silently drop or overwrite corrupted transcripts.
pub fn read_chat_file_checked(path: &Path) -> Result<ChatFileReadResult, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("读取对话文件失败: {e}"))?;
    let mut meta: Option<ChatFileMeta> = None;
    let mut messages = Vec::new();
    let mut corrupt_lines = 0usize;
    let fallback_title = title_from_chat_path(path);

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<ChatJsonlLine>(trimmed) {
            Ok(ChatJsonlLine::Meta {
                id,
                title,
                created_at,
                updated_at,
                model,
                reasoning_effort,
            }) => {
                meta = Some(ChatFileMeta {
                    id: if id.is_empty() { new_chat_id() } else { id },
                    title: if title.trim().is_empty() {
                        fallback_title.clone()
                    } else {
                        title
                    },
                    created_at,
                    updated_at,
                    model,
                    reasoning_effort,
                });
            }
            Ok(ChatJsonlLine::Message(m)) => messages.push(m),
            Ok(ChatJsonlLine::Compact {
                summary,
                compacted_count,
                tokens_before,
                tokens_after,
                auto,
                created_at,
            }) => messages.push(ChatFileMessage {
                role: "compact".to_owned(),
                content: summary,
                reasoning: String::new(),
                thinking_secs: None,
                context_label: None,
                wire_content: String::new(),
                images_json: "[]".to_owned(),
                tools_json: "[]".to_owned(),
                interrupted: false,
                compacted_count,
                compact_tokens_before: tokens_before,
                compact_tokens_after: tokens_after,
                compact_auto: auto,
                created_at: (created_at > 0).then_some(created_at),
            }),
            Err(_) => {
                corrupt_lines += 1;
            }
        }
    }

    let now = file_mtime_secs(path).unwrap_or_else(now_unix_secs);
    let mut meta = meta.unwrap_or_else(|| ChatFileMeta {
        id: new_chat_id(),
        title: fallback_title.clone(),
        created_at: now,
        updated_at: now,
        model: None,
        reasoning_effort: None,
    });
    // Keep title synced with filename stem when the user renamed the `.chat` file in sidebar.
    if !fallback_title.is_empty() && meta.title != fallback_title {
        let sanitized_meta = sanitize_chat_filename(&meta.title);
        if fallback_title != sanitized_meta
            && !fallback_title.starts_with(&format!("{sanitized_meta} ("))
        {
            meta.title = fallback_title;
        }
    }
    Ok(ChatFileReadResult {
        doc: ChatFileDocument { meta, messages },
        corrupt_lines,
    })
}

#[derive(Deserialize)]
struct MetaOnlyLine {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    updated_at: i64,
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let mut pos = 0usize;
    let limit = haystack.len() - needle.len();
    while pos <= limit {
        let Some(rel) = haystack[pos..=limit].iter().position(|&b| b == first) else {
            return false;
        };
        let start = pos + rel;
        if &haystack[start..start + needle.len()] == needle {
            return true;
        }
        pos = start + 1;
    }
    false
}

/// Fast summary reader for sidebar / history listing: streams lines into a single reusable
/// `Vec<u8>` buffer (`read_until(b'\n', &mut buf)`), parses only the metadata line, and counts
/// message lines without allocating per-line `String`s or full message payloads.
pub fn read_chat_summary(path: &Path) -> Result<ChatFileSummary, String> {
    let file = fs::File::open(path).map_err(|e| format!("打开对话文件失败: {e}"))?;
    let mtime = file
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(now_unix_secs);
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let fallback_title = title_from_chat_path(path);

    let mut id = String::new();
    let mut title = fallback_title.clone();
    let mut created_at = mtime;
    let mut updated_at = mtime;
    let mut message_count = 0usize;
    let mut buf = Vec::with_capacity(4096);

    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = buf.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if id.is_empty()
            && !trimmed.starts_with(b"{\"type\":\"message\"")
            && contains_bytes(trimmed, b"\"meta\"")
            && let Ok(meta) = serde_json::from_slice::<MetaOnlyLine>(trimmed)
            && meta.kind == "meta"
        {
            id = meta.id;
            if !meta.title.trim().is_empty() {
                title = meta.title;
            }
            if meta.created_at > 0 {
                created_at = meta.created_at;
            }
            if meta.updated_at > 0 {
                updated_at = meta.updated_at;
            }
            continue;
        }
        if trimmed.starts_with(b"{\"type\":\"message\"")
            || contains_bytes(trimmed, b"\"type\":\"message\"")
        {
            message_count += 1;
        }
    }

    if !fallback_title.is_empty() && title != fallback_title {
        let sanitized = sanitize_chat_filename(&title);
        if fallback_title != sanitized && !fallback_title.starts_with(&format!("{sanitized} (")) {
            title = fallback_title;
        }
    }
    if id.is_empty() {
        id = path.to_string_lossy().into_owned();
    }

    Ok(ChatFileSummary {
        path: path.to_path_buf(),
        id,
        title,
        message_count,
        created_at,
        updated_at,
    })
}

fn serialize_chat_document(doc: &ChatFileDocument) -> Result<String, String> {
    let mut out = String::with_capacity(256 + doc.messages.len() * 256);
    let meta_line = serde_json::to_string(&MetaLineOut {
        kind: "meta",
        v: 1,
        meta: &doc.meta,
    })
    .map_err(|e| format!("序列化对话元数据失败: {e}"))?;
    out.push_str(&meta_line);
    out.push('\n');

    for msg in &doc.messages {
        let line = if msg.role.eq_ignore_ascii_case("compact") {
            serde_json::to_string(&CompactLineOut {
                kind: "compact",
                summary: &msg.content,
                compacted_count: msg.compacted_count,
                tokens_before: msg.compact_tokens_before,
                tokens_after: msg.compact_tokens_after,
                auto: msg.compact_auto,
                created_at: msg.created_at.unwrap_or_else(now_unix_secs),
            })
            .map_err(|e| format!("序列化上下文压缩记录失败: {e}"))?
        } else {
            serde_json::to_string(&MessageLineOut {
                kind: "message",
                msg,
            })
            .map_err(|e| format!("序列化对话消息失败: {e}"))?
        };
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

/// Atomically creates and writes a brand-new unique `<chat_dir>/<sanitized_title>.chat` file
/// using `OpenOptions::create_new(true)` so concurrent saves can never TOCTOU-clobber an
/// existing conversation file.
pub fn create_unique_chat_file(
    chat_dir: &Path,
    title: &str,
    doc: &ChatFileDocument,
) -> Result<PathBuf, String> {
    fs::create_dir_all(chat_dir).map_err(|e| format!("创建 chat 目录失败: {e}"))?;
    let out = serialize_chat_document(doc)?;
    let stem = sanitize_chat_filename(title);

    for n in 1u32..=9999 {
        let candidate = if n == 1 {
            chat_dir.join(format!("{stem}.{CHAT_FILE_EXT}"))
        } else {
            chat_dir.join(format!("{stem} ({n}).{CHAT_FILE_EXT}"))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(out.as_bytes()) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(format!("写入对话文件失败: {err}"));
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建对话文件失败: {e}")),
        }
    }

    let fallback = chat_dir.join(format!("{stem}-{}.{CHAT_FILE_EXT}", new_chat_id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&fallback)
        .map_err(|e| format!("创建对话文件失败: {e}"))?;
    if let Err(err) = file.write_all(out.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&fallback);
        return Err(format!("写入对话文件失败: {err}"));
    }
    Ok(fallback)
}

/// Atomically writes `doc` as JSONL to `path` (creating parent dirs when needed).
pub fn write_chat_file(path: &Path, doc: &ChatFileDocument) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建 chat 目录失败: {e}"))?;
    }
    let out = serialize_chat_document(doc)?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("chat");
    let seq = NEXT_CHAT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{name}.floatsuite-tmp-{}-{seq:x}",
        std::process::id(),
    ));
    if fs::write(&tmp, out.as_bytes()).is_ok() {
        if fs::rename(&tmp, path).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(&tmp);
    }
    fs::write(path, out.as_bytes()).map_err(|e| format!("写入对话文件失败: {e}"))
}

/// Lists all `.chat` files in `chat_dir` sorted by `updated_at` descending.
pub fn list_chat_files(chat_dir: &Path) -> Vec<ChatFileSummary> {
    let Ok(entries) = fs::read_dir(chat_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let p = entry.path();
        if p.is_file()
            && is_chat_file(&p)
            && let Ok(summary) = read_chat_summary(&p)
        {
            out.push(summary);
        }
    }
    out.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.title.cmp(&b.title))
    });
    out
}

fn file_mtime_secs(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_chat_roundtrip_and_sanitization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_dir = dir.path().join("chat");
        fs::create_dir_all(&chat_dir).expect("mkdir");

        assert_eq!(
            sanitize_chat_filename("写一个简单的 / 框架:主动识别*插件?"),
            "写一个简单的 框架 主动识别 插件"
        );

        let p1 = unique_chat_path(&chat_dir, "请探测是什么框架", None);
        assert_eq!(
            p1.file_name().and_then(|s| s.to_str()),
            Some("请探测是什么框架.chat")
        );

        let doc = ChatFileDocument {
            meta: ChatFileMeta {
                id: "chat-1".to_owned(),
                title: "请探测是什么框架".to_owned(),
                created_at: 100,
                updated_at: 200,
                model: Some("deepseek-chat".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            },
            messages: vec![
                ChatFileMessage {
                    role: "user".to_owned(),
                    content: "探测一下 10.66.66.2".to_owned(),
                    reasoning: String::new(),
                    thinking_secs: None,
                    context_label: None,
                    wire_content: "探测一下 10.66.66.2".to_owned(),
                    images_json: "[]".to_owned(),
                    tools_json: "[]".to_owned(),
                    interrupted: false,
                    compacted_count: 0,
                    compact_tokens_before: 0,
                    compact_tokens_after: 0,
                    compact_auto: false,
                    created_at: None,
                },
                ChatFileMessage {
                    role: "assistant".to_owned(),
                    content: "检测到 Shiro 框架".to_owned(),
                    reasoning: "检查 Set-Cookie".to_owned(),
                    thinking_secs: Some(1.2),
                    context_label: None,
                    wire_content: "检测到 Shiro 框架".to_owned(),
                    images_json: "[]".to_owned(),
                    tools_json: "[]".to_owned(),
                    interrupted: false,
                    compacted_count: 0,
                    compact_tokens_before: 0,
                    compact_tokens_after: 0,
                    compact_auto: false,
                    created_at: None,
                },
            ],
        };
        write_chat_file(&p1, &doc).expect("write");

        // Verify valid JSONL (3 lines: 1 meta + 2 messages)
        let raw = fs::read_to_string(&p1).expect("read raw");
        assert_eq!(raw.lines().count(), 3);

        let loaded = read_chat_file(&p1).expect("read");
        assert_eq!(loaded.meta.title, "请探测是什么框架");
        assert_eq!(loaded.messages.len(), 2);

        let summary = read_chat_summary(&p1).expect("summary");
        assert_eq!(summary.message_count, 2);

        // Collision deduplication
        let p2 = unique_chat_path(&chat_dir, "请探测是什么框架", None);
        assert_eq!(
            p2.file_name().and_then(|s| s.to_str()),
            Some("请探测是什么框架 (2).chat")
        );
        assert_eq!(unique_chat_path(&chat_dir, "请探测是什么框架", Some(&p1)), p1);

        let listed = list_chat_files(&chat_dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "请探测是什么框架");
    }

    #[test]
    fn tracks_corrupt_lines_escapes_windows_reserved_names_and_creates_atomically() {
        // 1) Windows reserved device stems are escaped case-insensitively
        for reserved in ["CON", "con", "PRN", "aux", "NUL", "COM1", "com9", "LPT1", "lpt9", "CON.notes"] {
            let safe = sanitize_chat_filename(reserved);
            assert!(
                safe.starts_with('_'),
                "expected reserved stem {reserved:?} to be escaped, got {safe:?}"
            );
        }
        assert_eq!(sanitize_chat_filename("CONCEPT"), "CONCEPT");
        assert_eq!(sanitize_chat_filename("COM10"), "COM10");

        // 1b) 4-byte non-ASCII UTF-8 stems never panic on byte-index slicing
        assert_eq!(sanitize_chat_filename("a中"), "a中");
        assert_eq!(sanitize_chat_filename("🔥"), "🔥");
        assert_eq!(sanitize_chat_filename("αβ"), "αβ");

        // 2) Corrupt JSONL lines are counted instead of silently dropped
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_dir = dir.path().join("chat");
        let corrupt_path = chat_dir.join("broken.chat");
        fs::create_dir_all(&chat_dir).expect("mkdir");
        fs::write(
            &corrupt_path,
            "{\"type\":\"meta\",\"v\":1,\"id\":\"c1\",\"title\":\"Broken\",\"created_at\":1,\"updated_at\":2}\n\
             {not valid json at all\n\
             {\"type\":\"message\",\"role\":\"user\",\"content\":\"hi\"}\n\
             another corrupt line\n",
        )
        .expect("write");

        let checked = read_chat_file_checked(&corrupt_path).expect("read checked");
        assert_eq!(checked.corrupt_lines, 2);
        assert_eq!(checked.doc.messages.len(), 1);
        assert_eq!(checked.doc.messages[0].content, "hi");

        // 3) Atomic create_unique_chat_file never clobbers an existing file
        let doc = ChatFileDocument {
            meta: ChatFileMeta {
                id: "c2".to_owned(),
                title: "并发对话".to_owned(),
                created_at: 10,
                updated_at: 20,
                model: None,
                reasoning_effort: None,
            },
            messages: Vec::new(),
        };
        let p1 = create_unique_chat_file(&chat_dir, "并发对话", &doc).expect("create p1");
        let p2 = create_unique_chat_file(&chat_dir, "并发对话", &doc).expect("create p2");
        assert_ne!(p1, p2);
        assert_eq!(
            p1.file_name().and_then(|s| s.to_str()),
            Some("并发对话.chat")
        );
        assert_eq!(
            p2.file_name().and_then(|s| s.to_str()),
            Some("并发对话 (2).chat")
        );
    }

    #[test]
    fn lossless_compact_checkpoint_jsonl_roundtrip_and_legacy_compat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("compact-demo.chat");

        let doc = ChatFileDocument {
            meta: ChatFileMeta {
                id: "chat-compact-1".to_owned(),
                title: "长对话压缩测试".to_owned(),
                created_at: 1000,
                updated_at: 2000,
                model: Some("gpt-4.1-mini".to_owned()),
                reasoning_effort: None,
            },
            messages: vec![
                ChatFileMessage {
                    role: "user".to_owned(),
                    content: "较早问题 1".to_owned(),
                    reasoning: String::new(),
                    thinking_secs: None,
                    context_label: None,
                    wire_content: "较早问题 1".to_owned(),
                    images_json: "[]".to_owned(),
                    tools_json: "[]".to_owned(),
                    interrupted: false,
                    compacted_count: 0,
                    compact_tokens_before: 0,
                    compact_tokens_after: 0,
                    compact_auto: false,
                    created_at: None,
                },
                ChatFileMessage {
                    role: "assistant".to_owned(),
                    content: "较早回答 1".to_owned(),
                    reasoning: String::new(),
                    thinking_secs: None,
                    context_label: None,
                    wire_content: String::new(),
                    images_json: "[]".to_owned(),
                    tools_json: "[]".to_owned(),
                    interrupted: false,
                    compacted_count: 0,
                    compact_tokens_before: 0,
                    compact_tokens_after: 0,
                    compact_auto: false,
                    created_at: None,
                },
                ChatFileMessage {
                    role: "compact".to_owned(),
                    content: "## 目标\n排查 401 鉴权\n## 进展\n已定位 Cookie 缺失".to_owned(),
                    reasoning: String::new(),
                    thinking_secs: None,
                    context_label: None,
                    wire_content: String::new(),
                    images_json: "[]".to_owned(),
                    tools_json: "[]".to_owned(),
                    interrupted: false,
                    compacted_count: 2,
                    compact_tokens_before: 42_000,
                    compact_tokens_after: 1_200,
                    compact_auto: true,
                    created_at: Some(1500),
                },
                ChatFileMessage {
                    role: "user".to_owned(),
                    content: "继续修复插件".to_owned(),
                    reasoning: String::new(),
                    thinking_secs: None,
                    context_label: None,
                    wire_content: "继续修复插件".to_owned(),
                    images_json: "[]".to_owned(),
                    tools_json: "[]".to_owned(),
                    interrupted: false,
                    compacted_count: 0,
                    compact_tokens_before: 0,
                    compact_tokens_after: 0,
                    compact_auto: false,
                    created_at: None,
                },
            ],
        };

        write_chat_file(&path, &doc).expect("write compact chat");
        let raw = fs::read_to_string(&path).expect("read raw");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 5, "1 meta + 2 earlier + 1 compact + 1 tail");
        assert!(lines[3].contains("\"type\":\"compact\""));
        assert!(lines[3].contains("\"compacted_count\":2"));
        assert!(lines[1].contains("较早问题 1"), "earlier messages preserved losslessly");
        assert!(lines[2].contains("较早回答 1"), "earlier messages preserved losslessly");

        let checked = read_chat_file_checked(&path).expect("read checked");
        assert_eq!(checked.corrupt_lines, 0);
        assert_eq!(checked.doc.messages.len(), 4);
        assert_eq!(checked.doc.messages[0].content, "较早问题 1");
        assert_eq!(checked.doc.messages[1].content, "较早回答 1");
        assert_eq!(checked.doc.messages[2].role, "compact");
        assert_eq!(checked.doc.messages[2].compacted_count, 2);
        assert_eq!(checked.doc.messages[2].created_at, Some(1500));
        assert!(checked.doc.messages[2].content.contains("排查 401 鉴权"));
        assert_eq!(checked.doc.messages[3].content, "继续修复插件");

        // Summary counts actual user/assistant messages (3), not compact checkpoints.
        let summary = read_chat_summary(&path).expect("summary");
        assert_eq!(summary.message_count, 3);
    }

    #[test]
    fn read_chat_summary_streams_large_image_lines_and_reordered_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Heavy Images.chat");
        let big_b64 = "A".repeat(2 * 1024 * 1024);
        let content = format!(
            "{{\"type\":\"meta\",\"v\":1,\"id\":\"heavy-1\",\"title\":\"Heavy Images\",\"created_at\":1000,\"updated_at\":2000}}\n\
             {{\"type\":\"message\",\"role\":\"user\",\"content\":\"mentions \\\"meta\\\" inside body\",\"images_json\":\"[{{\\\"data_url\\\":\\\"data:image/png;base64,{big_b64}\\\"}}]\",\"tools_json\":\"[]\"}}\n\
             {{\"type\":\"compact\",\"summary\":\"checkpoint\",\"compacted_count\":1,\"created_at\":1500}}\n\
             {{\"role\":\"assistant\",\"type\":\"message\",\"content\":\"done\"}}\n"
        );
        fs::write(&path, content.as_bytes()).expect("write heavy chat");

        let summary = read_chat_summary(&path).expect("read heavy summary");
        assert_eq!(summary.id, "heavy-1");
        assert_eq!(summary.title, "Heavy Images");
        assert_eq!(summary.created_at, 1000);
        assert_eq!(summary.updated_at, 2000);
        assert_eq!(summary.message_count, 2);
    }
}
