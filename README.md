# FloatSuite

轻量级、原生 Rust 构建的 **Winc 风格 HTTP/HTTPS 抓包调试 IDE**，基于纯 CPU 光栅化 GUI 框架 [`cpui`](https://github.com/DEEIX-AI/cpui)（`0.4.3`）打造。

以**文件夹作为项目工作区**，将 **Proxy（`stream.proxy`）**、**History（`history.flow`）**、**Repeater（`.http`）**、**QuickJS-NG 插件**、**代码与可视化配置编辑器** 以及 **浮动多标签终端** 统一收纳进单窗口多标签工作台中。

---

## 核心特性

- **Winc 风格单窗口工作台**
  - 极简浅色默认主题（支持一键切换深色），浮岛卡片与 `6px` 隐形分隔条（支持拖拽折叠、双击重置与丝滑展开）。
  - 统一多 Tab 区域：`stream.proxy`、`history.flow`、`Plugins`、任意位置的 `.http`、`.toml` 与代码文件、以及独立 `Terminal` 均作为一等 Tab 打开，所有 Tab 均支持**重命名、固定与关闭**。
- **文件优先的 `.floatsuite/` 工作区模型**
  - 打开任意本地目录即进入工作区，FloatSuite 产生的数据全部集中落在 `<workspace>/.floatsuite/` 内，左侧树上部默认展开 `.floatsuite`，细横线分隔下方项目目录（单击目录展开/折叠，单击文件直接打开，支持 `Shift` / `Cmd(Ctrl)` 多选批量复制、拖拽与删除）：
    - `.floatsuite/stream.proxy`：Burp 风格实时代理拦截流入口。
    - `.floatsuite/history.flow`：SQLite WAL 抓包历史流（自动迁移旧版 `history.db`）。
    - `.floatsuite/config/`：模块化配置（`proxy.toml`、`plugins.toml`、`workbench.toml`、`ai.toml`，兼容迁移旧版 `config.toml`，保存或外部改写自动热加载）。
    - `.floatsuite/repeater/*.http`：纯文本 Repeater 请求文件（工作区任意位置的 `.http` 均以可交互 Repeater 渲染，二进制 Body 自动 `# @body-encoding base64` 无损保存）。
    - `.floatsuite/plugins/*.js`：零外部运行时依赖的嵌入式 QuickJS-NG 单文件插件。
- **Burp 风格 HTTP/HTTPS MITM Proxy（`stream.proxy`）**
  - 自动生成全局本地 Root CA（一键导出 PEM/DER），按域名/IP 动态签发含 X.509 AKI 的叶证书并 LRU 缓存。
  - 上半区实时拦截队列列表（`Time | Type | Direction | Method | URL | Length`），支持选中任意条目检视，右键直接 `Forward`、`Drop`、`发送到 Repeater`、`复制为 cURL`、`Forward All`、`Drop All`。
  - 下半区可拖拽分栏请求区，支持 `Raw`（实时编辑）/ `Pretty`（JSON 自动美化）/ `Hex` 视图与 `Auto Content-Length`；非 UTF-8 或 `> 512 KiB` 请求体自动启用只读 Body 保护；`> 10 MiB` 流量自动流式透传；非 TLS `CONNECT` 与 `101` 协议升级自动进入透明隧道。
- **高性能 History（`history.flow`）与高保真 Repeater（`.http`）**
  - 虚拟化流量表格 + 异步索引查询 + 懒加载报文体，支持关键字（含 `≤ 2 MiB` gzip/deflate/brotli 解压载荷）、方法、状态码段、静态资源筛选与 `Shift` 多选批量删除。
  - Repeater 支持原始请求编辑、`scheme / host / port` 目标修改、请求取消与会话响应历史翻页（`< n / total >`）。
- **Winc 无边框代码编辑器 + `.toml` 可视化编辑**
  - 任意 `.toml` 文件默认进入**可视化表单模式**（内置 `.floatsuite/config/*.toml` 专用表单 + 通用 `.toml` 递归节/字段编辑），顶部一键在 `可视化 | 源码` 之间双向切换。
  - 源码/普通文件采用 Winc 风格无边框代码编辑器：右对齐行号槽、圆角当前行高亮、Light/Dark 语法高亮（TOML / JSON / JS / TS / Rust / Python / YAML / Shell / Markdown / HTTP）、Undo/Redo、自动缩进与底部状态栏 `行:列 · EOL · UTF-8 · 空格: 2 · 语言` 指标。
- **右侧 AI 助手面板（`ai.toml` OpenAI 兼容接口 + models.dev 元数据）**
  - 顶栏 `AI` 按钮呼出右侧浮动卡片（与左侧栏同款滑入动画、可拖拽分隔条与双击重置，支持拖拽折叠），可直接与任意 OpenAI 兼容 Chat Completions 接口对话；内置 FloatSuite 插件契约 System Prompt，可让 AI 生成单文件 `.js` 插件，一键保存到 `.floatsuite/plugins/` 并自动热重载。
  - 打开面板自动调用 `GET {base_url}/models` 填充模型下拉选择（支持手动刷新）；按所选模型从 `models.dev` 自动匹配上下文/输出上限、价格、模态与工具调用/推理能力，并自动填写 `max_tokens` 与推理档位（`reasoning_effort`），面板内可直接切换档位（低/中/高等）并同步写回 `ai.toml`。
- **嵌入式 QuickJS-NG 插件系统**
  - 单文件 `.js`（ESM）即可编写 `onRequest` / `onResponse` / `onAction` 钩子；Rust 侧 `ScopeMatcher` 预过滤 + 懒加载 Body + 多核 worker 池超时熔断 + 原生 `fs.crypto` / `fs.encoding` / `fs.compress` / `fs.log` 加速 API。
- **Winc 风格浮动多标签终端**
  - 基于 `portable-pty` + `vt100`，支持 TrueColor、bracketed paste、alternate screen、10,000 行滚回、鼠标选区复制、最大化/还原以及底部面板与右侧主 Tab 互转。

---

## 工作区结构

```text
FloatSuite/
├── Cargo.toml                  # Rust 2024 Workspace（含 [profile.dev.package."*"] opt-level = 2）
├── .mise.toml                  # 本地工具链版本锁定
├── AGENTS.md                   # 项目协作约定与上下文导航
├── .agents/                    # 现行架构、功能规范、平台证据与待办
├── crates/
│   ├── floatsuite-core/        # HTTP/1.1 线缆编解码、.http、工作区、SQLite History、Root CA、Repeater
│   ├── floatsuite-plugin/      # 嵌入式 QuickJS-NG 插件引擎、worker 池与原生加速 API
│   ├── floatsuite-proxy/       # Tokio 异步 HTTP/HTTPS MITM 代理与 FIFO Intercept 队列
│   ├── floatsuite-terminal/    # portable-pty 会话管理 + vt100 网格状态机
│   └── floatsuite-app/         # cpui 0.4.3 桌面主程序与 cpui-test::Harness 无头 UI 测试
└── docs/
    ├── guides/cpui-agent-handbook.md
    ├── research/cpui-evaluation.md
    └── superpowers/            # 早期设计档案与实施计划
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

### 配置客户端抓包

1. 启动 FloatSuite 后选择一个本地目录作为工作区，点击左侧 `.floatsuite/stream.proxy` 启动代理监听（默认 `127.0.0.1:8080`）。
2. 如需解密 HTTPS 流量，点击 **导出 CA 证书** 并信任该根证书，或配合 `curl` 测试：

```bash
export HTTP_PROXY=http://127.0.0.1:8080
export HTTPS_PROXY=http://127.0.0.1:8080
curl -k https://example.com
```

### 常用快捷键

支持 **VS Code**（默认）与 **IntelliJ IDEA (Winc)** 双键位方案（可在底部设置或 `.floatsuite/config/workbench.toml` 切换）。下表为默认 VS Code 方案（`Mod` 在 macOS 为 `⌘`，Linux/Windows 为 `Ctrl`）：

| 快捷键 | 功能 |
| --- | --- |
| `Mod + O` | 打开项目文件夹 |
| `Mod + B` | 折叠 / 展开左侧栏 |
| ``Ctrl + ` `` / `Mod + J` | 展开 / 收起底部终端面板 |
| `Mod + N` | 新建 Repeater（`.http`）请求 |
| `Mod + Shift + T` | 新建右侧终端 Tab |
| `Mod + Shift + I` | 切换 Proxy Intercept 拦截开关 |
| `Mod + Enter` | 发送当前 Repeater 请求 |
| `Mod + S` | 保存当前文件 / 配置（配置保存自动热重载） |
| `Mod + W` | 关闭当前未固定 Tab |

---

## 开发与测试

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```

所有核心协议、MITM 代理、QuickJS 插件、SQLite 存储、PTY 终端与 `cpui-test::Harness` UI 行为测试均可在无显示器（headless）环境下直接运行。

---

## 参考文档

- [项目协作约定与导航（AGENTS.md）](AGENTS.md)
- [架构与模块边界](.agents/ARCHITECTURE.md)
- [CPUI Agent 开发手册](docs/guides/cpui-agent-handbook.md)
- [CPUI 选型与平台边界调研](docs/research/cpui-evaluation.md)
