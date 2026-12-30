/**
 * Codec 纯 JS 编解码库（无宿主依赖，可在 QuickJS 与 Node 中直接运行）。
 * 所有文本编码均按 UTF-8 字节处理；错误输入抛出带中文说明的 Error。
 */

export const MAX_CODEC_INPUT_CHARS = 2 * 1024 * 1024;
export const MAX_DETECT_CHARS = 65536;
export const MAX_AUTO_OUTPUT_CHARS = 256 * 1024;
const MAX_AUTO_STEPS_CAP = 8;

function toText(input) {
  return input == null ? '' : String(input);
}

function assertInputSize(str) {
  if (str.length > MAX_CODEC_INPUT_CHARS) {
    throw new Error(`输入内容过大（超过 ${MAX_CODEC_INPUT_CHARS.toLocaleString()} 字符），请分段处理`);
  }
}

/** 零分配统计 Unicode 码点数（正确处理代理对） */
export function countCodePoints(input) {
  const str = toText(input);
  let count = 0;
  for (let i = 0; i < str.length; i++) {
    const code = str.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff && i + 1 < str.length) {
      const next = str.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) i++;
    }
    count++;
  }
  return count;
}

/** 零分配统计 UTF-8 字节数 */
export function utf8ByteLength(input) {
  const str = toText(input);
  let bytes = 0;
  for (let i = 0; i < str.length; i++) {
    let code = str.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = i + 1 < str.length ? str.charCodeAt(i + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        i++;
        continue;
      }
      code = 0xfffd;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      code = 0xfffd;
    }
    if (code < 0x80) bytes += 1;
    else if (code < 0x800) bytes += 2;
    else bytes += 3;
  }
  return bytes;
}

/* ------------------------------ UTF-8 ------------------------------ */

export function utf8Encode(input) {
  const str = toText(input);
  const bytes = [];
  for (let i = 0; i < str.length; i++) {
    let code = str.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = i + 1 < str.length ? str.charCodeAt(i + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        code = 0x10000 + ((code - 0xd800) << 10) + (next - 0xdc00);
        i++;
      } else {
        code = 0xfffd;
      }
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      code = 0xfffd;
    }

    if (code < 0x80) {
      bytes.push(code);
    } else if (code < 0x800) {
      bytes.push(0xc0 | (code >> 6), 0x80 | (code & 0x3f));
    } else if (code < 0x10000) {
      bytes.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f));
    } else {
      bytes.push(
        0xf0 | (code >> 18),
        0x80 | ((code >> 12) & 0x3f),
        0x80 | ((code >> 6) & 0x3f),
        0x80 | (code & 0x3f),
      );
    }
  }
  return new Uint8Array(bytes);
}

export function utf8Decode(bytes) {
  let out = '';
  let i = 0;
  const len = bytes.length;
  while (i < len) {
    const b0 = bytes[i++];
    if (b0 < 0x80) {
      out += String.fromCharCode(b0);
      continue;
    }

    let needed;
    let code;
    let min;
    if (b0 >= 0xc2 && b0 <= 0xdf) {
      needed = 1;
      code = b0 & 0x1f;
      min = 0x80;
    } else if (b0 >= 0xe0 && b0 <= 0xef) {
      needed = 2;
      code = b0 & 0x0f;
      min = 0x800;
    } else if (b0 >= 0xf0 && b0 <= 0xf4) {
      needed = 3;
      code = b0 & 0x07;
      min = 0x10000;
    } else {
      throw new Error('解码结果不是有效的 UTF-8 文本');
    }

    if (i + needed > len) throw new Error('解码结果不是有效的 UTF-8 文本');
    for (let j = 0; j < needed; j++) {
      const b = bytes[i++];
      if ((b & 0xc0) !== 0x80) throw new Error('解码结果不是有效的 UTF-8 文本');
      code = (code << 6) | (b & 0x3f);
    }
    if (code < min || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff)) {
      throw new Error('解码结果不是有效的 UTF-8 文本');
    }

    if (code < 0x10000) {
      out += String.fromCharCode(code);
    } else {
      const v = code - 0x10000;
      out += String.fromCharCode(0xd800 + (v >> 10), 0xdc00 + (v & 0x3ff));
    }
  }
  return out;
}

/* ------------------------------ Base64 ------------------------------ */

const B64_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
const B64_LOOKUP = new Int16Array(256).fill(-1);
for (let i = 0; i < B64_ALPHABET.length; i++) {
  B64_LOOKUP[B64_ALPHABET.charCodeAt(i)] = i;
}

function base64EncodeBytes(bytes) {
  let out = '';
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i];
    const has1 = i + 1 < bytes.length;
    const has2 = i + 2 < bytes.length;
    const b1 = has1 ? bytes[i + 1] : 0;
    const b2 = has2 ? bytes[i + 2] : 0;
    const triple = (b0 << 16) | (b1 << 8) | b2;
    out += B64_ALPHABET[(triple >> 18) & 63];
    out += B64_ALPHABET[(triple >> 12) & 63];
    out += has1 ? B64_ALPHABET[(triple >> 6) & 63] : '=';
    out += has2 ? B64_ALPHABET[triple & 63] : '=';
  }
  return out;
}

// SDK v2.6：可用 floatsuite.encoding.* 时优先交给宿主 Rust 原生实现（性能更好、零 JS 循环），
// 沙箱外（如 Node 单测）或旧版 SDK 自动回退到纯 JS 实现，语义保持一致。
function hostEncoding() {
  try {
    if (typeof floatsuite !== 'undefined' && floatsuite && floatsuite.encoding) {
      return floatsuite.encoding;
    }
  } catch (e) {}
  return null;
}

function normalizeBase64(input, label, urlSafe) {
  const raw = toText(input);
  assertInputSize(raw);
  let s = raw.replace(/\s+/g, '');
  if (s.length === 0) return '';

  const pattern = urlSafe
    ? /^[A-Za-z0-9\-_]*={0,2}$/
    : /^[A-Za-z0-9+/]*={0,2}$/;
  if (!pattern.test(s)) throw new Error(`不是有效的 ${label} 字符串`);

  const padCount = (s.match(/=+$/) || [''])[0].length;
  const dataLen = s.length - padCount;
  if (dataLen === 0 || dataLen % 4 === 1) throw new Error(`不是有效的 ${label} 字符串`);
  const expectedPad = (4 - (dataLen % 4)) % 4;
  if (padCount > expectedPad) throw new Error(`不是有效的 ${label} 字符串`);
  if (padCount > 0 && s.length % 4 !== 0) throw new Error(`不是有效的 ${label} 字符串`);

  if (urlSafe) s = s.replace(/-/g, '+').replace(/_/g, '/');
  return s + '='.repeat(expectedPad - padCount);
}

// 接收已规范化（标准字母表 + 补齐 = 填充）的 Base64 字符串
function base64DecodeNormalized(s, label) {
  if (s.length === 0) return new Uint8Array(0);
  const bytes = [];
  for (let i = 0; i < s.length; i += 4) {
    const c0 = B64_LOOKUP[s.charCodeAt(i)];
    const c1 = B64_LOOKUP[s.charCodeAt(i + 1)];
    const pad2 = s[i + 2] === '=';
    const pad3 = s[i + 3] === '=';
    const c2 = pad2 ? 0 : B64_LOOKUP[s.charCodeAt(i + 2)];
    const c3 = pad3 ? 0 : B64_LOOKUP[s.charCodeAt(i + 3)];
    if (c0 < 0 || c1 < 0 || c2 < 0 || c3 < 0) {
      throw new Error(`不是有效的 ${label} 字符串`);
    }
    // RFC 4648 canonical trailing-bit check（与 Rust base64 STANDARD/URL_SAFE_NO_PAD 行为一致）
    if (pad2 && (c1 & 0x0f) !== 0) {
      throw new Error(`不是有效的 ${label} 字符串`);
    }
    if (!pad2 && pad3 && (c2 & 0x03) !== 0) {
      throw new Error(`不是有效的 ${label} 字符串`);
    }
    const triple = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
    bytes.push((triple >> 16) & 0xff);
    if (!pad2) bytes.push((triple >> 8) & 0xff);
    if (!pad3) bytes.push(triple & 0xff);
  }
  return new Uint8Array(bytes);
}

export function encodeBase64(input) {
  const str = toText(input);
  assertInputSize(str);
  const bytes = utf8Encode(str);
  const enc = hostEncoding();
  if (enc && typeof enc.base64Encode === 'function') return enc.base64Encode(bytes);
  return base64EncodeBytes(bytes);
}

export function decodeBase64(input) {
  const std = normalizeBase64(input, 'Base64', false);
  if (!std) return '';
  let bytes;
  const enc = hostEncoding();
  if (enc && typeof enc.base64Decode === 'function') {
    try {
      bytes = enc.base64Decode(std);
    } catch (e) {
      throw new Error('不是有效的 Base64 字符串');
    }
  } else {
    bytes = base64DecodeNormalized(std, 'Base64');
  }
  return utf8Decode(bytes);
}

export function encodeBase64Url(input) {
  const str = toText(input);
  assertInputSize(str);
  const bytes = utf8Encode(str);
  const enc = hostEncoding();
  if (enc && typeof enc.base64UrlEncode === 'function') return enc.base64UrlEncode(bytes);
  return base64EncodeBytes(bytes).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

export function decodeBase64Url(input) {
  const std = normalizeBase64(input, 'Base64URL', true);
  if (!std) return '';
  let bytes;
  const enc = hostEncoding();
  if (enc && typeof enc.base64UrlDecode === 'function') {
    try {
      const urlSafe = std.replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
      bytes = enc.base64UrlDecode(urlSafe);
    } catch (e) {
      throw new Error('不是有效的 Base64URL 字符串');
    }
  } else {
    bytes = base64DecodeNormalized(std, 'Base64URL');
  }
  return utf8Decode(bytes);
}

/* -------------------------------- URL ------------------------------- */

const URL_SAFE = new Uint8Array(256);
for (let c = 0; c < 256; c++) {
  const isAlnum =
    (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
  URL_SAFE[c] = isAlnum || c === 45 || c === 95 || c === 46 || c === 126 ? 1 : 0;
}

export function encodeUrl(input) {
  const str = toText(input);
  assertInputSize(str);
  const enc = hostEncoding();
  if (enc && typeof enc.urlEncode === 'function') return enc.urlEncode(str);
  const bytes = utf8Encode(str);
  let out = '';
  for (let i = 0; i < bytes.length; i++) {
    const b = bytes[i];
    if (URL_SAFE[b]) {
      out += String.fromCharCode(b);
    } else {
      out += '%' + b.toString(16).toUpperCase().padStart(2, '0');
    }
  }
  return out;
}

export function decodeUrl(input) {
  const str = toText(input);
  assertInputSize(str);
  let out = '';
  let pending = [];

  const flushPending = () => {
    if (pending.length === 0) return;
    out += utf8Decode(new Uint8Array(pending));
    pending = [];
  };

  for (let i = 0; i < str.length; ) {
    const ch = str[i];
    if (ch === '%') {
      const hex = str.slice(i + 1, i + 3);
      if (/^[0-9a-fA-F]{2}$/.test(hex)) {
        pending.push(parseInt(hex, 16));
        i += 3;
        continue;
      }
      flushPending();
      out += '%';
      i += 1;
      continue;
    }
    if (ch === '+') {
      pending.push(0x20);
      i += 1;
      continue;
    }
    flushPending();
    const cp = str.codePointAt(i);
    out += String.fromCodePoint(cp);
    i += cp > 0xffff ? 2 : 1;
  }
  flushPending();
  return out;
}

/* ------------------------------ HTML 实体 --------------------------- */

const HTML_ENCODE_MAP = {
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
  "'": '&#39;',
};

export function encodeHtml(input) {
  const str = toText(input);
  assertInputSize(str);
  const enc = hostEncoding();
  if (enc && typeof enc.htmlEncode === 'function') return enc.htmlEncode(str);
  return str.replace(/[&<>"']/g, (ch) => HTML_ENCODE_MAP[ch]);
}

const HTML_ENTITIES = {
  amp: '&',
  lt: '<',
  gt: '>',
  quot: '"',
  apos: "'",
  nbsp: '\u00a0',
  copy: '©',
  reg: '®',
  trade: '™',
  hellip: '…',
  mdash: '—',
  ndash: '–',
  laquo: '«',
  raquo: '»',
  times: '×',
  divide: '÷',
  deg: '°',
  plusmn: '±',
  middot: '·',
  bull: '•',
  euro: '€',
  pound: '£',
  yen: '¥',
  cent: '¢',
  sect: '§',
  para: '¶',
  lsquo: '‘',
  rsquo: '’',
  ldquo: '“',
  rdquo: '”',
  ensp: '\u2002',
  emsp: '\u2003',
  thinsp: '\u2009',
  larr: '←',
  rarr: '→',
  uarr: '↑',
  darr: '↓',
  // HTML5 / XSS 常见标点命名实体
  colon: ':',
  sol: '/',
  bsol: '\\',
  lpar: '(',
  rpar: ')',
  lbrack: '[',
  rbrack: ']',
  lcub: '{',
  rcub: '}',
  semi: ';',
  comma: ',',
  period: '.',
  equals: '=',
  plus: '+',
  excl: '!',
  quest: '?',
  num: '#',
  percnt: '%',
  ast: '*',
  lowbar: '_',
  grave: '`',
  tab: '\t',
  newline: '\n',
};

function decodeHtmlEntity(match, body) {
  if (body[0] === '#') {
    const isHex = body[1] === 'x' || body[1] === 'X';
    const code = isHex
      ? parseInt(body.slice(2), 16)
      : parseInt(body.slice(1), 10);
    if (
      !Number.isFinite(code) ||
      code < 0 ||
      code > 0x10ffff ||
      (code >= 0xd800 && code <= 0xdfff)
    ) {
      return match;
    }
    try {
      return String.fromCodePoint(code);
    } catch {
      return match;
    }
  }
  if (Object.prototype.hasOwnProperty.call(HTML_ENTITIES, body)) {
    return HTML_ENTITIES[body];
  }
  const lower = body.toLowerCase();
  if (Object.prototype.hasOwnProperty.call(HTML_ENTITIES, lower)) {
    return HTML_ENTITIES[lower];
  }
  return match;
}

export function decodeHtml(input) {
  const str = toText(input);
  assertInputSize(str);
  return str.replace(
    /&(#x[0-9a-fA-F]+|#X[0-9a-fA-F]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]*);/g,
    decodeHtmlEntity,
  );
}

/* -------------------------------- Hex ------------------------------- */

export function encodeHex(input) {
  const str = toText(input);
  assertInputSize(str);
  const bytes = utf8Encode(str);
  const enc = hostEncoding();
  if (enc && typeof enc.hexEncode === 'function') return enc.hexEncode(bytes);
  let out = '';
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, '0');
  }
  return out;
}

/** 归一化十六进制输入：支持纯 hex、空格分隔、单个/多段 0x 前缀及冒号分隔字节对 */
function normalizeHex(input) {
  const raw = toText(input);
  assertInputSize(raw);
  const trimmed = raw.trim();
  if (!trimmed) return '';

  // 冒号分隔字节对（如 48:65:6c:6c:6f）
  if (/^(?:[0-9a-fA-F]{2}:)+[0-9a-fA-F]{2}$/.test(trimmed)) {
    return trimmed.replace(/:/g, '');
  }

  // 多段带 0x/0X 前缀（支持空格或逗号分隔，如 "0x48 0x65" 或 "0x48, 0x65"）
  if (/^0[xX]/.test(trimmed)) {
    const tokens = trimmed.split(/[\s,]+/).filter(Boolean);
    if (tokens.length > 1 && tokens.every((t) => /^0[xX]/.test(t))) {
      let joined = '';
      for (const t of tokens) {
        const hexPart = t.slice(2);
        if (!hexPart || !/^[0-9a-fA-F]+$/.test(hexPart)) {
          throw new Error('不是有效的十六进制字符串');
        }
        if (hexPart.length % 2 !== 0) {
          throw new Error('十六进制字符串长度必须为偶数');
        }
        joined += hexPart;
      }
      return joined;
    }
    // 单个 0x 前缀（可选空格），如 "0x48656c6c6f" 或 "0x4865 6c6c6f"
    const rest = trimmed.slice(2).replace(/\s+/g, '');
    if (!rest || !/^[0-9a-fA-F]+$/.test(rest)) {
      throw new Error('不是有效的十六进制字符串');
    }
    if (rest.length % 2 !== 0) {
      throw new Error('十六进制字符串长度必须为偶数');
    }
    return rest;
  }

  const compact = trimmed.replace(/\s+/g, '');
  if (!/^[0-9a-fA-F]+$/.test(compact)) throw new Error('不是有效的十六进制字符串');
  if (compact.length % 2 !== 0) throw new Error('十六进制字符串长度必须为偶数');
  return compact;
}

export function decodeHex(input) {
  const s = normalizeHex(input);
  if (!s) return '';
  let bytes;
  const enc = hostEncoding();
  if (enc && typeof enc.hexDecode === 'function') {
    try {
      bytes = enc.hexDecode(s);
    } catch (e) {
      throw new Error('不是有效的十六进制字符串');
    }
  } else {
    bytes = new Uint8Array(s.length / 2);
    for (let i = 0; i < bytes.length; i++) {
      bytes[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
    }
  }
  return utf8Decode(bytes);
}

/* ------------------------------ Unicode ----------------------------- */

export function encodeUnicode(input) {
  const str = toText(input);
  assertInputSize(str);
  const enc = hostEncoding();
  if (enc && typeof enc.unicodeEncode === 'function') return enc.unicodeEncode(str);
  let out = '';
  for (let i = 0; i < str.length; i++) {
    const code = str.charCodeAt(i);
    if (code >= 0x20 && code <= 0x7e) {
      out += str[i];
    } else {
      out += '\\u' + code.toString(16).padStart(4, '0');
    }
  }
  return out;
}

function decodeHexEscapeRun(run) {
  const bytes = new Uint8Array(run.length / 4);
  let hasHighBit = false;
  for (let i = 0; i < bytes.length; i++) {
    const b = parseInt(run.slice(i * 4 + 2, i * 4 + 4), 16);
    bytes[i] = b;
    if (b >= 0x80) hasHighBit = true;
  }
  if (hasHighBit) {
    try {
      return utf8Decode(bytes);
    } catch {
      // 非 UTF-8 字节序列时回退为 Latin-1 逐字节解码
    }
  }
  let out = '';
  for (let i = 0; i < bytes.length; i++) {
    out += String.fromCharCode(bytes[i]);
  }
  return out;
}

export function decodeUnicode(input) {
  const str = toText(input);
  assertInputSize(str);
  if (str.length === 0) return '';
  let matched = false;
  const out = str.replace(
    /\\u([dD][89aAbB][0-9a-fA-F]{2})\\u([dD][cCdDeEfF][0-9a-fA-F]{2})|\\u\{([0-9a-fA-F]+)\}|\\U([0-9a-fA-F]{8})|\\u([0-9a-fA-F]{4})|((?:\\x[0-9a-fA-F]{2})+)/g,
    (match, hiSurr, loSurr, braced, u8, u4, xRun) => {
      matched = true;
      if (hiSurr !== undefined && loSurr !== undefined) {
        const hi = parseInt(hiSurr, 16);
        const lo = parseInt(loSurr, 16);
        const cp = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
        return String.fromCodePoint(cp);
      }
      if (braced !== undefined) {
        if (braced.length > 8) throw new Error(`Unicode 码点超出范围：${match}`);
        const code = parseInt(braced, 16);
        if (!Number.isFinite(code) || code > 0x10ffff) {
          throw new Error(`Unicode 码点超出范围：${match}`);
        }
        if (code >= 0xd800 && code <= 0xdfff) {
          throw new Error(`Unicode 代理码点无效：${match}`);
        }
        return String.fromCodePoint(code);
      }
      if (u8 !== undefined) {
        const code = parseInt(u8, 16);
        if (!Number.isFinite(code) || code > 0x10ffff) {
          throw new Error(`Unicode 码点超出范围：${match}`);
        }
        if (code >= 0xd800 && code <= 0xdfff) {
          throw new Error(`Unicode 代理码点无效：${match}`);
        }
        return String.fromCodePoint(code);
      }
      if (u4 !== undefined) {
        const code = parseInt(u4, 16);
        if (code >= 0xd800 && code <= 0xdfff) {
          throw new Error(`Unicode 代理对不完整：${match}`);
        }
        return String.fromCharCode(code);
      }
      return decodeHexEscapeRun(xRun);
    },
  );
  if (!matched) throw new Error('不是有效的 Unicode 转义字符串');
  return out;
}

/* ------------------------------- Binary ----------------------------- */

export function encodeBinary(input) {
  const str = toText(input);
  assertInputSize(str);
  const bytes = utf8Encode(str);
  const parts = new Array(bytes.length);
  for (let i = 0; i < bytes.length; i++) {
    parts[i] = bytes[i].toString(2).padStart(8, '0');
  }
  return parts.join(' ');
}

function normalizeBinary(input) {
  const raw = toText(input);
  assertInputSize(raw);
  const trimmed = raw.trim();
  if (!trimmed) return '';

  if (/^0[bB]/.test(trimmed)) {
    const tokens = trimmed.split(/[\s,]+/).filter(Boolean);
    if (tokens.length > 1 && tokens.every((t) => /^0[bB]/.test(t))) {
      let joined = '';
      for (const t of tokens) {
        const bits = t.slice(2);
        if (!bits || !/^[01]+$/.test(bits)) throw new Error('不是有效的二进制字符串');
        if (bits.length % 8 !== 0) throw new Error('二进制字符串长度必须是 8 的倍数');
        joined += bits;
      }
      return joined;
    }
    const rest = trimmed.slice(2).replace(/\s+/g, '');
    if (!rest || !/^[01]+$/.test(rest)) throw new Error('不是有效的二进制字符串');
    if (rest.length % 8 !== 0) throw new Error('二进制字符串长度必须是 8 的倍数');
    return rest;
  }

  const s = trimmed.replace(/\s+/g, '');
  if (!/^[01]+$/.test(s)) throw new Error('不是有效的二进制字符串');
  if (s.length % 8 !== 0) throw new Error('二进制字符串长度必须是 8 的倍数');
  return s;
}

export function decodeBinary(input) {
  const s = normalizeBinary(input);
  if (!s) return '';
  const bytes = new Uint8Array(s.length / 8);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = parseInt(s.slice(i * 8, i * 8 + 8), 2);
  }
  return utf8Decode(bytes);
}

/* ------------------------------- ROT13 ------------------------------ */

export function rot13(input) {
  const str = toText(input);
  assertInputSize(str);
  return str.replace(/[A-Za-z]/g, (ch) => {
    const code = ch.charCodeAt(0);
    const base = code <= 90 ? 65 : 97;
    return String.fromCharCode(((code - base + 13) % 26) + base);
  });
}

/* ------------------------------ Base32 ------------------------------ */

const B32_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
const B32_LOOKUP = new Int16Array(256).fill(-1);
for (let i = 0; i < B32_ALPHABET.length; i++) {
  B32_LOOKUP[B32_ALPHABET.charCodeAt(i)] = i;
}
// 每组 5 字节 → 8 个字符；实际有效字符数 / 对应字节数
const B32_CHARS = [0, 2, 4, 5, 7, 8];
const B32_BYTES = { 2: 1, 4: 2, 5: 3, 7: 4, 8: 5 };

export function encodeBase32(input) {
  const str = toText(input);
  assertInputSize(str);
  const bytes = utf8Encode(str);
  let out = '';
  for (let i = 0; i < bytes.length; i += 5) {
    const count = Math.min(5, bytes.length - i);
    const b0 = bytes[i];
    const b1 = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
    const b3 = i + 3 < bytes.length ? bytes[i + 3] : 0;
    const b4 = i + 4 < bytes.length ? bytes[i + 4] : 0;
    const chars = [
      B32_ALPHABET[b0 >> 3],
      B32_ALPHABET[((b0 & 0x07) << 2) | (b1 >> 6)],
      B32_ALPHABET[(b1 >> 1) & 0x1f],
      B32_ALPHABET[((b1 & 0x01) << 4) | (b2 >> 4)],
      B32_ALPHABET[((b2 & 0x0f) << 1) | (b3 >> 7)],
      B32_ALPHABET[(b3 >> 2) & 0x1f],
      B32_ALPHABET[((b3 & 0x03) << 3) | (b4 >> 5)],
      B32_ALPHABET[b4 & 0x1f],
    ];
    const keep = B32_CHARS[count];
    out += chars.slice(0, keep).join('') + '='.repeat(8 - keep);
  }
  return out;
}

export function decodeBase32(input) {
  const raw = toText(input);
  assertInputSize(raw);
  const s = raw.toUpperCase().replace(/\s+/g, '');
  if (s.length === 0) return '';
  if (!/^[A-Z2-7]+={0,6}$/.test(s)) throw new Error('不是有效的 Base32 字符串');
  const body = s.replace(/=+$/, '');
  const padLen = s.length - body.length;
  const rem = body.length % 8;
  if (rem !== 0 && !B32_BYTES[rem]) {
    throw new Error('不是有效的 Base32 字符串');
  }
  const expectedPad = (8 - rem) % 8;
  if (padLen > 0 && padLen !== expectedPad) {
    throw new Error('不是有效的 Base32 字符串');
  }

  const bytes = [];
  for (let i = 0; i < body.length; i += 8) {
    const group = body.slice(i, i + 8);
    const needBytes = B32_BYTES[group.length];
    if (!needBytes) throw new Error('不是有效的 Base32 字符串');
    const v = [0, 0, 0, 0, 0, 0, 0, 0];
    for (let j = 0; j < 8; j++) {
      if (j < group.length) {
        const val = B32_LOOKUP[group.charCodeAt(j)];
        if (val < 0) throw new Error('不是有效的 Base32 字符串');
        v[j] = val;
      }
    }
    const b0 = (v[0] << 3) | (v[1] >> 2);
    const b1 = ((v[1] & 0x03) << 6) | (v[2] << 1) | (v[3] >> 4);
    const b2 = ((v[3] & 0x0f) << 4) | (v[4] >> 1);
    const b3 = ((v[4] & 0x01) << 7) | (v[5] << 2) | (v[6] >> 3);
    const b4 = ((v[6] & 0x07) << 5) | v[7];
    const out = [b0, b1, b2, b3, b4];
    for (let k = 0; k < needBytes; k++) bytes.push(out[k]);
  }
  return utf8Decode(new Uint8Array(bytes));
}

/* -------------------------------- JWT ------------------------------- */

function stripJwtPrefix(input) {
  return toText(input)
    .trim()
    .replace(/^(?:Authorization\s*:\s*)?Bearer\s+/i, '')
    .trim();
}

function formatUtcTimestamp(unixSeconds) {
  const d = new Date(unixSeconds * 1000);
  if (!Number.isFinite(d.getTime())) return String(unixSeconds);
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())} UTC`;
}

function formatRelativeDuration(diffSec) {
  const abs = Math.abs(Math.round(diffSec));
  if (abs < 60) return `${abs} 秒`;
  if (abs < 3600) return `${Math.floor(abs / 60)} 分钟`;
  if (abs < 86400) {
    const h = Math.floor(abs / 3600);
    const m = Math.floor((abs % 3600) / 60);
    return m > 0 ? `${h} 小时 ${m} 分钟` : `${h} 小时`;
  }
  const days = Math.floor(abs / 86400);
  const h = Math.floor((abs % 86400) / 3600);
  return h > 0 ? `${days} 天 ${h} 小时` : `${days} 天`;
}

function parseJwtObjectSegment(part, name) {
  if (!part) throw new Error(`JWT 的 ${name} 段为空`);
  let text;
  try {
    text = decodeBase64Url(part);
  } catch (e) {
    throw new Error(`JWT 的 ${name} 段不是有效的 Base64URL`);
  }
  let json;
  try {
    json = JSON.parse(text);
  } catch (e) {
    throw new Error(`JWT 的 ${name} 段不是有效的 JSON`);
  }
  if (!json || typeof json !== 'object' || Array.isArray(json)) {
    throw new Error(`JWT 的 ${name} 段必须是 JSON 对象`);
  }
  return json;
}

export function inspectJwt(input, nowMs = Date.now()) {
  const raw = toText(input);
  assertInputSize(raw);
  const token = stripJwtPrefix(raw);
  const parts = token.split('.');
  if (parts.length === 5) {
    throw new Error('检测到 5 段 JWE 加密令牌，仅支持解析未加密的 JWS JWT');
  }
  if (parts.length < 2 || parts.length > 3) {
    throw new Error('不是有效的 JWT（应为 header.payload.signature）');
  }
  const header = parseJwtObjectSegment(parts[0], 'header');
  const payload = parseJwtObjectSegment(parts[1], 'payload');
  const signature = parts.length === 3 ? parts[2] : '';
  const nowSec = Math.floor(Number(nowMs) / 1000);

  const expired = typeof payload.exp === 'number' && Number.isFinite(payload.exp) ? payload.exp <= nowSec : null;
  const notYetValid = typeof payload.nbf === 'number' && Number.isFinite(payload.nbf) ? payload.nbf > nowSec : null;

  return { header, payload, signature, expired, notYetValid, nowSec };
}

export function decodeJwt(input, nowMs = Date.now()) {
  const info = inspectJwt(input, nowMs);
  const { header, payload, signature, expired, notYetValid, nowSec } = info;

  const metaLines = [];
  if (typeof header.alg === 'string' && header.alg) {
    const algNote = header.alg.toLowerCase() === 'none' ? '（警告：无签名算法）' : '';
    metaLines.push(`  alg: ${header.alg}${algNote}`);
  }
  if (typeof payload.iat === 'number' && Number.isFinite(payload.iat)) {
    metaLines.push(`  iat: ${formatUtcTimestamp(payload.iat)}`);
  }
  if (typeof payload.nbf === 'number' && Number.isFinite(payload.nbf)) {
    const status = notYetValid ? `（尚未生效，还差 ${formatRelativeDuration(payload.nbf - nowSec)}）` : '（已生效）';
    metaLines.push(`  nbf: ${formatUtcTimestamp(payload.nbf)}${status}`);
  }
  if (typeof payload.exp === 'number' && Number.isFinite(payload.exp)) {
    const status = expired
      ? `（已过期 ${formatRelativeDuration(nowSec - payload.exp)}）`
      : `（有效，剩余 ${formatRelativeDuration(payload.exp - nowSec)}）`;
    metaLines.push(`  exp: ${formatUtcTimestamp(payload.exp)}${status}`);
  }
  if (signature) {
    const preview = signature.length > 64 ? `${signature.slice(0, 64)}…` : signature;
    metaLines.push(`  signature: ${preview}（${signature.length} 字符）`);
  } else {
    metaLines.push('  signature: (无签名)');
  }

  return [
    `header:\n${JSON.stringify(header, null, 2)}`,
    `payload:\n${JSON.stringify(payload, null, 2)}`,
    `meta:\n${metaLines.join('\n')}`,
  ].join('\n\n');
}

/* ------------------------------- 哈希 ------------------------------- */

function hostCrypto() {
  try {
    if (typeof floatsuite !== 'undefined' && floatsuite && floatsuite.crypto) {
      return floatsuite.crypto;
    }
  } catch (e) {}
  return null;
}

export const HASHES = [
  { key: 'md5', label: 'MD5', summary: '128 位摘要，常用于签名 / 校验' },
  { key: 'sha1', label: 'SHA-1', summary: '160 位摘要，常用于校验 / 指纹' },
  { key: 'sha256', label: 'SHA-256', summary: '256 位摘要，现代标准算法' },
  { key: 'sha512', label: 'SHA-512', summary: '512 位摘要，长输出' },
];

export function runHash(algKey, input) {
  const alg = HASHES.find((item) => item.key === algKey);
  if (!alg) throw new Error('未知的哈希算法');
  const str = toText(input);
  assertInputSize(str);
  const c = hostCrypto();
  const fn = c && c[alg.key];
  if (typeof fn !== 'function') {
    throw new Error('当前 FloatSuite 版本不支持哈希计算（需要 SDK v2.6+）');
  }
  return String(fn(str));
}

/* --------------------------- 自动识别（解码） --------------------------- */

// 过滤 C0 控制字符（保留 \t \n \r）、DEL、C1 控制字符及 UTF-8 替换符，减少二进制误判
const NON_TEXT_CHARS = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f\ufffd]/;

/** 解码结果是否像可读文本（过滤掉二进制垃圾，避免误判） */
export function looksLikeText(text) {
  if (typeof text !== 'string' || text.length === 0) return false;
  if (NON_TEXT_CHARS.test(text)) return false;
  return text.trim().length > 0;
}

/** 返回疑似编码的 key 列表（按可信度排序），失败/非文本/超大输入的候选会被安全过滤 */
export function detectDecodeCandidates(input) {
  const raw = toText(input);
  if (raw.length === 0 || raw.length > MAX_DETECT_CHARS) return [];
  const s = raw.trim();
  if (!s) return [];

  const candidates = [];
  const tryDecode = (key) => {
    const codec = CODEC_BY_KEY.get(key);
    if (!codec || typeof codec.decode !== 'function') return false;
    try {
      const out = codec.decode(s);
      return out !== s && looksLikeText(out);
    } catch (e) {
      return false;
    }
  };
  const add = (key, cond) => {
    if (cond && !candidates.includes(key) && tryDecode(key)) candidates.push(key);
  };

  // 1. JWT：支持可选 Authorization: Bearer / Bearer 前缀，2 或 3 段 Base64URL
  const jwtCore = stripJwtPrefix(s);
  if (/^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]*)?$/.test(jwtCore)) {
    add('jwt', true);
  }

  // 2. URL 百分号编码
  add('url', /%[0-9a-fA-F]{2}/.test(s));

  // 3. HTML 实体（支持十进制、大小写十六进制与命名实体）
  add('html', /&(#x[0-9a-fA-F]+|#X[0-9a-fA-F]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]{1,10});/.test(s));

  // 4. Unicode / 十六进制转义（含 \uXXXX / \u{...} / \UXXXXXXXX / \xXX）
  add(
    'unicode',
    /\\u[0-9a-fA-F]{4}|\\u\{[0-9a-fA-F]{1,8}\}|\\U[0-9a-fA-F]{8}|\\x[0-9a-fA-F]{2}/.test(s),
  );

  // 5. 二进制（8 位一组，支持可选 0b 前缀）
  const hasBinPrefix = /^0[bB][01]/.test(s);
  const binDigits = s.replace(/\s+/g, '');
  add(
    'binary',
    hasBinPrefix ||
      (/^[01]+$/.test(binDigits) && binDigits.length >= 16 && binDigits.length % 8 === 0),
  );

  // 6. Hex（支持 0x 前缀、冒号分隔或纯十六进制；避开 4 位纯数字年份等误判）
  const hasHexPrefix = /^0[xX][0-9a-fA-F]/.test(s);
  const isColonHex = /^(?:[0-9a-fA-F]{2}:)+[0-9a-fA-F]{2}$/.test(s);
  const hexDigits = s.replace(/\s+/g, '');
  const isPlainHex =
    /^[0-9a-fA-F]+$/.test(hexDigits) &&
    hexDigits.length >= 4 &&
    hexDigits.length % 2 === 0 &&
    (hexDigits.length >= 6 || /[a-fA-F]/.test(hexDigits) || /\s/.test(s));
  add('hex', hasHexPrefix || isColonHex || isPlainHex);

  // 7. Base32（全大写 A-Z2-7，需含 = 或 2-7 或长度 >= 16 以避免纯大写英文词误判）
  const b32Compact = s.replace(/\s+/g, '');
  add(
    'base32',
    /^[A-Z2-7]+={0,6}$/.test(b32Compact) &&
      b32Compact.length >= 8 &&
      (b32Compact.includes('=') || /[2-7]/.test(b32Compact) || b32Compact.length >= 16),
  );

  // 8. Base64 / Base64URL（长度 >= 8，减少普通英文单词误判）
  const compact = s.replace(/\s+/g, '');
  add('base64', /^[A-Za-z0-9+/]+={0,2}$/.test(compact) && compact.length >= 8);
  add(
    'base64url',
    /^[A-Za-z0-9\-_]+={0,2}$/.test(compact) &&
      compact.length >= 8 &&
      (/[-_]/.test(compact) || !candidates.includes('base64')),
  );

  return candidates;
}

/** 逐层自动识别 + 解码（默认最多 4 层，上限 8 层，带环路与体积保护），返回 { output, steps, layers } */
export function autoDecode(input, maxSteps = 4) {
  const initial = toText(input);
  if (!initial.trim() || initial.length > MAX_DETECT_CHARS) {
    return { output: initial, steps: [], layers: [] };
  }

  const cap = Math.max(1, Math.min(MAX_AUTO_STEPS_CAP, Math.floor(Number(maxSteps) || 4)));
  let current = initial;
  const steps = [];
  const layers = [];
  const visited = new Set([current, current.trim()]);

  for (let i = 0; i < cap; i++) {
    if (current.length > MAX_DETECT_CHARS) break;
    const candidates = detectDecodeCandidates(current);
    if (candidates.length === 0) break;

    let chosenKey = '';
    let next = '';
    for (const key of candidates) {
      const codec = CODEC_BY_KEY.get(key);
      if (!codec || typeof codec.decode !== 'function') continue;
      let decoded;
      try {
        decoded = codec.decode(current.trim());
      } catch (e) {
        continue;
      }
      if (!decoded || decoded.length > MAX_AUTO_OUTPUT_CHARS) continue;
      if (visited.has(decoded) || visited.has(decoded.trim())) continue;
      if (!looksLikeText(decoded)) continue;
      chosenKey = key;
      next = decoded;
      break;
    }

    if (!chosenKey) break;
    const codec = CODEC_BY_KEY.get(chosenKey);
    steps.push(codec.label);
    layers.push({ key: chosenKey, label: codec.label, output: next });
    visited.add(next);
    visited.add(next.trim());
    current = next;

    // JWT 输出为结构化多段报告，作为终态停止后续逐层解码
    if (chosenKey === 'jwt') break;
  }

  return { output: current, steps, layers };
}

/* ------------------------------ 编解码表 ---------------------------- */

export const CODECS = [
  {
    key: 'base64',
    label: 'Base64',
    summary: '文本 ↔ Base64（UTF-8，自动忽略空白与兼容无填充）',
    encode: encodeBase64,
    decode: decodeBase64,
  },
  {
    key: 'base64url',
    label: 'Base64URL',
    summary: 'URL 安全 Base64（- _，无 = 填充）',
    encode: encodeBase64Url,
    decode: decodeBase64Url,
  },
  {
    key: 'base32',
    label: 'Base32',
    summary: '文本 ↔ Base32（RFC 4648 A-Z2-7，兼容无填充）',
    encode: encodeBase32,
    decode: decodeBase32,
  },
  {
    key: 'url',
    label: 'URL',
    summary: 'RFC 3986 百分号编码；解码同时支持 %20 与 + 空格',
    encode: encodeUrl,
    decode: decodeUrl,
  },
  {
    key: 'html',
    label: 'HTML 实体',
    summary: '转义 & < > " \'；解码支持十进制/十六进制数字与常见命名实体',
    encode: encodeHtml,
    decode: decodeHtml,
  },
  {
    key: 'hex',
    label: 'Hex 十六进制',
    summary: 'UTF-8 字节 ↔ 十六进制；解码兼容 0x 前缀、空格与冒号分隔',
    encode: encodeHex,
    decode: decodeHex,
  },
  {
    key: 'unicode',
    label: 'Unicode 转义',
    summary: '非 ASCII → \\uXXXX；解码支持代理对、\\u{...}、\\UXXXXXXXX 与 \\xXX',
    encode: encodeUnicode,
    decode: decodeUnicode,
  },
  {
    key: 'binary',
    label: '二进制',
    summary: 'UTF-8 字节 ↔ 8 位二进制（解码兼容 0b 前缀与空格）',
    encode: encodeBinary,
    decode: decodeBinary,
  },
  {
    key: 'rot13',
    label: 'ROT13',
    summary: 'ASCII 字母 ROT13 替换（编码与解码相同）',
    encode: rot13,
    decode: rot13,
  },
  {
    key: 'jwt',
    label: 'JWT',
    summary: '解析 JWT 的 header / payload / 过期状态（支持 Bearer 前缀）',
    decode: decodeJwt,
  },
];

const CODEC_BY_KEY = new Map(CODECS.map((codec) => [codec.key, codec]));

/** 某模式下可用的编码类型（encode 排除仅解码的 JWT） */
export function codecsForMode(mode) {
  return CODECS.filter((codec) => typeof codec[mode] === 'function');
}

export function codecByKey(key) {
  return CODEC_BY_KEY.get(key) || null;
}

/**
 * 解析并执行动作：actionId 形如 "encode_base64" / "decode_url" / "hash_md5"。
 * @returns {{ key: string, label: string, mode: "encode"|"decode"|"hash", output: string }}
 */
export function runCodec(actionId, input) {
  const match = /^(encode|decode|hash)_([a-z0-9]+)$/.exec(String(actionId || ''));
  if (!match) throw new Error('未知的 Codec 动作');
  const mode = match[1];

  if (mode === 'hash') {
    const alg = HASHES.find((item) => item.key === match[2]);
    if (!alg) throw new Error('未知的哈希算法');
    return {
      key: alg.key,
      mode: 'hash',
      label: `${alg.label} 哈希`,
      output: runHash(alg.key, input),
    };
  }

  const codec = CODEC_BY_KEY.get(match[2]);
  if (!codec) throw new Error('未知的编码类型');
  const fn = codec[mode];
  if (typeof fn !== 'function') {
    throw new Error(`${codec.label} 不支持${mode === 'encode' ? '编码' : '解码'}`);
  }
  const output = fn(input);
  return {
    key: codec.key,
    mode,
    label: `${codec.label} ${mode === 'encode' ? '编码' : '解码'}`,
    output,
  };
}
