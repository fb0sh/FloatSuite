<!-- FloatSuite 内置维护文档：每次启动时自动与当前版本同步至 ~/.floatsuite/docs/TOML_UI.md -->

# FloatSuite 可视化 `.toml` 元数据规范（`[meta]` / `[layout]`）

FloatSuite 的设置页与独立 `.toml` 标签页共用同一套声明式可视化编辑引擎。在任意 `.toml` 文件中添加顶层 `[meta]` 与扁平 `[layout]` 块即可生成结构化表单（避免深层嵌套数组表）；仅当 `[meta]`/`[layout]` 全部为规范键时才按 UI 元数据解析，保存时原样保留元数据块。

---

## 1. `[meta]` 页面信息与保存策略

| 键 | 类型 | 说明 |
| --- | --- | --- |
| `title` | `string` | 页面主标题 |
| `subtitle` | `string` | 标题下方副标题 |
| `description` | `string` | 页面顶部说明文案 |
| `badge` | `string` | 标题旁状态徽章文本 |
| `badge_tone` | `string` | `"default" \| "accent" \| "success" \| "warning" \| "danger"` |
| `icon` | `string` | 图标名（如 `"settings"`, `"shield"`, `"message"`, `"plug"`, `"file"`） |
| `notice` | `string` | 页面顶部提示条文案 |
| `locked` | `bool` | 锁定结构（禁止增删内置字段） |
| `auto_save` | `bool` | 字段变更后是否自动保存 |
| `allow_add` | `bool` | 是否允许用户手动添加自定义键值 |
| `allow_delete` | `bool` | 是否允许删除非锁定键 |
| `show_keys` | `bool` | 是否在表单标签旁展示原始 TOML 键名 |

---

## 2. `[layout]` 分组、区块与指令

```toml
[layout]
columns = 1                   # 1 或 2 列
max_width = 720               # 可选最大内容宽度
group_order = ["basic", "advanced"]

[layout.groups.basic]
title = "基础配置"
description = "可选分组说明"
columns = 1                   # 可选覆写列数
collapsible = false           # 是否可折叠
collapsed = false             # 默认是否收起
items = [
  "host",
  "port",
  "@action:my.test|测试连接|primary|refresh",
  "@slot:my.custom_status",
]

[layout.sections.internal]
hidden = true                 # 隐藏整个子表（常配合 @slot 自定义编辑器使用）
```

- **`@action:id|label|variant|icon`**：在分组内插入动作按钮（由宿主桥接响应）。
- **`@slot:id`**：在分组内插入宿主提供的自定义交互区块。

---

## 3. `[layout.fields.<key>]` 字段控件属性

支持顶层键 `[layout.fields.listen_addr]` 或嵌套表键 `[layout.fields."runtime.max_workers"]`：

| 键 | 类型 | 说明 |
| --- | --- | --- |
| `label` | `string` | 字段显示名称 |
| `description` | `string` | 字段下方辅助说明 |
| `placeholder` | `string` | 输入框占位提示 |
| `widget` | `string` | `"text" \| "password" \| "textarea" \| "select" \| "segmented" \| "switch" \| "ai_model"` |
| `options` | `string[]` | 选项列表，格式 `["展示文案 \| 实际值"]`（用于 `select` / `segmented`） |
| `presets_label` | `string` | 快捷预设区标题 |
| `presets` | `string[]` | 快捷预设按钮，格式 `["标签 \| 填入值"]` |
| `mono` | `bool` | 等宽字体显示 |
| `unit` | `string` | 数值后缀单位（如 `"ms"`, `"MB"`, `"%"`） |
| `min` / `max` | `number` | 数值上下限 |
| `rows` | `integer` | `textarea` 行数 |
| `span` / `full_width` | `integer` / `bool` | 双列布局下的跨列设置 |
| `default` | `any` | 点击「恢复默认」时回填的值 |
| `locked` / `required` | `bool` | 禁止删除 / 必填 |
| `readonly` / `hidden` | `bool` | 只读展示 / 隐藏不在通用表单渲染 |
