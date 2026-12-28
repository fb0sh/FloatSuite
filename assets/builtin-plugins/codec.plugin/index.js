// plugin: codec.plugin
// 主要能力：在支持文本选区的 FloatSuite 右键位置注册「编码 / 解码」菜单。
// - Repeater / Proxy 编辑区 / 代码编辑器：原地替换选中的文本（可 ⌘Z / Ctrl+Z 撤销）
// - History 详情 / Repeater 响应等只读区域：复制编解码结果到剪贴板

import { CODECS, runCodec } from "./lib/codec.js";

/** 支持原位替换选区的 target（与宿主 replaceSelection 能力一致） */
const REPLACE_TARGETS = new Set([
  "repeater",
  "proxy.request",
  "proxy.response",
  "editor",
]);

const MODE_VERB = {
  encode: "编码",
  decode: "解码",
};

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

  const verb = MODE_VERB[result.mode] || "处理";
  const target = ctx && ctx.target;

  if (REPLACE_TARGETS.has(target)) {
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

function readState(ctx) {
  const values = (ctx && ctx.values) || {};
  const mode = values.codec_mode === "decode" ? "decode" : "encode";
  const key = CODECS.some((codec) => codec.key === values.codec_type)
    ? values.codec_type
    : "base64";
  return {
    mode,
    key,
    input: typeof values.codec_input === "string" ? values.codec_input : "",
    output: typeof values.codec_output === "string" ? values.codec_output : "",
    error: typeof values.codec_error === "string" ? values.codec_error : "",
  };
}

function codecLabel(key) {
  const codec = CODECS.find((item) => item.key === key);
  return codec ? codec.label : key;
}

function computePageCodec(state) {
  const result = runCodec(`${state.mode}_${state.key}`, state.input);
  return {
    output: result.output,
    error: "",
    label: `${result.label}`,
  };
}

export function onEvent(eventId, _payload, ctx) {
  const state = readState(ctx);

  if (eventId === "codec_convert" || eventId === "codec_options_changed") {
    if (!state.input) {
      const emptyResult = { setValues: { codec_output: "", codec_error: "" } };
      if (eventId === "codec_convert") {
        return { ...emptyResult, notify: "请输入要处理的文本" };
      }
      return emptyResult;
    }

    try {
      const result = computePageCodec(state);
      return {
        setValues: { codec_output: result.output, codec_error: "" },
        ...(eventId === "codec_convert" ? { notify: `${result.label}完成` } : {}),
      };
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      return {
        setValues: { codec_output: "", codec_error: message },
        ...(eventId === "codec_convert" ? { notify: `${codecLabel(state.key)} 失败：${message}` } : {}),
      };
    }
  }

  if (eventId === "codec_copy") {
    if (!state.output) return { notify: "暂无可复制的输出结果" };
    return { copy: state.output, notify: "已复制输出结果" };
  }

  if (eventId === "codec_swap") {
    if (!state.output) return { notify: "暂无可填入的输出结果" };
    return {
      setValues: { codec_input: state.output, codec_output: "", codec_error: "" },
      notify: "已将结果填入输入",
    };
  }

  if (eventId === "codec_clear") {
    return {
      setValues: { codec_input: "", codec_output: "", codec_error: "" },
      notify: "已清空",
    };
  }
}

export function render(ctx) {
  const ui = floatsuite.ui;
  const state = readState(ctx);
  const codecOptions = CODECS.map((codec) => ({
    value: codec.key,
    label: codec.label,
  }));
  const activeLabel = `${codecLabel(state.key)} ${state.mode === "encode" ? "编码" : "解码"}`;
  const charCount = (text) => Array.from(text).length;

  const inputSubtitle = state.input
    ? `共 ${charCount(state.input)} 字符`
    : state.mode === "encode"
      ? "输入待编码的文本"
      : "粘贴待解码的文本";
  const outputSubtitle = state.error
    ? "处理失败"
    : state.output
      ? `${activeLabel} · 共 ${charCount(state.output)} 字符`
      : "结果会显示在这里";

  const referenceRows = CODECS.map((codec) => ({
    id: codec.key,
    cells: {
      codec: codec.label,
      encode: `文本 → ${codec.label}`,
      decode: `${codec.label} → 文本`,
      summary: codec.summary,
    },
  }));

  const outputPreview = state.error
    ? [ui.alert(state.error, { title: "处理失败", tone: "danger" })]
    : state.output
      ? [ui.code(state.output, { title: activeLabel, lang: "text", copyable: false })]
      : [ui.empty("等待转换", "输入文本后点击「转换」，或切换编码类型自动计算")];

  return ui.page({
    title: "Codec 编解码",
    subtitle: "页面快捷编解码 · 选中文本后右键同样可用",
    layout: "centered",
    body: [
      ui.box(
        [
          ui.col(
            [
              ui.text("模式", { muted: true }),
              ui.segmented(
                "codec_mode",
                [
                  { value: "encode", label: "编码" },
                  { value: "decode", label: "解码" },
                ],
                { value: state.mode, event: "codec_options_changed" },
              ),
            ],
            { gap: 4 },
          ),
          ui.col(
            [
              ui.text("编码类型", { muted: true }),
              ui.select("codec_type", codecOptions, {
                value: state.key,
                event: "codec_options_changed",
              }),
            ],
            { gap: 4 },
          ),
          ui.col(
            [
              ui.text("当前动作", { muted: true }),
              ui.badge(activeLabel, "accent"),
            ],
            { gap: 4 },
          ),
        ],
        { direction: "row", gap: 14, padding: 10, bordered: true, surface: true },
      ),
      ui.grid(
        2,
        [
          ui.card(
            "输入",
            [
              ui.input("codec_input", {
                value: state.input,
                placeholder: state.mode === "encode" ? "输入要编码的文本…" : "粘贴要解码的文本…",
                multiline: 9,
                mono: true,
              }),
              ui.row(
                [
                  ui.button("codec_convert", "转换", { variant: "primary" }),
                  ui.button("codec_clear", "清空", { variant: "ghost" }),
                ],
                { gap: 8 },
              ),
            ],
            { subtitle: inputSubtitle },
          ),
          ui.card(
            "输出",
            [
              ui.box(outputPreview, { minHeight: 170 }),
              ui.row(
                [
                  ui.button("codec_copy", "复制结果", { variant: "outline", disabled: !state.output }),
                  ui.button("codec_swap", "结果填入输入", { variant: "ghost", disabled: !state.output }),
                ],
                { gap: 8 },
              ),
            ],
            { subtitle: outputSubtitle },
          ),
        ],
        { gap: 12 },
      ),
      ui.collapse(
        "codec_reference",
        "支持的编码",
        [
          ui.table(
            [
              { key: "codec", title: "编码类型", width: 140, mono: true },
              { key: "encode", title: "编码", width: 200 },
              { key: "decode", title: "解码", width: 200 },
              { key: "summary", title: "说明" },
            ],
            referenceRows,
            { id: "codec_table", emptyText: "暂无编码类型", maxHeight: 320 },
          ),
        ],
        { subtitle: "8 种常见编码的编码 / 解码说明", defaultOpen: false },
      ),
      ui.text(
        "提示：在 Repeater、Proxy 编辑区、History 详情或代码编辑器中选中文本后右键，可直接原地替换或复制结果。",
        { muted: true },
      ),
    ],
  });
}
