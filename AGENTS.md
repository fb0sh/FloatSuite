# FloatSuite

Rust 桌面 GUI 项目，采用 `cpui`（`0.4.3`）构建 Winc 风格轻量级 HTTP/HTTPS 抓包调试 IDE（Proxy · History · Repeater · Plugins · Terminal）。

## 主题导航（按需读取）

| 主题 | 文档位置 | 何时阅读 |
| --- | --- | --- |
| 架构、模块边界与代码禁区 | [`.agents/ARCHITECTURE.md`](.agents/ARCHITECTURE.md) | 跨 crate 改动、并发/线程通信、安全与大报文不变量 |
| 工作台、文件优先模型与编辑器 | [`.agents/specs/workbench-and-files.md`](.agents/specs/workbench-and-files.md) | 改动 `.floatsuite/` 结构、侧栏/Tab/分隔条、代码编辑器或 `.toml` 可视化编辑 |
| Proxy、History 与浮动终端 | [`.agents/specs/proxy-history-terminal.md`](.agents/specs/proxy-history-terminal.md) | 改动 `stream.proxy` 拦截队列、`history.flow`、PTY 终端或快捷键仲裁 |
| QuickJS-NG 插件系统 | [`.agents/specs/plugins.md`](.agents/specs/plugins.md) | 改动插件加载、`manifest`/钩子、`fs.*` API 或沙箱 |
| 平台实测证据与已知边界 | [`.agents/evidence/platform-compat.md`](.agents/evidence/platform-compat.md) | 改动 macOS 标题栏/菜单、Windows 文件对话框或无头截图 |
| 未完成与跨平台待办 | [`.agents/todos/`](.agents/todos/) | 接手未完成的跨平台验证或阻塞项 |
| CPUI 开发手册 | [`docs/guides/cpui-agent-handbook.md`](docs/guides/cpui-agent-handbook.md) | 编写或修改任何 `cpui` / `cpui-test` 代码前必读 |
| CPUI 选型与平台边界调研 | [`docs/research/cpui-evaluation.md`](docs/research/cpui-evaluation.md) | 评估 `cpui` 底层能力与平台限制时参考 |

## 项目级硬规则

- **工具链与配置**：Rust `edition = "2024"`、MSRV `1.89`（本地版本锁定见 [`.mise.toml`](.mise.toml)）；根 [`Cargo.toml`](Cargo.toml) 必须保留 `[profile.dev.package."*"] opt-level = 2`。
- **逻辑与 UI 解耦**：核心业务逻辑独立于 `cpui` 视图层，禁止在 `App::ui` 或 `App::paint` 中执行磁盘 IO、网络请求、SQLite 查询或耗时计算。
- **Winc 留白与无灰条准则**：卡片内工具栏、子面板标题栏与侧栏底部折叠区一律直接落在主卡片底色（`t.background` / `sb_bg`）上，禁止铺灰色背景条，以留白、细分隔线与按钮悬停态区分层级（细则见 [`.agents/specs/workbench-and-files.md`](.agents/specs/workbench-and-files.md)）。
- **交付验证闭环**：有 Rust 代码改动时，结束前执行 `cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings` 与 `cargo test`；新增或改动的 UI 交互必须附带 `cpui-test::Harness` 行为测试。
