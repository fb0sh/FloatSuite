// lib/ai-review.js —— AI 研判（SDK v2.9 `floatsuite.ai.json`）
// 借用用户「设置 → AI」的全局模型与思考强度（不存 Key、不覆盖 Endpoint）：
//   · 一个应用可能已识别出多个技术（Shiro / Struts2 / CMS…）与漏洞，AI 研判把这些证据
//     浓缩成一段结论：risk（有风险）/ watch（需关注）/ clean（暂未见风险）。
//   · 结果按 app_id 落 ai_reviews 表（覆盖式），配置落 ai.json（model / reasoning）。

const AI_CFG_FILE = "ai.json";

export const VERDICT_META = {
  risk: { label: "有风险", tone: "danger" },
  watch: { label: "需关注", tone: "warning" },
  clean: { label: "暂未见风险", tone: "success" },
};

export function verdictMeta(v) {
  return VERDICT_META[String(v || "").toLowerCase()] || { label: "未研判", tone: "neutral" };
}

const REVIEW_SCHEMA = {
  type: "object",
  properties: {
    verdict: {
      type: "string",
      enum: ["risk", "watch", "clean"],
      description: "risk=存在可被利用的实质风险；watch=需人工关注（低置信/版本不明）；clean=暂未发现可利用风险",
    },
    risk: { type: "string", description: "一句话结论（30~80 字），点明最值得注意的那一点" },
    reason: { type: "string", description: "判定依据：引用指纹 / 证据 / 漏洞条目" },
    fix: { type: "string", description: "处置建议（可选，简短可执行）" },
  },
  required: ["verdict", "risk", "reason"],
};

const SYSTEM_PROMPT =
  "你是 Web 资产与框架安全研判专家。输入是某个站点/应用被动与主动识别后的结果：" +
  "已确认的技术指纹（含置信度与证据摘要）、已命中的漏洞条目（PoC 结果）与请求参数。" +
  "请基于这些证据给出研判：\n" +
  "- 证据显示已命中高危漏洞，或确认存在可被利用的组件缺陷 → risk；\n" +
  "- 仅有低置信/疑似指纹、版本不明或低危项 → watch；\n" +
  "- 只有常规框架、没有任何可疑证据 → clean。\n" +
  "只依据给定证据，不要凭空推断未出现的信息。中文输出，控制在必要长度内。";

export function aiReady() {
  try {
    return !!(
      floatsuite.ai &&
      typeof floatsuite.ai.isConfigured === "function" &&
      typeof floatsuite.ai.json === "function" &&
      floatsuite.ai.isConfigured()
    );
  } catch (e) {
    return false;
  }
}

export function readAiConfig() {
  let raw = null;
  try {
    raw = floatsuite.data.readJson(AI_CFG_FILE, null);
  } catch (e) {}
  const src = raw && typeof raw === "object" ? raw : {};
  return { model: String(src.model || ""), reasoning: String(src.reasoning || "") };
}

export function writeAiConfig(patch) {
  const cur = readAiConfig();
  const p = patch && typeof patch === "object" ? patch : {};
  const next = { model: p.model !== undefined ? String(p.model || "") : cur.model, reasoning: p.reasoning !== undefined ? String(p.reasoning || "") : cur.reasoning };
  try {
    floatsuite.data.writeJson(AI_CFG_FILE, next, { pretty: true });
  } catch (e) {}
  return next;
}

function evSummary(e) {
  if (!e) return "";
  if (typeof e === "string") return e.slice(0, 120);
  const src = String(e.source || "").toLowerCase();
  const tag = src === "browser" ? "渲染" : src === "active" ? "主动" : src === "passive" ? "被动" : src;
  const detail = String(e.detail || e.ruleId || "").slice(0, 120);
  return (tag ? "[" + tag + "] " : "") + detail;
}

function fpLines(fps) {
  const list = Array.isArray(fps) ? fps : [];
  if (!list.length) return "（暂无指纹）";
  return list
    .map(function (f) {
      const ev = Array.isArray(f.evidence) ? f.evidence.slice(0, 3).map(evSummary).filter(Boolean).join(" | ") : "";
      return "- " + (f.techName || f.techId) + "（状态 " + (f.status || "") + "，置信 " + (Number(f.confidence) || 0) + "）" + (ev ? "：" + String(ev).slice(0, 260) : "");
    })
    .join("\n");
}

export function buildPrompt(app, fps, findings, params) {
  const parts = [
    "应用：" + String(app.base || "") + String(app.prefix || ""),
    "请求数：" + Number(app.requests || 0) + " · 状态：" + String(app.state || "unknown") + (app.hasJava ? " · Java 栈" : ""),
    "已识别指纹：\n" + fpLines(fps),
  ];
  const fd = Array.isArray(findings) ? findings : [];
  if (fd.length) {
    parts.push(
      "已命中漏洞：\n" +
        fd
          .slice(0, 6)
          .map(function (f) {
            return "- [" + String(f.severity || "") + "] " + String(f.title || "") + (f.detail ? "：" + String(f.detail).slice(0, 180) : "");
          })
          .join("\n")
    );
  } else {
    parts.push("已命中漏洞：（无）");
  }
  const pn = Array.isArray(params) ? params.map(String).slice(0, 20) : [];
  if (pn.length) parts.push("已见参数名：" + pn.join(", "));
  return parts.join("\n\n");
}

// 单应用 AI 研判：ai.json（JSON 模式 + 自动自修复重试）
export async function reviewApp(app, fps, findings, params, cfg) {
  if (!app) return { ok: false, error: "应用不存在" };
  if (!aiReady()) return { ok: false, error: "AI 未配置（设置 → AI）" };
  const opts = {
    system: SYSTEM_PROMPT,
    prompt: buildPrompt(app, fps, findings, params),
    schema: REVIEW_SCHEMA,
    schemaName: "fp_ai_review",
    timeoutMs: 120000,
    throwOnError: false,
  };
  const c = cfg && typeof cfg === "object" ? cfg : readAiConfig();
  if (c.model) opts.model = c.model;
  if (c.reasoning) opts.reasoning = c.reasoning;
  let res = null;
  try {
    res = await floatsuite.ai.json(opts);
  } catch (e) {
    return { ok: false, error: String((e && e.message) || e).slice(0, 200) };
  }
  if (!res || !res.ok || !res.data || typeof res.data !== "object") {
    return { ok: false, error: String((res && res.error) || "AI 返回为空").slice(0, 200) };
  }
  const d = res.data;
  const v = String(d.verdict || "").toLowerCase();
  return {
    ok: true,
    review: {
      appId: String(app.appId || ""),
      verdict: v === "risk" || v === "watch" || v === "clean" ? v : "watch",
      risk: String(d.risk || "").slice(0, 400),
      reason: String(d.reason || "").slice(0, 4000),
      fix: String(d.fix || "").slice(0, 2000),
      model: String(res.model || "").slice(0, 120),
      createdAt: Date.now(),
    },
  };
}
