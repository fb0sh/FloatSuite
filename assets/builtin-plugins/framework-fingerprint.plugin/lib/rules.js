// lib/rules.js — 规则表加载与编译（包内 rules.json，经 floatsuite.bundle 读取）
// 新增框架 / 主动验证 / POC 检测只需改 rules.json，无需改代码。
// v7.1 统一被动规则 IR：
//   · 两路数据源（rules.json 正则信号 + finger-important.json 关键词 / favicon指纹）
//     编译成同一批「被动规则」（matcher=regex|keyword，带 fw / techId / ruleId / confidence / order）；
//   · 被动扫描只有一个入口 lib/fingerprint.js scanPassivePart，按 matcher 分派到
//     RegExp 或 Bloom 预筛 + indexOf（性能路径不变）；
//   · 大规模指纹库的每个 CMS 仍登记一个轻量 framework stub（id = "cms:<名称>"、layer="cms"），
//     一起进入 rules.frameworks，因此 verdictOf / knownFps / 全局搜索 / 页面展示全部自动覆盖；
//   · findFramework 走 passive.techById（O(1)），不再线性扫 frameworks。
// 结构：
//   rules.json = { version, scope, probeDefaults, javaHints, frameworks[], pocs[] }
//   framework = { id, name, category, layer, enabled, confirmAt?, suspectAt?, paths[],
//                 unknownOnJavaHint?, unknownHint?（仅见 Java 栈线索时的 UNKNOWN 假设文案）,
//                 passive[{from,re,label,confidence,hint}], match[…]（兼容旧字段，等同 active 路径探测）,
//                 active[{id,kind,mode:"expect"|"diff"|"echo",paths[],headers{},cookies{},
//                         expect[{from,re,label}], query/baseQuery/paramCandidates/maxCandidates,
//                         requireStatus[]（状态码白名单）, control/controlQuery（差分对照请求，默认开启）,
//                         diff{echoMarker,statusChange,redirect,structureChange,langChange,echoRewrite,
//                              minSimilarity,controlCleanBonus,weakCap},
//                         confidence,note}],
//                 probe{headers,cookies,proxy,timeoutMs,readIdleTimeoutMs,maxResponseBytes},
//                 followSameOriginRedirects, maxPaths }
//   poc = { id, techId, title, severity, kind:"verify"|"exploit"|"manual", implemented,
//           requiresApproval, method, path, headers{}, expect[…], description }

import { loadFingerDb } from "./fingerdb.js";

const FALLBACK_HEADERS = {
  "User-Agent": "FloatSuite-FpProbe/6.5",
  Accept: "*/*",
  "Accept-Encoding": "identity",
  "Cache-Control": "no-cache",
  Connection: "close",
};

const DEFAULT_PROBE = {
  headers: FALLBACK_HEADERS,
  cookies: {},
  proxy: "auto",
  timeoutMs: 3500,
  readIdleTimeoutMs: 1500,
  maxResponseBytes: 262144,
  followSameOriginRedirects: 2,
  maxPaths: 4,
};

export function compileSignals(list, defaultConfidence) {
  const out = [];
  if (!Array.isArray(list)) return out;
  for (const s of list) {
    if (!s || typeof s !== "object" || !s.re) continue;
    let re = null;
    try {
      re = new RegExp(String(s.re), s.flags == null ? "i" : String(s.flags));
    } catch (e) {
      re = null;
    }
    if (!re) continue;
    const conf = Number(s.confidence);
    out.push({
      id: String(s.id || s.label || String(s.re).slice(0, 48)),
      from: String(s.from || "raw").toLowerCase(),
      re: re,
      label: s.label ? String(s.label) : "",
      confidence: Number.isFinite(conf) && conf > 0 ? conf : Number(defaultConfidence || 80),
      hint: s.hint === true,
    });
  }
  return out;
}

const DIFF_KEYS = [
  "echoMarker",
  "statusChange",
  "redirect",
  "redirectTarget", // 跳转目标改变（规范化后仍不同；用于 workflow 的 input result 是 redirectAction 的场景）
  "structureChange",
  "langChange",
  "echoRewrite",
  "minSimilarity",
  "controlCleanBonus", // 对照请求未复现时给信号的加成分
  "weakCap", // 弱信号单独命中（无对照佐证）时的置信度上限，低于框架 confirmAt 即只算疑似
];

function compileDiff(raw) {
  const out = {};
  if (!raw || typeof raw !== "object") return out;
  for (const k of DIFF_KEYS) {
    if (raw[k] == null) continue;
    const n = Number(raw[k]);
    if (!Number.isFinite(n) || n < 0) continue;
    out[k] = k === "minSimilarity" ? Math.max(0.05, Math.min(1, n)) : Math.min(100, n);
  }
  return out;
}

function stringMap(raw) {
  const out = {};
  if (!raw || typeof raw !== "object") return out;
  for (const k of Object.keys(raw)) {
    const v = raw[k];
    if (v == null) continue;
    out[String(k)] = String(v);
  }
  return out;
}

// 主动验证规则：
//   mode:"expect"（默认）— 固定路径 + 正则信号；支持 headers/cookies
//   mode:"diff"           — 基线 vs 变异（query 模板，{{marker}} 占位）差分判定（可选 expect 叠加）
//   mode:"echo"           — 可回显参数探测（{{param}}/{{marker}} 占位），面向 CheckboxInterceptor 类方法
function compileActive(list, defaultConfidence) {
  const out = [];
  if (!Array.isArray(list)) return out;
  for (const a of list) {
    if (!a || typeof a !== "object") continue;
    const mode = String(a.mode || "expect").toLowerCase();
    const expect = compileSignals(a.expect, 85);
    const diff = compileDiff(a.diff);
    const diffMode = mode === "diff" || mode === "echo";
    // expect 模式没有正则就没法判定；diff/echo 模式靠差分判定，允许不写 expect
    if (!diffMode && !expect.length) continue;
    if (diffMode && !expect.length && !Object.keys(diff).length) continue;
    const paths = Array.isArray(a.paths) ? a.paths.map(String) : a.path ? [String(a.path)] : ["/"];
    const cands = Array.isArray(a.paramCandidates) ? a.paramCandidates.map(String).filter((x) => !!x) : [];
    const maxCand = Number(a.maxCandidates);
    out.push({
      id: String(a.id || "active-" + out.length),
      kind: String(a.kind || "verify"),
      mode: diffMode ? mode : "expect",
      paths: paths,
      headers: a.headers && typeof a.headers === "object" ? a.headers : {},
      cookies: a.cookies && typeof a.cookies === "object" ? a.cookies : {},
      query: stringMap(a.query),
      baseQuery: stringMap(a.baseQuery),
      paramCandidates: cands,
      maxCandidates: maxCand > 0 ? Math.min(maxCand, 8) : 3,
      diff: diff,
      expect: expect,
      // 规则级状态码白名单：如登录表单/控制台只在 200 上成立（404 页匹配成功多半是路径回显）
      requireStatus: Array.isArray(a.requireStatus)
        ? a.requireStatus.map((x) => Number(x)).filter((n) => Number.isFinite(n) && n > 0)
        : [],
      // 差分模式的对照请求（默认开启）：追加一个无关参数，排除「任何多余参数都会让页面变化」的通用差异
      control: a.control !== false,
      controlQuery: stringMap(a.controlQuery),
      // definitive=true：该方法的命中是「决定性证据」（如 rememberMe=deleteMe 回写、无 Action 映射异常页、
      // actuator 端点），优先于差分/推断类证据成为该应用的唯一主结论
      definitive: a.definitive === true,
      confidence: Number(a.confidence) > 0 ? Number(a.confidence) : Number(defaultConfidence || 88),
      note: String(a.note || ""),
    });
  }
  return out;
}

function buildDefaults(raw) {
  const d = (raw && raw.probeDefaults) || {};
  const num = (v, def) => (Number.isFinite(Number(v)) && Number(v) > 0 ? Number(v) : def);
  return {
    headers: d.headers && typeof d.headers === "object" ? d.headers : FALLBACK_HEADERS,
    cookies: d.cookies && typeof d.cookies === "object" ? d.cookies : {},
    proxy: d.proxy == null ? DEFAULT_PROBE.proxy : d.proxy,
    timeoutMs: num(d.timeoutMs, DEFAULT_PROBE.timeoutMs),
    readIdleTimeoutMs: num(d.readIdleTimeoutMs, DEFAULT_PROBE.readIdleTimeoutMs),
    maxResponseBytes: num(d.maxResponseBytes, DEFAULT_PROBE.maxResponseBytes),
    followSameOriginRedirects:
      d.followSameOriginRedirects == null
        ? DEFAULT_PROBE.followSameOriginRedirects
        : num(d.followSameOriginRedirects, DEFAULT_PROBE.followSameOriginRedirects),
    maxPaths: num(d.maxPaths, DEFAULT_PROBE.maxPaths),
  };
}

function buildFramework(raw, defaults) {
  if (!raw || typeof raw !== "object" || !raw.id) return null;
  const p = raw.probe && typeof raw.probe === "object" ? raw.probe : {};
  return {
    id: String(raw.id),
    name: String(raw.name || raw.id),
    category: String(raw.category || ""),
    // 技术层级（决定「主结论」归属）：framework / cms = 应用层；language / container / server = 环境层
    layer: String(raw.layer || "framework"),
    enabled: raw.enabled !== false,
    confirmAt: Number(raw.confirmAt) > 0 ? Number(raw.confirmAt) : null,
    suspectAt: Number(raw.suspectAt) > 0 ? Number(raw.suspectAt) : null,
    // 仅见 Java 栈线索、无该框架特征证据时，仍登记一条 UNKNOWN 假设（不排除可能性，对应任务书 §5）
    unknownOnJavaHint: raw.unknownOnJavaHint === true,
    unknownHint: String(raw.unknownHint || ""),
    paths: Array.isArray(raw.paths) ? raw.paths.map(String) : [],
    passive: compileSignals(raw.passive, 80),
    match: compileSignals(raw.match, 85),
    active: compileActive(raw.active, 88),
    probe: {
      headers: Object.assign({}, defaults.headers, p.headers && typeof p.headers === "object" ? p.headers : {}),
      cookies: Object.assign(
        {},
        defaults.cookies,
        raw.cookies && typeof raw.cookies === "object" ? raw.cookies : {},
        p.cookies && typeof p.cookies === "object" ? p.cookies : {}
      ),
      proxy: p.proxy == null ? defaults.proxy : p.proxy,
      timeoutMs: Number(p.timeoutMs) > 0 ? Number(p.timeoutMs) : defaults.timeoutMs,
      readIdleTimeoutMs: Number(p.readIdleTimeoutMs) > 0 ? Number(p.readIdleTimeoutMs) : defaults.readIdleTimeoutMs,
      maxResponseBytes: Number(p.maxResponseBytes) > 0 ? Number(p.maxResponseBytes) : defaults.maxResponseBytes,
    },
    followSameOriginRedirects:
      raw.followSameOriginRedirects == null
        ? defaults.followSameOriginRedirects
        : Number(raw.followSameOriginRedirects) || 0,
    maxPaths: Number(raw.maxPaths) > 0 ? Number(raw.maxPaths) : defaults.maxPaths,
  };
}

function buildPoc(raw) {
  if (!raw || typeof raw !== "object" || !raw.id || !raw.techId) return null;
  const expect = compileSignals(raw.expect, 92);
  const kind = String(raw.kind || "verify");
  return {
    id: String(raw.id),
    techId: String(raw.techId),
    title: String(raw.title || raw.id),
    severity: String(raw.severity || "info"),
    kind: kind,
    enabled: raw.enabled !== false,
    implemented: raw.implemented !== false && expect.length > 0,
    requiresApproval: raw.requiresApproval === true || kind === "exploit",
    method: String(raw.method || "GET").toUpperCase(),
    path: raw.path ? String(raw.path) : "/",
    headers: raw.headers && typeof raw.headers === "object" ? raw.headers : {},
    expect: expect,
    description: String(raw.description || ""),
  };
}

function compileJavaHints(list) {
  const out = [];
  if (!Array.isArray(list)) return out;
  for (const h of list) {
    if (!h || typeof h !== "object" || !h.re) continue;
    try {
      out.push({ from: String(h.from || "raw").toLowerCase(), re: new RegExp(String(h.re), h.flags == null ? "i" : String(h.flags)), label: String(h.label || "") });
    } catch (e) {}
  }
  return out;
}

let cachedRules = null;

// 统一被动规则 IR：
//   passive.regex.{body,headers}  — rules.json 的正则信号（headers 段含 set-cookie/location/header/raw）
//   passive.keyword.{body,title,header} — 指纹库关键词规则（Bloom 预筛）
// 每条规则带 fw / techId / ruleId / confidence / order；order 是编译期全局顺序（技术注册顺序 → 规则顺序），
// 供 mergeScanParts 把分段的命中归并回与原全量扫描一致的结果顺序。
function buildPassive(frameworks, fingerDb) {
  const regex = { body: [], headers: [] };
  const keyword = { body: [], title: [], header: [] };
  const techById = new Map();
  const techOrder = new Map();
  let ord = 0;

  for (let i = 0; i < frameworks.length; i++) {
    const fw = frameworks[i];
    if (!fw || !fw.id) continue;
    const id = String(fw.id);
    techById.set(id, fw);
    techOrder.set(id, i);
    if (fw.enabled === false) continue;
    const ps = fw.passive || [];
    const seenRid = Object.create(null);
    for (let j = 0; j < ps.length; j++) {
      const s = ps[j];
      if (!s || !s.re) continue;
      const rid = String(s.id || s.label || "rule");
      if (seenRid[rid]) continue;
      seenRid[rid] = 1;
      const rule = {
        matcher: "regex",
        fw: fw,
        techId: id,
        ruleId: rid,
        confidence: Number(s.confidence) || 80,
        order: ord++,
        s: s,
      };
      if (String(s.from || "raw") === "body") regex.body.push(rule);
      else regex.headers.push(rule);
    }
  }

  // 指纹库：每组关键词规则挂到对应 framework stub 并接上全局 order（原地打标，零复制）
  if (fingerDb && fingerDb.groups) {
    for (const loc of ["body", "title", "header"]) {
      const list = fingerDb.groups[loc] || [];
      for (let j = 0; j < list.length; j++) {
        const r = list[j];
        const fw = techById.get(String(r.techId));
        if (!fw || fw.enabled === false) continue;
        r.fw = fw;
        r.order = ord++;
        keyword[loc].push(r);
      }
    }
  }

  return {
    regex: regex,
    keyword: keyword,
    techById: techById,
    techOrder: techOrder,
  };
}

export function loadRules() {
  if (cachedRules) return cachedRules;
  let raw = null;
  try {
    raw = floatsuite.bundle.readJson("rules.json");
  } catch (e) {
    raw = null;
  }
  const probeDefaults = buildDefaults(raw);
  const frameworks = [];
  const list = raw && Array.isArray(raw.frameworks) ? raw.frameworks : [];
  for (const it of list) {
    const fw = buildFramework(it, probeDefaults);
    if (fw) frameworks.push(fw);
  }
  // 合并大规模被动指纹库：每个 CMS 一个 stub（无正则、active=[]），规则统一进 passive IR
  let fingerDb = null;
  try {
    fingerDb = loadFingerDb();
  } catch (e) {
    fingerDb = null;
    try {
      floatsuite.log.warn("[framework-fingerprint] 指纹库编译失败：" + String((e && e.message) || e));
    } catch (e2) {}
  }
  if (fingerDb && fingerDb.byTech) {
    // rules.json 里已声明的技术（id 相同）不重复登记
    const known = Object.create(null);
    for (const fw of frameworks) known[String(fw.id)] = 1;
    for (const stub of fingerDb.byTech.values()) {
      if (known[String(stub.id)]) continue;
      frameworks.push(stub);
    }
  }
  const pocs = [];
  const pocList = raw && Array.isArray(raw.pocs) ? raw.pocs : [];
  for (const it of pocList) {
    const poc = buildPoc(it);
    if (poc) pocs.push(poc);
  }
  const passive = buildPassive(frameworks, fingerDb);
  // 预热筛选：主动探测只关心带 active 规则的框架；javaHint 只关心登记 UNKNOWN 假设的框架
  const activeFrameworks = [];
  const javaHintFrameworks = [];
  for (const fw of frameworks) {
    if (!fw || fw.enabled === false) continue;
    if (fw.active && fw.active.length) activeFrameworks.push(fw);
    if (fw.unknownOnJavaHint === true) javaHintFrameworks.push(fw);
  }
  cachedRules = {
    version: (raw && raw.version) || 0,
    probeDefaults: probeDefaults,
    scope: raw && raw.scope && typeof raw.scope === "object" ? raw.scope : null,
    javaHints: compileJavaHints(raw && raw.javaHints),
    frameworks: frameworks,
    activeFrameworks: activeFrameworks,
    javaHintFrameworks: javaHintFrameworks,
    pocs: pocs,
    fingerDb: fingerDb,
    passive: passive,
  };
  return cachedRules;
}

export function findFramework(rules, techId) {
  const byId = rules && rules.passive && rules.passive.techById;
  if (byId) return byId.get(String(techId)) || null;
  const list = (rules && rules.frameworks) || [];
  for (let i = 0; i < list.length; i++) if (list[i] && list[i].id === String(techId)) return list[i];
  return null;
}

// 技术是否已登记（规则表或指纹库）——等价于旧版 known[techId] 的 815 键对象查询
// 传 ruleSet 可复用缓存；不传则用当前规则表
export function hasTech(ruleSet, techId) {
  const r = ruleSet || loadRules();
  const byId = r && r.passive && r.passive.techById;
  if (byId) return byId.has(String(techId));
  return false;
}

export function pocsForTech(rules, techId) {
  const list = (rules && rules.pocs) || [];
  const out = [];
  for (const p of list) if (p && p.enabled !== false && p.techId === String(techId)) out.push(p);
  return out;
}
