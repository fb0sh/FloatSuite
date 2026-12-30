// lib/store.js —— 配置与发现持久层
// 配置落 .floatsuite/data/vuln-scan/config.json，发现与 AI 复核结果落同目录 vuln.db（插件独立 SQLite）。
// 读路径（供 render / onSearch）严格只读，不执行任何 DDL / 写操作；写路径自动建表并加索引。

import { detectorMetaList } from "../detectors/index.js";

const DB_FILE = "vuln.db";
const CONFIG_FILE = "config.json";

const SEV_KEYWORDS = [
  { key: "critical", words: ["严重", "critical"] },
  { key: "high", words: ["高危", "high"] },
  { key: "medium", words: ["中危", "medium"] },
  { key: "low", words: ["低危", "low"] },
  { key: "info", words: ["信息", "info"] },
];

function detectorIds() {
  try {
    const ids = detectorMetaList().map(function (m) {
      return m.id;
    });
    if (ids.length) return ids;
  } catch (e) {}
  return ["shiro", "struts", "traversal", "cors"];
}

const DEFAULT_CONFIG = {
  allowedHosts: [],       // 授权主机范围，空 = 不限
  timeoutMs: 6000,        // 单次探测超时
  proxyMode: "direct",    // direct | upstream | auto
  extraKeys: "",          // Shiro 追加候选密钥（逗号/换行分隔）
  payloadB64: "",         // Shiro 默认密钥判定 payload（含回连域名，如 ysoserial URLDNS）
  callbackDomain: "",     // 回连平台域名
  callbackApi: "",        // 回连查询接口模板，含 {domain} 占位
  keyDelayMs: 1200,       // 回连判定时每条密钥发包后的间隔 ms（批量发包时上限压到 300）
  fastKeyCheck: false,    // Shiro 默认密钥「快速校验」（无需回连平台，实验性）
  detectors: { shiro: true, struts: true, traversal: true, cors: true },
  aiModel: "",            // AI 复核模型（"" = 跟随 FloatSuite 全局默认，借用「设置 → AI」，不存 Key）
  aiReasoning: "",        // AI 复核思考强度（"" = 跟随全局默认）
  aiAutoReview: false,    // 检测完成后自动跑一次 AI 复核
};

function clampNum(v, lo, hi, def) {
  const n = Number(v);
  if (!isFinite(n)) return def;
  return Math.max(lo, Math.min(hi, n));
}

function normProxyMode(v) {
  const s = String(v || "").trim().toLowerCase();
  if (s === "upstream" || s === "auto") return s;
  return "direct";
}

function escapeLike(s) {
  return String(s || "").replace(/[\\%_]/g, "\\$&");
}

export function readConfig() {
  let raw = null;
  try {
    raw = floatsuite.data.readJson(CONFIG_FILE, null);
  } catch (e) {}
  const src = raw && typeof raw === "object" ? raw : {};
  const cfg = Object.assign({}, DEFAULT_CONFIG, src);
  cfg.allowedHosts = Array.isArray(cfg.allowedHosts)
    ? cfg.allowedHosts
        .map(function (s) {
          return String(s || "").trim();
        })
        .filter(Boolean)
    : [];
  cfg.timeoutMs = clampNum(cfg.timeoutMs, 500, 60000, 6000);
  cfg.proxyMode = normProxyMode(src.proxyMode);
  cfg.extraKeys = String(cfg.extraKeys || "");
  cfg.payloadB64 = String(cfg.payloadB64 || "").trim();
  cfg.callbackDomain = String(cfg.callbackDomain || "").trim();
  cfg.callbackApi = String(cfg.callbackApi || "").trim();
  cfg.keyDelayMs = clampNum(cfg.keyDelayMs, 200, 10000, 1200);
  cfg.fastKeyCheck = src.fastKeyCheck === true;
  cfg.aiModel = String(src.aiModel || "");
  cfg.aiReasoning = String(src.aiReasoning || "");
  cfg.aiAutoReview = src.aiAutoReview === true;
  const det = {};
  const srcDet = src.detectors && typeof src.detectors === "object" ? src.detectors : {};
  const ids = detectorIds();
  for (let i = 0; i < ids.length; i++) {
    const id = ids[i];
    det[id] = srcDet[id] === undefined ? true : !!srcDet[id];
  }
  cfg.detectors = det;
  return cfg;
}

export function writeConfig(patch) {
  const cur = readConfig();
  const p = patch && typeof patch === "object" ? patch : {};
  const next = Object.assign({}, cur, p);
  if (p.detectors && typeof p.detectors === "object") {
    next.detectors = Object.assign({}, cur.detectors, p.detectors);
  }
  try {
    floatsuite.data.writeJson(CONFIG_FILE, next, { pretty: true });
  } catch (e) {}
  return readConfig();
}

export function detectorEnabled(cfg, id) {
  const map = (cfg && cfg.detectors) || {};
  return map[id] !== false;
}

// 授权主机范围（空列表或含 "*" = 全放行；支持 a.com、*.b.com）
export function hostAllowed(cfg, host) {
  const list = (cfg && cfg.allowedHosts) || [];
  if (!list.length) return true;
  const h = String(host || "").trim().toLowerCase().replace(/:\d+$/, "");
  if (!h) return false;
  for (let i = 0; i < list.length; i++) {
    const raw = String(list[i] || "").trim().toLowerCase();
    if (!raw) continue;
    if (raw === "*") return true;
    const pat = raw.replace(/^\*\.?/, "").replace(/:\d+$/, "");
    if (!pat) continue;
    if (h === pat || h.endsWith("." + pat)) return true;
  }
  return false;
}

/* ---------------- SQLite 读写句柄 ---------------- */

function openDbRead() {
  return floatsuite.data.sqlite(DB_FILE);
}

function hasTable(db, name) {
  try {
    const list = db.tables();
    return Array.isArray(list) && list.indexOf(name) >= 0;
  } catch (e) {
    return false;
  }
}

function openDbWrite() {
  const db = floatsuite.data.sqlite(DB_FILE);
  db.exec(
    "CREATE TABLE IF NOT EXISTS findings (" +
      "id INTEGER PRIMARY KEY AUTOINCREMENT, target_key TEXT, url TEXT, method TEXT," +
      " detector TEXT, detector_name TEXT, severity TEXT, confidence TEXT," +
      " title TEXT, detail TEXT, evidence TEXT, history_id INTEGER," +
      " target_json TEXT, created_at INTEGER)"
  );
  db.exec("CREATE INDEX IF NOT EXISTS idx_findings_dedupe ON findings(target_key, detector, title)");
  db.exec("CREATE INDEX IF NOT EXISTS idx_findings_created ON findings(created_at DESC, id DESC)");
  // AI 复核结果（SDK v2.9 floatsuite.ai.json）：每条发现最多一条，按 finding_id 覆盖
  db.exec(
    "CREATE TABLE IF NOT EXISTS ai_reviews (" +
      "finding_id INTEGER PRIMARY KEY, verdict TEXT, risk TEXT, reason TEXT," +
      " fix TEXT, model TEXT, created_at INTEGER)"
  );
  return db;
}

function rowToFinding(r) {
  if (!r) return null;
  return {
    id: Number(r.id || 0),
    targetKey: String(r.target_key || ""),
    url: String(r.url || ""),
    method: String(r.method || "GET"),
    detector: String(r.detector || ""),
    detectorName: String(r.detector_name || ""),
    severity: String(r.severity || "info"),
    confidence: String(r.confidence || "confirmed"),
    title: String(r.title || ""),
    detail: String(r.detail || ""),
    evidence: String(r.evidence || ""),
    historyId: r.history_id === null || r.history_id === undefined ? null : Number(r.history_id),
    targetJson: String(r.target_json || ""),
    createdAt: Number(r.created_at || 0),
  };
}

function buildFilterWhere(filter, q) {
  const clauses = [];
  const params = [];

  const flt = String(filter || "all").toLowerCase();
  if (flt === "high") {
    clauses.push("severity IN ('critical', 'high')");
  } else if (flt === "medium" || flt === "low" || flt === "info") {
    clauses.push("severity = ?");
    params.push(flt);
  }

  const trimmed = String(q || "").trim();
  if (trimmed) {
    const low = trimmed.toLowerCase();
    const like = "%" + escapeLike(trimmed) + "%";
    const orParts = [
      "title LIKE ? ESCAPE '\\'",
      "detail LIKE ? ESCAPE '\\'",
      "evidence LIKE ? ESCAPE '\\'",
      "detector LIKE ? ESCAPE '\\'",
      "detector_name LIKE ? ESCAPE '\\'",
      "method LIKE ? ESCAPE '\\'",
      "url LIKE ? ESCAPE '\\'",
    ];
    for (let i = 0; i < 7; i++) params.push(like);

    for (let i = 0; i < SEV_KEYWORDS.length; i++) {
      const sk = SEV_KEYWORDS[i];
      for (let j = 0; j < sk.words.length; j++) {
        if (sk.words[j].indexOf(low) >= 0) {
          orParts.push("severity = ?");
          params.push(sk.key);
          break;
        }
      }
    }
    if ("已确认".indexOf(trimmed) >= 0 || "confirmed".indexOf(low) >= 0) {
      orParts.push("confidence = 'confirmed'");
    }
    if ("疑似".indexOf(trimmed) >= 0 || "suspected".indexOf(low) >= 0) {
      orParts.push("confidence != 'confirmed'");
    }
    clauses.push("(" + orParts.join(" OR ") + ")");
  }

  return {
    sql: clauses.length ? " WHERE " + clauses.join(" AND ") : "",
    params: params,
  };
}

// 同一 target_key + detector + title 视为同一条发现：命中则刷新证据与时间，保留原有 history_id
export function addFinding(f) {
  if (!f) return null;
  const now = Number(f.createdAt || Date.now());
  const targetKey = String(f.targetKey || "");
  const detector = String(f.detector || "");
  const title = String(f.title || "");
  const historyId =
    f.historyId !== null && f.historyId !== undefined && isFinite(Number(f.historyId)) && Number(f.historyId) > 0
      ? Number(f.historyId)
      : null;
  const values = [
    String(f.url || ""),
    String(f.method || "GET"),
    String(f.detectorName || ""),
    String(f.severity || "info"),
    String(f.confidence || "confirmed"),
    String(f.detail || ""),
    String(f.evidence || ""),
    historyId,
    String(f.targetJson || ""),
    now,
  ];
  try {
    const db = openDbWrite();
    let resultId = 0;
    db.transaction(function () {
      const prev = db.query(
        "SELECT id FROM findings WHERE target_key = ? AND detector = ? AND title = ? LIMIT 1",
        [targetKey, detector, title]
      );
      if (prev && prev.length) {
        const id = Number(prev[0].id || 0);
        db.exec(
          "UPDATE findings SET url=?, method=?, detector_name=?, severity=?, confidence=?, detail=?," +
            " evidence=?, history_id=COALESCE(?, history_id), target_json=?, created_at=? WHERE id=?",
          values.concat([id])
        );
        resultId = id;
        return;
      }
      db.exec(
        "INSERT INTO findings (url, method, detector_name, severity, confidence, detail, evidence," +
          " history_id, target_json, created_at, target_key, detector, title)" +
          " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        values.concat([targetKey, detector, title])
      );
      const rows = db.query("SELECT last_insert_rowid() AS id");
      resultId = rows && rows.length ? Number(rows[0].id || 0) : 0;
    });
    return resultId;
  } catch (e) {
    return null;
  }
}

export function countFindings() {
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return 0;
    const row = db.queryOne("SELECT COUNT(*) AS c FROM findings");
    return row ? Number(row.c || 0) : 0;
  } catch (e) {
    return 0;
  }
}

// SQLite 侧筛选 + 分页 + 等级分布统计（避免 render() 每次全量反序列化数千条大报文）
export function queryFindingsPage(opts) {
  const o = opts && typeof opts === "object" ? opts : {};
  const pageSize = Math.max(1, Math.min(200, Math.floor(Number(o.pageSize) || 50)));
  const empty = {
    total: 0,
    page: 1,
    pageCount: 1,
    items: [],
    bySeverity: { critical: 0, high: 0, medium: 0, low: 0, info: 0 },
  };
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return empty;
    const where = buildFilterWhere(o.filter, o.q);
    const sevRows =
      db.query("SELECT severity, COUNT(*) AS c FROM findings" + where.sql + " GROUP BY severity", where.params) || [];
    const bySeverity = { critical: 0, high: 0, medium: 0, low: 0, info: 0 };
    let total = 0;
    for (let i = 0; i < sevRows.length; i++) {
      const k = String(sevRows[i].severity || "info");
      const c = Number(sevRows[i].c || 0);
      bySeverity[k in bySeverity ? k : "info"] += c;
      total += c;
    }
    if (!total) return empty;
    const pageCount = Math.max(1, Math.ceil(total / pageSize));
    const reqPage = Math.floor(Number(o.page) || 1);
    const page = isFinite(reqPage) ? Math.max(1, Math.min(reqPage, pageCount)) : 1;
    const offset = (page - 1) * pageSize;
    const rows =
      db.query(
        "SELECT * FROM findings" + where.sql + " ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        where.params.concat([pageSize, offset])
      ) || [];
    return {
      total: total,
      page: page,
      pageCount: pageCount,
      items: rows.map(rowToFinding).filter(Boolean),
      bySeverity: bySeverity,
    };
  } catch (e) {
    return empty;
  }
}

// 计算某条发现在全部列表（ORDER BY created_at DESC, id DESC）中的 1-based 页码
export function findFindingPage(id, pageSize) {
  const numId = Number(id) || 0;
  const size = Math.max(1, Math.min(200, Math.floor(Number(pageSize) || 50)));
  if (numId <= 0) return 1;
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return 1;
    const cur = db.queryOne("SELECT created_at FROM findings WHERE id = ? LIMIT 1", [numId]);
    if (!cur) return 1;
    const ts = Number(cur.created_at || 0);
    const ahead = db.queryOne(
      "SELECT COUNT(*) AS c FROM findings WHERE created_at > ? OR (created_at = ? AND id > ?)",
      [ts, ts, numId]
    );
    const rank = ahead ? Number(ahead.c || 0) : 0;
    return Math.floor(rank / size) + 1;
  } catch (e) {
    return 1;
  }
}

export function listFindings(limit) {
  const n = Math.max(1, Math.min(500, Number(limit) || 100));
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return [];
    const rows = db.query("SELECT * FROM findings ORDER BY created_at DESC, id DESC LIMIT ?", [n]) || [];
    return rows.map(rowToFinding).filter(Boolean);
  } catch (e) {
    return [];
  }
}

// 全量或筛选拉取（供报告导出 / AI 批量复核），上限 5000 条
export function listAllFindings(maxRows, filterOpts) {
  const n = Math.max(1, Math.min(5000, Number(maxRows) || 2000));
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return [];
    const where =
      filterOpts && typeof filterOpts === "object"
        ? buildFilterWhere(filterOpts.filter, filterOpts.q)
        : { sql: "", params: [] };
    const rows =
      db.query(
        "SELECT * FROM findings" + where.sql + " ORDER BY created_at DESC, id DESC LIMIT ?",
        where.params.concat([n])
      ) || [];
    return rows.map(rowToFinding).filter(Boolean);
  } catch (e) {
    return [];
  }
}

export function getFinding(id) {
  const numId = Number(id) || 0;
  if (numId <= 0) return null;
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return null;
    const row = db.queryOne("SELECT * FROM findings WHERE id = ? LIMIT 1", [numId]);
    return row ? rowToFinding(row) : null;
  } catch (e) {
    return null;
  }
}

// 级联清理对应 AI 复核记录，防止 ai_reviews 孤儿行残留
export function deleteFinding(id) {
  const numId = Number(id) || 0;
  if (numId <= 0) return false;
  try {
    const db = openDbWrite();
    db.transaction(function () {
      db.exec("DELETE FROM ai_reviews WHERE finding_id = ?", [numId]);
      db.exec("DELETE FROM findings WHERE id = ?", [numId]);
    });
    return true;
  } catch (e) {
    return false;
  }
}

export function clearAll() {
  try {
    const db = openDbWrite();
    db.transaction(function () {
      db.exec("DELETE FROM ai_reviews");
      db.exec("DELETE FROM findings");
    });
    return true;
  } catch (e) {
    return false;
  }
}

export function stats() {
  const out = { total: 0, high: 0, targets: 0, bySeverity: {} };
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return out;
    const rows = db.query("SELECT severity, COUNT(*) AS c FROM findings GROUP BY severity") || [];
    for (let i = 0; i < rows.length; i++) {
      const sev = String(rows[i].severity || "info");
      const c = Number(rows[i].c || 0);
      out.bySeverity[sev] = c;
      out.total += c;
      if (sev === "critical" || sev === "high") out.high += c;
    }
    const t = db.queryOne("SELECT COUNT(DISTINCT target_key) AS c FROM findings");
    out.targets = t ? Number(t.c || 0) : 0;
  } catch (e) {}
  return out;
}

export function searchFindings(q, limit) {
  const trimmed = String(q || "").trim();
  if (!trimmed) return [];
  const n = Math.max(1, Math.min(50, Number(limit) || 20));
  const like = "%" + escapeLike(trimmed) + "%";
  try {
    const db = openDbRead();
    if (!hasTable(db, "findings")) return [];
    const rows =
      db.query(
        "SELECT * FROM findings WHERE url LIKE ? ESCAPE '\\' OR detector LIKE ? ESCAPE '\\'" +
          " OR detector_name LIKE ? ESCAPE '\\' OR title LIKE ? ESCAPE '\\'" +
          " OR detail LIKE ? ESCAPE '\\' OR evidence LIKE ? ESCAPE '\\'" +
          " ORDER BY created_at DESC, id DESC LIMIT ?",
        [like, like, like, like, like, like, n]
      ) || [];
    return rows.map(rowToFinding).filter(Boolean);
  } catch (e) {
    return [];
  }
}

/* ---------------- AI 复核（ai_reviews） ---------------- */

function rowToReview(r) {
  if (!r) return null;
  return {
    findingId: Number(r.finding_id || 0),
    verdict: String(r.verdict || ""),
    risk: String(r.risk || ""),
    reason: String(r.reason || ""),
    fix: String(r.fix || ""),
    model: String(r.model || ""),
    createdAt: Number(r.created_at || 0),
  };
}

export function saveAiReview(findingId, r) {
  const id = Number(findingId) || 0;
  if (id <= 0 || !r) return null;
  try {
    const db = openDbWrite();
    db.exec(
      "INSERT OR REPLACE INTO ai_reviews (finding_id, verdict, risk, reason, fix, model, created_at)" +
        " VALUES (?,?,?,?,?,?,?)",
      [
        id,
        String(r.verdict || "").slice(0, 40),
        String(r.risk || "").slice(0, 400),
        String(r.reason || "").slice(0, 4000),
        String(r.fix || "").slice(0, 2000),
        String(r.model || "").slice(0, 120),
        Number(r.createdAt || Date.now()),
      ]
    );
    return id;
  } catch (e) {
    return null;
  }
}

export function getAiReview(findingId) {
  const id = Number(findingId) || 0;
  if (id <= 0) return null;
  try {
    const db = openDbRead();
    if (!hasTable(db, "ai_reviews")) return null;
    const row = db.queryOne("SELECT * FROM ai_reviews WHERE finding_id = ? LIMIT 1", [id]);
    return row ? rowToReview(row) : null;
  } catch (e) {
    return null;
  }
}

// 仅按当前页 + 选中项的 finding_id 集合查询 AI 复核结果，避免整表扫读
export function listAiReviewsForIds(ids) {
  const out = {};
  if (!Array.isArray(ids) || !ids.length) return out;
  const clean = [];
  const seen = {};
  for (let i = 0; i < ids.length; i++) {
    const n = Number(ids[i]);
    if (!isFinite(n) || n <= 0) continue;
    const k = String(Math.floor(n));
    if (seen[k]) continue;
    seen[k] = 1;
    clean.push(Math.floor(n));
  }
  if (!clean.length) return out;
  try {
    const db = openDbRead();
    if (!hasTable(db, "ai_reviews")) return out;
    const ph = clean
      .map(function () {
        return "?";
      })
      .join(",");
    const rows = db.query("SELECT * FROM ai_reviews WHERE finding_id IN (" + ph + ")", clean) || [];
    for (let i = 0; i < rows.length; i++) {
      const r = rowToReview(rows[i]);
      if (r) out[String(r.findingId)] = r;
    }
  } catch (e) {}
  return out;
}

// 全量取回 AI 复核结果（供报告导出使用）
export function listAiReviews(maxRows) {
  const n = Math.max(1, Math.min(5000, Number(maxRows) || 2000));
  const out = {};
  try {
    const db = openDbRead();
    if (!hasTable(db, "ai_reviews")) return out;
    const rows = db.query("SELECT * FROM ai_reviews ORDER BY created_at DESC LIMIT ?", [n]) || [];
    for (let i = 0; i < rows.length; i++) {
      const r = rowToReview(rows[i]);
      if (r) out[String(r.findingId)] = r;
    }
  } catch (e) {}
  return out;
}
