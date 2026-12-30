// lib/ai-review.js —— AI 复核（SDK v2.9 `floatsuite.ai.json`）
// 借用用户「设置 → AI」的全局模型配置（不存 Key、不覆盖 baseUrl）：
//   · 每条发现构造精简证据包（标题 / 等级 / 检测项 / 目标 / 证据 / 原始报文头），
//     JSON 模式取回 { verdict, risk, reason, fix }，落 ai_reviews 表（按 finding_id 覆盖）。
//   · 判词三档：confirmed（确认漏洞）/ false_positive（疑似误报）/ uncertain（需人工复核）。

const REVIEW_SCHEMA = {
  type: "object",
  properties: {
    verdict: {
      type: "string",
      enum: ["confirmed", "false_positive", "uncertain"],
      description: "confirmed=证据充分可确认；false_positive=大概率误报；uncertain=需人工复核",
    },
    risk: { type: "string", description: "一句话说明风险与影响面（30~80 字）" },
    reason: { type: "string", description: "判定依据：引用证据中的关键片段，说明确认或误报的原因" },
    fix: { type: "string", description: "修复建议（可选，简短可执行）" },
  },
  required: ["verdict", "risk", "reason"],
};

const SYSTEM_PROMPT =
  "你是 Web 安全漏洞复核专家。你会收到一条「插件主动检测」的候选发现（含检测项、目标、证据与原始请求报文）。" +
  "请基于证据判断它是否为真实可利用的漏洞：\n" +
  "- 只有证据直接支撑漏洞成立（回显 / 回连 / 差分确证）才判 confirmed；\n" +
  "- 页面正常内容误触发正则、WAF 拦截页、通用 200 错误页等一律判 false_positive；\n" +
  "- 证据不足或被截断、无法下结论时判 uncertain。\n" +
  "中文输出，结论克制，不要凭空放大风险。";

export const VERDICT_META = {
  confirmed: { label: "确认", tone: "danger" },
  false_positive: { label: "误报", tone: "neutral" },
  uncertain: { label: "待复核", tone: "warning" },
};

export function verdictMeta(v) {
  return VERDICT_META[String(v || "").toLowerCase()] || { label: "未复核", tone: "neutral" };
}

function normVerdict(v) {
  const s = String(v || "").trim().toLowerCase();
  if (s === "confirmed" || s === "confirm" || s === "true" || s === "确认") return "confirmed";
  if (s === "false_positive" || s === "false-positive" || s === "fp" || s === "误报") return "false_positive";
  return "uncertain";
}

export function aiReady() {
  try {
    return !!(floatsuite.ai && typeof floatsuite.ai.isConfigured === "function" && floatsuite.ai.isConfigured());
  } catch (e) {
    return false;
  }
}

export function aiModelOptions() {
  const fallback = [{ value: "", label: "跟随全局默认" }];
  try {
    if (!floatsuite.ai || typeof floatsuite.ai.modelOptions !== "function") return fallback;
    const opts = floatsuite.ai.modelOptions();
    return Array.isArray(opts) && opts.length ? opts : fallback;
  } catch (e) {
    return fallback;
  }
}

export function aiReasoningOptions(modelId) {
  const fallback = [{ value: "", label: "跟随全局默认" }];
  try {
    if (!floatsuite.ai || typeof floatsuite.ai.reasoningOptions !== "function") return fallback;
    const opts = modelId ? floatsuite.ai.reasoningOptions(modelId) : floatsuite.ai.reasoningOptions();
    return Array.isArray(opts) && opts.length ? opts : fallback;
  } catch (e) {
    return fallback;
  }
}

// 精简证据包：只送复核真正需要的信息，避免长报文挤爆上下文
function evidenceBundle(f, rawRequest) {
  const parts = [
    "检测项：" + (f.detectorName || f.detector || ""),
    "标题：" + (f.title || ""),
    "插件判定等级：" + (f.severity || "") + "（置信度 " + (f.confidence || "") + "）",
    "目标：" + (f.method || "GET") + " " + (f.url || ""),
  ];
  if (f.detail) parts.push("检测说明：" + String(f.detail).slice(0, 900));
  if (f.evidence) parts.push("证据片段：\n" + String(f.evidence).slice(0, 1200));
  if (rawRequest) parts.push("原始请求报文（截断）：\n" + String(rawRequest).slice(0, 1200));
  return parts.join("\n\n");
}

function parseReviewPayload(res) {
  if (res && res.data && typeof res.data === "object" && !Array.isArray(res.data)) {
    return res.data;
  }
  if (res && res.raw && floatsuite.ai && typeof floatsuite.ai.extractJson === "function") {
    try {
      const ex = floatsuite.ai.extractJson(String(res.raw));
      if (ex && ex.ok && ex.data && typeof ex.data === "object" && !Array.isArray(ex.data)) {
        return ex.data;
      }
    } catch (e) {}
  }
  return null;
}

// 单条发现的 AI 复核：调用 ai.json（内置 JSON 模式 + 自修复重试）
export async function reviewOne(f, cfg, rawRequest) {
  if (!f) return { ok: false, error: "发现记录不存在" };
  if (!aiReady()) return { ok: false, error: "AI 未配置（设置 → AI）" };
  if (!floatsuite.ai || typeof floatsuite.ai.json !== "function") {
    return { ok: false, error: "当前宿主不支持 floatsuite.ai.json" };
  }
  const opts = {
    system: SYSTEM_PROMPT,
    prompt: evidenceBundle(f, rawRequest),
    schema: REVIEW_SCHEMA,
    schemaName: "vuln_review",
    timeoutMs: 120000,
    throwOnError: false,
  };
  if (cfg && cfg.aiModel) opts.model = cfg.aiModel;
  if (cfg && cfg.aiReasoning) opts.reasoning = cfg.aiReasoning;
  let res = null;
  try {
    res = await floatsuite.ai.json(opts);
  } catch (e) {
    return { ok: false, error: String((e && e.message) || e).slice(0, 200) };
  }
  if (!res || !res.ok) {
    return { ok: false, error: String((res && res.error) || "AI 调用失败").slice(0, 200) };
  }
  const d = parseReviewPayload(res);
  if (!d) {
    return { ok: false, error: String((res && res.error) || "AI 返回内容不是有效 JSON 对象").slice(0, 200) };
  }
  return {
    ok: true,
    review: {
      findingId: Number(f.id) || 0,
      verdict: normVerdict(d.verdict),
      risk: String(d.risk || "").trim().slice(0, 400),
      reason: String(d.reason || "").trim().slice(0, 4000),
      fix: String(d.fix || "").trim().slice(0, 2000),
      model: String(res.model || "").trim().slice(0, 120),
      createdAt: Date.now(),
    },
  };
}
