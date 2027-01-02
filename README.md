<p align="center">
  <img src="./assets/branding/floatsuite.svg" alt="FloatSuite" width="128" />
</p>

<h1 align="center">FloatSuite</h1>

<p align="center">
  更轻、更快、原生协同浏览器的 HTTP/HTTPS 抓包与调试 IDE。
</p>

<p align="center">
  简体中文 | <a href="./README.en.md">English</a>
</p>

<p align="center">
  <a href="https://github.com/fb0sh/FloatSuite/releases"><img alt="Release" src="https://img.shields.io/github/v/release/fb0sh/FloatSuite?include_prereleases&amp;label=Release&amp;color=blue" /></a>
  <a href="https://github.com/DEEIX-AI/cpui"><img alt="Built with CPUI" src="https://img.shields.io/badge/Built%20with-CPUI-6e40c9" /></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-b7410e" />
  <img alt="Platforms" src="https://img.shields.io/badge/Platforms-macOS%20%7C%20Linux%20%7C%20Windows-555" />
  <a href="#许可证--license"><img alt="License" src="https://img.shields.io/badge/License-GPL--3.0%20%7C%20Commercial-2ea44f" /></a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/screenshots/hero-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/screenshots/hero-light.png" />
    <img src="./assets/screenshots/hero-light.png" alt="FloatSuite Workbench — History, Request/Response Inspector & AI Agent" width="100%" />
  </picture>
</p>

## 概述

FloatSuite 是以 Rust 和纯 CPU 光栅化界面库 [CPUI](https://github.com/DEEIX-AI/cpui)（`0.4.3`）构建的桌面级 HTTP/HTTPS 抓包与浏览器协同调试 IDE，界面与交互延续 [Winc](https://github.com/DEEIX-AI/winc) 的轻量、留白与极速响应体验。

打开任意本地目录即成为项目工作区：抓包流、拦截队列、`.http` 重放请求、浏览器控制台钩子、QuickJS 插件、SQLite 数据、AI 对话与站点资产全部收敛在 `<workspace>/.floatsuite/` 下（全局配置、文档与通用插件位于 `~/.floatsuite/`），在单个原生窗口内以统一多标签页管理。

| 路径 | 职责 |
| --- | --- |
| `.floatsuite/stream.proxy` | 实时 MITM 代理监听与请求/响应双向拦截队列 |
| `.floatsuite/history.flow` | SQLite WAL 抓包历史库，支持解压载荷全文检索 |
| `.floatsuite/console.browser` | 带外 CDP 浏览器控制台、前置签名脚本与 Browser Tunnel 配置 |
| `.floatsuite/requests/*.http` | 纯文本 Repeater 与 Fuzzer 请求文件（支持原生 SSE 流式响应，二进制 Body 自动 Base64 无损保存） |
| `.floatsuite/requests/*.ws` | 文本化 WebSocket 重放文件（握手头、预设帧列表、实时双向收发） |
| `.floatsuite/site/` | 按 Host / 路径自动沉淀的站点资产树（Site Map） |
| `.floatsuite/plugins/*.plugin/` | 工作区 QuickJS-NG 插件包 |
| `.floatsuite/data/<plugin-id>/` | 插件隔离的数据目录与独立 SQLite 数据库 |
| `.floatsuite/chat/*.chat` | 本地持久化的 AI Agent 对话会话（JSONL） |

## 功能

| 方面 | 能力 |
| --- | --- |
| Proxy | 本地 HTTP/HTTPS MITM，自动签发本地 Root CA（一键导出 PEM/DER）与 LRU 缓存叶证书；请求/响应与 **WebSocket 帧级双向拦截**（修改/放行/丢弃）、**SSE 零缓冲逐块实时透传**、Match & Replace、HTTP/SOCKS5 上游与多下游代理、TLS 透传、自定义 Hosts、`> 10 MiB` 大报文流式透传与 `101` 协议升级透明隧道 |
| History | SQLite WAL 存储、虚拟化高吞吐流量表、异步索引筛选、解压载荷全文搜索、**SSE 事件流检视**与 **WS 帧历史**（按方向/Opcode/关键词检索）、Site Map 资产树、多选批量操作，一键发送至 Repeater、WS 重放、对比、AI 或插件动作 |
| Repeater & Fuzzer | 纯文本 `.http` 编辑，支持 Raw / Pretty / Hex 与按需 **SSE 实时事件流 / AI 聚合视图**、响应历史翻页；按请求切换原生 HTTP、Browser Fetch 与 Browser XHR 发包；配套 `.ws` **WebSocket 交互式重放客户端**；内置多线程 Fuzzer（`Sniper` / `Battering Ram` / `Pitchfork` / `Cluster Bomb`），支持原生并发、浏览器 `Fetch`/`XHR` 与 CDP DOM-XSS 探测 |
| Browser Console | 基于 Chrome DevTools Protocol（CDP）的带外浏览器控制台，直连本机 Chrome / Edge / Brave 或按需下载的轻量化 Moli 无头引擎——零页面注入、零页面内 WebSocket、零改写 CSP；提供控制台模式（实时 V8 补全、可折叠对象树、历史回放）与分栏模式（Winc JS 编辑器 + Output/History + 工作区前置签名钩子） |
| Browser Tunnel | 独立本地隧道端口（`127.0.0.1:8081`）或主代理触发头（`X-FloatSuite-Browser: fetch\|xhr`），将外部 `curl`、Python 或 CLI 发出的 HTTP/HTTPS 请求直接转交真实浏览器原生 `window.fetch` / `XMLHttpRequest` 执行，自动复用登录态、TLS 指纹与前置签名逻辑 |
| AI Agent | 兼容 OpenAI / Anthropic / DeepSeek 接口的侧栏 AI 助手（自动适配用户常用语言），支持 `models.dev` + 内置离线模型库实时识别与参数自动填充、流式思维链滚动条、校准 `tok/s` 与缓存命中率、**Pi 对齐自动上下文压缩**（静音灰色工具步动画与迭代摘要）及 **`/btw` 弹窗临时提问**（不污染对话历史）；内置 22 个工具（工作区文件读写、自动注入 `$FLOATSUITE_BIN` 的跨平台 `run_shell`、流量检索、Repeater/Fuzzer/Proxy/Browser Console 联动、支持 `test_script` 的 `check_plugin`），支持 Skills、`AGENTS.md` 与 stdio / Streamable HTTP MCP |
| 插件系统 | 嵌入式 QuickJS-NG 引擎（零 Node.js 依赖），支持 `onRequest` / `onResponse` / `onWsMessage` / `onAction` / 后台任务与生命周期钩子、声明式原生 UI（`ui.table` / `ui.drawer` / `ui.dialog` / `ui.split` / 表单）、项目隔离 `floatsuite.data` 与跨工作区插件家目录 `floatsuite.home`（均支持独立 SQLite）、`crypto`（含国密 SM2/3/4、RSA、TOTP）/ `http`（含 SSE）/ `ws` / `archive` / `dialog` / `diff` / `browser` / `ai` / `Buffer` 垫片，以及故意开放并标记「慎用」可热开关管控的 `floatsuite.exec` / `shell` 原生 API；开箱内置 4 款插件（`codec`、`framework-fingerprint`、`vuln-scan`、`js-backend-mapper`） |
| 编辑器与检视 | Winc 无边框代码编辑器（多语言语法高亮、查找替换、撤销重做）、`.toml` 双向可视化表单/源码编辑器、只读 SQLite 浏览器（`TabKind::Database`），以及图片、CSV、Markdown、二进制 Hex 预览 |
| 终端 | 基于 `portable-pty` + `vt100` 的集成终端，同时支持可折叠底部停靠面板与右侧主区多标签页，支持最大化/提升为标签页与快捷键仲裁 |
| 自更新与界面 | Winc 风格浅色/深色主题、可拖拽重排与固定的扁平标签栏、`6px` 隐形折叠分隔条、VS Code / IntelliJ IDEA 双键位预设；内置**跨平台应用内自更新**（GitHub Releases 自动与手动检查、限流 302 兜底、`Range` 断点续传、镜像与独立代理、`SHA256SUMS.txt` 严格校验及三端原子替换）与「关于与更新」页 |

### 核心特色：Browser Console & Browser Tunnel

面对依赖前端动态签名、复杂登录态、TLS/浏览器指纹或封装在前端拦截器（`fetch` / `XMLHttpRequest`）后的现代 Web 接口，传统做法往往需要向页面注入 JS、建立页面内 WebSocket RPC 或剥离 CSP 响应头，不仅容易触发完整性检测，还会破坏站点原有行为。

FloatSuite 采用**完全带外（Out-of-Band）的 CDP 架构**：直接驱动本机 Chrome / Edge / Brave（或按需拉起的 Moli 无头引擎），不改动目标页面任何 HTML、JS 与响应头。Repeater、Fuzzer、Proxy、插件、AI 工具与外部脚本均可复用目标页面的真实上下文，并按 `Origin` 自动路由到对应的同源标签页。

<p align="center">
  <img src="./assets/screenshots/browser-console-stream.png" alt="Browser Console — Chrome DevTools Stream, Multi-Source Execution & Live V8 Autocomplete" width="100%" />
</p>

| Browser Tunnel 配置浮层与前置签名钩子 | 分栏模式：Winc JS 编辑器 + DevTools 对象树 |
| --- | --- |
| ![Browser Tunnel Popover & Workspace Pre-Sign Hook](./assets/screenshots/browser-tunnel.png) | ![Browser Console Split Mode — JS Editor & DevTools Tree](./assets/screenshots/browser-console.png) |

```text
  curl / Python / 外部工具
        │  HTTP/HTTPS Proxy (127.0.0.1:8081)
        │  或主代理 :8080 + X-FloatSuite-Browser: fetch|xhr
        ▼
  FloatSuite Browser Tunnel (本地 MITM，剥离触发头，不直连上游 TCP)
        │  Out-of-Band CDP Runtime.evaluate（零页面注入 / 零改 CSP）
        │  自动按 Origin 匹配已登录同源标签页 + 可选工作区「前置签名」JS 钩子
        ▼
  真实浏览器页面上下文 (window.fetch / XMLHttpRequest + 真实 Cookie / TLS 指纹)
        │  经主代理 127.0.0.1:8080 出网（完整落盘 history.flow / 可拦截）
        ▼
  目标 Web 服务 ──▶ 解压后的真实响应原样回传给外部调用方
```

三步上手 Browser Tunnel：

1. 打开左侧 `console.browser`，点击 **启动浏览器**（或连接已有 CDP 端口），在浏览器中正常访问并登录目标站点。
2. 点击顶部工具栏 **隧道 ▾** → **启动隧道**（默认监听 `127.0.0.1:8081`，可随时切换 `Fetch` / `XHR` 或启停「前置签名」钩子）。
3. 外部工具直接经隧道发包：

```bash
# 方式 A：独立隧道端口（推荐，零代码侵入，支持 HTTP & HTTPS）
curl -k -x http://127.0.0.1:8081 https://target.example.com/api/user/profile

# 方式 B：复用主代理 :8080，通过请求头按需触发浏览器发包（支持 fetch / xhr）
curl -k -x http://127.0.0.1:8080 \
  -H "X-FloatSuite-Browser: xhr" \
  https://target.example.com/api/user/profile
```

所有经隧道转发的请求都会实时记录在 `console.browser` 中，支持一键查看完整请求/响应详情、导出可复现 JS 或跳转 `history.flow`。

### Requests：Repeater 与并发 Fuzzer（`.http`）

所有重放与模糊测试请求都以可读、可版本控制的纯文本 `.http` 文件保存在 `.floatsuite/requests/`（二进制 Body 自动以 `# @body-encoding base64` 无损落盘）：

- **三通道随时切换**：在工具栏一键切换 **Rust 直连**、**浏览器 Fetch** 与 **浏览器 XHR**，自动按 `Origin` 匹配已登录同源浏览器标签页，并支持自动执行工作区「前置签名」JS 钩子。
- **一体化 Fuzzer**：同一 `.http` 文件直接切至 `Fuzzer` 模式，支持 `§payload§` 自动标点、`Sniper` / `Battering Ram` / `Pitchfork` / `Cluster Bomb` 四种攻击模式、**AI 生成载荷**、状态码与 Grep 异常筛选，以及浏览器 `Fetch`/`XHR` 与 CDP DOM-XSS 探测。

<p align="center">
  <img src="./assets/screenshots/repeater-transport.png" alt="Repeater — Native / Browser Fetch / Browser XHR Transport & Same-Origin Tab Switcher" width="100%" />
</p>

| Fuzzer 模板标点（`§payload§`）与载荷配置 | Fuzzer 并发结果表、Grep 与异常筛选 |
| --- | --- |
| ![Fuzzer Config — Payload Markers, Attack Modes & AI Wordlist](./assets/screenshots/fuzzer-config.png) | ![Fuzzer Results — Concurrent Browser XHR Fuzzing & Anomaly Filtering](./assets/screenshots/fuzzer.png) |

### 原生 SSE 流式调试 & Burp 风格 WebSocket 套件

面向 AI 流式接口（`text/event-stream`）与实时双向 WebSocket 业务，FloatSuite 将 **Proxy 拦截、SQLite 帧历史与交互式重放** 统一纳入同一文件优先工作流：

- **原生 SSE 实时流式调试**：Proxy 在抓包与响应拦截开启时仍以零缓冲逐块实时透传 SSE；Repeater 仅在响应为 SSE 时按需浮现 `SSE` 检视页，支持逐条事件流、实时耗时、事件筛选以及面向大模型流式接口的 **内容/思维链聚合预览**。
- **Burp 风格 WebSocket 全链路**：支持 `ws://` / `wss://` 帧级双向拦截（改写文本/Hex 载荷、放行、丢弃）、SQLite 持久化 `WS 帧历史`（按方向、Opcode、关键词与会话检索），以及纯文本 `.floatsuite/requests/*.ws` 实时收发客户端，支持一键从历史或拦截队列发往 WS 重放。

<p align="center">
  <img src="./assets/screenshots/sse-live-streaming.png" alt="SSE Live Streaming — Real-Time Event Stream & Token Arrival in Repeater" width="100%" />
</p>

| SSE 事件流明细与筛选 | SSE 聚合视图（大模型内容与思维链） |
| --- | --- |
| ![SSE Repeater Events — Per-Event Stream & Filters](./assets/screenshots/sse-repeater-events.png) | ![SSE Aggregated View — Reconstructed Stream Output](./assets/screenshots/sse-repeater-aggregated.png) |
| **Proxy WebSocket 帧级双向拦截（改包 / 放行 / 丢弃）** | **WS 帧历史（方向 / Opcode / 关键词检索）** |
| ![Proxy WebSocket Intercept — Frame-Level Modify & Drop](./assets/screenshots/proxy-ws-intercept.png) | ![WebSocket Frame History — Indexed Search & Inspection](./assets/screenshots/ws-history.png) |

<p align="center">
  <img src="./assets/screenshots/ws-repeater.png" alt="WebSocket Repeater (.ws) — Interactive Bidirectional Frame Client" width="100%" />
</p>

### 内置插件

发布包默认内置 4 款 QuickJS-NG 插件（首次启动自动同步至 `~/.floatsuite/plugins/`）：

- **`js-backend-mapper`**：AI 驱动的 JavaScript 资产分析与后端 API 端点测绘插件，支持实时轨迹、鉴权分类与 Markdown 报告导出。
- **`framework-fingerprint`**：被动与主动 Web 框架/中间件指纹识别，支持 SQLite 持久化、侧滑证据抽屉与 AI 研判。
- **`vuln-scan`**：可配置的被动/主动安全检测插件，提供独立数据库存储、严重级别筛选与详情抽屉。
- **`codec`**：多级编解码工作台（URL、Base64、Hex、Unicode、HTML、JWT、Hash、Gzip），支持链式管线与自动识别。

<p align="center">
  <img src="./assets/screenshots/plugin-js-mapper.png" alt="JS Backend Mapper — AI-Assisted JavaScript Asset & API Endpoint Mapping" width="100%" />
</p>

| 框架主动识别（SQLite 持久化 + 侧滑抽屉 + AI 研判） | Codec 编解码工作台（实时多级编解码） |
| --- | --- |
| ![Framework Fingerprint — Active/Passive Detection & Detail Drawer](./assets/screenshots/plugin-fingerprint.png) | ![Codec Workbench — QuickJS-NG Declarative Native UI](./assets/screenshots/plugins-ui.png) |

### 插件开发与插件商店（QuickJS-NG SDK v2.8）

FloatSuite 内嵌 QuickJS-NG 引擎，**无需安装 Node.js 或构建打包器**，一个插件即一个包含 `package.json` 与 `index.js`（纯 ESM）的目录包（`.plugin/`），也可直接在内置 AI Agent 中调用 `plugin-dev` / `plugin-ui-design` 技能与 `check_plugin` 自动开发并自检。

**最小插件目录结构：**

```text
my-plugin/
├── package.json       # 元数据（name/version/main/floatsuite 配置）
├── index.js           # ESM 入口：导出 manifest、钩子与声明式 UI render(ctx)
└── lib/               # 可选：相对 ESM 子模块与 JSON 资源
```

**最小可运行示例（`index.js`）：**

```js
export const manifest = {
  id: "jwt-inspector",
  name: "JWT 检视器",
  version: "1.0.0",
  scopes: ["*"],
};

export function onResponse(req, res) {
  if (res.headers["set-cookie"]?.includes("eyJ")) {
    return { tags: ["jwt"], note: "响应 Set-Cookie 含 JWT 令牌" };
  }
  return null;
}

export function render(ctx) {
  const ui = floatsuite.ui;
  return ui.page("JWT 检视器", [
    ui.text("实时监控响应中的 JWT 令牌，并支持右键或弹窗解析。"),
  ]);
}
```

- **原生宿主能力**：支持 `onRequest` / `onResponse` / `onWsMessage` / `onAction`（右键菜单）/ `onTask`（后台任务）/ `onEvent` / `render(ctx)`（声明式原生 Winc 组件）及 `onWorkspaceOpen` / `onProxyState` / `onTick` 生命周期钩子；开箱提供 `floatsuite.data`（项目级数据与 SQLite）、`floatsuite.home`（跨工作区持久化插件家目录 `~/.floatsuite/plugin-home/<id>/`）、`floatsuite.http`（含 SSE `stream`）、`floatsuite.ws`、`floatsuite.browser`（CDP 联动）、`floatsuite.ai`、`floatsuite.crypto`（含 AES/RSA/国密 SM2·SM3·SM4/DES·3DES/TOTP）、`floatsuite.archive`、`floatsuite.dialog`、`floatsuite.diff`、`floatsuite.workspace`、`globalThis.Buffer` 垫片，以及**故意开放且标记「慎用」**的 `floatsuite.exec` / `floatsuite.shell`（可在设置页 `runtime.allow_exec` 一键开关，商店自动标注红色风险徽章）。完整文档会在首次启动时自动同步至 `~/.floatsuite/docs/PLUGIN_SDK.md` 与 `PLUGIN_UI_DESIGN.md`。
- **插件商店（1 Repo = 1 插件 · 独立 [`registry`](https://github.com/fb0sh/FloatSuite/tree/registry) 分支）**：
  - 在应用内打开 `Plugins` → **`插件商店`** 即可浏览、搜索、一键安装/更新/卸载社区插件，或点击 **「从 GitHub 安装」** 直接填入 `owner/repo[@ref]`。
  - 商店 PR 与桌面端安装共用同一套 **5 层有效性验真器**（锁定 40 位 commit SHA、归档安全边界、manifest 一致性、确定性内容 `sha256`、QuickJS-NG 真实沙箱编译与 `render(ctx)` 实测）。
  - 开发者与外部 AI Agent 可直接使用 `floatsuite` 主程序内置的**零窗口插件 CLI**完成沙箱校验、外部 JS 断言测试与无头 UI 真实截图（自动通过 `$FLOATSUITE_BIN`、`PATH` 或 `~/.floatsuite/runtime.json` 定位二进制）：

```bash
# 1. 隔离 QuickJS-NG 沙箱校验插件（支持 .plugin/ 与普通 Git 仓库目录）
floatsuite plugin check /path/to/your-plugin --json

# 2. 在隔离沙箱运行外部测试 JS（内置 floatsuite.* SDK、floatsuite:plugin 与 assert.*）
floatsuite plugin run ./test/smoke.js --plugin /path/to/your-plugin --scenario ./test/scenario.json --json

# 3. 纯 CPU 无头渲染真实插件 UI 截图（无需显示器，便于人工或 Agent 视觉验收）
floatsuite plugin screenshot /path/to/your-plugin --out ./preview.png --theme light --json
```

  - 提交社区商店 PR 前，也可运行 5 层归档验真器：

```bash
cargo run -p floatsuite-plugin --bin floatsuite-plugin-verify -- verify-dir /path/to/your-plugin
```

### 更多工作台界面

| Proxy 双向拦截队列（`stream.proxy`） | 代码编辑器与底部浮动多标签终端 |
| --- | --- |
| ![Proxy Intercept Queue](./assets/screenshots/proxy-intercept.png) | ![Code Editor & Floating Terminal](./assets/screenshots/terminal-editor.png) |
| **统一可视化设置（`.toml` 双向热重载）** | **只读 SQLite 数据库检视器（`mapper.db`）** |
| ![Unified Visual Settings](./assets/screenshots/settings.png) | ![Read-Only SQLite Viewer](./assets/screenshots/sqlite-viewer.png) |

### 常用快捷键

支持 **VS Code**（默认）与 **IntelliJ IDEA (Winc)** 两套键位方案，可在设置页或 `~/.floatsuite/config/workbench.toml` 切换。以下为默认方案（`Mod` 在 macOS 为 `⌘`，Linux/Windows 为 `Ctrl`）：

| 快捷键 | 功能 |
| --- | --- |
| `Mod + O` | 打开工作区目录 |
| `Mod + B` | 折叠 / 展开左侧栏 |
| `Mod + R` | 展开 / 收起右侧 AI Agent 面板 |
| ``Ctrl + ` `` / `Mod + J` | 展开 / 收起底部终端面板 |
| `Mod + N` | 新建 Repeater（`.http`）请求 |
| `Mod + Shift + T` | 新建主区终端标签页 |
| `Mod + Shift + I` | 切换 Proxy Intercept 拦截开关 |
| `Mod + Enter` | 发送当前 Repeater 请求 / 运行 Browser Console 脚本 |
| `Mod + F` / `Mod + H` | 编辑器或控制台内查找与替换 |
| `Mod + S` | 保存当前文件（配置文件保存后自动热重载） |
| `Mod + W` | 关闭当前未固定标签页 |

## 平台支持

| 平台 | 系统要求 | 安装包 |
| --- | --- | --- |
| macOS | macOS 13 及以上，Apple Silicon（`aarch64`）或 Intel（`x86_64`） | `tar.gz`（`FloatSuite.app` + 命令行 `floatsuite`） |
| Linux | `x86_64`，X11 或 Wayland | `tar.gz`（`floatsuite` + `.desktop` 与 hicolor 图标） |
| Windows | Windows 10 及以上，`x86_64` | 绿色便携 `zip`（`floatsuite.exe`） |

预编译版本发布在 [GitHub Releases](https://github.com/fb0sh/FloatSuite/releases)。

- **macOS**：将 `FloatSuite.app` 移入「应用程序」即可；压缩包根目录的 `floatsuite` 可直接作为命令行入口使用。
- **Windows**：解压后直接运行 `floatsuite.exe`。
- **Linux**：可直接运行 `./floatsuite`，如需安装桌面菜单入口与图标，在解压目录执行以下命令（并确保 `~/.local/bin` 位于 `PATH` 中）：

```bash
install -Dm755 floatsuite ~/.local/bin/floatsuite
mkdir -p ~/.local/share
cp -R share/. ~/.local/share/
```

- **应用内自更新**：安装正式发布包后，默认后台自动检查、下载并严格校验官方 `SHA256SUMS.txt`，就绪后在底部状态栏提示 **「重启以更新」**（也可在 **设置 → 关于与更新** 手动检查或切为仅提醒）。支持 `Range` 断点续传、自动识别系统代理、可选 HTTPS 下载镜像与独立更新代理，并在 macOS / Linux / Windows 原地原子替换并重启。

### 配置代理与 HTTPS 解密

1. 启动 FloatSuite 并打开一个工作区目录，在左侧 `stream.proxy` 启动代理监听（默认 `127.0.0.1:8080`）。
2. 如需解密 HTTPS 流量，点击底部状态栏 **CA 证书** 导出并信任本地根证书，或直接配合 `curl` 测试：

```bash
export HTTP_PROXY=http://127.0.0.1:8080
export HTTPS_PROXY=http://127.0.0.1:8080
curl -k https://example.com
```

## 从源代码构建

需要 Rust `>= 1.89`（Rust 2024 edition，本地工具链锁定在 `.mise.toml`）。

在 Debian / Ubuntu Linux 上需先安装桌面开发依赖：

```bash
sudo apt-get install -y pkg-config libfontconfig1-dev libx11-dev \
  libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libwayland-dev
```

构建并运行：

```bash
cargo run -p floatsuite-app
cargo build --release -p floatsuite-app
```

## 开发

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```

所有核心 HTTP/1.1 协议、MITM 代理与 Browser Tunnel、QuickJS-NG 插件、SQLite 存储、PTY 终端以及 `cpui-test::Harness` UI 行为测试均可在无显示器（headless）环境下直接运行。

界面完全由 Rust 编写，由 [CPUI](https://github.com/DEEIX-AI/cpui) 在 CPU 上完成光栅化渲染。代码按 crate 职责分层：

| crate | 职责 |
| --- | --- |
| `floatsuite-core` | HTTP/1.1 编解码、`.http` 格式、Fuzzer 引擎、CDP 客户端、工作区与配置存储、SQLite、Root CA 及内置插件归档 |
| `floatsuite-plugin` | 嵌入式 QuickJS-NG 引擎、声明式 UI 协议、线程池与原生宿主 API（`fs.*`） |
| `floatsuite-proxy` | 基于 Tokio 的异步 HTTP/HTTPS MITM 代理、双向拦截队列、上下游路由与 Browser Tunnel 中继 |
| `floatsuite-terminal` | `portable-pty` 伪终端会话管理与 `vt100` 网格状态机 |
| `floatsuite-app` | `cpui` 桌面主程序、视图层、AI Agent / MCP 工具链及 `cpui-test::Harness` UI 行为测试 |

## 参考文档与链接

- [项目协作约定与上下文导航（AGENTS.md）](AGENTS.md)
- [架构与模块边界](.agents/ARCHITECTURE.md)
- [品牌图标规范](assets/branding/BRAND.md)
- [CPUI Agent 开发手册](docs/guides/cpui-agent-handbook.md)
- [CPUI 选型与平台边界调研](docs/research/cpui-evaluation.md)
- [CPUI](https://github.com/DEEIX-AI/cpui) · [Winc](https://github.com/DEEIX-AI/winc) · [Rust](https://www.rust-lang.org)

## 许可证 / License

FloatSuite 采用 **GPL-3.0 + Commercial License（商业授权）双协议**：

- **开源协议**：遵循 [GNU General Public License v3.0（GPL-3.0-only）](./LICENSE)，可供个人、研究及遵循 GPL-3.0 条款的开源项目免费使用、修改与分发。
- **商业授权**：如需将 FloatSuite 或其衍生作品用于闭源集成、OEM / 白标发行或其他无法满足 GPL-3.0 开源义务的商业场景，请查阅 [商业授权说明（LICENSE-COMMERCIAL.md）](./LICENSE-COMMERCIAL.md) 并联系 `fb0sh@outlook.com` 获取商业授权。
