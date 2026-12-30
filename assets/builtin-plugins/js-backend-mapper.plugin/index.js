// plugin: js-backend-mapper.plugin
// 架构（以「任务 job」为单位 + 双入口 + 两阶段）：
//   package.json（清单 / 右键动作，无代理热路径钩子）
//   index.js（钩子编排：onAction / onEvent 建任务 → task.spawn → onTask 两阶段 → render / onSearch）
//   lib/store.js（SQLite mapper.db：jobs / assets / endpoints 按 job 隔离，配置默认参数，旧数据自动迁移）
//   lib/collector.js（阶段一：入口 HTML → script/modulepreload/内联脚本 → 浏览器观测 → 批量抓 JS → 预索引 → chunk → .map）
//   lib/agent.js（阶段二：floatsuite.ai.agent 多轮深度测绘 + 沙箱工具 + floatsuite.cache 实时流式）
//   lib/ui.js（纯只读页面：4 Tab + 常驻新建任务 ui.dialog + 常驻端点/资产详情 ui.drawer）
//
// 跨池约束：render / onSearch 只读（readDb），onTask / onEvent / onAction 写（writeDb）；
// 跨池状态一律走 floatsuite.data.sqlite / floatsuite.cache / ctx.values，不使用模块级全局变量。

import {
  CACHE_KEYS,
  clampInt,
  clearAllJobs,
  clearJobData,
  countAssets,
  countEndpoints,
  createJob,
  deleteJob,
  errText,
  getAssetPreview,
  getEndpoint,
  getJob,
  hasTable,
  listJobs,
  loadConfig,
  mergeJobStats,
  normalizeBrowserMode,
  normalizeConfig,
  parseJsonObj,
  parseTargetUrl,
  readDb,
  saveConfig,
  searchEndpoints,
  truthy,
  updateJob,
  upsertEndpoint,
  writeDb,
} from "./lib/store.js";
import { collectAssets } from "./lib/collector.js";
import { clearLive, resetLive, runAgent, touchRun } from "./lib/agent.js";
import { clearAllShots, modeLabel, removeShot } from "./lib/browser.js";
import { exportReport, openReport } from "./lib/report.js";
import { renderPage } from "./lib/ui.js";

const TASK_MAP = "map_job";
const TASK_OPEN_GUI = "open_browser_gui";
const ACTION_ID = "js-backend-map";
const PLUGIN_NAME = "JS 后端资产测绘";
// 单个任务超时上限 24 小时（宿主 onTask 上限 86400s）
const TASK_TIMEOUT_MS = 24 * 60 * 60 * 1000;

const CFG_FIELDS = {
  ai_model: "ai_model",
  ai_reasoning: "ai_reasoning",
  cfg_steps_per_round: "steps_per_round",
  cfg_max_rounds: "max_rounds",
  cfg_max_js: "max_js",
  cfg_max_js_kb: "max_js_kb",
  cfg_fetch_maps: "fetch_maps",
  cfg_allow_probe: "allow_probe",
  cfg_browser_mode: "browser_mode",
  cfg_browser_screenshot: "browser_screenshot",
  cfg_browser_cookies: "browser_cookies",
  cfg_export_report: "export_report",
  cfg_headers: "headers",
  cfg_cookies: "cookies",
};

/* ---------------- 小工具 ---------------- */

function keyOf(payload) {
  if (typeof payload === "string") return payload;
  if (payload && typeof payload === "object") {
    const k =
      payload.payload !== undefined && payload.payload !== null && typeof payload.payload !== "object"
        ? payload.payload
        : payload.value !== undefined && payload.value !== null && typeof payload.value !== "object"
        ? payload.value
        : payload.id && payload.id !== "job_active" && payload.id !== "f_hist"
        ? payload.id
        : "";
    return k === undefined || k === null ? "" : String(k);
  }
  return "";
}

function controlIdOf(p) {
  if (!p || typeof p !== "object") return "";
  if (typeof p.id === "string" && p.id) return p.id;
  if (typeof p.stateKey === "string" && p.stateKey) return p.stateKey;
  return "";
}

function rawValueOf(payload) {
  if (payload && typeof payload === "object") {
    if ("value" in payload) return payload.value;
    if ("checked" in payload) return payload.checked;
    if ("values" in payload) return payload.values;
    return undefined;
  }
  return payload;
}

function validTab(v) {
  const s = String(v || "");
  return s === "history" || s === "live" || s === "settings" ? s : "results";
}

// 区分「未改动（undefined/null）」与「用户显式清空（"" / 0 / false）」
function hasExplicit(values, key) {
  const v = values[key];
  return v !== undefined && v !== null;
}

function pushNotice(job, message, tone, key, actions) {
  try {
    if (floatsuite.notice && typeof floatsuite.notice.push === "function") {
      const item = {
        key: "js-map:" + key,
        title: PLUGIN_NAME + " · " + String((job && job.name) || (job && job.id) || ""),
        message: String(message).slice(0, 240),
        tone: tone || "info",
        durationMs: 9000,
        onClick: {
          type: "plugin",
          event: "focus-job",
          payload: { job: String((job && job.id) || ""), url: String((job && job.url) || "") },
        },
      };
      if (Array.isArray(actions) && actions.length) item.actions = actions;
      floatsuite.notice.push(item);
    }
  } catch (e) {}
}

function makeRun(task) {
  const lines = [];
  let lastRefresh = 0;
  return {
    log(msg) {
      const text = String(msg == null ? "" : msg).slice(0, 300);
      if (lines.length < 60) lines.push(text);
      try {
        if (task && typeof task.log === "function") task.log(text);
      } catch (e) {}
    },
    progress(done, total, msg, opts) {
      try {
        if (!task || typeof task.progress !== "function") return;
        const m = String(msg == null ? "" : msg);
        if (opts && opts.force) task.progress(Number(done) || 0, Number(total) || 0, m, { force: true });
        else task.progress(Number(done) || 0, Number(total) || 0, m);
      } catch (e) {}
    },
    // 阶段一按批节流刷新插件页，让任务状态与资产数实时可见
    refresh() {
      const now = Date.now();
      if (now - lastRefresh < 300) return;
      lastRefresh = now;
      try {
        if (floatsuite.ui && typeof floatsuite.ui.refresh === "function") floatsuite.ui.refresh();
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
      return lines.join("\n");
    },
  };
}

/* ---------------- 配置与新建任务参数 ---------------- */

function cfgPatchFrom(id, val) {
  const key = CFG_FIELDS[id];
  if (!key) return null;
  const out = {};
  if (key === "steps_per_round") out.steps_per_round = clampInt(val, 1, 40, 40);
  else if (key === "max_rounds") out.max_rounds = clampInt(val, 0, 9999, 0);
  else if (key === "max_js") out.max_js = clampInt(val, 0, 100000, 0);
  else if (key === "max_js_kb") out.max_js_kb = clampInt(val, 0, 102400, 0);
  else if (key === "browser_mode") out.browser_mode = normalizeBrowserMode(val);
  else if (
    key === "fetch_maps" ||
    key === "allow_probe" ||
    key === "browser_screenshot" ||
    key === "browser_cookies" ||
    key === "export_report"
  ) {
    out[key] = truthy(val);
  } else if (key === "headers" || key === "cookies") out[key] = String(val == null ? "" : val).slice(0, 8000);
  else out[key] = String(val == null ? "" : val).slice(0, 80);
  if (key === "ai_model") out.ai_reasoning = "";
  return out;
}

// 新建任务弹窗表单 → 归一化的任务参数快照（未填写的字段沿用配置默认值；显式清空的字段按空值生效）
function jobParamsFromValues(values) {
  const cfg = loadConfig();
  return normalizeConfig({
    version: 2,
    ai_model: hasExplicit(values, "nj_ai_model") ? String(values["nj_ai_model"]) : cfg.ai_model,
    ai_reasoning: hasExplicit(values, "nj_ai_reasoning") ? String(values["nj_ai_reasoning"]) : cfg.ai_reasoning,
    steps_per_round: hasExplicit(values, "nj_steps_per_round") ? values["nj_steps_per_round"] : cfg.steps_per_round,
    max_rounds: hasExplicit(values, "nj_max_rounds") ? values["nj_max_rounds"] : cfg.max_rounds,
    max_js: hasExplicit(values, "nj_max_js") ? values["nj_max_js"] : cfg.max_js,
    max_js_kb: hasExplicit(values, "nj_max_js_kb") ? values["nj_max_js_kb"] : cfg.max_js_kb,
    fetch_maps: hasExplicit(values, "nj_fetch_maps") ? truthy(values["nj_fetch_maps"]) : cfg.fetch_maps,
    allow_probe: hasExplicit(values, "nj_allow_probe") ? truthy(values["nj_allow_probe"]) : cfg.allow_probe,
    browser_mode: hasExplicit(values, "nj_browser_mode")
      ? normalizeBrowserMode(values["nj_browser_mode"])
      : cfg.browser_mode,
    browser_screenshot: hasExplicit(values, "nj_browser_screenshot")
      ? truthy(values["nj_browser_screenshot"])
      : cfg.browser_screenshot,
    browser_cookies: hasExplicit(values, "nj_browser_cookies")
      ? truthy(values["nj_browser_cookies"])
      : cfg.browser_cookies,
    export_report: hasExplicit(values, "nj_export_report") ? truthy(values["nj_export_report"]) : cfg.export_report,
    headers: hasExplicit(values, "nj_headers") ? String(values["nj_headers"]) : cfg.headers,
    cookies: hasExplicit(values, "nj_cookies") ? String(values["nj_cookies"]) : cfg.cookies,
  });
}

// 新建任务成功后清空弹窗表单（回到配置默认值）
function resetJobForm() {
  return {
    nj_name: null,
    nj_url: null,
    nj_steps_per_round: null,
    nj_max_rounds: null,
    nj_max_js: null,
    nj_max_js_kb: null,
    nj_fetch_maps: null,
    nj_allow_probe: null,
    nj_browser_mode: null,
    nj_browser_screenshot: null,
    nj_browser_cookies: null,
    nj_export_report: null,
    nj_ai_model: null,
    nj_ai_reasoning: null,
    nj_headers: null,
    nj_cookies: null,
  };
}

function activeJobIdOf(db, values) {
  const cur = String((values && (values["job_active"] || values["job-active"])) || "");
  if (cur) return cur;
  const list = listJobs(db, 1);
  return list.length ? String(list[0].id) : "";
}

function switchToJobPatch(jobId) {
  return {
    job_active: jobId,
    "job-active": jobId,
    "map-tab": "results",
    sel: "",
    sel_asset: "",
    show_assets: false,
    show_shot: false,
    ep_page: 1,
    asset_page: 1,
  };
}

/* ---------------- 任务派发 ---------------- */

function spawnJob(job, url) {
  if (!job) return null;
  try {
    return floatsuite.task.spawn(
      TASK_MAP,
      { job: String(job.id), url: String(url || job.url || ""), source: String(job.source || "page") },
      {
        title: "JS 后端测绘 · " + String(job.name || job.host || job.id),
        dedupeKey: "job:" + String(job.id),
        ref: String(job.id),
        timeoutMs: TASK_TIMEOUT_MS,
      }
    );
  } catch (e) {
    return null;
  }
}

/* ---------------- 钩子：右键触发（以当前站点 URL 建任务） ---------------- */

export function onAction(actionId, ctx) {
  if (actionId !== ACTION_ID) return;
  const r = (ctx && ctx.request) || null;
  let url = "";
  if (r && (r.url || r.host)) {
    if (typeof r.url === "string" && r.url) {
      url = r.url;
    } else if (r.host) {
      const scheme = r.scheme === "https" ? "https" : "http";
      const defPort = scheme === "https" ? 443 : 80;
      const port = Number(r.port) || defPort;
      url =
        scheme + "://" + r.host + (port !== defPort ? ":" + port : "") + (r.path || "/") + (r.query ? "?" + r.query : "");
    }
  } else if (ctx && (ctx.url || ctx.host)) {
    url = String(ctx.url || ctx.host);
  }
  const target = parseTargetUrl(url);
  if (!target) return { notify: "当前上下文没有可用的目标地址" };

  let job = null;
  try {
    const db = writeDb();
    job = createJob(db, { name: "", target: target, params: loadConfig(), source: "action" });
  } catch (e) {
    return { notify: "创建测绘任务失败：" + errText(e) };
  }
  if (!job) return { notify: "创建测绘任务失败" };
  if (!spawnJob(job, target.url)) return { notify: "任务已创建，但派发后台测绘失败" };
  return {
    notify: "已创建测绘任务「" + job.name + "」并开始后台测绘",
    setValues: switchToJobPatch(job.id),
  };
}

/* ---------------- 钩子：后台任务（阶段一收集 + 阶段二 Agent，全流程绑定 job） ---------------- */

export async function onTask(name, payload, task) {
  if (name === TASK_OPEN_GUI) {
    const pl = payload && typeof payload === "object" ? payload : {};
    const rawUrl = String(pl.url || "").trim();
    const target = rawUrl ? parseTargetUrl(rawUrl) : null;
    const openUrl = target ? target.url : "about:blank";
    try {
      if (!floatsuite.browser || typeof floatsuite.browser.openGui !== "function") {
        return { error: "当前 SDK 不支持 floatsuite.browser.openGui" };
      }
      const r = await floatsuite.browser.openGui(openUrl, { useProxy: true });
      const failed = !!(r && r.ok === false);
      try {
        task.log(failed ? "拉起可见浏览器失败：" + String((r && r.error) || "") : "已拉起带代理的可见浏览器：" + openUrl);
      } catch (e) {}
      return failed ? { ok: false, error: String((r && r.error) || "openGui 失败") } : { ok: true, url: openUrl };
    } catch (e) {
      return { error: errText(e) };
    }
  }
  if (name !== TASK_MAP) return null;
  const pl = payload && typeof payload === "object" ? payload : {};
  const run = makeRun(task);

  let db = null;
  try {
    db = writeDb();
  } catch (e) {
    return { error: "SQLite 不可用：" + errText(e) };
  }

  let job = pl.job ? getJob(db, String(pl.job)) : null;
  const rawUrl = String(pl.url || (job && job.url) || "");
  const target = parseTargetUrl(rawUrl);
  if (!target) return { error: "目标 URL 无效：" + rawUrl };
  if (!job) {
    try {
      const created = createJob(db, {
        id: pl.job ? String(pl.job) : undefined,
        name: pl.name,
        target: target,
        params: Object.assign({}, loadConfig(), pl.params && typeof pl.params === "object" ? pl.params : {}),
        source: pl.source || "task",
      });
      job = created ? getJob(db, created.id) : null;
    } catch (e) {
      job = null;
    }
  }
  if (!job) return { error: "无法创建或读取测绘任务" };

  const jobId = String(job.id);
  const jobName = String(job.name || target.host || jobId);
  const cfg = normalizeConfig(Object.assign({}, loadConfig(), parseJsonObj(job.params)));
  const startedAt = Date.now();
  resetLive({ job: jobId, name: jobName, target: target.id, url: target.url }, cfg);

  try {
    run.log("任务开始：「" + jobName + "」" + target.url + "（" + String(pl.source || job.source || "page") + "）");
    clearJobData(db, jobId);
    removeShot(jobId);
    updateJob(db, jobId, { status: "collecting", started_at: startedAt, finished_at: 0, stats: {} });
    run.refresh();
    if (run.cancelled()) {
      touchRun({ running: false, phase: "cancelled", label: "已取消" });
      updateJob(db, jobId, { status: "cancelled", finished_at: Date.now() });
      return { cancelled: true, job: jobId };
    }

    // 阶段一：代码高速收集（含浏览器渲染 / 会话观测）
    touchRun({ job: jobId, phase: "collect", label: "抓取入口 HTML 与 JS 资产", running: true });
    const col = await collectAssets(db, jobId, target, cfg, run);
    const assetCountAfterCollect = countAssets(db, jobId);
    const apiCountAfterCollect = countEndpoints(db, jobId);
    touchRun({ assets: assetCountAfterCollect, apis: apiCountAfterCollect });
    if (!col || !col.ok) {
      const err = (col && col.error) || "阶段一收集失败";
      run.log("阶段一失败：" + err);
      updateJob(db, jobId, { status: "error", finished_at: Date.now() });
      mergeJobStats(db, jobId, {
        assets: assetCountAfterCollect,
        apis: apiCountAfterCollect,
        js: (col && col.js) || 0,
        inline: (col && col.inline) || 0,
        maps: (col && col.maps) || 0,
        entryStatus: (col && col.entryStatus) || 0,
        error: err.slice(0, 200),
        at: Date.now(),
      });
      touchRun({ running: false, phase: "error", label: "阶段一失败：" + err.slice(0, 80) });
      run.refresh();
      pushNotice(job, "JS 资产收集失败：" + err, "danger", "collecterr:" + jobId);
      return { ok: false, job: jobId, error: err, assets: assetCountAfterCollect };
    }
    run.log(
      "阶段一完成：JS " +
        col.js +
        " · 内联 " +
        col.inline +
        " · map " +
        col.maps +
        " · 入口 HTTP " +
        col.entryStatus +
        (col.runtime_saved ? " · 运行时快照 " + Math.round((Number(col.runtime_saved) || 0) / 1024) + "KB" : "")
    );
    if (col.rendered) {
      run.log(
        "浏览器渲染（" +
          modeLabel(col.browser_used_mode || col.browser_mode) +
          "）：网络轨迹 " +
          (Number(col.network) || 0) +
          " 条 · 观测入库 XHR/fetch " +
          (Number(col.observed) || 0) +
          " 个" +
          (col.shot ? " · 截图 " + Math.round((Number(col.shot_size) || 0) / 1024) + "KB" : "") +
          (col.cookies_reused ? " · 已复用登录 Cookie" : "")
      );
    }
    mergeJobStats(db, jobId, {
      assets: assetCountAfterCollect,
      apis: apiCountAfterCollect,
      js: col.js,
      inline: col.inline,
      maps: col.maps,
      entryStatus: col.entryStatus,
      rendered: !!col.rendered,
      observed: Number(col.observed) || 0,
      network: Number(col.network) || 0,
      browser_mode: String(col.browser_mode || cfg.browser_mode || "moli"),
      browser_used_mode: String(col.browser_used_mode || col.browser_mode || cfg.browser_mode || "moli"),
      browser_title: String(col.browser_title || ""),
      browser_url: String(col.browser_url || ""),
      shot_path: col.shot && col.shot.path ? String(col.shot.path) : "",
      shot_size: Number(col.shot_size) || 0,
      shot_skipped: !!col.shot_skipped,
      cookies_reused: !!col.cookies_reused,
      runtime_saved: Number(col.runtime_saved) || 0,
      at: Date.now(),
    });
    run.refresh();

    if (run.cancelled()) {
      touchRun({ running: false, phase: "cancelled", label: "已取消" });
      updateJob(db, jobId, { status: "cancelled", finished_at: Date.now() });
      return { cancelled: true, job: jobId, assets: assetCountAfterCollect, apiCount: apiCountAfterCollect };
    }

    // 阶段二：Agent 深度测绘（借用全局 AI）
    const aiReady = !!(floatsuite.ai && typeof floatsuite.ai.isConfigured === "function" && floatsuite.ai.isConfigured());
    if (!aiReady) {
      run.log("未配置 AI：阶段一已完成资产收集（含观测端点 " + apiCountAfterCollect + " 条），跳过 Agent 深度测绘");
      updateJob(db, jobId, { status: "collected", finished_at: Date.now() });
      mergeJobStats(db, jobId, { ai: false, apis: apiCountAfterCollect, at: Date.now() });
      touchRun({
        running: false,
        phase: "collected",
        label: "仅完成资产收集（未配置 AI）",
        assets: assetCountAfterCollect,
        apis: apiCountAfterCollect,
      });
      run.refresh();
      pushNotice(
        job,
        "已完成 JS 资产收集（" +
          assetCountAfterCollect +
          " 个资产" +
          (apiCountAfterCollect ? " / " + apiCountAfterCollect + " 个观测端点" : "") +
          "）· 未配置 AI，跳过深度测绘",
        "warning",
        "noai:" + jobId
      );
      return { ok: true, job: jobId, assets: assetCountAfterCollect, apiCount: apiCountAfterCollect, ai: false };
    }

    touchRun({ phase: "agent", label: "Agent 多轮深度测绘", running: true });
    updateJob(db, jobId, { status: "agent" });
    run.refresh();
    let agentRes = null;
    try {
      agentRes = await runAgent({
        db: db,
        jobId: jobId,
        jobName: jobName,
        target: target,
        cfg: cfg,
        run: run,
        task: task,
        collect: {
          rendered: !!col.rendered,
          observed: Number(col.observed) || 0,
          network: Number(col.network) || 0,
          browser_mode: String(col.browser_mode || cfg.browser_mode || "moli"),
          browser_title: String(col.browser_title || ""),
          browser_url: String(col.browser_url || ""),
          cookies_reused: !!col.cookies_reused,
          runtime_saved: Number(col.runtime_saved) || 0,
          shot: col.shot || null,
        },
      });
    } catch (e) {
      agentRes = { ok: false, error: errText(e) };
    }

    const apiCount = countEndpoints(db, jobId);
    const assetCount = countAssets(db, jobId);

    if (run.cancelled()) {
      touchRun({ running: false, phase: "cancelled", label: "已取消（已保留增量结果）", assets: assetCount, apis: apiCount });
      updateJob(db, jobId, { status: "cancelled", finished_at: Date.now() });
      mergeJobStats(db, jobId, { assets: assetCount, apis: apiCount, at: Date.now() });
      run.refresh();
      return { cancelled: true, job: jobId, assets: assetCount, apiCount: apiCount };
    }

    if (!agentRes || !agentRes.ok) {
      const err = (agentRes && agentRes.error) || "Agent 未返回有效结果";
      run.log("阶段二失败：" + err + "（保留已确认 " + apiCount + " 个 API）");
      updateJob(db, jobId, { status: "partial", finished_at: Date.now() });
      mergeJobStats(db, jobId, { assets: assetCount, apis: apiCount, error: err.slice(0, 200), at: Date.now() });
      touchRun({
        running: false,
        phase: "error",
        label: "Agent 失败：" + err.slice(0, 80),
        assets: assetCount,
        apis: apiCount,
      });
      run.refresh();
      pushNotice(
        job,
        "JS 资产已收集（" + assetCount + " 个）· Agent 测绘中断：" + err.slice(0, 80) + " · 已保留 " + apiCount + " 个 API",
        "danger",
        "agenterr:" + jobId
      );
      return { ok: false, job: jobId, error: err, assets: assetCount, apiCount: apiCount };
    }

    const data = agentRes.data && typeof agentRes.data === "object" ? agentRes.data : {};
    if (Array.isArray(data.endpoints)) {
      for (const it of data.endpoints.slice(0, 100)) upsertEndpoint(db, jobId, target, it);
    }
    const finalApis = countEndpoints(db, jobId);
    const finalAssets = countAssets(db, jobId);
    const summary = String(data.summary || "").slice(0, 300);
    const notes = Array.isArray(data.notes) ? data.notes.slice(0, 8).map((n) => String(n).slice(0, 200)) : [];
    const stopped = String(agentRes.stoppedReason || "").slice(0, 40);
    const rounds = Number(agentRes.rounds) || 1;
    const perRound = Number(agentRes.perRound) || Number(cfg.steps_per_round) || 40;
    const totalSteps = Number(agentRes.steps) || 0;
    run.log(
      "测绘完成：资产 " +
        finalAssets +
        " · API " +
        finalApis +
        " · " +
        rounds +
        " 轮 / " +
        totalSteps +
        " 步" +
        (summary ? " · " + summary : "") +
        (stopped ? " · 停止原因 " + stopped : "")
    );
    updateJob(db, jobId, { status: "done", finished_at: Date.now() });
    mergeJobStats(db, jobId, {
      assets: finalAssets,
      apis: finalApis,
      summary: summary,
      notes: notes,
      steps: totalSteps,
      rounds: rounds,
      per_round: perRound,
      stopped: stopped,
      at: Date.now(),
    });
    let reportMd = "";
    if (cfg.export_report) {
      try {
        const rp = exportReport(db, getJob(db, jobId));
        if (rp && rp.ok) {
          reportMd = String(rp.md || "");
          mergeJobStats(db, jobId, { report_md: reportMd, report_json: String(rp.json || ""), at: Date.now() });
          run.log("已导出工作区报告：" + reportMd);
        } else {
          run.log("导出工作区报告失败：" + String((rp && rp.error) || "未知原因"));
        }
      } catch (e) {
        run.log("导出工作区报告异常：" + errText(e));
      }
    }
    run.progress(1, 1, "完成", { force: true });
    touchRun({
      running: false,
      phase: "done",
      label: "测绘完成 · " + rounds + " 轮 / " + totalSteps + " 步",
      assets: finalAssets,
      apis: finalApis,
      round: rounds,
      step: totalSteps,
      maxSteps: perRound,
      totalSteps: totalSteps,
      stopped: stopped,
    });
    run.refresh();
    pushNotice(
      job,
      "测绘完成：" + finalApis + " 个 API / " + finalAssets + " 个资产" + (summary ? " · " + summary.slice(0, 90) : ""),
      finalApis ? "success" : "info",
      "done:" + jobId,
      reportMd ? [{ label: "打开报告", target: { type: "file", path: reportMd } }] : undefined
    );
    return {
      ok: true,
      job: jobId,
      assets: finalAssets,
      apiCount: finalApis,
      steps: totalSteps,
      rounds: rounds,
      stoppedReason: stopped,
      report: reportMd,
      summary: summary,
    };
  } catch (e) {
    const err = errText(e);
    run.log("任务异常：" + err);
    try {
      updateJob(db, jobId, { status: "error", finished_at: Date.now() });
      mergeJobStats(db, jobId, { error: err.slice(0, 200), at: Date.now() });
    } catch (_) {}
    touchRun({ running: false, phase: "error", label: "异常：" + err.slice(0, 80) });
    run.refresh();
    pushNotice(job, "JS 后端测绘异常：" + err.slice(0, 120), "danger", "err:" + jobId);
    return { error: err, job: jobId };
  }
}

/* ---------------- 钩子：页面交互 ---------------- */

function repeaterSpecOf(ep) {
  const spec = { url: String(ep.full_url || ""), method: String(ep.method || "GET"), headers: {} };
  if (ep.body_example) {
    const body = String(ep.body_example);
    let parsed = null;
    try {
      parsed = JSON.parse(body);
    } catch (e) {
      parsed = null;
    }
    if (parsed && typeof parsed === "object") {
      spec.json = parsed;
      spec.headers["Content-Type"] = "application/json";
    } else {
      spec.body = body;
    }
  }
  return spec;
}

export function onEvent(eventId, payload, ctx) {
  const values = (ctx && ctx.values) || {};
  const p = payload && typeof payload === "object" ? payload : { value: payload };

  if (eventId === "tab") {
    const raw = p.value !== undefined ? p.value : p.key !== undefined ? p.key : p.id !== undefined ? p.id : "results";
    const next = validTab(String(raw || "results"));
    const patch = { "map-tab": next };
    if (next !== "results") {
      if (values["sel"]) patch.sel = "";
      if (values["sel_asset"]) patch.sel_asset = "";
    }
    return { setValues: patch };
  }

  if (eventId === "filter_changed") {
    const id = controlIdOf(p);
    if (!id) return;
    const val = rawValueOf(payload);
    const patch = {};
    patch[id] = val === undefined || val === null ? "" : val;
    if (id === "f_method" || id === "f_conf" || id === "f_q") patch.ep_page = 1;
    if (id === "f_hist") patch.hist_page = 1;
    return { setValues: patch };
  }

  if (eventId === "reset_filters") {
    return {
      setValues: { f_method: "all", f_conf: "all", f_kpi: "all", f_q: "", ep_page: 1 },
    };
  }

  if (eventId === "page_changed") {
    const id = controlIdOf(p);
    if (!id) return;
    const nextPage = Math.max(1, Math.floor(Number(p.page !== undefined ? p.page : p.value) || 1));
    const patch = {};
    patch[id] = nextPage;
    return { setValues: patch };
  }

  if (eventId === "cfg_changed") {
    const id = controlIdOf(p);
    if (!id) return;
    const val = rawValueOf(payload);
    const patchCfg = cfgPatchFrom(id, val);
    if (patchCfg) {
      try {
        saveConfig(patchCfg);
      } catch (e) {}
    }
    const patch = {};
    patch[id] = val === undefined || val === null ? "" : val;
    if (id === "ai_model") patch.ai_reasoning = "";
    return { setValues: patch };
  }

  // 新建任务弹窗字段回写（值仅存 ctx.values，不落盘；创建成功后清空）
  if (eventId === "job_field") {
    const id = controlIdOf(p);
    if (!id) return;
    const val = rawValueOf(payload);
    const patch = {};
    patch[id] = val === undefined ? "" : val;
    if (id === "nj_ai_model") patch.nj_ai_reasoning = "";
    return { setValues: patch };
  }

  if (eventId === "open_new_job" || eventId === "open_new_job_hist") {
    return { setValues: { show_new: true } };
  }

  if (eventId === "close_new_dialog") {
    return { setValues: { show_new: false } };
  }

  if (eventId === "create_job") {
    const raw = String(values["nj_url"] == null ? "" : values["nj_url"]).trim();
    const target = parseTargetUrl(raw);
    if (!target) {
      return { notify: "请填写有效目标 URL，例如 https://app.example.com/ 或 example.com:8443" };
    }
    const params = jobParamsFromValues(values);
    let job = null;
    try {
      const db = writeDb();
      job = createJob(db, {
        name: String(values["nj_name"] == null ? "" : values["nj_name"]),
        target: target,
        params: params,
        source: "page",
      });
    } catch (e) {
      return { notify: "创建任务失败：" + errText(e) };
    }
    if (!job) return { notify: "创建任务失败：目标 URL 无效" };
    if (!spawnJob(job, target.url)) {
      return {
        notify: "任务已创建，但派发后台测绘失败",
        setValues: Object.assign(resetJobForm(), { show_new: false, job_active: job.id, "job-active": job.id }),
      };
    }
    return {
      notify: "已创建任务「" + job.name + "」并开始后台测绘",
      setValues: Object.assign(resetJobForm(), { show_new: false }, switchToJobPatch(job.id)),
    };
  }

  if (eventId === "select_job") {
    const id = keyOf(payload);
    if (!id) return;
    return { setValues: switchToJobPatch(id) };
  }

  if (eventId === "rerun_job") {
    let id = keyOf(payload) || String(values["job_active"] || values["job-active"] || "");
    let db = null;
    let old = null;
    try {
      db = writeDb();
      if (!id) id = activeJobIdOf(db, values);
      old = getJob(db, id);
    } catch (e) {
      old = null;
    }
    if (!old) return { notify: "任务不存在，可能已被删除" };
    const target = parseTargetUrl(String(old.url || ""));
    if (!target) return { notify: "原任务的目标 URL 无效" };
    let job = null;
    try {
      job = createJob(db, {
        name: String(old.name || "") + " · 重跑",
        target: target,
        params: normalizeConfig(parseJsonObj(old.params)),
        source: "rerun",
      });
    } catch (e) {
      job = null;
    }
    if (!job) return { notify: "创建重跑任务失败" };
    if (!spawnJob(job, target.url)) return { notify: "重跑任务已创建，但派发后台测绘失败" };
    return {
      notify: "已创建重跑任务「" + job.name + "」并开始后台测绘",
      setValues: switchToJobPatch(job.id),
    };
  }

  if (eventId === "export_report") {
    let id = keyOf(payload) || String(values["job_active"] || values["job-active"] || "");
    let db = null;
    let job = null;
    try {
      db = writeDb();
      if (!id) id = activeJobIdOf(db, values);
      job = id ? getJob(db, id) : null;
    } catch (e) {
      return { notify: "导出报告失败：" + errText(e) };
    }
    if (!job) return { notify: "任务不存在，可能已被删除" };
    const rp = exportReport(db, job);
    if (!rp || !rp.ok) return { notify: "导出报告失败：" + String((rp && rp.error) || "未知原因") };
    try {
      mergeJobStats(db, String(job.id), { report_md: rp.md, report_json: rp.json, at: Date.now() });
    } catch (e) {}
    openReport(rp.md);
    return {
      notify: "已导出报告 " + rp.md + "（" + Number(rp.endpoints || 0) + " 个 API / " + Number(rp.assets || 0) + " 个资产）",
    };
  }

  if (eventId === "open_report") {
    const db = readDb();
    let id = keyOf(payload) || String(values["job_active"] || values["job-active"] || "");
    if (!id && db && hasTable(db, "jobs")) id = activeJobIdOf(db, values);
    const job = id && db && hasTable(db, "jobs") ? getJob(db, id) : null;
    const stats = job ? parseJsonObj(job.stats) : {};
    const rel = String(stats.report_md || "");
    if (!rel) return { notify: "该任务尚未导出报告" };
    if (!openReport(rel)) return { notify: "无法打开报告：" + rel };
    return { notify: "已在编辑器打开 " + rel };
  }

  if (eventId === "delete_job") {
    const id = keyOf(payload) || String(values["job_active"] || values["job-active"] || "");
    if (!id) return { notify: "没有可删除的任务" };
    try {
      const db = writeDb();
      deleteJob(db, id);
      removeShot(id);
    } catch (e) {
      return { notify: "删除失败：" + errText(e) };
    }
    try {
      const lr = floatsuite.cache.get(CACHE_KEYS.run, null);
      if (lr && String(lr.job || "") === id && !lr.running) clearLive();
    } catch (e) {}
    const patch = { sel: "", sel_asset: "", ep_page: 1, asset_page: 1 };
    const curActive = String(values["job_active"] || values["job-active"] || "");
    if (!curActive || curActive === id) {
      patch.job_active = "";
      patch["job-active"] = "";
    }
    return { notify: "已删除任务及其测绘结果与截图", setValues: patch };
  }

  if (eventId === "clear_job_data") {
    let db = null;
    try {
      db = writeDb();
    } catch (e) {
      return { notify: "清空失败：" + errText(e) };
    }
    const jid = activeJobIdOf(db, values);
    if (!jid) return { notify: "当前没有选中任务" };
    try {
      clearJobData(db, jid);
      removeShot(jid);
      mergeJobStats(db, jid, { assets: 0, apis: 0, summary: "", shot_path: "", shot_size: 0 });
    } catch (e) {
      return { notify: "清空失败：" + errText(e) };
    }
    return {
      notify: "已清空当前任务的测绘结果（保留任务记录与参数）",
      setValues: { sel: "", sel_asset: "", show_assets: false, show_shot: false, ep_page: 1, asset_page: 1 },
    };
  }

  if (eventId === "clear_all_jobs") {
    try {
      const db = writeDb();
      clearAllJobs(db);
      clearAllShots();
    } catch (e) {
      return { notify: "清空失败：" + errText(e) };
    }
    clearLive();
    return {
      notify: "已清空全部历史任务与测绘结果",
      setValues: {
        job_active: "",
        "job-active": "",
        sel: "",
        sel_asset: "",
        show_assets: false,
        show_shot: false,
        f_hist: "all",
        ep_page: 1,
        asset_page: 1,
        hist_page: 1,
        tl_page: 1,
      },
    };
  }

  if (eventId === "select_ep") {
    const k = keyOf(payload);
    if (!k) return;
    return { setValues: { sel: k, sel_asset: "" } };
  }

  if (eventId === "select_asset") {
    const k = keyOf(payload);
    if (!k) return;
    return { setValues: { sel_asset: k, sel: "" } };
  }

  if (eventId === "close_drawer") {
    return { setValues: { sel: "", sel_asset: "" } };
  }

  if (eventId === "kpi_assets") {
    return { setValues: { show_assets: !values["show_assets"], asset_page: 1 } };
  }

  if (eventId === "kpi_apis") {
    return { setValues: { f_kpi: "all", ep_page: 1 } };
  }

  if (eventId === "kpi_auth") {
    return { setValues: { f_kpi: values["f_kpi"] === "auth" ? "all" : "auth", ep_page: 1 } };
  }

  if (eventId === "kpi_unauth") {
    return { setValues: { f_kpi: values["f_kpi"] === "unauth" ? "all" : "unauth", ep_page: 1 } };
  }

  if (eventId === "goto_config") {
    return { setValues: { "map-tab": "settings", sel: "", sel_asset: "" } };
  }

  if (eventId === "goto_live") {
    return { setValues: { "map-tab": "live", sel: "", sel_asset: "" } };
  }

  if (eventId === "clear_live") {
    clearLive();
    return { notify: "已清空实时轨迹缓存", setValues: { tl_page: 1 } };
  }

  if (eventId === "toggle_shot") {
    return { setValues: { show_shot: !values["show_shot"] } };
  }

  if (eventId === "open_gui") {
    const db = readDb();
    let url = "";
    if (db && hasTable(db, "jobs")) {
      const jid = activeJobIdOf(db, values);
      const job = jid ? getJob(db, jid) : null;
      url = job ? String(job.url || "") : "";
    }
    const target = parseTargetUrl(url || String(values["nj_url"] || ""));
    const openUrl = target ? target.url : "";
    const titleHost = target ? target.host : "新窗口";
    let spawned = null;
    try {
      spawned = floatsuite.task.spawn(
        TASK_OPEN_GUI,
        { url: openUrl },
        { title: "打开带代理浏览器 · " + titleHost, dedupeKey: "gui:" + titleHost }
      );
    } catch (e) {
      spawned = null;
    }
    if (!spawned) return { notify: "拉起浏览器失败：后台任务派发被拒绝" };
    return {
      notify: "已拉起带代理的可见浏览器（登录完成后，切到「复用已连接浏览器」再新建或重跑任务即可带登录态测绘）",
    };
  }

  if (eventId === "open_rep") {
    const id = keyOf(payload) || String(values["sel"] || "");
    const db = readDb();
    const ep = id && db && hasTable(db, "endpoints") ? getEndpoint(db, id) : null;
    if (!ep) return { notify: "端点记录不存在，可能已被清空" };
    try {
      floatsuite.repeater.open(repeaterSpecOf(ep));
    } catch (e) {
      return { notify: "打开 Repeater 失败：" + errText(e) };
    }
    return { notify: "已在 Repeater 打开 " + String(ep.full_url || "") };
  }

  if (eventId === "copy_url") {
    const db = readDb();
    const kind = p && typeof p.kind === "string" ? p.kind : "";
    if (kind === "asset" || (!values["sel"] && values["sel_asset"])) {
      const aid = (p && p.id) || String(values["sel_asset"] || "");
      const asset = aid && db && hasTable(db, "assets") ? getAssetPreview(db, aid, 512) : null;
      const url = asset ? String(asset.url || "") : "";
      if (!url) return { notify: "资产记录不存在" };
      return { copy: url, notify: "已复制 " + url };
    }
    const id = (p && typeof p.id === "string" ? p.id : keyOf(payload)) || String(values["sel"] || "");
    const ep = id && db && hasTable(db, "endpoints") ? getEndpoint(db, id) : null;
    const url = ep ? String(ep.full_url || "") : "";
    if (!url) return { notify: "端点记录不存在" };
    return { copy: url, notify: "已复制 " + url };
  }

  // 通知点击 / 全局搜索定位
  if (eventId === "focus-job") {
    const pl = payload && typeof payload === "object" ? payload : {};
    const jid = String(pl.job || pl.payload || pl.value || "");
    if (!jid) return;
    return {
      setValues: Object.assign(switchToJobPatch(jid), {
        f_method: "all",
        f_conf: "all",
        f_kpi: "all",
        f_q: "",
      }),
    };
  }

  if (eventId === "focus-endpoint") {
    const pl = payload && typeof payload === "object" ? payload : {};
    const id = String(pl.id || pl.payload || pl.value || "");
    if (!id) return;
    let jid = String(pl.job || "");
    if (!jid) {
      const db = readDb();
      const ep = db && hasTable(db, "endpoints") ? getEndpoint(db, id) : null;
      if (ep && ep.job) jid = String(ep.job);
    }
    return {
      setValues: Object.assign(switchToJobPatch(jid), {
        sel: id,
        f_method: "all",
        f_conf: "all",
        f_kpi: "all",
        f_q: "",
      }),
    };
  }
}

/* ---------------- 钩子：页面渲染（纯只读） ---------------- */

export function render(ctx) {
  return renderPage(ctx || {});
}

/* ---------------- 钩子：全局搜索（纯只读，250ms 预算） ---------------- */

export function onSearch(query, ctx) {
  const q = String(query == null ? "" : query).trim().toLowerCase();
  if (!q) return [];
  const limit = Math.max(1, Math.min(Number((ctx && ctx.limit) || 20), 50));
  const db = readDb();
  if (!db || !hasTable(db, "endpoints")) return [];
  const rows = searchEndpoints(db, q, limit);
  return rows.map((r) => ({
    title: String(r.method || "GET") + " " + String(r.full_url || ""),
    subtitle: "JS 后端资产测绘 · " + String(r.caller_module || r.source_file || "—"),
    snippet: "置信度 " + (Number(r.confidence) || 0) + (r.category ? " · " + String(r.category) : ""),
    eventId: "focus-endpoint",
    payload: { id: r.id, job: r.job },
  }));
}
