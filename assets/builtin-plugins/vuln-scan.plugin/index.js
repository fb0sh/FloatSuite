// plugin: vuln-scan.plugin
// 架构：通用漏洞定向检测框架（右键 History / Proxy / Repeater 报文发起主动探测）
//   onAction → snapshotTarget() → selectDetectors() → spawn vuln_scan（Background 池，可取消）
//     └─ 各检测器 run(env) 沿原报文发包探测 → 发现实时落 vuln.db 并回写 History 备注/标签
//     └─ 支持 AI 复核（floatsuite.ai.json）、工作区双格式报告导出（floatsuite.workspace）与一键复测

import { detectorById, detectorMetaList, selectDetectors } from "./detectors/index.js";
import { createTransport, pairsOf } from "./lib/http.js";
import { selfTest as aesSelfTest, loadKeys } from "./lib/shiro.js";
import { selfCheck as jserSelfCheck } from "./lib/jser.js";
import { aiModelOptions, aiReady, aiReasoningOptions, reviewOne, verdictMeta } from "./lib/ai-review.js";
import { exportReport } from "./lib/report.js";
import {
  addFinding,
  clearAll as storeClearAll,
  countFindings,
  deleteFinding,
  detectorEnabled,
  findFindingPage,
  getAiReview,
  getFinding,
  hostAllowed,
  listAiReviews,
  listAiReviewsForIds,
  listAllFindings,
  queryFindingsPage,
  readConfig,
  saveAiReview,
  searchFindings,
  writeConfig,
} from "./lib/store.js";

const ui = floatsuite.ui;

const TASK_SCAN = "vuln_scan";
const TASK_SELFTEST = "vuln_selftest";
const TASK_AI = "vuln_ai_review";

const PLUGIN_VERSION = "0.3.0";

const SEV_LABEL = { critical: "严重", high: "高危", medium: "中危", low: "低危", info: "信息" };
const SEV_TONE = { critical: "danger", high: "danger", medium: "warning", low: "neutral", info: "neutral" };

const FINDING_PAGE_SIZE = 50;

const UI_FILE = "ui.json";
const TAB_FINDINGS = "findings";
const TAB_SETTINGS = "settings";
const FILTERS = [
  { value: "all", label: "全部" },
  { value: "high", label: "高危+" },
  { value: "medium", label: "中危" },
  { value: "low", label: "低危" },
  { value: "info", label: "信息" },
];
const PROXY_OPTIONS = [
  { value: "direct", label: "直连（direct）" },
  { value: "upstream", label: "跟随上游代理（upstream）" },
  { value: "auto", label: "上游优先，失败直连（auto）" },
];

const TECH_ICON = { shiro: "lock", struts: "zap", common: "globe", ai: "sparkle" };
const HOP_RE = /^(host|content-length|connection|transfer-encoding)$/i;

/* ---------------- 小工具 ---------------- */

function errText(e) {
  if (!e) return "未知错误";
  return String(e && e.message ? e.message : e).slice(0, 300);
}

function clampNum(v, lo, hi, def) {
  const n = Number(v);
  if (!isFinite(n)) return def;
  return Math.max(lo, Math.min(hi, n));
}

function clampPage(v, pages) {
  const n = Math.floor(Number(v));
  const total = Math.max(1, Math.floor(Number(pages) || 1));
  if (!isFinite(n) || n < 1) return 1;
  return Math.min(n, total);
}

function pageOfPayload(p, pages) {
  const n = p && typeof p === "object" ? Number(p.page !== undefined ? p.page : p.value) : Number(p);
  return clampPage(isFinite(n) ? n : 1, pages);
}

function relTime(ms) {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 5) return "刚刚";
  if (s < 60) return s + " 秒前";
  const m = Math.floor(s / 60);
  if (m < 60) return m + " 分钟前";
  const h = Math.floor(m / 60);
  if (h < 24) return h + " 小时前";
  return Math.floor(h / 24) + " 天前";
}

function stampText(ts) {
  return ts ? relTime(Date.now() - ts) : "—";
}

function keyOf(payload) {
  if (typeof payload === "string" || typeof payload === "number") return String(payload);
  if (payload && typeof payload === "object") {
    const k =
      payload.payload !== undefined && payload.payload !== null
        ? payload.payload
        : payload.id !== undefined && payload.id !== null
          ? payload.id
          : payload.value;
    if (k && typeof k === "object") {
      if (k.id !== undefined && k.id !== null) return String(k.id);
      if (k.value !== undefined && k.value !== null) return String(k.value);
      return null;
    }
    return k === undefined || k === null ? null : String(k);
  }
  return null;
}

function boolOf(v) {
  if (v === true || v === false) return v;
  const s = String(v === null || v === undefined ? "" : v).toLowerCase();
  if (s === "true" || s === "1" || s === "on") return true;
  if (s === "false" || s === "0" || s === "off") return false;
  return null;
}

function tell(ctx, msg, tone) {
  try {
    if (ctx && typeof ctx.notify === "function") {
      ctx.notify(msg, tone || "info");
      return undefined;
    }
  } catch (e) {}
  return { notify: msg };
}

function spawn(name, payload, opts) {
  try {
    if (floatsuite.task && typeof floatsuite.task.spawn === "function") {
      return floatsuite.task.spawn(name, payload, opts || {});
    }
  } catch (e) {}
  return null;
}

function pushNotice(key, title, message, tone, target) {
  try {
    if (floatsuite.notice && typeof floatsuite.notice.push === "function") {
      const card = {
        key: key,
        title: title,
        message: message,
        tone: tone || "info",
        durationMs: 9000,
      };
      if (target) card.onClick = target;
      floatsuite.notice.push(card);
      return;
    }
  } catch (e) {}
  try {
    floatsuite.notify(message, tone || "info");
  } catch (e) {}
}

function uiRefresh() {
  try {
    if (floatsuite.ui && typeof floatsuite.ui.refresh === "function") floatsuite.ui.refresh();
  } catch (e) {}
}

async function sleepSafe(ms) {
  try {
    await floatsuite.sleep(Math.max(0, Number(ms) || 0));
  } catch (e) {}
}

function normSeverity(s) {
  const v = String(s || "info").toLowerCase();
  if (v === "critical" || v === "high" || v === "medium" || v === "low" || v === "info") return v;
  return "info";
}

function sevBucket(sev) {
  const s = normSeverity(sev);
  if (s === "critical" || s === "high") return "high";
  if (s === "medium") return "medium";
  if (s === "low") return "low";
  return "info";
}

function validTab(v) {
  return String(v || "") === TAB_SETTINGS ? TAB_SETTINGS : TAB_FINDINGS;
}

function validFilter(v) {
  const s = String(v || "");
  for (let i = 0; i < FILTERS.length; i++) if (FILTERS[i].value === s) return s;
  return "all";
}

/* ---------------- 右键报文 → 可序列化目标快照 ---------------- */

function snapshotTarget(req, ctx) {
  if (!req || typeof req !== "object") return null;
  const host = String(req.host || "").trim();
  if (!host) return null;
  const scheme = String(req.scheme || "http").toLowerCase() === "https" ? "https" : "http";
  const defPort = scheme === "https" ? 443 : 80;
  const port = Number(req.port || 0) || defPort;
  const base = port === defPort ? scheme + "://" + host : scheme + "://" + host + ":" + port;
  let path = String(req.path || "/");
  if (path.charAt(0) !== "/") path = "/" + path;
  let query = String(req.query || "");
  const qi = path.indexOf("?");
  if (qi >= 0) {
    if (!query) query = path.slice(qi + 1);
    path = path.slice(0, qi);
  }
  let body = "";
  try {
    const b = req.body;
    if (b !== null && b !== undefined) body = String(b);
  } catch (e) {}
  if (body.length > 131072) body = body.slice(0, 131072);
  const headers = pairsOf(req.headers);
  const hid = ctx && ctx.historyId !== null && ctx.historyId !== undefined ? Number(ctx.historyId) : null;
  return {
    scheme: scheme,
    host: host,
    port: port,
    base: base,
    hostKey: scheme + "://" + host + ":" + port,
    method: String(req.method || "GET").toUpperCase(),
    path: path,
    query: query,
    url: base + path + (query ? "?" + query : ""),
    headers: headers,
    body: body,
    historyId: hid !== null && isFinite(hid) && hid > 0 ? hid : null,
    origin: String((ctx && ctx.target) || (req && req.origin) || ""),
  };
}

function shrinkTarget(t) {
  if (!t) return "";
  const copy = Object.assign({}, t, { body: String(t.body || "").slice(0, 2048), historyId: null });
  try {
    return JSON.stringify(copy).slice(0, 20000);
  } catch (e) {
    return "";
  }
}

function parseTargetJson(f) {
  if (!f || !f.targetJson) return null;
  try {
    const t = JSON.parse(f.targetJson);
    return t && typeof t === "object" ? t : null;
  } catch (e) {
    return null;
  }
}

function rawRequestOf(f) {
  const t = parseTargetJson(f);
  if (!t || !t.method) return "";
  const headers = pairsOf(t.headers || []);
  const head = String(t.method).toUpperCase() + " " + (t.path || "/") + (t.query ? "?" + t.query : "") + " HTTP/1.1";
  const lines = [head];
  for (let i = 0; i < headers.length; i++) lines.push(headers[i][0] + ": " + headers[i][1]);
  const body = String(t.body || "");
  return (lines.join("\r\n") + "\r\n\r\n" + body).slice(0, 4000);
}

function repeaterSpecOf(f) {
  const t = parseTargetJson(f);
  if (!t || !t.host) return null;
  const headers = {};
  const list = Array.isArray(t.headers) ? t.headers : [];
  for (let i = 0; i < list.length; i++) {
    const k = String(list[i] && list[i][0] ? list[i][0] : "");
    if (!k || HOP_RE.test(k)) continue;
    headers[k] = String(list[i][1] === undefined || list[i][1] === null ? "" : list[i][1]);
  }
  return {
    scheme: t.scheme === "https" ? "https" : "http",
    host: String(t.host),
    port: Number(t.port) || (t.scheme === "https" ? 443 : 80),
    method: String(t.method || "GET").toUpperCase(),
    path: String(t.path || "/"),
    query: String(t.query || ""),
    headers: headers,
    body: String(t.body || ""),
    name: "漏洞检测 · " + String(f.detector || "finding") + " #" + String(f.id || ""),
  };
}

function requestContextOf(f) {
  const t = parseTargetJson(f);
  if (!t || !t.host) return undefined;
  const headers = {};
  const list = Array.isArray(t.headers) ? t.headers : [];
  for (let i = 0; i < list.length; i++) {
    const k = String(list[i] && list[i][0] ? list[i][0] : "");
    if (!k || HOP_RE.test(k)) continue;
    headers[k] = String(list[i][1] === undefined || list[i][1] === null ? "" : list[i][1]);
  }
  try {
    return ui.requestContext({
      scheme: t.scheme === "https" ? "https" : "http",
      host: String(t.host),
      port: Number(t.port) || (t.scheme === "https" ? 443 : 80),
      method: String(t.method || "GET"),
      path: String(t.path || "/"),
      query: String(t.query || ""),
      headers: headers,
      body: String(t.body || ""),
    });
  } catch (e) {
    return undefined;
  }
}

function exportFindings(ctx, filterOpts, scopeNote) {
  const cfg = readConfig();
  const list = listAllFindings(5000, filterOpts || null);
  if (!list.length) return tell(ctx, "暂无发现可导出", "neutral");
  const reviews = listAiReviews(5000);
  const r = exportReport(list, reviews, cfg, { scopeNote: scopeNote || "" });
  if (!r.ok) return tell(ctx, "导出失败：" + r.error, "danger");
  pushNotice(
    "vuln-scan:export",
    "漏洞检测报告已导出",
    r.md + "（" + r.count + " 条发现）",
    "success",
    { type: "file", path: r.md }
  );
  return {
    notify: "已导出报告：" + r.md + "（" + r.count + " 条发现）",
    openFile: { relativePath: r.md },
  };
}

/* ---------------- 配置页分类与页面状态 ---------------- */

function cfgCategories() {
  const cats = [];
  const metas = detectorMetaList();
  for (let i = 0; i < metas.length; i++) {
    const id = metas[i].techId || "common";
    let seen = false;
    for (let j = 0; j < cats.length; j++) if (cats[j].id === id) seen = true;
    if (seen) continue;
    cats.push({ id: id, label: metas[i].tech || "通用", icon: TECH_ICON[id] || "shield" });
  }
  let hasCommon = false;
  for (let i = 0; i < cats.length; i++) if (cats[i].id === "common") hasCommon = true;
  if (!hasCommon) cats.push({ id: "common", label: "通用", icon: "globe" });
  cats.push({ id: "ai", label: "AI 复核", icon: "sparkle" });
  return cats;
}

function validCfgCat(v) {
  const cats = cfgCategories();
  const s = String(v || "");
  for (let i = 0; i < cats.length; i++) if (cats[i].id === s) return s;
  return cats[0].id;
}

function cfgCatLabel(id) {
  const cats = cfgCategories();
  for (let i = 0; i < cats.length; i++) if (cats[i].id === id) return cats[i].label;
  return cats[0].label;
}

function readUiState() {
  try {
    const s = floatsuite.data.readJson(UI_FILE, null);
    if (s && typeof s === "object") {
      return {
        tab: validTab(s.tab),
        filter: validFilter(s.filter),
        q: String(s.q || "").slice(0, 80),
        cfgCat: validCfgCat(s.cfgCat),
        draft: s.draft && typeof s.draft === "object" && !Array.isArray(s.draft) ? s.draft : {},
      };
    }
  } catch (e) {}
  return { tab: TAB_FINDINGS, filter: "all", q: "", cfgCat: cfgCategories()[0].id, draft: {} };
}

function patchUiState(patch) {
  try {
    floatsuite.data.writeJson(UI_FILE, Object.assign(readUiState(), patch || {}));
  } catch (e) {}
}

function cfgField(values, draft, id, fallback) {
  const d = draft ? draft[id] : undefined;
  if (d !== undefined && d !== null) return String(d);
  const v = values ? values[id] : undefined;
  if (v !== undefined && v !== null) return String(v);
  return fallback === undefined || fallback === null ? "" : String(fallback);
}

function cfgValuesSnapshot(cfg) {
  return {
    "cfg-hosts": cfg.allowedHosts.join(", "),
    "cfg-timeout": cfg.timeoutMs,
    "cfg-proxy": cfg.proxyMode,
    "cfg-keys": cfg.extraKeys,
    "cfg-cb-domain": cfg.callbackDomain,
    "cfg-cb-api": cfg.callbackApi,
    "cfg-payload": cfg.payloadB64,
    "cfg-delay": cfg.keyDelayMs,
  };
}

function shiroMissing(cfg) {
  const missing = [];
  if (!cfg.payloadB64) missing.push("payload");
  if (!cfg.callbackDomain) missing.push("回连域名");
  if (!cfg.callbackApi) missing.push("回连接口");
  return missing;
}

/* ---------------- 右键动作入口 ---------------- */

export function onAction(actionId, ctx) {
  try {
    if (actionId !== "vuln-scan" && actionId !== "vuln-scan-shiro") return;
    const req = (ctx && ctx.request) || null;
    if (!req || !req.host) {
      return tell(ctx, "当前上下文没有可用的请求报文（请在 History / Proxy / Repeater 的报文上右键）", "warning");
    }
    const target = snapshotTarget(req, ctx);
    if (!target) return tell(ctx, "目标无效（缺少 Host）", "warning");

    const cfg = readConfig();
    if (!hostAllowed(cfg, target.host)) {
      return tell(ctx, "主机 " + target.host + " 不在授权范围（allowedHosts），已拒绝检测", "warning");
    }

    const only = actionId === "vuln-scan-shiro" ? ["shiro"] : null;
    const sel = selectDetectors(target, cfg, only);
    if (!sel.picked.length) {
      const why = sel.skipped
        .map(function (s) {
          return s.id + "：" + s.reason;
        })
        .join("； ");
      return tell(ctx, "没有适用的检测项 —— " + (why || "请检查插件页的检测器开关"), "warning");
    }

    const ids = sel.picked.map(function (p) {
      return p.id;
    });
    spawn(
      TASK_SCAN,
      { target: target, detectorIds: ids },
      {
        title: "漏洞检测 " + target.method + " " + target.path + " · " + target.host,
        dedupeKey: "scan:" + target.hostKey + ":" + target.path + ":" + ids.join(","),
        timeoutMs: 900000,
      }
    );
    const label = sel.picked
      .map(function (p) {
        return p.name;
      })
      .join(" + ");
    const skipText = sel.skipped.length
      ? "（跳过 " +
        sel.skipped
          .map(function (s) {
            return s.id;
          })
          .join(", ") +
        "）"
      : "";
    return tell(ctx, "已派发定向检测：" + target.method + " " + target.url + " → " + label + skipText, "info");
  } catch (e) {
    return tell(ctx, "派发检测失败：" + errText(e), "danger");
  }
}

/* ---------------- 页面交互 ---------------- */

export function onEvent(eventId, payload, ctx) {
  const eid = String(eventId || "");
  const p = payload && typeof payload === "object" ? payload : { value: payload };
  const values = (ctx && ctx.values) || {};

  // 注意：toggle-fastkey 必须位于 toggle-* 检测器前缀分支之前！
  if (eid === "toggle-fastkey") {
    const cur = readConfig();
    const next = p.value !== undefined && p.value !== null ? boolOf(p.value) : !cur.fastKeyCheck;
    const on = next === null ? false : !!next;
    writeConfig({ fastKeyCheck: on });
    tell(ctx, "默认密钥快速校验：" + (on ? "已开启" : "已关闭"), on ? "info" : "neutral");
    return { setValues: { "cfg-fastkey": on } };
  }

  if (eid.startsWith("toggle-")) {
    const map = { "det-shiro": "shiro", "det-struts": "struts", "det-traversal": "traversal", "det-cors": "cors" };
    let did = eid.slice("toggle-".length);
    if (did === "detector") {
      const cid = String(
        p.id !== undefined && p.id !== null
          ? p.id
          : p.payload !== undefined && p.payload !== null
            ? p.payload
            : p.controlId !== undefined && p.controlId !== null
              ? p.controlId
              : ""
      );
      did = map[cid] || cid;
    }
    if (!detectorById(did)) return tell(ctx, "未知检测器：" + (did || "（空）"), "warning");
    const cur = readConfig();
    const next = p.value !== undefined && p.value !== null ? boolOf(p.value) : !detectorEnabled(cur, did);
    const on = next === null ? true : !!next;
    const patch = {};
    patch[did] = on;
    writeConfig({ detectors: patch });
    tell(ctx, (on ? "已开启" : "已关闭") + "检测器：" + did, on ? "info" : "neutral");
    const sv = {};
    sv["det-" + did] = on;
    return { setValues: sv };
  }

  if (eid === "cfg-proxy") {
    const v = p.value === undefined || p.value === null ? "direct" : String(p.value);
    const saved = writeConfig({ proxyMode: v });
    tell(ctx, "探测代理路由已切换：" + saved.proxyMode, "info");
    return { setValues: { "cfg-proxy": saved.proxyMode } };
  }

  if (eid === "ai-model") {
    const v = p.value === undefined || p.value === null ? "" : String(p.value);
    writeConfig({ aiModel: v });
    return tell(ctx, v ? "AI 复核模型已切换：" + v : "AI 复核模型已跟随全局默认", "info");
  }

  if (eid === "ai-reasoning") {
    const v = p.value === undefined || p.value === null ? "" : String(p.value);
    writeConfig({ aiReasoning: v });
    return tell(ctx, v ? "思考强度：" + v : "思考强度已跟随全局默认", "info");
  }

  if (eid === "ai_auto_toggle") {
    const cur = readConfig();
    const next = p.value !== undefined && p.value !== null ? boolOf(p.value) : !cur.aiAutoReview;
    const on = next === null ? false : !!next;
    writeConfig({ aiAutoReview: on });
    if (on && !aiReady()) return tell(ctx, "已开启自动复核，但尚未配置 AI（设置 → AI）", "warning");
    return tell(ctx, "检测完成后自动 AI 复核：" + (on ? "已开启" : "已关闭"), on ? "info" : "neutral");
  }

  if (eid === "ai-review-sel" || eid === "ai-review") {
    const k = keyOf(payload);
    if (!k) return tell(ctx, "缺少发现标识", "warning");
    if (!aiReady()) return tell(ctx, "尚未配置 AI —— 请前往「设置 → AI」配置模型后再复核", "warning");
    const rec = getFinding(Number(k));
    if (!rec) return tell(ctx, "记录不存在（可能已删除）", "warning");
    spawn(
      TASK_AI,
      { findingIds: [Number(k)] },
      {
        title: "AI 复核 · " + rec.title.slice(0, 40),
        dedupeKey: "aireview:" + k,
        timeoutMs: 600000,
      }
    );
    return tell(ctx, "已派发 AI 复核：#" + k + " " + rec.title, "info");
  }

  if (eid === "ai-review-all") {
    if (!aiReady()) return tell(ctx, "尚未配置 AI —— 请前往「设置 → AI」配置模型后再复核", "warning");
    const allNow = listAllFindings(200);
    if (!allNow.length) return tell(ctx, "暂无发现可供复核", "neutral");
    const ids = allNow.map(function (f) {
      return Number(f.id);
    });
    spawn(
      TASK_AI,
      { findingIds: ids },
      {
        title: "AI 批量复核 " + ids.length + " 条发现",
        dedupeKey: "aireview:all",
        timeoutMs: 1800000,
      }
    );
    return tell(ctx, "已派发 AI 批量复核：" + ids.length + " 条发现", "info");
  }

  if (eid === "export") {
    return exportFindings(ctx, null, "当前全部");
  }

  if (eid === "export-filtered") {
    const view = readUiState();
    const flt = validFilter(typeof values["filter"] === "string" ? values["filter"] : view.filter);
    const qText = typeof values["q"] === "string" ? values["q"] : view.q;
    const scopeParts = [];
    if (flt !== "all") {
      for (let i = 0; i < FILTERS.length; i++) {
        if (FILTERS[i].value === flt) scopeParts.push("等级：" + FILTERS[i].label);
      }
    }
    if (String(qText || "").trim()) scopeParts.push("搜索：" + String(qText).trim());
    return exportFindings(
      ctx,
      { filter: flt, q: qText },
      scopeParts.length ? scopeParts.join(" · ") : "当前全部"
    );
  }

  if (eid === "repeater-sel" || eid === "open-repeater") {
    const k = keyOf(payload);
    const rec = k ? getFinding(Number(k)) : null;
    if (!rec) return tell(ctx, "记录不存在（可能已删除）", "warning");
    const spec = repeaterSpecOf(rec);
    if (!spec) return tell(ctx, "缺少目标快照，无法在 Repeater 打开", "warning");
    return { openRepeater: spec, notify: "已在 Repeater 打开该发现的原始报文" };
  }

  if (eid === "open-history-sel") {
    const pl = p.payload && typeof p.payload === "object" ? p.payload : p;
    const url = String((pl && pl.url) || "").trim();
    const method = String((pl && pl.method) || "").trim();
    return {
      openHistory: {
        search: url || undefined,
        method: method || undefined,
      },
    };
  }

  // 配置表单草稿：切换左侧分类后保留尚未保存的编辑
  if (eid.startsWith("edit-")) {
    const slug = eid.slice("edit-".length);
    const field = "cfg-" + slug;
    const v = p.value === undefined || p.value === null ? "" : String(p.value);
    const draft = Object.assign({}, readUiState().draft);
    draft[field] = v.slice(0, field === "cfg-payload" ? 20000 : 2048);
    patchUiState({ draft: draft });
    return;
  }

  if (eid === "cfg-reset") {
    const saved = readConfig();
    patchUiState({ draft: {} });
    tell(ctx, "已放弃未保存的修改", "neutral");
    return { setValues: cfgValuesSnapshot(saved) };
  }

  if (eid === "save-config") {
    const st = readUiState();
    const draft = st.draft || {};
    const cur = readConfig();
    const patch = {
      allowedHosts: cfgField(values, draft, "cfg-hosts", cur.allowedHosts.join(", "))
        .split(/[\s,;]+/)
        .map(function (s) {
          return s.trim();
        })
        .filter(Boolean),
      timeoutMs: clampNum(cfgField(values, draft, "cfg-timeout", String(cur.timeoutMs)), 500, 60000, 6000),
      proxyMode: cfgField(values, draft, "cfg-proxy", cur.proxyMode),
      extraKeys: cfgField(values, draft, "cfg-keys", cur.extraKeys),
      callbackDomain: cfgField(values, draft, "cfg-cb-domain", cur.callbackDomain).trim(),
      callbackApi: cfgField(values, draft, "cfg-cb-api", cur.callbackApi).trim(),
      payloadB64: cfgField(values, draft, "cfg-payload", cur.payloadB64).trim(),
      keyDelayMs: clampNum(cfgField(values, draft, "cfg-delay", String(cur.keyDelayMs)), 200, 10000, 1200),
    };
    const saved = writeConfig(patch);
    patchUiState({ draft: {} });
    tell(ctx, "检测配置已保存", "success");
    return { setValues: cfgValuesSnapshot(saved) };
  }

  if (eid === "cfg-cat") {
    const next = validCfgCat(keyOf(payload));
    if (readUiState().cfgCat !== next) patchUiState({ cfgCat: next });
    return;
  }

  if (eid === "tab") {
    const raw = p.value !== undefined ? p.value : p.key !== undefined ? p.key : TAB_FINDINGS;
    const next = validTab(String(raw || TAB_FINDINGS));
    if (readUiState().tab !== next) patchUiState({ tab: next });
    const sv = { tab: next };
    if (next !== TAB_FINDINGS && values["finding-sel"]) sv["finding-sel"] = "";
    return { setValues: sv };
  }

  if (eid === "goto-settings") {
    patchUiState({ tab: TAB_SETTINGS });
    return { setValues: { tab: TAB_SETTINGS, "finding-sel": "" } };
  }

  if (eid === "filter") {
    const next = validFilter(String(p.value || "all"));
    patchUiState({ filter: next });
    return { setValues: { filter: next, "finding-page": 1 } };
  }

  if (eid === "filter-sev") {
    const next = validFilter(sevBucket(keyOf(payload) || "all"));
    patchUiState({ filter: next });
    return { setValues: { filter: next, "finding-page": 1 } };
  }

  if (eid === "q") {
    const v = p.value === undefined || p.value === null ? "" : String(p.value).slice(0, 80);
    if (readUiState().q !== v) patchUiState({ q: v });
    return { setValues: { q: v, "finding-page": 1 } };
  }

  if (eid === "finding-page") {
    return { setValues: { "finding-page": pageOfPayload(p, 100000) } };
  }

  if (eid === "select-finding") {
    const k = keyOf(payload);
    if (!k) return;
    return { setValues: { "finding-sel": k } };
  }

  // 全局搜索 / 通知点击：切回发现 Tab、重置筛选与搜索词、翻到所在页并滑出详情抽屉
  if (eid === "focus-finding") {
    const k = keyOf(payload);
    if (!k) return;
    patchUiState({ tab: TAB_FINDINGS, q: "", filter: "all" });
    const pageNo = findFindingPage(Number(k), FINDING_PAGE_SIZE);
    return {
      setValues: { tab: TAB_FINDINGS, filter: "all", q: "", "finding-sel": k, "finding-page": pageNo },
    };
  }

  // 抽屉关闭（点 ✕ / Esc / 点外部 / page_leave 均派发此事件）
  if (eid === "clear-sel") {
    return { setValues: { "finding-sel": "" } };
  }

  if (eid === "open-clear-dialog") {
    if (!countFindings()) return tell(ctx, "暂无发现记录可清空", "neutral");
    return { setValues: { "confirm-clear-open": true } };
  }

  // 确认清空弹窗关闭（取消按钮 / ✕ / Esc / 遮罩 / page_leave）
  if (eid === "close-clear-dialog") {
    return { setValues: { "confirm-clear-open": false } };
  }

  if (eid === "clear") {
    storeClearAll();
    patchUiState({ q: "", filter: "all" });
    tell(ctx, "已清空全部发现记录", "neutral");
    return {
      setValues: {
        q: "",
        filter: "all",
        "finding-sel": "",
        "finding-page": 1,
        "confirm-clear-open": false,
      },
    };
  }

  if (eid === "selftest") {
    spawn(TASK_SELFTEST, {}, { title: "漏洞检测插件自检", timeoutMs: 60000 });
    return tell(ctx, "已开始自检", "info");
  }

  if (eid === "del") {
    const k = keyOf(payload);
    if (!k) return tell(ctx, "缺少记录标识", "warning");
    deleteFinding(Number(k));
    tell(ctx, "已删除发现 #" + k, "neutral");
    if (String(values["finding-sel"] || "") === k) {
      return { setValues: { "finding-sel": "" } };
    }
    return;
  }

  if (eid === "rescan" || eid === "rescan-sel") {
    const k = keyOf(payload);
    return rescanFinding(k, ctx);
  }
}

function rescanFinding(k, ctx) {
  const rec = k ? getFinding(Number(k)) : null;
  if (!rec) return tell(ctx, "记录不存在（可能已删除）", "warning");
  const target = parseTargetJson(rec);
  if (!target || !target.host) {
    return tell(ctx, "缺少目标快照，无法复测（请重新在报文上右键）", "warning");
  }
  const cfg = readConfig();
  if (!hostAllowed(cfg, target.host)) {
    return tell(ctx, "主机 " + target.host + " 不在授权范围（allowedHosts）", "warning");
  }
  const sel = selectDetectors(target, cfg, [rec.detector]);
  if (!sel.picked.length) {
    const why = sel.skipped.length ? sel.skipped[0].reason : "检测器不可用";
    return tell(ctx, "检测器不可用 —— " + why, "warning");
  }
  spawn(
    TASK_SCAN,
    { target: target, detectorIds: [rec.detector] },
    {
      title: "复测 " + rec.detectorName + " · " + rec.url,
      dedupeKey: "scan:" + target.hostKey + ":" + target.path + ":" + rec.detector,
      timeoutMs: 600000,
    }
  );
  return tell(ctx, "已派发复测：" + rec.detectorName + " · " + rec.url, "info");
}

/* ---------------- 后台任务 ---------------- */

export async function onTask(name, payload, task) {
  const pl = payload && typeof payload === "object" ? payload : {};
  try {
    if (name === TASK_SELFTEST) return handleSelftest(task);
    if (name === TASK_SCAN) return await handleScan(pl, task);
    if (name === TASK_AI) return await handleAiReview(pl, task);
  } catch (e) {
    const err = errText(e);
    try {
      if (task && typeof task.log === "function") task.log("任务异常：" + err);
    } catch (_) {}
    return { error: err };
  }
  return null;
}

function handleSelftest(task) {
  const ok = aesSelfTest();
  task.log("AES-128 自检（FIPS-197 C.1 向量）：" + (ok ? "通过" : "失败"));
  let n = 0;
  try {
    n = loadKeys("").length;
  } catch (e) {}
  task.log("Shiro 默认密钥字典：内置 " + n + " 条（解码后必须正好 16 字节）");
  const js = jserSelfCheck();
  task.log(
    "快速密钥校验序列化体（空 SimplePrincipalCollection）：" +
      (js.ok ? "结构自洽 " + js.bytes + " 字节" : "自检失败 —— " + js.reason)
  );
  if (js.ok) task.log("  类名 " + js.class + "\n  serialVersionUID " + js.uid + "\n  hex " + js.hex);
  const metas = detectorMetaList();
  const probe = {
    query: "file=index",
    headers: [["content-type", "application/x-www-form-urlencoded"]],
    method: "GET",
    body: "",
    host: "example.com",
    path: "/",
    scheme: "http",
    port: 80,
    base: "http://example.com",
    hostKey: "http://example.com:80",
    url: "http://example.com/?file=index",
  };
  for (let i = 0; i < metas.length; i++) {
    const m = metas[i];
    const d = detectorById(m.id);
    let tag = "异常";
    try {
      const app =
        d && typeof d.applicable === "function"
          ? d.applicable(probe, { detectors: {} })
          : { ok: false, reason: "无 applicable" };
      tag = app && app.ok ? "适用" : "不适用（" + ((app && app.reason) || "") + "）";
    } catch (e) {
      tag = "异常：" + errText(e);
    }
    task.log("检测器 " + m.id + "（" + m.name + "）：" + tag);
  }
  return { aes: ok, keys: n, detectors: metas.length };
}

function normalizeFinding(f, item, target) {
  const hid =
    target.historyId !== null && target.historyId !== undefined && isFinite(Number(target.historyId)) && Number(target.historyId) > 0
      ? Number(target.historyId)
      : null;
  return {
    targetKey: target.hostKey,
    url: target.url,
    method: target.method,
    detector: String(f.detector || item.id),
    detectorName: String(f.detectorName || item.name),
    severity: normSeverity(f.severity),
    confidence: String(f.confidence || "confirmed"),
    title: String(f.title || "未命名发现").slice(0, 220),
    detail: String(f.detail || "").slice(0, 4000),
    evidence: String(f.evidence || "").slice(0, 2000),
    historyId: hid,
    targetJson: shrinkTarget(target),
    createdAt: Date.now(),
  };
}

async function handleScan(pl, task) {
  const target = pl.target && typeof pl.target === "object" ? pl.target : null;
  if (!target || !target.host) {
    task.log("缺少目标快照，任务终止");
    return { error: "missing-target" };
  }
  const cfg = readConfig();
  if (!hostAllowed(cfg, target.host)) {
    task.log("主机不在授权范围（allowedHosts）：" + target.host);
    return { skipped: "host-not-allowed" };
  }

  const ids = Array.isArray(pl.detectorIds) && pl.detectorIds.length ? pl.detectorIds : null;
  const sel = selectDetectors(target, cfg, ids);
  const picked = sel.picked;
  if (!picked.length) {
    const why = sel.skipped
      .map(function (s) {
        return s.id + "：" + s.reason;
      })
      .join("； ");
    task.log("没有适用的检测项 —— " + (why || "全部检测器已关闭"));
    return { findings: 0, skipped: "no-applicable-detector" };
  }

  task.log("目标：" + target.method + " " + target.url);
  task.log(
    "检测项：" +
      picked
        .map(function (it) {
          return it.name;
        })
        .join(" + ") +
      (sel.skipped.length
        ? "（跳过 " +
          sel.skipped
            .map(function (s) {
              return s.id;
            })
            .join(", ") +
          "）"
        : "")
  );

  const totalUnits = picked.length * 100;
  let baseDone = 0;
  const send = createTransport(target, cfg);
  const allFindings = [];
  let allNotes = 0;
  const isCancelled = function () {
    try {
      return !!(task && typeof task.isCancelled === "function" && task.isCancelled());
    } catch (e) {
      return false;
    }
  };

  for (let i = 0; i < picked.length; i++) {
    if (isCancelled()) {
      task.log("任务已取消");
      break;
    }
    const item = picked[i];
    const env = {
      target: target,
      cfg: cfg,
      send: send,
      sleep: sleepSafe,
      log: function (msg) {
        try {
          task.log("[" + item.id + "] " + msg);
        } catch (e) {}
      },
      progress: function (done, total, msg) {
        const d = Number(done) || 0;
        const tt = Number(total) || 0;
        const pct = tt > 0 ? Math.max(0, Math.min(100, Math.floor((d * 100) / tt))) : 0;
        try {
          task.progress(baseDone + pct, totalUnits, "[" + item.id + "] " + (msg || ""));
        } catch (e) {}
      },
      cancelled: isCancelled,
    };

    task.log("▶ " + item.name + " — " + item.reason);
    try {
      task.progress(baseDone, totalUnits, item.name + " 检测中");
    } catch (e) {}

    try {
      const out = (await item.d.run(env)) || {};
      const fs = Array.isArray(out.findings) ? out.findings : [];
      const ns = Array.isArray(out.notes) ? out.notes : [];
      allNotes += ns.length;
      for (let j = 0; j < ns.length; j++) task.log("· " + ns[j]);
      for (let j = 0; j < fs.length; j++) {
        const rec = normalizeFinding(fs[j], item, target);
        const fid = addFinding(rec);
        rec.id = fid === null || fid === undefined ? 0 : fid;
        allFindings.push(rec);
        task.log("★ [" + (SEV_LABEL[rec.severity] || rec.severity) + "] " + rec.title);
        uiRefresh();
      }
      if (!fs.length) task.log("○ " + item.name + " 未发现可确认漏洞");
    } catch (e) {
      task.log("✗ " + item.name + " 执行异常：" + errText(e));
    }
    baseDone += 100;
  }

  // 回写 History（若来自 History 条目）
  if (allFindings.length && target.historyId !== null && target.historyId !== undefined && Number(target.historyId) > 0) {
    try {
      const lines = allFindings.map(function (f) {
        return "[" + (SEV_LABEL[f.severity] || f.severity) + "] " + f.title + "（" + f.detectorName + "）";
      });
      floatsuite.history.appendNote(target.historyId, "漏洞检测：" + lines.join(" | "), "; ");
    } catch (e) {}
    for (let i = 0; i < allFindings.length; i++) {
      const f = allFindings[i];
      if (f.severity === "critical" || f.severity === "high") {
        try {
          floatsuite.history.addTag(target.historyId, "漏洞:" + f.detectorName);
        } catch (e) {}
      }
    }
  }

  if (allFindings.length) {
    let worst = "info";
    for (let i = 0; i < allFindings.length; i++) {
      const s = allFindings[i].severity;
      if (s === "critical" || (s === "high" && worst !== "critical") || (s === "medium" && worst === "info")) worst = s;
    }
    const lines = allFindings.map(function (f) {
      return "[" + (SEV_LABEL[f.severity] || f.severity) + "] " + f.title;
    });
    pushNotice(
      "vuln-scan:" + target.hostKey,
      "漏洞检测完成 · " + target.host + "（" + allFindings.length + " 项）",
      lines.join("； ").slice(0, 400),
      worst === "critical" || worst === "high" ? "danger" : "warning",
      allFindings[0] && allFindings[0].id
        ? { type: "plugin", event: "focus-finding", payload: { id: allFindings[0].id } }
        : null
    );
  } else {
    task.log("本次检测未发现可确认漏洞（说明 " + allNotes + " 条，详见上方日志）");
  }

  if (cfg.aiAutoReview && allFindings.length) {
    if (aiReady()) {
      spawn(
        TASK_AI,
        {
          findingIds: allFindings.map(function (f) {
            return Number(f.id);
          }),
        },
        {
          title: "AI 复核 " + allFindings.length + " 条发现 · " + target.host,
          dedupeKey: "aireview:scan:" + target.hostKey + ":" + target.path,
          timeoutMs: 1800000,
        }
      );
      task.log("已派发 AI 复核任务（aiAutoReview）：" + allFindings.length + " 条发现");
    } else {
      task.log("已开启自动 AI 复核，但尚未配置 AI（设置 → AI），跳过");
    }
  }

  try {
    task.progress(totalUnits, totalUnits, "检测完成 · 发现 " + allFindings.length + " 项", { force: true });
  } catch (e) {}
  return { findings: allFindings.length, notes: allNotes };
}

async function handleAiReview(pl, task) {
  if (!aiReady()) {
    task.log("尚未配置 AI（设置 → AI），无法复核");
    return { error: "ai-not-configured" };
  }
  const rawIds = Array.isArray(pl.findingIds) ? pl.findingIds : [];
  const seen = {};
  const recs = [];
  for (let i = 0; i < rawIds.length; i++) {
    const id = Number(rawIds[i]);
    if (!isFinite(id) || id <= 0 || seen[id]) continue;
    seen[id] = 1;
    const f = getFinding(id);
    if (f) recs.push(f);
  }
  if (!recs.length) {
    task.log("没有可复核的发现记录");
    return { reviewed: 0, failed: 0 };
  }

  const cfg = readConfig();
  const total = recs.length;
  let okCount = 0;
  let failCount = 0;
  let firstConfirmedId = null;
  const isCancelled = function () {
    try {
      return !!(task && typeof task.isCancelled === "function" && task.isCancelled());
    } catch (e) {
      return false;
    }
  };

  task.log(
    "AI 复核开始：共 " +
      total +
      " 条发现" +
      (cfg.aiModel ? "（模型 " + cfg.aiModel + "）" : "（跟随全局默认模型）")
  );

  for (let i = 0; i < total; i++) {
    const f = recs[i];
    if (isCancelled()) {
      task.log("任务已取消，已完成 " + okCount + " 条");
      break;
    }
    try {
      task.progress(i, total, "复核 #" + f.id + " " + String(f.title || "").slice(0, 40));
    } catch (e) {}
    const out = await reviewOne(f, cfg, rawRequestOf(f));
    if (out && out.ok && out.review) {
      saveAiReview(f.id, out.review);
      okCount++;
      if (out.review.verdict === "confirmed" && firstConfirmedId === null) firstConfirmedId = f.id;
      const vm = verdictMeta(out.review.verdict);
      task.log("[" + vm.label + "] #" + f.id + " " + f.title + " — " + String(out.review.risk || "").slice(0, 90));
      if (out.review.verdict === "confirmed" && f.historyId !== null && f.historyId !== undefined && f.historyId > 0) {
        try {
          floatsuite.history.appendNote(
            f.historyId,
            "AI 复核确认：" + String(out.review.risk || f.title || "").slice(0, 160)
          );
        } catch (e) {}
        try {
          floatsuite.history.addTag(f.historyId, "AI:确认");
        } catch (e) {}
      }
      uiRefresh();
    } else {
      failCount++;
      task.log("✗ #" + f.id + " 复核失败：" + String((out && out.error) || "未知错误"));
    }
    try {
      task.progress(i + 1, total, "已复核 " + (i + 1) + "/" + total);
    } catch (e) {}
  }

  if (okCount > 0) {
    const toId = firstConfirmedId !== null ? firstConfirmedId : recs[0].id;
    pushNotice(
      "vuln-scan:ai",
      "AI 复核完成（" + okCount + "/" + total + "）",
      "已完成 AI 复核" + (failCount ? "，失败 " + failCount + " 条" : "") + "；点此查看结果",
      firstConfirmedId !== null ? "danger" : "info",
      { type: "plugin", event: "focus-finding", payload: { id: toId } }
    );
  } else if (failCount > 0) {
    pushNotice(
      "vuln-scan:ai-err",
      "AI 复核失败",
      "共 " + failCount + " 条复核未成功，请检查「设置 → AI」配置与任务日志",
      "warning"
    );
  }

  try {
    task.progress(total, total, "AI 复核完成 · 成功 " + okCount + " / 失败 " + failCount, { force: true });
  } catch (e) {}
  return { reviewed: okCount, failed: failCount };
}

/* ---------------- 配置页视图（模板 C：左分类导航 + 右白底表单） ---------------- */

function cfgNav(active) {
  return cfgCategories().map(function (c) {
    const on = c.id === active;
    return ui.box(
      [
        ui.row([ui.icon(c.icon, on ? { tone: "accent" } : {}), ui.text(c.label, on ? { bold: true } : {})], {
          gap: 8,
          align: "center",
        }),
      ],
      { padding: 8, radius: 7, event: "cfg-cat", payload: c.id, selected: on, hoverable: true }
    );
  });
}

function cfgTechDetectors(catId, cfg) {
  const out = [];
  const metas = detectorMetaList();
  for (let i = 0; i < metas.length; i++) {
    if ((metas[i].techId || "common") !== catId) continue;
    const m = metas[i];
    const lines = [
      ui.switch("det-" + m.id, m.name, {
        checked: detectorEnabled(cfg, m.id),
        event: "toggle-" + m.id,
      }),
    ];
    if (m.summary) lines.push(ui.text(m.summary, { muted: true, size: "sm" }));
    out.push(ui.col(lines, { gap: 2 }));
  }
  return out;
}

function appendShiroFastkey(out, cfg, values, draft) {
  const extra = cfgField(values, draft, "cfg-keys", cfg.extraKeys);
  let keyCount = 0;
  try {
    keyCount = loadKeys(extra).length;
  } catch (e) {}
  out.push(ui.heading("默认密钥", 3));
  out.push(
    ui.switch("cfg-fastkey", "默认密钥快速校验", {
      checked: cfg.fastKeyCheck === true,
      event: "toggle-fastkey",
    })
  );
  out.push(
    ui.row(
      [
        ui.badge(cfg.fastKeyCheck ? "已开启" : "已关闭", cfg.fastKeyCheck ? "success" : "neutral"),
        ui.text("候选密钥 " + keyCount + " 条（内置 + 追加）", { muted: true, size: "sm" }),
      ],
      { gap: 8, align: "center", wrap: true }
    )
  );
  out.push(
    ui.text(
      "每个候选密钥发一次请求：不回 rememberMe=deleteMe 即命中，并自动执行坏序列化体对照与二次复测防误报。",
      { muted: true, size: "sm" }
    )
  );
  out.push(
    ui.numberInput("cfg-delay", {
      label: "每个密钥后等待 (ms)",
      value: Number(cfgField(values, draft, "cfg-delay", String(cfg.keyDelayMs))) || 1200,
      min: 200,
      max: 10000,
      step: 100,
      width: 170,
      event: "edit-delay",
    })
  );
  out.push(
    ui.input("cfg-keys", {
      label: "追加候选密钥（逗号 / 换行分隔的 Base64，解码后须为 16 字节）",
      placeholder: "内置字典 + 这里追加的密钥",
      value: extra,
      multiline: 3,
      mono: true,
      changeEvent: "edit-keys",
    })
  );
}

function appendShiroCallback(out, cfg, values, draft) {
  const missing = shiroMissing(cfg);
  out.push(ui.heading("回连确认", 3));
  out.push(
    ui.row(
      [
        ui.badge(missing.length ? "未就绪" : "就绪", missing.length ? "warning" : "success"),
        ui.text(
          missing.length ? "缺少 " + missing.join(" / ") + "，回连这一步会跳过" : "回连确认配置完整",
          { muted: true, size: "sm" }
        ),
      ],
      { gap: 8, align: "center", wrap: true }
    )
  );
  out.push(
    ui.text("批量发 payload 后统一轮询回连接口，出现新记录后二分定位具体密钥。", { muted: true, size: "sm" })
  );
  out.push(
    ui.input("cfg-cb-domain", {
      label: "回连域名",
      placeholder: "例如 abc123.dnslog.cn",
      value: cfgField(values, draft, "cfg-cb-domain", cfg.callbackDomain),
      changeEvent: "edit-cb-domain",
    })
  );
  out.push(
    ui.input("cfg-cb-api", {
      label: "回连查询接口（含 {domain} 占位）",
      placeholder: "例如 http://api.dnslog.cn/getrecords.php?domain={domain}",
      value: cfgField(values, draft, "cfg-cb-api", cfg.callbackApi),
      changeEvent: "edit-cb-api",
    })
  );
  out.push(
    ui.input("cfg-payload", {
      label: "Shiro payload（Base64，内含上方回连域名，如 ysoserial URLDNS）",
      placeholder: "Base64 payload",
      value: cfgField(values, draft, "cfg-payload", cfg.payloadB64),
      multiline: 3,
      mono: true,
      changeEvent: "edit-payload",
    })
  );
}

function appendScope(out, cfg, values, draft) {
  out.push(ui.heading("授权与网络", 3));
  out.push(
    ui.text("授权主机留空或填 * 表示不限；支持 a.com、*.b.com 形式。", { muted: true, size: "sm" })
  );
  out.push(
    ui.input("cfg-hosts", {
      label: "授权主机（逗号 / 空格分隔）",
      placeholder: "留空=不限，例如 a.com, *.b.com",
      value: cfgField(values, draft, "cfg-hosts", cfg.allowedHosts.join(", ")),
      changeEvent: "edit-hosts",
    })
  );
  out.push(
    ui.row(
      [
        ui.numberInput("cfg-timeout", {
          label: "单次探测超时 (ms)",
          value: Number(cfgField(values, draft, "cfg-timeout", String(cfg.timeoutMs))) || 6000,
          min: 500,
          max: 60000,
          step: 500,
          width: 170,
          event: "edit-timeout",
        }),
        ui.select("cfg-proxy", PROXY_OPTIONS, {
          label: "探测代理路由",
          value: cfg.proxyMode,
          event: "cfg-proxy",
        }),
      ],
      { gap: 12, wrap: true, align: "end" }
    )
  );
}

function appendAi(pane, cfg, totalFindings) {
  const ready = aiReady();
  if (!ready) {
    pane.push(
      ui.alert(
        "尚未配置 AI。请前往「设置 → AI」填写 Endpoint 与 API Key 后，再回到这里选择复核模型。",
        { title: "AI 未配置", tone: "warning" }
      )
    );
  }
  pane.push(
    ui.text(
      "AI 复核复用全局「设置 → AI」凭据，不单独保存 Key；按证据包以 JSON 模式输出「确认 / 待复核 / 误报」与修复建议。",
      { muted: true, size: "sm" }
    )
  );
  const modelValue = cfg.aiModel || "";
  pane.push(
    ui.select("ai_model", aiModelOptions(), {
      label: "AI 复核模型",
      value: modelValue,
      event: "ai-model",
    })
  );
  pane.push(
    ui.select("ai_reasoning", aiReasoningOptions(modelValue), {
      label: "思考强度",
      value: cfg.aiReasoning || "",
      event: "ai-reasoning",
    })
  );
  pane.push(
    ui.switch("ai_auto", "检测完成后自动 AI 复核", {
      checked: cfg.aiAutoReview === true,
      event: "ai_auto_toggle",
    })
  );
  pane.push(
    ui.row(
      [
        ui.badge(ready ? "AI 就绪" : "AI 未配置", ready ? "success" : "warning"),
        ui.text(modelValue ? "当前模型：" + modelValue : "当前模型：跟随全局默认", {
          muted: true,
          size: "sm",
        }),
      ],
      { gap: 8, align: "center", wrap: true }
    )
  );
  pane.push(
    ui.row(
      [
        ui.button("ai-review-all", "复核全部发现", {
          variant: "outline",
          icon: "sparkle",
          disabled: !ready || !totalFindings,
          tooltip: ready ? "对库中全部发现执行 AI 复核" : "请先前往「设置 → AI」配置模型",
        }),
      ],
      { gap: 8 }
    )
  );
}

function settingsPane(cfg, values, view, totalFindings) {
  const cat = validCfgCat(view.cfgCat);
  const draft = view.draft || {};

  const pane = cat === "ai" ? [] : cfgTechDetectors(cat, cfg);
  if (cat === "shiro") {
    if (pane.length) pane.push(ui.divider());
    appendShiroFastkey(pane, cfg, values, draft);
    pane.push(ui.divider());
    appendShiroCallback(pane, cfg, values, draft);
  } else if (cat === "struts") {
    pane.push(
      ui.text(
        "无害自证模式：注入的 OGNL 不执行命令，只把随机 nonce 写入响应头 X-Fs-Token，回显一致才判定命中。",
        { muted: true, size: "sm" }
      )
    );
  } else if (cat === "ai") {
    appendAi(pane, cfg, totalFindings);
  } else {
    if (pane.length) pane.push(ui.divider());
    appendScope(pane, cfg, values, draft);
  }

  const footer = [];
  if (cat === "ai") {
    footer.push(ui.text("AI 选项修改后立即生效", { muted: true, size: "sm" }));
  } else {
    footer.push(ui.button("save-config", "保存配置", { variant: "primary", icon: "save" }));
    if (Object.keys(draft).length) {
      footer.push(
        ui.button("cfg-reset", "还原", { variant: "ghost", icon: "close", tooltip: "放弃尚未保存的修改" })
      );
    }
  }
  footer.push(ui.spacer());
  footer.push(
    ui.button("selftest", "自检", {
      variant: "ghost",
      icon: "shield",
      tooltip: "校验 AES 向量、密钥字典与各检测器适用判断",
    })
  );

  const formCol = ui.col(
    [ui.heading(cfgCatLabel(cat), 2)].concat(pane).concat([ui.divider(), ui.row(footer, { gap: 8, align: "center", wrap: true })]),
    { gap: 10, padding: 8, align: "stretch" }
  );

  return [ui.split(cfgNav(cat), [formCol], { id: "cfg_split", size: 190, min: 150, max: 260 })];
}

/* ---------------- 详情抽屉内容构造 ---------------- */

function buildDrawerContent(selected, review, aiOn) {
  if (!selected) {
    return { title: "", subtitle: undefined, body: [], footer: undefined };
  }
  const f = selected;
  const rvm = verdictMeta(review ? review.verdict : "");
  const metaLine = [
    f.detectorName || f.detector,
    stampText(f.createdAt),
    f.historyId !== null && f.historyId !== undefined ? "History #" + f.historyId : "",
  ]
    .filter(Boolean)
    .join(" · ");

  const kvItems = [
    {
      key: "结论",
      value: ui.flow(
        [
          ui.badge(SEV_LABEL[f.severity] || f.severity, SEV_TONE[f.severity] || "neutral"),
          ui.badge(f.confidence === "confirmed" ? "已确认" : "疑似", f.confidence === "confirmed" ? "success" : "info"),
          ui.badge(f.detectorName || f.detector || "未知检测器", "default"),
        ],
        { gap: 6 }
      ),
    },
    {
      key: "AI 判词",
      value: review
        ? ui.flow(
            [
              ui.badge(rvm.label, rvm.tone),
              review.model ? ui.text(review.model, { muted: true, size: "sm" }) : null,
            ].filter(Boolean),
            { gap: 6 }
          )
        : ui.badge("未复核", "neutral"),
    },
    {
      key: "目标",
      value: ui.text(f.method + " " + f.url, { mono: true, copyable: true }),
    },
    {
      key: "发现时间",
      value:
        f.historyId !== null && f.historyId !== undefined
          ? ui.row(
              [
                ui.text(stampText(f.createdAt)),
                ui.link("History #" + f.historyId, {
                  icon: "history",
                  event: "open-history-sel",
                  payload: { id: f.historyId, url: f.url, method: f.method },
                }),
              ],
              { gap: 8, align: "center", wrap: true }
            )
          : stampText(f.createdAt),
    },
  ];

  const body = [ui.kv(kvItems), ui.divider()];

  if (f.detail) {
    body.push(ui.heading("检测说明", 3));
    body.push(ui.text(f.detail));
  }
  if (f.evidence) {
    body.push(ui.code(f.evidence, { title: "命中证据", language: "text", copyable: true, maxHeight: 200 }));
  }

  const rawReqText = rawRequestOf(f);
  if (rawReqText) {
    body.push(
      ui.httpView(
        { raw: rawReqText, method: f.method, url: f.url },
        { title: "原始请求报文", mode: "raw", maxHeight: 220, context: requestContextOf(f) }
      )
    );
  }

  body.push(ui.divider());
  if (review) {
    body.push(
      ui.row(
        [
          ui.icon("sparkle", { tone: "accent" }),
          ui.heading("AI 复核", 3),
          ui.badge(rvm.label, rvm.tone),
          ui.spacer(),
          ui.text(stampText(review.createdAt), { muted: true, size: "sm" }),
        ],
        { gap: 6, align: "center", wrap: true }
      )
    );
    body.push(
      ui.kv(
        [
          { key: "风险", value: review.risk || "—" },
          { key: "依据", value: review.reason || "—" },
          review.fix ? { key: "修复建议", value: review.fix } : null,
        ].filter(Boolean)
      )
    );
  } else {
    body.push(
      ui.text(
        aiOn
          ? "尚未 AI 复核 —— 点击下方「AI 复核」让模型判读该证据。"
          : "尚未配置 AI：前往「设置 → AI」配置模型后即可复核该发现。",
        { muted: true, size: "sm" }
      )
    );
  }

  const footer = ui.row(
    [
      ui.button("ai-review-sel", review ? "重新复核" : "AI 复核", {
        variant: "primary",
        icon: "sparkle",
        tooltip: aiOn ? "用 AI 复核这条发现（JSON 模式）" : "尚未配置 AI（设置 → AI）",
        disabled: !aiOn,
        payload: f.id,
      }),
      ui.button("rescan-sel", "复测", {
        variant: "outline",
        icon: "refresh",
        tooltip: "按原报文重跑该检测项",
        payload: f.id,
      }),
      ui.button("repeater-sel", "Repeater", {
        variant: "outline",
        icon: "send",
        tooltip: "把原始报文发送到 Repeater 标签页",
        payload: f.id,
      }),
      ui.spacer(),
      ui.button("del", "删除", {
        variant: "ghost",
        icon: "trash",
        tooltip: "删除这条发现",
        confirm: "删除该条发现？",
        payload: f.id,
      }),
    ],
    { gap: 6, wrap: true }
  );

  return {
    title: f.title,
    subtitle: metaLine || undefined,
    body: body,
    footer: footer,
  };
}

/* ---------------- 页面主渲染 ---------------- */

export function render(ctx) {
  const values = (ctx && ctx.values) || {};
  const view = readUiState();
  const cfg = readConfig();
  const aiOn = aiReady();

  const tab = validTab(typeof values["tab"] === "string" ? values["tab"] : view.tab);
  const filter = validFilter(typeof values["filter"] === "string" ? values["filter"] : view.filter);
  const qText = typeof values["q"] === "string" ? values["q"] : view.q;
  const q = String(qText || "").trim();

  const totalFindings = countFindings();
  const isFiltered = filter !== "all" || Boolean(q);

  // 仅在「发现」Tab 查询当前页数据与对应 AI 复核结果，配置页零多余查库
  let pageData = {
    total: 0,
    page: 1,
    pageCount: 1,
    items: [],
    bySeverity: { critical: 0, high: 0, medium: 0, low: 0, info: 0 },
  };
  let reviews = {};
  let selected = null;
  let selectedReview = null;

  if (tab === TAB_FINDINGS) {
    if (totalFindings > 0) {
      pageData = queryFindingsPage({
        filter: filter,
        q: q,
        page: values["finding-page"],
        pageSize: FINDING_PAGE_SIZE,
      });
    }
    const selectedId = String(values["finding-sel"] || "");
    if (selectedId) {
      for (let i = 0; i < pageData.items.length; i++) {
        if (String(pageData.items[i].id) === selectedId) {
          selected = pageData.items[i];
          break;
        }
      }
      if (!selected) selected = getFinding(Number(selectedId));
    }
    const reviewIds = pageData.items.map(function (f) {
      return f.id;
    });
    if (selected) reviewIds.push(selected.id);
    reviews = listAiReviewsForIds(reviewIds);
    selectedReview = selected ? reviews[String(selected.id)] || getAiReview(selected.id) : null;
  }

  // 进行中的后台任务计数
  const tasks = (ctx && ctx.tasks) || [];
  let activeTasks = 0;
  for (let i = 0; i < tasks.length; i++) {
    const tk = tasks[i];
    if (!tk) continue;
    if (tk.name !== TASK_SCAN && tk.name !== TASK_SELFTEST && tk.name !== TASK_AI) continue;
    const st = String(tk.status || "").toLowerCase();
    if (st !== "done" && st !== "error" && st !== "cancelled") activeTasks++;
  }

  const moreItems = [
    { id: "ai-review-all", label: "AI 批量复核全部", icon: "sparkle" },
  ];
  if (isFiltered && pageData.total > 0) {
    moreItems.push({ id: "export-filtered", label: "导出当前筛选结果", icon: "save" });
  }
  moreItems.push({ id: "selftest", label: "运行插件自检", icon: "shield" });
  moreItems.push({ id: "open-clear-dialog", label: "清空全部发现", icon: "trash", danger: true, separator: true });

  const findingsToolbar = ui.row(
    [
      ui.segmented(
        "filter",
        FILTERS.map(function (f) {
          return { value: f.value, label: f.label };
        }),
        { value: filter, event: "filter", stateKey: "filter" }
      ),
      ui.input("q", {
        placeholder: "搜索标题 / 目标 / 证据…",
        value: qText,
        changeEvent: "q",
        submitEvent: "q",
        stateKey: "q",
      }),
      ui.spacer(),
      ui.button("export", "导出报告", {
        variant: "outline",
        icon: "save",
        tooltip: "导出 Markdown + JSON 报告到工作区（.floatsuite/reports/vuln-scan/）",
        disabled: !totalFindings,
      }),
      ui.dropdown("more_actions", "更多", moreItems, {
        variant: "outline",
        icon: "more",
        tooltip: "批量 AI 复核、自检与清空操作",
      }),
    ],
    { gap: 8, align: "center", wrap: true }
  );

  const findingsPane = [findingsToolbar];
  if (activeTasks > 0) {
    findingsPane.push(ui.taskList({ title: "进行中的任务", showFinished: false, maxItems: 3 }));
  }

  if (totalFindings === 0) {
    const enabledBadges = detectorMetaList()
      .filter(function (m) {
        return detectorEnabled(cfg, m.id);
      })
      .map(function (m) {
        return ui.badge(m.name, "neutral");
      });
    findingsPane.push(
      ui.col(
        [
          ui.empty(
            "暂无漏洞发现",
            "在 History / Proxy / Repeater 任意报文上右键 →「漏洞检测：针对此报文」发起主动探测"
          ),
          enabledBadges.length
            ? ui.row([ui.text("已启用检测器：", { muted: true, size: "sm" }), ui.flow(enabledBadges, { gap: 6 })], {
                gap: 8,
                align: "center",
                wrap: true,
              })
            : null,
          ui.row(
            [
              ui.button("goto-settings", "配置检测器与授权范围", {
                variant: "outline",
                icon: "settings",
              }),
            ],
            { gap: 8 }
          ),
        ].filter(Boolean),
        { gap: 10, padding: 12, align: "center" }
      )
    );
  } else {
    if (pageData.total > 0) {
      findingsPane.push(
        ui.row(
          [
            ui.text(
              "共 " +
                pageData.total +
                " 条" +
                (pageData.pageCount > 1 ? " · 第 " + pageData.page + "/" + pageData.pageCount + " 页" : ""),
              { muted: true, size: "sm" }
            ),
            ui.spacer(),
            pageData.pageCount > 1
              ? ui.pagination("finding-page", pageData.page, pageData.pageCount, {
                  event: "finding-page",
                  siblings: 1,
                })
              : null,
          ].filter(Boolean),
          { gap: 8, align: "center", wrap: true }
        )
      );

      const dist = pageData.bySeverity;
      findingsPane.push(
        ui.collapse(
          "sev_dist",
          "等级分布",
          [
            ui.barChart(
              ["critical", "high", "medium", "low", "info"]
                .filter(function (k) {
                  return dist[k] > 0;
                })
                .map(function (k) {
                  return {
                    label: SEV_LABEL[k],
                    value: dist[k],
                    display: String(dist[k]),
                    tone: k === "critical" || k === "high" ? "danger" : k === "medium" ? "warning" : "accent",
                    event: "filter-sev",
                    payload: k,
                  };
                }),
              { showValues: true }
            ),
          ],
          { subtitle: "点击柱条按等级筛选", defaultOpen: false }
        )
      );
    }

    const rows = pageData.items.map(function (f) {
      const rv = reviews[String(f.id)] || null;
      const vm = verdictMeta(rv ? rv.verdict : "");
      return {
        id: String(f.id),
        cells: {
          severity: ui.badge(SEV_LABEL[f.severity] || f.severity, SEV_TONE[f.severity] || "neutral"),
          title: f.title,
          target: f.method + " " + f.url,
          ai: rv ? ui.badge(vm.label, vm.tone) : ui.text("—", { muted: true }),
          time: stampText(f.createdAt),
        },
        context: requestContextOf(f),
        contextMenu: [
          { id: "ai-review-sel", label: "AI 复核", icon: "sparkle", payload: f.id },
          { id: "repeater-sel", label: "在 Repeater 打开", icon: "send", payload: f.id },
          { id: "rescan", label: "按原报文复测", icon: "refresh", payload: f.id },
          { id: "del", label: "删除发现", icon: "trash", danger: true, separator: true, payload: f.id },
        ],
        actions: [
          {
            id: "rescan",
            label: "复测",
            icon: "refresh",
            variant: "ghost",
            tooltip: "按原报文重跑该检测项",
            payload: f.id,
          },
          {
            id: "del",
            label: "删除",
            icon: "trash",
            variant: "ghost",
            tooltip: "删除这条发现",
            payload: f.id,
            confirm: "删除该条发现？",
          },
        ],
      };
    });

    // 固定列宽总和 68 + 240 + 82 + 76 + 144 = 610px <= 900px，target(URL) 自适应全宽，不设 maxHeight 防列漂移
    findingsPane.push(
      ui.table(
        [
          { key: "severity", title: "等级", width: 68, noWrap: true, sortable: true },
          { key: "title", title: "发现", width: 240, sortable: true },
          { key: "target", title: "目标", mono: true },
          { key: "ai", title: "AI 复核", width: 82, noWrap: true },
          { key: "time", title: "时间", width: 76, mono: true, align: "end", noWrap: true },
          { key: "actions", title: "操作", width: 144, align: "end", noWrap: true },
        ],
        rows,
        {
          id: "findings_table",
          compact: true,
          emptyText: q ? "没有匹配「" + q + "」的发现" : "当前筛选下没有发现",
          selectedId: selected ? String(selected.id) : undefined,
          selectEvent: "select-finding",
        }
      )
    );
  }

  const drawerContent = buildDrawerContent(selected, selectedReview, aiOn);
  const confirmClearOpen = values["confirm-clear-open"] === true;

  const body = [
    ui.tabs(
      "tab",
      [
        {
          id: TAB_FINDINGS,
          label: "发现",
          badge: totalFindings ? String(totalFindings) : undefined,
          children: typeof ui.scroll === "function" ? [ui.scroll(findingsPane)] : findingsPane,
        },
        {
          id: TAB_SETTINGS,
          label: "配置",
          children: settingsPane(cfg, values, view, totalFindings),
        },
      ],
      { active: tab, event: "tab" }
    ),
    // 常驻顶层非模态侧滑抽屉：固定 id，belowTabs 动态避让顶部 Tab，不遮黑主表
    ui.drawer("finding-drawer", {
      title: drawerContent.title,
      subtitle: drawerContent.subtitle,
      open: Boolean(selected),
      side: "right",
      size: 420,
      mask: false,
      attach: "edge",
      belowTabs: true,
      closeEvent: "clear-sel",
      body: drawerContent.body,
      footer: drawerContent.footer,
    }),
    // 常驻顶层清空确认弹窗：固定 id，响应 closeEvent（含 page_leave）
    ui.dialog("confirm-clear-dialog", {
      title: "清空全部发现记录",
      subtitle: "该操作不可撤销",
      open: confirmClearOpen,
      width: 440,
      closeEvent: "close-clear-dialog",
      body: [
        ui.text("将删除当前工作区中全部 " + totalFindings + " 条漏洞发现及其 AI 复核记录，确定继续吗？"),
      ],
      footer: [
        ui.button("close-clear-dialog", "取消", { variant: "outline" }),
        ui.button("clear", "确认清空", { variant: "danger", icon: "trash" }),
      ],
    }),
  ];

  const info = (ctx && ctx.plugin) || null;
  return ui.page({
    subtitle: "v" + ((info && info.version) || PLUGIN_VERSION) + " · 右键任意报文 → 漏洞检测",
    layout: "full",
    body: body,
  });
}

export function onSearch(query, ctx) {
  const q = String(query || "").trim();
  if (!q) return [];
  const limit = Math.max(1, Math.min(Number((ctx && ctx.limit) || 20), 50));
  return searchFindings(q, limit).map(function (f) {
    return {
      title: "[" + (SEV_LABEL[f.severity] || f.severity) + "] " + f.title,
      subtitle: (f.detectorName || f.detector) + " · " + f.method + " " + f.url,
      snippet: String(f.detail || "").slice(0, 160),
      eventId: "focus-finding",
      payload: { id: f.id },
    };
  });
}
