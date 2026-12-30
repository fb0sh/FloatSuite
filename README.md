<img src="assets/icons/png/128.png" width="64" height="64" alt="FloatSuite" />

# FloatSuite

轻量级、原生 Rust 构建的 **Winc 风格 HTTP/HTTPS 抓包与浏览器协同调试 IDE**，基于纯 CPU 光栅化 GUI 框架 [`cpui`](https://github.com/DEEIX-AI/cpui)（`0.4.3`）打造。

以**文件夹作为项目工作区**，将 **Proxy（`stream.proxy`）**、**History（`history.flow`）**、**Repeater & Fuzzer（`.http`）**、**Browser Console & Browser Tunnel（`console.browser`）**、**AI Agent（工具 / 技能 / MCP）**、**QuickJS-NG 插件生态**、**Site Map / SQLite 检视器** 以及 **浮动多标签终端** 统一收纳进单窗口多标签工作台中。

---

## 核心特色：Browser Console & Browser Tunnel（无侵入 CDP 浏览器控制台与 HTTP 隧道）

面对依赖前端动态签名、复杂 Cookie/Session、设备指纹或运行在前端拦截器（`fetch` / `XMLHttpRequest`）后的现代 Web 接口，传统做法往往需要向目标网页注入 JS、建立页面内 WebSocket RPC 或剥离 CSP 头，既容易被页面完整性检测识别，又会破坏站点原本行为。

FloatSuite 提供**完全带外（Out-of-Band）的 CDP 浏览器控制台与 HTTP 隧道**：

- **零注入 · 零页面 WebSocket · 零改写 CSP**：通过 Chrome DevTools Protocol（CDP）直接连接本机 Chrome / Edge / Brave（支持一键启动并挂载到 FloatSuite 代理）或按需下载的轻量化 Moli 无头引擎，不改动目标页面任何 HTML/JS 或响应头。
- **双模式工作台（`控制台 | 分栏`）**：
  - **控制台模式（默认）**：原生 Chrome DevTools 体验——实时 V8 运行时补全、可折叠 JSON/对象树、命令历史、来源筛选与一键复现。
  - **分栏模式**：左侧 Winc JS 代码编辑器（高亮、选区运行、内联幽灵补全、光标跟随浮层补全、`⌘/Ctrl+F/H/G`）+ 右侧 `Output | History` 联动检视，并内置工作区级 **「前置签名」JS 钩子**。
- **全域联动**：Repeater、Fuzzer（`Fetch` / `XHR` / `DOM-XSS`）、Proxy、QuickJS 插件与 AI Agent 均可直接借用当前浏览器的真实页面上下文执行 JS 或发包，并按 `Origin` 自动路由到对应同源标签页。
- **Browser Tunnel（外部 HTTP/HTTPS 隧道中继）**：
  - 将任意外部 CLI、脚本或上游代理工具（`curl`、Python `requests`、Postman、自定义测试脚本等）发出的普通 HTTP/HTTPS 请求，**直接转发进真实浏览器上下文**，由浏览器原生 `window.fetch` 或 `XMLHttpRequest` 发出并返回真实响应。
  - **双入口防环路设计**：
    1. **独立隧道端口（默认 `127.0.0.1:8081`，推荐）**：外部工具只需配置代理为 `http://127.0.0.1:8081`，无需改代码、无需任何自定义头；支持 HTTP 与 HTTPS（复用 FloatSuite Root CA）。因浏览器自身走主代理 `:8080`，物理隔离零死循环，且浏览器实际发出的完整签名流量仍自动进入 `history.flow` 与 `stream.proxy`。
    2. **主代理 `:8080` 按需头触发**：向 `:8080` 发包时携带 `X-FloatSuite-Browser: fetch`（或 `xhr` / `1`）即可按单条请求走浏览器发包；代理中继前自动剥离该头，不泄露自定义头、不触发额外 CORS 预检、不会回环。

```text
  curl / Python / 外部工具
        │  HTTP/HTTPS Proxy (127.0.0.1:8081)
        │  或主代理 :8080 + X-FloatSuite-Browser: fetch|xhr
        ▼
  FloatSuite Browser Tunnel (本地 MITM，剥离触发头，不直连上游 TCP)
        │  Out-of-Band CDP Runtime.evaluate（零页面注入 / 零改 CSP）
        │  自动按 Origin 匹配已登录同源标签页 + 可选「前置签名」JS 钩子
        ▼
  真实浏览器页面上下文 (window.fetch / XMLHttpRequest + 真实 Cookie / TLS 指纹)
        │  经主代理 127.0.0.1:8080 出网（完整落盘 history.flow / 可拦截）
        ▼
  目标 Web 服务 ──▶ 解压后的真实响应原样回传给外部调用方
```

### 3 步上手 Browser Tunnel

1. 打开左侧 `console.browser`，点击 **「启动浏览器」**（或连接已有 CDP 端口），在浏览器中正常访问并登录目标站点。
2. 点击顶部栏 **「隧道 ▾」** → **「启动隧道」**（默认监听 `127.0.0.1:8081`，可随时切换 `Fetch` / `XHR` 与是否启用「前置签名」钩子）。
3. 外部工具直接走隧道发包：

```bash
# 方式 A：独立隧道端口（推荐，零代码侵入、支持 HTTP & HTTPS）
curl -k -x http://127.0.0.1:8081 https://target.example.com/api/user/profile

# 方式 B：复用主代理 :8080，按单条请求触发浏览器发包（支持 fetch / xhr）
curl -k -x http://127.0.0.1:8080 \
  -H "X-FloatSuite-Browser: xhr" \
  https://target.example.com/api/user/profile
```

所有经隧道转发的请求都会实时记录在 `console.browser`（来源：`隧道`）中，支持一键查看完整请求/响应详情、生成可复现 JS 代码或跳转 `history.flow`。

---

## 其他核心特性

- **Winc 风格单窗口多标签工作台**
  - 极简浅色/深色主题、无灰条留白排版、可拖拽重排与固定的统一 Tab 栏，支持 `6px` 隐形分隔条折叠与双击重置。
  - 任意文件、抓包流、插件页面、SQLite 数据库、AI 对话与独立终端均作为一等 Tab 管理。
- **文件优先的 `.floatsuite/` 工作区模型**
  - 打开任意本地目录即进入工作区，数据集中落在 `<workspace>/.floatsuite/`（全局配置与通用插件落在 `~/.floatsuite/`）：
    - `stream.proxy`：Burp 风格实时代理拦截流。
    - `history.flow`：SQLite WAL 抓包历史流。
    - `console.browser`：Browser Console 会话配置、快捷脚本片段、「前置签名」脚本与 Browser Tunnel 配置。
    - `requests/*.http`：纯文本 Repeater & Fuzzer 请求文件（二进制 Body 自动 `# @body-encoding base64` 无损保存）。
    - `site/`：按 Host / 路径自动沉淀的站点资产目录树（Site Map）。
    - `plugins/*.plugin/`：嵌入式 QuickJS-NG 插件目录。
    - `chat/*.chat`：本地持久化的 AI Agent 对话会话。
- **Burp 风格 HTTP/HTTPS MITM Proxy（`stream.proxy`）**
  - 自动生成本地 Root CA（一键导出 PEM/DER），按域名/IP 动态签发叶证书并 LRU 缓存。
  - 支持双向拦截队列（请求/响应）、Match & Replace、上游代理（HTTP/SOCKS5）、TLS Pass-Through、Hostname 解析覆盖、大报文流式透传（`> 10 MiB`）与 `101` 协议升级透明隧道。
- **高性能 History（`history.flow`）与 Repeater / Fuzzer（`.http`）**
  - 虚拟化流量表格 + 异步索引查询 + 解压载荷全文搜索，支持多选删除、右键发送至 Repeater / 对比 / 插件动作。
  - Repeater 支持原始报文编辑、`Raw / Pretty / Hex` 视图、响应历史翻页，并支持切换 **原生发包 / Browser Fetch / Browser XHR**。
  - 内置多线程 Fuzzer（Sniper / Battering Ram / Pitchfork / Cluster Bomb），支持原生高并发、浏览器上下文 `Fetch` / `XHR` 以及 CDP DOM-XSS 探测。
- **内置 AI Agent 工作台（Tools · Skills · MCP）**
  - 兼容任意 OpenAI / Anthropic / DeepSeek 等接口，支持流式思维链滚动条、实时校准 token/s 速率与上下文缓存命中率统计。
  - 内置工作区文件读写、流量检索、Repeater/Fuzzer/Proxy/Browser Console 双向联动工具、插件校验工具（`check_plugin`）、可复用 Skills 与 MCP Server 接入。
- **嵌入式 QuickJS-NG 插件系统（SDK v2.8）**
  - 零外部 Node.js 依赖，支持 `onRequest` / `onResponse` / `onAction` / 后台任务与声明式 UI 页面（表格、抽屉、弹窗、分栏、表单、图表等）。
  - 提供 `fs.crypto` / `fs.encoding` / `fs.compress` / `fs.http` / `fs.db`（插件隔离 SQLite）/ `fs.browser` / `fs.ai` / `fs.workspace` 原生宿主能力。
- **代码编辑器、可视化配置、SQLite 检视器与浮动多标签终端**
  - Winc 无边框代码编辑器（多语言高亮、查找替换、跳转行、Undo/Redo）、`.toml` 双向可视化表单、只读 SQLite 分页/搜索检视器，以及基于 `portable-pty` + `vt100` 的多标签浮动/主区终端。

---

## 工作区结构

```text
FloatSuite/
├── Cargo.toml                  # Rust 2024 Workspace（含 [profile.dev.package."*"] opt-level = 2）
├── .mise.toml                  # 本地工具链版本锁定
├── AGENTS.md                   # 项目协作约定与上下文导航
├── .agents/                    # 现行架构、功能规范、平台证据与待办
├── crates/
│   ├── floatsuite-core/        # HTTP/1.1 编解码、.http、Fuzzer、CDP 客户端、工作区、SQLite、Root CA
│   ├── floatsuite-plugin/      # 嵌入式 QuickJS-NG 插件引擎、声明式 UI、worker 池与原生 API
│   ├── floatsuite-proxy/       # Tokio 异步 HTTP/HTTPS MITM 代理、Intercept 队列与 Browser Tunnel 中继
│   ├── floatsuite-terminal/    # portable-pty 会话管理 + vt100 网格状态机
│   └── floatsuite-app/         # cpui 0.4.3 桌面主程序、AI Agent 工具链与 cpui-test::Harness UI 测试
└── docs/
    ├── guides/cpui-agent-handbook.md
    └── research/cpui-evaluation.md
```

---

## 快速开始

### 环境要求

- **Rust**：`>= 1.89`（Rust `edition = "2024"`，推荐使用 [mise](https://mise.jdx.dev/) 自动加载 `.mise.toml` 锁定版本）
- **平台**：macOS 13+、Linux（X11 / Wayland）、Windows 10+

### 构建与运行

```bash
cargo run -p floatsuite-app
cargo build --release -p floatsuite-app
```

### 桌面图标与发布包

- Windows 解压后直接运行 `floatsuite.exe`，程序内嵌多尺寸图标。
- macOS 将 `FloatSuite.app` 移入「应用程序」。压缩包根目录保留命令行入口 `floatsuite`。
- Linux 可直接运行 `./floatsuite`。如需应用菜单入口，在解压目录执行以下命令，并确保 `~/.local/bin` 位于桌面会话的 PATH 中。

```bash
install -Dm755 floatsuite ~/.local/bin/floatsuite
mkdir -p ~/.local/share
cp -R share/. ~/.local/share/
```

图标源文件和配色见[品牌规范](assets/branding/BRAND.md)。

### 配置客户端抓包

1. 启动 FloatSuite 后选择一个本地目录作为工作区，点击左侧 `stream.proxy` 启动代理监听（默认 `127.0.0.1:8080`）。
2. 如需解密 HTTPS 流量，点击底部状态栏 **「CA 证书」** 导出并信任根证书，或配合 `curl` 测试：

```bash
export HTTP_PROXY=http://127.0.0.1:8080
export HTTPS_PROXY=http://127.0.0.1:8080
curl -k https://example.com
```

### 常用快捷键

支持 **VS Code**（默认）与 **IntelliJ IDEA (Winc)** 双键位方案（可在设置或 `~/.floatsuite/config/workbench.toml` 切换）。下表为默认 VS Code 方案（`Mod` 在 macOS 为 `⌘`，Linux/Windows 为 `Ctrl`）：

| 快捷键 | 功能 |
| --- | --- |
| `Mod + O` | 打开项目文件夹 |
| `Mod + B` | 折叠 / 展开左侧栏 |
| ``Ctrl + ` `` / `Mod + J` | 展开 / 收起底部终端面板 |
| `Mod + N` | 新建 Repeater（`.http`）请求 |
| `Mod + Shift + T` | 新建右侧终端 Tab |
| `Mod + Shift + I` | 切换 Proxy Intercept 拦截开关 |
| `Mod + Enter` | 发送当前 Repeater 请求 / 运行 Browser Console 脚本 |
| `Mod + F` / `Mod + H` | 当前编辑器 / 控制台查找与替换 |
| `Mod + S` | 保存当前文件 / 配置（配置保存自动热重载） |
| `Mod + W` | 关闭当前未固定 Tab |

---

## 开发与测试

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```

所有核心协议、MITM 代理与 Browser Tunnel、QuickJS 插件、SQLite 存储、PTY 终端与 `cpui-test::Harness` UI 行为测试均可在无显示器（headless）环境下直接运行。

---

## 参考文档

- [项目协作约定与导航（AGENTS.md）](AGENTS.md)
- [架构与模块边界](.agents/ARCHITECTURE.md)
- [CPUI Agent 开发手册](docs/guides/cpui-agent-handbook.md)
- [CPUI 选型与平台边界调研](docs/research/cpui-evaluation.md)
