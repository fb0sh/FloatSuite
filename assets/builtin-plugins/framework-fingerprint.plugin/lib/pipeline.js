// lib/pipeline.js — 事件驱动的被动识别流水线（Passive Proxy 侧）
// onResponse → http.transaction 事件 → 被动指纹匹配 → 证据落库 → 指纹事件 → 调度器按授权策略派发验证任务
// 热路径约束（对应任务书 §2 背压，v6.5 起三级快路径，越靠前越便宜）：
//   一级：status + bodyLen + res.headerHash + res.bodyHash（SDK v2.6 原生摘要，零 JS 循环）
//         命中 15s 内结论 → 不读响应头对象、不读 body（不解压）、不跑正则、不查库
//   二级：响应头分段扫描 + 响应体分段扫描（按 bodyHash 全局缓存）→ 规则命中签名没变 → 复用上次结论
//   三级：才落库写「有变化」的行（应用登记走 60s 内存缓存，稳态流量 0 次 SELECT）
// 只读小响应体（≤ maxBodyBytes）、任何异常都不外抛（绝不阻塞代理）。

import { EVENTS, createBus } from "./bus.js";
import {
  applyPassive,
  mergeEvidence,
  mergeScanParts,
  scanPassivePart,
  statusOf,
  summaryOf,
  verdictOf,
} from "./fingerprint.js";
import { findFramework, loadRules } from "./rules.js";
import { loadScope } from "./scope.js";
import { headerView, isBinaryContentType } from "./signals.js";
import {
  MAX_PATHS,
  addEvidence,
  bumpRequests,
  ensureApp,
  getApp,
  getCacheEpoch,
  getFingerprint,
  getFingerprints,
  recordParams,
  setAppState,
  touchAsset,
  writeFingerprint,
} from "./store.js";
import { planForFingerprint, spawnPlan } from "./scheduler.js";
import { isPagePath, idsOf, pathnameOf, queryNames } from "./target.js";

export const MAX_BODY_BYTES = 4096;
const MEMO_TTL_MS = 15000;
const MEMO_MAX = 400;
const MEMO_FAST_MAX = 4; // 每个应用记住最近 4 种响应形态（首页/登录页/搜索页…），页面交替访问不会互相挤掉
const REQ_FLUSH_EVERY = 10;
const REQ_FLUSH_MS = 30000;

let busInstance = null;
let wired = false;
let lastEpoch = 0;
// appId -> { at, fast: Map(fastKey -> { sig, out }), sig, out }
// at = 上次真正落库扫描的时间（TTL 基准），快路径命中不刷新它，保证标签/备注 15s 后一定重算
const memo = new Map();
const pendingReq = new Map(); // appId -> { n, at }

function syncCacheEpoch() {
  const ep = getCacheEpoch();
  if (ep === lastEpoch) return;
  lastEpoch = ep;
  memo.clear();
  knownApps.clear();
  pendingReq.clear();
  seenParams.clear();
}

// 响应体分段扫描结果缓存（SDK v2.6 res.bodyHash）：结果只依赖「响应体字节 + 当前规则表」，
// 与请求来源无关 → 按 bodyHash 全局缓存即可。同一份响应体第二次出现时：
//   不读 res.body（跨边界调用 + 可能的 gzip/brotli 解压）、不跑 body 正则（约占被动正则的 2/3）。
const bodyScans = new Map(); // bodyHash -> { part }
const BODY_SCANS_MAX = 512;

function bodyScanGet(hash) {
  const e = bodyScans.get(hash);
  return e ? e.part : null;
}

function bodyScanSet(hash, part) {
  bodyScans.set(hash, { part: part });
  if (bodyScans.size <= BODY_SCANS_MAX) return;
  let i = 0;
  const drop = Math.ceil(BODY_SCANS_MAX / 2);
  for (const k of bodyScans.keys()) {
    bodyScans.delete(k);
    if (++i >= drop) break;
  }
}

export function getBus() {
  if (!busInstance) busInstance = createBus("framework-fingerprint");
  if (!wired) {
    wired = true;
    wire(busInstance);
  }
  return busInstance;
}

/* ---------------- 事件订阅 ---------------- */

function wire(bus) {
  // 被动事件只用于观测（指标），不做事，避免事件循环
  bus.on(EVENTS.HTTP_TX, function () {});

  // 指纹事件 → 按授权策略与冷却/预算决定是否调度主动验证或漏洞检测
  bus.on(EVENTS.FINGERPRINT_SUSPECTED, onFingerprintEvent);
  bus.on(EVENTS.FINGERPRINT_CONFIRMED, onFingerprintEvent);
}

function onFingerprintEvent(evt) {
  try {
    const appId = evt.app_id;
    const techId = evt.payload && evt.payload.techId;
    if (!appId || !techId) return;
    const app = getApp(appId);
    if (!app) return;
    const fp = getFingerprint(appId, techId);
    if (!fp) return;

    const rules = loadRules();
    const scope = loadScope();
    if (!scope.activeEnabled || !scope.autoVerify) return;
    const now = Date.now();
    const decision = planForFingerprint(app, fp, rules, scope, now);

    for (const plan of decision.plans) {
      if (plan.kind === "fp-verify") {
        bus.publish(EVENTS.VERIFICATION_REQUESTED, {
          asset_id: app.assetId,
          app_id: app.appId,
          service_id: app.serviceId,
          correlation_id: plan.taskKey,
          dedupeKey: "req:" + plan.taskKey,
          payload: { techId: plan.techId, taskKey: plan.taskKey, reason: fp.status },
        });
      } else if (plan.kind === "fp-poc") {
        bus.publish(EVENTS.CHECK_REQUESTED, {
          asset_id: app.assetId,
          app_id: app.appId,
          service_id: app.serviceId,
          correlation_id: plan.taskKey,
          dedupeKey: "req:" + plan.taskKey,
          payload: { techId: plan.techId, pocId: plan.pocId, taskKey: plan.taskKey },
        });
      }
      spawnPlan(plan);
    }
  } catch (e) {
    // 调度失败不影响被动链路
  }
}

/* ---------------- 被动扫描主流程 ---------------- */

function memoSign(scan, javaHint) {
  const ids = [];
  for (const h of scan.hits || []) {
    for (const s of h.signals || []) ids.push(h.framework.id + ":" + s.ruleId + ":" + s.confidence);
  }
  ids.sort();
  return (javaHint ? "j1" : "j0") + "|" + ids.join(",");
}

function memoTrim(now) {
  if (memo.size <= MEMO_MAX) return;
  for (const [k, v] of memo) {
    if (now - v.at > 60000 || memo.size > MEMO_MAX) memo.delete(k);
    if (memo.size <= MEMO_MAX / 2) break;
  }
}

// 写入记忆：full=true 表示这次真的走了落库扫描（刷新 TTL 基准）；否则只是复用旧结论（不延长 TTL）
function memoStore(appId, fastKey, sig, out, now, full) {
  let m = memo.get(appId);
  if (!m) {
    m = { at: now, fast: new Map(), sig: sig, out: out };
    memo.set(appId, m);
  } else if (full) {
    m.at = now;
    m.sig = sig;
    m.out = out;
  }
  const f = m.fast;
  if (f.size >= MEMO_FAST_MAX && !f.has(fastKey)) {
    const it = f.keys().next();
    if (it && !it.done) f.delete(it.value);
  }
  f.set(fastKey, { sig: sig, out: out });
  memoTrim(now);
}

function flushRequests(appId, now, force) {
  const p = pendingReq.get(appId);
  if (!p) return;
  if (force || p.n >= REQ_FLUSH_EVERY || now - p.at >= REQ_FLUSH_MS) {
    try {
      bumpRequests(appId, p.n);
    } catch (e) {}
    pendingReq.delete(appId);
  }
}

function countRequest(appId, now) {
  const p = pendingReq.get(appId);
  if (!p) {
    pendingReq.set(appId, { n: 1, at: now });
    if (pendingReq.size > MEMO_MAX) {
      // 防止无界增长：最旧的一批直接落库
      let i = 0;
      for (const [k] of pendingReq) {
        flushRequests(k, now, true);
        if (++i >= 50) break;
      }
    }
  } else {
    p.n++;
  }
  flushRequests(appId, now, false);
}

// 应用登记缓存：稳态流量下「资产/应用已存在」是常态，不能每个响应都做 3~4 次 SELECT。
// 缓存 TTL 60s；期间只有出现新的代表性页面路径才回写一次库。
const knownApps = new Map(); // appId -> { at, state, hasJava, paths:Set }
const KNOWN_APPS_TTL_MS = 60000;
const KNOWN_APPS_MAX = 300;

function rememberApp(appId, entry) {
  knownApps.set(appId, entry);
  if (knownApps.size <= KNOWN_APPS_MAX) return;
  let i = 0;
  const drop = Math.ceil(KNOWN_APPS_MAX / 2);
  for (const k of knownApps.keys()) {
    if (k !== appId) knownApps.delete(k);
    if (++i >= drop) break;
  }
}

// 落库：应用登记 + 被动证据 + 指纹状态 + 事件
function persistPassive(ids, samplePath, scan, javaHint, now, rules) {
  const bus = getBus();
  const appId = ids.appId;
  let ka = knownApps.get(appId);
  const stale = !ka || now - ka.at > KNOWN_APPS_TTL_MS;

  if (stale) {
    const created = touchAsset(ids, now);
    const ensured = ensureApp(ids, samplePath, now);
    const app = ensured.app || null;
    ka = {
      at: now,
      state: app ? app.state : "unknown",
      hasJava: app ? !!app.hasJava : false,
      javaRecorded: app ? !!app.hasJava : false,
      paths: new Set(app && Array.isArray(app.paths) ? app.paths : []),
    };
    if (samplePath) ka.paths.add(samplePath);
    rememberApp(appId, ka);
    if (created) {
      bus.publish(EVENTS.HOST_DISCOVERED, {
        asset_id: ids.assetId,
        app_id: ids.appId,
        service_id: ids.serviceId,
        dedupeKey: "host:" + ids.assetId,
        payload: { host: ids.host },
      });
      bus.publish(EVENTS.SERVICE_DISCOVERED, {
        asset_id: ids.assetId,
        app_id: ids.appId,
        service_id: ids.serviceId,
        dedupeKey: "svc:" + ids.serviceId,
        payload: { scheme: ids.scheme, host: ids.host, port: ids.port, base: ids.base },
      });
    }
  } else if (samplePath && !ka.paths.has(samplePath) && ka.paths.size < MAX_PATHS) {
    // 只有真的观测到新的代表性页面路径时才回写（代表性 URL 选择，任务书 §3）
    ka.paths.add(samplePath);
    try {
      ensureApp(ids, samplePath, now);
    } catch (e) {}
  }

  for (const hit of scan.hits) {
    const fw = hit.framework;
    const prev = getFingerprint(appId, fw.id);
    const merged = applyPassive(prev ? Object.assign({ appId: appId }, prev) : null, fw, hit.signals, now);
    if (!merged.fp) continue;
    merged.fp.appId = appId;
    if (!merged.changed) continue;
    writeFingerprint(merged.fp);
    for (const s of hit.signals) {
      addEvidence(appId, fw.id, "passive", s.ruleId, s.detail, s.confidence);
    }
    if (merged.fp.status === "confirmed") {
      bus.publish(EVENTS.FINGERPRINT_CONFIRMED, {
        asset_id: ids.assetId,
        app_id: appId,
        service_id: ids.serviceId,
        correlation_id: appId + "|" + fw.id,
        dedupeKey: "fp-confirmed:" + appId + ":" + fw.id + ":" + merged.fp.confidence,
        payload: { techId: fw.id, techName: fw.name, confidence: merged.fp.confidence, status: merged.fp.status, ruleIds: hit.signals.map((x) => x.ruleId) },
      });
    } else if (merged.fp.status === "suspected") {
      bus.publish(EVENTS.FINGERPRINT_SUSPECTED, {
        asset_id: ids.assetId,
        app_id: appId,
        service_id: ids.serviceId,
        correlation_id: appId + "|" + fw.id,
        dedupeKey: "fp-suspected:" + appId + ":" + fw.id + ":" + merged.fp.confidence,
        payload: { techId: fw.id, techName: fw.name, confidence: merged.fp.confidence, status: merged.fp.status, ruleIds: hit.signals.map((x) => x.ruleId) },
      });
    }
  }

  // Java 栈线索：对标记了 unknownOnJavaHint 的框架登记 UNKNOWN 假设
  // （特征被改写 / 功能被禁用时，缺乏证据也不能排除该框架，对应任务书 §5）
  if (javaHint && !ka.javaRecorded) {
    const jfws = rules.javaHintFrameworks || rules.frameworks || [];
    for (const fw of jfws) {
      if (!fw || fw.enabled === false || fw.unknownOnJavaHint !== true) continue;
      if (scan.hits.some((h) => h.framework.id === fw.id)) continue;
      const prev = getFingerprint(appId, fw.id);
      if (prev) continue;
      writeFingerprint({
        appId: appId,
        techId: fw.id,
        techName: fw.name,
        status: "unknown",
        confidence: 0,
        evidence: [],
        hypotheses: {
          "java-stack": {
            status: "unknown",
            detail: String(fw.unknownHint || "仅见 Java 栈线索，未见 " + fw.name + " 特征证据").slice(0, 200),
            at: now,
          },
        },
        observations: 0,
        attempts: 0,
      });
    }
    ka.javaRecorded = true;
  }

  // 应用级状态汇总：与缓存比一比，没变就不写库（稳态流量下这里是 0 次写）
  const fps = getFingerprints(appId);
  const state = require_state(fps, javaHint);
  if (ka.state !== state || ka.hasJava !== !!javaHint) {
    setAppState(appId, state, javaHint);
    ka.state = state;
    ka.hasJava = !!javaHint;
  }

  return { appId: appId, fps: fps, state: state };
}

function require_state(fps, javaHint) {
  const list = Array.isArray(fps) ? fps : [];
  let suspected = false;
  for (const f of list) {
    if (!f) continue;
    if (f.status === "confirmed") return "confirmed";
    if (f.status === "suspected") suspected = true;
  }
  if (suspected) return "suspected";
  return "unknown";
}

// 观测查询参数名（只存名字、不存值）：内存去重后仅在出现新名字时落库，热路径几乎零写入。
// 供 CheckboxInterceptor 类回显型主动探测定位候选参数（真实业务参数最有可能是被页面回显的）。
const seenParams = new Map(); // appId -> Set(name)
const SEEN_PARAMS_MAX = 300;

function captureParams(appId, query, now) {
  if (!query) return; // 无查询串是绝大多数请求：连 split 都不做
  const names = queryNames(query);
  if (!names.length) return;
  let set = seenParams.get(appId);
  if (!set) {
    set = new Set();
    seenParams.set(appId, set);
    if (seenParams.size > SEEN_PARAMS_MAX) {
      let i = 0;
      for (const k of seenParams.keys()) {
        if (k !== appId) seenParams.delete(k);
        if (++i >= 50) break;
      }
    }
  }
  if (set.size >= 64) set.clear(); // 单应用有界：参数名长期只增不减会拖慢查表（库侧只保留最近 24 个）
  const fresh = [];
  for (const n of names) {
    if (!set.has(n)) {
      set.add(n);
      fresh.push(n);
    }
  }
  if (!fresh.length) return;
  try {
    recordParams(appId, fresh.slice(0, 8), now);
  } catch (e) {}
}

// 轻量哈希（djb2）：只用来给「响应头/状态/长度」做等值比较的键，不做安全用途
function sigHash(text) {
  const s = String(text == null ? "" : text);
  let h = 5381;
  for (let i = 0; i < s.length; i++) h = (Math.imul(h, 33) + s.charCodeAt(i)) | 0;
  return h;
}

// SDK v2.6 原生摘要属性：res.headerHash（规范化响应头 64 位 hex）/ res.bodyHash（惰性 SHA-256 hex，
// 取值不会触发解压）。宿主算好的值直接拿来做快键，省掉 JS 里遍历响应头 + 3 次 djb2 循环。
// 取不到（旧 SDK / 异常）返回 ""，调用方自动回落到自建 djb2 键。
function digestOf(res, prop) {
  try {
    const v = res ? res[prop] : "";
    return typeof v === "string" ? v : "";
  } catch (e) {
    return "";
  }
}

// onResponse 入口：返回 { tags, note } 或 null（异常全部吞掉，不阻塞代理）
// 三级背压（对应任务书 §2），越靠前越便宜：
//   一级：status + bodyLen + headerHash + bodyHash（原生摘要）命中 15s 内的结论
//         → 连响应头对象都不读，不读 body（不解压）、不跑正则、不查库
//   二级：响应头分段扫描 + 响应体分段扫描（bodyHash 命中缓存时连 res.body 都不读）→ 命中签名没变 → 复用
//   三级：真正需要落库时才查库、写库、发事件
export function handlePassive(req, res) {
  try {
    syncCacheEpoch();
    const ids = idsOf({ scheme: req && req.scheme, host: req && req.host, port: req && req.port, path: req && req.path });
    if (!ids) return null;
    const now = Date.now();
    if (req && req.query) captureParams(ids.appId, req.query, now);
    const status = Number((res && res.status) || 0);
    const bl = Number((res && res.bodyLen) || 0);
    const allowBodySize = bl > 0 && bl <= MAX_BODY_BYTES && status !== 204 && status !== 304;

    const headerDigest = digestOf(res, "headerHash");
    const bodyDigest = allowBodySize ? digestOf(res, "bodyHash") : "";
    const m0 = memo.get(ids.appId);
    const fresh = !!(m0 && now - m0.at < MEMO_TTL_MS);
    let fast = headerDigest ? status + "|" + bl + "|" + headerDigest + "|" + bodyDigest : "";

    // 一级快路径：只读 status / bodyLen / headerHash / bodyHash，不碰 res.headers
    if (fresh && fast) {
      const e0 = m0.fast.get(fast);
      if (e0) {
        countRequest(ids.appId, now);
        return e0.out || null;
      }
    }

    // 响应头上下文只取一次（res.headers 单次读取 + 单次遍历，见 signals.headerView）
    const hv = headerView(res, { light: true });
    const headerText = hv.text;
    const cookieText = hv.setCookie;
    const locText = hv.location;
    const allowBody = allowBodySize && !isBinaryContentType(hv.lower["content-type"]);
    const rules = loadRules();

    // 响应体分段：二进制内容与空响应完全跳过 res.body；bodyHash 命中缓存跳过解码与正则/关键词扫描
    let bodyPart = allowBody && bodyDigest ? bodyScanGet(bodyDigest) : null;
    let bodySig = bodyDigest;
    if (!bodyPart) {
      let body = "";
      if (allowBody) {
        try {
          body = typeof res.body === "string" ? res.body : "";
        } catch (e) {
          body = "";
        }
        if (!bodySig && body) bodySig = String(sigHash(body.slice(0, 512)));
      }
      bodyPart = body ? scanPassivePart(rules, { body: body }, "body") : { hits: [], javaHint: false };
      if (allowBody && bodyDigest) bodyScanSet(bodyDigest, bodyPart);
    }
    if (!fast) {
      fast = status + "|" + bl + "|" + sigHash(headerText) + "|" + sigHash(cookieText) + "|" + sigHash(locText) + "|" + bodySig;
    }
    // 响应头分段：set-cookie / header / location / raw（不读响应体）
    const hdrPart = scanPassivePart(
      rules,
      { "set-cookie": cookieText, header: headerText, location: locText, body: "", raw: "" },
      "headers"
    );
    const scan = mergeScanParts(rules, hdrPart, bodyPart);
    const sig = memoSign(scan, scan.javaHint);

    // 二级快路径：上下文变了但规则命中签名没变（动态文案、时间戳、随机会话串）→ 复用上次结论
    if (fresh) {
      let same = m0.sig === sig ? { out: m0.out } : null;
      if (!same) {
        for (const e of m0.fast.values()) {
          if (e && e.sig === sig) {
            same = e;
            break;
          }
        }
      }
      if (same) {
        memoStore(ids.appId, fast, sig, same.out, now, false);
        countRequest(ids.appId, now);
        return same.out || null;
      }
    }

    const samplePath = isPagePath(ids.path) ? pathnameOf(ids.path) : "";
    const persisted = persistPassive(ids, samplePath, scan, scan.javaHint, now, rules);
    countRequest(ids.appId, now);

    const fps = (persisted && persisted.fps) || [];
    const sum = summaryOf(fps);
    // 标签只打「主结论」一条（应用层优先），其余指纹写在备注里作为辅助线索，避免多结果并列
    const v = verdictOf(fps, rules);
    const tags = [];
    if (v.primary) {
      const tag = String(v.primary.techName) + (v.primary.status === "confirmed" ? "" : "（疑似）");
      tags.push(tag);
    }
    let note = "";
    if (tags.length || sum.confirmed.length || sum.suspected.length) {
      const others = v.others.map((o) => o.techName + "(" + o.confidence + ")");
      const primaryText = v.primary
        ? v.primary.techName + " " + v.primary.confidence + (v.primary.status === "confirmed" ? "" : "（疑似）")
        : "未确认框架";
      note = "被动识别：" + primaryText + (others.length ? "；其他线索 " + others.join(" / ") : "");
    } else if (scan.javaHint) {
      note = "被动识别：见 Java 栈线索，框架未确认（保持 UNKNOWN 假设）";
    }
    const out = tags.length || note ? { tags: tags, note: note.slice(0, 200) } : null;
    memoStore(ids.appId, fast, sig, out, now, true);
    return out;
  } catch (e) {
    return null;
  }
}

// 主动任务结束后把结果回写指纹/证据，并发布 completed 事件
export function publishVerificationCompleted(appId, techId, hit, detail, source, confidence) {
  try {
    const bus = getBus();
    const app = getApp(appId);
    if (!app) return;
    bus.publish(EVENTS.VERIFICATION_COMPLETED, {
      asset_id: app.assetId,
      app_id: app.appId,
      service_id: app.serviceId,
      correlation_id: appId + "|" + techId,
      dedupeKey: "verify-done:" + appId + ":" + techId + ":" + (hit ? "hit" : "neg") + ":" + Date.now().toString().slice(0, 12),
      payload: { techId: techId, hit: !!hit, detail: detail || "", source: source || "active", confidence: confidence || 0 },
    });
    if (hit) {
      // 命中但置信度未到该框架的 confirmAt（例如 i18n locale 这类弱方法）→ 只发 suspected 事件
      const fw = findFramework(loadRules(), techId);
      const st = statusOf(Number(confidence) || 0, fw);
      const confirmed = st === "confirmed";
      bus.publish(confirmed ? EVENTS.FINGERPRINT_CONFIRMED : EVENTS.FINGERPRINT_SUSPECTED, {
        asset_id: app.assetId,
        app_id: app.appId,
        service_id: app.serviceId,
        correlation_id: appId + "|" + techId,
        dedupeKey: (confirmed ? "fp-confirmed-active:" : "fp-suspected-active:") + appId + ":" + techId,
        payload: { techId: techId, confidence: confidence || 90, status: confirmed ? "confirmed" : "suspected", source: source || "active" },
      });
    }
  } catch (e) {}
}

export function publishFinding(appId, pocId, title, severity, detail, evidence) {
  try {
    const bus = getBus();
    const app = getApp(appId);
    bus.publish(EVENTS.FINDING, {
      asset_id: app ? app.assetId : "",
      app_id: appId,
      service_id: app ? app.serviceId : "",
      correlation_id: appId + "|" + pocId,
      dedupeKey: "finding:" + appId + ":" + pocId,
      payload: { pocId: pocId, title: title, severity: severity, detail: detail, evidence: evidence },
    });
  } catch (e) {}
}

export function publishTaskFailed(appId, taskKey, kind, error) {
  try {
    const bus = getBus();
    bus.publish(EVENTS.TASK_FAILED, {
      app_id: appId || "",
      correlation_id: taskKey || "",
      dedupeKey: "task-failed:" + taskKey + ":" + Date.now().toString().slice(0, 10),
      payload: { taskKey: taskKey, kind: kind, error: error || "" },
    });
  } catch (e) {}
}

export { mergeEvidence };
