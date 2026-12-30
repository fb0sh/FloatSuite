<!-- FloatSuite 内置维护文档：每次启动时自动与当前版本同步至 ~/.floatsuite/docs/PLUGIN_UI_DESIGN.md -->

# FloatSuite 插件 UI 设计规范与全量组件手册（SDK v2.8 · cpui 0.4.3）

> 目标：让插件界面像 FloatSuite 原生模块（History / Request / Site / Settings）一样**简洁、克制、顺手**。  
> **最高原则**：用户的明确偏好（如“希望简单”）与现有顺手结构永远优先于通用模板；修改已有插件时做最小增量优化，不要为了套模板强行改坏原本好用的布局。

---

## 1. 先看数据形态再选布局（决策表）

| 数据与场景形态 | 推荐布局 | 反例（避免） |
| --- | --- | --- |
| **宽表格（≥4 列或带操作列）+ 轻量/偶发详情**（如指纹识别、资产清单、规则库） | **全宽单栏表格 + `ui.drawer` 侧滑抽屉**（或 `ui.dialog` 弹窗 / 下方折叠详情） | ❌ 硬拆左右 `split` 导致表格挤窄、右半屏大片留白 |
| **紧凑列表（2–3 列）+ 重详情检视**（如完整 HTTP 请求/响应 + 多段漏洞证据） | `layout: "full"` + **左右 `ui.split`**（左表右详情，或上下 `direction: "vertical"`） | ❌ 在 `centered` 滚动页里嵌 `split` |
| **多模块设置页**（左侧 3+ 个分类、右侧长表单） | `layout: "full"` + **`ui.split(nav, form, { size: 190 })`** | ❌ 用 `ui.row([ui.col, ui.col])` 导致 50/50 均分且导航悬空 |
| **极简小工具 / 纯表单 / 状态面板** | **`layout: "centered"`**（居中 980px 滚动） | ❌ 过度拆 Tab 与分栏 |

---

## 2. Winc 视觉与排版硬规则

1. **不要重复插件名**：宿主顶部栏已显示插件名与启停/刷新/清空/源码按钮，`ui.page({ layout: "full", ... })` 省略与插件名相同的 `title`，按需仅留简短 `subtitle`。
2. **严禁卡片套卡片（Card-in-Card）**：外层最多一层 `ui.card`（或直接无边框放白底上）；内部分组用 `ui.heading(text, 3)` + `ui.divider()` + `gap`。
3. **工具栏紧凑且防挤压**：
   - 控件 ≥ 5 个的顶部栏加 `{ wrap: true }`，次要操作收纳进 **`ui.dropdown`** 或 **`ui.popover`**；
   - 多标签/多徽标一律放进 `ui.flow([...])`；
   - 表格固定 `width` 列总和不超过 `900px`，且至少留 1 列不设 `width` 自适应。
4. **只有决定做左右多栏时才用 `ui.split`**：若确实用 `ui.row` 并排两栏，**必须**传 `{ align: "start" }` 并给窄栏指定 `ui.box(..., { width: 190 })`。
5. **克制使用 `ui.stat`**：顶部优先用轻量 `ui.badge` 计数，需要指标卡时控制在 `2–4` 个以内。

---

## 3. `floatsuite.ui.*` 全量组件速查表（基于 `cpui 0.4.3`，所有字段已与宿主严格对齐）

> 所有容器的 `children`/`body`/`footer` 均自动忽略 `null`/`undefined`/`false` 并展平嵌套数组。  
> 所有输入/选择类控件均支持 `stateKey`（自动持久化到 `.floatsuite/data/<plugin-id>/.ui-state.json`）及事件别名 `event`/`onChange`/`changeEvent`。

### 3.1 布局与容器
| 组件 | 精确签名 | 常用选项 |
| --- | --- | --- |
| `ui.page` | `ui.page({ title?, subtitle?, layout?, padding?, body })` | `layout: "full" \| "centered"`，`padding: 12` |
| `ui.row` | `ui.row(children, opts?)` | `{ gap, align: "start"\|"center"\|"end"\|"stretch", justify: "start"\|"between"\|"end", wrap: true, fill }` |
| `ui.col` | `ui.col(children, opts?)` | `{ gap, align, padding, fill }` |
| `ui.flow` | `ui.flow(children, opts?)` | `{ gap }`（自动换行流式布局，徽标组/多标签首选） |
| `ui.grid` | `ui.grid(cols, children, opts?)` | `cols: 1..6`，`{ gap }`（每列按 `minmax(0, 1fr)` 强制约束不溢界；子项未设 `width` 时撑满列宽，显式传 `width` 时保持自身宽度不拉伸） |
| `ui.split` | `ui.split(first, second, opts?)` | `{ id, direction: "horizontal"\|"vertical", size, min, max }`（`full` 模式下各栏自动独立滚动） |
| `ui.box` | `ui.box(children, opts?)` | `{ direction, width, minWidth, maxWidth, height, padding, gap, align, bordered, surface, radius, selected, hoverable, event, payload, tooltip }` |
| `ui.card` | `ui.card(children, opts?)` | `{ title, subtitle, tone, selected, hoverable, event, payload, tooltip }`（不要嵌套） |
| `ui.scroll` | `ui.scroll(children, opts?)` | `{ maxHeight?, height? }`（优先用 `maxHeight`：内容少时收缩不留大空白、超出时自动滚动；`dialog` 内部正文区自带 85vh 自动滚动，通常无需再包 `ui.scroll`） |
| `ui.collapse` | `ui.collapse(id, title, children, opts?)` | `{ subtitle?, defaultOpen? }`（原生折叠；过长 `subtitle` 自动省略号截断并附 hover tooltip） |
| `ui.accordion` | `ui.accordion(id, items, opts?)` | `items: [{ id, title, badge?, children }]`，`{ multiple?, active?, event?, stateKey? }` |
| `ui.spacer` / `ui.divider` | `ui.spacer()` / `ui.divider()` | 推开左右空间 / 1px 细分隔线 |

### 3.2 导航、浮层与菜单
| 组件 | 精确签名 | 常用选项 |
| --- | --- | --- |
| `ui.tabs` | `ui.tabs(id, items, opts?)` | `items: [{ id, label, badge?, children }]`，`{ active?, event?, stateKey? }` |
| `ui.drawer` / `ui.sheet` | `ui.drawer(id, opts)` | `{ title, subtitle?, open, side?: "right"\|"left"\|"top"\|"bottom", size?: 420, mask?: true, attach?: "edge"\|"floating", belowTabs?: false, topOffset?, inset?: { top?, right?, bottom?, left? }, closeOnOutsideClick?: false, closeEvent?, body, footer }`（`mask: false` 默认 `attach: "edge"` 贴边无外缝、不遮黑、背景表与顶部 Tab 可直接点击；`belowTabs: true` 动态按页面顶部 `ui.tabs` 下边界测量避让，有 `subtitle` 也无需手试像素；`topOffset` 基准为插件页视口顶边；`inset.bottom` 可控制抽屉底边高度；`closeEvent` 载荷 `{ id, open: false, reason: "dismiss"\|"escape"\|"outside"\|"page_leave" }`） |
| `ui.dialog` | `ui.dialog(id, opts)` | `{ title, subtitle?, open, width?, closeEvent?, body, footer }`（**严格按 `width`（默认 520，上限视口宽 - 48px）渲染，不再被 512px 裁剪**；高度自动上限 **85vh**、正文 `body` 自动纵向滚动、头部与 `footer` 常驻可见；`footer` 传 `ui.row([..., ui.spacer(), ...])` 或按钮数组均在真实弹窗宽度内对齐；点 ✕ / 遮罩 / Esc / 切页均派发 `closeEvent`，载荷 `{ id, open: false, reason: "dismiss"\|"escape"\|"outside"\|"page_leave" }`） |
| `ui.dropdown` | `ui.dropdown(id, label, items, opts?)` | `items: [{ id, label, icon?, danger?, separator?, children?, payload? }]`，`{ variant?, icon?, iconOnly?, tooltip? }` |
| `ui.popover` | `ui.popover(id, label, children, opts?)` | `{ variant?, icon?, iconOnly?, width?, side?, tooltip? }`（筛选面板/快捷配置气泡） |
| `ui.hoverCard` | `ui.hoverCard(trigger, children, opts?)` | `{ width?, side? }`（悬停预览卡片） |
| `ui.breadcrumb` | `ui.breadcrumb(items, opts?)` | `items: [{ label, icon?, event?, payload? }]`（或字符串数组），`{ id?, event? }` |
| `ui.pagination` | `ui.pagination(id, page, pages, opts?)` | `page`/`pages` 从 1 开始，`{ siblings?, simple?, event?, stateKey? }`；事件载荷 `{ id, value, page, stateKey? }`（`page` 与 `value` 均为 1-based 页码数值） |
| `ui.steps` | `ui.steps(current, items, opts?)` | `current` 从 0 开始，`items: [{ title, description?, icon?, failed? }]`，`{ vertical? }` |

### 3.3 表单与输入控件
| 组件 | 精确签名 | 常用选项 |
| --- | --- | --- |
| `ui.button` | `ui.button(id, label, opts?)` | `{ variant: "primary"\|"outline"\|"ghost"\|"danger", icon, iconOnly, tooltip, disabled, loading, confirm, event, payload }` |
| `ui.input` | `ui.input(id, opts?)` | `{ label, value, placeholder, multiline?: number \| boolean, rows?, mono?, submitEvent, changeEvent, stateKey }` |
| `ui.numberInput` | `ui.numberInput(id, opts?)` | `{ label, value, min, max, step?, decimals?, noSteppers?, width?, event?, stateKey? }` |
| `ui.switch` | `ui.switch(id, label, opts?)` | `{ checked, event?, stateKey? }`（辅助说明请放下方 `ui.text(..., { muted: true })`） |
| `ui.checkbox` | `ui.checkbox(id, label, opts?)` | `{ checked, disabled?, event?, stateKey? }` |
| `ui.select` | `ui.select(id, options, opts?)` | `options: [{ value, label }]` 或 `string[]`，`{ label, value, event?, stateKey? }` |
| `ui.combobox` | `ui.combobox(id, options, opts?)` | 可搜索单选/多选下拉：`{ label, value?, values?, multiple?, placeholder?, width?, event?, stateKey? }` |
| `ui.segmented` | `ui.segmented(id, options, opts?)` | `{ value, event?, stateKey? }` |
| `ui.toggleGroup` | `ui.toggleGroup(id, options, opts?)` | `options: [{ value, label, icon?, iconOnly? }]`，`{ label?, value?, values?, multiple?, outline?, event?, stateKey? }` |
| `ui.radioGroup` | `ui.radioGroup(id, options, opts?)` | `{ label, value, direction?: "column"\|"row", event?, stateKey? }` |
| `ui.slider` | `ui.slider(id, opts?)` | `{ label, value, min, max, step?, suffix?, event?, stateKey? }` |
| `ui.rangeSlider` | `ui.rangeSlider(id, opts?)` | 双滑块区间：`{ label, low, high, min, max, step?, suffix?, event?, stateKey? }` |
| `ui.datePicker` | `ui.datePicker(id, opts?)` | `"YYYY-MM-DD"`：`{ label, value?, min?, max?, placeholder?, width?, event?, stateKey? }` |
| `ui.timeInput` | `ui.timeInput(id, opts?)` | `"HH:MM"`：`{ label, value?, min?, max?, step?, width?, event?, stateKey? }` |
| `ui.colorPicker` | `ui.colorPicker(id, opts?)` | `"#RRGGBB"`：`{ label, value, alpha?, presets?: string[], event?, stateKey? }` |

### 3.4 数据展示、反馈与安全专属视图
| 组件 | 精确签名 | 常用选项 |
| --- | --- | --- |
| `ui.table` | `ui.table(columns, rows, opts?)` | `columns: [{ key, title, width?, mono?, align?, sortable?, noWrap? }]`（`noWrap: true` 单行裁剪不折行），`rows: [{ id, cells, tone?, actions?, context?, contextMenu? }]`（`cells[col]` 支持字符串或 `Node`/`Node[]`；行背景优先级 **`selected`（含左侧 3px accent 竖条）> `hover` > `rows[].tone`**），`{ id, selectedId, selectEvent, doubleClickEvent, compact, maxHeight, emptyText }` |
| `ui.reorderable` | `ui.reorderable(id, items, opts?)` | 拖拽排序列表：`items: [{ id, label?, children? }]`，`{ direction?, gap?, event?, stateKey? }`（回调附 `{ value, order, from, to }`） |
| `ui.httpView` | `ui.httpView(reqOrRes, opts?)` | `{ title?, mode?: "raw"\|"pretty", maxHeight?, context? }`（自带右键发送到 Request/AI/下游/插件） |
| `ui.diff` | `ui.diff(left, right, opts?)` | `{ title?, leftTitle?, rightTitle?, maxHeight? }` |
| `ui.tree` | `ui.tree(id, items, opts?)` | `{ selectedId?, selectEvent?, maxHeight? }` |
| `ui.barChart` | `ui.barChart(items, opts?)` | `items: [{ label, value, display?, tone?, event?, payload? }]`，`{ title?, max?, showValues? }` |
| `ui.taskList` | `ui.taskList(opts?)` | `{ title?, emptyText?, showFinished?, maxItems? }` |
| `ui.heading` / `ui.text` | `ui.heading(text, levelOrOpts?)` / `ui.text(text, opts?)` | `text` 支持 `{ muted, mono, bold, tone, size: number \| "xs"\|"sm"\|"md"\|"lg"\|"xl", truncate, copyable, tooltip }` |
| `ui.icon` / `ui.link` | `ui.icon(name, opts?)` / `ui.link(label, opts?)` | `icon`: `{ size, tone, tooltip }`；`link`: `{ href?, event?, payload?, icon?, muted? }` |
| `ui.badge` / `ui.tags` | `ui.badge(text, toneOrOpts?)` / `ui.tags(items)` | `tone: "default"\|"neutral"\|"accent"\|"info"\|"success"\|"warning"\|"danger"` |
| `ui.kv` / `ui.code` / `ui.markdown` | `ui.kv(items)` / `ui.code(code, opts?)` / `ui.markdown(md)` | `kv` 支持 `Node`/`Node[]` 值；`code`: `{ lang?, language?, title?, copyable?, maxHeight? }`（`language` 为 `lang` 别名，`maxHeight` 控制最大高度并自动滚动） |
| `ui.image` / `ui.avatar` | `ui.image(src, opts?)` / `ui.avatar(name, opts?)` | `image` 支持 `data:image/{png,jpeg,webp};base64,...` + `{ alt?, width?, height? }`；`avatar`: `{ src?, size?, tone? }` |
| `ui.progress` / `ui.spinner` / `ui.skeleton` | `ui.progress(0..100, opts?)` / `ui.spinner(label?)` / `ui.skeleton(opts?)` | `skeleton`: `{ width?, height?, radius?, lines? }` |
| `ui.alert` / `ui.stat` / `ui.kbd` / `ui.empty` | `ui.alert(text, opts?)` / `ui.stat(label, val, opts?)` / `ui.kbd(keys)` / `ui.empty(title, sub?)` | `kbd`: `"⌘K"` 或 `["⌘", "K"]` |

---

## 4. 3 套高颜值实战模板（按场景选用）

### 模板 A（推荐默认）：全宽表格 + `ui.drawer` 侧滑详情（适合指纹/资产/扫描清单）

```js
export function render(ctx) {
  const ui = floatsuite.ui;
  const rows = loadApps();
  const detailId = ctx.values.detail_id || "";
  const detail = rows.find((r) => r.id === detailId) || null;

  return ui.page({
    layout: "full",
    body: [
      ui.row([
        ui.input("q", { value: ctx.values.q || "", placeholder: "搜索站点 / 框架…", stateKey: "q" }),
        ui.toggleGroup("tags", [
          { value: "vuln", label: "有漏洞" },
          { value: "confirmed", label: "已确认" },
        ], { multiple: true, values: ctx.values.tags || [], outline: true, stateKey: "tags" }),
        ui.spacer(),
        ui.button("scan", "识别", { variant: "primary", icon: "play" }),
        ui.dropdown("more", "更多", [
          { id: "export", label: "导出 JSON", icon: "save" },
          { id: "clear", label: "清空记录", icon: "trash", danger: true },
        ], { variant: "outline", icon: "more" }),
      ], { wrap: true, gap: 8 }),

      ui.table(
        [
          { key: "app", title: "站点", width: 220, mono: true, sortable: true },
          { key: "verdict", title: "识别结果" }, // 自适应全宽
          { key: "time", title: "时间", width: 84, mono: true, align: "end" },
        ],
        rows.map((r) => ({
          id: r.id,
          cells: {
            app: r.hostPort,
            verdict: ui.flow(r.badges.map((b) => ui.badge(b.text, b.tone))),
            time: r.timeLabel,
          },
          actions: [{ id: "inspect", label: "详情", payload: { id: r.id } }],
          context: ui.requestContext(r.request),
        })),
        { id: "apps", selectEvent: "inspect", compact: true, emptyText: "暂未识别到站点" }
      ),

      // 仅点击某行时从右侧滑出，平时表格 100% 占满宽度无浪费！
      // 推荐加 `mask: false`（贴边非模态，不遮黑、点击其他行直接切换详情）+ `belowTabs: true`（动态避让顶部 ui.tabs）
      ui.drawer("app_drawer", {
        title: detail ? detail.hostPort : "",
        subtitle: detail ? detail.summary : "",
        open: Boolean(detail),
        side: "right",
        size: 400,
        mask: false,
        attach: "edge",
        belowTabs: true,
        closeEvent: "close_drawer",
        body: detail ? [
          ui.kv([{ key: "结论", value: ui.flow(detail.badges.map((b) => ui.badge(b.text, b.tone))) }]),
          ui.divider(),
          ui.httpView(detail.rawResponse, { title: "命中响应", mode: "pretty", maxHeight: 320 }),
        ] : [],
      }),
    ],
  });
}
```

> ⚠️ **浮层生命周期强约束**：`ui.drawer` / `ui.dialog` 节点必须**常驻**、**`id` 固定**、置于 **`ui.page.body` 顶层**（通过 `open: Boolean(...)` 控制开关，如上方示例）。**不要**只在选中时才 `push` 浮层节点（条件渲染）、**不要**将其嵌入 `ui.tabs` 或 `ui.scroll` 子层、也**不要**把选中项 key 拼进 `id`：宿主按固定 `id` 跟踪打开/关闭与切页 `page_leave` 状态，条件移除或放在易卸载子树中会破坏关闭状态与动画。

### 模板 B：重详情主从 `ui.split`（仅当左表只需 2–3 列且右侧含完整报文/多段证据时选用）

```js
ui.split(
  [ui.table([
    { key: "target", title: "目标", width: 190, mono: true },
    { key: "vuln", title: "漏洞" },
  ], rows, { id: "findings", selectedId, selectEvent: "select_row", compact: true })],
  [sel ? ui.col([
    ui.heading(sel.title, 2),
    ui.httpView(sel.rawRequest, { title: "验证请求", mode: "pretty", maxHeight: 240 }),
    ui.httpView(sel.rawResponse, { title: "目标响应", mode: "pretty", maxHeight: 240 }),
  ], { gap: 10 }) : ui.empty("选择左侧条目查看详情")],
  { id: "main_split", size: 420, min: 260, max: 680 }
)
```

### 模板 C：多模块配置页（`ui.tabs` + `ui.split(size: 190)` + `ui.numberInput`）

```js
ui.split(
  navItems.map((it) =>
    ui.box(
      [ui.row([ui.icon(it.icon, { tone: activeNav === it.id ? "accent" : "default" }), ui.text(it.label, { bold: activeNav === it.id })], { gap: 8 })],
      { padding: 8, radius: 7, selected: activeNav === it.id, hoverable: true, event: "nav", payload: { id: it.id } }
    )
  ),
  [
    ui.col([
      ui.heading("Shiro 检测设置", 2),
      ui.switch("shiro_enabled", "启用 Shiro rememberMe 检测", { checked: cfg.enabled, stateKey: "shiro_enabled" }),
      ui.text("命中后自动校验默认密钥并支持回连确认。", { muted: true, size: "sm" }),
      ui.divider(),
      ui.numberInput("delay_ms", { label: "发包间隔 (ms)", value: cfg.delayMs, min: 0, max: 30000, step: 100, width: 160, stateKey: "delay_ms" }),
      ui.input("extra_keys", { label: "追加候选密钥（每行一条 Base64）", value: cfg.extraKeys, multiline: 3, stateKey: "extra_keys" }),
    ], { gap: 10, padding: 8 }),
  ],
  { id: "cfg_split", size: 190, min: 150, max: 260 }
)
```
