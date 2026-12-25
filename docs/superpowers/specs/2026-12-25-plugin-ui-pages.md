# FloatSuite `.plugin` 可视化插件页面（渲染 | 源码双模式）设计方案

- **日期**：2026-12-25
- **状态**：待评审确认
- **工作量级**：中大型功能（Project），涉及 `floatsuite-plugin`（`.plugin` 发现、`fs.state` 共享状态、`render`/`onEvent` 运行时契约）、`floatsuite-core`（工作区插件写入）、`floatsuite-app`（JS 语法高亮映射、异步渲染桥接、Winc 声明式插件页面渲染器、`渲染 | 源码` 双模式编辑器、AI 系统提示词更新与 `cpui-test` 行为测试）。

---

## 1. 背景与目标（Intent & Why）

目前 FloatSuite 插件为纯 `.js` 脚本：用户点击侧栏中的插件文件只能看到代码编辑器，插件在 `onRequest` / `onResponse` 产生的效果除了 History 标签和 Plugins 页里的纯文本日志外，没有专属的可视化交互界面，既难以直观查看被动扫描结果，也无法做出加解密/签名器/规则配置面板等交互工具。

### 目标（Goals）
1. **文件优先的 `.plugin` 格式**：插件以 `.plugin` 为首选后缀（同时完全向下兼容已有 `.js` 插件），在代码编辑器中按 **JavaScript** 进行 Winc 语法高亮，在侧栏与标签栏显示专属插件图标（`IconName::Plug`）。
2. **`渲染 | 源码` 双模式标签页**：点击 `.plugin`（或插件目录内的 `.js`）文件默认以 `渲染` 模式打开，顶栏提供与 `.toml` 一致的 `渲染 | 源码` 分段切换、启停开关、刷新与保存；编辑源码并保存后立即热重载并自动刷新渲染页。
3. **声明式交互组件树 + 跨线程共享状态（方案 A）**：
   - 新增线程安全且跨热重载持久化的 `globalThis.fs.state` 存储，连接 `onRequest`/`onResponse` 后台代理钩子与插件可视化页面；
   - 插件导出 `render(ctx)` 返回声明式 Winc UI 树，导出 `onEvent(eventId, payload, ctx)` 响应按钮、表单与表格行动作，并可返回 `ActionEffects`（`openRepeater`、`copy`、`saveFile`、`notify` 等）；
   - 未导出 `render` 的纯钩子插件也自动展示精致的内置默认概览页（状态、作用域、命中统计、动作列表与实时 `fs.log`）。
4. **AI 助手原生适配**：更新 AI 助手 System Prompt 与代码块提取逻辑，AI 生成插件默认输出 `.plugin` 并能自动附带漂亮的 `render` / `onEvent` 交互页面。

### 非目标（Non-Goals）
- 不引入 WebView / HTML / CSS 渲染引擎（严格保持纯 Rust `cpui` 轻量原生架构）。
- 不在本期引入 `fs.state` 的磁盘持久化文件（状态保存在当前工作区会话内存中，切换工作区时重置，同一工作区内热重载源码时保留）。
- 不允许插件直接执行任意网络请求或越权读写工作区外文件（保持现有 QuickJS 沙箱边界与 `saveFile` 安全限制）。

### 明确反目标（Anti-Goals）
- **禁止**在 `App::ui` 主线程同步执行 QuickJS `render()` 或 `onEvent()`（所有 JS 执行必须在后台工作池异步完成并通过 `Waker` 通知刷新）。
- **禁止**破坏已有 `.js` 插件的加载、热重载与显式 `.js` 文件名兼容能力（新建模板与未指定扩展名的默认输出升级为 `.plugin`，对应默认后缀的旧单元测试同步对齐 `.plugin`）。
- **禁止**插件状态无限增长导致内存泄漏或 UI 卡顿（单插件 `fs.state` 总序列化体积设硬上限 `2 MiB`，`render` 节点数设上限 `1000` 个，单次 `render`/`onEvent` 执行超时熔断 `200ms`）。

---

## 2. 方案对比与选型（Approaches）

| 方案 | 描述 | 优点 | 取舍 |
| --- | --- | --- | --- |
| **方案 A：声明式交互组件树 + `fs.state`（已选）** | 插件导出 `render(ctx)` 返回 JSON 组件树 + `onEvent(eventId, payload, ctx)`，由 Rust `cpui` 原生渲染 Winc 控件，配合 `fs.state` 与代理钩子实时联动 | 纯原生性能与 Winc 视觉统一；同时支持扫描看板与交互调试工具；AI 极易写出高质量页面 | 布局受限于内置组件集，不能写自由 HTML/CSS |
| **方案 B：固定模板仪表盘** | 固定统计 + 表格 + 日志骨架，插件只写数据 | 插件极简 | 无法做带输入框/按钮/表单的交互工具页 |

---

## 3. 文件格式、发现规则与编辑器集成

### 3.1 `.plugin` 识别与兼容规则
- **扫描规则**（`floatsuite-plugin/src/manager.rs`）：
  - 在全局插件目录与 `<workspace>/.floatsuite/plugins/` 下同时扫描扩展名为 `.plugin` 和 `.js` 的文件（大小写不敏感）。
  - 同源内出现相同 `manifest.id` 时，`.plugin` 优先覆盖 `.js`；不同源时仍遵守「工作区覆盖全局」。
- **写入与模板**（`floatsuite-core/src/workspace.rs`、`floatsuite-plugin/src/templates.rs`、`state.rs`）：
  - `write_workspace_plugin` 接受 `.plugin` 与 `.js` 后缀，未带后缀时默认补 `.plugin`。
  - 内置模板升级为 `.plugin`（`api-signer.plugin`、`secret-scanner-decoder.plugin`），均内置完整 `render` + `onEvent` + `fs.state` 交互页面。
  - AI 助手 System Prompt 改为推荐 `// plugin: xxx.plugin`（代码块仍用 ```` ```js ```` 语法以便高亮与通用模型遵循）；`extract_ai_plugin_draft` 与 `markdown.rs` 同时识别 `.plugin` 与 `.js`。
- **语法高亮与图标**：
  - `views/syntax.rs`：`SyntaxLang::from_path` 将 `.plugin` 映射为 `SyntaxLang::JavaScript`（状态栏语言显示 `JavaScript`）。
  - `views/sidebar.rs` 与 `views/mod.rs`：`.plugin` 文件图标统一为 `IconName::Plug`。

### 3.2 `渲染 | 源码` 双模式顶栏
在 `FileTabState` 上增加 `plugin_mode: PluginEditMode`（`Render` | `Source`，打开 `.plugin` 或插件目录内的 `.js` 文件时默认 `Render`）。

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ 🔌 敏感信息扫描 & 解码工具  [已启用]  12 次命中   [开关] [↻] [渲染 | 源码] [保存] │
├──────────────────────────────────────────────────────────────────────────────┤
│  (渲染模式：可滚动 Winc 插件画布 / 源码模式：Winc JS 语法高亮编辑器)            │
└──────────────────────────────────────────────────────────────────────────────┘
```

- 仅当文件是 `.plugin` 文件或位于工作区/全局 `plugins/` 目录内的 `.js` 文件时，进入 `views/plugin_page.rs` 双模式容器；普通项目 `.js` 文件仍直接打开纯代码画布，不受影响。
- 若插件存在语法/编译错误，在 `渲染` 模式下显示清晰的危险告警卡（错误原因 + `[切换到源码修复]` 按钮），风格与 `.toml` 解析错误完全一致。
- 若源码缓冲区存在未保存编辑（`file.dirty == true`），`渲染` 模式顶部显示柔和提示条 `"源码有未保存修改，保存 (⌘S) 后自动热重载并更新页面"` + `[立即保存并刷新]` 按钮。

---

## 4. `fs.state` 跨线程共享状态与生命周期

由于 `QuickJsWorkerPool` 采用多线程 Worker 池执行钩子，JS 模块级局部变量无法在 `onResponse` 线程与 `render` 线程间共享。为此在 `PluginManager` 上内置 Rust 线程安全状态存储 `PluginStateStore`：

- **数据结构**：`HashMap<String /* plugin_id */, PluginBucket>`，每个 `PluginBucket` 包含 `entries: HashMap<String, serde_json::Value>`、`approx_bytes: usize` 与单调递增的 `revision: u64`。
- **硬限制**：单个插件所有 key 序列化后总字节数上限 `2 MiB`（`MAX_PLUGIN_STATE_BYTES`），超出时向 JS 抛出明确异常。
- **JS API（注入 `globalThis.fs.state`）**：
  - `fs.state.get(key, defaultValue?)`：读取并反序列化为 JS 值；不存在返回 `defaultValue`（未传则 `undefined`）。
  - `fs.state.set(key, value)`：写入 JSON 兼容值，递增 `revision` 并触发 `StateChangeSink(plugin_id, revision)`。
  - `fs.state.delete(key)`：删除指定键。
  - `fs.state.clear()`：清空当前插件全部状态。
  - `fs.state.keys()`：返回所有键名数组。
  - `fs.state.push(key, item, maxItems?)`：原子追加到数组（默认上限 `200`，超出从头部裁剪，最大允许 `1000`），专为高并发 `onRequest`/`onResponse` 被动扫描结果设计，避免并发读-改-写丢数据。
- **生命周期**：
  - 同一工作区内修改源码热重载插件时**保留**同 `plugin_id` 的 `fs.state`（方便边调 UI 边看已有抓包结果）；
  - 切换或关闭工作区时清空全部插件 `fs.state`。
  - 渲染顶栏提供 `[清空状态]` 辅助按钮（或由插件页面内置按钮调用 `fs.state.clear()`）。

---

## 5. 声明式插件 UI 契约（`render` & `onEvent`）

### 5.1 JS 导出签名

```js
export const manifest = {
  id: "demo-scanner",
  name: "示例扫描插件",
  version: "0.1.0",
  description: "扫描响应并展示结果面板",
  scopes: ["*"],
};

// 可选：返回声明式页面描述（同步，200ms 超时保护）
export function render(ctx) {
  // ctx = {
  //   plugin: { id, name, version, enabled, hits, avgUs, lastError },
  //   values: { [controlId]: string | boolean }, // 当前页面表单控件实时值
  //   logs: [{ timestampMs, level, message }],   // 最近 50 条 fs.log
  //   workspace: { name } | null,
  // }
  return {
    title: "实时扫描结果",
    subtitle: "自动检测响应中的敏感特征",
    body: [
      {
        type: "grid",
        cols: 3,
        children: [
          { type: "stat", label: "累计命中", value: String(ctx.plugin.hits) },
          { type: "stat", label: "发现数", value: String((fs.state.get("items") || []).length), tone: "warning" },
          { type: "stat", label: "状态", value: ctx.plugin.enabled ? "运行中" : "已禁用", tone: "success" },
        ],
      },
      {
        type: "table",
        columns: [
          { key: "host", title: "Host", mono: true },
          { key: "tag", title: "命中类型" },
        ],
        rows: (fs.state.get("items") || []).map((it, i) => ({
          id: String(i),
          cells: { host: it.host, tag: it.tag },
          action: { id: "replay", label: "发到 Repeater", payload: it },
        })),
        emptyText: "尚未捕获到命中流量",
      },
    ],
  };
}

// 可选：响应页面按钮、开关、下拉、表格行动作与输入框提交（同步，200ms 超时保护）
export function onEvent(eventId, payload, ctx) {
  // 可读写 fs.state，并可选返回页面效果（不提供 replaceRepeater，发请求统一用 openRepeater）：
  // return { notify?, copy?, openRepeater?, saveFile?, setValues?: { [id]: val } }
}
```

### 5.1.1 禁用态与交互事件契约（明确边界）
- **插件禁用态（`enabled == false`）策略**：`enabled` 开关仅控制后台代理拦截钩子（`onRequest` / `onResponse`）与右键菜单（`onAction`）是否触发；打开 `.plugin` 页面时仍允许执行 `render(ctx)` 与 `onEvent(...)`（并通过 `ctx.plugin.enabled` 告知当前代理钩子是否启用），方便用户在暂停抓包拦截后继续浏览/筛选历史结果或使用独立加解密小工具。所有沙箱限制（`saveFile` 路径白名单、`200ms` 超时、`2 MiB` 状态上限）保持全程生效。
- **控件触发与 `payload` 统一约定**：
  - `button` / `table` 行动作：点击触发 `onEvent(id, payload ?? null, ctx)`；
  - `switch` / `select` / `segmented`：变更后立即更新 `values[id]`，并以 `eventId = node.event ?? node.id`、`payload = { id, value: newValue }` 触发 `onEvent` 并重渲染；若插件仅导出 `render` 未导出 `onEvent`，变更依然自动更新 `ctx.values[id]` 并触发 `render(ctx)` 重绘（纯声明式 Tab/筛选器无需写 `onEvent`）；
  - `input`：打字仅在本地更新 `values[id]`（零 JS 开销）；单行输入框配置了 `submitEvent` 时，按回车触发 `onEvent(submitEvent, { id, value: currentText }, ctx)`。
- **`onEvent` 支持的副作用**：`notify`、`copy`、`openRepeater`、`saveFile` 与 `setValues`（不支持 `replaceRepeater`，因为插件页无关联的当前 Repeater 标签）。

### 5.2 支持的声明式组件集合（`PluginUiNode`）

所有节点由 Rust `serde` 反序列化为强类型枚举 `PluginUiNode`（非法字段温和忽略、节点总数上限 `1000`、最大嵌套深度 `12`）：

| 类别 | `type` | 关键属性 | 原生 `cpui` 渲染方式 |
| --- | --- | --- | --- |
| 布局 | `column` / `row` | `gap?`, `justify?` (`start`/`between`/`end`), `children` | `ui.column()` / `ui.row()` |
| 布局 | `grid` | `cols?` (`2`–`4`), `gap?`, `children` | `ui.grid_cols(cols)` |
| 布局 | `card` | `title?`, `subtitle?`, `children` | Winc 卡片（`rounded(10)`、`t.surface`、极细边线） |
| 布局 | `divider` | — | `ui.separator()` |
| 展示 | `heading` | `text`, `level?` (`1`–`3`) | Winc 阶梯标题 |
| 展示 | `text` | `text`, `muted?`, `mono?`, `tone?` | `ui.text(...)` |
| 展示 | `badge` | `text`, `tone?` (`neutral`/`accent`/`success`/`warning`/`danger`) | `ui.badge(...)` |
| 展示 | `stat` | `label`, `value`, `hint?`, `tone?` | 紧凑指标卡（`tabular_nums`） |
| 展示 | `alert` | `title?`, `text`, `tone?` | `ui.alert(...)` |
| 展示 | `code` | `code`, `lang?`, `title?`, `copyable?` | 复用 `views/syntax.rs` 高亮代码卡 + 复制按钮 |
| 展示 | `markdown` | `content` | 复用 `views/markdown.rs` 渲染器 |
| 展示 | `kv` | `items: [{ key, value, mono?, copyable? }]` | 左右对齐键值表 + 单行复制 |
| 展示 | `table` | `columns: [{ key, title, width?, mono? }]`, `rows: [{ id?, cells, tone?, action? }]`, `emptyText?` | Winc 紧凑表格 + 行尾操作按钮（最多展示 200 行防止 UI 过重） |
| 展示 | `empty` | `title`, `subtitle?` | `show_quiet_empty(...)` |
| 交互 | `button` | `id`, `label`, `variant?` (`primary`/`outline`/`ghost`/`danger`), `payload?`, `disabled?` | `ui.button(...)`，点击触发 `onEvent(id, payload)` |
| 交互 | `input` | `id`, `label?`, `value?`, `placeholder?`, `multiline?`, `mono?`, `submitEvent?` | `ui.text_input(...)`，本地编辑零卡顿，回车或点击按钮读取最新 `values` |
| 交互 | `switch` | `id`, `label`, `checked?`, `event?` | `ui.switch(...)`，切换立即更新 `values[id]`，触发 `onEvent(event ?? id, { id, value })` 并重渲染 |
| 交互 | `select` | `id`, `label?`, `value?`, `options: [{ value, label }]`, `event?` | `ui.select(...)`，切换立即更新 `values[id]`，触发 `onEvent(event ?? id, { id, value })` 并重渲染 |
| 交互 | `segmented` | `id`, `value?`, `options: [{ value, label }]`, `event?` | `ui.segmented(...)`，切换立即更新 `values[id]`，触发 `onEvent(event ?? id, { id, value })` 并重渲染 |

### 5.3 默认概览页（无 `render` 导出时）
当 `.plugin` / `.js` 未导出 `render` 函数时，`渲染` 模式自动展示 Winc 默认插件概览页：
- 插件名称、版本、描述、状态与作用域/方法徽章；
- 3 格统计卡：累计命中次数、平均耗时（`μs`）、声明动作数；
- 最近 50 条 `fs.log` 控制台日志（带清空按钮）；
- 一行轻提示：`导出 export function render(ctx) 即可自定义此插件的可视化交互页面`。

---

## 6. 异步执行、刷新机制与状态归属

1. **零阻塞渲染链路**：
   - `App::ui` 仅渲染缓存在 `FloatSuiteApp.plugin_pages: HashMap<String, PluginPageState>` 中的最新 `PluginUiPage` 快照，绝不直接调用 QuickJS。
   - `BackendBridge` 新增两个异步派发方法（在 Tokio blocking pool 上调用 `PluginManager`）：
     - `render_plugin_page(render_id, plugin_id, ui_ctx)` → 发送 `BackendEvent::PluginPageRendered { render_id, plugin_id, result }` + `wake()`；
     - `dispatch_plugin_ui_event(render_id, plugin_id, event_id, payload, ui_ctx)` → 同一任务内先执行 `onEvent`，再执行一次 `render`（拿到最新页面），发送 `BackendEvent::PluginPageEventFinished { render_id, plugin_id, effects, page }` + `wake()`。
2. **自动实时联动（无轮询）**：
   - `PluginStateStore` 接收一个 `StateChangeSink` 回调，当代理 `onRequest`/`onResponse` 修改某插件的 `fs.state` 时，向 `BackendBridge` 发送 `BackendEvent::PluginStateChanged { plugin_id, revision }` 并 `wake()`（采用合并防抖，避免高吞吐流量刷爆主线程：按 `plugin_id` 标记 dirty，若该插件页面正在前台显示且无进行中渲染请求，则立即派发一次 `render_plugin_page`）。
3. **表单值同步契约**：
   - 输入框（`input`）、开关（`switch`）、下拉（`select`）、分段（`segmented`）的当前值保存在 `PluginPageState.values: HashMap<String, serde_json::Value>`：
     - 控件首次出现时若 `values` 中尚无该 `id`，使用节点自带的初始 `value`/`checked` 填充；
     - `onEvent` 返回结果可选携带 `setValues: { [id]: val }`，显式覆盖页面表单值（例如「清空输入」或「填充示例」按钮）；
     - 用户在输入框打字时只在本地 `PluginPageState.values` 更新，不每敲一个字符就调用 QuickJS，保证 60fps 零延迟打字体验；当点击按钮或按回车提交时，把完整 `values` 一次性传给 `onEvent` 与 `render`。
4. **未注册插件文件（如打开工作区外任意 `.plugin` 或新建未保存草稿）**：
   - 如果当前打开的 `.plugin` 路径尚未被 `PluginManager` 注册（例如位于 `.floatsuite/plugins/` 之外的目录），在 `渲染` 模式显示清晰提示 `"仅 .floatsuite/plugins/ 或全局插件目录中的插件会被加载运行"` + `[切换到源码]` 按钮。

---

## 7. 约束与交付验证标准

- 严格遵守 `docs/guides/cpui-agent-handbook.md` 8 条不变量：所有 `ui.scroll()` 显式高度、动态表格/列表使用 `ui.key`、所有交互控件提供可测试的 `aria_label`、无空闲 `request_repaint()`。
- 完成后必须通过：
  - `cargo check --all-targets`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo test --workspace`
- 必须补充覆盖以下场景的单元测试与 `cpui-test::Harness` 行为测试：
  1. `floatsuite-plugin`：`.plugin` 文件发现与覆盖优先级（`.plugin` > `.js`、Workspace > Global）、`fs.state` 跨线程读写与 `push` 上限及 `2 MiB` 体积保护、`render(ctx)` JSON 解析与节点上限保护、`onEvent` 执行与 `ActionEffects` + `setValues` 返回；
  2. `floatsuite-app`：`.plugin` 语法按 JS 高亮、默认以 `渲染` 模式打开并可切换 `源码`、交互表单输入 + 按钮触发 `onEvent` 实时更新页面并执行 `copy` / `openRepeater`、保存源码热重载后自动刷新渲染页、无 `render` 导出的插件展示默认概览页、存在语法错误时显示错误卡并可一键切回源码。

### 留给实现者自行决定的细节
- `PluginStateChanged` 高吞吐防抖策略（例如合并同一 `plugin_id` 的脏标记，仅当 `in_flight == false` 且页面当前可见时派发下一次 `render`，完成后若 `revision` 又变了再补一次）。
- 内置模板 `api-signer.plugin` 与 `secret-scanner-decoder.plugin` 的具体默认布局与示例文案。
- `views/plugin_page.rs` 中各声明式组件的精确内边距与字号微调（保持与 Winc `settings.rs` / `toml_editor.rs` 视觉一致）。
