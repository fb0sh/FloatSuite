//! Built-in single-file `.js` plugin templates created on demand from the Plugins tab.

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
        file_name: "api-signer.js",
        title: "API 自动签名助手 (onRequest + 右键)",
        description: "为匹配域名的请求自动计算 HMAC-SHA256 签名并支持在 Repeater 右键一键重签",
        source: r#"// FloatSuite 插件示例：API 自动签名助手
// 保存此文件 (⌘S / Ctrl+S) 即可自动热重载生效。

const SECRET = "replace-with-your-secret";

export const manifest = {
  id: "api-signer",
  name: "API 自动签名助手",
  version: "0.1.0",
  description: "自动为匹配域名的请求注入 X-Timestamp 与 X-Sign (HMAC-SHA256)",
  priority: 100,
  // 留空不拦截代理流量；按需改为你的目标域名，例如 ["api.example.com", "*.target.local"]
  scopes: [],
  methods: ["POST", "PUT", "PATCH"],
  actions: [
    {
      id: "sign_in_repeater",
      title: "重新计算 HMAC 签名 (Repeater)",
      targets: ["repeater"],
    },
    {
      id: "copy_signature",
      title: "复制当前请求 HMAC 签名",
      targets: ["history", "repeater"],
    },
  ],
};

function computeSign(req, ts) {
  const payload = `${req.method}\n${req.target}\n${ts}\n${req.body}`;
  return fs.crypto.hmacSha256(SECRET, payload);
}

export function onRequest(req) {
  const ts = String(Date.now());
  const sign = computeSign(req, ts);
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
  const sign = computeSign(ctx.request, ts);

  if (actionId === "sign_in_repeater") {
    return {
      replaceRepeater: {
        headers: {
          "X-Timestamp": ts,
          "X-Sign": sign,
        },
      },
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
"#,
    },
    PluginTemplate {
        id: "secret-scanner-decoder",
        file_name: "secret-scanner-decoder.js",
        title: "敏感信息被动检测 & 右键解码/脚本生成",
        description: "被动扫描响应中的疑似密钥并写入 History 标签，右键一键 Base64 解码或生成 Python 脚本",
        source: r#"// FloatSuite 插件示例：被动敏感信息检测 + 右键实用动作
// 保存此文件 (⌘S / Ctrl+S) 即可自动热重载生效。

export const manifest = {
  id: "secret-scanner-decoder",
  name: "敏感信息扫描 & 解码工具",
  version: "0.1.0",
  description: "响应被动扫描 AK/JWT 并打标签，右键支持 Base64 解码到 Repeater 或导出 Python 脚本",
  priority: 120,
  // 按需修改为 ["*"] 或目标域名以开启被动响应扫描
  scopes: [],
  contentTypes: ["application/json", "text/", "application/javascript"],
  maxBodyBytes: 1048576,
  actions: [
    {
      id: "decode_b64_to_repeater",
      title: "Base64 解码 Body 并打开到 Repeater",
      targets: ["history", "repeater"],
    },
    {
      id: "to_python_requests",
      title: "复制为 Python requests 脚本",
      targets: ["history", "repeater"],
    },
    {
      id: "export_python_poc",
      title: "保存为工作区 Python PoC 文件",
      targets: ["history", "repeater"],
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
    fs.log.warn(`${req.host}${req.path} -> ${tags.join(", ")}`);
    return { tags, note: notes.join("; ") };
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
"#,
    },
];
