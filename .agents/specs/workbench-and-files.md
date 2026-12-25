# 工作台、文件优先模型与编辑器规范

## 文件优先的工作区结构

打开任意本地目录即成为工作区，FloatSuite 产生的数据全部集中落在 `<workspace>/.floatsuite/` 内，不污染用户项目根目录（实现见 [workspace.rs](../../crates/floatsuite-core/src/workspace.rs)）：

| 路径 | 角色 | 默认打开方式 | 受保护 |
| --- | --- | --- | --- |
| `.floatsuite/stream.proxy` | 代理拦截流入口（文件内容保存空闲态使用说明模板，`{{HTTPS_PROXY_CMD}}` / `{{ROOT_CA_PATH}}` 由 Proxy 视图替换为实时值；旧占位注释自动升级） | `TabKind::Proxy`（Burp 风格拦截队列） | 是 |
| `.floatsuite/history.flow` | SQLite WAL 流量历史库（自动迁移旧版 `history.db`） | `TabKind::History` | 是 |
| `.floatsuite/config/proxy.toml` | 代理监听、拦截开关与 TLS 校验配置 | `.toml` 可视化 / 源码双模式，保存或外部改写后热加载 | 目录受保护 |
| `.floatsuite/config/plugins.toml` | 禁用插件 ID 列表 | `.toml` 可视化 / 源码双模式，热加载 | 目录受保护 |
| `.floatsuite/config/workbench.toml` | 键位预设与恢复标签页（自动迁移旧版 `config.toml`） | `.toml` 可视化 / 源码双模式，热加载 | 目录受保护 |
| `.floatsuite/config/ai.toml` | AI 助手配置（`base_url` / `api_key` / `model` / `max_tokens` / `reasoning_effort` / `models_dev_url`） | `.toml` 可视化 / 源码双模式，热加载 | 目录受保护 |
| `.floatsuite/repeater/*.http`（及工作区任意 `.http`） | HTTP 重放请求文件（二进制 Body 自动 `# @body-encoding base64`） | `TabKind::Repeater` | 否 |
| `.floatsuite/plugins/*.js` | 工作区单文件 QuickJS-NG 插件（覆盖同名全局插件） | Winc 代码编辑器（保存自动重载插件） | 否 |

## Winc 风格界面与交互约定

视觉配色与尺寸对齐 Winc（浮岛卡片 `#FFFFFF` / `#181C23`，外框托盘 `#F1F2F5` / `#101318`，卡片间距 `ISLAND_GAP = 6pt`）：

- **左侧文件栏**（[sidebar.rs](../../crates/floatsuite-app/src/views/sidebar.rs)）：
  - 上区默认展开 `.floatsuite`，细横线分隔下区项目文件树（跳过 `.git`、`target`、`node_modules`）。
  - **单击文件夹**（整行任意位置，不仅限于箭头）立即展开/折叠；**单击文件**直接打开对应视图；方向键仅浏览选中，不触发打开。
  - 支持 `Shift` 连续多选与 `Cmd/Ctrl` 离散多选（多选修饰键按下时不打开文件），右键菜单与拖拽移动支持批量操作。
  - **功能模块模式**（Files/Modules 切换）：使用与文件树一致的扁平 `ui.tree` 行（左对齐图标 + 标签、整行命中、悬停/选中底色，选中态随当前活动标签同步），列出 `Proxy` / `History` / `Plugins` 与 `Repeater 请求`（带计数）下的 `.http` 文件；不再放置「导出 CA 证书」行（导出统一走底部状态栏「CA 证书」与项目 `···` 菜单）。
  - 不再提供底部 `Proxy` 摘要区：代理启停、监听地址与 Intercept 开关统一收敛在 `stream.proxy` 顶部控制条与底部状态栏（`Proxy {addr}` 胶囊点击打开 Proxy 标签）。
  - **侧栏分隔条**（[mod.rs](../../crates/floatsuite-app/src/views/mod.rs)）：`6px` 隐形命中区（仅悬浮显示 `ResizeHorizontal` 光标），双击重置为 `240pt`，向左拖过最小宽度一半自动折叠并记忆折叠前宽度，同一次按住向右拖回可无缝展开。
- **实时文件同步**（[backend.rs](../../crates/floatsuite-app/src/backend.rs) `start_workspace_watch` + [state.rs](../../crates/floatsuite-app/src/state.rs) `sync_workspace_files_changed`）：
  - 工作区打开后后台每 250ms 轻量扫描 `(mtime, len)` 快照（跳过 `.git`、`target`、`node_modules`、符号链接与 `history.flow*`），发现新增/修改/删除时发送 `BackendEvent::WorkspaceFilesChanged`。
  - 未修改（clean）的已打开文件 / `.http` Repeater 标签自动从磁盘重载对应内容；脏缓冲区（本地未保存编辑）不会被覆盖；`stream.proxy` 模板、`.floatsuite/config/*.toml` 热重载、工作区 `.js` 插件重载与文件树刷新同步生效。
- **右侧标签栏**：
  - 统一承载 `history.flow`、`stream.proxy`、`Plugins`、`.http`、普通文件与 `Terminal`；**所有标签页均支持右键重命名、固定与关闭**（固定标签移至左侧且禁止 `Mod+W` 关闭）。
  - Winc 风格扁平标签条：当前标签为实心圆角胶囊，非当前标签透明，相邻两个非当前标签之间绘制 `1×14pt` 细竖线；仅当前或悬停标签显示 `18×18` 圆形关闭按钮（`radius = 9.0`），非当前未悬停的脏标签显示 6px 修饰圆点，固定标签显示图钉按钮；文件标签按扩展名复用侧栏 `icon_for_file` 图标。
  - 标签溢出时不显示滚动条（`Scrollbar::Never`），切换当前标签时自动滚入视口；溢出时右侧 `+` 旁出现 `⌄`「全部标签页」下拉菜单，可列出并切换全部标签。
- **右侧 AI 助手面板**（[ai_sidebar.rs](../../crates/floatsuite-app/src/views/ai_sidebar.rs)）：
  - 顶部标签栏 `切换 AI 面板` 按钮或面板右上角 `收起 AI 面板` 控制显隐；默认隐藏，默认宽度 `DEFAULT_AI_PANEL_WIDTH = 340pt`，最小 `280pt`，保底右侧主卡片 `320pt`。
  - 与左侧栏同款 Winc 浮岛卡片、`6px` 隐形分隔条（`ResizeHorizontal` 光标、拖拽改宽、越界自动折叠并保留宽度、同一次按住拖回可重现、双击重置默认宽度）与 `200ms ease-out` 横向滑入/滑出 + 淡入动画（`ai_panel_slide`）。
  - 打开面板时自动请求 `GET {base_url}/models`（Bearer 鉴权、30s 超时）填充 `AI 模型选择` 下拉框并支持刷新/重试；模型切换或配置改动时查询 `models.dev`（`models_dev_url`，后端按 URL 缓存目录，匹配时优先同 `api` host 的 provider，其次用 provider id/name 命中 host 标签（覆盖 OpenAI 等省略 `api` 的条目），再回退精确/canonical id），展示上下文/输出上限、价格、输入模态、温度/工具调用/推理能力。
  - 自动填写参数：未设置或仍为自动值时按 `limit.output` 填充 `max_tokens`（手动改小则保留、超出则钳制）；有 `reasoning_options`（`type = "effort"`）时自动选择默认档位（优先 `medium` → `high` → 首个非 `none` → 首个）并提供推理档位按钮（关闭/极低/低/中/高/最高），切换即写回 `ai.toml`；无推理能力时清空不兼容的 `reasoning_effort`。请求体按需附带 `max_tokens` 与 `reasoning_effort`。
  - 聊天记录气泡（用户/助手分色）+ 未配置 API Key 提示与「配置 ai.toml」入口 + 多行输入框与发送按钮；检测到 AI 回复中的 ```` ```js ```` 插件代码块（首行 `// plugin: name.js` 指令）后显示「保存为插件并热重载」，写入 `.floatsuite/plugins/`（文件名净化、重名自动 `-2` 递增）、打开编辑并热重载。
- **键位方案**（[actions.rs](../../crates/floatsuite-app/src/actions.rs)）：
  - 支持 `VS Code`（默认）与 `IntelliJ IDEA (Winc)` 双预设，可在底部设置弹窗或 `workbench.toml` 切换并实时生效。

## Winc 代码编辑器与 `.toml` 双模式编辑器

- **代码编辑器**（[file_editor.rs](../../crates/floatsuite-app/src/views/file_editor.rs)、[syntax.rs](../../crates/floatsuite-app/src/views/syntax.rs)）：
  - 无边框、无蓝色焦点环、无冗余路径顶栏，直接铺满主卡片。
  - 右对齐行号槽（点击选中整行）、`6px` 内缩圆角当前行高亮（浅色 `#F5F8FE` / 深色 `#222733`）、Winc 精确 Light/Dark 语法高亮（`TOML`/`JSON`/`JS`/`TS`/`Rust`/`Python`/`YAML`/`Shell`/`Markdown`/`HTTP`）。
  - 滚动遵循 `cpui` 累加语义（`scroll > 0` 向下，`scroll_x > 0` 向右）；横向滚动上限严格按最长行可视宽度钳位，未溢出时禁止横向滑动。
  - 底部状态栏左侧（无临时状态提示时）显示相对路径面包屑，右侧实时显示 `{行}:{列}`、`LF/CRLF`、`UTF-8`、`空格: 2` 与语言名称。
- **`.toml` 可视化与源码双模式**（[toml_editor.rs](../../crates/floatsuite-app/src/views/toml_editor.rs)）：
  - 任意 `.toml` 文件默认以 **可视化** 模式打开，顶部提供 `可视化 | 源码` 切换与 `保存` 按钮，双向实时同步 `file.content`；TOML 解析失败时提供一键切回源码修复。
  - `.floatsuite/config/{proxy,plugins,workbench,ai}.toml` 渲染带说明的专用表单（`ai.toml` 提供 `base_url` / `model` / `api_key` / `max_tokens` / `reasoning_effort` / `models_dev_url` 字段），保存后触发配置热重载；通用 `.toml` 递归渲染顶层字段、`[section]` 卡片与“添加配置项”行。
