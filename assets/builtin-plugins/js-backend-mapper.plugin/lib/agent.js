// lib/agent.js — 阶段二：按任务(job)自主 Agent 深度测绘（floatsuite.ai.agent，多轮续跑 + 防死循环护栏）
//   · 借用全局 AI 设置（model / reasoning 来自任务参数快照或配置页默认值），插件不持有任何 Key
//   · 每轮 maxSteps = steps_per_round（SDK 单次上限 40）；当 stoppedReason 为 max_steps / token_budget
//     且本轮仍有实质进展（新增端点/资产/探活）时自动续轮（max_rounds=0 启用内部安全上限 50 轮），
//     连续 2 轮无新实质产出或空轮次时自动收敛，避免死循环耗尽 token
//   · 沙箱工具（同步 execute + 全面 try/catch 防御）：list_js_assets / search_js / read_js_slice /
//     fetch_extra_js / record_endpoints + 可选只读 probe_endpoint（GET/HEAD/OPTIONS）
//   · 实时流式：onDelta 写 floatsuite.cache（零磁盘 IO）+ >=120ms 节流 ui.refresh；
//     onStep 维护工具调用时间线并联动 task.progress / task.log

import {
  CACHE_KEYS,
  clampInt,
  countAssets,
  countEndpoints,
  errText,
  fileNameOf,
  findAsset,
  getAssetByUrl,
  hostRelated,
  listAssetMeta,
  listEndpointMeta,
  parseClues,
  parseHeaderLines,
  resolveUrl,
  updateProbe,
  upsertAsset,
  upsertEndpoint,
} from "./store.js";
import { isHtmlFallback, isThirdPartyUrl, preIndex, requestOpts, safeText } from "./collector.js";

const HARD_MAX_ROUNDS = 50; // max_rounds=0 时的内部防失控护栏
const HARD_MAX_EXTRA = 200; // 单任务 fetch_extra_js 安全上限
const HARD_MAX_PROBES = 200; // 单任务 probe_endpoint 安全上限
const MAX_STAGNANT_ROUNDS = 2; // 连续无新实质产出（端点/资产/探活均未增加）的最大续轮次数

const SYSTEM_PROMPT =
  "你是资深 Web 前端 JS 逆向与后端 API 测绘专家。你会拿到目标站点已抓取的 HTML / JS / chunk / sourcemap / 浏览器运行时快照（page-runtime.json）资产，请通过工具在源码与运行时数据中定位真实的后端 HTTP 调用，产出结构化 API 清单。硬性要求：只报告有 JS 证据支撑的端点，不要臆造；边分析边用 record_endpoints 增量落库，避免长任务中断丢失成果；不要在正文里粘贴大段源码，证据只保留关键片段；如果本步之后仍未测完，直接继续调用工具深挖（系统会自动续轮直到收敛）。";

const RESULT_SCHEMA = {
  type: "object",
  properties: {
    summary: { type: "string", description: "本次测绘总体结论（100 字内）" },
    endpointsFound: { type: "number", description: "确认的后端 API 数量" },
    notes: { type: "array", items: { type: "string" }, description: "值得人工复核的疑点 / 未覆盖的动态逻辑" },
  },
  required: ["summary"],
};

/* ---------------- 实时流缓存（跨池零磁盘 IO） ---------------- */

export function resetLive(info, cfg) {
  try {
    floatsuite.cache.delete(CACHE_KEYS.stream);
  } catch (e) {}
  try {
    floatsuite.cache.delete(CACHE_KEYS.timeline);
  } catch (e) {}
  try {
    floatsuite.cache.set(
      CACHE_KEYS.run,
      {
        job: String((info && info.job) || ""),
        jobName: String((info && info.name) || ""),
        target: String((info && info.target) || ""),
        url: String((info && info.url) || ""),
        running: true,
        phase: "collect",
        label: "抓取入口 HTML 与 JS 资产",
        round: 1,
        step: 0,
        maxSteps: clampInt(cfg && cfg.steps_per_round, 1, 40, 40),
        totalSteps: 0,
        model: (cfg && cfg.ai_model) || "",
        browserMode: String((cfg && cfg.browser_mode) || "moli"),
        assets: 0,
        apis: 0,
        startedAt: Date.now(),
        updatedAt: Date.now(),
      },
      3600000
    );
  } catch (e) {}
}

export function touchRun(patch) {
  try {
    const cur = floatsuite.cache.get(CACHE_KEYS.run, null) || {};
    const next = Object.assign({}, cur, patch && typeof patch === "object" ? patch : {});
    next.updatedAt = Date.now();
    floatsuite.cache.set(CACHE_KEYS.run, next, 3600000);
  } catch (e) {}
}

export function clearLive() {
  try {
    floatsuite.cache.delete(CACHE_KEYS.stream);
  } catch (e) {}
  try {
    floatsuite.cache.delete(CACHE_KEYS.timeline);
  } catch (e) {}
  try {
    floatsuite.cache.delete(CACHE_KEYS.run);
  } catch (e) {}
}

function pushTimeline(entry) {
  try {
    const cur = floatsuite.cache.get(CACHE_KEYS.timeline, null);
    const list = Array.isArray(cur) ? cur.slice() : [];
    list.push(entry);
    while (list.length > 160) list.shift();
    floatsuite.cache.set(CACHE_KEYS.timeline, list, 3600000);
  } catch (e) {}
}

function markToolResult(info) {
  try {
    const cur = floatsuite.cache.get(CACHE_KEYS.timeline, null);
    if (!Array.isArray(cur)) return;
    const list = cur.slice();
    for (let i = list.length - 1; i >= 0; i--) {
      const e = list[i];
      if (
        e &&
        e.t === "tool" &&
        e.tool === String(info.toolName || "") &&
        (e.ok === null || e.ok === undefined) &&
        (e.round === undefined || e.round === info.round)
      ) {
        e.ok = !!info.toolOk;
        e.ms = Number(info.elapsedMs) || 0;
        e.text = previewText(info.resultPreview, 200);
        list[i] = e;
        break;
      }
    }
    floatsuite.cache.set(CACHE_KEYS.timeline, list, 3600000);
  } catch (e) {}
}

/* ---------------- 文本与 JSON 工具 ---------------- */

function previewText(v, max) {
  const s = v == null ? "" : String(v);
  const lim = Math.max(20, Number(max) || 200);
  return s.length > lim ? s.slice(0, lim) + "…" : s;
}

function previewJson(v, max) {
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
  if (s === undefined) s = "";
  return previewText(s, max);
}

function tryExtractJsonObj(text) {
  const raw = String(text == null ? "" : text).trim();
  if (!raw) return null;
  try {
    if (floatsuite.ai && typeof floatsuite.ai.extractJson === "function") {
      const parsed = floatsuite.ai.extractJson(raw);
      if (parsed && parsed.ok && parsed.data && typeof parsed.data === "object") return parsed.data;
    }
  } catch (e) {}
  try {
    const obj = JSON.parse(raw);
    if (obj && typeof obj === "object") return obj;
  } catch (e) {}
  return null;
}

function contextOf(src, off, len) {
  const s = Math.max(0, off - 200);
  const e = Math.min(src.length, off + len + 200);
  return (s > 0 ? "…" : "") + src.slice(s, e) + (e < src.length ? "…" : "");
}

function findHits(src, query, isRegex, max) {
  const out = [];
  if (max <= 0) return { hits: out };
  if (isRegex) {
    if (query.length > 240) return { hits: out, error: "正则表达式过长（上限 240 字符）" };
    let re = null;
    try {
      re = new RegExp(query, "gi");
    } catch (e) {
      return { hits: out, error: "正则表达式无效：" + errText(e) };
    }
    let m = null;
    let guard = 0;
    while ((m = re.exec(src)) && guard++ < 6000 && out.length < max) {
      if (!m[0]) {
        re.lastIndex++;
        continue;
      }
      out.push({
        offset: m.index,
        match: String(m[0]).slice(0, 200),
        context: contextOf(src, m.index, String(m[0]).length),
      });
    }
    return { hits: out };
  }
  const hay = src.toLowerCase();
  const needle = String(query).toLowerCase();
  if (!needle) return { hits: out };
  let idx = 0;
  let guard = 0;
  while (guard++ < 6000 && out.length < max) {
    const p = hay.indexOf(needle, idx);
    if (p < 0) break;
    out.push({
      offset: p,
      match: src.slice(p, p + needle.length).slice(0, 200),
      context: contextOf(src, p, needle.length),
    });
    idx = p + Math.max(1, needle.length);
  }
  return { hits: out };
}

function safeTool(fn) {
  return function executeWrapped(args, stepCtx) {
    try {
      return fn(args, stepCtx);
    } catch (e) {
      return { error: "工具执行异常：" + errText(e) };
    }
  };
}

/* ---------------- 沙箱工具（同步 execute） ---------------- */

function buildTools(ctx) {
  const db = ctx.db;
  const jobId = ctx.jobId;
  const target = ctx.target;
  const cfg = ctx.cfg;
  const state = ctx.state;
  const run = ctx.run;
  const kbCap = Number(cfg.max_js_kb) > 0 ? Math.floor(Number(cfg.max_js_kb)) : 0;
  const maxBytes = kbCap > 0 ? Math.min(kbCap * 1024, 16 * 1024 * 1024) : 8 * 1024 * 1024;

  const tools = [
    {
      name: "list_js_assets",
      description:
        "列出本任务已收集的 HTML / JS / chunk / inline / sourcemap / runtime（页面运行时快照）资产清单（支持 offset / limit 分页），并给出阶段一浏览器观测概况。",
      parameters: {
        type: "object",
        properties: {
          offset: { type: "number", description: "起始偏移（默认 0）" },
          limit: { type: "number", description: "返回条数（默认 120，最大 200）" },
        },
      },
      execute: safeTool((args) => {
        const a = args && typeof args === "object" ? args : {};
        const totalAssets = countAssets(db, jobId);
        const offset = clampInt(a.offset, 0, Math.max(0, totalAssets), 0);
        const limit = clampInt(a.limit, 1, 200, 120);
        const all = listAssetMeta(db, jobId, Math.min(2000, offset + limit));
        const slice = all.slice(offset, offset + limit);
        const col = ctx.collect && typeof ctx.collect === "object" ? ctx.collect : {};
        return {
          target: target.url,
          browser: {
            mode: String(col.browser_mode || cfg.browser_mode || "moli"),
            rendered: !!col.rendered,
            pageTitle: String(col.browser_title || ""),
            network: Number(col.network) || 0,
            observed: Number(col.observed) || 0,
            cookiesReused: !!col.cookies_reused,
            runtimeSnapshot: !!col.runtime_saved,
          },
          totalAssets: totalAssets,
          offset: offset,
          count: slice.length,
          hasMore: offset + slice.length < totalAssets,
          assets: slice.map((r) => ({
            file: r.filename || r.url,
            url: r.url,
            kind: r.kind,
            size: Number(r.size) || 0,
            clues: Number(r.clue_count) || 0,
            samples: parseClues(r.clues)
              .slice(0, 4)
              .map((c) => String((c && c.k) || "") + ": " + String((c && c.t) || "").slice(0, 60)),
          })),
        };
      }),
    },
    {
      name: "search_js",
      description:
        "在已抓取的 JS / HTML / runtime 快照资产中按关键词或正则搜索，返回文件名、字符偏移与前后各 200 字上下文。",
      parameters: {
        type: "object",
        properties: {
          query: { type: "string", description: "关键词或正则表达式" },
          isRegex: { type: "boolean", description: "是否按正则搜索（默认 false）" },
          file: { type: "string", description: "限定文件名或 URL 片段（可选）" },
          limit: { type: "number", description: "最多命中数（默认 10，最大 30）" },
        },
        required: ["query"],
      },
      execute: safeTool((args) => {
        const a = args && typeof args === "object" ? args : {};
        const query = String(a.query == null ? "" : a.query).trim();
        if (!query) return { error: "query 必填且不能为空白" };
        const isRegex = !!a.isRegex;
        const max = clampInt(a.limit, 1, 30, 10);
        const fileFilter = String(a.file == null ? "" : a.file).trim().toLowerCase();
        let metas = [];
        try {
          // runtime 快照与高线索 JS 放最前面：先命中核心配置与请求封装最省步数
          metas =
            db.query(
              "SELECT id, url, filename, kind, clue_count FROM assets WHERE job = ? ORDER BY CASE kind WHEN 'runtime' THEN 0 WHEN 'js' THEN 1 WHEN 'chunk' THEN 2 WHEN 'inline' THEN 3 ELSE 4 END, clue_count DESC, id",
              [jobId]
            ) || [];
        } catch (e) {
          return { error: "读取资产清单失败：" + errText(e), hits: [] };
        }
        const hits = [];
        let scanned = 0;
        let matchedFiles = 0;
        const scanCap = fileFilter ? 500 : 180;
        for (const mt of metas) {
          if (hits.length >= max) break;
          if (fileFilter) {
            const hay = (String(mt.filename || "") + " " + String(mt.url || "")).toLowerCase();
            if (hay.indexOf(fileFilter) < 0) continue;
          }
          matchedFiles++;
          if (scanned >= scanCap) break;
          scanned++;
          let row = null;
          try {
            row = db.queryOne("SELECT source FROM assets WHERE id = ?", [mt.id]);
          } catch (e) {
            row = null;
          }
          const src = String((row && row.source) || "");
          if (!src) continue;
          const found = findHits(src, query, isRegex, max - hits.length);
          if (found.error) return { error: found.error, query: query, hits: [] };
          for (const h of found.hits) {
            if (hits.length >= max) break;
            hits.push({
              file: mt.filename || mt.url,
              url: mt.url,
              kind: mt.kind,
              offset: h.offset,
              match: h.match,
              context: h.context,
            });
          }
        }
        return {
          query: query,
          isRegex: isRegex,
          totalAssets: metas.length,
          scanned: scanned,
          truncated: !fileFilter && metas.length > scanCap && hits.length < max,
          note: fileFilter && matchedFiles === 0 ? "未匹配到指定文件过滤：" + fileFilter : undefined,
          hits: hits,
        };
      }),
    },
    {
      name: "read_js_slice",
      description: "按区间读取指定资产的源码窗口（单次最多 12000 字符，防止撑爆上下文）。",
      parameters: {
        type: "object",
        properties: {
          file: { type: "string", description: "文件名或 URL（list_js_assets / search_js 返回的 file）" },
          offset: { type: "number", description: "起始字符偏移（默认 0）" },
          length: { type: "number", description: "读取长度（默认 3000，最大 12000）" },
        },
        required: ["file"],
      },
      execute: safeTool((args) => {
        const a = args && typeof args === "object" ? args : {};
        const file = String(a.file == null ? "" : a.file).trim();
        if (!file) return { error: "file 必填" };
        const asset = findAsset(db, jobId, file);
        if (!asset) return { error: "未找到资产 " + file + "，请先调用 list_js_assets 确认文件名" };
        const src = String(asset.source || "");
        const offset = clampInt(a.offset, 0, Math.max(0, src.length), 0);
        const length = clampInt(a.length, 1, 12000, 3000);
        return {
          file: asset.filename || asset.url,
          url: asset.url,
          offset: offset,
          length: Math.min(length, Math.max(0, src.length - offset)),
          total: src.length,
          slice: src.slice(offset, offset + length),
        };
      }),
    },
    {
      name: "fetch_extra_js",
      description:
        "按需补抓动态拼接的 async chunk、微前端子应用入口或配置 JSON（仅允许目标站点同域 / 子域资源），抓取后入库并预索引；自动携带任务配置与浏览器提取的登录 Cookie。",
      parameters: {
        type: "object",
        properties: {
          url: { type: "string", description: "完整 URL，或相对目标站点的路径" },
        },
        required: ["url"],
      },
      execute: safeTool((args) => {
        const a = args && typeof args === "object" ? args : {};
        const raw = String(a.url == null ? "" : a.url).trim();
        if (!raw) return { error: "url 必填" };
        if (state.extra >= HARD_MAX_EXTRA) {
          return { error: "已达单任务补抓安全上限（" + HARD_MAX_EXTRA + " 次）" };
        }
        const abs = resolveUrl(target.origin + "/", raw).split("#")[0];
        if (!abs || !/^https?:\/\//i.test(abs)) return { error: "URL 无效：" + raw };
        if (!hostRelated(abs, target)) return { error: "仅允许补抓目标站点同域 / 子域资源：" + abs };
        if (isThirdPartyUrl(abs)) return { error: "已过滤第三方统计 / CDN 资源：" + abs };
        const existing = getAssetByUrl(db, jobId, abs);
        if (existing) {
          return { exists: true, url: abs, file: existing.filename, size: existing.size, clues: existing.clue_count };
        }
        state.extra++;
        const res = floatsuite.http.tryGet(abs, requestOpts(cfg, { maxResponseBytes: maxBytes }));
        const status = res && Number(res.status) ? Number(res.status) : 0;
        const text = safeText(res);
        if (!res || status === 0 || (!res.ok && !text)) {
          return { ok: false, status: status, url: abs, error: (res && res.error) || "抓取失败" };
        }
        const ct = String((res && (res.contentType || (typeof res.header === "function" ? res.header("content-type") : ""))) || "");
        const low = abs.toLowerCase();
        if (/\.(?:m?js|cjs|map)(\?|$)/.test(low) && isHtmlFallback(ct, text)) {
          return { ok: false, status: status, url: abs, error: "目标返回 HTML 兜底页而非 JS/Map 资源，已跳过" };
        }
        const src = text.length > maxBytes ? text.slice(0, maxBytes) : text;
        if (!src) return { ok: false, status: status, url: abs, error: "响应体为空，未入库" };
        const kind = /\.map(\?|$)/.test(low)
          ? "map"
          : /\.json(\?|$)/.test(low)
          ? "json"
          : /\.(?:m?js|cjs)(\?|$)/.test(low)
          ? /chunk|async/i.test(low)
            ? "chunk"
            : "js"
          : "text";
        const idx = kind === "map" || kind === "json" || kind === "text" ? { clues: [], count: 0 } : preIndex(src);
        upsertAsset(db, jobId, {
          target: target.id,
          url: abs,
          filename: fileNameOf(abs) || "extra.js",
          kind: kind,
          via: "agent",
          size: src.length,
          source: src,
          clue_count: idx.count,
          clues: JSON.stringify(idx.clues),
        });
        run.log("Agent 补抓 " + (fileNameOf(abs) || abs) + " · " + src.length + " chars（HTTP " + status + "）");
        touchRun({ assets: countAssets(db, jobId) });
        return {
          ok: true,
          status: status,
          url: abs,
          file: fileNameOf(abs),
          kind: kind,
          size: src.length,
          clues: idx.count,
          truncated: !!res.truncated,
        };
      }),
    },
    {
      name: "record_endpoints",
      description: "增量写入已确认的后端 API 端点（可反复调用，同 method + fullUrl 自动合并去重）。",
      parameters: {
        type: "object",
        properties: {
          endpoints: {
            type: "array",
            description: "端点数组",
            items: {
              type: "object",
              properties: {
                method: { type: "string", description: "HTTP 方法，如 GET/POST/PUT/DELETE" },
                baseUrl: { type: "string", description: "后端 baseURL" },
                path: { type: "string", description: "接口路径，以 / 开头" },
                fullUrl: { type: "string", description: "完整 URL（可省略，由 baseUrl + path 推导）" },
                authType: { type: "string", description: "bearer / cookie / session / apikey / basic / oauth / none / unknown" },
                params: { type: "string", description: "参数说明或样例" },
                bodyExample: { type: "string", description: "请求体样例" },
                callerModule: { type: "string", description: "调用来源前端模块 / 函数" },
                sourceFile: { type: "string", description: "命中的 JS 文件" },
                evidence: { type: "string", description: "关键 JS 证据源码片段" },
                category: { type: "string", description: "业务分类，如 auth / user / admin / file" },
                confidence: { type: "number", description: "置信度 0-100" },
              },
            },
          },
        },
        required: ["endpoints"],
      },
      execute: safeTool((args) => {
        const a = args && typeof args === "object" ? args : {};
        let list = a.endpoints;
        if (typeof list === "string") {
          try {
            list = JSON.parse(list);
          } catch (e) {
            list = [];
          }
        }
        if (!Array.isArray(list) || !list.length) {
          return { recorded: 0, total: countEndpoints(db, jobId), note: "endpoints 为空或格式错误，未写入" };
        }
        let okCount = 0;
        const bad = [];
        const cap = Math.min(list.length, 200);
        for (let i = 0; i < cap; i++) {
          const ep = upsertEndpoint(db, jobId, target, list[i]);
          if (ep) okCount++;
          else bad.push("第 " + (i + 1) + " 条缺少合法 path / URL");
        }
        const total = countEndpoints(db, jobId);
        touchRun({ apis: total });
        return { recorded: okCount, total: total, skipped: bad.slice(0, 5) };
      }),
    },
  ];

  if (cfg.allow_probe) {
    tools.push({
      name: "probe_endpoint",
      description:
        "只读验活：仅允许 GET / HEAD / OPTIONS 访问目标站点同域端点（自动携带任务 Header 与浏览器登录 Cookie），返回真实 HTTP 状态码并判断是否需要鉴权。禁止任何修改目标状态的请求。",
      parameters: {
        type: "object",
        properties: {
          method: { type: "string", description: "GET / HEAD / OPTIONS" },
          url: { type: "string", description: "完整 URL 或相对路径" },
          headers: { type: "object", description: "追加请求头（可选）" },
        },
        required: ["url"],
      },
      execute: safeTool((args) => {
        const a = args && typeof args === "object" ? args : {};
        const method = String(a.method || "GET").trim().toUpperCase();
        if (["GET", "HEAD", "OPTIONS"].indexOf(method) < 0) {
          return { error: "只允许 GET / HEAD / OPTIONS 只读验活，已拒绝 " + method };
        }
        if (state.probed >= HARD_MAX_PROBES) {
          return { error: "已达单任务只读验活安全上限（" + HARD_MAX_PROBES + " 次）" };
        }
        const raw = String(a.url == null ? "" : a.url).trim();
        if (!raw) return { error: "url 必填" };
        const abs = resolveUrl(target.origin + "/", raw).split("#")[0];
        if (!abs || !/^https?:\/\//i.test(abs)) return { error: "URL 无效：" + raw };
        if (!hostRelated(abs, target)) return { error: "只允许验活目标站点同域端点：" + abs };
        if (isThirdPartyUrl(abs)) return { error: "已过滤第三方统计 / CDN 资源：" + abs };
        state.probed++;
        const hdrs = parseHeaderLines(cfg.headers || "");
        if (a.headers && typeof a.headers === "object") {
          for (const k of Object.keys(a.headers)) {
            const v = a.headers[k];
            if (v !== undefined && v !== null) hdrs[String(k)] = String(v);
          }
        }
        if (cfg.cookies) {
          let has = false;
          for (const k of Object.keys(hdrs)) {
            if (k.toLowerCase() === "cookie") has = true;
          }
          if (!has) hdrs["Cookie"] = String(cfg.cookies);
        }
        const opts = { headers: hdrs, timeoutMs: 12000, retries: 0, followRedirects: false, maxResponseBytes: 64 * 1024 };
        let r = null;
        try {
          if (method === "GET") r = floatsuite.http.tryGet(abs, opts);
          else if (method === "HEAD") {
            r = floatsuite.http.tryHead
              ? floatsuite.http.tryHead(abs, opts)
              : floatsuite.http.tryRequest({ url: abs, method: "HEAD", headers: hdrs, timeoutMs: 12000, throwOnError: false });
          } else {
            r = floatsuite.http.tryOptions
              ? floatsuite.http.tryOptions(abs, opts)
              : floatsuite.http.tryRequest({ url: abs, method: "OPTIONS", headers: hdrs, timeoutMs: 12000, throwOnError: false });
          }
        } catch (e) {
          r = null;
        }
        const status = r && Number(r.status) ? Number(r.status) : 0;
        const reached = !!(r && (r.reached || status > 0));
        const hint =
          status === 401 || status === 403
            ? "需鉴权"
            : status === 404
            ? "端点不存在"
            : status >= 200 && status < 300
            ? "可达"
            : status === 0
            ? "不可达"
            : "其他状态 " + status;
        const ct = r && r.contentType ? String(r.contentType) : "";
        const updated = updateProbe(db, jobId, abs, method, status, hint + (ct ? " · " + ct.slice(0, 60) : ""));
        run.log("Agent 验活 " + method + " " + abs + " → HTTP " + (status || "0") + "（" + hint + "）");
        return {
          ok: !!(r && r.ok),
          method: method,
          url: abs,
          status: status,
          reached: reached,
          hint: hint,
          contentType: ct,
          updated: updated,
          elapsedMs: (r && Number(r.durationMs)) || 0,
          error: (r && r.error) || null,
        };
      }),
    });
  }

  return tools;
}

/* ---------------- Prompt ---------------- */

function buildPrompt(target, db, cfg, jobId, collect) {
  const totalAssets = countAssets(db, jobId);
  const meta = listAssetMeta(db, jobId, 80);
  const st = collect && typeof collect === "object" ? collect : {};
  const lines = [];
  lines.push("目标站点：" + target.url + "（origin " + target.origin + "）");
  lines.push("阶段一已收集资产 " + totalAssets + " 个（以下展示前 " + Math.min(40, meta.length) + " 个）：");
  meta.slice(0, 40).forEach((m) => {
    lines.push(
      "- [" +
        String(m.kind || "js") +
        "] " +
        String(m.filename || m.url) +
        " · " +
        (Number(m.size) || 0) +
        " chars · 线索 " +
        (Number(m.clue_count) || 0)
    );
  });
  if (st.rendered) {
    lines.push(
      "阶段一已做浏览器渲染（" +
        String(st.browser_mode || cfg.browser_mode) +
        "）：页面标题「" +
        String(st.browser_title || target.host).slice(0, 60) +
        "」，网络轨迹 " +
        (Number(st.network) || 0) +
        " 条，运行时 XHR / fetch 端点 " +
        (Number(st.observed) || 0) +
        " 条已入库（category=运行时观测，置信度 62），页面运行时快照已保存为 page-runtime.json 资产" +
        (st.cookies_reused ? "，并已提取浏览器登录 Cookie 用于后续抓取 / 探活" : "") +
        "。请结合源码证据复核这些运行时端点，补全鉴权方式 / 参数 / 业务分类，无需重复 record_endpoints 相同 fullUrl。"
    );
  }
  lines.push(
    "任务：识别该前端应用真实调用的后端 API 端点（method + baseURL + path + fullUrl），并补全鉴权方式、业务分类、参数与请求体样例、调用来源模块、JS 证据源码片段、置信度。"
  );
  lines.push("建议流程：");
  lines.push(
    "1. 先 list_js_assets 看全貌（runtime 快照里常有 window 配置 / baseURL / 环境变量），再用 search_js 搜索 baseURL / axios / fetch / 请求封装 / 路由表关键字，必要时 read_js_slice 读取上下文窗口。"
  );
  lines.push("2. 每确认一批端点立刻调用 record_endpoints 增量落库；method 大写、path 以 / 开头、fullUrl 用真实后端域名。");
  lines.push("3. 遇到动态异步 chunk、微前端子应用入口或配置 JSON 时用 fetch_extra_js 补抓后继续分析。");
  lines.push(
    cfg && cfg.allow_probe
      ? "4. 已开启「允许只读验活」：可用 probe_endpoint 以 GET/HEAD/OPTIONS 验证端点是否存在与鉴权响应码（自动带登录 Cookie），不要对写接口发包。"
      : "4. 未开启只读验活：不要发起任何探测请求，仅依据 JS 源码与运行时快照下结论。"
  );
  lines.push(
    "5. 如果单轮步数用尽仍有未完成的分析，系统会自动续轮让你继续；请持续深挖直到覆盖完主要模块，再输出最终 JSON。"
  );
  lines.push('6. 最后输出 JSON：{"summary":"总体结论","endpointsFound":数量,"notes":["人工复核点"]}。');
  return lines.join("\n");
}

function buildContinuePrompt(round, prevSummary, db, jobId, cfg) {
  let eps = [];
  try {
    eps = listEndpointMeta(db, jobId, 60) || [];
  } catch (e) {
    eps = [];
  }
  const lines = [];
  lines.push("这是第 " + round + " 轮续跑（上一轮步数已用尽，系统自动续轮）。");
  if (prevSummary) lines.push("上一轮进展 / 输出摘要：" + String(prevSummary).slice(0, 1500));
  lines.push("当前已确认并入库 API 共 " + countEndpoints(db, jobId) + " 条（以下列出部分样例）：");
  eps.slice(0, 40).forEach((e) => {
    lines.push("- " + String(e.method || "GET") + " " + String(e.full_url || e.path || "") + " · " + String(e.category || "未分类"));
  });
  lines.push("请继续推进尚未覆盖的部分：");
  lines.push("1. 用 list_js_assets 查看还有哪些 JS / chunk / runtime 资产未分析（或新补抓的）；");
  lines.push("2. 用 search_js + read_js_slice 继续挖掘未覆盖模块的请求封装、baseURL、路由与参数；");
  lines.push(
    cfg && cfg.allow_probe
      ? "3. 用 probe_endpoint 验证新发现端点的可达性与鉴权响应码（只发 GET/HEAD/OPTIONS）。"
      : "3. 仅依据 JS 源码与运行时快照下结论，不要发探测请求。"
  );
  lines.push("4. 每确认一批就用 record_endpoints 增量落库；如全部模块已覆盖完成，直接输出最终 JSON（含 summary / endpointsFound / notes）结束任务。");
  return lines.join("\n");
}

/* ---------------- 入口 ---------------- */

export async function runAgent(opts) {
  const db = opts.db;
  const jobId = String(opts.jobId || "");
  const jobName = String(opts.jobName || "");
  const target = opts.target;
  const cfg = opts.cfg;
  const run = opts.run;
  const state = { extra: 0, probed: 0 };
  const perRound = clampInt(cfg.steps_per_round, 1, 40, 40);
  const userMaxRounds = clampInt(cfg.max_rounds, 0, 9999, 0);
  const effectiveMaxRounds = userMaxRounds > 0 ? Math.min(userMaxRounds, 200) : HARD_MAX_ROUNDS;
  let lastPaint = 0;

  function paint(force) {
    const now = Date.now();
    if (!force && now - lastPaint < 120) return;
    lastPaint = now;
    try {
      if (floatsuite.ui && typeof floatsuite.ui.refresh === "function") floatsuite.ui.refresh();
    } catch (e) {}
  }

  const tools = buildTools({
    db: db,
    jobId: jobId,
    target: target,
    cfg: cfg,
    state: state,
    run: run,
    collect: opts.collect,
  });

  let round = 0;
  let rounds = 0;
  let totalSteps = 0;
  let lastStopped = "";
  let lastRes = null;
  let finalData = null;
  let finalContent = "";
  let finalReasoning = "";
  const toolHistory = [];
  const usageTotal = { promptTokens: 0, completionTokens: 0, totalTokens: 0 };
  let prevApi = countEndpoints(db, jobId);
  let prevAssets = countAssets(db, jobId);
  let prevProbed = 0;
  let stagnantRounds = 0;
  let prevSummary = "";

  touchRun({
    phase: "agent",
    label: "Agent 深度测绘准备中",
    maxSteps: perRound,
    round: 1,
    totalSteps: 0,
    running: true,
    model: cfg.ai_model || "",
  });
  run.progress(0, perRound, "第 1 轮 · Agent 深度测绘准备中", { force: true });

  while (true) {
    if (run.cancelled()) {
      lastStopped = "cancelled";
      break;
    }
    if (round >= effectiveMaxRounds) {
      lastStopped = lastStopped || "max_rounds";
      break;
    }
    round++;
    const roundBase = totalSteps;
    const isFirst = round === 1;
    const prompt = isFirst
      ? buildPrompt(target, db, cfg, jobId, opts.collect)
      : buildContinuePrompt(round, prevSummary, db, jobId, cfg);

    touchRun({
      phase: "agent",
      label:
        "第 " +
        round +
        " 轮 · Agent 深度测绘" +
        (userMaxRounds > 0 ? "（上限 " + userMaxRounds + " 轮）" : "（自动续轮）"),
      round: round,
      maxSteps: perRound,
      totalSteps: roundBase,
      running: true,
      model: cfg.ai_model || "",
    });
    run.log(
      "▶ 第 " +
        round +
        " 轮 Agent 开始（每轮 " +
        perRound +
        " 步" +
        (userMaxRounds > 0 ? " · 轮数上限 " + userMaxRounds : " · 轮数不限") +
        "）"
    );
    run.progress(0, perRound, "第 " + round + " 轮 · Agent 推理", { force: true });
    paint(true);

    const agentOpts = {
      system: SYSTEM_PROMPT,
      prompt: prompt,
      maxSteps: perRound,
      maxToolResultChars: 24000,
      outputFormat: "json",
      schema: RESULT_SCHEMA,
      tools: tools,
      onDelta(ev) {
        if (!ev) return;
        try {
          const cur = floatsuite.cache.get(CACHE_KEYS.stream, null) || {};
          const next = {
            job: jobId,
            jobName: jobName,
            target: target.id,
            url: target.url,
            round: round,
            step: Number(ev.step) || Number(cur.step) || 0,
            maxSteps: Number(ev.maxSteps) || perRound,
            totalSteps: roundBase + (Number(ev.step) || 0),
            reasoning: String(ev.reasoning == null ? cur.reasoning || "" : ev.reasoning).slice(0, 16000),
            content: String(ev.content == null ? cur.content || "" : ev.content).slice(0, 16000),
            model: String(ev.model || cur.model || "").slice(0, 80),
            updatedAt: Date.now(),
          };
          floatsuite.cache.set(CACHE_KEYS.stream, next, 3600000);
          touchRun({
            phase: "stream",
            round: round,
            step: next.step,
            maxSteps: next.maxSteps,
            totalSteps: next.totalSteps,
            running: true,
            model: next.model,
          });
        } catch (e) {}
        paint(false);
      },
      onStep(info) {
        if (!info) return;
        const phase = String(info.phase || "");
        const step = Number(info.step) || 0;
        const ms = Number(info.maxSteps) || perRound;
        const globalStep = roundBase + step;
        try {
          if (phase === "llm") {
            touchRun({
              phase: "llm",
              label: "第 " + round + " 轮 · 第 " + step + "/" + ms + " 步 · 模型推理",
              round: round,
              step: step,
              maxSteps: ms,
              totalSteps: globalStep,
              running: true,
            });
            run.progress(Math.max(0, step - 1), ms, "第 " + round + " 轮 · 第 " + step + "/" + ms + " 步推理");
          } else if (phase === "llm_done") {
            const calls = Number(info.toolCallCount) || 0;
            const txt = calls ? "请求 " + calls + " 个工具调用" : previewText(info.content || info.reasoning || "模型回复", 200);
            pushTimeline({
              t: "llm",
              round: round,
              step: globalStep,
              at: Date.now(),
              text: txt,
              ok: true,
              ms: 0,
            });
            touchRun({
              phase: "llm_done",
              label: "第 " + round + " 轮 · 第 " + step + "/" + ms + " 步 · 模型输出",
              round: round,
              step: step,
              maxSteps: ms,
              totalSteps: globalStep,
              running: true,
            });
          } else if (phase === "tool") {
            const name = String(info.toolName || "tool");
            pushTimeline({
              t: "tool",
              round: round,
              step: globalStep,
              at: Date.now(),
              tool: name,
              args: previewJson(info.toolArgs, 240),
              ok: null,
              ms: 0,
            });
            touchRun({
              phase: "tool",
              label: "第 " + round + " 轮 · 调用 " + name,
              round: round,
              step: step,
              maxSteps: ms,
              totalSteps: globalStep,
              running: true,
            });
            run.progress(Math.max(0, step - 1), ms, "第 " + round + " 轮 · 调用 " + name, { force: true });
          } else if (phase === "tool_result") {
            const name = String(info.toolName || "tool");
            markToolResult(Object.assign({ round: round }, info));
            run.log(
              "[" +
                round +
                ":" +
                step +
                "] " +
                name +
                (info.toolOk ? " OK" : " 失败") +
                " · " +
                (Number(info.elapsedMs) || 0) +
                "ms · " +
                previewText(info.resultPreview, 140)
            );
            run.progress(Math.max(0, step), ms, "第 " + round + " 轮 · " + name + (info.toolOk ? " 完成" : " 失败"));
          } else if (phase === "done") {
            pushTimeline({
              t: "done",
              round: round,
              step: globalStep,
              at: Date.now(),
              text: previewText(info.contentPreview || info.content || "Agent 收敛", 240),
              ok: true,
              ms: 0,
            });
            touchRun({
              phase: "done",
              label: "第 " + round + " 轮 · Agent 收敛输出最终结论",
              round: round,
              step: step,
              maxSteps: ms,
              totalSteps: globalStep,
              running: true,
            });
          }
        } catch (e) {}
        paint(false);
      },
    };
    if (cfg.ai_model) agentOpts.model = cfg.ai_model;
    if (cfg.ai_reasoning) agentOpts.reasoning = cfg.ai_reasoning;

    let res = null;
    try {
      res = await floatsuite.ai.agent(agentOpts);
    } catch (e) {
      return {
        ok: false,
        error: errText(e),
        toolHistory: toolHistory,
        steps: totalSteps,
        rounds: rounds,
        perRound: perRound,
        stoppedReason: "error",
      };
    }
    if (!res) {
      return {
        ok: false,
        error: "Agent 未返回结果",
        toolHistory: toolHistory,
        steps: totalSteps,
        rounds: rounds,
        perRound: perRound,
        stoppedReason: "error",
      };
    }

    // 兜底：只要 data 缺失且 content 非空，均尝试提取 JSON
    if (!res.data && res.content) {
      const extracted = tryExtractJsonObj(res.content);
      if (extracted) res = Object.assign({}, res, { ok: true, data: extracted });
    }

    rounds = round;
    lastRes = res;
    const roundSteps = Number(res.steps) || 0;
    totalSteps += roundSteps;
    if (Array.isArray(res.toolHistory)) {
      for (const h of res.toolHistory) {
        if (toolHistory.length < 400) toolHistory.push(Object.assign({ round: round }, h));
      }
    }
    const u = res.usage || {};
    usageTotal.promptTokens += Number(u.promptTokens) || 0;
    usageTotal.completionTokens += Number(u.completionTokens) || 0;
    usageTotal.totalTokens += Number(u.totalTokens) || 0;
    if (res.data && typeof res.data === "object") finalData = res.data;
    if (res.content) {
      finalContent = String(res.content);
      prevSummary = previewText(res.content, 1500);
    }
    if (res.reasoning) finalReasoning = String(res.reasoning);
    lastStopped = String(res.stoppedReason || "");

    if (lastStopped === "cancelled" || run.cancelled()) {
      lastStopped = "cancelled";
      break;
    }
    if (res.ok && lastStopped === "completed") break;

    // max_steps / token_budget 等「轮内用尽」：检查本轮是否有实质进展，防止空转死循环
    const budgetStop = lastStopped === "max_steps" || lastStopped === "token_budget";
    if (!budgetStop) {
      return {
        ok: false,
        error: String(res.error || "Agent 返回失败" + (lastStopped ? "（" + lastStopped + "）" : "")),
        data: finalData,
        content: finalContent,
        reasoning: finalReasoning,
        toolHistory: toolHistory,
        steps: totalSteps,
        rounds: rounds,
        perRound: perRound,
        usage: usageTotal,
        model: String(res.model || cfg.ai_model || ""),
        stoppedReason: lastStopped || "error",
      };
    }

    const apiNow = countEndpoints(db, jobId);
    const assetsNow = countAssets(db, jobId);
    const probedNow = state.probed;
    const toolsCalled = Array.isArray(res.toolHistory) && res.toolHistory.length > 0;
    const materialProgress = apiNow > prevApi || assetsNow > prevAssets || probedNow > prevProbed;
    prevApi = apiNow;
    prevAssets = assetsNow;
    prevProbed = probedNow;

    if (roundSteps === 0 || !toolsCalled) {
      lastStopped = "no_progress";
      run.log("第 " + round + " 轮无有效工具调用，自动收敛结束");
      break;
    }
    if (materialProgress) {
      stagnantRounds = 0;
    } else {
      stagnantRounds++;
      if (stagnantRounds >= MAX_STAGNANT_ROUNDS) {
        lastStopped = "no_progress";
        run.log("连续 " + stagnantRounds + " 轮无新增 API / 资产 / 验活产出，自动收敛结束");
        break;
      }
    }
    if (round >= effectiveMaxRounds) {
      lastStopped = "max_rounds";
      break;
    }
    touchRun({
      round: round + 1,
      label: "第 " + round + " 轮结束（" + String(res.stoppedReason || "") + "），续跑第 " + (round + 1) + " 轮",
      running: true,
    });
    run.log("⏭ 第 " + round + " 轮结束（停止原因 " + String(res.stoppedReason || "") + "）→ 续跑第 " + (round + 1) + " 轮");
    paint(true);
    try {
      await floatsuite.sleep(40);
    } catch (e) {}
  }

  if (run.cancelled()) lastStopped = "cancelled";
  let stopped = lastStopped || "completed";
  if (stopped === "max_steps" || stopped === "token_budget") {
    stopped = round >= effectiveMaxRounds ? "max_rounds" : "no_progress";
  }

  const finalApis = countEndpoints(db, jobId);
  const gracefulStop = stopped === "max_rounds" || stopped === "no_progress";
  const ok = !!(lastRes && (lastRes.ok || finalData || (gracefulStop && (finalApis > 0 || rounds > 0))));
  let resolvedData = finalData || (lastRes && lastRes.data) || null;
  if (ok && !resolvedData) {
    resolvedData = {
      summary:
        prevSummary.slice(0, 120) ||
        (stopped === "max_rounds"
          ? "已达轮数上限（" + rounds + " 轮），共增量保存 " + finalApis + " 个 API 端点。"
          : "Agent 已收敛（" + rounds + " 轮），共增量保存 " + finalApis + " 个 API 端点。"),
      endpointsFound: finalApis,
      notes: [],
    };
  }
  let lastError = !ok && lastRes && lastRes.error ? String(lastRes.error) : "";
  if (!ok && !lastError) lastError = "未产出最终结论（停止原因 " + stopped + "）";
  return {
    ok: ok,
    data: resolvedData,
    content: finalContent,
    reasoning: finalReasoning,
    steps: totalSteps,
    rounds: rounds,
    perRound: perRound,
    toolHistory: toolHistory,
    usage: usageTotal,
    model: String((lastRes && lastRes.model) || cfg.ai_model || ""),
    stoppedReason: stopped,
    error: lastError || null,
  };
}
