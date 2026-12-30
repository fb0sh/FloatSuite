// lib/store.js — Asset/Service/Application Store + Evidence/Check/Finding/Audit/Task 持久层
// 全部落在 <workspace>/.floatsuite/data/<plugin-id>/sites.db（WAL，多执行池共享）。
// 读路径（render / onSearch / 热路径判定）绝不建表建文件；写路径才 ensureSchema。
// 三级资产模型：Asset(主机) → Service(协议://主机:端口) → Application(服务 + 路径首段前缀)。

export const DB_FILE = "sites.db";
const SCHEMA_VERSION = "7";
export const MAX_PATHS = 6;
const MAX_EVIDENCE_PER_TECH = 12;
const EVIDENCE_KEEP = 5000;
const AUDIT_KEEP = 3000;
const CACHE_EPOCH_KEY = "fp:epoch";

let dbHandle = null;
let dbExists = false;
let readReady = false;
let schemaReady = false;
let auditWriteCount = 0;
let evidenceWriteCount = 0;

export function getCacheEpoch() {
  try {
    if (floatsuite.cache && typeof floatsuite.cache.get === "function") {
      return Number(floatsuite.cache.get(CACHE_EPOCH_KEY, 0)) || 0;
    }
  } catch (e) {}
  return 0;
}

export function bumpCacheEpoch(clearSeen) {
  try {
    if (!floatsuite.cache) return;
    if (clearSeen && typeof floatsuite.cache.keys === "function" && typeof floatsuite.cache.delete === "function") {
      const ks = floatsuite.cache.keys("fpseen:") || [];
      for (let i = 0; i < ks.length; i++) floatsuite.cache.delete(ks[i]);
    }
    if (typeof floatsuite.cache.incr === "function") {
      floatsuite.cache.incr(CACHE_EPOCH_KEY, 1);
    }
  } catch (e) {}
}

/* ---------------- 连接与 Schema ---------------- */

function db() {
  if (!dbHandle) dbHandle = floatsuite.data.sqlite(DB_FILE);
  return dbHandle;
}

export function resetStore() {
  dbHandle = null;
  readReady = false;
  schemaReady = false;
}

const DDL = [
  "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
  "CREATE TABLE IF NOT EXISTS assets (asset_id TEXT PRIMARY KEY, host TEXT NOT NULL, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, requests INTEGER NOT NULL DEFAULT 0)",
  "CREATE TABLE IF NOT EXISTS services (service_id TEXT PRIMARY KEY, asset_id TEXT NOT NULL, scheme TEXT NOT NULL, host TEXT NOT NULL, port INTEGER NOT NULL, base TEXT NOT NULL, open INTEGER NOT NULL DEFAULT -1, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
  "CREATE TABLE IF NOT EXISTS apps (app_id TEXT PRIMARY KEY, asset_id TEXT NOT NULL, service_id TEXT NOT NULL, scheme TEXT NOT NULL, host TEXT NOT NULL, port INTEGER NOT NULL, base TEXT NOT NULL, prefix TEXT NOT NULL DEFAULT '', first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, requests INTEGER NOT NULL DEFAULT 0, paths TEXT NOT NULL DEFAULT '[]', state TEXT NOT NULL DEFAULT 'unknown', has_java INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL)",
  "CREATE TABLE IF NOT EXISTS fingerprints (app_id TEXT NOT NULL, tech_id TEXT NOT NULL, tech_name TEXT NOT NULL, status TEXT NOT NULL, confidence INTEGER NOT NULL, evidence TEXT NOT NULL DEFAULT '[]', hypotheses TEXT NOT NULL DEFAULT '{}', observations INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0, last_attempt_at INTEGER, updated_at INTEGER NOT NULL, PRIMARY KEY (app_id, tech_id))",
  "CREATE TABLE IF NOT EXISTS evidence (id INTEGER PRIMARY KEY AUTOINCREMENT, app_id TEXT NOT NULL, tech_id TEXT NOT NULL, source TEXT NOT NULL, rule_id TEXT NOT NULL, detail TEXT NOT NULL, confidence INTEGER NOT NULL, created_at INTEGER NOT NULL)",
  "CREATE TABLE IF NOT EXISTS checks (app_id TEXT NOT NULL, check_id TEXT NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', attempts INTEGER NOT NULL DEFAULT 0, last_at INTEGER NOT NULL, PRIMARY KEY (app_id, check_id))",
  "CREATE TABLE IF NOT EXISTS findings (id INTEGER PRIMARY KEY AUTOINCREMENT, app_id TEXT NOT NULL, poc_id TEXT NOT NULL, title TEXT NOT NULL, severity TEXT NOT NULL, detail TEXT NOT NULL, evidence TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL)",
  "CREATE TABLE IF NOT EXISTS audit (id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, app_id TEXT NOT NULL, kind TEXT NOT NULL, method TEXT NOT NULL, path TEXT NOT NULL, status INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '')",
  "CREATE TABLE IF NOT EXISTS tasks_log (task_key TEXT PRIMARY KEY, kind TEXT NOT NULL, app_id TEXT NOT NULL, tech_id TEXT NOT NULL DEFAULT '', state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, error TEXT)",
  "CREATE TABLE IF NOT EXISTS app_params (app_id TEXT NOT NULL, name TEXT NOT NULL, seen_at INTEGER NOT NULL, PRIMARY KEY (app_id, name))",
  "CREATE TABLE IF NOT EXISTS ai_reviews (app_id TEXT PRIMARY KEY, verdict TEXT NOT NULL, risk TEXT NOT NULL DEFAULT '', reason TEXT NOT NULL DEFAULT '', fix TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL)",
  "CREATE INDEX IF NOT EXISTS idx_fp_app ON fingerprints(app_id)",
  "CREATE INDEX IF NOT EXISTS idx_evidence_app ON evidence(app_id, tech_id)",
  "CREATE INDEX IF NOT EXISTS idx_audit_app ON audit(app_id, at DESC)",
  "CREATE INDEX IF NOT EXISTS idx_findings_app ON findings(app_id)",
  "CREATE INDEX IF NOT EXISTS idx_params_app ON app_params(app_id)",
];

function ensureSchema(d) {
  if (schemaReady) return;
  for (const sql of DDL) d.exec(sql);
  schemaReady = true;
}

// 旧版 v5 只有 sites 一张表：一次性迁移到三级资产模型（保留历史命中结论）
function migrateLegacySites(d) {
  let migrated = "0";
  try {
    const row = d.queryOne("SELECT value FROM meta WHERE key = 'schema'");
    migrated = row && row.value ? String(row.value) : "0";
  } catch (e) {
    migrated = "0";
  }
  if (migrated === SCHEMA_VERSION) return;
  let tables = [];
  try {
    tables = (d.tables() || []).map(String);
  } catch (e) {
    tables = [];
  }
  if (tables.indexOf("sites") >= 0) {
    let rows = [];
    try {
      rows = d.query("SELECT key, scheme, host, port, base, types, evidence, checked_at, triggered_by FROM sites") || [];
    } catch (e) {
      rows = [];
    }
    const now = Date.now();
    for (const r of rows) {
      const scheme = r.scheme === "https" ? "https" : "http";
      const host = String(r.host || "");
      const port = Number(r.port || 0) || (scheme === "https" ? 443 : 80);
      const base = String(r.base || scheme + "://" + host + (port === 443 || port === 80 ? "" : ":" + port));
      const at = Number(r.checked_at || now);
      const assetId = "asset:" + host;
      const serviceId = "svc:" + base;
      const appId = "app:" + base;
      try {
        d.exec("INSERT OR IGNORE INTO assets (asset_id, host, first_seen, last_seen, requests) VALUES (?, ?, ?, ?, 0)", [
          assetId, host, at, at,
        ]);
        d.exec(
          "INSERT OR IGNORE INTO services (service_id, asset_id, scheme, host, port, base, open, first_seen, last_seen, updated_at) VALUES (?, ?, ?, ?, ?, ?, -1, ?, ?, ?)",
          [serviceId, assetId, scheme, host, port, base, at, at, at]
        );
        let types = [];
        try {
          types = JSON.parse(r.types || "[]");
        } catch (e) {
          types = [];
        }
        let ev = {};
        try {
          ev = JSON.parse(r.evidence || "{}");
        } catch (e) {
          ev = {};
        }
        const names = Array.isArray(types) ? types.map(String) : [];
        d.exec(
          "INSERT OR IGNORE INTO apps (app_id, asset_id, service_id, scheme, host, port, base, prefix, first_seen, last_seen, requests, paths, state, has_java, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, '', ?, ?, 0, '[]', ?, ?, ?)",
          [appId, assetId, serviceId, scheme, host, port, base, at, at, names.length ? "confirmed" : "unknown", names.length ? 1 : 0, at]
        );
        for (const nm of names) {
          const detail = ev && ev[nm] ? String(ev[nm]).slice(0, 200) : "旧版探测命中";
          d.exec(
            "INSERT OR REPLACE INTO fingerprints (app_id, tech_id, tech_name, status, confidence, evidence, hypotheses, observations, attempts, last_attempt_at, updated_at) VALUES (?, ?, ?, 'confirmed', 85, ?, '{}', 1, 1, ?, ?)",
            [appId, "legacy:" + nm, nm, JSON.stringify([detail]), at, at]
          );
        }
      } catch (e) {}
    }
    try {
      d.exec("DROP TABLE sites");
    } catch (e) {}
  }
  d.exec("INSERT OR REPLACE INTO meta (key, value) VALUES ('schema', ?)", [SCHEMA_VERSION]);
}

function run(sql, params) {
  const args = params || [];
  try {
    const d = write();
    return d.exec(sql, args);
  } catch (e) {
    try {
      resetStore();
      const d2 = write();
      return d2.exec(sql, args);
    } catch (e2) {
      return null;
    }
  }
}

// 写路径统一入口：首次调用做建表与旧表迁移
function write() {
  const d = db();
  if (!schemaReady) {
    ensureSchema(d);
    migrateLegacySites(d);
    dbExists = true;
    readReady = true;
  }
  return d;
}

// 读路径：不建表不建文件（DB 文件不存在时返回 null）；不设置 schemaReady 以免跳过旧库新增表 DDL
export function readDb() {
  try {
    if (!dbExists) {
      const hasFile =
        typeof floatsuite.data.exists === "function" ? floatsuite.data.exists(DB_FILE) : false;
      if (!hasFile) return null;
      dbExists = true;
    }
    const d = db();
    if (!readReady) {
      let tables = [];
      try {
        tables = (d.tables() || []).map(String);
      } catch (e) {
        return null;
      }
      if (tables.indexOf("apps") < 0) return null;
      readReady = true;
    }
    return d;
  } catch (e) {
    return null;
  }
}

/* ---------------- 资产/服务/应用 ---------------- */

function jparse(text, fallback) {
  try {
    const v = JSON.parse(text);
    return v == null ? fallback : v;
  } catch (e) {
    return fallback;
  }
}

export function rowToApp(r) {
  if (!r) return null;
  const parsedPaths = jparse(r.paths, []);
  return {
    appId: String(r.app_id),
    assetId: String(r.asset_id || ""),
    serviceId: String(r.service_id || ""),
    scheme: r.scheme === "https" ? "https" : "http",
    host: String(r.host || ""),
    port: Number(r.port || 0),
    base: String(r.base || ""),
    prefix: String(r.prefix || ""),
    firstSeen: Number(r.first_seen || 0),
    lastSeen: Number(r.last_seen || 0),
    requests: Number(r.requests || 0),
    paths: Array.isArray(parsedPaths) ? parsedPaths.map(String) : [],
    state: String(r.state || "unknown"),
    hasJava: Number(r.has_java || 0) === 1,
    updatedAt: Number(r.updated_at || 0),
  };
}

export function rowToFp(r) {
  if (!r) return null;
  const ev = jparse(r.evidence, []);
  const hyp = jparse(r.hypotheses, {});
  return {
    appId: String(r.app_id),
    techId: String(r.tech_id),
    techName: String(r.tech_name || r.tech_id),
    status: String(r.status || "unknown"),
    confidence: Number(r.confidence || 0),
    evidence: Array.isArray(ev) ? ev : [],
    hypotheses: hyp && typeof hyp === "object" ? hyp : {},
    observations: Number(r.observations || 0),
    attempts: Number(r.attempts || 0),
    lastAttemptAt: Number(r.last_attempt_at || 0),
    updatedAt: Number(r.updated_at || 0),
  };
}

// 首次见到主机/服务时落库（INSERT OR IGNORE 防止并发 Fast 池线程竞态冲突）
export function touchAsset(ids, now) {
  const ts = now || Date.now();
  const d = write();
  let created = false;
  try {
    const a = d.queryOne("SELECT asset_id FROM assets WHERE asset_id = ?", [ids.assetId]);
    if (!a) {
      d.exec("INSERT OR IGNORE INTO assets (asset_id, host, first_seen, last_seen, requests) VALUES (?, ?, ?, ?, 0)", [
        ids.assetId, ids.host, ts, ts,
      ]);
      created = true;
    }
    const s = d.queryOne("SELECT service_id FROM services WHERE service_id = ?", [ids.serviceId]);
    if (!s) {
      d.exec(
        "INSERT OR IGNORE INTO services (service_id, asset_id, scheme, host, port, base, open, first_seen, last_seen, updated_at) VALUES (?, ?, ?, ?, ?, ?, -1, ?, ?, ?)",
        [ids.serviceId, ids.assetId, ids.scheme, ids.host, ids.port, ids.base, ts, ts, ts]
      );
      created = true;
    }
  } catch (e) {}
  return created;
}

export function getApp(appId) {
  try {
    const d = readDb();
    if (!d) return null;
    return rowToApp(d.queryOne("SELECT * FROM apps WHERE app_id = ?", [String(appId)]));
  } catch (e) {
    return null;
  }
}

// 写路径：确保应用行存在并登记代表性路径（不含查询串，避免参数值落盘）
export function ensureApp(ids, samplePath, now) {
  const ts = now || Date.now();
  const d = write();
  try {
    const r = d.queryOne("SELECT paths, requests FROM apps WHERE app_id = ?", [ids.appId]);
    if (!r) {
      const paths = samplePath ? [String(samplePath).slice(0, 120)] : [];
      d.exec(
        "INSERT OR IGNORE INTO apps (app_id, asset_id, service_id, scheme, host, port, base, prefix, first_seen, last_seen, requests, paths, state, has_java, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, 'unknown', 0, ?)",
        [ids.appId, ids.assetId, ids.serviceId, ids.scheme, ids.host, ids.port, ids.base, ids.prefix, ts, ts, JSON.stringify(paths), ts]
      );
      return { created: true, app: rowToApp(d.queryOne("SELECT * FROM apps WHERE app_id = ?", [ids.appId])) };
    }
    if (samplePath) {
      const paths = jparse(r.paths, []).map(String);
      if (paths.indexOf(samplePath) < 0 && paths.length < MAX_PATHS) {
        paths.push(String(samplePath).slice(0, 120));
        d.exec("UPDATE apps SET paths = ?, updated_at = ? WHERE app_id = ?", [JSON.stringify(paths), ts, ids.appId]);
      }
    }
    return { created: false, app: rowToApp(d.queryOne("SELECT * FROM apps WHERE app_id = ?", [ids.appId])) };
  } catch (e) {
    return { created: false, app: null };
  }
}

export function syncAppState(appId) {
  const fps = getFingerprints(appId);
  let state = "unknown";
  for (let i = 0; i < fps.length; i++) {
    const f = fps[i];
    if (!f) continue;
    if (f.status === "confirmed") {
      state = "confirmed";
      break;
    }
    if (f.status === "suspected") state = "suspected";
  }
  setAppState(appId, state);
  return state;
}

export function bumpRequests(appId, delta) {
  run("UPDATE apps SET requests = requests + ?, last_seen = ? WHERE app_id = ?", [
    Number(delta) || 1,
    Date.now(),
    String(appId),
  ]);
}

export function setAppState(appId, state, hasJava) {
  try {
    if (hasJava === undefined || hasJava === null) {
      write().exec("UPDATE apps SET state = ?, updated_at = ? WHERE app_id = ?", [String(state), Date.now(), String(appId)]);
    } else {
      write().exec("UPDATE apps SET state = ?, has_java = ?, updated_at = ? WHERE app_id = ?", [
        String(state),
        hasJava ? 1 : 0,
        Date.now(),
        String(appId),
      ]);
    }
  } catch (e) {}
}

export function listApps(limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows = d.query("SELECT * FROM apps ORDER BY updated_at DESC LIMIT ?", [Number(limit) || 200]) || [];
    return rows.map(rowToApp).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

// 只读：服务是否已登记 + 上次主动探测时间（onRequest 热路径用它判断要不要派发探测）
export function getService(serviceId) {
  try {
    const d = readDb();
    if (!d) return null;
    const r = d.queryOne("SELECT service_id, open, updated_at FROM services WHERE service_id = ?", [String(serviceId)]);
    if (!r) return null;
    return { serviceId: String(r.service_id), open: Number(r.open), updatedAt: Number(r.updated_at || 0) };
  } catch (e) {
    return null;
  }
}

export function markServiceProbe(ids, open, now) {
  const ts = now || Date.now();
  return (
    run(
      "INSERT INTO services (service_id, asset_id, scheme, host, port, base, open, first_seen, last_seen, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) " +
        "ON CONFLICT(service_id) DO UPDATE SET open=excluded.open, updated_at=excluded.updated_at, last_seen=excluded.last_seen",
      [ids.serviceId, ids.assetId, ids.scheme, ids.host, ids.port, ids.base, open ? 1 : 0, ts, ts, ts]
    ) !== null
  );
}

// 观测到的查询参数名（只存名字、不存值）：供 CheckboxInterceptor / 回显型主动探测定位候选参数
const MAX_PARAMS_PER_APP = 24;

export function recordParams(appId, names, now) {
  const ts = now || Date.now();
  const list = Array.isArray(names) ? names.map(String).filter((x) => !!x) : [];
  if (!list.length) return false;
  let ok = false;
  for (let i = 0; i < list.length && i < 8; i++) {
    const r = run(
      "INSERT OR IGNORE INTO app_params (app_id, name, seen_at) VALUES (?, ?, ?)",
      [String(appId), list[i].slice(0, 40), ts]
    );
    if (r !== null) ok = true;
  }
  if (ok) {
    run(
      "DELETE FROM app_params WHERE app_id = ? AND name NOT IN (SELECT name FROM app_params WHERE app_id = ? ORDER BY seen_at DESC LIMIT ?)",
      [String(appId), String(appId), MAX_PARAMS_PER_APP]
    );
  }
  return ok;
}

export function listAppParams(appId, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows =
      d.query("SELECT name FROM app_params WHERE app_id = ? ORDER BY seen_at DESC LIMIT ?", [
        String(appId),
        Number(limit) || 12,
      ]) || [];
    return rows.map((r) => String(r.name)).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

// 各应用的漏洞发现数量（一次 GROUP BY，避免 render 里 N 次查询）
export function findingCountByApp() {
  const out = {};
  try {
    const d = readDb();
    if (!d) return out;
    const rows = d.query("SELECT app_id, COUNT(*) AS n FROM findings GROUP BY app_id", []) || [];
    for (const r of rows) out[String(r.app_id)] = Number(r.n || 0);
  } catch (e) {}
  return out;
}


export function searchApps(query, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const esc = String(query).replace(/[\\%_]/g, (m) => "\\" + m);
    const like = "%" + esc + "%";
    // 匹配 base/prefix/state 之外，也匹配代表性入口路径（paths 为 JSON 数组文本，只存路径不含参数值）
    const rows =
      d.query(
        "SELECT * FROM apps WHERE lower(base) LIKE ? ESCAPE '\\' OR lower(prefix) LIKE ? ESCAPE '\\' OR lower(state) LIKE ? ESCAPE '\\' OR lower(paths) LIKE ? ESCAPE '\\' ORDER BY updated_at DESC LIMIT ?",
        [like, like, like, like, Number(limit) || 20]
      ) || [];
    return rows.map(rowToApp).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

// 只读：按「技术（框架）ID」反查应用（上限 200 个参数防超过 SQLite 绑定上限）
export function searchAppsByTech(techIds, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const ids = (Array.isArray(techIds) ? techIds : [])
      .map((x) => String(x || "").toLowerCase())
      .filter((x) => !!x)
      .slice(0, 200);
    if (!ids.length) return [];
    const ph = ids.map(() => "?").join(",");
    const rows =
      d.query(
        "SELECT * FROM apps WHERE lower(app_id) IN (SELECT lower(app_id) FROM fingerprints WHERE lower(tech_id) IN (" +
          ph +
          ")) ORDER BY updated_at DESC LIMIT ?",
        ids.concat([Number(limit) || 20])
      ) || [];
    return rows.map(rowToApp).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

// 只读：按技术名/ID 子串直接反查 fingerprints（支持单字符模糊搜索，不受 IN 参数上限限制）
export function searchAppsByTechQuery(query, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const esc = String(query || "").replace(/[\\%_]/g, (m) => "\\" + m);
    if (!esc) return [];
    const like = "%" + esc + "%";
    const rows =
      d.query(
        "SELECT * FROM apps WHERE app_id IN (SELECT DISTINCT app_id FROM fingerprints WHERE lower(tech_name) LIKE ? ESCAPE '\\' OR lower(tech_id) LIKE ? ESCAPE '\\') ORDER BY updated_at DESC LIMIT ?",
        [like, like, Number(limit) || 20]
      ) || [];
    return rows.map(rowToApp).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

// 只读：漏洞发现的全文匹配（title / poc_id / detail / evidence），在 SQL 里做，
// 不先取“最新 N 条”再过滤——否则老记录永远搜不到
export function searchFindings(query, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const esc = String(query).replace(/[\\%_]/g, (m) => "\\" + m);
    const like = "%" + esc + "%";
    const rows =
      d.query(
        "SELECT * FROM findings WHERE lower(title) LIKE ? ESCAPE '\\' OR lower(poc_id) LIKE ? ESCAPE '\\' OR lower(detail) LIKE ? ESCAPE '\\' OR lower(evidence) LIKE ? ESCAPE '\\' ORDER BY created_at DESC LIMIT ?",
        [like, like, like, like, Number(limit) || 10]
      ) || [];
    return rows.map((r) => ({
      id: Number(r.id || 0),
      appId: String(r.app_id),
      pocId: String(r.poc_id),
      title: String(r.title),
      severity: String(r.severity),
      detail: String(r.detail || ""),
      evidence: String(r.evidence || ""),
      createdAt: Number(r.created_at || 0),
    }));
  } catch (e) {
    return [];
  }
}

export function deleteApp(appId) {
  const id = String(appId);
  const tables = [
    "fingerprints",
    "evidence",
    "checks",
    "findings",
    "audit",
    "app_params",
    "ai_reviews",
    "tasks_log",
    "apps",
  ];
  let ok = false;
  try {
    const d = write();
    const execAll = () => {
      for (const t of tables) d.exec("DELETE FROM " + t + " WHERE app_id = ?", [id]);
    };
    if (typeof d.transaction === "function") d.transaction(execAll);
    else execAll();
    ok = true;
  } catch (e) {
    ok = false;
    for (const t of tables) {
      if (run("DELETE FROM " + t + " WHERE app_id = ?", [id]) !== null && t === "apps") ok = true;
    }
  }
  if (ok) bumpCacheEpoch(false);
  return ok;
}

export function clearAll() {
  const tables = [
    "apps",
    "fingerprints",
    "evidence",
    "checks",
    "findings",
    "audit",
    "tasks_log",
    "app_params",
    "ai_reviews",
    "services",
    "assets",
  ];
  try {
    const d = write();
    const execAll = () => {
      for (const t of tables) d.exec("DELETE FROM " + t);
    };
    if (typeof d.transaction === "function") d.transaction(execAll);
    else execAll();
  } catch (e) {
    for (const t of tables) run("DELETE FROM " + t);
  }
  bumpCacheEpoch(true);
  return true;
}

/* ---------------- 指纹 / 证据 ---------------- */

export function getFingerprints(appId) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows = d.query("SELECT * FROM fingerprints WHERE app_id = ? ORDER BY confidence DESC, tech_name ASC", [
      String(appId),
    ]);
    return (rows || []).map(rowToFp).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

export function allFingerprints(limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows = d.query("SELECT * FROM fingerprints ORDER BY updated_at DESC LIMIT ?", [Number(limit) || 400]) || [];
    return rows.map(rowToFp).filter((x) => !!x);
  } catch (e) {
    return [];
  }
}

export function getFingerprint(appId, techId) {
  try {
    const d = readDb();
    if (!d) return null;
    return rowToFp(d.queryOne("SELECT * FROM fingerprints WHERE app_id = ? AND tech_id = ?", [String(appId), String(techId)]));
  } catch (e) {
    return null;
  }
}

export function writeFingerprint(fp) {
  const ts = Date.now();
  const ev = Array.isArray(fp.evidence) ? fp.evidence.slice(-MAX_EVIDENCE_PER_TECH) : [];
  return (
    run(
      "INSERT INTO fingerprints (app_id, tech_id, tech_name, status, confidence, evidence, hypotheses, observations, attempts, last_attempt_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) " +
        "ON CONFLICT(app_id, tech_id) DO UPDATE SET tech_name=excluded.tech_name, status=excluded.status, confidence=excluded.confidence, " +
        "evidence=excluded.evidence, hypotheses=excluded.hypotheses, observations=excluded.observations, attempts=excluded.attempts, " +
        "last_attempt_at=excluded.last_attempt_at, updated_at=excluded.updated_at",
      [
        String(fp.appId),
        String(fp.techId),
        String(fp.techName || fp.techId),
        String(fp.status || "unknown"),
        Math.max(0, Math.min(100, Number(fp.confidence) || 0)),
        JSON.stringify(ev),
        JSON.stringify(fp.hypotheses && typeof fp.hypotheses === "object" ? fp.hypotheses : {}),
        Number(fp.observations) || 0,
        Number(fp.attempts) || 0,
        fp.lastAttemptAt ? Number(fp.lastAttemptAt) : null,
        ts,
      ]
    ) !== null
  );
}

export function addEvidence(appId, techId, source, ruleId, detail, confidence) {
  const ok =
    run(
      "INSERT INTO evidence (app_id, tech_id, source, rule_id, detail, confidence, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
      [
        String(appId),
        String(techId),
        String(source || "passive"),
        String(ruleId || "").slice(0, 80),
        String(detail || "").slice(0, 300),
        Number(confidence) || 0,
        Date.now(),
      ]
    ) !== null;
  if (ok) {
    evidenceWriteCount++;
    if (evidenceWriteCount % 200 === 0) {
      run("DELETE FROM evidence WHERE id NOT IN (SELECT id FROM evidence ORDER BY id DESC LIMIT ?)", [EVIDENCE_KEEP]);
    }
  }
  return ok;
}

export function listEvidence(appId, techId, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    let rows;
    if (techId) {
      rows =
        d.query("SELECT * FROM evidence WHERE app_id = ? AND tech_id = ? ORDER BY id DESC LIMIT ?", [
          String(appId),
          String(techId),
          Number(limit) || 20,
        ]) || [];
    } else {
      rows =
        d.query("SELECT * FROM evidence WHERE app_id = ? ORDER BY id DESC LIMIT ?", [String(appId), Number(limit) || 20]) || [];
    }
    return rows.map((r) => ({
      id: Number(r.id || 0),
      appId: String(r.app_id),
      techId: String(r.tech_id),
      source: String(r.source),
      ruleId: String(r.rule_id),
      detail: String(r.detail),
      confidence: Number(r.confidence || 0),
      createdAt: Number(r.created_at || 0),
    }));
  } catch (e) {
    return [];
  }
}

/* ---------------- 检测假设（checks） ---------------- */

export function getCheck(appId, checkId) {
  try {
    const d = readDb();
    if (!d) return null;
    const r = d.queryOne("SELECT * FROM checks WHERE app_id = ? AND check_id = ?", [String(appId), String(checkId)]);
    if (!r) return null;
    return {
      appId: String(r.app_id),
      checkId: String(r.check_id),
      kind: String(r.kind),
      status: String(r.status),
      detail: String(r.detail || ""),
      attempts: Number(r.attempts || 0),
      lastAt: Number(r.last_at || 0),
    };
  } catch (e) {
    return null;
  }
}

export function writeCheck(c) {
  return (
    run(
      "INSERT INTO checks (app_id, check_id, kind, status, detail, attempts, last_at) VALUES (?, ?, ?, ?, ?, ?, ?) " +
        "ON CONFLICT(app_id, check_id) DO UPDATE SET kind=excluded.kind, status=excluded.status, detail=excluded.detail, attempts=excluded.attempts, last_at=excluded.last_at",
      [
        String(c.appId),
        String(c.checkId),
        String(c.kind || "active"),
        String(c.status || "done"),
        String(c.detail || "").slice(0, 300),
        Number(c.attempts) || 0,
        Number(c.lastAt) || Date.now(),
      ]
    ) !== null
  );
}

export function listChecks(appId, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows =
      d.query("SELECT * FROM checks WHERE app_id = ? ORDER BY last_at DESC LIMIT ?", [
        String(appId),
        Number(limit) || 12,
      ]) || [];
    return rows.map((r) => ({
      appId: String(r.app_id),
      checkId: String(r.check_id),
      kind: String(r.kind),
      status: String(r.status),
      detail: String(r.detail || ""),
      attempts: Number(r.attempts || 0),
      lastAt: Number(r.last_at || 0),
    }));
  } catch (e) {
    return [];
  }
}

/* ---------------- 漏洞发现 ---------------- */

export function addFinding(f) {
  return (
    run(
      "INSERT INTO findings (app_id, poc_id, title, severity, detail, evidence, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
      [
        String(f.appId),
        String(f.pocId),
        String(f.title || f.pocId).slice(0, 200),
        String(f.severity || "info"),
        String(f.detail || "").slice(0, 300),
        String(f.evidence || "").slice(0, 200),
        Number(f.createdAt) || Date.now(),
      ]
    ) !== null
  );
}

export function listFindings(appId, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    let rows;
    if (appId) {
      rows =
        d.query("SELECT * FROM findings WHERE app_id = ? ORDER BY created_at DESC LIMIT ?", [
          String(appId),
          Number(limit) || 20,
        ]) || [];
    } else {
      rows = d.query("SELECT * FROM findings ORDER BY created_at DESC LIMIT ?", [Number(limit) || 50]) || [];
    }
    return rows.map((r) => ({
      id: Number(r.id || 0),
      appId: String(r.app_id),
      pocId: String(r.poc_id),
      title: String(r.title),
      severity: String(r.severity),
      detail: String(r.detail || ""),
      evidence: String(r.evidence || ""),
      createdAt: Number(r.created_at || 0),
    }));
  } catch (e) {
    return [];
  }
}

export function hasFinding(appId, pocId) {
  try {
    const d = readDb();
    if (!d) return false;
    const r = d.queryOne("SELECT id FROM findings WHERE app_id = ? AND poc_id = ? LIMIT 1", [
      String(appId),
      String(pocId),
    ]);
    return !!r;
  } catch (e) {
    return false;
  }
}

/* ---------------- AI 研判（SDK v2.9 floatsuite.ai.json，按 app_id 覆盖） ---------------- */

function rowToAiReview(r) {
  if (!r) return null;
  return {
    appId: String(r.app_id || ""),
    verdict: String(r.verdict || ""),
    risk: String(r.risk || ""),
    reason: String(r.reason || ""),
    fix: String(r.fix || ""),
    model: String(r.model || ""),
    createdAt: Number(r.created_at || 0),
  };
}

export function saveAiReview(appId, r) {
  const id = String(appId || "");
  if (!id || !r) return false;
  return (
    run(
      "INSERT OR REPLACE INTO ai_reviews (app_id, verdict, risk, reason, fix, model, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
      [
        id,
        String(r.verdict || "").slice(0, 32),
        String(r.risk || "").slice(0, 400),
        String(r.reason || "").slice(0, 4000),
        String(r.fix || "").slice(0, 2000),
        String(r.model || "").slice(0, 120),
        Number(r.createdAt) || Date.now(),
      ]
    ) !== null
  );
}

export function getAiReview(appId) {
  try {
    const d = readDb();
    if (!d) return null;
    const r = d.queryOne("SELECT * FROM ai_reviews WHERE app_id = ? LIMIT 1", [String(appId || "")]);
    return rowToAiReview(r);
  } catch (e) {
    return null;
  }
}

export function listAiReviews(maxRows) {
  const out = {};
  try {
    const d = readDb();
    if (!d) return out;
    const rows =
      d.query("SELECT * FROM ai_reviews ORDER BY created_at DESC LIMIT ?", [Math.max(1, Math.min(2000, Number(maxRows) || 500))]) ||
      [];
    for (const r of rows) {
      const it = rowToAiReview(r);
      if (it) out[it.appId] = it;
    }
  } catch (e) {}
  return out;
}

/* ---------------- 请求审计（活跃请求留痕，脱敏后落盘） ---------------- */

export function addAudit(a) {
  const ok =
    run("INSERT INTO audit (at, app_id, kind, method, path, status, note) VALUES (?, ?, ?, ?, ?, ?, ?)", [
      Number(a.at) || Date.now(),
      String(a.appId || ""),
      String(a.kind || "active").slice(0, 24),
      String(a.method || "GET").slice(0, 10),
      String(a.path || "/").slice(0, 200),
      Number(a.status) || 0,
      String(a.note || "").slice(0, 160),
    ]) !== null;
  if (ok) {
    auditWriteCount++;
    if (auditWriteCount % 200 === 0) {
      run("DELETE FROM audit WHERE id NOT IN (SELECT id FROM audit ORDER BY at DESC LIMIT ?)", [AUDIT_KEEP]);
    }
  }
  return ok;
}

export function countAuditSince(appId, since) {
  try {
    const d = readDb();
    if (!d) return 0;
    const r = d.queryOne("SELECT COUNT(*) AS n FROM audit WHERE app_id = ? AND at >= ?", [String(appId), Number(since) || 0]);
    return Number((r && r.n) || 0);
  } catch (e) {
    return 0;
  }
}

export function listAudit(appId, limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows =
      d.query("SELECT * FROM audit WHERE app_id = ? ORDER BY at DESC LIMIT ?", [String(appId), Number(limit) || 20]) || [];
    return rows.map((r) => ({
      id: Number(r.id || 0),
      at: Number(r.at || 0),
      appId: String(r.app_id),
      kind: String(r.kind),
      method: String(r.method),
      path: String(r.path),
      status: Number(r.status || 0),
      note: String(r.note || ""),
    }));
  } catch (e) {
    return [];
  }
}

/* ---------------- 任务生命周期（持久化，供超时恢复/幂等） ---------------- */

export function taskGet(taskKey) {
  try {
    const d = readDb();
    if (!d) return null;
    const r = d.queryOne("SELECT * FROM tasks_log WHERE task_key = ?", [String(taskKey)]);
    if (!r) return null;
    return {
      taskKey: String(r.task_key),
      kind: String(r.kind),
      appId: String(r.app_id),
      techId: String(r.tech_id || ""),
      state: String(r.state),
      attempts: Number(r.attempts || 0),
      createdAt: Number(r.created_at || 0),
      updatedAt: Number(r.updated_at || 0),
      error: r.error ? String(r.error) : "",
    };
  } catch (e) {
    return null;
  }
}

export function taskSet(taskKey, kind, appId, techId, state, attempts, error) {
  const ts = Date.now();
  return (
    run(
      "INSERT INTO tasks_log (task_key, kind, app_id, tech_id, state, attempts, created_at, updated_at, error) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) " +
        "ON CONFLICT(task_key) DO UPDATE SET state=excluded.state, attempts=excluded.attempts, updated_at=excluded.updated_at, error=excluded.error",
      [
        String(taskKey),
        String(kind),
        String(appId || ""),
        String(techId || ""),
        String(state),
        Number(attempts) || 0,
        ts,
        ts,
        error ? String(error).slice(0, 200) : null,
      ]
    ) !== null
  );
}

export function listTasksLog(limit) {
  try {
    const d = readDb();
    if (!d) return [];
    const rows = d.query("SELECT * FROM tasks_log ORDER BY updated_at DESC LIMIT ?", [Number(limit) || 30]) || [];
    return rows.map((r) => ({
      taskKey: String(r.task_key),
      kind: String(r.kind),
      appId: String(r.app_id),
      techId: String(r.tech_id || ""),
      state: String(r.state),
      attempts: Number(r.attempts || 0),
      createdAt: Number(r.created_at || 0),
      updatedAt: Number(r.updated_at || 0),
      error: r.error ? String(r.error) : "",
    }));
  } catch (e) {
    return [];
  }
}
