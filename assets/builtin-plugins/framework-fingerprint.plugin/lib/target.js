// lib/target.js — 目标解析、Asset/Service/Application 三级 ID 派生与通用小工具
// 去重键在这里统一生成：Asset(主机) → Service(协议+地址+端口) → Application(路径前缀+认证边界)

const ALLOWED_SCHEMES = { http: "http", https: "https", ws: "http", wss: "https" };
const BAD_HOST_RE = /[\s/\\?#"'<>@,;]|[\u0000-\u001f\u007f]/;
const IPV6_BODY_RE = /^[0-9a-f:.]+$/i;
const HOSTNAME_RE = /^[a-z0-9](?:[a-z0-9._-]{0,251}[a-z0-9])?$/i;

export function errText(e) {
  return String((e && e.message) || e || "").slice(0, 200);
}

export function normScheme(s) {
  const v = String(s || "").toLowerCase();
  return v === "https" || v === "wss" ? "https" : "http";
}

export function hostKey(host) {
  return String(host == null ? "" : host).trim().toLowerCase();
}

export function isValidHost(host) {
  const h = hostKey(host);
  if (!h || h.length > 255 || BAD_HOST_RE.test(h)) return false;
  if (h.charAt(0) === "[" || h.charAt(h.length - 1) === "]") {
    if (h.charAt(0) !== "[" || h.charAt(h.length - 1) !== "]") return false;
    const inner = h.slice(1, -1);
    return inner.length >= 2 && inner.indexOf(":") >= 0 && IPV6_BODY_RE.test(inner);
  }
  if (h.indexOf(":") >= 0) {
    return h.length >= 2 && IPV6_BODY_RE.test(h);
  }
  if (h.indexOf("..") >= 0) return false;
  return HOSTNAME_RE.test(h);
}

// URL authority 中的主机部分：裸 IPv6 地址必须补方括号，避免拼出 http://::1:8080
export function formatHost(host) {
  const h = hostKey(host);
  if (!h) return "";
  if (h.indexOf(":") >= 0 && h.charAt(0) !== "[") return "[" + h + "]";
  return h;
}

export function originBase(scheme, host, port) {
  const sc = normScheme(scheme);
  const fh = formatHost(host);
  if (!fh) return "";
  const def = sc === "https" ? 443 : 80;
  let p = Number(port || 0);
  if (!Number.isFinite(p) || p < 1 || p > 65535) p = def;
  return sc + "://" + fh + (p === def ? "" : ":" + p);
}

export function pathnameOf(p) {
  let s = String(p == null ? "" : p);
  // 热路径（每个请求/响应各一次）：用 indexOf 代替正则 search，避免每次构造正则结果
  const q = s.indexOf("?");
  const h = s.indexOf("#");
  let cut = -1;
  if (q >= 0 && h >= 0) cut = q < h ? q : h;
  else if (q >= 0) cut = q;
  else if (h >= 0) cut = h;
  if (cut >= 0) s = s.slice(0, cut);
  if (!s) s = "/";
  if (s.charAt(0) !== "/") s = "/" + s;
  return s;
}

const STATIC_PATH_RE =
  /\.(js|mjs|css|png|jpe?g|gif|svg|ico|webp|bmp|woff2?|ttf|eot|map|mp4|mp3|avi|zip|gz|rar|pdf|txt|xml|json)(\?|$)/i;

// 代表性 URL 选择：静态资源不进入探测入口候选
export function isPagePath(path) {
  return !STATIC_PATH_RE.test(pathnameOf(path));
}

// 应用边界：按路径首段目录划分；根级页面归入根应用（""）
export function appPrefix(path) {
  // 热路径版本（每个请求/响应各一次）：不 split、不 filter，直接按两个 '/' 定位首段
  const p = pathnameOf(path);
  if (!p || p === "/") return "";
  let i = 1;
  while (i < p.length && p.charAt(i) === "/") i++;
  const start = i;
  const j = p.indexOf("/", start);
  if (j < 0) return ""; // 只有一段 → 根应用
  let k = j + 1;
  while (k < p.length && p.charAt(k) === "/") k++;
  if (k >= p.length) return ""; // 末尾就是 "/"（/app/ 仍只算一段）→ 根应用
  return "/" + p.slice(start, j);
}

// 只保留参数名（不落盘参数值）：供 CheckboxInterceptor 探测定位「可回显参数」
export function queryNames(query) {
  const out = [];
  if (typeof query !== "string" || !query) return out;
  const s = query.charAt(0) === "?" ? query.slice(1) : query;
  if (!s) return out;
  const parts = s.split("&");
  for (let i = 0; i < parts.length; i++) {
    const part = parts[i];
    if (!part) continue;
    const eq = part.indexOf("=");
    let name = eq >= 0 ? part.slice(0, eq) : part;
    try {
      name = decodeURIComponent(name);
    } catch (e) {}
    name = String(name || "").trim();
    if (!name || name.length > 40) continue;
    if (out.indexOf(name) < 0) out.push(name);
    if (out.length >= 8) break;
  }
  return out;
}

export function idsOf(o) {
  if (!o) return null;
  const scheme = normScheme(o.scheme);
  const host = hostKey(o.host);
  if (!isValidHost(host)) return null;
  const def = scheme === "https" ? 443 : 80;
  let port = Number(o.port || 0);
  if (!Number.isFinite(port) || port < 1 || port > 65535) port = def;
  const base = originBase(scheme, host, port);
  const path = pathnameOf(o.path);
  const prefix = appPrefix(path);
  return {
    assetId: "asset:" + host,
    serviceId: "svc:" + base,
    appId: "app:" + base + prefix,
    scheme: scheme,
    host: host,
    port: port,
    base: base,
    path: path,
    prefix: prefix,
  };
}

export function normalizeTarget(o) {
  if (!o) return null;
  const scheme = normScheme(o.scheme);
  const host = hostKey(o.host);
  if (!isValidHost(host)) return null;
  const def = scheme === "https" ? 443 : 80;
  let port = Number(o.port || 0);
  if (!Number.isFinite(port) || port < 1 || port > 65535) port = def;
  const base = originBase(scheme, host, port);
  return { key: base, scheme: scheme, host: host, port: port, base: base, triggeredBy: o.triggeredBy || "auto" };
}

export function parseTarget(raw) {
  let text = String(raw == null ? "" : raw).trim();
  if (!text) return null;
  let scheme = "http";
  const m = /^([a-z][a-z0-9+.\-]*):\/\//i.exec(text);
  if (m) {
    const mapped = ALLOWED_SCHEMES[String(m[1]).toLowerCase()];
    if (!mapped) return null;
    scheme = mapped;
    text = text.slice(m[0].length);
  } else if (/^[a-z][a-z0-9+.\-]*:/i.test(text) && !/^[a-z0-9._-]+:\d+(?:[/?#]|$)/i.test(text) && text.charAt(0) !== "[") {
    // 拒绝 javascript: / mailto: / ftp: 等非 host:port 前缀（放行纯 IPv6 字面量）
    if (!IPV6_BODY_RE.test(text.split(/[/?#]/)[0])) return null;
  }

  let authority = text;
  let rawPath = "/";
  const cut = text.search(/[/?#]/);
  if (cut >= 0) {
    authority = text.slice(0, cut);
    rawPath = text.slice(cut);
  }
  if (!authority) return null;

  // 剥离 userinfo@（如 http://user:pass@host:8080/app）
  const at = authority.lastIndexOf("@");
  if (at >= 0) authority = authority.slice(at + 1);
  if (!authority) return null;

  let host = authority;
  let port = 0;
  if (authority.charAt(0) === "[") {
    const close = authority.indexOf("]");
    if (close < 0) return null;
    host = authority.slice(0, close + 1);
    const tail = authority.slice(close + 1);
    if (tail) {
      if (tail.charAt(0) !== ":" || !/^\d+$/.test(tail.slice(1))) return null;
      port = parseInt(tail.slice(1), 10);
      if (port < 1 || port > 65535) return null;
    }
  } else {
    const firstColon = authority.indexOf(":");
    const lastColon = authority.lastIndexOf(":");
    if (firstColon >= 0 && firstColon === lastColon) {
      const p = authority.slice(lastColon + 1);
      if (!/^\d+$/.test(p)) return null;
      port = parseInt(p, 10);
      if (port < 1 || port > 65535) return null;
      host = authority.slice(0, lastColon);
    }
  }

  if (!isValidHost(host)) return null;
  const norm = normalizeTarget({ scheme: scheme, host: host, port: port });
  if (!norm) return null;
  norm.path = pathnameOf(rawPath);
  norm.prefix = appPrefix(norm.path);
  return norm;
}

export function siteLabel(x) {
  const def = x.scheme === "https" ? 443 : 80;
  const fh = formatHost(x.host);
  return x.port && x.port !== def ? fh + ":" + x.port : fh;
}

export function keyOf(payload) {
  if (typeof payload === "string") return payload;
  if (payload && typeof payload === "object") {
    const k = payload.payload != null ? payload.payload : payload.value != null ? payload.value : payload.id;
    return k == null ? null : String(k);
  }
  return null;
}
