// lib/http.js —— 定向探测发包辅助
// 把「右键报文快照」变成可改写的探测请求：保留原 Cookie / UA / 认证头，只改本次探测需要的那一处。
// 所有探测统一走 floatsuite.http.tryRequest（禁止 hand-roll TCP）。

export function errText(e) {
  if (!e) return "未知错误";
  return String(e && e.message ? e.message : e).slice(0, 300);
}

// 头对象（object / [[k,v]] / [{name,value}]）统一成 [[k,v], ...]
export function pairsOf(h) {
  const out = [];
  if (!h) return out;
  if (Array.isArray(h)) {
    for (let i = 0; i < h.length; i++) {
      const it = h[i];
      if (Array.isArray(it) && it.length >= 2) {
        const k = String(it[0] === null || it[0] === undefined ? "" : it[0]).trim();
        if (k) out.push([k, String(it[1] === null || it[1] === undefined ? "" : it[1])]);
      } else if (it && typeof it === "object" && it.name !== undefined) {
        const k = String(it.name === null || it.name === undefined ? "" : it.name).trim();
        if (k) out.push([k, it.value === undefined || it.value === null ? "" : String(it.value)]);
      }
    }
    return out;
  }
  if (typeof h === "object") {
    const keys = Object.keys(h);
    for (let i = 0; i < keys.length; i++) {
      const k = String(keys[i] || "").trim();
      if (!k) continue;
      const v = h[keys[i]];
      if (v === null || v === undefined) continue;
      if (Array.isArray(v)) {
        for (let j = 0; j < v.length; j++) {
          if (v[j] !== null && v[j] !== undefined) out.push([k, String(v[j])]);
        }
      } else out.push([k, String(v)]);
    }
  }
  return out;
}

export function headerValue(pairs, name) {
  const k = String(name || "").trim().toLowerCase();
  if (!k) return "";
  const list = pairs || [];
  for (let i = 0; i < list.length; i++) {
    const pair = list[i];
    if (pair && String(pair[0] || "").trim().toLowerCase() === k) {
      return String(pair[1] === null || pair[1] === undefined ? "" : pair[1]);
    }
  }
  return "";
}

export function headerValues(pairs, name) {
  const k = String(name || "").trim().toLowerCase();
  if (!k) return [];
  const list = pairs || [];
  const out = [];
  for (let i = 0; i < list.length; i++) {
    const pair = list[i];
    if (pair && String(pair[0] || "").trim().toLowerCase() === k) {
      out.push(String(pair[1] === null || pair[1] === undefined ? "" : pair[1]));
    }
  }
  return out;
}

// 由 Host / Content-Length 等交给 http 层自动生成，不手动携带
const HOP_HEADERS = { host: 1, "content-length": 1, connection: 1, "transfer-encoding": 1 };

// 合并基础头与本次探测的头补丁（大小写不敏感；值为 null/undefined 表示删除；基础多条 Cookie 自动合并）
export function headerObject(basePairs, patch) {
  const out = {};
  const lower = {};
  const set = function (rawK, v, mergeCookie) {
    const k = String(rawK === null || rawK === undefined ? "" : rawK).trim();
    if (!k) return;
    const lk = k.toLowerCase();
    if (HOP_HEADERS[lk]) return;
    const sv = String(v === null || v === undefined ? "" : v);
    if (lower[lk] !== undefined) {
      if (mergeCookie && lk === "cookie" && out[lower[lk]] && sv) {
        out[lower[lk]] = out[lower[lk]] + "; " + sv;
      } else {
        out[lower[lk]] = sv;
      }
      return;
    }
    lower[lk] = k;
    out[k] = sv;
  };
  const del = function (rawK) {
    const lk = String(rawK === null || rawK === undefined ? "" : rawK).trim().toLowerCase();
    if (lk && lower[lk] !== undefined) {
      delete out[lower[lk]];
      delete lower[lk];
    }
  };
  const base = Array.isArray(basePairs) ? basePairs : [];
  for (let i = 0; i < base.length; i++) {
    if (base[i] && base[i].length >= 2) set(base[i][0], base[i][1], true);
  }
  if (patch && typeof patch === "object") {
    const keys = Object.keys(patch);
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      const v = patch[k];
      if (v === null || v === undefined) del(k);
      else set(k, v, false);
    }
  }
  return out;
}

// 在保留原有 Cookie（含多条 Cookie 头）的前提下，替换/追加某个 Cookie 键
export function cookieWith(target, name, value) {
  const base = headerValues((target && target.headers) || [], "cookie")
    .filter(Boolean)
    .join("; ");
  const want = String(name || "").trim().toLowerCase();
  const parts = [];
  let replaced = false;
  if (base) {
    const segs = base.split(";");
    for (let i = 0; i < segs.length; i++) {
      const s = String(segs[i]).trim();
      if (!s) continue;
      const eq = s.indexOf("=");
      const k = (eq < 0 ? s : s.slice(0, eq)).trim().toLowerCase();
      if (k === want) {
        parts.push(name + "=" + value);
        replaced = true;
      } else parts.push(s);
    }
  }
  if (!replaced) parts.push(name + "=" + value);
  return parts.join("; ");
}

function dec(s) {
  const raw = String(s === null || s === undefined ? "" : s);
  try {
    const r = floatsuite.encoding.urlDecode(raw.replace(/\+/g, " "));
    if (typeof r === "string") return r;
  } catch (e) {}
  try {
    return decodeURIComponent(raw.replace(/\+/g, " "));
  } catch (e) {
    return raw;
  }
}

function enc(s) {
  const raw = String(s === null || s === undefined ? "" : s);
  try {
    const r = floatsuite.encoding.urlEncode(raw);
    if (typeof r === "string") return r;
  } catch (e) {}
  try {
    return encodeURIComponent(raw);
  } catch (e) {
    return raw;
  }
}

// 解析 query / form body 为 [[k, v], ...]（保序，允许多值）
export function parseQueryPairs(str) {
  const out = [];
  const s0 = String(str === null || str === undefined ? "" : str).replace(/^\?/, "");
  if (!s0) return out;
  const segs = s0.split("&");
  for (let i = 0; i < segs.length; i++) {
    const seg = segs[i];
    if (!seg) continue;
    const eq = seg.indexOf("=");
    const rawK = eq < 0 ? seg : seg.slice(0, eq);
    const rawV = eq < 0 ? "" : seg.slice(eq + 1);
    out.push([dec(rawK), dec(rawV)]);
  }
  return out;
}

// 序列化回 query 串：保留裸 / 与 \（目录遍历探测需要路径形态的载荷）
export function buildQuery(pairs) {
  const list = pairs || [];
  const parts = [];
  for (let i = 0; i < list.length; i++) {
    const k = enc(list[i][0]);
    const v = enc(list[i][1]).replace(/%2F/gi, "/").replace(/%5C/gi, "\\");
    parts.push(k + "=" + v);
  }
  return parts.join("&");
}

export function fullUrl(target) {
  if (!target) return "";
  const q = target.query ? "?" + target.query : "";
  return String(target.base || "") + String(target.path || "/") + q;
}

// 从正文里截出命中正则的那一行，作为证据片段（重置 g/y 正则状态避免跳行）
export function matchLine(body, re, maxLen) {
  if (!re) return "";
  const cap = Number(maxLen) > 0 ? Number(maxLen) : 200;
  const text = String(body || "");
  const lines = text.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    if (typeof re.lastIndex === "number") re.lastIndex = 0;
    if (re.test(lines[i])) return lines[i].slice(0, cap);
  }
  if (typeof re.lastIndex === "number") re.lastIndex = 0;
  const m = re.exec(text);
  return m ? String(m[0]).slice(0, cap) : "";
}

function emptyResp(err, kind) {
  return {
    status: 0,
    statusClass: "error",
    reached: false,
    ok: false,
    error: err || "网络请求失败",
    errorKind: kind || "other",
    durationMs: 0,
    body: "",
    raw: "",
    setCookieText: "",
    headersText: "",
    truncated: false,
    header: function () {
      return "";
    },
    headersAll: function () {
      return [];
    },
  };
}

export function summarize(res) {
  // 优先使用 headersList 保留完整多值响应头（如多条 Set-Cookie）
  const rawHeaders =
    res && Array.isArray(res.headersList) && res.headersList.length ? res.headersList : res && res.headers;
  const pairs = pairsOf(rawHeaders);
  let setCookie = headerValues(pairs, "set-cookie").join("\n");
  try {
    if (!setCookie && res && typeof res.headersAll === "function") {
      const l = res.headersAll("set-cookie");
      if (Array.isArray(l) && l.length) setCookie = l.map(String).join("\n");
    }
  } catch (e) {}
  let body = "";
  try {
    body = res && res.body !== null && res.body !== undefined ? String(res.body) : "";
  } catch (e) {}
  if (body.length > 65536) body = body.slice(0, 65536);
  let raw = "";
  try {
    raw = res && res.raw !== null && res.raw !== undefined ? String(res.raw) : "";
  } catch (e) {}
  if (raw.length > 8192) raw = raw.slice(0, 8192);
  const status = Number((res && res.status) || 0);
  // SDK v2.5：reached（收到 100..599 任意状态码即 true）/ statusClass / errorDetail.kind
  const errDetailRaw = (res && res.errorDetail) || null;
  const errorKind = String((errDetailRaw && errDetailRaw.kind) || "");
  const reached = typeof (res && res.reached) === "boolean" ? !!res.reached : status > 0;
  let err =
    String((res && res.error) || "") ||
    String((errDetailRaw && errDetailRaw.message) || "");
  if (!reached && !err) err = "网络请求失败";
  const statusClass = String((res && res.statusClass) || (status > 0 ? Math.floor(status / 100) + "xx" : "error"));
  return {
    status: status,
    statusClass: statusClass,
    reached: reached,
    ok: reached && !err,
    error: err,
    errorKind: errorKind,
    truncated: !!(res && res.truncated),
    durationMs: Number((res && res.durationMs) || 0),
    body: body,
    raw: raw,
    setCookieText: setCookie,
    headersText: pairs
      .map(function (p) {
        return p[0] + ": " + p[1];
      })
      .join("\n")
      .slice(0, 4000),
    header: function (name) {
      const v = headerValue(pairs, name);
      if (v) return v;
      try {
        if (res && typeof res.header === "function") {
          const fallback = res.header(name);
          if (fallback !== null && fallback !== undefined) return String(fallback);
        }
      } catch (e) {}
      return "";
    },
    headersAll: function (name) {
      const list = headerValues(pairs, name);
      if (list.length) return list;
      try {
        if (res && typeof res.headersAll === "function") {
          const fallback = res.headersAll(name);
          if (Array.isArray(fallback)) return fallback.map(String);
        }
      } catch (e) {}
      return [];
    },
  };
}

function resolveProxy(cfg) {
  const mode = String((cfg && cfg.proxyMode) || "direct").toLowerCase();
  if (mode === "upstream") return "upstream";
  if (mode === "auto") return "auto";
  return "direct";
}

function clampTimeout(v, fallback) {
  const n = Number(v);
  if (!isFinite(n) || n <= 0) return fallback;
  return Math.max(500, Math.min(60000, Math.floor(n)));
}

// 构造发包器：同一次检测里所有探测共用（沿用原报文头/Cookie/方法）
export function createTransport(target, cfg) {
  const basePairs = pairsOf((target && target.headers) || []);
  return function send(patch) {
    return sendWith(basePairs, target, cfg, patch);
  };
}

async function sendWith(basePairs, target, cfg, patch) {
  if (!target || !target.host) return emptyResp("缺少目标主机", "other");
  if (!floatsuite.http || typeof floatsuite.http.tryRequest !== "function") {
    return emptyResp("当前环境不支持 floatsuite.http.tryRequest", "other");
  }
  const p = patch && typeof patch === "object" ? patch : {};
  const scheme = String(target.scheme || "http").toLowerCase() === "https" ? "https" : "http";
  const defPort = scheme === "https" ? 443 : 80;
  const port = Number(target.port) > 0 ? Number(target.port) : defPort;
  const method = String(p.method || target.method || "GET").toUpperCase();
  const headers = headerObject(basePairs, p.headers || null);
  const timeoutMs = clampTimeout(p.timeoutMs !== undefined ? p.timeoutMs : cfg && cfg.timeoutMs, 6000);
  let body;
  if (p.body !== undefined) body = p.body;
  else if (method !== "GET" && method !== "HEAD" && target.body) body = target.body;
  const opts = {
    scheme: scheme,
    host: String(target.host).trim(),
    port: port,
    path: p.path !== undefined ? p.path : target.path || "/",
    query: p.query !== undefined ? p.query : target.query || "",
    method: method,
    headers: headers,
    proxy: resolveProxy(cfg),
    timeoutMs: timeoutMs,
    followRedirects: false,
    retries: 0,
    throwOnError: false,
    recordToHistory: false,
    maxResponseBytes: 131072,
    readIdleTimeoutMs: Math.min(3000, timeoutMs),
    decompress: true,
    autoContentLength: true,
  };
  if (body !== undefined && body !== null && body !== "") opts.body = body;
  let res = null;
  try {
    res = await floatsuite.http.tryRequest(opts);
  } catch (e) {
    return emptyResp(errText(e), "other");
  }
  if (!res || typeof res !== "object") return emptyResp("无响应对象", "other");
  return summarize(res);
}
