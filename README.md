# FloatSuite

轻量级、原生 Rust 构建的 **Winc 风格 HTTP/HTTPS 抓包调试 IDE**，基于纯 CPU 光栅化 GUI 框架 [`cpui`](https://github.com/DEEIX-AI/cpui)（`0.4.3`）打造。

以**文件夹作为项目工作区**，将 **Proxy（抓包拦截）**、**History（流量历史）**、**Repeater（报文重放）** 与 **内置交互式终端** 统一收纳进轻量代码 IDE 的多标签工作台中。

---

## 核心特性

- **Winc 风格单窗口工作台**
  - 极简浅色默认主题（支持一键切换深色），低饱和可折叠左侧栏（文件树 / 功能模块切换 + 项目选择器 + 底部 Proxy 状态卡）。
  - 右侧统一多 Tab 区域：`history.flow`、`Proxy`、`Plugins`、任意位置的 `Repeater`（`.http`）、普通文本文件与 `Terminal` 均作为一等 Tab 打开，所有 Tab 均支持**重命名、固定与关闭**；同时支持可拖拽缩放的底部终端抽屉与极简状态栏。
- **文件优先的文件夹工作区模型**
  - 打开任意本地目录即进入工作区，**FloatSuite 产生的全部数据都集中落在目标文件夹的 `.floatsuite/` 目录内**（不污染你的项目根目录）：
    - `<workspace>/.floatsuite/history.flow`：SQLite WAL 抓包历史流文件（兼容旧版 `history.db` 自动无缝迁移），重开项目完整保留。
    - `<workspace>/.floatsuite/repeater/*.http`：纯文本 Repeater 请求文件（工作区任意位置的 `.http` 均渲染为可交互 Repeater，遇到非 UTF-8 二进制 Body 自动以 `# @body-encoding base64` 无损保存）。
    - `<workspace>/.floatsuite/plugins/*.js`：嵌入式 QuickJS-NG 单文件插件。
    - `<workspace>/.floatsuite/config/`：模块化工作区配置（`proxy.toml`、`plugins.toml`、`workbench.toml`，兼容旧版 `config.toml` 自动迁移，支持保存及外部编辑热加载）。
  - 左侧目录树上部默认展开 `.floatsuite`（单击文件夹行直接展开/折叠，支持 `Shift` / `Cmd(Ctrl)` 多选批量复制、拖拽与删除；双击或回车打开 `history.flow`、`.http` 及配置文件），下方以细横线分隔展示项目自身的文件夹与文件（Winc 风格）。
- **HTTP/1.1 + HTTPS MITM Proxy**
  - 全局共享本地 Root CA（首次运行自动生成，支持一键导出 PEM/DER 证书），按域名/IP 动态签发带 X.509 AKI 的叶证书并 LRU 缓存。
  - 实时 **Intercept（拦截）** FIFO 队列：支持查看/修改原始请求后 `Forward`、`Drop`、`Forward All`、`发送到 Repeater` 与 `Auto Content-Length` 开关；关闭 Intercept 时自动放行队列中全部请求。
  - 共享原始 HTTP/1.1 线缆编解码器，保留 Header 大小写与顺序；超过 `10 MiB` 的大请求/大响应自动流式透传（不截断线缆流量、不阻塞拦截）；非 TLS `CONNECT` 与 `101 Switching Protocols` 自动切入双向透明隧道。
- **高性能 History**
  - 虚拟化流量表格（`ui.table`）+ 索引查询 + 按需加载原始报文体；支持按关键字（Host / Path / Method / 状态码及 `≤ 2 MiB` 的 gzip/deflate/brotli 解压载荷内容）、方法、状态码段与静态资源筛选。
  - 下方分栏检视 Request / Response（`Raw` / `Pretty` 缓存预览），支持 `发送到 Repeater`、`复制为 curl`、`复制 URL` 与带确认弹窗的清空历史。
- **高保真 Repeater**
  - 左右分栏原始 HTTP 请求编辑与响应查看（`Raw` / `Pretty` / `Headers`），支持指定 `scheme / host / port`、请求超时与实时取消、`Auto Content-Length` 及会话内响应历史翻页（`< n / total >`）。
  - 二进制或超过 `512 KiB` 的请求自动切换为「可编辑请求头 + 不可变原始 Body 预览」，避免编辑 Header 时破坏原始字节载荷。
- **内置交互式 PTY 终端**
  - 基于 `portable-pty` + `vt100` 渲染至 `cpui` `ui.canvas`（同色/同样式批量合并绘制 + 脏版本快照缓存 + 8ms 唤醒合并），默认工作目录为当前打开的项目文件夹。
  - 支持 ANSI 16/256/RGB 色彩、滚回与“回到底部”、`Ctrl+Shift+C/V`（macOS `Cmd+C/V`）、IME 预编辑渲染及退出后一键重启。

---

## 工作区结构

```text
FloatSuite/
├── Cargo.toml                  # Rust 2024 Workspace（含 [profile.dev.package."*"] opt-level = 2）
├── .mise.toml                  # 本地工具链版本锁定（rust 1.97.1）
├── crates/
│   ├── floatsuite-core/        # 原始 HTTP/1.1 线缆编解码、.http 读写、工作区管理、SQLite History、Root CA、Repeater 发送器
│   ├── floatsuite-proxy/       # Tokio 异步 HTTP/HTTPS MITM 代理与 FIFO Intercept 队列
│   ├── floatsuite-terminal/    # portable-pty 会话管理 + vt100 网格状态机
│   └── floatsuite-app/         # cpui 0.4.3 桌面主程序与 cpui-test::Harness 无头 UI 测试
└── docs/
    ├── guides/cpui-agent-handbook.md
    ├── research/cpui-evaluation.md
    └── superpowers/            # 设计文档与实施计划
```

---

## 快速开始

### 环境要求

- **Rust**：`>= 1.89`（Rust `edition = "2024"`，推荐 `1.97.1`，支持 [mise](https://mise.jdx.dev/) 自动切换）
- **平台**：macOS 13+、Linux（X11 / Wayland）、Windows 10+

### 构建与运行

```bash
# 直接运行桌面应用（开发模式已对依赖启用 opt-level = 2 以保证流畅光栅化）
cargo run -p floatsuite-app

# 发布构建
cargo build --release -p floatsuite-app
```

### 配置客户端抓包

1. 启动 FloatSuite 后选择一个本地文件夹作为工作区，在 `Proxy` 标签页启动监听（默认 `127.0.0.1:8080`）。
2. 如需解密 HTTPS 流量，点击状态栏或 Proxy 顶栏的 **导出 CA 证书**，将其导入系统/浏览器受信任根证书，或配合 `curl` 测试：

```bash
export HTTP_PROXY=http://127.0.0.1:8080
export HTTPS_PROXY=http://127.0.0.1:8080
curl -k https://example.com
```

### 常用快捷键

> `Mod` 在 macOS 上为 `⌘ Cmd`，在 Linux / Windows 上为 `Ctrl`。

| 快捷键 | 功能 |
|---|---|
| `Mod + O` | 打开项目文件夹 |
| `Mod + B` | 折叠 / 展开左侧栏 |
| ``Mod + ` `` | 展开 / 收起底部终端抽屉 |
| `Mod + N` | 新建 Repeater（`.http`）请求 |
| `Mod + Shift + T` | 新建右侧终端 Tab |
| `Mod + Shift + I` | 切换 Proxy Intercept 拦截开关 |
| `Mod + Enter` | 发送当前 Repeater 请求 |
| `Mod + S` | 保存当前 `.http` 或文本文件 Tab |
| `Mod + W` | 关闭当前 Tab |

---

## `.http` 请求文件格式

Repeater 标签页与磁盘上的 `.http` 文件双向同步，兼容直接文本编辑与脚本处理：

```http
# @target https://api.example.com:443
# @auto-content-length true
POST /v1/login HTTP/1.1
Host: api.example.com
Content-Type: application/json
Content-Length: 35

{"username":"alice","password":"x"}
```

遇到非 UTF-8 二进制请求体时，文件头部自动附带 `# @body-encoding base64` 并以 Base64 编码存储 Body，确保文件始终为有效 UTF-8 且字节无损。

---

## 开发与测试

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```

所有核心协议、MITM 代理、SQLite 存储、PTY 终端与 `cpui-test::Harness` UI 行为测试均可在无显示器（headless）终端环境下直接运行。

---

## 参考文档

- [项目协作约定（AGENTS.md）](AGENTS.md)
- [CPUI Agent 开发手册](docs/guides/cpui-agent-handbook.md)
- [CPUI 选型与平台边界调研](docs/research/cpui-evaluation.md)
- [FloatSuite IDE MVP 设计文档](docs/superpowers/specs/2026-12-22-floatsuite-ide-mvp-design.md)
