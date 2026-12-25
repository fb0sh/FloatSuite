# FloatSuite 插件 SQLite 持久化存储（`data.db`）与内置 SQLite 预览器设计

**日期**：2026-12-25  
**状态**：待审批  
**范围**：`floatsuite-core`、`floatsuite-plugin`、`floatsuite-app`（工作区 `data.db`、全局 `global-data.db`、内置只读 SQLite 预览标签页、AI Prompt 与模板同步）

---

## 1. 意图与背景

目前插件的 `fs.state` 仅存于内存，关闭应用或切换工作区后，插件积累的站点指纹、探测历史、配置参数全部丢失；同时也没有跨项目复用的全局存储空间。

按照 FloatSuite「项目数据严格落在当前工作区 `.floatsuite/`、全局数据落在用户全局目录、文件优先且开箱可见」的原则，采用 **方案 B（SQLite 统一托管）+ 内置 SQLite 预览器**：
1. **当前工作区项目数据**：统一落盘到 `<workspace>/.floatsuite/data.db`（SQLite WAL），与 `history.flow`、`stream.proxy` 并列，项目间完全隔离，绝不污染工作区外路径。
2. **全局配置与全局数据**：统一落盘到 `<config_dir>/global-data.db`（SQLite WAL，与 `ca/`、`recent.json`、`plugins/` 同级），供跨项目复用的字典、偏好、通用规则使用。
3. **内置 Winc SQLite 预览器**：点开 `.floatsuite/data.db`（或工作区中任意 `.db` / `.sqlite` / `.sqlite3` 文件）直接渲染原生的 Winc SQLite 数据浏览标签页，替代无法阅读的二进制文本乱码。

---

## 2. 目标、非目标与反目标

### 目标
1. **零改动升级现有 `fs.state` 为工作区持久化**：
   - 保持现有 `fs.state.get / set / delete / clear / keys / push` 同步 JS API 与 2 MiB 单插件配额不变；
   - 打开工作区时，`PluginStateStore` 自动绑定 `<workspace>/.floatsuite/data.db`（`plugin_kv` 表），从磁盘加载既有数据并在写入时持久落盘；
   - 未打开工作区时自动退化为内存态，切换/关闭工作区时切换回新工作区的 `data.db`（绝不串工作区数据）。
2. **新增全局存储 `fs.global`**：
   - 与 `fs.state` 完全一致的 API（`get / set / delete / clear / keys / push`，2 MiB 单插件配额），持久化到 `<config_dir>/global-data.db`（`plugin_kv` 表）；
   - 不论是否打开工作区均可用，跨项目共享。
3. **新增结构化插件历史记录 `fs.records`（及 `fs.globalRecords`）**：
   - 基于同一 `data.db` / `global-data.db` 中的 `plugin_records` 表（SQLite WAL，按 `plugin_id` 严格隔离）；
   - **JS 接口契约（`fs.records` / `fs.globalRecords`，工程裁决）**：
     - `append(record)`：入参 `{ kind?, host?, path?, title?, summary?, tags?: string[], data?: any }`（`data` 省略时默认 `{}`），返回自增 `id: number`；
     - `query(opts?)`：入参 `{ search?, kind?, host?, tag?, limit?, offset?, order?: "desc" | "asc" }`（`limit` 默认 `50`、钳位 `1..=500`；`kind`/`tag` 精确区分大小写、`host` 精确忽略大小写、`search` 跨文本列模糊子串匹配），返回 `Record[]` 数组；
     - `count(opts?)`：按相同条件返回匹配总数 `number`；
     - `get(id)`：返回单条 `Record | null`（不存在或属于其他插件时返回 `null`）；
     - `delete(id)`：删除本插件名下该条记录，返回 `boolean`；
     - `clear()`：清空本插件全部历史记录，返回删除行数 `number`；
     - 返回的 `Record` 结构统一为 camelCase：`{ id, createdAt (Unix ms), kind, host, path, title, summary, tags: string[], data }`（`data` 自动反序列化为 JS 值，隐藏 `plugin_id`）。
   - 写入/删除同样触发 `StateChangeSink`，正在打开的 `.plugin` 页面自动刷新；
   - 单插件上限 **50,000 条**（超出时自动淘汰最旧记录，防止单插件无限写盘爆容量），单条序列化载荷上限 **256 KiB**；
   - `fs.records` 严格要求当前已打开工作区（无工作区时抛出清晰错误 `"fs.records requires an open workspace"`，绝不静默写到全局或临时目录）。
4. **内置 Winc SQLite 预览标签页（`TabKind::Database(u64)`）**：
   - 在侧栏点开 `.floatsuite/data.db` 或任意 `.db` / `.sqlite` / `.sqlite3` 文件时，自动打开专用 SQLite 预览标签页（图标 `IconName::Database`）；
   - 左侧栏：表/视图列表（显示表名与精确行数，点击切换表；支持切换「数据 | 结构 DDL」）；
   - 顶部工具栏：跨文本列实时搜索（防抖）、分页控件（上一页 / 第 N 页共 M 页 / 下一页，每页 100 行）、手动刷新按钮、只读标识徽标；
   - 主区域：列宽自适应表格（`BLOB` 显示 `<BLOB N B>`，`NULL` 灰显 `NULL`，长文本截断）；点击任意行在下方详情区展示整行字段键值表，自动识别 JSON 字符串做缩进美化并支持一键复制单字段或整行 JSON；
   - 全程使用只读模式（`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`）并在后台阻塞线程池执行查询，绝不阻塞 `App::ui`，也绝不会误改用户打开的任意第三方 `.db` 文件。
5. **工作区元数据保护与文件树卫生**：
   - `<workspace>/.floatsuite/data.db` 在打开工作区时自动创建并纳入受保护元数据（与 `history.flow` / `stream.proxy` 同级，不可删除/重命名）；
   - `data.db-wal` / `data.db-shm` 在侧栏文件树中隐藏，且在后台文件监听器中忽略（避免每次插件写入触发全树重扫）。

### 非目标
- 首期 SQLite 预览器为**只读浏览**，不提供任意 SQL 写语句执行或单元格直接改库（插件数据修改通过插件自身页面/动作完成）。
- 不允许插件直接访问其他插件的 `plugin_id` 命名空间，也不允许插件传入任意 SQL 语句或文件系统路径操作 `data.db`。
- 不自动把插件 `fs.records` 混写入主抓包库 `history.flow`（保持抓包原始流量与插件分析数据职责分离）。

### 反目标
- 切换工作区后旧项目的 `fs.state` 或 `fs.records` 泄漏到新项目；
- 在 `App::ui` 中直接打开 SQLite 连接或同步跑 `SELECT` 导致界面卡顿；
- 侧栏里出现大量 `data.db-wal` / `data.db-shm` 临时文件或文件监听陷入刷新死循环；
- 打开损坏的或非 SQLite 格式的 `.db` 文件导致应用崩溃（应展示友好错误卡片）。

---

## 3. 候选方案与选型

| 方案 | 做法 | 权衡 |
| --- | --- | --- |
| 方案 A | JSON 存 KV + SQLite 存历史 | JSON 可直接文本编辑，但每个插件会多出独立文件、存在双存储一致性与防抖写盘复杂度 |
| **方案 B（已选）** | **工作区单文件 `data.db` + 全局单文件 `global-data.db`（SQLite WAL）+ 内置 Winc SQLite 预览器** | 文件极简干净（与 `history.flow` 风格一致）、事务原子可靠、无防抖丢数据风险，且内置 SQLite 预览器同时惠及工作区任意 `.db/.sqlite` 文件 |
| 方案 C | 纯 JSON / JSONL 文件 | 无 SQLite 依赖，但海量历史记录检索、分页、删除性能差 |

---

## 4. 详细设计

### 4.1 SQLite Schema 与存储层（`crates/floatsuite-core/src/plugin_data.rs`）

新建 `PluginDataStore`（线程安全 `Mutex<Connection>`，复用 `rusqlite` WAL 模式、`busy_timeout = 5s`、`synchronous = NORMAL`）：

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;

CREATE TABLE IF NOT EXISTS plugin_kv (
    plugin_id  TEXT NOT NULL,
    key        TEXT NOT NULL,
    value_json TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (plugin_id, key)
);

CREATE TABLE IF NOT EXISTS plugin_records (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    plugin_id   TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    kind        TEXT NOT NULL DEFAULT '',
    host        TEXT NOT NULL DEFAULT '',
    path        TEXT NOT NULL DEFAULT '',
    title       TEXT NOT NULL DEFAULT '',
    summary     TEXT NOT NULL DEFAULT '',
    tags        TEXT NOT NULL DEFAULT '',   -- JSON string array or comma-delimited normalized tags
    data_json   TEXT NOT NULL DEFAULT '{}'
);

CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_id
    ON plugin_records (plugin_id, id DESC);
CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_kind
    ON plugin_records (plugin_id, kind, id DESC);
CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_host
    ON plugin_records (plugin_id, host COLLATE NOCASE, id DESC);
```

- **配额与安全**：
  - `plugin_kv`：单 `plugin_id` 累计 `SUM(size_bytes) <= 2 MiB`（与现有一致）；
  - `plugin_records`：单条 `data_json` + 文本字段 `<= 256 KiB`；插入后若该 `plugin_id` 总条数超过 `50_000`，在同事务内删除最旧的多余记录；
  - `tags` 以 JSON 数组字符串存储（如 `["shiro","default-key"]`），按 `tag` 筛选时做精确元素匹配（避免子串误匹配）；
  - `search` 使用 `LIKE ? ESCAPE '\'`（复用 `storage.rs` 的转义逻辑），检索 `host`、`path`、`title`、`summary`、`tags`、`data_json`。
- **路径与隔离**：
  - 工作区库：`<workspace>/.floatsuite/data.db`（`Workspace::data_db_path(&self) -> PathBuf`）；
  - 全局库：`<config_dir>/global-data.db`（`BackendBridge::global_data_db_path(&self) -> PathBuf`）。

### 4.2 插件运行时集成（`crates/floatsuite-plugin/src/host_api.rs` / `manager.rs`）

1. **`PluginStateStore` 升级为写穿式 SQLite + 内存缓存（工程裁决）**：
   - `attach_workspace_store(Option<Arc<PluginDataStore>>)`：
     - 切换工作区时清空内存态，若新工作区提供了 `PluginDataStore`，从 `plugin_kv` 恢复各插件键值并递增 revision；
     - `fs.state.set / delete / clear / push` 采用**先写 SQLite、成功后再更新内存缓存**的严格写穿顺序（磁盘满或 IO 失败时抛出 JS Error，保证缓存与 `data.db` 永不静默分叉）；未打开工作区时仅写内存态；
     - `clear_plugin_state(plugin_id)`（插件页「清空状态」按钮）同时清空内存缓存与 `workspace_store` 中该插件的 `plugin_kv`（保留 `plugin_records`，历史记录由插件自身 `fs.records.clear()` 控制）。
   - `attach_global_store(Option<Arc<PluginDataStore>>)`：
     - 启动时 `BackendBridge::new` 保持不可失败（infallible）：若 `<config_dir>/global-data.db` 无法打开，仅记录告警并优雅降级（`fs.global` 退化为内存态，`fs.globalRecords` 抛出清晰错误，绝不阻塞启动）；
     - 支撑 `globalThis.fs.global`（与 `fs.state` 同接口：`get / set / delete / clear / keys / push`）及 `globalThis.fs.globalRecords`（`append / query / count / get / delete / clear`）。
   - **工作区 `data.db` 初始化与容错（工程裁决）**：
     - `Workspace::open` 保持纯文件系统职责（不直接开 SQLite），与 `history.flow` 一致，由 `BackendBridge::open_workspace_store` 打开 `PluginDataStore::open(&ws.data_db_path())` 并在树刷新时呈现 `.floatsuite/data.db`；
     - 若 `data.db` 损坏或不可写，**不阻断打开工作区**（确保用户仍可打开项目与 `history.flow`），而是在状态栏提示错误并将工作区插件存储降级为内存态（`fs.records` 抛错）。
   - `globalThis.fs.records`：
     - 直接操作 `workspace_store` 的 `plugin_records` 表（无工作区时返回 JS Error）；
     - 每次 `append / delete / clear` 均触发 `StateChangeSink` 通知打开中的 `.plugin` 页面实时重渲染！
2. **热重载保留**：
   - 同工作区热重载（`reload_plugins`）不清除 `data.db` 或内存缓存；
   - 切换/关闭工作区时，`BackendBridge` 关闭旧 `PluginDataStore` 并调用 `plugin_manager.set_workspace_data_store(None)` / `set_workspace_data_store(Some(new_store))`。

### 4.3 只读 SQLite 预览引擎（`crates/floatsuite-core/src/sqlite_viewer.rs`）

纯 Rust 只读检查模块，面向任意 SQLite 文件（不限于 `data.db`，也支持用户打开自己的 `.db` / `.sqlite` / `.sqlite3` 甚至项目里的数据库）：
- **只读连接**：`Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)` + `PRAGMA query_only = ON;` + `busy_timeout = 3s`。
- **`SqliteSchemaSummary`**：
  - 查询 `sqlite_master` 获取所有非内部表与视图（排除 `sqlite_%`），返回 `name`、`kind`（`table` / `view`）、`sql`（建表 DDL）、`row_count`（`SELECT COUNT(*)`，单表超耗时或出错时安全降级为 `None`）及列元数据（`PRAGMA table_info("...")`）。
- **`SqlitePageQuery` & `SqlitePageResult`**：
  - 标识符全部通过双引号转义 `quote_ident(name)` 拼接，严防 SQL 注入；
  - `limit` 固定上限 `200`（默认 `100`），支持 `offset` 分页与跨列 `CAST("col" AS TEXT) LIKE ? ESCAPE '\'` 模糊搜索；
  - 单元格枚举 `SqliteCellValue::{Null, Integer(i64), Real(f64), Text { value: String, truncated_from: Option<usize> }, Blob(usize)}`（工程裁决：单格文本上限 **256 KiB**，完整覆盖所有 `plugin_records.data_json` 以便无损 JSON 美化与复制；仅对超过 256 KiB 的超大单元格截断并在下方详情区明确提示「已截断，原长 N B」，同时天然兼容 `WITHOUT ROWID` 表与视图）。

### 4.4 SQLite 预览器 UI（`crates/floatsuite-app/src/views/sqlite_viewer.rs`）

- **标签页路由**：
  - `TabKind::Database(u64)`，`FloatSuiteApp.databases: HashMap<u64, DatabaseTabState>`；
  - `open_path(path)` 识别 `.db` / `.sqlite` / `.sqlite3`（包括 `.floatsuite/data.db`）时调用 `open_database_tab(path)`（注意：`history.flow` 仍走 `TabKind::History`）；
  - 侧栏与标签页对 `.db` / `.sqlite` / `.sqlite3` 使用 `IconName::Database`（若 `IconName::Database` 不存在则核对 `cpui::IconName` 选用最贴合图标）。
- **后台事件**：
  - `BackendBridge::load_sqlite_schema(tab_id, req_id, path)` → `BackendEvent::SqliteSchemaLoaded { tab_id, req_id, result }`
  - `BackendBridge::query_sqlite_page(tab_id, req_id, path, query)` → `BackendEvent::SqlitePageLoaded { tab_id, req_id, result }`
  - 使用 `req_id` 丢弃过期查询结果（与 History 查询一致）。
- **Winc 视觉布局**：
  - 顶部单行工具栏：文件标题 + `只读` 徽标 + 搜索框 + `数据 | 结构` 分段切换 + 刷新按钮 + 分页控制；
  - 左侧表列表（宽 `200pt`，带表名与行数徽标，支持点击切换）；
  - 右侧上下分屏（可拖拽 `ui.resizable`）：
    - 上区：表格视图（列头 + 截断单元格，点击选中行）或表结构 DDL 语法高亮代码卡（`结构` 模式）；
    - 下区：选中行详情检视器（字段名 / 类型 / 值列表，JSON 字符串自动 `serde_json::to_string_pretty` 格式化展示，单字段一键复制 + 整行复制为 JSON）。
- **工作区文件树与监听集成**：
  - `BackendBridge::open_workspace_store` 在打开工作区时自动初始化 `<root>/.floatsuite/data.db` 并触发文件树刷新；
  - `Workspace::is_protected_path` 保护 `data.db`；
  - `scan_floatsuite_dir_recursive` 隐藏 `*-wal`、`*-shm`、`*-journal` 副文件；
  - `start_workspace_watch` 忽略 `data.db*`（与 `history.flow*` 一致）。

### 4.5 模板、AI System Prompt 与规范同步
- `crates/floatsuite-plugin/src/templates.rs`：`secret-scanner-decoder.plugin` 示范用 `fs.records.append` / `fs.records.query` 持久化命中历史（重启不丢），`api-signer.plugin` 示范用 `fs.global` 存默认密钥模板 + `fs.state` 存当前项目密钥。
- `crates/floatsuite-app/src/state.rs`：`AI_SYSTEM_PROMPT` 完整说明 `fs.state`（工作区持久化）、`fs.global`（全局持久化）、`fs.records`（工作区 SQLite 历史表）与 `fs.globalRecords`。
- `.agents/specs/plugins.md` 与 `.agents/specs/workbench-and-files.md` 同步更新 `data.db` 与 SQLite 预览器规范。

---

## 5. 测试与验证计划

1. **`floatsuite-core` 单元测试**：
   - `plugin_data.rs`：KV 读写删清、2 MiB 配额拒绝、跨 reopen 持久化、`plugin_records` 插入/搜索/标签精确过滤/分页/删除/50,000 上限淘汰、跨插件隔离；
   - `sqlite_viewer.rs`：读取 `data.db` 与任意自定义 SQLite 文件的表/视图/DDL/分页/搜索/`BLOB`/`NULL`/损坏文件报错/只读不可写保护；
   - `workspace.rs`：`data.db` 自动创建、受保护防删防重命名、隐藏 `-wal`/`-shm` 副文件。
2. **`floatsuite-plugin` 单元测试**：
   - `fs.state` 写入 `data.db` 并在重新创建 `PluginManager` 后自动恢复；
   - `fs.global` 跨工作区共享；`fs.records` 仅限工作区（无工作区报错），切换工作区数据严格隔离且变更触发 `StateChangeSink`。
3. **`cpui-test::Harness` 行为测试（`workbench_harness.rs`）**：
   - 插件写入 `fs.state` 与 `fs.records` 后，在侧栏点击 `.floatsuite/data.db` 打开 SQLite 预览器；
   - 验证左侧显示 `plugin_kv` 与 `plugin_records` 表及行数、数据表格展示写入内容、搜索过滤、切换「结构」查看 DDL、选中行展开下方详情并可复制；
   - 关闭并重新打开同一工作区后，`.plugin` 页面仍保留之前的 `fs.state` 与 `fs.records` 数据；切换到另一新工作区后数据干净隔离。
4. 全量执行 `cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings`、`cargo test --workspace`。
