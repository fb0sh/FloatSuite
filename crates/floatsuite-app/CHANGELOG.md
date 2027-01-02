# Changelog

<!-- semifold:release version=0.2.6 -->
## v0.2.6

### New Features

- **AI 无限退避重试与实时报错倒计时**：远端/网关/流中途截断等错误（如 `the reply ended before it was complete`）改为按 `1s → 3s → 5s → 10s → 15s → 30s → 1m → 2m → 3m → 3m …` 无限重试直到恢复或点击「停止」；界面实时展示第 N 次重试倒计时、完整报错原因与「立即重试」按钮。

### Dependencies

- Update floatsuite-core to 0.2.6.
- Update floatsuite-plugin to 0.2.6.
- Update floatsuite-proxy to 0.2.6.
- Update floatsuite-terminal to 0.2.6.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.5 -->
## v0.2.5

### Bug Fixes

- **AI 设置页模型识别、参数自动填充与浏览器控制台对齐修复**：修复保存/拉取模型时误重置 `browser_console` 状态与折叠 AI 侧栏跳过识别的 Bug；增强 `models.dev` 日期/预览后缀剥离并内置主流离线模型兜底库；重设计 AI 设置识别卡片（草稿态实时识别、来源徽章、一键「自动填入下方参数」/「恢复自动 (0)」并即时刷新表单）；修复 `console.browser` 内联 `›` 提示符垂直对齐。

### New Features

- **零窗口插件测试 CLI 与 Agent 三层自动发现**：主程序内置 `floatsuite plugin check|run|screenshot` 零窗口子命令（隔离 QuickJS-NG 沙箱运行外部测试 JS、内置 `floatsuite:plugin` 与 `assert.*`、纯 CPU 无头渲染真实插件 UI PNG 截图），`check_plugin` 新增 `test_script` 参数；内置 `run_shell`、PTY 终端与 Agent System Prompt 自动注入 `FLOATSUITE_BIN`，桌面启动原子写入 `~/.floatsuite/runtime.json` 供外部 Agent 自动定位。

    **Pi 对齐上下文自动压缩与工具步动画 & /btw 弹窗临时提问**：重构前置与循环内自动压缩引擎（`min(auto_compact_percent, contextWindow - 16384)`、倒推保留 `20k` tokens 尾部、读写文件追踪与 6 节迭代摘要、持久化前后 Token 统计）；移除突兀可关闭横幅，改为对话流内静音灰色工具步动画与 `compact_context` 轨迹记录；新增 `/btw` 弹窗临时提问（主 Agent 流式生成期间亦可随时提问，不写入 `.chat` 历史、不调用工具）。


### Dependencies

- Update floatsuite-core to 0.2.5.
- Update floatsuite-plugin to 0.2.5.
- Update floatsuite-proxy to 0.2.5.
- Update floatsuite-terminal to 0.2.5.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.4 -->
## v0.2.4

### Bug Fixes

- **自更新默认后台自动下载并提醒重启 & 系统代理兜底**：将更新策略默认值切换为「自动下载并提醒重启（download）」，发现新版本后自动在后台完成断点续传下载与 SHA-256 校验并在底部状态栏提示重启；修复初次检查未拉到 SHA256SUMS.txt 时误跳浏览器页面的问题（改为下载阶段按需重拉官方校验清单并明示错误）；未配置独立更新代理时自动兜底识别环境变量代理与 Windows 系统代理。

### Dependencies

- Update floatsuite-core to 0.2.4.
- Update floatsuite-plugin to 0.2.4.
- Update floatsuite-proxy to 0.2.4.
- Update floatsuite-terminal to 0.2.4.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.3 -->
## v0.2.3

### New Features

- **关于与更新页升级 & GPL-3.0 + Commercial 双协议**：在「关于与更新」设置页新增常驻手动检查更新/重新检查、GPL-3.0-only + Commercial 商业授权说明与快捷入口，以及内存缓存的本地 HTTPS Root CA 证书主体/路径/SHA-256 指纹与一键复制/导出（零 UI 线程磁盘 IO）；仓库正式采用 GPL-3.0-only + Commercial License 双协议并同步中英文 README。

### Performance Improvements

- **R8 全栈性能与流畅度优化**：UI 层消除终端滚轮惯性重复步进与无上限重绘、词法分析器 O(1) 分发及各视图零分配缓存渲染（1 MiB 编辑器 0.67 ms/frame）；事件管线引入无锁 SeqCst 唤醒合并、16ms 定时器去重、突发事件批合并与增量 O(delta) AI Token 缓存；底层引擎实现 SQLite 32 MiB 缓存/联合索引/零拷贝摘录（5 万条入库提速 3.65x、FTS5 与筛选提速 2x-2.9x、PluginStorage 达 609k rec/s）、Proxy 向量化零拷贝写出与借用连接池、QuickJS 持久化钩子句柄与直转对象、终端 64 KiB 读缓冲与小缓冲写合并。

### Dependencies

- Update floatsuite-core to 0.2.3.
- Update floatsuite-plugin to 0.2.3.
- Update floatsuite-proxy to 0.2.3.
- Update floatsuite-terminal to 0.2.3.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.2 -->
## v0.2.2

### Bug Fixes

- **R7 全栈逻辑与安全边界加固**：修复自更新 tar 硬链接落地、`206` 断点续传边界、分块传输/提前 EOF 校验及 URL/代理消毒；修复 `scope.toml` 可视化分段选项反序；修复 Proxy `onWsMessage` 缺失 `query`、WS 拦截丢失插件改写标记、RFC 6455 分片校验与 `Content-Length` SSE 逐块刷写；修复插件归档 PAX 边界 panic、符号链接解压逃逸、`onTick` 下溢及 `Buffer`/`node:path` 边界问题；修复工作台插件生命周期重复派发、更新重启未立即唤醒退出与多模态弹窗窄屏裁切/Esc 关闭。

### New Features

- **Winc 风格界面 + Magpie 风格跨平台自更新机制**：接入 GitHub Releases 自动检查（启动 5 秒后首次静默检查，支持 `30m`/`1h`/`6h`/`24h` 周期与 `stable`/`prerelease` 通道，匿名 API 限流自动跟随 302 重定向兜底）；支持 `Range` 断点续传、45s 空闲停滞重试、可选 HTTPS 下载镜像与独立更新代理，并始终严格核对官方 `SHA256SUMS.txt`；实现 Linux / macOS（`.app` 原子互换退避与 `open -n` 退避重启）/ Windows 三端原地原子替换，开发构建或只读目录安全降级为打开下载页；新增 `~/.floatsuite/config/updates.toml`（默认 `notify` 仅提醒）、底部状态栏轻量更新按钮与「关于与更新」设置页。

### Performance Improvements

- **R7 全栈热点性能优化**：UI 视图层全面引入借用快照与零分配显示辅助（消除设置页/弹窗/History/Repeater/Proxy/AI 侧栏每帧冗余克隆与格式化，扁平化单次分配 Diff DP 矩阵）；Proxy 与插件热路径实现 WS 帧零双倍解压与 CoW 懒解码、`ScopeMatcher` 快速短路；核心下载器升级 64 KiB 缓冲与 LUT SHA-256，优化 SQLite 检索、站点匹配与 Fuzzer 内存分配。

### Dependencies

- Update floatsuite-core to 0.2.2.
- Update floatsuite-plugin to 0.2.2.
- Update floatsuite-proxy to 0.2.2.
- Update floatsuite-terminal to 0.2.2.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.1 -->
## v0.2.1

### New Features

- **本机命令管控与跨工作区插件家目录**：正式规范化 `floatsuite.exec` / `floatsuite.shell`（新增设置项 `runtime.allow_exec`、热路径禁调守卫、`exec.isAllowed()` / `exec.which()`、`check_plugin` 的 `test_exec` 模拟桩及插件商店红色「本机命令 · 慎用」徽章）；新增跨工作区持久化插件家目录 `floatsuite.home.*`（`~/.floatsuite/plugin-home/<id>/`，支持文件/JSON/JSONL/SQLite 并在插件详情页提供「打开家目录」一键定位）。
- **插件 SDK 全面增强（加解密、归档、对话框、Diff、Node 垫片、WS/SSE 与生命周期钩子）**：新增原生 RSA（PKCS#1/OAEP/验签）、国密 SM2/SM3/SM4、DES/3DES 与 TOTP/HOTP；新增防 Zip-Slip 归档 API `floatsuite.archive.*`、跨平台原生文件选择对话框 `floatsuite.dialog.*` 与工作台 Diff 弹窗 `floatsuite.diff.open`；内置全局 `globalThis.Buffer` 及 `node:buffer` / `node:path` / `node:url` 纯 JS 虚拟模块；完整打通 WebSocket & SSE 插件能力（代理 `onWsMessage` 钩子、`floatsuite.ws.connect`、`floatsuite.http.stream`、`floatsuite.history.{wsList, wsGet}` 与 `floatsuite.repeater.openWs`）以及 `onWorkspaceOpen` / `onProxyState` / `onTick` 生命周期钩子，并更新内置 AI 助手默认多语言系统提示词。

### Dependencies

- Update floatsuite-core to 0.2.1.
- Update floatsuite-plugin to 0.2.1.
- Update floatsuite-proxy to 0.2.1.
- Update floatsuite-terminal to 0.2.1.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.0 -->
## v0.2.0

### Bug Fixes

- **R6 协议健壮性与交互边界修复**：加固 WebSocket 分片/控制帧与 SSE 边界解析，后端接入可取消的 SQLite WebSocket 历史查询避免筛选阻塞，并修复表格列宽、焦点切换与流式状态同步问题。

### New Features

- **原生 SSE（Server-Sent Events）流式调试全链路支持**：Proxy、History 与 Repeater 原生识别 `text/event-stream` 长连接并实时逐事件流式渲染，内置事件时间线、结构化字段查看、JSON 格式化与 LLM Delta 聚合视图（兼容 OpenAI / Anthropic / Gemini 等流式接口）。
- **Burp 风格 WebSocket MITM 拦截、历史检索与 `.ws` Repeater**：完整支持 `ws://` 与 `wss://` 升级代理及双向帧级拦截（放行 / 实时修改 / 丢弃 / 主动注入）；`history.flow` 新增 WebSocket History 独立视图与 SQLite FTS5 全文检索；推出文件优先的 `.floatsuite/requests/*.ws` WebSocket Repeater，支持实时双向收发与历史帧一键回放。

### Performance Improvements

- **R6 全栈性能优化与 UI 体验打磨**：引入 SWAR `u64` WebSocket 帧掩码与非掩码零拷贝直写、O(N) 增量 SSE 解析器、批量事务 WebSocket SQLite 写入器，以及零分配 SSE/WS UI 渲染缓存，全面消除高频实时流下的每帧分配与卡顿。

### Dependencies

- Update floatsuite-core to 0.2.0.
- Update floatsuite-plugin to 0.2.0.
- Update floatsuite-proxy to 0.2.0.
- Update floatsuite-terminal to 0.2.0.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0 -->
## v0.1.0

### New Features

- **FloatSuite `v0.1.0` 首个稳定版本发布**：完整交付 Winc 风格轻量级跨平台 HTTP/HTTPS 抓包调试 IDE（Proxy · History · Repeater · Fuzzer · Site · Browser Console · Plugins · AI · Terminal），提供原生 Linux / macOS (Apple Silicon & Intel) / Windows 桌面打包与 A1 品牌图标。
- **去中心化插件生态与内置插件商店（Plugin Store）**：推出「一仓一插件（1-repo = 1-plugin）」Registry 机制、应用内 Plugin Store 一键浏览/安装/升级/卸载与 5 层 QuickJS-NG 插件校验器（Manifest 校验、源码静态检查、QuickJS 沙箱加载、UI 节点树校验与归档完整性校验）。
- **4 款内置旗舰插件全面成熟**：内置 `codec.plugin`、`framework-fingerprint.plugin`、`vuln-scan.plugin` 与 `js-backend-mapper.plugin`，全面支持 SDK v2.8 非模态抽屉、AI 研判复核与工作区报告导出。
- **无侵入 CDP Browser Console 与 Browser Tunnel**：支持独立 `:8081` 浏览器隧道与主代理 `:8080` `X-FloatSuite-Browser` 按需触发，零页面注入、零修改 CSP，内置 Winc JS 编辑器、同源标签页自动路由与 DevTools 可折叠 JSON 树。
- **跨平台 AI Agent `run_shell` 工具**：内置三档权限确认与进程树清理，全面兼容 Windows PowerShell / cmd / Git Bash 与 macOS / Linux Shell，并支持流式思维链与实时速率统计。

### Performance Improvements

- **R5 全栈性能优化**：
  - **代理与运行时**：新增上游 HTTP/HTTPS Keep-Alive 连接池、流式请求/响应头 Match & Replace、零拷贝 Browser Tunnel 与流式 tar/SHA-256 校验，消除插件、CA 与终端热路径冗余分配。
  - **核心存储与索引**：`HistoryStore` 拆分元数据与全文检索 FTS 索引，`PluginStorage` 接入 SQLite 缓存达到 596k rec/s 吞吐，并同步优化 Fuzzer、ChatStore、Site、SQLite 查看器与工作区扫描。
  - **UI 渲染与文件监听**：虚拟化 AI 对话流、Plugin Store 列表与 JSON 树，缓存视图过滤结果与 Site Scope 模型，消除每帧壳层/状态克隆，并引入作用域异步文件树监听。

### Bug Fixes

- 修复虚拟化 AI 对话列表行宽未锁定问题（通过 `Sizing::Percent(1.0)` 固定行宽）及界面头部图标一致性，恢复清爽的 Winc 工作区视觉风格。

### Dependencies

- Update floatsuite-core to 0.1.0.
- Update floatsuite-plugin to 0.1.0.
- Update floatsuite-proxy to 0.1.0.
- Update floatsuite-terminal to 0.1.0.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.2 -->
## v0.1.0-beta.2

### New Features

- 全新 FloatSuite A1 品牌图标与三平台桌面打包：接入 CPUI 窗口图标、欢迎页/工作区头部/更新日志图标、Windows 多尺寸 ICO 嵌入、macOS `.app` ICNS 打包与 Linux `.desktop` + hicolor 图标集成（PR #1）。
- 新增无侵入 CDP **Browser Console**（`console.browser`）与 **Browser Tunnel**（独立 `:8081` HTTP/HTTPS 隧道 + 主代理 `:8080` `X-FloatSuite-Browser` 按需头触发）：零页面注入、零改 CSP，支持 Fetch / XHR 切换、前置签名 JS 钩子、同源标签页自动路由、Winc JS 编辑器（高亮、选区运行、光标跟随补全与内联幽灵预览）及 DevTools 可折叠 JSON 树。
- 升级并扩展 4 款内置旗舰插件（`codec.plugin` v0.3.0、`framework-fingerprint.plugin` v0.5.0、`vuln-scan.plugin` v0.3.0、`js-backend-mapper.plugin` v0.5.0），全面接入 SDK v2.8 非模态抽屉、AI 研判/复核、工作区报告导出与分页，并通过 QuickJS 与 `cpui` 全量校验。
- 内置 AI Agent 新增跨平台 **`run_shell`** 命令执行工具（Windows UTF-8 PowerShell / cmd / Git Bash、macOS/Linux bash/zsh/sh，三档权限确认与进程树清理），并升级流式思维链滚动条、实时校准 `tok/s` 速率与上下文缓存命中率统计。
- 丰富底部状态栏：新增 Browser/Tunnel 状态胶囊、快捷编解码浮窗（Base64 / URL / Hex / JWT / HTML / Unicode）、快捷新建 Repeater、插件状态与活跃代理规则提示，并支持分层响应式防裁切。

### Bug Fixes & Performance

- 插件 SDK v2.8 全面稳定化：修复 `ui.drawer` 非模态贴边与动态 `belowTabs`、`ui.dialog` 宽弹窗与 85vh 自动滚动、`ui.grid` 列宽约束、表格 `maxHeight` 错位与选中优先级，拆分 `plugin_page.rs` 渲染器消除深层插件树栈溢出风险。
- 完成 R4 全仓 UI、逻辑与性能专项优化：CDP 发包直返快路径、`wildcard_match` 零分配快路径、Console 流虚拟化与缓存止漏、History 列表消除空帧拷贝、工作区切换自动停隧道与 AI 多帧 `usage` 去重校准。

### Dependencies

- Update floatsuite-core to 0.1.0-beta.2.
- Update floatsuite-plugin to 0.1.0-beta.2.
- Update floatsuite-proxy to 0.1.0-beta.2.
- Update floatsuite-terminal to 0.1.0-beta.2.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.1 -->
## v0.1.0-beta.1

### New Features

- 内置出厂全局插件（Codec 编解码 codec.plugin 与框架主动识别 framework-fingerprint.plugin），支持首启自动播种至 ~/.floatsuite/plugins/、防覆盖无感升级与「恢复出厂插件」一键恢复，并替换原有内置插件模板。

### Dependencies

- Update floatsuite-core to 0.1.0-beta.1.
- Update floatsuite-plugin to 0.1.0-beta.1.
- Update floatsuite-proxy to 0.1.0-beta.1.
- Update floatsuite-terminal to 0.1.0-beta.1.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.0 -->
## v0.1.0-beta.0

### New Features

- 首个 FloatSuite Beta 版本（v0.1.0-beta.0）：完整支持 Proxy 拦截与规则路由、History 流量检索与 Note、Request 重放与 Fuzzer 模糊测试、Site 站点树、QuickJS-NG 插件系统、AI 助手与浮动终端，并完成 Linux/macOS/Windows 三平台适配与 Release 构建体积优化。

### Dependencies

- Update floatsuite-core to 0.1.0-beta.0.
- Update floatsuite-plugin to 0.1.0-beta.0.
- Update floatsuite-proxy to 0.1.0-beta.0.
- Update floatsuite-terminal to 0.1.0-beta.0.
<!-- semifold:release:end -->
