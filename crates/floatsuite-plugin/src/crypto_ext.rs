//! Extended Rust-native cryptography installed onto `floatsuite.crypto`:
//! - **RSA**: `rsaGenerateKeyPair`, `rsaEncrypt`, `rsaDecrypt`, `rsaSign`, `rsaVerify`
//!   (PKCS#1 v1.5 & OAEP-SHA256; SPKI/PKCS#1 public & PKCS#8/PKCS#1 private PEM keys)
//! - **Chinese GM (国密 SM2 / SM3 / SM4)**:
//!   - `sm3`, `sm3Bytes`
//!   - `sm4EcbEncrypt`, `sm4EcbDecrypt`, `sm4CbcEncrypt`, `sm4CbcDecrypt` (PKCS#7)
//!   - `sm2GenerateKeyPair`, `sm2Encrypt`, `sm2Decrypt` (`c1c3c2` | `c1c2c3`),
//!     `sm2Sign`, `sm2Verify`
//! - **DES / 3DES**:
//!   - `desEcbEncrypt`, `desEcbDecrypt`, `desCbcEncrypt`, `desCbcDecrypt`
//!   - `tripleDesEcbEncrypt`, `tripleDesEcbDecrypt`, `tripleDesCbcEncrypt`, `tripleDesCbcDecrypt`
//! - **OTP (RFC 4226 / RFC 6238)**: `hotp`, `totp`

use std::time::{SystemTime, UNIX_EPOCH};

use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7};
use des::{Des, TdesEde3};
use hmac::{Hmac, Mac};
use rquickjs::function::Opt;
use rquickjs::{Ctx, Function, Object, Result, Value};
use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::signature::{RandomizedSigner as _, SignatureEncoding as _, Verifier as _};
use rsa::{Oaep, Pkcs1v15Encrypt, RsaPrivateKey, RsaPublicKey};
use sha1::Sha1;
use sha2::{Digest as _, Sha256, Sha512};
use sm2::elliptic_curve::common::getrandom::SysRng;
use sm2::elliptic_curve::sec1::ToSec1Point as _;
use sm2::elliptic_curve::Generate as _;
use sm2::pkcs8::{
    DecodePrivateKey as Sm2DecodePrivateKey, DecodePublicKey as Sm2DecodePublicKey,
    EncodePrivateKey as Sm2EncodePrivateKey, EncodePublicKey as Sm2EncodePublicKey,
    LineEnding as Sm2LineEnding,
};
use sm2::pke::{DecryptingKey as Sm2DecryptingKey, EncryptingKey as Sm2EncryptingKey, Mode as Sm2Mode};
use sm3::Sm3;
use sm4::Sm4;

use crate::host_api::{bytes_to_js, throw_err, value_to_bytes};

// ---------------------------------------------------------------------------
// RSA helpers
// ---------------------------------------------------------------------------

fn parse_rsa_public_key(pem: &str) -> std::result::Result<RsaPublicKey, String> {
    let trimmed = pem.trim();
    RsaPublicKey::from_public_key_pem(trimmed)
        .or_else(|_| RsaPublicKey::from_pkcs1_pem(trimmed))
        .map_err(|e| format!("invalid RSA public key PEM: {e}"))
}

fn parse_rsa_private_key(pem: &str) -> std::result::Result<RsaPrivateKey, String> {
    let trimmed = pem.trim();
    RsaPrivateKey::from_pkcs8_pem(trimmed)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(trimmed))
        .map_err(|e| format!("invalid RSA private key PEM: {e}"))
}

fn opt_str_field<'js>(opts: &Option<Value<'js>>, key: &str) -> Result<Option<String>> {
    let Some(v) = opts.as_ref() else {
        return Ok(None);
    };
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let raw: Value = obj.get(key)?;
    if raw.is_undefined() || raw.is_null() {
        return Ok(None);
    }
    if let Some(s) = raw.as_string() {
        Ok(Some(s.to_string()?))
    } else {
        Ok(None)
    }
}

fn opt_u64_field<'js>(opts: &Option<Value<'js>>, key: &str) -> Result<Option<u64>> {
    let Some(v) = opts.as_ref() else {
        return Ok(None);
    };
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let raw: Value = obj.get(key)?;
    if raw.is_undefined() || raw.is_null() {
        return Ok(None);
    }
    if let Some(i) = raw.as_int() {
        return Ok(Some(i.max(0) as u64));
    }
    if let Some(f) = raw.as_float()
        && f.is_finite()
        && f >= 0.0
    {
        return Ok(Some(f as u64));
    }
    Ok(None)
}

fn opt_bool_field<'js>(opts: &Option<Value<'js>>, key: &str) -> Result<Option<bool>> {
    let Some(v) = opts.as_ref() else {
        return Ok(None);
    };
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let raw: Value = obj.get(key)?;
    if raw.is_undefined() || raw.is_null() {
        return Ok(None);
    }
    Ok(raw.as_bool())
}

// ---------------------------------------------------------------------------
// SM2 / SM4 / DES / 3DES helpers
// ---------------------------------------------------------------------------

fn parse_sm2_public_key(input: &str) -> std::result::Result<sm2::PublicKey, String> {
    let trimmed = input.trim();
    if trimmed.starts_with("-----BEGIN") {
        return sm2::PublicKey::from_public_key_pem(trimmed)
            .map_err(|e| format!("invalid SM2 public key PEM: {e}"));
    }
    let clean: String = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let mut bytes = hex::decode(&clean).map_err(|e| format!("invalid SM2 public key hex: {e}"))?;
    if bytes.len() == 64 {
        // Accept raw 64-byte `x || y` by prepending uncompressed SEC1 prefix `0x04`.
        let mut prefixed = Vec::with_capacity(65);
        prefixed.push(0x04);
        prefixed.extend_from_slice(&bytes);
        bytes = prefixed;
    }
    sm2::PublicKey::from_sec1_bytes(&bytes)
        .map_err(|e| format!("invalid SM2 public key point: {e}"))
}

fn parse_sm2_secret_key(input: &str) -> std::result::Result<sm2::SecretKey, String> {
    let trimmed = input.trim();
    if trimmed.starts_with("-----BEGIN") {
        return sm2::SecretKey::from_pkcs8_pem(trimmed)
            .map_err(|e| format!("invalid SM2 private key PEM: {e}"));
    }
    let clean: String = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = hex::decode(&clean).map_err(|e| format!("invalid SM2 private key hex: {e}"))?;
    sm2::SecretKey::from_slice(&bytes).map_err(|e| format!("invalid SM2 private key scalar: {e}"))
}

fn parse_sm2_mode(mode: Option<&str>) -> std::result::Result<Sm2Mode, String> {
    match mode.unwrap_or("c1c3c2").trim().to_ascii_lowercase().as_str() {
        "" | "c1c3c2" | "1" => Ok(Sm2Mode::C1C3C2),
        "c1c2c3" | "0" => Ok(Sm2Mode::C1C2C3),
        other => Err(format!("unsupported SM2 mode '{other}' (expected 'c1c3c2' or 'c1c2c3')")),
    }
}

fn normalize_3des_key(key: &[u8]) -> std::result::Result<[u8; 24], String> {
    match key.len() {
        24 => {
            let mut out = [0u8; 24];
            out.copy_from_slice(key);
            Ok(out)
        }
        16 => {
            // Standard 2-key 3DES (K1 || K2 || K1)
            let mut out = [0u8; 24];
            out[..16].copy_from_slice(key);
            out[16..24].copy_from_slice(&key[..8]);
            Ok(out)
        }
        n => Err(format!("3DES key must be 16 or 24 bytes, got {n}")),
    }
}

// ---------------------------------------------------------------------------
// RFC 4648 Base32 + RFC 4226 HOTP / RFC 6238 TOTP
// ---------------------------------------------------------------------------

fn decode_base32(input: &str) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;
    for ch in input.chars() {
        if ch.is_whitespace() || ch == '-' || ch == '=' {
            continue;
        }
        let val: u32 = match ch.to_ascii_uppercase() {
            'A'..='Z' => (ch.to_ascii_uppercase() as u32) - ('A' as u32),
            '2'..='7' => (ch as u32) - ('2' as u32) + 26,
            other => return Err(format!("invalid Base32 character '{other}'")),
        };
        buffer = (buffer << 5) | val;
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out.push(((buffer >> bits_left) & 0xff) as u8);
        }
    }
    if out.is_empty() {
        return Err("empty Base32 OTP secret".to_owned());
    }
    Ok(out)
}

fn compute_hotp(
    secret: &[u8],
    counter: u64,
    digits: u32,
    algorithm: &str,
) -> std::result::Result<String, String> {
    let counter_bytes = counter.to_be_bytes();
    let hash: Vec<u8> = match algorithm.to_ascii_lowercase().as_str() {
        "" | "sha1" | "sha-1" => {
            let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(secret)
                .map_err(|e| format!("HOTP key error: {e}"))?;
            mac.update(&counter_bytes);
            mac.finalize().into_bytes().to_vec()
        }
        "sha256" | "sha-256" => {
            let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret)
                .map_err(|e| format!("HOTP key error: {e}"))?;
            mac.update(&counter_bytes);
            mac.finalize().into_bytes().to_vec()
        }
        "sha512" | "sha-512" => {
            let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(secret)
                .map_err(|e| format!("HOTP key error: {e}"))?;
            mac.update(&counter_bytes);
            mac.finalize().into_bytes().to_vec()
        }
        other => {
            return Err(format!(
                "unsupported OTP algorithm '{other}' (expected sha1, sha256, or sha512)"
            ));
        }
    };
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin_code = ((u32::from(hash[offset]) & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    let digits = digits.clamp(4, 10);
    let modulus = 10u64.pow(digits);
    let code = u64::from(bin_code) % modulus;
    Ok(format!("{code:0width$}", width = digits as usize))
}

/// Attaches extended RSA, SM2/SM3/SM4, DES/3DES, and TOTP/HOTP functions onto `fs.crypto`.
pub(crate) fn install_crypto_ext<'js>(ctx: &Ctx<'js>, crypto: &Object<'js>) -> Result<()> {
    // ---- RSA ----
    crypto.set(
        "rsaGenerateKeyPair",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, bits_opt: Opt<i32>| -> Result<Value<'js>> {
            let bits = bits_opt.0.unwrap_or(2048).clamp(1024, 4096) as usize;
            let mut os_rng = rsa::rand_core::OsRng;
            let priv_key = RsaPrivateKey::new(&mut os_rng, bits)
                .map_err(|e| throw_err(&ctx, format!("rsaGenerateKeyPair failed: {e}")))?;
            let pub_key = RsaPublicKey::from(&priv_key);
            let priv_pem = priv_key
                .to_pkcs8_pem(LineEnding::LF)
                .map_err(|e| throw_err(&ctx, format!("rsaGenerateKeyPair encode priv: {e}")))?;
            let pub_pem = pub_key
                .to_public_key_pem(LineEnding::LF)
                .map_err(|e| throw_err(&ctx, format!("rsaGenerateKeyPair encode pub: {e}")))?;
            let out = Object::new(ctx)?;
            out.set("publicKeyPem", pub_pem)?;
            out.set("privateKeyPem", priv_pem.as_str())?;
            out.set("bits", bits as i32)?;
            Ok(out.into_value())
        })?,
    )?;

    crypto.set(
        "rsaEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, pub_pem: String, data: Value<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let key = parse_rsa_public_key(&pub_pem).map_err(|e| throw_err(&ctx, e))?;
                let plain = value_to_bytes(&ctx, data)?;
                let padding = opt_str_field(&opts.0, "padding")?
                    .unwrap_or_else(|| "pkcs1".to_owned())
                    .to_ascii_lowercase();
                let mut rng = rsa::rand_core::OsRng;
                let cipher = match padding.as_str() {
                    "" | "pkcs1" | "pkcs1v15" => key
                        .encrypt(&mut rng, Pkcs1v15Encrypt, &plain)
                        .map_err(|e| throw_err(&ctx, format!("rsaEncrypt(pkcs1) failed: {e}")))?,
                    "oaep" | "oaep-sha256" => key
                        .encrypt(&mut rng, Oaep::new::<Sha256>(), &plain)
                        .map_err(|e| throw_err(&ctx, format!("rsaEncrypt(oaep-sha256) failed: {e}")))?,
                    "oaep-sha1" => key
                        .encrypt(&mut rng, Oaep::new::<Sha1>(), &plain)
                        .map_err(|e| throw_err(&ctx, format!("rsaEncrypt(oaep-sha1) failed: {e}")))?,
                    other => {
                        return Err(throw_err(
                            &ctx,
                            format!("unsupported RSA padding '{other}' (expected pkcs1, oaep, oaep-sha256, oaep-sha1)"),
                        ));
                    }
                };
                bytes_to_js(&ctx, &cipher)
            },
        )?,
    )?;

    crypto.set(
        "rsaDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, priv_pem: String, cipher: Value<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let key = parse_rsa_private_key(&priv_pem).map_err(|e| throw_err(&ctx, e))?;
                let ct = value_to_bytes(&ctx, cipher)?;
                let padding = opt_str_field(&opts.0, "padding")?
                    .unwrap_or_else(|| "pkcs1".to_owned())
                    .to_ascii_lowercase();
                let plain = match padding.as_str() {
                    "" | "pkcs1" | "pkcs1v15" => key
                        .decrypt(Pkcs1v15Encrypt, &ct)
                        .map_err(|e| throw_err(&ctx, format!("rsaDecrypt(pkcs1) failed: {e}")))?,
                    "oaep" | "oaep-sha256" => key
                        .decrypt(Oaep::new::<Sha256>(), &ct)
                        .map_err(|e| throw_err(&ctx, format!("rsaDecrypt(oaep-sha256) failed: {e}")))?,
                    "oaep-sha1" => key
                        .decrypt(Oaep::new::<Sha1>(), &ct)
                        .map_err(|e| throw_err(&ctx, format!("rsaDecrypt(oaep-sha1) failed: {e}")))?,
                    other => {
                        return Err(throw_err(
                            &ctx,
                            format!("unsupported RSA padding '{other}' (expected pkcs1, oaep, oaep-sha256, oaep-sha1)"),
                        ));
                    }
                };
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;

    crypto.set(
        "rsaSign",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, priv_pem: String, data: Value<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let key = parse_rsa_private_key(&priv_pem).map_err(|e| throw_err(&ctx, e))?;
                let msg = value_to_bytes(&ctx, data)?;
                let hash = opt_str_field(&opts.0, "hash")?
                    .unwrap_or_else(|| "sha256".to_owned())
                    .to_ascii_lowercase();
                let mut rng = rsa::rand_core::OsRng;
                let sig_bytes: Vec<u8> = match hash.as_str() {
                    "" | "sha256" | "sha-256" => {
                        let signing_key = rsa::pkcs1v15::SigningKey::<Sha256>::new(key);
                        signing_key.sign_with_rng(&mut rng, &msg).to_bytes().to_vec()
                    }
                    "sha1" | "sha-1" => {
                        let signing_key = rsa::pkcs1v15::SigningKey::<Sha1>::new(key);
                        signing_key.sign_with_rng(&mut rng, &msg).to_bytes().to_vec()
                    }
                    "sha512" | "sha-512" => {
                        let signing_key = rsa::pkcs1v15::SigningKey::<Sha512>::new(key);
                        signing_key.sign_with_rng(&mut rng, &msg).to_bytes().to_vec()
                    }
                    other => {
                        return Err(throw_err(
                            &ctx,
                            format!("unsupported RSA sign hash '{other}' (expected sha256, sha1, sha512)"),
                        ));
                    }
                };
                bytes_to_js(&ctx, &sig_bytes)
            },
        )?,
    )?;

    crypto.set(
        "rsaVerify",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             pub_pem: String,
             data: Value<'js>,
             sig: Value<'js>,
             opts: Opt<Value<'js>>|
             -> Result<bool> {
                let key = parse_rsa_public_key(&pub_pem).map_err(|e| throw_err(&ctx, e))?;
                let msg = value_to_bytes(&ctx, data)?;
                let sig_raw = value_to_bytes(&ctx, sig)?;
                let Ok(signature) = rsa::pkcs1v15::Signature::try_from(sig_raw.as_slice()) else {
                    return Ok(false);
                };
                let hash = opt_str_field(&opts.0, "hash")?
                    .unwrap_or_else(|| "sha256".to_owned())
                    .to_ascii_lowercase();
                let ok = match hash.as_str() {
                    "" | "sha256" | "sha-256" => {
                        rsa::pkcs1v15::VerifyingKey::<Sha256>::new(key)
                            .verify(&msg, &signature)
                            .is_ok()
                    }
                    "sha1" | "sha-1" => rsa::pkcs1v15::VerifyingKey::<Sha1>::new(key)
                        .verify(&msg, &signature)
                        .is_ok(),
                    "sha512" | "sha-512" => rsa::pkcs1v15::VerifyingKey::<Sha512>::new(key)
                        .verify(&msg, &signature)
                        .is_ok(),
                    other => {
                        return Err(throw_err(
                            &ctx,
                            format!("unsupported RSA verify hash '{other}' (expected sha256, sha1, sha512)"),
                        ));
                    }
                };
                Ok(ok)
            },
        )?,
    )?;

    // ---- 国密 SM3 ----
    crypto.set(
        "sm3",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sm3::digest(&data)))
        })?,
    )?;
    crypto.set(
        "sm3Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sm3::digest(&data))
        })?,
    )?;

    // ---- 国密 SM4 (ECB / CBC, PKCS#7) ----
    crypto.set(
        "sm4EcbEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let p = value_to_bytes(&ctx, plain)?;
                let enc = ecb::Encryptor::<Sm4>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("sm4EcbEncrypt key error (need 16B): {e}")))?;
                bytes_to_js(&ctx, &enc.encrypt_padded_vec_mut::<Pkcs7>(&p))
            },
        )?,
    )?;
    crypto.set(
        "sm4EcbDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let dec = ecb::Decryptor::<Sm4>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("sm4EcbDecrypt key error (need 16B): {e}")))?;
                let plain = dec
                    .decrypt_padded_vec_mut::<Pkcs7>(&c)
                    .map_err(|e| throw_err(&ctx, format!("sm4EcbDecrypt padding error: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;
    crypto.set(
        "sm4CbcEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let p = value_to_bytes(&ctx, plain)?;
                let enc = cbc::Encryptor::<Sm4>::new_from_slices(&k, &iv_b).map_err(|e| {
                    throw_err(&ctx, format!("sm4CbcEncrypt key/iv error (need 16B/16B): {e}"))
                })?;
                bytes_to_js(&ctx, &enc.encrypt_padded_vec_mut::<Pkcs7>(&p))
            },
        )?,
    )?;
    crypto.set(
        "sm4CbcDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let dec = cbc::Decryptor::<Sm4>::new_from_slices(&k, &iv_b).map_err(|e| {
                    throw_err(&ctx, format!("sm4CbcDecrypt key/iv error (need 16B/16B): {e}"))
                })?;
                let plain = dec
                    .decrypt_padded_vec_mut::<Pkcs7>(&c)
                    .map_err(|e| throw_err(&ctx, format!("sm4CbcDecrypt padding error: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;

    // ---- 国密 SM2 ----
    crypto.set(
        "sm2GenerateKeyPair",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> Result<Value<'js>> {
            let sk = sm2::SecretKey::generate();
            let pk = sk.public_key();
            let priv_hex = hex::encode(sk.to_bytes());
            let pub_hex = hex::encode(pk.to_sec1_point(false).as_bytes());
            let priv_pem = sk
                .to_pkcs8_pem(Sm2LineEnding::LF)
                .map_err(|e| throw_err(&ctx, format!("sm2GenerateKeyPair encode priv: {e}")))?;
            let pub_pem = pk
                .to_public_key_pem(Sm2LineEnding::LF)
                .map_err(|e| throw_err(&ctx, format!("sm2GenerateKeyPair encode pub: {e}")))?;
            let out = Object::new(ctx)?;
            out.set("privateKeyHex", priv_hex)?;
            out.set("publicKeyHex", pub_hex)?;
            out.set("privateKeyPem", priv_pem.as_str())?;
            out.set("publicKeyPem", pub_pem)?;
            Ok(out.into_value())
        })?,
    )?;

    crypto.set(
        "sm2Encrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, pub_key: String, data: Value<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let pk = parse_sm2_public_key(&pub_key).map_err(|e| throw_err(&ctx, e))?;
                let plain = value_to_bytes(&ctx, data)?;
                let mode_str = opt_str_field(&opts.0, "mode")?;
                let mode = parse_sm2_mode(mode_str.as_deref()).map_err(|e| throw_err(&ctx, e))?;
                let der = opt_bool_field(&opts.0, "der")?.unwrap_or(false);
                let enc = Sm2EncryptingKey::new_with_mode(pk, mode);
                let ct = if der {
                    enc.encrypt_der(&mut SysRng, &plain)
                } else {
                    enc.encrypt(&mut SysRng, &plain)
                }
                .map_err(|e| throw_err(&ctx, format!("sm2Encrypt failed: {e}")))?;
                bytes_to_js(&ctx, &ct)
            },
        )?,
    )?;

    crypto.set(
        "sm2Decrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, priv_key: String, cipher: Value<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let sk = parse_sm2_secret_key(&priv_key).map_err(|e| throw_err(&ctx, e))?;
                let ct = value_to_bytes(&ctx, cipher)?;
                let mode_str = opt_str_field(&opts.0, "mode")?;
                let mode = parse_sm2_mode(mode_str.as_deref()).map_err(|e| throw_err(&ctx, e))?;
                let der = opt_bool_field(&opts.0, "der")?.unwrap_or(false);
                let dec = Sm2DecryptingKey::new_with_mode(sk.to_nonzero_scalar(), mode);
                let plain = if der {
                    dec.decrypt_der(&ct)
                } else {
                    dec.decrypt(&ct)
                }
                .map_err(|e| throw_err(&ctx, format!("sm2Decrypt failed: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;

    crypto.set(
        "sm2Sign",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, priv_key: String, data: Value<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                use sm2::dsa::signature::Signer as _;
                let sk = parse_sm2_secret_key(&priv_key).map_err(|e| throw_err(&ctx, e))?;
                let msg = value_to_bytes(&ctx, data)?;
                let user_id = opt_str_field(&opts.0, "userId")?
                    .unwrap_or_else(|| "1234567812345678".to_owned());
                let der = opt_bool_field(&opts.0, "der")?.unwrap_or(false);
                let signing_key = sm2::dsa::SigningKey::new(&user_id, &sk)
                    .map_err(|e| throw_err(&ctx, format!("sm2Sign key error: {e}")))?;
                let sig: sm2::dsa::Signature = signing_key.sign(&msg);
                let out_bytes = if der {
                    sig.to_der().as_bytes().to_vec()
                } else {
                    sig.to_bytes().to_vec()
                };
                bytes_to_js(&ctx, &out_bytes)
            },
        )?,
    )?;

    crypto.set(
        "sm2Verify",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             pub_key: String,
             data: Value<'js>,
             sig: Value<'js>,
             opts: Opt<Value<'js>>|
             -> Result<bool> {
                use sm2::dsa::signature::Verifier as _;
                let pk = parse_sm2_public_key(&pub_key).map_err(|e| throw_err(&ctx, e))?;
                let msg = value_to_bytes(&ctx, data)?;
                let sig_raw = value_to_bytes(&ctx, sig)?;
                let user_id = opt_str_field(&opts.0, "userId")?
                    .unwrap_or_else(|| "1234567812345678".to_owned());
                let verifying_key = sm2::dsa::VerifyingKey::new(&user_id, pk)
                    .map_err(|e| throw_err(&ctx, format!("sm2Verify key error: {e}")))?;
                let parsed = sm2::dsa::Signature::from_slice(&sig_raw)
                    .or_else(|_| sm2::dsa::Signature::from_der(&sig_raw));
                let Ok(signature) = parsed else {
                    return Ok(false);
                };
                Ok(verifying_key.verify(&msg, &signature).is_ok())
            },
        )?,
    )?;

    // ---- DES / 3DES (ECB / CBC, PKCS#7) ----
    crypto.set(
        "desEcbEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let p = value_to_bytes(&ctx, plain)?;
                let enc = ecb::Encryptor::<Des>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("desEcbEncrypt key error (need 8B): {e}")))?;
                bytes_to_js(&ctx, &enc.encrypt_padded_vec_mut::<Pkcs7>(&p))
            },
        )?,
    )?;
    crypto.set(
        "desEcbDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let dec = ecb::Decryptor::<Des>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("desEcbDecrypt key error (need 8B): {e}")))?;
                let plain = dec
                    .decrypt_padded_vec_mut::<Pkcs7>(&c)
                    .map_err(|e| throw_err(&ctx, format!("desEcbDecrypt padding error: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;
    crypto.set(
        "desCbcEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let p = value_to_bytes(&ctx, plain)?;
                let enc = cbc::Encryptor::<Des>::new_from_slices(&k, &iv_b).map_err(|e| {
                    throw_err(&ctx, format!("desCbcEncrypt key/iv error (need 8B/8B): {e}"))
                })?;
                bytes_to_js(&ctx, &enc.encrypt_padded_vec_mut::<Pkcs7>(&p))
            },
        )?,
    )?;
    crypto.set(
        "desCbcDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let dec = cbc::Decryptor::<Des>::new_from_slices(&k, &iv_b).map_err(|e| {
                    throw_err(&ctx, format!("desCbcDecrypt key/iv error (need 8B/8B): {e}"))
                })?;
                let plain = dec
                    .decrypt_padded_vec_mut::<Pkcs7>(&c)
                    .map_err(|e| throw_err(&ctx, format!("desCbcDecrypt padding error: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;

    crypto.set(
        "tripleDesEcbEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k_raw = value_to_bytes(&ctx, key)?;
                let k = normalize_3des_key(&k_raw).map_err(|e| throw_err(&ctx, e))?;
                let p = value_to_bytes(&ctx, plain)?;
                let enc = ecb::Encryptor::<TdesEde3>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("tripleDesEcbEncrypt error: {e}")))?;
                bytes_to_js(&ctx, &enc.encrypt_padded_vec_mut::<Pkcs7>(&p))
            },
        )?,
    )?;
    crypto.set(
        "tripleDesEcbDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k_raw = value_to_bytes(&ctx, key)?;
                let k = normalize_3des_key(&k_raw).map_err(|e| throw_err(&ctx, e))?;
                let c = value_to_bytes(&ctx, cipher)?;
                let dec = ecb::Decryptor::<TdesEde3>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("tripleDesEcbDecrypt error: {e}")))?;
                let plain = dec
                    .decrypt_padded_vec_mut::<Pkcs7>(&c)
                    .map_err(|e| throw_err(&ctx, format!("tripleDesEcbDecrypt padding error: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;
    crypto.set(
        "tripleDesCbcEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k_raw = value_to_bytes(&ctx, key)?;
                let k = normalize_3des_key(&k_raw).map_err(|e| throw_err(&ctx, e))?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let p = value_to_bytes(&ctx, plain)?;
                let enc = cbc::Encryptor::<TdesEde3>::new_from_slices(&k, &iv_b).map_err(|e| {
                    throw_err(&ctx, format!("tripleDesCbcEncrypt key/iv error (need 16/24B + 8B): {e}"))
                })?;
                bytes_to_js(&ctx, &enc.encrypt_padded_vec_mut::<Pkcs7>(&p))
            },
        )?,
    )?;
    crypto.set(
        "tripleDesCbcDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k_raw = value_to_bytes(&ctx, key)?;
                let k = normalize_3des_key(&k_raw).map_err(|e| throw_err(&ctx, e))?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let dec = cbc::Decryptor::<TdesEde3>::new_from_slices(&k, &iv_b).map_err(|e| {
                    throw_err(&ctx, format!("tripleDesCbcDecrypt key/iv error (need 16/24B + 8B): {e}"))
                })?;
                let plain = dec
                    .decrypt_padded_vec_mut::<Pkcs7>(&c)
                    .map_err(|e| throw_err(&ctx, format!("tripleDesCbcDecrypt padding error: {e}")))?;
                bytes_to_js(&ctx, &plain)
            },
        )?,
    )?;

    // ---- TOTP / HOTP (RFC 4226 / RFC 6238) ----
    crypto.set(
        "hotp",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, secret_b32: String, counter: f64, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                if !counter.is_finite() || counter < 0.0 || counter.fract() != 0.0 || counter > u64::MAX as f64 {
                    return Err(throw_err(&ctx, "hotp: counter must be a non-negative integer"));
                }
                let secret = decode_base32(&secret_b32).map_err(|e| throw_err(&ctx, e))?;
                let digits = opt_u64_field(&opts.0, "digits")?.unwrap_or(6) as u32;
                let algo = opt_str_field(&opts.0, "algorithm")?.unwrap_or_else(|| "sha1".to_owned());
                let step = counter as u64;
                let code = compute_hotp(&secret, step, digits, &algo).map_err(|e| throw_err(&ctx, e))?;
                let out = Object::new(ctx)?;
                out.set("code", code)?;
                out.set("counter", step as f64)?;
                Ok(out.into_value())
            },
        )?,
    )?;

    crypto.set(
        "totp",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, secret_b32: String, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let secret = decode_base32(&secret_b32).map_err(|e| throw_err(&ctx, e))?;
                let digits = opt_u64_field(&opts.0, "digits")?.unwrap_or(6) as u32;
                let period = opt_u64_field(&opts.0, "period")?.unwrap_or(30).clamp(1, 3600);
                let algo = opt_str_field(&opts.0, "algorithm")?.unwrap_or_else(|| "sha1".to_owned());
                let now_secs = match opt_u64_field(&opts.0, "timestampMs")? {
                    Some(ms) => ms / 1000,
                    None => SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                };
                let step = now_secs / period;
                let remaining = period - (now_secs % period);
                let code = compute_hotp(&secret, step, digits, &algo).map_err(|e| throw_err(&ctx, e))?;
                let out = Object::new(ctx)?;
                out.set("code", code)?;
                out.set("remainingSecs", remaining as f64)?;
                out.set("period", period as f64)?;
                out.set("step", step as f64)?;
                Ok(out.into_value())
            },
        )?,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use rquickjs::{Context, Runtime};
    use crate::host_api::{ActiveInvocationContext, HookKind, PluginStateStore, install_host_api};

    #[test]
    fn rsa_sm2_sm3_sm4_des_3des_totp_hotp_roundtrip() {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("crypto-ext-test", HookKind::Event, 15_000, None);
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});
        let store = PluginStateStore::new();

        ctx.with(|c| {
            install_host_api(&c, inv, sink, store).expect("install");
            let ok: bool = c
                .eval(
                    r#"(function () {
                        const c = floatsuite.crypto;
                        const e = floatsuite.encoding;

                        // 1) SM3 standard test vector ("abc")
                        const sm3Abc = c.sm3("abc");
                        if (sm3Abc !== "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0") {
                            throw new Error("bad sm3('abc'): " + sm3Abc);
                        }
                        if (c.sm3Bytes("abc").length !== 32) throw new Error("sm3Bytes len");

                        // 2) SM4 ECB & CBC roundtrip
                        const k16 = "0123456789abcdef";
                        const iv16 = "fedcba9876543210";
                        const sm4e = c.sm4EcbEncrypt(k16, "国密SM4测试");
                        if (e.utf8Decode(c.sm4EcbDecrypt(k16, sm4e)) !== "国密SM4测试") throw new Error("sm4 ecb");
                        const sm4c = c.sm4CbcEncrypt(k16, iv16, "FloatSuite-SM4-CBC");
                        if (e.utf8Decode(c.sm4CbcDecrypt(k16, iv16, sm4c)) !== "FloatSuite-SM4-CBC") throw new Error("sm4 cbc");

                        // 3) SM2 keygen + C1C3C2 / C1C2C3 encrypt/decrypt + sign/verify
                        const sm2kp = c.sm2GenerateKeyPair();
                        const ct1 = c.sm2Encrypt(sm2kp.publicKeyHex, "hello-sm2-c1c3c2", { mode: "c1c3c2" });
                        if (e.utf8Decode(c.sm2Decrypt(sm2kp.privateKeyHex, ct1, { mode: "c1c3c2" })) !== "hello-sm2-c1c3c2") {
                            throw new Error("sm2 c1c3c2");
                        }
                        const ct2 = c.sm2Encrypt(sm2kp.publicKeyPem, "hello-sm2-c1c2c3", { mode: "c1c2c3" });
                        if (e.utf8Decode(c.sm2Decrypt(sm2kp.privateKeyPem, ct2, { mode: "c1c2c3" })) !== "hello-sm2-c1c2c3") {
                            throw new Error("sm2 c1c2c3 pem");
                        }
                        const sigSm2 = c.sm2Sign(sm2kp.privateKeyHex, "sign-payload");
                        if (!c.sm2Verify(sm2kp.publicKeyHex, "sign-payload", sigSm2)) throw new Error("sm2 verify failed");
                        if (c.sm2Verify(sm2kp.publicKeyHex, "tampered", sigSm2)) throw new Error("sm2 verify accepted tampered");

                        // 4) DES & 3DES roundtrip (both 16B and 24B keys)
                        const k8 = "12345678";
                        const iv8 = "87654321";
                        const de = c.desEcbEncrypt(k8, "des-msg");
                        if (e.utf8Decode(c.desEcbDecrypt(k8, de)) !== "des-msg") throw new Error("des ecb");
                        const dc = c.desCbcEncrypt(k8, iv8, "des-cbc-msg");
                        if (e.utf8Decode(c.desCbcDecrypt(k8, iv8, dc)) !== "des-cbc-msg") throw new Error("des cbc");
                        const tde = c.tripleDesEcbEncrypt("0123456789abcdef", "3des-2key");
                        if (e.utf8Decode(c.tripleDesEcbDecrypt("0123456789abcdef", tde)) !== "3des-2key") throw new Error("3des 2key");
                        const tdc = c.tripleDesCbcEncrypt("0123456789abcdef01234567", iv8, "3des-3key-cbc");
                        if (e.utf8Decode(c.tripleDesCbcDecrypt("0123456789abcdef01234567", iv8, tdc)) !== "3des-3key-cbc") throw new Error("3des 3key");

                        // 5) RSA 1024 keygen + PKCS1 + OAEP + Sign/Verify
                        const rkp = c.rsaGenerateKeyPair(1024);
                        const rct1 = c.rsaEncrypt(rkp.publicKeyPem, "rsa-pkcs1");
                        if (e.utf8Decode(c.rsaDecrypt(rkp.privateKeyPem, rct1)) !== "rsa-pkcs1") throw new Error("rsa pkcs1");
                        const rct2 = c.rsaEncrypt(rkp.publicKeyPem, "rsa-oaep", { padding: "oaep-sha256" });
                        if (e.utf8Decode(c.rsaDecrypt(rkp.privateKeyPem, rct2, { padding: "oaep-sha256" })) !== "rsa-oaep") throw new Error("rsa oaep");
                        const rsig = c.rsaSign(rkp.privateKeyPem, "rsa-sign-data");
                        if (!c.rsaVerify(rkp.publicKeyPem, "rsa-sign-data", rsig)) throw new Error("rsa verify");
                        if (c.rsaVerify(rkp.publicKeyPem, "other", rsig)) throw new Error("rsa verify tampered");

                        // 6) RFC 4226 HOTP & RFC 6238 TOTP standard vector (secret = "12345678901234567890" -> GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ)
                        const b32 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
                        if (c.hotp(b32, 0).code !== "755224") throw new Error("hotp 0 mismatch");
                        if (c.hotp(b32, 1).code !== "287082") throw new Error("hotp 1 mismatch");
                        const t = c.totp(b32, { timestampMs: 59000, digits: 8 });
                        if (t.code !== "94287082" || t.remainingSecs !== 1) {
                            throw new Error("totp rfc6238 mismatch: " + JSON.stringify(t));
                        }
                        // 10-digit HOTP must not overflow 32-bit modulus; fractional/negative counters must throw.
                        const h10 = c.hotp(b32, 0, { digits: 10 });
                        if (h10.code.length !== 10 || !/^\d{10}$/.test(h10.code)) {
                            throw new Error("bad 10-digit hotp: " + JSON.stringify(h10));
                        }
                        for (const bad of [-1, 1.5, NaN, Infinity]) {
                            let threw = false;
                            try { c.hotp(b32, bad); } catch (_) { threw = true; }
                            if (!threw) throw new Error("hotp must reject invalid counter: " + bad);
                        }
                        return true;
                    })()"#,
                )
                .expect("crypto ext eval");
            assert!(ok);
        });
    }
}
