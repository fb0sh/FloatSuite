# Changelog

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
