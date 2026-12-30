// plugin: codec.plugin
// 在支持文本选区的 FloatSuite 右键位置注册「编码 / 解码 / 哈希」菜单：
// - Repeater / Proxy 编辑区 / 代码编辑器：原地替换选中的文本（可 ⌘Z / Ctrl+Z 撤销）
// - History 详情 / Repeater 响应等只读区域（以及单向哈希 / 多行 JWT）：复制结果到剪贴板
// 页面（Winc / SDK v2.8）：
// - Tab「转换」：模式/类型工具栏 + 实时输入/输出双栏 + 自动识别逐层解码 + 独立全宽 AI 解读卡片
// - Tab「参考」：编解码与哈希能力对照表（实时示例 + 一键试用）

import {
  CODECS,
  HASHES,
  MAX_DETECT_CHARS,
  autoDecode,
  codecByKey,
  codecsForMode,
  countCodePoints,
  detectDecodeCandidates,
  runCodec,
  runHash,
  utf8ByteLength,
} from "./lib/codec.js";

/** 支持原位替换选区的 target（与宿主 replaceSelection 能力一致） */
const REPLACE_TARGETS = new Set([
  "repeater",
  "proxy.request",
  "proxy.response",
  "editor",
]);

const MODE_OPTIONS = [
  { value: "encode", label: "编码" },
  { value: "decode", label: "解码" },
  { value: "hash", label: "哈希" },
];

const MODE_VERB = { encode: "编码", decode: "解码", hash: "计算" };

/** 实时预览自动计算上限（超过时跳过击键实时计算，避免大报文输入卡顿） */
const MAX_LIVE_COMPUTE_CHARS = MAX_DETECT_CHARS;

/** 参考表示例样本文本 */
const SAMPLE_TEXT = "A&B 你";

/** 参考表 JWT 示例令牌（静态演示用） */
const SAMPLE_JWT =
  "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9." +
  "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkZsb2F0U3VpdGUiLCJyb2xlIjoiYWRtaW4iLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6MTkwMDAwMDAwMH0." +
  "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";

/* ---------------------- AI 解读（流式 + 过期任务守卫 + 取消清理） ---------------------- */

const TASK_AI = "codec_ai_explain";
const AI_CACHE_KEY = "codec:ai";
const AI_CACHE_TTL_MS = 1800000;
const AI_STALE_PENDING_MS = 310000;

let aiRunSeq = 0;

function nextAiRunId() {
  aiRunSeq += 1;
  return `${Date.now()}-${aiRunSeq}-${Math.random().toString(36).slice(2, 7)}`;
}

function aiReady() {
  try {
    return !!(
      floatsuite.ai &&
      typeof floatsuite.ai.isConfigured === "function" &&
      floatsuite.ai.isConfigured()
    );
  } catch (e) {
    return false;
  }
}

function uiRefresh() {
  try {
    if (floatsuite.ui && typeof floatsuite.ui.refresh === "function") {
      floatsuite.ui.refresh();
    }
  } catch (e) {}
}

function readAiState() {
  try {
    if (floatsuite.cache && typeof floatsuite.cache.get === "function") {
      const v = floatsuite.cache.get(AI_CACHE_KEY, null);
      if (v && typeof v === "object") return v;
    }
  } catch (e) {}
  return null;
}

function writeAiState(next) {
  try {
    if (!next) {
      if (floatsuite.cache && typeof floatsuite.cache.delete === "function") {
        floatsuite.cache.delete(AI_CACHE_KEY);
      } else if (floatsuite.cache && typeof floatsuite.cache.set === "function") {
        floatsuite.cache.set(AI_CACHE_KEY, null, 1000);
      }
      return;
    }
    if (floatsuite.cache && typeof floatsuite.cache.set === "function") {
      floatsuite.cache.set(AI_CACHE_KEY, next, AI_CACHE_TTL_MS);
    }
  } catch (e) {}
}

function isCurrentAiRun(runId) {
  if (!runId) return true;
  const cur = readAiState();
  return !!(cur && cur.runId === runId);
}

function cancelTaskSafe(taskId) {
  if (!taskId) return;
  try {
    if (floatsuite.task && typeof floatsuite.task.cancel === "function") {
      floatsuite.task.cancel(taskId);
    }
  } catch (e) {}
}

function clearAiAndCancel() {
  const prev = readAiState();
  if (prev && prev.pending && prev.taskId) {
    cancelTaskSafe(prev.taskId);
  }
  writeAiState(null);
}

/** 结合 ctx.tasks 校正缓存中的 pending 状态，防止宿主超时/取消后出现永久转圈 */
function resolveAiViewState(ctx) {
  const ai = readAiState();
  if (!ai || !(ai.pending || ai.ok || ai.error)) return null;
  if (!ai.pending) return ai;

  const tasks = Array.isArray(ctx && ctx.tasks) ? ctx.tasks : [];
  if (ai.taskId) {
    const matched = tasks.find((t) => t && t.id === ai.taskId);
    if (matched) {
      if (matched.status === "cancelled") {
        return null;
      }
      if (matched.status === "error") {
        return {
          ...ai,
          pending: false,
          ok: false,
          error: matched.error || "AI 解读任务执行失败",
        };
      }
      if (matched.status === "done" && !ai.text) {
        return {
          ...ai,
          pending: false,
          ok: false,
          error: "AI 解读已结束但未返回内容",
        };
      }
    }
  }
  if (ai.at && Date.now() - ai.at > AI_STALE_PENDING_MS) {
    return {
      ...ai,
      pending: false,
      ok: false,
      error: "AI 解读请求已超时，请重试",
    };
  }
  return ai;
}

function aiPromptFor(state, text) {
  const label = activeLabel(state);
  const lines = [
    "当前操作：" + label,
    "输入文本（最多 4000 字）：",
    String(text || "").slice(0, 4000),
  ];
  if (state.output) {
    lines.push("本工具输出（最多 4000 字）：\n" + String(state.output).slice(0, 4000));
  }
  if (state.chain) {
    lines.push("自动识别链路：" + state.chain);
  }
  return lines.join("\n\n");
}

const AI_SYSTEM =
  "你是编解码与 Web 协议解读助手。输入是用户粘贴的文本与本地工具（编码 / 解码 / 哈希 / 自动识别）的结果。" +
  "请用简洁的中文 Markdown 说明：这段文本从形式和内容看最可能是什么（编码 / JWT / 序列化数据 / 签名参数等），" +
  "解读可见字段与取值含义（如 JWT 的 header / payload 字段、时间戳、权限声明），并指出可疑点或下一步建议。" +
  "严格依据给定内容，不要编造未出现的信息；结论控制在 6 行以内。";

/* ------------------------------ 右键动作 ---------------------------- */

export function onAction(actionId, ctx) {
  const selection = ctx && typeof ctx.selection === "string" ? ctx.selection : "";
  if (!selection) {
    return { notify: "Codec：请先选中要处理的文本" };
  }

  let result;
  try {
    result = runCodec(actionId, selection);
  } catch (err) {
    const message = err && err.message ? err.message : String(err);
    return { notify: `Codec 失败：${message}` };
  }

  // 哈希（单向）与 JWT 解析（多行诊断输出）不做原地替换，统一复制到剪贴板
  const forceCopy = result.mode === "hash" || result.key === "jwt";
  const target = ctx && ctx.target;

  if (!forceCopy && REPLACE_TARGETS.has(target)) {
    return {
      replaceSelection: result.output,
      notify: `Codec：${result.label}完成，已原地替换选区（可撤销）`,
    };
  }

  return {
    copy: result.output,
    notify: `Codec：${result.label}完成，已复制到剪贴板`,
  };
}

/* ------------------------------ 状态读取 ---------------------------- */

function valuesOf(ctx, payload) {
  const values = (ctx && ctx.values) || {};
  if (payload && typeof payload === "object" && payload.id && payload.value !== undefined) {
    return { ...values, [payload.id]: payload.value };
  }
  return values;
}

function readState(ctx, payload) {
  const values = valuesOf(ctx, payload);
  const rawMode = values.codec_mode;
  const mode = rawMode === "decode" || rawMode === "hash" ? rawMode : "encode";

  let key;
  if (mode === "hash") {
    key = HASHES.some((alg) => alg.key === values.codec_hash) ? values.codec_hash : HASHES[0].key;
  } else {
    const list = codecsForMode(mode);
    key = list.some((codec) => codec.key === values.codec_type) ? values.codec_type : list[0].key;
  }

  const rawTab = values.codec_tabs !== undefined ? values.codec_tabs : values.codec_tab;
  const tab = rawTab === "reference" ? "reference" : "convert";

  return {
    mode,
    key,
    tab,
    input: typeof values.codec_input === "string" ? values.codec_input : "",
    output: typeof values.codec_output === "string" ? values.codec_output : "",
    error: typeof values.codec_error === "string" ? values.codec_error : "",
    chain: typeof values.codec_chain === "string" ? values.codec_chain : "",
  };
}

function activeLabel(state) {
  if (state.mode === "hash") {
    const alg = HASHES.find((item) => item.key === state.key);
    return `${alg ? alg.label : state.key} 哈希`;
  }
  const codec = codecByKey(state.key);
  const name = codec ? codec.label : state.key;
  return `${name} ${state.mode === "encode" ? "编码" : "解码"}`;
}

function computePageCodec(state) {
  if (state.mode === "hash") {
    const result = runHash(state.key, state.input);
    return { output: result, error: "", label: activeLabel(state) };
  }
  const result = runCodec(`${state.mode}_${state.key}`, state.input);
  return { output: result.output, error: "", label: result.label };
}

function optionSyncPatch(state) {
  const patch = { codec_mode: state.mode };
  if (state.mode === "hash") {
    patch.codec_hash = state.key;
  } else {
    patch.codec_type = state.key;
  }
  return patch;
}

/* -------------------------------- 事件 ------------------------------ */

export function onEvent(eventId, payload, ctx) {
  const state = readState(ctx, payload);

  if (eventId === "codec_tab") {
    const p = payload && typeof payload === "object" ? payload : { value: payload };
    const raw =
      p.value !== undefined
        ? p.value
        : p.key !== undefined
          ? p.key
          : p.item !== undefined
            ? p.item
            : "convert";
    const nextTab = raw === "reference" ? "reference" : "convert";
    return { setValues: { codec_tabs: nextTab, codec_tab: nextTab } };
  }

  // 输入实时变更：中短文本自动实时预览；超大文本跳过自动计算以免击键卡顿
  if (eventId === "codec_input_changed") {
    if (!state.input) {
      return {
        setValues: { codec_output: "", codec_error: "", codec_chain: "" },
      };
    }
    if (state.input.length > MAX_LIVE_COMPUTE_CHARS) {
      return {
        setValues: { codec_output: "", codec_error: "", codec_chain: "" },
      };
    }
    try {
      const result = computePageCodec(state);
      return {
        setValues: { codec_output: result.output, codec_error: "", codec_chain: "" },
      };
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      return {
        setValues: { codec_output: "", codec_error: message, codec_chain: "" },
      };
    }
  }

  // 切换模式 / 类型：同步规范化后的选项并静默重算
  if (eventId === "codec_options_changed") {
    const sync = optionSyncPatch(state);
    if (!state.input) {
      return {
        setValues: { ...sync, codec_output: "", codec_error: "", codec_chain: "" },
      };
    }
    if (state.input.length > MAX_LIVE_COMPUTE_CHARS) {
      return {
        setValues: { ...sync, codec_output: "", codec_error: "", codec_chain: "" },
      };
    }
    try {
      const result = computePageCodec(state);
      return {
        setValues: { ...sync, codec_output: result.output, codec_error: "", codec_chain: "" },
      };
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      return {
        setValues: { ...sync, codec_output: "", codec_error: message, codec_chain: "" },
      };
    }
  }

  if (eventId === "codec_convert") {
    if (!state.input) {
      return {
        setValues: { codec_output: "", codec_error: "", codec_chain: "" },
        notify: "请输入要处理的文本",
      };
    }
    try {
      const result = computePageCodec(state);
      return {
        setValues: { codec_output: result.output, codec_error: "", codec_chain: "" },
        notify: `${result.label}完成`,
      };
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      return {
        setValues: { codec_output: "", codec_error: message, codec_chain: "" },
        notify: `处理失败：${message}`,
      };
    }
  }

  // 自动识别：逐层检测 + 解码（默认最多 4 层）
  if (eventId === "codec_auto") {
    if (state.mode !== "decode") return { notify: "自动识别仅在解码模式可用" };
    if (!state.input.trim()) return { notify: "请输入要解码的文本" };
    if (state.input.length > MAX_DETECT_CHARS) {
      return { notify: `自动识别仅支持 ${MAX_DETECT_CHARS.toLocaleString()} 字符以内的文本，请手动选择编码类型` };
    }
    const result = autoDecode(state.input, 4);
    if (!result.steps.length) {
      return {
        setValues: { codec_output: "", codec_error: "", codec_chain: "" },
        notify: "未识别出可解码的格式",
      };
    }
    return {
      setValues: {
        codec_output: result.output,
        codec_error: "",
        codec_chain: result.steps.join(" → "),
      },
      notify: `自动识别：${result.steps.join(" → ")}`,
    };
  }

  // 采用建议的编码类型并解码
  if (eventId === "codec_use_suggest") {
    const candidates = detectDecodeCandidates(state.input);
    if (!candidates.length) {
      return { notify: "没有识别出可解码的格式" };
    }
    const key = candidates[0];
    const codec = codecByKey(key);
    try {
      const result = runCodec(`decode_${key}`, state.input);
      return {
        setValues: {
          codec_mode: "decode",
          codec_type: key,
          codec_output: result.output,
          codec_error: "",
          codec_chain: "",
        },
        notify: `已按 ${codec ? codec.label : key} 解码`,
      };
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      return {
        setValues: { codec_output: "", codec_error: message, codec_chain: "" },
        notify: `解码失败：${message}`,
      };
    }
  }

  // 参考表「试用」按钮：跳转到转换页并自动填入样本与计算结果
  if (eventId === "codec_try_ref" && payload && typeof payload === "object") {
    const mode = payload.mode === "decode" || payload.mode === "hash" ? payload.mode : "encode";
    const key = String(payload.key || "");
    const sample = mode === "decode" && key === "jwt" ? SAMPLE_JWT : SAMPLE_TEXT;
    const nextState = { mode, key, input: sample };
    const valuesPatch = {
      codec_tabs: "convert",
      codec_tab: "convert",
      codec_mode: mode,
      codec_input: sample,
      codec_chain: "",
    };
    if (mode === "hash") {
      valuesPatch.codec_hash = key;
    } else {
      valuesPatch.codec_type = key;
    }
    try {
      const result = computePageCodec(nextState);
      return {
        setValues: { ...valuesPatch, codec_output: result.output, codec_error: "" },
        notify: `已载入示例 · ${result.label}`,
      };
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      return {
        setValues: { ...valuesPatch, codec_output: "", codec_error: message },
        notify: `示例计算失败：${message}`,
      };
    }
  }

  if (eventId === "codec_copy") {
    if (!state.output) return { notify: "暂无可复制的输出结果" };
    return { copy: state.output, notify: "已复制输出结果" };
  }

  if (eventId === "codec_swap") {
    if (!state.output) return { notify: "暂无可填入的输出结果" };
    if (state.mode === "hash") return { notify: "哈希结果是单向的，不能作为输入回填" };
    clearAiAndCancel();
    return {
      setValues: { codec_input: state.output, codec_output: "", codec_error: "", codec_chain: "" },
      notify: "已将结果填入输入",
    };
  }

  if (eventId === "codec_clear") {
    clearAiAndCancel();
    return {
      setValues: { codec_input: "", codec_output: "", codec_error: "", codec_chain: "" },
      notify: "已清空",
    };
  }

  if (eventId === "codec_ai") {
    if (!aiReady()) {
      return { notify: "尚未配置 AI — 请前往「设置 → AI」配置模型后再使用" };
    }
    const text = (state.output || state.input || "").trim();
    if (!text) return { notify: "请先输入文本或完成一次转换" };

    // 取消上一个仍在运行的 AI 解读任务，避免竞态
    clearAiAndCancel();
    const runId = nextAiRunId();
    const initialAi = {
      runId,
      taskId: "",
      pending: true,
      ok: false,
      text: "",
      error: "",
      model: "",
      label: activeLabel(state),
      at: Date.now(),
    };
    writeAiState(initialAi);

    try {
      const spawned = floatsuite.task.spawn(
        TASK_AI,
        {
          runId,
          mode: state.mode,
          key: state.key,
          input: String(state.input || "").slice(0, 4000),
          output: String(state.output || "").slice(0, 4000),
          chain: state.chain,
        },
        { title: "AI 解读 · " + activeLabel(state), timeoutMs: 300000 },
      );
      const taskId = spawned && spawned.id ? String(spawned.id) : "";
      if (taskId && isCurrentAiRun(runId)) {
        writeAiState({ ...initialAi, taskId });
      }
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      writeAiState({
        ...initialAi,
        pending: false,
        ok: false,
        error: `派发 AI 解读任务失败：${message}`,
      });
      uiRefresh();
      return { notify: `AI 解读派发失败：${message}` };
    }

    uiRefresh();
    return { notify: "已开始 AI 解读" };
  }

  if (eventId === "codec_ai_cancel") {
    clearAiAndCancel();
    uiRefresh();
    return { notify: "已停止 AI 解读" };
  }

  if (eventId === "codec_ai_copy") {
    const ai = readAiState();
    if (!ai || !ai.text) return { notify: "暂无可复制的 AI 解读结果" };
    return { copy: ai.text, notify: "已复制 AI 解读内容" };
  }

  if (eventId === "codec_ai_clear") {
    clearAiAndCancel();
    uiRefresh();
    return { notify: "已清除 AI 解读" };
  }
}

/* -------------------------------- 后台任务 ------------------------------ */

export async function onTask(name, payload, task) {
  if (name !== TASK_AI) return null;
  const pl = payload && typeof payload === "object" ? payload : {};
  const runId = typeof pl.runId === "string" ? pl.runId : "";
  const taskId = task && task.id ? String(task.id) : "";
  const isCancelled = () => !!(task && typeof task.isCancelled === "function" && task.isCancelled());

  const state = {
    mode: pl.mode === "decode" || pl.mode === "hash" ? pl.mode : "encode",
    key: String(pl.key || ""),
    output: String(pl.output || ""),
    chain: String(pl.chain || ""),
  };
  const label = activeLabel(state);

  if (!aiReady()) {
    const msg = "尚未配置 AI — 请前往「设置 → AI」配置模型";
    if (!runId || isCurrentAiRun(runId)) {
      writeAiState({
        runId,
        taskId,
        pending: false,
        ok: false,
        text: "",
        error: msg,
        model: "",
        label,
        at: Date.now(),
      });
      uiRefresh();
    }
    try {
      task.log(msg);
    } catch (e) {}
    return { error: "ai-not-configured" };
  }

  if (isCancelled() || (runId && !isCurrentAiRun(runId))) {
    return { cancelled: true };
  }

  let acc = "";
  let model = "";
  let lastPaint = 0;

  if (!runId || isCurrentAiRun(runId)) {
    writeAiState({
      runId,
      taskId,
      pending: true,
      ok: false,
      text: "",
      error: "",
      model: "",
      label,
      at: Date.now(),
    });
    uiRefresh();
  }

  let res = null;
  try {
    res = await floatsuite.ai.chat({
      system: AI_SYSTEM,
      prompt: aiPromptFor(state, String(pl.input || "")),
      timeoutMs: 120000,
      throwOnError: false,
      onDelta(ev) {
        if (isCancelled() || (runId && !isCurrentAiRun(runId))) return;
        if (ev && ev.model) model = String(ev.model);
        if (ev && ev.type === "content") {
          const next =
            typeof ev.content === "string" && ev.content
              ? ev.content
              : acc + String(ev.delta || "");
          if (next !== acc) {
            acc = next;
            writeAiState({
              runId,
              taskId,
              pending: true,
              ok: true,
              text: acc,
              error: "",
              model,
              label,
              at: Date.now(),
            });
            const now = Date.now();
            if (now - lastPaint >= 150) {
              lastPaint = now;
              uiRefresh();
            }
          }
        }
      },
    });
  } catch (e) {
    res = { ok: false, error: String((e && e.message) || e) };
  }

  // 任务已被用户取消或已有更新的解读任务接管：不覆盖缓存
  if (isCancelled() || (runId && !isCurrentAiRun(runId))) {
    if (isCancelled() && runId && isCurrentAiRun(runId)) {
      writeAiState(null);
      uiRefresh();
    }
    return { cancelled: true };
  }

  const finalModel = String((res && res.model) || model || "");
  const text = String((res && res.content) || acc || "").trim();

  if (res && res.ok && text) {
    writeAiState({
      runId,
      taskId,
      pending: false,
      ok: true,
      text,
      error: "",
      model: finalModel,
      label,
      at: Date.now(),
    });
    try {
      task.log(
        label +
          " · AI 解读完成" +
          (finalModel ? "（" + finalModel + "）" : "") +
          "：" +
          text.slice(0, 140),
      );
    } catch (e) {}
    uiRefresh();
    return { ok: true, chars: text.length };
  }

  const err =
    res && res.ok && !text
      ? "模型未返回解读内容"
      : String((res && res.error) || "AI 调用失败");
  writeAiState({
    runId,
    taskId,
    pending: false,
    ok: false,
    text: "",
    error: err,
    model: finalModel,
    label,
    at: Date.now(),
  });
  try {
    task.log("AI 解读失败：" + err);
  } catch (e) {}
  uiRefresh();
  return { error: err };
}

/* -------------------------------- 渲染 ------------------------------ */

function clipMiddle(text, max) {
  const str = String(text);
  if (str.length <= max) return str;
  const head = Math.max(0, Math.floor((max - 1) / 2));
  return str.slice(0, head) + "…" + str.slice(str.length - (max - 1 - head));
}

function textStatsLabel(text) {
  const chars = countCodePoints(text);
  const bytes = utf8ByteLength(text);
  return chars === bytes ? `${chars} 字符` : `${chars} 字符 · ${bytes} 字节`;
}

function outputCodeLang(state) {
  if (!state.output) return "text";
  const trimmed = state.output.trim();
  if (
    (trimmed.startsWith("{") && trimmed.endsWith("}")) ||
    (trimmed.startsWith("[") && trimmed.endsWith("]"))
  ) {
    return "json";
  }
  return "text";
}

function buildConvertPane(ui, state, ctx) {
  const label = activeLabel(state);
  const modeVerb = MODE_VERB[state.mode] || "处理";
  const aiConfigured = aiReady();
  const ai = resolveAiViewState(ctx);
  const aiPending = !!(ai && ai.pending);
  const hasAnyContent = !!(state.input || state.output || state.error || ai);

  const inputSubtitle = state.input
    ? textStatsLabel(state.input)
    : state.mode === "encode"
      ? "输入待编码的文本"
      : state.mode === "hash"
        ? "输入要计算摘要的文本"
        : "粘贴待解码的文本";

  const outputSubtitle = state.error
    ? `${label} · 处理失败`
    : state.output
      ? `${label} · ${textStatsLabel(state.output)}`
      : "结果会实时显示在这里";

  const pane = [];

  // Winc 工具栏：直接落主底色，无灰条/无冗余边框，支持窄屏自动折行
  const toolbar = [
    ui.segmented("codec_mode", MODE_OPTIONS, { value: state.mode, event: "codec_options_changed" }),
  ];

  if (state.mode === "hash") {
    toolbar.push(
      ui.select(
        "codec_hash",
        HASHES.map((alg) => ({ value: alg.key, label: alg.label })),
        { value: state.key, event: "codec_options_changed" },
      ),
    );
  } else {
    toolbar.push(
      ui.select(
        "codec_type",
        codecsForMode(state.mode).map((codec) => ({ value: codec.key, label: codec.label })),
        { value: state.key, event: "codec_options_changed" },
      ),
    );
  }

  toolbar.push(ui.spacer());

  if (state.mode === "decode") {
    toolbar.push(
      ui.button("codec_auto", "自动识别", {
        variant: "outline",
        icon: "sparkle",
        tooltip: "自动识别编码并逐层解码（最多 4 层）",
        disabled: !state.input.trim(),
      }),
    );
  }

  toolbar.push(
    ui.button("codec_convert", modeVerb, { variant: "primary", icon: "zap" }),
    ui.button("codec_ai", aiPending ? "解读中…" : "AI 解读", {
      variant: "outline",
      icon: "sparkle",
      loading: aiPending,
      tooltip: aiConfigured
        ? "让 AI 解读当前输入 / 输出（复用「设置 → AI」全局模型）"
        : "尚未配置 AI — 请前往「设置 → AI」配置模型",
      disabled: aiPending || (!state.input.trim() && !state.output.trim()),
    }),
    ui.button("codec_clear", "清空", {
      variant: "ghost",
      icon: "trash",
      iconOnly: true,
      tooltip: "清空输入、输出与 AI 解读",
      disabled: !hasAnyContent,
    }),
  );

  pane.push(ui.row(toolbar, { gap: 8, align: "center", wrap: true }));

  // 输入卡片
  const inputChildren = [
    ui.input("codec_input", {
      value: state.input,
      placeholder:
        state.mode === "encode"
          ? "输入要编码的文本…"
          : state.mode === "hash"
            ? "输入要计算摘要的文本…"
            : "粘贴要解码的文本（支持 Base64 / URL / Hex / Unicode / JWT 等）…",
      multiline: 12,
      mono: true,
      changeEvent: "codec_input_changed",
    }),
  ];

  if (state.input.length > MAX_LIVE_COMPUTE_CHARS) {
    inputChildren.push(
      ui.text(
        `文本较长（超过 ${MAX_LIVE_COMPUTE_CHARS.toLocaleString()} 字符），已暂停实时预览，请点击「${modeVerb}」手动执行。`,
        { muted: true, size: "sm" },
      ),
    );
  } else if (state.mode === "decode" && state.input.trim()) {
    const candidates = detectDecodeCandidates(state.input);
    const top = candidates.length ? candidates[0] : "";
    if (top && top !== state.key) {
      const codec = codecByKey(top);
      inputChildren.push(
        ui.row(
          [
            ui.icon("sparkle", { tone: "accent" }),
            ui.text("检测到疑似", { muted: true, size: "sm" }),
            ui.badge(codec ? codec.label : top, "info"),
            ui.button("codec_use_suggest", "按建议解码", { variant: "ghost", icon: "check" }),
          ],
          { gap: 6, align: "center", wrap: true },
        ),
      );
    }
  }

  const inputCard = ui.card("输入", inputChildren, { subtitle: inputSubtitle });

  // 输出卡片
  const outputChildren = [];

  if (state.chain) {
    const steps = state.chain
      .split("→")
      .map((step) => step.trim())
      .filter(Boolean);
    const flowItems = [ui.icon("sparkle", { tone: "accent" }), ui.text("解码链路", { muted: true, size: "sm" })];
    steps.forEach((step, idx) => {
      if (idx > 0) flowItems.push(ui.text("→", { muted: true, size: "sm" }));
      flowItems.push(ui.badge(step, "info"));
    });
    outputChildren.push(ui.flow(flowItems, { gap: 6 }));
  }

  const preview = state.error
    ? [ui.alert(state.error, { title: "处理失败", tone: "danger" })]
    : state.output
      ? [
          ui.code(state.output, {
            title: label,
            lang: outputCodeLang(state),
            copyable: true,
            maxHeight: 320,
          }),
        ]
      : [
          ui.empty(
            "等待转换",
            state.mode === "decode"
              ? "粘贴内容后自动解码，或点击「自动识别」逐层解包"
              : "输入文本即可实时查看转换结果",
          ),
        ];

  outputChildren.push(ui.box(preview, { minHeight: 196 }));
  outputChildren.push(
    ui.row(
      [
        ui.button("codec_copy", "复制结果", {
          variant: "outline",
          icon: "copy",
          disabled: !state.output,
        }),
        ui.button("codec_swap", "结果填入输入", {
          variant: "ghost",
          icon: "refresh",
          disabled: !state.output || state.mode === "hash",
        }),
      ],
      { gap: 8, wrap: true },
    ),
  );

  const outputCard = ui.card("输出", outputChildren, { subtitle: outputSubtitle });

  pane.push(ui.grid(2, [inputCard, outputCard], { gap: 12 }));

  // 独立全宽 AI 解读卡片（避免挤压在半宽输出卡片内，且零卡片嵌套）
  if (ai) {
    const aiHeader = [
      ui.icon("sparkle", { tone: "accent" }),
      ui.text("AI 解读", { bold: true }),
      ai.label ? ui.badge(ai.label, "neutral") : null,
      ai.pending
        ? ui.badge("生成中…", "info")
        : ai.ok
          ? ui.badge("完成", "success")
          : ui.badge("失败", "danger"),
      ai.model ? ui.text(ai.model, { muted: true, size: "sm", mono: true }) : null,
      ui.spacer(),
      ai.pending
        ? ui.button("codec_ai_cancel", "停止", {
            variant: "outline",
            icon: "stop",
            tooltip: "停止本次 AI 解读",
          })
        : null,
      !ai.pending && ai.text
        ? ui.button("codec_ai_copy", "复制", {
            variant: "ghost",
            icon: "copy",
            tooltip: "复制 AI 解读内容",
          })
        : null,
      ui.button("codec_ai_clear", "清除", {
        variant: "ghost",
        icon: "close",
        iconOnly: true,
        tooltip: "清除 AI 解读结果",
      }),
    ].filter(Boolean);

    const aiBody = [ui.row(aiHeader, { gap: 8, align: "center", wrap: true }), ui.divider()];
    if (ai.pending && !ai.text) {
      aiBody.push(ui.spinner("正在分析文本与编解码结果…"));
    } else if (ai.error) {
      aiBody.push(ui.alert(ai.error, { title: "AI 解读失败", tone: "warning" }));
    } else if (ai.text) {
      aiBody.push(ui.markdown(ai.text));
    }

    pane.push(ui.card(aiBody));
  }

  return pane;
}

function buildReferencePane(ui) {
  const rows = CODECS.map((codec) => {
    const support = [];
    if (typeof codec.encode === "function") support.push(ui.badge("编码", "success"));
    if (typeof codec.decode === "function") support.push(ui.badge("解码", "info"));

    let example = "—";
    if (typeof codec.encode === "function") {
      try {
        example = clipMiddle(codec.encode(SAMPLE_TEXT), 44);
      } catch (e) {
        example = "—";
      }
    } else if (codec.key === "jwt") {
      example = "eyJ… .eyJ… .sig";
    }

    const tryMode = typeof codec.encode === "function" ? "encode" : "decode";
    return {
      id: codec.key,
      cells: {
        codec: ui.text(codec.label, { mono: true }),
        support: ui.flow(support, { gap: 4 }),
        example: ui.text(example, { mono: true, truncate: true }),
        summary: codec.summary,
      },
      actions: [
        {
          id: "codec_try_ref",
          label: "试用",
          icon: "play",
          payload: { mode: tryMode, key: codec.key },
        },
      ],
    };
  });

  for (const alg of HASHES) {
    let example = "—";
    try {
      example = clipMiddle(runHash(alg.key, SAMPLE_TEXT), 44);
    } catch (e) {
      example = "—";
    }
    rows.push({
      id: `hash-${alg.key}`,
      cells: {
        codec: ui.text(alg.label, { mono: true }),
        support: ui.flow([ui.badge("哈希", "accent")], { gap: 4 }),
        example: ui.text(example, { mono: true, truncate: true }),
        summary: alg.summary,
      },
      actions: [
        {
          id: "codec_try_ref",
          label: "试用",
          icon: "play",
          payload: { mode: "hash", key: alg.key },
        },
      ],
    });
  }

  return [
    ui.table(
      [
        { key: "codec", title: "类型", width: 130, mono: true },
        { key: "support", title: "能力", width: 120 },
        { key: "example", title: `示例（「${SAMPLE_TEXT}」）`, width: 280 },
        { key: "summary", title: "说明" },
      ],
      rows,
      { id: "codec_table", compact: true, emptyText: "暂无编码类型" },
    ),
    ui.text(
      "提示：在 Repeater、Proxy 编辑区、History 详情或代码编辑器中选中文本后右键，可直接原地替换（可撤销）或复制结果。",
      { muted: true, size: "sm" },
    ),
  ];
}

export function render(ctx) {
  const ui = floatsuite.ui;
  const state = readState(ctx, null);

  return ui.page({
    // 规范：宿主顶部栏已展示插件名，页面不重复写 title
    subtitle: "选中文本右键同样可用 · 可编辑区原地替换，只读区自动复制",
    layout: "full",
    body: [
      ui.tabs(
        "codec_tabs",
        [
          {
            id: "convert",
            label: "转换",
            children: [ui.scroll(buildConvertPane(ui, state, ctx))],
          },
          {
            id: "reference",
            label: "参考",
            badge: String(CODECS.length + HASHES.length),
            children: buildReferencePane(ui),
          },
        ],
        { active: state.tab, event: "codec_tab" },
      ),
    ],
  });
}
