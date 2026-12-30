# Changelog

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
