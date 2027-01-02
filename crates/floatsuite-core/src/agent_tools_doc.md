<!-- FloatSuite 内置维护文档：每次启动时自动与当前版本同步至 ~/.floatsuite/docs/AGENT_TOOLS.md -->

# FloatSuite AI 助手工具与插件开发闭环指南

## 1. 工作区内置工具（22 个）

所有工具均受工作区沙箱保护，严禁逃逸工作区或覆写 `history.flow` / `stream.proxy` / `console.browser` / `chat/` / `config/`：

1. **`get_active_context()`**：获取当前打开的标签页/文件/插件路径、报错摘要及选中流量。用户提到「当前插件 / 这个脚本 / 这个文件」时，**先调用此工具定位路径，不要向用户索要源码**。
2. **`list_files(path?, max_depth?)`**：列出工作区目录、`~/.floatsuite/plugins`、`~/.floatsuite/docs` 或 `~/.floatsuite/agents/skills` 下的文件树。
3. **`search_files(query, path?)`**：在工作区、全局插件、文档或技能目录内全文检索代码与文本。
4. **`read_file(path, start_line?, end_line?)`**：按行分页读取工作区文件、全局插件 `~/.floatsuite/plugins/<name>.plugin/...`，以及只读文档 `~/.floatsuite/docs/*.md`、`~/.floatsuite/agents/AGENTS.md` 与技能说明 `~/.floatsuite/agents/skills/...`。
5. **`edit_file(path, target, replacement, replace_all?)`**：对已有文件执行精确查找替换。
6. **`write_file(path, content, overwrite?)`**：新建或覆写文件（自动创建父目录并触发插件热重载）。
7. **`check_plugin(path, test_request?, test_response?, test_ws_message?, test_action?, test_http?, test_ai?, test_browser?, test_exec?, test_ws?, test_dialog?, test_event?, test_events?, test_page_mount?, test_task?, test_script?)`**：在独立隔离的 QuickJS + 临时 `.floatsuite/data/` + 临时 `plugin-home/` 沙箱中编译并 dry-run `.plugin/` 目录包（支持传目录、入口或包内任意子模块路径），校验语法、`package.json` / `manifest`、`render(ctx)` 页面 Schema（报错附出错列附近 JSON 片段），并支持模拟 HTTP/WS 流量、右键动作 `test_action`、沙箱 HTTP/AI/浏览器/命令/WS/对话框桩（`test_http`/`test_ai`/`test_browser`/`test_exec`/`test_ws`/`test_dialog`）、单事件/多步事件序列 `test_events`、`test_page_mount`、`test_task` 以及自定义 ESM 断言脚本 **`test_script`**（内置 `import * as p from "floatsuite:plugin"`、`globalThis.plugin` 与 `assert.*`）；报告中的 `node_count` / `table_count` / `open_overlays` 递归计入全部容器与浮层子树，并显式列出 `unreached_hooks` 与捕获的 `logs`（零副作用，不污染磁盘）。
8. **`get_plugin_diagnostics(plugin?)`**：读取工作台已加载插件的实时状态、命中次数、编译/渲染错误及最近 `floatsuite.log` 日志。
9. **`notify_user(message, title?, tone?)`**：向工作台右下角通知中心发送一条提示/进展/告警消息（所有权限模式下均可用）；用户点击该通知卡片后会直接跳回发起此通知的 AI 对话标签页。
10. **`browser_fetch(url, format?, wait?, wait_selector?, eval?, trace_network?, use_proxy?, timeout_ms?)`**：使用按需安装的 Moli 无头浏览器动态渲染 SPA/JS 页面，输出 Markdown / `semantic_tree_text` / HTML / 含网络追踪的 JSON（未安装 Moli 时提示去设置页一键下载）。
11. **`browser_open(url?, browser?, use_proxy?)`**：复用用户本机已安装的 Chrome / Edge / Brave / Chromium，以独立临时 Profile 拉起有界面浏览器窗口，自动挂载 FloatSuite 代理并开启本机回环 CDP 附着到 `console.browser`。
12. **`browser_console_targets(cdp_url?)`**：列出 `console.browser` 当前所连真实浏览器（可见 Chrome/Edge 或无头 Moli）中已打开的全部页面标签页（`id` / `title` / `url` / `isActive`）。
13. **`browser_console_eval(code, target_id?, cdp_url?, await_promise?, timeout_ms?)`**：像 Chrome DevTools Console 一样在真实页面上下文中执行任意 JavaScript（支持顶层 `await`、调用页面签名函数、读取运行时状态或发送复用登录态的 `fetch`），结果实时同步到 `console.browser`。
14. **`browser_console_navigate(url, target_id?, new_tab?, cdp_url?, timeout_ms?)`**：控制已连接的浏览器标签页导航到目标 URL（或 `new_tab: true` 新建标签页），结果实时同步到 `console.browser`。
15. **`repeater_edit(action?, tab_title?, scheme?, host?, port?, raw_request?, set_headers?, remove_headers?, body?, send_mode?, browser_target_id?, auto_content_length?)`**：实时列出、读取、修改或新建工作台中的 Repeater（`.http`）请求标签页；支持增删改请求头（如 `Cookie` / `Authorization` / `X-Sign`）、改 Body/目标、切换 `native` / `browser_console`（Fetch） / `browser_xhr`（XMLHttpRequest）通道及绑定浏览器标签页，改动立即在 UI 生效。
16. **`repeater_send(tab_title?, send_mode?, timeout_ms?)`**：发送当前或指定 Repeater 标签页中的 HTTP 请求（支持直连、浏览器 Fetch 与浏览器 XHR），同步把响应回填到 Repeater 界面与历史并返回状态码、响应头与响应体。
17. **`browser_console_configure(action?, pre_request_js?, pre_request_enabled?, js_input?, target_id?, open_tab_url?)`**：读取或更新 `console.browser` 状态：编写/开关 `pre_request_js` 前置签名脚本（同步落盘 `.floatsuite/console.browser`）、往底部 REPL 输入框预填 JS、切换活动浏览器标签页或在浏览器中新建标签页。
18. **`history_search(search?, search_payload?, host?, method?, status_class?, hide_static?, limit?, offset?)`**：只读检索工作区 `.floatsuite/history.flow` 抓包历史（所有权限模式下可用）。
19. **`history_get(id, max_body_chars?, open_in_repeater?)`**：读取某条抓包记录的完整请求与响应报文；传 `open_in_repeater: true` 可一键在工作台打开为新的 Repeater 标签页。
20. **`proxy_intercept_control(action, intercept_enabled?, modified_raw?)`**：查看 `stream.proxy` 拦截队列状态与队首报文、开关 Intercept、带可选改包放行（`forward`）或丢弃（`drop`）。
21. **`fuzzer_prepare(tab_title?, template?, attack_mode?, payloads?, send_mode?, grep_pattern?, switch_to_fuzz_mode?)`**：为 Repeater 标签页配置含 `§...§` 注入点的 Fuzzer 模板、攻击模式、Payload 字典列表、发包通道（`native` / `browser_fetch` / `browser_xhr` / `browser_dom_xss`）与 Grep 规则并切到 Fuzz 配置页。
22. **`run_shell(command, cwd?, shell?, timeout_ms?)`**：跨平台执行本地非交互 Shell 命令（macOS/Linux 默认 `bash`/`sh`，可选 `zsh`；Windows 默认 UTF-8 `PowerShell`，自动避免弹出黑框，也支持 `shell: "cmd"` 或 `shell: "bash"` 自动定位 Git Bash），并自动注入环境变量 **`FLOATSUITE_BIN`**（指向当前 `floatsuite` 主程序绝对路径，可直接调用 `"$FLOATSUITE_BIN" plugin run|check|screenshot`）、`FLOATSUITE_WORKSPACE` 与 `FLOATSUITE_OS`。受权限档位控制：`仅可查看` 模式禁止执行；`工作区内修改` 模式需经用户确认（支持单次或本会话授权）；`完全权限` 模式直接执行。超时或中止对话时自动清理整个子进程树。

---

## 1.5 FloatSuite Plugin CLI 与自动发现（支持内置与外部 Agent）

FloatSuite 主二进制内置零窗口 CLI 子命令（无需打开 GUI 窗口，也无需显示器），供内置 `run_shell`、内置终端及外部 Agent（Claude Code / Codex / Cursor / Pi）测试与验证插件：

- **定位可执行文件的标准顺序（Win / macOS / Linux 通用）**：
  1. `$FLOATSUITE_BIN`（内置 `run_shell` 与内置 PTY 终端已自动注入；PowerShell 为 `$env:FLOATSUITE_BIN`）；
  2. `PATH` 中的 `floatsuite`；
  3. 读取 **`~/.floatsuite/runtime.json`** 的 `"exe"` 字段（桌面端每次启动自动原子写入本机真实二进制路径与命令模板，解决 macOS `.app` 包或 Windows 绿色版不在 `PATH` 的问题）。
- **三个子命令**：
  - `floatsuite plugin check <dir|entry> [--scenario scenario.json] [--test-script test.js] [--json]`：支持 `.plugin/` 目录包及普通 Git 仓库目录的完整隔离沙箱校验；
  - `floatsuite plugin run (<script.js> | -e <code>) [--plugin <dir>] [--scenario scenario.json] [--allow-http] [--allow-exec] [--timeout-ms 15000] [--json]`：在隔离 QuickJS-NG 沙箱执行外部 ESM JS 脚本（内置完整 `floatsuite.*` SDK、`console.*`、`assert.*`；挂载 `--plugin` 时额外注入 `"floatsuite:plugin"` 与 `globalThis.plugin`）；
  - `floatsuite plugin screenshot <dir> --out <path.png> [--width 1280] [--height 800] [--scale 2] [--theme light|dark] [--sidebar] [--scenario scenario.json] [--events '[...]'] [--json]`：在纯 CPU 无头工作台中渲染真实插件 UI 并导出 PNG，多模态 Agent 可直接读图检查视觉排版。

---

## 2. 权限与信任边界

- **工作区信任**：只有用户手动信任的工作区才会加载插件并允许 AI 写入工作区文件。
- **全局插件库 `~/.floatsuite/plugins/`**：
  - 默认**只读**（`list_files` / `read_file` / `search_files` / `check_plugin` 无需确认）。
  - 用户明确要求新建或修改全局插件（含工作区软链指向的全局插件）时，可调用 `edit_file` / `write_file`，系统会先弹出授权确认框；若用户拒绝，必须尊重决定、不得擅自重试。
  - `~/.floatsuite/config/`、`~/.floatsuite/ca/` 与 `~/.floatsuite/agents/mcp.json` 等敏感配置/凭据路径严格禁止访问。
- **Agent 上下文、斜杠命令、Skills 与 MCP（对齐 Pi 约定）**：
  - 全局配置目录 `~/.floatsuite/agents/`：`AGENTS.md`（全局规则，旧版 `~/.floatsuite/AGENTS.md` 启动自动迁移）、`skills/<name>/SKILL.md`（全局技能）、`mcp.json`（全局 MCP 服务，支持 `stdio` 与 Streamable `http`）。
  - 已信任工作区自动加载项目级 `AGENTS.override.md` / `AGENTS.md` / `CLAUDE.md`（按 `.git` 根到当前目录合并，兼容 `.floatsuite/AGENTS.md`）、项目技能（`.floatsuite/skills/` 与 `.agents/skills/`）及可选项目 `.floatsuite/mcp.json` 覆盖。
  - 对话内置斜杠命令：
    - **`/btw <问题>`**（或空 `/btw`）：打开临时提问弹窗，复用当前对话上下文流式生成 Markdown 回答，**不写入 `.chat` 历史、不调用工具**，且在主 Agent 流式生成期间也可随时并发使用；
    - **`/compact [重点提示]`**：Pi 对齐上下文压缩（自动压缩按 `min(auto_compact_percent, contextWindow - 16384)` 触发，倒推保留最近 `20k` tokens 原始消息，迭代更新 6 节结构化摘要，并以静音灰色工具步样式展示压缩前后 Token 变化）；
    - **`/skill:<name>`**：支持同行或换行组合多个技能同时展开；已连接的 MCP 工具自动以 `mcp__<server>__<tool>` 注册进 Function Calling。
  - **模型识别与参数自动填充**：`设置 → AI 助手` 支持 `models.dev` 目录匹配（自动剥离日期/预览后缀与网关前缀）+ 内置离线主流模型库兜底，草稿切换模型即实时识别，支持自动填充与一键填入/恢复自动（`0`），并支持自定义模型能力配置覆盖。

---

## 3. 插件创建 / 修改 / 修复闭环

1. **目录包格式**：新建插件必须写入 `.floatsuite/plugins/<name>.plugin/package.json` + `index.js`（可拆分 `./lib/*.js` 与 `./rules.json` / 字典资源），严禁单文件 `.plugin` 或 `.js`。
2. **必跑验证**：每次修改或新建 `.plugin/` 内任意文件后，**必须**调用 `check_plugin` 验证；若插件导出了 `onRequest` / `onResponse`，应传入贴近场景的 `test_request` / `test_response` 触发数据写入后的 `render(ctx)` 复测；若导出了 `onTask`，应传入 `test_task` 覆盖任务逻辑。
3. **修到绿灯**：若 `check_plugin` 返回 `ok: false`，立即按报错与 JSON 片段调用 `edit_file` 修复并重跑，直到 `ok: true` 后再回复用户。
4. **大字典与静态资源**：直接用 `write_file` 写入 `.floatsuite/plugins/<name>.plugin/<resource>` 并通过 `floatsuite.bundle.readText` / `readJson` 读取。

---

## 4. 仅展示插件代码时的回复格式

当无需直接改盘、仅在聊天回复中展示插件代码时，只输出一个 ```` ```js ```` 代码块，第一行写包名注释（`.plugin` 后缀，点击「保存插件」会自动保存为 `.floatsuite/plugins/<name>.plugin/` 目录包）：

```js
// plugin: request-header-note.plugin
export const manifest = { ... };
```

其余说明放在代码块外，简短即可。
