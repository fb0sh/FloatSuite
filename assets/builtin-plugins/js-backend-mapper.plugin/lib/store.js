// lib/store.js — 存储层：SQLite(mapper.db) 任务(job)维度 schema、资产/端点读写、配置持久化与共享工具
// 约定：
//   · onTask / onEvent / onAction 走 writeDb()（建表 + 写）；render / onSearch 走 readDb()（只读，不建表）
//   · 每个测绘任务是独立 job：参数快照存 jobs.params，资产与端点都按 job 隔离（可反复重跑、互不污染）
//   · 跨池共享状态一律走 floatsuite.cache（CACHE_KEYS 固定 key），模块级变量不参与跨池通信

const DB_FILE = "mapper.db";
const CONFIG_FILE = "config.json";

export const CACHE_KEYS = {
  stream: "live:stream", // 当前/最近一次任务的 Agent 思考与正文流
  timeline: "live:timeline", // 工具调用时间线（数组）
  run: "live:run", // 当前/最近一次任务的状态桥
};

// 需鉴权的 authType 枚举
export const AUTH_AUTHED = ["bearer", "cookie", "session", "apikey", "basic", "oauth"];

const VALID_HTTP_METHODS = {
  GET: 1,
  POST: 1,
  PUT: 1,
  PATCH: 1,
  DELETE: 1,
  HEAD: 1,
  OPTIONS: 1,
  TRACE: 1,
  CONNECT: 1,
};

export const DEFAULT_CONFIG = {
  version: 2, // 配置架构版本：v2 起取消步数 / token / JS 数量 / 大小的硬上限（0 = 不限）
  ai_model: "",
  ai_reasoning: "",
  steps_per_round: 40, // 每轮 Agent 推理步数（SDK 单次 ai.agent 上限 40；到顶自动续轮）
  max_rounds: 0, // 续轮次数上限，0 = 不限（内部安全上限保护防死循环）
  max_js: 0, // 最大抓取 JS 数量，0 = 不限（内部安全上限保护防内存溢出）
  max_js_kb: 0, // 单个 JS 大小上限 KB，0 = 不限（内部安全上限 8 MB）
  fetch_maps: false,
  allow_probe: false,
  browser_mode: "moli", // SDK v2.10：off | moli（无头渲染）| active（复用 console.browser 已连接浏览器）
  browser_screenshot: true, // 保存入口页截图用于结果页预览
  browser_cookies: true, // 复用浏览器登录 Cookie 到抓取与探活
  export_report: true, // 任务完成后导出工作区报告
  headers: "",
  cookies: "",
};

export function normalizeBrowserMode(v) {
  const s = String(v == null ? "" : v)
    .trim()
    .toLowerCase();
  if (s === "off" || s === "none" || s === "false" || s === "0" || s === "关闭") return "off";
  if (s === "active" || s === "session" || s === "console" || s === "console.browser" || s === "复用浏览器") {
    return "active";
  }
  return "moli";
}

/* ---------------- 通用小工具 ---------------- */

export function clampInt(v, min, max, dflt) {
  if (v === "" || v === null || v === undefined) return dflt;
  const n = Math.round(Number(v));
  if (!isFinite(n)) return dflt;
  return Math.max(min, Math.min(max, n));
}

export function truthy(v) {
  if (typeof v === "boolean") return v;
  if (typeof v === "number") return v !== 0;
  if (typeof v === "string") {
    const s = v.trim().toLowerCase();
    return ["true", "1", "on", "yes", "checked"].indexOf(s) >= 0;
  }
  if (v && typeof v === "object") {
    if ("checked" in v) return truthy(v.checked);
    if ("value" in v) return truthy(v.value);
  }
  return !!v;
}

export function errText(e) {
  if (!e) return "";
  if (typeof e === "string") return e;
  if (e.message) return String(e.message);
  try {
    return JSON.stringify(e);
  } catch (_) {
    return String(e);
  }
}

export function fileNameOf(url) {
  const s = String(url == null ? "" : url).split("?")[0].split("#")[0];
  const i = s.lastIndexOf("/");
  return i >= 0 ? s.slice(i + 1) : s;
}

export function resolveUrl(base, ref) {
  try {
    const b = String(base == null ? "" : base).trim();
    const r = String(ref == null ? "" : ref).trim();
    if (!r) return "";
    if (/^[a-z][a-z0-9+.-]*:\/\//i.test(r)) return new URL(r).href;
    return new URL(r, b).href;
  } catch (e) {
    return "";
  }
}

export function parseHeaderLines(text) {
  const out = {};
  const lines = String(text == null ? "" : text).split(/\r?\n/);
  for (const line of lines) {
    const l = String(line || "").trim();
    if (!l) continue;
    const i = l.indexOf(":");
    if (i <= 0) continue;
    const k = l.slice(0, i).trim();
    const v = l.slice(i + 1).trim();
    if (!k) continue;
    out[k] = v;
  }
  return out;
}

export function parseJsonObj(text) {
  if (text && typeof text === "object" && !Array.isArray(text)) return text;
  try {
    const v = JSON.parse(String(text == null ? "" : text || "{}"));
    return v && typeof v === "object" && !Array.isArray(v) ? v : {};
  } catch (e) {
    return {};
  }
}

// 目标 URL 归一：id/origin = scheme://host[:port]；url = 入口页（去掉 hash）
export function parseTargetUrl(input) {
  let s = String(input == null ? "" : input).trim().replace(/\s+/g, "");
  if (!s) return null;
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(s)) {
    // 拒绝 javascript: / data: 这类非网络协议（但不影响 IP:port 或 host:port 形式）
    if (/^[a-z][a-z0-9+.-]*:/i.test(s) && !/^[a-z0-9.-]+:\d+(?:[/?#]|$)/i.test(s)) return null;
    s = "https://" + s;
  }
  let u = null;
  try {
    u = new URL(s);
  } catch (e) {
    return null;
  }
  const scheme = String(u.protocol || "").replace(/:$/, "").toLowerCase();
  if (scheme !== "http" && scheme !== "https") return null;
  if (!u.hostname) return null;
  const origin = scheme + "://" + u.host;
  const path = u.pathname || "/";
  const url = origin + path + (u.search || "");
  return {
    id: origin,
    origin: origin,
    scheme: scheme,
    host: String(u.hostname || "").toLowerCase(),
    port: Number(u.port) || (scheme === "https" ? 443 : 80),
    url: url,
    path: path,
  };
}

function isIpHost(h) {
  const s = String(h || "");
  return /^\d{1,3}(\.\d{1,3}){3}$/.test(s) || s.indexOf(":") >= 0;
}

function baseSite(h) {
  const p = String(h || "").split(".");
  return p.length >= 2 ? p.slice(-2).join(".") : String(h || "");
}

// 同域/子域/父域判定（微前端子应用入口常见同主域）。IP 只做精确匹配。
export function hostRelated(absUrl, target) {
  let u = null;
  try {
    u = new URL(String(absUrl || ""));
  } catch (e) {
    u = null;
  }
  const h = String((u && u.hostname) || "").toLowerCase();
  const t = String((target && target.host) || "").toLowerCase();
  if (!h || !t) return false;
  if (h === t) return true;
  if (isIpHost(h) || isIpHost(t)) return false;
  if (h.endsWith("." + t)) return true;
  if (t.endsWith("." + h)) return true;
  return baseSite(h) === baseSite(t);
}

function runTx(db, fn) {
  if (db && typeof db.transaction === "function") {
    return db.transaction(fn);
  }
  return fn();
}

/* ---------------- 配置（新建任务表单的默认参数） ---------------- */

export function normalizeConfig(raw) {
  const src = raw && typeof raw === "object" ? raw : {};
  // 旧版配置（无 version 标记）：max_steps / max_js / max_js_kb 是硬上限，升级后统一改为「不限 / 自动续轮」
  const legacy = src.version !== 2;
  const c = Object.assign({}, DEFAULT_CONFIG, src);
  return {
    version: 2,
    ai_model: String(c.ai_model == null ? "" : c.ai_model).slice(0, 80),
    ai_reasoning: String(c.ai_reasoning == null ? "" : c.ai_reasoning).slice(0, 40),
    steps_per_round: legacy ? DEFAULT_CONFIG.steps_per_round : clampInt(c.steps_per_round, 1, 40, 40),
    max_rounds: legacy ? DEFAULT_CONFIG.max_rounds : clampInt(c.max_rounds, 0, 9999, 0),
    max_js: legacy ? DEFAULT_CONFIG.max_js : clampInt(c.max_js, 0, 100000, 0),
    max_js_kb: legacy ? DEFAULT_CONFIG.max_js_kb : clampInt(c.max_js_kb, 0, 102400, 0),
    fetch_maps: truthy(c.fetch_maps),
    allow_probe: truthy(c.allow_probe),
    browser_mode: legacy ? "moli" : normalizeBrowserMode(c.browser_mode),
    browser_screenshot: truthy(c.browser_screenshot),
    browser_cookies: truthy(c.browser_cookies),
    export_report: truthy(c.export_report),
    headers: String(c.headers == null ? "" : c.headers).slice(0, 8000),
    cookies: String(c.cookies == null ? "" : c.cookies).slice(0, 8000),
  };
}

export function loadConfig() {
  try {
    return normalizeConfig(floatsuite.data.readJson(CONFIG_FILE, null));
  } catch (e) {
    return normalizeConfig(null);
  }
}

export function saveConfig(patch) {
  const next = normalizeConfig(Object.assign({}, loadConfig(), patch && typeof patch === "object" ? patch : {}));
  try {
    floatsuite.data.writeJson(CONFIG_FILE, next, { pretty: true });
  } catch (e) {}
  return next;
}

/* ---------------- SQLite schema ---------------- */

const JOBS_SQL = `CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY,
  name TEXT,
  url TEXT NOT NULL,
  target TEXT,
  host TEXT,
  status TEXT,
  source TEXT,
  params TEXT,
  stats TEXT,
  created_at INTEGER,
  updated_at INTEGER,
  started_at INTEGER,
  finished_at INTEGER
)`;

const ASSETS_SQL = `CREATE TABLE IF NOT EXISTS assets (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  job TEXT NOT NULL,
  target TEXT,
  url TEXT NOT NULL,
  filename TEXT,
  kind TEXT,
  via TEXT,
  size INTEGER,
  source TEXT,
  clue_count INTEGER DEFAULT 0,
  clues TEXT,
  fetched_at INTEGER,
  UNIQUE(job, url)
)`;

const ENDPOINTS_SQL = `CREATE TABLE IF NOT EXISTS endpoints (
  id TEXT PRIMARY KEY,
  job TEXT NOT NULL,
  target TEXT,
  method TEXT,
  base_url TEXT,
  path TEXT,
  full_url TEXT,
  query TEXT,
  auth_type TEXT,
  params TEXT,
  body_example TEXT,
  caller_module TEXT,
  source_file TEXT,
  evidence TEXT,
  category TEXT,
  confidence INTEGER,
  probe_status INTEGER,
  probe_detail TEXT,
  created_at INTEGER,
  updated_at INTEGER
)`;

const INDEX_SQL = [
  "CREATE INDEX IF NOT EXISTS idx_jobs_created ON jobs(created_at)",
  "CREATE INDEX IF NOT EXISTS idx_assets_job ON assets(job)",
  "CREATE INDEX IF NOT EXISTS idx_endpoints_job ON endpoints(job)",
];

function hasColumn(db, table, col) {
  try {
    db.queryOne("SELECT " + col + " FROM " + table + " LIMIT 1");
    return true;
  } catch (e) {
    return false;
  }
}

function tableExists(db, name) {
  try {
    return (db.tables() || []).indexOf(name) >= 0;
  } catch (e) {
    return false;
  }
}

// 旧版（target 维度）数据 → 任务(job)维度：每个旧 target 升格为「历史测绘」任务，已有数据不丢
function migrateLegacy(db) {
  const legacyAssets = !hasColumn(db, "assets", "job");
  const legacyEndpoints = !hasColumn(db, "endpoints", "job");
  if (!legacyAssets && !legacyEndpoints) return;

  const legacy = {}; // targetId -> { url, host, at }
  function register(targetId, fallbackUrl) {
    const t = String(targetId || "");
    if (!t) return;
    if (!legacy[t]) legacy[t] = { url: String(fallbackUrl || t), host: "", at: Date.now() };
  }

  if (tableExists(db, "targets")) {
    try {
      const rows = db.query("SELECT id, url, origin, host, updated_at FROM targets") || [];
      for (const r of rows) {
        if (!r || !r.id) continue;
        legacy[String(r.id)] = {
          url: String(r.url || r.origin || r.id),
          host: String(r.host || ""),
          at: Number(r.updated_at) || Date.now(),
        };
      }
    } catch (e) {}
  }

  let oldAssets = [];
  if (legacyAssets) {
    try {
      oldAssets =
        db.query("SELECT target, url, filename, kind, via, size, source, clue_count, clues, fetched_at FROM assets") || [];
    } catch (e) {
      oldAssets = [];
    }
    for (const a of oldAssets) register(a && a.target, a && a.url);
  }
  if (legacyEndpoints) {
    try {
      const rows = db.query("SELECT DISTINCT target FROM endpoints") || [];
      for (const r of rows) register(r && r.target);
    } catch (e) {}
  }

  for (const t of Object.keys(legacy)) {
    const info = legacy[t];
    if (!info.host) {
      try {
        info.host = new URL(info.url).hostname;
      } catch (e) {
        info.host = t;
      }
    }
    try {
      db.exec(
        "INSERT OR IGNORE INTO jobs (id, name, url, target, host, status, source, params, stats, created_at, updated_at, started_at, finished_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        [
          "legacy:" + t,
          "历史测绘 · " + info.host,
          info.url,
          t,
          info.host,
          "done",
          "legacy",
          "{}",
          "{}",
          info.at,
          info.at,
          info.at,
          info.at,
        ]
      );
    } catch (e) {}
  }

  if (legacyAssets) {
    try {
      db.exec("DROP TABLE assets");
    } catch (e) {}
    db.exec(ASSETS_SQL);
    for (const a of oldAssets) {
      if (!a || !a.url) continue;
      try {
        db.exec(
          "INSERT OR IGNORE INTO assets (job, target, url, filename, kind, via, size, source, clue_count, clues, fetched_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
          [
            "legacy:" + String(a.target || "unknown"),
            String(a.target || ""),
            String(a.url || ""),
            String(a.filename || ""),
            String(a.kind || "js"),
            String(a.via || ""),
            Number(a.size) || 0,
            String(a.source || ""),
            Number(a.clue_count) || 0,
            String(a.clues || "[]"),
            Number(a.fetched_at) || Date.now(),
          ]
        );
      } catch (e) {}
    }
  }
  if (legacyEndpoints) {
    try {
      db.exec("ALTER TABLE endpoints ADD COLUMN job TEXT");
    } catch (e) {}
    try {
      db.exec("UPDATE endpoints SET job = 'legacy:' || target WHERE job IS NULL OR job = ''");
    } catch (e) {}
  }
}

export function writeDb() {
  const db = floatsuite.data.sqlite(DB_FILE);
  db.exec(JOBS_SQL);
  db.exec(ASSETS_SQL);
  db.exec(ENDPOINTS_SQL);
  migrateLegacy(db);
  for (const sql of INDEX_SQL) {
    try {
      db.exec(sql);
    } catch (e) {}
  }
  return db;
}

// render / onSearch 只读入口：库文件不存在时返回 null，不触发任何写操作
export function readDb() {
  try {
    if (typeof floatsuite.data.exists === "function" && !floatsuite.data.exists(DB_FILE)) return null;
    return floatsuite.data.sqlite(DB_FILE);
  } catch (e) {
    return null;
  }
}

export function hasTable(db, name) {
  try {
    return (db.tables() || []).indexOf(name) >= 0;
  } catch (e) {
    return false;
  }
}

/* ---------------- jobs（任务） ---------------- */

// 可读的任务编号：job_0001、job_0002…（按已有编号取最大值 +1，便于在结果/日志/历史里引用）
export function nextJobSeq(db) {
  let max = 0;
  try {
    const rows = db.query("SELECT id FROM jobs") || [];
    for (const r of rows) {
      const m = /^job_(\d+)$/.exec(String((r && r.id) || ""));
      if (m) max = Math.max(max, Number(m[1]) || 0);
    }
  } catch (e) {}
  return "job_" + String("0000" + String(max + 1)).slice(-4);
}

export function jobDisplayName(target, name) {
  const n = String(name == null ? "" : name).trim();
  if (n) return n.slice(0, 80);
  const host = String((target && target.host) || "").slice(0, 80);
  return host || "未命名任务";
}

export function createJob(db, opts) {
  const o = opts && typeof opts === "object" ? opts : {};
  const target = o.target;
  if (!target) return null;
  const now = Date.now();
  let id = String(o.id || nextJobSeq(db));
  if (getJob(db, id)) {
    id = nextJobSeq(db) + "_" + String(now).slice(-4);
  }
  const row = {
    id: id,
    name: jobDisplayName(target, o.name),
    url: String(target.url || ""),
    target: String(target.id || ""),
    host: String(target.host || ""),
    status: "queued",
    source: String(o.source || "page"),
    params: JSON.stringify(normalizeConfig(o.params)),
    stats: "{}",
    created_at: now,
    updated_at: now,
    started_at: 0,
    finished_at: 0,
  };
  db.exec(
    "INSERT INTO jobs (id, name, url, target, host, status, source, params, stats, created_at, updated_at, started_at, finished_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
    [
      row.id,
      row.name,
      row.url,
      row.target,
      row.host,
      row.status,
      row.source,
      row.params,
      row.stats,
      row.created_at,
      row.updated_at,
      row.started_at,
      row.finished_at,
    ]
  );
  return row;
}

export function getJob(db, id) {
  const jid = String(id == null ? "" : id);
  if (!jid) return null;
  try {
    return db.queryOne("SELECT * FROM jobs WHERE id = ? LIMIT 1", [jid]) || null;
  } catch (e) {
    return null;
  }
}

export function listJobs(db, limit) {
  const lim = Math.max(1, Math.min(Number(limit) || 100, 500));
  try {
    return (
      db.query(
        "SELECT j.id, j.name, j.url, j.target, j.host, j.status, j.source, j.params, j.stats, j.created_at, j.updated_at, j.started_at, j.finished_at, " +
          "(SELECT COUNT(*) FROM assets a WHERE a.job = j.id) AS asset_count, " +
          "(SELECT COUNT(*) FROM endpoints e WHERE e.job = j.id) AS api_count " +
          "FROM jobs j ORDER BY j.created_at DESC LIMIT ?",
        [lim]
      ) || []
    );
  } catch (e) {
    return [];
  }
}

export function updateJob(db, id, patch) {
  const jid = String(id == null ? "" : id);
  const cur = getJob(db, jid);
  if (!cur) return null;
  const p = patch && typeof patch === "object" ? patch : {};
  const now = Date.now();
  const stats =
    p.stats === undefined
      ? String(cur.stats || "{}")
      : typeof p.stats === "string"
      ? p.stats
      : JSON.stringify(p.stats || {});
  try {
    db.exec("UPDATE jobs SET status = ?, stats = ?, name = ?, started_at = ?, finished_at = ?, updated_at = ? WHERE id = ?", [
      p.status === undefined ? String(cur.status || "") : String(p.status),
      stats,
      p.name === undefined ? String(cur.name || "") : String(p.name).slice(0, 80),
      p.started_at === undefined ? Number(cur.started_at) || 0 : Number(p.started_at) || 0,
      p.finished_at === undefined ? Number(cur.finished_at) || 0 : Number(p.finished_at) || 0,
      now,
      jid,
    ]);
  } catch (e) {}
  return Object.assign({}, cur, p, { updated_at: now });
}

export function mergeJobStats(db, id, patch) {
  const cur = getJob(db, id);
  if (!cur) return null;
  const base = parseJsonObj(cur.stats);
  const next = Object.assign({}, base, patch && typeof patch === "object" ? patch : {});
  try {
    db.exec("UPDATE jobs SET stats = ?, updated_at = ? WHERE id = ?", [JSON.stringify(next), Date.now(), String(id)]);
  } catch (e) {}
  return next;
}

export function deleteJob(db, id) {
  const jid = String(id == null ? "" : id);
  if (!jid) return false;
  try {
    runTx(db, () => {
      db.exec("DELETE FROM assets WHERE job = ?", [jid]);
      db.exec("DELETE FROM endpoints WHERE job = ?", [jid]);
      db.exec("DELETE FROM jobs WHERE id = ?", [jid]);
    });
    return true;
  } catch (e) {
    return false;
  }
}

export function clearJobData(db, id) {
  const jid = String(id == null ? "" : id);
  if (!jid) return false;
  try {
    runTx(db, () => {
      db.exec("DELETE FROM assets WHERE job = ?", [jid]);
      db.exec("DELETE FROM endpoints WHERE job = ?", [jid]);
    });
    return true;
  } catch (e) {
    return false;
  }
}

export function clearAllJobs(db) {
  try {
    runTx(db, () => {
      db.exec("DELETE FROM assets");
      db.exec("DELETE FROM endpoints");
      db.exec("DELETE FROM jobs");
    });
  } catch (e) {}
}

/* ---------------- assets（按 job 隔离） ---------------- */

export function upsertAsset(db, jobId, a) {
  const now = Date.now();
  const job = String(jobId == null ? "" : jobId);
  const exist = db.queryOne("SELECT id FROM assets WHERE job = ? AND url = ?", [job, a.url]);
  const args = [
    String(a.filename || fileNameOf(a.url) || ""),
    String(a.kind || "js"),
    String(a.via || ""),
    Number(a.size) || 0,
    String(a.source == null ? "" : a.source),
    Number(a.clue_count) || 0,
    String(a.clues || "[]"),
    now,
  ];
  if (exist && exist.id) {
    db.exec(
      "UPDATE assets SET filename=?, kind=?, via=?, size=?, source=?, clue_count=?, clues=?, fetched_at=? WHERE id=?",
      args.concat([exist.id])
    );
  } else {
    db.exec(
      "INSERT INTO assets (filename, kind, via, size, source, clue_count, clues, fetched_at, job, target, url) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
      args.concat([job, String(a.target || ""), String(a.url || "")])
    );
  }
}

export function getAssetByUrl(db, jobId, url) {
  try {
    return (
      db.queryOne("SELECT id, url, filename, kind, size, clue_count FROM assets WHERE job = ? AND url = ?", [
        String(jobId == null ? "" : jobId),
        String(url == null ? "" : url),
      ]) || null
    );
  } catch (e) {
    return null;
  }
}

// 抽屉只读预览：仅截前 maxChars 字符，避免把几 MB 源码读进 render VM
export function getAssetPreview(db, id, maxChars) {
  const num = Number(id);
  if (!isFinite(num) || num <= 0) return null;
  const lim = Math.max(512, Math.min(Number(maxChars) || 8000, 32000));
  try {
    return (
      db.queryOne(
        "SELECT id, job, target, url, filename, kind, via, size, clue_count, clues, fetched_at, SUBSTR(source, 1, ?) AS preview FROM assets WHERE id = ? LIMIT 1",
        [lim, num]
      ) || null
    );
  } catch (e) {
    return null;
  }
}

export function listAssetMeta(db, jobId, limit) {
  const lim = Math.max(1, Math.min(Number(limit) || 500, 2000));
  const cols = "id, job, target, url, filename, kind, via, size, clue_count, clues, fetched_at";
  try {
    return (
      db.query("SELECT " + cols + " FROM assets WHERE job = ? ORDER BY id LIMIT ?", [
        String(jobId == null ? "" : jobId),
        lim,
      ]) || []
    );
  } catch (e) {
    return [];
  }
}

export function countAssets(db, jobId) {
  try {
    const r = db.queryOne("SELECT COUNT(*) AS n FROM assets WHERE job = ?", [String(jobId == null ? "" : jobId)]);
    return Number(r && r.n) || 0;
  } catch (e) {
    return 0;
  }
}

// 按文件/URL 片段定位任务内资产并取源码（Agent 的 read_js_slice 用）
export function findAsset(db, jobId, file) {
  const needle = String(file == null ? "" : file).trim();
  if (!needle) return null;
  const low = needle.toLowerCase();
  const base = fileNameOf(needle).toLowerCase();
  let rows = [];
  try {
    rows =
      db.query("SELECT id, url, filename, kind, size FROM assets WHERE job = ? ORDER BY id", [
        String(jobId == null ? "" : jobId),
      ]) || [];
  } catch (e) {
    rows = [];
  }
  let pick = null;
  for (const r of rows) {
    if (String(r.url) === needle || String(r.filename || "") === needle) {
      pick = r;
      break;
    }
  }
  if (!pick) {
    for (const r of rows) {
      if (String(r.url).toLowerCase().endsWith(low)) {
        pick = r;
        break;
      }
    }
  }
  if (!pick) {
    for (const r of rows) {
      if (String(r.url).toLowerCase().indexOf(low) >= 0 || String(r.filename || "").toLowerCase() === base) {
        pick = r;
        break;
      }
    }
  }
  if (!pick) return null;
  let full = null;
  try {
    full = db.queryOne("SELECT source FROM assets WHERE id = ?", [pick.id]);
  } catch (e) {
    full = null;
  }
  return {
    id: pick.id,
    url: pick.url,
    filename: pick.filename,
    kind: pick.kind,
    size: pick.size,
    source: String((full && full.source) || ""),
  };
}

export function parseClues(json) {
  if (!json) return [];
  if (Array.isArray(json)) return json;
  try {
    const v = JSON.parse(String(json));
    return Array.isArray(v) ? v : [];
  } catch (e) {
    return [];
  }
}

/* ---------------- endpoints（按 job 隔离） ---------------- */

export function normalizeAuthType(v) {
  const s = String(v == null ? "" : v).trim().toLowerCase();
  if (!s) return "unknown";
  if (
    s === "none" ||
    s === "no" ||
    s === "n/a" ||
    s === "public" ||
    s === "open" ||
    s === "anonymous" ||
    s === "unauth" ||
    s === "unauthenticated" ||
    s === "无" ||
    s === "未鉴权" ||
    s === "无鉴权"
  ) {
    return "none";
  }
  if (
    s.indexOf("no auth") >= 0 ||
    s.indexOf("no-auth") >= 0 ||
    s.indexOf("no authentication") >= 0 ||
    s.indexOf("无鉴权") >= 0 ||
    s.indexOf("未鉴权") >= 0 ||
    s.indexOf("public") >= 0 ||
    s.indexOf("anonymous") >= 0
  ) {
    return "none";
  }
  if (s.indexOf("bearer") >= 0 || s.indexOf("jwt") >= 0 || s.indexOf("token") >= 0) return "bearer";
  if (s.indexOf("cookie") >= 0) return "cookie";
  if (s.indexOf("session") >= 0) return "session";
  if (s.indexOf("api key") >= 0 || s.indexOf("api-key") >= 0 || s.indexOf("apikey") >= 0 || s.indexOf("x-api-key") >= 0) {
    return "apikey";
  }
  if (s.indexOf("basic") >= 0) return "basic";
  if (s.indexOf("oauth") >= 0 || s.indexOf("oidc") >= 0) return "oauth";
  return "unknown";
}

function normConfidence(v) {
  if (typeof v === "string") {
    const s = v.trim().toLowerCase();
    if (s === "high" || s === "confirmed" || s === "certain" || s === "确定") return 90;
    if (s === "medium" || s === "mid" || s === "likely" || s === "可能") return 65;
    if (s === "low" || s === "guess" || s === "suspect" || s === "疑似") return 35;
  }
  const n = Math.round(Number(v));
  if (!isFinite(n) || n <= 0) return 60;
  return Math.max(0, Math.min(100, n));
}

function sval(raw, keys) {
  for (const k of keys) {
    const v = raw[k];
    if (v === undefined || v === null || v === "") continue;
    if (typeof v === "string") return v;
    if (typeof v === "number" || typeof v === "boolean") return String(v);
    try {
      return JSON.stringify(v);
    } catch (e) {
      return String(v);
    }
  }
  return "";
}

function fieldStr(v, max) {
  let s = "";
  if (typeof v === "string") s = v;
  else if (v === undefined || v === null) s = "";
  else {
    try {
      s = JSON.stringify(v);
    } catch (e) {
      s = String(v);
    }
  }
  s = String(s == null ? "" : s).trim();
  return s.length > max ? s.slice(0, max) : s;
}

function joinBaseAndPath(baseUrl, path) {
  const b = String(baseUrl || "").replace(/\/+$/, "");
  const p = path.startsWith("/") ? path : "/" + path;
  try {
    const bu = new URL(b);
    const bp = bu.pathname.replace(/\/+$/, "");
    // 防止 baseUrl 带 /api/v1 且 path 也以 /api/v1/... 开头时出现重复前缀
    if (bp && (p === bp || p.startsWith(bp + "/") || p.startsWith(bp + "?"))) {
      return bu.origin + p;
    }
  } catch (e) {}
  return b + p;
}

// 归一化 Agent record_endpoints 传入的端点，返回可直接落库的结构（id 含 job，跨任务互不覆盖）
export function normalizeEndpoint(jobId, target, raw) {
  if (!raw || typeof raw !== "object") return null;
  let method = sval(raw, ["method", "httpMethod", "verb"]).trim().toUpperCase() || "GET";
  if (!VALID_HTTP_METHODS[method]) method = "GET";

  let baseUrl = sval(raw, ["baseUrl", "base_url", "base"]).trim();
  let path = sval(raw, ["path", "endpoint", "uri"]).trim();
  let fullUrl = sval(raw, ["fullUrl", "full_url", "url"]).trim();

  if (baseUrl && !/^https?:\/\//i.test(baseUrl)) {
    baseUrl = baseUrl.startsWith("/") ? target.origin + baseUrl : target.origin + "/" + baseUrl;
  }
  if (fullUrl && !/^https?:\/\//i.test(fullUrl)) {
    const b = /^https?:\/\//i.test(baseUrl) ? baseUrl : target.origin;
    fullUrl = joinBaseAndPath(b, fullUrl);
  }
  if (!fullUrl && path) {
    if (/^https?:\/\//i.test(path)) {
      fullUrl = path;
    } else {
      const b = /^https?:\/\//i.test(baseUrl) ? baseUrl : target.origin;
      fullUrl = joinBaseAndPath(b, path);
    }
  }
  if (!fullUrl || !/^https?:\/\//i.test(fullUrl)) return null;
  let query = "";
  let normalizedFull = "";
  try {
    const u = new URL(fullUrl);
    const sch = String(u.protocol || "").replace(/:$/, "").toLowerCase();
    if (sch !== "http" && sch !== "https") return null;
    if (!baseUrl) baseUrl = u.origin;
    if (!path) path = u.pathname + (u.search || "");
    query = String(u.search || "").replace(/^\?/, "");
    // 归一化默认端口、主机名大小写并剥离 #hash，确保同端点准确去重
    normalizedFull = u.origin + (u.pathname || "/") + (u.search || "");
  } catch (e) {
    return null;
  }
  if (!path.startsWith("/")) path = "/" + path;

  const fullUrlOut = normalizedFull.slice(0, 1200);
  const job = String(jobId == null ? "" : jobId);
  const id = job + "|" + target.id + "|" + method + "|" + fullUrlOut;
  return {
    id: id,
    job: job,
    target: target.id,
    method: method,
    baseUrl: baseUrl.slice(0, 400),
    path: path.slice(0, 600),
    fullUrl: fullUrlOut,
    query: query.slice(0, 600),
    authType: normalizeAuthType(sval(raw, ["authType", "auth_type", "auth", "authorization"])),
    params: fieldStr(raw.params !== undefined ? raw.params : raw.parameters, 1200),
    bodyExample: fieldStr(
      raw.bodyExample !== undefined ? raw.bodyExample : raw.body_example !== undefined ? raw.body_example : raw.body,
      1500
    ),
    callerModule: fieldStr(
      raw.callerModule !== undefined ? raw.callerModule : raw.caller_module !== undefined ? raw.caller_module : raw.module,
      200
    ),
    sourceFile: fieldStr(
      raw.sourceFile !== undefined ? raw.sourceFile : raw.source_file !== undefined ? raw.source_file : raw.file,
      300
    ),
    evidence: fieldStr(raw.evidence !== undefined ? raw.evidence : raw.snippet, 2400),
    category: fieldStr(raw.category, 80) || "未分类",
    confidence: normConfidence(raw.confidence),
  };
}

function isGenericCategory(c) {
  return !c || c === "未分类" || c === "运行时观测";
}

export function upsertEndpoint(db, jobId, target, raw) {
  const ep = normalizeEndpoint(jobId, target, raw);
  if (!ep) return null;
  const now = Date.now();
  let old = null;
  try {
    old = db.queryOne("SELECT * FROM endpoints WHERE id = ?", [ep.id]);
  } catch (e) {
    old = null;
  }
  if (old) {
    const auth = ep.authType !== "unknown" ? ep.authType : String(old.auth_type || "unknown");
    const oldCat = String(old.category || "未分类");
    const category = !isGenericCategory(ep.category)
      ? ep.category
      : !isGenericCategory(oldCat)
      ? oldCat
      : ep.category !== "未分类"
      ? ep.category
      : oldCat;
    const oldEv = String(old.evidence || "");
    const nextEv =
      ep.evidence && (!oldEv || !ep.evidence.startsWith("浏览器观测：") || oldEv.startsWith("浏览器观测："))
        ? ep.evidence
        : oldEv;
    const oldMod = String(old.caller_module || "");
    const nextMod =
      ep.callerModule && (ep.callerModule.indexOf("运行时观测") < 0 || !oldMod) ? ep.callerModule : oldMod || ep.callerModule;
    const oldSrc = String(old.source_file || "");
    const nextSrc =
      ep.sourceFile && (ep.sourceFile !== "network trace" || !oldSrc) ? ep.sourceFile : oldSrc || ep.sourceFile;
    const val = {
      base_url: ep.baseUrl || String(old.base_url || ""),
      path: ep.path || String(old.path || ""),
      query: ep.query || String(old.query || ""),
      params: ep.params || String(old.params || ""),
      body_example: ep.bodyExample || String(old.body_example || ""),
      caller_module: nextMod,
      source_file: nextSrc,
      evidence: nextEv,
      confidence: Math.max(Number(old.confidence) || 0, ep.confidence),
    };
    db.exec(
      "UPDATE endpoints SET method=?, base_url=?, path=?, full_url=?, query=?, auth_type=?, params=?, body_example=?, caller_module=?, source_file=?, evidence=?, category=?, confidence=?, updated_at=? WHERE id=?",
      [
        ep.method,
        val.base_url,
        val.path,
        ep.fullUrl,
        val.query,
        auth,
        val.params,
        val.body_example,
        val.caller_module,
        val.source_file,
        val.evidence,
        category,
        val.confidence,
        now,
        ep.id,
      ]
    );
    return ep;
  }
  db.exec(
    "INSERT INTO endpoints (id, job, target, method, base_url, path, full_url, query, auth_type, params, body_example, caller_module, source_file, evidence, category, confidence, probe_status, probe_detail, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
    [
      ep.id,
      ep.job,
      ep.target,
      ep.method,
      ep.baseUrl,
      ep.path,
      ep.fullUrl,
      ep.query,
      ep.authType,
      ep.params,
      ep.bodyExample,
      ep.callerModule,
      ep.sourceFile,
      ep.evidence,
      ep.category,
      ep.confidence,
      0,
      "",
      now,
      now,
    ]
  );
  return ep;
}

export function listEndpointMeta(db, jobId, limit) {
  const lim = Math.max(1, Math.min(Number(limit) || 2000, 5000));
  const cols =
    "id, job, target, method, base_url, path, full_url, query, auth_type, caller_module, source_file, category, confidence, probe_status, probe_detail, updated_at";
  try {
    return (
      db.query(
        "SELECT " + cols + " FROM endpoints WHERE job = ? ORDER BY confidence DESC, updated_at DESC LIMIT ?",
        [String(jobId == null ? "" : jobId), lim]
      ) || []
    );
  } catch (e) {
    return [];
  }
}

export function getEndpoint(db, id) {
  try {
    return db.queryOne("SELECT * FROM endpoints WHERE id = ? LIMIT 1", [String(id == null ? "" : id)]) || null;
  } catch (e) {
    return null;
  }
}

// 报告导出用：取任务内全部端点的完整列（含 evidence / body_example / params）
export function listEndpointsFull(db, jobId, limit) {
  const lim = Math.max(1, Math.min(Number(limit) || 2000, 5000));
  try {
    return (
      db.query("SELECT * FROM endpoints WHERE job = ? ORDER BY confidence DESC, updated_at DESC LIMIT ?", [
        String(jobId == null ? "" : jobId),
        lim,
      ]) || []
    );
  } catch (e) {
    return [];
  }
}

export function countEndpoints(db, jobId) {
  try {
    const r = db.queryOne("SELECT COUNT(*) AS n FROM endpoints WHERE job = ?", [String(jobId == null ? "" : jobId)]);
    return Number(r && r.n) || 0;
  } catch (e) {
    return 0;
  }
}

export function endpointAuthStats(db, jobId) {
  try {
    const rows =
      db.query("SELECT auth_type, COUNT(*) AS n FROM endpoints WHERE job = ? GROUP BY auth_type", [
        String(jobId == null ? "" : jobId),
      ]) || [];
    let auth = 0;
    let unauth = 0;
    for (const r of rows) {
      const a = String(r.auth_type || "").toLowerCase();
      const n = Number(r.n) || 0;
      if (AUTH_AUTHED.indexOf(a) >= 0) auth += n;
      else if (a === "none") unauth += n;
    }
    return { auth: auth, unauth: unauth };
  } catch (e) {
    return { auth: 0, unauth: 0 };
  }
}

export function updateProbe(db, jobId, fullUrl, method, status, detail) {
  try {
    const m = String(method || "").toUpperCase();
    const job = String(jobId == null ? "" : jobId);
    let url = String(fullUrl || "");
    try {
      const u = new URL(url);
      url = u.origin + (u.pathname || "/") + (u.search || "");
    } catch (e) {}
    let row = db.queryOne("SELECT id FROM endpoints WHERE job = ? AND full_url = ? AND UPPER(method) = ?", [job, url, m]);
    if (!row) row = db.queryOne("SELECT id FROM endpoints WHERE job = ? AND full_url = ?", [job, url]);
    if (!row || !row.id) return false;
    db.exec("UPDATE endpoints SET probe_status = ?, probe_detail = ?, updated_at = ? WHERE id = ?", [
      Number(status) || 0,
      String(detail || "").slice(0, 200),
      Date.now(),
      row.id,
    ]);
    return true;
  } catch (e) {
    return false;
  }
}

function escapeLike(s) {
  return String(s).replace(/\\/g, "\\\\").replace(/%/g, "\\%").replace(/_/g, "\\_");
}

export function searchEndpoints(db, q, limit) {
  const lim = Math.max(1, Math.min(Number(limit) || 20, 50));
  const raw = String(q == null ? "" : q).trim();
  if (!raw) return [];
  const like = "%" + escapeLike(raw) + "%";
  try {
    return (
      db.query(
        "SELECT id, job, target, method, full_url, path, caller_module, source_file, category, confidence FROM endpoints " +
          "WHERE full_url LIKE ? ESCAPE '\\' OR path LIKE ? ESCAPE '\\' OR caller_module LIKE ? ESCAPE '\\' OR source_file LIKE ? ESCAPE '\\' OR evidence LIKE ? ESCAPE '\\' " +
          "ORDER BY confidence DESC, updated_at DESC LIMIT ?",
        [like, like, like, like, like, lim]
      ) || []
    );
  } catch (e) {
    return [];
  }
}
