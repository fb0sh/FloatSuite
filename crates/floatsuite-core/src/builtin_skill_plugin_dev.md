---
name: plugin-dev
description: Build, architect, debug, and verify production-grade FloatSuite QuickJS-NG .plugin/ bundles following best practices for hooks, dual-pool state persistence, background tasks, overlay lifecycles, and check_plugin verification. Use whenever creating, refactoring, or debugging a FloatSuite plugin.
---

<!-- FloatSuite 内置维护技能：随版本更新自动覆盖同步；如需自定义请新建自己的技能目录 -->

# FloatSuite 插件开发最佳实践（SDK v2.9）

新建、重构或排障任何 FloatSuite `.plugin/` 插件时，按以下 6 条工程规范执行：

## 1. 先读权威文档，禁止凭记忆猜 API
- 涉及钩子、网络发包、存储、任务或右键动作：先 `read_file` `~/.floatsuite/docs/PLUGIN_SDK.md`。
- 涉及 `render(ctx)` 界面设计与组件选型：再 `read_file` `~/.floatsuite/docs/PLUGIN_UI_DESIGN.md`（或配合 `/skill:plugin-ui-design`）。
- 涉及工具参数与 `check_plugin` 报告字段：参考 `~/.floatsuite/docs/AGENT_TOOLS.md`。

## 2. 目录包结构与模块化（严禁单文件）
- 统一采用 `.plugin/` 目录包结构：
  - `package.json`：声明 `name`、`version`、`main: "index.js"` 与 `floatsuite: { id, name, description, scopes, methods?, contentTypes?, actions? }`；
  - `index.js`：薄入口，只做钩子编排与页面拼装；
  - `lib/*.js`：按职责拆出匹配引擎、存储层、探测逻辑、UI 子模块；
  - 字典 / 规则等静态资源直接放包内，通过 `floatsuite.bundle.readText` / `readJson` 读取（不要硬编码超大数组在源码里）。
- **精确声明 `scopes` / `methods` / `contentTypes`**：避免无过滤拦全量静态资源拖慢代理。

## 3. 双池架构与状态持久化铁律（最高频踩坑点）
- FloatSuite 的 `render(ctx)` / `onSearch` 运行在 **Fast 池**，`onRequest` / `onResponse` / `onEvent` / `onTask` 运行在独立执行池——**严禁用 JS 模块级全局变量跨钩子/跨渲染传状态**。
- 三层数据各司其职：
  1. **页面瞬态交互态**（搜索框、Tab、当前选中项 `sel`）：放在 `ctx.values`（通过 `onEvent` 返回 `{ setValues: { ... } }` 写回）或控件 `stateKey` 自动持久化；
  2. **项目级结构化记录 / 列表 / 检索**：使用工作区隔离的 `floatsuite.data.sqlite("store.db")` 或 `floatsuite.data.writeJson`（存放在 `<workspace>/.floatsuite/data/<plugin-id>/`）；
  3. **跨工作区持久化资产 / 外部工具 / 全局配置**：使用插件家目录 `floatsuite.home`（存放在 `~/.floatsuite/plugin-home/<plugin-id>/`，升级插件或切换工作区均不丢失；支持 `dir()` / `path(rel)` / `ensure()` / `readJson` / `writeJson` / `sqlite("home.db")`）；
  4. **导出/保存到用户工作区文件**（如 Markdown 报告、JSON 清单、`.http` 请求）：优先使用工作区沙箱 SDK `floatsuite.workspace.{writeText, writeJson, readText, list, open}`（写完可调 `floatsuite.workspace.open(relPath)` 直接在工作台打开）。

## 4. 钩子职责、后台任务与通知联动
- **`render(ctx)` / `onSearch` 必须纯只读、快返回**：禁止发起网络请求、调用 `sleep`/`exec`/`shell` 或执行写盘操作；`onRequest` / `onResponse` 热路径同样禁止调用 `exec`/`shell`（请 `task.spawn` 到后台执行）。
- **本机命令执行（`floatsuite.exec` / `floatsuite.shell`，⚠️ 慎用 · 故意开放）**：
  - 故意开放用于集成用户本机 CLI / `java -jar` / `python3` 等工具（外部工具包推荐引导用户放入 `floatsuite.home.dir()` 而非打包进 `.plugin/`）；
  - 优先用参数数组形式 `floatsuite.exec(program, args, opts)` 避免 Shell 注入；调用前在 UI/任务中检查 `floatsuite.exec.isAllowed()`（受 `plugins.toml` `runtime.allow_exec` 管控）与 `floatsuite.exec.which(program)`；离线校验配合 `check_plugin` 的 `test_exec` 桩。
- **耗时扫描 / 主动发包 / AI 推理一律走 `onTask`**：在 `onEvent` / `onAction` / 匹配命中时调用 `floatsuite.task.spawn(name, payload, { title, ref })`，在 `onTask` 内轮询 `task.isCancelled()` 并上报 `task.progress(done, total, msg)`；网络请求与 AI 调用统一设置合理 `timeoutMs`，避免拖死任务池。
- **使用宿主 AI 能力（`floatsuite.ai.*`）时借用用户配置、严禁自存 Key**：
  - 在设置页用 `ui.select("ai_model", floatsuite.ai.modelOptions(), { stateKey: "ai_model" })` 与 `floatsuite.ai.reasoningOptions(selectedModel)` 让用户选择已有模型与思考档位（默认值 `""` 表示跟随 FloatSuite 全局默认）；
  - 单次结构化提取优先 `floatsuite.ai.json(...)`（自动解析 JSON 并带自修复重试），复杂多步探索/测绘使用 `floatsuite.ai.agent({ tools, maxSteps, outputFormat, onDelta, onStep })`；实时展示 Agent 思考/流式正文与工具轨迹时，把流式状态写入零磁盘 IO 的 `floatsuite.cache` 并节流调用 `floatsuite.ui.refresh()`（≥120ms），最终结构化成果再落盘 SQLite；
  - 永远先检查 `floatsuite.ai.isConfigured()`，未配置时用清晰 `ui.alert` 引导用户在「设置 → AI」配置。
- **高价值原生能力速查**：
  - **WebSocket & SSE**：代理 WS 帧拦截用 `onWsMessage(conn, msg)`，主动 WS 用 `floatsuite.ws.connect(url, opts?)`，消费 SSE 流用 `floatsuite.http.stream(url, { onSseEvent })`，历史查询与重放用 `floatsuite.history.{wsList, wsGet}` / `floatsuite.repeater.openWs(...)`；
  - **密码学与安全工具**：`floatsuite.crypto` 原生提供 RSA（PKCS#1/OAEP/验签）、国密 SM2/SM3/SM4、DES/3DES、TOTP/HOTP；同时内置 `globalThis.Buffer` 及虚拟 `"node:buffer"` / `"node:path"` / `"node:url"` 兼容垫片；
  - **交互与归档**：选择本机文件/目录优先用 `floatsuite.dialog.{openFile, openFiles, openFolder, saveFile}`（勿让用户手输路径）；解压/打包用 `floatsuite.archive.{unzip, untarGz, zip, listZip}`；文本对比用 `floatsuite.diff.open(left, right, opts?)`；
  - **生命周期钩子**：按需导出 `onWorkspaceOpen(info)`、`onProxyState(state)` 与 `onTick(tick)`（需在清单声明 `tickIntervalSecs >= 5`）。
- **高价值结果主动推送可点击通知**：调用 `floatsuite.notice.push({ title, message, tone, onClick: { type: "plugin", event: "inspect", payload: { id } } })`，让用户点通知即可直达目标条目。
- **无缝衔接工作台流转**：表格行与 `ui.httpView` 附带 `context: ui.requestContext(...)`，自动获得右键「保存为 Request / 发送到下游 / AI 分析 / 复制 cURL / 交给其他插件」。

## 5. 浮层与页面生命周期规范
- `ui.drawer` / `ui.dialog` 必须**常驻**、**`id` 固定**、置于 **`ui.page.body` 顶层**，仅通过 `open: Boolean(...)` 控制显隐；**禁止**条件渲染（选中才 push 节点）、**禁止**嵌套在 `ui.tabs` / `ui.scroll` 子层、**禁止**把选中项 key 拼进 `id`。宽表格详情推荐使用 `{ mask: false, attach: "edge", belowTabs: true }`（贴边非模态不遮黑、动态避让顶部 `ui.tabs`，点击其他行直接换选；也可用 `inset: { top, right, bottom, left }` 精确控高）。
- 绑定 `closeEvent` 清理选中态：宿主点 `✕`（`reason: "dismiss"`）、按 `Esc`（`reason: "escape"`）、开启 `closeOnOutsideClick: true` 或点遮罩（`reason: "outside"`）以及切走标签页（`reason: "page_leave"`）都会自动派发该事件并回写 `setValues`。
- 需要感知页面重新挂载首帧时，直接读取 `ctx.page`（`{ id, mountId, isFirstRender }`）。

## 6. `check_plugin` 全链路闭环验证（交付前必跑）
每次新建或修改 `.plugin/` 内任意文件后，**必须**调用 `check_plugin` 验证到绿灯：
1. 有 `onRequest` / `onResponse`：传入贴近真实场景的 `test_request` / `test_response`，检查写入数据后的 `post_hook_render_check`；
2. 有 `onAction` 或主动 HTTP 探测（`floatsuite.http.*` / `onTask`）：传入 `test_action` 与 `test_http` 模拟响应桩，一次验证右键触发 → 后台发包命中 → 写库 → 重渲染全链路；
3. 有 `onEvent` / `ui.drawer` / `ui.dialog`：传入多步 `test_events`（例如 打开 → 关闭 → 同 `id` 再打开）并设置 **`test_page_mount: true`**，核对每步 `render_summary`（`node_count` / `table_count` / `open_overlays`）及重挂后 `open_overlays_after_remount` 为空；
4. 有 `onTask` / `onWsMessage`：传入 `test_task` / `test_ws_message`（可配合 `test_http`、`test_ai`、`test_browser`、`test_exec`、`test_ws` 与 `test_dialog` 模拟全套宿主返回）覆盖所有路径；
5. **复杂断言与外部测试脚本**：
   - 可直接在 `check_plugin` 传入 `test_script`（内联 ESM 脚本，内置 `import * as p from "floatsuite:plugin"`、`globalThis.plugin`（含 `render()`/`callEvent()`/`callRequest()`/`callResponse()`/`callWsMessage()`/`callAction()`/`callTask()`）、`assert.*` 与 `console.log`，默认导出写入 `script_check.result`）；
   - 或通过 CLI 在隔离 QuickJS-NG 沙箱直接跑外部测试文件与无头 UI 截图：
     - **定位命令顺序**：优先 `$FLOATSUITE_BIN`（内置 `run_shell` 与内置终端已自动注入）→ `PATH` 中的 `floatsuite` → 读取 `~/.floatsuite/runtime.json` 的 `"exe"` 字段（桌面端每次启动自动更新，适配 macOS `.app` 与 Windows 绿色版）；
     - **运行外部验证脚本**：`"$FLOATSUITE_BIN" plugin run test.js --plugin <dir> [--scenario scenario.json] [--allow-http] [--allow-exec] [--json]`（也支持 `-e '<code>'`）
     - **独立目录校验**：`"$FLOATSUITE_BIN" plugin check <dir> [--scenario scenario.json] [--test-script test.js] [--json]`
     - **无头 UI 截图**：`"$FLOATSUITE_BIN" plugin screenshot <dir> --out preview.png [--theme light|dark] [--scenario scenario.json] [--events '[{"id":"...","payload":{}}]'] [--json]`（纯 CPU 渲染，无需显示器）
6. 确认 `ok: true`、`logs` 中无被 `try/catch` 吞掉的 `error`、清理合理的 UI 布局/设计警告后再回复用户。
