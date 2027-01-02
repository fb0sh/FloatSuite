<!-- FloatSuite 内置维护文档：每次启动时自动与当前版本同步至 ~/.floatsuite/docs/PLUGIN_SDK.md -->

# FloatSuite 插件开发手册（Plugin SDK v2.7）

> 适用对象：人类开发者与 AI 编程助手（内置 AI / Claude Code / Cursor / Codex / Antigravity 等）。  
> 命名空间：`globalThis.floatsuite`（以及全局 `fetch()` 与完整 `async`/`await` 支持；兼容别名 `globalThis.fs` 指向同一对象，新插件请统一使用 `floatsuite.*`）。

---

## 1. HTTP v2 黄金路径（先看这里）

**所有 HTTP / HTTPS 主动探测请统一使用 `floatsuite.http.*` 或 `fetch()`**（支持自动 Cookie Jar、超时/空闲读取保护、不抛错 `try*`、一键重放、并发批处理、以及显式代理控制）。

> ⚠️ **何时才需要 `floatsuite.net.tcpSend` / `tlsSend`？**  
> **仅用于非 HTTP 原始协议**（如 Redis / MySQL / SSH / SMTP / 自定义二进制 TCP 协议）。请**永远不要**为了绕过 HTTP 超时而手拼 `tcpSend` 发 HTTP——SDK v2 的 `floatsuite.http.*` 已内置空闲读截断（`readIdleTimeoutMs` 默认 `2000ms`）、`Connection: close` 自动注入、宽容畸形响应头解析以及 `proxy: "direct"` 直连绕过。

### 1.1 最推荐的 5 种 HTTP 写法

```js
// 1) 不抛错请求（推荐用于扫描与探测：失败时返回 { ok: false, status: 0, error }）
const res = floatsuite.http.tryGet("https://target.local/admin", {
  params: { page: 1, debug: true },
  cookies: { role: "guest" },
  auth: { bearer: "eyJ..." },       // 或 { username: "admin", password: "123" }
  proxy: "direct",                  // 强制直连，绕过 proxy.toml 上游代理
  timeoutMs: 8000,
  retries: 1,
});
if (res.ok) {
  const ct = res.contentType;       // "application/json"
  const server = res.header("server");
  const data = res.json(null);      // 解析失败返回 fallback null，不抛异常
  const title = res.title;          // 自动提取 HTML <title>
}

// 2) 带自动 Cookie Jar 的会话客户端（登录 -> 302 Set-Cookie -> 后续请求自动带 Cookie）
const api = floatsuite.http.client({
  baseUrl: "https://target.local",
  headers: { "X-Scanner": "1" },
  proxy: "direct",
  timeoutMs: 8000,
  followRedirects: true,
  retries: 1,
});
api.tryPost("/login", { user: "admin", pass: "secret" }); // 自动捕获 Set-Cookie
const me = api.tryGet("/api/me");                         // 自动携带 Cookie
api.jar.set("theme", "dark");                             // 手动读写 Cookie Jar

// 3) 一行重放并篡改抓包请求（支持 hook req / history.get(id) / historyId / 原始报文）
const replayed = floatsuite.http.replay(req, {
  headers: { Authorization: "Bearer new-token", "X-Remove": null },
  params: { id: 42 },
  throwOnError: false,
});

// 4) 原生 Tokio 高并发批处理 + 共享 defaults + 自动上报 task 进度
const results = floatsuite.http.batch(["/admin", "/robots.txt", "/.env"], {
  concurrency: 16,
  defaults: { baseUrl: "https://target.local", proxy: "direct", timeoutMs: 5000 },
  task, // 自动调用 task.progress(done, total)
  onProgress(done, total, item) { /* 可选进度回调 */ },
  stopOnMatch: { status: 200, bodyIncludes: "DB_PASSWORD" },
});

// 5) 标准 async/await + fetch()（onTask / onEvent / onAction 均完整支持 Promise 排空）
export async function onTask(name, payload, task) {
  const r = await fetch(`https://${payload.host}/api/status`, { proxy: "direct" });
  const data = await r.json();
  return { status: r.status, data };
}
```

### 1.2 `proxy` 路由语义（重要）

| `proxy` 取值 | 行为 |
| --- | --- |
| `undefined` / `"upstream"`（默认） | 遵循全局 `~/.floatsuite/config/proxy.toml` 的 `upstream_proxies` 与 `host_overrides` 规则 |
| `"auto"`（SDK v2.5） | **先试上游代理，代理/连接失败自动降级直连**，并将两次尝试记录在 `res.attempts` 与 `res.errorDetail.attempts` 中 |
| `"direct"` / `false` | **强制直连**，绕过全局 `upstream_proxies`（仍默认保留 `host_overrides`，除非传 `bypassHostOverrides: true`） |
| `"self"` / `true` | 走 FloatSuite 本机代理（自动归一化 `0.0.0.0`→`127.0.0.1`、`[::]`→`[::1]`，附加内部标头防拦截死锁） |
| `"downstream"` / `"downstream:<name>"` | 走 `~/.floatsuite/config/proxy.toml` 中配置的默认下游代理或指定名称下游代理（未配置或已禁用时报错） |
| `"http://[user:pass@]host:port"` | 走指定外部 HTTP 代理（支持 Basic 认证；明文 HTTP 走绝对 URI 转发，HTTPS 走 `CONNECT`） |
| `"socks5://[user:pass@]host:port"` | 走指定外部 SOCKS5 代理（支持 RFC 1929 用户名/密码认证） |

- **协议自动降级（SDK v2.5）**：传入 `scheme: "auto"`（或 `url: "auto://host:port/path"` / `fallbackPlainHttp: true`）时优先尝试 HTTPS，当服务端在 TLS 端口实际响应明文 HTTP（触发 `tls_plain_http` / `InvalidContentType`）时自动降级为明文 HTTP 并记录全部 `attempts`。

### 1.3 错误处理、可达性与时间预算

- **`reached` 与 `statusClass`（SDK v2.5）**：
  - `res.ok` 仅在 `200..=299` 时为 `true`；
  - `res.reached` 在**收到任意 HTTP 状态码（`100..=599`，含 `302`/`401`/`403`/`404`/`500`）时均为 `true`**，网络/超时/DNS 失败时为 `false`，用于准确区分「目标可达但非 2xx」与「连接失败」；
  - `res.statusClass` 为 `"1xx" | "2xx" | "3xx" | "4xx" | "5xx" | "error"`。
- **结构化错误 `errorDetail` 与尝试记录 `attempts`（SDK v2.5）**：
  - 保留原有 `res.error: string | null`，同时新增 `res.errorDetail: { kind, message, attempts? } | null`，其中 `kind` 为规范枚举：`"timeout" | "dns" | "connect_refused" | "tls_handshake" | "tls_plain_http" | "proxy_error" | "http_parse" | "cancelled" | "body_limit" | "other"`。
  - `res.attempts` 记录每次路由/协议尝试：`[{ scheme, proxy, ok, status, durationMs, errorKind, error }]`。
- **抛错 vs 不抛错**：
  - `http.request` / `get` / `post` / `put` / `patch` / `delete` / `head` / `options` / `raw` 默认 `throwOnError: true`（保持向后兼容，传输/超时错误抛异常）。
  - 传入 `{ throwOnError: false }` 或直接使用 `http.tryRequest` / `tryGet` / `tryPost` / `tryPut` / `tryPatch` / `tryDelete` / `tryHead` / `tryOptions` / `tryRaw`（以及 `batch`）永远返回 `{ ok: false, reached: false, status: 0, statusClass: "error", error: "...", errorDetail: { kind, message, attempts? }, ... }` 而**不抛异常**。
- **钩子时间预算**：
  - `onRequest` / `onResponse` 仅有 **`200 ms`** 预算——请勿在代理热路径直接发慢网络包，改用 `floatsuite.task.spawn(...)`。
  - `onAction` / `onEvent` 有 **`30 s`** 预算；`onTask` 默认 **`10 min`**（上限 `30 min`）。超时错误信息会明确区分「钩子预算耗尽」与「网络超时」。
- **空闲读截断（`readIdleTimeoutMs`）**：默认 `2000 ms`。当服务端不返回 `Content-Length` 且忽略 `Connection: close` 保持连接时，收到响应头/部分体后等待 `readIdleTimeoutMs` 即返回已收到的完整响应（`truncated: true`），不再苦等 `timeoutMs` 后丢弃数据。

---

## 2. 目录包最小标准结构、分模块、`package.json` 与第三方库

FloatSuite **仅支持 `.plugin/` 目录包格式**。**最小标准插件结构**包含 `package.json` 与入口文件 `index.js`（同时向后兼容无 `package.json` 的旧插件目录）：

```text
<workspace>/.floatsuite/plugins/
└── my-scanner.plugin/
    ├── package.json      # 最小标准结构必备：声明 name / version / type: "module" / main（支持自定义入口与 npm 依赖）
    ├── index.js          # 入口文件（或由 package.json 的 "module" / "main" 指定，如 "./src/index.js"）
    ├── lib/
    │   └── shiro.js      # 可选：拆分的子模块，通过 import { probe } from "./lib/shiro.js" 引入
    ├── rules.json        # 可选：可直接 import rules from "./rules.json"，也可用 floatsuite.bundle.readJson("rules.json")
    ├── dicts/
    │   └── keys.txt      # 可选：大字典资源，通过 floatsuite.bundle.readText("dicts/keys.txt") 读取
    └── node_modules/     # 可选：在 .plugin/ 内 npm install 安装的纯 JS 第三方库（支持 ESM exports/module/main 与 CommonJS require）
```

标准 `package.json` 清单模板（**推荐直接把插件元信息、拦截范围与右键菜单统一声明在 `package.json` 的 `"floatsuite"` 字段中，`index.js` 无需再重复写 `export const manifest`**；同时仍向后兼容旧的 `export const manifest`）：

```json
{
  "name": "my-scanner",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "main": "./index.js",
  "description": "插件简介",
  "floatsuite": {
    "displayName": "我的扫描插件",
    "priority": 100,
    "scopes": ["*"],
    "methods": ["*"],
    "contentTypes": ["*"],
    "observeOnly": true,
    "ignoreSelfProxy": true,
    "maxBodyBytes": 4096,
    "actions": [
      { "id": "probe_now", "title": "后台探测目标", "group": ["探测"], "targets": ["history", "proxy", "repeater"] }
    ]
  }
}
```

- **模块与第三方库边界**：
  - 所有 `import` / `require` 均严格沙箱在当前 `.plugin/` 目录内（禁止 `..` 与外部符号链接逃逸，单模块上限 `4 MiB`）。
  - 支持相对路径（自动补 `.js`/`.mjs`/`.cjs`/`.json`/`/index.js`）、`.json` 模块、`package.json` `exports`/`module`/`main`、Scoped 包（`@scope/pkg`）与轻量 CommonJS `require()` 桥接。
  - 已内置轻量 Web 标准全局对象：`TextEncoder`、`TextDecoder`、`URL`、`URLSearchParams`、`atob`、`btoa`、`crypto.getRandomValues`、`crypto.randomUUID`、`structuredClone`、`queueMicrotask`、`console`（输出到插件日志），方便现代纯 JS npm 库开箱即用。
  - **不支持 Node.js 原生内建模块（`node:fs`/`node:net`/`node:http` 等）与 C++ `.node` 扩展**；网络、文件、SQLite、命令、加解密请直接使用 `floatsuite.*`。
- **实时热重载与渲染**：单击侧栏 `.plugin/` 目录直接打开插件渲染页；修改包内任意入口、子模块、JSON、`package.json` 或在终端 `npm install` 后均自动重建 QuickJS 上下文并即时生效（侧栏与全局搜索自动忽略 `node_modules/` 防止卡顿）。
- **工作区信任**：工作区须由用户手动信任才会加载和执行插件。
- **全局插件库（`~/.floatsuite/plugins/`）**：不会自动继承，需在已信任工作区中手动「在当前工作区启用」（软链接到 `<workspace>/.floatsuite/plugins/`）。
- **项目级独立存储目录**：每个插件拥有专属隔离目录 `<workspace>/.floatsuite/data/<plugin-id>/`，通过 `floatsuite.data.*` 自由存取 JSON / JSONL / 文本 / 二进制文件，或按需在自己目录下创建独立 SQLite 数据库 `floatsuite.data.sqlite("xxx.db")`（无共享 `data.db`，无强制表名前缀；点击任意 `.db` 文件仍可直接在内置 SQLite 预览器查看）。

---

## 3. 快速上手：SDK v2 推荐完整骨架

```json
// <workspace>/.floatsuite/plugins/hello-v2.plugin/package.json
{
  "name": "hello-v2",
  "version": "0.2.0",
  "private": true,
  "type": "module",
  "main": "./index.js",
  "description": "演示 http.client、data.sqlite / data.*、async onTask、ui.* DSL、taskList 与确认按钮",
  "floatsuite": {
    "displayName": "SDK v2 示例探测插件",
    "scopes": ["*"],
    "actions": [
      { "id": "probe_now", "title": "后台探测目标", "group": ["探测"], "targets": ["history", "proxy", "repeater"] }
    ]
  }
}
```

```js
// <workspace>/.floatsuite/plugins/hello-v2.plugin/index.js
// 清单已在 package.json 中声明，入口文件只需专注导出业务钩子！
const ui = floatsuite.ui;

function hitsDb() {
  return floatsuite.data.sqlite("hits.db");
}

function ensureHitsTable(db) {
  db.exec(`CREATE TABLE IF NOT EXISTS hits (
    host TEXT PRIMARY KEY,
    status INTEGER NOT NULL,
    title TEXT,
    updated_at INTEGER NOT NULL
  )`);
}

export function onResponse(req, res) {
  if (res.status !== 200) return;
  floatsuite.task.spawn(
    "probe_host",
    { scheme: req.scheme, host: req.host, port: req.port },
    { title: `探测 ${req.host}`, dedupeKey: `probe:${req.host}` }
  );
}

export async function onTask(name, payload, task) {
  if (name !== "probe_host") return;
  const api = floatsuite.http.client({
    baseUrl: `${payload.scheme}://${payload.host}:${payload.port}`,
    proxy: "direct",
    timeoutMs: 5000,
    retries: 1,
  });
  task.progress(1, 2, `探测 ${payload.host}`);
  const resp = api.tryGet("/robots.txt");
  if (task.isCancelled()) return;

  const db = hitsDb();
  ensureHitsTable(db);
  db.exec(
    "INSERT OR REPLACE INTO hits (host, status, title, updated_at) VALUES (?, ?, ?, ?)",
    [payload.host, resp.status, resp.title || resp.text().slice(0, 60), Date.now()]
  );
  task.progress(2, 2, `完成 HTTP ${resp.status}`);
  return { status: resp.status };
}

export function onAction(actionId, ctx) {
  if (actionId === "probe_now" && ctx.request) {
    const r = ctx.request;
    floatsuite.task.spawn(
      "probe_host",
      { scheme: r.scheme, host: r.host, port: r.port },
      { title: `探测 ${r.host}`, dedupeKey: `probe:${r.host}` }
    );
    ctx.notify(`已派发后台探测：${r.host}`, "info");
  }
}

export function render(ctx) {
  const db = hitsDb();
  const rows = db.tables().includes("hits")
    ? db.query("SELECT host, status, title FROM hits ORDER BY updated_at DESC LIMIT 100")
    : [];
  return ui.page({
    title: ctx.plugin.name,
    subtitle: ctx.plugin.description,
    layout: "full",
    body: [
      ui.row([
        ui.stat("已探测主机", rows.length, { tone: "accent" }),
        ui.button("clear_all", "清空记录", { variant: "danger", confirm: "确定清空全部探测记录吗？" }),
      ], { justify: "between" }),
      ui.taskList({ title: "后台探测任务" }),
      ui.table(
        [
          { key: "host", title: "Host", width: 220, mono: true },
          { key: "status", title: "Status", width: 80, mono: true },
          { key: "title", title: "标题 / 摘要", mono: true },
        ],
        rows.map((r) => ({
          id: r.host,
          cells: { host: r.host, status: r.status, title: r.title || "" }, // 数字/布尔自动转字符串
          actions: [
            { id: "open_rep", label: "Repeater", payload: { host: r.host } },
            { id: "del_row", label: "删除", variant: "danger", confirm: `删除 ${r.host}？`, payload: { host: r.host } },
          ],
          context: ui.requestContext({ scheme: "https", host: r.host, port: 443, path: "/robots.txt" }),
        })),
        { id: "hits_table", emptyText: "暂无命中记录" }
      ),
    ],
  });
}

export function onEvent(eventId, payload, ctx) {
  const db = hitsDb();
  if (eventId === "clear_all") {
    db.exec("DELETE FROM hits");
    ctx.notify("已清空全部记录", "success");
  } else if (eventId === "del_row" && payload?.host) {
    db.exec("DELETE FROM hits WHERE host = ?", [payload.host]);
  } else if (eventId === "open_rep" && payload?.host) {
    floatsuite.repeater.open({ url: `https://${payload.host}/robots.txt` });
  }
}

// 接入 FloatSuite 统一全局搜索（250ms 纯只读预算，可查 state/records/db）
export function onSearch(query, ctx) {
  const db = hitsDb();
  if (!db.tables().includes("hits")) return [];
  const q = query.toLowerCase();
  const limit = Math.max(1, Number(ctx.limit || 20));
  return db
    .query("SELECT host, status, title FROM hits ORDER BY updated_at DESC LIMIT ?", [limit * 3])
    .filter((r) => String(r.host).toLowerCase().includes(q) || String(r.title || "").toLowerCase().includes(q))
    .slice(0, limit)
    .map((r) => ({
      title: `${r.host} [${r.status}]`,
      subtitle: "指纹探测结果",
      snippet: r.title || r.host,
      eventId: "open_rep",
      payload: { host: r.host },
    }));
}
```

---

## 4. 运行环境与三池资源上限（全部可在设置页实时调整）

所有线程池规模、队列并发、钩子超时与单 VM 内存上限均可在 **设置 → 插件控制**（`~/.floatsuite/config/plugins.toml` 的 `[runtime]` 块）中由用户自由调整，保存后**即时热生效**，无需重启：

| 执行池 | 覆盖钩子 | 默认超时（可配） | 默认规模与限制（可配） |
| --- | --- | --- | --- |
| **Fast 池** | `onRequest` / `onResponse` | `200 ms`（`50..30000 ms`） | 默认按 CPU 核数 `2..6` 线程（可配 `0=自动` 或 `1..32`）；需要主动探测请用 `floatsuite.task.spawn` |
| **Fast 池** | `render(ctx)` / `onSearch(query, ctx)` | `500 ms` / `250 ms`（可配） | **纯视图/只读计算**：禁止网络发包、`exec`/`shell`/`sleep`、写文件及工作台副作用 |
| **Interactive 池** | `onEvent` / `onAction` | `30 s`（`500..600000 ms`） | 默认 `2` 线程（可配 `1..16`）；支持同步/`async` 发包、轻量外部命令与工作台交互 |
| **Background Task 池** | `onTask(name, payload, task)` | 默认 `600 s` / 上限 `1800 s`（最高 `86400 s`） | 默认 `4` 线程（可配 `1..64`），单插件上限 `8`（可配 `1..256`），全局上限 `64`（可配 `1..1024`）；停用/重载/切换工作区自动取消 |

其他上限：单 VM 内存默认 `128 MiB`（可在 `plugins.toml` 配 `16..2048 MiB`，栈 `1 MiB`）；`http.batch` 最大并发默认 `64`（可配 `1..512`）；`floatsuite.data` / `floatsuite.bundle` 单文件上限 `16 MiB`；`floatsuite.file` 单文件 `64 MiB`；`floatsuite.data.sqlite()` 单次查询上限 `20,000` 行 / `5 s`；单个导入模块上限 `4 MiB`、每 VM 上下文最多 `512` 个模块。

---

## 5. 插件清单（`package.json`）与导出钩子

### 5.1 `package.json` + `"floatsuite"`（推荐标准；兼容 `export const manifest`）
推荐将插件清单统一声明在 `<name>.plugin/package.json` 中，避免 `name`/`version`/`description` 重复维护，也让全局插件库无需执行 JS 即可读取元数据：
- 顶层字段：`name`（用作插件默认 `id`，自动去掉 `@scope/` 前缀）、`version`、`description`、`displayName`（可选）、`type: "module"`、`main` / `module`（入口路径，默认 `./index.js`）。
- `"floatsuite"` 对象字段：`id`（可选覆盖 `name`）、`displayName`（UI 展示中文名，兼容 `name`）、`priority`（默认 `100`）、`scopes`（`[]` 不拦截，`"*"` 全部，`"*.example.com"`，`"host:8443/v1/*"`）、`methods`、`contentTypes`、`maxBodyBytes`（默认 `1 MiB`，上限 `10 MiB`）、`actions`（11 处右键目标：`"history"`, `"history.request"`, `"history.response"`, `"proxy"`, `"proxy.request"`, `"proxy.response"`, `"repeater"`, `"repeater.response"`, `"file"`, `"folder"`, `"editor"`；HTTP 目标自动成对回退，如 `"history"` ↔ `"history.request"` / `"history.response"`、`"proxy"` ↔ `"proxy.request"` / `"proxy.response"`、`"repeater"` → `"repeater.response"`，并同时覆盖 Site 站点报文、插件页 `httpView` 及 `.http`/`.resp` 文件）、**`ignoreSelfProxy`**（SDK v2.5，默认 `true`，自动跳过指向 FloatSuite 本机代理监听地址的回环流量）、**`observeOnly`**（SDK v2.5，默认 `false`；设为 `true` 时只读观察流量，不应用任何线缆改写、不拷贝修改后的 Body，响应钩子仍允许附加 History `tags`/`note`）。
- 向后兼容：若入口 JS 仍导出了 `export const manifest = { ... }`，其显式字段会覆盖 `package.json` 对应项；新插件**无需**在 JS 中重复写 `export const manifest`。

### 5.2 Hook 对象便捷方法（SDK v2 / v2.6）
- **`req`**（`onRequest` / `onResponse` / `onAction`）：
  - 原有属性：`scheme`, `host`, `port`, `method`, `path`, `query`, **`origin`**（`"proxy" | "repeater" | "history"`）, `target`, `url`, `bodyLen`, **`headerHash`**（SDK v2.6：Rust 原生 64 位 16 字符 hex 摘要，零 JS 循环）, **`bodyHash`**（SDK v2.6：惰性 SHA-256 hex，未访问时不解码 body）, `headers`, `getHeader(name)`, 懒加载 `body` / `bodyBytes`
  - **v2 便捷方法**：`req.header(name)`（大小写不敏感，返回 `string | null`）、`req.headersAll(name)`、`req.json(fallback?)`、`req.params`（解析后的 query 对象）、`req.cookies`（解析后的 Cookie 对象）、`req.replay(overrides?)`、`req.forwardToDownstream(nameOrOpts?)`、`req.openInRepeater(overrides?)`、`req.toCurl()`
- **`res`**（`onResponse` / `onAction`）：
  - 原有属性：`status`, `reason`, `bodyLen`, **`headerHash`**（SDK v2.6：Rust 原生 64 位规范化响应头摘要）, **`bodyHash`**（SDK v2.6：惰性 SHA-256 hex，不访问不触发解压）, `headers`, `getHeader(name)`, 自动解压懒加载 `body` / `bodyBytes`
  - **v2 便捷方法**：`res.header(name)`、`res.headersAll(name)`、`res.json(fallback?)`、`res.cookies`、`res.setCookies`
- **`ctx`**（`onAction` / `onEvent`）：
  - **v2 便捷方法**：`ctx.notify(msg, tone?)`、`ctx.copy(text)`、`ctx.setBadge(val, tone?)`、`ctx.openRepeater(overrides?)`、`ctx.sendToTerminal(cmd, opts?)`、`ctx.replaceSelection(text)`（仅 `onAction`，原地替换当前可编辑选区并记入撤销栈）、**`ctx.setNote(note)` / `ctx.appendNote(text, sep?)` / `ctx.addTag(tag)`**（在 History 目标触发 `onAction` 时直接读写当前流量备注/标签并实时同步到 History 表格与检视面板）
- **`onRequest(req)` 返回值**：返回 `undefined` 放行；`{ drop: true }` 丢弃；或返回 patch `{ method?, path?, query?, headers?: { "X-Add": "1", "X-Remove": null }, body?, bodyBytes?, autoContentLength? }`（`autoContentLength` 默认 `true`），也可直接改写 `req` 并 `return req`。
- **`onResponse(req, res)` 返回值**：返回 `{ status?, reason?, headers?, body?, bodyBytes?, autoContentLength?, tags?: string[], tag?: string, note?: string }` 改写响应并附加 History 标签/备注。
- **`onAction(actionId, ctx)` 与 `onEvent(eventId, payload, ctx)`**：
  - `onAction` `ctx` 含 `{ target, historyId: number | null, note: string | null, tags: string[], request?, response?, file?: { path, relativePath, name, content, bytes }, folder?: { path, relativePath, name }, selection: string | null }`（从 History 列表/Request/Response 触发时自动附带 `historyId`/`note`/`tags`，可直接调用 `ctx.setNote(text)` / `ctx.appendNote(text)` / `ctx.addTag(tag)` 或 `floatsuite.history.setNote(ctx.historyId, text)`）；
  - 两者均支持返回跨模块动作对象：`{ notify?, copy?, notice?, openRepeater?, saveFile?, sendToAi?: { prompt?, context?, contextLabel?, autoSend? }, sendToTerminal?: { command, run?, newTab? }, openHistory?: { search?, method?, statusClass? }, openFile?: { relativePath }, openDatabase?: { table? }, openPlugin?: { pluginId, eventId?, payload? }, setValues?: { [id]: any } }`（右键 `actions` 支持 `targets`、`group`、`placement`、`order`、`danger`、`separatorBefore`、`requiresSelection`）；
  - **`onAction` 专属原地替换与新建 Repeater 字段结构**（精确契约）：
    - **`replaceSelection: string`**（推荐用于编解码/加解密/格式化选中内容）：按触发右键时的精确字节区间原地替换当前可编辑选区（支持 `repeater`、`proxy.request`、`proxy.response`、`editor`），自动入 Undo 栈可 `Cmd/Ctrl+Z` 撤销；若在只读面板（如 History/Site/Response 预览）或异步期间用户已修改原文，则安全跳过不破坏内容。等价于调用 `ctx.replaceSelection(text)`。
    - **`replaceRepeater`** / **`replaceProxy`**（原地更新当前 Repeater 或 Proxy 拦截编辑框）：
      ```js
      {
        raw?: string,                   // 可选：直接替换整段原始 HTTP 报文（支持请求与拦截响应，支持 .http target 头）
        scheme?: "http" | "https",      // 仅请求目标覆盖（replaceRepeater）
        host?: string,
        port?: number,
        method?: string,                // 未传 raw 时的结构化补丁字段
        path?: string,
        query?: string,
        headers?: { "X-Add": "1", "X-Remove": null }, // 或 Array<[name, value]>
        body?: string,
        bodyBytes?: Uint8Array | number[],
        autoContentLength?: boolean,
      }
      ```
      （也可直接修改 `ctx.request` 后返回 `{ replaceRepeater: ctx.request }` / `{ replaceProxy: ctx.request }`。）
    - **`openRepeater`**（新建并打开 `.http` Repeater 标签页，缺省字段自动继承 `ctx.request`）：
      `{ scheme?, host?, port?, method?, path?, query?, headers?, body?, bodyBytes?, name? }`
    - **`saveFile`**（写入工作区文件）：`{ path, content?, bytes?, overwrite?, open? }`（同时兼容别名 `relativePath`；`openFile` 同样兼容 `path` / `relativePath`）
  - `render(ctx)` 表格行及 `card`/`box`/`code`/`httpView` 支持 `contextMenu`（多级子菜单）与 `context`（自动注入发送到 Repeater/AI/终端/History/cURL 及其他插件右键动作；其中 `httpView` 即使省略 `context` 也会自动从 `raw` / `method` / `path` / `status` / `headers` / `body` 合成报文上下文，右键即可发送到 Repeater 或交给其他插件处理）。
- **`async` 钩子支持**：`onAction` / `onEvent` / `onTask`（及短耗时 `onRequest` / `onResponse`）均支持 `export async function ...` 与 `await fetch(...)`；QuickJS 会自动排空微任务队列并解包最终返回值。

### 5.3 声明式组件库与 `floatsuite.ui.*` DSL（SDK v2.8）

`render(ctx)` 返回 `{ title?, subtitle?, layout?: "centered"|"full", padding?, body: [Node...] }`（上限 `4000` 节点 / `16` 层深度 / 单表 `500` 行）。
`ctx` 暴露 `{ plugin, values, logs, tasks, workspace, page }`：
- **`ctx.page`（v2.8）**：`{ id, mountId, isFirstRender }` — 每次打开或切回插件标签页时 `mountId` 自增，该次挂载的首帧渲染 `isFirstRender` 为 `true`，后续普通重渲染为 `false`。
- **`ui.drawer` / `ui.dialog` 生命周期约定（v2.8）**：节点需常驻在 `ui.page.body` 顶层且 `id` 固定；内置右上角 `✕` 关闭按钮；支持 **`mask?: boolean`**（默认 `true`；设为 `false` 为非模态抽屉，不遮黑、不拦截背景表格或顶部标签页点击）、**`attach?: "edge" | "floating"`**（非模态默认 `"edge"` 紧贴边缘无外缝；`"floating"` 为带留白圆角浮卡）、**`belowTabs?: boolean`**（动态按页面首个 `ui.tabs` 下边界定位，有 `subtitle` 也无需手试像素）、**`topOffset?: number`**（相对插件页视口顶边 px）、**`inset?: { top?, right?, bottom?, left? }`**（支持四边精确偏移，调 `bottom` 可控短抽屉高度）与 **`closeOnOutsideClick?: boolean`**（非模态默认 `false`）。关闭与切页均自动派发 `closeEvent`（`payload` 为 `{ id, open: false, reason: "dismiss" | "escape" | "outside" | "page_leave" }`），同 `id` 再次 `open: true` 可稳定重开，切页回来零闪烁。

- **富节点单元格 & KV（v2.7+）**：
  - `table.rows[].cells[col]` 与 `kv.items[].value` 不仅宽容转换标量（`string | number | boolean | null`），更**原生支持任意 UI 节点或节点数组**（`Node | Node[]`）！例如：
    ```js
    cells: {
      app: ui.row([ui.icon("globe", { tone: "accent" }), ui.text("10.66.66.2:32778", { mono: true })]),
      verdict: [ui.badge("Shiro: 85", "success"), ui.badge("Apache: 72", "info")],
      score: ui.progress(85, { tone: "success" }),
    }
    ```
  - 传入对象/数组时严格按 `PluginUiNode` schema 校验，`check_plugin` 会准确拦截任何非法节点类型或字段。
- **高级表格能力（v2.7+）**：
  - 列定义支持 `width`、`mono`、`align: "start" | "center" | "end"`、`sortable?: true`（点击表头自动升/降序排序，或触发 `sortEvent`）、`noWrap?: true`（单元格多节点保持单行裁剪不折行）。
  - 表格支持 `compact?: true`、`selectable: "single" | "multi"` + `selectedIds`、`selectEvent`、`doubleClickEvent`、`maxHeight`；行样式优先级为 **`selected`（含左侧 3px accent 竖条）> `hover` > `rows[].tone`**。
  - 表格操作列自动表头：行声明 `action` 或 `table.rows[].actions?: RowAction[]`（每项支持 `{ id, label, variant?, icon?, tooltip?, confirm?, payload? }`）且未手写 `key: "actions"` 列时自动在右侧追加 `"操作"` 表头。
- **自由布局与可交互容器（v2.7+）**：
  - `ui.row` / `ui.col` / `ui.flow`（自动换行流式布局） / `ui.spacer` / `ui.grid` / `ui.split` / `ui.scroll` / `ui.box` / `ui.card` / `ui.tabs` / `ui.collapse`：
    - `box` / `card` / `stat` 支持 `event`/`onClick`、`payload`、`selected?: true`、`hoverable?: true`、`tone`、`tooltip`（可直接构造可点击卡片列表、KPI 筛选卡与主从视图）。
    - `box` 支持 `direction`、`gap`、`padding`、`align`、`justify`、`wrap`、`bordered`、`surface`、`fill`、`width`/`minWidth`/`maxWidth`/`height`/`minHeight`/`maxHeight`、`radius`。
    - `text` 支持 `muted`、`mono`、`tone`、`size`、`bold`、`truncate`、`copyable`、`tooltip`。
- **交互控件与 `stateKey` 自动持久化**：
  - 统一事件别名：`event` / `changeEvent` / `submitEvent` / `onChange` / `onClick` / `onSubmit`（缺省自动回落到控件 `id`）。
  - `input`、`switch`、`checkbox`、`slider`、`radioGroup`、`select`、`segmented`、`tabs` 均支持可选 `stateKey`，自动持久化到 `.floatsuite/data/<plugin-id>/.ui-state.json`。
  - `button` 支持 `variant`（`primary | outline | ghost | danger`）、`icon`、`iconOnly`、`tooltip`、`loading`、`disabled`、`confirm`。
- **内置图标体系与专业视图（v2.7+）**：
  - `ui.icon(name, { size?, tone?, tooltip? })` 及 `button`/`badge`/`heading`/`stat`/`link`/`tree` 的 `icon` 字段支持精选语义图标：`search`、`refresh`、`play`、`pause`、`stop`、`trash`、`copy`、`send`、`shield`、`globe`、`terminal`、`plus`、`minus`、`filter`、`code`、`eye`、`eye-off`、`external`、`link`、`check`、`close`、`warning`、`info`、`alert`、`sparkle`、`plug`、`database`、`folder`、`file`、`history`、`settings`、`edit`、`save`、`pin`、`zap`、`table`、`compare`、`upload`、`more`、`bell`。
  - **`ui.dialog(id, { title, subtitle?, open, width?, closeEvent?, body, footer })`**：原生模态弹窗（支持表单、详情预览、自定义底部按钮）。
  - **`ui.diff(left, right, { title?, leftTitle?, rightTitle?, maxHeight? })`**：行级差异对比（高亮新增/删除/未变行，带统计徽标）。
  - **`ui.tree(id, items, { selectedId?, selectEvent?, maxHeight? })`**：可展开/折叠的层级树（站点路径、资产树、配置树）。
  - **`ui.barChart(items, { title?, max?, showValues? })`**：轻量交互式分布条/柱状图（每项支持 `label`, `value`, `display?`, `tone?`, `event?`, `payload?`）。
  - **`ui.taskList(opts?)`**：零样板渲染当前插件后台任务进度、取消与清理按钮。
  - **`ui.httpView(reqOrRes, opts?)`**：HTTP 报文高亮预览，自带右键「保存为 Request / 发送到下游 / AI / cURL / 其他插件」。
- **`floatsuite.ui.*` 全量构建器（SDK v2.8 · 完整覆盖 `cpui 0.4.3`，详细签名与选型见 `~/.floatsuite/docs/PLUGIN_UI_DESIGN.md`）**：
  - **布局/容器**：`ui.page` · `ui.row` · `ui.col` · `ui.flow` · `ui.spacer` · `ui.grid` · `ui.split` · `ui.card` · `ui.box` · `ui.scroll` · `ui.collapse` · `ui.accordion` · `ui.divider`
  - **导航/浮层**：`ui.tabs` · `ui.drawer`（别名 `ui.sheet`）· `ui.dialog` · `ui.dropdown` · `ui.popover` · `ui.hoverCard` · `ui.breadcrumb` · `ui.pagination` · `ui.steps`
  - **表单/输入**：`ui.button` · `ui.input` · `ui.numberInput` · `ui.checkbox` · `ui.switch` · `ui.slider` · `ui.rangeSlider` · `ui.radioGroup` · `ui.select` · `ui.combobox` · `ui.segmented` · `ui.toggleGroup` · `ui.datePicker` · `ui.timeInput` · `ui.colorPicker`
  - **展示/数据/安全专属**：`ui.table` · `ui.reorderable` · `ui.httpView` · `ui.diff` · `ui.tree` · `ui.barChart` · `ui.taskList` · `ui.stat` · `ui.link` · `ui.icon` · `ui.text` · `ui.heading` · `ui.badge` · `ui.alert` · `ui.code` · `ui.kv` · `ui.progress` · `ui.spinner` · `ui.skeleton` · `ui.kbd` · `ui.image` · `ui.avatar` · `ui.tags` · `ui.empty` · `ui.markdown` · `ui.requestContext` · `ui.refresh()`。

---

## 6. `globalThis.floatsuite` 原生 API 参考

### 6.1 主动网络：`floatsuite.http` / `fetch()` / `floatsuite.net` / `floatsuite.dns`

- **请求方法**：
  - 抛错版（默认 `throwOnError: true`）：`request(opts)`、`get(url, opts?)`、`post(url, body?, opts?)`、`put`、`patch`、`delete`、`head`、`options`、`raw(opts)`
  - 不抛错版（默认 `throwOnError: false`）：`tryRequest`、`tryGet`、`tryPost`、`tryPut`、`tryPatch`、`tryDelete`、`tryHead`、`tryOptions`、`tryRaw`
- **请求选项 `opts`**：
  `url`（或 `{ scheme, host, port, path, query }`）、`method`、`headers`、`params`（query 对象）、`json`、`form`（`application/x-www-form-urlencoded`）、`body`、`cookies`（Cookie 对象）、`auth`（`{ bearer }` 或 `{ username, password }` 或 `{ basic: [u, p] }`）、`proxy`（`"upstream" | "direct" | "self" | false | true | "http://..." | "socks5://..."`）、`timeoutMs`（默认 `10000`）、`readIdleTimeoutMs`（默认 `2000`，`0` 关闭空闲截断）、`retries`（`0..5`）、`retryDelayMs`（默认 `250`）、`throwOnError`、`followRedirects`、`maxRedirects`、`insecure`（默认 `true`）、`sni`、`connectHost`、`autoContentLength`、`recordToHistory` / `recordHistory`、`historyTags`、`decompress`（默认 `true`）、`maxResponseBytes`。
- **增强响应对象 `HttpResponse`**：
  - 属性：`ok`, `status`, `statusText`, `httpVersion`, `url`, `durationMs`, `headers`, `headersList`, `body`, `bodyBytes`, `bytes`（`bodyBytes` 别名）, `rawHead`, `rawBytes`, `raw`（完整 UTF-8 报文，可直接交给 `httpView`）, `cookies`（解析后的 `Set-Cookie` 对象）, `setCookies`, `contentType`, `title`, `redirects`（每跳含 `status`, `location`, `setCookies`）, `truncated`, `error`
  - 方法：`header(name)`, `headersAll(name)`, `text()`, `json(fallback?)`
- **会话客户端与辅助工具**：
  - `floatsuite.http.client(defaults?)`：返回带自动 Cookie Jar（`client.jar.{get,set,delete,clear,toHeader}`）的可复用客户端，支持 `baseUrl`、`headers`、`cookies`、`proxy`、`timeoutMs`、`retries`、`followRedirects`（跨 302 自动捕获并传递 `Set-Cookie`），提供 `.get/.post/.put/.delete/.patch/.head/.options/.request/.raw/.batch/.tryGet/.tryPost/.tryRequest/.setHeader/.setCookie/.cookies/.clearCookies/.extend`。
  - `floatsuite.http.parseRaw(raw)` / `buildRaw(req)` / `toCurl(req)` / `replay(reqOrHistoryOrId, overrides?)`
  - `floatsuite.http.batch(reqs, { concurrency?, delayMs?, defaults?, onResult?, onProgress?, task?, stopOnMatch?, recordToHistory? })`
- **原始非 HTTP 协议、DNS、TLS 与下游代理流转**：
  - `floatsuite.net.{tcpSend, tlsSend, udpSend, probePort}`（仅用于非 HTTP 原始协议探测）
  - `floatsuite.dns.lookup(host)`
  - **`floatsuite.tls.certInfo(host, port?)` / `certInfo({ host, port?, sni?, proxy?, timeoutMs? })`**（SDK v2.6）：抓取目标站点 TLS 叶子证书，返回 `{ host, port, subject, subjectCn, issuer, issuerCn, sans, sha256, sha1, serialHex, notBefore, notAfter, selfSigned, chainLength, derBase64, durationMs }`（自动兼容自签名证书）
  - **`floatsuite.downstream`（下游代理流转，按需调用，不自动镜像主代理流量）**：
    - `floatsuite.downstream.list()`：返回 `proxy.toml` 中全部下游代理列表 `Array<{ name, enabled, isDefault, kind, host, port, url, displayAddr, username, password, note }>`（只读，`render()` 可用）
    - `floatsuite.downstream.default()`：返回当前启用中的默认下游对象，若用户选择了「无（不默认流转）」或已禁用则返回 `null`（只读，`render()` 可用）
    - `floatsuite.downstream.get(name)`：按名称（大小写不敏感）获取指定下游代理配置对象或 `null`（只读，`render()` 可用）
    - `floatsuite.downstream.forward(req, nameOrOpts?)`：按需将请求（支持 hook `req`、`history.get(id)`、`{ url, method?, headers?, body? }`、`{ scheme, host, port, raw }` 或 URL 字符串）转发到指定名称或默认下游代理；`nameOrOpts` 支持 `"xray"` 或 `{ name?, timeoutMs?, followRedirects?, insecure?, recordToHistory? }`；不抛异常，返回 `{ ok, forwarded, downstream, proxyUrl, url, status, statusText, durationMs, error }`（亦可直接配合 `floatsuite.http.get(url, { proxy: "downstream" })` / `{ proxy: "downstream:xray" }` 或 `floatsuite.exec("sqlmap", ["--proxy", ds.url, ...])` 使用）

### 6.2 跨池共享内存缓存：`floatsuite.cache`（SDK v2.6，热路径安全）

> **跨 4 池零磁盘 IO 共享**：`onRequest` / `onResponse` / `render` / `onEvent` / `onTask` 四个隔离 QuickJS 池共享同一份 Rust 宿主内存缓存（按插件隔离，切换工作区自动清空，单插件最多 `4,096` 个 key、单值上限 `256 KiB`）。微秒级读写、不碰磁盘，特别适合在代理热路径做主机去重与跨池共享已知状态。

- `floatsuite.cache.get(key, defaultValue?)` / `has(key)` / `keys(prefix?)` / `size()`（只读，含 `render` / `onSearch` 在内全部钩子可用）
- `floatsuite.cache.set(key, value, ttlMs?)`（支持可选 `ttlMs` 自动过期）
- `floatsuite.cache.setIfAbsent(key, value, ttlMs?)` → 原子判断并写入，首次命中返回 `true`，已存在且未过期返回 `false`（代理热路径去重推荐）
- `floatsuite.cache.incr(key, delta = 1, ttlMs?)` → 原子计数并返回最新数值
- `floatsuite.cache.delete(key)` / `clear()`

### 6.3 插件独立存储目录：`floatsuite.data`（`.floatsuite/data/<plugin-id>/`）

> **隔离与跨池可见契约**：每个插件在当前工作区下独占一个沙箱目录 `<workspace>/.floatsuite/data/<plugin-id>/`（按工作区隔离、禁止 `..`/符号链接逃逸，单文件上限 `16 MiB`）。插件可自由选择存 JSON、JSONL、TXT、CSV、二进制文件，或用内置 SQLite 能力在自己目录内建任意 `.db` 库（无共享 `data.db`，无强制表名前缀）。所有写操作在全部 4 个执行池间立即可见，并自动刷新打开中的插件页；`render()` / `onSearch()` 中仅允许只读操作。

- **目录与文件 API**：
  - `floatsuite.data.dir()` → 返回工作区相对目录（如 `".floatsuite/data/my-plugin"`）
  - `exists(relPath)` / `stat(relPath)` → `{ exists, isFile, isDir, size, modifiedAt } | null`
  - `list(relDir?)` → `Array<{ name, path, isDir, size, modifiedAt }>`
  - `mkdir(relDir)` / `remove(relPath)`（别名 `delete`） / `clear()`
  - `readText(relPath)`（别名 `read`） / `writeText(relPath, text)`（别名 `write`，原子写） / `appendText(relPath, text)`（别名 `append`）
  - `readBytes(relPath)` → `Uint8Array | null` / `writeBytes(relPath, bytes)`
- **JSON / JSONL 便捷助手**：
  - `readJson(relPath, defaultValue?)` / `writeJson(relPath, value, { pretty?, space? }?)`
  - `appendJsonl(relPath, value)` / `readJsonl(relPath, { limit?, offset?, reverse? }?)`
- **插件专属 SQLite 能力（`floatsuite.data.sqlite(relPath = "store.db")`）**：
  - 在 `<workspace>/.floatsuite/data/<plugin-id>/<relPath>` 打开 WAL 模式 SQLite 数据库（点击侧栏该 `.db` 文件可直接用内置只读 SQLite 预览器查看），表名完全由插件自定（仅禁用 `ATTACH`/`DETACH`/`LOAD_EXTENSION` 保沙箱，单次查询上限 `20,000` 行 / `5s`）。
  - 返回句柄：`{ path, exec(sql, params?), query(sql, params?), queryOne(sql, params?), tables(), transaction(fn) }`（`params` 支持 `?` 数组或 `{ name: val }` 命名参数）。

### 6.4 工作台联动、后台任务与渗透工具库

- **后台任务（SDK v2.5 增强）**：
  - `floatsuite.task.spawn(name, payload?, { title?, timeoutMs?, dedupeKey?, ref? })` → 返回任务摘要（`ref` 与 `dedupeKey` 相互独立，互不覆盖）；
  - `floatsuite.task.{list, get}` 与 `render(ctx).tasks[i]` 均暴露 `{ id, pluginId, name, title, ref, payload, status, progress, total, message, logs, createdAtMs, startedAtMs, finishedAtMs, error, result }`：
    - `status` 为规范小写枚举：`"queued" | "running" | "done" | "error" | "cancelled"`；
    - `logs` 为有界环形缓冲（保留最近 50 条 `task.log()` 输出）；
  - `onTask(name, payload, task)` 中：`task.ref` 可读；`task.progress(done, total, msg?, { force?: true })` 传 `{ force: true }` 立即刷新 UI 不受 120ms 节流；终态（`done`/`error`/`cancelled`）保证永不被节流丢弃。
  - `floatsuite.task.{cancel, cancelAll, clearFinished}`、`floatsuite.sleep(ms)`
- **工作台联动**：
  - `floatsuite.repeater.open(spec)`：支持传 URL 字符串、`{ url, params?, cookies?, json?, form?, headers?, method? }`、`{ raw, scheme?, host?, port? }`、或 `req` / `history.get(id)` 对象（完整支持多值数组 Header）。
  - `floatsuite.history.{query, get, count, addTag, setTags, setNote, appendNote}`（`query`/`get` 均返回 `.note`；`setNote(id, note)` 与 `appendNote(id, text, sep = "; ")` 原子写入 SQLite + FTS5 全文索引并即时刷新 History 表格 `Note` 列与详情备注框）
  - `floatsuite.notice.push({ key?, title?, message, tone?, sticky?, durationMs?, progress?, badge?, countUnread?, onClick?, actions? })`、`floatsuite.notice.update(key, patch)`、`floatsuite.notice.dismiss(key)`、`floatsuite.notice.clear()`、`floatsuite.notify(msg, tone?, opts?)`
    - **通知点击跳转（`onClick` / `target` / `navigate`）**：点击右下角弹窗或通知中心任意卡片时自动标记已读、收起面板并跳转：
      - **默认行为**：插件发出的通知未显式指定 `onClick` 时，点击卡片**默认跳转到该插件的独立 UI 页**（无 `render` 钩子时跳转到插件管理并选中该插件）；传 `onClick: false` 或 `"none"` 可禁用跳转。
      - **支持的跳转目标**（可用于通知卡片 `onClick`、`notice.update(..., { onClick | clearOnClick: true })`、`notify(msg, tone, { onClick })` 以及按钮 `actions[].target`）：
        - `"plugin"` 或 `{ type: "plugin", pluginId?, event?, payload? }`：打开插件 UI 页（省略 `pluginId` 为当前插件），若指定 `event` 则自动派发 `onEvent(event, payload, ctx)` 以聚焦具体漏洞/条目；
        - `"history"` 或 `{ type: "history", id?, search?, method?, statusClass? }`：打开 `history.flow`（可选筛选并直接选中指定 `id` 流量）；
        - `"proxy"`：打开 `stream.proxy`；
        - `"plugins"` 或 `{ type: "plugins", pluginId? }`：打开插件管理页；
        - `"site"` 或 `{ type: "site", path? }`：打开 `.floatsuite/site` 或其下指定节点；
        - `{ type: "file", path }`：打开工作区相对路径文件（如 `.floatsuite/requests/001.http`）；
        - `"database"` 或 `{ type: "database", path?, table? }`：打开 SQLite 预览器并可选定位表；
        - `"settings"` 或 `{ type: "settings", section?: "ai" | "proxy" | "workbench" | "plugins" }`：打开设置页；
        - `{ type: "event", actionId, payload?, openPage?: true }`：派发 `onEvent("notice:" + actionId, { noticeId, key, actionId, payload }, ctx)`（`openPage: true` 时先打开插件页）。
      - `actions` 按钮除默认触发 `onEvent("notice:" + id)` 外，也可直接传 `target` / `onClick` 一步跳转（如 `{ label: "查看流量", target: { type: "history", id: 42 } }`）。
  - `floatsuite.badge.set(count | text | { count?, text?, tone? }, tone?)`、`floatsuite.badge.clear()`、`floatsuite.clipboard.{read, write}`、`floatsuite.terminal.run(cmd, opts?)`
- **本机命令、工作区文件 SDK（`floatsuite.workspace`）、自由文件、环境与目录包资源**：
  - **`floatsuite.workspace.*`（SDK v2.9，工作区沙箱文件系统，推荐用于将测绘报告 / JSON / `.http` / 导出文件直接保存到当前工作区）**：
    - 严格限制在当前打开的工作区目录内（拒绝 `..`、外部绝对路径与符号链接逃逸，禁止写入 `.floatsuite/history.flow*` / `stream.proxy` / `config/` / `ca/` / `chat/`；单文件上限 `32 MiB`；`render()` 中仅允许只读；`check_plugin` 沙箱自动挂载临时隔离工作区）。
    - `floatsuite.workspace.root()` → `string | null` / `name()` → `string | null`
    - `exists(relPath)` → `boolean` / `stat(relPath?)` → `{ exists, isFile, isDir, size, modifiedAt, relativePath } | null`
    - `readText(relPath)`（别名 `read`） / `readBytes(relPath)` → `Uint8Array` / `readJson(relPath, defaultValue?)`
    - `writeText(relPath, content, { overwrite?: true, createDirs?: true }?)`（别名 `write`，原子写）→ `{ path, relativePath, bytes }`
    - `writeBytes(relPath, bytes, opts?)` / `writeJson(relPath, value, { pretty?: true, overwrite?: true, createDirs?: true }?)` → `{ path, relativePath, bytes }`
    - `appendText(relPath, content)`（别名 `append`） / `mkdir(relDir)` / `remove(relPath, { recursive?: false }?)`（别名 `delete`）
    - `list(relDir?, { recursive?: false, maxDepth?: 6, maxEntries?: 500 }?)` → `Array<{ name, path, relativePath, isFile, isDir, size, modifiedAt }>`（递归时自动跳过 `.git` / `node_modules` / `target`）
    - `open(relPath)` → 刷新侧栏文件树并立即在 FloatSuite 编辑器标签页中打开该工作区文件（如写入 `reports/api-map.md` 后直接 `floatsuite.workspace.open("reports/api-map.md")`）。
  - `floatsuite.exec(program, args?, opts?)`、`floatsuite.shell(command, opts?)`（**⚠️ 慎用 · 故意开放**，完整参数、安全管控与示例见 **§6.7**）
  - `floatsuite.home.*`（**跨工作区插件家目录** `~/.floatsuite/plugin-home/<plugin-id>/`，完整 API 与与 `floatsuite.data` 区别见 **§6.8**）
  - `floatsuite.file.{readText, readBytes, readLines, readJson, writeText, writeBytes, appendText, exists, stat, list, mkdir, remove}`（自由本机文件 IO，单文件上限 `64 MiB`）
  - `floatsuite.env.{get, all, workspaceDir, pluginDir, pluginHomeDir, proxyAddr, os, arch}`
  - `floatsuite.bundle.{readText, readBytes, readJson, exists, list, writeText, writeBytes}`（沙箱限当前 `.plugin/` 内，单文件上限 `16 MiB`，禁止覆写入口 `index.js`）
- **加解密、编解码、压缩、HTTP 工具与日志**（输入均支持 `string | Uint8Array | ArrayBuffer`）：
  - `floatsuite.crypto`：
    - 哈希/HMAC/KDF：`md5` / `sha1` / `sha256` / `sha512` / **`sm3`**（hex）及对应字节版 `md5Bytes` / `sha1Bytes` / `sha256Bytes` / `sha512Bytes` / **`sm3Bytes`**（`Uint8Array`）、`murmur3(data, seed?)`、`hmacSha1` / `hmacSha256` / `hmacSha512(key, data)`、`pbkdf2Sha256(password, salt, iterations, keyLen)`、`randomBytes(n)`、`uuid()`、`randomString(len, charset?)`
    - 对称加密：`aesCbcEncrypt` / `aesCbcDecrypt`、`aesEcbEncrypt` / `aesEcbDecrypt`、`aesGcmEncrypt` / `aesGcmDecrypt`、**`sm4EcbEncrypt` / `sm4EcbDecrypt`**、**`sm4CbcEncrypt` / `sm4CbcDecrypt`**、**`desEcbEncrypt` / `desEcbDecrypt`**、**`desCbcEncrypt` / `desCbcDecrypt`**、**`tripleDesEcbEncrypt` / `tripleDesEcbDecrypt`**、**`tripleDesCbcEncrypt` / `tripleDesCbcDecrypt`**（3DES 兼容 16B 双钥与 24B 三钥）
    - 非对称与国密 SM2：**`rsaGenerateKeyPair(bits = 2048)`**、`rsaEncrypt(pubPem, data, { padding?: "pkcs1" | "oaep-sha256" | "oaep-sha1" }?)`、`rsaDecrypt(privPem, cipher, opts?)`、`rsaSign(privPem, data, { hash?: "sha256" | "sha1" | "sha512" }?)`、`rsaVerify(pubPem, data, sig, opts?)`（同时兼容 SPKI/PKCS#1 公钥与 PKCS#8/PKCS#1 私钥 PEM）；**`sm2GenerateKeyPair()`**、`sm2Encrypt(pubHexOrPem, data, { mode?: "c1c3c2" | "c1c2c3", der?: false }?)`、`sm2Decrypt(privHexOrPem, cipher, opts?)`、`sm2Sign(privHexOrPem, data, { userId?, der? }?)`、`sm2Verify(pubHexOrPem, data, sig, opts?)`
    - 动态口令：**`hotp(secretBase32, counter, { digits?: 6, algorithm?: "sha1" | "sha256" | "sha512" }?)`** → `{ code, counter }`、**`totp(secretBase32, { digits?: 6, period?: 30, algorithm?, timestampMs? }?)`** → `{ code, remainingSecs, period, step }`
  - `floatsuite.archive`（跨平台安全归档工具，严格防 Zip-Slip / 路径穿越 / 符号链接逃逸，默认上限 `2000` 文件 / `128 MiB`）：`listZip(zipPath)`、`unzip(zipPath, destDir, { stripComponents?, maxFiles?, maxBytes? }?)`、`untarGz(tarGzPath, destDir, opts?)`、`zip(srcPath, destZipPath, opts?)`
  - `floatsuite.dialog`（原生系统文件/目录选择对话框，仅允许在 `onEvent` / `onAction` / `onTask` 中调用；`check_plugin` 可用 `test_dialog` 模拟）：`openFile({ title?, defaultDir?, filters?: [{ name, extensions }] }?)` → `string | null`、`openFiles(opts?)` → `string[]`、`openFolder(opts?)` → `string | null`、`saveFile({ title?, defaultDir?, defaultName?, filters? }?)` → `string | null`
  - `floatsuite.diff.open(left, right, { title?, leftTitle?, rightTitle? }?)`：打开工作台原生虚拟化差异对比弹窗
  - **Node 轻量纯 JS 兼容垫片**：内置全局 **`globalThis.Buffer`**（基于 `Uint8Array` + 原生 `floatsuite.encoding` 实现 `from`/`alloc`/`concat`/`toString("utf8"|"hex"|"base64"|"base64url"|"latin1"|"ascii")`/`readUInt*`/`writeUInt*` 等），并允许直接 `import` / `require` 虚拟纯 JS 模块 `"node:buffer"`/`"buffer"`、`"node:path"`/`"path"`、`"node:url"`/`"url"`。
  - `floatsuite.encoding`：`base64Encode` / `base64UrlEncode` / `hexEncode`、`base64Decode` / `base64UrlDecode` / `hexDecode`、`utf8Encode` / `utf8Decode`、`urlEncode` / `urlDecode`、`htmlEncode` / `htmlDecode`、`unicodeEncode` / `unicodeDecode`、`jwtDecode(token)`
  - `floatsuite.compress`：`gzipCompress` / `gzipDecompress`、`deflate` / `inflate`、`brotliCompress` / `brotliDecompress`（解压上限 `32 MiB`）
  - `floatsuite.httpUtil`：`parseUrl`、`parseQuery`、`buildQuery`、`parseCookies`、`parseSetCookie`、`parseRawHttp`、`buildRawHttp`、**`faviconHash(bytes)`**（SDK v2.6，Shodan / FOFA 标准有符号 MurmurHash3 图标指纹）
  - `floatsuite.log.{info, warn, error}`

### 6.5 宿主 AI 能力与多步自主 Agent（`floatsuite.ai.*`，SDK v2.9）

> **凭据隔离与配置借用**：插件直接复用用户在 FloatSuite「设置 → AI」（`~/.floatsuite/config/ai.toml`）中配置的 Endpoint、API Key、模型档位（`[[models]]`）与上游代理规则。插件**永远无法读取原始 `api_key` 或覆盖 `baseUrl`**，但可读取脱敏后的模型列表并在插件设置页让用户按场景自选模型与思考强度（如批量初筛用快模型、深度测绘用强推理模型）。

- **配置查询与下拉选项（只读内存查询，允许在 `render(ctx)` 中直接调用）**：
  - `floatsuite.ai.isConfigured()` → `boolean`
  - `floatsuite.ai.config()` → `{ configured, baseUrlHost, defaultModel, defaultReasoning, defaultTemperature, defaultMaxTokens, defaultContextWindow, defaultMaxToolRounds, models: ModelInfo[] }`（每项 `ModelInfo` 含 `{ id, name, isDefault, source: "profile"|"default"|"discovered", contextWindow, maxOutputTokens, inputText, inputImage, reasoningEnabled, reasoningLevels }`）
  - `floatsuite.ai.listModels()` → `ModelInfo[]`
  - `floatsuite.ai.modelOptions({ includeDefault?, defaultLabel? }?)` → `Array<{ value, label }>`，可直接传给 `ui.select` / `ui.combobox`（默认首项为 `{ value: "", label: "跟随全局默认 (...)" }`）
  - `floatsuite.ai.reasoningOptions(modelId?, { includeDefault?, defaultLabel? }?)` → `Array<{ value, label }>`，按所选模型的 `reasoningLevels` 生成思考强度选项（含 `""` 跟随默认与 `"none"` 关闭思考）
- **模型调用（禁止在 `render` / `onRequest` / `onResponse` / `onSearch` 中调用；强烈推荐在 `onTask` 中执行，自动继承任务取消信号与超时预算）**：
  - 通用配置覆盖字段（均可省略，省略则继承用户全局/模型 Profile 配置）：`{ model?, reasoning?, temperature?, maxTokens?, timeoutMs?, throwOnError? }`。若 `model` 匹配用户在 `ai.toml` 中配置的 `[[models]]`（按 `id` 或 `name`），会自动继承该 Profile 的 `max_output_tokens` 与 `reasoning_levels` API 映射值；400 参数差异（`max_tokens` ↔ `max_completion_tokens`、`stream_options`、`reasoning_effort`、`response_format`、`temperature`）由宿主自动兼容重试。
  - **`floatsuite.ai.chat(opts)`**（也支持简写 `chat(prompt, opts?)`）：
    - 参数：`{ system?, prompt?, messages?, tools?, toolChoice?, responseFormat?: "json" | object, model?, reasoning?, temperature?, maxTokens?, timeoutMs?, throwOnError?, onDelta?(ev) }`
    - **实时流式输出 `onDelta(ev)`**：底层按 SSE 增量解码，每收到思考/正文 token 立即回调 `ev = { type: "reasoning" | "content", delta, content, reasoning, model }`（非流式网关或 `DryRun` 也会回落派发一次 `onDelta`）。
    - 返回：`{ ok, content, reasoning, toolCalls: [{ id, name, arguments, parsedArgs }], finishReason, model, usage: { promptTokens, completionTokens, totalTokens }, elapsedMs, error }`
  - **`floatsuite.ai.json(opts)`**（结构化 JSON 抽取，自动启用 JSON 模式、剥离 Markdown 代码围栏并内置格式自修复重试）：
    - 参数：同 `chat` + `{ schema?, schemaName?, strict?, retries?: 1 }`
    - 返回：`{ ok, data, raw, reasoning, model, usage, elapsedMs, error }`
  - **`floatsuite.ai.agent(opts)`**（在 `onTask` 内运行自主多步 Tool-Calling Agent 循环，工具在插件自身沙箱内执行，支持**逐 token 实时流式输出 + 全生命周期步骤回调**）：
    - 参数：
      ```js
      let lastPaint = 0;
      floatsuite.ai.agent({
        model, reasoning, temperature, maxTokens, timeoutMs,
        system: "你是 Web JS 逆向与后端 API 测绘专家...",
        prompt: "测绘目标 URL 的真实后端 API 端点...",
        maxSteps: 12,                 // 默认 10，上限 40
        maxTotalTokens: 200000,       // 可选 token 预算保护
        maxToolResultChars: 24000,    // 单次工具返回截断上限（默认 24000）
        outputFormat: "json",         // "text" | "json"（为 "json" 时自动解析最终结论到 res.data）
        schema,                       // 可选 JSON Schema
        tools: [
          {
            name: "fetch_js",
            description: "抓取指定 URL 的 HTML/JS 内容",
            parameters: { type: "object", properties: { url: { type: "string" } }, required: ["url"] },
            execute(args, stepCtx) {
              const r = floatsuite.http.get(args.url, { timeoutMs: 15000 });
              return { status: r.status, body: r.text().slice(0, 30000) };
            },
          },
        ],
        // 实时逐 token 回调（配合 floatsuite.cache + ui.refresh 实现零磁盘 IO 打字机展示）
        onDelta(ev) {
          // ev = { step, maxSteps, type: "reasoning"|"content", delta, content, reasoning, model }
          floatsuite.cache.set("live_stream", {
            step: ev.step,
            reasoning: ev.reasoning,
            content: ev.content,
          }, 300000);
          const now = Date.now();
          if (now - lastPaint >= 120) {
            lastPaint = now;
            floatsuite.ui.refresh();
          }
        },
        // 全阶段步骤回调：phase = "llm" | "llm_done" | "tool" | "tool_result" | "done"
        onStep(info) {
          if (info.phase === "tool") {
            task.progress(info.step, info.maxSteps, `调用 ${info.toolName}`);
          } else if (info.phase === "tool_result") {
            task.log(`${info.toolName} (${info.elapsedMs}ms): ${info.toolOk ? "OK" : "ERR"}`);
          }
          floatsuite.ui.refresh();
        },
      })
      ```
    - `onStep(info)` 各阶段字段：
      - `"llm"`：`{ step, maxSteps, phase, usage }`
      - `"llm_done"`：`{ step, maxSteps, phase, content, reasoning, toolCallCount, finishReason, model, usage }`
      - `"tool"`：`{ step, maxSteps, phase, toolCallId, toolName, toolArgs, usage }`
      - `"tool_result"`：`{ step, maxSteps, phase, toolCallId, toolName, toolArgs, toolOk, resultPreview, elapsedMs, usage }`
      - `"done"`：`{ step, maxSteps, phase, content, contentPreview, reasoning, usage }`
    - 返回：`{ ok, content, data, reasoning, steps, toolHistory: [{ step, name, arguments, resultPreview, ok, elapsedMs }], messages, usage, model, stoppedReason: "completed"|"max_steps"|"token_budget"|"cancelled"|"error", error }`
  - **`floatsuite.ai.extractJson(text)`**：纯工具函数，从任意文本/代码块中提取并解析首个合法 JSON，返回 `{ ok, data, error }`。
- **离线校验（`check_plugin`）**：在 `DryRun` 沙箱中 `floatsuite.ai.*` 不会发真实请求；配合 `check_plugin` 的 `test_ai: [{ model?, match?, content?, json?, reasoning?, toolCalls?, error? }]`（按 FIFO 顺序消费）与 `test_http`，可完整离线回归 `ai.json` 与多步 `ai.agent` 工具循环。

### 6.6 浏览器引擎、Browser Console (CDP) 与 Moli 无头动态渲染（`floatsuite.browser.*`，SDK v2.10）

> **可见浏览器与无头引擎互补**：交互式抓包 / 登录态调试优先启动本机可见 Chrome / Edge / Brave（自动开启回环 CDP 端口并附着到 `.floatsuite/console.browser`）；后台无人值守批量渲染则可按需在「设置 → 浏览器」一键下载 Moli（`https://github.com/lexmount/moli`）至 `~/.floatsuite/bin/moli`。

- **状态查询（只读内存查询，允许在 `render(ctx)` 中直接调用）**：
  - `floatsuite.browser.isAvailable()` → `boolean`（Moli 是否已就绪）
  - `floatsuite.browser.status()` → `{ moliAvailable, moliPath, moliVersion, preferredBrowser, consoleConnected, activeCdpUrl, activeTargetId, activeTargetTitle, guiBrowsers: [{ id, name, path, isDefault }], all: [...] }`
  - `floatsuite.browser.list()` → 全部检测到的浏览器与 Moli 列表
- **可编程 CDP 会话（`floatsuite.browser.session(opts?)`，禁止在 `render` 中调用，推荐在 `onTask` / `onEvent` / `onAction` 中使用）**：
  - 参数：`{ mode?: "active" | "moli" | "cdp", cdpUrl?, targetId?, proxy?: "self" | "none" | string }`
    - `mode: "active"`（默认）：直接复用工作台 `console.browser` 当前已连接的可见 Chrome/Edge 或 Moli 实例，且执行记录实时镜像到 `console.browser`；
    - `mode: "moli"`：为此会话拉起一个隔离托管的 `moli serve` CDP 后台实例（调用 `session.close()` 或会话释放时自动退出，传 `proxy: "self"` 自动走 FloatSuite 代理）；
    - `mode: "cdp"`：连接任意显式 `cdpUrl`（如 `http://127.0.0.1:9222`）。
  - 返回会话句柄：
    - `session.targets()` → `[{ id, title, url, isActive }]`
    - `session.useTarget(targetId)` → `boolean`
    - `session.newTab(url?)` → `{ id, title, url }`
    - `session.goto(url, { timeoutMs? }?)` → `{ ok, url }`
    - `session.eval(js, { awaitPromise?, timeoutMs? }?)` → `{ ok, value, valueType, exception, consoleLogs, dialogs, elapsedMs }`（支持顶层 `await`、调用页面前端签名函数、读取运行时状态）
    - `session.fetch(url, { method?, headers?, body?, transport?: "fetch" | "xhr", preScript?, timeoutMs? }?)` → `{ status, statusText, headers, body, elapsedMs }`（在页面上下文中执行 `fetch(..., { credentials: "include" })` 或 `transport: "xhr"` 触发页面 `XMLHttpRequest.prototype` Hook，复用真实 Cookie / 登录态与动态令牌）
    - `session.cdp(method, params?)` → 任意原生 CDP 命令（如 `Network.getCookies`、`Page.captureScreenshot`）
    - `session.close()` → 关闭托管 Moli 并释放会话
- **无头动态渲染抓取（`floatsuite.browser.fetch(url, opts?)` / 别名 `render`，禁止在 `render` / `onRequest` / `onResponse` 中调用，推荐在 `onTask` 中执行）**：
  - 参数：`{ format?: "markdown" | "semantic_tree_text" | "json" | "html" | "screenshot" | "screenshot_full", wait?: "done" | "networkidle" | "domstable", waitSelector?, eval?, traceNetwork?, headers?, proxy?: "self" | "upstream" | "direct" | string, useProxy?: boolean, insecure?, timeoutMs?, delayMs?, withFrames?, disableJs?, resources?, throwOnError? }`
  - 传入 `proxy: "self"` 或 `useProxy: true` 时，自动挂载 FloatSuite 本机代理并忽略 MITM 证书校验，浏览器执行 SPA 触发的全部 XHR/Fetch 自动落入 `history.flow`；`format: "json", traceNetwork: true` 可同时拿到 `network` 请求轨迹。
  - 返回：`{ ok, engine: "moli", format, status, finalUrl, title, content, html, headers, network, screenshotBase64, elapsedMs, error }`
- **拉起本机可视化代理浏览器（`floatsuite.browser.openGui(url?, { browser?, useProxy? }?)` / 别名 `open`）**：
  - 以独立临时 Profile 拉起用户指定（或默认）的本机 Chrome / Edge / Brave / Chromium 窗口，自动挂载 FloatSuite 代理并自动开启回环 CDP 附着到 `console.browser`。
- **离线校验（`check_plugin`）**：在 `DryRun` 沙箱中 `floatsuite.browser.session()` 返回确定性离线桩会话，配合 `test_browser: [{ url?, status?, finalUrl?, title?, content?, html?, network?, screenshotBase64?, error? }]` 可离线回归 `browser.fetch` 与 `browser.session`。

### 6.7 本机命令执行（`floatsuite.exec` / `floatsuite.shell` · ⚠️ 慎用 / 故意开放）

> **⚠️ 高风险能力声明（慎用 · 故意开放）**：FloatSuite **故意**向受信任工作区的插件开放本机进程执行能力，方便插件无缝调用用户本机已安装的外部 CLI / 工具链（如 `java -jar`、`python3`、`nuclei`、`sqlmap`、`openssl` 等），而无需把不透明二进制文件塞进插件包。
> - **全局热开关**：由 `~/.floatsuite/config/plugins.toml` 的 `[runtime].allow_exec` 控制（默认 `true`），用户可随时在 **设置 → 插件控制 → 高危宿主能力开关** 一键关闭，保存后即刻生效无需重启；
> - **透明标识**：调用 `floatsuite.exec` / `floatsuite.shell` 的插件在插件商店与 5 层验真报告中会自动标注红色 **`本机命令 · 慎用`** 能力徽章与风险提示；
> - **防注入原则**：优先使用 `floatsuite.exec(program, args, opts)` 以参数数组直传（不经 Shell 解析），仅在确实需要管道/重定向时再使用 `floatsuite.shell(command, opts)`，且严禁把不可信流量字段直接拼进 Shell 字符串。

- **状态检查与工具探测**：
  - `floatsuite.exec.isAllowed()`（别名 `floatsuite.shell.isAllowed()`）→ `boolean`（纯内存只读查询，**允许在 `render(ctx)` 中调用**，用于检测用户是否开启了 `runtime.allow_exec`，关闭时在 UI 中给出清晰引导）
  - `floatsuite.exec.which(program)` → `string | null`（跨平台在 `PATH` 与 Windows `PATHEXT` 中查找可执行文件完整路径，亦支持绝对/`~/` 路径；禁止在 `render` / `onSearch` 中调用；`DryRun` 下返回 `"/dry-run/bin/<program>"`）
- **命令执行 API（禁止在 `render` / `onSearch` / `onRequest` / `onResponse` / 模块顶层调用；强烈推荐在 `onTask` 中执行，亦可短时在 `onEvent` / `onAction` 调用）**：
  - `floatsuite.exec(program, args?, opts?)`：`args` 为字符串/数字参数数组（可选省略直接传 `opts`）。
  - `floatsuite.shell(command, opts?)`：Unix 下经 `sh -c <command>`、Windows 下经 `cmd /C <command>` 执行（Windows 自动加 `CREATE_NO_WINDOW` 不弹黑框）。
  - **可选参数 `opts`**：
    - `cwd?: string`：工作目录（支持绝对路径、`~/` 或相对当前工作区路径；可传 `floatsuite.home.dir()`；默认当前工作区根目录）
    - `env?: Record<string, string>`：附加环境变量
    - `stdin?: string | Uint8Array | ArrayBuffer`：写入子进程标准输入后自动关闭
    - `timeoutMs?: number`：超时毫秒数（默认 `30_000`，范围 `20..1_800_000`，同时受当前钩子/任务剩余预算约束）
    - `maxOutputBytes?: number`：`stdout` / `stderr` 各自捕获上限（默认 `8 MiB`，硬上限 `64 MiB`）
  - **返回对象**：
    - `{ ok: boolean, code: number, stdout: string, stderr: string, stdoutBytes: Uint8Array, durationMs: number, timedOut: boolean, cancelled: boolean, dryRun?: boolean }`
    - 超时或任务被取消（`task.cancel()` / 重载 / 切工作区）时，宿主自动按进程组（Unix `kill -9 -pgid`）或进程树（Windows `taskkill /PID ... /T /F`）彻底清理孙进程，防止孤儿进程驻留。
- **典型用法（配合 `floatsuite.home` 存放用户自带 JAR / 工具）**：
  ```js
  export function onTask(name, payload, task) {
    if (!floatsuite.exec.isAllowed()) {
      throw new Error("请在「设置 → 插件控制」开启 runtime.allow_exec");
    }
    const javaBin = floatsuite.exec.which("java");
    if (!javaBin) throw new Error("未在 PATH 中找到 java，请先安装 JDK");

    const jarPath = floatsuite.home.path("tools/helper.jar");
    if (!floatsuite.home.exists("tools/helper.jar")) {
      throw new Error(`请将 helper.jar 放入插件家目录: ${floatsuite.home.dir()}/tools/`);
    }
    const res = floatsuite.exec(javaBin, ["-jar", jarPath, "--target", payload.url], {
      cwd: floatsuite.home.dir(),
      timeoutMs: 60_000,
    });
    if (!res.ok) throw new Error(res.stderr || `exit=${res.code}`);
    return { output: res.stdout };
  }
  ```
- **离线校验（`check_plugin`）**：在 `DryRun` 沙箱中 `floatsuite.exec` / `floatsuite.shell` **永远不会真正拉起本机进程**；默认返回 `{ ok: true, code: 0, stdout: "", stderr: "", dryRun: true }`，传入 `test_exec: [{ program?, match?, code?, stdout?, stderr?, timedOut?, error? }]`（按 FIFO 顺序消费）即可离线回归完整命令解析与错误分支。

### 6.8 插件家目录（`floatsuite.home.*` · 跨工作区持久化目录）

> **与 `floatsuite.data` / `floatsuite.bundle` 的职责区分**：
> | API | 物理路径 | 生命周期与作用域 | 典型用途 |
> | --- | --- | --- | --- |
> | `floatsuite.bundle` | `<plugin>.plugin/` | 随插件安装/更新覆写 | 插件源码与自带静态字典/模板 |
> | `floatsuite.data` | `<workspace>/.floatsuite/data/<plugin-id>/` | **按工作区/项目隔离** | 当前项目的扫描结果、SQLite 成果库 |
> | **`floatsuite.home`** | **`~/.floatsuite/plugin-home/<plugin-id>/`** | **跨工作区全局持久，升级插件不丢失** | **用户自行放置的外部工具/JAR、跨项目通用字典、全局配置、共享 SQLite 与缓存** |

- 严格沙箱限制在当前插件专属的 `~/.floatsuite/plugin-home/<plugin-id>/` 内（拒绝 `..`、外部绝对路径与符号链接逃逸，单文件读写上限 `16 MiB`；在 `Plugins` 管理页选中插件可直接点击 **「打开家目录」** 一键定位，亦挂载在侧栏 `~/.floatsuite/plugin-home/` 下）；`check_plugin` 沙箱自动挂载独立临时目录，绝不污染真实家目录。
- **路径与目录管理**：
  - `floatsuite.home.dir()`（别名 `root()`）→ 绝对路径字符串 `~/.floatsuite/plugin-home/<plugin-id>`（纯路径计算，**允许在 `render(ctx)` 中直接调用**；亦可通过 `floatsuite.env.pluginHomeDir()` 获取）
  - `floatsuite.home.path(relPath?)` → 沙箱校验后的绝对路径字符串（允许在 `render(ctx)` 中调用，适合拼装路径后传给 `floatsuite.exec`）
  - `floatsuite.home.ensure()` → 确保该插件家目录已在磁盘创建并返回其绝对路径（禁止在 `render` 中调用）
  - `floatsuite.home.exists(relPath?)` / `stat(relPath?)` / `list(relDir?)` / `mkdir(relDir)` / `remove(relPath)`（别名 `delete`）/ `clear()`
- **文件、JSON/JSONL 与跨工作区 SQLite（与 `floatsuite.data.*` 完全同构）**：
  - `readText(relPath)`（别名 `read`）/ `readBytes(relPath)` / `writeText(relPath, text)`（别名 `write`）/ `writeBytes(relPath, bytes)` / `appendText(relPath, text)`（别名 `append`）
  - `readJson(relPath, defaultValue?)` / `writeJson(relPath, value, { pretty?, space? }?)` / `appendJsonl(relPath, value)` / `readJsonl(relPath, { limit?, offset?, reverse? }?)`
  - `floatsuite.home.sqlite(relPath = "home.db")` → 在插件家目录内打开 WAL 模式跨工作区 SQLite 数据库，返回 `{ path, exec(sql, params?), query(sql, params?), queryOne(sql, params?), tables(), transaction(fn) }`。

### 6.9 WebSocket & SSE 流式能力（钩子、主动客户端与历史/Repeater 联动）

- **代理 WebSocket 帧被动钩子（`export function onWsMessage(conn, msg)`）**：
  - 在 `Fast` 池中执行（受 `proxy_hook_timeout_ms` 约束，需配置 `manifest.scopes`），在交互式 WS Intercept 之前触发：
  - `conn`：`{ id, scheme, host, port, path, query, url }`；
  - `msg`：`{ direction: "c2s" | "s2c", opcode: "text" | "binary", text, bytes, size, truncated }`；
  - 返回值（可选）：`{ text?, bytes?, opcode?, drop?: boolean, note?: string }`（`observeOnly: true` 时仅保留 `note` 不改写线缆）；离线验证支持 `check_plugin` 的 `test_ws_message`。
- **主动 WebSocket 客户端（`floatsuite.ws.connect(url, opts?)`，禁止在 `render` / `onRequest` / `onResponse` / `onWsMessage` 调用，推荐在 `onTask` 中使用）**：
  - `opts`：`{ headers?, subprotocols?, insecure?: true, timeoutMs?: 15000 }`
  - 返回连接句柄：`{ url, status, headers, isOpen(), send(textOrBytes), sendBinary(bytes), ping(data?), recv(timeoutMs = 10000), close(code = 1000, reason = "") }`（`recv` 返回 `{ opcode: "text"|"binary"|"close", text, bytes, size } | null`，自动响应 Ping 帧；`check_plugin` 可通过 `test_ws: [{ url?, recvMessages?, error? }]` 离线测试）。
- **流式 HTTP / SSE 客户端（`floatsuite.http.stream(urlOrOpts, opts?)`）**：
  - 实时流式接收响应分块与增量解析后的 W3C SSE 事件，回调返回 `false` 可立即优雅中断流：
    ```js
    floatsuite.http.stream("https://api.example.com/v1/stream", {
      method: "POST",
      json: { stream: true, prompt: "hi" },
      timeoutMs: 60_000,
      onHead(h) { /* { status, statusText, headers } */ },
      onChunk(c) { /* { text, bytes, totalBytes } */ },
      onSseEvent(ev) {
        // ev = { seq, event, data, id, retry, elapsedMs }
        if (ev.data === "[DONE]") return false;
      },
    });
    ```
  - 返回 `{ ok, status, statusText, headers, eventCount, totalBytes, elapsedMs, aborted, error }`。
- **WebSocket 历史查询与 `.ws` Repeater 联动**：
  - `floatsuite.history.wsList({ search?, direction?: "c2s" | "s2c", connectionId?, limit? }?)` → `Array<{ id, connectionId, timestampMs, scheme, host, port, path, direction, opcode, payloadLen, preview, edited, dropped, truncated, note }>`
  - `floatsuite.history.wsGet(messageId)` → 含完整 `text` / `bytes` 及父连接 `connection` 握手头对象
  - `floatsuite.repeater.openWs(urlOrSpec)`：`url` 字符串或 `{ url, headers?, subprotocols?, name? }`，在 `.floatsuite/requests/` 新建 `.ws` 文件并打开 WS Repeater 标签页。

### 6.10 插件生命周期钩子（`onWorkspaceOpen` / `onProxyState` / `onTick`）

除流量与 UI 钩子外，插件还可按需导出以下生命周期钩子（运行在 Interactive 池，仅受信任工作区启用插件生效）：
- `export function onWorkspaceOpen(info)`：受信任工作区打开或插件重载完成后触发，`info = { root, name }`；
- `export function onProxyState(state)`：代理启动、停止时触发，`state = { running, listenAddr, interceptEnabled }`；
- `export function onTick(tick)`：在 `package.json` 的 `"floatsuite"`（或 `manifest`）声明 `"tickIntervalSecs": 60`（最小 `5` 秒）后按周期触发，`tick = { count, nowMs, intervalSecs }`（插件禁用或切入受限工作区自动暂停）。

---

## 7. 插件本地测试、外部 JS 沙箱与无头截图 CLI

> 为保证生产插件安全，**禁止**在生产插件里执行外部任意 JS；外部测试脚本与可视化验收统一通过 FloatSuite 主程序内置的零窗口 CLI（隔离 QuickJS-NG 沙箱 + 临时数据目录）或内置 AI 工具 `check_plugin(test_script)` 运行。

### 7.1 查找 `floatsuite` 命令（Win / macOS / Linux 通用）

1. **`$FLOATSUITE_BIN`**：FloatSuite 内置终端与内置 AI `run_shell` 会自动注入该环境变量（Windows PowerShell 为 `$env:FLOATSUITE_BIN`）。
2. **`PATH`**：如果已加入系统 `PATH`，直接运行 `floatsuite`。
3. **`~/.floatsuite/runtime.json`**：FloatSuite 桌面端每次启动都会自动原子更新该文件，读取其中的 `"exe"` 字段即可拿到当前机器的真实绝对路径（适配 macOS `.app/Contents/MacOS/floatsuite` 与 Windows 绿色版 `floatsuite.exe`）：
   ```json
   {
     "exe": "/Applications/FloatSuite.app/Contents/MacOS/floatsuite",
     "version": "0.2.4",
     "os": "macos",
     "arch": "aarch64",
     "cli": {
       "plugin_check": "...",
       "plugin_run": "...",
       "plugin_screenshot": "..."
     }
   }
   ```

### 7.2 三个核心子命令

1. **隔离沙箱校验（支持 `.plugin/` 目录包和普通 Git 仓库目录）**：
   ```bash
   "$FLOATSUITE_BIN" plugin check ./my-plugin --scenario ./test/scenario.json --test-script ./test/assert.js --json
   ```
2. **运行外部验证 / 测试 JS 脚本（内置完整 `floatsuite.*` SDK、`console.*`、`assert.*`）**：
   ```bash
   "$FLOATSUITE_BIN" plugin run ./test/smoke.js --plugin ./my-plugin --scenario ./test/scenario.json --json
   # 或直接内联执行：
   "$FLOATSUITE_BIN" plugin run -e 'const r = plugin.render(); assert.ok(r.ok); export default r.page;' --plugin ./my-plugin --json
   ```
   - 传入 `--plugin <dir>` 时，脚本可直接：
     - `import * as mod from "floatsuite:plugin"` 导入目标插件全部导出；
     - 使用 `globalThis.plugin`：`plugin.id`、`plugin.manifest`、`plugin.module`、`plugin.values`、`plugin.render(overrideValues?)`（返回 `{ page, ok, errors }` 并走真实 UI Schema 校验）、`plugin.callEvent(eventId, payload?, overrideValues?)`（自动回写 `setValues`）、`plugin.callRequest(req)`、`plugin.callResponse(req, res)`、`plugin.callWsMessage(conn, msg)`、`plugin.callAction(actionId, ctx?)`、`plugin.callTask(name, payload?)`；
     - 使用 `assert(cond, msg)` / `assert.ok` / `assert.equal` / `assert.notEqual` / `assert.deepEqual` / `assert.contains` / `assert.throws`；
     - `export default <json>`（或赋值 `globalThis.__result`）将作为结构化 `result` 输出。
   - 默认离线隔离（HTTP/Exec 走 `--scenario` 中的 `test_http`/`test_exec` 模拟桩）；需要真实联网或本机命令联调时显式传入 `--allow-http` / `--allow-exec`。
3. **无头 CPU 渲染插件真实 UI 截图（无需 X11 / Wayland / 桌面窗口）**：
   ```bash
   "$FLOATSUITE_BIN" plugin screenshot ./my-plugin --out /tmp/preview.png \
     --width 1280 --height 800 --scale 2 --theme light \
     --scenario ./test/scenario.json \
     --events '[{"id":"open-detail","payload":{"id":1}}]' --json
   ```
   - 在隔离临时工作台中加载真实插件，按序回放 `--scenario` 中的模拟流量与 `--events` 交互事件，使用系统字体 CPU 光栅化输出高分 PNG，方便开发者与多模态 Agent 直接看图验收排版效果。
