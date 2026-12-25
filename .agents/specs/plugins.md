# QuickJS-NG 插件系统规范

实现位于 [floatsuite-plugin](../../crates/floatsuite-plugin/src/lib.rs) 与 [plugins.rs](../../crates/floatsuite-app/src/views/plugins.rs)。设计目标：**零外部运行时依赖、单文件 `.js`（ESM）分发、原生 Rust 性能与沙箱安全**。

## 发现、优先级与生命周期

- 插件目录：全局用户插件目录与 `<workspace>/.floatsuite/plugins/*.js`；同 `manifest.id` 时工作区插件覆盖全局插件。
- 禁用状态持久化在 `<workspace>/.floatsuite/config/plugins.toml` 的 `disabled` 数组。
- 单个插件语法或运行报错只将该插件标记为 `PluginStatus::Error`，不影响其余有效插件加载与执行；在编辑器内保存 `.js` 插件或点击“重新加载”立即热重载；左侧 AI 助手模式内置插件契约 System Prompt，可将 AI 生成的 ` ```js ` 代码块（首行 `// plugin: name.js`）一键保存到 `.floatsuite/plugins/` 并热重载。

## 插件契约

每个 `.js` 插件需导出 `manifest` 与一个或多个钩子函数：

- `export const manifest`：`id`、`name`、`priority`（默认 `DEFAULT_PRIORITY`）、`scopes`（通配 Host / 端口 / 路径 / 方法 / Content-Type / `maxBodyBytes`）、`actions`（声明挂入 `history` / `repeater` / `file` 右键或工具栏的动作）。
- `export function onRequest(req)`：流经 Proxy 的请求钩子，先经 Rust 侧 `ScopeMatcher` 预过滤，未命中不进入 JS；请求体采用懒加载 getter，未读取时零拷贝/零解码；可返回 Header 增量 patch、完整改写或 `drop`。
- `export function onResponse(req, res)`：流经 Proxy 的响应钩子，可改写响应并附加 History `tags` / `note`；超过 `maxBodyBytes` 且未命中 scope 的大响应自动跳过。
- `export function onAction(actionId, ctx)`：在 History / Repeater / 文件右键触发，返回 `ActionEffects`（`openRepeater`、`replaceRepeater`、`saveFile`、`notify` 等）。

## 原生加速 API 与沙箱约束

- QuickJS 全局注入 `globalThis.fs`（[host_api.rs](../../crates/floatsuite-plugin/src/host_api.rs)）：`fs.crypto`（MD5/SHA1/SHA256/SHA512/HMAC/AES-CBC/AES-GCM/ECB/randomBytes）、`fs.encoding`（Base64/URL-safe Base64/Hex/UTF-8）、`fs.compress`（gzip，解压上限 `32 MiB` 防炸弹）、`fs.log`。
- 执行超时（如死循环）由 worker 池熔断并自动重建 worker，不拖挂代理或 UI。
- `saveFile` 由 [workspace.rs](../../crates/floatsuite-core/src/workspace.rs) `save_plugin_file` 严格限制在工作区根目录内，拒绝绝对路径、`..`、`.floatsuite` 及指向外部的符号链接。
