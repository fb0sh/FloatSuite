# QuickJS-NG 插件系统规范

实现位于 [floatsuite-plugin](../../crates/floatsuite-plugin/src/lib.rs)、[plugins.rs](../../crates/floatsuite-app/src/views/plugins.rs) 与 [plugin_page.rs](../../crates/floatsuite-app/src/views/plugin_page.rs)。设计目标：**零外部运行时依赖、`.plugin/` 目录包分发、自由布局可视化页面、原生 Rust 高并发主动能力与后台任务引擎**。

## 发现、优先级与生命周期

- **目录包最小标准结构、分模块与第三方库**：仅支持 `<name>.plugin/` 目录包；新建模板与 AI 保存默认生成最小标准结构（`package.json` + `index.js`，向后兼容无 `package.json` 的旧目录；入口按 `package.json` 的 `"module"`/`"main"` 优先，回退 `index.js`/`plugin.js`/`index.mjs`；标准 JavaScript ESM）。内置沙箱化模块加载器（[module_loader.rs](../../crates/floatsuite-plugin/src/module_loader.rs)）：支持相对路径子模块（`.js`/`.mjs`/`.cjs`/`.json`/`/index.js`）、`package.json` 入口与 `node_modules/` 纯 JS 第三方库（ESM `exports`/`module`/`main`、Scoped 包与轻量 CommonJS `require()` 桥接，严格沙箱在当前 `.plugin/` 内、单文件上限 `4 MiB`、每上下文上限 `512` 模块，并补齐 `TextEncoder`/`TextDecoder`/`URL`/`URLSearchParams`/`atob`/`btoa`/`crypto`/`console`/`structuredClone` 等 Web 标准全局对象；对 `node:*` 内建模块给出明确报错）。扫描全局用户插件目录与 `<workspace>/.floatsuite/plugins/`；同 `manifest.id` 时工作区插件覆盖全局插件。启动时自动同步完整人机可读 SDK 手册至 `~/.floatsuite/docs/PLUGIN_SDK.md`。
- **独立渲染 Tab、源码编辑与实时热重载**：点击侧栏 `.plugin/` 目录包打开纯渲染 Tab（`TabKind::Plugin`）；点击左侧展开箭头打开入口或子模块进入普通代码编辑器 Tab（侧栏与全局搜索自动忽略 `node_modules/`），保存或外部修改 `.floatsuite/plugins/` 下任意子模块/`package.json` 或 `npm install` 更新 `node_modules` 均自动重建 QuickJS 上下文并热重载生效。
- **三池隔离与生命周期**：
  - **Fast 池（2..6 线程）**：运行 `onRequest` / `onResponse`（200ms）与 `render(ctx)`（500ms，纯视图计算，禁止网络/命令/副作用调用）。
  - **Interactive 池（2 线程）**：运行 `onEvent` / `onAction`（30s，支持直接同步发包或调轻量外部命令）。
  - **Background Task 池（4 线程）**：运行 `export function onTask(name, payload, task)`（默认 10min，上限 30min；单插件上限 8 个在途任务，全局上限 64；支持 `dedupeKey` 去重、节流进度刷新与取消）。
  - 停用、热重载或切换工作区时自动取消对应在途后台任务；停用插件暂停代理钩子与 `onAction`，但仍允许在插件页手动触发 `onEvent`/`onTask` 调试。
  - 单 VM 内存上限 `128 MiB`（栈 `1 MiB`）。

## 插件契约

插件清单统一声明在 `<name>.plugin/package.json`（顶层 `name`/`version`/`description`/`main` + `"floatsuite": { id?, displayName, priority?, scopes?, methods?, contentTypes?, maxBodyBytes?, observeOnly?, ignoreSelfProxy?, actions? }`），入口脚本无需重复 `export const manifest`（仍向后兼容旧插件的 `export const manifest` 覆盖），只需按需导出钩子：

- **`package.json` 清单**：`name`/`floatsuite.id`、`floatsuite.displayName`、`priority`（默认 `100`）、`scopes`、`methods`、`contentTypes`、`maxBodyBytes`、`observeOnly`、`ignoreSelfProxy`、`actions`（10 处右键目标与多级子菜单）；全局插件库直接零执行读取 `package.json`。
- `export function onRequest(req)` / `export function onResponse(req, res)` / `export function onWsMessage(conn, msg)`：流经 Proxy 的 HTTP/WebSocket 流量钩子，经 Rust 侧 `ScopeMatcher` 预过滤，懒加载 `body`/`bodyBytes`；需要主动探测时推荐直接 `floatsuite.task.spawn(...)` 派发后台任务。
- `export function onWorkspaceOpen(info)` / `export function onProxyState(state)` / `export function onTick(tick)`：可选插件生命周期钩子（`onTick` 需在清单声明 `tickIntervalSecs >= 5`）。
- `export function onAction(actionId, ctx)`：右键菜单或模块动作，支持全套跨模块 `ActionEffects`（`openRepeater`/`replaceRepeater`/`replaceProxy`/`saveFile`/`sendToAi`/`sendToTerminal`/`openHistory`/`openFile`/`openDatabase`/`openPlugin`/`notify`/`copy`）。
- `export function render(ctx)` / `export function onEvent(eventId, payload, ctx)`：自由布局声明式页面（`centered`/`full`、`split`/`tabs`/`scroll`/`box`/`collapse`/`httpView`/`progress`/`tags`/可选中 `table`、页内多级 `contextMenu` 与自动跨模块 `context`），`ctx.tasks` 实时携带该插件后台任务列表。
- `export function onTask(name, payload, task)`：后台任务处理器，提供 `task.progress(done, total, msg?)`、`task.isCancelled()`、`task.log(msg)`。

## 原生能力 `globalThis.floatsuite` 与 `DryRun` 验证

- **主动网络（`floatsuite.http` + `fetch()` / `floatsuite.net` / `floatsuite.dns`）**：
  - `floatsuite.http.{request, get, post, put, patch, delete, head, options, raw, batch}`：基于共享 Tokio 多线程运行时；支持自定义 `sni`/`connectHost`、重定向、自动解压、`recordToHistory: true`（直写 `history.flow` 不经过拦截）、`proxy: true`（附带内部标头由 `floatsuite-proxy` 剥离并跳过 Intercept 与插件钩子防递归死锁）；`batch` 支持 1..64 并发、流式 `onResult` 与布尔/对象/函数三合一 `stopOnMatch`。
  - `floatsuite.net.{tcpSend, tlsSend, udpSend, probePort}`（TLS 附带对端证书 SHA-256 摘要）与 `floatsuite.dns.lookup`。
- **后台任务与休眠**：`floatsuite.task.{spawn, list, get, cancel, cancelAll, clearFinished}` 与可取消的 `floatsuite.sleep(ms)`。
- **本机命令（慎用 · 故意开放）与自由文件**：`floatsuite.exec` / `floatsuite.shell`（故意开放，由 `plugins.toml` `[runtime].allow_exec` 热开关管控，默认 `true`；禁止在 `render`/`onSearch`/`onRequest`/`onResponse` 调用；超时与取消自动按进程组/进程树 kill；提供 `floatsuite.exec.isAllowed()` 与跨平台 `floatsuite.exec.which(program)`；插件商店与验真器自动标记红色 `exec` 高风险徽章与提示）、`floatsuite.file.*`（自由读写绝对路径/`~/`/相对工作区路径，单文件上限 `64 MiB`）、`floatsuite.env.*`（含 `pluginHomeDir()`）。
- **跨工作区插件家目录（`floatsuite.home`）**：每个插件拥有跨工作区持久化目录 `~/.floatsuite/plugin-home/<plugin-id>/`（升级插件与切换工作区均不丢失，适合存放外部工具/JAR、共享字典与跨项目 SQLite），严格沙箱防逃逸，提供 `dir()`/`root()`/`path(rel?)`/`ensure()`/`exists`/`stat`/`list`/`mkdir`/`readText`/`writeText`/`readBytes`/`writeBytes`/`readJson`/`writeJson`/`readJsonl`/`appendJsonl`/`remove`/`clear`/`sqlite("home.db")`；`Plugins` 详情页提供「打开家目录」一键定位。
- **工作台联动**：`floatsuite.history.{query, get, count, addTag, setTags, setNote}`、`floatsuite.notice.{push, list, clear, markRead}`、`floatsuite.badge.{set, clear}`（控制侧栏插件条目的实时数字/状态角标）、`floatsuite.notify(msg, tone?)`（原生 `cpui` Toast + 状态栏）、`floatsuite.clipboard.{read, write}`、`floatsuite.repeater.open`、`floatsuite.terminal.run`。
- **项目级独立数据目录与包资源**：每个插件在当前工作区独占隔离目录 `<workspace>/.floatsuite/data/<plugin-id>/`（无共享 `data.db`），提供 `floatsuite.data.*`（文本/JSON/JSONL/二进制读写与目录管理，单文件上限 `16 MiB`）与按需独立 SQLite `floatsuite.data.sqlite("xxx.db")`（表名自由无前缀、WAL 模式、上限 `20,000` 行 / `5s`，点击侧栏任意 `.db` 文件仍可直接在内置只读 SQLite 预览器查看），以及 `floatsuite.bundle`（`.plugin/` 包内资源读写，上限 `16 MiB`）。
- **渗透工具库、归档、对话框与轻量 Node 垫片**：`floatsuite.crypto`（哈希/HMAC/`pbkdf2Sha256`/`murmur3`/AES/RSA/国密 SM2·SM3·SM4/DES·3DES/TOTP·HOTP/`uuid`/`randomString`）、`floatsuite.encoding`、`floatsuite.compress`、`floatsuite.archive`（`listZip`/`unzip`/`untarGz`/`zip`）、`floatsuite.dialog`（`openFile`/`openFiles`/`openFolder`/`saveFile`）、`floatsuite.diff.open`、`floatsuite.ws.connect`、`floatsuite.http.stream`、`floatsuite.history.{wsList, wsGet}`、`floatsuite.repeater.openWs`、`floatsuite.httpUtil`、`floatsuite.log`，并内置 `globalThis.Buffer` 及虚拟 `"node:buffer"` / `"node:path"` / `"node:url"` 模块垫片。（兼容期保留 `globalThis.fs` 指向同一对象。）
- **`check_plugin` `DryRun` 保护与零窗口插件 CLI**：
  - AI 调用 `check_plugin` 时自动切入 `PluginHostMode::DryRun`（网络/AI/浏览器/本机命令/WS/对话框均走可编程模拟桩 `test_http`/`test_ai`/`test_browser`/`test_exec`/`test_ws`/`test_dialog`、文件写入走内存覆盖层、插件数据与插件家目录均挂载临时隔离目录、剪贴板走内存实现，同步试跑 `onTask`，并支持附加 `test_script` 自定义 ESM 断言脚本），不污染磁盘或发真实流量。
  - 主程序内置零窗口 CLI（[cli.rs](../../crates/floatsuite-app/src/cli.rs)，在 `cpui::run` 前截获，支持 Windows `AttachConsole` 与 macOS `-psn_*` 过滤）：
    - `floatsuite plugin check <dir|entry> [--scenario <file.json>] [--test-script <file.js>] [--json]`
    - `floatsuite plugin run (<script.js> | -e <code>) [--plugin <dir>] [--scenario <file.json>] [--allow-http] [--allow-exec] [--timeout-ms N] [--json]`（隔离 QuickJS-NG 沙箱，内置 `floatsuite.*`、`"floatsuite:plugin"`、`globalThis.plugin` 与 `assert.*`）
    - `floatsuite plugin screenshot <dir> --out <path.png> [--width 1280] [--height 800] [--scale 2] [--theme light|dark] [--sidebar] [--scenario <file.json>] [--events '<json>'] [--json]`（通过 `cpui-test::Harness` + 系统字体无头 CPU 渲染真实插件 UI PNG）
  - **Agent 三层自动发现**：内置 `run_shell` 与内置 PTY 终端自动注入 `FLOATSUITE_BIN`；桌面端每次启动原子写入 `~/.floatsuite/runtime.json`（含 `exe` 路径与 CLI 模板），并在内置 Agent System Prompt `<runtime_cli>` 块中实时注入可执行路径与命令用法。
