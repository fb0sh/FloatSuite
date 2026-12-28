// lib/bus.js — Event Bus：统一事件信封 + 订阅/发布 + 去重 + 环缓冲指标（纯内存、无 IO）
// 事件信封：{ event_id, event_type, timestamp, asset_id, correlation_id, source, payload, app_id?, service_id? }
// 约束：处理器同步执行、异常隔离、深度上限（防事件循环）、按去重键窗口去重（防重复执行）、
// 事件历史环形缓冲有界（防无界增长）。跨执行池共享状态一律走 store.js 的 SQLite，不依赖本文件内存。

export const EVENTS = {
  HTTP_TX: "http.transaction",
  HOST_DISCOVERED: "host.discovered",
  SERVICE_DISCOVERED: "service.discovered",
  FINGERPRINT_SUSPECTED: "fingerprint.suspected",
  FINGERPRINT_CONFIRMED: "fingerprint.confirmed",
  VERIFICATION_REQUESTED: "verification.requested",
  VERIFICATION_COMPLETED: "verification.completed",
  CHECK_REQUESTED: "vulnerability.check.requested",
  FINDING: "vulnerability.finding",
  TASK_FAILED: "task.failed",
};

const MAX_DEPTH = 4; // 事件级联深度上限，超过即丢弃并计数（防死循环）
const DEDUPE_WINDOW_MS = 60000;
const DEDUPE_MAX = 512;
const RING_MAX = 64;

function newId(prefix) {
  let uid = "";
  try {
    if (floatsuite && floatsuite.crypto && typeof floatsuite.crypto.uuid === "function") uid = floatsuite.crypto.uuid();
  } catch (e) {}
  if (!uid) uid = String(Date.now()) + "-" + String(Math.floor(Math.random() * 1e9));
  return prefix + "-" + uid.slice(0, 18);
}

export function createBus(source) {
  const src = String(source || "fp");
  const handlers = new Map(); // event_type -> [fn]
  const wildcard = [];
  const seen = new Map(); // dedupeKey -> ts
  const ring = [];
  const metrics = { published: 0, delivered: 0, dropped: 0, deduped: 0, errors: 0, loopDrops: 0, byType: {} };
  let depth = 0;

  function on(type, fn) {
    if (typeof fn !== "function") return;
    if (!type || type === "*") {
      wildcard.push(fn);
      return;
    }
    const list = handlers.get(type) || [];
    list.push(fn);
    handlers.set(type, list);
  }

  function trimDedupe(now) {
    if (seen.size <= DEDUPE_MAX) return;
    for (const [k, ts] of seen) {
      if (now - ts > DEDUPE_WINDOW_MS || seen.size > DEDUPE_MAX) seen.delete(k);
      if (seen.size <= DEDUPE_MAX / 2) break;
    }
  }

  // publish(type, fields) → 事件信封；fields: { asset_id, app_id, service_id, correlation_id, payload, dedupeKey }
  function publish(type, fields) {
    const f = fields || {};
    const now = Date.now();
    const evt = {
      event_id: newId("evt"),
      event_type: String(type),
      timestamp: now,
      asset_id: f.asset_id ? String(f.asset_id) : "",
      app_id: f.app_id ? String(f.app_id) : "",
      service_id: f.service_id ? String(f.service_id) : "",
      correlation_id: f.correlation_id ? String(f.correlation_id) : "",
      source: src,
      payload: f.payload && typeof f.payload === "object" ? f.payload : {},
    };

    if (depth >= MAX_DEPTH) {
      metrics.loopDrops++;
      metrics.dropped++;
      return evt;
    }

    const dkey = f.dedupeKey != null ? String(f.dedupeKey) : "";
    if (dkey) {
      const prev = seen.get(dkey);
      if (prev && now - prev < DEDUPE_WINDOW_MS) {
        metrics.deduped++;
        return evt;
      }
      seen.set(dkey, now);
      trimDedupe(now);
    }

    metrics.published++;
    metrics.byType[evt.event_type] = (metrics.byType[evt.event_type] || 0) + 1;
    ring.push(evt);
    if (ring.length > RING_MAX) ring.shift();

    const subs = (handlers.get(evt.event_type) || []).concat(wildcard);
    if (!subs.length) return evt;

    depth++;
    try {
      for (const fn of subs) {
        try {
          fn(evt);
          metrics.delivered++;
        } catch (e) {
          metrics.errors++;
        }
      }
    } finally {
      depth--;
    }
    return evt;
  }

  function snapshot() {
    return {
      ...metrics,
      byType: Object.assign({}, metrics.byType),
      recent: ring.slice(-12).map((e) => ({
        event_type: e.event_type,
        asset_id: e.asset_id,
        app_id: e.app_id,
        timestamp: e.timestamp,
        payload: e.payload,
      })),
    };
  }

  return { on, publish, snapshot, EVENTS };
}
