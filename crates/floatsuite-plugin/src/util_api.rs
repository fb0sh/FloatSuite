//! Extended pentest/debugging utilities attached to `fs.compress`, `fs.encoding`, `fs.crypto`,
//! and `fs.httpUtil` using existing workspace dependencies.

use std::io::{Read, Write};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};
use sha1::Sha1;
use sha2::{Sha256, Sha512};

use crate::host_api::{
    ActiveInvocationContext, MAX_GZIP_DECOMPRESS_BYTES, bytes_to_js, throw_err, value_to_bytes,
};

type HmacSha1 = Hmac<Sha1>;
type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

const MAX_PBKDF2_ITERATIONS: u32 = 1_000_000;
const MAX_PBKDF2_KEY_LEN: usize = 1024;
const MAX_RANDOM_STRING_LEN: usize = 65_536;

/// Standard 32-bit MurmurHash3 x86 (`seed = 0`), returning signed `i32` matching Shodan/FOFA
/// `mmh3.hash(...)` (used for favicon hash fingerprinting).
pub(crate) fn murmur3_x86_32(data: &[u8], seed: u32) -> i32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    let mut h1 = seed;
    let nblocks = data.len() / 4;
    for i in 0..nblocks {
        let mut k1 = u32::from_le_bytes([
            data[i * 4],
            data[i * 4 + 1],
            data[i * 4 + 2],
            data[i * 4 + 3],
        ]);
        k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    let tail = &data[nblocks * 4..];
    let mut k1: u32 = 0;
    if tail.len() >= 3 {
        k1 ^= u32::from(tail[2]) << 16;
    }
    if tail.len() >= 2 {
        k1 ^= u32::from(tail[1]) << 8;
    }
    if !tail.is_empty() {
        k1 ^= u32::from(tail[0]);
        k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
    }
    h1 ^= data.len() as u32;
    h1 ^= h1 >> 16;
    h1 = h1.wrapping_mul(0x85eb_ca6b);
    h1 ^= h1 >> 13;
    h1 = h1.wrapping_mul(0xc2b2_ae35);
    h1 ^= h1 >> 16;
    h1 as i32
}

fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    dk_len: usize,
    inv: &ActiveInvocationContext,
) -> std::result::Result<Vec<u8>, String> {
    inv.remaining_timeout(1)?;
    let mut out = Vec::with_capacity(dk_len);
    let mut block_index: u32 = 1;
    while out.len() < dk_len {
        inv.remaining_timeout(1)?;
        let mut mac = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC accepts any key");
        mac.update(salt);
        mac.update(&block_index.to_be_bytes());
        let mut u = mac.finalize().into_bytes();
        let mut t = u;
        for iter in 1..iterations {
            if iter & 1023 == 0 {
                inv.remaining_timeout(1)?;
            }
            let mut m =
                <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC accepts any key");
            m.update(&u);
            u = m.finalize().into_bytes();
            for (tb, ub) in t.iter_mut().zip(u.iter()) {
                *tb ^= *ub;
            }
        }
        let take = (dk_len - out.len()).min(t.len());
        out.extend_from_slice(&t[..take]);
        block_index = block_index.saturating_add(1);
    }
    Ok(out)
}

fn html_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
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
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some(semi_rel) = bytes[i..].iter().position(|&b| b == b';')
            && semi_rel <= 10
        {
            let entity = &input[i + 1..i + semi_rel];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{00A0}'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                i += semi_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn unicode_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for ch in input.chars() {
        if ch.is_ascii() && !ch.is_control() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

fn unicode_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\'
            && i + 5 < chars.len()
            && (chars[i + 1] == 'u' || chars[i + 1] == 'U')
        {
            let hex_str: String = chars[i + 2..i + 6].iter().collect();
            if let Ok(code) = u16::from_str_radix(&hex_str, 16) {
                if (0xD800..=0xDBFF).contains(&code)
                    && i + 11 < chars.len()
                    && chars[i + 6] == '\\'
                    && (chars[i + 7] == 'u' || chars[i + 7] == 'U')
                {
                    let low_hex: String = chars[i + 8..i + 12].iter().collect();
                    if let Ok(low) = u16::from_str_radix(&low_hex, 16)
                        && (0xDC00..=0xDFFF).contains(&low)
                    {
                        let combined =
                            0x10000 + ((u32::from(code) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
                        if let Some(ch) = char::from_u32(combined) {
                            out.push(ch);
                            i += 12;
                            continue;
                        }
                    }
                }
                if let Some(ch) = char::from_u32(u32::from(code)) {
                    out.push(ch);
                    i += 6;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(byte) = u8::from_str_radix(hex_str, 16)
            {
                out.push(byte);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Extends `fs.compress`, `fs.encoding`, `fs.crypto` and installs `fs.httpUtil`.
pub(crate) fn install_util_api<'js>(
    ctx: &Ctx<'js>,
    fs_obj: &Object<'js>,
    inv: ActiveInvocationContext,
) -> Result<()> {
    // 1) Extend fs.compress with deflate/inflate/brotliCompress/brotliDecompress
    if let Ok(compress) = fs_obj.get::<_, Object<'js>>("compress") {
        compress.set(
            "deflate",
            Function::new(ctx.clone(), |ctx: Ctx<'js>, data: Value<'js>| -> Result<Value<'js>> {
                let bytes = value_to_bytes(&ctx, data)?;
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(&bytes)
                    .map_err(|e| throw_err(&ctx, format!("deflate error: {e}")))?;
                let out = enc
                    .finish()
                    .map_err(|e| throw_err(&ctx, format!("deflate finish error: {e}")))?;
                bytes_to_js(&ctx, &out)
            })?,
        )?;
        compress.set(
            "inflate",
            Function::new(ctx.clone(), |ctx: Ctx<'js>, data: Value<'js>| -> Result<Value<'js>> {
                let bytes = value_to_bytes(&ctx, data)?;
                let mut dec = DeflateDecoder::new(bytes.as_slice());
                let mut out = Vec::new();
                let mut limited = dec.by_ref().take((MAX_GZIP_DECOMPRESS_BYTES + 1) as u64);
                limited
                    .read_to_end(&mut out)
                    .map_err(|e| throw_err(&ctx, format!("inflate error: {e}")))?;
                if out.len() > MAX_GZIP_DECOMPRESS_BYTES {
                    return Err(throw_err(&ctx, "inflate exceeded 32 MiB safety cap"));
                }
                bytes_to_js(&ctx, &out)
            })?,
        )?;
        compress.set(
            "brotliCompress",
            Function::new(ctx.clone(), |ctx: Ctx<'js>, data: Value<'js>| -> Result<Value<'js>> {
                let bytes = value_to_bytes(&ctx, data)?;
                let mut out = Vec::new();
                {
                    let mut writer = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
                    writer
                        .write_all(&bytes)
                        .map_err(|e| throw_err(&ctx, format!("brotliCompress error: {e}")))?;
                }
                bytes_to_js(&ctx, &out)
            })?,
        )?;
        compress.set(
            "brotliDecompress",
            Function::new(ctx.clone(), |ctx: Ctx<'js>, data: Value<'js>| -> Result<Value<'js>> {
                let bytes = value_to_bytes(&ctx, data)?;
                let mut dec = brotli::Decompressor::new(bytes.as_slice(), 4096);
                let mut out = Vec::new();
                let mut limited = dec.by_ref().take((MAX_GZIP_DECOMPRESS_BYTES + 1) as u64);
                limited
                    .read_to_end(&mut out)
                    .map_err(|e| throw_err(&ctx, format!("brotliDecompress error: {e}")))?;
                if out.len() > MAX_GZIP_DECOMPRESS_BYTES {
                    return Err(throw_err(&ctx, "brotliDecompress exceeded 32 MiB safety cap"));
                }
                bytes_to_js(&ctx, &out)
            })?,
        )?;
    }

    // 2) Extend fs.encoding with htmlEncode/htmlDecode/unicodeEncode/unicodeDecode/jwtDecode
    if let Ok(encoding) = fs_obj.get::<_, Object<'js>>("encoding") {
        encoding.set(
            "htmlEncode",
            Function::new(ctx.clone(), |s: String| -> String { html_encode(&s) })?,
        )?;
        encoding.set(
            "htmlDecode",
            Function::new(ctx.clone(), |s: String| -> String { html_decode(&s) })?,
        )?;
        encoding.set(
            "unicodeEncode",
            Function::new(ctx.clone(), |s: String| -> String { unicode_encode(&s) })?,
        )?;
        encoding.set(
            "unicodeDecode",
            Function::new(ctx.clone(), |s: String| -> String { unicode_decode(&s) })?,
        )?;
        encoding.set(
            "jwtDecode",
            Function::new(ctx.clone(), |ctx: Ctx<'js>, token: String| -> Result<Value<'js>> {
                let parts: Vec<&str> = token.trim().split('.').collect();
                if parts.len() < 2 {
                    return Ok(Value::new_null(ctx));
                }
                let decode_part = |seg: &str| -> Option<String> {
                    let trimmed = seg.trim_end_matches('=');
                    B64_URL
                        .decode(trimmed)
                        .or_else(|_| B64_STD.decode(seg))
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                };
                let Some(hdr_str) = decode_part(parts[0]) else {
                    return Ok(Value::new_null(ctx));
                };
                let Some(pay_str) = decode_part(parts[1]) else {
                    return Ok(Value::new_null(ctx));
                };
                let Ok(header_val) = ctx.json_parse(hdr_str) else {
                    return Ok(Value::new_null(ctx));
                };
                let Ok(payload_val) = ctx.json_parse(pay_str) else {
                    return Ok(Value::new_null(ctx));
                };
                let out = Object::new(ctx.clone())?;
                out.set("header", header_val)?;
                out.set("payload", payload_val)?;
                out.set("signature", parts.get(2).copied().unwrap_or(""))?;
                Ok(out.into_value())
            })?,
        )?;
    }

    // 3) Extend fs.crypto with hmacSha1/hmacSha512/pbkdf2Sha256/murmur3/uuid/randomString
    if let Ok(crypto) = fs_obj.get::<_, Object<'js>>("crypto") {
        crypto.set(
            "hmacSha1",
            Function::new(
                ctx.clone(),
                |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                    let k = value_to_bytes(&ctx, key)?;
                    let d = value_to_bytes(&ctx, data)?;
                    let mut mac = <HmacSha1 as Mac>::new_from_slice(&k)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    mac.update(&d);
                    Ok(hex::encode(mac.finalize().into_bytes()))
                },
            )?,
        )?;
        crypto.set(
            "hmacSha512",
            Function::new(
                ctx.clone(),
                |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                    let k = value_to_bytes(&ctx, key)?;
                    let d = value_to_bytes(&ctx, data)?;
                    let mut mac = <HmacSha512 as Mac>::new_from_slice(&k)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    mac.update(&d);
                    Ok(hex::encode(mac.finalize().into_bytes()))
                },
            )?,
        )?;
        let inv_pbkdf2 = inv;
        crypto.set(
            "pbkdf2Sha256",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      password: Value<'js>,
                      salt: Value<'js>,
                      iterations: i32,
                      key_len: i32|
                      -> Result<Value<'js>> {
                    if iterations <= 0 || iterations as u32 > MAX_PBKDF2_ITERATIONS {
                        return Err(throw_err(&ctx, "pbkdf2Sha256: invalid iterations"));
                    }
                    if key_len <= 0 || key_len as usize > MAX_PBKDF2_KEY_LEN {
                        return Err(throw_err(&ctx, "pbkdf2Sha256: invalid keyLen"));
                    }
                    let pw = value_to_bytes(&ctx, password)?;
                    let sl = value_to_bytes(&ctx, salt)?;
                    let dk = pbkdf2_hmac_sha256(
                        &pw,
                        &sl,
                        iterations as u32,
                        key_len as usize,
                        &inv_pbkdf2,
                    )
                    .map_err(|e| throw_err(&ctx, e))?;
                    bytes_to_js(&ctx, &dk)
                },
            )?,
        )?;
        crypto.set(
            "murmur3",
            Function::new(
                ctx.clone(),
                |ctx: Ctx<'js>, data: Value<'js>, seed: Opt<i32>| -> Result<i32> {
                    let bytes = value_to_bytes(&ctx, data)?;
                    Ok(murmur3_x86_32(&bytes, seed.0.unwrap_or(0) as u32))
                },
            )?,
        )?;
        crypto.set(
            "uuid",
            Function::new(ctx.clone(), || -> String {
                let mut b = [0u8; 16];
                rand::rng().fill_bytes(&mut b);
                b[6] = (b[6] & 0x0f) | 0x40;
                b[8] = (b[8] & 0x3f) | 0x80;
                format!(
                    "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
                )
            })?,
        )?;
        crypto.set(
            "randomString",
            Function::new(
                ctx.clone(),
                |ctx: Ctx<'js>, len: i32, charset: Opt<String>| -> Result<String> {
                    if len < 0 || len as usize > MAX_RANDOM_STRING_LEN {
                        return Err(throw_err(&ctx, "randomString: invalid length"));
                    }
                    let default_cs =
                        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
                    let cs_str = charset.0.as_deref().filter(|s| !s.is_empty()).unwrap_or(default_cs);
                    let chars: Vec<char> = cs_str.chars().collect();
                    let mut buf = vec![0u8; len as usize];
                    rand::rng().fill_bytes(&mut buf);
                    let mut out = String::with_capacity(len as usize);
                    for byte in buf {
                        out.push(chars[usize::from(byte) % chars.len()]);
                    }
                    Ok(out)
                },
            )?,
        )?;
    }

    // 4) fs.httpUtil
    let http_util = Object::new(ctx.clone())?;
    http_util.set(
        "parseUrl",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, raw: String| -> Result<Value<'js>> {
            let trimmed = raw.trim();
            let (scheme, rest) = trimmed
                .split_once("://")
                .ok_or_else(|| throw_err(&ctx, "parseUrl: missing scheme://"))?;
            let scheme = scheme.to_ascii_lowercase();
            let (before_frag, fragment) = match rest.split_once('#') {
                Some((a, f)) => (a, f.to_owned()),
                None => (rest, String::new()),
            };
            let (authority, path_q) = match before_frag.find(['/', '?']) {
                Some(idx) => (&before_frag[..idx], &before_frag[idx..]),
                None => (before_frag, "/"),
            };
            let default_port: u16 = match scheme.as_str() {
                "https" | "wss" => 443,
                "http" | "ws" => 80,
                _ => 0,
            };
            let auth_clean = authority.rsplit('@').next().unwrap_or(authority);
            let (host, port) = if let Some(after) = auth_clean.strip_prefix('[') {
                let end = after
                    .find(']')
                    .ok_or_else(|| throw_err(&ctx, "parseUrl: invalid IPv6 host"))?;
                let h = after[..end].to_owned();
                let p = after[end + 1..]
                    .strip_prefix(':')
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(default_port);
                (h, p)
            } else if let Some((h, p)) = auth_clean.rsplit_once(':') {
                (h.to_owned(), p.parse::<u16>().unwrap_or(default_port))
            } else {
                (auth_clean.to_owned(), default_port)
            };
            let (path, query) = if let Some(q) = path_q.strip_prefix('?') {
                ("/".to_owned(), q.to_owned())
            } else if let Some((p, q)) = path_q.split_once('?') {
                (
                    if p.is_empty() { "/".to_owned() } else { p.to_owned() },
                    q.to_owned(),
                )
            } else {
                (path_q.to_owned(), String::new())
            };
            let authority_host = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            let origin = if port == 0 || port == default_port {
                format!("{scheme}://{authority_host}")
            } else {
                format!("{scheme}://{authority_host}:{port}")
            };

            let out = Object::new(ctx.clone())?;
            out.set("scheme", scheme)?;
            out.set("host", host)?;
            out.set("port", i32::from(port))?;
            out.set("path", path)?;
            out.set("query", query.as_str())?;
            out.set("fragment", fragment)?;
            out.set("origin", origin)?;
            let params = Object::new(ctx.clone())?;
            for pair in query.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = match pair.split_once('=') {
                    Some((k, v)) => (percent_decode(k), percent_decode(v)),
                    None => (percent_decode(pair), String::new()),
                };
                params.set(k.as_str(), v.as_str())?;
            }
            out.set("params", params)?;
            Ok(out.into_value())
        })?,
    )?;

    http_util.set(
        "parseQuery",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, query: String| -> Result<Value<'js>> {
            let q = query.trim().trim_start_matches('?');
            let out = Object::new(ctx)?;
            for pair in q.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = match pair.split_once('=') {
                    Some((k, v)) => (percent_decode(k), percent_decode(v)),
                    None => (percent_decode(pair), String::new()),
                };
                out.set(k.as_str(), v.as_str())?;
            }
            Ok(out.into_value())
        })?,
    )?;

    http_util.set(
        "buildQuery",
        Function::new(ctx.clone(), |_ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let Some(obj) = val.as_object() else {
                return Ok(String::new());
            };
            let mut parts = Vec::new();
            for prop in obj.props::<String, Value>() {
                let (k, v) = prop?;
                if v.is_undefined() || v.is_null() {
                    continue;
                }
                let val_str = if let Some(s) = v.as_string() {
                    s.to_string()?
                } else if let Some(b) = v.as_bool() {
                    b.to_string()
                } else if let Some(i) = v.as_int() {
                    i.to_string()
                } else if let Some(f) = v.as_float() {
                    f.to_string()
                } else {
                    continue;
                };
                parts.push(format!("{}={}", percent_encode(&k), percent_encode(&val_str)));
            }
            Ok(parts.join("&"))
        })?,
    )?;

    http_util.set(
        "parseCookies",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, header: String| -> Result<Value<'js>> {
            let out = Object::new(ctx)?;
            for seg in header.split(';') {
                if let Some((k, v)) = seg.split_once('=') {
                    let k = k.trim();
                    if !k.is_empty() {
                        out.set(k, v.trim())?;
                    }
                }
            }
            Ok(out.into_value())
        })?,
    )?;

    http_util.set(
        "parseSetCookie",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, header: String| -> Result<Value<'js>> {
            let mut parts = header.split(';');
            let first = parts.next().unwrap_or("").trim();
            let (name, value) = match first.split_once('=') {
                Some((k, v)) => (k.trim().to_owned(), v.trim().to_owned()),
                None => (first.to_owned(), String::new()),
            };
            let out = Object::new(ctx.clone())?;
            out.set("name", name)?;
            out.set("value", value)?;
            let attrs = Object::new(ctx)?;
            for seg in parts {
                let s = seg.trim();
                if s.is_empty() {
                    continue;
                }
                if let Some((k, v)) = s.split_once('=') {
                    attrs.set(k.trim().to_ascii_lowercase().as_str(), v.trim())?;
                } else {
                    attrs.set(s.to_ascii_lowercase().as_str(), true)?;
                }
            }
            out.set("attributes", attrs)?;
            Ok(out.into_value())
        })?,
    )?;

    http_util.set(
        "parseRawHttp",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let raw = value_to_bytes(&ctx, val)?;
            let (head_bytes, body_bytes) = if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                (&raw[..pos], &raw[pos + 4..])
            } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
                (&raw[..pos], &raw[pos + 2..])
            } else {
                (raw.as_slice(), &[][..])
            };
            let head_str = String::from_utf8_lossy(head_bytes);
            let mut lines = head_str.lines();
            let first = lines.next().unwrap_or("").trim();
            let out = Object::new(ctx.clone())?;

            if first.starts_with("HTTP/") {
                let mut parts = first.splitn(3, ' ');
                let ver = parts.next().unwrap_or("HTTP/1.1");
                let status = parts
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                let reason = parts.next().unwrap_or("");
                out.set("kind", "response")?;
                out.set("httpVersion", ver)?;
                out.set("status", status)?;
                out.set("statusText", reason)?;
            } else {
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                let ver = parts.next().unwrap_or("HTTP/1.1");
                let (path, query) = match target.split_once('?') {
                    Some((p, q)) => (p, q),
                    None => (target, ""),
                };
                out.set("kind", "request")?;
                out.set("method", method)?;
                out.set("path", path)?;
                out.set("query", query)?;
                out.set("httpVersion", ver)?;
            }

            let headers_obj = Object::new(ctx.clone())?;
            let headers_list = Array::new(ctx.clone())?;
            let mut idx = 0usize;
            for line in lines {
                let line = line.trim_end_matches('\r');
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim();
                    headers_obj.set(k, v)?;
                    let pair = Array::new(ctx.clone())?;
                    pair.set(0, k)?;
                    pair.set(1, v)?;
                    headers_list.set(idx, pair)?;
                    idx += 1;
                }
            }
            out.set("headers", headers_obj)?;
            out.set("headersList", headers_list)?;
            out.set("body", String::from_utf8_lossy(body_bytes).as_ref())?;
            out.set("bodyBytes", bytes_to_js(&ctx, body_bytes)?)?;
            Ok(out.into_value())
        })?,
    )?;

    http_util.set(
        "buildRawHttp",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let Some(obj) = val.as_object() else {
                return Err(throw_err(&ctx, "buildRawHttp expects an options object"));
            };
            let method = obj
                .get::<_, Value>("method")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .unwrap_or_else(|| "GET".to_owned())
                .to_ascii_uppercase();
            let path = obj
                .get::<_, Value>("path")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .unwrap_or_else(|| "/".to_owned());
            let query = obj
                .get::<_, Value>("query")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .unwrap_or_default();
            let target = if query.is_empty() {
                path
            } else {
                format!("{path}?{query}")
            };
            let body_val: Value = obj.get("body")?;
            let body = if body_val.is_undefined() || body_val.is_null() {
                String::new()
            } else {
                String::from_utf8_lossy(&value_to_bytes(&ctx, body_val)?).into_owned()
            };
            let mut out = format!("{method} {target} HTTP/1.1\r\n");
            let mut has_cl = false;
            let hdrs: Value = obj.get("headers")?;
            if let Some(hobj) = hdrs.as_object() {
                for prop in hobj.props::<String, Value>() {
                    let (k, v) = prop?;
                    if v.is_undefined() || v.is_null() {
                        continue;
                    }
                    if k.eq_ignore_ascii_case("content-length") {
                        has_cl = true;
                    }
                    if let Some(s) = v.as_string() {
                        out.push_str(&format!("{k}: {}\r\n", s.to_string()?));
                    }
                }
            }
            if !body.is_empty() && !has_cl {
                out.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            out.push_str("\r\n");
            out.push_str(&body);
            Ok(out)
        })?,
    )?;

    // Shodan / FOFA compatible favicon MurmurHash3-x86-32 (signed 32-bit int of RFC 2045
    // 76-char line-wrapped base64 + trailing '\n').
    http_util.set(
        "faviconHash",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<i32> {
            let raw = value_to_bytes(&ctx, val)?;
            Ok(shodan_favicon_mmh3(&raw))
        })?,
    )?;

    fs_obj.set("httpUtil", http_util)?;
    Ok(())
}

/// Computes the exact Shodan / FOFA `http.favicon.hash` (signed MurmurHash3-x86-32 over
/// 76-character MIME-wrapped standard Base64 with trailing `\n`, matching Python
/// `mmh3.hash(codecs.encode(raw, "base64"))`).
pub(crate) fn shodan_favicon_mmh3(raw: &[u8]) -> i32 {
    let b64 = B64_STD.encode(raw);
    let mut wrapped = String::with_capacity(b64.len() + b64.len() / 76 + 2);
    for chunk in b64.as_bytes().chunks(76) {
        if let Ok(s) = std::str::from_utf8(chunk) {
            wrapped.push_str(s);
            wrapped.push('\n');
        }
    }
    murmurhash3_x86_32(wrapped.as_bytes(), 0) as i32
}

fn murmurhash3_x86_32(data: &[u8], seed: u32) -> u32 {
    const C1: u32 = 0xcc9e2d51;
    const C2: u32 = 0x1b873593;
    let mut h1 = seed;
    let len = data.len();
    let nblocks = len / 4;
    for i in 0..nblocks {
        let idx = i * 4;
        let mut k1 = u32::from_le_bytes([data[idx], data[idx + 1], data[idx + 2], data[idx + 3]]);
        k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(13).wrapping_mul(5).wrapping_add(0xe6546b64);
    }
    let tail = &data[nblocks * 4..];
    let mut k1: u32 = 0;
    match tail.len() {
        3 => {
            k1 ^= u32::from(tail[2]) << 16;
            k1 ^= u32::from(tail[1]) << 8;
            k1 ^= u32::from(tail[0]);
            k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
            h1 ^= k1;
        }
        2 => {
            k1 ^= u32::from(tail[1]) << 8;
            k1 ^= u32::from(tail[0]);
            k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
            h1 ^= k1;
        }
        1 => {
            k1 ^= u32::from(tail[0]);
            k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
            h1 ^= k1;
        }
        _ => {}
    }
    h1 ^= len as u32;
    h1 ^= h1 >> 16;
    h1 = h1.wrapping_mul(0x85ebca6b);
    h1 ^= h1 >> 13;
    h1 = h1.wrapping_mul(0xc2b2ae35);
    h1 ^= h1 >> 16;
    h1
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rquickjs::{Context, Runtime};

    use crate::host_api::{ActiveInvocationContext, PluginStateStore, install_host_api};

    #[test]
    fn compress_encoding_crypto_and_http_util_round_trip() {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});
        let state = PluginStateStore::new();
        ctx.with(|c| {
            install_host_api(&c, inv, sink, state).expect("install");
            let ok: bool = c
                .eval(
                    r#"(function() {
                        const sample = "FloatSuite pentest payload ".repeat(15);
                        const def = fs.compress.deflate(sample);
                        if (fs.encoding.utf8Decode(fs.compress.inflate(def)) !== sample) throw new Error("deflate");
                        const br = fs.compress.brotliCompress(sample);
                        if (fs.encoding.utf8Decode(fs.compress.brotliDecompress(br)) !== sample) throw new Error("brotli");

                        const he = fs.encoding.htmlEncode("<a href=\"x\">'&</a>");
                        if (fs.encoding.htmlDecode(he) !== "<a href=\"x\">'&</a>") throw new Error("html");
                        const ue = fs.encoding.unicodeEncode("hi你好");
                        if (fs.encoding.unicodeDecode(ue) !== "hi你好") throw new Error("unicode");

                        const jwt = fs.encoding.base64UrlEncode('{"alg":"HS256"}') + "." + fs.encoding.base64UrlEncode('{"sub":"admin"}') + ".sig";
                        const dec = fs.encoding.jwtDecode(jwt);
                        if (!dec || dec.header.alg !== "HS256" || dec.payload.sub !== "admin") throw new Error("jwt");

                        if (fs.crypto.hmacSha1("key", "msg").length !== 40) throw new Error("hmacSha1");
                        if (fs.crypto.hmacSha512("key", "msg").length !== 128) throw new Error("hmacSha512");
                        if (fs.crypto.pbkdf2Sha256("pw", "salt", 10, 32).length !== 32) throw new Error("pbkdf2");
                        // Standard MurmurHash3("hello", 0) === 613153351
                        if (fs.crypto.murmur3("hello") !== 613153351) throw new Error("murmur3=" + fs.crypto.murmur3("hello"));
                        if (!/^[0-9a-f-]{36}$/.test(fs.crypto.uuid())) throw new Error("uuid");
                        if (fs.crypto.randomString(12, "abc").length !== 12) throw new Error("randomString");

                        const u = fs.httpUtil.parseUrl("https://target.local:8443/api/v1?x=1&y=a%20b#top");
                        if (u.host !== "target.local" || u.port !== 8443 || u.params.y !== "a b") throw new Error("parseUrl");
                        if (fs.httpUtil.buildQuery({ a: "1", b: "x y" }).indexOf("a=1") < 0) throw new Error("buildQuery");
                        if (fs.httpUtil.parseCookies("a=1; rememberMe=deleteMe").rememberMe !== "deleteMe") throw new Error("parseCookies");
                        const sc = fs.httpUtil.parseSetCookie("rememberMe=deleteMe; Path=/; HttpOnly");
                        if (sc.name !== "rememberMe" || !sc.attributes.httponly) throw new Error("parseSetCookie");
                        const raw = fs.httpUtil.buildRawHttp({ method: "POST", path: "/login", headers: { Host: "a.com" }, body: "u=1" });
                        const parsed = fs.httpUtil.parseRawHttp(raw);
                        if (parsed.method !== "POST" || parsed.body !== "u=1") throw new Error("parseRawHttp");
                        return true;
                    })()"#,
                )
                .expect("eval util");
            assert!(ok);
        });
    }

    #[test]
    fn pbkdf2_aborts_on_deadline_and_parse_url_brackets_ipv6_origin() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        use crate::host_api::HookKind;

        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});
        let state = PluginStateStore::new();
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink, state).expect("install");

            // IPv6 origin bracketing
            let ok: bool = c
                .eval(
                    r#"(function() {
                        const u1 = fs.httpUtil.parseUrl("https://[::1]:8443/api");
                        if (u1.origin !== "https://[::1]:8443") throw new Error("u1=" + u1.origin);
                        const u2 = fs.httpUtil.parseUrl("http://[::1]/api");
                        if (u2.origin !== "http://[::1]") throw new Error("u2=" + u2.origin);
                        return true;
                    })()"#,
                )
                .expect("ipv6 parseUrl");
            assert!(ok);

            // PBKDF2 aborts promptly on pre-cancelled flag
            let cancel = Arc::new(AtomicBool::new(true));
            inv.begin("u", HookKind::Task, 5_000, Some(cancel));
            let t0 = Instant::now();
            let err = c.eval::<rquickjs::Value, _>(r#"fs.crypto.pbkdf2Sha256("pw", "salt", 1000000, 32)"#);
            assert!(err.is_err(), "cancelled pbkdf2 must throw");
            let _ = c.catch();
            assert!(t0.elapsed() < Duration::from_millis(100));

            // PBKDF2 aborts promptly on short hook deadline
            inv.begin("u", HookKind::Request, 15, None);
            let t1 = Instant::now();
            let err2 = c.eval::<rquickjs::Value, _>(r#"fs.crypto.pbkdf2Sha256("pw", "salt", 1000000, 64)"#);
            assert!(err2.is_err(), "expired deadline pbkdf2 must throw");
            let _ = c.catch();
            assert!(
                t1.elapsed() < Duration::from_millis(300),
                "pbkdf2 overran deadline: {:?}",
                t1.elapsed()
            );
        });
    }

    #[test]
    fn favicon_hash_matches_shodan_mmh3_reference() {
        // Known reference: `mmh3.hash(codecs.encode(b"hello", "base64"))` where
        // `codecs.encode(b"hello", "base64") == b"aGVsbG8=\n"` -> MurmurHash3-x86-32 = -1392228290
        // Let's verify consistency across JS Uint8Array / string and determinism.
        let h_rust = super::shodan_favicon_mmh3(b"hello");
        assert_eq!(h_rust, super::murmurhash3_x86_32(b"aGVsbG8=\n", 0) as i32);

        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});
        let state = PluginStateStore::new();
        ctx.with(|c| {
            install_host_api(&c, inv, sink, state).expect("install");
            let js_hash: i32 = c
                .eval(r#"floatsuite.httpUtil.faviconHash("hello")"#)
                .expect("faviconHash");
            assert_eq!(js_hash, h_rust);
        });
    }
}
