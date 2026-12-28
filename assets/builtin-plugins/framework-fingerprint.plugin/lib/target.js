// lib/target.js — 目标解析、Asset/Service/Application 三级 ID 派生与通用小工具
// 去重键在这里统一生成：Asset(主机) → Service(协议+地址+端口) → Application(路径前缀+认证边界)

export function errText(e) {
  return String((e && e.message) || e || "").slice(0, 200);
}

export function normScheme(s) {
  const v = String(s || "").toLowerCase();
  return v === "https" || v === "wss" ? "https" : "http";
}

export function hostKey(host) {
  return String(host || "").trim().toLowerCase();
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

// 应用边界：按路径首段目录划分；根级页面归入根应用（"")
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
  const s = String(query == null ? "" : query).replace(/^\?/, "");
  if (!s) return out;
  const parts = s.split("&");
  for (const part of parts) {
    if (!part) continue;
    let name = part.split("=")[0];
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
  if (!host) return null;
  const def = scheme === "https" ? 443 : 80;
  let port = Number(o.port || 0);
  if (!port || port < 1 || port > 65535) port = def;
  const base = scheme + "://" + host + (port === def ? "" : ":" + port);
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
  if (!host) return null;
  const def = scheme === "https" ? 443 : 80;
  let port = Number(o.port || 0);
  if (!port || port < 1 || port > 65535) port = def;
  const base = scheme + "://" + host + (port === def ? "" : ":" + port);
  return { key: base, scheme: scheme, host: host, port: port, base: base, triggeredBy: o.triggeredBy || "auto" };
}

export function parseTarget(raw) {
  let text = String(raw == null ? "" : raw).trim();
  if (!text) return null;
  let scheme = "http";
  const m = /^([a-z][a-z0-9+.\-]*):\/\//i.exec(text);
  if (m) {
    scheme = normScheme(m[1]);
    text = text.slice(m[0].length);
  }
  const cut = text.search(/[/?#]/);
  if (cut >= 0) text = text.slice(0, cut);
  if (!text) return null;
  let host = text;
  let port = 0;
  const colon = text.lastIndexOf(":");
  const bracket = text.lastIndexOf("]");
  if (colon > -1 && colon > bracket) {
    const p = text.slice(colon + 1);
    if (/^\d+$/.test(p)) {
      port = parseInt(p, 10);
      host = text.slice(0, colon);
    }
  }
  if (!host) return null;
  return normalizeTarget({ scheme: scheme, host: host, port: port });
}

export function siteLabel(x) {
  const def = x.scheme === "https" ? 443 : 80;
  return x.port && x.port !== def ? x.host + ":" + x.port : x.host;
}

export function keyOf(payload) {
  if (typeof payload === "string") return payload;
  if (payload && typeof payload === "object") {
    const k = payload.payload != null ? payload.payload : payload.value != null ? payload.value : payload.id;
    return k == null ? null : String(k);
  }
  return null;
}
