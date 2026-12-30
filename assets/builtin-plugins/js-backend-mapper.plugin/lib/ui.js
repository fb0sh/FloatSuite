// lib/ui.js — 纯只读 render(ctx) 页面（Fast 池：禁止网络 / 写盘）
// 结构（Winc 规范）：顶层 ui.tabs 四个页签 + 常驻顶层 ui.drawer（端点/资产详情）+ 常驻顶层 ui.dialog（新建任务）
//   · 测绘结果：任务切换 / 新建任务 / 筛选 → 任务概览 + ui.steps 流程 → 可点 KPI →
//     全宽 API 表（支持分页 + 右键 requestContext）→ 点击行滑出非模态贴边详情抽屉 →
//     折叠：入口页浏览器快照 / 端点分类分布 / 任务参数与结论 / JS 资产表（支持分页 + 点击预览源码）
//   · 历史任务：全部任务（支持分页、筛选、重跑与删除）
//   · 实时轨迹：ui.taskList + 多轮 Agent 实时思考/正文 + 分页工具调用时间线
//   · 浏览器与配置：Moli / console.browser 状态、默认浏览器模式、长跑参数、全局 AI 模型、默认登录态 Header / Cookie

import {
  AUTH_AUTHED,
  CACHE_KEYS,
  countAssets,
  endpointAuthStats,
  getAssetPreview,
  getEndpoint,
  hasTable,
  listAssetMeta,
  listEndpointMeta,
  listJobs,
  loadConfig,
  normalizeBrowserMode,
  parseClues,
  parseJsonObj,
  readDb,
  truthy,
} from "./store.js";
import { browserEnv, modeLabel, shotDataUrl, shotStat } from "./browser.js";

const PAGE_SIZE_EP = 50;
const PAGE_SIZE_ASSET = 40;
const PAGE_SIZE_HIST = 25;
const PAGE_SIZE_TL = 40;

const AUTH_META = {
  bearer: { label: "Bearer", tone: "accent" },
  cookie: { label: "Cookie", tone: "info" },
  session: { label: "Session", tone: "info" },
  apikey: { label: "API Key", tone: "info" },
  basic: { label: "Basic", tone: "warning" },
  oauth: { label: "OAuth", tone: "accent" },
  none: { label: "疑似未授权", tone: "danger" },
  unknown: { label: "鉴权未知", tone: "neutral" },
};

const STATUS_META = {
  queued: { label: "排队中", tone: "neutral" },
  collecting: { label: "收集资产", tone: "accent" },
  agent: { label: "Agent 测绘", tone: "accent" },
  collected: { label: "仅收集", tone: "warning" },
  done: { label: "已完成", tone: "success" },
  partial: { label: "部分完成", tone: "warning" },
  error: { label: "失败", tone: "danger" },
  cancelled: { label: "已取消", tone: "neutral" },
};

const METHOD_OPTIONS = [
  { value: "all", label: "全部方法" },
  { value: "GET", label: "GET" },
  { value: "POST", label: "POST" },
  { value: "PUT", label: "PUT" },
  { value: "PATCH", label: "PATCH" },
  { value: "DELETE", label: "DELETE" },
  { value: "OPTIONS", label: "OPTIONS" },
];

const CONF_OPTIONS = [
  { value: "all", label: "全部置信度" },
  { value: "high", label: "高 ≥80" },
  { value: "mid", label: "中 50-79" },
  { value: "low", label: "低 <50" },
];

const HIST_OPTIONS = [
  { value: "all", label: "全部状态" },
  { value: "running", label: "进行中" },
  { value: "done", label: "已完成" },
  { value: "failed", label: "失败 / 取消" },
];

const BROWSER_OPTIONS = [
  { value: "moli", label: "Moli 无头渲染（动态渲染 + 网络轨迹 + 截图）" },
  { value: "active", label: "复用已连接浏览器（console.browser 登录态）" },
  { value: "off", label: "关闭（仅静态 HTML + JS 分析）" },
];

const STOPPED_META = {
  completed: "正常收敛",
  max_steps: "达到单轮步数",
  token_budget: "达到单轮 token 上限",
  max_rounds: "达到最大轮数",
  no_progress: "连续无新进展，自动收敛",
  cancelled: "被手动取消",
  error: "Agent 失败",
};

function validTab(v) {
  const s = String(v || "");
  return s === "history" || s === "live" || s === "settings" ? s : "results";
}

function cacheGet(key, fallback) {
  try {
    const v = floatsuite.cache.get(key, fallback);
    return v === undefined ? fallback : v;
  } catch (e) {
    return fallback;
  }
}

function aiSafe(fn, fallback) {
  try {
    return fn();
  } catch (e) {
    return fallback;
  }
}

function authMeta(t) {
  const k = String(t == null ? "" : t).toLowerCase();
  return AUTH_META[k] || AUTH_META.unknown;
}

function statusMeta(s) {
  return STATUS_META[String(s == null ? "" : s).toLowerCase()] || { label: "未知", tone: "neutral" };
}

function isRunningStatus(s) {
  const v = String(s == null ? "" : s).toLowerCase();
  return v === "queued" || v === "collecting" || v === "agent";
}

function confTone(n) {
  const v = Number(n) || 0;
  return v >= 80 ? "success" : v >= 50 ? "info" : "warning";
}

function fmtBytes(n) {
  const v = Number(n) || 0;
  if (v < 1024) return v + " B";
  if (v < 1024 * 1024) return (v / 1024).toFixed(1) + " KB";
  return (v / 1024 / 1024).toFixed(2) + " MB";
}

function fmtTime(ts) {
  const n = Number(ts) || 0;
  if (!n) return "—";
  const d = new Date(n);
  const p = (x) => (x < 10 ? "0" + x : String(x));
  return p(d.getMonth() + 1) + "-" + p(d.getDate()) + " " + p(d.getHours()) + ":" + p(d.getMinutes());
}

function jobDuration(job) {
  const s = Number(job && job.started_at) || 0;
  const e = Number(job && job.finished_at) || 0;
  if (!s || !e || e < s) return "";
  const sec = Math.max(0, Math.round((e - s) / 1000));
  if (sec < 60) return sec + " 秒";
  const m = Math.floor(sec / 60);
  return m + " 分 " + (sec % 60) + " 秒";
}

function paramSummary(params) {
  const p = params && typeof params === "object" ? params : {};
  const bits = [];
  bits.push("每轮 " + (Number(p.steps_per_round) || 40) + " 步");
  bits.push(Number(p.max_rounds) > 0 ? "≤" + Number(p.max_rounds) + " 轮" : "轮数不限");
  bits.push("JS " + (Number(p.max_js) > 0 ? Number(p.max_js) : "不限"));
  bits.push("单 JS " + (Number(p.max_js_kb) > 0 ? Number(p.max_js_kb) + "KB" : "不限"));
  const bm = normalizeBrowserMode(p.browser_mode);
  bits.push(bm === "off" ? "浏览器关" : bm === "active" ? "复用浏览器" : "Moli");
  if (truthy(p.fetch_maps)) bits.push("map");
  if (truthy(p.allow_probe)) bits.push("探活");
  if (p.ai_model) bits.push(String(p.ai_model).slice(0, 18));
  return bits.join(" · ");
}

function kindLabel(t) {
  if (t === "llm") return "模型输出";
  if (t === "tool") return "工具调用";
  if (t === "done") return "收敛";
  return "事件";
}

function clueSummary(cluesJson, count) {
  const list = parseClues(cluesJson);
  const n = Number(count) || list.length;
  if (!list.length) return String(n);
  const kinds = [];
  for (const c of list) {
    const k = c && c.k ? String(c.k) : "";
    if (k && kinds.indexOf(k) < 0) kinds.push(k);
  }
  return String(n) + (kinds.length ? " · " + kinds.slice(0, 4).join("/") : "");
}

function endpointHay(ep) {
  return [
    ep.method || "",
    ep.full_url || "",
    ep.path || "",
    ep.caller_module || "",
    ep.source_file || "",
    ep.category || "",
    ep.base_url || "",
    authMeta(ep.auth_type).label,
  ]
    .join(" ")
    .toLowerCase();
}

function endpointContext(ep) {
  try {
    const u = new URL(String(ep.full_url || ""));
    const scheme = String(u.protocol || "https:").replace(/:$/, "");
    const headers = {};
    let body = "";
    if (ep.body_example) {
      body = String(ep.body_example);
      try {
        JSON.parse(body);
        headers["Content-Type"] = "application/json";
      } catch (e) {}
    }
    return floatsuite.ui.requestContext({
      scheme: scheme === "http" ? "http" : "https",
      host: String(u.hostname || ""),
      port: Number(u.port) || (scheme === "https" ? 443 : 80),
      method: String(ep.method || "GET"),
      path: String(u.pathname || "/"),
      query: String(u.search || "").replace(/^\?/, ""),
      headers: headers,
      body: body,
    });
  } catch (e) {
    return undefined;
  }
}

// 仅在 undefined / null 时回落默认值，保留用户显式清空的 "" / 0 / false
function explicitVal(values, key, fallback) {
  const v = values[key];
  if (v === undefined || v === null) return fallback;
  return v;
}

function valOf(values, key, fallback) {
  const v = values[key];
  if (v === undefined || v === null || v === "") return fallback;
  return v;
}

function pageOf(values, key, totalPages) {
  const p = Math.floor(Number(values[key]) || 1);
  return Math.max(1, Math.min(totalPages, p));
}

function stoppedText(s) {
  const k = String(s == null ? "" : s);
  return STOPPED_META[k] || k || "—";
}

function assetCodeLang(kind) {
  const k = String(kind || "").toLowerCase();
  if (k === "html") return "html";
  if (k === "json" || k === "runtime" || k === "map") return "json";
  return "javascript";
}

export function renderPage(ctx) {
  const ui = floatsuite.ui;
  const values = (ctx && ctx.values) || {};
  const cfg = loadConfig();
  const liveRun = cacheGet(CACHE_KEYS.run, null) || {};
  const stream = cacheGet(CACHE_KEYS.stream, null) || {};
  const timelineRaw = cacheGet(CACHE_KEYS.timeline, null);
  const timeline = Array.isArray(timelineRaw) ? timelineRaw : [];

  const tab = validTab(values["map-tab"]);

  // 任务运行态：宿主 tasks 是权威来源，cache 的 run 状态做 <2min 新鲜度补充
  const tasks = (ctx && ctx.tasks) || [];
  let running = false;
  for (const t of tasks) {
    if (!t || (t.name !== "map_job" && t.name !== "open_browser_gui")) continue;
    const st = String(t.status || "").toLowerCase();
    if (st === "queued" || st === "running") running = true;
  }
  if (!running && liveRun && liveRun.running && Date.now() - (Number(liveRun.updatedAt) || 0) < 120000) running = true;

  const db = readDb();
  const hasJobs = db && hasTable(db, "jobs");
  const hasEndpoints = db && hasTable(db, "endpoints");
  const hasAssets = db && hasTable(db, "assets");

  const jobs = hasJobs ? listJobs(db, 300) : [];

  // 当前查看任务：优先读取与 select id 对齐的 values["job_active"]（兼容旧键 job-active）
  const activeId = String(valOf(values, "job_active", valOf(values, "job-active", "")));
  let activeJob = null;
  for (const j of jobs) {
    if (String(j.id) === activeId) {
      activeJob = j;
      break;
    }
  }
  if (!activeJob && jobs.length) activeJob = jobs[0];
  const jobId = activeJob ? String(activeJob.id) : "";
  const jobStatus = activeJob ? String(activeJob.status || "").toLowerCase() : "";
  const jobStats = activeJob ? parseJsonObj(activeJob.stats) : {};
  const jobParams = activeJob ? parseJsonObj(activeJob.params) : {};

  const jobOptions = jobs.length
    ? jobs.map((j) => ({
        value: String(j.id),
        label: String(j.name || j.host || j.id) + " · " + fmtTime(j.created_at),
      }))
    : [{ value: "", label: "暂无任务" }];

  const methodFilter = String(valOf(values, "f_method", "all"));
  const confFilter = String(valOf(values, "f_conf", "all"));
  const kpiFilter = String(valOf(values, "f_kpi", "all"));
  const qText = String(explicitVal(values, "f_q", ""));
  const q = qText.trim().toLowerCase();
  const hasAnyFilter = methodFilter !== "all" || confFilter !== "all" || kpiFilter !== "all" || !!q;
  const showAssets = !!values["show_assets"];
  const showShot = !!values["show_shot"];
  const selId = String(values["sel"] || "");
  const selAssetId = String(values["sel_asset"] || "");

  const allEps = activeJob && hasEndpoints ? listEndpointMeta(db, jobId, 2000) : [];
  const assetCount = activeJob && hasAssets ? countAssets(db, jobId) : 0;
  const authStats = activeJob && hasEndpoints ? endpointAuthStats(db, jobId) : { auth: 0, unauth: 0 };
  const authCount = authStats.auth;
  const unauthCount = authStats.unauth;

  let visible = allEps;
  if (methodFilter !== "all") visible = visible.filter((e) => String(e.method || "").toUpperCase() === methodFilter);
  if (confFilter === "high") visible = visible.filter((e) => (Number(e.confidence) || 0) >= 80);
  else if (confFilter === "mid") {
    visible = visible.filter((e) => {
      const c = Number(e.confidence) || 0;
      return c >= 50 && c < 80;
    });
  } else if (confFilter === "low") visible = visible.filter((e) => (Number(e.confidence) || 0) < 50);
  if (kpiFilter === "auth") visible = visible.filter((e) => AUTH_AUTHED.indexOf(String(e.auth_type || "").toLowerCase()) >= 0);
  else if (kpiFilter === "unauth") visible = visible.filter((e) => String(e.auth_type || "").toLowerCase() === "none");
  if (q) visible = visible.filter((e) => endpointHay(e).indexOf(q) >= 0);

  const epPages = Math.max(1, Math.ceil(visible.length / PAGE_SIZE_EP));
  const epPage = pageOf(values, "ep_page", epPages);
  const epStart = (epPage - 1) * PAGE_SIZE_EP;
  const epSlice = visible.slice(epStart, epStart + PAGE_SIZE_EP);

  // 选中态只来自 ctx.values（端点与资产互斥，close_drawer 统一清空）
  const selectedEp = selId && hasEndpoints ? getEndpoint(db, selId) : null;
  const selectedAsset = !selectedEp && selAssetId && hasAssets ? getAssetPreview(db, selAssetId, 8000) : null;

  const aiConfigured = aiSafe(() => floatsuite.ai.isConfigured(), false);
  const bEnv = browserEnv();
  const liveLabel = String(liveRun && liveRun.label ? liveRun.label : "后台测绘进行中");

  /* ---------------- 表行（当前任务 API，分页切片） ---------------- */
  const rows =
    tab === "results"
      ? epSlice.map((ep) => {
          const am = authMeta(ep.auth_type);
          return {
            id: String(ep.id),
            payload: String(ep.id),
            cells: {
              method: String(ep.method || "GET"),
              url: String(ep.full_url || ""),
              tags: ui.row(
                [ui.badge(am.label, am.tone), ui.badge(String(ep.category || "未分类"), "default")],
                { gap: 4, align: "center" }
              ),
              source: ui.col(
                [
                  ui.text(String(ep.caller_module || "未知模块"), { size: "sm", bold: true, truncate: true }),
                  ui.text(String(ep.source_file || "—"), { size: "xs", muted: true, mono: true, truncate: true }),
                ],
                { gap: 2 }
              ),
              confidence: ui.badge(String(Number(ep.confidence) || 0), confTone(ep.confidence)),
            },
            context: endpointContext(ep),
          };
        })
      : [];

  /* ---------------- 统一非模态贴边详情抽屉（端点证据 / JS 资产预览） ---------------- */
  let detailTitle = "";
  let detailSubtitle = "";
  let detailBody = [];
  let detailFooter = null;

  if (selectedEp) {
    const ep = selectedEp;
    const am = authMeta(ep.auth_type);
    const pathShort = String(ep.path || "/");
    detailTitle = String(ep.method || "GET") + " " + (pathShort.length > 46 ? pathShort.slice(0, 46) + "…" : pathShort);
    detailSubtitle =
      String(ep.category || "未分类") +
      " · 置信度 " +
      (Number(ep.confidence) || 0) +
      (Number(ep.probe_status) > 0 ? " · 验活 HTTP " + Number(ep.probe_status) : "");
    const urlValue = [ui.text(String(ep.full_url || ""), { mono: true, copyable: true })];
    if (ep.base_url) urlValue.push(ui.text("baseURL: " + String(ep.base_url), { muted: true, size: "sm", mono: true }));
    detailBody = [
      ui.flow(
        [
          ui.badge(am.label, am.tone),
          ui.badge(String(ep.category || "未分类"), "default"),
          ui.badge("置信度 " + (Number(ep.confidence) || 0), confTone(ep.confidence)),
          Number(ep.probe_status) > 0
            ? ui.badge(
                "验活 " + Number(ep.probe_status),
                ep.probe_status >= 200 && ep.probe_status < 300
                  ? "success"
                  : ep.probe_status === 401 || ep.probe_status === 403
                  ? "warning"
                  : "neutral"
              )
            : null,
        ].filter(Boolean),
        { gap: 6 }
      ),
      ui.divider(),
      ui.kv([
        { key: "完整 URL", value: urlValue },
        {
          key: "调用关系",
          value: ui.col(
            [
              ui.row(
                [
                  ui.icon("code", { size: 14, tone: "accent" }),
                  ui.text(String(ep.caller_module || "未知模块"), { size: "sm", bold: true, truncate: true }),
                ],
                { gap: 6, align: "center" }
              ),
              ui.row(
                [
                  ui.icon("file", { size: 14 }),
                  ui.text(String(ep.source_file || "—"), { size: "xs", muted: true, mono: true, truncate: true }),
                ],
                { gap: 6, align: "center" }
              ),
            ],
            { gap: 3 }
          ),
        },
        { key: "请求方法", value: ui.text(String(ep.method || "GET"), { mono: true }) },
        {
          key: "鉴权方式",
          value: ui.row(
            [
              ui.badge(am.label, am.tone),
              ep.auth_type ? ui.text(String(ep.auth_type), { muted: true, size: "sm", mono: true }) : null,
            ].filter(Boolean),
            { gap: 6, align: "center" }
          ),
        },
        {
          key: "探测结果",
          value:
            Number(ep.probe_status) > 0
              ? ui.text(Number(ep.probe_status) + (ep.probe_detail ? " · " + String(ep.probe_detail) : ""), {
                  mono: true,
                  size: "sm",
                })
              : ui.text("未验活", { muted: true, size: "sm" }),
        },
        { key: "所属任务", value: ui.text(String(ep.job || jobId || "—"), { mono: true, size: "sm", muted: true }) },
        { key: "更新时间", value: ui.text(fmtTime(ep.updated_at), { muted: true, size: "sm", mono: true }) },
      ]),
      ep.params ? ui.code(String(ep.params), { title: "参数", language: "json", maxHeight: 160, copyable: true }) : null,
      ep.body_example
        ? ui.code(String(ep.body_example), { title: "请求体样例", language: "json", maxHeight: 180, copyable: true })
        : null,
      ep.evidence
        ? ui.code(String(ep.evidence), { title: "JS 证据源码", language: "javascript", maxHeight: 260, copyable: true })
        : null,
    ].filter(Boolean);
    detailFooter = ui.row(
      [
        ui.button("open_rep", "在 Repeater 打开", { variant: "primary", icon: "send", payload: String(ep.id) }),
        ui.button("copy_url", "复制 URL", { variant: "outline", icon: "copy", payload: { kind: "ep", id: String(ep.id) } }),
      ],
      { gap: 8, wrap: true }
    );
  } else if (selectedAsset) {
    const a = selectedAsset;
    const clues = parseClues(a.clues);
    detailTitle = String(a.filename || a.url || "JS 资产");
    detailSubtitle = String(a.kind || "js") + " · " + fmtBytes(a.size) + " · 线索 " + (Number(a.clue_count) || 0);
    const previewText = String(a.preview || "");
    const isTruncated = (Number(a.size) || 0) > previewText.length;
    detailBody = [
      ui.flow(
        [
          ui.badge(String(a.kind || "js"), "accent"),
          a.via ? ui.badge("来源 " + String(a.via), "neutral") : null,
          ui.badge(fmtBytes(a.size), "default"),
          ui.badge("线索 " + (Number(a.clue_count) || 0), (Number(a.clue_count) || 0) > 0 ? "info" : "neutral"),
        ].filter(Boolean),
        { gap: 6 }
      ),
      ui.divider(),
      ui.kv([
        { key: "资产 URL", value: ui.text(String(a.url || ""), { mono: true, size: "sm", copyable: true }) },
        { key: "所属任务", value: ui.text(String(a.job || jobId || "—"), { mono: true, size: "sm", muted: true }) },
        { key: "抓取时间", value: ui.text(fmtTime(a.fetched_at), { mono: true, size: "sm", muted: true }) },
      ]),
      clues.length
        ? ui.code(
            clues
              .slice(0, 20)
              .map((c) => "[" + String((c && c.k) || "") + " @" + (Number(c && c.o) || 0) + "] " + String((c && c.t) || ""))
              .join("\n"),
            { title: "预提取线索样例（前 " + Math.min(20, clues.length) + " 条）", language: "text", maxHeight: 160, copyable: true }
          )
        : null,
      previewText
        ? ui.code(previewText + (isTruncated ? "\n/* … 预览截断，仅展示前 8 KB … */" : ""), {
            title: "源码预览" + (isTruncated ? "（前 8 KB）" : ""),
            language: assetCodeLang(a.kind),
            maxHeight: 300,
            copyable: true,
          })
        : ui.text("无源码内容", { muted: true, size: "sm" }),
    ].filter(Boolean);
    detailFooter = ui.row(
      [
        ui.button("copy_url", "复制资产 URL", {
          variant: "outline",
          icon: "copy",
          payload: { kind: "asset", id: String(a.id) },
        }),
      ],
      { gap: 8 }
    );
  }

  /* ---------------- Tab ①：测绘结果（当前任务） ---------------- */
  const resultsPane = [];
  if (!aiConfigured) {
    resultsPane.push(
      ui.alert(
        "尚未配置 AI 模型：任务仍会完成阶段一 JS 资产收集与浏览器观测，阶段二深度测绘需先在 FloatSuite「设置 → AI」配置。",
        { title: "未配置 AI", tone: "warning" }
      )
    );
  }

  const moreMenu = [
    { id: "rerun_job", label: "重跑当前任务", icon: "refresh", disabled: !activeJob },
    { id: "export_report", label: "导出报告到工作区", icon: "save", disabled: !activeJob },
    jobStats.report_md ? { id: "open_report", label: "打开已导出报告", icon: "file" } : null,
    { id: "open_gui", label: "打开带代理浏览器（登录用）", icon: "globe" },
    { id: "clear_job_data", label: "清空当前任务结果", icon: "trash", danger: true, separator: true, disabled: !activeJob },
    { id: "goto_config", label: "打开浏览器与配置", icon: "settings" },
  ].filter(Boolean);

  resultsPane.push(
    ui.row(
      [
        ui.box(ui.select("job_active", jobOptions, { value: jobId, event: "select_job" }), { width: 260 }),
        ui.button("open_new_job", "新建任务", { variant: "primary", icon: "plus" }),
        ui.spacer(),
        ui.select("f_method", METHOD_OPTIONS, { value: methodFilter, event: "filter_changed", stateKey: "f_method" }),
        ui.select("f_conf", CONF_OPTIONS, { value: confFilter, event: "filter_changed", stateKey: "f_conf" }),
        ui.input("f_q", {
          placeholder: "搜索 URL / 模块 / 证据",
          value: qText,
          changeEvent: "filter_changed",
          stateKey: "f_q",
        }),
        hasAnyFilter ? ui.button("reset_filters", "清除筛选", { variant: "ghost", icon: "close" }) : null,
        ui.dropdown("more_ops", "更多", moreMenu, { variant: "outline", icon: "more" }),
      ].filter(Boolean),
      { gap: 8, wrap: true, align: "center" }
    )
  );

  if (activeJob) {
    const st = statusMeta(activeJob.status);
    const dur = jobDuration(activeJob);
    const bm = normalizeBrowserMode(jobParams.browser_mode);
    const bmOff = bm === "off";
    let cur = 0;
    if (jobStatus === "collecting") cur = jobStats.rendered ? 1 : 0;
    else if (jobStatus === "agent" || jobStatus === "collected") cur = 2;
    else if (jobStatus === "done") cur = 3;
    else if (jobStatus === "partial") cur = 2;
    else if (jobStatus === "error" || jobStatus === "cancelled") {
      cur = Number(jobStats.steps) > 0 || Number(jobStats.apis) > 0 ? 2 : jobStats.rendered ? 1 : 0;
    }
    const failAtCollect = jobStatus === "error" && cur === 0;
    const failAtBrowser = jobStatus === "error" && cur === 1;
    const failAtAgent = jobStatus === "error" && cur === 2;
    const stageItems = [
      {
        title: "JS 资产收集",
        description:
          "JS " + (Number(jobStats.js) || 0) + " · 内联 " + (Number(jobStats.inline) || 0) + " · map " + (Number(jobStats.maps) || 0),
        failed: failAtCollect,
      },
      {
        title: "浏览器观测",
        description: bmOff
          ? "未开启"
          : jobStats.rendered
          ? "轨迹 " + (Number(jobStats.network) || 0) + " · XHR " + (Number(jobStats.observed) || 0)
          : "未渲染",
        failed: failAtBrowser,
      },
      {
        title: "Agent 多轮测绘",
        description:
          Number(jobStats.steps) > 0 ? (Number(jobStats.rounds) || 1) + " 轮 · " + Number(jobStats.steps) + " 步" : "未开始",
        failed: failAtAgent,
      },
      {
        title: "报告导出",
        description: jobStats.report_md
          ? String(jobStats.report_md).split("/").pop()
          : truthy(jobParams.export_report)
          ? "待导出"
          : "未开启",
      },
    ];
    resultsPane.push(
      ui.col(
        [
          ui.row(
            [
              ui.badge(st.label, st.tone),
              ui.text(String(activeJob.name || activeJob.host || activeJob.id), { bold: true, truncate: true }),
              ui.text(String(activeJob.url || ""), { mono: true, muted: true, size: "sm", truncate: true, copyable: true }),
              ui.spacer(),
              jobStats.report_md
                ? ui.link("打开报告", { event: "open_report", payload: String(jobId), icon: "file" })
                : null,
              ui.text("创建 " + fmtTime(activeJob.created_at) + (dur ? " · 耗时 " + dur : ""), {
                muted: true,
                size: "sm",
              }),
            ].filter(Boolean),
            { gap: 8, align: "center", wrap: true }
          ),
          ui.steps(cur, stageItems),
        ],
        { gap: 8 }
      )
    );
  }

  if (activeJob) {
    resultsPane.push(
      ui.row(
        [
          ui.stat("资产数", assetCount, {
            icon: "database",
            tone: "default",
            event: "kpi_assets",
            selected: showAssets,
            hoverable: true,
            tooltip: "点击展开 / 收起本任务已收集的 JS 资产表",
          }),
          ui.stat("真实 API", allEps.length, {
            icon: "plug",
            tone: "accent",
            event: "kpi_apis",
            selected: kpiFilter === "all" && allEps.length > 0,
            hoverable: true,
            tooltip: "本任务已确认的后端 API 端点（点击显示全部）",
          }),
          ui.stat("需鉴权", authCount, {
            icon: "shield",
            tone: "info",
            event: "kpi_auth",
            selected: kpiFilter === "auth",
            hoverable: true,
            tooltip: "点击只看需鉴权的端点",
          }),
          ui.stat("疑似未授权", unauthCount, {
            icon: "warning",
            tone: unauthCount ? "danger" : "default",
            event: "kpi_unauth",
            selected: kpiFilter === "unauth",
            hoverable: true,
            tooltip: "点击只看疑似未鉴权的端点",
          }),
          ui.spacer(),
          visible.length !== allEps.length
            ? ui.text("筛选后 " + visible.length + " / " + allEps.length + " 条", { muted: true, size: "sm" })
            : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
  } else {
    resultsPane.push(
      ui.empty(
        "还没有测绘任务",
        "点击上方「新建任务」填写目标 URL 与参数开始测绘，或在 History / Proxy / Repeater 报文上右键 →「JS 后端资产测绘」"
      )
    );
  }

  if (running) {
    resultsPane.push(
      ui.row(
        [
          ui.icon("sparkle", { size: 14, tone: "accent" }),
          ui.text(liveLabel, { size: "sm", tone: "accent" }),
          Number(liveRun.round) > 0
            ? ui.text(
                "第 " +
                  Number(liveRun.round) +
                  " 轮" +
                  (Number(liveRun.maxSteps) > 0 ? " · 第 " + Number(liveRun.step) + "/" + Number(liveRun.maxSteps) + " 步" : ""),
                { muted: true, size: "sm" }
              )
            : null,
          ui.link("查看实时轨迹", { event: "goto_live", icon: "external" }),
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
  }

  const emptyText = !activeJob
    ? "暂无测绘任务：点击「新建任务」或右键任意流量开始测绘"
    : allEps.length
    ? q
      ? "当前任务里没有匹配「" + qText + "」的 API 端点"
      : "当前筛选下没有 API 端点"
    : isRunningStatus(activeJob.status)
    ? "任务正在后台测绘中，确认的 API 会实时增量入库"
    : "该任务暂无已确认 API，可查看「实时轨迹」日志或重跑任务";

  if (activeJob) {
    resultsPane.push(
      ui.table(
        [
          { key: "method", title: "方法", width: 72, mono: true, sortable: true, noWrap: true },
          { key: "url", title: "完整 API 端点", mono: true, sortable: true },
          { key: "tags", title: "鉴权 / 分类", width: 216, noWrap: true },
          { key: "source", title: "调用来源", width: 208 },
          { key: "confidence", title: "置信度", width: 84, align: "center", sortable: true, noWrap: true },
        ],
        rows,
        {
          id: "js_map_endpoints",
          selectedId: selectedEp ? String(selectedEp.id) : undefined,
          selectEvent: "select_ep",
          compact: true,
          emptyText: emptyText,
        }
      )
    );

    if (visible.length > 0) {
      resultsPane.push(
        ui.row(
          [
            ui.text(
              "显示 " +
                (epStart + 1) +
                "–" +
                Math.min(epStart + epSlice.length, visible.length) +
                " / 共 " +
                visible.length +
                " 条 API" +
                (visible.length !== allEps.length ? "（总计 " + allEps.length + " 条）" : ""),
              { muted: true, size: "sm" }
            ),
            ui.spacer(),
            epPages > 1 ? ui.pagination("ep_page", epPage, epPages, { siblings: 1, event: "page_changed" }) : null,
          ].filter(Boolean),
          { gap: 8, align: "center", wrap: true }
        )
      );
    }
  }

  // 折叠：入口页浏览器快照（SDK v2.10）
  if (activeJob) {
    const bmCfg = normalizeBrowserMode(jobParams.browser_mode);
    const bm = jobStats.rendered && jobStats.browser_used_mode ? normalizeBrowserMode(jobStats.browser_used_mode) : bmCfg;
    const shotFile = shotStat(jobId);
    const shotUrl = showShot ? shotDataUrl(jobId) : "";
    const snapBits = [modeLabel(bm)];
    if (jobStats.rendered) {
      snapBits.push("轨迹 " + (Number(jobStats.network) || 0));
      snapBits.push("XHR " + (Number(jobStats.observed) || 0));
    }
    if (shotFile) snapBits.push("截图 " + fmtBytes(shotFile.size));
    resultsPane.push(
      ui.collapse(
        "shot_box",
        "入口页浏览器快照",
        [
          ui.kv([
            {
              key: "浏览器模式",
              value: ui.row(
                [
                  ui.badge(modeLabel(bm), bm === "off" ? "neutral" : "accent"),
                  jobStats.rendered
                    ? ui.badge("已渲染", "success")
                    : ui.badge(bm === "off" ? "未开启" : "未渲染", "neutral"),
                ],
                { gap: 6, align: "center", wrap: true }
              ),
            },
            {
              key: "页面标题",
              value: ui.text(String(jobStats.browser_title || "—"), { size: "sm", truncate: true }),
            },
            {
              key: "页面 URL",
              value: ui.text(String(jobStats.browser_url || activeJob.url || "—"), {
                size: "sm",
                mono: true,
                copyable: true,
                truncate: true,
              }),
            },
            {
              key: "网络轨迹 / 运行时观测",
              value: ui.text(
                (Number(jobStats.network) || 0) + " 条 · XHR / fetch " + (Number(jobStats.observed) || 0) + " 个",
                { size: "sm" }
              ),
            },
            {
              key: "登录态复用",
              value: jobStats.cookies_reused
                ? ui.badge("已复用浏览器登录 Cookie", "info")
                : ui.text("未复用（可开启「复用浏览器登录 Cookie」）", { muted: true, size: "sm" }),
            },
            {
              key: "运行时快照",
              value:
                Number(jobStats.runtime_saved) > 0
                  ? ui.text("page-runtime.json · " + fmtBytes(jobStats.runtime_saved), { size: "sm", mono: true })
                  : ui.text("—", { muted: true, size: "sm" }),
            },
            {
              key: "入口页截图",
              value: shotFile
                ? ui.row(
                    [
                      ui.text(fmtBytes(shotFile.size), { size: "sm", mono: true }),
                      ui.button("toggle_shot", showShot ? "收起截图" : "查看截图", {
                        variant: "outline",
                        icon: showShot ? "eye-off" : "eye",
                      }),
                    ],
                    { gap: 8, align: "center" }
                  )
                : ui.text(
                    jobStats.shot_skipped
                      ? "截图过大已跳过（>900KB）"
                      : bm === "off"
                      ? "未开启浏览器模式"
                      : "未保存截图（可在配置开启「保存入口页截图」）",
                    { muted: true, size: "sm" }
                  ),
            },
          ]),
          showShot && shotUrl ? ui.image(shotUrl, { alt: "入口页截图", width: 520 }) : null,
          showShot && !shotUrl
            ? ui.text("截图文件不存在（可能任务已清空数据）", { muted: true, size: "sm" })
            : null,
        ].filter(Boolean),
        { subtitle: snapBits.join(" · "), defaultOpen: false }
      )
    );
  }

  // 折叠：端点分类分布（ui.barChart）
  if (activeJob && allEps.length > 1) {
    const counts = {};
    for (const e of allEps) {
      const c = String(e.category || "未分类");
      counts[c] = (counts[c] || 0) + 1;
    }
    const catItems = Object.keys(counts)
      .sort((a, b) => counts[b] - counts[a])
      .slice(0, 10)
      .map((k) => ({ label: k, value: counts[k], display: String(counts[k]) }));
    if (catItems.length > 1) {
      resultsPane.push(
        ui.collapse("cat_box", "端点分类分布", [ui.barChart(catItems, { max: catItems[0].value, showValues: true })], {
          subtitle: catItems.length + " 个分类 · top " + catItems[0].label + " (" + catItems[0].value + ")",
          defaultOpen: false,
        })
      );
    }
  }

  // 折叠：本次任务参数与结论
  if (activeJob) {
    const notes = Array.isArray(jobStats.notes) ? jobStats.notes : [];
    const bm = normalizeBrowserMode(jobParams.browser_mode);
    resultsPane.push(
      ui.collapse(
        "job_info_box",
        "本次任务参数与结论",
        [
          ui.kv([
            { key: "任务 ID", value: ui.text(jobId, { mono: true, size: "sm" }) },
            { key: "目标 URL", value: ui.text(String(activeJob.url || ""), { mono: true, size: "sm", copyable: true }) },
            { key: "每轮推理步数", value: String(Number(jobParams.steps_per_round) || 40) },
            {
              key: "最大轮数",
              value: Number(jobParams.max_rounds) > 0 ? String(Number(jobParams.max_rounds)) : "不限（自动续轮）",
            },
            { key: "最大抓取 JS", value: Number(jobParams.max_js) > 0 ? String(Number(jobParams.max_js)) : "不限（安全上限 500）" },
            {
              key: "单个 JS 大小上限",
              value: Number(jobParams.max_js_kb) > 0 ? Number(jobParams.max_js_kb) + " KB" : "不限（内部 8 MB 安全上限）",
            },
            { key: "浏览器引擎", value: modeLabel(bm) },
            { key: "抓取 .js.map", value: truthy(jobParams.fetch_maps) ? "是" : "否" },
            { key: "允许只读验活", value: truthy(jobParams.allow_probe) ? "是" : "否" },
            {
              key: "AI 模型",
              value: jobParams.ai_model ? String(jobParams.ai_model) : "跟随全局默认",
            },
            { key: "思考强度", value: jobParams.ai_reasoning ? String(jobParams.ai_reasoning) : "跟随全局默认" },
            {
              key: "登录态请求头 / Cookie",
              value:
                jobParams.headers || jobParams.cookies || jobStats.cookies_reused
                  ? "已配置" + (jobStats.cookies_reused ? "（含浏览器复用 Cookie）" : "")
                  : "未配置",
            },
            {
              key: "Agent 运行",
              value:
                Number(jobStats.steps) > 0 || Number(jobStats.rounds) > 0
                  ? stoppedText(jobStats.stopped) +
                    " · " +
                    (Number(jobStats.rounds) || 1) +
                    " 轮 / " +
                    (Number(jobStats.steps) || 0) +
                    " 步"
                  : "未开始",
            },
            {
              key: "工作区报告",
              value: jobStats.report_md
                ? ui.row(
                    [
                      ui.link(String(jobStats.report_md), { event: "open_report", payload: String(jobId), icon: "file" }),
                      ui.text("（点击打开）", { muted: true, size: "sm" }),
                    ],
                    { gap: 6, align: "center", wrap: true }
                  )
                : ui.text("未导出（可在「更多」→「导出报告到工作区」生成）", { muted: true, size: "sm" }),
            },
            {
              key: "阶段一产出",
              value:
                "JS " + (Number(jobStats.js) || 0) + " · 内联 " + (Number(jobStats.inline) || 0) + " · map " + (Number(jobStats.maps) || 0),
            },
          ]),
          jobStats.summary ? ui.text("结论：" + String(jobStats.summary), { size: "sm" }) : null,
          notes.length ? ui.text("人工复核点", { size: "sm", bold: true }) : null,
          notes.length
            ? ui.text(
                notes.map((n, i) => i + 1 + ". " + String(n)).join("\n"),
                { size: "sm", muted: true }
              )
            : null,
          jobStats.error ? ui.text("错误：" + String(jobStats.error), { size: "sm", tone: "danger" }) : null,
        ].filter(Boolean),
        { subtitle: paramSummary(jobParams), defaultOpen: false }
      )
    );
  }

  // 展开：本任务已收集 JS 资产（分页 + 点击预览源码）
  if (showAssets && activeJob && tab === "results") {
    const assets = hasAssets ? listAssetMeta(db, jobId, 1000) : [];
    const assetPages = Math.max(1, Math.ceil(assets.length / PAGE_SIZE_ASSET));
    const assetPage = pageOf(values, "asset_page", assetPages);
    const assetStart = (assetPage - 1) * PAGE_SIZE_ASSET;
    const assetSlice = assets.slice(assetStart, assetStart + PAGE_SIZE_ASSET);
    const assetRows = assetSlice.map((a) => ({
      id: String(a.id),
      payload: String(a.id),
      cells: {
        file: String(a.filename || a.url),
        kind: String(a.kind || ""),
        via: String(a.via || ""),
        size: fmtBytes(a.size),
        clues: clueSummary(a.clues, a.clue_count),
      },
    }));
    resultsPane.push(
      ui.collapse(
        "assets_box",
        "本任务已收集 JS 资产（" + assetCount + "）",
        [
          ui.table(
            [
              { key: "file", title: "资产文件", width: 240, mono: true, sortable: true, noWrap: true },
              { key: "kind", title: "类型", width: 76, mono: true, sortable: true, noWrap: true },
              { key: "via", title: "来源", width: 104, mono: true, noWrap: true },
              { key: "size", title: "大小", width: 88, mono: true, align: "end", noWrap: true },
              { key: "clues", title: "预提取线索（数量 · 类型）", mono: true },
            ],
            assetRows,
            {
              id: "js_map_assets",
              selectedId: selectedAsset ? String(selectedAsset.id) : undefined,
              selectEvent: "select_asset",
              compact: true,
              emptyText: "本任务尚未收集到资产",
            }
          ),
          assets.length > 0
            ? ui.row(
                [
                  ui.text(
                    "显示 " +
                      (assetStart + 1) +
                      "–" +
                      Math.min(assetStart + assetSlice.length, assets.length) +
                      " / 共 " +
                      assets.length +
                      " 个资产 · 点击行预览源码与线索",
                    { muted: true, size: "sm" }
                  ),
                  ui.spacer(),
                  assetPages > 1
                    ? ui.pagination("asset_page", assetPage, assetPages, { siblings: 1, event: "page_changed" })
                    : null,
                ].filter(Boolean),
                { gap: 8, align: "center", wrap: true }
              )
            : null,
        ].filter(Boolean),
        { defaultOpen: true }
      )
    );
  }

  /* ---------------- Tab ②：历史任务 ---------------- */
  const historyPane = [];
  const histFilter = String(valOf(values, "f_hist", "all"));
  let histJobs = jobs;
  if (histFilter === "running") histJobs = jobs.filter((j) => isRunningStatus(j.status));
  else if (histFilter === "done") histJobs = jobs.filter((j) => String(j.status || "") === "done");
  else if (histFilter === "failed") {
    histJobs = jobs.filter((j) => ["error", "partial", "cancelled"].indexOf(String(j.status || "")) >= 0);
  }

  const histPages = Math.max(1, Math.ceil(histJobs.length / PAGE_SIZE_HIST));
  const histPage = pageOf(values, "hist_page", histPages);
  const histStart = (histPage - 1) * PAGE_SIZE_HIST;
  const histSlice = histJobs.slice(histStart, histStart + PAGE_SIZE_HIST);

  historyPane.push(
    ui.row(
      [
        ui.text("共 " + jobs.length + " 个任务" + (histFilter !== "all" ? " · 筛选后 " + histJobs.length + " 个" : ""), {
          muted: true,
          size: "sm",
        }),
        ui.spacer(),
        ui.select("f_hist", HIST_OPTIONS, { value: histFilter, event: "filter_changed", stateKey: "f_hist" }),
        ui.button("open_new_job_hist", "新建任务", { variant: "primary", icon: "plus" }),
        ui.button("clear_all_jobs", "清空全部", {
          variant: "danger",
          icon: "trash",
          confirm: "确定清空全部历史任务及其测绘结果与截图？此操作不可撤销。",
          disabled: !jobs.length,
        }),
      ],
      { gap: 8, wrap: true, align: "center" }
    )
  );

  const histRows =
    tab === "history"
      ? histSlice.map((j) => {
          const st = statusMeta(j.status);
          const params = parseJsonObj(j.params);
          const js = parseJsonObj(j.stats);
          const bm = normalizeBrowserMode(params.browser_mode);
          return {
            id: String(j.id),
            payload: String(j.id),
            cells: {
              job: ui.col(
                [
                  ui.text(String(j.name || j.host || j.id), { size: "sm", bold: true, truncate: true }),
                  ui.text(String(j.url || ""), { size: "xs", muted: true, mono: true, truncate: true }),
                ],
                { gap: 2 }
              ),
              status: ui.badge(st.label, st.tone),
              counts: ui.col(
                [
                  ui.text(String(Number(j.api_count) || 0) + " API / " + String(Number(j.asset_count) || 0) + " 资产", {
                    size: "sm",
                    mono: true,
                    truncate: true,
                  }),
                  ui.flow(
                    [
                      ui.badge(bm === "off" ? "浏览器关" : bm === "active" ? "复用浏览器" : "Moli", bm === "off" ? "neutral" : "accent"),
                      Number(js.observed) > 0 ? ui.badge("XHR " + Number(js.observed), "info") : null,
                      Number(js.rounds) > 0 ? ui.badge(Number(js.rounds) + " 轮", "neutral") : null,
                    ].filter(Boolean)
                  ),
                ],
                { gap: 4 }
              ),
              params: paramSummary(params),
              created: fmtTime(j.created_at),
            },
            actions: [
              { id: "rerun_job", label: "重跑", icon: "refresh", payload: String(j.id) },
              {
                id: "delete_job",
                label: "删除",
                variant: "danger",
                icon: "trash",
                confirm: "删除该任务及其测绘结果与截图？",
                payload: String(j.id),
              },
            ],
          };
        })
      : [];

  historyPane.push(
    ui.table(
      [
        { key: "job", title: "任务 / 目标 URL" },
        { key: "status", title: "状态", width: 100, noWrap: true },
        { key: "counts", title: "产出 / 观测", width: 200 },
        { key: "params", title: "参数摘要", width: 208, mono: true, noWrap: true },
        { key: "created", title: "创建时间", width: 96, mono: true, align: "end", noWrap: true },
      ],
      histRows,
      {
        id: "js_map_jobs",
        selectedId: activeJob ? String(activeJob.id) : undefined,
        selectEvent: "select_job",
        compact: true,
        emptyText: "暂无测绘任务历史：点击「新建任务」或在任意流量上右键 →「JS 后端资产测绘」",
      }
    )
  );

  if (histJobs.length) {
    historyPane.push(
      ui.row(
        [
          ui.text("点击任意任务行即可切回「测绘结果」查看该任务的 API 与证据。", { muted: true, size: "sm" }),
          ui.spacer(),
          histPages > 1 ? ui.pagination("hist_page", histPage, histPages, { siblings: 1, event: "page_changed" }) : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
  }

  /* ---------------- Tab ③：实时轨迹 ---------------- */
  const livePane = [];
  livePane.push(ui.taskList({ title: "后台测绘任务", emptyText: "暂无测绘任务", maxItems: 6 }));

  const hasLiveTrace = !!(
    (liveRun && (liveRun.job || liveRun.url || liveRun.target)) ||
    (stream && (stream.reasoning || stream.content)) ||
    timeline.length
  );

  if (liveRun && (liveRun.job || liveRun.url || liveRun.target)) {
    const stTone = liveRun.running
      ? "accent"
      : liveRun.phase === "error"
      ? "danger"
      : liveRun.phase === "collected"
      ? "warning"
      : "success";
    const stText = liveRun.running
      ? "进行中"
      : liveRun.phase === "error"
      ? "失败"
      : liveRun.phase === "collected"
      ? "仅收集"
      : "已完成";
    livePane.push(
      ui.row(
        [
          ui.badge(stText, stTone),
          ui.text(String(liveRun.jobName || liveRun.url || liveRun.target), { mono: true, size: "sm", truncate: true }),
          ui.spacer(),
          Number(liveRun.round) > 0 ? ui.badge("第 " + Number(liveRun.round) + " 轮", "neutral") : null,
          Number(liveRun.maxSteps) > 0
            ? ui.text(
                "第 " +
                  Number(liveRun.step) +
                  "/" +
                  Number(liveRun.maxSteps) +
                  " 步" +
                  (Number(liveRun.totalSteps) > 0 ? " · 累计 " + Number(liveRun.totalSteps) + " 步" : ""),
                { muted: true, size: "sm" }
              )
            : null,
          !running && hasLiveTrace
            ? ui.button("clear_live", "清空轨迹", { variant: "ghost", icon: "trash" })
            : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
    if (liveRun.label) livePane.push(ui.text(String(liveRun.label), { muted: true, size: "sm" }));
  }

  livePane.push(ui.divider());
  const hasStream = !!(stream && (stream.reasoning || stream.content));
  if (hasStream) {
    livePane.push(
      ui.row(
        [
          ui.heading("Agent 实时输出", 3),
          ui.spacer(),
          stream.model ? ui.badge(String(stream.model), "neutral") : null,
          Number(stream.round) > 0 ? ui.badge("第 " + Number(stream.round) + " 轮", "accent") : null,
          Number(stream.step) > 0
            ? ui.text(
                "第 " +
                  Number(stream.step) +
                  (Number(stream.maxSteps) ? "/" + Number(stream.maxSteps) : "") +
                  " 步" +
                  (Number(stream.totalSteps) > 0 ? " · 累计 " + Number(stream.totalSteps) + " 步" : ""),
                { muted: true, size: "sm" }
              )
            : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
    if (stream.reasoning) {
      livePane.push(ui.code(String(stream.reasoning), { title: "思考过程", language: "markdown", maxHeight: 240 }));
    }
    if (stream.content) {
      livePane.push(ui.code(String(stream.content), { title: "正文输出", language: "markdown", maxHeight: 240 }));
    }
  } else {
    livePane.push(ui.empty("暂无实时输出", "运行测绘任务后，这里会实时展示 Agent 思考与工具调用轨迹"));
  }

  if (timeline.length) {
    const tlPages = Math.max(1, Math.ceil(timeline.length / PAGE_SIZE_TL));
    const tlPage = pageOf(values, "tl_page", tlPages);
    const tlStart = (tlPage - 1) * PAGE_SIZE_TL;
    const tlSlice = timeline.slice(tlStart, tlStart + PAGE_SIZE_TL);
    const timelineRows =
      tab === "live"
        ? tlSlice.map((e, i) => ({
            id: "tl-" + (tlStart + i),
            cells: {
              round: Number(e.round) > 0 ? String(e.round) : "—",
              step: Number(e.step) > 0 ? String(e.step) : "—",
              kind: kindLabel(e.t),
              tool:
                e.t === "tool"
                  ? String(e.tool || "tool")
                  : e.t === "llm"
                  ? "模型输出"
                  : e.t === "done"
                  ? "最终 JSON"
                  : "—",
              detail:
                e.t === "tool"
                  ? (e.args ? "参数 " + String(e.args) : "") + (e.text ? " → " + String(e.text) : "")
                  : String(e.text || ""),
              ms: Number(e.ms) > 0 ? String(e.ms) + " ms" : "—",
              state: e.ok === null || e.ok === undefined ? "—" : ui.badge(e.ok ? "OK" : "失败", e.ok ? "success" : "danger"),
            },
          }))
        : [];
    livePane.push(
      ui.row(
        [
          ui.heading("工具调用时间线", 3),
          ui.spacer(),
          ui.text("共 " + timeline.length + " 条", { muted: true, size: "sm" }),
          tlPages > 1 ? ui.pagination("tl_page", tlPage, tlPages, { siblings: 1, event: "page_changed" }) : null,
        ].filter(Boolean),
        { gap: 8, align: "center", wrap: true }
      )
    );
    livePane.push(
      ui.table(
        [
          { key: "round", title: "轮", width: 44, mono: true, align: "center", noWrap: true },
          { key: "step", title: "步", width: 48, mono: true, align: "center", noWrap: true },
          { key: "kind", title: "类型", width: 88, noWrap: true },
          { key: "tool", title: "工具", width: 156, mono: true, noWrap: true },
          { key: "detail", title: "参数 / 结果摘要", mono: true },
          { key: "ms", title: "耗时", width: 72, mono: true, align: "end", noWrap: true },
          { key: "state", title: "状态", width: 72, noWrap: true },
        ],
        timelineRows,
        { id: "js_map_timeline", compact: true, emptyText: "暂无工具调用" }
      )
    );
  }

  /* ---------------- Tab ④：浏览器与配置（新建任务表单的默认参数） ---------------- */
  const cfgPane = [];
  const modelValue = String(explicitVal(values, "ai_model", cfg.ai_model));
  const reasoningValue = String(explicitVal(values, "ai_reasoning", cfg.ai_reasoning));
  const cfgBrowserMode = normalizeBrowserMode(valOf(values, "cfg_browser_mode", cfg.browser_mode));
  const modelOptions = aiSafe(() => floatsuite.ai.modelOptions(), [{ value: "", label: "跟随全局默认" }]);
  const reasoningOptions = aiSafe(
    () => (modelValue ? floatsuite.ai.reasoningOptions(modelValue) : floatsuite.ai.reasoningOptions()),
    [{ value: "", label: "跟随全局默认" }]
  );

  if (!aiConfigured) {
    cfgPane.push(
      ui.alert(
        "尚未配置 AI 模型：请前往 FloatSuite「设置 → AI」配置 Endpoint 与 API Key 后再运行深度测绘。插件只借用全局配置，不保存任何 API Key。",
        { title: "需要配置 AI", tone: "warning" }
      )
    );
  }
  cfgPane.push(
    ui.text("这里保存的是「新建任务」弹窗的默认参数；每个任务创建时会生成独立参数快照，之后改动默认值不会影响历史任务。", {
      muted: true,
      size: "sm",
    })
  );

  cfgPane.push(ui.divider());
  cfgPane.push(
    ui.row(
      [
        ui.heading("浏览器引擎（SDK v2.10）", 3),
        ui.spacer(),
        ui.badge(
          bEnv.ready ? "Moli 就绪" + (bEnv.moliVersion ? " · " + bEnv.moliVersion : "") : "Moli 未安装",
          bEnv.ready ? "success" : "neutral"
        ),
        ui.badge(
          bEnv.consoleConnected
            ? "console.browser 已连接" + (bEnv.activeTargetTitle ? " · " + String(bEnv.activeTargetTitle).slice(0, 20) : "")
            : "console.browser 未连接",
          bEnv.consoleConnected ? "accent" : "neutral"
        ),
      ],
      { gap: 8, align: "center", wrap: true }
    )
  );
  cfgPane.push(
    ui.select("cfg_browser_mode", BROWSER_OPTIONS, {
      label: "默认浏览器引擎",
      value: cfgBrowserMode,
      event: "cfg_changed",
      stateKey: "cfg_browser_mode",
    })
  );
  cfgPane.push(
    ui.grid(
      2,
      [
        ui.switch("cfg_browser_screenshot", "保存入口页截图（结果页可预览）", {
          checked: truthy(explicitVal(values, "cfg_browser_screenshot", cfg.browser_screenshot)),
          event: "cfg_changed",
          stateKey: "cfg_browser_screenshot",
        }),
        ui.switch("cfg_browser_cookies", "复用浏览器登录 Cookie 到同域抓取 / 探活", {
          checked: truthy(explicitVal(values, "cfg_browser_cookies", cfg.browser_cookies)),
          event: "cfg_changed",
          stateKey: "cfg_browser_cookies",
        }),
      ],
      { gap: 8 }
    )
  );
  cfgPane.push(
    ui.row(
      [
        ui.button("open_gui", "打开带代理浏览器（登录用）", { variant: "outline", icon: "globe" }),
        ui.text("登录完成后切到「复用已连接浏览器」再新建或重跑任务即可带登录态测绘", { muted: true, size: "sm" }),
      ],
      { gap: 8, align: "center", wrap: true }
    )
  );
  cfgPane.push(
    ui.text(
      bEnv.ready
        ? "Moli 无头渲染：动态渲染 + 网络轨迹 + 截图，并提取 page-runtime.json 运行时快照；复用已连接浏览器：直通 console.browser 登录态并提取 Cookie。未安装或未连接时自动降级为静态分析。"
        : "Moli 无头引擎尚未安装：可在 FloatSuite「设置 → 浏览器」一键下载；未安装时自动跳过渲染（console.browser 已连接时仍可用复用模式）。",
      { muted: true, size: "sm" }
    )
  );

  cfgPane.push(ui.divider());
  cfgPane.push(ui.heading("多轮长跑与采集参数", 3));
  cfgPane.push(
    ui.text("无 token 预算限制、每轮用尽自动续轮；0 = 不限（内置安全上限防内存溢出与死循环，连续 2 轮无新产出自动收敛）。", {
      muted: true,
      size: "sm",
    })
  );
  cfgPane.push(
    ui.grid(
      2,
      [
        ui.numberInput("cfg_steps_per_round", {
          label: "每轮推理步数 (1–40)",
          value: Number(explicitVal(values, "cfg_steps_per_round", cfg.steps_per_round)) || 40,
          min: 1,
          max: 40,
          step: 1,
          event: "cfg_changed",
          stateKey: "cfg_steps_per_round",
        }),
        ui.numberInput("cfg_max_rounds", {
          label: "最大轮数 (0 = 不限，内部上限 50)",
          value: Number(explicitVal(values, "cfg_max_rounds", cfg.max_rounds)) || 0,
          min: 0,
          max: 9999,
          step: 1,
          event: "cfg_changed",
          stateKey: "cfg_max_rounds",
        }),
        ui.numberInput("cfg_max_js", {
          label: "最大 JS 数量 (0 = 不限，内部上限 500)",
          value: Number(explicitVal(values, "cfg_max_js", cfg.max_js)) || 0,
          min: 0,
          max: 100000,
          step: 10,
          event: "cfg_changed",
          stateKey: "cfg_max_js",
        }),
        ui.numberInput("cfg_max_js_kb", {
          label: "单 JS 上限 KB (0 = 不限，内部上限 8 MB)",
          value: Number(explicitVal(values, "cfg_max_js_kb", cfg.max_js_kb)) || 0,
          min: 0,
          max: 102400,
          step: 256,
          event: "cfg_changed",
          stateKey: "cfg_max_js_kb",
        }),
      ],
      { gap: 10 }
    )
  );
  cfgPane.push(
    ui.grid(
      3,
      [
        ui.switch("cfg_fetch_maps", "抓取 .js.map 源码映射", {
          checked: truthy(explicitVal(values, "cfg_fetch_maps", cfg.fetch_maps)),
          event: "cfg_changed",
          stateKey: "cfg_fetch_maps",
        }),
        ui.switch("cfg_allow_probe", "允许只读验活 (GET/HEAD/OPTIONS)", {
          checked: truthy(explicitVal(values, "cfg_allow_probe", cfg.allow_probe)),
          event: "cfg_changed",
          stateKey: "cfg_allow_probe",
        }),
        ui.switch("cfg_export_report", "完成后导出工作区报告", {
          checked: truthy(explicitVal(values, "cfg_export_report", cfg.export_report)),
          event: "cfg_changed",
          stateKey: "cfg_export_report",
        }),
      ],
      { gap: 8 }
    )
  );

  cfgPane.push(ui.divider());
  cfgPane.push(ui.heading("默认 AI 模型", 3));
  cfgPane.push(
    ui.grid(
      2,
      [
        ui.select("ai_model", modelOptions, {
          label: "模型",
          value: modelValue,
          event: "cfg_changed",
          stateKey: "ai_model",
        }),
        ui.select("ai_reasoning", reasoningOptions, {
          label: "思考强度",
          value: reasoningValue,
          event: "cfg_changed",
          stateKey: "ai_reasoning",
        }),
      ],
      { gap: 10 }
    )
  );

  cfgPane.push(ui.divider());
  cfgPane.push(ui.heading("默认登录态请求", 3));
  cfgPane.push(
    ui.text("附加到同域静态抓取、Agent 补抓与只读验活请求上（跨域静态 CDN 自动剥离 Cookie / Authorization）。", {
      muted: true,
      size: "sm",
    })
  );
  cfgPane.push(
    ui.input("cfg_headers", {
      label: "自定义请求头（每行 Name: Value）",
      value: String(explicitVal(values, "cfg_headers", cfg.headers)),
      multiline: 3,
      mono: true,
      changeEvent: "cfg_changed",
      stateKey: "cfg_headers",
    })
  );
  cfgPane.push(
    ui.input("cfg_cookies", {
      label: "Cookie",
      value: String(explicitVal(values, "cfg_cookies", cfg.cookies)),
      multiline: 2,
      mono: true,
      changeEvent: "cfg_changed",
      stateKey: "cfg_cookies",
    })
  );

  /* ---------------- 新建任务弹窗（常驻顶层 ui.dialog，SDK v2.8 宽布局 + 折叠高级参数） ---------------- */
  const showNew = !!values["show_new"];
  const fName = String(explicitVal(values, "nj_name", ""));
  const fUrl = String(explicitVal(values, "nj_url", ""));
  const fSteps = Number(explicitVal(values, "nj_steps_per_round", cfg.steps_per_round)) || 40;
  const fRounds = Number(explicitVal(values, "nj_max_rounds", cfg.max_rounds)) || 0;
  const fMaxJs = Number(explicitVal(values, "nj_max_js", cfg.max_js)) || 0;
  const fMaxKb = Number(explicitVal(values, "nj_max_js_kb", cfg.max_js_kb)) || 0;
  const fMaps = truthy(explicitVal(values, "nj_fetch_maps", cfg.fetch_maps));
  const fProbe = truthy(explicitVal(values, "nj_allow_probe", cfg.allow_probe));
  const fBrowserMode = normalizeBrowserMode(explicitVal(values, "nj_browser_mode", cfg.browser_mode));
  const fShot = truthy(explicitVal(values, "nj_browser_screenshot", cfg.browser_screenshot));
  const fCookies = truthy(explicitVal(values, "nj_browser_cookies", cfg.browser_cookies));
  const fReport = truthy(explicitVal(values, "nj_export_report", cfg.export_report));
  const fModel = String(explicitVal(values, "nj_ai_model", cfg.ai_model));
  const fReasoning = String(explicitVal(values, "nj_ai_reasoning", cfg.ai_reasoning));
  const fHeaders = String(explicitVal(values, "nj_headers", cfg.headers));
  const fCookiesText = String(explicitVal(values, "nj_cookies", cfg.cookies));

  const njReasoningOptions = aiSafe(
    () => (fModel ? floatsuite.ai.reasoningOptions(fModel) : floatsuite.ai.reasoningOptions()),
    [{ value: "", label: "跟随全局默认" }]
  );

  const advSummary =
    "每轮 " +
    fSteps +
    " 步 · " +
    (fRounds > 0 ? "≤" + fRounds + " 轮" : "轮数不限") +
    " · JS " +
    (fMaxJs > 0 ? fMaxJs : "不限") +
    " · 单 JS " +
    (fMaxKb > 0 ? fMaxKb + "KB" : "不限");

  const newJobBody = [
    ui.input("nj_url", {
      label: "目标 URL（必填）",
      value: fUrl,
      placeholder: "https://app.example.com/",
      mono: true,
      changeEvent: "job_field",
      submitEvent: "create_job",
    }),
    ui.grid(
      2,
      [
        ui.input("nj_name", {
          label: "任务名称（可选）",
          value: fName,
          placeholder: "例如：生产后台 · 订单模块",
          changeEvent: "job_field",
          submitEvent: "create_job",
        }),
        ui.select("nj_browser_mode", BROWSER_OPTIONS, {
          label: "浏览器引擎",
          value: fBrowserMode,
          event: "job_field",
        }),
      ],
      { gap: 10 }
    ),
    ui.grid(
      2,
      [
        ui.switch("nj_browser_screenshot", "保存入口页截图", { checked: fShot, event: "job_field" }),
        ui.switch("nj_browser_cookies", "复用浏览器登录 Cookie", { checked: fCookies, event: "job_field" }),
        ui.switch("nj_fetch_maps", "抓取 .js.map 源码映射", { checked: fMaps, event: "job_field" }),
        ui.switch("nj_allow_probe", "允许只读验活 (GET/HEAD/OPTIONS)", { checked: fProbe, event: "job_field" }),
        ui.switch("nj_export_report", "完成后导出工作区报告", { checked: fReport, event: "job_field" }),
      ],
      { gap: 8 }
    ),
    fBrowserMode !== "off" && !bEnv.ready && !bEnv.consoleConnected
      ? ui.text("Moli 尚未安装且 console.browser 未连接：本任务将自动降级为静态 HTML + JS 分析。", {
          muted: true,
          size: "sm",
          tone: "warning",
        })
      : null,
    ui.collapse(
      "nj_adv_box",
      "长跑与采集参数",
      [
        ui.grid(
          2,
          [
            ui.numberInput("nj_steps_per_round", {
              label: "每轮推理步数 (1–40)",
              value: fSteps,
              min: 1,
              max: 40,
              step: 1,
              event: "job_field",
            }),
            ui.numberInput("nj_max_rounds", {
              label: "最大轮数 (0 = 不限)",
              value: fRounds,
              min: 0,
              max: 9999,
              step: 1,
              event: "job_field",
            }),
            ui.numberInput("nj_max_js", {
              label: "最大 JS 数 (0 = 不限)",
              value: fMaxJs,
              min: 0,
              max: 100000,
              step: 10,
              event: "job_field",
            }),
            ui.numberInput("nj_max_js_kb", {
              label: "单 JS 上限 KB (0 = 不限)",
              value: fMaxKb,
              min: 0,
              max: 102400,
              step: 256,
              event: "job_field",
            }),
          ],
          { gap: 10 }
        ),
        ui.text("每轮步数用尽且仍有新产出时自动续轮；连续 2 轮无新进展自动收敛，任务最长 24 小时。", {
          muted: true,
          size: "sm",
        }),
      ],
      { defaultOpen: false, subtitle: advSummary }
    ),
    ui.collapse(
      "nj_ai_box",
      "AI 模型与思考强度",
      [
        ui.grid(
          2,
          [
            ui.select("nj_ai_model", modelOptions, { label: "模型", value: fModel, event: "job_field" }),
            ui.select("nj_ai_reasoning", njReasoningOptions, { label: "思考强度", value: fReasoning, event: "job_field" }),
          ],
          { gap: 10 }
        ),
      ],
      { defaultOpen: false, subtitle: fModel ? fModel : "跟随全局默认" }
    ),
    ui.collapse(
      "nj_auth_box",
      "登录态请求头 / Cookie（可选）",
      [
        ui.input("nj_headers", {
          label: "自定义请求头（每行 Name: Value）",
          value: fHeaders,
          placeholder: "Authorization: Bearer xxxx",
          multiline: 2,
          mono: true,
          changeEvent: "job_field",
        }),
        ui.input("nj_cookies", {
          label: "Cookie",
          value: fCookiesText,
          placeholder: "SESSION=xxxx",
          multiline: 2,
          mono: true,
          changeEvent: "job_field",
        }),
      ],
      {
        defaultOpen: false,
        subtitle: fHeaders || fCookiesText ? "已填写自定义登录态" : "已登录态测绘用，仅对同域请求生效",
      }
    ),
    !aiConfigured
      ? ui.alert("尚未配置 AI 模型：任务仍会完成阶段一 JS 资产收集与浏览器观测，但会跳过阶段二深度测绘。", {
          title: "未配置 AI",
          tone: "warning",
        })
      : null,
  ].filter(Boolean);

  /* ---------------- 页面装配（顶层 Tabs + 常驻顶层 Drawer & Dialog） ---------------- */
  const wrap = (nodes) => {
    try {
      if (typeof ui.scroll === "function") return [ui.scroll(nodes)];
    } catch (e) {}
    return nodes;
  };

  const body = [
    ui.tabs(
      "map-tab",
      [
        {
          id: "results",
          label: "测绘结果",
          badge: allEps.length ? String(allEps.length) : undefined,
          children: wrap(resultsPane),
        },
        {
          id: "history",
          label: "历史任务",
          badge: jobs.length ? String(jobs.length) : undefined,
          children: wrap(historyPane),
        },
        { id: "live", label: "实时轨迹", children: wrap(livePane) },
        { id: "settings", label: "浏览器与配置", children: wrap(cfgPane) },
      ],
      { active: tab, event: "tab", stateKey: "map-tab" }
    ),
    // 常驻顶层非模态贴边详情抽屉：固定 id，端点/资产互斥展示，支持切页自动收起
    ui.drawer("detail_drawer", {
      title: detailTitle,
      subtitle: detailSubtitle || undefined,
      open: Boolean(selectedEp || selectedAsset),
      side: "right",
      size: 460,
      mask: false,
      attach: "edge",
      belowTabs: true,
      closeEvent: "close_drawer",
      body: detailBody,
      footer: detailFooter || undefined,
    }),
    // 常驻顶层新建任务弹窗：固定 id，2 列网格 + 折叠高级参数 + 右对齐主按钮
    ui.dialog("new_job_dialog", {
      title: "新建测绘任务",
      subtitle: "阶段一 JS 资产收集 + 浏览器运行时观测 → 阶段二 Agent 多轮深度 API 测绘",
      open: showNew,
      width: 680,
      closeEvent: "close_new_dialog",
      body: newJobBody,
      footer: ui.row(
        [
          ui.button("close_new_dialog", "取消", { variant: "ghost" }),
          ui.spacer(),
          ui.button("create_job", "创建并开始测绘", { variant: "primary", icon: "play" }),
        ],
        { gap: 8, align: "center" }
      ),
    }),
  ];

  return ui.page({
    layout: "full",
    subtitle: "JS 资产收集 · 浏览器运行时观测 · 多轮自主 API 测绘",
    body: body,
  });
}
