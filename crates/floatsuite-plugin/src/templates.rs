//! Built-in single-file `.plugin` templates created on demand from the Plugins tab.

/// Template metadata and ready-to-run ESM source code.
#[derive(Debug, Clone, Copy)]
pub struct PluginTemplate {
    pub id: &'static str,
    pub file_name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub source: &'static str,
}

pub const BUILTIN_TEMPLATES: &[PluginTemplate] = &[
    PluginTemplate {
        id: "api-signer",
        file_name: "api-signer.plugin",
        title: "API 自动签名助手 (页面 + onRequest + 右键)",
        description: "为匹配域名的请求自动计算 HMAC-SHA256 签名，提供在线调试页面与 Repeater 右键一键重签",
        source: r#"// FloatSuite 插件示例：API 自动签名助手
// 保存此文件 (⌘S / Ctrl+S) 即可自动热重载生效；右上角可切换「渲染 | 源码」。

const DEFAULT_SECRET = "replace-with-your-secret";

export const manifest = {
  id: "api-signer",
  name: "API 自动签名助手",
  version: "0.2.0",
  description: "自动为匹配域名的请求注入 X-Timestamp 与 X-Sign (HMAC-SHA256)，并提供调试页面",
  priority: 100,
  // 留空不拦截代理流量；按需改为你的目标域名，例如 ["api.example.com", "*.target.local"]
  scopes: [],
  methods: ["POST", "PUT", "PATCH"],
  actions: [
    {
      id: "sign_in_repeater",
      title: "重新计算 HMAC 签名",
      group: ["签名"],
      order: 10,
      targets: [
        { target: "repeater", title: "重新计算 HMAC 签名 (Repeater)" },
        { target: "proxy", title: "重新计算 HMAC 签名 (Proxy)" },
      ],
    },
    {
      id: "copy_signature",
      title: "复制当前请求 HMAC 签名",
      group: ["签名"],
      order: 20,
      targets: ["history", "proxy", "repeater"],
    },
  ],
};

function currentSecret() {
  const saved = fs.state.get("secret");
  if (typeof saved === "string" && saved.length > 0) return saved;
  const globalSaved = fs.global.get("defaultSecret");
  if (typeof globalSaved === "string" && globalSaved.length > 0) return globalSaved;
  return DEFAULT_SECRET;
}

function computeSign(method, target, body, ts) {
  const payload = `${method}\n${target}\n${ts}\n${body}`;
  return fs.crypto.hmacSha256(currentSecret(), payload);
}

function recordSigned(method, target, sign, source) {
  const count = (fs.state.get("signedCount") || 0) + 1;
  fs.state.set("signedCount", count);
  fs.state.set("lastSign", sign);
  fs.state.push(
    "recent",
    {
      id: `${Date.now()}-${count}`,
      method,
      target,
      sign,
      source,
    },
    30
  );
}

export function onRequest(req) {
  const ts = String(Date.now());
  const sign = computeSign(req.method, req.target, req.body, ts);
  recordSigned(req.method, req.target, sign, "Proxy");
  fs.log.info(`signed ${req.method} ${req.target}`);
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
  const secret = currentSecret();
  const signedCount = fs.state.get("signedCount") || 0;
  const lastSign = fs.state.get("lastSign") || "";
  const recent = fs.state.get("recent") || [];
  const testMethod = ctx.values.method || "POST";
  const testTarget = ctx.values.target || "/api/v1/orders";
  const testBody = ctx.values.body || '{"amount":100}';
  const testResult = ctx.values.result || lastSign;

  return {
    title: manifest.name,
    subtitle: manifest.description,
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
            value: manifest.scopes.length > 0 ? manifest.scopes.join(", ") : "仅手动/右键",
            hint: "在源码 manifest.scopes 中配置",
          },
        ],
      },
      {
        type: "card",
        title: "签名密钥与在线调试",
        subtitle: "密钥持久化至当前工作区 data.db（fs.state），也可保存为跨工作区全局默认密钥（fs.global）",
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
              { type: "button", id: "save_global_secret", label: "设为全局默认密钥", variant: "outline" },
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
    fs.state.set("secret", next);
    fs.log.info("updated workspace HMAC signing secret");
    return { notify: "已保存工作区 HMAC 密钥（持久化至 data.db）" };
  }

  if (eventId === "save_global_secret") {
    const next = (ctx.values.secret || "").trim();
    if (!next) {
      return { notify: "密钥不能为空" };
    }
    fs.global.set("defaultSecret", next);
    fs.log.info("updated global default HMAC signing secret");
    return { notify: "已设为跨工作区全局默认密钥（global-data.db）" };
  }

  if (eventId === "test_sign") {
    if (ctx.values.secret && ctx.values.secret.trim()) {
      fs.state.set("secret", ctx.values.secret.trim());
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
    const last = fs.state.get("lastSign") || "";
    if (!last) return { notify: "尚无签名可复制" };
    return { copy: last, notify: "已复制最新签名" };
  }

  if (eventId === "copy_row_sign" && typeof payload === "string") {
    return { copy: payload, notify: "已复制该条 HMAC 签名" };
  }

  if (eventId === "clear_recent") {
    fs.state.delete("recent");
    fs.state.set("signedCount", 0);
    fs.state.delete("lastSign");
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
        source: r#"// FloatSuite 插件示例：被动敏感信息检测 + 可视化编解码工作台
// 保存此文件 (⌘S / Ctrl+S) 即可自动热重载生效；右上角可切换「渲染 | 源码」。

export const manifest = {
  id: "secret-scanner-decoder",
  name: "敏感信息扫描 & 编解码工作台",
  version: "0.2.0",
  description: "响应被动扫描 AK/JWT 并实时汇总至插件页，内置 Base64/URL 编解码与 Python PoC 导出",
  priority: 120,
  // 按需修改为 ["*"] 或目标域名以开启被动响应扫描
  scopes: [],
  contentTypes: ["application/json", "text/", "application/javascript"],
  maxBodyBytes: 1048576,
  actions: [
    {
      id: "decode_b64_to_repeater",
      title: "Base64 解码 Body 并打开到 Repeater",
      group: ["编解码"],
      order: 10,
      targets: ["history", "repeater"],
    },
    {
      id: "decode_selection_b64",
      title: "Base64 解码选中文本并复制",
      group: ["编解码"],
      order: 20,
      requiresSelection: true,
      targets: ["history.request", "history.response", "proxy.request", "repeater", "repeater.response", "editor"],
    },
    {
      id: "to_python_requests",
      title: "复制为 Python requests 脚本",
      group: ["导出脚本"],
      order: 30,
      targets: ["history", "proxy", "repeater"],
    },
    {
      id: "export_python_poc",
      title: "保存为工作区 Python PoC 文件",
      group: ["导出脚本"],
      order: 40,
      targets: ["history", "proxy", "repeater"],
    },
  ],
};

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
    try {
      fs.records.append({
        kind: "secret_finding",
        host: req.host,
        path: req.path,
        title: `${req.host}${req.path}`,
        summary: note,
        tags,
        data: { method: req.method, status: resp.status, tags, note },
      });
    } catch (_) {
      const total = (fs.state.get("findingCount") || 0) + 1;
      fs.state.set("findingCount", total);
      fs.state.push(
        "findings",
        {
          id: `f-${Date.now()}-${total}`,
          host: req.host,
          path: req.path,
          tags: tags.join(", "),
          note,
        },
        100
      );
    }
    fs.log.warn(`${req.host}${req.path} -> ${tags.join(", ")}`);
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
    const decoded = fs.encoding.utf8Decode(fs.encoding.base64Decode(sel));
    return { copy: decoded, notify: "已解码选中 Base64 并复制到剪贴板" };
  }

  const req = ctx.request;
  if (!req) {
    return { notify: "当前上下文没有请求报文" };
  }

  if (actionId === "decode_b64_to_repeater") {
    const trimmed = req.body.trim();
    const decoded = fs.encoding.utf8Decode(fs.encoding.base64Decode(trimmed));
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
    const rows = fs.records.query({ kind: "secret_finding", limit: 100 });
    const total = fs.records.count({ kind: "secret_finding" });
    return {
      total,
      persisted: true,
      items: rows.map((r) => ({
        id: String(r.id),
        host: r.host,
        path: r.path,
        tags: Array.isArray(r.tags) ? r.tags.join(", ") : "",
        note: r.summary || "",
      })),
    };
  } catch (_) {
    const legacy = (fs.state.get("findings") || []).slice().reverse();
    return {
      total: fs.state.get("findingCount") || legacy.length,
      persisted: false,
      items: legacy,
    };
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
            subtitle: "直接调用原生 fs.encoding 完成 Base64 / URL 编解码",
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
              ? "命中结果持久化在 .floatsuite/data.db（fs.records），点击侧栏 data.db 可直接浏览"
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
                emptyText: "暂无命中记录；在源码中将 manifest.scopes 设为 [\"*\"] 即可自动扫描代理响应",
              },
            ],
          },
        ];

  return {
    title: manifest.name,
    subtitle: manifest.description,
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
            hint: persisted ? "data.db 最多保存 50,000 条" : "未打开工作区时仅存内存",
          },
          {
            type: "stat",
            label: "扫描范围",
            value: manifest.scopes.length > 0 ? manifest.scopes.join(", ") : "未启用被动扫描",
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
      fs.records.clear("secret_finding");
    } catch (_) {}
    fs.state.delete("findings");
    fs.state.set("findingCount", 0);
    return { notify: "已清空敏感信息命中记录" };
  }

  if (eventId === "copy_finding" && typeof payload === "string") {
    return { copy: payload, notify: "已复制命中详情" };
  }

  const input = ctx.values.codec_in || "";
  if (eventId === "b64_decode") {
    const out = fs.encoding.utf8Decode(fs.encoding.base64Decode(input.trim()));
    return { setValues: { codec_out: out }, notify: "Base64 解码完成" };
  }
  if (eventId === "b64_encode") {
    const out = fs.encoding.base64Encode(fs.encoding.utf8Encode(input));
    return { setValues: { codec_out: out }, notify: "Base64 编码完成" };
  }
  if (eventId === "url_decode") {
    const out = fs.encoding.urlDecode(input);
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
