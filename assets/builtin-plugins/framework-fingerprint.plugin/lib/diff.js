// lib/diff.js — 差分探测判定原语（纯函数、无 IO）
// 三段式差分（精度要求：排除「任何多余参数都会让页面变」的通用差异）：
//   基线 baseline：原样请求代表性入口
//   对照 control ：追加一个无关参数（默认 __fs_ctl=<marker>）——通用差异会在这里复现
//   变异 probe  ：追加规则参数（如 actionErrors=<marker> / __checkbox_<param>=<marker>）
// 只有「变异相对基线的变化」在对照请求上不复现时，才算该参数特有的证据（+controlCleanBonus）。
// 信号分层：强信号（echo-marker / status-change / redirect / echo-rewrite）可独立支撑判定；
//           弱信号（structure-change / lang-change / echo-lost）若无对照佐证，置信度受 weakCap 限制（只到疑似）。

const DEFAULT_MIN_SIM = 0.75;
const MAX_SIM_CHARS = 12000;
const WEAK_KINDS = { "structure-change": true, "lang-change": true, "echo-lost": true };

// 纯数字标记：Struts2 的 actionErrors 是 Collection<String>，OGNL 做 String→Collection 转换时会按逗号切分，
// 因此标记不能含逗号/空格；再用随机后缀避免与页面既有内容撞车。
export function newMarker() {
  let n = "";
  for (let i = 0; i < 4; i++) n += String(Math.floor(Math.random() * 10));
  return "1111" + n;
}

// 归一化前先截断：响应体可达 256KB，但相似度只看前 12K 归一化文本，没必要对整段跑 4 次正则
const NORMALIZE_INPUT_CHARS = 24000;

export function normalizeText(text) {
  let s = String(text == null ? "" : text);
  if (s.length > NORMALIZE_INPUT_CHARS) s = s.slice(0, NORMALIZE_INPUT_CHARS);
  s = s.replace(/<script[\s\S]*?<\/script>/gi, " ").replace(/<style[\s\S]*?<\/style>/gi, " ");
  s = s.replace(/<!--[\s\S]*?-->/g, " ");
  s = s.replace(/\s+/g, " ").trim();
  return s.slice(0, MAX_SIM_CHARS);
}

function fnv(text) {
  let h = 2166136261;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

// 3-gram 指纹集合：对动态内容（时间戳、随机 token）有一定容忍度
// 入参必须是已归一化文本（normalizeText 只做一次，避免同一个响应体被反复归一化）
function shinglesOf(normalized) {
  const out = new Set();
  const s = normalized;
  if (!s) return out;
  if (s.length <= 3) {
    out.add(fnv(s));
    return out;
  }
  for (let i = 0; i + 3 <= s.length && i < 4000; i++) out.add(fnv(s.slice(i, i + 3)));
  return out;
}

function shingleSet(text) {
  return shinglesOf(normalizeText(text));
}

function jaccard(sa, sb) {
  let inter = 0;
  for (const v of sa) if (sb.has(v)) inter++;
  const union = sa.size + sb.size - inter;
  return union > 0 ? inter / union : 0;
}

// 已归一化文本 + 已算好的 shingle 集合 → 0..1 结构相似度
function simSets(na, sa, nb, sb) {
  if (!na && !nb) return 1;
  if (!na || !nb) return 0;
  if (na === nb) return 1;
  return jaccard(sa, sb);
}

// 0..1 结构相似度（Jaccard）
export function similarity(a, b) {
  const na = normalizeText(a);
  const nb = normalizeText(b);
  if (!na && !nb) return 1;
  if (!na || !nb) return 0;
  if (na === nb) return 1;
  return jaccard(shinglesOf(na), shinglesOf(nb));
}

function containsToken(text, token) {
  if (!token) return false;
  return String(text == null ? "" : text).indexOf(token) >= 0;
}

// 词频统计只用于 "false"（CheckboxInterceptor 自动补参的回显值）：正则预编译，不再每次 new RegExp
const FALSE_WORD_RE = /\bfalse\b/gi;
function falseCountOf(s) {
  const m = String(s == null ? "" : s).match(FALSE_WORD_RE);
  return m ? m.length : 0;
}

function langOf(text) {
  const m = /<html[^>]*\blang\s*=\s*["']?([a-zA-Z\-]+)/i.exec(String(text == null ? "" : text) || "");
  return m ? String(m[1]).toLowerCase() : "";
}

function num(v, def) {
  const n = Number(v);
  return Number.isFinite(n) && n >= 0 ? n : def;
}

// 跳转目标规范化：去掉路径参数（;jsessionid=... 之类容器会注入随机会话 ID）、绝对 URL 前缀、
// 锚点与末尾斜杠，只留「跳到哪里」。不规范化的话，同一跳转目标会因 jsessionid 随机而被判成差异。
export function canonLocation(loc) {
  let s = String(loc == null ? "" : loc).trim();
  if (!s) return "";
  const abs = /^([a-z][a-z0-9+.\-]*):\/\/([^/?#]*)([^]*)$/i.exec(s);
  if (abs) s = abs[3] || "/";
  s = s.split("#")[0];
  s = s.replace(/;+[^/?#]*/g, "");
  if (s.length > 1 && s.charAt(s.length - 1) === "/") s = s.slice(0, -1);
  return s;
}

// 事实快照：一次提取，基线/对照/变异共用
function factsOf(status, text, marker, loc) {
  const s = String(text == null ? "" : text);
  return {
    status: Number(status) || 0,
    text: s,
    loc: canonLocation(loc),
    hasMarker: !!marker && containsToken(s, marker),
    lang: langOf(s),
    falseCount: falseCountOf(s),
  };
}

// b → p 的全部差分信号（对照与变异走同一套判定，便于逐类比对）
function signalsOf(b, p, c, marker, sim) {
  const out = [];
  const minSim = num(c.minSimilarity, DEFAULT_MIN_SIM);

  // 1) 标记被回显：actionErrors=<marker> 被 Struts2 当作校验错误消息渲染到了错误页（基线不含该标记）
  if (c.echoMarker != null && marker && !b.hasMarker && p.hasMarker) {
    out.push({
      kind: "echo-marker",
      confidence: num(c.echoMarker, 82),
      detail: "标记 " + marker + " 被回显到响应（校验错误进入 workflow 结果页）",
    });
  }

  // 2) 状态码变化：基线 200 → 变异 404/500 等
  if (c.statusChange != null && b.status && p.status && p.status !== b.status) {
    out.push({
      kind: "status-change",
      confidence: num(c.statusChange, 76),
      detail: "状态码由 " + b.status + " 变为 " + p.status,
    });
  }

  // 3) 重定向：基线非跳转，变异请求被跳转（workflow 返回 input result → redirectAction / 登录页）
  if (c.redirect != null && p.status >= 300 && p.status < 400 && !(b.status >= 300 && b.status < 400)) {
    out.push({
      kind: "redirect",
      confidence: num(c.redirect, 70),
      detail: "变异请求触发重定向（HTTP " + p.status + "）",
    });
  }

  // 3.5) 跳转目标改变：基线跳到 A、变异跳到 B（workflow 的 input result 常是 redirectAction 到别处）
  //      两侧都是跳转时才比较，避免与 redirect 信号重复计数；jsessionid 这类动态参数已规范化掉
  if (c.redirectTarget != null && b.loc && p.loc && b.loc !== p.loc) {
    out.push({
      kind: "redirect-target",
      confidence: num(c.redirectTarget, 76),
      detail: "跳转目标由 " + b.loc.slice(0, 80) + " 变为 " + p.loc.slice(0, 80),
    });
  }

  // 4) 内容结构明显改变
  if (c.structureChange != null && Math.min(b.text.length, p.text.length) > 0 && sim < minSim) {
    out.push({
      kind: "structure-change",
      confidence: num(c.structureChange, 70),
      detail: "响应内容结构明显改变（相似度 " + Math.round(sim * 100) + "% < " + Math.round(minSim * 100) + "%）",
    });
  }

  // 5) 语言属性变化（I18n request_only_locale 切换生效）
  if (c.langChange != null) {
    if (b.lang && p.lang && b.lang !== p.lang) {
      out.push({
        kind: "lang-change",
        confidence: num(c.langChange, 62),
        detail: "<html lang> 由 " + b.lang + " 变为 " + p.lang,
      });
    }
  }

  // 6) 回显值被改写（CheckboxInterceptor：基线回显 <marker>，变异后变成 false）
  if (c.echoRewrite != null) {
    const lostMarker = b.hasMarker && !p.hasMarker;
    const falseUp = p.falseCount > b.falseCount;
    if (lostMarker && falseUp) {
      out.push({
        kind: "echo-rewrite",
        confidence: num(c.echoRewrite, 88),
        detail: "回显值由 " + marker + " 被改写为 false（CheckboxInterceptor 自动补参）",
      });
    } else if (lostMarker) {
      out.push({
        kind: "echo-lost",
        confidence: Math.round(num(c.echoRewrite, 88) / 2),
        detail: "回显值 " + marker + " 在变异请求中消失（未见 false，证据较弱）",
      });
    }
  }

  return out;
}

function sortByConfidence(list) {
  list.sort(function (x, y) {
    return y.confidence - x.confidence;
  });
  return list;
}

// 差分判定：base/probe/control = { status, text, location? }；cfg = rule.diff（各信号置信度，缺省视为未启用）
// opts.control：对照请求结果（可选）。传入后，凡对照请求同样出现的信号一律剔除（通用差异，不是该参数特有的）。
// 返回 { hit, confidence, detail, kind, similarity, signals[], control, excluded[] }
export function classifyDiff(base, probe, cfg, marker, opts) {
  const c = cfg && typeof cfg === "object" ? cfg : {};
  const o = opts && typeof opts === "object" ? opts : {};
  const b = factsOf(base && base.status, base && base.text, marker, base && base.location);
  const p = factsOf(probe && probe.status, probe && probe.text, marker, probe && probe.location);
  // 归一化与 shingle 集合各算一次（之后对照请求复用基线的集合，不再重复归一化/重复打分）
  const bNorm = normalizeText(b.text);
  const bSet = shinglesOf(bNorm);
  const pNorm = normalizeText(p.text);
  const sim = simSets(bNorm, bSet, pNorm, shinglesOf(pNorm));
  let signals = sortByConfidence(signalsOf(b, p, c, marker, sim));

  let control = null;
  let excluded = null;
  const hasCtl = o.control && typeof o.control === "object" && o.control.text != null && !!o.control.status;
  if (hasCtl) {
    const cf = factsOf(o.control.status, o.control.text, marker, o.control.location);
    const cNorm = normalizeText(cf.text);
    const simCtl = simSets(bNorm, bSet, cNorm, shinglesOf(cNorm));
    const ctlSignals = signalsOf(b, cf, c, marker, simCtl);
    const ctlKinds = {};
    for (const s of ctlSignals) ctlKinds[s.kind] = s;
    const kept = [];
    const dropped = [];
    for (const s of signals) {
      if (ctlKinds[s.kind]) dropped.push(s);
      else kept.push(s);
    }
    control = { signals: ctlSignals, similarity: simCtl };
    signals = kept;
    excluded = dropped.length ? dropped : null;

    if (!signals.length && dropped.length) {
      return {
        hit: false,
        confidence: 0,
        detail: "对照请求复现了同样的变化（" + dropped.map((s) => s.kind).join(" + ") + "），非该参数特有，排除",
        kind: "",
        similarity: sim,
        signals: [],
        control: control,
        excluded: excluded,
      };
    }
    // 对照未复现 → 该差异由这个参数特有，逐条加 controlCleanBonus，并标注依据
    const bonus = num(c.controlCleanBonus, 15);
    for (const s of signals) {
      s.confidence = Math.min(99, Math.round(Number(s.confidence) + bonus));
      s.detail = s.detail + "（对照请求未复现，差异为该参数特有）";
    }
    sortByConfidence(signals);
  }

  if (!signals.length) {
    return { hit: false, confidence: 0, detail: "", kind: "", similarity: sim, signals: [], control: control, excluded: excluded };
  }

  let top = signals[0];
  let confidence = num(top.confidence, 0);
  let detail = top.detail;

  // 弱信号（结构变化 / 语言变化 / 回显丢失）单独命中且无对照佐证时，只能算疑似线索
  const weakOnly = signals.every((s) => WEAK_KINDS[s.kind] === true);
  if (weakOnly && !control) {
    const cap = num(c.weakCap, 62);
    if (confidence > cap) {
      confidence = cap;
      const note = "（弱信号单独命中且无对照请求佐证，不足以确认）";
      detail = detail + note;
      signals[0] = Object.assign({}, signals[0], { confidence: confidence, detail: detail });
    }
  }

  return {
    hit: true,
    confidence: confidence,
    detail: detail,
    kind: top.kind,
    similarity: sim,
    signals: signals,
    control: control,
    excluded: excluded,
  };
}
