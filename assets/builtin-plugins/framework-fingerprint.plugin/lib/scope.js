// lib/scope.js — 授权范围与审批策略（scope.json，缺省值来自 rules.json 的 scope 块）
// 主动任务与 POC 检测在发包前都要过这道闸：主机白名单/黑名单、内网开关、
// 「授权主动验证」总开关、以及可能修改目标状态的检测的审批位。

import { loadRules } from "./rules.js";

export const SCOPE_FILE = "scope.json";

export const DEFAULT_SCOPE = {
  activeEnabled: true, // 授权主动验证（UI 开关）
  autoVerify: true, // 允许代理流量自动触发探测/验证（关闭后仅响应手动识别/验证）
  allowStateChanging: false, // 可能修改目标状态的检测（intrusive POC）审批位
  browserRender: true, // 动态渲染补充指纹（floatsuite.browser，Moli 无头渲染一次并跑同一套被动规则）
  allowedHosts: ["*"],
  denyHosts: [],
  allowPrivate: true,
  maxRequestsPerApp: 24, // 每应用请求预算（每小时窗口）：覆盖 Shiro + Struts2 主动规则
  maxRequestsPerRule: 6, // 每应用每规则请求预算
  rateLimitMs: 150, // 目标级限速（请求间隔）
  verifyCooldownMs: 600000, // 同应用同技术验证冷却 10 分钟
  blindCooldownMs: 300000, // 同应用盲验证冷却 5 分钟
  budgetWindowMs: 3600000, // 预算窗口 1 小时
};

const NUM_KEYS = [
  "maxRequestsPerApp",
  "maxRequestsPerRule",
  "rateLimitMs",
  "verifyCooldownMs",
  "blindCooldownMs",
  "budgetWindowMs",
];
const BOOL_KEYS = ["activeEnabled", "autoVerify", "allowStateChanging", "allowPrivate", "browserRender"];
const LIST_KEYS = ["allowedHosts", "denyHosts"];

function coerce(k) {
  return { num: NUM_KEYS.indexOf(k) >= 0, bool: BOOL_KEYS.indexOf(k) >= 0, list: LIST_KEYS.indexOf(k) >= 0 };
}

function mergeScope(base, over) {
  const out = {};
  for (const k of Object.keys(DEFAULT_SCOPE)) {
    let v = base && base[k] !== undefined ? base[k] : DEFAULT_SCOPE[k];
    if (over && over[k] !== undefined) v = over[k];
    const c = coerce(k);
    if (c.num) v = Math.max(0, Number(v) || 0);
    else if (c.bool) v = v !== false && v !== 0 && v !== "false";
    else if (c.list) v = Array.isArray(v) ? v.map((x) => String(x || "").trim()).filter(Boolean) : DEFAULT_SCOPE[k].slice();
    out[k] = v;
  }
  return out;
}

export function parseHostList(text, fallback) {
  const raw = Array.isArray(text) ? text.join(",") : String(text == null ? "" : text);
  const out = [];
  const seen = Object.create(null);
  for (const part of raw.split(/[\n,;]+/)) {
    const item = part.trim().toLowerCase();
    if (!item || seen[item]) continue;
    seen[item] = 1;
    out.push(item);
  }
  if (!out.length && Array.isArray(fallback)) return fallback.slice();
  return out;
}

// 热路径缓存：代理 onRequest / onResponse / 后台任务每秒可能被调用很多次，
// 不能每次都读盘解析 scope.json（那是文件 IO + JSON.parse）。这里做 1s TTL 内存缓存；
// UI 路径（render / onEvent / onAction）传 { fresh: true } 直读盘，保证开关与展示永远即时一致。
export const SCOPE_TTL_MS = 1000;

let scopeCache = null;
let scopeAt = 0;

export function loadScope(opts) {
  const now = Date.now();
  const fresh = !!(opts && opts.fresh);
  if (!fresh && scopeCache && now - scopeAt < SCOPE_TTL_MS) return scopeCache;
  let ruleScope = null;
  try {
    ruleScope = loadRules().scope || null;
  } catch (e) {
    ruleScope = null;
  }
  let fileScope = null;
  try {
    fileScope = floatsuite.data.readJson(SCOPE_FILE, null);
  } catch (e) {
    fileScope = null;
  }
  const merged = mergeScope(ruleScope, fileScope);
  scopeCache = merged;
  scopeAt = now;
  return merged;
}

export function saveScope(patch) {
  try {
    const cur = loadScope({ fresh: true });
    const next = mergeScope(cur, patch || {});
    floatsuite.data.writeJson(SCOPE_FILE, next, { pretty: true });
    scopeCache = next; // 本池立即生效（其他池最迟 1s 后跟上）
    scopeAt = Date.now();
    return next;
  } catch (e) {
    return null;
  }
}

export function resetScope() {
  try {
    let ruleScope = null;
    try {
      ruleScope = loadRules().scope || null;
    } catch (e) {}
    const next = mergeScope(ruleScope, DEFAULT_SCOPE);
    floatsuite.data.writeJson(SCOPE_FILE, next, { pretty: true });
    scopeCache = next;
    scopeAt = Date.now();
    return next;
  } catch (e) {
    return null;
  }
}

function stripBrackets(s) {
  return String(s || "").trim().toLowerCase().replace(/^\[|\]$/g, "");
}

function hostMatch(pattern, host) {
  const p = stripBrackets(pattern);
  const h = stripBrackets(host);
  if (!p) return false;
  if (p === "*") return true;
  if (p.charAt(0) === "*.") {
    const suf = p.slice(1); // ".example.com"
    return h === p.slice(2) || (h.length > suf.length && h.slice(-suf.length) === suf);
  }
  return h === p;
}

export function isPrivateHost(host) {
  const h = stripBrackets(host);
  if (!h) return false;
  if (h === "localhost" || h.endsWith(".localhost") || h === "::1" || h === "0.0.0.0") return true;
  if (h.indexOf(":") >= 0) {
    // IPv6 loopback / link-local (fe80::/10) / ULA (fc00::/7)
    return h === "::" || h.startsWith("fe80:") || h.startsWith("fc") || h.startsWith("fd");
  }
  if (!/^\d+\.\d+\.\d+\.\d+$/.test(h)) return false;
  const parts = h.split(".").map(Number);
  if (parts[0] === 10) return true;
  if (parts[0] === 127) return true;
  if (parts[0] === 192 && parts[1] === 168) return true;
  if (parts[0] === 172 && parts[1] >= 16 && parts[1] <= 31) return true;
  if (parts[0] === 169 && parts[1] === 254) return true;
  if (parts[0] === 100 && parts[1] >= 64 && parts[1] <= 127) return true;
  return false;
}

export function checkScope(scope, host) {
  const s = scope || DEFAULT_SCOPE;
  const h = String(host || "").trim().toLowerCase();
  if (!h) return { allowed: false, reason: "缺少主机名" };
  const deny = Array.isArray(s.denyHosts) ? s.denyHosts : [];
  for (const d of deny) if (hostMatch(d, h)) return { allowed: false, reason: "目标命中拒绝列表：" + d };
  const allow = Array.isArray(s.allowedHosts) && s.allowedHosts.length ? s.allowedHosts : ["*"];
  let ok = false;
  for (const a of allow) {
    if (hostMatch(a, h)) {
      ok = true;
      break;
    }
  }
  if (!ok) return { allowed: false, reason: "目标不在授权范围内（allowedHosts）" };
  if (isPrivateHost(h) && s.allowPrivate === false) return { allowed: false, reason: "内网地址未授权（allowPrivate=false）" };
  return { allowed: true, reason: "" };
}
