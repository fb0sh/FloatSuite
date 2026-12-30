// lib/browser.js — SDK v2.10 `floatsuite.browser.*` 深度集成
//   · browserEnv()：只读引擎状态（Moli / console.browser 连接情况），render 中可直接调用
//   · browserCapture()：阶段一入口页浏览器化
//       - mode "moli"   → floatsuite.browser.fetch（动态渲染 + traceNetwork + 截图）
//       - mode "active" → floatsuite.browser.session({ mode: "active" }) 复用 console.browser
//                         已连接的真实浏览器：渲染 DOM / 资源 / 登录 Cookie / 截图
//   · openPageSession() + readRuntimeSnapshot()：在已渲染页面里 eval 只读运行时快照（window 配置、
//     脚本、preload、resource timing、表单），落库为 kind=runtime 资产交给 Agent 分析
//   · closePageSession()：托管 Moli 会话用完后释放（active 会话只解除，不关闭用户浏览器）
//   · 截图持久化到 floatsuite.data/shots/<job>.png；render 走 shotDataUrl() 只读加载，删除任务时级联清理

import { errText, normalizeBrowserMode, parseHeaderLines } from "./store.js";

/* ---------------- 只读引擎状态 ---------------- */

export function browserEnv() {
  const out = {
    ready: false,
    moliVersion: "",
    moliPath: "",
    consoleConnected: false,
    activeTargetTitle: "",
    activeCdpUrl: "",
  };
  try {
    if (floatsuite.browser && typeof floatsuite.browser.isAvailable === "function") {
      out.ready = !!floatsuite.browser.isAvailable();
    }
  } catch (e) {}
  try {
    if (floatsuite.browser && typeof floatsuite.browser.status === "function") {
      const st = floatsuite.browser.status() || {};
      if (st.moliAvailable) out.ready = true;
      out.moliVersion = String(st.moliVersion || "");
      out.moliPath = String(st.moliPath || "");
      out.consoleConnected = !!st.consoleConnected;
      out.activeTargetTitle = String(st.activeTargetTitle || "");
      out.activeCdpUrl = String(st.activeCdpUrl || "");
    }
  } catch (e) {}
  return out;
}

export function modeLabel(mode) {
  const m = normalizeBrowserMode(mode);
  if (m === "off") return "关闭";
  if (m === "active") return "复用已连接浏览器";
  return "Moli 无头渲染";
}

/* ---------------- 截图存取与清理（data 目录） ---------------- */

const MAX_SHOT_BYTES = 900 * 1024;

export function shotPathFor(jobId) {
  return "shots/" + String(jobId == null ? "job" : jobId).replace(/[^\w.-]+/g, "_") + ".png";
}

export function shotStat(jobId) {
  try {
    if (typeof floatsuite.data.stat !== "function") return null;
    const st = floatsuite.data.stat(shotPathFor(jobId));
    return st && st.exists && st.isFile ? st : null;
  } catch (e) {
    return null;
  }
}

export function readShotBytes(jobId) {
  try {
    const rel = shotPathFor(jobId);
    if (typeof floatsuite.data.exists === "function" && !floatsuite.data.exists(rel)) return null;
    const bytes = floatsuite.data.readBytes(rel);
    return bytes || null;
  } catch (e) {
    return null;
  }
}

// 只读（render 可用）：把任务截图文件读成 data URL，不存在返回 ""
export function shotDataUrl(jobId) {
  try {
    const bytes = readShotBytes(jobId);
    if (!bytes) return "";
    const b64 = floatsuite.encoding.base64Encode(bytes);
    if (!b64) return "";
    return "data:image/png;base64," + String(b64);
  } catch (e) {
    return "";
  }
}

export function removeShot(jobId) {
  try {
    const rel = shotPathFor(jobId);
    if (typeof floatsuite.data.exists === "function" && !floatsuite.data.exists(rel)) return false;
    if (typeof floatsuite.data.remove === "function") {
      floatsuite.data.remove(rel);
      return true;
    }
  } catch (e) {}
  return false;
}

export function clearAllShots() {
  try {
    if (typeof floatsuite.data.list !== "function" || typeof floatsuite.data.remove !== "function") return;
    const items = floatsuite.data.list("shots") || [];
    for (const it of items) {
      if (it && it.path && !it.isDir) {
        try {
          floatsuite.data.remove(it.path);
        } catch (e) {}
      }
    }
  } catch (e) {}
}

export function saveShot(jobId, b64) {
  let s = String(b64 == null ? "" : b64).trim();
  if (!s) return null;
  const comma = s.indexOf("base64,");
  if (comma >= 0) s = s.slice(comma + 7);
  if (!s) return null;
  let bytes = null;
  try {
    bytes = floatsuite.encoding.base64Decode(s);
  } catch (e) {
    return null;
  }
  const size = Number(bytes && (bytes.length || bytes.byteLength)) || 0;
  if (!size) return null;
  if (size > MAX_SHOT_BYTES) return { skipped: true, size: size, path: "" };
  try {
    floatsuite.data.writeBytes(shotPathFor(jobId), bytes);
  } catch (e) {
    return null;
  }
  return { skipped: false, size: size, path: shotPathFor(jobId) };
}

/* ---------------- 网络轨迹 & Cookie 归一 ---------------- */

export const STATIC_RES_RE =
  /\.(?:m?js|cjs|css|png|jpe?g|gif|svg|webp|avif|ico|woff2?|ttf|eot|otf|map)(\?|#|$)/i;

// 兼容 network 轨迹的多种载体形态（数组 / {requests|entries|items|list} / 字符串 URL / 对象条目）
export function normalizeNetwork(raw) {
  let list = [];
  if (Array.isArray(raw)) list = raw;
  else if (raw && typeof raw === "object") {
    for (const k of ["requests", "entries", "items", "list"]) {
      if (Array.isArray(raw[k])) {
        list = raw[k];
        break;
      }
    }
  }
  const out = [];
  for (const it of list) {
    if (!it) continue;
    if (typeof it === "string") {
      if (/^https?:\/\//i.test(it)) out.push({ url: it, method: "GET", status: 0, type: "" });
      continue;
    }
    if (typeof it !== "object") continue;
    const url = String(it.url || it.requestUrl || it.uri || "");
    if (!url) continue;
    out.push({
      url: url,
      method: String(it.method || it.httpMethod || "GET").toUpperCase(),
      status: Number(it.status || it.statusCode || 0) || 0,
      type: String(it.resourceType || it.type || it.kind || "").toLowerCase(),
    });
  }
  return out;
}

function isIpLike(h) {
  return /^\d{1,3}(\.\d{1,3}){3}$/.test(h) || h.indexOf(":") >= 0;
}

// Network.getAllCookies → 仅保留与目标 host 域匹配的 Cookie 名值对（同名按精确域 + 更长路径去重）
export function cookieHeaderFromList(list, host) {
  if (!Array.isArray(list)) return "";
  const h = String(host || "").toLowerCase();
  const hIsIp = isIpLike(h);
  const picked = new Map();
  for (const c of list) {
    if (!c || !c.name) continue;
    const name = String(c.name).trim();
    if (!name) continue;
    const d = String(c.domain || "")
      .replace(/^\./, "")
      .toLowerCase();
    if (h && d) {
      if (d !== h) {
        if (hIsIp || !h.endsWith("." + d)) continue;
      }
    }
    const exact = h && d === h ? 1 : 0;
    const pathLen = String(c.path || "").length;
    const score = exact * 1000 + pathLen;
    const prev = picked.get(name);
    if (!prev || score >= prev.score) {
      picked.set(name, { score: score, value: String(c.value == null ? "" : c.value) });
    }
  }
  const parts = [];
  for (const [k, v] of picked.entries()) {
    parts.push(k + "=" + v.value);
  }
  return parts.join("; ");
}

// 合并 Cookie 头：已有配置里的 Cookie 同名优先，浏览器 Cookie 补充缺失项（自动去重）
export function mergeCookieHeaders(existing, extra) {
  const a = String(existing == null ? "" : existing).trim();
  const b = String(extra == null ? "" : extra).trim();
  if (!b) return a;
  if (!a) return b;
  const map = new Map();
  for (const part of a.split(";")) {
    const p = part.trim();
    if (!p) continue;
    const i = p.indexOf("=");
    const name = (i > 0 ? p.slice(0, i) : p).trim();
    if (!name || map.has(name)) continue;
    map.set(name, p);
  }
  for (const part of b.split(";")) {
    const p = part.trim();
    if (!p) continue;
    const i = p.indexOf("=");
    const name = (i > 0 ? p.slice(0, i) : p).trim();
    if (!name || map.has(name)) continue;
    map.set(name, p);
  }
  return Array.from(map.values()).join("; ");
}

function headerObj(cfg) {
  let headers = {};
  try {
    headers = parseHeaderLines(cfg && cfg.headers ? cfg.headers : "");
  } catch (e) {
    headers = {};
  }
  if (cfg && cfg.cookies) {
    let hasCookie = false;
    for (const k of Object.keys(headers)) {
      if (k.toLowerCase() === "cookie") hasCookie = true;
    }
    if (!hasCookie) headers["Cookie"] = String(cfg.cookies);
  }
  return headers;
}

/* ---------------- 阶段一：渲染 + 观测 ---------------- */

// 页面运行时只读快照（在已渲染页面里 eval，作为 kind=runtime 资产交给 Agent 分析）
const RUNTIME_EVAL =
  "(function(){" +
  "var out={title:document.title||'',url:location.href||'',origin:location.origin||'',scripts:[],preload:[],resources:[],forms:[],runtime:{},windowKeys:[],storageKeys:[]};" +
  "try{out.html=(document.documentElement?document.documentElement.outerHTML:'').slice(0,300000);}catch(e){}" +
  "try{var ss=document.scripts||[];for(var i=0;i<ss.length;i++){if(ss[i].src)out.scripts.push(ss[i].src);}}catch(e){}" +
  "try{var ls=document.querySelectorAll('link[rel=\"modulepreload\"],link[rel=\"preload\"]');for(var j=0;j<ls.length;j++){if(ls[j].href)out.preload.push(ls[j].href);}}catch(e){}" +
  "try{var es=performance.getEntriesByType('resource')||[];for(var k=0;k<es.length&&k<400;k++){out.resources.push({url:es[k].name,type:es[k].initiatorType||'',ms:Math.round(es[k].duration||0)});}}catch(e){}" +
  "try{var forms=document.querySelectorAll('form');for(var f=0;f<forms.length&&f<20;f++){var fnd=forms[f];var names=[];try{var els=fnd.elements||[];for(var e=0;e<els.length&&e<20;e++){if(els[e]&&els[e].name)names.push(els[e].name);}}catch(e2){}out.forms.push({action:fnd.getAttribute('action')||'',method:(fnd.getAttribute('method')||'get').toUpperCase(),inputs:names});}}catch(e){}" +
  "try{var keys=Object.keys(window);out.windowKeys=keys.slice(0,150);" +
  "var hit=keys.filter(function(x){return /(config|env|__|initial|store|state|base|api|url|token|user|auth|version|build|boot)/i.test(x);}).slice(0,80);" +
  "for(var h=0;h<hit.length;h++){var key=hit[h];try{var v=window[key];var tv=typeof v;if(v===null||tv==='string'||tv==='number'||tv==='boolean'){out.runtime[key]=String(v).slice(0,200);}else if(tv==='object'){out.runtime[key]=JSON.stringify(v).slice(0,1200);}}catch(e3){}}}" +
  "catch(e){}" +
  "try{var sk=[];for(var s2=0;s2<localStorage.length&&s2<60;s2++){sk.push(localStorage.key(s2));}out.storageKeys=sk;}catch(e){}" +
  "return out;})()";

async function captureActive(target, cfg, run, jobId) {
  let session = null;
  try {
    session = await floatsuite.browser.session({ mode: "active", proxy: "none" });
  } catch (e) {
    return { ok: false, error: errText(e), mode: "active", session: null, managed: false };
  }
  if (!session) {
    return { ok: false, error: "console.browser 未连接", mode: "active", session: null, managed: false };
  }
  try {
    const g = await session.goto(target.url, { timeoutMs: 45000 });
    if (g && g.ok === false) {
      return { ok: false, error: String(g.error || "页面打开失败"), mode: "active", session: null, managed: false };
    }
  } catch (e) {
    return { ok: false, error: errText(e), mode: "active", session: null, managed: false };
  }
  let info = {};
  try {
    const r = await session.eval(RUNTIME_EVAL, { timeoutMs: 12000, awaitPromise: false });
    if (r && r.ok && r.value && typeof r.value === "object") info = r.value;
  } catch (e) {}
  let cookies = "";
  if (cfg && cfg.browser_cookies) {
    try {
      const c = await session.cdp("Network.getAllCookies", {});
      const list = (c && (c.cookies || (c.result && c.result.cookies))) || [];
      cookies = cookieHeaderFromList(list, target.host);
    } catch (e) {}
  }
  let shot = null;
  if (cfg && cfg.browser_screenshot) {
    try {
      const sp = await session.cdp("Page.captureScreenshot", { format: "png" });
      const b64 = sp && (sp.data || (sp.result && sp.result.data) || "");
      if (b64) shot = saveShot(jobId, b64);
    } catch (e) {}
  }
  const seen = {};
  const network = [];
  function pushNet(u, t) {
    const s = String(u || "");
    if (!s || !/^https?:\/\//i.test(s) || seen[s]) return;
    seen[s] = 1;
    network.push({ url: s, method: "GET", status: 0, type: String(t || "") });
  }
  const scripts = Array.isArray(info.scripts) ? info.scripts : [];
  const preload = Array.isArray(info.preload) ? info.preload : [];
  const resources = Array.isArray(info.resources) ? info.resources : [];
  for (const s of scripts) pushNet(s, "script");
  for (const p of preload) pushNet(p, "script");
  for (const r of resources) {
    if (!r) continue;
    if (typeof r === "string") pushNet(r, "");
    else pushNet(r.url, r.type || "");
  }
  run.log(
    "复用已连接浏览器渲染「" +
      String(info.title || target.host).slice(0, 40) +
      "」 · 脚本 " +
      scripts.length +
      " · 资源 " +
      resources.length +
      (cookies ? " · 已提取登录 Cookie" : "") +
      (shot && shot.path ? " · 已保存截图" : "")
  );
  return {
    ok: true,
    mode: "active",
    title: String(info.title || ""),
    finalUrl: String(info.url || target.url),
    html: String(info.html || ""),
    snapshot: info,
    network: network,
    cookies: cookies,
    shot: shot,
    session: session,
    managed: false,
  };
}

async function captureMoli(target, cfg, run, jobId) {
  let res = null;
  try {
    res = await floatsuite.browser.fetch(target.url, {
      format: "json",
      wait: "networkidle",
      traceNetwork: true,
      withFrames: true,
      headers: headerObj(cfg),
      timeoutMs: 60000,
      delayMs: 1200,
    });
  } catch (e) {
    return { ok: false, error: errText(e), mode: "moli", session: null, managed: false };
  }
  if (!res || !res.ok) {
    return {
      ok: false,
      error: String((res && res.error) || "Moli 无头渲染失败"),
      mode: "moli",
      session: null,
      managed: false,
    };
  }
  const html = String(res.html || res.content || "");
  const network = normalizeNetwork(res.network);
  let shot = null;
  if (cfg && cfg.browser_screenshot && res.screenshotBase64) {
    shot = saveShot(jobId, String(res.screenshotBase64));
  }
  run.log(
    "Moli 无头渲染「" +
      String(res.title || target.host).slice(0, 40) +
      "」 · 网络轨迹 " +
      network.length +
      " 条" +
      (shot && shot.path
        ? " · 已保存截图"
        : shot && shot.skipped
        ? " · 截图过大已跳过（" + Math.round(shot.size / 1024) + "KB）"
        : "")
  );
  return {
    ok: true,
    mode: "moli",
    title: String(res.title || ""),
    finalUrl: String(res.finalUrl || target.url),
    html: html,
    snapshot: null,
    network: network,
    cookies: "",
    shot: shot,
    session: null,
    managed: false,
  };
}

// 阶段一入口页浏览器化总入口（失败/未安装自动降级，不阻塞静态收集）
export async function browserCapture(target, cfg, run, jobId) {
  const mode = normalizeBrowserMode(cfg && cfg.browser_mode);
  if (mode === "off") return { ok: false, skipped: true, mode: "off", session: null, managed: false };
  const env = browserEnv();
  if (mode === "active") {
    if (env.consoleConnected) {
      const r = await captureActive(target, cfg, run, jobId);
      if (r.ok) return r;
      run.log("复用已连接浏览器失败（" + String(r.error || "未知原因") + "），回退 Moli 无头渲染");
    } else {
      run.log("console.browser 未连接：回退 Moli 无头渲染（可在「浏览器与配置」用「打开带代理浏览器」登录）");
    }
    if (!env.ready) {
      run.log("Moli 无头引擎未就绪，已跳过浏览器渲染（可在「设置 → 浏览器」一键下载）");
      return { ok: false, skipped: true, mode: "active", session: null, managed: false };
    }
    return await captureMoli(target, cfg, run, jobId);
  }
  if (!env.ready) {
    run.log("Moli 无头引擎未就绪，已跳过浏览器渲染（可在「设置 → 浏览器」一键下载）");
    return { ok: false, skipped: true, mode: "moli", session: null, managed: false };
  }
  return await captureMoli(target, cfg, run, jobId);
}

/* ---------------- 页面会话（Moli 托管 / active 复用） ---------------- */

// 确保有一个已导航到目标的页面会话，用于读取运行时快照、Cookie 与补充截图
export async function openPageSession(target, cfg, run, captured) {
  if (captured && captured.ok && captured.session) return { session: captured.session, managed: false };
  const effectiveMode =
    captured && captured.ok && captured.mode ? normalizeBrowserMode(captured.mode) : normalizeBrowserMode(cfg && cfg.browser_mode);
  if (effectiveMode === "off") return { session: null, managed: false };
  const env = browserEnv();
  if (effectiveMode === "active" && env.consoleConnected) {
    try {
      const s = await floatsuite.browser.session({ mode: "active", proxy: "none" });
      if (s) {
        try {
          await s.goto(target.url, { timeoutMs: 45000 });
        } catch (e) {}
        return { session: s, managed: false };
      }
    } catch (e) {}
  }
  if (!env.ready) return { session: null, managed: false };
  try {
    const s = await floatsuite.browser.session({ mode: "moli", proxy: "none" });
    if (!s) return { session: null, managed: false };
    try {
      await s.goto(target.url, { timeoutMs: 45000 });
    } catch (e) {}
    return { session: s, managed: true };
  } catch (e) {
    run.log("运行时页面会话启动失败：" + errText(e));
    return { session: null, managed: false };
  }
}

export async function readRuntimeSnapshot(session) {
  if (!session) return null;
  try {
    const r = await session.eval(RUNTIME_EVAL, { timeoutMs: 12000, awaitPromise: false });
    if (r && r.ok && r.value && typeof r.value === "object") return r.value;
  } catch (e) {}
  return null;
}

export async function readCookiesFromSession(session, host) {
  if (!session) return "";
  try {
    const c = await session.cdp("Network.getAllCookies", {});
    const list = (c && (c.cookies || (c.result && c.result.cookies))) || [];
    return cookieHeaderFromList(list, host);
  } catch (e) {
    return "";
  }
}

export async function captureScreenshotFromSession(session, jobId) {
  if (!session) return null;
  try {
    const sp = await session.cdp("Page.captureScreenshot", { format: "png" });
    const b64 = sp && (sp.data || (sp.result && sp.result.data) || "");
    if (b64) return saveShot(jobId, b64);
  } catch (e) {}
  return null;
}

export async function closePageSession(handle) {
  if (!handle || !handle.session || !handle.managed) return;
  try {
    if (typeof handle.session.close === "function") await handle.session.close();
  } catch (e) {}
  handle.session = null;
}
