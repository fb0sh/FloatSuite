// lib/collector.js — 阶段一：按任务(job)高速收集 JS 资产（带安全护栏防内存溢出）
//   · 抓入口 HTML → 解析 <base href> / <script src> / modulepreload / 内联脚本
//   · 可选 SDK v2.10 浏览器化（floatsuite.browser.*）：
//       - moli：floatsuite.browser.fetch 动态渲染 + traceNetwork + 截图
//       - active：floatsuite.browser.session 复用 console.browser 已连接浏览器（渲染 / Cookie / 截图）
//       - 在页面里 eval 只读运行时快照（window 配置 / 脚本 / resource timing / 表单）落库为 kind=runtime 资产
//       - 提取的登录 Cookie 合并进本任务请求（后续同域抓取 / Agent 探活自动带登录态；跨域静态 CDN 自动剥离凭据）
//   · 过滤常见第三方统计与 CDN 库、跳过 SPA HTML Fallback 误判，按 URL 去重
//   · 批量抓取 JS（floatsuite.http.batch，失败回落逐条 tryGet）
//   · 对每份 JS 做轻量正则预索引（baseURL / /api/ / fetch( / axios / 路由表关键字 / sourceMappingURL）
//   · 从 JS 字面量中发现 webpack/vite 异步 chunk（.js/.mjs/.cjs）与微前端入口（仅限同域）

import {
  fileNameOf,
  getAssetByUrl,
  hostRelated,
  normalizeBrowserMode,
  parseHeaderLines,
  resolveUrl,
  upsertAsset,
  upsertEndpoint,
} from "./store.js";
import {
  STATIC_RES_RE,
  browserCapture,
  captureScreenshotFromSession,
  closePageSession,
  mergeCookieHeaders,
  openPageSession,
  readCookiesFromSession,
  readRuntimeSnapshot,
} from "./browser.js";

const BASE_HREF_RE = /<base\b[^>]*\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))[^>]*>/i;
const SCRIPT_SRC_RE = /<script\b[^>]*\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))[^>]*>/gi;
const INLINE_SCRIPT_RE = /<script\b([^>]*)>([\s\S]*?)<\/script>/gi;
const LINK_RE = /<link\b([^>]*)>/gi;
const JS_LITERAL_RE = /["'`]([^"'`\s<>]{2,200}\.(?:m?js|cjs)(?:\?[^"'`\s<>]*)?)["'`]/g;
const SOURCE_MAP_RE = /(?:\/\/|\/\*)[#@]\s*sourceMappingURL=([^\s"'`<>]+)/g;
const PUBLIC_PATH_RE = /(?:__webpack_require__\.p\s*=|\bpublicPath\s*:\s*)["']([^"']{1,200})["']/;

const INLINE_MAX = 60; // 内联脚本段数上限
const MAP_MAX = 30; // 单任务 .js.map 抓取上限
const PER_FILE_CHUNK_MAX = 150; // 单文件内发现的异步 chunk 上限（防单文件字面量爆炸）
// 配置 0 = 不限时启用的内部安全护栏，避免超大站撑爆 QuickJS VM 内存或 SQLite
const HARD_MAX_BYTES = 8 * 1024 * 1024; // 单文件 8 MB
const HARD_MAX_JS = 500; // 单任务最多抓取 500 个 JS 资产
const HARD_MAX_QUEUE = 1500; // 候选队列上限
const HARD_MAX_TOTAL_BYTES = 64 * 1024 * 1024; // 单任务总资产字节上限 64 MB

// 第三方统计 / 探测 / 广告脚本（按域名或路径关键字过滤）
const THIRD_PARTY_PATTERNS = [
  "google-analytics.com",
  "googletagmanager.com",
  "gtag/js",
  "doubleclick.net",
  "googleadservices",
  "hm.baidu.com",
  "pos.baidu.com",
  "cnzz.com",
  "51.la",
  "umami",
  "plausible.io",
  "matomo",
  "sentry.io",
  "sentry-cdn",
  "hotjar.com",
  "clarity.ms",
  "connect.facebook.net",
  "facebook.net",
  "mixpanel",
  "segment.io",
  "bugsnag",
  "newrelic.com",
  "nr-data.net",
];

const CDN_PATTERN =
  /(?:cdn\.jsdelivr\.net|cdnjs\.cloudflare\.com|unpkg\.com|ajax\.googleapis\.com|code\.jquery\.com|cdn\.bootcdn\.net|static\.bootcdn\.net|cdn\.staticfile\.org|lib\.baidu\.com)/i;

export function isThirdPartyUrl(url) {
  const s = String(url == null ? "" : url).toLowerCase();
  if (!s) return true;
  if (CDN_PATTERN.test(s)) return true;
  for (const p of THIRD_PARTY_PATTERNS) {
    if (s.indexOf(p) >= 0) return true;
  }
  return false;
}

// 识别 SPA history fallback 返回的 HTML 错误页，防止被当成 JS / sourcemap 入库
export function isHtmlFallback(contentType, text) {
  const ct = String(contentType || "").toLowerCase();
  if (ct.indexOf("text/html") >= 0 || ct.indexOf("application/xhtml") >= 0) return true;
  const head = String(text || "")
    .slice(0, 256)
    .trimStart()
    .toLowerCase();
  return head.startsWith("<!doctype html") || head.startsWith("<html") || head.startsWith("<?xml");
}

export function safeText(res) {
  if (!res) return "";
  try {
    if (typeof res.text === "function") {
      const t = res.text();
      return typeof t === "string" ? t : String(t == null ? "" : t);
    }
  } catch (e) {}
  try {
    if (typeof res.body === "string") return res.body;
  } catch (e) {}
  return "";
}

// 统一请求选项（阶段一抓取 / Agent 补抓 / 验活共用自定义 Header 与 Cookie）
export function requestOpts(cfg, extra) {
  const headers = parseHeaderLines(cfg && cfg.headers ? String(cfg.headers) : "");
  if (cfg && cfg.cookies) {
    let hasCookie = false;
    for (const k of Object.keys(headers)) {
      if (k.toLowerCase() === "cookie") hasCookie = true;
    }
    if (!hasCookie) headers["Cookie"] = String(cfg.cookies);
  }
  const opts = {
    headers: headers,
    timeoutMs: 20000,
    retries: 1,
    followRedirects: true,
    maxResponseBytes: HARD_MAX_BYTES,
  };
  if (extra && typeof extra === "object") {
    for (const k of Object.keys(extra)) {
      if (k === "headers" && extra.headers && typeof extra.headers === "object") {
        opts.headers = Object.assign({}, headers, extra.headers);
      } else {
        opts[k] = extra[k];
      }
    }
  }
  return opts;
}

// 仅对目标同域/子域附带 Cookie 与 Authorization，防止凭据泄漏到跨域静态 CDN
export function requestOptsForUrl(url, target, cfg, extra) {
  const opts = requestOpts(cfg, extra);
  if (!hostRelated(url, target) && opts.headers) {
    const clean = {};
    for (const k of Object.keys(opts.headers)) {
      const low = k.toLowerCase();
      if (low === "cookie" || low === "authorization" || low === "x-api-key" || low === "x-auth-token") continue;
      clean[k] = opts.headers[k];
    }
    opts.headers = clean;
  }
  return opts;
}

/* ---------------- 轻量正则预索引 ---------------- */

const CLUE_PATTERNS = [
  {
    k: "base",
    re: /(?:baseURL|baseUrl|base_api|baseAPI|API_BASE|apiBase|API_URL|API_HOST|VITE_[A-Z0-9_]+|REACT_APP_[A-Z0-9_]+|NEXT_PUBLIC_[A-Z0-9_]+)\s*[:=]\s*["'`]([^"'`\n]{1,200})["'`]/g,
  },
  {
    k: "api",
    re: /["'`](\/[A-Za-z0-9_\-.{}$/]*(?:api|rest|graphql|v[1-9])[A-Za-z0-9_\-.{}$/]*)["'`]/g,
  },
  {
    k: "http",
    re: /(?:\bfetch\s*\(|\baxios(?:\.[a-z]+)?\s*\(|\bXMLHttpRequest\b|\$\.ajax\s*\(|\bnavigator\.sendBeacon\s*\()/g,
  },
  {
    k: "route",
    re: /(?:\bcreateBrowserRouter\b|\bcreateRouter\b|\buseRoutes\b|\bpath\s*:\s*["'][^"']{1,80}["']|\broutes\s*:\s*\[)/g,
  },
  {
    k: "url",
    re: /["'`](https?:\/\/[A-Za-z0-9_\-.]+(?::\d+)?\/[A-Za-z0-9_\-./?=&%]{1,140})["'`]/g,
  },
  {
    k: "map",
    re: /sourceMappingURL=([^\s"'`<>]+)/g,
  },
];

export function preIndex(source) {
  const src = String(source == null ? "" : source);
  const clues = [];
  let count = 0;
  for (const p of CLUE_PATTERNS) {
    let m = null;
    let n = 0;
    let guard = 0;
    p.re.lastIndex = 0;
    while ((m = p.re.exec(src)) && guard++ < 500) {
      if (!m[0]) {
        p.re.lastIndex++;
        continue;
      }
      count++;
      n++;
      if (clues.length < 60) {
        const text = String(m[0]).replace(/\s+/g, " ").slice(0, 140);
        clues.push({ k: p.k, t: text, o: m.index });
      }
      if (n >= 40) break;
    }
  }
  return { clues: clues, count: count };
}

/* ---------------- chunk / 微前端入口发现 ---------------- */

function discoverChunks(source, target, assetUrl) {
  const out = [];
  let chunkBase = target.origin + "/";
  const pm = PUBLIC_PATH_RE.exec(source);
  if (pm && pm[1]) {
    const pb = String(pm[1]);
    if (/^https?:\/\//i.test(pb)) {
      chunkBase = pb.endsWith("/") ? pb : pb + "/";
    } else {
      const resolved = resolveUrl(target.origin + "/", pb);
      if (resolved) chunkBase = resolved.endsWith("/") ? resolved : resolved + "/";
    }
  } else if (assetUrl && /^https?:\/\//i.test(assetUrl)) {
    const idx = assetUrl.split("?")[0].split("#")[0].lastIndexOf("/");
    if (idx > 8) chunkBase = assetUrl.slice(0, idx + 1);
  }
  JS_LITERAL_RE.lastIndex = 0;
  let m = null;
  let guard = 0;
  while ((m = JS_LITERAL_RE.exec(source)) && guard++ < 4000) {
    if (out.length >= PER_FILE_CHUNK_MAX) break;
    const raw = String(m[1] || "");
    if (raw.length < 5) continue;
    if (/[\\{}<>$]/.test(raw)) continue;
    if (raw.indexOf("://") >= 0) {
      if (!/^https?:\/\//i.test(raw)) continue;
      if (!hostRelated(raw, target)) continue;
      if (isThirdPartyUrl(raw)) continue;
      out.push({ url: raw });
      continue;
    }
    const looksPath =
      raw.indexOf("/") >= 0 ||
      /[-.][0-9a-f]{6,}\.(?:m?js|cjs)/i.test(raw) ||
      /^(?:chunk|async|vendor|vendors|runtime|app|main|umi|index|polyfills|framework|common)[\w.-]*\.(?:m?js|cjs)/i.test(raw);
    if (!looksPath) continue;
    if (isThirdPartyUrl(raw)) continue;
    const base = raw.startsWith("/")
      ? target.origin + "/"
      : (raw.startsWith("./") || raw.startsWith("../")) && assetUrl
      ? assetUrl
      : chunkBase;
    const abs = resolveUrl(base, raw);
    if (!abs || !/^https?:\/\//i.test(abs)) continue;
    if (abs === target.url) continue;
    if (!hostRelated(abs, target)) continue;
    out.push({ url: abs });
  }
  return out;
}

/* ---------------- 批量抓取 ---------------- */

function normalizeHttpResult(r) {
  if (!r) return { ok: false, status: 0, url: "", contentType: "", text: "", truncated: false, error: "no response" };
  let text = "";
  try {
    text = safeText(r);
  } catch (e) {
    text = "";
  }
  const status = Number(r.status) || 0;
  let ct = "";
  try {
    ct = String(r.contentType || (typeof r.header === "function" ? r.header("content-type") : "") || "");
  } catch (e) {}
  return {
    ok: !!r.ok,
    status: status,
    url: String(r.url || ""),
    contentType: ct,
    text: text,
    truncated: !!r.truncated,
    error: r.error ? String(r.error) : null,
  };
}

// 优先用 floatsuite.http.batch 并发抓取（按同域/跨域分组隔离凭据）；失败回落逐条 tryGet
function fetchGroup(urls, target, cfg, maxBytes, sameOrigin) {
  const opts = sameOrigin
    ? requestOpts(cfg, { maxResponseBytes: maxBytes })
    : requestOptsForUrl("https://cdn.invalid/", target, cfg, { maxResponseBytes: maxBytes });
  if (urls.length > 1 && floatsuite.http && typeof floatsuite.http.batch === "function") {
    try {
      const out = floatsuite.http.batch(urls, { concurrency: 8, defaults: opts });
      if (Array.isArray(out) && out.length === urls.length) {
        const norm = out.map(normalizeHttpResult);
        let anyReached = false;
        for (const n of norm) {
          if (n.status > 0) {
            anyReached = true;
            break;
          }
        }
        if (anyReached) return norm;
      }
    } catch (e) {}
  }
  return urls.map((u) => normalizeHttpResult(floatsuite.http.tryGet(u, requestOptsForUrl(u, target, cfg, { maxResponseBytes: maxBytes }))));
}

function fetchBatch(urls, target, cfg, maxBytes) {
  const sameIdx = [];
  const sameUrls = [];
  const extIdx = [];
  const extUrls = [];
  for (let i = 0; i < urls.length; i++) {
    if (hostRelated(urls[i], target)) {
      sameIdx.push(i);
      sameUrls.push(urls[i]);
    } else {
      extIdx.push(i);
      extUrls.push(urls[i]);
    }
  }
  const results = new Array(urls.length);
  if (sameUrls.length) {
    const r = fetchGroup(sameUrls, target, cfg, maxBytes, true);
    for (let i = 0; i < sameIdx.length; i++) results[sameIdx[i]] = r[i];
  }
  if (extUrls.length) {
    const r = fetchGroup(extUrls, target, cfg, maxBytes, false);
    for (let i = 0; i < extIdx.length; i++) results[extIdx[i]] = r[i];
  }
  return results;
}

/* ---------------- 浏览器观测入端点表 ---------------- */

// 把运行时观测到的 XHR / fetch 写入端点表（置信度 62，分类「运行时观测」）
function recordObserved(db, jobId, target, network, viaLabel) {
  let recorded = 0;
  const seen = {};
  for (const n of network) {
    if (!n || !/^https?:\/\//i.test(n.url)) continue;
    const cleanUrl = String(n.url).split("#")[0];
    const method = String(n.method || "GET").toUpperCase();
    if (seen[cleanUrl + " " + method]) continue;
    seen[cleanUrl + " " + method] = 1;
    if (cleanUrl === target.url) continue;
    if (isThirdPartyUrl(cleanUrl)) continue;
    if (STATIC_RES_RE.test(cleanUrl)) continue;
    if (!hostRelated(cleanUrl, target) && !/(?:xhr|fetch|json|text|api)/i.test(n.type)) continue;
    if (/^(?:data|blob|about|chrome-extension):/i.test(cleanUrl)) continue;
    const ep = upsertEndpoint(db, jobId, target, {
      method: method,
      fullUrl: cleanUrl,
      authType: "unknown",
      category: "运行时观测",
      callerModule: viaLabel || "浏览器运行时观测",
      sourceFile: "network trace",
      evidence: "浏览器观测：" + method + " " + cleanUrl + (n.status ? " → HTTP " + n.status : ""),
      confidence: 62,
    });
    if (ep) recorded++;
  }
  return recorded;
}

// 运行时只读快照落库为 kind=runtime 资产（Agent 用 search_js / read_js_slice 读取 window 配置等）
function saveRuntimeAsset(db, job, target, snapshot, via) {
  if (!snapshot || typeof snapshot !== "object") return 0;
  let snap = snapshot;
  try {
    snap = JSON.parse(JSON.stringify(snapshot));
  } catch (e) {
    snap = snapshot;
  }
  if (snap && typeof snap.html === "string" && snap.html.length > 200000) {
    snap.html = snap.html.slice(0, 200000) + "\n…[html truncated]";
  }
  let text = "";
  try {
    text = JSON.stringify(snap, null, 1);
  } catch (e) {
    text = String(snapshot);
  }
  if (text.length > 600 * 1024) text = text.slice(0, 600 * 1024);
  if (!text) return 0;
  const idx = preIndex(text);
  upsertAsset(db, job, {
    target: target.id,
    url: "runtime://" + target.host + "/page-runtime.json",
    filename: "page-runtime.json",
    kind: "runtime",
    via: via || "browser",
    size: text.length,
    source: text,
    clue_count: idx.count,
    clues: JSON.stringify(idx.clues),
  });
  return text.length;
}

function htmlBaseUrl(html, pageUrl) {
  const bm = BASE_HREF_RE.exec(html);
  const href = bm ? String(bm[1] || bm[2] || bm[3] || "").trim() : "";
  if (!href) return pageUrl;
  const resolved = resolveUrl(pageUrl, href);
  return resolved && /^https?:\/\//i.test(resolved) ? resolved : pageUrl;
}

/* ---------------- 主流程 ---------------- */

export async function collectAssets(db, jobId, target, cfg, run) {
  const job = String(jobId == null ? "" : jobId);
  const userJsCap = Number(cfg.max_js) > 0 ? Math.floor(Number(cfg.max_js)) : 0;
  const effectiveJsCap = userJsCap > 0 ? Math.min(userJsCap, HARD_MAX_JS) : HARD_MAX_JS;
  const kbCap = Number(cfg.max_js_kb) > 0 ? Math.floor(Number(cfg.max_js_kb)) : 0;
  const maxBytes = kbCap > 0 ? Math.min(kbCap * 1024, 16 * 1024 * 1024) : HARD_MAX_BYTES;
  const browserMode = normalizeBrowserMode(cfg.browser_mode);

  const seen = {}; // url -> 1（已入队 / 已抓取）
  const queue = []; // { url, via, kind }
  const pendingMaps = []; // { jsUrl, mapUrl }
  let fetchedJs = 0;
  let maps = 0;
  let inlineCount = 0;
  let entryStatus = 0;
  let bytesTotal = 0;
  let rendered = false;
  let observed = 0;
  let networkCount = 0;
  let browserTitle = "";
  let browserUrl = "";
  let browserUsedMode = "";
  let shotInfo = null;
  let shotSkipped = false;
  let cookiesReused = false;
  let cookieNames = 0;
  let runtimeSaved = 0;
  let skippedHtml = 0;

  function enqueue(url, via, kind) {
    if (!url || queue.length >= HARD_MAX_QUEUE) return false;
    const clean = String(url).split("#")[0];
    if (!clean || seen[clean]) return false;
    if (isThirdPartyUrl(clean)) return false;
    seen[clean] = 1;
    queue.push({ url: clean, via: via || "discover", kind: kind || null });
    return true;
  }

  function applyCookieHeader(header) {
    const h = String(header || "").trim();
    if (!h) return false;
    const before = String(cfg.cookies || "");
    cfg.cookies = mergeCookieHeaders(before, h);
    if (cfg.cookies !== before) {
      cookiesReused = true;
      cookieNames = Math.max(cookieNames, cfg.cookies.split(";").filter(Boolean).length);
    }
    return true;
  }

  /* 1. 入口 HTML（静态） */
  run.progress(1, 8, "抓取入口 HTML");
  const entryRes = floatsuite.http.tryGet(target.url, requestOpts(cfg, { maxResponseBytes: 5 * 1024 * 1024 }));
  entryStatus = entryRes && Number(entryRes.status) ? Number(entryRes.status) : 0;
  const html = safeText(entryRes);
  if (!entryRes || (!entryRes.ok && entryStatus === 0)) {
    const err = (entryRes && entryRes.error) || "入口页请求失败";
    run.log("入口页抓取失败：" + err);
    return { ok: false, error: err, assets: 0, js: 0, inline: 0, maps: 0, entryStatus: entryStatus, browser_mode: browserMode };
  }
  const entryFinalUrl = entryRes.url && /^https?:\/\//i.test(String(entryRes.url)) ? String(entryRes.url) : target.url;
  const entryBase = htmlBaseUrl(html, entryFinalUrl);
  bytesTotal += html.length;
  run.log("入口 HTML HTTP " + entryStatus + " · " + html.length + " chars → " + entryFinalUrl);
  upsertAsset(db, job, {
    target: target.id,
    url: target.url,
    filename: fileNameOf(target.url) || "index.html",
    kind: "html",
    via: "entry",
    size: html.length,
    source: html.slice(0, 400 * 1024),
    clue_count: 0,
    clues: "[]",
  });

  if (run.cancelled()) {
    return { ok: true, assets: 1, js: 0, inline: 0, maps: 0, entryStatus: entryStatus, bytes: bytesTotal, browser_mode: browserMode, error: null };
  }

  /* 2. <script src> + modulepreload / preload(as=script) */
  let m = null;
  SCRIPT_SRC_RE.lastIndex = 0;
  for (let g = 0; g < 1200 && (m = SCRIPT_SRC_RE.exec(html)); g++) {
    const src = m[1] || m[2] || m[3] || "";
    if (!src) continue;
    if (/^(?:data|blob|javascript|about):/i.test(src)) continue;
    const abs = resolveUrl(entryBase, src);
    if (abs && /^https?:\/\//i.test(abs)) enqueue(abs, "html", null);
  }
  LINK_RE.lastIndex = 0;
  for (let g = 0; g < 1200 && (m = LINK_RE.exec(html)); g++) {
    const attrs = m[1] || "";
    const relM = /\brel\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/i.exec(attrs);
    const rel = relM ? String(relM[1] || relM[2] || relM[3] || "").toLowerCase() : "";
    if (rel.indexOf("modulepreload") < 0 && rel.indexOf("preload") < 0) continue;
    const hrefM = /\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/i.exec(attrs);
    const href = hrefM ? String(hrefM[1] || hrefM[2] || hrefM[3] || "") : "";
    if (!href) continue;
    const asM = /\bas\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/i.exec(attrs);
    const asVal = asM ? String(asM[1] || asM[2] || asM[3] || "").toLowerCase() : "";
    if (asVal && asVal !== "script") continue;
    if (rel.indexOf("modulepreload") < 0 && !/\.(?:m?js|cjs)(\?|$)/i.test(href)) continue;
    const abs = resolveUrl(entryBase, href);
    if (abs && /^https?:\/\//i.test(abs)) enqueue(abs, "preload", null);
  }
  run.log("HTML 中发现 " + queue.length + " 个脚本候选");

  /* 3. 内联脚本入库（预索引，Agent 可 search_js / read_js_slice） */
  INLINE_SCRIPT_RE.lastIndex = 0;
  for (let g = 0; g < 400 && (m = INLINE_SCRIPT_RE.exec(html)); g++) {
    const attrs = m[1] || "";
    if (/\bsrc\s*=/i.test(attrs)) continue;
    const typeM = /\btype\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/i.exec(attrs);
    const typeVal = typeM ? String(typeM[1] || typeM[2] || typeM[3] || "").toLowerCase() : "";
    if (typeVal && typeVal.indexOf("javascript") < 0 && typeVal !== "module" && typeVal.indexOf("json") < 0) continue;
    const code = String(m[2] || "").trim();
    if (code.length < 20) continue;
    if (inlineCount >= INLINE_MAX) break;
    inlineCount++;
    const url = "inline://" + target.host + "/entry-" + inlineCount;
    const idx = preIndex(code);
    upsertAsset(db, job, {
      target: target.id,
      url: url,
      filename: "inline-" + inlineCount + ".js",
      kind: "inline",
      via: "inline",
      size: code.length,
      source: code.slice(0, 300 * 1024),
      clue_count: idx.count,
      clues: JSON.stringify(idx.clues),
    });
  }
  if (inlineCount) run.log("内联脚本 " + inlineCount + " 段已入库");

  /* 3.5 SDK v2.10 浏览器化：动态渲染 + 网络轨迹 + 截图 + 登录 Cookie + 运行时快照 */
  if (browserMode !== "off" && !run.cancelled()) {
    run.progress(2, 8, "浏览器渲染入口页（" + browserMode + "）");
    const bc = (await browserCapture(target, cfg, run, job)) || { ok: false };
    if (bc.ok && !run.cancelled()) {
      rendered = true;
      browserUsedMode = String(bc.mode || browserMode);
      browserTitle = String(bc.title || "");
      browserUrl = String(bc.finalUrl || target.url);
      if (bc.shot && bc.shot.path) shotInfo = { path: bc.shot.path, size: Number(bc.shot.size) || 0 };
      else if (bc.shot && bc.shot.skipped) shotSkipped = true;

      // 动态渲染后的 DOM 里派发的脚本
      const dynamicHtml = String(bc.html || "");
      const dynamicBase = dynamicHtml ? htmlBaseUrl(dynamicHtml, browserUrl || target.url) : browserUrl || target.url;
      let extraScripts = 0;
      if (dynamicHtml) {
        SCRIPT_SRC_RE.lastIndex = 0;
        for (let g = 0; g < 1200 && (m = SCRIPT_SRC_RE.exec(dynamicHtml)); g++) {
          const src = m[1] || m[2] || m[3] || "";
          if (!src || /^(?:data|blob|javascript|about):/i.test(src)) continue;
          const abs = resolveUrl(dynamicBase, src);
          if (abs && /^https?:\/\//i.test(abs) && enqueue(abs, "browser", null)) extraScripts++;
        }
      }

      // 网络轨迹里的 JS 资源
      const net = Array.isArray(bc.network) ? bc.network : [];
      networkCount = net.length;
      const jsFromNet = [];
      for (const n of net) {
        if (!n || !/^https?:\/\//i.test(n.url)) continue;
        if (!/\.(?:m?js|cjs)(\?|#|$)/i.test(n.url) && !/script/i.test(n.type || "")) continue;
        if (!hostRelated(n.url, target) || isThirdPartyUrl(n.url)) continue;
        if (enqueue(n.url, "browser-net", null)) jsFromNet.push(n.url);
      }
      observed = recordObserved(db, job, target, net, bc.mode === "active" ? "复用浏览器运行时观测" : "Moli 无头渲染观测");
      if (observed) run.log("浏览器观测到 " + observed + " 个运行时 XHR / fetch 端点（已入库，置信度 62）");

      // 登录 Cookie（active 模式 capture 阶段已取）
      if (cfg.browser_cookies && bc.cookies) applyCookieHeader(bc.cookies);

      // 页面会话：读取运行时快照 + 补齐 Cookie + 补齐截图（单次会话完成，避免重复启动 Moli）
      const needSession =
        !bc.snapshot ||
        (cfg.browser_cookies && !cookiesReused) ||
        (cfg.browser_screenshot && !shotInfo && !shotSkipped);
      if (needSession && !run.cancelled()) {
        const handle = await openPageSession(target, cfg, run, bc);
        if (handle && handle.session) {
          try {
            let snapshot = bc.snapshot || null;
            if (!snapshot) snapshot = await readRuntimeSnapshot(handle.session);
            if (snapshot) {
              runtimeSaved = saveRuntimeAsset(db, job, target, snapshot, bc.mode || browserMode);
              if (runtimeSaved) run.log("页面运行时快照已入库 page-runtime.json · " + runtimeSaved + " chars");
              const snaps = Array.isArray(snapshot.scripts) ? snapshot.scripts : [];
              const pre = Array.isArray(snapshot.preload) ? snapshot.preload : [];
              const resList = Array.isArray(snapshot.resources) ? snapshot.resources : [];
              let added = 0;
              for (const s of snaps.concat(pre)) {
                const abs = resolveUrl(browserUrl || target.url, String(s || ""));
                if (abs && /^https?:\/\//i.test(abs) && enqueue(abs, "browser-dom", null)) added++;
              }
              for (const r of resList) {
                const u = typeof r === "string" ? r : r && r.url;
                if (!u) continue;
                const abs = resolveUrl(browserUrl || target.url, String(u));
                if (!abs || !/^https?:\/\//i.test(abs)) continue;
                if (!/\.(?:m?js|cjs)(\?|#|$)/i.test(abs) && !(r && /script/i.test(String(r.type || "")))) continue;
                if (!hostRelated(abs, target)) continue;
                if (enqueue(abs, "browser-res", null)) added++;
              }
              if (added) run.log("运行时快照新增候选脚本 " + added + " 个");
            }
            if (cfg.browser_cookies && !cookiesReused) {
              const ck = await readCookiesFromSession(handle.session, target.host);
              if (ck) applyCookieHeader(ck);
            }
            if (cfg.browser_screenshot && !shotInfo && !shotSkipped) {
              const s2 = await captureScreenshotFromSession(handle.session, job);
              if (s2 && s2.path) {
                shotInfo = { path: s2.path, size: Number(s2.size) || 0 };
                run.log("已通过页面会话保存入口页截图 · " + Math.round(shotInfo.size / 1024) + "KB");
              } else if (s2 && s2.skipped) {
                shotSkipped = true;
              }
            }
          } finally {
            await closePageSession(handle);
          }
        }
      } else if (bc.snapshot) {
        runtimeSaved = saveRuntimeAsset(db, job, target, bc.snapshot, bc.mode || browserMode);
        if (runtimeSaved) run.log("页面运行时快照已入库 page-runtime.json · " + runtimeSaved + " chars");
      }
      if (cookiesReused) run.log("已复用浏览器登录 Cookie（" + cookieNames + " 项），后续同域抓取 / 探活自动携带登录态");
      run.log("浏览器渲染新增候选脚本 " + (extraScripts + jsFromNet.length) + " 个（其中网络轨迹 JS " + jsFromNet.length + " 个）");
    } else if (!bc.skipped && !run.cancelled()) {
      run.log("浏览器渲染未成功（" + String(bc.error || "未知原因") + "），继续使用静态 HTML 结果");
    }
    if (typeof run.refresh === "function") run.refresh();
  }

  /* 4. 抓取 JS（小批次并发 + 逐条入库 + 预索引 + chunk 发现 + 安全上限保护） */
  let qi = 0;
  let hitByteCap = false;
  while (qi < queue.length && fetchedJs < effectiveJsCap) {
    if (run.cancelled()) break;
    if (bytesTotal >= HARD_MAX_TOTAL_BYTES) {
      hitByteCap = true;
      break;
    }
    const capLeft = Math.min(6, effectiveJsCap - fetchedJs);
    const remain = Math.min(capLeft, queue.length - qi);
    if (remain <= 0) break;
    const batch = queue.slice(qi, qi + remain);
    qi += batch.length;
    const urls = batch.map((b) => b.url);
    const total = Math.max(queue.length, fetchedJs + batch.length, 4);
    run.progress(
      fetchedJs,
      total,
      "抓取 JS " + fetchedJs + (userJsCap ? "/" + userJsCap : "（队列 " + queue.length + "）")
    );
    const results = fetchBatch(urls, target, cfg, maxBytes);
    for (let i = 0; i < batch.length; i++) {
      if (fetchedJs >= effectiveJsCap || bytesTotal >= HARD_MAX_TOTAL_BYTES) break;
      if (run.cancelled()) break;
      const item = batch[i];
      const res = results[i] || null;
      const status = res && Number(res.status) ? Number(res.status) : 0;
      const text = res ? String(res.text || "") : "";
      const fname = fileNameOf(item.url) || item.url;
      if (!res || status === 0 || (!res.ok && !text)) {
        run.log("跳过 " + fname + "（" + (status || (res && res.error) || "失败") + "）");
        continue;
      }
      if (!text || text.length < 8) continue;
      if (isHtmlFallback(res.contentType, text)) {
        skippedHtml++;
        continue;
      }
      const src = text.length > maxBytes ? text.slice(0, maxBytes) : text;
      const kind = item.kind || (/chunk|async|vendor|polyfill/i.test(String(item.url) + " " + fname) ? "chunk" : "js");
      const idx = preIndex(src);
      upsertAsset(db, job, {
        target: target.id,
        url: item.url,
        filename: fname,
        kind: kind,
        via: item.via,
        size: src.length,
        source: src,
        clue_count: idx.count,
        clues: JSON.stringify(idx.clues),
      });
      fetchedJs++;
      bytesTotal += src.length;
      run.log("抓取 " + fname + " · " + src.length + " chars · 线索 " + idx.count + "（HTTP " + status + "）");

      // 动态 chunk / 微前端入口（仅限同域）
      const cands = discoverChunks(src, target, item.url);
      let added = 0;
      for (const c of cands) {
        const kindHint = /\.map(\?|$)/i.test(c.url) ? "map" : null;
        if (enqueue(c.url, "chunk", kindHint)) added++;
      }
      if (added) run.log("  ↳ 从 " + fname + " 发现 " + added + " 个候选脚本");
      if (typeof run.refresh === "function") run.refresh();

      // sourceMappingURL → 待抓 map（仅同域非第三方）
      if (cfg.fetch_maps) {
        SOURCE_MAP_RE.lastIndex = 0;
        let mm = null;
        let guard = 0;
        while ((mm = SOURCE_MAP_RE.exec(src)) && guard++ < 16) {
          const ref = String(mm[1] || "")
            .replace(/\*\/$/, "")
            .trim();
          if (!ref || /^data:/i.test(ref)) continue;
          const abs = resolveUrl(item.url, ref);
          if (abs && /\.map(\?|$)/i.test(abs) && hostRelated(abs, target) && !isThirdPartyUrl(abs)) {
            pendingMaps.push({ jsUrl: item.url, mapUrl: abs });
          }
        }
      }
    }
  }
  if (skippedHtml) {
    run.log("已自动跳过 " + skippedHtml + " 个返回 HTML 兜底页的无效 chunk URL");
  }
  if (hitByteCap) {
    run.log("已触达单任务安全体积上限（64 MB），停止继续抓取其余候选 JS");
  } else if (qi < queue.length && fetchedJs >= effectiveJsCap) {
    run.log(
      "已达" +
        (userJsCap ? "配置的最大 JS 数量上限 " + userJsCap : "内部安全上限 " + HARD_MAX_JS) +
        "，其余 " +
        (queue.length - qi) +
        " 个候选跳过"
    );
  }

  /* 5. 可选：.js.map（最多 MAP_MAX 个） */
  if (cfg.fetch_maps && pendingMaps.length && !run.cancelled() && bytesTotal < HARD_MAX_TOTAL_BYTES) {
    const uniq = [];
    const mapSeen = {};
    for (const p of pendingMaps) {
      if (!mapSeen[p.mapUrl]) {
        mapSeen[p.mapUrl] = 1;
        uniq.push(p);
      }
      if (uniq.length >= MAP_MAX) break;
    }
    for (const p of uniq) {
      if (run.cancelled() || bytesTotal >= HARD_MAX_TOTAL_BYTES) break;
      if (getAssetByUrl(db, job, p.mapUrl)) continue;
      const r = normalizeHttpResult(
        floatsuite.http.tryGet(p.mapUrl, requestOptsForUrl(p.mapUrl, target, cfg, { maxResponseBytes: maxBytes }))
      );
      if (!r || r.status === 0 || !r.text) {
        run.log("抓取 sourcemap 失败 " + fileNameOf(p.mapUrl) + "（" + (r ? r.status : 0) + "）");
        continue;
      }
      if (isHtmlFallback(r.contentType, r.text) || !r.text.trimStart().startsWith("{")) {
        run.log("跳过无效 sourcemap " + fileNameOf(p.mapUrl) + "（非 JSON 响应）");
        continue;
      }
      const src = r.text.length > maxBytes ? r.text.slice(0, maxBytes) : r.text;
      upsertAsset(db, job, {
        target: target.id,
        url: p.mapUrl,
        filename: fileNameOf(p.mapUrl) || "source.js.map",
        kind: "map",
        via: "sourcemap",
        size: src.length,
        source: src,
        clue_count: 0,
        clues: "[]",
      });
      maps++;
      bytesTotal += src.length;
      run.log("抓取 sourcemap " + fileNameOf(p.mapUrl) + " · " + src.length + " chars");
    }
  }

  const total = fetchedJs + inlineCount + 1 + maps + (runtimeSaved ? 1 : 0);
  run.progress(
    fetchedJs,
    Math.max(fetchedJs, 1),
    "阶段一完成：JS " + fetchedJs + " · 内联 " + inlineCount + " · map " + maps + (runtimeSaved ? " · 运行时快照 1" : ""),
    { force: true }
  );
  return {
    ok: true,
    assets: total,
    js: fetchedJs,
    inline: inlineCount,
    maps: maps,
    entryStatus: entryStatus,
    bytes: bytesTotal,
    rendered: rendered,
    observed: observed,
    network: networkCount,
    browser_mode: browserMode,
    browser_used_mode: browserUsedMode || browserMode,
    browser_title: browserTitle,
    browser_url: browserUrl,
    shot: shotInfo,
    shot_size: shotInfo ? Number(shotInfo.size) || 0 : 0,
    shot_skipped: shotSkipped,
    cookies_reused: cookiesReused,
    cookies_count: cookieNames,
    runtime_saved: runtimeSaved,
    error: null,
  };
}
