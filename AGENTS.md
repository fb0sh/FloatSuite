# FloatSuite

Rust 桌面 GUI 项目，采用 `cpui`（`0.4.3`）构建 Winc 风格轻量级 HTTP/HTTPS 抓包调试 IDE（Proxy · History · Repeater · Terminal）。

## 上下文指针（按需读取）

- **CPUI 开发手册** — [`docs/guides/cpui-agent-handbook.md`](docs/guides/cpui-agent-handbook.md)：编写或修改任何 `cpui` / `cpui-desktop` / `cpui-notify` / `cpui-test` 代码前必读；覆盖 `App`/`Ui`/`Style` 精确 API、无边框透明置顶浮窗、后台托盘与热键、`Waker` 异步通信、无头测试与常见故障修复。
- **CPUI 选型与平台边界调研** — [`docs/research/cpui-evaluation.md`](docs/research/cpui-evaluation.md)：做架构决策、评估平台能力边界（Wayland 浮窗/剪贴板、毛玻璃、macOS 菜单栏）或规划 PoC 验证时阅读。

## 项目级约束

- **工具链**：Rust `edition = "2024"`，MSRV `1.89`；根 `Cargo.toml` 必须保留 `[profile.dev.package."*"] opt-level = 2`（避免纯 CPU 光栅化在 debug 下卡顿）。
- **逻辑与 UI 解耦**：核心业务逻辑独立于 `cpui` 视图层组织，不把 IO/网络/耗时计算写进 `App::ui` 或 `App::paint`。
- **交付验证闭环**：有 Rust 代码改动时，结束前执行 `cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings` 与 `cargo test`；新增或改动的 UI 交互必须附带 `cpui-test::Harness` 行为测试。
