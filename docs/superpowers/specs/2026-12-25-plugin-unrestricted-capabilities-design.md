# FloatSuite 插件全能扩展与后台任务引擎设计文档

> **日期**：2026-12-25  
> **状态**：待审批（已通过 Builder Review）  
> **目标模块**：`floatsuite-core`、`floatsuite-plugin`、`floatsuite-proxy`、`floatsuite-app`

---

## 1. 背景与目标（Intent & Why）

当前 FloatSuite 插件系统（QuickJS-NG `.plugin/` 目录包）已经具备代理流量被动钩子（`onRequest` / `onResponse`）、自由布局页面（`render` / `onEvent`）、多级右键菜单（`onAction`）、SQLite 存储（`fs.state` / `fs.records` / `fs.db`）和目录包资源（`fs.bundle`），但在实际安全测试与 HTTP 调试场景下存在三大瓶颈：

1. **无法主动发包与探测**：`globalThis.fs` 没有任何网络 API，插件只能被动等待浏览器流量或把请求丢到 Repeater 手动发送，无法自动做指纹探针、Shiro/Spring 主动验证、字典爆破、端口/协议探测。
2. **钩子短超时与同步阻塞**：`onRequest` / `onResponse` / `onEvent` 当前均为同步执行且硬超时 `200ms`，既无法直接发慢请求，也不能在命中目标后后台并发扫描而不卡住代理或 UI。
3. **本机能力受限**：无法调用本机安全工具（`nuclei` / `sqlmap` / `python3` / `ysoserial` / `nmap` 等）、无法自由读写本机文件/字典/报告、无法检索当前工作区的 `history.flow` 抓包历史、编解码与加解密工具偏基础。

### 设计目标（Goals）
- **极度自由、面向本机安全研究与调试**：正常运行时取消不必要的沙箱限制，向插件全面开放主动 HTTP/HTTPS/原始报文/并发批量发包、TCP/TLS/UDP Socket、DNS、本机命令执行、本机文件读写、工作区抓包历史查询、剪贴板/通知/模块联动、以及后台异步任务引擎。
- **不卡代理、不卡 UI**：代理热路径与后台长任务线程完全隔离；被动钩子可毫秒级 `fs.task.spawn(...)` 派发后台扫描任务，带实时进度、可取消、自动刷新插件页面。
- **零外部运行时依赖**：继续基于内置 QuickJS-NG + Rust 原生 Tokio 并发能力，无需用户安装 Node/Python（但可通过 `fs.exec` / `fs.shell` 自由调用用户本机已有任意工具）。
- **AI 预检不误伤**：`check_plugin`（AI 验证插件）默认运行在 `DryRun` 模式下，网络/命令/磁盘写入自动返回确定性模拟响应或内存隔离，避免 AI 验证语法时误发真实攻击流量或改动磁盘。

### 非目标（Non-Goals）
- 不引入 Node.js / Deno / Python 作为插件核心宿主运行时。
- 不实现面向不可信第三方插件商店的细粒度权限弹窗（本定位为本机自用安全调试工具）。
- 不实现长连接交互式 WebSocket/SSH 终端会话状态机（一次性请求/收发通过 `fs.http` / `fs.net` 满足，复杂交互工具可直接 `fs.exec` 或发送到浮动终端）。

### 反目标（Anti-Goals）
- 不能因为插件在后台执行慢发包或 `fs.exec` 而导致代理转发阻塞、UI 掉帧或 `App::ui` 主线程执行 IO。
- 不能让未收敛的后台任务在工作区切换、插件禁用或热重载后继续疯狂运行或污染新工作区数据。

---

## 2. 备选方案对比（Approaches）

| 方案 | 核心思路 | 权衡与取舍 |
| --- | --- | --- |
| **方案 A（已选定）**：QuickJS 全能原生扩展 + Rust 后台任务引擎 | 在内置 QuickJS-NG 上注入完整 Rust 原生网络/系统/历史/工具库，并新增独立后台任务池（`fs.task` + `onTask`） | 兼顾零外部依赖、代理零 IPC 开销、Rust 高并发发包（`fs.http.batch`）与不卡 UI/代理的后台扫描；通过 `fs.exec` 同样可调用外部生态 |
| 方案 B：仅同步扩展 API，不做后台任务引擎 | 所有 `fs.http` / `fs.exec` 直接在现有钩子中同步调用 | 改动较少，但被动钩子中发包会卡死浏览器代理，批量爆破无法看进度和取消，易触超时 |
| 方案 C：外部 Node.js / Python 子进程运行时 | 用外部运行时替代 QuickJS | 破坏零依赖单二进制体验，启动慢且代理逐包 IPC 延迟高 |

---

## 3. 总体架构与线程隔离

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ floatsuite-app (cpui 主线程：零 IO / 零阻塞)                              │
│  ├── PluginPage 渲染 (ctx.tasks 实时进度 + 按钮触发 onEvent / 取消任务)   │
│  └── BackendBridge (同步 workspace_root / HistoryStore / Proxy地址 /     │
│                     HostEventSink -> cpui::toast / Clipboard / Repeater /│
│                     Terminal / HistoryChanged)                           │
└───────────────────────────────┬─────────────────────────────────────────┘
                                │ 绑定到 PluginStateStore / PluginHostServices
┌───────────────────────────────▼─────────────────────────────────────────┐
│ floatsuite-plugin                                                        │
│  ├── FastWorkerPool (代理热路径 & 渲染专用池：2..6 线程)                  │
│  │     ├── onRequest / onResponse (超时 200ms，绝不被 30s 交互饥饿)       │
│  │     └── render(ctx)            (超时 500ms，纯视图计算，禁止阻塞 IO)    │
│  │                                                                       │
│  ├── InteractiveWorkerPool (交互专用池：2 线程)                           │
│  │     └── onEvent / onAction     (超时 30s，支持直接同步发包/跑短命令)   │
│  │                                                                       │
│  ├── PluginTaskPool (独立后台任务池：4 线程)                              │
│  │     └── onTask(name, payload, task) (默认 10min，上限 30min；          │
│  │         支持 task.progress / task.isCancelled / 并发上限与取消)        │
│  │                                                                       │
│  └── Shared Tokio Runtime (OnceLock<tokio::runtime::Runtime>, 4 线程)    │
│        └── 承载 fs.http / fs.http.batch / fs.net / fs.dns 异步网络 IO    │
└─────────────────────────────────────────────────────────────────────────┘
```

### 关键生命周期、线程隔离与超时策略（含工程决策标注）
- **[工程决策 1] 三池隔离（彻底消除代理饥饿）**：
  - 将 `QuickJsWorkerPool` 拆分为 **Fast 池（`onRequest` / `onResponse` / `render`，2..6 线程）** 与 **Interactive 池（`onEvent` / `onAction`，2 线程）**，再加上独立 **Task 池（`onTask`，4 线程）**。即使点按钮跑满 30 秒同步命令或后台扫 64 并发，也不会阻塞任何一条代理转发或页面重绘。
- **[工程决策 2] 统一截止时间 & `render()` 副作用守卫**：
  - 每个工作线程维护 `ActiveInvocationContext { plugin_id, hook_kind, deadline: Instant, cancel: Arc<AtomicBool> }`。
  - 所有阻塞型原生 API（`fs.http.*`、`fs.net.*`、`fs.dns.*`、`fs.exec`、`fs.shell`、`fs.sleep`）内部一律把本次调用超时钳位到 `deadline - now`，并监听 `cancel` 令牌，彻底解决 QuickJS `interrupt_handler` 无法打断阻塞 Rust 调用的问题。
  - `render(ctx)` 期间禁止调用阻塞 IO 与即时宿主副作用（`fs.http.*`/`fs.net.*`/`fs.dns.*`/`fs.exec`/`fs.shell`/`fs.sleep`/`fs.notify`/`fs.repeater.open`/`fs.terminal.run` 会直接抛出明确提示错误，引导改用 `onEvent` 或 `fs.task.spawn`），避免每次 UI 刷新意外触发发包或执行命令；`onRequest`/`onResponse` 不做人为拦截，但严格受 200ms 剩余截止时间钳位（并在 AI Prompt 中推荐主动探测一律走 `fs.task.spawn`）。
- **插件热重载 / 禁用 / 卸载 / 工作区切换**：
  - `PluginTaskManager` 为每个任务持有 `Arc<AtomicBool>` 取消令牌。
  - 热重载（`generation` 递增）、卸载或工作区切换/关闭时，自动取消所有运行中与排队中的后台任务；正在执行的 `fs.http`/`fs.net`/`fs.exec`/`fs.sleep` 监听取消令牌立即中止，JS 循环可通过 `task.isCancelled()` 优雅退出。
- **[工程决策 3] 后台任务并发配额与禁用态规则**：
  - `PluginTaskPool` 固定 `4` 条后台执行线程；单插件允许最多 `8` 个 **在途任务（`queued + running`）**，全局队列总上限 `64` 个（每个任务内部调用 `fs.http.batch` 可再开最高 `64` 路 Tokio 并发）。已完成/失败/取消记录保留最近 `50` 条供 `fs.task.list()` 和 `render(ctx).tasks` 展示。
  - 禁用插件时，自动取消该插件此前已派发的在途任务，并暂停自动触发的代理钩子（`onRequest`/`onResponse`）与 `onAction`；但与既有规范一致，用户仍可在已打开的插件页面点击按钮（`onEvent`）手动调试和触发 `fs.task.spawn`。
- **资源上限提升**：
  - 单 VM 内存上限从 `32 MiB` 提升至 `128 MiB`（`VM_MEMORY_LIMIT_BYTES`），栈上限提升至 `1 MiB`。
  - `fs.state` / `fs.global` 单插件上限提升至 `16 MiB`；`fs.db` 单次查询上限提升至 `20_000` 行 / `5000ms`；`fs.bundle` 单文件上限提升至 `16 MiB`。

---

## 4. `globalThis.fs` 全量能力设计

以下所有 API 均作为同步调用（由 Rust 内部桥接 Tokio / OS 线程执行并响应取消令牌与超时）暴露给 QuickJS，插件代码无需繁琐 `async/await` 样板即可直接顺序编写（同时对 `fetch()` 提供 Promise 包装以兼容标准前端/AI 习惯）。

### 4.1 主动 HTTP/HTTPS 发包：`fs.http` & `globalThis.fetch`

底层复用 `floatsuite-core::repeater`（支持自定义原始请求头大小写/顺序、二进制 Body、TLS `strict_tls: false` 默认忽略自签名证书），并扩展支持自动重定向与可选走本机 Proxy。

- **`fs.http.request(opts)`**（快捷别名：`fs.http.get(url, opts?)`、`fs.http.post(url, body?, opts?)`、`fs.http.put(...)`、`fs.http.delete(...)`、`fs.http.head(...)`、`fs.http.patch(...)`、`fs.http.options(...)`）
  - 入参 `opts`：
    ```js
    {
      url: "https://target:8443/login?a=1", // 或拆写 scheme/host/port/path/query
      method?: "GET",                       // 默认 GET
      headers?: { "Cookie": "a=1", ... },   // 值可为 string 或 string[]
      body?: string | Uint8Array,           // 自动处理二进制或 UTF-8；自动补 Content-Length（可 autoContentLength: false 关闭）
      json?: any,                           // 便捷字段：自动 JSON.stringify 并补 Content-Type: application/json
      timeoutMs?: 10000,                    // 默认 10000，上限 120000
      followRedirects?: false,              // 默认 false（安全测试常需直接看 302 Set-Cookie / Location！）
      maxRedirects?: 5,                     // followRedirects: true 时的最大跳数
      insecure?: true,                      // 默认 true（接受自签名/过期证书）
      sni?: string,                         // 自定义 TLS SNI（测 Host 碰撞/虚拟主机）
      connectHost?: string,                 // 自定义实际连接 IP/域名（不改 Host 头与 SNI）
      recordToHistory?: false,              // [工程决策 4] 默认 false；true 时直接把完成报文写入当前工作区 HistoryStore（即使代理未启动也可记录，且绝不触发拦截死锁或钩子递归）
      historyTags?: string[],               // recordToHistory: true 时附加的 History 标签（默认自动带 ["plugin:<id>"]）
      proxy?: string | true,                // 可选上游代理：传 "http://127.0.0.1:8080" 走指定代理；传 true 走 FloatSuite 本机代理（未启动时抛错；发往本机代理时自动带内部标头 X-FloatSuite-Plugin-Internal: 1，由 floatsuite-proxy 剥离后跳过 Intercept 与插件钩子防死锁/递归，仅记录 History）
      decompress?: true,                    // 默认 true：bodyText 自动解压 gzip/deflate/brotli；原始字节始终保留在 rawBodyBytes
      maxResponseBytes?: 10 * 1024 * 1024   // 默认 10 MiB，上限 32 MiB
    }
    ```
  - 返回值 `HttpResponse`：
    ```js
    {
      ok: true,                 // status >= 200 && status < 300
      status: 200,
      statusText: "OK",
      httpVersion: "HTTP/1.1",
      url: "https://...",       // 最终 URL（含重定向后）
      headers: { "Set-Cookie": ["..."], "Content-Type": "text/html" },
      headersList: [ ["Set-Cookie", "..."], ... ], // 保留原始大小写和重复顺序
      body: string,             // UTF-8 文本（已按 decompress 解压，非 UTF-8 使用 lossy）
      bodyBytes: Uint8Array,    // 解压后（或未压缩）字节
      rawHead: string,          // 原始响应头文本
      rawBytes: Uint8Array,     // 完整原始 HTTP 线缆响应报文
      durationMs: 42,
      redirects: [ { status: 302, location: "/admin" } ],
      error: null               // 仅在 batch 模式下失败项填充 error 字符串；单次调用失败直接 throw Error
    }
    ```
- **`fs.http.raw(opts)`**：直接发送原始 HTTP/1.1 线缆报文（完全保留畸形头、走私测试、CRLF、原始字节）：
  - `opts`: `{ scheme?: "http"|"https", host, port?, raw: string | Uint8Array, timeoutMs?, insecure?, sni?, connectHost?, autoContentLength?: false, recordToHistory?, historyTags?, proxy? }`
  - 返回结构同 `HttpResponse`。
- **`fs.http.batch(requests, opts?)`**：**Rust 原生 Tokio 高并发发包池**（核心高频能力：Shiro key 爆破、目录/API 扫描、参数 fuzzing）。
  - `requests`: `Array<RequestOpts | RawOpts>`（单批上限 `2000` 条）。
  - **[工程决策 5] 流式回调与早停**：`opts`:
    ```js
    {
      concurrency?: 10,                         // 1..=64
      timeoutMs?: 10000,
      delayMs?: 0,
      recordToHistory?: false,                  // 默认批量继承项
      onResult?: (res, index) => void,          // 每完成 1 条即回传 QuickJS 线程（便于实时 task.progress()）
      stopOnMatch?: false                       // 支持：
        // - true：首个 res.ok === true 时立即取消剩余请求
        // - { status?: number | number[], bodyIncludes?: string, headerIncludes?: string }：声明式过滤条件
        // - (res, index) => boolean：自定义 JS 断言回调，返回 truthy 立即触发取消令牌中止剩余在途请求
    }
    ```
  - 实现方式：Tokio 并发池通过 `crossbeam_channel` 将单条完成结果流式泵回 QuickJS 线程执行 `onResult`/`stopOnMatch`，命中或取消时置位共享 `AtomicBool` 立即取消剩余任务。
  - 返回与输入同序的 `Array<HttpResponse>`，单条网络失败不中断整批，而是在对应结果项返回 `{ ok: false, status: 0, error: "...", durationMs }`；被早停或取消跳过的项标记 `error: "cancelled"`。
- **`globalThis.fetch(url, init?)`**：标准 Fetch 风格兼容包装（返回已 resolve/reject 的 `Promise`，提供 `.ok`、`.status`、`.statusText`、`.headers`、`.text()`、`.json()`、`.arrayBuffer()`、`.bytes()`），大幅降低 AI 与 JS 开发者心智负担。

### 4.2 原生 Socket 与 DNS：`fs.net` & `fs.dns`

- **`fs.net.tcpSend(opts)` / `fs.net.tlsSend(opts)`**：
  - `opts`: `{ host, port, data?: string | Uint8Array, timeoutMs?: 5000, readTimeoutMs?: 2000, maxBytes?: 1048576, readUntil?: string | Uint8Array, sni?, insecure?: true }`
  - 连接目标，发送可选 `data`，读取响应直到对端关闭、`readUntil` 命中、`maxBytes` 达到或 `readTimeoutMs` 超时（读超时不抛错，返回已读到的 banner/字节）。
  - 返回：`{ connected: true, data: Uint8Array, text: string, bytesRead: number, durationMs: number, tlsCert?: { subject, issuer, sans, notBefore, notAfter } }`（TLS 额外返回对端证书摘要，极适合资产与证书指纹识别！）。
- **`fs.net.udpSend(opts)`**：
  - `opts`: `{ host, port, data: string | Uint8Array, timeoutMs?: 3000, maxBytes?: 65535, waitResponse?: true }`
  - 返回 `{ data: Uint8Array, text: string, bytesRead: number, durationMs: number }`。
- **`fs.net.probePort(host, port, timeoutMs?)`**：
  - 快速 TCP 端口探活，返回 `{ open: boolean, durationMs: number, error?: string }`。
- **`fs.dns.lookup(host)`**：
  - 系统解析 A / AAAA，返回 `{ host, addresses: string[], ipv4: string[], ipv6: string[], durationMs }`。

### 4.3 后台异步任务引擎：`fs.task` + `export function onTask(name, payload, task)`

让被动抓包钩子（`onRequest` / `onResponse`）与 UI 按钮（`onEvent`）都能零阻塞地启动长耗时扫描/爆破/外部工具任务：

- **派发与控制 API**：
  - `fs.task.spawn(name, payload?, opts?)` → 返回 `{ id: string, name: string, status: "queued" | "running" }`。
    - `opts`: `{ title?: string, timeoutMs?: 600000, dedupeKey?: string }`。
    - **`dedupeKey`（极实用）**：若当前插件已有同 `dedupeKey` 的 `queued`/`running` 任务，直接返回现有任务而不重复派发（例如被动流量连续命中同一站点 50 次，只发 1 次主动 Shiro 探测！）。
  - `fs.task.list(opts?)` → 返回当前插件任务数组 `[{ id, name, title, status, progress, total, message, createdAt, startedAt, finishedAt, error, result }]`（`status`: `"queued" | "running" | "done" | "error" | "cancelled"`）。
  - `fs.task.get(id)` → 查询单个任务状态与结果。
  - `fs.task.cancel(id)` / `fs.task.cancelAll()` → 标记取消，返回是否命中活跃任务。
  - `fs.task.clearFinished()` → 清理已结束的任务历史记录。
- **插件导出的后台任务处理器**：
  ```js
  export function onTask(name, payload, task) {
    // task = {
    //   id: string,
    //   name: string,
    //   title: string,
    //   progress(done, total, message?): void, // 自动节流（>=120ms）触发插件页面重渲染
    //   isCancelled(): boolean,
    //   log(msg): void,
    // }
    // 返回任意可 JSON 序列化的 result（存入 task.result）
  }
  ```
- **渲染上下文增强**：
  - `render(ctx)` 新增 `ctx.tasks`（当前插件最近任务列表），插件可直接把 `task.progress / task.total` 绑定到现有的 `progress` 组件，并放一个 `button` 触发 `onEvent` 调 `fs.task.cancel(id)`！
  - `fs.sleep(ms)`：可被取消中断的休眠函数（仅建议在 `onTask` / `onAction` / `onEvent` 中用于限速/延时探测）。

### 4.4 本机命令执行 & 自由文件读写：`fs.exec` / `fs.shell` / `fs.file` / `fs.env`

- **本机命令执行**：
  - `fs.exec(program, args?, opts?)`
  - `fs.shell(command, opts?)`（Linux/macOS 用 `sh -c`，Windows 用 `cmd /C`）
  - `opts`: `{ cwd?: string, env?: Record<string, string>, stdin?: string | Uint8Array, timeoutMs?: 30000, maxOutputBytes?: 8 * 1024 * 1024 }`（默认 `cwd` 为当前工作区根目录，未打开工作区则为插件目录）。
  - 返回：`{ ok: boolean, code: number, stdout: string, stderr: string, stdoutBytes: Uint8Array, durationMs: number, timedOut: boolean, cancelled: boolean }`。
  - 若任务取消或超时，主动 `child.kill()` + `wait()` 回收子进程，防止僵尸进程残留。
- **自由文件与目录 I/O（`fs.file`）**：
  - 支持绝对路径（包括 `~/` 展开为用户主目录）和相对路径（相对当前工作区根目录；无工作区时相对插件目录）：
  - `fs.file.readText(path)` / `fs.file.readBytes(path)` / `fs.file.readLines(path)` / `fs.file.readJson(path)`
  - `fs.file.writeText(path, content)` / `fs.file.writeBytes(path, bytes)` / `fs.file.appendText(path, content)`（自动创建父目录）
  - `fs.file.exists(path)` / `fs.file.stat(path)`（返回 `{ exists, isFile, isDir, size, modifiedAtMs }`）
  - `fs.file.list(dirPath)`（返回 `[{ name, path, isFile, isDir, size }]`）
  - `fs.file.mkdir(dirPath)` / `fs.file.remove(path, opts?)`（`{ recursive?: false }`）
  - 单文件读写保护上限提升至 `64 MiB`（防止误读几 GB 视频把 QuickJS OOM 搞崩，同时足够任何大字典/报告）。
- **环境与元信息（`fs.env`）**：
  - `fs.env.get(name)` / `fs.env.all()`
  - `fs.env.workspaceDir()`（当前工作区路径或 `null`）
  - `fs.env.pluginDir()`（当前 `.plugin/` 包目录路径）
  - `fs.env.proxyAddr()`（当前本地 Proxy 监听地址如 `"http://127.0.0.1:8080"` 或 `null`）
  - `fs.env.os()`（`"linux" | "macos" | "windows"`）、`fs.env.arch()`（`"x86_64" | "aarch64"` 等）

### 4.5 工作台全模块联动：`fs.history` / `fs.notify` / `fs.clipboard` / `fs.repeater`

- **`fs.history`**（直接对接当前工作区 `HistoryStore`）：
  - `fs.history.query(filter?)`：`{ search?, searchPayload?, method?, statusClass?, hideStatic?, host?, limit?: 100, offset?: 0 }` → 返回摘要数组 `[{ id, timestampMs, scheme, host, port, method, path, query, statusCode, responseLen, mimeType, durationMs, tls, tags, note }]`。
  - `fs.history.get(id)` → 返回完整详情 `{ ...summary, request: { method, path, query, headers, body, bodyBytes, rawBytes }, response: { status, statusText, headers, body, bodyBytes, rawBytes } }`。
  - `fs.history.count(filter?)` → 整数总数。
  - `fs.history.addTag(id, tag)` / `fs.history.setTags(id, tags[])` / `fs.history.setNote(id, note)` → 直接给抓包历史打标和写备注（需要给 `floatsuite-core::HistoryStore` 新增 `update_tags` / `update_note` 方法，并触发 App 侧 History 列表刷新）。
- **即时宿主动作（不限于 `onEvent` 返回值，在 `onTask` / `onAction` / `onRequest` / `onResponse` 均可随时调用）**：
  - **[工程决策 6] `fs.notify(message, tone?)`**：`tone` 支持 `"info" | "success" | "warning" | "danger"`。在 `floatsuite-app` 中复用 `cpui 0.4.3` 原生内置的 `ui.toast(...)` 弹出非阻塞彩色 Toast，同时更新底部状态栏 `status_message`（既优雅醒目又无需自建浮层，且便于无头测试断言）。
  - **[工程决策 7] `fs.clipboard.write(text)` / `fs.clipboard.read()`**：在 `PluginHostServices` 上抽象 `ClipboardProvider`：桌面实机走 `arboard`（workspace 已有，支持 macOS/Windows/Linux 工作线程直接同步读写，写入同时发出 `CopyClipboard` 事件同步宿主剪贴板），无头测试（`new_headless_for_test`）与 `DryRun` 模式走纯内存假剪贴板，绝不触碰宿主机剪贴板且无 GUI 线程死锁风险。
  - `fs.repeater.open(spec)`（直接打开新 Repeater 标签页）
  - `fs.terminal.run(command, opts?)`（发送到浮动终端执行）

### 4.6 渗透与调试实用工具库增强

全部在 Rust 侧原生实现，零额外 crate 引入（利用 workspace 已有依赖）：
- **`fs.compress`**：补齐 `deflate` / `inflate`、`brotliCompress` / `brotliDecompress`（保留已有 `gzipCompress` / `gzipDecompress`）。
- **`fs.encoding`**：补齐 `urlEncode` / `urlDecode`、`htmlEncode` / `htmlDecode`、`unicodeEncode` / `unicodeDecode`、`jwtDecode(token)`（解析 header + payload + signature 而不抛异常）。
- **`fs.crypto`**：补齐 `hmacSha1` / `hmacSha512`（已有 `hmacSha256`）、`pbkdf2Sha256(password, salt, iterations, keyLen)`、`murmur3(bytes)`（标准 32-bit MurmurHash3，一行算 Shodan/FOFA `favicon.ico` hash！）、`uuid()`、`randomString(len, charset?)`。
- **`fs.httpUtil`**：
  - `parseUrl(url)` → `{ scheme, host, port, path, query, params, fragment, origin }`
  - `parseQuery(query)` / `buildQuery(obj)`
  - `parseCookies(cookieHeader)` / `parseSetCookie(setCookieHeader)`
  - `parseRawHttp(rawBytesOrText)` → 解析原始请求或响应为结构化 `{ method/status, path/statusText, headers, headersList, body, bodyBytes }`
  - `buildRawHttp(spec)` → 构造规范 HTTP/1.1 原始报文

---

## 5. `check_plugin`（AI 验证）Dry-Run 保护机制

尽管正常运行时完全放开，但 AI 助手在编写/修复插件后会调用 `check_plugin` 自动试跑 `onRequest` / `onResponse` / `render` / `onEvent` / `onTask`。为了避免验证阶段意外向公网发包、执行 `rm` 或修改本机文件：

- `PluginHostServices` 携带 `mode: PluginHostMode`（`Live` | `DryRun`）。
- 正常 `PluginManager` 永远运行在 `PluginHostMode::Live`（无任何限制）。
- `verify::check_plugin` 运行在 `PluginHostMode::DryRun`：
  - `fs.http.*` / `fetch` / `fs.net.*` / `fs.dns.*` 返回结构完整的合成模拟响应（例如 HTTP `200 OK`、空 body、含 `x-floatsuite-dry-run: 1` 头），同时完整校验入参格式是否合法！
  - `fs.exec` / `fs.shell` 返回 `{ ok: true, code: 0, stdout: "", stderr: "", dryRun: true, ... }`，不真实拉起外部进程。
  - `fs.file.write*` / `appendText` / `mkdir` / `remove` 写入内存 overlay（如同现有 `sandbox_bundle_overlay`），`fs.file.read*` 优先读 overlay 再读真实文件。
  - `fs.task.spawn` 在 `DryRun` 中会同步试跑 1 次对应的 `onTask`（限制 500ms 超时），从而让 `check_plugin` 也能顺带检验 `export function onTask` 的语法与运行时错误！

---

## 6. 跨 Crate 修改范围

1. **`crates/floatsuite-core`**：
   - `storage.rs`：新增 `HistoryStore::update_tags(id, &[String])`、`HistoryStore::update_note(id, &str)`、`HistoryStore::add_tag(id, &str)`（含单测）。
   - `repeater.rs`：复核并导出面向插件的底层连接辅助（支持可选 `connect_host`、`sni`、HTTP 代理 `CONNECT` / 绝对路径转发与重定向封装，避免代码重复）。
2. **`crates/floatsuite-proxy`**：
   - `server.rs`：检测并剥离内部标头 `X-FloatSuite-Plugin-Internal: 1`（仅在转发上游前移除），携带该标头的插件自发请求跳过手动 Intercept 队列与 `onRequest`/`onResponse` 插件钩子，仍正常记录至 `HistoryStore`，彻底杜绝 `proxy: true` 死锁与无限递归。
3. **`crates/floatsuite-plugin`**：
   - `Cargo.toml`：引入 workspace 已有依赖 `tokio`、`tokio-rustls`、`rustls`、`brotli`、`httparse`、`arboard`。
   - 新增模块：
     - `net_api.rs`：`fs.http`（含 `batch` Tokio 并发池 + 流式 `onResult`/`stopOnMatch` + `recordToHistory` + `proxy`）、`fs.net`（TCP/TLS/UDP/probePort + 证书信息提取）、`fs.dns`。
     - `sys_api.rs`：`fs.exec` / `fs.shell`、`fs.file`、`fs.env`、`fs.sleep`。
     - `tasks.rs`：`PluginTaskManager` + 独立后台任务 Worker 池（4 线程）+ `fs.task.*` 状态/取消/进度。
     - `util_api.rs`：`fs.httpUtil`、新增 `fs.crypto`/`fs.encoding`/`fs.compress` 扩展函数与 `globalThis.fetch` JS shim。
   - `pool.rs`：拆分为 Fast 池（`onRequest`/`onResponse`/`render`）与 Interactive 池（`onEvent`/`onAction`）。
   - `host_api.rs`：扩展 `PluginStateStore` / `PluginHostServices`（挂载 `HistoryStore`、`workspace_root`、`proxy_addr`、`HostEventSink`、`ClipboardProvider`、`PluginTaskManager`、`PluginHostMode`），注入 `fs.history` / `fs.notify` / `fs.clipboard` / `fs.repeater` / `fs.terminal` / `fs.task`，以及每线程 `ActiveInvocationContext` 截止时间钳位与 `render()` 守卫。
   - `quickjs.rs`：支持 `invoke_task`、`onEvent`/`onAction` 超时调至 `30s`、`render` 超时调至 `500ms`、VM 内存上限调至 `128 MiB`、透传 `ctx.tasks` 给 `render(ctx)`。
   - `manager.rs`：透传 `PluginTaskManager`、重载/禁用/切工作区时自动取消对应插件任务；`attach_history_store` / `set_workspace_root` / `set_proxy_addr` / `set_host_event_sink` / `set_clipboard_provider`。
   - `verify.rs`：`DryRun` 模式全链路覆盖，并试跑已导出的 `onTask`（如果插件在验证过程中 `spawn` 了任务）。
4. **`crates/floatsuite-app`**：
   - `backend.rs` & `state.rs`：在工作区打开/关闭、代理启停时同步挂载 `HistoryStore` / `workspace_root` / `proxy_addr` 到 `PluginManager`；无头模式注入内存 `ClipboardProvider`；注册 `HostEventSink` 处理后台插件发来的 `Notify`（走 `cpui::ui.toast` + `status_message`）/ `CopyClipboard` / `OpenRepeater` / `RunTerminal` / `HistoryChanged` 事件（并通过 `Waker` 唤醒 UI 线程）。
   - `state.rs` (`AI_SYSTEM_PROMPT`)：完整更新插件 API 契约说明，让内置 AI 助手熟练使用主动发包、`fs.http.batch`、`fs.task` + `onTask`、`fs.exec`、`fs.file`、`fs.history`、`fs.net` 等全部新能力。
   - `tests/workbench_harness.rs` & `crates/floatsuite-plugin` 单测：完整覆盖本地真实 HTTP/TCP 测试服务器发包、`batch` 并发与 `stopOnMatch`/`onResult`、`recordToHistory`、后台任务进度与取消、`fs.exec`/`fs.file`、`fs.history` 查询打标、`check_plugin` DryRun 保护及 UI 自动刷新。

---

## 7. 留给实现者决定的细节（Left to Builder）

- `fs.http.batch` 内部 Tokio 信号量 / `FuturesUnordered` 调度细节与错误格式化文案。
- `fs.net.tlsSend` 证书字段解析优先使用 workspace 已有 `rcgen`/`x509-parser`（或轻量 DER 摘要）。
- `fs.task` 进度更新触发 `StateChangeSink` 的节流窗口（建议 `100~150ms`）与任务完成即时刷新。
- `globalThis.fetch` JS 适配层挂在 `install_host_api` 初始化脚本中的具体写法。
