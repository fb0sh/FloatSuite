// plugin: framework-fingerprint.plugin
// 架构（事件驱动 · 被动与主动分离）：
//   package.json（清单/拦截范围/右键菜单）
//   index.js（钩子编排 + 页面）
//   lib/target.js（Asset/Service/Application 三级 ID）      lib/store.js（资产/证据/检测/审计/任务 持久层）
//   lib/signals.js（响应解析/脱敏/信号匹配）                 lib/fingerprint.js（被动指纹 + 置信度聚合 + 状态）
//   lib/rules.js（rules.json 规则编译 + 统一被动规则 IR）   lib/scope.js（授权范围闸门）
//   lib/bus.js（Event Bus）                                  lib/pipeline.js（被动事件流水线）
//   lib/scheduler.js（任务调度/去重/预算/生命周期）           lib/engine.js（主动验证 + POC 执行）
//   lib/diff.js（差分/回显探测判定原语：基线 vs 变异）        rules.json（Shiro/Struts2 主动验证 + POC 规则表）
//   lib/fingerdb.js（finger-important.json 加载/编译 → 关键词规则 IR + favicon hash 表）
//   lib/favicon.js（主动 GET /favicon.ico → SDK faviconHash → 查指纹库整类确认 CMS）
//   预算模型：应用池 scope.maxRequestsPerApp → 框架份额 perRule×3 → 单规则子预算 scope.maxRequestsPerRule
//   v7.0 能力：
//     · 被动：rules.json 正则信号 + 指纹库关键词（body/title/header，同条目关键词 AND，isImportant 决定
//       88 确认 / 60 疑似）由 lib/rules.js 编译进同一个 rules.passive 规则集，扫描只有
//       lib/fingerprint.js scanPassivePart 一个入口（regex / keyword 两种 matcher）；fingerdb 结果与框架信号
//       一并进既有的 bodyHash 缓存与命中签名复用；
//     · 主动：favicon hash 一次请求确认整类 CMS / 安全设备 / VPN；指纹库条目（cms:<名称>）的「验证」
//       退化为同一趟 favicon 回查；Shiro / Struts2 仍走 rules.json 三段式差分 / 回显 / expect 验证；
//   性能（见 lib/pipeline.js，已接 SDK v2.6）：代理热路径三级背压 —— 一级用宿主原生摘要
//     res.headerHash / res.bodyHash 做 15s 快键（不读响应头对象、不解压、不跑正则、不查库）→ 二级按
//     分段扫描（body 段按 bodyHash 全局缓存、headers 段每次跑）比规则命中签名 → 三级才落库；
//     scope.json 1s TTL 内存缓存（UI 路径直读盘）；应用登记 60s 内存缓存；自动识别在途上限 4 个
//     （饱和延后 60s，不排队），跨线程/跨池去重用 floatsuite.cache.setIfAbsent 原子认领；
//     render 每行只算一次主结论；差分相似度只归一化一次；响应头走 signals.headerView 单次读取视图
//   页面（v7.0，极简紧凑）：顶栏两行（输入 + 识别/清空；开关 + 筛选下拉 + 页面内搜索框 + 一行策略摘要）；
//     应用表 3 列（应用 / 结论·首要证据 / 最近，行操作 重探·验证·删除）；点开某行后一张 card 展示结论徽标 +
//     一组紧凑 kv（结论/指纹/入口/参数/流量/应用 + 其他线索 + UNKNOWN 假设）+ 证据表 + 漏洞表（有才显示）；
//     检测与主动请求记录收进默认收起的折叠面板；整页仍在 ui.scroll 内可滚动。
//   搜索：页面内 q 只在 render 里内存过滤已有行（不查库）；全局 onSearch 走三路只读查询合并
//     （地址/路径/状态 + 技术名反查 fingerprints + 筛选词）+ 漏洞 SQL 全文匹配（title/poc_id/detail/evidence）。

import {
  appPrefix,
  errText,
  idsOf,
  isPagePath,
  keyOf,
  normalizeTarget,
  parseTarget,
  pathnameOf,
  siteLabel,
} from "./lib/target.js";
import { findFramework, hasTech, loadRules, pocsForTech } from "./lib/rules.js";
import { checkScope, loadScope, saveScope } from "./lib/scope.js";
import { applyActiveResult, summaryOf, verdictOf } from "./lib/fingerprint.js";
import { probeFavicon } from "./lib/favicon.js";
import { portOpen, runActiveRules, runPoc } from "./lib/engine.js";
import {
  getBus,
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
  findingCountByApp,
  getApp,
  getFingerprint,
  getFingerprints,
  getService,
  hasFinding,
  listApps,
  listAppParams,
  listAudit,
  listChecks,
  listEvidence,
  listFindings,
  listTasksLog,
  markServiceProbe,
  readDb,
  searchApps,
  searchAppsByTech,
  searchFindings,
  writeFingerprint,
} from "./lib/store.js";

const ui = floatsuite.ui;
const PLUGIN_NAME = "框架主动识别";
const PLUGIN_VERSION = "7.1.0";

const TRACE_MAX = 80;
const TRACE_CHARS = 8000;
const MAX_APPS = 200;
const PROBE_COOLDOWN_MS = 10 * 60 * 1000; // 同一服务 10 分钟内不重复自动识别
const UI_FILE = "ui.json";

const FILTERS = [
  { value: "all", label: "全部" },
  { value: "finding", label: "漏洞" },
  { value: "confirmed", label: "已确认" },
  { value: "suspected", label: "疑似" },
  { value: "unknown", label: "未识别" },
];

// 预热：模块加载时就把 rules.json + 指纹库（finger-important.json）编译进本 VM 缓存，
// 这样首次解析 ~1MB JSON 不会落在 onResponse 的 200ms 热路径预算里（每个执行池各一次）。
try {
  loadRules();
} catch (e) {}

/* ---------------- 小工具 ---------------- */

function uiRefresh() {
  try {
    if (ui && typeof ui.refresh === "function") ui.refresh();
  } catch (e) {}
}

function notify(message, tone, title) {
  // SDK v2.6 跨模块动作对象只接受字符串 notify（状态栏）或结构化 notice（右下角通知卡片）。
  // 旧式 { notify: { title, message, tone } } 会被宿主忽略，这里统一改用 notice。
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

function relTime(delta) {
  let ms = delta;
  if (ms < 0) ms = 0;
  const s = Math.floor(ms / 1000);
  if (s < 5) return "刚刚";
  if (s < 60) return s + " 秒前";
  const m = Math.floor(s / 60);
  if (m < 60) return m + " 分钟前";
  const h = Math.floor(m / 60);
  if (h < 24) return h + " 小时前";
  return Math.floor(h / 24) + " 天前";
}

function stampText(ts) {
  return ts ? relTime(Date.now() - ts) : "";
}

function validFilter(v) {
  for (const f of FILTERS) if (f.value === v) return v;
  return "all";
}

// 筛选值对应的中文标签（页面搜索要能用「已确认」「疑似」这类词命中）
function kindLabelOf(kind) {
  for (const f of FILTERS) if (f.value === kind) return f.label;
  return "";
}

function readUiState() {
  try {
    const s = floatsuite.data.readJson(UI_FILE, null);
    if (s && typeof s === "object") {
      return {
        filter: validFilter(String(s.filter || "all")),
        selected: String(s.selected || ""),
        q: String(s.q || "").slice(0, 60),
      };
    }
  } catch (e) {}
  return { filter: "all", selected: "", q: "" };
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
    // 目标级限速：两次请求之间至少间隔 rateMs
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

// 任务目标：应用前缀并入 base，所有探测都落在应用边界内
function targetForTask(payload, ids) {
  const t = normalizeTarget({ scheme: payload.scheme, host: payload.host, port: payload.port, triggeredBy: payload.triggeredBy });
  if (!t) return null;
  t.appId = ids.appId;
  t.prefix = payload.prefix || "";
  if (t.prefix) t.base = ids.base + t.prefix;
  // 代表性页面路径：差分/回显类探测优先落在真实观测到的页面上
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

  let fp = applied.fp;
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

/* ---------------- 任务一：站点识别（主动探测，保留原右键/输入口） ---------------- */

// 指纹库条目（id = "cms:<名称>"，来自 finger-important.json）在 rules.json 里没有主动验证规则：
// 主动「验证」就退化成一次 GET /favicon.ico，用 hash 回查该 CMS 是否命中（命中即确认 / 疑似）。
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


function handleProbeTask(payload, task) {
  const ids = idsOf({ scheme: payload.scheme, host: payload.host, port: payload.port, path: payload.prefix || "/" });
  if (!ids) return { error: "无效目标" };

  const key = taskKeyProbe(ids.serviceId);
  const claim = claimTask(key, TASK_PROBE, ids.appId, "");
  const run = makeRun(task);
  const scope = loadScope();
  const rules = loadRules();
  run.setRate(scope.rateLimitMs);
  run.log("开始识别 " + ids.base + (payload.triggeredBy ? "（" + payload.triggeredBy + "）" : ""));

  const gate = checkScope(scope, ids.host);
  if (!gate.allowed || !scope.activeEnabled) {
    const reason = !gate.allowed ? gate.reason : "未开启「授权主动验证」";
    run.log("已阻止：" + reason);
    recordCheck(ids.appId, "probe:" + ids.serviceId, "verify", "blocked", reason, 0);
    finishTask(key, TASK_PROBE, ids.appId, "", "cancelled", claim.attempts, reason);
    return { blocked: true, reason: reason };
  }

  const t = targetForTask(payload, ids);
  const open = portOpen(t);
  markServiceProbe(ids, open, Date.now());
  run.log("端口 " + ids.port + (open ? " 开放" : " 未探测到开放"));

  const budget = budgetFor({ appId: ids.appId }, scope);
  const perRule = Math.max(1, Number(scope.maxRequestsPerRule) || 6);
  // 整个应用一次识别只有一个预算池；每个框架只能从池里取 min(池剩余, perRule×3)，
  // 并在框架内部按 perRule 给每条规则再切子预算（见 engine.runActiveRules）
  // 规则表只有 Shiro(1 条) + Struts2(6 条)，perRule×3 刚好让 Struts2 的固定路径 + diff + echo 规则都跑得完
  const pool = { remaining: Math.min(budget.remaining, Math.max(perRule * 3, Number(scope.maxRequestsPerApp) || 24)) };
  if (pool.remaining <= 0) {
    finishTask(key, TASK_PROBE, ids.appId, "", "cancelled", claim.attempts, "预算用尽");
    return { blocked: true, reason: "本应用请求预算已用尽", appId: ids.appId };
  }
  run.log("识别预算：" + pool.remaining + " 次请求（单规则上限 " + perRule + "）");

  const list = rules.activeFrameworks || (rules.frameworks || []).filter((fw) => fw && fw.enabled !== false && fw.active && fw.active.length);
  let reached = false;
  const hits = [];
  const softHits = [];

  // favicon hash 先探一步：指纹库里占比最高的就是 favicon 指纹（几乎不受改版 / 语言影响），
  // 一次 GET /favicon.ico 就能确认整类 CMS / 安全设备 / VPN；之后规则框架的主动验证照常跑。
  if (pool.remaining > 0 && !run.cancelled()) {
    run.log("favicon 指纹探测 → " + t.base + "/favicon.ico");
    let fr = null;
    try {
      fr = probeFavicon(t, run, rules.probeDefaults, pool);
    } catch (e) {
      fr = null;
      run.log("favicon 探测异常：" + errText(e));
    }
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
    } else if (fr && fr.detail) {
      run.log("  " + fr.detail);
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
      // 按阈值分层：达到 confirmAt 才算「命中」，只到 suspectAt 的记「疑似」（不再混进结果列表）
      const isConfirmed = !!(fp && fp.status === "confirmed");
      if (isConfirmed) hits.push(fw.name);
      else softHits.push(fw.name);
      run.log((isConfirmed ? "命中 " : "疑似 ") + fw.name + "：" + (res.detail || ""));
    } else {
      const status = res.reached === false ? "failed" : "negative";
      recordCheck(ids.appId, res.checkId || "verify:" + fw.id, "verify", status, res.detail || "", res.requests || 1);
    }
  }

  if (t.schemeHint) {
    run.log("提示：端口 " + ids.port + " 实际是 " + String(t.schemeHint).toUpperCase() + "，已按 " + t.base + " 识别");
  }
  if (!reached && !hits.length && !softHits.length) {
    run.log(open ? ids.host + ":" + ids.port + " 端口开放但无 HTTP 应答" : ids.host + ":" + ids.port + " 端口不可达");
  }

  const cancelled = run.cancelled();
  const state = cancelled ? "cancelled" : "completed";
  finishTask(key, TASK_PROBE, ids.appId, "", state, claim.attempts, cancelled ? "已取消" : "");
  const tail = [];
  if (hits.length) tail.push("命中 " + hits.join(" / "));
  if (softHits.length) tail.push("疑似 " + softHits.join(" / "));
  run.log(ids.base + " 识别结束：" + (tail.length ? tail.join("；") : "未识别"));
  run.progress(list.length, list.length, "完成", { force: true });

  if (cancelled) publishTaskFailed(ids.appId, key, TASK_PROBE, "已取消");
  uiRefresh();
  return { appId: ids.appId, reached: reached, hits: hits, suspected: softHits, trace: run.trace() };
}

/* ---------------- 任务二：指纹验证（suspected / unknown → confirmed 或阴性假设） ---------------- */

function handleVerifyTask(payload, task) {
  const ids = idsOf({ scheme: payload.scheme, host: payload.host, port: payload.port, path: payload.prefix || "/" });
  if (!ids) return { error: "无效目标" };
  const techId = String(payload.techId || "");
  const key = taskKeyVerify(ids.appId, techId);
  const claim = claimTask(key, TASK_VERIFY, ids.appId, techId);
  const run = makeRun(task);
  const scope = loadScope();
  const rules = loadRules();
  const fw = findFramework(rules, techId);
  run.setRate(scope.rateLimitMs);

  if (!fw) {
    finishTask(key, TASK_VERIFY, ids.appId, techId, "failed", claim.attempts, "未知框架规则：" + techId);
    publishTaskFailed(ids.appId, key, TASK_VERIFY, "未知框架规则");
    return { error: "未知框架规则：" + techId };
  }

  run.log("指纹验证 " + fw.name + " → " + ids.base + (payload.prefix || ""));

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
  // 单框架验证池：每条规则上限 perRule，框架总量 perRule×3（差分/回显类规则各需 ≥2 次请求，还可能要跟跳转）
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

/* ---------------- 任务三：漏洞检测（POC Engine，需已确认技术 + 审批） ---------------- */

function handlePocTask(payload, task) {
  const ids = idsOf({ scheme: payload.scheme, host: payload.host, port: payload.port, path: payload.prefix || "/" });
  if (!ids) return { error: "无效目标" };
  const pocId = String(payload.pocId || "");
  const techId = String(payload.techId || "");
  const key = "poc|" + ids.appId + "|" + pocId;
  const claim = claimTask(key, TASK_POC, ids.appId, techId);
  const run = makeRun(task);
  const scope = loadScope();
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
  let res = { hit: false, requests: 0, detail: "未执行" };
  try {
    res = runPoc(poc, t, run, { headers: rules.probeDefaults.headers, cookies: {}, proxy: rules.probeDefaults.proxy, timeoutMs: rules.probeDefaults.timeoutMs, readIdleTimeoutMs: rules.probeDefaults.readIdleTimeoutMs, maxResponseBytes: rules.probeDefaults.maxResponseBytes }, b) || res;
  } catch (e) {
    res = { hit: false, requests: 0, detail: "检测异常：" + errText(e) };
    run.log(res.detail);
  }

  recordCheck(ids.appId, poc.id, "poc", res.hit ? "hit" : "negative", res.detail || "", res.requests || 1);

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
          });
        } else {
          floatsuite.notify(message, tone);
        }
      } catch (e) {}
    }
  } else {
    run.log("阴性 " + poc.id + "：" + (res.detail || ""));
  }

  const cancelled = run.cancelled();
  finishTask(key, TASK_POC, ids.appId, techId, cancelled ? "cancelled" : "completed", claim.attempts, cancelled ? "已取消" : "");
  run.progress(1, 1, "完成", { force: true });
  uiRefresh();
  return { appId: ids.appId, pocId: poc.id, hit: !!res.hit, severity: poc.severity, detail: res.detail || "", trace: run.trace() };
}

/* ---------------- 页面 ---------------- */

// 只保留当前规则表覆盖的技术的指纹：规则表里已删除的旧技术（历史数据库里的残留记录）
// 不再参与结论排序、详情展示与验证派发——否则旧的 Jetty/WordPress 记录会抢走主结论
function knownFps(fps, rules) {
  const r = rules || loadRules();
  return (Array.isArray(fps) ? fps : []).filter((f) => f && hasTech(r, String(f.techId)));
}

function rowKindOf(fps, findings, verdict) {
  if (findings > 0) return "finding";
  for (const f of fps || []) if (f && f.status === "confirmed") return "confirmed";
  return verdict && verdict.primary ? "suspected" : "unknown";
}

// 单行走廊文案：由已算好的 verdict 直接派生（每行只算一次 verdictOf，避免重复排序/建索引）
function verdictLineOf(verdict) {
  const p = verdict && verdict.primary;
  if (!p) return "";
  return p.techName + " " + p.confidence + (p.status === "confirmed" ? "" : "（疑似）");
}

// 行态 → 视觉色调（表格行与详情徽标共用，避免两处各写一遍分支）
function rowToneOf(kind) {
  return kind === "finding" ? "danger" : kind === "confirmed" ? "success" : kind === "suspected" ? "info" : "default";
}

function verdictTextOf(app, verdict, findings) {
  if (app.state === "pending") return "识别中…";
  const parts = [];
  if (findings > 0) parts.push("发现 " + findings + " 项");
  if (verdict && verdict.primary) {
    // 一个目标只给一条主结论（表格里不并列第二个技术名），其他线索收进「应用详情 → 其他线索」
    parts.push(verdictLineOf(verdict));
  } else {
    parts.push(app.hasJava ? "未识别（Java 栈）" : "未识别");
  }
  return parts.join(" | ");
}

// 主结论自己的首要证据（不带技术名前缀，供表格「结论 · 首要证据」单格拼接）
function evidenceOf(verdict) {
  const v = verdict || { primary: null, others: [] };
  if (v.primary) {
    const ev = (v.primary.evidence || [])[0];
    if (ev && ev.detail) return String(ev.detail).slice(0, 90);
  }
  // 没有主结论时，展示 UNKNOWN 假设文案（如仅见 Java 栈线索）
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

// 表格「结论」列：主结论（含漏洞计数）+ 首要证据压成一格，与 3 列主表配合
function verdictCellOf(x) {
  const head = verdictTextOf(x.app, x.verdict, x.findings);
  const ev = evidenceOf(x.verdict);
  return ev ? head + "  ·  " + ev : head;
}

// 页面内搜索（纯内存，最多 200 行）：命中 应用/入口路径/结论文案/首要证据/技术名/筛选词
function matchesAppQuery(x, q) {
  const app = x.app;
  const hay = [
    app.appId,
    app.base,
    app.prefix || "",
    (app.paths || []).join(" "),
    verdictTextOf(app, x.verdict, x.findings),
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

  const apps = listApps(MAX_APPS);
  const rulesNow = loadRules();
  const fpsAll = allFingerprints(600);
  const fpByApp = {};
  for (const f of fpsAll) {
    if (!f) continue;
    if (!hasTech(rulesNow, String(f.techId))) continue; // 规则表已移除的旧技术记录不再参与展示
    if (!fpByApp[f.appId]) fpByApp[f.appId] = [];
    fpByApp[f.appId].push(f);
  }
  const findingCounts = findingCountByApp();

  // 每行只算一次主结论（verdictOf），结论文案与首要证据都从它派生
  const annotated = apps.map((app) => {
    const fps = fpByApp[app.appId] || [];
    const findings = Number(findingCounts[app.appId] || 0);
    const verdict = verdictOf(fps, rulesNow);
    return { app: app, fps: fps, findings: findings, verdict: verdict, kind: rowKindOf(fps, findings, verdict) };
  });

  const counts = { total: annotated.length, finding: 0, confirmed: 0, suspected: 0, unknown: 0 };
  for (const x of annotated) counts[x.kind] = (counts[x.kind] || 0) + 1;

  const filter = validFilter(String(values["filter"] || view.filter || "all"));
  // 页面内搜索：只在内存里过滤这几行，不额外查库（q 为空时整段跳过）
  const q = String(values["q"] || view.q || "").trim().toLowerCase();
  let visible = filter === "all" ? annotated : annotated.filter((x) => x.kind === filter);
  if (q) visible = visible.filter((x) => matchesAppQuery(x, q));
  const selectedId = view.selected;
  const selected = selectedId ? annotated.filter((x) => x.app.appId === selectedId)[0] || null : null;

  const rows = visible.map((x) => {
    const app = x.app;
    return {
      id: app.appId,
      tone: rowToneOf(x.kind),
      cells: {
        app: app.base + (app.prefix || ""),
        verdict: verdictCellOf(x),
        time: stampText(app.updatedAt || app.lastSeen),
      },
      payload: app.appId,
      context: appContext(app),
      actions: [
        { id: "reprobe", label: "重探", payload: app.appId },
        { id: "verify-app", label: "验证", payload: app.appId },
        {
          id: "del-one",
          label: "删除",
          variant: "danger",
          payload: app.appId,
          confirm: "删除 " + app.base + (app.prefix || "") + " 的识别与检测记录？",
        },
      ],
    };
  });

  const filterOptions = FILTERS.map((f) => {
    const n = f.value === "all" ? counts.total : Number(counts[f.value] || 0);
    return { value: f.value, label: n > 0 ? f.label + " " + n : f.label };
  });

  const body = [];

  // 顶栏两行：输入/操作 + 策略（开关 + 筛选 + 摘要）
  body.push(
    ui.row(
      [
        ui.input("probe-target", {
          placeholder: "目标：example.com / 10.0.0.1:8080 / https://host:8443/app",
          value: values["probe-target"] || "",
          submitEvent: "probe-input",
        }),
        ui.button("probe-input", "开始识别", { variant: "primary" }),
        ui.button("clear", "清空", { variant: "ghost", confirm: "清空全部资产、证据与检测记录？" }),
      ],
      { gap: 8 }
    )
  );

  body.push(
    ui.row(
      [
        {
          type: "switch",
          id: "scope-active",
          label: "授权主动验证",
          checked: !!scope.activeEnabled,
          event: "toggle-active",
        },
        {
          type: "switch",
          id: "scope-state",
          label: "允许状态变更",
          checked: !!scope.allowStateChanging,
          event: "toggle-state",
        },
        ui.select("filter", filterOptions, { value: filter, event: "filter", stateKey: "filter", width: 110 }),
        ui.input("q", {
          placeholder: "搜索 应用/技术/路径",
          value: typeof values["q"] === "string" ? values["q"] : view.q,
          changeEvent: "q",
          stateKey: "q",
        }),
        {
          type: "text",
          text:
            "范围 " + (scope.allowedHosts && scope.allowedHosts.length ? scope.allowedHosts.join(",") : "*") +
            " · " + scope.maxRequestsPerApp + "/时 · 限速 " + scope.rateLimitMs + "ms · 冷却 " +
            Math.round(scope.verifyCooldownMs / 1000) + "s",
          muted: true,
        },
      ],
      { gap: 10 }
    )
  );

  body.push(
    ui.table(
      [
        { key: "app", title: "应用（服务 + 路径前缀）", mono: true, width: 250 },
        { key: "verdict", title: "结论 · 首要证据" },
        { key: "time", title: "最近", width: 92 },
      ],
      rows,
      {
        id: "apps",
        emptyText: apps.length
          ? q
            ? "没有匹配「" + q + "」的应用（清空搜索框即可看到全部）"
            : "当前筛选下没有应用"
          : "暂无应用：流经 FloatSuite 的站点会自动登记并按规则做被动识别，也可在上方手动输入目标识别",
        selectedId: selected ? selected.app.appId : undefined,
        selectEvent: "select-app",
      }
    )
  );

  if (selected) {
    const app = selected.app;
    // 证据去重：反复请求会写出多条完全相同的观察，同 (技术/来源/规则/置信/说明) 只留最新一条
    const evidenceRows = [];
    const evSeen = {};
    for (const e of listEvidence(app.appId, null, 20)) {
      const k = e.techId + "|" + e.source + "|" + e.ruleId + "|" + e.confidence + "|" + e.detail;
      if (evSeen[k]) continue;
      evSeen[k] = 1;
      evidenceRows.push({
        id: "ev-" + e.id,
        cells: {
          tech: e.techId,
          rule: (e.source === "active" ? "主动" : e.source === "poc" ? "漏洞" : "被动") + " · " + e.ruleId,
          confidence: String(e.confidence),
          detail: e.detail,
          time: stampText(e.createdAt),
        },
      });
    }
    const checkRows = listChecks(app.appId, 12).map((c) => ({
      id: "ck-" + c.checkId,
      cells: {
        check: c.checkId,
        kind: c.kind,
        status: c.status === "hit" ? "命中" : c.status === "negative" ? "阴性" : c.status === "blocked" ? "已阻止" : c.status,
        attempts: String(c.attempts),
        detail: c.detail,
        time: stampText(c.lastAt),
      },
    }));
    const findingRows = listFindings(app.appId, 10).map((f) => ({
      id: "fd-" + f.id,
      tone: "danger",
      cells: {
        severity: f.severity,
        title: f.title,
        detail: f.detail,
        time: stampText(f.createdAt),
      },
    }));
    const audit = listAudit(app.appId, 14);
    const auditText = audit.length
      ? audit
          .map((a) => {
            const ts = new Date(a.at);
            const hh = String(ts.getHours()).padStart(2, "0") + ":" + String(ts.getMinutes()).padStart(2, "0") + ":" + String(ts.getSeconds()).padStart(2, "0");
            return hh + "  " + a.kind.padEnd(6, " ") + "  " + a.method + " " + a.path + "  →  " + (a.status || "失败") + (a.note ? "  (" + a.note + ")" : "");
          })
          .join("\n")
      : "（暂无主动请求记录：被动识别不发包）";
    // 被动观测到的查询参数名（只存名字）：差分/回显类主动验证的候选输入来源
    const observedParams = listAppParams(app.appId, 8);
    // 主结论之外的其他线索（Shiro 已确认而 Struts2 仍为疑似之类）只收进详情，不在表格里并列
    const vv = selected.verdict;
    const otherLeads = (vv.others || [])
      .map((o) => o.techName + " " + o.confidence + (o.status === "confirmed" ? "" : "（疑似）"))
      .join(" / ");

    const hypItems = [];
    const hypSeen = {};
    for (const f of selected.fps) {
      const hyp = f.hypotheses || {};
      for (const k of Object.keys(hyp)) {
        const h = hyp[k] || {};
        const key = f.techName + "·" + k;
        if (hypSeen[key]) continue;
        hypSeen[key] = true;
        hypItems.push({ key: key, value: String(h.detail || h.status || ""), mono: false });
      }
    }

    // 详情区（简化）：一行结论 → 一组紧凑 kv → 证据表；漏洞表有才显示；
    // 检测/审计记录收进默认收起的折叠面板，避免长页面堆叠
    const evidenceTable = {
      type: "table",
      id: "evidence",
      columns: [
        { key: "tech", title: "技术", width: 90 },
        { key: "rule", title: "来源 · 规则", width: 200 },
        { key: "confidence", title: "置信", width: 56 },
        { key: "detail", title: "证据（已脱敏）", mono: true },
        { key: "time", title: "时间", width: 88 },
      ],
      rows: evidenceRows,
      emptyText: "暂无证据",
      maxHeight: 220,
    };
    const checkTable = {
      type: "table",
      id: "checks",
      columns: [
        { key: "check", title: "检测项", width: 160 },
        { key: "status", title: "结论", width: 70 },
        { key: "attempts", title: "次数", width: 56 },
        { key: "detail", title: "说明", mono: true },
        { key: "time", title: "时间", width: 88 },
      ],
      rows: checkRows,
      emptyText: "暂未执行主动验证/漏洞检测（阴性结果只更新对应检测假设，不推翻已有指纹）",
      maxHeight: 200,
    };
    const auditCode = {
      type: "code",
      title: "主动请求审计（仅主动验证/漏洞检测请求，参数与值已脱敏）",
      lang: "text",
      code: auditText,
      copyable: true,
      context: appContext(app),
    };

    // 指纹汇总：被动指纹库一次可能报出多条 CMS，详情里用一行给出「已确认 + 疑似」全貌
    const fpSum = summaryOf(selected.fps);
    const fpParts = [];
    for (const s of fpSum.confirmed) fpParts.push(s);
    for (const s of fpSum.suspected) fpParts.push(s + "（疑似）");
    const fpLine = fpParts.length ? fpParts.join(" / ") + "  ·  共 " + selected.fps.length + " 项" : "—";

    const kvItems = [
      { key: "结论", value: verdictTextOf(app, selected.verdict, selected.findings) },
      { key: "指纹", value: fpLine },
      { key: "入口", value: (app.paths || []).length ? app.paths.join(", ") : "—", mono: true },
      { key: "参数", value: observedParams.length ? observedParams.join(", ") : "—", mono: true },
      {
        key: "流量",
        value:
          String(app.requests || 0) + " 次 · 首次 " + (stampText(app.firstSeen) || "—") + " · 最近 " +
          (stampText(app.updatedAt) || "—"),
      },
      { key: "应用", value: app.appId, mono: true, copyable: true },
    ];
    if (otherLeads) kvItems.push({ key: "其他线索", value: otherLeads });
    for (const h of hypItems) kvItems.push(h);

    const detail = [
      ui.row(
        [
          ui.badge(verdictTextOf(app, selected.verdict, selected.findings), rowToneOf(selected.kind)),
          ui.text(app.appId, { mono: true, muted: true }),
        ],
        { gap: 8 }
      ),
      ui.kv(kvItems),
      evidenceTable,
    ];
    if (findingRows.length) {
      detail.push({
        type: "table",
        id: "findings",
        columns: [
          { key: "severity", title: "级别", width: 70 },
          { key: "title", title: "漏洞", width: 240 },
          { key: "detail", title: "依据", mono: true },
          { key: "time", title: "时间", width: 88 },
        ],
        rows: findingRows,
        maxHeight: 160,
      });
    }
    if (checkRows.length || audit.length) {
      detail.push({
        type: "collapse",
        id: "detail-log",
        title: "检测与主动请求记录（" + checkRows.length + "/" + audit.length + " · 点击展开）",
        defaultOpen: false,
        children: [checkTable, auditCode],
      });
    }
    body.push(ui.card(detail));
  }

  const tasks = (ctx && ctx.tasks) || [];
  let activeTasks = 0;
  for (const tk of tasks) {
    if (!tk) continue;
    if (tk.name !== TASK_PROBE && tk.name !== TASK_VERIFY && tk.name !== TASK_POC) continue;
    const st = String(tk.status || "").toLowerCase();
    if (st !== "done" && st !== "error" && st !== "cancelled") activeTasks++;
  }
  if (activeTasks > 0) {
    // 进度必须默认可见：collapse 的 defaultOpen 在宿主里不生效，改用 card
    body.push(
      ui.card("任务进行中（" + activeTasks + "）", [{ type: "taskList", showFinished: false, maxItems: 5 }])
    );
  }

  const taskLog = listTasksLog(6);
  if (taskLog.length) {
    body.push({
      type: "collapse",
      id: "task-log",
      title: "任务记录（" + taskLog.length + " · 点击展开）",
      defaultOpen: false,
      children: [
        ui.table(
          [
            { key: "task", title: "任务键", mono: true },
            { key: "state", title: "状态 / 次数", width: 140 },
            { key: "error", title: "错误 / 说明", mono: true },
            { key: "time", title: "更新", width: 90 },
          ],
          taskLog.map((t) => ({
            id: t.taskKey,
            cells: {
              task: t.taskKey,
              state: String(t.state || "") + (Number(t.attempts) > 1 ? " ×" + t.attempts : ""),
              error: t.error || "",
              time: stampText(t.updatedAt),
            },
          })),
          { emptyText: "暂无任务记录" }
        ),
      ],
    });
  }

  const info = (ctx && ctx.plugin) || null;
  // 指纹库装载状态直接写在副标题里：没装到（缺 finger-important.json）时一眼可见，不必进详情排查
  const dbInfo = rulesNow.fingerDb;
  const dbSource = dbInfo && dbInfo.source ? String(dbInfo.source).replace(/^(bundle|workspace):/, "") : "";
  const dbText =
    dbInfo && dbInfo.size
      ? "指纹库 " +
        dbInfo.cmsCount +
        " CMS / " +
        dbInfo.keywordCount +
        " 关键词 / " +
        dbInfo.faviconCount +
        " favicon" +
        (dbSource ? "（" + dbSource + "）" : "")
      : "指纹库未加载（需 finger-important.json）";
  // `layout: "full"` 的页面本身不滚动：内容超过一屏会被直接裁掉（表现为「滑不动」）。
  // 整份 body 必须放进 scroll 容器里，由宿主决定可用高度并显示滚动条。
  const content = typeof ui.scroll === "function" ? [ui.scroll(body)] : body;
  return ui.page({
    title: (info && info.name) || PLUGIN_NAME,
    subtitle:
      "v" + ((info && info.version) || PLUGIN_VERSION) + " · " + dbText + " · 被动识别 → 证据落库 → 授权主动验证（Shiro / Struts2 + favicon）",
    layout: "full",
    body: content,
  });
}

/* ---------------- 钩子 ---------------- */

// 自动识别去重：SDK v2.6 `floatsuite.cache` 是 4 个执行池共享的宿主内存缓存（零磁盘 IO、带 TTL、
// `setIfAbsent` 原子认领）。Fast 池多线程各有独立 QuickJS VM，模块级 Map 只在单线程内有效——
// 用 cache 才能做到「同一服务跨线程/跨池只派发一次探测」。cache 不可用（旧版 SDK）时回落本 VM 的 Map，
// 语义保持一致（Map 里存的是过期时间戳）。
const seenServices = new Map(); // fallback: serviceKey -> expireAt
const SEEN_PREFIX = "fpseen:";
const SEEN_MAX = 400;
const AUTO_PROBE_MAX = 4; // 自动识别任务最大在途数（防批量流量把后台任务池打满、拖慢宿主）
const AUTO_RETRY_MS = 60000; // 任务饱和时的重试间隔

function seenCache() {
  try {
    if (floatsuite.cache && typeof floatsuite.cache.setIfAbsent === "function") return floatsuite.cache;
  } catch (e) {}
  return null;
}

// 原子认领：返回 true 表示本次可以继续（不在冷却内，且没有别的线程/池刚认领过同一服务）
function claimSeen(key, ttlMs) {
  const ttl = Math.max(1000, Number(ttlMs) || PROBE_COOLDOWN_MS);
  const c = seenCache();
  if (c) {
    try {
      const r = c.setIfAbsent(SEEN_PREFIX + key, 1, ttl);
      if (typeof r === "boolean") return r; // 非布尔说明宿主语义不符，回落本地 Map
    } catch (e) {}
  }
  const now = Date.now();
  const exp = seenServices.get(key);
  if (exp && exp > now) return false;
  seenServices.set(key, now + ttl);
  if (seenServices.size <= SEEN_MAX) return true;
  // 淘汰最旧的一半（Map 保持插入顺序）：clear() 会一次抹掉全部去重状态，反而让后续请求都去查库
  let i = 0;
  const drop = Math.ceil(SEEN_MAX / 2);
  for (const k of seenServices.keys()) {
    seenServices.delete(k);
    if (++i >= drop) break;
  }
  return true;
}

// 调整占位有效期（后台饱和时把 10 分钟冷却缩短成 60 秒后重试）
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

// 后台在途任务数（本插件的三类任务）：任务池是有限线程，饱和时宁可延后也不排队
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

// 代理热路径：只做内存/主键级判重决定要不要派发「站点识别」，绝不写库
export function onRequest(req) {
  try {
    const ids = idsOf({ scheme: req && req.scheme, host: req && req.host, port: req && req.port, path: req && req.path });
    if (!ids) return;
    const now = Date.now();
    const key = ids.serviceId;
    // 跨线程/跨池原子认领（冷却期内只成功一次）——认领即占位，后续分支早退也不必回滚
    if (!claimSeen(key, PROBE_COOLDOWN_MS)) return;

    const scope = loadScope();
    if (!scope.activeEnabled || !checkScope(scope, ids.host).allowed) return; // 已关闭或不在授权范围：10 分钟内不再回看

    const svc = getService(key);
    // open === -1 说明该服务只是被动登记过（流量时间 ≠ 探测时间），没有探测冷却可言
    if (svc && Number(svc.open) !== -1 && now - Number(svc.updatedAt || 0) < PROBE_COOLDOWN_MS) return;

    if (inflightTasks() >= AUTO_PROBE_MAX) {
      // 后台饱和：不排队、不阻塞代理，把占位缩短为 60 秒后重试
      rescheduleSeen(key, AUTO_RETRY_MS);
      return;
    }

    spawnPlan({
      kind: TASK_PROBE,
      taskKey: taskKeyProbe(key),
      appId: ids.appId,
      techId: "",
      title: "站点识别 " + ids.base,
      payload: { scheme: ids.scheme, host: ids.host, port: ids.port, prefix: "", triggeredBy: "auto" },
    });
  } catch (e) {
    try {
      floatsuite.log.warn("[framework-fingerprint] onRequest 异常：" + errText(e));
    } catch (_) {}
  }
}

// 被动侧：每个响应生成 http.transaction 事件 → 被动指纹 → 证据落库 → 事件调度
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
  if (r && r.host) target = { scheme: r.scheme, host: r.host, port: r.port, prefix: appPrefix(r.path || "/") };
  if (!target) {
    const u = parseTarget((ctx && (ctx.url || ctx.host)) || "");
    if (u) target = { scheme: u.scheme, host: u.host, port: u.port, prefix: "" };
  }
  if (!target) return notify("当前上下文没有可用的目标地址", "warning");

  const ids = idsOf({ scheme: target.scheme, host: target.host, port: target.port, path: target.prefix || "/" });
  if (!ids) return notify("当前上下文没有可用的目标地址", "warning");

  const scope = loadScope({ fresh: true });
  const gate = checkScope(scope, ids.host);
  if (!gate.allowed || !scope.activeEnabled) {
    return notify(!gate.allowed ? gate.reason : "未开启「授权主动验证」，仅被动识别", "warning");
  }

  spawnPlan({
    kind: TASK_PROBE,
    taskKey: taskKeyProbe(ids.serviceId),
    appId: ids.appId,
    techId: "",
    title: "站点识别 " + ids.base,
    payload: { scheme: ids.scheme, host: ids.host, port: ids.port, prefix: "", triggeredBy: "manual" },
  });
  return notify("已派发后台识别：" + ids.base, "info");
}

export function onEvent(eventId, payload, ctx) {
  const p = payload && typeof payload === "object" ? payload : { value: payload };
  const values = (ctx && ctx.values) || {};
  const scope = loadScope({ fresh: true });

  if (eventId === "filter") {
    patchUiState({ filter: validFilter(String(p.value || "all")) });
    return;
  }

  if (eventId === "q") {
    // 页面内搜索：只写入关键字（input.changeEvent 派发 { id, value }），表格在 render 里内存过滤。
    // 输入框是逐键派发，值没变就不落盘（省掉每键一次文件写），值变了才写以触发页面刷新。
    const v = (p.value === undefined || p.value === null ? "" : String(p.value)).slice(0, 60);
    if (readUiState().q !== v) patchUiState({ q: v });
    return;
  }

  if (eventId === "select-app") {
    const k = keyOf(payload);
    if (k) patchUiState({ selected: k });
    return;
  }

  if (eventId === "toggle-active") {
    const next = p.value !== undefined ? !!p.value : !scope.activeEnabled;
    saveScope({ activeEnabled: next });
    return notify(next ? "已开启授权主动验证：命中指纹将按策略派发验证/漏洞检测" : "已暂停主动验证：仅做被动识别", next ? "info" : "warning");
  }

  if (eventId === "toggle-state") {
    const next = p.value !== undefined ? !!p.value : !scope.allowStateChanging;
    saveScope({ allowStateChanging: next });
    return notify(
      next ? "已允许可能改变目标状态的检测（exploit 类 POC 可执行）" : "已收紧审批：exploit 类检测需要重新审批",
      next ? "warning" : "info"
    );
  }

  if (eventId === "clear") {
    clearAll();
    patchUiState({ selected: "", q: "" });
    return notify("已清空全部应用、证据与检测记录", "neutral");
  }

  if (eventId === "probe-input") {
    const typed = typeof p.value === "string" ? String(p.value).trim() : "";
    const raw = typed || String(values["probe-target"] || "").trim();
    const t = parseTarget(raw);
    if (!t) return notify("请输入 host、IP:port 或完整 URL，如 example.com:8080", "warning");
    const ids = idsOf({ scheme: t.scheme, host: t.host, port: t.port, path: "/" });
    if (!ids) return notify("目标无效", "warning");
    const gate = checkScope(scope, ids.host);
    if (!gate.allowed || !scope.activeEnabled) {
      return notify(!gate.allowed ? gate.reason : "未开启「授权主动验证」，仅被动识别", "warning");
    }
    spawnPlan({
      kind: TASK_PROBE,
      taskKey: taskKeyProbe(ids.serviceId),
      appId: ids.appId,
      techId: "",
      title: "站点识别 " + ids.base,
      payload: { scheme: ids.scheme, host: ids.host, port: ids.port, prefix: "", triggeredBy: "manual" },
    });
    return notify("已派发后台识别：" + ids.base, "info");
  }

  if (eventId === "reprobe") {
    const k = keyOf(payload);
    const app = k ? getApp(k) : null;
    if (!app) return notify("应用记录已不存在，可能已被清空", "warning");
    const gate = checkScope(scope, app.host);
    if (!gate.allowed || !scope.activeEnabled) {
      return notify(!gate.allowed ? gate.reason : "未开启「授权主动验证」，仅被动识别", "warning");
    }
    spawnPlan({
      kind: TASK_PROBE,
      taskKey: taskKeyProbe(app.serviceId),
      appId: app.appId,
      techId: "",
      title: "站点识别 " + app.base,
      payload: { scheme: app.scheme, host: app.host, port: app.port, prefix: app.prefix || "", triggeredBy: "manual" },
    });
    return notify("已派发后台识别：" + app.base + (app.prefix || ""), "info");
  }

  if (eventId === "verify-app") {
    const k = keyOf(payload);
    const app = k ? getApp(k) : null;
    if (!app) return notify("应用记录已不存在，可能已被清空", "warning");
    const rules = loadRules();
    const fps = knownFps(getFingerprints(app.appId), rules);
    let spawned = 0;
    const blocked = [];
    for (const fp of fps) {
      const decision = planForFingerprint(app, fp, rules, scope, Date.now());
      for (const plan of decision.plans) {
        if (spawnPlan(plan)) spawned++;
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
    if (readUiState().selected === k) patchUiState({ selected: "" });
    return notify("已删除记录 " + k, "neutral");
  }
}

export function onTask(name, payload, task) {
  const pl = payload && typeof payload === "object" ? payload : {};
  try {
    if (name === TASK_PROBE) return handleProbeTask(pl, task);
    if (name === TASK_VERIFY) return handleVerifyTask(pl, task);
    if (name === TASK_POC) return handlePocTask(pl, task);
  } catch (e) {
    const err = errText(e);
    try {
      publishTaskFailed(pl.appId || "", name + "|" + (pl.techId || pl.pocId || ""), name, err);
    } catch (_) {}
    return { error: err };
  }
  return null;
}

// q → 命中的技术 ID（框架 id / 名称 / 分类 与 q 互为子串：shiro、struts、apache、权限框架…）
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
    }
  }
  return out;
}

// 接入全局搜索：应用（地址/路径/状态/技术名）+ 漏洞发现（SQL 全文匹配，找得到老记录）
export function onSearch(query, ctx) {
  const q = String(query || "").trim().toLowerCase();
  if (!q) return [];
  const limit = Math.max(1, Math.min(Number((ctx && ctx.limit) || 20), 50));
  const rules = loadRules();
  const appLimit = Math.min(limit, 20);

  // 应用：三路只读查询按 appId 去重合并（都不扫全表 LIKE JSON）
  const seen = {};
  const apps = [];
  const pushApps = (list) => {
    for (const a of list || []) {
      if (!a || seen[a.appId] || apps.length >= appLimit) continue;
      seen[a.appId] = 1;
      apps.push(a);
    }
  };
  pushApps(searchApps(q, appLimit)); // 地址 / 前缀 / 代表性路径 / 状态
  pushApps(searchAppsByTech(techIdsForQuery(q, rules), appLimit)); // 「shiro」「struts2」这类结论名
  for (const f of FILTERS) {
    if (f.value !== "all" && f.label.toLowerCase() === q) pushApps(searchApps(f.value, appLimit)); // 「已确认」等筛选词
  }

  // 漏洞：标题 / pocId / 依据 / 证据
  const findings = searchFindings(q, 10);

  const out = [];
  for (const app of apps) {
    const fps = knownFps(getFingerprints(app.appId), rules);
    const verdict = verdictOf(fps, rules);
    out.push({
      title: app.base + (app.prefix || "") + " → " + (verdictLineOf(verdict) || "未识别"),
      subtitle: "框架主动识别 · " + app.appId,
      snippet: evidenceTextOf(verdict).slice(0, 160),
      eventId: "select-app",
      payload: app.appId,
    });
  }
  for (const f of findings.slice(0, 5)) {
    out.push({
      title: "漏洞：" + f.title,
      subtitle: "框架主动识别 · " + f.appId,
      snippet: String(f.detail || "").slice(0, 160),
      eventId: "select-app",
      payload: f.appId,
    });
  }
  return out.slice(0, limit);
}
