# 插件自定义 `plugin_*` SQLite 表设计（`fs.db` / `fs.globalDb`）

## 意图与背景

当前 `<workspace>/.floatsuite/data.db` 与 `<config_dir>/global-data.db` 仅提供固定表结构的 `plugin_kv`（`fs.state` / `fs.global`）和 `plugin_records`（`fs.records` / `fs.globalRecords`）。对于指纹扫描、资产测绘、接口枚举等需要独立列结构、索引或聚合查询的插件，把业务字段塞在通用表的 `data_json` 中不够直观也不够自由。

本改动允许插件在 `data.db`（以及全局 `global-data.db`）中**通过函数注册自己的专属 SQLite 表**，表名强制以 `plugin_` 开头并绑定创建者的 `plugin_id`，同时继续与内置只读 SQLite 预览器无缝衔接。

## 目标与非目标

- **目标**：
  - 提供 `fs.db`（当前工作区 `data.db`，无工作区时报错）与 `fs.globalDb`（全局 `global-data.db`）两组一致的 API。
  - 提供显式注册函数 `fs.db.registerPluginTable(name, schemaOrColumns)`，表名强制以 `plugin_` 开头，登记表归属到当前插件的 `plugin_id`。
  - 允许受控原生 SQL 查询与写入（`exec`、`query`、`queryOne`、`dropTable`、`tables`），支持参数绑定、`JOIN`、`GROUP BY`、自定义索引。
  - **读共享、写归属**：所有插件可 `SELECT` 读取任意自定义 `plugin_*` 表做联动；仅创建该表的 `plugin_id` 可对其进行 `INSERT`/`UPDATE`/`DELETE`/`ALTER`/`DROP`/建删索引。
  - 所有自定义 `plugin_*` 表自动出现在侧栏 `data.db` 内置只读 SQLite 预览器中，写入/DDL 后同样触发打开中的 `.plugin` 页面实时刷新。
- **非目标**：
  - 不替换或破坏现有 `fs.state`、`fs.global`、`fs.records`、`fs.globalRecords`。
  - 不允许插件直接访问或修改 `plugin_kv`、`plugin_records`、`plugin_tables`、`sqlite_*` 等系统表，防止跨插件窃取密钥或破坏系统表结构。
  - 不暴露事务控制语句（`BEGIN`/`COMMIT`/`ROLLBACK`）、`PRAGMA`、`ATTACH`/`DETACH`、`VACUUM`、`TRIGGER`、`VIEW`。

## 方案对比与选型

- **方案 A（已选）：`fs.db.registerPluginTable` 注册归属 + SQLite 原生 C 级 `authorizer` 守卫的受控 SQL**
  - 利用 `rusqlite` 的 `hooks` 特性挂载 `Connection::authorizer` 与 `Connection::progress_handler`。自由度最高（原生 SQL、索引、聚合、`JOIN`），同时从 SQLite 引擎底层彻底堵住子查询/CTE/ATTACH/死循环递归 CTE 等绕过风险。
- **方案 B（未选）：纯声明式 Schema + 封装 CRUD**
  - 免写 SQL 但无法支持复杂查询、聚合与跨表 `JOIN`，违背“更自由”的初衷。

## 核心设计

### 1. 元数据与命名规则

在 `PluginDataStore` 初始化 DDL 中新增系统保留表 `plugin_tables`：

```sql
CREATE TABLE IF NOT EXISTS plugin_tables (
    table_name TEXT PRIMARY KEY COLLATE NOCASE,
    plugin_id  TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
```

- **合法自定义表名与自动前缀**：
  - `fs.db.registerPluginTable(name, schema)`（或单参数 `fs.db.registerPluginTable(schema)`）会根据当前插件的 `manifest.id`（例如 `"shiro-detect"` → `"shiro_detect"`）自动生成表名：
    - `registerPluginTable("hosts", ...)` → `plugin_shiro_detect_hosts`
    - `registerPluginTable(schema)` / `registerPluginTable("", schema)` → `plugin_shiro_detect`
    - 若已带 `plugin_<id>` 前缀则自动去重，不重复拼接；配套提供 `fs.db.tableName(shortName?)` 获取完整表名。
  - 最终表名必须匹配 `^plugin_[a-zA-Z0-9_]{1,57}$`（总长 `<= 64`），且不得与保留表 `plugin_kv`、`plugin_records`、`plugin_tables`（不区分大小写）冲突。
- **索引名规则**：通过 `registerTable` 的 `indexes` 或 `exec("CREATE INDEX ...")` 创建索引时，索引名必须以 `idx_plugin_` 或 `plugin_` 开头，且目标表必须归属当前 `plugin_id`。

### 2. JS API 契约（`fs.db` 与 `fs.globalDb`）

```js
// 1) 注册自定义表（幂等：同一 plugin_id 重复调用安全通过；被其他插件占用则抛错）
// 方式一：列定义字符串
fs.db.registerPluginTable("plugin_shiro_hosts", `
  host TEXT PRIMARY KEY,
  shiro INTEGER NOT NULL DEFAULT 0,
  vuln INTEGER NOT NULL DEFAULT 0,
  hits INTEGER NOT NULL DEFAULT 0,
  evidence TEXT NOT NULL DEFAULT '[]',
  updated_at INTEGER NOT NULL
`);

// 方式二：结构化对象（自动建表 + 建索引）
fs.db.registerPluginTable("plugin_shiro_hosts", {
  columns: {
    host: "TEXT PRIMARY KEY",
    shiro: "INTEGER NOT NULL DEFAULT 0",
    vuln: "INTEGER NOT NULL DEFAULT 0",
    hits: "INTEGER NOT NULL DEFAULT 0",
    updated_at: "INTEGER NOT NULL",
  },
  indexes: ["updated_at", ["shiro", "vuln"]],
});

// 方式三：完整 CREATE TABLE [IF NOT EXISTS] plugin_xxx (...) DDL 字符串

// 2) 写操作 / DDL（支持位置参数数组 ?1/? 或命名对象 { ":host": ... } / { host: ... }）
// 返回 { changes, lastInsertRowid }
fs.db.exec(
  "INSERT OR REPLACE INTO plugin_shiro_hosts (host, shiro, vuln, hits, updated_at) VALUES (?, ?, ?, ?, ?)",
  ["target.local", 1, 0, 3, Date.now()]
);

// 3) 查询（只读模式，单次最多返回 1000 行）
const rows = fs.db.query(
  "SELECT * FROM plugin_shiro_hosts WHERE shiro = ? ORDER BY hits DESC LIMIT ?",
  [1, 50]
);
const one = fs.db.queryOne("SELECT * FROM plugin_shiro_hosts WHERE host = ?", ["target.local"]);

// 4) 列出已注册自定义表：[{ name, pluginId, own, createdAt }]
const tables = fs.db.tables();

// 5) 删除归属自己的自定义表（自动清理 plugin_tables 记录）
fs.db.dropTable("plugin_shiro_hosts");
```

- `fs.db.exec` 中若直接执行 `CREATE TABLE [IF NOT EXISTS] plugin_xxx (...)`，同样校验前缀与归属并自动补登记到 `plugin_tables`，保证两种建表路径语义完全一致。
- `fs.db` 的写操作 / `registerTable` / `dropTable` 成功后自动触发 `StateChangeSink`，实时刷新打开中的 `.plugin` 页面。

### 3. 安全守卫与资源限制

1. **双模式 SQLite `authorizer`（`rusqlite` `hooks` 特性）**：
   - **只读查询模式（`query` / `queryOne`）**：仅放行 `Select`、`Read`（仅限自定义 `plugin_*` 表，**严格拒绝** `plugin_kv`、`plugin_records`、`plugin_tables`、`sqlite_master`/`sqlite_schema`）及安全标量/JSON 函数（拒绝 `load_extension`、`fts3_tokenizer`）；拒绝所有写操作与 DDL。
   - **写入/DDL 模式（`exec` / `registerTable` / `dropTable`）**：放行对**归属当前 `plugin_id` 的 `plugin_*` 表**执行 `Insert` / `Update` / `Delete` / `CreateTable` / `AlterTable` / `DropTable` / `CreateIndex` / `DropIndex`（`Read` 仍可跨插件读取其他自定义 `plugin_*` 表，但仍禁止读取 `plugin_kv`/`plugin_records`/`plugin_tables`）；仅允许 SQLite 引擎在 DDL 内部维护 `sqlite_master`（`exec` 不返回任何结果行）；全局禁止 `PRAGMA`、`ATTACH`、`DETACH`、`VACUUM`、`TRANSACTION`、`SAVEPOINT`、`TRIGGER`、`VIEW`、`CREATE TEMP TABLE`。
2. **单语句限制**：通过 `Connection::prepare` 校验仅执行单条语句，拒绝多语句拼接注入。
3. **超时与内存上限**：
   - 挂载 `Connection::progress_handler`（每 1000 条 VM 指令检查一次，单次 SQL 上限 `500ms`），彻底防止恶意 `WITH RECURSIVE` 拖死 worker 线程。
   - 单次 `query` 最多返回 `1000` 行；单个文本/BLOB 绑定参数与返回单元格上限 `256 KiB`；每插件自定义表数量上限 `32` 张。

### 4. 需要改动的文件范围

- `Cargo.toml`：`rusqlite` 启用 `hooks` 特性。
- `crates/floatsuite-core/src/plugin_data.rs`：新增 `plugin_tables` 表与 `register_plugin_table` / `drop_plugin_table` / `list_plugin_tables` / `exec_plugin_sql` / `query_plugin_sql`（含 `authorizer` 与 `progress_handler` 守卫）及完整安全单测。
- `crates/floatsuite-plugin/src/host_api.rs` & `manager.rs`：注入 `fs.db` 与 `fs.globalDb`（含对象/字符串 schema 解析、参数绑定、JS 值转换与 `StateChangeSink` 通知）及集成单测。
- `crates/floatsuite-app/src/state.rs`、`crates/floatsuite-app/tests/workbench_harness.rs`、`.agents/specs/plugins.md`：更新 `AI_SYSTEM_PROMPT` 与规范文档，补充 `.plugin` 注册自定义表并在 `data.db` SQLite 预览器中实时浏览的 `cpui-test::Harness` 端到端测试。
