<!-- FloatSuite 内置维护文档：每次启动时自动与当前版本同步至 ~/.floatsuite/docs/PLUGIN_UI_DESIGN.md -->

# FloatSuite 插件 UI 设计规范与 Winc 美学手册

> 写任何带 `render(ctx)` 界面的 `.plugin/` 插件前，请先遵循本手册。目标：**像 FloatSuite 原生模块（History / Repeater / Settings）一样克制、清晰、高信息密度，绝不堆砌廉价后台模板**。

---

## 1. Winc 视觉硬规则（必须遵守）

1. **不要重复插件标题**：宿主顶部栏已经展示了 `🔌 插件名 + 启停开关 + 刷新 + 清空 + 源码`。`ui.page({ layout: "full", ... })` **不要再重复写与插件名相同的 `title`**；如需说明副标题，只传简短 `subtitle` 或直接在工具栏内展示状态徽标。
2. **工作台类插件一律用 `layout: "full"`**：扫描器、指纹识别、结果表格+详情、模块化配置页均应使用 `ui.page({ layout: "full", body: [...] })`。仅纯说明/极简单列表单才用默认 `centered`。
3. **严禁卡片套卡片（Card-in-Card）**：FloatSuite 采用白底 + 细分隔线 + 留白分层。同一信息块外层最多用一层 `ui.card`（或直接无边框放在白底上）；内部分组一律用 `ui.heading(text, 3)` + `ui.divider()` + 适当 `gap`。
4. **左右两栏一律用 `ui.split` 或固定宽 `ui.box` + `align: "start"`**：
   - ❌ **错误**：`ui.row([ui.col(nav), ui.col(form)])` —— 两个 `ui.col` 会 50/50 均分宽度导致左侧导航巨大无比，且默认 `align` 垂直居中会让短导航悬空在屏幕正中间！
   - ✅ **正确**：`ui.split(navNodes, detailNodes, { id: "main-split", size: 200, min: 160, max: 320 })`（自带可拖动分隔条 + 独立滚动条），或 `ui.row([ui.box(nav, { width: 190 }), ui.col(detail)], { align: "start", gap: 16 })`。
5. **顶部工具栏紧凑且防挤压**：
   - 控件 ≥ 5 个的筛选栏/操作栏必须使用 `ui.row([...], { wrap: true })` 或 `ui.flow([...])`；
   - 徽标列表（如命中指纹、CVE 标签、协议标签）一律放进 `ui.flow([...])` 自动换行；
   - 表格固定 `width` 列总和不超过 `900px`，并**至少保留 1 列不设 `width`**（如 URL / 标题 / 摘要）以自适应剩余空间。
6. **克制使用大块 `ui.stat`**：不要在页面顶部堆一排 6 个巨型 KPI 卡片挤占核心工作区。优先在顶部工具栏放 `ui.badge("漏洞 3", "danger")`、`ui.badge("已扫 42", "neutral")` 轻量计数徽标；确实需要指标卡时控制在 `2–4` 个以内。
7. **表单与可读性**：输入项之间保留 `gap: 10–12`，长说明用 `ui.text(..., { muted: true, size: "sm" })`；危险操作（清空/删除）用 `variant: "danger"` 并加 `confirm: "确定...？"`；空列表必须给出有引导意义的 `emptyText` 或 `ui.empty(...)`。

---

## 2. `floatsuite.ui.*` 精确参数签名速查表

> 所有容器子节点数组均自动忽略 `null` / `undefined` / `false`，并展平嵌套数组。

| 构建器 | 精确签名 | 常用 `opts` |
| --- | --- | --- |
| `ui.page` | `ui.page({ title?, subtitle?, layout?, padding?, body })` | `layout: "full" \| "centered"`，`padding: 12` |
| `ui.row` | `ui.row(children, opts?)` | `{ gap, align: "start"\|"center"\|"end"\|"stretch", justify: "start"\|"between"\|"end", wrap: true, fill }` |
| `ui.col` | `ui.col(children, opts?)` | `{ gap, align, padding, fill }` |
| `ui.flow` | `ui.flow(children, opts?)` | `{ gap }`（自动换行流式布局，徽标/筛选按钮首选） |
| `ui.spacer` | `ui.spacer()` | 在 `ui.row` 内推开左右两侧控件 |
| `ui.split` | `ui.split(first, second, opts?)` | `{ id, direction: "horizontal"\|"vertical", size: 220, min: 160, max: 480 }`（`full` 模式下各栏自动独立滚动） |
| `ui.box` | `ui.box(children, opts?)` | `{ direction: "column"\|"row", width, minWidth, maxWidth, height, padding, gap, align, bordered, surface, radius, selected, hoverable, event, payload, tooltip }` |
| `ui.card` | `ui.card(children, opts?)` | `{ title, subtitle, tone, selected, hoverable, event, payload, tooltip }`（不要嵌套 card） |
| `ui.tabs` | `ui.tabs(id, items, opts?)` | `items: [{ id, label, badge?, children }]`，`opts: { active?, event?, stateKey? }` |
| `ui.grid` | `ui.grid(cols, children, opts?)` | `cols: 1..6`，`opts: { gap }` |
| `ui.scroll` | `ui.scroll(children, opts?)` | `{ height? }` |
| `ui.collapse` | `ui.collapse(id, title, children, opts?)` | `{ subtitle?, defaultOpen? }` |
| `ui.divider` | `ui.divider()` | 1px 细分隔线 |
| `ui.table` | `ui.table(columns, rows, opts?)` | `columns: [{ key, title, width?, mono?, align?, sortable? }]`，`rows: [{ id, cells, tone?, actions?, context?, contextMenu? }]`（`cells[col]` 支持字符串或任意 `Node`/`Node[]`！），`opts: { id, selectedId, selectEvent, doubleClickEvent, compact, maxHeight, emptyText }` |
| `ui.httpView` | `ui.httpView(reqOrRes, opts?)` | `{ title?, mode?: "raw"\|"pretty", maxHeight?, context? }`（自动带右键发送到 Repeater/AI/插件） |
| `ui.button` | `ui.button(id, label, opts?)` | `{ variant: "primary"\|"outline"\|"ghost"\|"danger", icon, iconOnly, tooltip, disabled, loading, confirm, event, payload }` |
| `ui.input` | `ui.input(id, opts?)` | `{ label, value, placeholder, multiline, rows, submitEvent, changeEvent, stateKey }` |
| `ui.switch` | `ui.switch(id, label, opts?)` | `{ checked, hint, event, stateKey }` |
| `ui.select` | `ui.select(id, options, opts?)` | `options: [{ value, label }]`，`opts: { label, value, event, stateKey }` |
| `ui.segmented` | `ui.segmented(id, options, opts?)` | `options: [{ value, label }]`，`opts: { value, event, stateKey }` |
| `ui.badge` | `ui.badge(text, toneOrOpts?)` | `tone: "default"\|"accent"\|"success"\|"warning"\|"danger"` |
| `ui.heading` | `ui.heading(text, levelOrOpts?)` | `level: 1\|2\|3` 或 `{ level, icon, tone }` |
| `ui.text` | `ui.text(text, opts?)` | `{ muted, mono, bold, tone, size: "xs"\|"sm"\|"md"\|"lg", truncate, copyable, tooltip }` |
| `ui.kv` | `ui.kv(items)` | `items: [{ key, value }]`（`value` 支持 `Node`/`Node[]`） |
| `ui.code` | `ui.code(code, opts?)` | `{ language, title, maxHeight }` |
| `ui.diff` | `ui.diff(left, right, opts?)` | `{ title, leftTitle, rightTitle, maxHeight }` |
| `ui.tree` | `ui.tree(id, items, opts?)` | `{ selectedId, selectEvent, maxHeight }` |
| `ui.barChart` | `ui.barChart(items, opts?)` | `{ title, max, showValues }` |
| `ui.dialog` | `ui.dialog(id, opts)` | `{ title, subtitle, open, width, closeEvent, body, footer }` |
| `ui.taskList` | `ui.taskList(opts?)` | `{ title?, showFinished? }` |
| `ui.empty` | `ui.empty(title, subtitle?)` | 留白空状态 |

---

## 3. 高颜值实战骨架模板（推荐直接套用）

### 模板 A：扫描器 / 资产分析主从页（`layout: "full"` + 顶部紧凑筛选条 + 左右 `split`）

```js
export function render(ctx) {
  const ui = floatsuite.ui;
  const rows = loadFindings();
  const selId = ctx.values.selected_id || rows[0]?.id || "";
  const sel = rows.find((r) => r.id === selId) || null;

  return ui.page({
    layout: "full",
    body: [
      // 1) 单行紧凑工具栏（wrap: true 防窄屏挤压，左侧过滤、右侧主按钮）
      ui.row([
        ui.input("q", { value: ctx.values.q || "", placeholder: "搜索 Host / 漏洞名…", stateKey: "q" }),
        ui.segmented("sev", [
          { value: "all", label: `全部 (${rows.length})` },
          { value: "high", label: "高危" },
          { value: "mid", label: "中危" },
        ], { value: ctx.values.sev || "all", stateKey: "sev" }),
        ui.spacer(),
        ui.button("clear", "清空", { variant: "ghost", icon: "trash", confirm: "确定清空全部发现？" }),
      ], { wrap: true, gap: 8 }),

      // 2) 左右可拖动主从分栏（左表右详情，自带独立滚动，绝不截断底部）
      ui.split(
        [
          ui.table(
            [
              { key: "target", title: "目标", width: 210, mono: true, sortable: true },
              { key: "verdict", title: "命中结论" }, // 不设 width 自适应剩余宽度
              { key: "time", title: "时间", width: 78, mono: true, align: "end" },
            ],
            rows.map((r) => ({
              id: r.id,
              tone: r.severity === "high" ? "danger" : "warning",
              cells: {
                target: r.hostPort,
                verdict: ui.flow([
                  ui.badge(r.vulnName, r.severity === "high" ? "danger" : "warning"),
                  r.detail && ui.text(r.detail, { muted: true, truncate: true }),
                ]),
                time: r.timeLabel,
              },
              context: ui.requestContext(r.request),
            })),
            { id: "findings", selectedId: selId, selectEvent: "select_row", compact: true, emptyText: "右键任意请求即可发起定向检测" }
          ),
        ],
        [
          sel
            ? ui.col([
                ui.row([
                  ui.heading(sel.vulnName, 2),
                  ui.badge(sel.severity.toUpperCase(), sel.severity === "high" ? "danger" : "warning"),
                  ui.spacer(),
                  ui.button("open_rep", "发到 Request", { variant: "primary", icon: "send", payload: { id: sel.id } }),
                ], { wrap: true }),
                ui.kv([
                  { key: "目标地址", value: ui.text(sel.url, { mono: true, copyable: true }) },
                  { key: "验证证据", value: sel.evidence },
                ]),
                ui.divider(),
                ui.httpView(sel.rawRequest, { title: "验证请求", mode: "pretty", maxHeight: 240 }),
                ui.httpView(sel.rawResponse, { title: "目标响应", mode: "pretty", maxHeight: 240 }),
              ], { gap: 10 })
            : ui.empty("选择左侧条目查看详情", "支持右键表格行或报文直接发送到 Request / AI / 下游代理"),
        ],
        { id: "main_split", size: 460, min: 280, max: 720 }
      ),
    ],
  });
}
```

### 模板 B：左侧菜单 + 右侧表单配置页（在 `ui.tabs` 内配合 `ui.split`）

```js
ui.tabs("main_tab", [
  { id: "findings", label: "发现", badge: String(findings.length), children: [/* 模板 A 的主从分栏 */] },
  {
    id: "config",
    label: "配置",
    children: [
      ui.split(
        // 左侧紧凑导航（size: 190，绝不占半屏！）
        navItems.map((it) =>
          ui.box(
            [ui.row([ui.icon(it.icon, { tone: activeNav === it.id ? "accent" : "default" }), ui.text(it.label, { bold: activeNav === it.id })], { gap: 8 })],
            { padding: 8, radius: 7, selected: activeNav === it.id, hoverable: true, event: "nav", payload: { id: it.id } }
          )
        ),
        // 右侧白底表单（无多余外层灰卡，靠 heading + divider 分区，split 自动提供独立滚动条）
        [
          ui.col([
            ui.heading("Shiro 检测设置", 2),
            ui.switch("shiro_enabled", "启用 Shiro rememberMe 检测", { checked: cfg.enabled, stateKey: "shiro_enabled" }),
            ui.divider(),
            ui.heading("默认密钥", 3),
            ui.input("delay_ms", { label: "发包间隔 (ms)", value: String(cfg.delayMs), stateKey: "delay_ms" }),
            ui.input("extra_keys", { label: "追加候选密钥（Base64）", value: cfg.extraKeys, multiline: true, rows: 3, stateKey: "extra_keys" }),
          ], { gap: 10, padding: 8 }),
        ],
        { id: "cfg_split", size: 190, min: 150, max: 260 }
      ),
    ],
  },
], { active: ctx.values.main_tab || "findings", stateKey: "main_tab" })
```
