---
name: plugin-ui-design
description: Design clean, modern Winc-style declarative plugin UIs for FloatSuite using the full cpui 0.4.3 floatsuite.ui.* component library without layout bugs, unnecessary splits, card nesting, or dated admin-panel aesthetics. Use whenever creating, redesigning, or fixing a FloatSuite plugin's render(ctx) page.
---

<!-- FloatSuite 内置维护技能：随版本更新自动覆盖同步；如需自定义请新建自己的技能目录 -->

# FloatSuite 插件 UI 设计技能（Winc 美学与防错指南）

编写或优化任何包含 `render(ctx)` 的 FloatSuite `.plugin/` 插件界面时，按以下 4 步执行：

## 1. 先读权威设计手册（不要凭记忆猜组件或字段名）
动手写 `render(ctx)` 前，先用 `read_file` 阅读 `~/.floatsuite/docs/PLUGIN_UI_DESIGN.md`（含全量 `cpui 0.4.3` 组件速查表、精确字段名与 3 套实战模板）。

## 2. 按数据形态选布局（绝不机械套模板）
- **尊重用户偏好与现有简洁结构**：如果用户明确希望简单，或原页面布局已经顺手，做最小增量优化，不要为了“显得专业”强行拆出多余分栏或 Tab。
- **宽表格 / 轻详情（如指纹识别、资产清单）**：优先**全宽单栏表格 + 非模态贴边 `ui.drawer` 右侧滑出详情**（推荐 `{ mask: false, attach: "edge", belowTabs: true, size: 400 }`，紧贴右边缘、动态让出顶部 `ui.tabs`、不遮黑且点击其他行可直接切换详情；短内容可用 `inset: { bottom: 120 }` 控高），**不要**硬做左右 `split` 导致表格挤窄、右半屏留白。`ui.drawer` / `ui.dialog` 必须常驻、固定 `id`、置于 `ui.page.body` 顶层（以 `open` 控制显隐，不要条件渲染或嵌入 `ui.tabs`/`ui.scroll`）。
- **重详情检视（完整 HTTP 报文 + 多段证据）或多模块配置页**：再使用 `ui.split(left, right, { size })`。
- **仅当决定做双栏时的实现约束**：用 `ui.split`（自带独立滚动），**不要**用 `ui.row([ui.col, ui.col])` 拼双栏；若确需 `ui.row` 并排，必须加 `{ align: "start" }` 并给窄栏用 `ui.box(..., { width: 190 })`。

## 3. Winc 视觉与防挤爆准则
- **不重复标题**：宿主顶栏已展示插件名，`ui.page` 不要再重复写相同的 `title`。
- **零卡片套娃**：禁止 `ui.card` 嵌套 `ui.card`，表单分区用 `ui.heading` + `ui.divider()` + 留白。
- **工具栏防拥挤**：控件 ≥ 5 个加 `{ wrap: true }`，次要操作收纳进 `ui.dropdown` 或 `ui.popover`；多徽标一律放 `ui.flow`；数字配置优先用 `ui.numberInput`，长列表用 `ui.pagination`，多选过滤用 `ui.toggleGroup` / `ui.combobox`；需要让用户选择 AI 模型/思考档位的插件直接用 `ui.select("ai_model", floatsuite.ai.modelOptions(), { stateKey: "ai_model" })` 与 `floatsuite.ai.reasoningOptions(...)` 复用全局 AI 设置，切勿让用户在插件里手填 API Key。
- **表格自适应**：固定 `width` 列总和 ≤ `900px`，至少留 1 列不设 `width` 吃满剩余宽度；单元格直接用 `[ui.badge(...), ui.text(...)]` 富节点。

## 4. 通知联动与 `check_plugin` 闭环
- 重要发现或后台扫描完成时，可用 `floatsuite.notice.push({ title, message, tone, onClick: { type: "plugin", event: "inspect", payload: { id } } })` 实现点击直达具体条目。
- 每次修改插件后必须调用 `check_plugin`（含抽屉/弹窗时配合 `test_events` 与 `test_page_mount: true` 验证时序与切页），不仅要 `ok: true`，还要审视并清理合理的 `UI 布局警告` / `UI 设计警告` 后再回复用户。
- 如需肉眼/视觉验收真实渲染排版（含抽屉展开态、暗色主题或填充表格态），可用无头截图 CLI 渲染 PNG：
  `"$FLOATSUITE_BIN" plugin screenshot <dir> --out /tmp/plugin-preview.png --theme light [--events '[{"id":"open-detail","payload":{}}]'] --json`（外部 Agent 可读取 `~/.floatsuite/runtime.json` 的 `exe` 字段定位二进制）。
