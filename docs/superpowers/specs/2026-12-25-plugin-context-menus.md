# FloatSuite 插件多级右键菜单注入设计

**日期**：2026-12-25  
**状态**：待审批  
**范围**：`floatsuite-plugin`、`floatsuite-app`（菜单树构建器、8 处右键视图注入、AI Prompt 与内置模板）

---

## 1. 意图与背景

目前 FloatSuite 仅在 History 列表行、Repeater 请求编辑框、侧栏文件 3 处支持 `manifest.actions` 扁平注入：
- 所有插件动作直接平铺在宿主右键菜单顶层，装 3~4 个插件后右键菜单会迅速膨胀杂乱；
- Proxy 拦截队列/报文编辑区、History 详情 Request/Response 区、Repeater 响应区、侧栏文件夹、代码编辑器均不支持插件右键注入；
- 插件无法按目标位置组织不同的层级，也无法在单个插件内部按子分类建立多级级联子菜单（如 `编解码 ▸ Base64 ▸ 解码`），更拿不到用户在报文或编辑器中划选的文本（`ctx.selection`）。

目标：**让插件能够安全、简洁地向 FloatSuite 各个右键位置注入动作，且不同位置默认采用贴合该区域密度的折叠层级，同时支持插件按目标位置自定义多级子菜单路径，100% 向后兼容现有 `manifest.actions`。**

---

## 2. 目标、非目标与反目标

### 目标
1. **9 个覆盖完整工作流的右键目标（`ActionTarget`）**：
   - `history`：History 流量列表行
   - `history.request`：History 详情区 Request 报文框（含 `ctx.selection`）
   - `history.response`：History 详情区 Response 报文框（含 `ctx.selection`）
   - `proxy`：Proxy 拦截队列行（`stream.proxy`）
   - `proxy.request`：Proxy 拦截详情 Request 编辑框（含 `ctx.selection`；支持 `replaceProxy` 或改写当前拦截请求）
   - `repeater`：Repeater 请求编辑框（含 `ctx.selection`；兼容旧 `"repeater"`）
   - `repeater.response`：Repeater 响应报文框（含 `ctx.selection`）
   - `file`：侧栏文件行（含 `ctx.file`）
   - `folder`：侧栏文件夹行（含 `ctx.folder`）
   - `editor`：Winc 代码编辑器画布（含 `ctx.file` 与 `ctx.selection`）
   *(共 10 个精确 target；同时为减少记忆负担，当插件仅写 `"proxy"` 时默认同时出现在 Proxy 队列行与 Proxy 请求编辑区，仅写 `"history"` 时出现在 History 列表行，仅写 `"repeater"` 时出现在 Repeater 请求区与工具栏「插件动作」下拉菜单。)*
2. **不同位置的自适应默认收纳层级**：
   - **高密度原生菜单区**（`history`、`proxy`、`file`、`folder`、`editor`）：原生操作已经很多，所有插件动作默认统一收进 **1 个顶层子菜单 `插件 ▸`**。其下按插件分组：
     - 某插件在该位置有 **1 个动作**且未声明子分组 `group`：直接显示 `插件名 · 动作标题`（少悬停一层）；
     - 某插件在该位置有 **多个动作**或声明了 `group`：折叠为二级子菜单 `插件名 ▸ ...`（支持内部再嵌套 `group` 路径）。
   - **专注调试报文区**（`repeater`、`repeater.response`、`proxy.request`、`history.request`、`history.response`）：原生右键项极少，默认**去掉外层 `插件 ▸` 外壳**，直接以插件名作为第一级（单动作直出 `插件名 · 动作标题`，多动作或带 `group` 显示 `插件名 ▸ ...`），常用调试操作少悬停一次。
3. **插件可按位置覆盖层级与多级路径**：
   - 保持 `manifest.actions` 现有字符串 `targets: ["history", "repeater"]` 100% 兼容。
   - 新增可选字段：
     - `group?: string | string[]`：默认子菜单路径（最大深度 3 层，如 `["编解码", "Base64"]`）；
     - `placement?: "auto" | "plugin_root" | "top"`：默认 `"auto"`（遵循上方按位置自适应规则）；`"plugin_root"` 强制放进 `插件 ▸` 下；`"top"` 在允许提权的位置放到当前菜单一级（受安全防滥用限制：在高密度主菜单区 `history`/`proxy`/`file`/`folder`/`editor` 下，单插件最多允许 2 个 `"top"` 项，超出自动回退进 `插件 ▸`，防止恶意插件刷屏主菜单）；
     - `targets` 同时支持混合写法（字符串 **或** 按目标覆盖对象）：
       ```js
       targets: [
         "history",
         { target: "repeater", group: ["签名", "HMAC"], placement: "top" },
         { target: "editor", group: ["转换"] }
       ]
       ```
     - `order?: number`（同级排序，默认 100，小者靠前）、`separatorBefore?: boolean`、`danger?: boolean`、`requiresSelection?: boolean`（在支持文本选区的目标 `history.request`/`history.response`/`proxy.request`/`repeater`/`repeater.response`/`editor` 上，无选区时置灰不可点以便用户发现；在不支持选区的行/目录目标 `history`/`proxy`/`file`/`folder` 上自动过滤隐藏，避免出现永远不可点的僵尸项；因此 `targets: ["proxy"]` + `requiresSelection: true` 会自动仅出现在 `proxy.request` 编辑区）。
4. **共享菜单树构建与 `cpui::Ui::submenu` 递归渲染器**：
   - 新增单一模块 `crates/floatsuite-app/src/views/plugin_menu.rs`（纯函数构建 `PluginMenuNode` 树 + 递归调用 `ui.submenu` / `ui.menu_item` / `ui.menu_separator`），所有 10 处右键菜单及 Repeater 工具栏插件下拉菜单复用同一套逻辑。
5. **非阻塞执行与 `ActionContext` 扩展**：
   - `ActionContext` 新增 `selection: Option<String>` 与 `folder: Option<ActionFolderData>`（`path`、`relative_path`、`name`）。
   - `ActionEffects` 新增 `replace_proxy: Option<RepeaterMutation>`（仅对 `proxy` / `proxy.request` 生效，直接修改当前拦截请求缓冲并标记 `editor_dirty = true`）。
   - `onAction` 继续全部在后台 QuickJS worker 池执行，绝不阻塞 `App::ui`。

### 非目标
- 不支持插件在右键弹出前同步执行 JS `when()` 回调（`App::ui` 严禁跑 JS，静态元数据 `targets` + `requiresSelection` 已足够覆盖 99% 场景）。
- 不允许插件隐藏、重排或覆盖 FloatSuite 原生菜单项（如“发送到 Repeater”“删除”）。
- 暂不接入标签页栏（Tab）与终端（Terminal）右键（若后续需要可直接按同一套 `ActionTarget` 扩展）。

### 反目标
- 装 5 个插件后，History / 侧栏右键菜单被 20 条扁平插件项撑爆；
- 单个插件声明深层嵌套（如 10 层 `group`）或循环结构导致菜单渲染溢出/卡死（硬上限：子菜单最大嵌套深度 4 层，单节点每层去重合并同名分组）；
- 停用某插件后，它的右键菜单项仍然出现。

---

## 3. 候选方案与选型

| 方案 | 做法 | 权衡 |
| --- | --- | --- |
| **方案 A（已选）** | 按位置自适应默认收纳（列表/文件树进 `插件 ▸`，报文区直接按插件分组）+ 插件可选 `group` / 按目标覆盖对象 | 兼顾整洁与高效，老插件零改动即生效，AI 与开发者都能轻松写出多级菜单 |
| 方案 B | 全站统一 `插件 ▸ 插件名 ▸ 动作` 两级 | 简单，但 Repeater 等高频调试区多悬停一层，且插件内部无法再建子分类 |
| 方案 C | 类 VS Code `contributes.menus` + `when` 表达式完全自定义 | 自由度最高，但配置复杂、AI 易写错、宿主主菜单易被破坏 |

---

## 4. 详细设计

### 4.1 `floatsuite-plugin` 契约与数据结构（`types.rs` / `quickjs.rs` / `manager.rs`）

1. **`ActionTarget` 扩展**：
   ```rust
   pub enum ActionTarget {
       History,
       HistoryRequest,
       HistoryResponse,
       Proxy,
       ProxyRequest,
       Repeater,
       RepeaterResponse,
       File,
       Folder,
       Editor,
   }
   ```
   JS 字符串映射（大小写不敏感）：
   `"history"`, `"history.request"`, `"history.response"`, `"proxy"`, `"proxy.request"`, `"repeater"`, `"repeater.request"`（别名映射到 `Repeater`）, `"repeater.response"`, `"file"`, `"folder"`, `"editor"`。

2. **`ActionPlacement` 与按目标绑定 `ActionTargetBinding`**：
   ```rust
   #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
   #[serde(rename_all = "snake_case")]
   pub enum ActionPlacement {
       #[default]
       Auto,
       PluginRoot,
       Top,
   }

   #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
   pub struct ActionTargetBinding {
       pub target: ActionTarget,
       #[serde(default)]
       pub group: Option<Vec<String>>,       // 覆盖 action 级默认 group
       #[serde(default)]
       pub placement: Option<ActionPlacement>, // 覆盖 action 级默认 placement
       #[serde(default)]
       pub title: Option<String>,            // 可选按位置定制标题
       #[serde(default)]
       pub order: Option<i32>,
   }
   ```
   `PluginActionSpec` 扩展字段（均带 `#[serde(default)]`，保持兼容）：
   - `id: String`
   - `title: String`
   - `targets: Vec<ActionTarget>`（保留供快速过滤，包含所有绑定 target）
   - `bindings: Vec<ActionTargetBinding>`（完整保留每个 target 的覆写配置）
   - `group: Vec<String>`（最多截断保留 3 级非空段）
   - `placement: ActionPlacement`（默认 `Auto`）
   - `order: i32`（默认 `100`）
   - `danger: bool`
   - `separator_before: bool`
   - `requires_selection: bool`

   当插件只声明 `"proxy"` 而未单独声明 `"proxy.request"` 时，`PluginManager::actions_for_target(ActionTarget::ProxyRequest)` 会同时匹配绑定了 `ProxyRequest` 和 `Proxy` 的动作（如果同一个 action 同时声明了两者，优先采用 `ProxyRequest` 绑定，不重复显示）。

3. **`ActionContext` 与 `ActionEffects` 扩展**：
   - `ActionContext` 新增：
     - `selection: Option<String>`（注入到 JS `ctx.selection`；无选区时为 `null`）
     - `folder: Option<ActionFolderData>`（注入到 JS `ctx.folder = { path, relativePath, name }`）
   - `ActionEffects` 新增：
     - `replace_proxy: Option<RepeaterMutation>`（JS 返回 `{ replaceProxy: { headers?, body?, method?, path?, query?, autoContentLength? } }`，仅在触发源为 `Proxy` / `ProxyRequest` 时生效）。
     - **并发与队列行选中语义（工程裁决）**：`BackendEvent::PluginActionFinished` 携带触发时的 `proxy_req_id: Option<u64>`。回调返回时：
       1. 若 `req_id` 已放行/丢弃（不在 `app.proxy.queue` 中）：跳过 `replaceProxy` 并提示「目标拦截请求已放行或丢弃」（其余副作用如 `notify`/`copy`/`openRepeater` 仍正常执行）；
       2. 若 `app.proxy.editor_req_id == Some(req_id)`：直接将变更应用到当前 Proxy 编辑器缓冲并置 `editor_dirty = true`；
       3. 若触发的是未选中的队列行：当当前编辑器无未保存修改（`!editor_dirty`）时自动选中该行再应用 `replaceProxy`（用户立即可见修改结果）；若当前编辑器已有未保存修改（`editor_dirty`），不覆盖用户草稿，跳过 `replaceProxy` 并给出状态提示。
   - 保持清晰语义：仅 `replaceProxy` 改 Proxy、`replaceRepeater` 改 Repeater，互不串改。

### 4.2 菜单树构建与渲染（`crates/floatsuite-app/src/views/plugin_menu.rs`）

1. **输入**：
   - `target: ActionTarget`
   - `actions: &[(String, String, PluginActionSpec)]`（已按插件 `priority` 升序、启用且已加载过滤）
   - `has_selection: bool`（仅对支持选区的 target 有效，决定 `requires_selection` 项是否置灰）
2. **默认层级策略（`is_dense_host_menu(target)`）与防刷屏配额（工程裁决）**：
   - **高密度区**（`History | Proxy | File | Folder | Editor`）：
     - `Auto` 与 `PluginRoot` → 根节点路径前缀 `["插件"]`；
     - `Top` → 无前缀，直接放在主菜单分隔线后。
   - **报文调试区**（`Repeater | RepeaterResponse | ProxyRequest | HistoryRequest | HistoryResponse`）：
     - `Auto` → 不加 `["插件"]` 外壳，直接按插件节点展开；
     - `PluginRoot` → 强制加 `["插件"]` 外壳；
     - `Top` → 直接平铺到顶层（不包插件名子菜单）。
   - **`Top` 配额按“单插件占用的顶层菜单槽位数”计数（上限 2 个）**：
     - 无 `group` 的动作每个占 1 个槽位（`TopSlotKey::Action(action_id)`）；
     - 带 `group` 的动作按第一级分组名占 1 个槽位（`TopSlotKey::Group(group[0])`），同插件放在同一 `group: ["编解码"]` 下的多个动作只占 1 个顶层槽位，不会被拆散；
     - 超出前 2 个槽位的 `Top` 项自动回退至 `["插件"]`（高密度区）或插件子菜单（调试区）。
   - **不支持选区目标的 `requiresSelection` 过滤**：`ActionTarget::supports_selection()` 对 `History | Proxy | File | Folder` 返回 `false`，构建菜单树前直接过滤 `requires_selection == true` 的动作；对支持选区的目标保留显示，并在 `!has_selection` 时置灰。
3. **单动作折叠优化（去冗余悬停）**：
   - 当某插件在某一分组下**只有一个最终动作且该动作没有 `group` 子路径**时：
     - 不再套一层只有 1 个子项的 `<插件名> ▸ <动作>`，而是直接显示单行菜单项 `"{plugin_name} · {title}"`（带 `IconName::Plug`）！
     - 若该插件有 >= 2 个动作，或声明了 `group` 子路径，则显示子菜单 `<插件名> ▸ ...`，其下按 `group` 合并构建同名子菜单（如 `编解码 ▸ Base64 ▸ ...`）。
   - **跨插件同名顶层分类**：在 `Auto` 下，每个插件各自在 `<插件名>` 下建 `group` 子菜单，互不污染；但若插件使用 `placement: "top"` + `group: ["编解码"]`，同名 `group` 会自动合并到同一个 `编解码 ▸` 子菜单下，方便多个插件协作！
4. **安全深度与排序**：
   - 子菜单递归深度硬上限 4 层（超出部分扁平挂载在第 4 层，保证不栈溢出、不超出屏幕）；
   - 同级节点按 `(order, 声明顺序)` 稳定排序；
   - `separatorBefore: true` 在当前层前插入 `ui.menu_separator()`（若该项是所在层第一项则忽略，避免顶部出现孤立横线）。
5. **UI 触发与返回值**：
   - `show_plugin_menu_items(ui, target, actions, has_selection) -> Option<PluginMenuInvocation>`
   - 调用方只需在各自 `ui.context_menu(&resp).children(|ui| { ... })` 中插入 3 行代码，即可获得完整多级级联子菜单！

### 4.3 各视图接入细节

| 视图文件 | 接入位置 | 目标 `ActionTarget` | 传入 `ActionContext` |
| --- | --- | --- | --- |
| `views/history.rs` | 列表行右键 | `History` | `request` + `response`（异步查 SQLite 详情） |
| `views/history.rs` | 详情 Request 文本框右键 | `HistoryRequest` | `request` + `response` + `selection`（`ui.text_selection`） |
| `views/history.rs` | 详情 Response 文本框右键 | `HistoryResponse` | `request` + `response` + `selection`（`ui.text_selection`） |
| `views/proxy.rs` | 拦截队列行右键 | `Proxy` | 当前拦截请求 `request` |
| `views/proxy.rs` | 拦截详情 Raw / Head 文本框右键 | `ProxyRequest` | 当前编辑态请求 `request` + `selection` |
| `views/repeater.rs` | 请求报文 / 请求头文本框右键 & 工具栏下拉 | `Repeater` | 当前 Repeater `request` + 最近 `response` + `selection` |
| `views/repeater.rs` | 响应报文文本框右键 | `RepeaterResponse` | 当前 Repeater `request` + 最近 `response` + `selection` |
| `views/sidebar.rs` | 文件行右键 | `File` | `file`（后台读取字节，受上限保护） |
| `views/sidebar.rs` | 文件夹行右键 | `Folder` | `folder`（`path` / `relative_path` / `name`） |
| `views/file_editor.rs` | 代码编辑器画布右键 | `Editor` | `file`（当前缓冲区文本）+ `selection`（当前划选文本） |

*注：Repeater 请求框 / 响应框与 History 详情框即使当前没有插件动作，也应保留基础右键或仅在有菜单项时弹出；具体做法：History 详情框与 Repeater 响应框已有只读/可编辑 `textarea`，挂载 `ui.context_menu` 时内置基础「复制」（有选区复制选区、无选区复制全文）+ 分割线 + 插件菜单项，让右键交互始终完整自然。*

### 4.4 内置模板、AI 提示词与文档同步
- `crates/floatsuite-plugin/src/templates.rs`：
  - `api-signer.plugin`：为 `sign_in_repeater` / `copy_signature` 增加 `proxy` 目标与分组示例；
  - `secret-scanner-decoder.plugin`：用 `group: ["编解码"]` 与 `group: ["导出脚本"]` 展示二级子菜单，同时挂入 `history.response` / `repeater.response` / `editor`（带 `requiresSelection: true` 支持选中任意 Base64 文本右键一键解码）。
- `crates/floatsuite-app/src/state.rs`：`AI_SYSTEM_PROMPT` 补充 10 个右键 target、`group` 多级分组、`placement`、`requiresSelection`、`ctx.selection`、`ctx.folder` 与 `replaceProxy`。
- `.agents/specs/plugins.md` 同步更新右键菜单规范。

---

## 5. 测试与验证计划

1. **`floatsuite-plugin` 单元测试**：
   - `quickjs.rs` / `manager.rs`：解析旧格式字符串 `targets`、新对象覆写 `targets`、`group` 字符串/数组、深度截断（>3）、`placement`/`order`/`danger`/`requiresSelection`、`Proxy` 回退到 `ProxyRequest` 去重、以及 `ctx.selection` / `ctx.folder` / `replaceProxy` 往返。
2. **`floatsuite-app` 单元测试（`plugin_menu.rs`）**：
   - 验证高密度区默认收进 `插件 ▸`、调试区默认去外壳；
   - 验证单动作直出 `插件名 · 动作` vs 多动作展开子菜单；
   - 验证 `group` 多级合并、`placement: "top"` 每插件最多 2 项防刷屏回退、`order` 排序、孤立 `separatorBefore` 消除、4 层深度上限保护。
3. **`cpui-test::Harness` 行为测试（`workbench_harness.rs`）**：
   - History 行右键验证「插件 ▸」子菜单收纳并能悬停/展开触发多级子菜单动作；
   - Repeater 请求/响应右键验证免外层「插件 ▸」直接分组触发，且选区 `ctx.selection` 传给 `onAction`；
   - Proxy 拦截队列行右键触发 `replaceProxy` 改写当前拦截请求并标记 dirty；
   - 侧栏文件夹右键触发 `ActionTarget::Folder` 与代码编辑器右键触发 `ActionTarget::Editor`（含 `selection`）。
4. 全量执行 `cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings`、`cargo test --workspace`。
