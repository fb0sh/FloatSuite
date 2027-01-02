# Changelog

<!-- semifold:release version=0.2.6 -->
## v0.2.6
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.5 -->
## v0.2.5

### Bug Fixes

- **AI 设置页模型识别、参数自动填充与浏览器控制台对齐修复**：修复保存/拉取模型时误重置 `browser_console` 状态与折叠 AI 侧栏跳过识别的 Bug；增强 `models.dev` 日期/预览后缀剥离并内置主流离线模型兜底库；重设计 AI 设置识别卡片（草稿态实时识别、来源徽章、一键「自动填入下方参数」/「恢复自动 (0)」并即时刷新表单）；修复 `console.browser` 内联 `›` 提示符垂直对齐。

### New Features

- **零窗口插件测试 CLI 与 Agent 三层自动发现**：主程序内置 `floatsuite plugin check|run|screenshot` 零窗口子命令（隔离 QuickJS-NG 沙箱运行外部测试 JS、内置 `floatsuite:plugin` 与 `assert.*`、纯 CPU 无头渲染真实插件 UI PNG 截图），`check_plugin` 新增 `test_script` 参数；内置 `run_shell`、PTY 终端与 Agent System Prompt 自动注入 `FLOATSUITE_BIN`，桌面启动原子写入 `~/.floatsuite/runtime.json` 供外部 Agent 自动定位。

    **Pi 对齐上下文自动压缩与工具步动画 & /btw 弹窗临时提问**：重构前置与循环内自动压缩引擎（`min(auto_compact_percent, contextWindow - 16384)`、倒推保留 `20k` tokens 尾部、读写文件追踪与 6 节迭代摘要、持久化前后 Token 统计）；移除突兀可关闭横幅，改为对话流内静音灰色工具步动画与 `compact_context` 轨迹记录；新增 `/btw` 弹窗临时提问（主 Agent 流式生成期间亦可随时提问，不写入 `.chat` 历史、不调用工具）。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.4 -->
## v0.2.4

### Bug Fixes

- **自更新默认后台自动下载并提醒重启 & 系统代理兜底**：将更新策略默认值切换为「自动下载并提醒重启（download）」，发现新版本后自动在后台完成断点续传下载与 SHA-256 校验并在底部状态栏提示重启；修复初次检查未拉到 SHA256SUMS.txt 时误跳浏览器页面的问题（改为下载阶段按需重拉官方校验清单并明示错误）；未配置独立更新代理时自动兜底识别环境变量代理与 Windows 系统代理。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.3 -->
## v0.2.3

### New Features

- **关于与更新页升级 & GPL-3.0 + Commercial 双协议**：在「关于与更新」设置页新增常驻手动检查更新/重新检查、GPL-3.0-only + Commercial 商业授权说明与快捷入口，以及内存缓存的本地 HTTPS Root CA 证书主体/路径/SHA-256 指纹与一键复制/导出（零 UI 线程磁盘 IO）；仓库正式采用 GPL-3.0-only + Commercial License 双协议并同步中英文 README。

### Performance Improvements

- **R8 全栈性能与流畅度优化**：UI 层消除终端滚轮惯性重复步进与无上限重绘、词法分析器 O(1) 分发及各视图零分配缓存渲染（1 MiB 编辑器 0.67 ms/frame）；事件管线引入无锁 SeqCst 唤醒合并、16ms 定时器去重、突发事件批合并与增量 O(delta) AI Token 缓存；底层引擎实现 SQLite 32 MiB 缓存/联合索引/零拷贝摘录（5 万条入库提速 3.65x、FTS5 与筛选提速 2x-2.9x、PluginStorage 达 609k rec/s）、Proxy 向量化零拷贝写出与借用连接池、QuickJS 持久化钩子句柄与直转对象、终端 64 KiB 读缓冲与小缓冲写合并。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.2 -->
## v0.2.2

### Bug Fixes

- **R7 全栈逻辑与安全边界加固**：修复自更新 tar 硬链接落地、`206` 断点续传边界、分块传输/提前 EOF 校验及 URL/代理消毒；修复 `scope.toml` 可视化分段选项反序；修复 Proxy `onWsMessage` 缺失 `query`、WS 拦截丢失插件改写标记、RFC 6455 分片校验与 `Content-Length` SSE 逐块刷写；修复插件归档 PAX 边界 panic、符号链接解压逃逸、`onTick` 下溢及 `Buffer`/`node:path` 边界问题；修复工作台插件生命周期重复派发、更新重启未立即唤醒退出与多模态弹窗窄屏裁切/Esc 关闭。

### New Features

- **Winc 风格界面 + Magpie 风格跨平台自更新机制**：接入 GitHub Releases 自动检查（启动 5 秒后首次静默检查，支持 `30m`/`1h`/`6h`/`24h` 周期与 `stable`/`prerelease` 通道，匿名 API 限流自动跟随 302 重定向兜底）；支持 `Range` 断点续传、45s 空闲停滞重试、可选 HTTPS 下载镜像与独立更新代理，并始终严格核对官方 `SHA256SUMS.txt`；实现 Linux / macOS（`.app` 原子互换退避与 `open -n` 退避重启）/ Windows 三端原地原子替换，开发构建或只读目录安全降级为打开下载页；新增 `~/.floatsuite/config/updates.toml`（默认 `notify` 仅提醒）、底部状态栏轻量更新按钮与「关于与更新」设置页。

### Performance Improvements

- **R7 全栈热点性能优化**：UI 视图层全面引入借用快照与零分配显示辅助（消除设置页/弹窗/History/Repeater/Proxy/AI 侧栏每帧冗余克隆与格式化，扁平化单次分配 Diff DP 矩阵）；Proxy 与插件热路径实现 WS 帧零双倍解压与 CoW 懒解码、`ScopeMatcher` 快速短路；核心下载器升级 64 KiB 缓冲与 LUT SHA-256，优化 SQLite 检索、站点匹配与 Fuzzer 内存分配。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.1 -->
## v0.2.1

### New Features

- **本机命令管控与跨工作区插件家目录**：正式规范化 `floatsuite.exec` / `floatsuite.shell`（新增设置项 `runtime.allow_exec`、热路径禁调守卫、`exec.isAllowed()` / `exec.which()`、`check_plugin` 的 `test_exec` 模拟桩及插件商店红色「本机命令 · 慎用」徽章）；新增跨工作区持久化插件家目录 `floatsuite.home.*`（`~/.floatsuite/plugin-home/<id>/`，支持文件/JSON/JSONL/SQLite 并在插件详情页提供「打开家目录」一键定位）。
- **插件 SDK 全面增强（加解密、归档、对话框、Diff、Node 垫片、WS/SSE 与生命周期钩子）**：新增原生 RSA（PKCS#1/OAEP/验签）、国密 SM2/SM3/SM4、DES/3DES 与 TOTP/HOTP；新增防 Zip-Slip 归档 API `floatsuite.archive.*`、跨平台原生文件选择对话框 `floatsuite.dialog.*` 与工作台 Diff 弹窗 `floatsuite.diff.open`；内置全局 `globalThis.Buffer` 及 `node:buffer` / `node:path` / `node:url` 纯 JS 虚拟模块；完整打通 WebSocket & SSE 插件能力（代理 `onWsMessage` 钩子、`floatsuite.ws.connect`、`floatsuite.http.stream`、`floatsuite.history.{wsList, wsGet}` 与 `floatsuite.repeater.openWs`）以及 `onWorkspaceOpen` / `onProxyState` / `onTick` 生命周期钩子，并更新内置 AI 助手默认多语言系统提示词。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.0 -->
## v0.2.0

### New Features

- 新增原生 SSE 增量解析与 LLM Delta 聚合引擎（`sse`）、RFC 6455 WebSocket 编解码（`ws_wire`）、`.ws` 文件优先模型（`ws_file`）及带 FTS5 全文检索的 WebSocket 历史 SQLite 存储。

### Performance Improvements

- R6 核心引擎性能优化与协议加固：SWAR `u64` WebSocket 掩码、非掩码零拷贝直写、O(N) SSE 解析器与批量事务 WebSocket SQLite 写入器，同步修复分片与边界解析问题。
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0 -->
## v0.1.0

### Performance Improvements

- R5 核心引擎性能优化：拆分 `HistoryStore` 元数据与 FTS 全文检索索引，优化 `PluginStorage` SQLite 缓存（可达 596k rec/s）、Fuzzer、ChatStore、Site 站点树、SQLite 查看器与工作区扫描性能。
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.2 -->
## v0.1.0-beta.2
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.1 -->
## v0.1.0-beta.1
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.0 -->
## v0.1.0-beta.0
<!-- semifold:release:end -->
