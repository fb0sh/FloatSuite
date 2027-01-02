# 工作台、文件优先模型与编辑器规范

## 文件优先的工作区结构

打开任意本地目录即成为工作区，FloatSuite 产生的数据全部集中落在 `<workspace>/.floatsuite/` 内，不污染用户项目根目录（实现见 [workspace.rs](../../crates/floatsuite-core/src/workspace.rs)）：

| 路径 | 角色 | 默认打开方式 | 受保护 |
| --- | --- | --- | --- |
| `.floatsuite/stream.proxy` | 代理拦截流入口（文件内容保存空闲态使用说明模板，`{{HTTPS_PROXY_CMD}}` / `{{ROOT_CA_PATH}}` 由 Proxy 视图替换为实时值；旧占位注释自动升级） | `TabKind::Proxy`（Burp 风格拦截队列） | 是 |
| `.floatsuite/history.flow` | SQLite WAL 流量历史库（自动迁移旧版 `history.db`） | `TabKind::History` | 是 |
| `.floatsuite/data/<plugin-id>/` | 各插件专属的项目级数据目录（对应 `floatsuite.data.*` 文件/JSON/JSONL/二进制读写与按需自建 `floatsuite.data.sqlite("xxx.db")` 独立 SQLite 库） | 普通目录（内部 `.db`/`.sqlite`/`.sqlite3` 单击打开 `TabKind::Database` 只读 Winc SQLite 预览器） | `data` 目录受保护，内部文件可浏览 |
| `.floatsuite/config` | 工作区配置目录（内含 `proxy.toml` / `plugins.toml` / `workbench.toml` / `ai.toml`） | 可渲染目录：单击直接打开 `TabKind::Settings` 统一可视化设置页（支持分组一键「恢复默认配置」），仅点击左侧小箭头展开查看源码 | 是 |
| `.floatsuite/config/*.toml` | 代理、插件禁用、工作台键位与 AI 助手配置文件（默认自带 `[meta]` + `[layout]`，含中文文案、`locked = true` 与字段 `default`） | `[meta]` + `[layout]` 驱动的所见即所得 `可视化 \| 源码` 编辑器（带「恢复默认」与保存热加载） | 是（受保护，禁止删除/重命名） |
| `.floatsuite/plugins` | 工作区插件目录（内含 `*.plugin/` 目录包） | 可渲染目录：单击直接打开 `TabKind::Plugins` 插件管理页，仅点击左侧小箭头展开 | 是（目录受保护） |
| `.floatsuite/repeater/*.http`（及工作区任意 `.http`） | HTTP 重放请求文件（二进制 Body 自动 `# @body-encoding base64`） | `TabKind::Repeater` | `repeater` 目录受保护，内部 `.http` 可编辑删除 |
| `.floatsuite/plugins/*.plugin/` | 工作区 QuickJS-NG 目录包插件（支持 `package.json` 入口或默认 `index.js`、相对 ESM/JSON 子模块、纯 JS `node_modules` 及 `floatsuite.bundle` 资源） | 可渲染目录：单击直接打开 `TabKind::Plugin` 纯渲染页，仅点击左侧小箭头展开编辑源码（自动隐藏 `node_modules/`） | 否 |

## Winc 风格界面与交互约定

视觉配色与尺寸对齐 Winc（浮岛主卡片 `#FFFFFF` / `#181C23`，侧栏纸面 `#FBFBFC` / `#1B1F27`，外框托盘 `#E8EBF0` / `#13161B`，卡片间距 `ISLAND_GAP = 6pt`）：

- **无灰条留白准则（全局视觉硬规则）**：
  - 浮岛卡片内部的各类工具栏、子面板顶栏（`history.flow` 筛选栏与 Request/Response 标题栏、`stream.proxy` 快捷条与队列列头、`Repeater` 标题栏、`Render` 信息栏、`SQLite` / `Plugin` / `TOML` 顶栏、浮动终端栏、侧栏底部 `~/.floatsuite` 折叠区等）**禁止铺灰色背景条**（不设 `bg(t.surface)` / `pane_hdr_bg` / `bar_bg`）。
  - 控件文字与图标直接落在纯白/纯深卡片底色（`t.background` / `sb_bg`）上，通过留白与 `1px` 细分隔线建立层级，按钮与图标默认透明，仅在鼠标悬停（hover）或选中态呈现柔和底色。
  - 侧栏底部全局区采用与 Winc「`> 大纲`」一致的单行折叠样式（细顶线 + 无底色 + 单行 `> ~/.floatsuite`），不额外堆叠标题行或灰底条。
- **侧栏行尾实时角标**：
  - 统一渲染在条目行尾右侧（不遮挡目录/插件左侧展开箭头），支持点击穿透：`stream.proxy` 显示拦截队列数（蓝色高亮）、`history.flow` 显示已抓包条数、`repeater` 显示 `.http` 数量、`*.plugin/` 由插件通过 `floatsuite.badge.set/clear` 自由控制（同步呈现在「置顶」与 `.floatsuite/plugins/`）。

- **左侧文件栏**（[sidebar.rs](../../crates/floatsuite-app/src/views/sidebar.rs)）：
  - 上区默认展开 `.floatsuite` 与 `.floatsuite/repeater`，细横线分隔下区项目文件树（跳过 `.git`、`target`、`node_modules`）。
  - **指定可渲染目录**（`RenderableDirKind`：`.floatsuite/config` → `TabKind::Settings`、`.floatsuite/plugins` → `TabKind::Plugins`、`*.plugin/` → `TabKind::Plugin`）默认折叠；**单击整行**直接选中并打开对应渲染视图，**仅点击左侧小箭头（或左右方向键）**才展开/折叠查看内部文件。
  - **普通文件夹**保持单击整行任意位置立即展开/折叠；**单击文件**直接打开对应视图；方向键仅浏览选中，不触发打开。
  - 支持 `Shift` 连续多选与 `Cmd/Ctrl` 离散多选（多选修饰键按下时不打开文件），右键菜单与拖拽移动支持批量操作。
  - **功能模块模式**（Files/Modules 切换）：使用与文件树一致的扁平 `ui.tree` 行（左对齐图标 + 标签、整行命中、悬停/选中底色，选中态随当前活动标签同步），列出 `Proxy` / `History` / `Plugins` 与 `Repeater 请求`（带计数）下的 `.http` 文件；不再放置「导出 CA 证书」行（导出统一走底部状态栏「CA 证书」与项目 `···` 菜单）。
  - 不再提供底部 `Proxy` 摘要区：代理启停、监听地址与 Intercept 开关统一收敛在 `stream.proxy` 顶部控制条与底部状态栏（`Proxy {addr}` 胶囊点击打开 Proxy 标签）。
  - **侧栏分隔条**（[mod.rs](../../crates/floatsuite-app/src/views/mod.rs)）：`6px` 隐形命中区（仅悬浮显示 `ResizeHorizontal` 光标），双击重置为 `240pt`，向左拖过最小宽度一半自动折叠并记忆折叠前宽度，同一次按住向右拖回可无缝展开。
- **实时文件同步**（[backend.rs](../../crates/floatsuite-app/src/backend.rs) `start_workspace_watch` + [state.rs](../../crates/floatsuite-app/src/state.rs) `sync_workspace_files_changed`）：
  - 工作区打开后后台每 250ms 轻量扫描 `(mtime, len)` 快照（跳过 `.git`、`target`、`node_modules`、符号链接、`history.flow*` 与 `*-wal`/`*-shm`/`*-journal` 临时文件），发现新增/修改/删除时发送 `BackendEvent::WorkspaceFilesChanged`。
  - 未修改（clean）的已打开文件 / `.http` Repeater 标签自动从磁盘重载对应内容；脏缓冲区（本地未保存编辑）不会被覆盖；`stream.proxy` 模板、`.floatsuite/config/*.toml` 热重载、工作区 `.plugin` / `.js` 插件重载与文件树刷新同步生效。
- **右侧标签栏**：
  - 统一承载 `history.flow`、`stream.proxy`、`Plugins`、SQLite 预览（`TabKind::Database`）、`.http`、`.chat`、普通文件与 `Terminal`；**所有标签页均支持右键重命名、固定与关闭**（固定标签移至左侧且禁止 `Mod+W` 关闭）。
  - Winc 风格扁平标签条：当前标签为实心圆角胶囊，非当前标签透明，相邻两个非当前标签之间绘制 `1×14pt` 细竖线；仅当前或悬停标签显示 `18×18` 圆形关闭按钮（`radius = 9.0`），非当前未悬停的脏标签显示 6px 修饰圆点，固定标签显示图钉按钮；文件标签按扩展名复用侧栏 `icon_for_file` 图标。
  - 标签溢出时不显示滚动条（`Scrollbar::Never`），切换当前标签时自动滚入视口；溢出时右侧 `+` 旁出现 `⌄`「全部标签页」下拉菜单，可列出并切换全部标签。
- **右侧 AI 助手面板**（[ai_sidebar.rs](../../crates/floatsuite-app/src/views/ai_sidebar.rs)、[markdown.rs](../../crates/floatsuite-app/src/views/markdown.rs)）：
  - 底部状态栏右侧 `切换 AI 面板` 按钮（位于底部终端与设置图标之间）、快捷键 `Mod+R`（macOS `⌘R` / Win·Linux `Ctrl+R`，终端聚焦时仅 macOS 生效以避免劫持 `Ctrl+R` 历史反查）或面板右上角 `收起 AI 面板` 控制显隐；打开时自动聚焦输入框；默认隐藏，默认宽度 `DEFAULT_AI_PANEL_WIDTH = 340pt`，最小 `280pt`，保底右侧主卡片 `320pt`。
  - 与左侧栏同款 Winc 浮岛卡片、`6px` 隐形分隔条（`ResizeHorizontal` 光标、拖拽改宽、越界自动折叠并保留宽度、同一次按住拖回可重现、双击重置默认宽度）与 `200ms ease-out` 横向滑入/滑出 + 淡入动画（`ai_panel_slide`）。
  - 极简单行顶栏（标题 + 新建会话 / 历史会话弹窗 / Agent 配置弹窗（`~/.floatsuite/agents/AGENTS.md` · `skills/` · `mcp.json`） / 清空 / AI 设置 / 收起；会话持久化在 `<workspace>/.floatsuite/chat/*.chat` JSONL 文件，重启工作区自动恢复上一个会话）+ 居中空态快捷指令 + 开放式对话流（用户紧凑右对齐气泡含圆角图片缩略图，AI 回复无外框排版）：支持 **SSE 流式输出**（兼容自动降级普通 JSON）与随时 `[停止]` 取消、**OpenAI Function Calling 工作区文件 Agent 工具与 MCP 工具**（内置 8 工具 + `~/.floatsuite/agents/mcp.json` 与受信任工作区 `.floatsuite/mcp.json` 的 stdio/Streamable HTTP `mcp__<server>__<tool>`，修改 `.floatsuite/plugins/*.plugin` 后自动刷新文件树与热重载插件，并在对话流内联展示工具调用卡片）、**Pi 对齐的项目 `AGENTS.md`/`CLAUDE.md` 自动加载与 Agent Skills**（`~/.floatsuite/agents/skills/` + 受信任工作区 `.floatsuite/skills/` & `.agents/skills/`，支持 `<available_skills>` 与 `/skill:<name>`）、可折叠思考过程（`reasoning_content` / `reasoning` + 耗时）、轻量 Markdown 渲染（可划选复制）与复用 `syntax.rs` 的 Winc 语法高亮代码块卡片（顶栏展示文件名与行数，底栏内置 `[复制]` 与 FloatSuite JS 插件 `[保存插件]`）。
  - 一体化底部浮动 Composer 卡片：支持 `[引用当前流量]` 附带当前 History / Proxy / Repeater 请求上下文、剪贴板 `Mod+V` 贴图与 `[添加图片]` 选图（最多 4 张、单张上限 4 MiB，缩略图预览并以 OpenAI 多模态 `image_url` 发送）、流式生成期间支持 `Enter` 排队待发（输入框上方队列胶囊，本轮结束后自动续发，支持单条「立即插队」与撤销）与 `Mod+Enter` / `[打断发送]` 立即打断当前输出并保留「已打断」半截内容后发送纠偏、内置紧凑模型选择弹窗（含 `GET {base_url}/models` 筛选与 `models.dev` + 内置离线模型库参数摘要）、推理强度弹出选择器，以及 `[发送 / 停止]` 按钮。
  - **Pi 对齐上下文自动压缩与 `/btw` 弹窗临时提问**：前置自动压缩按 `min(auto_compact_percent, contextWindow - 16384)` 触发（≥ 2 条即可触发），倒推保留 `20k` Token 尾部并追踪读写文件、迭代更新 6 节摘要，结果持久化 `compact_tokens_before`/`compact_tokens_after`/`compact_auto` 至 `.chat` JSONL；UI 以无关闭按钮的静音灰色工具步样式内联呈现压缩动画与 Token 变化（循环内自动压缩写入 `compact_context` 工具步）。`/` 菜单与输入框支持 `/btw <问题>`（流式生成期间亦可随时触发），在居中浮窗（`ai_btw_modal`）复用当前对话只读快照流式作答，不写入 `.chat` 历史且不调用工具。
- **统一设置标签页与键位方案**（[settings.rs](../../crates/floatsuite-app/src/views/settings.rs)、[actions.rs](../../crates/floatsuite-app/src/actions.rs)）：
  - 底部状态栏齿轮按钮、AI 面板设置按钮或快捷键 `Mod+,` 打开单例两栏 Winc 设置页（`TabKind::Settings`），左侧分组导航涵盖 `AI 助手` / `代理与 TLS` / `浏览器` / `工作台与快捷键` / `插件控制` / `关于与更新` 与源码直达，底层实时同步到 `~/.floatsuite/config/*.toml` 并在存在未保存 `.toml` 源码标签时提示防覆盖。
  - AI 设置页提供服务商快捷预设、原生 `.password()` 遮罩与显隐切换、`测试连接并拉取模型`（成功后立即刷新模型识别，绝不影响 Browser Console 状态）、可筛选/可输入的模型 `combobox`、实时跟随草稿模型识别的 `ai.model_info` 能力卡片（`models.dev` 剥离日期/预览后缀匹配 + 内置离线主流模型兜底 + 来源徽章 + 一键「自动填入下方参数」/「恢复自动 (0)」/「存为自定义配置」/「重新识别」）、自定义模型能力配置（按识别结果种子填充）、分段推理强度选择与折叠高级项。
  - 支持 `VS Code`（默认）与 `IntelliJ IDEA (Winc)` 双键位预设，设置页内嵌动态快捷键速查表。

## Winc 代码编辑器、`.toml` 与 `.plugin` 双模式编辑器

- **代码编辑器**（[file_editor.rs](../../crates/floatsuite-app/src/views/file_editor.rs)、[syntax.rs](../../crates/floatsuite-app/src/views/syntax.rs)）：
  - 无边框、无蓝色焦点环、无冗余路径顶栏，直接铺满主卡片。
  - 右对齐行号槽（点击选中整行）、`6px` 内缩圆角当前行高亮（浅色 `#F5F8FE` / 深色 `#222733`）、Winc 精确 Light/Dark 语法高亮（`TOML`/`JSON`/`JS`（含 `.plugin`）/`TS`/`Rust`/`Python`/`YAML`/`Shell`/`Markdown`/`HTTP`）。
  - 滚动遵循 `cpui` 累加语义（`scroll > 0` 向下，`scroll_x > 0` 向右）；横向滚动上限严格按最长行可视宽度钳位，未溢出时禁止横向滑动。
  - 底部状态栏左侧（无临时状态提示时）显示相对路径面包屑，右侧实时显示 `{行}:{列}`、`LF/CRLF`、`UTF-8`、`空格: 2` 与语言名称。
- **`.plugin` 渲染与源码双模式**（[plugin_page.rs](../../crates/floatsuite-app/src/views/plugin_page.rs)）：
  - 任意 `.plugin` 文件（以及工作区/全局 `plugins/` 目录下的 `.js` 插件）默认以 **渲染** 模式打开，顶部提供启停开关、刷新/清空会话状态、`渲染 | 源码` 切换与 `保存` 按钮。
  - 导出 `render(ctx)` 的插件异步渲染原生 Winc 声明式组件树并支持 `onEvent` 交互；未导出 `render` 的插件展示内置概览页；编译失败时展示错误诊断卡片与「切换到源码修复」入口；未保存在 `plugins/` 目录的 `.plugin` 提示加载位置并提供「切换到源码查看」。
- **`.toml` 编辑器与 `[meta]` + 扁平 `[layout]` 统一所见即所得引擎**（[toml_editor.rs](../../crates/floatsuite-app/src/views/toml_editor.rs)、[toml_meta.rs](../../crates/floatsuite-app/src/views/toml_meta.rs)、[settings.rs](../../crates/floatsuite-app/src/views/settings.rs)）：
  - **单一渲染引擎、零硬编码分叉**：`.floatsuite/config`（统一设置页 `TabKind::Settings`）左侧栏动态列出 `.floatsuite/config/*.toml`（内置 `ai`/`proxy`/`workbench`/`plugins` 及任意用户自定义 `.toml`），右侧与单点打开 `.floatsuite/config/*.toml` 复用完全同一套 `toml_editor` 引擎与 `TomlHostBridge`。所有标题、分组、快捷预设、宿主操作按钮与动态插槽均显式声明在 `.toml` 自身内，删改配置立即反映在页面上。
  - 扁平结构（写回磁盘永远整齐，不展开为深层 `[[a.b.c]]`）：
    - 页面信息 `[meta]`：`title`、`subtitle`、`description`、`badge` / `badge_tone`、`icon`、`notice`、`locked`、`auto_save`、`allow_add`、`allow_delete`、`show_keys`。
    - 页面排版 `[layout]`：`columns`（`1|2`）、`max_width`、`group_order`、`[layout.groups.<id>]`（`title`、`description`、`columns`、`collapsible`、`collapsed`、`items` 支持字段路径、`"@action:id|label|variant|icon"`、`"@slot:id"`）、`[layout.sections.<sec>]`。
    - 字段控件 `[layout.fields.<key>]` / `[layout.fields."sec.key"]` / `[layout.fields.<sec>.<key>]`：`label`、`description`、`placeholder`、`presets`（`["标签 | 值", ...]`）/`presets_label`/`presets_custom`、`widget`（`text`/`password`/`textarea`/`select`/`segmented`/`switch`/`ai_model`）、`options`（支持 `"标签 | 值"` 简写或 `{ value, label }`）、`unit`、`min`/`max`、`rows`、`mono`、`span`/`full_width`、`locked`/`required`、`default`（支持单字段与整页「恢复默认」）、`readonly`、`hidden`、`allow_delete`。
    - 防撞名：仅当 `[meta]`/`[layout]` 内所有键均属于 FloatSuite 规范键时才作为页面元数据隐藏并驱动渲染，否则保留为普通可编辑数据表；保存时原样保留 `[meta]` 与 `[layout]`。
- **只读 Winc SQLite 预览器**（[sqlite_viewer.rs](../../crates/floatsuite-app/src/views/sqlite_viewer.rs)、[sqlite_viewer.rs (core)](../../crates/floatsuite-core/src/sqlite_viewer.rs)）：
  - 单击工作区任意 `.db` / `.sqlite` / `.sqlite3` 文件（含 `.floatsuite/data/<plugin-id>/*.db`）打开 `TabKind::Database` 只读预览标签；所有查询在后台 blocking 线程池执行，强制 `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON` 并按单格 `256 KiB` 截断大字段。
  - 左侧展示表与视图清单（含精确行数），右侧顶部提供文件大小/只读标签、`数据 | 结构` 切换、搜索筛选与刷新按钮，数据视图支持分页浏览、选中行查看底部字段详情（自动 Pretty-Print JSON 单元格）以及一键复制单字段值或整行 JSON；结构视图展示列定义与原始 `CREATE TABLE` DDL。
