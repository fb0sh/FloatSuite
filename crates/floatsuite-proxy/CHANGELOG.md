# Changelog

<!-- semifold:release version=0.2.6 -->
## v0.2.6

### Dependencies

- Update floatsuite-core to 0.2.6.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.5 -->
## v0.2.5

### Dependencies

- Update floatsuite-core to 0.2.5.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.4 -->
## v0.2.4

### Bug Fixes

- **自更新默认后台自动下载并提醒重启 & 系统代理兜底**：将更新策略默认值切换为「自动下载并提醒重启（download）」，发现新版本后自动在后台完成断点续传下载与 SHA-256 校验并在底部状态栏提示重启；修复初次检查未拉到 SHA256SUMS.txt 时误跳浏览器页面的问题（改为下载阶段按需重拉官方校验清单并明示错误）；未配置独立更新代理时自动兜底识别环境变量代理与 Windows 系统代理。

### Dependencies

- Update floatsuite-core to 0.2.4.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.3 -->
## v0.2.3

### Performance Improvements

- **R8 全栈性能与流畅度优化**：UI 层消除终端滚轮惯性重复步进与无上限重绘、词法分析器 O(1) 分发及各视图零分配缓存渲染（1 MiB 编辑器 0.67 ms/frame）；事件管线引入无锁 SeqCst 唤醒合并、16ms 定时器去重、突发事件批合并与增量 O(delta) AI Token 缓存；底层引擎实现 SQLite 32 MiB 缓存/联合索引/零拷贝摘录（5 万条入库提速 3.65x、FTS5 与筛选提速 2x-2.9x、PluginStorage 达 609k rec/s）、Proxy 向量化零拷贝写出与借用连接池、QuickJS 持久化钩子句柄与直转对象、终端 64 KiB 读缓冲与小缓冲写合并。

### Dependencies

- Update floatsuite-core to 0.2.3.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.2 -->
## v0.2.2

### Bug Fixes

- **R7 全栈逻辑与安全边界加固**：修复自更新 tar 硬链接落地、`206` 断点续传边界、分块传输/提前 EOF 校验及 URL/代理消毒；修复 `scope.toml` 可视化分段选项反序；修复 Proxy `onWsMessage` 缺失 `query`、WS 拦截丢失插件改写标记、RFC 6455 分片校验与 `Content-Length` SSE 逐块刷写；修复插件归档 PAX 边界 panic、符号链接解压逃逸、`onTick` 下溢及 `Buffer`/`node:path` 边界问题；修复工作台插件生命周期重复派发、更新重启未立即唤醒退出与多模态弹窗窄屏裁切/Esc 关闭。

### Performance Improvements

- **R7 全栈热点性能优化**：UI 视图层全面引入借用快照与零分配显示辅助（消除设置页/弹窗/History/Repeater/Proxy/AI 侧栏每帧冗余克隆与格式化，扁平化单次分配 Diff DP 矩阵）；Proxy 与插件热路径实现 WS 帧零双倍解压与 CoW 懒解码、`ScopeMatcher` 快速短路；核心下载器升级 64 KiB 缓冲与 LUT SHA-256，优化 SQLite 检索、站点匹配与 Fuzzer 内存分配。

### Dependencies

- Update floatsuite-core to 0.2.2.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.1 -->
## v0.2.1

### New Features

- **插件 SDK 全面增强（加解密、归档、对话框、Diff、Node 垫片、WS/SSE 与生命周期钩子）**：新增原生 RSA（PKCS#1/OAEP/验签）、国密 SM2/SM3/SM4、DES/3DES 与 TOTP/HOTP；新增防 Zip-Slip 归档 API `floatsuite.archive.*`、跨平台原生文件选择对话框 `floatsuite.dialog.*` 与工作台 Diff 弹窗 `floatsuite.diff.open`；内置全局 `globalThis.Buffer` 及 `node:buffer` / `node:path` / `node:url` 纯 JS 虚拟模块；完整打通 WebSocket & SSE 插件能力（代理 `onWsMessage` 钩子、`floatsuite.ws.connect`、`floatsuite.http.stream`、`floatsuite.history.{wsList, wsGet}` 与 `floatsuite.repeater.openWs`）以及 `onWorkspaceOpen` / `onProxyState` / `onTick` 生命周期钩子，并更新内置 AI 助手默认多语言系统提示词。

### Dependencies

- Update floatsuite-core to 0.2.1.
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.0 -->
## v0.2.0

### Bug Fixes

- R6 代理层 SSE/WebSocket 协议健壮性加固与高吞吐流式转发优化，完善 MITM 端到端集成测试。

### New Features

- 代理引擎原生支持 SSE 流式透传实时事件采集与 Burp 风格 WebSocket MITM 双向帧级拦截（放行 / 修改 / 丢弃 / 注入）与连接生命周期追踪。

### Dependencies

- Update floatsuite-core to 0.2.0.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0 -->
## v0.1.0

### Performance Improvements

- 新增上游 HTTP/HTTPS Keep-Alive 连接池、零拷贝 Browser Tunnel 转发与流式请求/响应头 Match & Replace，降低代理转发延迟与内存分配。

### Dependencies

- Update floatsuite-core to 0.1.0.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.2 -->
## v0.1.0-beta.2

### Dependencies

- Update floatsuite-core to 0.1.0-beta.2.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.1 -->
## v0.1.0-beta.1

### Dependencies

- Update floatsuite-core to 0.1.0-beta.1.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.0 -->
## v0.1.0-beta.0

### Dependencies

- Update floatsuite-core to 0.1.0-beta.0.
<!-- semifold:release:end -->
