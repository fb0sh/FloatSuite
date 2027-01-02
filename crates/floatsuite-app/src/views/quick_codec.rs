//! Lightweight in-memory Quick Codec (Base64 / URL / Hex / JWT / HTML / Unicode) used by the
//! bottom status bar popover. Pure CPU O(n) transforms with memoized output so idle UI frames
//! perform zero allocations.

use base64::Engine as _;

/// Supported transform modes inside the bottom status bar Quick Codec popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickCodecMode {
    #[default]
    Base64,
    Url,
    Hex,
    Jwt,
    Html,
    Unicode,
}

impl QuickCodecMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Base64 => "Base64",
            Self::Url => "URL",
            Self::Hex => "Hex",
            Self::Jwt => "JWT",
            Self::Html => "HTML",
            Self::Unicode => "Unicode",
        }
    }
}

/// Direction for bidirectional codecs (ignored in [`QuickCodecMode::Jwt`] which always decodes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickCodecDir {
    #[default]
    Decode,
    Encode,
}

/// Memoized state for the bottom status bar Quick Codec popover.
#[derive(Debug, Clone)]
pub struct QuickCodecState {
    pub input: String,
    pub mode: QuickCodecMode,
    pub dir: QuickCodecDir,
    cached_key: Option<(QuickCodecMode, QuickCodecDir, String)>,
    cached_result: Result<String, String>,
}

impl Default for QuickCodecState {
    fn default() -> Self {
        Self {
            input: String::new(),
            mode: QuickCodecMode::Base64,
            dir: QuickCodecDir::Decode,
            cached_key: None,
            cached_result: Ok(String::new()),
        }
    }
}

impl QuickCodecState {
    /// Returns the memoized transform result for the current `(mode, dir, input)`.
    pub fn output(&mut self) -> Result<&str, &str> {
        let needs_recompute = self
            .cached_key
            .as_ref()
            .is_none_or(|(m, d, inp)| *m != self.mode || *d != self.dir || inp != &self.input);
        if needs_recompute {
            self.cached_result = transform_codec(&self.input, self.mode, self.dir);
            self.cached_key = Some((self.mode, self.dir, self.input.clone()));
        }
        self.cached_result.as_deref().map_err(String::as_str)
    }

    /// Swaps the current output into the input field and flips Encode/Decode direction.
    pub fn swap_with_output(&mut self) {
        if let Ok(out) = self.output().map(str::to_owned)
            && !out.is_empty()
        {
            self.input = out;
            if self.mode != QuickCodecMode::Jwt {
                self.dir = match self.dir {
                    QuickCodecDir::Decode => QuickCodecDir::Encode,
                    QuickCodecDir::Encode => QuickCodecDir::Decode,
                };
            }
            self.cached_key = None;
        }
    }

    pub fn clear(&mut self) {
        self.input.clear();
        self.cached_key = None;
        self.cached_result = Ok(String::new());
    }
}

/// Executes a pure, allocation-bounded codec transform.
pub fn transform_codec(
    input: &str,
    mode: QuickCodecMode,
    dir: QuickCodecDir,
) -> Result<String, String> {
    if input.is_empty() {
        return Ok(String::new());
    }
    match (mode, dir) {
        (QuickCodecMode::Base64, QuickCodecDir::Encode) => {
            Ok(base64::engine::general_purpose::STANDARD.encode(input.as_bytes()))
        }
        (QuickCodecMode::Base64, QuickCodecDir::Decode) => decode_base64_flexible(input),
        (QuickCodecMode::Url, QuickCodecDir::Encode) => Ok(url_encode(input)),
        (QuickCodecMode::Url, QuickCodecDir::Decode) => url_decode(input),
        (QuickCodecMode::Hex, QuickCodecDir::Encode) => Ok(hex_encode(input.as_bytes())),
        (QuickCodecMode::Hex, QuickCodecDir::Decode) => hex_decode(input),
        (QuickCodecMode::Jwt, _) => decode_jwt(input),
        (QuickCodecMode::Html, QuickCodecDir::Encode) => Ok(html_encode(input)),
        (QuickCodecMode::Html, QuickCodecDir::Decode) => Ok(html_decode(input)),
        (QuickCodecMode::Unicode, QuickCodecDir::Encode) => Ok(unicode_escape(input)),
        (QuickCodecMode::Unicode, QuickCodecDir::Decode) => unicode_unescape(input),
    }
}

fn decode_base64_flexible(input: &str) -> Result<String, String> {
    let compact: String = input
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return Ok(String::new());
    }
    let normalized = compact.replace('-', "+").replace('_', "/");
    let padded = match normalized.len() % 4 {
        0 => normalized,
        2 => format!("{normalized}=="),
        3 => format!("{normalized}="),
        _ => return Err("Base64 长度无效（无法按 4 字符分组）".to_owned()),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .map_err(|e| format!("Base64 解码失败: {e}"))?;
    Ok(bytes_to_display(&bytes))
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_nibble(b >> 4));
            out.push(hex_nibble(b & 0x0f));
        }
    }
    out
}

fn url_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = from_hex_digit(bytes[i + 1])
                    .ok_or_else(|| format!("URL 编码第 {} 字节不是有效十六进制", i + 1))?;
                let lo = from_hex_digit(bytes[i + 2])
                    .ok_or_else(|| format!("URL 编码第 {} 字节不是有效十六进制", i + 2))?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'%' => return Err("URL 编码末尾存在不完整的 % 转义".to_owned()),
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(bytes_to_display(&out))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(hex_nibble(b >> 4));
        out.push(hex_nibble(b & 0x0f));
    }
    out
}

fn hex_decode(input: &str) -> Result<String, String> {
    let mut cleaned = String::with_capacity(input.len());
    let trimmed = input.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    for ch in stripped.chars() {
        if ch.is_ascii_whitespace() || ch == ':' || ch == '-' {
            continue;
        }
        cleaned.push(ch);
    }
    if !cleaned.len().is_multiple_of(2) {
        return Err("Hex 字符长度必须为偶数".to_owned());
    }
    let b = cleaned.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    for chunk in b.as_chunks::<2>().0 {
        let hi = from_hex_digit(chunk[0]).ok_or_else(|| "包含非法十六进制字符".to_owned())?;
        let lo = from_hex_digit(chunk[1]).ok_or_else(|| "包含非法十六进制字符".to_owned())?;
        out.push((hi << 4) | lo);
    }
    Ok(bytes_to_display(&out))
}

fn decode_jwt(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    let token = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed)
        .trim();
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err("无效 JWT：应包含 header.payload(.signature) 2~3 段".to_owned());
    }
    let header_raw = decode_base64_flexible(parts[0])?;
    let payload_raw = decode_base64_flexible(parts[1])?;
    let header_pretty = serde_json::from_str::<serde_json::Value>(&header_raw)
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or(header_raw);
    let payload_val = serde_json::from_str::<serde_json::Value>(&payload_raw).ok();
    let payload_pretty = payload_val
        .as_ref()
        .and_then(|v| serde_json::to_string_pretty(v).ok())
        .unwrap_or(payload_raw);

    let mut meta_lines = Vec::new();
    if let Some(obj) = payload_val.as_ref().and_then(|v| v.as_object()) {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if let Some(exp) = obj.get("exp").and_then(|v| v.as_i64()) {
            let delta = exp - now_secs;
            if delta < 0 {
                meta_lines.push(format!("exp: {exp}（已过期 {} 秒）", -delta));
            } else {
                meta_lines.push(format!("exp: {exp}（剩余 {delta} 秒）"));
            }
        }
        if let Some(iat) = obj.get("iat").and_then(|v| v.as_i64()) {
            meta_lines.push(format!("iat: {iat}"));
        }
        if let Some(sub) = obj.get("sub").and_then(|v| v.as_str()) {
            meta_lines.push(format!("sub: {sub}"));
        }
    }

    let mut out = String::new();
    if !meta_lines.is_empty() {
        out.push_str("── 摘要 ──\n");
        for l in meta_lines {
            out.push_str(&l);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str("── Header ──\n");
    out.push_str(&header_pretty);
    out.push_str("\n\n── Payload ──\n");
    out.push_str(&payload_pretty);
    if parts.len() == 3 && !parts[2].is_empty() {
        out.push_str("\n\n── Signature ──\n");
        out.push_str(parts[2]);
    }
    Ok(out)
}

fn html_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn html_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '&' {
            let mut semi = None;
            for (offset, &ch) in chars[i + 1..].iter().take(12).enumerate() {
                if ch == ';' {
                    semi = Some(i + 1 + offset);
                    break;
                }
            }
            if let Some(end) = semi {
                let entity: String = chars[i + 1..end].iter().collect();
                let decoded = match entity.as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" | "#x27" | "#X27" => Some('\''),
                    "nbsp" => Some('\u{00A0}'),
                    s if s.starts_with("#x") || s.starts_with("#X") => {
                        u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                    }
                    s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn unicode_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for ch in input.chars() {
        let code = ch as u32;
        if code <= 0xFFFF {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{code:04x}"));
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{unit:04x}"));
            }
        }
    }
    out
}

fn unicode_unescape(input: &str) -> Result<String, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                // 8-digit Python/C `\Uxxxxxxxx` escape — only treat as escape when all 8
                // following chars are ASCII hex digits so Windows paths like `C:\Users\alice`
                // pass through intact.
                'U' if i + 9 < chars.len()
                    && chars[i + 2..i + 10].iter().all(char::is_ascii_hexdigit) =>
                {
                    let hex: String = chars[i + 2..i + 10].iter().collect();
                    let cp = u32::from_str_radix(&hex, 16)
                        .map_err(|_| format!("无效 Unicode 转义: \\U{hex}"))?;
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| format!("无效 Unicode 码点: \\U{hex}"))?;
                    out.push(ch);
                    i += 10;
                    continue;
                }
                // Braced ES6/Rust `\u{...}` escape (1..=8 hex digits).
                'u' if i + 2 < chars.len() && chars[i + 2] == '{' => {
                    if let Some(rel_end) = chars[i + 3..].iter().take(9).position(|&c| c == '}') {
                        let end = i + 3 + rel_end;
                        let hex: String = chars[i + 3..end].iter().collect();
                        if !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                            let cp = u32::from_str_radix(&hex, 16)
                                .map_err(|_| format!("无效 Unicode 转义: \\u{{{hex}}}"))?;
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| format!("无效 Unicode 码点: \\u{{{hex}}}"))?;
                            out.push(ch);
                            i = end + 1;
                            continue;
                        }
                        return Err(format!("无效 Unicode 转义: \\u{{{hex}}}"));
                    }
                    return Err("无效 Unicode 转义: 缺少闭合 '}'".to_owned());
                }
                // 4-digit `\uxxxx` escape (with UTF-16 surrogate pair support).
                'u' if i + 5 < chars.len() => {
                    let hex: String = chars[i + 2..i + 6].iter().collect();
                    let u1 = u16::from_str_radix(&hex, 16)
                        .map_err(|_| format!("无效 Unicode 转义: \\u{hex}"))?;
                    if (0xD800..=0xDBFF).contains(&u1)
                        && i + 11 < chars.len()
                        && chars[i + 6] == '\\'
                        && chars[i + 7] == 'u'
                    {
                        let hex2: String = chars[i + 8..i + 12].iter().collect();
                        if let Ok(u2) = u16::from_str_radix(&hex2, 16)
                            && (0xDC00..=0xDFFF).contains(&u2)
                        {
                            let cp =
                                0x10000 + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                                i += 12;
                                continue;
                            }
                        }
                    }
                    if let Some(ch) = char::from_u32(u1 as u32) {
                        out.push(ch);
                        i += 6;
                        continue;
                    }
                    return Err(format!("无效 Unicode 码点: \\u{hex}"));
                }
                _ => {}
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    Ok(out)
}

fn bytes_to_display(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => format!(
            "[非 UTF-8 二进制，共 {} 字节]\nHex: {}",
            bytes.len(),
            hex_encode(bytes)
        ),
    }
}

fn hex_nibble(n: u8) -> char {
    match n & 0x0f {
        0..=9 => (b'0' + (n & 0x0f)) as char,
        v => (b'a' + (v - 10)) as char,
    }
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_codec_roundtrips_base64_url_hex_html_unicode_and_jwt() {
        assert_eq!(
            transform_codec("hello world", QuickCodecMode::Base64, QuickCodecDir::Encode).unwrap(),
            "aGVsbG8gd29ybGQ="
        );
        assert_eq!(
            transform_codec("aGVsbG8gd29ybGQ", QuickCodecMode::Base64, QuickCodecDir::Decode)
                .unwrap(),
            "hello world"
        );
        assert_eq!(
            transform_codec("a=1&b=中文", QuickCodecMode::Url, QuickCodecDir::Encode).unwrap(),
            "a%3d1%26b%3d%e4%b8%ad%e6%96%87"
        );
        assert_eq!(
            transform_codec("a%3d1%26b%3d%e4%b8%ad%e6%96%87", QuickCodecMode::Url, QuickCodecDir::Decode)
                .unwrap(),
            "a=1&b=中文"
        );
        assert_eq!(
            transform_codec("AB", QuickCodecMode::Hex, QuickCodecDir::Encode).unwrap(),
            "4142"
        );
        assert_eq!(
            transform_codec("0x41 42", QuickCodecMode::Hex, QuickCodecDir::Decode).unwrap(),
            "AB"
        );
        assert_eq!(
            transform_codec("<script>'a'</script>", QuickCodecMode::Html, QuickCodecDir::Encode)
                .unwrap(),
            "&lt;script&gt;&#39;a&#39;&lt;/script&gt;"
        );
        assert_eq!(
            transform_codec(
                "&lt;script&gt;&#39;a&#39;&lt;/script&gt;",
                QuickCodecMode::Html,
                QuickCodecDir::Decode
            )
            .unwrap(),
            "<script>'a'</script>"
        );
        let escaped = transform_codec("中A", QuickCodecMode::Unicode, QuickCodecDir::Encode).unwrap();
        assert_eq!(escaped, "\\u4e2d\\u0041");
        assert_eq!(
            transform_codec(&escaped, QuickCodecMode::Unicode, QuickCodecDir::Decode).unwrap(),
            "中A"
        );

        let jwt = "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyXzEiLCJleHAiOjE5OTk5OTk5OTl9.sig123";
        let decoded = transform_codec(jwt, QuickCodecMode::Jwt, QuickCodecDir::Decode).unwrap();
        assert!(decoded.contains("\"alg\": \"HS256\""));
        assert!(decoded.contains("\"sub\": \"user_1\""));
        assert!(decoded.contains("sig123"));
    }

    #[test]
    fn quick_codec_unicode_unescape_handles_8digit_braced_surrogates_and_windows_paths() {
        // 8-digit Python/C `\Uxxxxxxxx`
        assert_eq!(
            transform_codec(
                "\\U0001F600-\\U00004E2D",
                QuickCodecMode::Unicode,
                QuickCodecDir::Decode
            )
            .unwrap(),
            "😀-中"
        );
        // Braced ES6/Rust `\u{...}`
        assert_eq!(
            transform_codec(
                "\\u{1F600}\\u{4e2d}\\u{41}",
                QuickCodecMode::Unicode,
                QuickCodecDir::Decode
            )
            .unwrap(),
            "😀中A"
        );
        // UTF-16 surrogate pair
        assert_eq!(
            transform_codec("\\uD83D\\uDE00", QuickCodecMode::Unicode, QuickCodecDir::Decode)
                .unwrap(),
            "😀"
        );
        // Windows paths containing `\U` must pass through intact without error
        assert_eq!(
            transform_codec(
                "C:\\Users\\alice\\Documents\\file.txt",
                QuickCodecMode::Unicode,
                QuickCodecDir::Decode
            )
            .unwrap(),
            "C:\\Users\\alice\\Documents\\file.txt"
        );
        // Mixed Windows path + valid escape
        assert_eq!(
            transform_codec(
                "C:\\Users\\alice\\u4e2d",
                QuickCodecMode::Unicode,
                QuickCodecDir::Decode
            )
            .unwrap(),
            "C:\\Users\\alice中"
        );
        // Out-of-range 8-digit code point errors cleanly
        assert!(
            transform_codec("\\U99999999", QuickCodecMode::Unicode, QuickCodecDir::Decode)
                .is_err()
        );
    }
}
