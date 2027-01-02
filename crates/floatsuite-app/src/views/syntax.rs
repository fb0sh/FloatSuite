//! Fast, zero-dependency line-oriented syntax highlighter using Winc's exact Light & Dark
//! color palettes (`LIGHT_TOKENS.syntax` / `DARK_TOKENS.syntax`).

use std::ops::Range;
use std::path::Path;

use cpui::Color;

/// Recognized file languages for syntax highlighting and status-bar display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxLang {
    Toml,
    Json,
    JavaScript,
    Rust,
    Python,
    Yaml,
    Shell,
    Markdown,
    Html,
    Css,
    FormUrlEncoded,
    Http,
    Plain,
}

impl SyntaxLang {
    /// Infers syntax language from a file's extension or filename without heap allocation.
    pub fn from_path(path: &Path) -> Self {
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if ext.eq_ignore_ascii_case("toml") {
                return Self::Toml;
            }
            if ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("jsonc") {
                return Self::Json;
            }
            if ext.eq_ignore_ascii_case("js")
                || ext.eq_ignore_ascii_case("mjs")
                || ext.eq_ignore_ascii_case("cjs")
                || ext.eq_ignore_ascii_case("ts")
                || ext.eq_ignore_ascii_case("tsx")
                || ext.eq_ignore_ascii_case("jsx")
                || ext.eq_ignore_ascii_case("plugin")
            {
                return Self::JavaScript;
            }
            if ext.eq_ignore_ascii_case("rs") {
                return Self::Rust;
            }
            if ext.eq_ignore_ascii_case("py") || ext.eq_ignore_ascii_case("pyi") {
                return Self::Python;
            }
            if ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml") {
                return Self::Yaml;
            }
            if ext.eq_ignore_ascii_case("sh")
                || ext.eq_ignore_ascii_case("bash")
                || ext.eq_ignore_ascii_case("zsh")
                || ext.eq_ignore_ascii_case("fish")
            {
                return Self::Shell;
            }
            if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown") {
                return Self::Markdown;
            }
            if ext.eq_ignore_ascii_case("html")
                || ext.eq_ignore_ascii_case("htm")
                || ext.eq_ignore_ascii_case("xml")
                || ext.eq_ignore_ascii_case("svg")
                || ext.eq_ignore_ascii_case("xhtml")
            {
                return Self::Html;
            }
            if ext.eq_ignore_ascii_case("css")
                || ext.eq_ignore_ascii_case("scss")
                || ext.eq_ignore_ascii_case("less")
            {
                return Self::Css;
            }
            if ext.eq_ignore_ascii_case("http") {
                return Self::Http;
            }
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("dockerfile")
            || (name.len() >= 2 && name.as_bytes()[name.len() - 2..].eq_ignore_ascii_case(b"rc"))
        {
            Self::Shell
        } else {
            Self::Plain
        }
    }

    /// Short uppercase language badge displayed in the Winc-style bottom status bar.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Toml => "TOML",
            Self::Json => "JSON",
            Self::JavaScript => "JavaScript",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::Yaml => "YAML",
            Self::Shell => "Shell",
            Self::Markdown => "Markdown",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::FormUrlEncoded => "Form",
            Self::Http => "HTTP",
            Self::Plain => "纯文本",
        }
    }
}

/// Semantic syntax token kinds mapped to Winc's exact Light/Dark syntax palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Normal,
    Keyword,
    String,
    Number,
    Comment,
    Section,
    Property,
    Function,
    Type,
}

/// A highlighted slice of a single source line (`byte_range` relative to line start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: Range<usize>,
    pub kind: TokenKind,
}

/// Maps a [`TokenKind`] to Winc's exact Light/Dark palette color + italic flag.
pub fn token_style(kind: TokenKind, is_dark: bool) -> (Color, bool) {
    if is_dark {
        match kind {
            TokenKind::Normal => (Color::hex(0xbcbec4), false),
            TokenKind::Keyword => (Color::hex(0xcf8e6d), false),
            TokenKind::String => (Color::hex(0x6aab73), false),
            TokenKind::Number => (Color::hex(0x2aacb8), false),
            TokenKind::Comment => (Color::hex(0x7a7e85), true),
            TokenKind::Section => (Color::hex(0xb3ae60), false),
            TokenKind::Property => (Color::hex(0xc77dbb), false),
            TokenKind::Function => (Color::hex(0x56a8f5), false),
            TokenKind::Type => (Color::hex(0x56a8f5), false),
        }
    } else {
        match kind {
            TokenKind::Normal => (Color::hex(0x080808), false),
            TokenKind::Keyword => (Color::hex(0x0033b3), false),
            TokenKind::String => (Color::hex(0x057414), false),
            TokenKind::Number => (Color::hex(0x1750eb), false),
            TokenKind::Comment => (Color::hex(0x767676), true),
            TokenKind::Section => (Color::hex(0x736207), false),
            TokenKind::Property => (Color::hex(0x871094), false),
            TokenKind::Function => (Color::hex(0x00627a), false),
            TokenKind::Type => (Color::hex(0x00627a), false),
        }
    }
}

/// Tokenizes a single line (without trailing `\n`) into non-overlapping, covering spans.
pub fn highlight_line(lang: SyntaxLang, line: &str, out: &mut Vec<HighlightSpan>) {
    out.clear();
    if line.is_empty() {
        return;
    }
    match lang {
        SyntaxLang::Toml => highlight_toml(line, out),
        SyntaxLang::Json => highlight_json(line, out),
        SyntaxLang::JavaScript => highlight_code(line, is_js_keyword, is_js_builtin, "//", out),
        SyntaxLang::Rust => highlight_code(line, is_rust_keyword, is_rust_type, "//", out),
        SyntaxLang::Python => highlight_code(line, is_py_keyword, is_py_builtin, "#", out),
        SyntaxLang::Yaml => highlight_yaml(line, out),
        SyntaxLang::Shell => highlight_code(line, is_sh_keyword, is_no_builtin, "#", out),
        SyntaxLang::Markdown => highlight_markdown(line, out),
        SyntaxLang::Html => highlight_html(line, out),
        SyntaxLang::Css => highlight_css(line, out),
        SyntaxLang::FormUrlEncoded => highlight_form(line, out),
        SyntaxLang::Http => highlight_http(line, out),
        SyntaxLang::Plain => out.push(HighlightSpan {
            range: 0..line.len(),
            kind: TokenKind::Normal,
        }),
    }
}

/// Scans an HTTP request/response message once to determine the 0-based line index where the
/// body begins (the line after the first blank separator line) and the body's [`SyntaxLang`]
/// inferred from `Content-Type` and content sniffing.
pub fn detect_http_body_section(text: &str) -> (usize, SyntaxLang) {
    let mut content_type: Option<&str> = None;
    let mut body_start_line: Option<usize> = None;
    let mut first_body_line: Option<&str> = None;

    for (idx, raw_line) in text.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(start) = body_start_line {
            if idx >= start && !line.trim().is_empty() {
                first_body_line = Some(line.trim_start());
                break;
            }
            continue;
        }
        if line.is_empty() {
            body_start_line = Some(idx + 1);
            continue;
        }
        if let Some(colon) = line.find(':')
            && line[..colon].trim().eq_ignore_ascii_case("content-type")
        {
            content_type = Some(line[colon + 1..].trim());
        }
    }

    let Some(start) = body_start_line else {
        return (usize::MAX, SyntaxLang::Plain);
    };

    let lang = if let Some(ct) = content_type {
        if contains_ascii_ci(ct, b"json") {
            SyntaxLang::Json
        } else if contains_ascii_ci(ct, b"html")
            || contains_ascii_ci(ct, b"xml")
            || contains_ascii_ci(ct, b"svg")
        {
            SyntaxLang::Html
        } else if contains_ascii_ci(ct, b"javascript") || contains_ascii_ci(ct, b"ecmascript") {
            SyntaxLang::JavaScript
        } else if contains_ascii_ci(ct, b"css") {
            SyntaxLang::Css
        } else if contains_ascii_ci(ct, b"x-www-form-urlencoded") {
            SyntaxLang::FormUrlEncoded
        } else {
            sniff_body_lang(first_body_line)
        }
    } else {
        sniff_body_lang(first_body_line)
    };

    (start, lang)
}

fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let h = haystack.as_bytes();
    if needle_lower.is_empty() || h.len() < needle_lower.len() {
        return false;
    }
    h.windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn sniff_body_lang(first_line: Option<&str>) -> SyntaxLang {
    let Some(line) = first_line else {
        return SyntaxLang::Plain;
    };
    if line.starts_with('{') || line.starts_with('[') {
        SyntaxLang::Json
    } else if line.starts_with("<!")
        || line.starts_with("<?")
        || (line.starts_with('<') && line.contains('>'))
    {
        SyntaxLang::Html
    } else {
        SyntaxLang::Plain
    }
}

/// Highlights one line of an HTTP request/response document using `highlight_http` for the
/// start-line & headers and `body_lang` for body lines at or after `body_start_line`.
pub fn highlight_http_document_line(
    line_idx: usize,
    line: &str,
    body_start_line: usize,
    body_lang: SyntaxLang,
    out: &mut Vec<HighlightSpan>,
) {
    if line_idx < body_start_line {
        highlight_line(SyntaxLang::Http, line, out);
    } else {
        highlight_line(body_lang, line, out);
    }
}

fn push_span(out: &mut Vec<HighlightSpan>, range: Range<usize>, kind: TokenKind) {
    if range.start >= range.end {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.kind == kind
        && last.range.end == range.start
    {
        last.range.end = range.end;
        return;
    }
    out.push(HighlightSpan { range, kind });
}

fn highlight_toml(line: &str, out: &mut Vec<HighlightSpan>) {
    let bytes = line.as_bytes();
    let trimmed_start = bytes.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(bytes.len());
    if trimmed_start < bytes.len() && bytes[trimmed_start] == b'#' {
        push_span(out, 0..line.len(), TokenKind::Comment);
        return;
    }
    if trimmed_start < bytes.len() && bytes[trimmed_start] == b'[' {
        // Section header `[tools]` or `[[array]]` up to `#` comment
        let comment_at = find_unquoted_byte(line, b'#').unwrap_or(line.len());
        push_span(out, 0..trimmed_start, TokenKind::Normal);
        push_span(out, trimmed_start..comment_at, TokenKind::Section);
        push_span(out, comment_at..line.len(), TokenKind::Comment);
        return;
    }

    // Key = Value
    let mut i = 0;
    if let Some(eq_idx) = find_unquoted_byte(line, b'=') {
        push_span(out, 0..eq_idx, TokenKind::Normal);
        push_span(out, eq_idx..eq_idx + 1, TokenKind::Normal);
        i = eq_idx + 1;
    }
    highlight_value_expr(line, i, Some(b'#'), out);
}

fn highlight_yaml(line: &str, out: &mut Vec<HighlightSpan>) {
    let bytes = line.as_bytes();
    let trimmed_start = bytes.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(bytes.len());
    if trimmed_start < bytes.len() && bytes[trimmed_start] == b'#' {
        push_span(out, 0..line.len(), TokenKind::Comment);
        return;
    }
    if let Some(colon) = find_unquoted_byte(line, b':') {
        push_span(out, 0..trimmed_start, TokenKind::Normal);
        push_span(out, trimmed_start..colon, TokenKind::Property);
        push_span(out, colon..colon + 1, TokenKind::Normal);
        highlight_value_expr(line, colon + 1, Some(b'#'), out);
    } else {
        highlight_value_expr(line, 0, Some(b'#'), out);
    }
}

fn highlight_json(line: &str, out: &mut Vec<HighlightSpan>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            let end = scan_quoted(bytes, i, b'"');
            // Peek ahead for `:` to distinguish JSON property keys from string values.
            let mut j = end;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let kind = if j < bytes.len() && bytes[j] == b':' {
                TokenKind::Property
            } else {
                TokenKind::String
            };
            push_span(out, i..end, kind);
            i = end;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            push_span(out, i..bytes.len(), TokenKind::Comment);
            break;
        } else if b.is_ascii_digit()
            || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let end = scan_number(bytes, i);
            push_span(out, i..end, TokenKind::Number);
            i = end;
        } else if b.is_ascii_alphabetic() {
            let end = scan_ident(bytes, i);
            let word = &line[i..end];
            let kind = if matches!(word, "true" | "false" | "null") {
                TokenKind::Keyword
            } else {
                TokenKind::Normal
            };
            push_span(out, i..end, kind);
            i = end;
        } else {
            let run_start = i;
            i = next_char_boundary(line, i);
            while i < bytes.len() {
                let nb = bytes[i];
                if nb == b'"'
                    || (nb == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/')
                    || nb.is_ascii_digit()
                    || (nb == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
                    || nb.is_ascii_alphabetic()
                {
                    break;
                }
                i = next_char_boundary(line, i);
            }
            push_span(out, run_start..i, TokenKind::Normal);
        }
    }
}

fn highlight_value_expr(line: &str, start: usize, comment_ch: Option<u8>, out: &mut Vec<HighlightSpan>) {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if comment_ch == Some(b) {
            push_span(out, i..bytes.len(), TokenKind::Comment);
            break;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted(bytes, i, b);
            push_span(out, i..end, TokenKind::String);
            i = end;
        } else if b.is_ascii_digit()
            || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let end = scan_number(bytes, i);
            push_span(out, i..end, TokenKind::Number);
            i = end;
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let end = scan_ident(bytes, i);
            let word = &line[i..end];
            let kind = if matches!(word, "true" | "false" | "null" | "yes" | "no" | "inf" | "nan") {
                TokenKind::Keyword
            } else {
                TokenKind::Normal
            };
            push_span(out, i..end, kind);
            i = end;
        } else {
            let run_start = i;
            i = next_char_boundary(line, i);
            while i < bytes.len() {
                let nb = bytes[i];
                if comment_ch == Some(nb)
                    || nb == b'"'
                    || nb == b'\''
                    || nb.is_ascii_digit()
                    || (nb == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
                    || nb.is_ascii_alphabetic()
                    || nb == b'_'
                {
                    break;
                }
                i = next_char_boundary(line, i);
            }
            push_span(out, run_start..i, TokenKind::Normal);
        }
    }
}

fn highlight_code(
    line: &str,
    is_keyword: fn(&str) -> bool,
    is_type_or_builtin: fn(&str) -> bool,
    line_comment: &str,
    out: &mut Vec<HighlightSpan>,
) {
    let bytes = line.as_bytes();
    let lc = line_comment.as_bytes();
    let lc0 = lc.first().copied();
    let mut i = 0;
    while i < bytes.len() {
        if !lc.is_empty() && bytes[i..].starts_with(lc) {
            push_span(out, i..bytes.len(), TokenKind::Comment);
            break;
        }
        let b = bytes[i];
        if b == b'"' || b == b'\'' || b == b'`' {
            let end = scan_quoted(bytes, i, b);
            push_span(out, i..end, TokenKind::String);
            i = end;
        } else if b.is_ascii_digit() {
            let end = scan_number(bytes, i);
            push_span(out, i..end, TokenKind::Number);
            i = end;
        } else if b == b'@' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
            let end = scan_ident(bytes, i + 1);
            push_span(out, i..end, TokenKind::Section);
            i = end;
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let end = scan_ident(bytes, i);
            let word = &line[i..end];
            let kind = if is_keyword(word) {
                TokenKind::Keyword
            } else if is_type_or_builtin(word) {
                TokenKind::Type
            } else if end < bytes.len() && bytes[end] == b'(' {
                TokenKind::Function
            } else {
                TokenKind::Normal
            };
            push_span(out, i..end, kind);
            i = end;
        } else {
            let run_start = i;
            i = next_char_boundary(line, i);
            while i < bytes.len() {
                let nb = bytes[i];
                if lc0 == Some(nb) && bytes[i..].starts_with(lc) {
                    break;
                }
                if nb == b'"'
                    || nb == b'\''
                    || nb == b'`'
                    || nb.is_ascii_digit()
                    || nb.is_ascii_alphabetic()
                    || nb == b'_'
                    || (nb == b'@' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic())
                {
                    break;
                }
                i = next_char_boundary(line, i);
            }
            push_span(out, run_start..i, TokenKind::Normal);
        }
    }
}

fn highlight_markdown(line: &str, out: &mut Vec<HighlightSpan>) {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        push_span(out, 0..line.len(), TokenKind::Keyword);
        return;
    }
    if trimmed.starts_with("```") {
        push_span(out, 0..line.len(), TokenKind::Comment);
        return;
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let end = scan_quoted(bytes, i, b'`');
            push_span(out, i..end, TokenKind::String);
            i = end;
        } else {
            let next_bt = line[i..].find('`').map(|p| i + p).unwrap_or(bytes.len());
            push_span(out, i..next_bt, TokenKind::Normal);
            i = next_bt;
        }
    }
}

fn highlight_http(line: &str, out: &mut Vec<HighlightSpan>) {
    if line.starts_with('#') {
        push_span(out, 0..line.len(), TokenKind::Comment);
        return;
    }
    // Response status line: `HTTP/1.1 200 OK` / `HTTP/2 404 Not Found`
    if (line.starts_with("HTTP/") || line.starts_with("http/"))
        && let Some(sp1) = line.find(' ')
    {
        push_span(out, 0..sp1, TokenKind::Comment);
        let rest_start = sp1;
        let code_start = line[rest_start..]
            .find(|c: char| !c.is_ascii_whitespace())
            .map(|p| rest_start + p)
            .unwrap_or(line.len());
        push_span(out, rest_start..code_start, TokenKind::Normal);
        let code_end = line[code_start..]
            .find(' ')
            .map(|p| code_start + p)
            .unwrap_or(line.len());
        let code_str = &line[code_start..code_end];
        let status_kind = match code_str.as_bytes().first().copied() {
            Some(b'2') => TokenKind::String,
            Some(b'3') => TokenKind::Keyword,
            Some(b'4') => TokenKind::Section,
            Some(b'5') => TokenKind::Property,
            _ => TokenKind::Number,
        };
        push_span(out, code_start..line.len(), status_kind);
        return;
    }
    // Request line: `GET /api/v1/login?user=admin HTTP/1.1`
    if let Some(sp1) = line.find(' ') {
        let first = &line[..sp1];
        if matches!(
            first,
            "GET"
                | "POST"
                | "PUT"
                | "DELETE"
                | "PATCH"
                | "HEAD"
                | "OPTIONS"
                | "CONNECT"
                | "TRACE"
        ) {
            push_span(out, 0..sp1, TokenKind::Keyword);
            let after_method = &line[sp1..];
            let ver_pos = after_method
                .rfind(" HTTP/")
                .or_else(|| after_method.rfind(" http/"))
                .map(|p| sp1 + p);
            let target_end = ver_pos.unwrap_or(line.len());
            // Highlight path vs `?query=val` inside request target
            let target_slice = &line[sp1..target_end];
            if let Some(q_rel) = target_slice.find('?') {
                let q_abs = sp1 + q_rel;
                push_span(out, sp1..q_abs, TokenKind::Normal);
                push_span(out, q_abs..q_abs + 1, TokenKind::Comment);
                highlight_form_range(line, q_abs + 1, target_end, out);
            } else {
                push_span(out, sp1..target_end, TokenKind::Normal);
            }
            if let Some(vp) = ver_pos {
                push_span(out, vp..line.len(), TokenKind::Comment);
            }
            return;
        }
    }
    // HTTP header line: `Header-Name: value`
    if let Some(colon) = line.find(':') {
        let header = &line[..colon];
        if !header.is_empty()
            && header
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            push_span(out, 0..colon, TokenKind::Property);
            push_span(out, colon..colon + 1, TokenKind::Comment);
            push_span(out, colon + 1..line.len(), TokenKind::String);
            return;
        }
    }
    push_span(out, 0..line.len(), TokenKind::Normal);
}

fn highlight_form(line: &str, out: &mut Vec<HighlightSpan>) {
    highlight_form_range(line, 0, line.len(), out);
}

fn highlight_form_range(line: &str, start: usize, end: usize, out: &mut Vec<HighlightSpan>) {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < end {
        if bytes[i] == b'&' {
            push_span(out, i..i + 1, TokenKind::Comment);
            i += 1;
            continue;
        }
        let seg_end = line[i..end].find('&').map(|p| i + p).unwrap_or(end);
        if let Some(eq_rel) = line[i..seg_end].find('=') {
            let eq = i + eq_rel;
            push_span(out, i..eq, TokenKind::Property);
            push_span(out, eq..eq + 1, TokenKind::Comment);
            push_span(out, eq + 1..seg_end, TokenKind::String);
        } else {
            push_span(out, i..seg_end, TokenKind::Property);
        }
        i = seg_end;
    }
}

fn highlight_html(line: &str, out: &mut Vec<HighlightSpan>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            let end = line[i..]
                .find("-->")
                .map(|p| i + p + 3)
                .unwrap_or(bytes.len());
            push_span(out, i..end, TokenKind::Comment);
            i = end;
            continue;
        }
        if bytes[i] == b'<' {
            let tag_start = i;
            i += 1;
            if i < bytes.len() && (bytes[i] == b'/' || bytes[i] == b'!' || bytes[i] == b'?') {
                i += 1;
            }
            let name_start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
            {
                i += 1;
            }
            push_span(out, tag_start..name_start, TokenKind::Comment);
            push_span(out, name_start..i, TokenKind::Keyword);

            // Attributes inside tag up to `>`
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'>' {
                    push_span(out, i..i + 1, TokenKind::Comment);
                    i += 1;
                    break;
                }
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    push_span(out, i..i + 2, TokenKind::Comment);
                    i += 2;
                    break;
                }
                if b.is_ascii_whitespace() {
                    let s = i;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    push_span(out, s..i, TokenKind::Normal);
                } else if b == b'"' || b == b'\'' {
                    let end = scan_quoted(bytes, i, b);
                    push_span(out, i..end, TokenKind::String);
                    i = end;
                } else if b == b'=' {
                    push_span(out, i..i + 1, TokenKind::Comment);
                    i += 1;
                    // Unquoted attribute value (e.g. `lang=en` / `charset=utf-8`)
                    if i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\'' && bytes[i] != b'>'
                    {
                        let vs = i;
                        while i < bytes.len()
                            && !bytes[i].is_ascii_whitespace()
                            && bytes[i] != b'>'
                        {
                            i += 1;
                        }
                        push_span(out, vs..i, TokenKind::String);
                    }
                } else if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'@') {
                    let ns = i;
                    while i < bytes.len()
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'-' | b'_' | b':' | b'.' | b'@'))
                    {
                        i += 1;
                    }
                    debug_assert!(i > ns, "highlight_html attribute loop must advance");
                    if i == ns {
                        i = next_char_boundary(line, i);
                    }
                    push_span(out, ns..i, TokenKind::Property);
                } else {
                    let next = next_char_boundary(line, i);
                    push_span(out, i..next, TokenKind::Normal);
                    i = next;
                }
            }
        } else {
            let next_lt = line[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            push_span(out, i..next_lt, TokenKind::Normal);
            i = next_lt;
        }
    }
}

fn highlight_css(line: &str, out: &mut Vec<HighlightSpan>) {
    let trimmed = line.trim_start();
    if trimmed.starts_with("/*") || trimmed.starts_with('*') {
        push_span(out, 0..line.len(), TokenKind::Comment);
        return;
    }
    if let Some(colon) = find_unquoted_byte(line, b':')
        && !line[..colon].contains('{')
        && line.contains(';')
    {
        push_span(out, 0..colon, TokenKind::Property);
        push_span(out, colon..colon + 1, TokenKind::Comment);
        highlight_value_expr(line, colon + 1, None, out);
        return;
    }
    if line.contains('{') {
        let brace = line.find('{').unwrap_or(line.len());
        push_span(out, 0..brace, TokenKind::Keyword);
        push_span(out, brace..line.len(), TokenKind::Normal);
        return;
    }
    highlight_value_expr(line, 0, None, out);
}

fn find_unquoted_byte(line: &str, needle: u8) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = scan_quoted(bytes, i, b);
            continue;
        }
        if b == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn scan_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && quote != b'\'' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'_'))
    {
        i += 1;
    }
    i
}

fn scan_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

#[inline]
fn is_no_builtin(_word: &str) -> bool {
    false
}

#[inline]
fn is_js_keyword(word: &str) -> bool {
    matches!(
        word,
        "export"
            | "import"
            | "from"
            | "default"
            | "const"
            | "let"
            | "var"
            | "function"
            | "return"
            | "if"
            | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "break"
            | "continue"
            | "try"
            | "catch"
            | "finally"
            | "throw"
            | "new"
            | "typeof"
            | "instanceof"
            | "in"
            | "of"
            | "async"
            | "await"
            | "class"
            | "extends"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "this"
    )
}

#[inline]
fn is_js_builtin(word: &str) -> bool {
    matches!(
        word,
        "fs" | "console"
            | "JSON"
            | "Math"
            | "Object"
            | "Array"
            | "String"
            | "Number"
            | "Boolean"
            | "RegExp"
            | "Date"
            | "Uint8Array"
            | "Map"
            | "Set"
            | "Promise"
            | "Error"
    )
}

#[inline]
fn is_rust_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "for"
            | "in"
            | "while"
            | "loop"
            | "if"
            | "else"
            | "match"
            | "return"
            | "use"
            | "mod"
            | "crate"
            | "super"
            | "self"
            | "Self"
            | "const"
            | "static"
            | "type"
            | "where"
            | "async"
            | "await"
            | "move"
            | "ref"
            | "true"
            | "false"
            | "as"
            | "unsafe"
    )
}

#[inline]
fn is_rust_type(word: &str) -> bool {
    matches!(
        word,
        "String"
            | "Vec"
            | "Option"
            | "Result"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "Path"
            | "PathBuf"
            | "Box"
            | "Arc"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "bool"
            | "str"
    )
}

#[inline]
fn is_py_keyword(word: &str) -> bool {
    matches!(
        word,
        "def"
            | "class"
            | "return"
            | "if"
            | "elif"
            | "else"
            | "for"
            | "while"
            | "in"
            | "not"
            | "and"
            | "or"
            | "import"
            | "from"
            | "as"
            | "try"
            | "except"
            | "finally"
            | "raise"
            | "with"
            | "yield"
            | "lambda"
            | "pass"
            | "break"
            | "continue"
            | "True"
            | "False"
            | "None"
            | "async"
            | "await"
    )
}

#[inline]
fn is_py_builtin(word: &str) -> bool {
    matches!(
        word,
        "print"
            | "len"
            | "range"
            | "dict"
            | "list"
            | "set"
            | "str"
            | "int"
            | "float"
            | "bytes"
            | "open"
    )
}

#[inline]
fn is_sh_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "do"
            | "done"
            | "while"
            | "case"
            | "esac"
            | "export"
            | "local"
            | "function"
            | "return"
            | "echo"
            | "cd"
            | "set"
            | "exit"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_toml_section_strings_booleans_and_comments() {
        let mut spans = Vec::new();
        highlight_line(SyntaxLang::Toml, "[tools]", &mut spans);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].kind, TokenKind::Section);

        highlight_line(SyntaxLang::Toml, "rust = \"1.97.1\" # pin", &mut spans);
        assert!(spans.iter().any(|s| s.kind == TokenKind::String && &("rust = \"1.97.1\" # pin")[s.range.clone()] == "\"1.97.1\""));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Comment));

        highlight_line(SyntaxLang::Toml, "strict_upstream_tls = true", &mut spans);
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
    }

    #[test]
    fn highlights_json_keys_and_js_keywords() {
        let mut spans = Vec::new();
        highlight_line(SyntaxLang::Json, r#"  "ok": true, "n": 42"#, &mut spans);
        assert!(spans.iter().any(|s| s.kind == TokenKind::Property));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Number));

        highlight_line(SyntaxLang::JavaScript, "export function onRequest(req) {}", &mut spans);
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Function));
    }

    #[test]
    fn highlights_http_request_response_headers_and_html_body() {
        let resp = "HTTP/1.1 200 OK\nContent-Type: text/html; charset=utf-8\n\n<html lang=en>\n  <meta charset=\"utf-8\">\n</html>";
        let (body_start, body_lang) = detect_http_body_section(resp);
        assert_eq!(body_start, 3);
        assert_eq!(body_lang, SyntaxLang::Html);

        let mut spans = Vec::new();
        highlight_http_document_line(0, "HTTP/1.1 200 OK", body_start, body_lang, &mut spans);
        assert!(spans.iter().any(|s| s.kind == TokenKind::Comment));
        assert!(spans.iter().any(|s| s.kind == TokenKind::String));

        highlight_http_document_line(
            1,
            "Content-Type: text/html; charset=utf-8",
            body_start,
            body_lang,
            &mut spans,
        );
        assert!(spans.iter().any(|s| s.kind == TokenKind::Property));
        assert!(spans.iter().any(|s| s.kind == TokenKind::String));

        highlight_http_document_line(3, "<html lang=en>", body_start, body_lang, &mut spans);
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Property));
        assert!(spans.iter().any(|s| s.kind == TokenKind::String));

        highlight_http_document_line(
            0,
            "GET /search?q=1&p=2 HTTP/1.1",
            usize::MAX,
            SyntaxLang::Plain,
            &mut spans,
        );
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Property));
        assert!(spans.iter().any(|s| s.kind == TokenKind::String));
    }
}
