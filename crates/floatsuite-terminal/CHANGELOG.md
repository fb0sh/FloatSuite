# Changelog

<!-- semifold:release version=0.2.2 -->
## v0.2.2

### Bug Fixes

- **R7 全栈逻辑与安全边界加固**：修复自更新 tar 硬链接落地、`206` 断点续传边界、分块传输/提前 EOF 校验及 URL/代理消毒；修复 `scope.toml` 可视化分段选项反序；修复 Proxy `onWsMessage` 缺失 `query`、WS 拦截丢失插件改写标记、RFC 6455 分片校验与 `Content-Length` SSE 逐块刷写；修复插件归档 PAX 边界 panic、符号链接解压逃逸、`onTick` 下溢及 `Buffer`/`node:path` 边界问题；修复工作台插件生命周期重复派发、更新重启未立即唤醒退出与多模态弹窗窄屏裁切/Esc 关闭。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.1 -->
## v0.2.1

### New Features

- **插件 SDK 全面增强（加解密、归档、对话框、Diff、Node 垫片、WS/SSE 与生命周期钩子）**：新增原生 RSA（PKCS#1/OAEP/验签）、国密 SM2/SM3/SM4、DES/3DES 与 TOTP/HOTP；新增防 Zip-Slip 归档 API `floatsuite.archive.*`、跨平台原生文件选择对话框 `floatsuite.dialog.*` 与工作台 Diff 弹窗 `floatsuite.diff.open`；内置全局 `globalThis.Buffer` 及 `node:buffer` / `node:path` / `node:url` 纯 JS 虚拟模块；完整打通 WebSocket & SSE 插件能力（代理 `onWsMessage` 钩子、`floatsuite.ws.connect`、`floatsuite.http.stream`、`floatsuite.history.{wsList, wsGet}` 与 `floatsuite.repeater.openWs`）以及 `onWorkspaceOpen` / `onProxyState` / `onTick` 生命周期钩子，并更新内置 AI 助手默认多语言系统提示词。
<!-- semifold:release:end -->

<!-- semifold:release version=0.2.0 -->
## v0.2.0
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0 -->
## v0.1.0

### Performance Improvements

- 消除终端热路径冗余内存分配，提升高吞吐输出场景下的渲染稳定性。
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
