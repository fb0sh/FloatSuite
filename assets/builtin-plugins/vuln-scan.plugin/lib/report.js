// lib/report.js —— 漏洞检测报告导出（SDK v2.9 `floatsuite.workspace.*`）
// 把当前库里全部（或筛选后）发现 + AI 复核结果写成工作区 Markdown + JSON 双份报告：
//   .floatsuite/reports/vuln-scan/vuln-report-<yyyyMMdd-HHmmss>.md / .json
// 写入失败自动回落到工作区根 `reports/vuln-scan/`。

import { VERDICT_META } from "./ai-review.js";

const REPORT_DIRS = [".floatsuite/reports/vuln-scan", "reports/vuln-scan"];

const SEV_LABEL = { critical: "严重", high: "高危", medium: "中危", low: "低危", info: "信息" };

function errText(e) {
  return String((e && e.message) || e || "未知错误").slice(0, 200);
}

function pad2(n) {
  const s = String(Math.max(0, Math.floor(Number(n) || 0)));
  return s.length < 2 ? "0" + s : s;
}

function stamp(ts) {
  const d = new Date(ts || Date.now());
  return (
    d.getFullYear() +
    pad2(d.getMonth() + 1) +
    pad2(d.getDate()) +
    "-" +
    pad2(d.getHours()) +
    pad2(d.getMinutes()) +
    pad2(d.getSeconds())
  );
}

function formatDateTime(ts) {
  const d = new Date(ts || Date.now());
  return (
    d.getFullYear() +
    "-" +
    pad2(d.getMonth() + 1) +
    "-" +
    pad2(d.getDate()) +
    " " +
    pad2(d.getHours()) +
    ":" +
    pad2(d.getMinutes()) +
    ":" +
    pad2(d.getSeconds())
  );
}

function mdEsc(s) {
  return String(s === null || s === undefined ? "" : s)
    .replace(/\|/g, "\\|")
    .replace(/\r?\n/g, " ")
    .trim();
}

function inlineCode(s) {
  const text = String(s === null || s === undefined ? "" : s).replace(/\r?\n/g, " ");
  if (text.indexOf("`") < 0) return "`" + text + "`";
  return "`` " + text.replace(/``/g, "` `") + " ``";
}

// 动态选择长于正文内任意反引号串的围栏，避免破坏原始证据
function fence(text) {
  const body = String(text === null || text === undefined ? "" : text);
  let maxRun = 2;
  const matches = body.match(/`+/g);
  if (matches) {
    for (let i = 0; i < matches.length; i++) {
      if (matches[i].length > maxRun) maxRun = matches[i].length;
    }
  }
  const bar = "`".repeat(maxRun + 1);
  return bar + "\n" + body + "\n" + bar;
}

function singleLine(s) {
  return String(s === null || s === undefined ? "" : s)
    .replace(/\r?\n+/g, " ")
    .trim();
}

function reviewOf(reviews, id) {
  return (reviews && reviews[String(id)]) || (reviews && reviews[id]) || null;
}

export function buildReport(findings, reviews, cfg, opts) {
  const list = Array.isArray(findings) ? findings.slice() : [];
  const o = opts && typeof opts === "object" ? opts : {};
  const now = Date.now();
  const counts = { critical: 0, high: 0, medium: 0, low: 0, info: 0 };
  const aiSummary = { reviewed: 0, confirmed: 0, uncertain: 0, false_positive: 0, unreviewed: 0 };
  const lines = [];

  for (let i = 0; i < list.length; i++) {
    const f = list[i];
    const s = String((f && f.severity) || "info");
    counts[s in counts ? s : "info"]++;
    const rv = reviewOf(reviews, f && f.id);
    if (rv) {
      aiSummary.reviewed++;
      const v = String(rv.verdict || "uncertain");
      if (v === "confirmed" || v === "false_positive" || v === "uncertain") aiSummary[v]++;
      else aiSummary.uncertain++;
    } else {
      aiSummary.unreviewed++;
    }
  }

  lines.push("# 漏洞检测报告");
  lines.push("");
  lines.push("- 生成时间：" + formatDateTime(now));
  lines.push("- 发现总数：**" + list.length + "**" + (o.scopeNote ? "（" + singleLine(o.scopeNote) + "）" : ""));
  lines.push(
    "- 授权主机：" + (cfg && cfg.allowedHosts && cfg.allowedHosts.length ? cfg.allowedHosts.join(", ") : "不限")
  );
  lines.push(
    "- 探测超时：" + Number((cfg && cfg.timeoutMs) || 6000) + " ms · 代理：" + String((cfg && cfg.proxyMode) || "direct")
  );
  lines.push("");

  lines.push("## 等级与复核统计");
  lines.push("");
  lines.push("| 维度 | 数量 |");
  lines.push("| --- | ---: |");
  for (const k of ["critical", "high", "medium", "low", "info"]) {
    lines.push("| " + SEV_LABEL[k] + " | " + counts[k] + " |");
  }
  lines.push(
    "| AI 复核 | " +
      aiSummary.reviewed +
      " / " +
      list.length +
      (aiSummary.reviewed
        ? "（确认 " +
          aiSummary.confirmed +
          " · 待复核 " +
          aiSummary.uncertain +
          " · 误报 " +
          aiSummary.false_positive +
          "）"
        : "") +
      " |"
  );
  lines.push("");

  lines.push("## 发现清单");
  lines.push("");
  if (!list.length) {
    lines.push("_暂无发现_");
  } else {
    lines.push("| # | 等级 | 标题 | 目标 | 检测项 | AI 复核 |");
    lines.push("| ---: | --- | --- | --- | --- | --- |");
    for (let i = 0; i < list.length; i++) {
      const f = list[i];
      const rv = reviewOf(reviews, f.id);
      const rm = rv ? VERDICT_META[rv.verdict] || { label: rv.verdict } : null;
      lines.push(
        "| " +
          (i + 1) +
          " | " +
          mdEsc(SEV_LABEL[f.severity] || f.severity) +
          " | " +
          mdEsc(f.title) +
          " | " +
          inlineCode(mdEsc((f.method || "GET") + " " + (f.url || ""))) +
          " | " +
          mdEsc(f.detectorName || f.detector) +
          " | " +
          mdEsc(rm ? rm.label : "—") +
          " |"
      );
    }
    lines.push("");
    for (let i = 0; i < list.length; i++) {
      const f = list[i];
      lines.push("### " + (i + 1) + ". [" + (SEV_LABEL[f.severity] || f.severity) + "] " + singleLine(f.title));
      lines.push("");
      lines.push("- 目标：" + inlineCode((f.method || "GET") + " " + (f.url || "")));
      lines.push("- 检测项：" + singleLine(f.detectorName || f.detector || "—"));
      lines.push("- 置信度：" + (f.confidence === "confirmed" ? "已确认" : "疑似"));
      if (f.createdAt) lines.push("- 发现时间：" + formatDateTime(f.createdAt));
      if (f.historyId !== null && f.historyId !== undefined) lines.push("- History ID：#" + f.historyId);
      if (f.detail) lines.push("- 说明：" + singleLine(f.detail));
      lines.push("");
      if (f.evidence) {
        lines.push("**命中证据**");
        lines.push("");
        lines.push(fence(f.evidence));
        lines.push("");
      }
      const rv = reviewOf(reviews, f.id);
      if (rv) {
        lines.push(
          "**AI 复核**（" +
            (VERDICT_META[rv.verdict] || { label: rv.verdict }).label +
            " · " +
            singleLine(rv.model || "—") +
            "）"
        );
        lines.push("");
        if (rv.risk) lines.push("- 风险：" + singleLine(rv.risk));
        if (rv.reason) lines.push("- 依据：" + singleLine(rv.reason));
        if (rv.fix) lines.push("- 修复：" + singleLine(rv.fix));
        lines.push("");
      }
    }
  }

  const json = {
    generatedAt: now,
    generatedAtText: new Date(now).toISOString(),
    scopeNote: o.scopeNote || "",
    config: {
      allowedHosts: (cfg && cfg.allowedHosts) || [],
      timeoutMs: (cfg && cfg.timeoutMs) || 6000,
      proxyMode: (cfg && cfg.proxyMode) || "direct",
    },
    counts: counts,
    aiSummary: aiSummary,
    findings: list.map(function (f) {
      const rv = reviewOf(reviews, f.id);
      return {
        id: Number(f.id) || 0,
        targetKey: f.targetKey || "",
        severity: f.severity,
        confidence: f.confidence,
        title: f.title,
        detector: f.detector,
        detectorName: f.detectorName,
        method: f.method,
        url: f.url,
        detail: f.detail,
        evidence: f.evidence,
        historyId: f.historyId === undefined ? null : f.historyId,
        createdAt: f.createdAt || 0,
        aiReview: rv
          ? {
              verdict: rv.verdict,
              risk: rv.risk,
              reason: rv.reason,
              fix: rv.fix,
              model: rv.model,
              createdAt: rv.createdAt,
            }
          : null,
      };
    }),
  };

  return { md: lines.join("\n"), json: json, base: "vuln-report-" + stamp(now) };
}

// 导出到工作区（返回相对路径）；失败时按 REPORT_DIRS 依次回落
export function exportReport(findings, reviews, cfg, opts) {
  if (
    !floatsuite.workspace ||
    typeof floatsuite.workspace.writeText !== "function" ||
    typeof floatsuite.workspace.writeJson !== "function"
  ) {
    return { ok: false, error: "当前环境不支持工作区写入（floatsuite.workspace）" };
  }
  try {
    if (typeof floatsuite.workspace.root === "function" && !floatsuite.workspace.root()) {
      return { ok: false, error: "未打开工作区，无法导出报告" };
    }
  } catch (e) {}
  const r = buildReport(findings, reviews, cfg, opts);
  let lastErr = "";
  for (let i = 0; i < REPORT_DIRS.length; i++) {
    const dir = REPORT_DIRS[i];
    const mdPath = dir + "/" + r.base + ".md";
    const jsonPath = dir + "/" + r.base + ".json";
    try {
      const md = floatsuite.workspace.writeText(mdPath, r.md, {
        overwrite: true,
        createDirs: true,
      });
      const js = floatsuite.workspace.writeJson(jsonPath, r.json, {
        pretty: true,
        overwrite: true,
        createDirs: true,
      });
      return {
        ok: true,
        md: String((md && (md.relativePath || md.path)) || mdPath),
        json: String((js && (js.relativePath || js.path)) || jsonPath),
        count: r.json.findings.length,
        error: null,
      };
    } catch (e) {
      lastErr = errText(e);
    }
  }
  return { ok: false, error: lastErr || "报告写入失败" };
}
