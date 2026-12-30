// lib/signals.js — 响应解析与信号匹配辅助（纯函数、无 IO）
// 被动识别与主动验证共用；只在内存中匹配原始文本，落盘证据一律经 redactSecrets 脱敏。

const KIND_LABEL = {
  timeout: "超时",
  dns: "DNS 解析失败",
  connect_refused: "连接被拒绝",
  tls_handshake: "TLS 握手失败",
  tls_plain_http: "端口是明文 HTTP",
  proxy_error: "代理错误",
  http_parse: "响应解析失败",
  cancelled: "已取消",
  body_limit: "响应超出上限",
  other: "请求失败",
};

/* ---------------- 响应读取辅助 ---------------- */

// 二进制 Content-Type 判定（代理热路径跳过响应体解码与关键词扫描，仅扫描响应头）
const BINARY_CT_PREFIXES = ["image/", "font/", "audio/", "video/"];
const BINARY_CT_EXACT = {
  "application/octet-stream": 1,
  "application/wasm": 1,
  "application/pdf": 1,
  "application/zip": 1,
  "application/gzip": 1,
  "application/x-gzip": 1,
  "application/x-tar": 1,
  "application/x-rar-compressed": 1,
  "application/x-7z-compressed": 1,
  "application/protobuf": 1,
  "application/x-protobuf": 1,
  "application/grpc": 1,
};

export function isBinaryContentType(ct) {
  if (!ct) return false;
  const semi = String(ct).indexOf(";");
  const mime = (semi >= 0 ? String(ct).slice(0, semi) : String(ct)).trim().toLowerCase();
  if (!mime) return false;
  if (BINARY_CT_EXACT[mime]) return true;
  for (let i = 0; i < BINARY_CT_PREFIXES.length; i++) {
    if (mime.indexOf(BINARY_CT_PREFIXES[i]) === 0) return true;
  }
  return false;
}

export function headerTextOf(res) {
  const out = [];
  const h = res && res.headers;
  if (!h || typeof h !== "object" || Array.isArray(h)) return "";
  for (const k of Object.keys(h)) {
    const v = h[k];
    if (Array.isArray(v)) for (const one of v) out.push(k + ": " + one);
    else if (v != null) out.push(k + ": " + v);
  }
  return out.join("\r\n");
}

// 一次性响应头视图（代理热路径用）：res.headers 只读一次、只遍历一次，
// 从同一份视图派生「响应头文本 / Set-Cookie 文本 / Location」，避免每个响应
// 遍历 res.headers 三遍外加跨边界调用 res.header() / res.headersAll()。
// opts.light=true（被动识别热路径）时不做 res.setCookies/cookies/headersAll 兜底读取
// —— res.headers 已含全部响应头，没有 set-cookie 就真的没有，省掉 2~3 次跨边界读。
export function headerView(res, opts) {
  const light = !!(opts && opts.light);
  const view = { text: "", setCookie: "", location: "", lower: Object.create(null), has: null };
  const h = res && res.headers;
  if (!h || typeof h !== "object" || Array.isArray(h)) {
    if (light) return view;
    view.setCookie = setCookieText(res);
    view.location = locationOf(res, "");
    return view;
  }
  const lower = view.lower;
  view.has = (name) => {
    const k = String(name).toLowerCase();
    return Object.prototype.hasOwnProperty.call(lower, k);
  };

  const keys = Object.keys(h);
  const lines = [];
  const cookies = [];
  let sawCookie = false;
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    const lk = k.toLowerCase();
    const v = h[k];
    if (v == null) continue;
    if (Array.isArray(v)) {
      for (let j = 0; j < v.length; j++) {
        const one = v[j];
        if (one == null) continue;
        lines.push(k + ": " + one);
        if (lk === "set-cookie") {
          sawCookie = true;
          cookies.push(String(one));
        } else if (!lower[lk]) {
          lower[lk] = String(one);
        }
      }
    } else {
      lines.push(k + ": " + v);
      if (lk === "set-cookie") {
        sawCookie = true;
        cookies.push(String(v));
      } else if (!lower[lk]) {
        lower[lk] = String(v);
      }
    }
  }
  view.text = lines.join("\r\n");
  view.location = lower["location"] || "";
  view.setCookie = cookies.join("\r\n");
  if (cookies.length && !lower["set-cookie"]) lower["set-cookie"] = cookies[0]; // has("set-cookie") 语义一致
  if (!sawCookie && !light) view.setCookie = setCookieText(res); // 兜底：解析版 Cookie / headersAll
  return view;
}

export function rawOf(res) {
  if (!res) return "";
  let raw = "";
  try {
    raw = String(res.raw || "");
  } catch (e) {}
  if (raw) return raw;
  const head = headerTextOf(res);
  let body = "";
  try {
    body = typeof res.body === "string" ? res.body : "";
  } catch (e) {}
  return head + (body ? "\r\n\r\n" + body : "");
}

// 仅响应体（不含响应头）：差分判定用（头里时间戳/长度变化会污染相似度）
export function bodyTextOf(res) {
  if (!res) return "";
  try {
    if (typeof res.body === "string" && res.body) return res.body;
  } catch (e) {}
  const raw = rawOf(res);
  const cut = raw.indexOf("\r\n\r\n");
  if (cut >= 0) return raw.slice(cut + 4);
  const cut2 = raw.indexOf("\n\n");
  return cut2 >= 0 ? raw.slice(cut2 + 2) : "";
}

export function reachedOf(res) {
  if (!res) return false;
  if (typeof res.reached === "boolean") return res.reached;
  const st = Number(res.status || 0);
  return st >= 100 && st < 600;
}

export function errorKindOf(res) {
  const d = res && res.errorDetail;
  return d && d.kind ? String(d.kind) : "";
}

export function channelOf(res) {
  const at = (res && res.attempts) || [];
  for (let i = at.length - 1; i >= 0; i--) {
    const a = at[i];
    if (a && a.ok) return "http/" + String(a.proxy || "upstream");
  }
  return "http";
}

export function failureText(res) {
  if (!res) return "无返回";
  const d = res.errorDetail || null;
  const kind = d && d.kind ? String(d.kind) : "";
  const label = KIND_LABEL[kind] || "";
  let msg = String((d && d.message) || (typeof res.error === "string" ? res.error : "") || "").trim();
  if (msg && label && msg.indexOf(label) < 0) msg = label + "：" + msg;
  else if (!msg && label) msg = label;
  if (!msg) msg = "连接失败";
  const at = res.attempts || [];
  if (at.length > 1) msg += "（已尝试 " + at.length + " 条路由/协议）";
  return msg.slice(0, 220);
}

export function logAttempts(run, res, tag) {
  const at = (res && res.attempts) || [];
  const max = Math.min(at.length, 4);
  for (let i = 0; i < max; i++) {
    const a = at[i] || {};
    const via = String(a.scheme || "?") + " / " + String(a.proxy || "upstream");
    const tail = a.ok
      ? "HTTP " + (a.status || 0)
      : String(a.errorKind || "失败") + (a.error ? "：" + String(a.error).slice(0, 80) : "");
    const ms = a.durationMs != null ? " " + a.durationMs + "ms" : "";
    run.log("  · " + (tag || "") + " " + via + " → " + tail + ms);
  }
}

// 把各种形态的 Set-Cookie 数据统一成文本
function cookieText(v) {
  if (v == null) return "";
  if (typeof v === "string") return v;
  if (Array.isArray(v)) return v.map(cookieText).join(", ");
  if (typeof v === "object") {
    if (v.name != null && v.value != null) return String(v.name) + "=" + String(v.value);
    const keys = Object.keys(v);
    if (keys.length > 0 && keys.every((k) => /^\d+$/.test(k))) return keys.map((k) => cookieText(v[k])).join(", ");
    try {
      return JSON.stringify(v);
    } catch (e) {
      return String(v);
    }
  }
  return String(v);
}

export function setCookieText(res) {
  if (!res) return "";
  const out = [];

  // 1) 原始 Set-Cookie 响应头（最可靠）
  try {
    const h = res.headers;
    if (h && typeof h === "object") {
      for (const k of Object.keys(h)) {
        if (String(k).toLowerCase() !== "set-cookie") continue;
        const v = h[k];
        if (Array.isArray(v)) for (const one of v) if (one != null) out.push(String(one));
        else if (v != null) out.push(String(v));
      }
    }
  } catch (e) {}

  // 2) 解析后的 Cookie 对象（SDK v2：res.setCookies / res.cookies）
  if (!out.length) {
    try {
      const parsed = res.setCookies || res.cookies || null;
      const add = (name, v) => {
        if (v == null) return;
        let nm = String(name);
        if (v && typeof v === "object" && !Array.isArray(v)) {
          if (v.name != null) nm = String(v.name);
          out.push(cookieText(v && v.value != null ? v : Object.assign({ name: nm }, v)));
        } else {
          out.push(nm + "=" + cookieText(v));
        }
      };
      if (Array.isArray(parsed)) for (const one of parsed) add(one && one.name != null ? one.name : "", one);
      else if (parsed && typeof parsed === "object") for (const k of Object.keys(parsed)) add(k, parsed[k]);
    } catch (e) {}
  }

  // 3) res.headersAll("set-cookie") 兜底
  if (!out.length) {
    try {
      if (typeof res.headersAll === "function") {
        const all = res.headersAll("set-cookie");
        const txt = cookieText(all);
        if (txt) out.push(txt);
      }
    } catch (e) {}
  }

  return out.join("\r\n");
}

export function locationOf(res, rawText) {
  let loc = "";
  if (res) {
    try {
      if (typeof res.header === "function") loc = String(res.header("location") || "");
    } catch (e) {}
    if (!loc && res.headers && typeof res.headers === "object") {
      for (const k of Object.keys(res.headers)) {
        if (String(k).toLowerCase() !== "location") continue;
        const v = res.headers[k];
        loc = String(Array.isArray(v) ? v[0] : v || "");
        break;
      }
    }
  }
  if (!loc) {
    const m = /(?:^|\r\n)location\s*:\s*([^\r\n]+)/i.exec(String(rawText || ""));
    if (m) loc = m[1].trim();
  }
  return loc;
}

// 把 Location 折成同源 path；跨源（含 //evil.com 协议相对 URL）返回 null（不跟随，只记录）
export function sameOriginPath(loc, t) {
  let s = String(loc || "").trim();
  if (!s) return null;
  if (s.indexOf("//") === 0) s = String(t.scheme || "http") + ":" + s;
  const abs = /^([a-z][a-z0-9+.\-]*):\/\/([^/?#]*)([^]*)$/i.exec(s);
  if (abs) {
    const auth = String(abs[2] || "").split("@").pop().toLowerCase();
    const hostLow = String(t.host || "").toLowerCase();
    const hostBr = hostLow.indexOf(":") >= 0 && hostLow.charAt(0) !== "[" ? "[" + hostLow + "]" : hostLow;
    if (auth && auth !== hostLow && auth !== hostBr && auth !== siteLabelOf(t).toLowerCase()) return null;
    s = abs[3] || "/";
  }
  if (s.charAt(0) !== "/") s = "/" + s;
  return s;
}

function siteLabelOf(t) {
  const def = t.scheme === "https" ? 443 : 80;
  const h = String(t.host || "");
  const fh = h.indexOf(":") >= 0 && h.charAt(0) !== "[" ? "[" + h + "]" : h;
  return t.port && t.port !== def ? fh + ":" + t.port : fh;
}

/* ---------------- 规则匹配上下文 ---------------- */

// opts.withBody=false（热路径大报文）时不触碰 res.body，避免无谓解压；
// opts.withRaw=false（被动识别）时不取 res.raw 全文。
export function responseContexts(res, opts) {
  const o = opts || {};
  let body = "";
  if (o.withBody !== false) {
    try {
      body = typeof res.body === "string" ? res.body : "";
    } catch (e) {
      body = "";
    }
  }
  const raw = o.withRaw === false ? "" : rawOf(res);
  return {
    "set-cookie": setCookieText(res),
    header: headerTextOf(res),
    location: locationOf(res, raw),
    body: body,
    raw: raw,
  };
}

/* ---------------- 请求路径回显屏蔽 ---------------- */

// 错误页常把「请求路径」原样回显到正文（Jetty: Problem accessing /wp-login.php. Reason: Not Found）。
// 主动探测时若直接拿 expect 正则去匹配正文，路径回显会被当成框架特征 → 典型误报源。
// 这里把请求路径（整段 / 末段 / 去扩展名的末段）从文本中抹掉，再交给规则匹配。
function maskTokenOnce(src, token) {
  if (!token) return src;
  const low = src.toLowerCase();
  const t = token.toLowerCase();
  const out = [];
  let i = 0;
  for (;;) {
    const idx = low.indexOf(t, i);
    if (idx < 0) {
      out.push(src.slice(i));
      break;
    }
    out.push(src.slice(i, idx), "\u0000");
    i = idx + t.length;
  }
  return out.join("");
}

export function maskPathEcho(text, path) {
  let s = String(text == null ? "" : text);
  const clean = String(path || "").split("#")[0].split("?")[0];
  if (!s || !clean || clean === "/") return s;
  const toks = [];
  const push = (t) => {
    const k = String(t || "").toLowerCase();
    if (k.length >= 4 && toks.indexOf(k) < 0) toks.push(k);
  };
  push(clean);
  const seg = clean.slice(clean.lastIndexOf("/") + 1);
  push(seg);
  const dot = seg.lastIndexOf(".");
  if (dot > 0) push(seg.slice(0, dot));
  toks.sort((a, b) => b.length - a.length);
  for (const t of toks) s = maskTokenOnce(s, t);
  return s;
}

/* ---------------- 脱敏 ---------------- */

// Cookie / Token / 口令类赋值在落盘前打码（rememberMe=deleteMe 这类框架标记保留）
const SECRET_RE =
  /([A-Za-z0-9_.\-]*(?:sessionid|session_id|token|auth|secret|passw|passwd|pwd|ticket|jwt|api[_-]?key|access[_-]?key|signature)[A-Za-z0-9_.\-]*)\s*([=:])\s*([^;\s,&"'"<>]+)/gi;

export function redactSecrets(text) {
  let s = String(text == null ? "" : text);
  s = s.replace(SECRET_RE, function (m, name, sep) {
    return name + sep + "***";
  });
  return s.slice(0, 400);
}

/* ---------------- 信号匹配 ---------------- */

export function evidenceLine(text, index, signal) {
  const start = text.lastIndexOf("\n", Math.max(0, index - 1)) + 1;
  let end = text.indexOf("\n", index);
  if (end < 0 || end <= start) end = Math.min(text.length, index + 200);
  let line = String(text.slice(start, end)).replace(/\r/g, "").trim();
  if (!line) line = String(signal && signal.re ? signal.re.source : "").slice(0, 80);
  line = redactSecrets(line);
  if (signal && signal.label) line = String(signal.label) + " · " + line;
  return line.slice(0, 200);
}

// signals: [{ id?, from: "set-cookie"|"header"|"location"|"body"|"raw"|"path", re: RegExp, label?, confidence? }]
export function matchSignal(signals, ctxs) {
  if (!Array.isArray(signals) || !signals.length || !ctxs) return null;
  for (let i = 0; i < signals.length; i++) {
    const s = signals[i];
    if (!s || !s.re) continue;
    const key = s.from || "raw";
    const text = ctxs[key] != null ? ctxs[key] : ctxs.raw;
    if (!text) continue;
    const m = s.re.exec(String(text));
    if (!m) continue;
    return {
      ruleId: String(s.id || String(s.re.source).slice(0, 48)),
      detail: evidenceLine(String(text), m.index, s),
      label: s.label ? String(s.label) : "",
      confidence: Number.isFinite(Number(s.confidence)) ? Number(s.confidence) : 80,
    };
  }
  return null;
}
