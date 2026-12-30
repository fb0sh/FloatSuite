// plugin: framework-fingerprint.plugin
// 架构（事件驱动 · 被动与主动分离）：
//   package.json（清单/拦截范围/右键菜单）
//   index.js（钩子编排 + 页面）
//   lib/target.js（Asset/Service/Application 三级 ID 与目标校验） lib/store.js（SQLite 持久层 + 跨池缓存纪元）
//   lib/signals.js（响应解析/脱敏/信号匹配/二进制跳过）          lib/fingerprint.js（被动指纹 + 置信度聚合 + 状态）
//   lib/rules.js（rules.json 规则编译 + 统一被动规则 IR）        lib/scope.js（授权范围与预算策略闸门）
//   lib/bus.js（Event Bus）                                     lib/pipeline.js（被动事件流水线）
//   lib/scheduler.js（任务调度/去重/预算/生命周期）              lib/engine.js（主动验证 + POC 执行）
//   lib/diff.js（三段式差分/回显探测判定原语）                   rules.json（Shiro/Struts2 主动验证 + POC 规则表）
//   lib/fingerdb.js（finger-important.json 加载/编译）           lib/favicon.js（主动 favicon hash 识别）
//   lib/browser.js（Moli 无头动态渲染补指纹）                    lib/ai-review.js（AI 研判）
//   lib/report.js（工作区 Markdown + JSON 报告导出）

import { appPrefix, errText, idsOf, keyOf, normalizeTarget, parseTarget } from "./lib/target.js";
import { findFramework, hasTech, loadRules } from "./lib/rules.js";
import { checkScope, loadScope, parseHostList, resetScope, saveScope } from "./lib/scope.js";
import { applyActiveResult, verdictOf } from "./lib/fingerprint.js";
import { probeFavicon } from "./lib/favicon.js";
import { applyRenderedHits, browserReady, renderPassiveScan } from "./lib/browser.js";
import { portOpen, runActiveRules, runPoc } from "./lib/engine.js";
import {
  handlePassive,
  publishFinding,
  publishTaskFailed,
  publishVerificationCompleted,
} from "./lib/pipeline.js";
import {
  TASK_POC,
  TASK_PROBE,
  TASK_VERIFY,
  budgetFor,
  claimTask,
  finishTask,
  planForFingerprint,
  recordCheck,
  spawnPlan,
  taskKeyProbe,
  taskKeyVerify,
} from "./lib/scheduler.js";
import {
  addEvidence,
  addFinding,
  allFingerprints,
  clearAll,
  deleteApp,
  ensureApp,
  findingCountByApp,
  getApp,
  getCacheEpoch,
  getFingerprint,
  getFingerprints,
  getService,
  hasFinding,
  listAiReviews,
  listAppParams,
  listApps,
  listEvidence,
  listFindings,
  markServiceProbe,
  saveAiReview,
  searchApps,
  searchAppsByTech,
  searchAppsByTechQuery,
  searchFindings,
  setAppState,
  syncAppState,
  touchAsset,
  writeFingerprint,
} from "./lib/store.js";
import { aiReady, readAiConfig, reviewApp, verdictMeta, writeAiConfig } from "./lib/ai-review.js";
import { exportReport } from "./lib/report.js";

const ui = floatsuite.ui;
const PLUGIN_NAME = "框架主动识别";
const TASK_AI = "fp-ai";
const TASK_BATCH = "fp-batch";
const BATCH_MAX = 200;

const TRACE_MAX = 80;
const TRACE_CHARS = 8000;
const MAX_APPS = 200;
const MAX_FPS_FETCH = 2000;
const PROBE_COOLDOWN_MS = 10 * 60 * 1000;
const UI_FILE = "ui.json";

const FILTERS = [
  { value: "all", label: "全部" },
  { value: "finding", label: "漏洞" },
  { value: "confirmed", label: "已确认" },
  { value: "suspected", label: "疑似" },
  { value: "unknown", label: "未识别" },
];

// 预热：模块加载时就把 rules.json + 指纹库编译进本 VM 缓存，避免首次解析落在 onResponse 200ms 预算内
try {
  loadRules();
} catch (e) {}

/* ---------------- 小工具 ---------------- */

function uiRefresh() {
  try {
    if (ui && typeof ui.refresh === "function") ui.refresh();
  } catch (e) {}
}

function aiSafe(fn, fallback) {
  try {
    const r = fn();
    return r === undefined || r === null ? fallback : r;
  } catch (e) {
    return fallback;
  }
}

function notify(message, tone, title) {
  const t = String(tone || "info").toLowerCase();
  const safeTone = ["success", "warning", "danger", "accent", "info", "neutral", "default"].indexOf(t) >= 0 ? t : "info";
  return {
    notice: {
      title: title || PLUGIN_NAME,
      message: String(message == null ? "" : message),
      tone: safeTone,
      countUnread: false,
    },
  };
}

function validFilter(v) {
  for (const f of FILTERS) if (f.value === v) return v;
  return "all";
}

function validTab(v) {
  const s = String(v || "");
  if (s === "fingerdb" || s === "ai" || s === "config") return s;
  return "apps";
}

function clampPage(v, pages) {
  const n = Math.floor(Number(v));
  const total = Math.max(1, Math.floor(Number(pages) || 1));
  if (!Number.isFinite(n) || n < 1) return 1;
  return Math.min(n, total);
}

function pageOfPayload(p, pages) {
  const n = p && typeof p === "object" ? Number(p.page !== undefined ? p.page : p.value) : Number(p);
  return clampPage(Number.isFinite(n) ? n : 1, pages);
}

function kindLabelOf(kind) {
  for (const f of FILTERS) if (f.value === kind) return f.label;
  return "";
}

function sourceLabelOf(source) {
  const s = String(source || "").toLowerCase();
  if (s === "browser") return "渲染";
  if (s === "active") return "主动";
  if (s === "passive") return "被动";
  return s || "—";
}

function stateLabelOf(state) {
  const s = String(state || "").toLowerCase();
  if (s === "pending") return "识别中…";
  if (s === "confirmed") return "已确认";
  if (s === "suspected") return "疑似";
  return "未识别";
}

function readUiState() {
  try {
    const s = floatsuite.data.readJson(UI_FILE, null);
    if (s && typeof s === "object") {
      return {
        filter: validFilter(String(s.filter || "all")),
        q: String(s.q || "").slice(0, 60),
        tab: validTab(s.tab),
        fdbq: String(s.fdbq || "").slice(0, 60),
        batchText: String(s.batchText || "").slice(0, 20000),
      };
    }
  } catch (e) {}
  return { filter: "all", q: "", tab: "apps", fdbq: "", batchText: "" };
}

function patchUiState(patch) {
  try {
    const cur = readUiState();
    floatsuite.data.writeJson(UI_FILE, Object.assign(cur, patch || {}));
  } catch (e) {}
}

/* ---------------- 任务执行环境 ---------------- */

function makeRun(task) {
  const lines = [];
  let lastAt = 0;
  let rateMs = 0;
  return {
    task: task,
    log(msg) {
      const text = String(msg == null ? "" : msg).slice(0, 400);
      if (lines.length < TRACE_MAX) lines.push(text);
      let ok = false;
      try {
        if (task && typeof task.log === "function") {
          task.log(text);
          ok = true;
        }
      } catch (e) {}
      if (!ok) {
        try {
          floatsuite.log.info("[framework-fingerprint] " + text);
        } catch (e2) {}
      }
    },
    progress(done, total, msg, opts) {
      if (!task || typeof task.progress !== "function") return;
      const m = msg == null ? "" : String(msg);
      try {
        if (opts && opts.force) task.progress(done, total, m, { force: true });
        else task.progress(done, total, m);
      } catch (e) {}
    },
    cancelled() {
      try {
        return !!(task && typeof task.isCancelled === "function" && task.isCancelled());
      } catch (e) {
        return false;
      }
    },
    trace() {
      return lines.join("\n").slice(0, TRACE_CHARS);
    },
    setRate(ms) {
      rateMs = Math.max(0, Number(ms) || 0);
    },
    throttle() {
      if (!rateMs) return;
      const now = Date.now();
      if (lastAt) {
        const gap = now - lastAt;
        if (gap < rateMs) {
          try {
            floatsuite.sleep(rateMs - gap);
          } catch (e) {}
        }
      }
      lastAt = Date.now();
    },
  };
}

function targetForTask(payload, ids) {
  const t = normalizeTarget({
    scheme: payload.scheme,
    host: payload.host,
    port: payload.port,
    triggeredBy: payload.triggeredBy,
  });
  if (!t) return null;
  t.appId = ids.appId;
  t.prefix = payload.prefix || ids.prefix || "";
  if (t.prefix) t.base = ids.base + t.prefix;
  let paths = Array.isArray(payload.paths) ? payload.paths.map(String) : null;
  if (!paths || !paths.length) {
    const app = getApp(ids.appId);
    paths = app && Array.isArray(app.paths) ? app.paths : [];
  }
  t.appPaths = paths.filter((p) => !!p);
  return t;
}

/* ---------------- 结果回写 ---------------- */

function applyVerifyResult(appId, fw, res, source) {
  const now = Date.now();
  const prev = getFingerprint(appId, fw.id);
  const checkId = res.checkId || "verify:" + fw.id;

  if (res.skipped) {
    recordCheck(appId, checkId, "verify", "skipped", res.detail || "无主动验证规则", 0);
    return null;
  }

  const applied = applyActiveResult(
    prev ? Object.assign({ appId: appId }, prev) : null,
    fw,
    {
      hit: !!res.hit,
      checkId: checkId,
      confidence: res.confidence || 90,
      detail: res.detail || "",
      source: source || "active",
    },
    now
  );

  const fp = applied.fp;
  if (fp) {
    fp.appId = appId;
    fp.techId = fw.id;
    fp.techName = fw.name;
    writeFingerprint(fp);
  }
  if (res.hit) {
    addEvidence(appId, fw.id, source || "active", checkId, res.detail || "主动验证命中", res.confidence || 90);
  }
  const status = res.hit ? "hit" : res.reached === false ? "failed" : "negative";
  recordCheck(appId, checkId, "verify", status, res.detail || "", res.requests || 1);
  publishVerificationCompleted(appId, fw.id, !!res.hit, res.detail || "", source || "active", res.confidence || 0);
  return fp;
}

/* ---------------- 任务一：站点识别 ---------------- */

function verifyFingerDbTech(fw, t, run, rules, b) {
  const fr = probeFavicon(t, run, rules.probeDefaults, b);
  if (!fr || fr.skipped) {
    return { hit: false, skipped: true, requests: 0, checkId: "favicon:" + fw.id, detail: (fr && fr.detail) || "favicon 指纹不可用" };
  }
  const cms = Array.isArray(fr.cms) ? fr.cms : [];
  const hash = fr.hash || "";
  const mine = cms.filter((c) => c && c.techId === fw.id)[0] || null;
  if (mine) {
    return {
      hit: true,
      reached: true,
      requests: 1,
      checkId: "favicon:" + hash,
      confidence: mine.important ? 92 : 68,
      detail: "favicon hash " + hash + " → " + mine.name,
    };
  }
  const reached = fr.reached !== false;
  return {
    hit: false,
    reached: reached,
    requests: reached ? 1 : 0,
    checkId: "favicon:" + hash,
    detail: fr.hit && cms.length ? "favicon 命中其他指纹：" + cms.map((c) => c.name).join(" / ") : fr.detail || "favicon 未命中该指纹",
  };
}

async function handleProbeTask(payload, task) {
  const prefix = payload.prefix || "";
  const probePath = payload.path || (prefix ? prefix + "/" : "/");
  const ids = idsOf({ scheme: payload.scheme, host: payload.host, port: payload.port, path: probePath });
  if (!ids) return { error: "无效目标" };

  const key = taskKeyProbe(ids.serviceId);
  const claim = claimTask(key, TASK_PROBE, ids.appId, "");
  const run = makeRun(task);
  const scope = loadScope({ fresh: true });
  const rules = loadRules();
  run.setRate(scope.rateLimitMs);
  run.log("开始识别 " + ids.base + (ids.prefix || "") + (payload.triggeredBy ? "（" + payload.triggeredBy + "）" : ""));

  const gate = checkScope(scope, ids.host);
  if (!gate.allowed || !scope.activeEnabled) {
    const reason = !gate.allowed ? gate.reason : "未开启「授权主动验证」";
    run.log("已阻止：" + reason);
    recordCheck(ids.appId, "probe:" + ids.serviceId, "verify", "blocked", reason, 0);
    finishTask(key, TASK_PROBE, ids.appId, "", "cancelled", claim.attempts, reason);
    return { blocked: true, reason: reason };
  }

  // 主动探测（手动输入 / 批量识别 / 右键菜单）同样需要登记 Asset/Service/App，
  // 否则未经过代理的目标识别完不会出现在应用表中。
  const now = Date.now();
  touchAsset(ids, now);
  const ensured = ensureApp(ids, ids.prefix ? ids.prefix + "/" : "/", now);
  if (ensured && ensured.created) {
    setAppState(ids.appId, "pending");
    uiRefresh();
  }

  const t = targetForTask(payload, ids);
  if (!t) {
    syncAppState(ids.appId);
    finishTask(key, TASK_PROBE, ids.appId, "", "failed", claim.attempts, "无效目标");
    return { error: "无效目标" };
  }

  const open = portOpen(t);
  markServiceProbe(ids, open, Date.now());
  run.log("端口 " + ids.port + (open ? " 开放" : " 未探测到开放"));

  const budget = budgetFor({ appId: ids.appId }, scope);
  const perRule = Math.max(1, Number(scope.maxRequestsPerRule) || 6);
  const pool = { remaining: Math.min(budget.remaining, Math.max(perRule * 3, Number(scope.maxRequestsPerApp) || 24)) };
  if (pool.remaining <= 0) {
    syncAppState(ids.appId);
    finishTask(key, TASK_PROBE, ids.appId, "", "cancelled", claim.attempts, "预算用尽");
    return { blocked: true, reason: "本应用请求预算已用尽", appId: ids.appId };
  }
  run.log("识别预算：" + pool.remaining + " 次请求（单规则上限 " + perRule + "）");

  const list = rules.activeFrameworks || (rules.frameworks || []).filter((fw) => fw && fw.enabled !== false && fw.active && fw.active.length);
  let reached = false;
  const hits = [];
  const softHits = [];

  if (pool.remaining > 0 && !run.cancelled()) {
    let fr = null;
    try {
      fr = probeFavicon(t, run, rules.probeDefaults, pool);
    } catch (e) {
      fr = null;
      run.log("favicon 探测异常：" + errText(e));
    }
    if (fr && fr.reached) reached = true;
    if (fr && fr.skipped) {
      run.log("  favicon 跳过：" + (fr.detail || ""));
    } else if (fr && fr.hit && Array.isArray(fr.cms)) {
      for (const c of fr.cms) {
        if (!c || !c.techId) continue;
        const fw = findFramework(rules, c.techId);
        if (!fw) continue;
        const hash = fr.hash || "";
        const fp = applyVerifyResult(
          ids.appId,
          fw,
          {
            hit: true,
            checkId: "favicon:" + hash,
            confidence: c.important ? 92 : 68,
            detail: "favicon hash " + hash + " → " + fw.name,
            requests: 1,
          },
          "active"
        );
        const confirmed = !!(fp && fp.status === "confirmed");
        if (confirmed) hits.push(fw.name);
        else softHits.push(fw.name);
        run.log("  favicon " + (confirmed ? "命中 " : "疑似 ") + fw.name + "（hash " + hash + "）");
      }
    }
  }

  for (let i = 0; i < list.length; i++) {
    if (run.cancelled()) break;
    if (pool.remaining <= 0) {
      run.log("预算用尽，停止识别（已跳过 " + (list.length - i) + " 个框架）");
      break;
    }
    const fw = list[i];
    run.progress(i, list.length, "探测 " + fw.name + " …");
    const cap = Math.min(pool.remaining, perRule * 3);
    const fwBudget = { remaining: cap, perRule: perRule };
    const res = runActiveRules(fw, t, run, fw.probe || rules.probeDefaults, fwBudget, "verify") || {};
    pool.remaining = Math.max(0, pool.remaining - (cap - fwBudget.remaining));
    if (res.reached) reached = true;
    if (res.skipped) continue;
    if (res.hit) {
      const fp = applyVerifyResult(ids.appId, fw, res, "active");
      const isConfirmed = !!(fp && fp.status === "confirmed");
      if (isConfirmed) hits.push(fw.name);
      else softHits.push(fw.name);
      run.log((isConfirmed ? "命中 " : "疑似 ") + fw.name + "：" + (res.detail || ""));
    } else {
      const status = res.reached === false ? "failed" : "negative";
      recordCheck(ids.appId, res.checkId || "verify:" + fw.id, "verify", status, res.detail || "", res.requests || 1);
    }
  }

  let renderInfo = null;
  if (scope.browserRender !== false && !run.cancelled()) {
    const br = browserReady();
    if (!br.ready) {
      run.log("动态渲染跳过：" + (br.reason || "Moli 未就绪"));
    } else {
      run.log("动态渲染 → " + t.base + "/（Moli " + (br.version || "无头") + "）");
      let rr = null;
      try {
        rr = await renderPassiveScan(t, rules, run);
      } catch (e) {
        rr = { ok: false, detail: "渲染异常：" + errText(e) };
      }
      if (rr && rr.ok) {
        const renderHits = rr.hits || [];
        renderInfo = { hits: renderHits.length, htmlLen: rr.htmlLen || 0, title: rr.title || "" };
        run.log("  " + (rr.detail || ""));
        for (const hit of renderHits) {
          const fw = hit && hit.framework;
          if (!fw) continue;
          let applied = null;
          try {
            applied = applyRenderedHits(ids.appId, hit, Date.now());
          } catch (e) {
            applied = null;
          }
          const fp = applied && applied.fp;
          const isConfirmed = !!(fp && fp.status === "confirmed");
          if (isConfirmed) {
            if (hits.indexOf(fw.name) < 0) hits.push(fw.name);
          } else if (softHits.indexOf(fw.name) < 0) {
            softHits.push(fw.name);
          }
          run.log("  渲染" + (isConfirmed ? "命中 " : "疑似 ") + fw.name + "（置信 " + ((fp && fp.confidence) || 0) + "）");
        }
        try {
          recordCheck(ids.appId, "browser:render", "browser", renderHits.length ? "hit" : "negative", rr.detail || "", 0);
        } catch (e) {}
        if (renderHits.length) reached = true;
      } else if (rr) {
        run.log("  动态渲染未完成：" + (rr.detail || ""));
      }
    }
  }

  if (t.schemeHint) {
    run.log("提示：端口 " + ids.port + " 实际是 " + String(t.schemeHint).toUpperCase() + "，已按 " + t.base + " 识别");
  }
  if (!reached && !hits.length && !softHits.length) {
    run.log(open ? ids.host + ":" + ids.port + " 端口开放但无 HTTP 应答" : ids.host + ":" + ids.port + " 端口不可达");
  }

  syncAppState(ids.appId);
  const cancelled = run.cancelled();
  const state = cancelled ? "cancelled" : "completed";
  finishTask(key, TASK_PROBE, ids.appId, "", state, claim.attempts, cancelled ? "已取消" : "");
  const tail = [];
  if (hits.length) tail.push("命中 " + hits.join(" / "));
  if (softHits.length) tail.push("疑似 " + softHits.join(" / "));
  run.log(ids.base + (ids.prefix || "") + " 识别结束：" + (tail.length ? tail.join("；") : "未识别"));
  run.progress(list.length, list.length, "完成", { force: true });

  if (cancelled) publishTaskFailed(ids.appId, key, TASK_PROBE, "已取消");
  uiRefresh();
  return { appId: ids.appId, reached: reached, hits: hits, suspected: softHits, render: renderInfo, trace: run.trace() };
}

/* ---------------- 任务五：批量识别 ---------------- */

function parseBatchTargets(text) {
  const out = [];
  const seen = Object.create(null);
  const raw = Array.isArray(text) ? text.join("\n") : String(text == null ? "" : text);
  for (const piece of raw.split(/[\n,;]+/)) {
    const item = piece.trim();
    if (!item) continue;
    const key = item.toLowerCase();
    if (seen[key]) continue;
    seen[key] = 1;
    out.push(item);
    if (out.length >= BATCH_MAX) break;
  }
  return out;
}

async function handleBatchTask(pl, task) {
  const targets = parseBatchTargets(pl.targets);
  if (!targets.length) {
    try {
      if (task && typeof task.log === "function") task.log("没有解析到任何目标（每行一个 host / IP:port / URL）");
    } catch (e) {}
    return { error: "no-targets" };
  }
  const scope = loadScope({ fresh: true });
  if (!scope.activeEnabled) {
    try {
      if (task && typeof task.log === "function") task.log("未开启「授权主动验证」，批量识别已跳过（请前往「配置」Tab 开启）");
    } catch (e) {}
    return { blocked: true, reason: "未开启「授权主动验证」" };
  }

  const total = targets.length;
  try {
    if (task && typeof task.log === "function") task.log("批量识别开始：共 " + total + " 个目标（顺序识别，自动去重）");
  } catch (e) {}

  const results = [];
  let hitsCount = 0;
  let softCount = 0;
  let blockedCount = 0;
  let invalidCount = 0;
  let firstFocus = "";

  for (let i = 0; i < total; i++) {
    if (task && typeof task.isCancelled === "function" && task.isCancelled()) {
      try {
        task.log("批量识别已取消，已完成 " + i + "/" + total);
      } catch (e) {}
      break;
    }
    const label = targets[i];
    try {
      if (task && typeof task.progress === "function") task.progress(i, total, "识别 " + label + "（" + (i + 1) + "/" + total + "）");
    } catch (e) {}

    const t = parseTarget(label);
    const ids = t ? idsOf({ scheme: t.scheme, host: t.host, port: t.port, path: t.path || "/" }) : null;
    if (!ids) {
      invalidCount++;
      try {
        task.log("[" + (i + 1) + "/" + total + "] 跳过（无法解析目标）：" + label);
      } catch (e) {}
      continue;
    }
    const gate = checkScope(scope, ids.host);
    if (!gate.allowed) {
      blockedCount++;
      try {
        task.log("[" + (i + 1) + "/" + total + "] 跳过（授权范围外）：" + label + " — " + gate.reason);
      } catch (e) {}
      continue;
    }

    const subTask = {
      log(m) {
        try {
          task.log("[" + (i + 1) + "/" + total + "] " + m);
        } catch (e) {}
      },
      isCancelled() {
        try {
          return !!(task && typeof task.isCancelled === "function" && task.isCancelled());
        } catch (e) {
          return false;
        }
      },
      progress(done, tot, msg) {
        const d = Math.max(0, Number(done) || 0);
        const n = Number(tot) || 0;
        const frac = n > 0 ? Math.min(1, d / n) : 0;
        try {
          task.progress(i + frac, total, label + (msg ? " · " + msg : ""));
        } catch (e) {}
      },
    };

    let out = null;
    try {
      out = await handleProbeTask(
        { scheme: ids.scheme, host: ids.host, port: ids.port, path: ids.path, prefix: ids.prefix, triggeredBy: "batch" },
        subTask
      );
    } catch (e) {
      out = null;
      try {
        task.log("[" + (i + 1) + "/" + total + "] 识别异常：" + errText(e));
      } catch (e2) {}
    }

    if (!out || out.blocked || out.error) {
      blockedCount++;
      if (out && out.reason) {
        try {
          task.log("[" + (i + 1) + "/" + total + "] 未完成：" + out.reason);
        } catch (e) {}
      }
      continue;
    }
    const h = Array.isArray(out.hits) ? out.hits : [];
    const s = Array.isArray(out.suspected) ? out.suspected : [];
    hitsCount += h.length;
    softCount += s.length;
    if (!firstFocus && out.appId && (h.length || s.length)) firstFocus = out.appId;
    results.push({ target: label, appId: out.appId, hits: h, suspected: s });
  }

  const summary =
    "批量识别完成：目标 " + total + " 个 · 命中 " + hitsCount + " 处 · 疑似 " + softCount + " 处" +
    (blockedCount ? " · 跳过/阻止 " + blockedCount + " 个" : "") +
    (invalidCount ? " · 无法解析 " + invalidCount + " 个" : "");
  try {
    if (task && typeof task.log === "function") task.log(summary);
  } catch (e) {}
  try {
    if (task && typeof task.progress === "function") task.progress(total, total, summary, { force: true });
  } catch (e) {}

  try {
    if (floatsuite.notice && typeof floatsuite.notice.push === "function") {
      const box = {
        key: "fp:batch",
        title: "批量识别完成（" + total + " 个目标）",
        message:
          "命中 " + hitsCount + " 处 · 疑似 " + softCount + " 处" +
          (blockedCount + invalidCount ? " · 跳过 " + (blockedCount + invalidCount) + " 个" : ""),
        tone: hitsCount ? "success" : "info",
        durationMs: 9000,
      };
      if (firstFocus) box.onClick = { type: "plugin", event: "focus-app", payload: firstFocus };
      floatsuite.notice.push(box);
    }
  } catch (e) {}

  uiRefresh();
  return {
    total: total,
    hits: hitsCount,
    suspected: softCount,
    blocked: blockedCount,
    invalid: invalidCount,
    results: results,
  };
}

/* ---------------- 任务二：指纹验证 ---------------- */

function handleVerifyTask(payload, task) {
  const prefix = payload.prefix || "";
  const ids = idsOf({ scheme: payload.scheme, host: payload.host, port: payload.port, path: prefix ? prefix + "/" : "/" });
  if (!ids) return { error: "无效目标" };
  const techId = String(payload.techId || "");
  const key = taskKeyVerify(ids.appId, techId);
  const claim = claimTask(key, TASK_VERIFY, ids.appId, techId);
  const run = makeRun(task);
  const scope = loadScope({ fresh: true });
  const rules = loadRules();
  const fw = findFramework(rules, techId);
  run.setRate(scope.rateLimitMs);

  if (!fw) {
    finishTask(key, TASK_VERIFY, ids.appId, techId, "failed", claim.attempts, "未知框架规则：" + techId);
    publishTaskFailed(ids.appId, key, TASK_VERIFY, "未知框架规则");
    return { error: "未知框架规则：" + techId };
  }

  run.log("指纹验证 " + fw.name + " → " + ids.base + (prefix || ""));

  const gate = checkScope(scope, ids.host);
  if (!gate.allowed || !scope.activeEnabled) {
    const reason = !gate.allowed ? gate.reason : "未开启「授权主动验证」";
    run.log("已阻止：" + reason);
    recordCheck(ids.appId, "verify:" + techId, "verify", "blocked", reason, 0);
    finishTask(key, TASK_VERIFY, ids.appId, techId, "cancelled", claim.attempts, reason);
    return { blocked: true, reason: reason };
  }

  const budget = budgetFor({ appId: ids.appId }, scope);
  const perRule = Math.max(1, Number(scope.maxRequestsPerRule) || 6);
  const b = { remaining: Math.min(budget.remaining, perRule * 3), perRule: perRule };
  if (b.remaining <= 0) {
    recordCheck(ids.appId, "verify:" + techId, "verify", "blocked", "本应用请求预算已用尽", 0);
    finishTask(key, TASK_VERIFY, ids.appId, techId, "cancelled", claim.attempts, "预算用尽");
    return { blocked: true, reason: "本应用请求预算已用尽" };
  }

  const t = targetForTask(payload, ids);
  let res = { hit: false, reached: false, requests: 0, detail: "未执行" };
  try {
    res =
      (fw.fromDb === true
        ? verifyFingerDbTech(fw, t, run, rules, b)
        : runActiveRules(fw, t, run, fw.probe || rules.probeDefaults, b, "verify")) || res;
  } catch (e) {
    res = { hit: false, reached: false, requests: 0, detail: "验证异常：" + errText(e) };
    run.log(res.detail);
  }
  const fp = applyVerifyResult(ids.appId, fw, res, "active");
  syncAppState(ids.appId);

  const cancelled = run.cancelled();
  finishTask(key, TASK_VERIFY, ids.appId, techId, cancelled ? "cancelled" : "completed", claim.attempts, cancelled ? "已取消" : "");
  run.log(
    (res.hit ? (fp && fp.status === "confirmed" ? "命中 " : "疑似 ") : "阴性 ") + fw.name + "：" + (res.detail || "")
  );
  run.progress(1, 1, "完成", { force: true });
  uiRefresh();
  return {
    appId: ids.appId,
    techId: techId,
    hit: !!res.hit,
    detail: res.detail || "",
    requests: res.requests || 0,
    trace: run.trace(),
  };
}

/* ---------------- 任务三：漏洞检测 ---------------- */

function handlePocTask(payload, task) {
  const prefix = payload.prefix || "";
  const ids = idsOf({ scheme: payload.scheme, host: payload.host, port: payload.port, path: prefix ? prefix + "/" : "/" });
  if (!ids) return { error: "无效目标" };
  const pocId = String(payload.pocId || "");
  const techId = String(payload.techId || "");
  const key = "poc|" + ids.appId + "|" + pocId;
  const claim = claimTask(key, TASK_POC, ids.appId, techId);
  const run = makeRun(task);
  const scope = loadScope({ fresh: true });
  const rules = loadRules();
  run.setRate(scope.rateLimitMs);

  const poc = (rules.pocs || []).filter((p) => p && p.id === pocId)[0] || null;
  if (!poc) {
    finishTask(key, TASK_POC, ids.appId, techId, "failed", claim.attempts, "未知检测项：" + pocId);
    publishTaskFailed(ids.appId, key, TASK_POC, "未知检测项");
    return { error: "未知检测项：" + pocId };
  }
  if (!poc.implemented) {
    recordCheck(ids.appId, poc.id, "poc", "skipped", poc.description || "需人工验证", 0);
    finishTask(key, TASK_POC, ids.appId, techId, "completed", claim.attempts, "");
    return { skipped: true };
  }

  run.log("漏洞检测 " + poc.id + "（" + poc.kind + "）：" + poc.title);

  const gate = checkScope(scope, ids.host);
  if (!gate.allowed || !scope.activeEnabled) {
    const reason = !gate.allowed ? gate.reason : "未开启「授权主动验证」";
    recordCheck(ids.appId, poc.id, "poc", "blocked", reason, 0);
    finishTask(key, TASK_POC, ids.appId, techId, "cancelled", claim.attempts, reason);
    return { blocked: true, reason: reason };
  }
  if (poc.requiresApproval && !scope.allowStateChanging) {
    const reason = "可能修改目标状态，等待审批（allowStateChanging=false）";
    run.log("已阻止：" + reason);
    recordCheck(ids.appId, poc.id, "poc", "blocked", reason, 0);
    finishTask(key, TASK_POC, ids.appId, techId, "cancelled", claim.attempts, reason);
    return { blocked: true, reason: reason };
  }

  const budget = budgetFor({ appId: ids.appId }, scope);
  const b = { remaining: Math.min(budget.remaining, 1) };
  if (b.remaining <= 0) {
    recordCheck(ids.appId, poc.id, "poc", "blocked", "本应用请求预算已用尽", 0);
    finishTask(key, TASK_POC, ids.appId, techId, "cancelled", claim.attempts, "预算用尽");
    return { blocked: true, reason: "本应用请求预算已用尽" };
  }

  const t = targetForTask(payload, ids);
  let res = { hit: false, reached: false, requests: 0, detail: "未执行" };
  try {
    res =
      runPoc(
        poc,
        t,
        run,
        {
          headers: rules.probeDefaults.headers,
          cookies: {},
          proxy: rules.probeDefaults.proxy,
          timeoutMs: rules.probeDefaults.timeoutMs,
          readIdleTimeoutMs: rules.probeDefaults.readIdleTimeoutMs,
          maxResponseBytes: rules.probeDefaults.maxResponseBytes,
        },
        b
      ) || res;
  } catch (e) {
    res = { hit: false, reached: false, requests: 0, detail: "检测异常：" + errText(e) };
    run.log(res.detail);
  }

  const chkStatus = res.hit ? "hit" : res.reached === false ? "failed" : "negative";
  recordCheck(ids.appId, poc.id, "poc", chkStatus, res.detail || "", res.requests || 1);

  if (res.hit) {
    if (!hasFinding(ids.appId, poc.id)) {
      addFinding({
        appId: ids.appId,
        pocId: poc.id,
        title: poc.title,
        severity: poc.severity,
        detail: res.detail || "",
        evidence: res.evidence || res.detail || "",
      });
      publishFinding(ids.appId, poc.id, poc.title, poc.severity, res.detail || "", res.evidence || "");
      run.log("发现漏洞 " + poc.id + "：" + (res.detail || ""));
      try {
        const message = "[" + ids.base + "] 发现漏洞：" + poc.title;
        const tone = poc.severity === "critical" ? "danger" : "warning";
        if (floatsuite.notice && typeof floatsuite.notice.push === "function") {
          floatsuite.notice.push({
            key: "poc:" + ids.appId + ":" + poc.id,
            title: "漏洞发现 · " + PLUGIN_NAME,
            message: message,
            tone: tone,
            durationMs: 8000,
            onClick: { type: "plugin", event: "focus-app", payload: { id: ids.appId } },
          });
        } else {
          floatsuite.notify(message, tone);
        }
      } catch (e) {}
    }
  } else {
    run.log((res.reached === false ? "失败 " : "阴性 ") + poc.id + "：" + (res.detail || ""));
  }

  const cancelled = run.cancelled();
  finishTask(key, TASK_POC, ids.appId, techId, cancelled ? "cancelled" : "completed", claim.attempts, cancelled ? "已取消" : "");
  run.progress(1, 1, "完成", { force: true });
  uiRefresh();
  return { appId: ids.appId, pocId: poc.id, hit: !!res.hit, severity: poc.severity, detail: res.detail || "", trace: run.trace() };
}

/* ---------------- 页面辅助 ---------------- */

function knownFps(fps, rules) {
  const r = rules || loadRules();
  return (Array.isArray(fps) ? fps : []).filter((f) => f && hasTech(r, String(f.techId)));
}

function rowKindOf(fps, findings, verdict) {
  if (findings > 0) return "finding";
  for (const f of fps || []) if (f && f.status === "confirmed") return "confirmed";
  return verdict && verdict.primary ? "suspected" : "unknown";
}

function verdictBadgesOf(x) {
  const items = [];
  const findings = Number((x && x.findings) || 0);
  if (findings > 0) items.push({ label: "漏洞 " + findings, tone: "danger" });
  const v = (x && x.verdict) || { primary: null, others: [] };
  const list = (v.primary ? [v.primary] : []).concat(v.others || []).slice();
  list.sort((a, b) => {
    const d = (Number(b && b.confidence) || 0) - (Number(a && a.confidence) || 0);
    if (d) return d;
    const sa = a && a.status === "confirmed" ? 0 : 1;
    const sb = b && b.status === "confirmed" ? 0 : 1;
    if (sa !== sb) return sa - sb;
    return String((a && a.techId) || "") < String((b && b.techId) || "") ? -1 : 1;
  });
  for (const f of list) {
    items.push({
      label: String(f.techName || "") + ": " + (Number(f.confidence) || 0),
      tone: f.status === "confirmed" ? "success" : "info",
    });
  }
  return items;
}

function verdictLineOf(x) {
  const items = verdictBadgesOf(x);
  return items.length ? items.map((i) => i.label).join("  ·  ") : "";
}

function evidenceOf(verdict) {
  const v = verdict || { primary: null, others: [] };
  if (v.primary) {
    const ev = (v.primary.evidence || [])[0];
    if (ev && ev.detail) return String(ev.detail).slice(0, 90);
  }
  for (const f of v.primary ? [v.primary].concat(v.others) : v.others) {
    const hyp = f.hypotheses || {};
    const k = Object.keys(hyp)[0];
    if (k && hyp[k] && hyp[k].detail) return String(hyp[k].detail).slice(0, 90);
  }
  return "";
}

function evidenceTextOf(verdict) {
  const v = verdict || { primary: null, others: [] };
  const ev = evidenceOf(verdict);
  if (v.primary && ev) return v.primary.techName + ": " + ev;
  return ev;
}

function verdictNodesOf(x) {
  if (x.app.state === "pending") return ui.text("识别中…", { muted: true });
  const items = verdictBadgesOf(x);
  if (items.length) return items.map((b) => ui.badge(b.label, b.tone));
  return ui.text(x.app.hasJava ? "未识别（Java 栈）" : "未识别", { muted: true });
}

function verdictCellOf(x) {
  if (x.app.state === "pending") return "识别中…";
  return verdictLineOf(x) || (x.app.hasJava ? "未识别（Java 栈）" : "未识别");
}

function matchesAppQuery(x, q) {
  const app = x.app;
  const hay = [
    app.appId,
    app.base,
    app.prefix || "",
    (app.paths || []).join(" "),
    verdictCellOf(x),
    evidenceTextOf(x.verdict),
    kindLabelOf(x.kind),
  ]
    .join(" ")
    .toLowerCase();
  if (hay.indexOf(q) >= 0) return true;
  for (const f of x.fps || []) {
    if (String(f.techName || "").toLowerCase().indexOf(q) >= 0) return true;
    if (String(f.techId || "").toLowerCase().indexOf(q) >= 0) return true;
  }
  return false;
}

/* ---------------- 指纹库视图 ---------------- */

const FDB_PAGE_SIZE = 100;
let fdbEntriesCache = null;
let fdbEntriesSrc = null;

function fingerDbEntries(rules) {
  const db = rules && rules.fingerDb;
  if (!db || !db.byTech) return [];
  if (fdbEntriesCache && fdbEntriesSrc === db) return fdbEntriesCache;

  const map = new Map();
  db.byTech.forEach((stub) => {
    if (!stub || !stub.id) return;
    map.set(String(stub.id), {
      techId: String(stub.id),
      name: String(stub.name || ""),
      category: String(stub.category || ""),
      conds: [],
      confs: [],
      hashes: [],
      hay: "",
    });
  });

  for (const loc of ["body", "title", "header"]) {
    const list = (db.groups && db.groups[loc]) || [];
    for (let i = 0; i < list.length; i++) {
      const r = list[i];
      const e = r ? map.get(String(r.techId)) : null;
      if (!e) continue;
      const kws = [r.anchor].concat(r.rest || []).filter((k) => !!k);
      if (!kws.length) continue;
      e.conds.push(loc + ": " + kws.join(" + "));
      const conf = Number(r.confidence) || 0;
      if (conf && e.confs.indexOf(conf) < 0) e.confs.push(conf);
    }
  }

  if (db.favicons) {
    db.favicons.forEach((list, hash) => {
      for (const c of list || []) {
        const e = c ? map.get(String(c.techId)) : null;
        if (e && e.hashes.indexOf(String(hash)) < 0) e.hashes.push(String(hash));
      }
    });
  }

  const out = [];
  map.forEach((e) => {
    e.confs.sort((a, b) => b - a);
    e.hay = (e.name + " " + e.category + " " + e.techId + " " + e.conds.join(" ") + " " + e.hashes.join(" ")).toLowerCase();
    out.push(e);
  });

  fdbEntriesCache = out;
  fdbEntriesSrc = db;
  return out;
}

function fdbRowOf(e) {
  let cond = "—";
  if (e.conds.length) {
    const shown = e.conds.slice(0, 4).join("  |  ");
    cond = shown.slice(0, 240);
    if (e.conds.length > 4) cond += "  …（共 " + e.conds.length + " 组条件）";
    else if (shown.length > 240) cond += " …";
  } else if (e.hashes.length) {
    cond = "仅 favicon hash 匹配";
  }
  return {
    id: e.techId,
    cells: {
      cms: e.name,
      conf: e.confs.length
        ? e.confs.map((c) => ui.badge(String(c), Number(c) >= 80 ? "success" : "info"))
        : ui.text("—", { muted: true }),
      cond: cond,
      favicon: e.hashes.length ? e.hashes.join(", ") : "—",
    },
  };
}

function appContext(app) {
  return {
    label: app.base + (app.prefix || ""),
    host: app.host,
    url: app.base + (app.prefix || "") + "/",
    text: app.appId,
    request: {
      scheme: app.scheme,
      host: app.host,
      port: app.port,
      method: "GET",
      path: (app.prefix || "") + "/",
      headers: { Cookie: "rememberMe=1" },
      name: "fp-probe " + app.host,
    },
  };
}

export function render(ctx) {
  const view = readUiState();
  const values = (ctx && ctx.values) || {};
  const scope = loadScope({ fresh: true });
  const tab = validTab(typeof values["tab"] === "string" ? values["tab"] : view.tab);
  const fdbqText = typeof values["fdb-q"] === "string" ? values["fdb-q"] : view.fdbq;
  const fdbQ = String(fdbqText || "").trim().toLowerCase();

  const apps = listApps(MAX_APPS);
  const rulesNow = loadRules();
  const fpsAll = tab === "apps" ? allFingerprints(MAX_FPS_FETCH) : [];
  const fpByApp = {};
  for (const f of fpsAll) {
    if (!f || !hasTech(rulesNow, String(f.techId))) continue;
    if (!fpByApp[f.appId]) fpByApp[f.appId] = [];
    fpByApp[f.appId].push(f);
  }
  const findingCounts = tab === "apps" ? findingCountByApp() : {};
  const aiReviews = tab === "apps" || tab === "ai" ? listAiReviews(MAX_FPS_FETCH) : {};
  const aiOn = aiReady();

  const annotated = apps.map((app) => {
    const fps = fpByApp[app.appId] || [];
    const findings = Number(findingCounts[app.appId] || 0);
    const verdict = verdictOf(fps, rulesNow);
    return { app: app, fps: fps, findings: findings, verdict: verdict, kind: rowKindOf(fps, findings, verdict) };
  });

  const filter = validFilter(String(values["filter"] || view.filter || "all"));
  const q = String(values["q"] !== undefined ? values["q"] : view.q || "").trim().toLowerCase();
  let visible = filter === "all" ? annotated : annotated.filter((x) => x.kind === filter);
  if (q) visible = visible.filter((x) => matchesAppQuery(x, q));

  const selectedId = String(values["sel"] || "");
  let selected = selectedId ? annotated.filter((x) => x.app.appId === selectedId)[0] || null : null;
  // 非「识别」Tab（如在「AI 研判」Tab 点行打开抽屉）时补查当前选中项的指纹与漏洞，保证抽屉结论完整准确
  if (selected && tab !== "apps") {
    const selFps = knownFps(getFingerprints(selected.app.appId), rulesNow);
    const selFindings = listFindings(selected.app.appId, 10).length;
    const selVerdict = verdictOf(selFps, rulesNow);
    selected = {
      app: selected.app,
      fps: selFps,
      findings: selFindings,
      verdict: selVerdict,
      kind: rowKindOf(selFps, selFindings, selVerdict),
    };
  }

  const tasks = (ctx && ctx.tasks) || [];
  let activeTasks = 0;
  for (const tk of tasks) {
    if (!tk) continue;
    if (
      tk.name !== TASK_PROBE &&
      tk.name !== TASK_VERIFY &&
      tk.name !== TASK_POC &&
      tk.name !== TASK_AI &&
      tk.name !== TASK_BATCH
    ) {
      continue;
    }
    const st = String(tk.status || "").toLowerCase();
    if (st !== "done" && st !== "error" && st !== "cancelled") activeTasks++;
  }

  /* ---- Tab ①：识别 ---- */
  const rows = (tab === "apps" ? visible : []).map((x) => {
    const app = x.app;
    const rv = aiReviews[app.appId] || null;
    const vm = verdictMeta(rv ? rv.verdict : "");
    return {
      id: app.appId,
      cells: {
        app: app.base + (app.prefix || ""),
        verdict: verdictNodesOf(x),
        ai: rv ? ui.badge(vm.label, vm.tone) : ui.text("—", { muted: true }),
      },
      payload: app.appId,
      context: appContext(app),
      actions: [
        {
          id: "del-one",
          label: "删除",
          icon: "trash",
          variant: "ghost",
          tooltip: "删除这条应用记录",
          payload: app.appId,
          confirm: "删除 " + app.base + (app.prefix || "") + " 的识别与检测记录？",
        },
      ],
    };
  });

  const filterOptions = FILTERS.map((f) => ({ value: f.value, label: f.label }));
  const appsPane = [];

  // 紧凑工具栏：主操作（目标输入 + 识别）+ 筛选/搜索 + 次要操作收纳进 ui.dropdown
  appsPane.push(
    ui.row(
      [
        ui.input("probe-target", {
          placeholder: "输入 host、IP:port 或 URL",
          value: values["probe-target"] || "",
          submitEvent: "probe-input",
        }),
        ui.button("probe-input", "识别", { variant: "primary", icon: "zap" }),
        ui.spacer(),
        ui.segmented("filter", filterOptions, { value: filter, event: "filter", stateKey: "filter" }),
        ui.input("q", {
          placeholder: "搜索应用 / 技术…",
          value: typeof values["q"] === "string" ? values["q"] : view.q,
          changeEvent: "q",
          stateKey: "q",
        }),
        ui.dropdown(
          "more-actions",
          "更多",
          [
            { id: "batch-open", label: "批量识别…", icon: "plus" },
            { id: "export", label: "导出报告 (MD + JSON)", icon: "save", disabled: !apps.length },
            { id: "ai-review-all", label: "AI 研判全部", icon: "sparkle", disabled: !aiOn || !apps.length },
            {
              id: "clear-open",
              label: "清空全部记录…",
              icon: "trash",
              danger: true,
              separatorBefore: true,
              disabled: !apps.length,
            },
          ],
          { variant: "outline", icon: "more", tooltip: "批量识别、导出与清理" }
        ),
      ],
      { gap: 8, wrap: true, align: "center" }
    )
  );

  // 轻量运行态/模式提示（平时无干扰，仅在运行任务或被动模式时出现一行）
  if (activeTasks > 0 || !scope.activeEnabled) {
    appsPane.push(
      ui.row(
        [
          activeTasks > 0 ? ui.badge("识别中 · " + activeTasks + " 个任务", "accent") : null,
          !scope.activeEnabled ? ui.badge("仅被动模式（主动验证已关闭）", "warning") : null,
          !scope.activeEnabled
            ? ui.link("前往配置开启", { event: "go-config", icon: "settings", muted: true })
            : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
  }

  // 全宽对齐表格：不设 maxHeight（由外层 ui.scroll 滚动，避免表头与内容滚动条错位）；URL/app 列自适应
  appsPane.push(
    ui.table(
      [
        { key: "app", title: "应用", mono: true, sortable: true },
        { key: "verdict", title: "结论", width: 300, noWrap: true },
        { key: "ai", title: "AI 研判", width: 96, noWrap: true },
      ],
      rows,
      {
        id: "apps_table",
        compact: true,
        emptyText: apps.length
          ? q
            ? "没有匹配「" + q + "」的应用"
            : "当前筛选下没有应用"
          : "暂无应用：流经 FloatSuite 的站点会自动登记，也可在上方输入目标主动识别",
        selectedId: selected ? selected.app.appId : undefined,
        selectEvent: "select-app",
      }
    )
  );

  /* ---- Tab ②：指纹库 ---- */
  const fdbPane = [];
  const fdbAll = fingerDbEntries(rulesNow);
  if (!fdbAll.length) {
    fdbPane.push(
      ui.empty("指纹库未加载", "缺少 finger-important.json；当前仅执行 rules.json 中的框架规则。")
    );
  } else {
    const fdbHit = fdbQ ? fdbAll.filter((e) => e.hay.indexOf(fdbQ) >= 0) : fdbAll;
    const fdbPages = Math.max(1, Math.ceil(fdbHit.length / FDB_PAGE_SIZE));
    const fdbPage = clampPage(values["fdb-page"], fdbPages);
    const fdbStart = (fdbPage - 1) * FDB_PAGE_SIZE;
    const fdbShown = tab === "fingerdb" ? fdbHit.slice(fdbStart, fdbStart + FDB_PAGE_SIZE) : [];
    fdbPane.push(
      ui.row(
        [
          ui.input("fdb-q", { placeholder: "搜索 CMS / 关键词 / favicon hash…", value: fdbqText, changeEvent: "fdb-q" }),
          ui.text(
            "共 " + fdbHit.length + " 条" + (fdbPages > 1 ? " · 第 " + fdbPage + "/" + fdbPages + " 页" : ""),
            { muted: true }
          ),
          ui.spacer(),
          fdbPages > 1 ? ui.pagination("fdb-page", fdbPage, fdbPages, { event: "fdb-page", siblings: 1 }) : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
    fdbPane.push(
      ui.table(
        [
          { key: "cms", title: "CMS", width: 200 },
          { key: "conf", title: "置信", width: 68, noWrap: true },
          { key: "cond", title: "命中条件", mono: true },
          { key: "favicon", title: "favicon hash", mono: true, width: 170, noWrap: true },
        ],
        fdbShown.map(fdbRowOf),
        {
          id: "fdb_table",
          compact: true,
          emptyText: fdbQ ? "没有匹配「" + fdbQ + "」的指纹条目" : "指纹库为空",
        }
      )
    );
  }

  /* ---- Tab ③：AI 研判 ---- */
  const aiPane = [];
  const aiCfg = readAiConfig();
  if (!aiOn) {
    aiPane.push(
      ui.alert("尚未配置 AI。请前往「设置 → AI」填写 Endpoint 与 API Key，即可启用风险研判。", {
        title: "AI 未配置",
        tone: "warning",
      })
    );
  }
  const aiModelOptions = aiSafe(() => floatsuite.ai.modelOptions(), [{ value: "", label: "跟随全局默认" }]);
  const aiReasoningOptions = aiSafe(
    () => (aiCfg.model ? floatsuite.ai.reasoningOptions(aiCfg.model) : floatsuite.ai.reasoningOptions()),
    [{ value: "", label: "跟随全局默认" }]
  );
  aiPane.push(
    ui.grid(
      2,
      [
        ui.select("ai_model", aiModelOptions, { label: "AI 研判模型", value: aiCfg.model, event: "ai-model" }),
        ui.select("ai_reasoning", aiReasoningOptions, { label: "思考强度", value: aiCfg.reasoning, event: "ai-reasoning" }),
      ],
      { gap: 12 }
    )
  );
  aiPane.push(
    ui.row(
      [
        ui.badge(aiOn ? "AI 就绪" : "AI 未配置", aiOn ? "success" : "warning"),
        ui.text("按 JSON 模式综合指纹、证据、漏洞与参数给出「有风险 / 需关注 / 暂未见风险」。", { muted: true }),
        ui.spacer(),
        ui.button("ai-review-all", "研判全部应用", {
          variant: "primary",
          icon: "sparkle",
          disabled: !aiOn || !apps.length,
          tooltip: "对当前全部应用执行 AI 研判（覆盖式落库）",
        }),
      ],
      { gap: 8, align: "center", wrap: true }
    )
  );
  const reviewRows =
    tab === "ai"
      ? apps
          .filter((a) => aiReviews[a.appId])
          .map((a) => {
            const rv = aiReviews[a.appId];
            const vm = verdictMeta(rv.verdict);
            return {
              id: a.appId,
              cells: {
                app: a.base + (a.prefix || ""),
                verdict: ui.badge(vm.label, vm.tone),
                risk: rv.risk || "—",
                model: ui.text(rv.model || "—", { muted: true, truncate: true }),
              },
            };
          })
      : [];
  aiPane.push(
    ui.table(
      [
        { key: "app", title: "应用", mono: true, width: 240 },
        { key: "verdict", title: "研判", width: 96, noWrap: true },
        { key: "risk", title: "结论摘要" },
        { key: "model", title: "模型", width: 150, noWrap: true },
      ],
      reviewRows,
      {
        id: "ai_reviews",
        compact: true,
        emptyText: aiOn
          ? "暂无 AI 研判结果 —— 点击「研判全部应用」，或在应用详情抽屉中点击「AI 研判」"
          : "尚未配置 AI（设置 → AI）",
        selectedId: selected ? selected.app.appId : undefined,
        selectEvent: "select-app",
      }
    )
  );

  /* ---- Tab ④：配置（无卡片嵌套，分组标题 + 细分隔线） ---- */
  const cfgPane = [];
  if (tab === "config") {
    const br = browserReady();
    const allowVal =
      typeof values["scope-allow"] === "string"
        ? values["scope-allow"]
        : (scope.allowedHosts || ["*"]).join(", ");
    const denyVal =
      typeof values["scope-deny"] === "string"
        ? values["scope-deny"]
        : (scope.denyHosts || []).join(", ");

    cfgPane.push(ui.heading("主动探测与安全策略", 3));
    cfgPane.push(
      ui.switch("scope-active", "授权主动验证", {
        checked: !!scope.activeEnabled,
        event: "toggle-active",
      })
    );
    cfgPane.push(
      ui.text("总开关：关闭后仅做代理被动指纹匹配，不会发送任何主动探测或漏洞检测请求。", { muted: true, size: "sm" })
    );
    cfgPane.push(
      ui.switch("scope-auto-verify", "代理流量自动触发探测与验证", {
        checked: scope.autoVerify !== false,
        event: "toggle-auto-verify",
      })
    );
    cfgPane.push(
      ui.text("关闭后代理流量不再自动派发后台任务，仅在手动点击「识别 / 验证 / 批量识别」时发包。", { muted: true, size: "sm" })
    );
    cfgPane.push(
      ui.row(
        [
          ui.switch("scope-render", "动态渲染补指纹（Moli 无头浏览器）", {
            checked: scope.browserRender !== false,
            event: "toggle-render",
          }),
          ui.badge(br.ready ? "Moli 就绪" : "Moli 未安装", br.ready ? "success" : "neutral"),
        ],
        { gap: 8, align: "center", wrap: true }
      )
    );
    cfgPane.push(
      ui.text(
        br.ready
          ? "主动识别时使用 Moli 渲染 SPA 页面 DOM 并复用同一套被动规则。"
          : br.reason || "未安装 Moli 时自动跳过渲染，不影响静态与主动规则识别。",
        { muted: true, size: "sm" }
      )
    );
    cfgPane.push(
      ui.switch("scope-state", "允许可能改变目标状态的检测（Exploit 类 POC）", {
        checked: !!scope.allowStateChanging,
        event: "toggle-state",
      })
    );
    cfgPane.push(
      ui.text("仅在已获明确授权的测试环境开启；默认关闭，需要审批才会执行 S2-045 等利用级 POC。", { muted: true, size: "sm" })
    );
    cfgPane.push(
      ui.switch("scope-private", "允许探测内网地址（RFC1918 / localhost / 回环）", {
        checked: scope.allowPrivate !== false,
        event: "toggle-private",
      })
    );

    cfgPane.push(ui.divider());
    cfgPane.push(ui.heading("授权主机范围", 3));
    cfgPane.push(
      ui.grid(
        2,
        [
          ui.input("scope-allow", {
            label: "允许列表（逗号分隔，支持 * 与 *.example.com）",
            value: allowVal,
            placeholder: "*",
            mono: true,
            submitEvent: "scope-save-hosts",
          }),
          ui.input("scope-deny", {
            label: "拒绝列表（优先级高于允许列表）",
            value: denyVal,
            placeholder: "prod.example.com, *.internal",
            mono: true,
            submitEvent: "scope-save-hosts",
          }),
        ],
        { gap: 12 }
      )
    );
    cfgPane.push(
      ui.row(
        [
          ui.button("scope-save-hosts", "保存范围", { variant: "outline", icon: "save" }),
          ui.text(
            "当前生效：允许 " +
              ((scope.allowedHosts && scope.allowedHosts.length ? scope.allowedHosts.join(", ") : "*")) +
              (scope.denyHosts && scope.denyHosts.length ? " · 拒绝 " + scope.denyHosts.join(", ") : ""),
            { muted: true, size: "sm" }
          ),
        ],
        { gap: 10, align: "center", wrap: true }
      )
    );

    cfgPane.push(ui.divider());
    cfgPane.push(ui.heading("预算与限速", 3));
    cfgPane.push(
      ui.grid(
        3,
        [
          ui.numberInput("scope-max-app", {
            label: "单应用每小时请求上限",
            value: Number(scope.maxRequestsPerApp) || 24,
            min: 1,
            max: 500,
            step: 4,
            event: "scope-max-app",
          }),
          ui.numberInput("scope-max-rule", {
            label: "单规则请求上限",
            value: Number(scope.maxRequestsPerRule) || 6,
            min: 1,
            max: 50,
            step: 1,
            event: "scope-max-rule",
          }),
          ui.numberInput("scope-rate-ms", {
            label: "发包最小间隔 (ms)",
            value: Number(scope.rateLimitMs) || 150,
            min: 0,
            max: 10000,
            step: 50,
            event: "scope-rate-ms",
          }),
        ],
        { gap: 12 }
      )
    );
    cfgPane.push(
      ui.row(
        [
          ui.spacer(),
          ui.button("scope-reset", "恢复默认配置", {
            variant: "ghost",
            icon: "refresh",
            confirm: "恢复全部主动探测策略、主机范围与预算为默认值？",
          }),
        ],
        { gap: 8 }
      )
    );
  }

  /* ---- 侧滑详情抽屉（常驻 ui.page.body 顶层，固定 id） ---- */
  let detailBody = [];
  let detailFooter = null;
  let detailTitle = "";
  let detailSubtitle = "";
  if (selected) {
    const app = selected.app;
    const evidenceRows = [];
    const evSeen = Object.create(null);
    for (const e of listEvidence(app.appId, null, 30)) {
      const k = e.techId + "|" + e.source + "|" + e.ruleId + "|" + e.confidence + "|" + e.detail;
      if (evSeen[k]) continue;
      evSeen[k] = 1;
      evidenceRows.push({
        id: "ev-" + e.id,
        cells: {
          tech: e.techId,
          source: ui.badge(sourceLabelOf(e.source), e.source === "browser" ? "info" : e.source === "active" ? "success" : "default"),
          confidence: ui.badge(String(e.confidence), Number(e.confidence) >= 80 ? "success" : "info"),
          detail: e.detail,
        },
      });
    }
    const findingRows = listFindings(app.appId, 10).map((f) => ({
      id: "fd-" + f.id,
      cells: {
        severity: ui.badge(String(f.severity || ""), f.severity === "critical" || f.severity === "high" ? "danger" : "warning"),
        title: f.title,
        detail: f.detail,
      },
    }));

    const detailBadges = verdictBadgesOf(selected).map((b) => ui.badge(b.label, b.tone));
    if (!detailBadges.length) detailBadges.push(ui.badge(app.hasJava ? "未识别（Java 栈）" : "未识别", "default"));

    detailTitle = app.base + (app.prefix || "");
    detailSubtitle =
      app.state === "pending" ? "识别中…" : evidenceTextOf(selected.verdict) || kindLabelOf(selected.kind);

    const kvItems = [
      { key: "结论", value: ui.flow(detailBadges, { gap: 6 }) },
      { key: "状态", value: stateLabelOf(app.state) },
      { key: "请求数", value: String(Number(app.requests || 0)) + (app.hasJava ? " · Java 栈" : "") },
    ];
    if (app.paths && app.paths.length) {
      kvItems.push({ key: "观测路径", value: ui.text(app.paths.slice(0, 3).join(", "), { mono: true, muted: true }) });
    }

    detailBody = [
      ui.kv(kvItems),
      ui.divider(),
      ui.heading("命中证据", 3),
      ui.table(
        [
          { key: "tech", title: "技术", mono: true, width: 92, noWrap: true },
          { key: "source", title: "来源", width: 54, noWrap: true },
          { key: "confidence", title: "置信", width: 54, noWrap: true },
          { key: "detail", title: "依据（已脱敏）", mono: true },
        ],
        evidenceRows,
        { id: "evidence", compact: true, emptyText: "暂无证据" }
      ),
    ];

    if (findingRows.length) {
      detailBody.push(ui.divider());
      detailBody.push(ui.heading("漏洞发现", 3));
      detailBody.push(
        ui.table(
          [
            { key: "severity", title: "级别", width: 68, noWrap: true },
            { key: "title", title: "漏洞", width: 145 },
            { key: "detail", title: "依据", mono: true },
          ],
          findingRows,
          { id: "findings", compact: true }
        )
      );
    }

    const aiReview = aiReviews[app.appId] || null;
    detailBody.push(ui.divider());
    if (aiReview) {
      const rvm = verdictMeta(aiReview.verdict);
      detailBody.push(
        ui.row(
          [
            ui.icon("sparkle", { tone: "accent" }),
            ui.heading("AI 研判", 3),
            ui.badge(rvm.label, rvm.tone),
            aiReview.model ? ui.text(aiReview.model, { muted: true, size: "sm" }) : null,
          ].filter(Boolean),
          { gap: 6, align: "center", wrap: true }
        )
      );
      detailBody.push(
        ui.kv(
          [
            { key: "结论", value: aiReview.risk || "—" },
            { key: "依据", value: aiReview.reason || "—" },
            aiReview.fix ? { key: "建议", value: aiReview.fix } : null,
          ].filter(Boolean)
        )
      );
    } else {
      detailBody.push(
        ui.text(
          aiOn
            ? "尚未 AI 研判 —— 点击下方「AI 研判」让模型基于指纹与证据给出风险结论。"
            : "尚未配置 AI：前往「设置 → AI」配置模型后即可启用 AI 研判。",
          { muted: true, size: "sm" }
        )
      );
    }

    detailFooter = ui.row(
      [
        ui.button("reprobe-sel", "重探", {
          variant: "outline",
          icon: "refresh",
          tooltip: "重新发起一次站点主动识别",
          payload: app.appId,
        }),
        ui.button("verify-sel", "验证", {
          variant: "outline",
          icon: "shield",
          tooltip: "对当前指纹派发主动验证 / 漏洞检测",
          payload: app.appId,
        }),
        ui.spacer(),
        ui.button("ai-review-sel", "AI 研判", {
          variant: "primary",
          icon: "sparkle",
          tooltip: aiOn ? "让 AI 基于指纹与证据给出风险研判" : "尚未配置 AI（设置 → AI）",
          disabled: !aiOn,
          payload: app.appId,
        }),
      ],
      { gap: 8, wrap: true }
    );
  }

  const wrapScroll = (nodes) => (typeof ui.scroll === "function" ? [ui.scroll(nodes)] : nodes);
  const reviewedCount = Object.keys(aiReviews).length;
  const batchOpen = values["batch_open"] === true;
  const clearOpen = values["clear_open"] === true;

  const body = [
    ui.tabs(
      "main-tabs",
      [
        {
          id: "apps",
          label: "识别",
          badge: apps.length ? String(apps.length) : undefined,
          children: wrapScroll(appsPane),
        },
        { id: "fingerdb", label: "指纹库", children: wrapScroll(fdbPane) },
        {
          id: "ai",
          label: "AI 研判",
          badge: reviewedCount ? String(reviewedCount) : undefined,
          children: wrapScroll(aiPane),
        },
        { id: "config", label: "配置", children: wrapScroll(cfgPane) },
      ],
      { active: tab, event: "tab" }
    ),
    // 浮层节点常驻 ui.page.body 顶层、固定 id，通过 open 控制显隐
    ui.drawer("app-drawer", {
      title: detailTitle,
      subtitle: detailSubtitle || undefined,
      open: Boolean(selected),
      side: "right",
      size: 440,
      mask: false,
      attach: "edge",
      belowTabs: true,
      closeEvent: "clear-sel",
      body: detailBody,
      footer: detailFooter || undefined,
    }),
    ui.dialog("batch-dialog", {
      title: "批量识别",
      subtitle: "每行一个 host / IP:port / URL（最多 " + BATCH_MAX + " 个）· 顺序识别，自动去重",
      open: batchOpen,
      width: 620,
      closeEvent: "batch-close",
      body: [
        ui.input("batch_targets", {
          label: "目标列表",
          value: typeof values["batch_targets"] === "string" ? values["batch_targets"] : view.batchText,
          placeholder: "example.com\nexample.com:8080\nhttps://app.example.test/iauth",
          multiline: 10,
          mono: true,
          changeEvent: "batch-targets",
        }),
        ui.text(
          "每个目标独立执行 favicon 指纹 → 主动规则 → Moli 动态渲染，并各自受「授权主动验证」、授权范围与请求预算约束；范围外或格式无效的目标将被跳过并记入任务日志。",
          { muted: true, size: "sm" }
        ),
      ],
      footer: ui.row(
        [
          ui.button("batch-close", "取消", { variant: "ghost" }),
          ui.spacer(),
          ui.button("batch-start", "开始批量识别", { variant: "primary", icon: "play" }),
        ],
        { gap: 8, align: "center" }
      ),
    }),
    ui.dialog("clear-dialog", {
      title: "清空全部记录",
      subtitle: "将移除全部已登记应用、指纹证据、漏洞发现、审计日志与 AI 研判结果。",
      open: clearOpen,
      width: 420,
      closeEvent: "clear-cancel",
      body: [
        ui.text("此操作不可撤销，不会修改你的授权范围与配置项。", { muted: true }),
      ],
      footer: ui.row(
        [
          ui.button("clear-cancel", "取消", { variant: "ghost" }),
          ui.spacer(),
          ui.button("clear-confirm", "确认清空", { variant: "danger", icon: "trash" }),
        ],
        { gap: 8, align: "center" }
      ),
    }),
  ];

  const dbInfo = rulesNow.fingerDb;
  const subtitle = dbInfo && dbInfo.size ? "" : "指纹库未加载（需要 finger-important.json）";
  return ui.page({
    subtitle: subtitle || undefined,
    layout: "full",
    body: body,
  });
}

/* ---------------- 钩子 ---------------- */

const seenServices = new Map();
let lastSeenEpoch = 0;
const SEEN_PREFIX = "fpseen:";
const SEEN_MAX = 400;
const AUTO_PROBE_MAX = 4;
const AUTO_RETRY_MS = 60000;

function seenCache() {
  try {
    if (floatsuite.cache && typeof floatsuite.cache.setIfAbsent === "function") return floatsuite.cache;
  } catch (e) {}
  return null;
}

function syncSeenEpoch() {
  const ep = getCacheEpoch();
  if (ep === lastSeenEpoch) return;
  lastSeenEpoch = ep;
  seenServices.clear();
}

function claimSeen(key, ttlMs) {
  syncSeenEpoch();
  const ttl = Math.max(1000, Number(ttlMs) || PROBE_COOLDOWN_MS);
  const c = seenCache();
  if (c) {
    try {
      const r = c.setIfAbsent(SEEN_PREFIX + key, 1, ttl);
      if (typeof r === "boolean") return r;
    } catch (e) {}
  }
  const now = Date.now();
  const exp = seenServices.get(key);
  if (exp && exp > now) return false;
  seenServices.set(key, now + ttl);
  if (seenServices.size <= SEEN_MAX) return true;
  let i = 0;
  const drop = Math.ceil(SEEN_MAX / 2);
  for (const k of seenServices.keys()) {
    seenServices.delete(k);
    if (++i >= drop) break;
  }
  return true;
}

function rescheduleSeen(key, ttlMs) {
  const ttl = Math.max(1000, Number(ttlMs) || AUTO_RETRY_MS);
  const c = seenCache();
  if (c) {
    try {
      c.set(SEEN_PREFIX + key, 1, ttl);
      return;
    } catch (e) {}
  }
  seenServices.set(key, Date.now() + ttl);
}

function inflightTasks() {
  try {
    if (!floatsuite.task || typeof floatsuite.task.list !== "function") return 0;
    const list = floatsuite.task.list() || [];
    let n = 0;
    for (const tk of list) {
      if (!tk) continue;
      const st = String(tk.status || "").toLowerCase();
      if (st !== "queued" && st !== "running") continue;
      if (tk.name === TASK_PROBE || tk.name === TASK_VERIFY || tk.name === TASK_POC) n++;
    }
    return n;
  } catch (e) {
    return 0;
  }
}

export function onRequest(req) {
  try {
    const ids = idsOf({ scheme: req && req.scheme, host: req && req.host, port: req && req.port, path: req && req.path });
    if (!ids) return;
    const now = Date.now();
    const key = ids.serviceId;
    if (!claimSeen(key, PROBE_COOLDOWN_MS)) return;

    const scope = loadScope();
    if (!scope.activeEnabled || !scope.autoVerify || !checkScope(scope, ids.host).allowed) return;

    const svc = getService(key);
    if (svc && Number(svc.open) !== -1 && now - Number(svc.updatedAt || 0) < PROBE_COOLDOWN_MS) return;

    if (inflightTasks() >= AUTO_PROBE_MAX) {
      rescheduleSeen(key, AUTO_RETRY_MS);
      return;
    }

    spawnPlan({
      kind: TASK_PROBE,
      taskKey: taskKeyProbe(key),
      appId: ids.appId,
      techId: "",
      title: "站点识别 " + ids.base,
      payload: { scheme: ids.scheme, host: ids.host, port: ids.port, path: "/", prefix: "", triggeredBy: "auto" },
    });
  } catch (e) {
    try {
      floatsuite.log.warn("[framework-fingerprint] onRequest 异常：" + errText(e));
    } catch (_) {}
  }
}

export function onResponse(req, res) {
  try {
    return handlePassive(req, res);
  } catch (e) {
    return null;
  }
}

export function onAction(actionId, ctx) {
  if (actionId !== "fp-probe") return;
  const r = (ctx && ctx.request) || null;
  let target = null;
  if (r && r.host) {
    target = { scheme: r.scheme, host: r.host, port: r.port, path: r.path || "/", prefix: appPrefix(r.path || "/") };
  }
  if (!target) {
    const u = parseTarget((ctx && (ctx.url || ctx.host)) || "");
    if (u) target = { scheme: u.scheme, host: u.host, port: u.port, path: u.path || "/", prefix: u.prefix || "" };
  }
  if (!target) return notify("当前上下文没有可用的目标地址", "warning");

  const ids = idsOf({ scheme: target.scheme, host: target.host, port: target.port, path: target.path || "/" });
  if (!ids) return notify("当前上下文没有可用的目标地址", "warning");

  const scope = loadScope({ fresh: true });
  const gate = checkScope(scope, ids.host);
  if (!gate.allowed || !scope.activeEnabled) {
    return notify(!gate.allowed ? gate.reason : "未开启「授权主动验证」，仅被动识别", "warning");
  }

  const spawned = spawnPlan({
    kind: TASK_PROBE,
    taskKey: taskKeyProbe(ids.serviceId),
    appId: ids.appId,
    techId: "",
    manual: true,
    title: "站点识别 " + ids.base + (ids.prefix || ""),
    payload: { scheme: ids.scheme, host: ids.host, port: ids.port, path: ids.path, prefix: ids.prefix, triggeredBy: "manual" },
  });
  if (!spawned) return notify("该目标已在识别中：" + ids.base + (ids.prefix || ""), "neutral");
  return notify("已派发后台识别：" + ids.base + (ids.prefix || ""), "info");
}

export function onEvent(eventId, payload, ctx) {
  const p = payload && typeof payload === "object" ? payload : { value: payload };
  const values = (ctx && ctx.values) || {};
  const scope = loadScope({ fresh: true });

  if (eventId === "tab") {
    const raw = p.value !== undefined ? p.value : p.key !== undefined ? p.key : p.item !== undefined ? p.item : "apps";
    const next = validTab(String(raw || "apps"));
    if (readUiState().tab !== next) patchUiState({ tab: next });
    if (next !== "apps" && next !== "ai" && values["sel"]) {
      return { setValues: { sel: "" } };
    }
    return;
  }

  if (eventId === "go-config") {
    patchUiState({ tab: "config" });
    return { setValues: { tab: "config", sel: "" } };
  }

  if (eventId === "fdb-q") {
    const v = (p.value === undefined || p.value === null ? "" : String(p.value)).slice(0, 60);
    if (readUiState().fdbq !== v) patchUiState({ fdbq: v });
    return { setValues: { "fdb-page": 1 } };
  }

  if (eventId === "fdb-page") {
    return { setValues: { "fdb-page": pageOfPayload(p, 100000) } };
  }

  if (eventId === "filter") {
    patchUiState({ filter: validFilter(String(p.value || "all")) });
    return;
  }

  if (eventId === "q") {
    const v = (p.value === undefined || p.value === null ? "" : String(p.value)).slice(0, 60);
    if (readUiState().q !== v) patchUiState({ q: v });
    return;
  }

  if (eventId === "select-app") {
    const k = keyOf(payload);
    if (!k) return;
    return { setValues: { sel: k } };
  }

  if (eventId === "focus-app") {
    const k = keyOf(payload);
    if (!k) return;
    patchUiState({ tab: "apps", q: "", filter: "all" });
    return {
      setValues: { tab: "apps", filter: "all", q: "", sel: k },
    };
  }

  if (eventId === "clear-sel") {
    return { setValues: { sel: "" } };
  }

  /* ---- 配置页策略事件 ---- */

  if (eventId === "toggle-active") {
    const next = p.value !== undefined ? !!p.value : !scope.activeEnabled;
    saveScope({ activeEnabled: next });
    return notify(next ? "已开启授权主动验证：允许按策略派发主动探测与验证" : "已暂停主动验证：仅做被动指纹匹配", next ? "info" : "warning");
  }

  if (eventId === "toggle-auto-verify") {
    const next = p.value !== undefined ? !!p.value : !(scope.autoVerify !== false);
    saveScope({ autoVerify: next });
    return notify(
      next ? "已开启代理流量自动触发主动探测与验证" : "已关闭自动触发：仅在手动识别/验证时发包",
      "info"
    );
  }

  if (eventId === "toggle-render") {
    const next = p.value !== undefined ? !!p.value : !(scope.browserRender !== false);
    saveScope({ browserRender: next });
    if (!next) return notify("已关闭动态渲染补指纹：识别只用静态 HTML 与主动规则", "info");
    const br = browserReady();
    return notify(
      br.ready
        ? "已开启动态渲染补指纹：识别时用 Moli 渲染 DOM 并复用被动规则"
        : "已开启动态渲染补指纹，但 " + (br.reason || "Moli 未就绪") + "，渲染会被跳过",
      br.ready ? "info" : "warning"
    );
  }

  if (eventId === "toggle-state") {
    const next = p.value !== undefined ? !!p.value : !scope.allowStateChanging;
    saveScope({ allowStateChanging: next });
    return notify(
      next ? "已允许可能改变目标状态的检测（Exploit 类 POC 可执行）" : "已收紧审批：Exploit 类检测需审批后执行",
      next ? "warning" : "info"
    );
  }

  if (eventId === "toggle-private") {
    const next = p.value !== undefined ? !!p.value : !(scope.allowPrivate !== false);
    saveScope({ allowPrivate: next });
    return notify(next ? "已允许探测内网地址" : "已禁止探测内网地址（RFC1918 / localhost）", "info");
  }

  if (eventId === "scope-save-hosts") {
    const allowRaw = typeof values["scope-allow"] === "string" ? values["scope-allow"] : (scope.allowedHosts || ["*"]).join(", ");
    const denyRaw = typeof values["scope-deny"] === "string" ? values["scope-deny"] : (scope.denyHosts || []).join(", ");
    const allowedHosts = parseHostList(allowRaw, ["*"]);
    const denyHosts = parseHostList(denyRaw, []);
    const saved = saveScope({ allowedHosts: allowedHosts, denyHosts: denyHosts });
    if (!saved) return notify("保存授权范围失败", "danger");
    return Object.assign(
      notify("授权范围已更新：允许 " + allowedHosts.join(", ") + (denyHosts.length ? " · 拒绝 " + denyHosts.join(", ") : ""), "success"),
      { setValues: { "scope-allow": allowedHosts.join(", "), "scope-deny": denyHosts.join(", ") } }
    );
  }

  if (eventId === "scope-max-app") {
    const v = Math.max(1, Math.min(500, Math.round(Number(p.value) || 24)));
    saveScope({ maxRequestsPerApp: v });
    return;
  }

  if (eventId === "scope-max-rule") {
    const v = Math.max(1, Math.min(50, Math.round(Number(p.value) || 6)));
    saveScope({ maxRequestsPerRule: v });
    return;
  }

  if (eventId === "scope-rate-ms") {
    const v = Math.max(0, Math.min(10000, Math.round(Number(p.value) || 0)));
    saveScope({ rateLimitMs: v });
    return;
  }

  if (eventId === "scope-reset") {
    const next = resetScope();
    if (!next) return notify("恢复默认配置失败", "danger");
    return Object.assign(notify("已恢复默认主动探测配置", "success"), {
      setValues: {
        "scope-allow": (next.allowedHosts || ["*"]).join(", "),
        "scope-deny": (next.denyHosts || []).join(", "),
        "scope-max-app": next.maxRequestsPerApp,
        "scope-max-rule": next.maxRequestsPerRule,
        "scope-rate-ms": next.rateLimitMs,
      },
    });
  }

  /* ---- AI 研判事件 ---- */

  if (eventId === "ai-model") {
    const v = p.value === undefined || p.value === null ? "" : String(p.value);
    writeAiConfig({ model: v });
    return notify(v ? "AI 研判模型已切换：" + v : "AI 研判模型已跟随全局默认", "info");
  }

  if (eventId === "ai-reasoning") {
    const v = p.value === undefined || p.value === null ? "" : String(p.value);
    writeAiConfig({ reasoning: v });
    return notify(v ? "思考强度：" + v : "思考强度已跟随全局默认", "info");
  }

  if (eventId === "ai-review-sel" || eventId === "ai-review") {
    const k = keyOf(payload) || String(values["sel"] || "");
    if (!k) return notify("缺少应用标识", "warning");
    if (!aiReady()) return notify("尚未配置 AI —— 请前往「设置 → AI」配置模型后再研判", "warning");
    const app = getApp(k);
    if (!app) return notify("应用记录已不存在，可能已被清空", "warning");
    const spawned = spawnAiReview([k], app.base + (app.prefix || ""));
    if (!spawned) return notify("该应用 AI 研判任务已在运行中", "neutral");
    return notify("已派发 AI 研判：" + app.base + (app.prefix || ""), "info");
  }

  if (eventId === "ai-review-all") {
    if (!aiReady()) return notify("尚未配置 AI —— 请前往「设置 → AI」配置模型后再研判", "warning");
    const appsNow = listApps(MAX_APPS);
    if (!appsNow.length) return notify("暂无应用可供研判", "neutral");
    const spawned = spawnAiReview(
      appsNow.map((a) => a.appId),
      "全部 " + appsNow.length + " 个应用"
    );
    if (!spawned) return notify("AI 批量研判任务已在运行中", "neutral");
    return notify("已派发 AI 研判：" + appsNow.length + " 个应用", "info");
  }

  /* ---- 导出与清空 ---- */

  if (eventId === "export") {
    const appsNow = listApps(MAX_APPS);
    if (!appsNow.length) return notify("暂无应用可导出", "neutral");
    const rules = loadRules();
    const fpsByApp = {};
    for (const f of knownFps(allFingerprints(MAX_FPS_FETCH), rules)) {
      if (!fpsByApp[f.appId]) fpsByApp[f.appId] = [];
      fpsByApp[f.appId].push(f);
    }
    const r = exportReport(appsNow, fpsByApp, listAiReviews(MAX_FPS_FETCH));
    if (!r.ok) return notify("导出失败：" + r.error, "danger");
    try {
      if (floatsuite.notice && typeof floatsuite.notice.push === "function") {
        floatsuite.notice.push({
          key: "fp:export",
          title: "框架识别报告已导出",
          message: r.md + "（" + r.count + " 个应用 / " + r.findings + " 条漏洞）",
          tone: "success",
          durationMs: 9000,
          onClick: { type: "file", path: r.md },
        });
      }
    } catch (e) {}
    return { notify: "已导出报告：" + r.md + "（" + r.count + " 个应用）", openFile: { relativePath: r.md } };
  }

  if (eventId === "clear-open") {
    return { setValues: { clear_open: true } };
  }

  if (eventId === "clear-cancel") {
    return { setValues: { clear_open: false } };
  }

  if (eventId === "clear-confirm" || eventId === "clear") {
    clearAll();
    patchUiState({ q: "", filter: "all" });
    return Object.assign(notify("已清空全部应用、证据、漏洞与 AI 研判记录", "neutral"), {
      setValues: { sel: "", q: "", filter: "all", clear_open: false },
    });
  }

  /* ---- 批量识别弹窗 ---- */

  if (eventId === "batch-open") {
    return { setValues: { batch_open: true } };
  }

  if (eventId === "batch-close") {
    return { setValues: { batch_open: false } };
  }

  if (eventId === "batch-targets") {
    const v = (p.value === undefined || p.value === null ? "" : String(p.value)).slice(0, 20000);
    if (readUiState().batchText !== v) patchUiState({ batchText: v });
    return;
  }

  if (eventId === "batch-start") {
    const typed = typeof values["batch_targets"] === "string" ? values["batch_targets"] : "";
    const text = typed.trim() ? typed : readUiState().batchText;
    const targets = parseBatchTargets(text);
    if (!targets.length) return notify("请输入至少一个目标（每行一个 host / IP:port / URL）", "warning");
    if (!scope.activeEnabled) return notify("未开启「授权主动验证」，请先前往「配置」Tab 开启", "warning");
    const spawned = spawnBatch(targets);
    if (!spawned) return notify("批量任务派发失败：同一批目标可能已在识别中，请稍后重试", "danger");
    patchUiState({ batchText: String(text).slice(0, 20000) });
    return Object.assign(
      notify("已派发批量识别：" + targets.length + " 个目标", "info"),
      { setValues: { batch_open: false } }
    );
  }

  /* ---- 单目标主动识别 / 重探 / 验证 / 删除 ---- */

  if (eventId === "probe-input") {
    const typed = typeof p.value === "string" ? String(p.value).trim() : "";
    const raw = typed || String(values["probe-target"] || "").trim();
    const t = parseTarget(raw);
    if (!t) return notify("请输入合法的 host、IP:port 或 HTTP(S) URL，如 example.com:8080", "warning");
    const ids = idsOf({ scheme: t.scheme, host: t.host, port: t.port, path: t.path || "/" });
    if (!ids) return notify("目标无效", "warning");
    const gate = checkScope(scope, ids.host);
    if (!gate.allowed || !scope.activeEnabled) {
      return notify(!gate.allowed ? gate.reason : "未开启「授权主动验证」，请先前往「配置」Tab 开启", "warning");
    }
    const spawned = spawnPlan({
      kind: TASK_PROBE,
      taskKey: taskKeyProbe(ids.serviceId),
      appId: ids.appId,
      techId: "",
      manual: true,
      title: "站点识别 " + ids.base + (ids.prefix || ""),
      payload: { scheme: ids.scheme, host: ids.host, port: ids.port, path: ids.path, prefix: ids.prefix, triggeredBy: "manual" },
    });
    if (!spawned) return notify("该目标已在识别中：" + ids.base + (ids.prefix || ""), "neutral");
    return notify("已派发后台识别：" + ids.base + (ids.prefix || ""), "info");
  }

  if (eventId === "reprobe" || eventId === "reprobe-sel") {
    const k = keyOf(payload) || String(values["sel"] || "");
    const app = k ? getApp(k) : null;
    if (!app) return notify("应用记录已不存在，可能已被清空", "warning");
    const gate = checkScope(scope, app.host);
    if (!gate.allowed || !scope.activeEnabled) {
      return notify(!gate.allowed ? gate.reason : "未开启「授权主动验证」，请先前往「配置」Tab 开启", "warning");
    }
    const spawned = spawnPlan({
      kind: TASK_PROBE,
      taskKey: taskKeyProbe(app.serviceId),
      appId: app.appId,
      techId: "",
      manual: true,
      title: "站点识别 " + app.base + (app.prefix || ""),
      payload: {
        scheme: app.scheme,
        host: app.host,
        port: app.port,
        path: app.prefix ? app.prefix + "/" : "/",
        prefix: app.prefix || "",
        triggeredBy: "manual",
      },
    });
    if (!spawned) return notify("该目标已在识别中：" + app.base + (app.prefix || ""), "neutral");
    return notify("已派发后台识别：" + app.base + (app.prefix || ""), "info");
  }

  if (eventId === "verify-app" || eventId === "verify-sel") {
    const k = keyOf(payload) || String(values["sel"] || "");
    const app = k ? getApp(k) : null;
    if (!app) return notify("应用记录已不存在，可能已被清空", "warning");
    const rules = loadRules();
    const fps = knownFps(getFingerprints(app.appId), rules);
    let spawned = 0;
    const blocked = [];
    for (const fp of fps) {
      const decision = planForFingerprint(app, fp, rules, scope, Date.now());
      for (const plan of decision.plans) {
        if (spawnPlan(Object.assign({}, plan, { manual: true }))) spawned++;
      }
      for (const b of decision.blocked) if (blocked.indexOf(b) < 0) blocked.push(b);
    }
    if (spawned > 0) return notify("已派发 " + spawned + " 个验证/检测任务", "info");
    return notify(blocked.length ? "未派发：" + blocked.slice(0, 3).join("；") : "当前结论无需再验证（已确认或无疑似）", "warning");
  }

  if (eventId === "del-one") {
    const k = keyOf(payload);
    if (!k) return notify("缺少应用记录", "warning");
    if (!deleteApp(k)) return notify("删除失败：" + k, "danger");
    const out = notify("已删除记录 " + k, "neutral");
    if (String(values["sel"] || "") === k) return Object.assign(out, { setValues: { sel: "" } });
    return out;
  }
}

/* ---------------- 后台任务派发与执行 ---------------- */

function spawnBatch(targets) {
  const list = Array.isArray(targets) ? targets : [];
  if (!list.length) return null;
  const dedupe = "fp-batch|" + list.length + "|" + list.slice(0, 3).join(",");
  try {
    return floatsuite.task.spawn(
      TASK_BATCH,
      { targets: list },
      {
        title: "批量识别 · " + list.length + " 个目标",
        dedupeKey: dedupe,
        timeoutMs: Math.min(6 * 3600 * 1000, Math.max(180000, list.length * 45000)),
      }
    );
  } catch (e) {
    return null;
  }
}

function spawnAiReview(appIds, label) {
  const ids = Array.isArray(appIds) ? appIds.filter(Boolean) : [];
  if (!ids.length) return null;
  try {
    return floatsuite.task.spawn(
      TASK_AI,
      { appIds: ids },
      {
        title: "AI 研判 · " + String(label || "应用"),
        dedupeKey: "fp-ai:" + (ids.length === 1 ? ids[0] : "all"),
        timeoutMs: 1800000,
      }
    );
  } catch (e) {
    return null;
  }
}

async function handleAiReviewTask(pl, task) {
  if (!aiReady()) {
    task.log("尚未配置 AI（设置 → AI），无法研判");
    return { error: "ai-not-configured" };
  }
  const ids = Array.isArray(pl.appIds) ? pl.appIds : [];
  const appsList = [];
  for (const id of ids) {
    const a = getApp(String(id));
    if (a) appsList.push(a);
  }
  if (!appsList.length) {
    task.log("没有可研判的应用记录");
    return { reviewed: 0, failed: 0 };
  }

  const rules = loadRules();
  const aiCfg = readAiConfig();
  const total = appsList.length;
  let okCount = 0;
  let failCount = 0;
  let firstRiskId = null;

  task.log("AI 研判开始：共 " + total + " 个应用" + (aiCfg.model ? "（模型 " + aiCfg.model + "）" : "（跟随全局默认模型）"));

  for (let i = 0; i < total; i++) {
    const app = appsList[i];
    if (task && typeof task.isCancelled === "function" && task.isCancelled()) {
      task.log("任务已取消，已完成 " + okCount + " 个");
      break;
    }
    const label = String(app.base || "") + String(app.prefix || "");
    try {
      task.progress(i, total, "研判 " + label);
    } catch (e) {}
    const fps = knownFps(getFingerprints(app.appId), rules);
    const findings = listFindings(app.appId, 10);
    const params = listAppParams(app.appId, 20);
    const out = await reviewApp(app, fps, findings, params, aiCfg);
    if (out && out.ok && out.review) {
      saveAiReview(app.appId, out.review);
      okCount++;
      if (out.review.verdict === "risk" && firstRiskId === null) firstRiskId = app.appId;
      const vm = verdictMeta(out.review.verdict);
      task.log("[" + vm.label + "] " + label + " — " + String(out.review.risk || "").slice(0, 90));
      uiRefresh();
    } else {
      failCount++;
      task.log("✗ " + label + " 研判失败：" + String((out && out.error) || "未知错误"));
    }
    try {
      task.progress(i + 1, total, "已研判 " + (i + 1) + "/" + total);
    } catch (e) {}
  }

  if (okCount > 0) {
    try {
      if (floatsuite.notice && typeof floatsuite.notice.push === "function") {
        floatsuite.notice.push({
          key: "fp:ai",
          title: "AI 研判完成（" + okCount + "/" + total + "）",
          message: "已完成 AI 研判" + (failCount ? "，失败 " + failCount + " 个" : "") + "；点此查看结果",
          tone: firstRiskId ? "danger" : "info",
          durationMs: 9000,
          onClick: { type: "plugin", event: "focus-app", payload: firstRiskId || appsList[0].appId },
        });
      }
    } catch (e) {}
  }

  try {
    task.progress(total, total, "AI 研判完成 · 成功 " + okCount + " / 失败 " + failCount, { force: true });
  } catch (e) {}
  return { reviewed: okCount, failed: failCount };
}

export async function onTask(name, payload, task) {
  const pl = payload && typeof payload === "object" ? payload : {};
  try {
    if (name === TASK_PROBE) return await handleProbeTask(pl, task);
    if (name === TASK_VERIFY) return handleVerifyTask(pl, task);
    if (name === TASK_POC) return handlePocTask(pl, task);
    if (name === TASK_AI) return handleAiReviewTask(pl, task);
    if (name === TASK_BATCH) return await handleBatchTask(pl, task);
  } catch (e) {
    const err = errText(e);
    try {
      publishTaskFailed(pl.appId || "", name + "|" + (pl.techId || pl.pocId || ""), name, err);
    } catch (_) {}
    return { error: err };
  }
  return null;
}

/* ---------------- 全局搜索 ---------------- */

function techIdsForQuery(q, rules) {
  const out = [];
  for (const fw of (rules && rules.frameworks) || []) {
    if (!fw) continue;
    const id = String(fw.id || "").toLowerCase();
    if (!id) continue;
    const name = String(fw.name || "").toLowerCase();
    const cat = String(fw.category || "").toLowerCase();
    if (
      id.indexOf(q) >= 0 ||
      q.indexOf(id) >= 0 ||
      (name && (name.indexOf(q) >= 0 || q.indexOf(name) >= 0)) ||
      (cat && cat.indexOf(q) >= 0)
    ) {
      out.push(id);
      if (out.length >= 200) break;
    }
  }
  return out;
}

export function onSearch(query, ctx) {
  const q = String(query || "").trim().toLowerCase();
  if (!q) return [];
  const limit = Math.max(1, Math.min(Number((ctx && ctx.limit) || 20), 50));
  const rules = loadRules();
  const appLimit = Math.min(limit, 20);

  const seen = Object.create(null);
  const apps = [];
  const pushApps = (list) => {
    for (const a of list || []) {
      if (!a || seen[a.appId] || apps.length >= appLimit) continue;
      seen[a.appId] = 1;
      apps.push(a);
    }
  };
  pushApps(searchApps(q, appLimit));
  pushApps(searchAppsByTechQuery(q, appLimit));
  pushApps(searchAppsByTech(techIdsForQuery(q, rules), appLimit));
  for (const f of FILTERS) {
    if (f.value !== "all" && f.label.toLowerCase() === q) pushApps(searchApps(f.value, appLimit));
  }

  const findings = searchFindings(q, 10);

  const out = [];
  for (const app of apps) {
    const fps = knownFps(getFingerprints(app.appId), rules);
    const verdict = verdictOf(fps, rules);
    out.push({
      title: app.base + (app.prefix || "") + " → " + (verdictLineOf({ verdict: verdict, findings: 0 }) || "未识别"),
      subtitle: "框架主动识别 · " + app.appId,
      snippet: evidenceTextOf(verdict).slice(0, 160),
      eventId: "focus-app",
      payload: app.appId,
    });
  }
  for (const f of findings.slice(0, 5)) {
    out.push({
      title: "漏洞：" + f.title,
      subtitle: "框架主动识别 · " + f.appId,
      snippet: String(f.detail || "").slice(0, 160),
      eventId: "focus-app",
      payload: f.appId,
    });
  }
  return out.slice(0, limit);
}
