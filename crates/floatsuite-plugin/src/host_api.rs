//! Rust-native `globalThis.fs` acceleration API injected into QuickJS contexts:
//! `fs.crypto`, `fs.encoding`, `fs.compress`, and `fs.log`.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes128Gcm, Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hmac::{Hmac, Mac};
use md5::Md5;
use rand::RngCore;
use rquickjs::function::Opt;
use rquickjs::{ArrayBuffer, Ctx, Error, Exception, Function, Object, Result, TypedArray, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

use crate::runtime::LogSink;
use crate::types::PluginLogLevel;

/// Maximum decompressed size allowed for `fs.compress.gzipDecompress` (32 MiB) to prevent zip bombs.
const MAX_GZIP_DECOMPRESS_BYTES: usize = 32 * 1024 * 1024;
/// Maximum size allowed for `fs.crypto.randomBytes` (1 MiB).
const MAX_RANDOM_BYTES: usize = 1024 * 1024;

/// Shared active-plugin ID slot updated before each invocation so `fs.log.*` attributes logs
/// to the currently executing plugin.
#[derive(Clone, Default)]
pub(crate) struct ActivePluginTag {
    inner: Arc<Mutex<String>>,
}

impl ActivePluginTag {
    pub(crate) fn set(&self, plugin_id: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.clear();
            guard.push_str(plugin_id);
        }
    }

    pub(crate) fn get(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
}

/// Converts a JS `string`, `Uint8Array`, or `ArrayBuffer` into owned Rust bytes.
pub(crate) fn value_to_bytes<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<Vec<u8>> {
    if let Some(s) = val.as_string() {
        return Ok(s.to_string()?.into_bytes());
    }
    if let Some(obj) = val.as_object() {
        if let Ok(ta) = TypedArray::<u8>::from_object(obj.clone()) {
            // SAFETY: No JS executes while we immediately copy the underlying bytes into a `Vec`.
            let bytes = unsafe { ta.as_bytes() }.map(|s| s.to_vec()).unwrap_or_default();
            return Ok(bytes);
        }
        if let Some(ab) = ArrayBuffer::from_object(obj.clone()) {
            // SAFETY: No JS executes while we immediately copy the underlying bytes into a `Vec`.
            let bytes = unsafe { ab.as_bytes() }.map(|s| s.to_vec()).unwrap_or_default();
            return Ok(bytes);
        }
    }
    Err(Exception::throw_type(
        ctx,
        "expected string, Uint8Array, or ArrayBuffer",
    ))
}

fn bytes_to_js<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
    Ok(TypedArray::<u8>::new_copy(ctx.clone(), bytes)?.into_value())
}

fn throw_err<'js>(ctx: &Ctx<'js>, msg: impl AsRef<str>) -> Error {
    Exception::throw_message(ctx, msg.as_ref())
}

/// Installs `globalThis.fs` (`crypto`, `encoding`, `compress`, `log`) on `ctx`.
pub(crate) fn install_host_api<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    log_sink: LogSink,
) -> Result<()> {
    let fs_obj = Object::new(ctx.clone())?;
    fs_obj.set("crypto", build_crypto_obj(ctx)?)?;
    fs_obj.set("encoding", build_encoding_obj(ctx)?)?;
    fs_obj.set("compress", build_compress_obj(ctx)?)?;
    fs_obj.set("log", build_log_obj(ctx, active_plugin, log_sink)?)?;
    ctx.globals().set("fs", fs_obj)?;
    Ok(())
}

fn build_crypto_obj<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    obj.set(
        "md5",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Md5::digest(&data)))
        })?,
    )?;
    obj.set(
        "md5Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Md5::digest(&data))
        })?,
    )?;
    obj.set(
        "sha1",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sha1::digest(&data)))
        })?,
    )?;
    obj.set(
        "sha1Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sha1::digest(&data))
        })?,
    )?;
    obj.set(
        "sha256",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sha256::digest(&data)))
        })?,
    )?;
    obj.set(
        "sha256Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sha256::digest(&data))
        })?,
    )?;
    obj.set(
        "sha512",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sha512::digest(&data)))
        })?,
    )?;
    obj.set(
        "sha512Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sha512::digest(&data))
        })?,
    )?;

    obj.set(
        "hmacSha1",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                let k = value_to_bytes(&ctx, key)?;
                let d = value_to_bytes(&ctx, data)?;
                let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("hmacSha1 key error: {e}")))?;
                mac.update(&d);
                Ok(hex::encode(mac.finalize().into_bytes()))
            },
        )?,
    )?;
    obj.set(
        "hmacSha256",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                let k = value_to_bytes(&ctx, key)?;
                let d = value_to_bytes(&ctx, data)?;
                let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("hmacSha256 key error: {e}")))?;
                mac.update(&d);
                Ok(hex::encode(mac.finalize().into_bytes()))
            },
        )?,
    )?;
    obj.set(
        "hmacSha512",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                let k = value_to_bytes(&ctx, key)?;
                let d = value_to_bytes(&ctx, data)?;
                let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("hmacSha512 key error: {e}")))?;
                mac.update(&d);
                Ok(hex::encode(mac.finalize().into_bytes()))
            },
        )?,
    )?;

    obj.set(
        "aesCbcEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let p = value_to_bytes(&ctx, plain)?;
                let out = aes_cbc_encrypt(&k, &iv_b, &p).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesCbcDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let out = aes_cbc_decrypt(&k, &iv_b, &c).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesEcbEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let p = value_to_bytes(&ctx, plain)?;
                let out = aes_ecb_encrypt(&k, &p).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesEcbDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let out = aes_ecb_decrypt(&k, &c).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesGcmEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             key: Value<'js>,
             nonce: Value<'js>,
             plain: Value<'js>,
             aad: Opt<Value<'js>>|
             -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let n = value_to_bytes(&ctx, nonce)?;
                let p = value_to_bytes(&ctx, plain)?;
                let a = match aad.0 {
                    Some(v) if !v.is_null() && !v.is_undefined() => value_to_bytes(&ctx, v)?,
                    _ => Vec::new(),
                };
                let out = aes_gcm_encrypt(&k, &n, &p, &a).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesGcmDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             key: Value<'js>,
             nonce: Value<'js>,
             cipher: Value<'js>,
             aad: Opt<Value<'js>>|
             -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let n = value_to_bytes(&ctx, nonce)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let a = match aad.0 {
                    Some(v) if !v.is_null() && !v.is_undefined() => value_to_bytes(&ctx, v)?,
                    _ => Vec::new(),
                };
                let out = aes_gcm_decrypt(&k, &n, &c, &a).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "randomBytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, len: usize| -> Result<Value<'js>> {
            if len > MAX_RANDOM_BYTES {
                return Err(throw_err(
                    &ctx,
                    format!("randomBytes length {len} exceeds maximum {MAX_RANDOM_BYTES}"),
                ));
            }
            let mut buf = vec![0u8; len];
            rand::rng().fill_bytes(&mut buf);
            bytes_to_js(&ctx, &buf)
        })?,
    )?;

    Ok(obj)
}

fn build_encoding_obj<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    obj.set(
        "base64Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(B64_STD.encode(data))
        })?,
    )?;
    obj.set(
        "base64Decode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
            let decoded = B64_STD
                .decode(cleaned)
                .map_err(|e| throw_err(&ctx, format!("base64Decode error: {e}")))?;
            bytes_to_js(&ctx, &decoded)
        })?,
    )?;
    obj.set(
        "base64UrlEncode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(B64_URL.encode(data))
        })?,
    )?;
    obj.set(
        "base64UrlDecode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            let cleaned: String = input
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '=')
                .collect();
            let decoded = B64_URL
                .decode(cleaned)
                .map_err(|e| throw_err(&ctx, format!("base64UrlDecode error: {e}")))?;
            bytes_to_js(&ctx, &decoded)
        })?,
    )?;
    obj.set(
        "hexEncode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(data))
        })?,
    )?;
    obj.set(
        "hexDecode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
            let decoded = hex::decode(cleaned)
                .map_err(|e| throw_err(&ctx, format!("hexDecode error: {e}")))?;
            bytes_to_js(&ctx, &decoded)
        })?,
    )?;
    obj.set(
        "urlEncode",
        Function::new(ctx.clone(), |input: String| -> String {
            percent_encode(&input)
        })?,
    )?;
    obj.set(
        "urlDecode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<String> {
            percent_decode(&input).map_err(|e| throw_err(&ctx, e))
        })?,
    )?;
    obj.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            bytes_to_js(&ctx, input.as_bytes())
        })?,
    )?;
    obj.set(
        "utf8Decode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(String::from_utf8_lossy(&data).into_owned())
        })?,
    )?;

    Ok(obj)
}

fn build_compress_obj<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    obj.set(
        "gzipCompress",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&data)
                .map_err(|e| throw_err(&ctx, format!("gzipCompress error: {e}")))?;
            let out = enc
                .finish()
                .map_err(|e| throw_err(&ctx, format!("gzipCompress finish error: {e}")))?;
            bytes_to_js(&ctx, &out)
        })?,
    )?;
    obj.set(
        "gzipDecompress",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            let dec = GzDecoder::new(data.as_slice());
            let mut out = Vec::new();
            let mut limited = dec.take((MAX_GZIP_DECOMPRESS_BYTES + 1) as u64);
            limited
                .read_to_end(&mut out)
                .map_err(|e| throw_err(&ctx, format!("gzipDecompress error: {e}")))?;
            if out.len() > MAX_GZIP_DECOMPRESS_BYTES {
                return Err(throw_err(
                    &ctx,
                    format!("gzipDecompress exceeded {MAX_GZIP_DECOMPRESS_BYTES} byte limit"),
                ));
            }
            bytes_to_js(&ctx, &out)
        })?,
    )?;

    Ok(obj)
}

fn build_log_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    log_sink: LogSink,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    let install = |level: PluginLogLevel, name: &str| -> Result<()> {
        let tag = active_plugin.clone();
        let sink = Arc::clone(&log_sink);
        obj.set(
            name,
            Function::new(ctx.clone(), move |msg: String| {
                let id = tag.get();
                sink(&id, level, msg);
            })?,
        )?;
        Ok(())
    };

    install(PluginLogLevel::Info, "info")?;
    install(PluginLogLevel::Warn, "warn")?;
    install(PluginLogLevel::Error, "error")?;
    Ok(obj)
}

fn aes_cbc_encrypt(key: &[u8], iv: &[u8], plain: &[u8]) -> std::result::Result<Vec<u8>, String> {
    if iv.len() != 16 {
        return Err(format!("aesCbcEncrypt requires 16-byte IV, got {}", iv.len()));
    }
    match key.len() {
        16 => Ok(cbc::Encryptor::<Aes128>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        24 => Ok(cbc::Encryptor::<Aes192>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        32 => Ok(cbc::Encryptor::<Aes256>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], cipher: &[u8]) -> std::result::Result<Vec<u8>, String> {
    if iv.len() != 16 {
        return Err(format!("aesCbcDecrypt requires 16-byte IV, got {}", iv.len()));
    }
    match key.len() {
        16 => cbc::Decryptor::<Aes128>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesCbcDecrypt padding error: {e}")),
        24 => cbc::Decryptor::<Aes192>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesCbcDecrypt padding error: {e}")),
        32 => cbc::Decryptor::<Aes256>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesCbcDecrypt padding error: {e}")),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_ecb_encrypt(key: &[u8], plain: &[u8]) -> std::result::Result<Vec<u8>, String> {
    match key.len() {
        16 => Ok(ecb::Encryptor::<Aes128>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        24 => Ok(ecb::Encryptor::<Aes192>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        32 => Ok(ecb::Encryptor::<Aes256>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_ecb_decrypt(key: &[u8], cipher: &[u8]) -> std::result::Result<Vec<u8>, String> {
    match key.len() {
        16 => ecb::Decryptor::<Aes128>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesEcbDecrypt padding error: {e}")),
        24 => ecb::Decryptor::<Aes192>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesEcbDecrypt padding error: {e}")),
        32 => ecb::Decryptor::<Aes256>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesEcbDecrypt padding error: {e}")),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_gcm_encrypt(
    key: &[u8],
    nonce: &[u8],
    plain: &[u8],
    aad: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!(
            "aesGcmEncrypt requires 12-byte nonce, got {}",
            nonce.len()
        ));
    }
    let nonce_arr = Nonce::from_slice(nonce);
    let payload = Payload { msg: plain, aad };
    match key.len() {
        16 => Aes128Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt(nonce_arr, payload)
            .map_err(|e| format!("aesGcmEncrypt failed: {e}")),
        32 => Aes256Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt(nonce_arr, payload)
            .map_err(|e| format!("aesGcmEncrypt failed: {e}")),
        n => Err(format!("AES-GCM key must be 16 or 32 bytes, got {n}")),
    }
}

fn aes_gcm_decrypt(
    key: &[u8],
    nonce: &[u8],
    cipher: &[u8],
    aad: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!(
            "aesGcmDecrypt requires 12-byte nonce, got {}",
            nonce.len()
        ));
    }
    let nonce_arr = Nonce::from_slice(nonce);
    let payload = Payload { msg: cipher, aad };
    match key.len() {
        16 => Aes128Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt(nonce_arr, payload)
            .map_err(|_| "aesGcmDecrypt authentication failed".to_string()),
        32 => Aes256Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt(nonce_arr, payload)
            .map_err(|_| "aesGcmDecrypt authentication failed".to_string()),
        n => Err(format!("AES-GCM key must be 16 or 32 bytes, got {n}")),
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn percent_decode(input: &str) -> std::result::Result<String, String> {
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
                let hi = hex_nibble(bytes[i + 1])
                    .ok_or_else(|| format!("invalid percent-encoding at offset {i}"))?;
                let lo = hex_nibble(bytes[i + 2])
                    .ok_or_else(|| format!("invalid percent-encoding at offset {i}"))?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'%' => return Err(format!("truncated percent-encoding at offset {i}")),
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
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
    use rquickjs::{Context, Runtime};

    #[test]
    fn crypto_encoding_compress_roundtrips() {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let logs_ref = Arc::clone(&logs);
        let sink: LogSink = Arc::new(move |id, _lvl, msg| {
            logs_ref.lock().expect("lock").push(format!("{id}:{msg}"));
        });
        let tag = ActivePluginTag::default();
        tag.set("crypto-test");

        ctx.with(|ctx| {
            install_host_api(&ctx, tag, sink).expect("install host api");
            let ok: bool = ctx
                .eval(
                    r#"
                    (() => {
                        if (fs.crypto.md5("hello") !== "5d41402abc4b2a76b9719d911017c592") throw new Error("md5");
                        if (fs.crypto.sha1("hello") !== "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d") throw new Error("sha1");
                        if (fs.crypto.sha256("hello") !== "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824") throw new Error("sha256");
                        if (fs.crypto.hmacSha256("key", "The quick brown fox jumps over the lazy dog") !== "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8") throw new Error("hmac");

                        const key16 = "0123456789abcdef";
                        const iv16 = "fedcba9876543210";
                        const cbc = fs.crypto.aesCbcEncrypt(key16, iv16, "FloatSuite!");
                        if (fs.encoding.utf8Decode(fs.crypto.aesCbcDecrypt(key16, iv16, cbc)) !== "FloatSuite!") throw new Error("cbc");

                        const ecb = fs.crypto.aesEcbEncrypt(key16, "secret-block");
                        if (fs.encoding.utf8Decode(fs.crypto.aesEcbDecrypt(key16, ecb)) !== "secret-block") throw new Error("ecb");

                        const nonce12 = "123456789012";
                        const gcm = fs.crypto.aesGcmEncrypt(key16, nonce12, "gcm-msg", "aad-1");
                        if (fs.encoding.utf8Decode(fs.crypto.aesGcmDecrypt(key16, nonce12, gcm, "aad-1")) !== "gcm-msg") throw new Error("gcm");

                        if (fs.crypto.randomBytes(16).length !== 16) throw new Error("rand");

                        const b64 = fs.encoding.base64Encode("a+b/c=");
                        if (fs.encoding.utf8Decode(fs.encoding.base64Decode(b64)) !== "a+b/c=") throw new Error("b64");
                        const b64u = fs.encoding.base64UrlEncode("hello?world");
                        if (fs.encoding.utf8Decode(fs.encoding.base64UrlDecode(b64u)) !== "hello?world") throw new Error("b64u");
                        const hx = fs.encoding.hexEncode("AB");
                        if (hx !== "4142" || fs.encoding.utf8Decode(fs.encoding.hexDecode(hx)) !== "AB") throw new Error("hex");
                        const enc = fs.encoding.urlEncode("a b&c=1");
                        if (fs.encoding.urlDecode(enc) !== "a b&c=1") throw new Error("url");

                        const gz = fs.compress.gzipCompress("hello gzip ".repeat(20));
                        if (fs.encoding.utf8Decode(fs.compress.gzipDecompress(gz)) !== "hello gzip ".repeat(20)) throw new Error("gzip");

                        fs.log.info("all-ok");
                        return true;
                    })()
                "#,
                )
                .expect("eval crypto test");
            assert!(ok);
        });

        assert_eq!(logs.lock().expect("lock").as_slice(), &["crypto-test:all-ok"]);
    }
}
