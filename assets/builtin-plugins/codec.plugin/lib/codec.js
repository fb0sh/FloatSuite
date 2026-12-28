/**
 * Codec 纯 JS 编解码库（无宿主依赖，可在 QuickJS 与 Node 中直接运行）。
 * 所有文本编码均按 UTF-8 字节处理；错误输入抛出带中文说明的 Error。
 */

/* ------------------------------ UTF-8 ------------------------------ */

export function utf8Encode(input) {
  const str = String(input);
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
  let s = String(input).replace(/\s+/g, '');
  if (s.length === 0) return '';

  const pattern = urlSafe
    ? /^[A-Za-z0-9\-_]*={0,2}$/
    : /^[A-Za-z0-9+/]*={0,2}$/;
  if (!pattern.test(s)) throw new Error(`不是有效的 ${label} 字符串`);

  const padCount = (s.match(/=+$/) || [''])[0].length;
  const dataLen = s.length - padCount;
  if (dataLen % 4 === 1) throw new Error(`不是有效的 ${label} 字符串`);
  const expectedPad = (4 - (dataLen % 4)) % 4;
  if (padCount > expectedPad) throw new Error(`不是有效的 ${label} 字符串`);
  if (padCount > 0 && s.length % 4 !== 0) throw new Error(`不是有效的 ${label} 字符串`);

  if (urlSafe) s = s.replace(/-/g, '+').replace(/_/g, '/');
  return s + '='.repeat(expectedPad - padCount);
}

// 接收已规范化（标准字母表 + 补齐 = 填充）的 Base64 字符串
function base64DecodeNormalized(s) {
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
      throw new Error('不是有效的 Base64 字符串');
    }
    const triple = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
    bytes.push((triple >> 16) & 0xff);
    if (!pad2) bytes.push((triple >> 8) & 0xff);
    if (!pad3) bytes.push(triple & 0xff);
  }
  return new Uint8Array(bytes);
}

export function encodeBase64(input) {
  const bytes = utf8Encode(input);
  const enc = hostEncoding();
  if (enc && typeof enc.base64Encode === 'function') return enc.base64Encode(bytes);
  return base64EncodeBytes(bytes);
}

export function decodeBase64(input) {
  const std = normalizeBase64(input, 'Base64', false);
  if (!std) return '';
  const enc = hostEncoding();
  if (enc && typeof enc.base64Decode === 'function') {
    try {
      return utf8Decode(enc.base64Decode(std));
    } catch (e) {
      throw new Error('不是有效的 Base64 字符串');
    }
  }
  return utf8Decode(base64DecodeNormalized(std));
}

export function encodeBase64Url(input) {
  const bytes = utf8Encode(input);
  const enc = hostEncoding();
  if (enc && typeof enc.base64UrlEncode === 'function') return enc.base64UrlEncode(bytes);
  return base64EncodeBytes(bytes).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

export function decodeBase64Url(input) {
  const std = normalizeBase64(input, 'Base64URL', true);
  if (!std) return '';
  const enc = hostEncoding();
  if (enc && typeof enc.base64UrlDecode === 'function') {
    try {
      const urlSafe = std.replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
      return utf8Decode(enc.base64UrlDecode(urlSafe));
    } catch (e) {
      throw new Error('不是有效的 Base64URL 字符串');
    }
  }
  return utf8Decode(base64DecodeNormalized(std));
}

/* -------------------------------- URL ------------------------------- */

const URL_SAFE = new Uint8Array(256);
for (let c = 0; c < 256; c++) {
  const isAlnum =
    (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
  URL_SAFE[c] = isAlnum || c === 45 || c === 95 || c === 46 || c === 126 ? 1 : 0;
}

export function encodeUrl(input) {
  const enc = hostEncoding();
  if (enc && typeof enc.urlEncode === 'function') return enc.urlEncode(String(input));
  const bytes = utf8Encode(input);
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
  const str = String(input);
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
  const enc = hostEncoding();
  if (enc && typeof enc.htmlEncode === 'function') return enc.htmlEncode(String(input));
  return String(input).replace(/[&<>"']/g, (ch) => HTML_ENCODE_MAP[ch]);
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
};

function decodeHtmlEntity(match, body) {
  if (body[0] === '#') {
    const isHex = body[1] === 'x' || body[1] === 'X';
    const code = isHex
      ? parseInt(body.slice(2), 16)
      : parseInt(body.slice(1), 10);
    if (!Number.isFinite(code) || code < 0 || code > 0x10ffff) return match;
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
  return String(input).replace(
    /&(#x[0-9a-fA-F]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]*);/g,
    decodeHtmlEntity,
  );
}

/* -------------------------------- Hex ------------------------------- */

export function encodeHex(input) {
  const bytes = utf8Encode(input);
  const enc = hostEncoding();
  if (enc && typeof enc.hexEncode === 'function') return enc.hexEncode(bytes);
  let out = '';
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, '0');
  }
  return out;
}

export function decodeHex(input) {
  const s = String(input).replace(/\s+/g, '');
  if (s.length === 0) return '';
  if (!/^[0-9a-fA-F]+$/.test(s)) throw new Error('不是有效的十六进制字符串');
  if (s.length % 2 !== 0) throw new Error('十六进制字符串长度必须为偶数');
  const enc = hostEncoding();
  if (enc && typeof enc.hexDecode === 'function') {
    try {
      return utf8Decode(enc.hexDecode(s));
    } catch (e) {
      throw new Error('不是有效的十六进制字符串');
    }
  }
  const bytes = new Uint8Array(s.length / 2);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  }
  return utf8Decode(bytes);
}

/* ------------------------------ Unicode ----------------------------- */

export function encodeUnicode(input) {
  const str = String(input);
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

export function decodeUnicode(input) {
  const str = String(input);
  if (str.length === 0) return '';
  let matched = false;
  const out = str.replace(
    /\\(?:u\{([0-9a-fA-F]{1,6})\}|u([0-9a-fA-F]{4})|U([0-9a-fA-F]{8})|x([0-9a-fA-F]{2}))/g,
    (match, braced, u4, u8, x2) => {
      matched = true;
      try {
        if (braced !== undefined) {
          const code = parseInt(braced, 16);
          if (!Number.isFinite(code) || code > 0x10ffff) throw new RangeError();
          return String.fromCodePoint(code);
        }
        if (u8 !== undefined) {
          const code = parseInt(u8, 16);
          if (!Number.isFinite(code) || code > 0x10ffff) throw new RangeError();
          return String.fromCodePoint(code);
        }
        if (u4 !== undefined) return String.fromCharCode(parseInt(u4, 16));
        return String.fromCharCode(parseInt(x2, 16));
      } catch {
        throw new Error(`Unicode 转义序列无效：${match}`);
      }
    },
  );
  if (!matched) throw new Error('不是有效的 Unicode 转义字符串');
  return out;
}

/* ------------------------------- Binary ----------------------------- */

export function encodeBinary(input) {
  const bytes = utf8Encode(input);
  const parts = new Array(bytes.length);
  for (let i = 0; i < bytes.length; i++) {
    parts[i] = bytes[i].toString(2).padStart(8, '0');
  }
  return parts.join(' ');
}

export function decodeBinary(input) {
  const s = String(input).replace(/\s+/g, '');
  if (s.length === 0) return '';
  if (!/^[01]+$/.test(s)) throw new Error('不是有效的二进制字符串');
  if (s.length % 8 !== 0) throw new Error('二进制字符串长度必须是 8 的倍数');
  const bytes = new Uint8Array(s.length / 8);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = parseInt(s.slice(i * 8, i * 8 + 8), 2);
  }
  return utf8Decode(bytes);
}

/* ------------------------------- ROT13 ------------------------------ */

export function rot13(input) {
  return String(input).replace(/[A-Za-z]/g, (ch) => {
    const code = ch.charCodeAt(0);
    const base = code <= 90 ? 65 : 97;
    return String.fromCharCode(((code - base + 13) % 26) + base);
  });
}

/* ------------------------------ 编解码表 ---------------------------- */

export const CODECS = [
  {
    key: 'base64',
    label: 'Base64',
    summary: '文本 ↔ Base64 文本（UTF-8）',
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
    key: 'url',
    label: 'URL',
    summary: 'RFC 3986 百分号编码；解码时 + 视为空格',
    encode: encodeUrl,
    decode: decodeUrl,
  },
  {
    key: 'html',
    label: 'HTML 实体',
    summary: '转义 & < > " \'；解码支持数字与常见命名实体',
    encode: encodeHtml,
    decode: decodeHtml,
  },
  {
    key: 'hex',
    label: 'Hex 十六进制',
    summary: 'UTF-8 字节 ↔ 十六进制文本',
    encode: encodeHex,
    decode: decodeHex,
  },
  {
    key: 'unicode',
    label: 'Unicode 转义',
    summary: '非 ASCII → \\uXXXX；支持 \\u{...} / \\xXX 解码',
    encode: encodeUnicode,
    decode: decodeUnicode,
  },
  {
    key: 'binary',
    label: '二进制',
    summary: 'UTF-8 字节 ↔ 8 位二进制（空格分隔）',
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
];

const CODEC_BY_KEY = new Map(CODECS.map((codec) => [codec.key, codec]));

/**
 * 解析并执行动作：actionId 形如 "encode_base64" / "decode_url"。
 * @returns {{ key: string, label: string, mode: "encode"|"decode", output: string }}
 */
export function runCodec(actionId, input) {
  const match = /^(encode|decode)_([a-z0-9]+)$/.exec(String(actionId || ''));
  if (!match) throw new Error('未知的 Codec 动作');
  const codec = CODEC_BY_KEY.get(match[2]);
  if (!codec) throw new Error('未知的编码类型');
  const mode = match[1];
  const output = mode === 'encode' ? codec.encode(input) : codec.decode(input);
  return {
    key: codec.key,
    mode,
    label: `${codec.label} ${mode === 'encode' ? '编码' : '解码'}`,
    output,
  };
}
