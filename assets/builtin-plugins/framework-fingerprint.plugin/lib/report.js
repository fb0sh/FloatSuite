// lib/report.js —— 识别结果导出到工作区（SDK v2.9 `floatsuite.workspace.*`）
// 写 Markdown + JSON 两份报告到 .floatsuite/reports/framework-fingerprint/，失败回落工作区根 reports/。

import { listFindings } from "./store.js";
import { verdictMeta } from "./ai-review.js";

const REPORT_DIRS = [".floatsuite/reports/framework-fingerprint", "reports/framework-fingerprint"];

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
    d.getFullYear() + pad2(d.getMonth() + 1) + pad2(d.getDate()) + "-" + pad2(d.getHours()) + pad2(d.getMinutes()) + pad2(d.getSeconds())
  );
}

function esc(s) {
  return String(s === null || s === undefined ? "" : s)
    .replace(/\|/g, "\\|")
    .replace(/\r?\n/g, " ");
}

// 证据条目 → 单行文本（指纹证据是对象 { ruleId, detail, confidence, source, at }，兼容旧字符串形态）
function evText(e) {
  if (!e) return "";
  if (typeof e === "string") return e;
  const src = String(e.source || "").toLowerCase();
  const tag = src === "browser" ? "渲染" : src === "active" ? "主动" : src === "passive" ? "被动" : src;
  const detail = String(e.detail || e.ruleId || "").slice(0, 120);
  return (tag ? "[" + tag + "] " : "") + detail;
}

// apps：应用数组；fpsByApp：{ [appId]: fps[] }；reviews：{ [appId]: review }
export function exportReport(apps, fpsByApp, reviews) {
  if (!floatsuite.workspace || typeof floatsuite.workspace.writeText !== "function") {
    return { ok: false, error: "当前环境不支持工作区写入（floatsuite.workspace）" };
  }
  try {
    if (typeof floatsuite.workspace.root === "function" && !floatsuite.workspace.root()) {
      return { ok: false, error: "当前未打开工作区，无法写入报告文件" };
    }
  } catch (e) {}
  const list = Array.isArray(apps) ? apps : [];
  const now = Date.now();
  const lines = [];
  let findingCount = 0;

  lines.push("# 框架指纹识别报告");
  lines.push("");
  lines.push("- 生成时间：" + new Date(now).toLocaleString());
  lines.push("- 应用总数：**" + list.length + "**");
  lines.push("");

  const jsonApps = [];

  for (const app of list) {
    const appId = String(app.appId || "");
    const fps = (fpsByApp && fpsByApp[appId]) || [];
    const findings = listFindings(appId, 20);
    findingCount += findings.length;
    const rev = (reviews && reviews[appId]) || null;
    const label = String(app.base || "") + String(app.prefix || "");

    lines.push("## " + label);
    lines.push("");
    lines.push("- 状态：" + String(app.state || "unknown") + " · 请求数 " + Number(app.requests || 0) + (app.hasJava ? " · Java 栈" : ""));
    lines.push("");

    if (fps.length) {
      lines.push("| 技术 | 状态 | 置信度 | 证据摘要 |");
      lines.push("| --- | --- | --- | --- |");
      for (const f of fps) {
        const ev = Array.isArray(f.evidence) ? f.evidence.slice(0, 2).map(evText).join(" / ") : "";
        lines.push(
          "| " +
            esc(f.techName || f.techId) +
            " | " +
            esc(f.status) +
            " | " +
            (Number(f.confidence) || 0) +
            " | " +
            esc(String(ev).slice(0, 200)) +
            " |"
        );
      }
      lines.push("");
    } else {
      lines.push("_暂无指纹_");
      lines.push("");
    }

    if (findings.length) {
      lines.push("**命中漏洞**");
      lines.push("");
      for (const f of findings) {
        lines.push("- [" + esc(f.severity) + "] " + esc(f.title) + (f.detail ? " — " + esc(String(f.detail).slice(0, 200)) : ""));
      }
      lines.push("");
    }

    if (rev) {
      const vm = verdictMeta(rev.verdict);
      lines.push("**AI 研判**（" + vm.label + " · " + (rev.model || "—") + "）");
      lines.push("");
      if (rev.risk) lines.push("- 结论：" + esc(rev.risk));
      if (rev.reason) lines.push("- 依据：" + esc(rev.reason));
      if (rev.fix) lines.push("- 建议：" + esc(rev.fix));
      lines.push("");
    }

    jsonApps.push({
      appId: appId,
      base: app.base,
      prefix: app.prefix || "",
      host: app.host,
      port: Number(app.port || 0),
      scheme: app.scheme,
      state: app.state,
      requests: Number(app.requests || 0),
      hasJava: !!app.hasJava,
      fingerprints: fps.map(function (f) {
        return {
          techId: f.techId,
          techName: f.techName,
          status: f.status,
          confidence: Number(f.confidence || 0),
          evidence: Array.isArray(f.evidence)
            ? f.evidence.slice(0, 6).map(function (e) {
                if (!e) return null;
                if (typeof e === "string") return { detail: e, source: "passive" };
                return {
                  ruleId: e.ruleId || "",
                  detail: e.detail || "",
                  confidence: Number(e.confidence) || 0,
                  source: e.source || "passive",
                  at: Number(e.at) || 0,
                };
              })
            : [],
        };
      }),
      findings: findings.map(function (f) {
        return { pocId: f.pocId, title: f.title, severity: f.severity, detail: f.detail, evidence: f.evidence };
      }),
      aiReview: rev
        ? { verdict: rev.verdict, risk: rev.risk, reason: rev.reason, fix: rev.fix, model: rev.model, createdAt: rev.createdAt }
        : null,
    });
  }

  const r = {
    md: lines.join("\n"),
    json: { generatedAt: now, generatedAtText: new Date(now).toISOString(), appCount: list.length, findingCount: findingCount, apps: jsonApps },
    base: "fp-report-" + stamp(now),
  };

  let lastErr = "";
  for (const dir of REPORT_DIRS) {
    try {
      const md = floatsuite.workspace.writeText(dir + "/" + r.base + ".md", r.md, { overwrite: true, createDirs: true });
      const js = floatsuite.workspace.writeJson(dir + "/" + r.base + ".json", r.json, { pretty: true, overwrite: true, createDirs: true });
      return {
        ok: true,
        md: String((md && (md.relativePath || md.path)) || dir + "/" + r.base + ".md"),
        json: String((js && (js.relativePath || js.path)) || dir + "/" + r.base + ".json"),
        count: list.length,
        findings: findingCount,
        error: null,
      };
    } catch (e) {
      lastErr = errText(e);
    }
  }
  return { ok: false, error: lastErr || "报告写入失败" };
}
