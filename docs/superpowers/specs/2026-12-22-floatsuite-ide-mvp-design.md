# FloatSuite IDE MVP 设计文档（Proxy · History · Repeater · Terminal）

> **日期**：2026-12-22  
> **状态**：待评审  
> **目标形态**：基于 Rust 与 `cpui 0.4.3` 构建的轻量级、原生代码 IDE 风格 HTTP/HTTPS 抓包调试工具（功能对标 Burp Suite 核心工作流，界面与交互对标 Winc）。

---

## 1. 意图与背景（Intent & Why）

传统抓包工具（如 Burp Suite）界面偏重、内存占用高、交互停留在传统多表单窗体时代，且与日常代码/脚本调试环境割裂。FloatSuite 的目标是打造一个**像轻量原生代码 IDE（Winc 风格）一样快、克制、以文件夹为项目中心**的 HTTP/HTTPS 调试工作台：

- **以文件夹作为项目单位**：打开本地任意目录即进入一个调试工作区；抓包历史自动落盘在该目录，Repeater 请求直接以纯文本 `.http` 文件存放在目录中，既可在左侧文件树管理、在右侧多 Tab 编辑重放，也能在内置终端里用 `curl` / `python` 脚本直接配合使用。
- **第一期（MVP）聚焦闭环**：优先高质量交付 **Proxy（HTTP + HTTPS MITM 抓包与实时拦截）**、**History（持久化流量历史与报文检视）**、**Repeater（基于 `.http` 文件的原始报文编辑与重放）** 和 **内置交互式终端**，搭建稳固的多 Crate 架构，为后续语法高亮编辑器及更多安全调试模块留出清晰演进路径。

---

## 2. 目标、非目标与反目标

### 2.1 目标（Goals）
1. **Winc 风格单窗口原生工作台**：
   - 极简浅色默认主题（同步支持深色切换），低饱和侧栏 + 纯白主工作区 + 1px 细分割线 + 底部极简状态栏。
   - 左侧可折叠/可拖拽调宽侧栏：顶部紧凑图标切换器 + 项目文件夹下拉选择器 + 文件树 / 模块列表 + 底部可折叠代理状态小卡。
   - 右侧统一多 Tab 主区域：History、Proxy、多个 Repeater（`.http`）、普通文本文件与 Terminal 均作为一等 Tab 打开；同时支持一键展开/收起底部终端抽屉。
2. **基于文件夹的项目模型**：
   - 打开任意本地文件夹作为工作区，抓包历史存入 `<workspace>/.floatsuite/history.db`（SQLite WAL 模式），重开文件夹完整恢复。
   - Repeater 请求以人类可读的 `.http` 文件存放在工作区目录（默认 `<workspace>/repeater/`），支持双向保存与文件树打开。
3. **HTTP + HTTPS MITM Proxy**：
   - 自动生成本地 Root CA（支持一键导出 PEM/DER 证书供浏览器/系统信任），按目标域名动态签发并缓存叶证书。
   - 支持实时 **Intercept（拦截）** 开关：开启后请求进入待处理队列，支持查看/修改原始请求后 **Forward（放行）**、**Drop（丢弃）** 或 **Forward All**。
4. **高性能 History**：
   - 虚拟化流量表格（`ui.table`），支持数万条记录流畅滚动；支持按关键字、HTTP 方法、状态码段过滤。
   - 选中流量可在下方分栏检视 Request / Response（`Raw` 与 `Pretty` 视图），支持一键 `Send to Repeater` 与 `Copy as curl`。
5. **高保真 Repeater**：
   - 左右分栏：左侧原始 HTTP 请求编辑区（保留原始请求行、Header 顺序与大小写），右侧响应查看区。
   - 支持手动指定目标 `scheme / host / port`、可选自动重算 `Content-Length`、请求取消、单标签会话内历史回退/前进（`< n / total >`）。
6. **内置交互式 PTY 终端**：
   - 基于 `portable-pty` + `vt100` 渲染到 `cpui` 的 `ui.canvas`，默认工作目录为当前打开的文件夹。
   - 支持日常交互式 Shell（bash/zsh/sh/PowerShell）、ANSI 色彩、滚动回看、`Ctrl+C`、方向键、补全与复制粘贴，可作为右侧 Tab 或底部抽屉运行。

### 2.2 非目标（Non-Goals — 明确延后至 Phase 2+）
- **自绘语法高亮代码编辑器**：Phase 1 的请求/响应/文件编辑区使用 `cpui` 内置 `textarea().mono()`，暂不做行号、HTTP/JSON 语法着色与代码折叠（架构上预留替换接口）。
- **Burp 其他扩展模块**：暂不做 Intruder、主动 Scanner、Decoder/Comparer、Collaborator 与插件系统。
- **HTTP/2 与 WebSocket MITM 拦截**：Phase 1 聚焦 HTTP/1.1（HTTPS MITM 阶段通过 ALPN 协商 `http/1.1`），HTTP/2 与 WebSocket 帧级拦截延后。
- **重度全屏 TUI 终端完全兼容**：内置终端以 `curl`/`python`/常规 CLI 为主，不承诺完整支持 `vim`、`tmux`、`htop` 等 alternate-screen 复杂 TUI。
- **远端 SSH 工作区**：Phase 1 仅支持本地文件夹（Winc 截图中的 `[SSH: debian]` 远端模式属 Phase 2+）。
- **多悬浮透明置顶小窗**：Phase 1 专注主 IDE 工作台窗口（原 `AGENTS.md` 中的“多悬浮窗套件”描述将在实施阶段同步更新为本定位）。

### 2.3 反目标（Anti-Goals — 即使能编译也算失败）
- **阻塞 UI 主线程**：任何网络 IO、TLS 签发、SQLite 读写或 PTY IO 阻塞 `App::ui` 导致界面卡顿，或空闲时持续 `request_repaint()` 消耗 CPU。
- **篡改原始 HTTP 报文**：在未开启 `Auto Content-Length` 时，Repeater 或 Proxy 拦截转发擅自重写 Header 大小写、顺序或非法/自定义字段。
- **重开项目丢失历史或大列表卡死**：History 未持久化到工作区，或在数千条流量时把全部响应体一次性加载到内存。

---

## 3. 技术约束（Constraints）

- **工具链与编译配置**：Rust `edition = "2024"`，MSRV `1.89`；根 `Cargo.toml` 必须保留 `[profile.dev.package."*"] opt-level = 2` 以保障纯 CPU 光栅化交互流畅。
- **GUI 框架**：`cpui = "0.4.3"`、`cpui-test = "0.4.3"`，严格遵守 `docs/guides/cpui-agent-handbook.md` 的 8 条硬性不变量（单帧多轮收敛仅在事件分支改状态、动态列表 `ui.key`、滚动容器显式尺寸、后台线程通过 `Waker::wake()` 唤醒、无文字交互控件加 `.aria_label`）。
- **分层解耦**：业务逻辑（代理、存储、协议、终端状态机）全部放在独立无 UI 依赖的 crate 中，禁止把 IO/网络/耗时计算写进 `App::ui` 或 `App::paint`。
- **平台兼容**：支持 macOS、Linux（X11/Wayland；Linux 剪贴板若遇到 Wayland 限制使用 `arboard` + `wayland-data-control` 封装）、Windows。
- **验证门禁**：每次 Rust 改动需通过 `cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（含核心集成测试与 `cpui-test::Harness` 无头 UI 行为测试）。

---

## 4. 架构方案对比与决策（Approaches）

在确定实现路线前评估了 3 种方案，用户已选定 **方案 A**：

| 方案 | 核心思路 | 权衡与取舍 | 决策 |
|---|---|---|---|
| **方案 A（已选定）** | 多 Crate 分层（`core` / `proxy` / `terminal` / `app`）+ 基于 `tokio + rustls + rcgen` 与自研共享原始 HTTP/1.1 线缆编解码器（`httparse` 辅助解析，保留原始字节）实现高保真 MITM 代理与 Repeater + `portable-pty + vt100` 渲染到 `ui.canvas` + `cpui` 内置 `textarea().mono()` 起步 | 逻辑与 UI 彻底解耦、Proxy 与 Repeater 共享同一套原始 HTTP/1.1 线缆层以严格保证字节级保真、终端真实可用且不因自建代码编辑器拖垮 Phase 1；Phase 2 可局部替换文本区为语法高亮编辑器，零返工 | **采用** |
| 方案 B | 同方案 A 后端，但第一期即基于 `ui.canvas` 从零自绘带行号与语法高亮的代码编辑器 | 第一天编辑器视觉更贴近 Winc，但光标/选区/撤销/IME/换行本身工作量极大，严重拖慢代理与核心调试闭环 | 放弃（作为 Phase 2 演进方向） |
| 方案 C | 单 Crate 快速原型，使用 `hudsucker` 封装代理 + 非 PTY 简易命令面板 | 初期脚手架快，但难以保真编辑原始 HTTP 字节流，且非 PTY 终端缺乏真实 Shell 交互能力 | 放弃 |

---

## 5. 系统架构与 Crate 分层

```text
FloatSuite/
├── Cargo.toml                  # Workspace root + [profile.dev.package."*"] opt-level = 2
└── crates/
    ├── floatsuite-core/        # 工作区模型、原始 HTTP/1.1 线缆编解码、.http 读写、SQLite History、Repeater 发送器、CA 管理
    ├── floatsuite-proxy/       # Tokio 异步 HTTP/HTTPS MITM 代理（复用 core 原始 HTTP/1.1 编解码）、动态证书缓存、Intercept 拦截队列
    ├── floatsuite-terminal/    # portable-pty 会话管理 + vt100 终端网格状态机 + 滚回缓冲
    └── floatsuite-app/         # cpui 0.4.3 桌面主程序（Winc 风格工作台、视图、动作快捷键、Harness 测试）
```

### 5.1 核心数据流与线程模型
- **UI 主线程（`cpui`）**：运行 `App::ui` 与 `App::update`，绝不执行阻塞 IO。所有异步请求通过指令 channel 投递到后台；后台通过事件 channel 推回增量数据并调用 `Waker::wake()` 唤醒主线程。
- **后台 Tokio 运行时**（单一常驻多线程 runtime，由应用启动时创建）：承载 `floatsuite-proxy` 监听器与连接协程、`floatsuite-core` 的 Repeater 原始网络请求协程，以及 SQLite 写入队列（通过 `spawn_blocking` 或独立单写线程，避免锁竞争）。
- **终端后台读取线程**：每个 PTY 会话由一个轻量读取线程循环读 stdout/stderr 字节流，喂入 `vt100::Parser` 更新共享屏幕状态，并通过 `Waker::wake()` 通知 UI 局部重绘。

---

## 6. 工作区与磁盘数据设计

### 6.1 目录结构
- **项目工作区（用户选定的任意目录 `<workspace>/`）**：
  - `<workspace>/.floatsuite/history.db`：SQLite 数据库（开启 WAL 模式），存储所有抓包流量。
    - 列表元数据（`id`, `timestamp_ms`, `scheme`, `host`, `port`, `method`, `path`, `query`, `status_code`, `response_len`, `mime_type`, `duration_ms`, `tls`, `edited`）建立索引，供 History 表格快速分页/过滤查询。
    - 请求与响应原始字节（`request_raw BLOB`, `response_raw BLOB`）按需在用户选中某行时读取，不常驻列表内存。
    - **解压搜索索引列（`request_search_text TEXT`, `response_search_text TEXT`）**：后台入库线程对常见文本类报文（`text/*`、`application/json`、`application/xml`、`application/javascript`、`application/x-www-form-urlencoded`）在 `≤ 2 MiB` 范围内自动解压（`gzip`/`deflate`/`br`）并写入可搜索文本列；History 开启“搜索报文内容”时在后台线程执行可取消的精确子串查询（`LIKE`，避免 FTS 分词漏掉 URL 片段、符号或半截 token），不阻塞 UI。*（架构师决策，可调整）*
    - 单条请求或响应体存储上限默认 `10 MiB`（超出截断并记录 `truncated = true` 标志，防止大文件下载撑爆内存/数据库）。*（架构师决策，可调整）*
  - `<workspace>/.floatsuite/config.toml`：工作区级配置（代理监听地址默认 `127.0.0.1:8080`、是否默认开启拦截、上次打开的 Tab 列表等）。
  - `<workspace>/repeater/*.http`：默认存放从 History 发送或新建的 Repeater 请求文件（用户也可以在工作区任意子目录存放 `.http` 文件，左侧文件树都会识别为 Repeater 文件）。
- **全局用户配置目录（`dirs::config_dir()/floatsuite/`）**：
  - `ca/floatsuite-ca.crt` 与 `ca/floatsuite-ca.key`：**全局共享一份本地 Root CA**（首次启动自动生成），用户只需在浏览器或系统钥匙串信任一次，无需每个项目文件夹重复导入证书。*（架构师决策，可调整）*
  - `recent.json`：最近打开的工作区列表与上次窗口/主题偏好。

### 6.2 `.http` 文件格式约定
Repeater 对应的 `.http` 文件采用纯文本、直接可读可编辑格式：
```http
# @target https://api.example.com:443
# @auto-content-length true
POST /v1/login HTTP/1.1
Host: api.example.com
Content-Type: application/json
Content-Length: 35

{"username":"alice","password":"x"}
```
- 顶部以 `# @` 开头的元数据注释行可选；若省略 `# @target`，自动从 `Host` 头推导目标（默认 `https` 端口 `443` 或由用户在 Repeater 顶栏显式切换）。
- **二进制 / 非 UTF-8 Body 编码约定** *（架构师决策）*：常规 UTF-8 文本 Body 直接按纯文本跟在空行后；若请求 Body 包含非 UTF-8 二进制字节（如 multipart 上传、protobuf、压缩载荷），序列化时自动添加 `# @body-encoding base64` 并将 Body 编码为 Base64 文本，保证所有 `.http` 文件始终为有效 UTF-8、可被 Git 追踪且无损往返。
- **内存与编辑器安全模型（防止二进制或超大报文被 UTF-8 `textarea` 破坏）** *（架构师决策）*：Repeater 与 Proxy 拦截态在内存中采用结构化报文模型（`head_text: String` + `body: Utf8(String) | RawBytes(Vec<u8>)`）。对于 `≤ 512 KiB` 的 UTF-8 请求，合并显示为单一可自由编辑的原始 `textarea`；对于二进制或 `> 512 KiB` 的请求，自动切换为“**请求头可编辑 `textarea` + 不可变原始 Body 只读摘要/十六进制预览**”，确保修改 Cookie/Header 转发或重放时不会因 UTF-8 替换字符损坏 Body 原始字节。
- 元数据行之后即为完整原始 HTTP/1.1 报文；解析器保留原始头部大小写与顺序，换行符统一在发送网络时按 `\r\n` 规范化请求头段，不篡改请求体原始字节。
- 从 History 点击 `Send to Repeater` 时，自动在 `<workspace>/repeater/` 下生成唯一文件名（如 `001-POST-v1-login.http`），写入磁盘并立即在右侧打开为 Repeater Tab。

### 6.3 启动与空工作区行为 *（架构师决策）*
- 启动时若 `recent.json` 中记录的上次工作区目录仍然存在，**自动重新打开该工作区**；否则展示极简欢迎页（`打开文件夹...` 按钮 + 最近项目列表）。
- 未打开任何文件夹前，Proxy 默认处于停止状态，防止流量无处落盘；打开文件夹后一键即可启动或按工作区配置自动监听。

---

## 7. Winc 风格界面与交互设计

整体界面严格对标用户提供的 Winc 截图，保持克制留白、低对比灰侧栏 + 白主区 + 细分割线 + 统一标签栏：

```text
┌───────────────────┬──────────────────────────────────────────────────────────┐
│ [◧]      [📁][⚡] │ [History] [Proxy •2] [login.http •] [>_ zsh x] [+]  [⬓] │
├───────────────────┤──────────────────────────────────────────────────────────┤
│ [FS] my-audit ▾ +…│                                                          │
│ ▸ repeater/       │                                                          │
│   📄 login.http   │                当前激活的 Tab 主视图                      │
│   📄 profile.http │    (History 表格+检视 / Proxy 拦截 / Repeater 分栏        │
│ 📄 notes.md       │     / 文本文件编辑 / 全页终端)                            │
│ 📄 poc.py         │                                                          │
│                   ├──────────────────────────────────────────────────────────┤
│                   │ >_ Terminal (cwd: ~/my-audit)                     [×]   │
│ ───────────────── │ $ curl -x http://127.0.0.1:8080 -k https://example.com  │
│ ▾ Proxy           │                                                          │
│   ● 127.0.0.1:8080│                                                          │
│   Intercept  [OFF]│                                                          │
├───────────────────┴──────────────────────────────────────────────────────────┤
│ ● Proxy 127.0.0.1:8080  │  Intercept: OFF          [CA 证书] [42 条] [☀] [>_] │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 7.1 左侧可折叠侧栏（默认宽 240px，可拖拽缩放，`mod-b` 折叠）
- **顶部工具条**：左端为侧栏收起按钮；右端为紧凑模式切换图标：
  1. **文件树模式（默认）**：展示当前工作区文件夹树（`ui.tree`）。点击 `.http` 文件以 Repeater Tab 打开；点击其他常规文本文件（`.py`/`.json`/`.md`/`.txt`/`.sh` 等）以普通文本 Tab 打开。
  2. **功能模块模式**：直接列出核心功能入口（`Proxy`、`History`、所有已保存的 `Repeater` 列表、以及快速 CA 证书导出与代理设置入口），点击即聚焦或打开对应右侧 Tab。
- **项目选择器行**：彩色缩写徽章（如 `FS`）+ 当前文件夹名下拉按钮（切换最近项目 / `打开文件夹...`）+ `+`（新建 Repeater `.http` 请求）+ `···`（刷新文件树 / 导出 CA 证书 / 在系统文件管理器打开）。
- **底部可折叠区**（对应 Winc 的 `> 大纲`）：`Proxy` 实时摘要卡，显示监听地址、运行指示点，以及快捷启停按钮和 `Intercept` 开关。

### 7.2 右侧统一 Tab 栏与底部终端抽屉
- **Tab 栏**：
  - `History` 与 `Proxy` 为单例 Tab（已打开时点击直接激活；`Proxy` 标签在存在待拦截请求时显示角标计数如 `Proxy •2`）。
  - `Repeater`（`.http` 文件）、`File`（普通文本文件）和 `Terminal` 均支持多标签并存，修改未保存时显示圆点标记 `•`，支持关闭按钮与 `mod-w` 关闭。
  - `+` 按钮弹出轻量菜单：新建 Repeater 请求 / 新建终端 Tab / 打开 History / 打开 Proxy。
  - 最右端图标（`⬓`）与快捷键 `` mod-` `` 切换**底部终端抽屉**（使用 `ui.resizable` 垂直分栏，方便在看 History 或改 Repeater 时下方直接跑 `curl`）。

### 7.3 四大核心视图交互规格

#### A. Proxy 视图
- **顶栏**：监听地址输入（`host:port`，默认 `127.0.0.1:8080`）、`启动/停止代理` 按钮、醒目的 **`Intercept ON/OFF`** 开关、`Auto Content-Length` 开关（默认开启，与 Repeater 一致）、待处理队列计数（`队列: N`）、`Forward`、`Drop`、`Forward All` 按钮、`导出 CA 证书` 按钮。
- **拦截态主体**：展示当前队首被拦截请求的**只读目标栏**（`https://host:port`；Phase 1 不在拦截态支持中途改路由目标，需要换目标发包时点击 `发送到 Repeater`）*（架构师决策）* 与原始请求编辑区（UTF-8 且 `≤ 512 KiB` 时为单一 `textarea().mono()`；二进制或超大 Body 时按第 6.2 节自动切换为“可编辑请求头 + 不可变 Body 预览”）。点击 `Forward` 发送请求并推进下一条；点击 `Drop` 直接中止该连接并推进下一条；关闭 `Intercept` 时自动放行队列中所有待处理请求。
- **空闲态主体**：展示清晰的状态与快速配置提示（含一键复制的 `HTTPS_PROXY` 环境变量命令与当前 CA 证书路径）。

#### B. History 视图
- **过滤栏**：搜索框（匹配 Host/Path/Method/状态码，以及可选搜索报文内容）、Method 下拉筛选、状态码分段筛选（全部 / `2xx` / `3xx` / `4xx` / `5xx`）、隐藏常见静态资源开关（`.css`/`.js`/图片/字体）、`清空历史`（带二次确认弹窗）。
- **上半区（列表）**：虚拟化 `ui.table`，列为 `#`、`Host`、`Method`、`Path`、`Status`、`Length`、`MIME`、`Time (ms)`（等宽数字对齐，状态码彩色标签）。支持点击选中、右键菜单（`发送到 Repeater`、`复制为 curl`、`复制 URL`、`删除`）。
- **下半区（报文检视，可拖拽调高）**：左右双栏并排展示选中条目的 **Request** 与 **Response**，各带 `Raw` / `Pretty`（格式化 JSON 与可读头部）切换、`复制` 按钮与大小/耗时摘要。二进制或超大（> 512 KiB）报文显示安全摘要提示与截断预览，避免卡顿文本控件。

#### C. Repeater 视图
- **顶栏**：目标 `Scheme (https/http)`、`Host`、`Port` 输入、`发送` / `取消` 按钮（`mod-enter`）、`保存`（`mod-s`）、`Auto Content-Length` 开关（默认开启）、会话内重放历史翻页（`< 2 / 5 >`）、响应状态胶囊（状态码、耗时 ms、字节数）。
- **主体（左右可调分栏）**：
  - 左侧：原始 HTTP 请求 `textarea().mono()`，可任意编辑。
  - 右侧：响应查看区，支持 `Raw` / `Pretty` / `Headers` 三种视图切换；若发生网络/TLS 错误，以清晰内联错误卡片展示原因。

#### D. Terminal 视图（Tab 与底部抽屉共用组件）
- 基于 `ui.canvas` 绘制等宽字符网格：支持 ANSI 16/256/RGB 前背景色、粗体/反显、光标绘制、鼠标滚轮滚动历史缓冲。
- 聚焦后直接捕获键盘事件，将字符、回车、退格、方向键、`Tab`、`Ctrl+C`、`Ctrl+D`、`Ctrl+L` 等转义为标准字节序列写入 PTY；窗口或抽屉尺寸变化时同步调用 PTY `resize(rows, cols)`。
- 支持右键或快捷键复制选中/整屏文本与粘贴剪贴板内容到 PTY。

### 7.4 底部状态栏
- **左侧**：当前代理状态（可点击直接跳转到 Proxy Tab 或启停）、当前拦截模式徽章。
- **右侧**：CA 证书快捷导出、当前项目 History 总数、浅色/深色主题切换（默认 Winc 浅色）、底部终端抽屉开关（`>_`）。

---

## 8. 关键底层机制设计

### 8.1 共享原始 HTTP/1.1 线缆编解码器与 MITM 代理引擎（`floatsuite-core` + `floatsuite-proxy`）
为严格兑现反目标“不篡改原始 HTTP 报文（保留 Header 大小写、顺序与自定义字段）”，Proxy 与 Repeater **不经过会规范化/重排 Header 的高层 `hyper::HeaderMap`**，而是共享 `floatsuite-core` 中的轻量原始 HTTP/1.1 线缆编解码器（基于 `TcpStream` / `tokio-rustls` + `httparse` 解析路由与分帧边界，同时原样保存原始字节流）：

1. **完整 HTTP/1.1 线缆分帧边界**：正确处理 `Content-Length`、`Transfer-Encoding: chunked`、`HEAD` / `204` / `304` 无 Body 响应、`100-continue`、keep-alive 复用以及 `101 Switching Protocols`（检测到 `101` 升级响应后自动切入双向原始 TCP 透传，避免破坏 WebSocket/升级连接）。
2. **明文 HTTP 代理**：解析代理请求行（支持绝对 URI `http://host/path` 与 `Host` 头），剥离仅代理层使用的 hop-by-hop 语法后规范为源站路径，经可选 Intercept 拦截后建立上游 TCP 连接转发。
3. **HTTPS `CONNECT` 隧道与 MITM**：
   - 收到 `CONNECT host:port HTTP/1.1` 后回复 `200 Connection Established`。
   - 从内存 LRU 缓存（容量 256）查找或使用 `rcgen` 以本地 Root CA 动态签发包含 `SAN = DNS(host)`（或 IP）的叶证书。
   - 使用 `tokio-rustls` 服务端 Acceptor 完成与客户端的 TLS 握手（ALPN 仅通告 `http/1.1`）。
   - 在解密后的流上循环处理 HTTP/1.1 请求（支持 keep-alive），每个请求独立经过可选 Intercept 队列（`oneshot::channel<InterceptDecision>`），随后通过 `tokio-rustls` 客户端连接上游并转发响应。
   - **上游证书校验策略**：面向本地/内网调试与测试环境，**默认允许自签或过期上游 TLS 证书**（并在设置中提供“严格校验上游证书”开关）。*（架构师决策）*
   - **非 HTTPS 原始 TCP 回退**：若 `CONNECT` 后首字节不是 TLS ClientHello（`0x16`），直接回退为透明 TCP 透传，不强制报错断开。*（架构师决策）*
4. **拦截队列与编辑语义**：
   - 每个被拦截的请求分配递增 `intercept_id`，通过 `oneshot` 挂起当前连接协程；并发到达的多个请求按 FIFO 排队，不互相阻塞其他已放行连接。
   - **超大请求自动旁路**：若流入请求体超过 `10 MiB` 捕获上限，自动旁路 Intercept 直接流式转发（并在 History 中记录截断元信息），避免大文件上传触发 OOM。*（架构师决策）*
   - **`Transfer-Encoding: chunked` 编辑策略**：若用户未修改拦截报文直接点 `Forward`，按原样字节发出；若用户编辑了 chunked 请求，展示与编辑阶段使用解块后的明文 Body，在开启 `Auto Content-Length` 时自动移除 `Transfer-Encoding: chunked` 并补写精确 `Content-Length` 后转发。*（架构师决策）*
   - 代理停止或连接被客户端提前断开时自动清理对应队列项。

### 8.2 Repeater 原始报文发送引擎（`floatsuite-core`）
- 复用 8.1 节的共享原始 HTTP/1.1 线缆编解码器，直接通过 `tokio::net::TcpStream` + 可选 `tokio-rustls` 发起请求：
  - 将请求头段换行规范为 `\r\n`，若开启 `Auto Content-Length` 且存在非空 Body（或已有 `Content-Length` 头），自动更新其值为当前 Body 精确字节长度；否则完全按用户原始字节发出。
  - 完整解析响应状态行、响应头与响应体（正确处理 `Content-Length`、`Transfer-Encoding: chunked` 与连接关闭结束）。
  - 保存原始响应字节用于 `Raw` 展示，同时对 `gzip` / `deflate` / `brotli` 自动解压供 `Pretty` 视图显示（解压失败则安全回退显示原始文本）。
  - 默认单次请求超时 30 秒，且支持通过取消令牌随时中止正在进行的请求。

### 8.3 剪贴板与跨平台说明
- 在 Windows/macOS 直接复用 `cpui` 内置剪贴板；在 Linux 上通过统一 `Clipboard` 适配层封装，优先支持 Wayland（`arboard` + `wayland-data-control`）并降级回退，规避调研文档中已确认的 Linux Wayland 剪贴板短板。

---

## 9. 测试与验收策略

1. **`floatsuite-core` 单元测试与集成测试**：
   - `.http` 文件解析与序列化往返测试（含注释元数据、保留 Header 大小写与顺序、二进制/UTF-8 Body）。
   - SQLite History 插入、分页列表、多条件过滤、按需加载 Body、超大 Body 截断与清空测试。
   - 原始 HTTP/1.1 发送器对本地 Mock Server（普通响应、chunked、gzip、超时与取消）端到端测试。
2. **`floatsuite-proxy` 端到端集成测试**：
   - 启动本地 HTTP 与自签 TLS Mock Server + FloatSuite Proxy，验证明文 HTTP 抓包、HTTPS MITM（信任动态生成 CA）、Intercept 拦截后修改请求并 Forward、Intercept Drop 行为，以及事件正确写入 History。
3. **`floatsuite-terminal` 测试**：
   - 启动真实子进程 Shell 执行简单命令（如 `echo`），验证 `vt100` 网格状态更新、ANSI 颜色属性与会话干净退出。
4. **`floatsuite-app` 无头 UI 测试（`cpui-test::Harness`）**：
   - 打开工作区后左侧文件树加载 `.http` 文件并点击打开 Repeater Tab；
   - 注入模拟 History 条目，验证过滤筛选、选中查看报文与 `发送到 Repeater` 创建新文件并切 Tab；
   - 验证 Proxy 拦截队列收到模拟请求后点击 `Forward` / `Drop` 的状态流转；
   - 验证侧栏折叠、底部终端抽屉开关与 Tab 关闭快捷键。

---

## 10. 架构师已做默认决策汇总（供评审确认）

以下未在对话中逐一细问的细节已按务实原则定案，如有异议可直接调整：
1. **Proxy 与 Repeater 共享原始 HTTP/1.1 线缆编解码器**（不用会重排/小写化 Header 的高层 `hyper::HeaderMap`），严格保证抓包、拦截改包与重放的字节级保真，同时支持 `101` 升级连接透传。
2. **本地 Root CA 全局共享**（存放在用户配置目录 `floatsuite/ca/`），避免每开一个新项目文件夹都要重新往浏览器导入证书。
3. **上游 TLS 校验默认宽松**（允许目标站点自签/测试证书，设置中可切严格校验），适配本地开发与内网测试场景。
4. **二进制与超大报文安全处理**：`.http` 文件遇到非 UTF-8 Body 时用 `# @body-encoding base64` 无损保存；UI 对二进制或 `> 512 KiB` 的请求自动切为“可编辑请求头 + 不可变 Body 预览”防止破坏载荷；超过 `10 MiB` 的请求自动旁路 Intercept 直接流式转发。
5. **History 报文内容搜索支持压缩响应**：入库时对 `≤ 2 MiB` 的文本类响应自动解压建立可搜索文本列，搜索在后台线程异步可取消执行，避免漏搜 gzip/br 接口内容。
6. **Proxy 拦截态支持 `Auto Content-Length`（默认开启）且目标栏只读**：chunked 请求未修改原样放行、修改后自动转精确 `Content-Length`；Phase 1 拦截态目标栏只读（需要改目标 host/port 时发送到 Repeater）。
7. **启动自动恢复上次工作区**（目录存在则直接进入，否则显示欢迎页选文件夹）；非 TLS 的 `CONNECT` 隧道自动透明透传。

---

## 11. 留给实施计划（Builder）自主决定的部分

- 具体色值（基于 `cpui::Theme::light()` / `Theme::dark()` 搭配 Slate 中性灰与低饱和强调色贴近 Winc 截图）、间距微调与 `IconName` 选型。
- SQLite 表结构具体索引设计、连接复用方式及写入批量策略。
- 除核心快捷键（`mod-b` 侧栏、`mod-s` 保存、`mod-w` 关 Tab、`mod-enter` 发送、`` mod-` `` 底部终端）外的其余次要快捷键。
- 各依赖 crate 的具体兼容次版本号与 feature 精简（满足 Rust 2024、MSRV 1.89 与静态/低体积原则）。
