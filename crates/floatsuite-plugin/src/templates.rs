//! Built-in `.plugin/` directory bundle templates created on demand from the Plugins tab.

/// Template metadata, `package.json` manifest, and ready-to-run ESM source code.
#[derive(Debug, Clone, Copy)]
pub struct PluginTemplate {
    pub id: &'static str,
    pub file_name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub package_json: &'static str,
    pub source: &'static str,
}

pub const BUILTIN_TEMPLATES: &[PluginTemplate] = &[
    PluginTemplate {
        id: "api-signer",
        file_name: "api-signer.plugin",
        title: "API 自动签名助手 (页面 + onRequest + 右键)",
        description: "为匹配域名的请求自动计算 HMAC-SHA256 签名，提供在线调试页面与 Repeater 右键一键重签",
        package_json: r#"{
  "name": "api-signer",
  "version": "0.2.0",
  "private": true,
  "type": "module",
  "main": "./index.js",
  "description": "自动为匹配域名的请求注入 X-Timestamp 与 X-Sign (HMAC-SHA256)，并提供调试页面",
  "floatsuite": {
    "displayName": "API 自动签名助手",
    "priority": 100,
    "scopes": [],
    "methods": ["POST", "PUT", "PATCH"],
    "actions": [
      {
        "id": "sign_in_repeater",
        "title": "重新计算 HMAC 签名",
        "group": ["签名"],
        "order": 10,
        "targets": [
          { "target": "repeater", "title": "重新计算 HMAC 签名 (Repeater)" },
          { "target": "proxy", "title": "重新计算 HMAC 签名 (Proxy)" }
        ]
      },
      {
        "id": "copy_signature",
        "title": "复制当前请求 HMAC 签名",
        "group": ["签名"],
        "order": 20,
        "targets": ["history", "proxy", "repeater"]
      }
    ]
  }
}
"#,
        source: r#"// FloatSuite 插件示例：API 自动签名助手
// 清单声明在同目录 package.json 的 "floatsuite" 字段中（无需在 JS 中重复写 manifest）。
// 保存任意文件 (⌘S / Ctrl+S) 即可自动热重载生效。

import pkg from "./package.json";

const DEFAULT_SECRET = "replace-with-your-secret";

const STATE_FILE = "state.json";

function loadState() {
  return floatsuite.data.readJson(STATE_FILE, {
    secret: DEFAULT_SECRET,
    signedCount: 0,
    lastSign: "",
    recent: [],
  });
}

function saveState(next) {
  floatsuite.data.writeJson(STATE_FILE, next);
}

function currentSecret() {
  const st = loadState();
  if (typeof st.secret === "string" && st.secret.length > 0) return st.secret;
  return DEFAULT_SECRET;
}

function computeSign(method, target, body, ts) {
  const payload = `${method}\n${target}\n${ts}\n${body}`;
  return floatsuite.crypto.hmacSha256(currentSecret(), payload);
}

function recordSigned(method, target, sign, source) {
  const st = loadState();
  st.signedCount = (st.signedCount || 0) + 1;
  st.lastSign = sign;
  const recent = Array.isArray(st.recent) ? st.recent : [];
  recent.push({
    id: `${Date.now()}-${st.signedCount}`,
    method,
    target,
    sign,
    source,
  });
  st.recent = recent.slice(-30);
  saveState(st);
}

export function onRequest(req) {
  const ts = String(Date.now());
  const sign = computeSign(req.method, req.target, req.body, ts);
  recordSigned(req.method, req.target, sign, "Proxy");
  floatsuite.log.info(`signed ${req.method} ${req.target}`);
  return {
    headers: {
      "X-Timestamp": ts,
      "X-Sign": sign,
    },
  };
}

export function onAction(actionId, ctx) {
  if (!ctx.request) {
    return { notify: "当前上下文缺少请求报文" };
  }
  const ts = String(Date.now());
  const sign = computeSign(ctx.request.method, ctx.request.target, ctx.request.body, ts);
  recordSigned(ctx.request.method, ctx.request.target, sign, "Action");

  if (actionId === "sign_in_repeater") {
    const patch = {
      headers: {
        "X-Timestamp": ts,
        "X-Sign": sign,
      },
    };
    if (ctx.target === "proxy" || ctx.target === "proxy.request") {
      return {
        replaceProxy: patch,
        notify: `已更新拦截请求签名 X-Sign: ${sign.slice(0, 12)}...`,
      };
    }
    return {
      replaceRepeater: patch,
      notify: `已更新签名 X-Sign: ${sign.slice(0, 12)}...`,
    };
  }

  if (actionId === "copy_signature") {
    return {
      copy: sign,
      notify: "已复制 HMAC-SHA256 签名到剪贴板",
    };
  }
}

export function render(ctx) {
  const st = loadState();
  const secret = (typeof st.secret === "string" && st.secret.length > 0) ? st.secret : DEFAULT_SECRET;
  const signedCount = st.signedCount || 0;
  const lastSign = st.lastSign || "";
  const recent = Array.isArray(st.recent) ? st.recent : [];
  const testMethod = ctx.values.method || "POST";
  const testTarget = ctx.values.target || "/api/v1/orders";
  const testBody = ctx.values.body || '{"amount":100}';
  const testResult = ctx.values.result || lastSign;

  const scopes = pkg.floatsuite?.scopes || [];
  return {
    title: pkg.floatsuite?.displayName || pkg.name,
    subtitle: pkg.description || "",
    body: [
      {
        type: "grid",
        cols: 3,
        gap: 10,
        children: [
          { type: "stat", label: "累计签名次数", value: String(signedCount), tone: "accent" },
          { type: "stat", label: "最近记录", value: String(recent.length), hint: "最多保留 30 条" },
          {
            type: "stat",
            label: "代理作用域",
            value: scopes.length > 0 ? scopes.join(", ") : "仅手动/右键",
            hint: "在 package.json floatsuite.scopes 中配置",
          },
        ],
      },
      {
        type: "card",
        title: "签名密钥与在线调试",
        subtitle: "数据存储在当前工作区 .floatsuite/data/hmac-auto-signer/state.json",
        children: [
          {
            type: "input",
            id: "secret",
            label: "HMAC Secret",
            value: ctx.values.secret ?? secret,
            placeholder: "输入签名密钥...",
            mono: true,
            submitEvent: "save_secret",
          },
          {
            type: "row",
            gap: 8,
            children: [
              {
                type: "select",
                id: "method",
                label: "Method",
                value: testMethod,
                options: [
                  { value: "POST", label: "POST" },
                  { value: "PUT", label: "PUT" },
                  { value: "PATCH", label: "PATCH" },
                  { value: "GET", label: "GET" },
                ],
              },
              {
                type: "input",
                id: "target",
                label: "请求路径 (Target)",
                value: testTarget,
                placeholder: "/api/v1/orders",
                mono: true,
                submitEvent: "test_sign",
              },
            ],
          },
          {
            type: "input",
            id: "body",
            label: "请求体 (Body)",
            value: testBody,
            multiline: 3,
            mono: true,
          },
          {
            type: "row",
            gap: 8,
            children: [
              { type: "button", id: "test_sign", label: "计算测试签名", variant: "primary" },
              { type: "button", id: "save_secret", label: "保存到当前工作区", variant: "outline" },
              { type: "button", id: "copy_last", label: "复制最新签名", variant: "ghost", disabled: !testResult },
              { type: "button", id: "clear_recent", label: "清空记录", variant: "ghost", disabled: recent.length === 0 },
            ],
          },
          ...(testResult
            ? [{ type: "code", title: "签名结果", code: testResult, lang: "text", copyable: true }]
            : []),
        ],
      },
      {
        type: "card",
        title: "最近签名记录",
        children: [
          {
            type: "table",
            columns: [
              { key: "source", title: "来源", width: 72 },
              { key: "method", title: "方法", width: 64, mono: true },
              { key: "target", title: "路径", mono: true },
              { key: "sign", title: "X-Sign (前 20 位)", width: 170, mono: true },
            ],
            rows: recent
              .slice()
              .reverse()
              .map((item) => ({
                id: item.id,
                cells: {
                  source: item.source,
                  method: item.method,
                  target: item.target,
                  sign: String(item.sign || "").slice(0, 20),
                },
                action: { id: "copy_row_sign", label: "复制", payload: item.sign, variant: "ghost" },
              })),
            emptyText: "暂无签名记录；点击上方「计算测试签名」或在 Repeater 中触发右键签名",
          },
        ],
      },
    ],
  };
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "save_secret") {
    const next = (ctx.values.secret || "").trim();
    if (!next) {
      return { notify: "密钥不能为空" };
    }
    const st = loadState();
    st.secret = next;
    saveState(st);
    floatsuite.log.info("updated workspace HMAC signing secret");
    return { notify: "已保存工作区 HMAC 密钥（持久化至 data/hmac-auto-signer/state.json）" };
  }

  if (eventId === "test_sign") {
    if (ctx.values.secret && ctx.values.secret.trim()) {
      const st = loadState();
      st.secret = ctx.values.secret.trim();
      saveState(st);
    }
    const method = ctx.values.method || "POST";
    const target = ctx.values.target || "/api/v1/orders";
    const body = ctx.values.body || "";
    const ts = String(Date.now());
    const sign = computeSign(method, target, body, ts);
    recordSigned(method, target, sign, "试算");
    return {
      setValues: { result: `X-Timestamp: ${ts}\nX-Sign: ${sign}` },
      notify: `已计算签名: ${sign.slice(0, 12)}...`,
    };
  }

  if (eventId === "copy_last") {
    const last = loadState().lastSign || "";
    if (!last) return { notify: "尚无签名可复制" };
    return { copy: last, notify: "已复制最新签名" };
  }

  if (eventId === "copy_row_sign" && typeof payload === "string") {
    return { copy: payload, notify: "已复制该条 HMAC 签名" };
  }

  if (eventId === "clear_recent") {
    const st = loadState();
    st.recent = [];
    st.signedCount = 0;
    st.lastSign = "";
    saveState(st);
    return { setValues: { result: "" }, notify: "已清空签名记录" };
  }
}
"#,
    },
    PluginTemplate {
        id: "secret-scanner-decoder",
        file_name: "secret-scanner-decoder.plugin",
        title: "敏感信息被动检测 & 编解码工作台",
        description: "被动扫描响应中的疑似密钥并在插件页实时汇总，内置快捷编解码器与右键导出 Python 脚本",
        package_json: r#"{
  "name": "secret-scanner-decoder",
  "version": "0.2.0",
  "private": true,
  "type": "module",
  "main": "./index.js",
  "description": "响应被动扫描 AK/JWT 并实时汇总至插件页，内置 Base64/URL 编解码与 Python PoC 导出",
  "floatsuite": {
    "displayName": "敏感信息扫描 & 编解码工作台",
    "priority": 120,
    "scopes": [],
    "contentTypes": ["application/json", "text/", "application/javascript"],
    "maxBodyBytes": 1048576,
    "actions": [
      {
        "id": "decode_b64_to_repeater",
        "title": "Base64 解码 Body 并打开到 Repeater",
        "group": ["编解码"],
        "order": 10,
        "targets": ["history", "repeater"]
      },
      {
        "id": "decode_selection_b64",
        "title": "Base64 解码选中文本并复制",
        "group": ["编解码"],
        "order": 20,
        "requiresSelection": true,
        "targets": ["history.request", "history.response", "proxy.request", "repeater", "repeater.response", "editor"]
      },
      {
        "id": "to_python_requests",
        "title": "复制为 Python requests 脚本",
        "group": ["导出脚本"],
        "order": 30,
        "targets": ["history", "proxy", "repeater"]
      },
      {
        "id": "export_python_poc",
        "title": "保存为工作区 Python PoC 文件",
        "group": ["导出脚本"],
        "order": 40,
        "targets": ["history", "proxy", "repeater"]
      }
    ]
  }
}
"#,
        source: r#"// FloatSuite 插件示例：被动敏感信息检测 + 可视化编解码工作台
// 清单声明在同目录 package.json 的 "floatsuite" 字段中（按需将 scopes 改为 ["*"] 开启被动扫描）。
// 保存任意文件 (⌘S / Ctrl+S) 即可自动热重载生效。

import pkg from "./package.json";

export function onResponse(req, resp) {
  const body = resp.body;
  const tags = [];
  const notes = [];

  if (/AKIA[0-9A-Z]{16}/.test(body)) {
    tags.push("aws-key");
    notes.push("响应疑似包含 AWS Access Key");
  }
  if (/eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}/.test(body)) {
    tags.push("jwt");
    notes.push("响应包含 JWT Token");
  }

  if (tags.length > 0) {
    const note = notes.join("; ");
    floatsuite.data.appendJsonl("findings.jsonl", {
      id: `f-${Date.now()}-${Math.floor(Math.random() * 10000)}`,
      host: req.host,
      path: req.path,
      method: req.method,
      status: resp.status,
      tags,
      note,
    });
    floatsuite.log.warn(`${req.host}${req.path} -> ${tags.join(", ")}`);
    return { tags, note };
  }
}

function buildPythonScript(req) {
  const headersJson = JSON.stringify(req.headers, null, 2);
  const bodyEscaped = JSON.stringify(req.body);
  return [
    "import requests",
    "",
    `url = ${JSON.stringify(req.url)}`,
    `headers = ${headersJson}`,
    `data = ${bodyEscaped}.encode("utf-8")`,
    `resp = requests.request(${JSON.stringify(req.method)}, url, headers=headers, data=data, verify=False)`,
    "print(resp.status_code, len(resp.content))",
    "print(resp.text[:1000])",
    "",
  ].join("\n");
}

export function onAction(actionId, ctx) {
  if (actionId === "decode_selection_b64") {
    const sel = (ctx.selection || "").trim();
    if (!sel) return { notify: "请先选中待解码的 Base64 文本" };
    const decoded = floatsuite.encoding.utf8Decode(floatsuite.encoding.base64Decode(sel));
    return { copy: decoded, notify: "已解码选中 Base64 并复制到剪贴板" };
  }

  const req = ctx.request;
  if (!req) {
    return { notify: "当前上下文没有请求报文" };
  }

  if (actionId === "decode_b64_to_repeater") {
    const trimmed = req.body.trim();
    const decoded = floatsuite.encoding.utf8Decode(floatsuite.encoding.base64Decode(trimmed));
    return {
      openRepeater: {
        scheme: req.scheme,
        host: req.host,
        port: req.port,
        method: req.method,
        path: req.path,
        query: req.query,
        headers: req.headers,
        body: decoded,
        name: "decoded-request",
      },
      notify: "已将 Base64 解码后的请求打开到新 Repeater",
    };
  }

  if (actionId === "to_python_requests") {
    return {
      copy: buildPythonScript(req),
      notify: "已复制 Python requests 脚本到剪贴板",
    };
  }

  if (actionId === "export_python_poc") {
    return {
      saveFile: {
        relativePath: "pocs/poc_request.py",
        content: buildPythonScript(req),
        open: true,
      },
      notify: "已生成工作区 Python PoC 文件",
    };
  }
}

function loadFindings() {
  try {
    const all = floatsuite.data.readJsonl("findings.jsonl", { reverse: true });
    return {
      total: all.length,
      persisted: true,
      items: all.slice(0, 100).map((r, idx) => ({
        id: String(r.id || idx),
        host: r.host || "",
        path: r.path || "",
        tags: Array.isArray(r.tags) ? r.tags.join(", ") : String(r.tags || ""),
        note: r.note || "",
      })),
    };
  } catch (_) {
    return { total: 0, persisted: false, items: [] };
  }
}

export function render(ctx) {
  const activeTab = ctx.values.tab || "findings";
  const { items: findings, total, persisted } = loadFindings();
  const rawInput = ctx.values.codec_in || "";
  const codecOut = ctx.values.codec_out || "";

  const bodyNodes =
    activeTab === "decoder"
      ? [
          {
            type: "card",
            title: "快捷编解码器",
            subtitle: "直接调用原生 floatsuite.encoding 完成 Base64 / URL 编解码",
            children: [
              {
                type: "input",
                id: "codec_in",
                label: "输入文本",
                value: rawInput,
                placeholder: "粘贴 Base64、JWT Payload 或 URL 编码字符串...",
                multiline: 4,
                mono: true,
              },
              {
                type: "row",
                gap: 8,
                children: [
                  { type: "button", id: "b64_decode", label: "Base64 解码", variant: "primary" },
                  { type: "button", id: "b64_encode", label: "Base64 编码", variant: "outline" },
                  { type: "button", id: "url_decode", label: "URL 解码", variant: "outline" },
                  { type: "button", id: "copy_codec", label: "复制结果", variant: "ghost", disabled: !codecOut },
                ],
              },
              ...(codecOut
                ? [{ type: "code", title: "输出结果", code: codecOut, lang: "text", copyable: true }]
                : []),
            ],
          },
        ]
      : [
          {
            type: "card",
            title: "被动扫描命中记录",
            subtitle: persisted
              ? "命中结果存储在 .floatsuite/data/secret-scanner-decoder/findings.jsonl"
              : "当响应命中 AWS AK 或 JWT 特征时自动写入此处",
            children: [
              {
                type: "table",
                columns: [
                  { key: "host", title: "Host", width: 170, mono: true },
                  { key: "path", title: "Path", mono: true },
                  { key: "tags", title: "标签", width: 110 },
                  { key: "note", title: "说明" },
                ],
                rows: findings.map((item) => ({
                  id: item.id,
                  cells: {
                    host: item.host,
                    path: item.path,
                    tags: item.tags,
                    note: item.note,
                  },
                  action: {
                    id: "copy_finding",
                    label: "复制",
                    payload: `${item.host}${item.path} [${item.tags}] ${item.note}`,
                    variant: "ghost",
                  },
                })),
                emptyText: "暂无命中记录；在 package.json 的 floatsuite.scopes 设为 [\"*\"] 即可自动扫描代理响应",
              },
            ],
          },
        ];

  const scopes = pkg.floatsuite?.scopes || [];
  return {
    title: pkg.floatsuite?.displayName || pkg.name,
    subtitle: pkg.description || "",
    body: [
      {
        type: "grid",
        cols: 3,
        gap: 10,
        children: [
          { type: "stat", label: "累计命中", value: String(total), tone: total > 0 ? "warning" : "neutral" },
          {
            type: "stat",
            label: "当前展示",
            value: String(findings.length),
            hint: persisted ? "存储在 data/secret-scanner-decoder/" : "未打开工作区",
          },
          {
            type: "stat",
            label: "扫描范围",
            value: scopes.length > 0 ? scopes.join(", ") : "未启用被动扫描",
          },
        ],
      },
      {
        type: "row",
        justify: "between",
        children: [
          {
            type: "segmented",
            id: "tab",
            value: activeTab,
            options: [
              { value: "findings", label: `命中记录 (${findings.length})` },
              { value: "decoder", label: "编解码工作台" },
            ],
          },
          {
            type: "button",
            id: "clear_findings",
            label: "清空命中",
            variant: "ghost",
            disabled: findings.length === 0,
          },
        ],
      },
      ...bodyNodes,
    ],
  };
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "clear_findings") {
    try {
      floatsuite.data.remove("findings.jsonl");
    } catch (_) {}
    return { notify: "已清空敏感信息命中记录" };
  }

  if (eventId === "copy_finding" && typeof payload === "string") {
    return { copy: payload, notify: "已复制命中详情" };
  }

  const input = ctx.values.codec_in || "";
  if (eventId === "b64_decode") {
    const out = floatsuite.encoding.utf8Decode(floatsuite.encoding.base64Decode(input.trim()));
    return { setValues: { codec_out: out }, notify: "Base64 解码完成" };
  }
  if (eventId === "b64_encode") {
    const out = floatsuite.encoding.base64Encode(floatsuite.encoding.utf8Encode(input));
    return { setValues: { codec_out: out }, notify: "Base64 编码完成" };
  }
  if (eventId === "url_decode") {
    const out = floatsuite.encoding.urlDecode(input);
    return { setValues: { codec_out: out }, notify: "URL 解码完成" };
  }
  if (eventId === "copy_codec") {
    const out = ctx.values.codec_out || "";
    if (!out) return { notify: "尚无编解码结果" };
    return { copy: out, notify: "已复制编解码结果" };
  }
}
"#,
    },
];
