<!-- FloatSuite 内置维护文档：每次启动时自动与当前版本同步至 ~/.floatsuite/docs/PLUGIN_SDK.md -->

# FloatSuite 插件开发手册（Plugin SDK）

> 适用对象：人类开发者与 AI 编程助手（内置 AI / Claude Code / Cursor / Codex / Antigravity 等）。  
> 命名空间：`globalThis.floatsuite`（以及全局 `fetch()` 兼容层；短期兼容别名 `globalThis.fs` 指向同一对象，新插件请统一使用 `floatsuite.*`）。

---

## 1. 目录包结构与启用规则

FloatSuite **仅支持 `.plugin/` 目录包格式**（不支持旧的单文件 `.plugin` 或独立 `.js`）：

```text
<workspace>/.floatsuite/plugins/
└── my-scanner.plugin/
    ├── index.js          # 入口文件（标准 JavaScript ESM，禁止 import / require）
    ├── rules.json        # 可选：任意内置资源，通过 floatsuite.bundle.readJson("rules.json") 读取
    └── dicts/
        └── keys.txt      # 可选：子目录字典，通过 floatsuite.bundle.readText("dicts/keys.txt") 读取
```

- **热重载与渲染**：单击侧栏 `.plugin/` 目录直接打开插件渲染页；点击目录左侧小箭头展开后编辑 `index.js` 或资源文件，保存即自动热重载。
- **工作区信任（Workspace Trust）**：工作区必须先由用户手动信任才会加载和执行任何插件。
- **全局插件库（`~/.floatsuite/plugins/`）**：仅作为全局插件仓库，**不会**自动在项目工作区继承生效；需在已信任工作区中手动「在当前工作区启用」，通过软链接挂入 `<workspace>/.floatsuite/plugins/` 后才生效。
- **项目级数据隔离**：所有插件存储（`floatsuite.state` / `floatsuite.records` / `floatsuite.db`）严格落在当前工作区 `<workspace>/.floatsuite/data.db`（无全局插件数据库），单击侧栏 `data.db` 可在内置只读 SQLite 预览器中直接查看。

---

## 2. 快速上手：最小完整插件骨架

```js
// 保存到 <workspace>/.floatsuite/plugins/hello-probe.plugin/index.js

export const manifest = {
  id: "hello-probe",
  name: "示例探测插件",
  version: "0.1.0",
  description: "演示被动流量捕获、后台主动探测、自定义数据表、右键菜单与声明式页面",
  priority: 100,
  scopes: ["*"], // 留空 [] 表示不拦截代理流量
  methods: ["GET", "POST"],
  contentTypes: ["text/", "application/json"],
  maxBodyBytes: 1048576,
  actions: [
    {
      id: "probe_now",
      title: "发起后台探测",
      group: ["探测"],
      order: 10,
      targets: ["history", "proxy", "repeater"],
    },
  ],
};

function ensureTable() {
  const { table } = floatsuite.db.registerPluginTable("hits", {
    columns: {
      host: "TEXT PRIMARY KEY",
      status: "INTEGER NOT NULL",
      title: "TEXT",
      updated_at: "INTEGER NOT NULL",
    },
    indexes: ["updated_at"],
  });
  return table;
}

export function onResponse(req, res) {
  if (res.status !== 200) return;
  // 热路径 200ms 限制：主动发包请直接丢给后台任务池（按 host 去重）
  floatsuite.task.spawn(
    "probe_host",
    { scheme: req.scheme, host: req.host, port: req.port },
    { title: `探测 ${req.host}`, dedupeKey: `probe:${req.host}` }
  );
}

export function onTask(name, payload, task) {
  if (name !== "probe_host") return;
  const url = `${payload.scheme}://${payload.host}:${payload.port}/robots.txt`;
  task.progress(1, 2, `请求 ${url}`);
  const resp = floatsuite.http.get(url, { timeoutMs: 5000, recordToHistory: false });
  if (task.isCancelled()) return;

  const table = ensureTable();
  floatsuite.db.exec(
    `INSERT OR REPLACE INTO ${table} (host, status, title, updated_at) VALUES (?, ?, ?, ?)`,
    [payload.host, resp.status || 0, (resp.body || "").slice(0, 80), Date.now()]
  );
  task.progress(2, 2, `完成 HTTP ${resp.status}`);
  if (resp.status === 200) {
    floatsuite.notice.push({
      key: `hit:${payload.host}`,
      title: "发现 robots.txt",
      message: `${payload.host} 返回 200 (${resp.body.length} B)`,
      tone: "success",
    });
  }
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
    return { notify: `已派发后台探测：${r.host}` };
  }
}

export function render(ctx) {
  const table = ensureTable();
  const rows = floatsuite.db.query(
    `SELECT host, status, title, updated_at FROM ${table} ORDER BY updated_at DESC LIMIT 100`
  );
  return {
    title: manifest.name,
    subtitle: manifest.description,
    layout: "full",
    body: [
      {
        type: "row",
        justify: "between",
        children: [
          { type: "stat", label: "已探测主机", value: String(rows.length), tone: "accent" },
          { type: "button", id: "clear_all", label: "清空记录", variant: "outline" },
        ],
      },
      {
        type: "table",
        id: "hits_table",
        columns: [
          { key: "host", title: "Host", width: 220, mono: true },
          { key: "status", title: "Status", width: 80, mono: true },
          { key: "title", title: "摘要", mono: true },
        ],
        rows: rows.map((r) => ({
          id: String(r.host),
          cells: {
            host: String(r.host),
            status: String(r.status),
            title: String(r.title || ""),
          },
          context: { host: String(r.host), url: `https://${r.host}/robots.txt` },
        })),
        emptyText: "暂无命中记录",
      },
    ],
  };
}

export function onEvent(eventId) {
  if (eventId === "clear_all") {
    const table = ensureTable();
    floatsuite.db.exec(`DELETE FROM ${table}`);
    return { notify: "已清空探测记录" };
  }
}
```

---

## 3. 运行环境与三池资源上限

内嵌 **QuickJS-NG** 引擎，面向本机安全调试完全放开网络、命令与文件能力，**禁止 `import` / `require`**，所有原生能力均通过 `globalThis.floatsuite` 调用。

| 执行池 | 覆盖钩子 | 默认/最大超时 | 说明与限制 |
| --- | --- | --- | --- |
| **Fast 池**（2..6 线程） | `onRequest` / `onResponse` | `200 ms` | 代理热路径；需要主动探测请用 `floatsuite.task.spawn` 派发后台任务 |
| **Fast 池** | `render(ctx)` | `500 ms` | **纯视图计算**：禁止网络发包、`exec`/`shell`/`sleep`、写文件及 `notify`/`repeater.open`/`terminal.run` 等副作用 |
| **Interactive 池**（2 线程） | `onEvent` / `onAction` | `30 s` | 支持直接同步调用 `floatsuite.http.*` / `floatsuite.exec(...)` |
| **Background Task 池**（4 线程） | `onTask(name, payload, task)` | 默认 `10 min`，上限 `30 min` | 单插件最多 8 个在途任务，全局上限 64；停用/重载/切换工作区自动取消 |

其他关键上限：
- 单 VM 内存：`128 MiB`（栈 `1 MiB`）
- `floatsuite.state` / `floatsuite.bundle` 单插件/单文件：`16 MiB`
- `floatsuite.file` 单文件：`64 MiB`；压缩解压上限：`32 MiB`
- `floatsuite.records`：单条 `256 KiB`，单插件最多 `50,000` 条（自动淘汰最旧）
- `floatsuite.db`：单插件最多 `32` 张表，单次查询上限 `20,000` 行 / `5 s`

---

## 4. `export const manifest` 规范

```js
export const manifest = {
  id: "my-plugin",              // 必填，字母/数字/-/_，作为 state/records/db 命名空间
  name: "显示名称",
  version: "1.0.0",
  description: "简短描述",
  priority: 100,                // 默认 100，越小越先执行
  scopes: [],                   // 代理匹配范围：[] 不拦截；"*" 全部；"api.example.com"；"*.example.com"；"host:8443/v1/*"
  methods: [],                  // 如 ["POST", "PUT"]；留空或 ["*"] 表示全部方法
  contentTypes: [],             // 如 ["application/json", "text/"]；留空或 ["*"] 表示不限
  maxBodyBytes: 1048576,        // 单报文检查上限（默认 1 MiB，硬上限 10 MiB）
  actions: [                    // 可选：右键菜单注册
    {
      id: "action_id",
      title: "菜单显示名称",
      targets: ["history", "proxy", "repeater"], // 或对象 { target, group?, placement?, title?, order? }
      group: ["一级分组", "二级分组"],            // 字符串或最多 3 级数组
      placement: "auto",                         // "auto" | "plugin_root" | "top"（单插件顶层槽位上限 2）
      order: 100,
      danger: false,
      separatorBefore: false,
      requiresSelection: false,                  // 为 true 时无选区置灰（列表/目录自动隐藏）
    },
  ],
};
```

可用的右键 `targets`（共 10 种）：
`"history"` · `"history.request"` · `"history.response"` · `"proxy"`（同时覆盖拦截行与请求编辑区）· `"proxy.request"` · `"repeater"`（别名 `"repeater.request"`）· `"repeater.response"` · `"file"` · `"folder"` · `"editor"`

---

## 5. 导出钩子（按需导出）

### 5.1 `export function onRequest(req)`
- **入参 `req`**：`{ scheme, host, port, method, path, query, target, url, bodyLen, headers, getHeader(name), body, bodyBytes }`
  - `body`（UTF-8 字符串）与 `bodyBytes`（`Uint8Array`）均为懒加载 getter/setter，不读取即零拷贝。
  - 同名多值 Header 在 `headers` 中为 `string[]`，`getHeader(name)` 大小写不敏感。
- **返回值**：
  - `undefined`：放行
  - `{ drop: true }`：丢弃该请求
  - Patch 对象 `{ method?, path?, query?, headers?: { "X-Add": "1", "X-Remove": null }, body?, bodyBytes?, autoContentLength? }`（`autoContentLength` 默认 `true`），或直接原地修改 `req` 并 `return req`。

### 5.2 `export function onResponse(req, res)`
- **入参 `res`**：`{ status, reason, bodyLen, headers, getHeader(name), body, bodyBytes }`（读取 `body` / `bodyBytes` 自动解压 gzip / deflate / brotli）。
- **返回值**：`{ status?, reason?, headers?, body?, bodyBytes?, autoContentLength?, tags?: string[], tag?: string, note?: string }`。

### 5.3 `export function onAction(actionId, ctx)`
- **入参 `ctx`**：`{ target, request?, response?, file?: { path, relativePath, name, content, bytes }, folder?: { path, relativePath, name }, selection: string | null }`。
- **返回值（`ActionEffects`）**：
  - `notify?: string` 或 `notice?: { key?, title?, message, tone?, sticky?, durationMs?, actions? }`
  - `copy?: string`
  - `replaceRepeater?: { scheme?, host?, port?, method?, path?, query?, headers?, body?, bodyBytes?, autoContentLength? }`
  - `replaceProxy?: { ... }`
  - `openRepeater?: { scheme?, host?, port?, method?, path?, query?, headers?, body?, bodyBytes?, name? }`（缺省字段自动继承 `ctx.request`）
  - `saveFile?: { relativePath, content?, bytes?, overwrite?, open? }`（严格限当前工作区根目录内，禁止 `..` 与 `.floatsuite/`）
  - `sendToAi?: { prompt?, context?, contextLabel?, autoSend? }`
  - `sendToTerminal?: { command, run?, newTab? }`
  - `openHistory?: { search?, method?, statusClass? }`
  - `openFile?: { relativePath }`
  - `openDatabase?: { table? }`
  - `openPlugin?: { pluginId, eventId?, payload? }`

### 5.4 `export function render(ctx)`（声明式页面，上限 1000 节点 / 12 层深度 / 单表 200 行）
- **入参 `ctx`**：
  ```js
  {
    workspace: { name } | null,
    plugin: { id, name, version, description, enabled, hits, avgUs, lastError },
    values: { /* 页面各交互控件当前值 */ },
    logs: [{ timestampMs, level, message }],
    tasks: [{ id, name, title, status, progress, total, message, createdAtMs, startedAtMs, finishedAtMs, error, result }],
  }
  ```
- **返回页面对象**：`{ title?, subtitle?, layout?: "centered" | "full", padding?, body: [Node...] }`
  - `layout: "centered"`（默认，980px 居中）｜ `"full"`（铺满整个标签页，适合分栏、主从表与报文检视）。
- **布局节点**：
  - `column`：`{ type: "column", gap?, children }`
  - `row`：`{ type: "row", gap?, justify?: "start"|"between"|"end", children }`
  - `grid`：`{ type: "grid", cols: 1..4, gap?, children }`
  - `split`：`{ type: "split", id?, direction?: "horizontal"|"vertical", size?, min?, max?, first: [Node], second: [Node] }`（可拖拽分隔条）
  - `tabs`：`{ type: "tabs", id, active?, event?, items: [{ id, label, badge?, children }] }`
  - `scroll`：`{ type: "scroll", height?, children }`
  - `box`：`{ type: "box", id?, direction?: "column"|"row", gap?, padding?, bordered?, surface?, fill?, minHeight?, maxHeight?, children, contextMenu?, context? }`
  - `collapse`：`{ type: "collapse", id, title, subtitle?, defaultOpen?, children }`
  - `card`：`{ type: "card", title?, subtitle?, children, contextMenu?, context? }`
  - `divider`：`{ type: "divider" }`
- **内容与专业组件**：
  - `heading`：`{ type: "heading", text, level?: 1..3 }`
  - `text`：`{ type: "text", text, muted?, mono?, tone? }`
  - `badge`：`{ type: "badge", text, tone? }`
  - `tags`：`{ type: "tags", items: [{ text, tone? }] }`
  - `stat`：`{ type: "stat", label, value, hint?, tone? }`
  - `progress`：`{ type: "progress", value: 0..100, label?, hint?, tone? }`
  - `alert`：`{ type: "alert", title?, text, tone? }`
  - `code`：`{ type: "code", code, lang?, title?, copyable?, contextMenu?, context? }`
  - `httpView`：`{ type: "httpView", id?, title?, raw?, method?, path?, status?, headers?, body?, mode?: "raw"|"pretty"|"headers", maxHeight?, contextMenu?, context? }`
  - `markdown`：`{ type: "markdown", content }`
  - `kv`：`{ type: "kv", items: [{ key, value, mono?, copyable? }] }`
  - `table`：`{ type: "table", id?, columns: [{ key, title, width?, mono? }], rows: [{ id?, cells, tone?, payload?, action?: { id, label, payload?, variant? }, contextMenu?, context? }], emptyText?, selectedId?, selectEvent?, maxHeight? }`
    - ⚠️ **注意**：`rows[].id` 必须为字符串（如 `String(r.id)`）；`rows[].cells` 必须为 `{ [colKey]: "字符串" }` 对象而非数组。
  - `empty`：`{ type: "empty", title, subtitle? }`
- **交互控件**：
  - `button`：`{ type: "button", id, label, variant?, payload?, disabled? }`
  - `input`：`{ type: "input", id, label?, value?, placeholder?, multiline?, mono?, submitEvent? }`
  - `switch`：`{ type: "switch", id, label, checked?, event? }`
  - `select`：`{ type: "select", id, label?, value?, options: [{ value, label }], event? }`
  - `segmented`：`{ type: "segmented", id, value?, options: [{ value, label }], event? }`
- **页内右键菜单与跨模块上下文**（支持挂载在表格行、`card`、`box`、`code`、`httpView`）：
  - `contextMenu: [{ id, label, payload?, danger?, disabled?, separatorBefore?, children?: [...] }]`（点击触发 `onEvent(item.id, item.payload, ctx)`）
  - `context: { request?: { scheme?, host?, port?, method?, path?, query?, headers?, body?, name? }, response?: { status?, reason?, headers?, body? }, text?, host?, url?, label? }`——挂载后右键自动提供「发送到 Repeater / AI 助手 / 终端 / History 筛选 / 复制 cURL」及其他已启用插件动作。
- **枚举值**：
  - `tone`：`"default" | "neutral" | "accent" | "info" | "success" | "warning" | "danger"`
  - `variant`：`"primary" | "outline" | "ghost" | "danger"`

### 5.5 `export function onEvent(eventId, payload, ctx)`
响应页面控件交互、页内右键菜单及右下角 Notice 按钮回调，执行完毕自动重调 `render(ctx)`。
- **事件触发约定**：
  - `button` / `contextMenu` → `eventId = id`, `payload = payload`
  - 表格行点击 → `eventId = selectEvent`, `payload = { id, row, payload }`
  - 表格行 `action` → `eventId = action.id`, `payload = action.payload`
  - `tabs` 切换 → `eventId = event`, `payload = { id, value }`
  - 单行 `input` 回车 → `eventId = submitEvent`, `payload = { id, value }`
  - `switch` → `eventId = event || id`, `payload = { id, value: boolean }`
  - `select` / `segmented` → `eventId = event || id`, `payload = { id, value: string }`
  - Notice 按钮 → `eventId = "notice:" + action.id`, `payload = { noticeId, key, actionId, payload }`
- **返回值**：支持 `onAction` 的全部跨模块动作（除 `replaceRepeater` / `replaceProxy`），另额外支持 `setValues?: { [id]: any }`。

### 5.6 `export function onTask(name, payload, task)`
由 `floatsuite.task.spawn(name, payload, opts?)` 派发到后台 4 线程池执行。
- `task` 对象：`{ id, name, title, progress(done, total, message?), isCancelled(), log(msg) }`
- 调用 `task.progress(...)` 自动节流刷新插件页面；返回值写入 `task.result`。

---

## 6. `globalThis.floatsuite` 原生 API 参考

### 6.1 主动网络：`floatsuite.http` / `fetch()` / `floatsuite.net` / `floatsuite.dns`

- **`floatsuite.http.request(opts)`** 及快捷方法：`get(url, opts?)`、`post(url, body?, opts?)`、`put`、`patch`、`delete`、`head`、`options`
  - `opts`：`{ url | { scheme, host, port, path, query }, method?, headers?, body?, json?, timeoutMs?: 10000, followRedirects?: false, maxRedirects?: 5, insecure?: true, sni?, connectHost?, autoContentLength?: true, recordToHistory?: false, historyTags?, proxy?: string | true, decompress?: true, maxResponseBytes? }`
  - 返回：`{ ok, status, statusText, httpVersion, url, headers, headersList, body, bodyBytes, rawHead, rawBytes, durationMs, redirects, error }`
  - `recordToHistory: true` 直接写入工作区 `history.flow`（不触发拦截死锁）；`proxy: true` 走本机代理时自动跳过 Intercept 与插件钩子防递归。
- **`floatsuite.http.raw(opts)`**：`{ scheme?, host, port?, raw, timeoutMs?, insecure?, sni?, connectHost?, autoContentLength?: false, recordToHistory?, proxy? }`，发送任意原始 HTTP/1.1 报文。
- **`floatsuite.http.batch(requests, opts?)`**：Rust Tokio 原生并发发包池（单批上限 `2000`，`concurrency: 1..=64`，`delayMs?`，`recordToHistory?`，`onResult?: (res, idx) => void`，`stopOnMatch?: true | { status?, bodyIncludes?, headerIncludes? } | ((res, idx) => boolean)`）。
- **全局 `fetch(url, init?)`**：标准风格便捷封装，底层复用 `floatsuite.http.request`。
- **`floatsuite.net`**：
  - `tcpSend({ host, port, data?, timeoutMs?, readTimeoutMs?, maxBytes?, readUntil? })` → `{ connected, data, text, bytesRead, durationMs }`
  - `tlsSend({ ..., sni?, insecure?: true })` → 同上，额外返回 `tlsCert: { sha256, derLen }`
  - `udpSend({ host, port, data, timeoutMs?, maxBytes?, waitResponse?: true })`
  - `probePort(host, port, timeoutMs?)` → `{ open, durationMs, error? }`
- **`floatsuite.dns.lookup(host)`** → `{ host, addresses, ipv4, ipv6, durationMs }`

### 6.2 后台任务与休眠：`floatsuite.task` / `floatsuite.sleep`

- `floatsuite.task.spawn(name, payload?, { title?, timeoutMs?, dedupeKey? })` → `{ id, name, title, status, ... }`（同 `dedupeKey` 在途任务自动去重）
- `floatsuite.task.list()`（`render()` 中可读）/ `get(id)` / `cancel(id)` / `cancelAll()` / `clearFinished()`
- `floatsuite.sleep(ms)`（可被任务取消即时唤醒）

### 6.3 本机命令、自由文件与环境：`floatsuite.exec` / `shell` / `file` / `env`

- `floatsuite.exec(program, args?, { cwd?, env?, stdin?, timeoutMs?, maxOutputBytes? })`
- `floatsuite.shell(command, opts?)`
  - 均返回 `{ ok, code, stdout, stderr, stdoutBytes, durationMs, timedOut, cancelled }`，超时或任务取消自动终止子进程。
- `floatsuite.file`（支持绝对路径、`~/` 或相对工作区路径，单文件上限 `64 MiB`）：
  `readText` / `readBytes` / `readLines` / `readJson` / `writeText` / `writeBytes` / `appendText` / `exists` / `stat` / `list` / `mkdir` / `remove(path, { recursive? })`
- `floatsuite.env`：
  `get(name)` / `all()` / `workspaceDir()` / `pluginDir()` / `proxyAddr()` / `os()` / `arch()`

### 6.4 工作台联动：`floatsuite.history` / `notice` / `notify` / `clipboard` / `repeater` / `terminal`

- **`floatsuite.history`**：
  - `query({ search?, searchPayload?, method?, statusClass?, hideStatic?, host?, limit?, offset? })`
  - `get(id)`（含完整 `request` / `response` 头体与原始字节）
  - `count(filter?)` / `addTag(id, tag)` / `setTags(id, tags[])` / `setNote(id, note)`
- **`floatsuite.notice`**（右下角交互式小弹窗 + 通知中心未读计数）：
  - `push({ key?, title?, message, tone?, sticky?, durationMs?, progress?, badge?, countUnread?, actions?: [{ id, label, variant?, payload?, dismiss?, remove? }] })` → `key`（同 `key` 原地更新不刷屏）
  - `update(key, patch)` / `dismiss(key)` / `clear()`
- **`floatsuite.badge`**（侧栏插件条目的实时数字/状态角标，同步显示在「置顶」与 `.floatsuite/plugins/`）：
  - `set(count | text | { count?, text?, tone? }, tone?)`：传正整数自动格式化（`> 999` 显示 `999+`），传 `0` / `""` / `null` 自动清空；`tone` 支持 `"accent"` / `"info"` / `"success"` / `"warning"` / `"danger"` / `"neutral"`
  - `clear()`：清空当前插件的侧栏角标
- **`floatsuite.notify(message, tone?)`**：快捷通知并归入通知中心
- **`floatsuite.clipboard`**：`read()` / `write(text)`
- **`floatsuite.repeater.open(spec)`**：直接打开新 Repeater 标签页
- **`floatsuite.terminal.run(command, { execute?, newTab? })`**：向浮动终端发送/执行命令

### 6.5 项目级持久化（`.floatsuite/data.db`）：`floatsuite.state` / `records` / `db`

| 存储层 | 适用场景 | 核心方法 |
| --- | --- | --- |
| **`floatsuite.state`** | 配置、开关、小型缓存（KV，单插件上限 `16 MiB`） | `get(key, def?)`, `set(key, val)`, `delete(key)`, `clear()`, `keys()`, `push(key, item, maxLen?)` |
| **`floatsuite.records`** | 通用时间线日志、被动命中流（`plugin_records` 表，上限 `50,000` 条） | `append({ kind?, host?, path?, title?, summary?, tags?, data? })`, `query({ kind?, host?, tag?, search?, limit?, offset?, order? })`, `count(filter?)`, `get(id)`, `delete(id)`, `clear()` |
| **`floatsuite.db`** | 结构化实体、主键去重、索引与 SQL 聚合分析（自动加 `plugin_<id>[_<name>]` 前缀） | `registerPluginTable(name?, schemaOrColumns)`, `tableName(name?)`, `exec(sql, params?)`, `query(sql, params?)`, `queryOne(sql, params?)`, `tables()`, `dropTable(name?)` |

`floatsuite.db` 守卫规则：
- 自动按 `manifest.id` 拼接前缀（如 `id = "shiro-detect"` 传 `"hosts"` → `"plugin_shiro_detect_hosts"`，重复调用幂等）。
- 跨插件只读共享，写/改/删仅限所属插件；严格禁止访问系统表（`plugin_kv` / `plugin_records` / `plugin_tables` / `ai_*` / `sqlite_*`）以及 `PRAGMA` / `ATTACH` / `TRIGGER` / `VIEW` / 多语句。

### 6.6 插件包内置资源：`floatsuite.bundle`

严格沙箱在当前 `.plugin/` 目录内（禁止 `..` 与符号链接逃逸，单文件上限 `16 MiB`，禁止覆写 `index.js`），顶层加载与全部钩子均可调用：
- `readText(rel)` → `string`
- `readBytes(rel)` → `Uint8Array`
- `readJson(rel)` → JS 对象
- `exists(rel)` → `boolean`
- `list(subDir?)` → `string[]`（目录以 `/` 结尾）
- `writeText(rel, text)` / `writeBytes(rel, bytes)` → 写入字节数

### 6.7 渗透工具库：`crypto` / `encoding` / `compress` / `httpUtil` / `log`

加解密 / 编码 / 压缩的输入参数均同时接受 `string | Uint8Array | ArrayBuffer`：
- **`floatsuite.crypto`**：
  - 哈希与指纹：`md5`、`sha1`、`sha256`、`sha512`（hex）；`md5Bytes`、`sha1Bytes`、`sha256Bytes`、`sha512Bytes`（`Uint8Array`）；`murmur3(data, seed?)`（有符号 32 位，与 Shodan/FOFA `mmh3` favicon hash 一致）
  - HMAC & KDF：`hmacSha1`、`hmacSha256`、`hmacSha512(key, data)`；`pbkdf2Sha256(password, salt, iterations, keyLen)`
  - AES（均返回 `Uint8Array`）：`aesCbcEncrypt` / `aesCbcDecrypt(key, iv, data)`、`aesEcbEncrypt` / `aesEcbDecrypt(key, data)`、`aesGcmEncrypt` / `aesGcmDecrypt(key, nonce, data, aad?)`
  - 随机：`randomBytes(n)`、`uuid()`、`randomString(len, charset?)`
- **`floatsuite.encoding`**：
  `base64Encode` / `base64UrlEncode` / `hexEncode` / `base64Decode` / `base64UrlDecode` / `hexDecode` / `utf8Encode` / `utf8Decode` / `urlEncode` / `urlDecode` / `htmlEncode` / `htmlDecode` / `unicodeEncode` / `unicodeDecode` / `jwtDecode(token)`
- **`floatsuite.compress`**：
  `gzipCompress` / `gzipDecompress`、`deflate` / `inflate`、`brotliCompress` / `brotliDecompress`
- **`floatsuite.httpUtil`**：
  `parseUrl(url)`、`parseQuery(q)`、`buildQuery(obj)`、`parseCookies(hdr)`、`parseSetCookie(hdr)`、`parseRawHttp(raw)`、`buildRawHttp(spec)`
- **`floatsuite.log`**：
  `info(msg)` / `warn(msg)` / `error(msg)`（实时输出到 Plugins 面板与插件页 `ctx.logs`）

---

## 7. 常见避坑清单

1. **`scopes: []` 不会拦截任何代理流量**：开发被动扫描插件时请设置为 `["*"]` 或目标域名（如 `["*.target.local"]`）。
2. **`render(ctx)` 禁止副作用**：不要在 `render()` 里调用 `floatsuite.http.*`、`exec`、`sleep`、写文件或 `notify`；只需读取 `state` / `records` / `db.query` / `ctx.tasks` 并返回 UI 树。
3. **`table` 行结构要求**：每行 `id` 必须是字符串，`cells` 必须是按列 `key` 映射的对象（不能是数组）。
4. **耗时操作走 `onTask`**：在 `onRequest` / `onResponse` 中不要直接同步发包，改用 `floatsuite.task.spawn(..., { dedupeKey })`。
5. **沙箱自检**：内置 AI 助手修改插件后会自动运行 `check_plugin`（独立 QuickJS + 内存 SQLite + DryRun 模拟网络/命令/文件覆盖层），零副作用验证语法、Schema 与事件重渲染。
