// lib/fingerprint.js — Fingerprint Engine：多信号规则匹配 + 置信度聚合 + 状态判定
// 关键原则（对应任务书 §5）：
//   · 观察到的证据（evidence）与推断出的技术指纹（fingerprint）分开存储；
//   · 每条证据规则独立置信度，同 ruleId 只取最强一条，多规则按 1-Π(1-c/100) 合并；
//   · 阴性主动验证只更新「该条检测假设」（checks），不推翻既有证据，不排除整个站点的可能性；
//   · Java 栈线索只作为辅助线索（UNKNOWN 假设），不能单独把任何框架判成 confirmed。

import { evidenceLine } from "./signals.js";

export const CONFIRM_AT = 85;
export const SUSPECT_AT = 50;

// —— 统一被动扫描入口（v7.1）——
// 被动规则 IR 由 lib/rules.js 编译到 rules.passive，只有两种 matcher：
//   regex   → rules.json 手写正则（仅 ~10 条，逐条 RegExp.exec）
//   keyword → finger-important.json 关键词（2-gram Bloom 预筛 → 锚点 indexOf → 其余关键词 AND）
// part="body" 只跑 body 段（body 正则 + body/title 关键词）；part="headers" 只跑头段
// （set-cookie / location / header / raw 正则 + header 关键词）。结果交给 mergeScanParts 合并。
const MIN_KW_TEXT = 3; // 与 finger-important.json 编译期 MIN_KW 一致：过短文本不参与关键词匹配
const MAX_KEYWORD_HITS = 6; // 单段扫描最多上报多少条关键词指纹（防刷库/刷屏）
const TITLE_RE = /<title[^>]*>([\s\S]*?)<\/title>/i;
const BLOOM_BITS = 4096;
const BLOOM_MASK = BLOOM_BITS - 1;
const scratchBits = new Uint8Array(BLOOM_BITS / 8);

function fillBloom(text, bits) {
  bits.fill(0);
  const n = text.length;
  for (let i = 0; i < n - 1; i++) {
    const bit = (text.charCodeAt(i) * 31 + text.charCodeAt(i + 1)) & BLOOM_MASK;
    bits[bit >> 3] |= 1 << (bit & 7);
  }
}

function hasBit(bits, bit) {
  return (bits[bit >> 3] & (1 << (bit & 7))) !== 0;
}

// 单趟：短/中文本走 2-gram Bloom 位图预筛 → 锚点 indexOf → 其余关键词 AND；
// 超大文本（如 300KB Moli 渲染 DOM）下 4096-bit 位图接近饱和，跳过构图直接 indexOf 更省 CPU。
const BLOOM_MAX_TEXT = 16384;

function matchKeywordGroup(rules, text, out) {
  if (!rules || !rules.length || !text) return;
  const n = text.length;
  const useBloom = n <= BLOOM_MAX_TEXT;
  if (useBloom) fillBloom(text, scratchBits);
  for (let i = 0; i < rules.length; i++) {
    const r = rules[i];
    if (n < r.minLen) continue;
    if (useBloom && (!hasBit(scratchBits, r.b1) || !hasBit(scratchBits, r.b2))) continue;
    if (text.indexOf(r.anchor) < 0) continue;
    let ok = true;
    for (let j = 0; j < r.rest.length; j++) {
      if (text.indexOf(r.rest[j]) < 0) {
        ok = false;
        break;
      }
    }
    if (ok) out.push(r);
  }
}

// 关键词命中按 isImportant 降序 / kwCount 降序后，每个技术只留首条，上限 MAX_KEYWORD_HITS
function pushKeywordHits(matched, add) {
  if (!matched.length) return;
  matched.sort((a, b) => (b.important ? 1 : 0) - (a.important ? 1 : 0) || b.kwCount - a.kwCount);
  const seen = Object.create(null);
  let n = 0;
  for (let i = 0; i < matched.length; i++) {
    const r = matched[i];
    if (seen[r.techId]) continue;
    seen[r.techId] = 1;
    add(r, { ruleId: r.ruleId, detail: r.detail, confidence: r.confidence, ord: r.order });
    if (++n >= MAX_KEYWORD_HITS) break;
  }
}

export function scanPassivePart(ruleSet, ctxs, part) {
  const wantBody = part === "body";
  const hits = [];
  if (!ctxs) return { hits: hits, javaHint: false };
  const pv = ruleSet && ruleSet.passive;

  // 命中归并：同技术多条信号合并进同一个 hit（按编译顺序出现，先 regex 后 keyword）
  const posByTech = new Map();
  const add = (rule, sig) => {
    let at = posByTech.get(rule.techId);
    if (at === undefined) {
      at = hits.length;
      posByTech.set(rule.techId, at);
      hits.push({ framework: rule.fw, signals: [] });
    }
    hits[at].signals.push(sig);
  };

  if (pv) {
    // 1) regex matcher：rules.json 被动信号（仅 ~10 条，逐条 exec）
    const rl = wantBody ? pv.regex.body : pv.regex.headers;
    for (let i = 0; i < rl.length; i++) {
      const r = rl[i];
      const s = r.s;
      const key = s.from || "raw";
      const text = ctxs[key] != null ? ctxs[key] : ctxs.raw;
      if (!text) continue;
      let m = null;
      try {
        m = s.re.exec(String(text));
      } catch (e) {
        m = null;
      }
      if (!m) continue;
      add(r, {
        ruleId: r.ruleId,
        detail: String(evidenceLine(String(text), m.index, s)).slice(0, 220),
        confidence: r.confidence,
        label: s.label ? String(s.label) : "",
        hint: s.hint === true,
        ord: r.order,
      });
    }

    // 2) keyword matcher：finger-important.json（Bloom 预筛 + 锚点 indexOf + 其余关键词 AND）
    const kw = pv.keyword;
    if (wantBody) {
      const body = ctxs.body ? String(ctxs.body) : "";
      if (body.length >= MIN_KW_TEXT) {
        const matched = [];
        matchKeywordGroup(kw.body, body.toLowerCase(), matched);
        const mt = TITLE_RE.exec(body);
        if (mt && mt[1]) {
          const title = String(mt[1]).trim().toLowerCase();
          if (title.length >= MIN_KW_TEXT) matchKeywordGroup(kw.title, title, matched);
        }
        pushKeywordHits(matched, add);
      }
    } else {
      const hdr = ctxs.header ? String(ctxs.header) : "";
      if (hdr.length >= MIN_KW_TEXT) {
        const matched = [];
        matchKeywordGroup(kw.header, hdr.toLowerCase(), matched);
        pushKeywordHits(matched, add);
      }
    }
  }

  // 3) Java 栈线索（rules.json javaHints）：只标记布尔，不产生指纹
  let javaHint = false;
  const hints = (ruleSet && ruleSet.javaHints) || [];
  for (let i = 0; i < hints.length; i++) {
    const h = hints[i];
    if (!h || !h.re) continue;
    const fromBody = String(h.from || "raw") === "body";
    if (fromBody !== wantBody) continue;
    const text = ctxs[h.from || "raw"] || "";
    if (!text) continue;
    try {
      if (h.re.test(String(text))) {
        javaHint = true;
        break;
      }
    } catch (e) {}
  }
  return { hits: hits, javaHint: javaHint };
}

// 合并两段扫描结果：同技术信号按编译顺序（ord）归并回与全量扫描一致的顺序，
// 技术按注册顺序（techOrder）；javaHint 取或。只遍历实际命中的技术（不再扫全量 frameworks）。
export function mergeScanParts(ruleSet, a, b) {
  const byTech = new Map();
  for (const part of [a, b]) {
    const list = (part && part.hits) || [];
    for (let i = 0; i < list.length; i++) {
      const h = list[i];
      if (!h || !h.framework) continue;
      const id = String(h.framework.id);
      let e = byTech.get(id);
      if (!e) {
        e = { fw: h.framework, sigs: new Map() };
        byTech.set(id, e);
      }
      const sigs = h.signals || [];
      for (let j = 0; j < sigs.length; j++) {
        const s = sigs[j];
        if (s && !e.sigs.has(s.ruleId)) e.sigs.set(s.ruleId, s);
      }
    }
  }
  const javaHint = !!(a && a.javaHint) || !!(b && b.javaHint);
  if (!byTech.size) return { hits: [], javaHint: javaHint };
  const techOrder = ruleSet && ruleSet.passive && ruleSet.passive.techOrder;
  const entries = [];
  for (const e of byTech.values()) {
    if (!e.sigs.size) continue;
    const signals = Array.from(e.sigs.values());
    if (signals.length > 1) signals.sort((x, y) => (x.ord || 0) - (y.ord || 0));
    entries.push({
      framework: e.fw,
      signals: signals,
      ord: techOrder ? Number(techOrder.get(String(e.fw.id))) || 0 : 0,
    });
  }
  entries.sort((x, y) => x.ord - y.ord);
  const hits = [];
  for (let i = 0; i < entries.length; i++) hits.push({ framework: entries[i].framework, signals: entries[i].signals });
  return { hits: hits, javaHint: javaHint };
}

// 置信度聚合：独立规则证据按累积概率合并（同 ruleId 取最强）
export function aggregateConfidence(evidence) {
  const best = {};
  const list = Array.isArray(evidence) ? evidence : [];
  for (const e of list) {
    if (!e) continue;
    const k = String(e.ruleId || e.rule_id || "rule");
    const c = Math.max(0, Math.min(100, Number(e.confidence) || 0));
    if (!(k in best) || c > best[k]) best[k] = c;
  }
  let inv = 1;
  for (const k of Object.keys(best)) inv *= 1 - best[k] / 100;
  return Math.round((1 - inv) * 100);
}

export function statusOf(score, fw) {
  const confirmAt = Number((fw && fw.confirmAt) || CONFIRM_AT);
  const suspectAt = Number((fw && fw.suspectAt) || SUSPECT_AT);
  if (score >= confirmAt) return "confirmed";
  if (score >= suspectAt) return "suspected";
  return "unknown";
}

const MAX_EVID = 12;

// 合并新证据进已有指纹（按 ruleId+detail 去重，保留更强者）
export function mergeEvidence(prevList, incoming) {
  const out = [];
  const index = {};
  const push = (e) => {
    if (!e) return;
    const rid = String(e.ruleId || e.rule_id || "rule");
    const detail = String(e.detail || "").slice(0, 220);
    const conf = Math.max(0, Math.min(100, Number(e.confidence) || 0));
    const src = String(e.source || e.source_kind || "passive");
    const at = Number(e.at || e.createdAt || Date.now());
    const key = rid + "|" + src;
    const item = { ruleId: rid, detail: detail, confidence: conf, source: src, at: at };
    if (index[key] != null) {
      const i = index[key];
      if (conf > out[i].confidence || (conf === out[i].confidence && detail !== out[i].detail)) out[i] = item;
      return;
    }
    index[key] = out.length;
    out.push(item);
  };
  for (const e of Array.isArray(prevList) ? prevList : []) push(e);
  for (const e of Array.isArray(incoming) ? incoming : []) push(e);
  return out.slice(-MAX_EVID);
}

export function evidenceChanged(prevList, nextList) {
  const sig = (l) => (Array.isArray(l) ? l : []).map((e) => e.ruleId + ":" + e.confidence + ":" + e.detail).sort().join("|");
  return sig(prevList) !== sig(nextList);
}

// 把被动命中的信号并入本地指纹对象（纯计算，不落盘）
export function applyPassive(fp, fw, signals, now) {
  const before = fp ? { status: fp.status, confidence: fp.confidence, evidence: fp.evidence } : null;
  const base = fp
    ? {
        appId: fp.appId,
        techId: fp.techId,
        techName: fp.techName,
        status: fp.status,
        confidence: fp.confidence,
        evidence: fp.evidence || [],
        hypotheses: fp.hypotheses || {},
        observations: fp.observations || 0,
        attempts: fp.attempts || 0,
        lastAttemptAt: fp.lastAttemptAt || 0,
        updatedAt: fp.updatedAt || 0,
      }
    : {
        appId: "",
        techId: fw.id,
        techName: fw.name,
        status: "unknown",
        confidence: 0,
        evidence: [],
        hypotheses: {},
        observations: 0,
        attempts: 0,
        lastAttemptAt: 0,
        updatedAt: 0,
      };
  base.techName = fw.name;

  const incoming = signals.map((s) => ({
    ruleId: s.ruleId,
    detail: s.detail,
    confidence: s.confidence,
    source: "passive",
    at: now,
  }));
  const merged = mergeEvidence(base.evidence, incoming);
  const score = aggregateConfidence(merged);
  const status = statusOf(score, fw);
  // 证据只增不减；主动验证已定论为 confirmed 的，不被低分被动遮蔽
  const finalStatus = base.status === "confirmed" && status !== "confirmed" ? "confirmed" : status;

  const next = Object.assign({}, base, {
    evidence: merged,
    confidence: Math.max(score, base.status === "confirmed" ? base.confidence : 0),
    status: finalStatus,
    observations: (base.observations || 0) + incoming.length,
    updatedAt: now,
  });

  const changed =
    !before ||
    before.status !== next.status ||
    before.confidence !== next.confidence ||
    evidenceChanged(before.evidence, next.evidence);
  return { fp: next, changed: changed };
}

// 主动验证 / POC 证据并入：命中即 confirmed（或保持原状态，仅记录阴性假设）
export function applyActiveResult(fp, fw, result, now) {
  const hit = !!(result && result.hit);
  const hypotheses = Object.assign({}, (fp && fp.hypotheses) || {});
  const checkId = String((result && result.checkId) || "");

  if (!hit) {
    // 阴性：只更新假设，不降级已有指纹
    if (checkId) {
      hypotheses[checkId] = {
        status: "negative",
        detail: String((result && result.detail) || "主动验证阴性").slice(0, 200),
        at: now,
      };
    }
    return {
      fp: fp ? Object.assign({}, fp, { hypotheses: hypotheses, attempts: (fp.attempts || 0) + 1, lastAttemptAt: now, updatedAt: now }) : null,
      changed: !!(fp && checkId),
    };
  }

  const evidence = mergeEvidence((fp && fp.evidence) || [], [
    {
      ruleId: checkId || "active",
      detail: String(result.detail || "主动验证命中").slice(0, 220),
      confidence: Number(result.confidence) || 90,
      source: String(result.source || "active"),
      at: now,
    },
  ]);
  const score = Math.max(aggregateConfidence(evidence), Number(result.confidence) || 90);
  // 主动命中也要过阈值：低置信度方法（如 I18n request_only_locale 仅 62 分）只到 suspected，
  // 不能直接 confirmed，否则会连带触发该技术的漏洞检测（对应任务书 §5 置信度分层）
  let status = statusOf(score, fw);
  if (status === "unknown") status = "suspected"; // 命中即阳性线索，至少标注疑似
  const next = {
    appId: (fp && fp.appId) || "",
    techId: fw.id,
    techName: fw.name,
    status: status,
    confidence: Math.min(100, score),
    evidence: evidence,
    hypotheses: hypotheses,
    observations: ((fp && fp.observations) || 0) + 1,
    attempts: ((fp && fp.attempts) || 0) + 1,
    lastAttemptAt: now,
    updatedAt: now,
  };
  const changed = !fp || fp.status !== next.status || fp.confidence !== next.confidence || evidenceChanged((fp && fp.evidence) || [], evidence);
  return { fp: next, changed: changed };
}

export function summaryOf(fps) {
  const list = Array.isArray(fps) ? fps : [];
  const confirmed = [];
  const suspected = [];
  const unknown = [];
  for (const f of list) {
    if (!f) continue;
    if (f.status === "confirmed") confirmed.push(f.techName + "(" + f.confidence + ")");
    else if (f.status === "suspected") suspected.push(f.techName + "(" + f.confidence + ")");
    else unknown.push(f.techName);
  }
  return { confirmed: confirmed, suspected: suspected, unknown: unknown };
}

/* ---------------- 主结论（一个目标只给一条） ---------------- */

// 层级优先级：应用层（框架 / CMS）先于语言 → 容器 → Web 服务器
const LAYER_RANK = { framework: 0, cms: 0, language: 1, container: 2, server: 3 };
const EMPTY_INDEX = { layer: {}, definitive: {} };

// 规则表索引（惰性构建一次，挂在缓存的规则对象上）：
//   layer     : techId -> 层级（决定主结论归属）
//   definitive: ruleId -> true（rules.json 里 active[].definitive）
// 之前每次 verdictOf 都重建一次、并在排序比较器里线性扫 frameworks（render 每行调用 → O(rows × log × fw)）。
function indexOf(ruleSet) {
  if (!ruleSet) return EMPTY_INDEX;
  if (ruleSet._vindex) return ruleSet._vindex;
  const layer = {};
  const definitive = {};
  const fws = ruleSet.frameworks || [];
  for (const fw of fws) {
    if (!fw) continue;
    if (fw.id) layer[String(fw.id)] = String(fw.layer || "framework");
    for (const r of fw.active || []) {
      if (r && r.id && r.definitive === true) definitive[String(r.id)] = true;
    }
  }
  const idx = { layer: layer, definitive: definitive };
  try {
    ruleSet._vindex = idx;
  } catch (e) {}
  return idx;
}

// 差分/回显类推断（actionErrors、__checkbox_、request_only_locale）永远不算决定性，
// 这样即使它们被误判成高分，也不会盖过 rememberMe 回写这类「砸实」的证据而抢走主结论。
function hasDefinitiveEvidence(fp, defIdx) {
  const ev = (fp && fp.evidence) || [];
  for (const e of ev) if (e && defIdx[String(e.ruleId)] === true) return true;
  return false;
}

// 主结论选择：应用层优先 → 已确认优先 → 决定性证据优先 → 置信度高优先
// 其余指纹（如容器 Server 头、语言线索、被否决的差分推断）作为「辅助线索」，不再与主结论并列成多条结果。
export function verdictOf(fps, ruleSet) {
  const list = (Array.isArray(fps) ? fps : []).filter(
    (f) => f && f.techName && (f.status === "confirmed" || f.status === "suspected")
  );
  if (!list.length) return { primary: null, others: [] };
  if (list.length === 1) return { primary: list[0], others: [] };
  const idx = indexOf(ruleSet);
  const rank = (f) => {
    const lr = LAYER_RANK[idx.layer[String(f.techId)]];
    return [
      lr == null ? 9 : lr,
      f.status === "confirmed" ? 0 : 1,
      hasDefinitiveEvidence(f, idx.definitive) ? 0 : 1,
      -(Number(f.confidence) || 0),
    ];
  };
  list.sort((a, b) => {
    const ra = rank(a);
    const rb = rank(b);
    for (let i = 0; i < ra.length; i++) if (ra[i] !== rb[i]) return ra[i] - rb[i];
    return String(a.techId) < String(b.techId) ? -1 : 1;
  });
  return { primary: list[0], others: list.slice(1) };
}

// 单行结论文案：如 "Apache Struts2 88" / "Apache Struts2 72（疑似）"
export function verdictLine(fps, ruleSet) {
  const v = verdictOf(fps, ruleSet);
  if (!v.primary) return "";
  const p = v.primary;
  return p.techName + " " + p.confidence + (p.status === "confirmed" ? "" : "（疑似）");
}
