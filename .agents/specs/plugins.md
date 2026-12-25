# QuickJS-NG 插件系统规范

实现位于 [floatsuite-plugin](../../crates/floatsuite-plugin/src/lib.rs)、[plugins.rs](../../crates/floatsuite-app/src/views/plugins.rs) 与 [plugin_page.rs](../../crates/floatsuite-app/src/views/plugin_page.rs)。设计目标：**零外部运行时依赖、单文件 `.plugin` / `.js`（ESM）分发、声明式可视化页面、原生 Rust 性能与沙箱安全**。

## 发现、优先级与生命周期

- 插件目录与后缀：全局用户插件目录与 `<workspace>/.floatsuite/plugins/` 下扫描 `*.plugin` 与 `*.js`（推荐新插件使用 `.plugin`，内容为标准 JavaScript ESM，代码编辑器中按 JS 高亮显示）；同 `manifest.id` 时工作区插件覆盖全局插件，同目录内 `.plugin` 覆盖 `.js`。
- 禁用状态持久化在 `<workspace>/.floatsuite/config/plugins.toml` 的 `disabled` 数组；停用仅暂停代理流量钩子（`onRequest` / `onResponse`）与右键 `onAction`，不影响在插件 `.plugin` 标签页中渲染与调试 `render` / `onEvent`。
- 单个插件语法或运行报错只将该插件标记为 `PluginStatus::Error`，不影响其余有效插件加载与执行；在编辑器内保存插件或点击“重新加载”立即热重载；AI 助手内置插件契约与组件树 System Prompt，可将 AI 生成的代码块（首行 `// plugin: name.plugin`，兼容 `.js`）一键保存到 `.floatsuite/plugins/` 并热重载。

## 插件契约

每个 `.plugin` / `.js` 插件需导出 `manifest` 与一个或多个钩子函数：

- `export const manifest`：`id`、`name`、`priority`（默认 `DEFAULT_PRIORITY`）、`scopes`（通配 Host / 端口 / 路径 / 方法 / Content-Type / `maxBodyBytes`）、`actions`（声明多级右键菜单动作，支持 `history`/`history.request`/`history.response`/`proxy`/`proxy.request`/`repeater`/`repeater.response`/`file`/`folder`/`editor` 共 10 处目标，以及 `group` 多级子菜单、`placement` (`auto`/`plugin_root`/`top`，单插件顶层槽位上限 2)、按目标覆写对象、`order`/`danger`/`separatorBefore`/`requiresSelection`）。
- `export function onRequest(req)`：流经 Proxy 的请求钩子，先经 Rust 侧 `ScopeMatcher` 预过滤，未命中不进入 JS；请求体采用懒加载 getter，未读取时零拷贝/零解码；可返回 Header 增量 patch、完整改写或 `drop`。
- `export function onResponse(req, res)`：流经 Proxy 的响应钩子，可改写响应并附加 History `tags` / `note`；超过 `maxBodyBytes` 且未命中 scope 的大响应自动跳过。
- `export function onAction(actionId, ctx)`：在右键菜单或 Repeater 工具栏触发（由 [plugin_menu.rs](../../crates/floatsuite-app/src/views/plugin_menu.rs) 按位置自适应收纳：列表/文件树/编辑器默认收进 `插件 ▸`，报文调试区直接按插件分组），接收 `ctx = { target, request?, response?, file?, folder?, selection }`，返回 `ActionEffects`（`openRepeater`、`replaceRepeater`、`replaceProxy`、`saveFile`、`notify`、`copy` 等）。
- `export function render(ctx)`（可选）：返回声明式 Winc 页面对象 `{ title?, subtitle?, body: PluginUiNode[] }`（支持 `column`/`row`/`grid`/`card`/`divider`/`heading`/`text`/`badge`/`stat`/`alert`/`code`/`markdown`/`kv`/`table`/`empty`/`button`/`input`/`switch`/`select`/`segmented`），在工作线程池异步求值（200ms 超时、上限 1000 节点 / 12 层深度 / 单表 200 行）并由 [plugin_page.rs](../../crates/floatsuite-app/src/views/plugin_page.rs) 原生渲染；未导出 `render` 的插件在渲染模式展示内置概览页（指标、Scope、动作、实时日志）。
- `export function onEvent(eventId, payload, ctx)`（可选）：响应页面按钮、输入框提交、开关、下拉/分段切换或表格行动作，返回 `{ notify?, copy?, openRepeater?, saveFile?, setValues? }`（不支持 `replaceRepeater`），执行完毕在同一 worker 回合内立即重渲染 `render(ctx)`。

## 原生加速 API 与沙箱约束

- QuickJS 全局注入 `globalThis.fs`（[host_api.rs](../../crates/floatsuite-plugin/src/host_api.rs)，持久化实现见 [plugin_data.rs](../../crates/floatsuite-core/src/plugin_data.rs)）：
  - `fs.state`：当前工作区隔离的持久化键值存储（`get`/`set`/`delete`/`clear`/`keys`/`push`），自动写穿落盘至 `<workspace>/.floatsuite/data.db` 的 `plugin_kv` 表（按 `plugin_id` 严格命名空间隔离，单插件上限 `2 MiB`）；未打开工作区时自动降级为内存态，切换工作区自动切换数据库；变更即时通知打开中的 `.plugin` 页面刷新。
  - `fs.global`：跨工作区全局持久化键值存储（API 与 `fs.state` 一致，单插件上限 `2 MiB`），落盘至用户配置目录 `<config_dir>/global-data.db` 的 `plugin_kv` 表，启动时自动初始化。
  - `fs.records` / `fs.globalRecords`：结构化历史记录存储（`append`/`query`/`count`/`get`/`delete`/`clear`），落盘至对应 SQLite 数据库的 `plugin_records` 表（单条上限 `256 KiB`，单插件上限 `50,000` 条并按最旧记录自动裁剪，返回字段统一为 camelCase `{ id, createdAt, kind, host, path, title, summary, tags, data }`）；`fs.records` 强制要求打开工作区，未打开时抛出 `"fs.records requires an open workspace"`，写入/删除/清空均触发插件页面刷新。
  - `fs.db` / `fs.globalDb`：插件自定义 SQLite 业务表 API（`registerPluginTable`/`tableName`/`exec`/`query`/`queryOne`/`tables`/`dropTable`），通过 `rusqlite` 原生 `authorizer` 与 `progress_handler` 守卫：`registerPluginTable(name?, schemaOrColumns)` 自动按当前 `manifest.id` 拼接前缀 `plugin_<sanitized_plugin_id>[_<name>]`（例如 `manifest.id = "shiro-detect"` + `"hosts"` → `plugin_shiro_detect_hosts`，单参数省略名 → `plugin_shiro_detect`），在系统表 `plugin_tables` 中登记归属 `plugin_id`（每插件上限 32 张表），采用**读共享、写归属**模型（跨插件可 `SELECT` 自定义 `plugin_*` 表，仅归属插件可写/改/删/建索引），严格拒绝访问 `plugin_kv` / `plugin_records` / `plugin_tables` / `sqlite_*` 以及 `PRAGMA` / `ATTACH` / `TRIGGER` / `VIEW` / 多语句，单次查询上限 `2000` 行与 `500ms` 超时熔断；注册后的自定义表自动在侧栏 `.floatsuite/data.db` 只读 SQLite 预览器中可见。
  - `fs.crypto`（MD5/SHA1/SHA256/SHA512/HMAC/AES-CBC/AES-GCM/ECB/randomBytes）、`fs.encoding`（Base64/URL-safe Base64/Hex/UTF-8）、`fs.compress`（gzip，解压上限 `32 MiB` 防炸弹）、`fs.log`。
- 执行超时（如死循环）由 worker 池熔断并自动重建 worker，不拖挂代理或 UI。
- `saveFile` 由 [workspace.rs](../../crates/floatsuite-core/src/workspace.rs) `save_plugin_file` 严格限制在工作区根目录内，拒绝绝对路径、`..`、`.floatsuite` 及指向外部的符号链接。
