// lib/report.js — 把任务测绘结果导出为工作区报告（floatsuite.workspace.*）
//   · Markdown 报告（人读）：任务信息 / 长跑参数快照 / 浏览器观测 / 结论与复核点 /
//     API 清单 + JS 证据 / 入口页截图 / 资产清单
//   · JSON 报告（机读）：结构化端点与资产元数据，便于二次加工或交给其他插件
//   · 入口页截图（floatsuite.data/shots/<job>.png）同步写入报告目录并在 Markdown 内嵌引用
//   · 写入路径限定在工作区内（优先 .floatsuite/reports/js-backend-mapper/，失败回落 reports/js-backend-mapper/）

import {
  countAssets,
  countEndpoints,
  endpointAuthStats,
  errText,
  listAssetMeta,
  listEndpointsFull,
  parseJsonObj,
} from "./store.js";
import { readShotBytes } from "./browser.js";

const REPORT_DIRS = [".floatsuite/reports/js-backend-mapper", "reports/js-backend-mapper"];

function safeName(s, fallback) {
  const t = String(s == null ? "" : s)
    .replace(/[\\/:*?"<>|\s]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48);
  return t || fallback || "report";
}

export function reportBaseName(job) {
  const id = safeName((job && job.id) || "", "job");
  const host = safeName((job && job.host) || "", "target");
  return id + "_" + host;
}

function mdEscape(s) {
  return String(s == null ? "" : s)
    .replace(/\|/g, "\\|")
    .replace(/\r?\n/g, " ");
}

// 防止代码片段内含 ``` 导致 Markdown 代码块闭合错乱
function pushCodeBlock(lines, content, lang) {
  const text = String(content == null ? "" : content);
  let fence = "```";
  while (text.indexOf(fence) >= 0) fence += "`";
  lines.push(fence + (lang || ""));
  lines.push(text);
  lines.push(fence);
}

function browserModeText(params) {
  const m = String((params && params.browser_mode) || "moli");
  if (m === "off") return "关闭";
  if (m === "active") return "复用已连接浏览器";
  return "Moli 无头渲染";
}

function buildMarkdown(job, eps, assets, stats, authStats, shotName) {
  const params = parseJsonObj(job.params);
  const lines = [];
  lines.push("# JS 后端资产测绘报告 · " + String(job.name || job.host || job.id));
  lines.push("");
  lines.push("- 任务 ID：`" + String(job.id) + "`");
  lines.push("- 目标 URL：" + String(job.url || ""));
  lines.push(
    "- 状态：" +
      String(job.status || "") +
      (stats.stopped
        ? "（停止原因：" +
          String(stats.stopped) +
          (stats.rounds ? " · " + Number(stats.rounds) + " 轮" : "") +
          (stats.steps ? " / " + Number(stats.steps) + " 步" : "") +
          "）"
        : "")
  );
  lines.push(
    "- 产出：API " +
      eps.length +
      " 条（需鉴权 " +
      (Number(authStats.auth) || 0) +
      " · 疑似未授权 " +
      (Number(authStats.unauth) || 0) +
      "） · 资产 " +
      assets.length +
      " 个"
  );
  lines.push(
    "- 长跑参数：每轮 " +
      (Number(params.steps_per_round) || 40) +
      " 步 · " +
      (Number(params.max_rounds) > 0 ? "最多 " + Number(params.max_rounds) + " 轮" : "轮数不限（自动续轮）") +
      " · 最大 JS " +
      (Number(params.max_js) > 0 ? String(Number(params.max_js)) : "不限") +
      " · 单 JS 上限 " +
      (Number(params.max_js_kb) > 0 ? Number(params.max_js_kb) + " KB" : "不限") +
      " · 无 token 预算" +
      (params.fetch_maps ? " · 抓 .map" : "") +
      (params.allow_probe ? " · 只读验活" : "") +
      (params.ai_model ? " · 模型 " + String(params.ai_model) : "")
  );
  lines.push(
    "- 浏览器模式：" +
      browserModeText(params) +
      (stats.rendered
        ? "（已渲染 · 网络轨迹 " +
          (Number(stats.network) || 0) +
          " 条 · 运行时观测 " +
          (Number(stats.observed) || 0) +
          " 个" +
          (stats.cookies_reused ? " · 复用登录 Cookie" : "") +
          (Number(stats.runtime_saved) > 0 ? " · 运行时快照 " + Math.round(Number(stats.runtime_saved) / 1024) + "KB" : "") +
          "）"
        : "（未渲染）")
  );
  lines.push("");
  if (shotName) {
    lines.push("## 入口页截图");
    lines.push("");
    lines.push("![入口页截图](" + shotName + ")");
    lines.push("");
  }
  if (stats.summary) {
    lines.push("## 结论");
    lines.push("");
    lines.push(String(stats.summary));
    lines.push("");
  }
  const notes = Array.isArray(stats.notes) ? stats.notes : [];
  if (notes.length) {
    lines.push("## 人工复核点");
    lines.push("");
    notes.forEach((n, i) => lines.push(i + 1 + ". " + String(n)));
    lines.push("");
  }

  lines.push("## 后端 API 清单");
  lines.push("");
  if (!eps.length) {
    lines.push("_暂无已确认的 API 端点_");
    lines.push("");
  } else {
    lines.push("| 方法 | 完整 URL | 鉴权 | 分类 | 置信度 | 调用来源 |");
    lines.push("| --- | --- | --- | --- | --- | --- |");
    for (const e of eps) {
      lines.push(
        "| " +
          mdEscape(e.method || "GET") +
          " | `" +
          mdEscape(e.full_url || "") +
          "` | " +
          mdEscape(e.auth_type || "unknown") +
          " | " +
          mdEscape(e.category || "未分类") +
          " | " +
          (Number(e.confidence) || 0) +
          " | " +
          mdEscape(e.caller_module || "—") +
          (e.source_file ? " / " + mdEscape(e.source_file) : "") +
          " |"
      );
    }
    lines.push("");
    eps.forEach((e, i) => {
      lines.push("### " + (i + 1) + ". " + String(e.method || "GET") + " " + String(e.full_url || ""));
      lines.push("");
      if (e.base_url) lines.push("- baseURL：`" + String(e.base_url) + "`");
      if (e.auth_type) lines.push("- 鉴权：" + String(e.auth_type));
      if (e.category) lines.push("- 分类：" + String(e.category));
      if (e.caller_module) {
        lines.push("- 调用来源：" + String(e.caller_module) + (e.source_file ? "（" + String(e.source_file) + "）" : ""));
      }
      if (Number(e.probe_status) > 0) {
        lines.push("- 验活：HTTP " + Number(e.probe_status) + (e.probe_detail ? " · " + String(e.probe_detail) : ""));
      }
      if (e.params) {
        lines.push("- 参数：");
        pushCodeBlock(lines, String(e.params).slice(0, 1200), "");
      }
      if (e.body_example) {
        lines.push("- 请求体样例：");
        pushCodeBlock(lines, String(e.body_example).slice(0, 1500), "json");
      }
      if (e.evidence) {
        lines.push("- JS 证据：");
        pushCodeBlock(lines, String(e.evidence).slice(0, 2000), "javascript");
      }
      lines.push("");
    });
  }

  lines.push("## 已收集 JS 资产");
  lines.push("");
  if (!assets.length) {
    lines.push("_暂无资产_");
  } else {
    lines.push("| 文件 | 类型 | 来源 | 大小 | 线索 |");
    lines.push("| --- | --- | --- | --- | --- |");
    for (const a of assets) {
      lines.push(
        "| `" +
          mdEscape(a.filename || a.url) +
          "` | " +
          mdEscape(a.kind || "") +
          " | " +
          mdEscape(a.via || "") +
          " | " +
          (Number(a.size) || 0) +
          " | " +
          (Number(a.clue_count) || 0) +
          " |"
      );
    }
  }
  lines.push("");
  return lines.join("\n");
}

function writeBoth(contents) {
  let lastErr = "";
  for (const dir of REPORT_DIRS) {
    try {
      const md = floatsuite.workspace.writeText(dir + "/" + contents.mdName, contents.md, {
        overwrite: true,
        createDirs: true,
      });
      const js = floatsuite.workspace.writeJson(dir + "/" + contents.jsonName, contents.json, {
        pretty: true,
        overwrite: true,
        createDirs: true,
      });
      let shot = null;
      if (contents.shotName && contents.shotBytes) {
        try {
          const sp = floatsuite.workspace.writeBytes(dir + "/" + contents.shotName, contents.shotBytes, {
            overwrite: true,
            createDirs: true,
          });
          shot = String((sp && (sp.relativePath || sp.path)) || "");
        } catch (e) {
          shot = null;
        }
      }
      return {
        ok: true,
        md: String((md && (md.relativePath || md.path)) || ""),
        json: String((js && (js.relativePath || js.path)) || ""),
        shot: shot || "",
        error: null,
      };
    } catch (e) {
      lastErr = errText(e);
    }
  }
  return { ok: false, md: "", json: "", shot: "", error: lastErr || "工作区报告写入失败" };
}

// 导出当前任务报告到工作区（返回工作区相对路径）
export function exportReport(db, job) {
  if (!job) return { ok: false, error: "任务不存在" };
  if (!floatsuite.workspace || typeof floatsuite.workspace.writeText !== "function") {
    return { ok: false, error: "当前环境不支持工作区文件写入" };
  }
  const jobId = String(job.id || "");
  const eps = listEndpointsFull(db, jobId, 5000);
  const assets = listAssetMeta(db, jobId, 1000);
  const stats = parseJsonObj(job.stats);
  const authStats = endpointAuthStats(db, jobId);
  const base = reportBaseName(job);
  let shotBytes = null;
  try {
    shotBytes = readShotBytes(jobId);
  } catch (e) {
    shotBytes = null;
  }
  const shotName = shotBytes ? base + ".png" : "";
  const md = buildMarkdown(job, eps, assets, stats, authStats, shotName);
  const json = {
    job: {
      id: jobId,
      name: job.name || "",
      url: job.url || "",
      host: job.host || "",
      status: job.status || "",
      source: job.source || "",
      created_at: Number(job.created_at) || 0,
      finished_at: Number(job.finished_at) || 0,
      params: parseJsonObj(job.params),
      stats: stats,
    },
    counts: {
      endpoints: eps.length,
      assets: countAssets(db, jobId),
      auth: authStats.auth,
      unauth: authStats.unauth,
    },
    endpoints: eps.map((e) => ({
      method: e.method,
      baseUrl: e.base_url,
      path: e.path,
      fullUrl: e.full_url,
      query: e.query,
      authType: e.auth_type,
      category: e.category,
      confidence: Number(e.confidence) || 0,
      callerModule: e.caller_module,
      sourceFile: e.source_file,
      params: e.params,
      bodyExample: e.body_example,
      evidence: e.evidence,
      probeStatus: Number(e.probe_status) || 0,
      probeDetail: e.probe_detail || "",
    })),
    assets: assets.map((a) => ({
      url: a.url,
      filename: a.filename,
      kind: a.kind,
      via: a.via,
      size: Number(a.size) || 0,
      clues: Number(a.clue_count) || 0,
    })),
  };
  const res = writeBoth({
    mdName: base + ".md",
    jsonName: base + ".json",
    md: md,
    json: json,
    shotName: shotName,
    shotBytes: shotBytes,
  });
  if (!res.ok) return res;
  return {
    ok: true,
    md: res.md,
    json: res.json,
    shot: res.shot || "",
    endpoints: eps.length,
    assets: assets.length,
    total: countEndpoints(db, jobId),
  };
}

// 在工作区编辑器打开已导出的报告
export function openReport(relPath) {
  try {
    if (floatsuite.workspace && typeof floatsuite.workspace.open === "function") {
      floatsuite.workspace.open(relPath);
      return true;
    }
  } catch (e) {}
  return false;
}
