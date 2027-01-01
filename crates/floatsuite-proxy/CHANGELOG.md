# Changelog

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
