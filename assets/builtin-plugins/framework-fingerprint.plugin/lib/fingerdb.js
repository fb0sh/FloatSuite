// lib/fingerdb.js — 大规模被动指纹库（关键词 / faviconhash）的加载与编译
// 数据源（按优先级）：
//   1) 包内资源 floatsuite.bundle：finger-important.json / fingerprints.json
//      （推荐：把 finger-important.json 复制进 <name>.plugin/ 即随插件分发，check_plugin 沙箱也能读到）
//   2) 工作区根目录 floatsuite.file：finger-important.json / fingerprints.json
//      （规则源放在工作区便于持续维护，只需刷新页面/重启即可生效）
// 兼容 EHole（棱洞）finger.json 结构：
//   { "fingerprint": [ { cms, method: "keyword"|"faviconhash", location: "body"|"title"|"header",
//                        keyword: ["k1","k2"], type, isImportant } ] }
// 职责边界：
//   · 本模块只负责「读盘 → 编译成统一被动规则 IR（关键词类）+ favicon hash 表」，
//     不参与扫描调度；所有被动规则（含 rules.json 的正则规则）由 lib/rules.js 汇入
//     rules.passive，热路径只走 lib/fingerprint.js 的 scanPassivePart 一个入口。
// 匹配语义：
//   · 同一 entry 的 keyword 数组是 AND（必须全部出现），大小写不敏感；
//   · location=body 命中响应体；title 命中 <title> 文本（先从 body 抽取）；header 命中响应头文本；
//   · method=faviconhash 不进被动规则，编译成 hash → CMS 表，由 lib/favicon.js 主动取 /favicon.ico 后查表；
//   · isImportant=true → 置信度 88（达到 confirmAt=85 即「已确认」）；false → 60（仅「疑似」），
//     与 rules.json 的置信度分层完全一致。
// 编译期预计算（热路径零分支）：
//   · 每条规则编译出「锚点关键词」（最长那个）与其 2-gram 位（Bloom 4096 bit）；
//     keyword 组按 isImportant 降序、锚点长度降序排序，扫描时先做位测试再 indexOf。

import { redactSecrets } from "./signals.js";

export const TECH_PREFIX = "cms:";

const MIN_KW = 3; // 过短关键词（1~2 字符）一律丢弃，避免满屏误命中
const CONF_IMPORTANT = 88;
const CONF_SUSPECT = 60;
const BLOOM_BITS = 4096; // 与 lib/fingerprint.js 的扫描位图一致
const BLOOM_MASK = BLOOM_BITS - 1;

const BUNDLE_FILES = ["finger-important.json", "fingerprints.json"];
const WORKSPACE_FILES = ["finger-important.json", "fingerprints.json"];

// 候选路径：file API 的基址（工作区根 / 插件目录）在不同版本间不完全一致，
// 所以同一批文件名依次试 工作区相对 → 工作区绝对 → 插件目录，哪条能读通用哪条。
function fileCandidates() {
  const out = WORKSPACE_FILES.slice();
  const add = (dir) => {
    if (!dir) return;
    const base = String(dir).replace(/\/+$/, "");
    for (const n of WORKSPACE_FILES) out.push(base + "/" + n);
  };
  try {
    if (floatsuite.env) add(floatsuite.env.workspaceDir || "");
  } catch (e) {}
  try {
    if (floatsuite.env) add(floatsuite.env.pluginDir || "");
  } catch (e) {}
  return out;
}

// 这几条已由 rules.json 的框架规则（含主动验证 / POC）覆盖，指纹库里的同义条目不再重复登记
const SKIP_NAMES = { shiro: 1, "apache shiro": 1, struts2: 1, "apache struts2": 1 };

export function techIdOf(cms) {
  return TECH_PREFIX + String(cms == null ? "" : cms).trim();
}

/* ---------------- 数据源 ---------------- */

function entriesOf(raw) {
  if (!raw) return [];
  if (Array.isArray(raw)) return raw;
  if (Array.isArray(raw.fingerprint)) return raw.fingerprint;
  if (Array.isArray(raw.fingerprints)) return raw.fingerprints;
  if (Array.isArray(raw.data)) return raw.data;
  return [];
}

function readSource() {
  // 1) 包内资源
  try {
    if (floatsuite.bundle && typeof floatsuite.bundle.readJson === "function") {
      for (const f of BUNDLE_FILES) {
        try {
          if (typeof floatsuite.bundle.exists === "function" && !floatsuite.bundle.exists(f)) continue;
          const list = entriesOf(floatsuite.bundle.readJson(f));
          if (list.length) return { entries: list, source: "bundle:" + f };
        } catch (e) {}
      }
    }
  } catch (e) {}
  // 2) 工作区 / 插件目录文件（体积设上限，避免热路径首次加载卡顿）
  try {
    if (floatsuite.file && typeof floatsuite.file.readJson === "function") {
      for (const f of fileCandidates()) {
        try {
          let size = 0;
          try {
            const st = typeof floatsuite.file.stat === "function" ? floatsuite.file.stat(f) : null;
            size = st && st.size != null ? Number(st.size) : 0;
          } catch (e) {}
          if (size > 4 * 1024 * 1024) continue;
          const list = entriesOf(floatsuite.file.readJson(f));
          if (list.length) return { entries: list, source: "workspace:" + f };
        } catch (e) {}
      }
    }
  } catch (e) {}
  return { entries: [], source: "" };
}

/* ---------------- 编译 ---------------- */

function bigramBit(text, i) {
  return (text.charCodeAt(i) * 31 + text.charCodeAt(i + 1)) & BLOOM_MASK;
}

export function compileFingerDb(raw) {
  const entries = entriesOf(raw);
  const groups = { body: [], title: [], header: [] };
  const favicons = new Map(); // hash(String) -> [{techId,name,type,important}]
  const byTech = new Map(); // techId -> framework stub
  const ruleSeen = Object.create(null);
  const favSeen = Object.create(null);
  let keywordCount = 0;
  let favCount = 0;

  for (let i = 0; i < entries.length; i++) {
    const e = entries[i];
    if (!e || typeof e !== "object") continue;
    const cms = String(e.cms == null ? e.name || "" : e.cms).trim();
    if (!cms) continue;
    if (SKIP_NAMES[cms.toLowerCase()]) continue;

    const rawKws = (Array.isArray(e.keyword) ? e.keyword : e.keyword == null ? [] : [e.keyword])
      .map((x) => String(x == null ? "" : x).trim())
      .filter((x) => !!x);
    if (!rawKws.length) continue;

    const techId = techIdOf(cms);
    const type = String(e.type == null ? "" : e.type).trim();
    const important = e.isImportant === true;
    const method = String(e.method || "keyword").toLowerCase();

    let stub = byTech.get(techId);
    if (!stub) {
      stub = {
        id: techId,
        name: cms,
        category: type && type !== "-" ? type : "指纹库",
        layer: "cms",
        enabled: true,
        confirmAt: 85,
        suspectAt: 50,
        unknownOnJavaHint: false,
        unknownHint: "",
        paths: [],
        passive: [],
        match: [],
        active: [],
        fromDb: true,
      };
      byTech.set(techId, stub);
    } else if (type && type !== "-" && (!stub.category || stub.category === "指纹库")) {
      stub.category = type;
    }

    if (method === "faviconhash") {
      for (const kw of rawKws) {
        const n = Number(kw);
        if (!Number.isFinite(n)) continue;
        const h = String(Math.trunc(n));
        const key = h + "|" + techId;
        if (favSeen[key]) continue;
        favSeen[key] = 1;
        let list = favicons.get(h);
        if (!list) {
          list = [];
          favicons.set(h, list);
        }
        list.push({ techId: techId, name: cms, type: stub.category, important: important });
        favCount++;
      }
      continue;
    }

    const locRaw = String(e.location == null ? "body" : e.location).toLowerCase();
    const loc = locRaw === "title" ? "title" : locRaw === "header" ? "header" : "body";
    const kws = [];
    for (const kw of rawKws) {
      const k = kw.toLowerCase();
      if (k.length < MIN_KW) continue;
      if (kws.indexOf(k) < 0) kws.push(k);
    }
    if (!kws.length) continue;

    // 锚点 = 最长关键词（最不可能误命中）；其余作为 AND 校验项
    let ai = 0;
    for (let j = 1; j < kws.length; j++) if (kws[j].length > kws[ai].length) ai = j;
    const anchor = kws[ai];
    const rest = [];
    for (let j = 0; j < kws.length; j++) if (j !== ai) rest.push(kws[j]);
    const ruleSig = techId + "|" + loc + "|" + kws.slice().sort().join("\0");
    if (ruleSeen[ruleSig]) continue;
    ruleSeen[ruleSig] = 1;
    let ruleId = "kw:" + loc + ":" + anchor.slice(0, 40);
    const idKey = techId + "|" + ruleId;
    if (ruleSeen["id:" + idKey]) {
      const seq = (ruleSeen["id:" + idKey] || 1) + 1;
      ruleSeen["id:" + idKey] = seq;
      ruleId = ruleId + "#" + seq;
    } else {
      ruleSeen["id:" + idKey] = 1;
    }

    groups[loc].push({
      matcher: "keyword",
      techId: techId,
      name: cms,
      important: important,
      ruleId: ruleId,
      loc: loc,
      anchor: anchor,
      rest: rest,
      minLen: anchor.length,
      kwCount: kws.length,
      confidence: important ? CONF_IMPORTANT : CONF_SUSPECT,
      detail: redactSecrets("关键词命中（" + loc + "）：" + kws.join(" + ")).slice(0, 180),
      b1: bigramBit(anchor, 0),
      b2: bigramBit(anchor, anchor.length - 2),
    });
    keywordCount++;
  }

  for (const k of ["body", "title", "header"]) {
    groups[k].sort((a, b) => (b.important ? 1 : 0) - (a.important ? 1 : 0) || b.anchor.length - a.anchor.length);
  }

  return {
    size: entries.length,
    cmsCount: byTech.size,
    keywordCount: keywordCount,
    faviconCount: favCount,
    groups: groups,
    favicons: favicons,
    byTech: byTech,
    source: "",
  };
}

/* ---------------- 加载（每个 VM 只读一次盘） ---------------- */

let cachedDb = null;

export function loadFingerDb() {
  if (cachedDb) return cachedDb;
  const got = readSource();
  const db = compileFingerDb(got.entries);
  db.source = got.source;
  cachedDb = db;
  return db;
}
