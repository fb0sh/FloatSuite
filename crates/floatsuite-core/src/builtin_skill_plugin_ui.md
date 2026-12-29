---
name: plugin-ui-design
description: Design clean, modern Winc-style declarative plugin UIs for FloatSuite using floatsuite.ui.* without layout bugs, card nesting, clipping, or dated admin-panel aesthetics. Use whenever creating, redesigning, or fixing a FloatSuite plugin's render(ctx) page.
---

# FloatSuite 插件 UI 设计技能（Winc 美学与防错指南）

编写或优化任何包含 `render(ctx)` 的 FloatSuite `.plugin/` 插件界面时，按以下 4 步执行：

## 1. 先读权威设计手册（不要凭记忆猜参数）
动手写 `render(ctx)` 前，先用 `read_file` 阅读 `~/.floatsuite/docs/PLUGIN_UI_DESIGN.md`（含 `floatsuite.ui.*` 全量精确参数签名表与两套高颜值实战骨架）。

## 2. 强制执行的布局与审美原则
- **默认全铺工作台**：扫描器、列表+详情、多 Tab 配置页一律用 `ui.page({ layout: "full", body: [...] })`；**不要**重复渲染与插件名相同的 `title`（宿主顶部栏已显示插件名）。
- **左右双栏一律用 `ui.split`**：
  - 配置页左侧导航：`ui.split(navList, formCol, { id: "cfg_split", size: 190, min: 150, max: 260 })`；
  - 扫描结果主从页：`ui.split(tableNodes, detailNodes, { id: "main_split", size: 460, min: 280, max: 720 })`；
  - **严禁**用 `ui.row([ui.col(left), ui.col(right)])` 拼双栏（会导致 50/50 均分宽度与垂直对齐错位）。如确需 `ui.row` 并排多栏，必须传 `{ align: "start" }` 并给窄栏用 `ui.box(..., { width: 190 })`。
- **零卡片套娃与零灰块堆砌**：不要在 `ui.card` 内再套 `ui.card`，表单分区直接用 `ui.heading(text, 3)` + `ui.divider()` + 留白；不要在顶部堆 >4 个大 `ui.stat` 卡，优先用紧凑单行工具栏 + `ui.badge` 计数。
- **所有工具栏与徽标组必须可换行**：含 ≥5 个控件的顶部栏加 `{ wrap: true }`；多标签/多徽标一律放进 `ui.flow([...])`；表格固定 `width` 列总和不超过 `900px` 且至少留 1 列自适应。
- **富信息优先**：表格单元格直接放 `[ui.badge(...), ui.text(...)]` 或 `ui.flow(...)`，不要硬拼一长串难以阅读的纯文本。

## 3. 交互与通知联动
- 后台任务进度直接挂 `ui.taskList()`；
- 扫描完成或发现高危结果时，通过 `floatsuite.notice.push({ title, message, tone, onClick: { type: "plugin", event: "select_row", payload: { id } } })` 发出可点击跳转的通知，用户一点即精准定位到对应结果。

## 4. 必跑 `check_plugin` 并清零全部 `warnings`
每次改完插件后，调用 `check_plugin`（附带 `test_request` / `test_response` / `test_event` / `test_task`），不仅要 `ok: true`，还要**把报告中所有 `UI 布局警告` / `UI 设计警告` 全部修干净**再交付给用户。
