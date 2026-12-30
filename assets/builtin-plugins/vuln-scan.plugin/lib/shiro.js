// lib/shiro.js —— Shiro rememberMe 密文构造与密钥字典
// Shiro AbstractRememberMeManager.convertPrincipalsToBytes：
//   Java 序列化 → AES-CBC-PKCS7(key, 随机 IV) → 拼接 IV||CT → Base64 → 写入 Cookie: rememberMe=
// 所以构造合法密文 = base64(IV || CBC(CT))。

import { cbcPkcs7Encrypt, selfTest } from "./aes.js";

export function toBytes(x) {
  if (x === null || x === undefined) return new Uint8Array(0);
  if (x instanceof Uint8Array) return x;
  try {
    if (typeof ArrayBuffer !== "undefined" && x instanceof ArrayBuffer) return new Uint8Array(x);
  } catch (e) {}
  if (Array.isArray(x)) return new Uint8Array(x);
  if (typeof x === "string") {
    try {
      const b = floatsuite.encoding.utf8Encode(x);
      if (b instanceof Uint8Array) return b;
      if (typeof b === "string") {
        const out = new Uint8Array(b.length);
        for (let i = 0; i < b.length; i++) out[i] = b.charCodeAt(i) & 0xff;
        return out;
      }
    } catch (e) {}
  }
  return new Uint8Array(0);
}

export function random16() {
  try {
    const b = floatsuite.crypto.randomBytes(16);
    const u = toBytes(b);
    if (u.length === 16) return u;
  } catch (e) {}
  const out = new Uint8Array(16);
  try {
    crypto.getRandomValues(out);
  } catch (e) {
    for (let i = 0; i < 16; i++) out[i] = Math.floor(Math.random() * 256) & 0xff;
  }
  return out;
}

// 随机 16 字节 ASCII 串 → base64：用于「rememberMe 通道存在性」探测（必然解密失败 → deleteMe）
export function randomCookieValue() {
  const raw = random16();
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let s = "";
  for (let i = 0; i < raw.length; i++) s += chars[raw[i] % chars.length];
  try {
    const out = floatsuite.encoding.base64Encode(s);
    if (typeof out === "string" && out) return out;
  } catch (e) {}
  return btoa(s);
}

// 用候选 key（base64 的 16 字节 AES key）加密明文，返回可直接放进 Cookie 的 base64 串
export function encryptRememberMe(keyB64, plaintextBytes) {
  let keyBytes = null;
  try {
    keyBytes = toBytes(floatsuite.encoding.base64Decode(String(keyB64 || "").trim()));
  } catch (e) {
    throw new Error("密钥 base64 解码失败：" + keyB64);
  }
  if (!keyBytes || keyBytes.length !== 16) {
    throw new Error("密钥长度不是 16 字节（AES-128）：" + keyB64);
  }
  const iv = random16();
  const ct = cbcPkcs7Encrypt(keyBytes, iv, toBytes(plaintextBytes));
  const full = new Uint8Array(16 + ct.length);
  full.set(iv, 0);
  full.set(ct, 16);
  try {
    const b64 = floatsuite.encoding.base64Encode(full);
    if (typeof b64 === "string" && b64) return b64;
  } catch (e) {}
  return btoa(String.fromCharCode.apply(null, Array.prototype.slice.call(full)));
}

// 内置默认密钥字典（dicts/keys.txt）+ 用户追加（逗号 / 换行分隔）
// 校验方式：base64 解码后必须正好 16 字节（AES-128），非法条目静默丢弃
export function loadKeys(extraText) {
  let raw = "";
  try {
    raw = String(floatsuite.bundle.readText("dicts/keys.txt") || "");
  } catch (e) {
    raw = "";
  }
  const all = raw + "\n" + String(extraText || "");
  const out = [];
  const seen = {};
  for (const line of all.split(/[\s,;]+/)) {
    const k = String(line || "").trim();
    if (!k || k.charAt(0) === "#") continue;
    if (!/^[A-Za-z0-9+/]+={0,2}$/.test(k)) continue;
    // 22 字符（缺省填充）补成 24；其余长度按原样解码后校验
    const fixed = k.length === 22 ? k + "==" : k;
    if (seen[fixed]) continue;
    seen[fixed] = 1;
    try {
      const bytes = toBytes(floatsuite.encoding.base64Decode(fixed));
      if (!bytes || bytes.length !== 16) continue;
    } catch (e) {
      continue;
    }
    out.push(fixed);
  }
  return out;
}

export { selfTest };
