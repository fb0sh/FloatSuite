//! Fast in-file and global workspace search engine, replacement expansion,
//! Quick Open fuzzy path matcher, and Go-to-Line target parser.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use regex::{Regex, RegexBuilder};

/// Maximum bytes inspected from the start of a file to sniff binary (NUL) content.
pub const BINARY_SNIFF_LEN: usize = 8192;
/// Maximum file size scanned during global workspace search (4 MiB).
pub const MAX_WORKSPACE_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Global hard cap on workspace search matches so giant workspaces never exhaust memory.
pub const MAX_WORKSPACE_MATCHES: usize = 10_000;
/// Maximum matches retained for a single in-file find query.
pub const MAX_IN_FILE_MATCHES: usize = 50_000;
/// Maximum preview line length (in chars) returned for a workspace search match row.
const MAX_PREVIEW_CHARS: usize = 160;

/// Search query parameters shared by in-file find/replace and global workspace search.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchQuery {
    pub pattern: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub is_regex: bool,
    pub include_globs: String,
    pub exclude_globs: String,
    pub include_ignored: bool,
}

impl SearchQuery {
    /// Creates a simple literal query with default flags.
    pub fn literal(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            ..Self::default()
        }
    }
}

/// Compiled matcher for literal, case-insensitive, whole-word, and regex searches.
#[derive(Debug, Clone)]
pub struct CompiledMatcher {
    kind: MatcherKind,
    whole_word: bool,
    is_regex: bool,
}

#[derive(Debug, Clone)]
enum MatcherKind {
    LiteralCaseSensitive(String),
    LiteralAsciiCaseInsensitive(Vec<u8>),
    Regex(Regex),
}

impl CompiledMatcher {
    /// Compiles `query` into a reusable matcher. Returns an error on invalid regex syntax
    /// or empty query.
    pub fn compile(query: &SearchQuery) -> Result<Self, String> {
        if query.pattern.is_empty() {
            return Err("搜索内容为空".to_owned());
        }
        let kind = if query.is_regex {
            let re = RegexBuilder::new(&query.pattern)
                .case_insensitive(!query.case_sensitive)
                .multi_line(true)
                .build()
                .map_err(|err| format!("无效正则: {err}"))?;
            MatcherKind::Regex(re)
        } else if query.case_sensitive {
            MatcherKind::LiteralCaseSensitive(query.pattern.clone())
        } else if query.pattern.is_ascii() {
            MatcherKind::LiteralAsciiCaseInsensitive(
                query.pattern.as_bytes().iter().map(u8::to_ascii_lowercase).collect(),
            )
        } else {
            let escaped = regex::escape(&query.pattern);
            let re = RegexBuilder::new(&escaped)
                .case_insensitive(true)
                .multi_line(true)
                .build()
                .map_err(|err| format!("无效搜索式: {err}"))?;
            MatcherKind::Regex(re)
        };
        Ok(Self {
            kind,
            whole_word: query.whole_word,
            is_regex: query.is_regex,
        })
    }

    /// Returns whether this matcher was compiled in regex mode.
    pub fn is_regex(&self) -> bool {
        self.is_regex
    }

    /// Finds the first match in `text` without allocating a `Vec`.
    #[inline]
    pub fn find_first(&self, text: &str) -> Option<Range<usize>> {
        if text.is_empty() {
            return None;
        }
        match &self.kind {
            MatcherKind::LiteralCaseSensitive(pat) => {
                if pat.is_empty() {
                    return None;
                }
                let mut pos = 0usize;
                while pos <= text.len() {
                    let rel = text[pos..].find(pat.as_str())?;
                    let start = pos + rel;
                    let end = start + pat.len();
                    if !self.whole_word || is_whole_word_boundary(text, start, end) {
                        return Some(start..end);
                    }
                    pos = next_char_boundary(text, start);
                }
                None
            }
            MatcherKind::LiteralAsciiCaseInsensitive(pat_lower) => {
                let mut pos = 0usize;
                while let Some(start) = find_ascii_ci(text.as_bytes(), pat_lower, pos) {
                    let end = start + pat_lower.len();
                    if !self.whole_word || is_whole_word_boundary(text, start, end) {
                        return Some(start..end);
                    }
                    pos = start + 1;
                }
                None
            }
            MatcherKind::Regex(re) => {
                let mut pos = 0usize;
                while pos <= text.len() {
                    let m = re.find_at(text, pos)?;
                    let start = m.start();
                    let end = m.end();
                    if !self.whole_word || is_whole_word_boundary(text, start, end) {
                        return Some(start..end);
                    }
                    if start < text.len() {
                        pos = next_char_boundary(text, start);
                    } else {
                        break;
                    }
                }
                None
            }
        }
    }

    /// Finds all non-overlapping matches in `text` (capped at `limit`).
    pub fn find_all_limited(&self, text: &str, limit: usize) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        if text.is_empty() || limit == 0 {
            return out;
        }
        match &self.kind {
            MatcherKind::LiteralCaseSensitive(pat) => {
                if pat.is_empty() {
                    return out;
                }
                let mut pos = 0usize;
                while pos <= text.len() {
                    let Some(rel) = text[pos..].find(pat.as_str()) else {
                        break;
                    };
                    let start = pos + rel;
                    let end = start + pat.len();
                    if !self.whole_word || is_whole_word_boundary(text, start, end) {
                        out.push(start..end);
                        if out.len() >= limit {
                            break;
                        }
                        pos = end;
                    } else {
                        pos = next_char_boundary(text, start);
                    }
                }
            }
            MatcherKind::LiteralAsciiCaseInsensitive(pat_lower) => {
                let hay = text.as_bytes();
                let mut pos = 0usize;
                while let Some(start) = find_ascii_ci(hay, pat_lower, pos) {
                    let end = start + pat_lower.len();
                    if !self.whole_word || is_whole_word_boundary(text, start, end) {
                        out.push(start..end);
                        if out.len() >= limit {
                            break;
                        }
                        pos = end;
                    } else {
                        pos = start + 1;
                    }
                }
            }
            MatcherKind::Regex(re) => {
                let mut pos = 0usize;
                while pos <= text.len() {
                    let Some(m) = re.find_at(text, pos) else {
                        break;
                    };
                    let start = m.start();
                    let end = m.end();
                    let matches_word =
                        !self.whole_word || is_whole_word_boundary(text, start, end);
                    if matches_word {
                        out.push(start..end);
                        if out.len() >= limit {
                            break;
                        }
                        if end > start {
                            pos = end;
                        } else if end < text.len() {
                            pos = next_char_boundary(text, end);
                        } else {
                            break;
                        }
                    } else if start < text.len() {
                        pos = next_char_boundary(text, start);
                    } else {
                        break;
                    }
                }
            }
        }
        out
    }

    /// Expands `replacement` for the match at `range` within `text`.
    ///
    /// In regex mode, supports `$0`..`$9`, `${1}`, `$name`, `$$`, `\0`..`\9`, `\n`, `\t`, `\\`.
    /// In literal mode, returns `replacement` verbatim.
    pub fn expand_replacement(
        &self,
        text: &str,
        range: Range<usize>,
        replacement: &str,
    ) -> String {
        if !self.is_regex {
            return replacement.to_owned();
        }
        let MatcherKind::Regex(re) = &self.kind else {
            return replacement.to_owned();
        };
        let Some(caps) = re.captures_at(text, range.start) else {
            return replacement.to_owned();
        };
        let Some(whole) = caps.get(0) else {
            return replacement.to_owned();
        };
        if whole.start() != range.start || whole.end() != range.end {
            return replacement.to_owned();
        }
        expand_regex_template(re, &caps, replacement)
    }

    /// Replaces all matches in `text` with `replacement`, returning `(new_text, replacement_count)`.
    pub fn replace_all(&self, text: &str, replacement: &str) -> (String, usize) {
        let matches = self.find_all_limited(text, MAX_IN_FILE_MATCHES);
        if matches.is_empty() {
            return (text.to_owned(), 0);
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0usize;
        let count = matches.len();
        for range in matches {
            out.push_str(&text[last..range.start]);
            let expanded = self.expand_replacement(text, range.clone(), replacement);
            out.push_str(&expanded);
            last = range.end;
        }
        out.push_str(&text[last..]);
        (out, count)
    }
}

/// Finds all non-overlapping matches of `matcher` in `text` (capped at [`MAX_IN_FILE_MATCHES`]).
pub fn find_all_matches(text: &str, matcher: &CompiledMatcher) -> Vec<Range<usize>> {
    matcher.find_all_limited(text, MAX_IN_FILE_MATCHES)
}

/// Expands `\n`, `\t`, `\\`, `\0..\9`, and `$` capture references against `caps`.
fn expand_regex_template(re: &Regex, caps: &regex::Captures<'_>, template: &str) -> String {
    let mut processed = String::with_capacity(template.len());
    let mut backslash_groups: Vec<(usize, usize)> = Vec::new();
    let mut chars = template.chars();

    while let Some(ch) = chars.next() {
        match (ch, chars.clone().next()) {
            ('\\', Some('n')) => {
                chars.next();
                processed.push('\n');
            }
            ('\\', Some('t')) => {
                chars.next();
                processed.push('\t');
            }
            ('\\', Some('r')) => {
                chars.next();
                processed.push('\r');
            }
            ('\\', Some('\\')) => {
                chars.next();
                processed.push('\\');
            }
            ('\\', Some(d @ '0'..='9')) => {
                chars.next();
                backslash_groups.push((processed.len(), usize::from(d as u8 - b'0')));
                processed.push('\\');
                processed.push(d);
            }
            ('$', Some('$')) => {
                chars.next();
                processed.push_str("$$");
            }
            ('$', Some('0'..='9')) => {
                let rest = chars.as_str();
                let word_len = rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                let word = &rest[..word_len];
                let digit_len = word
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(word.len());
                let has_named = re.capture_names().flatten().any(|n| n == word);
                if digit_len == word.len() || has_named {
                    processed.push('$');
                } else {
                    processed.push_str("${");
                    processed.push_str(&word[..digit_len]);
                    processed.push('}');
                    chars = rest[digit_len..].chars();
                }
            }
            _ => processed.push(ch),
        }
    }

    let mut out = String::with_capacity(processed.len());
    let mut start = 0usize;
    let group_count = re.captures_len();
    for &(offset, idx) in &backslash_groups {
        caps.expand(&processed[start..offset], &mut out);
        start = offset + 2;
        if idx >= group_count {
            out.push_str(&processed[offset..start]);
        } else if let Some(m) = caps.get(idx) {
            out.push_str(m.as_str());
        }
    }
    caps.expand(&processed[start..], &mut out);
    out
}

/// Returns whether `ch` is treated as an identifier/word character for whole-word matching.
#[inline]
pub fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[inline]
fn is_whole_word_boundary(text: &str, start: usize, end: usize) -> bool {
    let prev_word = text[..start]
        .chars()
        .next_back()
        .is_some_and(is_word_char);
    let next_word = text[end..].chars().next().is_some_and(is_word_char);
    !prev_word && !next_word
}

#[inline]
fn next_char_boundary(text: &str, idx: usize) -> usize {
    if idx >= text.len() {
        return text.len() + 1;
    }
    let mut i = idx + 1;
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Sniffs whether `bytes` looks like binary data (contains a NUL byte in the first 8 KiB).
#[inline]
pub fn looks_binary(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(BINARY_SNIFF_LEN);
    bytes[..check_len].contains(&0)
}

/// Single match entry inside a workspace file search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// 0-based line index.
    pub line: usize,
    /// 0-based char column of match start on `line`.
    pub col_start: usize,
    /// 0-based char column of match end on `line`.
    pub col_end: usize,
    /// Byte range within the full file content.
    pub byte_range: Range<usize>,
    /// Trimmed single-line preview snippet.
    pub preview: String,
    /// Byte range of the match highlight inside `preview`.
    pub highlight: Range<usize>,
}

/// Grouped matches for one file returned by [`search_workspace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchResult {
    pub path: PathBuf,
    pub relative: String,
    pub matches: Vec<SearchMatch>,
}

/// Summary statistics returned when [`search_workspace`] finishes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSearchSummary {
    pub scanned_files: usize,
    pub total_matches: usize,
    pub truncated: bool,
    pub cancelled: bool,
}

/// Compiles a comma/semicolon-separated glob filter string into a [`GlobSet`].
///
/// Bare filename globs like `*.rs` are automatically matched both at the root and in nested
/// subdirectories (`**/*.rs`), and bare directory patterns like `dist` also match `dist/**`.
pub fn parse_glob_set(raw: &str) -> Result<Option<GlobSet>, String> {
    let parts: Vec<&str> = raw
        .split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for part in parts {
        let normalized = part.replace('\\', "/");
        let trimmed = normalized.trim_start_matches("./");
        let add = |b: &mut GlobSetBuilder, pat: &str| -> Result<(), String> {
            let g = Glob::new(pat).map_err(|err| format!("无效路径过滤 `{pat}`: {err}"))?;
            b.add(g);
            Ok(())
        };
        add(&mut builder, trimmed)?;
        if !trimmed.contains('/') {
            add(&mut builder, &format!("**/{trimmed}"))?;
            if !trimmed.contains('*') && !trimmed.contains('?') && !trimmed.contains('.') {
                add(&mut builder, &format!("{trimmed}/**"))?;
                add(&mut builder, &format!("**/{trimmed}/**"))?;
            }
        } else if trimmed.ends_with('/') {
            add(&mut builder, &format!("{trimmed}**"))?;
        }
    }
    builder
        .build()
        .map(Some)
        .map_err(|err| format!("构建路径过滤器失败: {err}"))
}

fn normalize_relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn should_skip_internal_path(relative: &str) -> bool {
    if relative.is_empty() {
        return false;
    }
    for seg in relative.split('/') {
        if matches!(seg, ".git" | "target" | "node_modules") {
            return true;
        }
    }
    if let Some(rest) = relative.strip_prefix(".floatsuite/")
        && (rest.starts_with("history.flow")
            || rest.starts_with("history.db")
            || rest.starts_with("data.db"))
    {
        return true;
    }
    false
}

/// Extracts [`SearchMatch`] entries with trimmed single-line previews from `content`.
pub fn extract_file_matches(
    content: &str,
    matcher: &CompiledMatcher,
    max_matches: usize,
) -> Vec<SearchMatch> {
    let ranges = matcher.find_all_limited(content, max_matches);
    if ranges.is_empty() {
        return Vec::new();
    }
    let mut line_starts = Vec::with_capacity((content.len() / 48).clamp(8, 2048));
    line_starts.push(0usize);
    for (idx, b) in content.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(idx + 1);
        }
    }

    let mut out = Vec::with_capacity(ranges.len());
    for range in ranges {
        let line_idx = match line_starts.binary_search(&range.start) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let ls = line_starts[line_idx];
        let mut le = if line_idx + 1 < line_starts.len() {
            line_starts[line_idx + 1].saturating_sub(1)
        } else {
            content.len()
        };
        if le > ls && content.as_bytes().get(le - 1) == Some(&b'\r') {
            le -= 1;
        }
        let line_str = &content[ls..le];
        let m_start_in_line = range.start.saturating_sub(ls).min(line_str.len());
        let m_end_in_line = range.end.saturating_sub(ls).min(line_str.len());
        let col_start = line_str[..m_start_in_line].chars().count();
        let col_end = line_str[..m_end_in_line].chars().count();
        let (preview, highlight) = build_preview_snippet(line_str, m_start_in_line, m_end_in_line);
        out.push(SearchMatch {
            line: line_idx,
            col_start,
            col_end,
            byte_range: range,
            preview,
            highlight,
        });
    }
    out
}

/// Fast ASCII case-insensitive substring search starting at `from`.
///
/// `pat_lower` MUST be non-empty lowercase ASCII bytes. Because UTF-8 continuation bytes never
/// collide with ASCII bytes (`< 0x80`), every returned index is guaranteed to be a valid UTF-8
/// char boundary.
#[inline]
fn find_ascii_ci(hay: &[u8], pat_lower: &[u8], from: usize) -> Option<usize> {
    let plen = pat_lower.len();
    if plen == 0 || from + plen > hay.len() {
        return None;
    }
    let first_lo = pat_lower[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let last_start = hay.len() - plen;
    let mut i = from;
    if plen == 1 {
        while i <= last_start {
            let b = hay[i];
            if b == first_lo || b == first_hi {
                return Some(i);
            }
            i += 1;
        }
        return None;
    }
    let tail = &pat_lower[1..];
    while i <= last_start {
        let b = hay[i];
        if b == first_lo || b == first_hi {
            let cand = &hay[i + 1..i + plen];
            if cand
                .iter()
                .zip(tail.iter())
                .all(|(h, p)| h.to_ascii_lowercase() == *p)
            {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Extracts a single trimmed preview snippet and highlight range for the FIRST match in `text`
/// without scanning the rest of the buffer (ideal for History/Proxy/SQLite/Plugin hits).
pub fn extract_first_snippet(
    text: &str,
    matcher: &CompiledMatcher,
) -> Option<(usize, String, Range<usize>)> {
    let range = matcher.find_first(text)?;
    let bytes = text.as_bytes();
    let ls = bytes[..range.start]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |p| p + 1);
    let mut le = bytes[range.start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(text.len(), |p| range.start + p);
    if le > ls && bytes.get(le - 1) == Some(&b'\r') {
        le -= 1;
    }
    let line_0 = bytes[..ls].iter().filter(|&&b| b == b'\n').count();
    let line_str = &text[ls..le];
    let m_start = range.start.saturating_sub(ls).min(line_str.len());
    let m_end = range.end.saturating_sub(ls).clamp(m_start, line_str.len());
    let (preview, highlight) = build_preview_snippet(line_str, m_start, m_end);
    Some((line_0, preview, highlight))
}

/// Builds a trimmed, window-clamped preview snippet and accurate UTF-8 highlight range.
pub fn build_preview_snippet(
    line: &str,
    match_start: usize,
    match_end: usize,
) -> (String, Range<usize>) {
    let trimmed_start = line.len() - line.trim_start().len();
    let trimmed_end = line.trim_end().len().max(trimmed_start);
    let trimmed = &line[trimmed_start..trimmed_end];
    let rel_start = match_start.saturating_sub(trimmed_start).min(trimmed.len());
    let rel_end = match_end
        .saturating_sub(trimmed_start)
        .clamp(rel_start, trimmed.len());

    if trimmed.chars().count() <= MAX_PREVIEW_CHARS {
        return (trimmed.to_owned(), rel_start..rel_end);
    }

    // Window around the match so long minified lines remain readable with accurate highlight bounds.
    let match_char_start = trimmed[..rel_start].chars().count();
    let prefix_keep = 36usize;
    let win_char_start = match_char_start.saturating_sub(prefix_keep);
    let win_byte_start = trimmed
        .char_indices()
        .nth(win_char_start)
        .map_or(0, |(i, _)| i);
    let win_byte_end = trimmed[win_byte_start..]
        .char_indices()
        .nth(MAX_PREVIEW_CHARS)
        .map_or(trimmed.len(), |(i, _)| win_byte_start + i);

    let mut preview = String::with_capacity(win_byte_end - win_byte_start + 8);
    let mut prefix_len = 0usize;
    if win_byte_start > 0 {
        preview.push('…');
        prefix_len = '…'.len_utf8();
    }
    preview.push_str(&trimmed[win_byte_start..win_byte_end]);
    if win_byte_end < trimmed.len() {
        preview.push('…');
    }
    let hl_start = prefix_len + rel_start.saturating_sub(win_byte_start);
    let hl_end = prefix_len
        + rel_end
            .min(win_byte_end)
            .saturating_sub(win_byte_start)
            .max(rel_start.saturating_sub(win_byte_start));
    let preview_len = preview.len();
    (preview, hl_start..hl_end.min(preview_len))
}

/// Streams workspace search results file-by-file, respecting `.gitignore` (unless
/// `query.include_ignored`), skipping binary files, overlaying unsaved `dirty_buffers`,
/// and honoring cooperative cancellation via `cancel`.
pub fn search_workspace(
    root: &Path,
    query: &SearchQuery,
    dirty_buffers: &HashMap<PathBuf, String>,
    cancel: &AtomicBool,
    mut on_file: impl FnMut(FileSearchResult),
) -> Result<WorkspaceSearchSummary, String> {
    let collected = Mutex::new(Vec::<FileSearchResult>::new());
    let summary = search_workspace_multi(root, &[], query, dirty_buffers, cancel, |res| {
        if let Ok(mut guard) = collected.lock() {
            guard.push(res);
        }
    })?;
    if let Ok(mut list) = collected.into_inner() {
        list.sort_by(|a, b| a.relative.cmp(&b.relative));
        for item in list {
            on_file(item);
        }
    }
    Ok(summary)
}

/// Multi-threaded parallel workspace search across `root` plus optional `extra_roots`
/// (each `(display_prefix, dir_path)`, e.g. `("~/.floatsuite", global_root)`).
///
/// Uses `ignore::WalkBuilder::build_parallel` with up to 6 worker threads, lock-free match
/// budgets & cancellation, and zero-allocation fast-path pre-matching.
pub fn search_workspace_multi(
    root: &Path,
    extra_roots: &[(&str, &Path)],
    query: &SearchQuery,
    dirty_buffers: &HashMap<PathBuf, String>,
    cancel: &AtomicBool,
    on_file: impl Fn(FileSearchResult) + Send + Sync,
) -> Result<WorkspaceSearchSummary, String> {
    let matcher = Arc::new(CompiledMatcher::compile(query)?);
    let include_set = Arc::new(parse_glob_set(&query.include_globs)?);
    let exclude_set = Arc::new(parse_glob_set(&query.exclude_globs)?);

    let scanned_files = Arc::new(AtomicUsize::new(0));
    let total_matches = Arc::new(AtomicUsize::new(0));
    let truncated = Arc::new(AtomicBool::new(false));
    let visited_dirty = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);

    let mut roots: Vec<(Option<String>, PathBuf)> = Vec::with_capacity(1 + extra_roots.len());
    roots.push((None, root.to_path_buf()));
    for (prefix, dir) in extra_roots {
        if dir.is_dir() && *dir != root {
            roots.push((Some((*prefix).to_owned()), dir.to_path_buf()));
        }
    }

    for (prefix_opt, walk_root) in &roots {
        if cancel.load(Ordering::Relaxed) || truncated.load(Ordering::Relaxed) {
            break;
        }
        let mut walker = WalkBuilder::new(walk_root);
        walker
            .threads(threads)
            .hidden(false)
            .follow_links(false)
            .require_git(false)
            .git_ignore(!query.include_ignored)
            .git_global(!query.include_ignored)
            .git_exclude(!query.include_ignored)
            .ignore(!query.include_ignored)
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                if entry.file_type().is_some_and(|ft| ft.is_dir())
                    && matches!(name.as_ref(), ".git" | "target" | "node_modules")
                {
                    return false;
                }
                true
            });

        let on_file_ref = &on_file;
        walker.build_parallel().run(|| {
            let matcher = Arc::clone(&matcher);
            let include_set = Arc::clone(&include_set);
            let exclude_set = Arc::clone(&exclude_set);
            let scanned_files = Arc::clone(&scanned_files);
            let total_matches = Arc::clone(&total_matches);
            let truncated = Arc::clone(&truncated);
            let visited_dirty = Arc::clone(&visited_dirty);
            let walk_root = walk_root.clone();
            let prefix_opt = prefix_opt.clone();

            Box::new(move |entry_res| {
                if cancel.load(Ordering::Relaxed) || truncated.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry_res else {
                    return WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    return WalkState::Continue;
                }
                let path = entry.into_path();
                let base_rel = normalize_relative(&walk_root, &path);
                if should_skip_internal_path(&base_rel) {
                    return WalkState::Continue;
                }
                let relative = match &prefix_opt {
                    Some(prefix) => format!("{prefix}/{base_rel}"),
                    None => base_rel,
                };
                if let Some(ref inc) = *include_set
                    && !inc.is_match(&relative)
                {
                    return WalkState::Continue;
                }
                if let Some(ref exc) = *exclude_set
                    && exc.is_match(&relative)
                {
                    return WalkState::Continue;
                }

                let cur_total = total_matches.load(Ordering::Relaxed);
                if cur_total >= MAX_WORKSPACE_MATCHES {
                    truncated.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                let remaining = MAX_WORKSPACE_MATCHES.saturating_sub(cur_total);
                scanned_files.fetch_add(1, Ordering::Relaxed);

                let owned_text: String;
                let text: &str = if let Some(buf) = dirty_buffers.get(&path) {
                    if let Ok(mut guard) = visited_dirty.lock() {
                        guard.insert(path.clone());
                    }
                    buf.as_str()
                } else {
                    let Ok(meta) = fs::metadata(&path) else {
                        return WalkState::Continue;
                    };
                    if meta.len() > MAX_WORKSPACE_FILE_BYTES {
                        return WalkState::Continue;
                    }
                    let Ok(bytes) = fs::read(&path) else {
                        return WalkState::Continue;
                    };
                    if looks_binary(&bytes) {
                        return WalkState::Continue;
                    }
                    let Ok(s) = String::from_utf8(bytes) else {
                        return WalkState::Continue;
                    };
                    owned_text = s;
                    owned_text.as_str()
                };

                // Fast zero-alloc reject for the ~99% of files that have no match.
                if matcher.find_first(text).is_none() {
                    return WalkState::Continue;
                }
                let mut matches = extract_file_matches(text, &matcher, remaining + 1);
                if matches.is_empty() {
                    return WalkState::Continue;
                }
                let prev = total_matches.fetch_add(matches.len(), Ordering::Relaxed);
                if prev >= MAX_WORKSPACE_MATCHES {
                    truncated.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                let budget = MAX_WORKSPACE_MATCHES.saturating_sub(prev);
                if matches.len() > budget {
                    matches.truncate(budget);
                    truncated.store(true, Ordering::Relaxed);
                }
                on_file_ref(FileSearchResult {
                    path,
                    relative,
                    matches,
                });
                if truncated.load(Ordering::Relaxed) {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            })
        });
    }

    if cancel.load(Ordering::Relaxed) {
        return Ok(WorkspaceSearchSummary {
            scanned_files: scanned_files.load(Ordering::Relaxed),
            total_matches: total_matches.load(Ordering::Relaxed).min(MAX_WORKSPACE_MATCHES),
            truncated: truncated.load(Ordering::Relaxed),
            cancelled: true,
        });
    }

    // Also include any dirty open buffer under `root` or `extra_roots` that might not yet exist
    // on disk (or was filtered out solely because it is unsaved).
    let visited = visited_dirty
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    if !truncated.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
        for (path, buf) in dirty_buffers {
            if visited.contains(path) {
                continue;
            }
            let matched_root = roots.iter().find(|(_, r)| path.starts_with(r));
            let Some((prefix_opt, base_root)) = matched_root else {
                continue;
            };
            let base_rel = normalize_relative(base_root, path);
            if should_skip_internal_path(&base_rel) {
                continue;
            }
            let relative = match prefix_opt {
                Some(prefix) => format!("{prefix}/{base_rel}"),
                None => base_rel,
            };
            if let Some(ref inc) = *include_set
                && !inc.is_match(&relative)
            {
                continue;
            }
            if let Some(ref exc) = *exclude_set
                && exc.is_match(&relative)
            {
                continue;
            }
            let cur_total = total_matches.load(Ordering::Relaxed);
            let remaining = MAX_WORKSPACE_MATCHES.saturating_sub(cur_total);
            if remaining == 0 {
                truncated.store(true, Ordering::Relaxed);
                break;
            }
            scanned_files.fetch_add(1, Ordering::Relaxed);
            if matcher.find_first(buf).is_none() {
                continue;
            }
            let mut matches = extract_file_matches(buf, &matcher, remaining + 1);
            if matches.is_empty() {
                continue;
            }
            if matches.len() > remaining {
                matches.truncate(remaining);
                truncated.store(true, Ordering::Relaxed);
            }
            total_matches.fetch_add(matches.len(), Ordering::Relaxed);
            on_file(FileSearchResult {
                path: path.clone(),
                relative,
                matches,
            });
            if truncated.load(Ordering::Relaxed) {
                break;
            }
        }
    }

    Ok(WorkspaceSearchSummary {
        scanned_files: scanned_files.load(Ordering::Relaxed),
        total_matches: total_matches.load(Ordering::Relaxed).min(MAX_WORKSPACE_MATCHES),
        truncated: truncated.load(Ordering::Relaxed),
        cancelled: false,
    })
}

/// Applies `matcher` + `replacement` to a single disk file atomically, returning the number
/// of replacements applied. Binary files are skipped safely (`Ok(0)`).
pub fn replace_in_disk_file(
    path: &Path,
    matcher: &CompiledMatcher,
    replacement: &str,
) -> Result<usize, String> {
    let bytes = fs::read(path).map_err(|err| format!("读取 {} 失败: {err}", path.display()))?;
    if looks_binary(&bytes) {
        return Ok(0);
    }
    let content =
        String::from_utf8(bytes).map_err(|_| format!("{} 不是有效的 UTF-8 文本文件", path.display()))?;
    let (updated, count) = matcher.replace_all(&content, replacement);
    if count == 0 {
        return Ok(0);
    }

    // Atomic sibling temp write + rename so partial writes never corrupt workspace files.
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("floatsuite");
    let tmp_path = parent.join(format!(
        ".{file_name}.floatsuite-tmp-{}",
        std::process::id()
    ));
    if fs::write(&tmp_path, updated.as_bytes()).is_ok() {
        if fs::rename(&tmp_path, path).is_ok() {
            return Ok(count);
        }
        let _ = fs::remove_file(&tmp_path);
    }
    fs::write(path, updated.as_bytes())
        .map_err(|err| format!("写入 {} 失败: {err}", path.display()))?;
    Ok(count)
}

/// Fast fuzzy subsequence path scorer for Quick Open (`Mod+P`).
///
/// Returns `Some((score, matched_char_indices))` when every non-whitespace character in `query`
/// matches in order inside `relative_path` (case-insensitively), prioritizing basename matches,
/// segment boundaries (`/`, `_`, `-`, `.`, camelCase), and consecutive runs.
pub fn fuzzy_match_path(query: &str, relative_path: &str) -> Option<(i32, Vec<usize>)> {
    let q_chars: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if q_chars.is_empty() {
        return Some((0, Vec::new()));
    }
    let p_chars: Vec<char> = relative_path.chars().collect();
    let p_lower: Vec<char> = p_chars.iter().map(|c| c.to_ascii_lowercase()).collect();

    // Quick subsequence check + prefer matching inside the basename when possible.
    let basename_start = p_chars
        .iter()
        .rposition(|&c| c == '/' || c == '\\')
        .map_or(0, |i| i + 1);

    let matched = match_subsequence(&q_chars, &p_lower, basename_start)
        .or_else(|| match_subsequence(&q_chars, &p_lower, 0))?;

    let mut score: i32 = 0;
    let mut prev_idx: Option<usize> = None;
    for &idx in &matched {
        score += 10;
        if idx >= basename_start {
            score += 18;
        }
        if idx == basename_start {
            score += 30;
        }
        if let Some(prev) = prev_idx {
            if idx == prev + 1 {
                score += 22;
            } else {
                score -= ((idx - prev) as i32).min(12);
            }
        }
        if idx == 0 {
            score += 18;
        } else {
            let prev_c = p_chars[idx - 1];
            if matches!(prev_c, '/' | '\\' | '_' | '-' | '.' | ' ') {
                score += 24;
            } else if prev_c.is_ascii_lowercase() && p_chars[idx].is_ascii_uppercase() {
                score += 16;
            }
        }
        prev_idx = Some(idx);
    }

    // Exact basename bonus and shorter path tie-breaker.
    let basename_lower: String = p_lower[basename_start..].iter().collect();
    let q_str: String = q_chars.iter().collect();
    if basename_lower == q_str {
        score += 200;
    } else if basename_lower.starts_with(&q_str) {
        score += 80;
    }
    score -= (p_chars.len() as i32).min(120) / 3;

    Some((score, matched))
}

fn match_subsequence(q: &[char], p: &[char], start: usize) -> Option<Vec<usize>> {
    let mut qi = 0usize;
    let mut out = Vec::with_capacity(q.len());
    for (pi, &pc) in p.iter().enumerate().skip(start) {
        if pc == q[qi] {
            out.push(pi);
            qi += 1;
            if qi == q.len() {
                return Some(out);
            }
        }
    }
    None
}

/// Splits Quick Open input into `(path_query, optional_1based_line, optional_1based_col)`.
///
/// Examples:
/// - `"foo.rs"` -> `("foo.rs", None, None)`
/// - `"foo.rs:42"` -> `("foo.rs", Some(42), None)`
/// - `"foo.rs:42:7"` -> `("foo.rs", Some(42), Some(7))`
/// - `":15"` -> `("", Some(15), None)`
pub fn parse_quick_open_input(input: &str) -> (&str, Option<usize>, Option<usize>) {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return ("", None, None);
    }
    // Peel trailing `:num` segments from the right (max 2: line and col).
    if let Some((prefix, last)) = trimmed.rsplit_once(':')
        && !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n1) = last.parse::<usize>()
    {
        if let Some((prefix2, mid)) = prefix.rsplit_once(':')
            && !mid.is_empty()
            && mid.bytes().all(|b| b.is_ascii_digit())
            && let Ok(line) = mid.parse::<usize>()
        {
            return (prefix2.trim(), Some(line.max(1)), Some(n1.max(1)));
        }
        return (prefix.trim(), Some(n1.max(1)), None);
    }
    // Also handle trailing `:` with nothing after it (user still typing line number)
    if let Some(prefix) = trimmed.strip_suffix(':') {
        return (prefix.trim(), None, None);
    }
    (trimmed, None, None)
}

/// Parses a Go-to-Line input string (`"42"`, `"42:10"`, `"42,10"`, `"-1"`).
///
/// Returns `(signed_1based_line, optional_1based_col)`. Negative line numbers count backwards
/// from EOF (`-1` = last line).
pub fn parse_goto_target(input: &str) -> Option<(isize, Option<usize>)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sep = trimmed.find([':', ',']);
    if let Some(pos) = sep {
        let line_str = trimmed[..pos].trim();
        let col_str = trimmed[pos + 1..].trim();
        let line = line_str.parse::<isize>().ok()?;
        let col = if col_str.is_empty() {
            None
        } else {
            Some(col_str.parse::<usize>().ok()?.max(1))
        };
        Some((line, col))
    } else {
        let line = trimmed.parse::<isize>().ok()?;
        Some((line, None))
    }
}

/// Resolves a signed 1-based line from [`parse_goto_target`] into a 0-based line index within
/// `total_lines`.
pub fn resolve_goto_line(signed_line: isize, total_lines: usize) -> usize {
    let max_idx = total_lines.saturating_sub(1);
    if signed_line == 0 {
        0
    } else if signed_line > 0 {
        (signed_line as usize).saturating_sub(1).min(max_idx)
    } else {
        let from_end = signed_line.unsigned_abs();
        total_lines.saturating_sub(from_end).min(max_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn literal_case_whole_word_and_regex_matching() {
        let text = "Alpha alpha_1 ALPHA\nfoo bar foo_bar foo\nitem-12 item-345";

        let m_ci = CompiledMatcher::compile(&SearchQuery::literal("alpha")).unwrap();
        assert_eq!(find_all_matches(text, &m_ci).len(), 3);

        let m_cs = CompiledMatcher::compile(&SearchQuery {
            pattern: "Alpha".into(),
            case_sensitive: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(find_all_matches(text, &m_cs), vec![0..5]);

        let m_ww = CompiledMatcher::compile(&SearchQuery {
            pattern: "foo".into(),
            whole_word: true,
            ..Default::default()
        })
        .unwrap();
        let foo_hits = find_all_matches(text, &m_ww);
        assert_eq!(foo_hits.len(), 2);
        for r in foo_hits {
            assert_eq!(&text[r], "foo");
        }

        let m_re = CompiledMatcher::compile(&SearchQuery {
            pattern: r"item-(\d+)".into(),
            is_regex: true,
            ..Default::default()
        })
        .unwrap();
        let re_hits = find_all_matches(text, &m_re);
        assert_eq!(re_hits.len(), 2);
        assert_eq!(
            m_re.expand_replacement(text, re_hits[0].clone(), "ID=$1\\t(\\1)\\n"),
            "ID=12\t(12)\n"
        );

        let (replaced, count) = m_re.replace_all(text, "[$1]");
        assert_eq!(count, 2);
        assert!(replaced.ends_with("[12] [345]"));

        // Invalid regex returns descriptive error
        assert!(
            CompiledMatcher::compile(&SearchQuery {
                pattern: "[unclosed".into(),
                is_regex: true,
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn workspace_search_respects_gitignore_binary_globs_dirty_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".gitignore"), "ignored.txt\nsecret_dir/\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("secret_dir")).unwrap();

        fs::write(root.join("src/main.rs"), "fn main() {\n    let needle = 1;\n}\n").unwrap();
        fs::write(root.join("src/util.js"), "const needle = 2;\n").unwrap();
        fs::write(root.join("ignored.txt"), "needle in gitignore\n").unwrap();
        fs::write(root.join("secret_dir/a.txt"), "needle in ignored dir\n").unwrap();
        fs::write(root.join("bin.dat"), b"needle\0binary\0payload").unwrap();

        // 1) Default search: skips .gitignore & binary, overlays dirty buffer on src/util.js
        let mut dirty = HashMap::new();
        dirty.insert(
            root.join("src/util.js"),
            "const dirty_needle = 99;\nconst needle = 100;\n".to_owned(),
        );
        let cancel = AtomicBool::new(false);
        let mut results = Vec::new();
        let summary = search_workspace(
            root,
            &SearchQuery::literal("needle"),
            &dirty,
            &cancel,
            |res| results.push(res),
        )
        .unwrap();
        assert!(!summary.cancelled);
        assert_eq!(results.len(), 2, "only src/main.rs and src/util.js should match");
        let util_res = results
            .iter()
            .find(|r| r.relative == "src/util.js")
            .expect("dirty util.js result");
        assert_eq!(
            util_res.matches.len(),
            2,
            "dirty buffer overlay must report 2 matches instead of disk's 1"
        );

        // 2) Include glob `*.rs` filters to Rust files only
        let mut rs_only = Vec::new();
        search_workspace(
            root,
            &SearchQuery {
                pattern: "needle".into(),
                include_globs: "*.rs".into(),
                ..Default::default()
            },
            &dirty,
            &cancel,
            |res| rs_only.push(res),
        )
        .unwrap();
        assert_eq!(rs_only.len(), 1);
        assert_eq!(rs_only[0].relative, "src/main.rs");

        // 3) `include_ignored = true` surfaces gitignored files (still skipping binary!)
        let mut with_ignored = Vec::new();
        search_workspace(
            root,
            &SearchQuery {
                pattern: "needle".into(),
                include_ignored: true,
                ..Default::default()
            },
            &HashMap::new(),
            &cancel,
            |res| with_ignored.push(res),
        )
        .unwrap();
        assert!(with_ignored.iter().any(|r| r.relative == "ignored.txt"));
        assert!(!with_ignored.iter().any(|r| r.relative == "bin.dat"));

        // 4) Pre-cancelled flag stops immediately
        let cancelled = AtomicBool::new(true);
        let mut cancelled_hits = Vec::new();
        let sum_c = search_workspace(
            root,
            &SearchQuery::literal("needle"),
            &HashMap::new(),
            &cancelled,
            |res| cancelled_hits.push(res),
        )
        .unwrap();
        assert!(sum_c.cancelled);
        assert!(cancelled_hits.is_empty());

        // 5) Disk replace skips binary and updates text file atomically
        let matcher = CompiledMatcher::compile(&SearchQuery::literal("needle")).unwrap();
        assert_eq!(
            replace_in_disk_file(&root.join("bin.dat"), &matcher, "REPLACED").unwrap(),
            0
        );
        assert_eq!(
            replace_in_disk_file(&root.join("src/main.rs"), &matcher, "target").unwrap(),
            1
        );
        assert!(
            fs::read_to_string(root.join("src/main.rs"))
                .unwrap()
                .contains("let target = 1;")
        );
    }

    #[test]
    fn fuzzy_path_and_goto_parsers() {
        let (s1, idx1) = fuzzy_match_path("fe.rs", "crates/app/src/views/file_editor.rs").unwrap();
        let (s2, _) = fuzzy_match_path("fe.rs", "crates/foo/extra/other.rs").unwrap();
        assert!(s1 > s2, "basename boundary match should rank higher: {s1} vs {s2}");
        assert_eq!(idx1.len(), 5);
        assert!(fuzzy_match_path("zzz", "src/main.rs").is_none());

        assert_eq!(parse_quick_open_input("foo.rs:12"), ("foo.rs", Some(12), None));
        assert_eq!(
            parse_quick_open_input("src/foo.rs:12:5"),
            ("src/foo.rs", Some(12), Some(5))
        );
        assert_eq!(parse_quick_open_input("foo.rs"), ("foo.rs", None, None));

        assert_eq!(parse_goto_target("42"), Some((42, None)));
        assert_eq!(parse_goto_target("42:10"), Some((42, Some(10))));
        assert_eq!(parse_goto_target("5,3"), Some((5, Some(3))));
        assert_eq!(parse_goto_target("-1"), Some((-1, None)));
        assert_eq!(resolve_goto_line(-1, 100), 99);
        assert_eq!(resolve_goto_line(5, 100), 4);
    }

    #[test]
    fn bench_workspace_search_and_matcher() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let sample_file: String = (0..200)
            .map(|i| format!("pub fn handler_{i}(token: &str) -> bool {{ token.contains(\"Bearer\") }}\n"))
            .collect();
        for f in 0..80 {
            fs::write(root.join(format!("src/mod_{f}.rs")), &sample_file).unwrap();
        }

        let matcher = CompiledMatcher::compile(&SearchQuery {
            pattern: "Bearer".into(),
            case_sensitive: true,
            whole_word: true,
            ..Default::default()
        })
        .unwrap();
        let t0 = Instant::now();
        let hits = find_all_matches(&sample_file, &matcher);
        let matcher_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits.len(), 200);

        let cancel = AtomicBool::new(false);
        let t1 = Instant::now();
        let mut files_found = 0usize;
        let summary = search_workspace(
            root,
            &SearchQuery {
                pattern: "Bearer".into(),
                case_sensitive: true,
                ..Default::default()
            },
            &HashMap::new(),
            &cancel,
            |_| files_found += 1,
        )
        .unwrap();
        let ws_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(summary.total_matches, MAX_WORKSPACE_MATCHES);
        assert!(summary.truncated);
        assert!(files_found >= 50);
        assert!(
            matcher_ms < 50.0 && ws_ms < 3000.0,
            "unexpectedly slow search: matcher={matcher_ms:.2}ms workspace={ws_ms:.2}ms"
        );
    }
}
