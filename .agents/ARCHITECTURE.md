# FloatSuite 架构与模块边界

## Crate 依赖方向

依赖严格单向，禁止逆向引用或把 `cpui` 引入任何非 UI crate：

```text
floatsuite-core          (纯业务逻辑：HTTP/1.1 线缆编解码、.http、工作区、SQLite History、Root CA、Repeater)
   ├── floatsuite-plugin (嵌入式 QuickJS-NG 引擎、scope 预过滤、worker 池、fs.* 原生加速 API)
   ├── floatsuite-proxy  (Tokio 异步 HTTP/HTTPS MITM 代理、FIFO Intercept 队列、依赖 core + plugin)
   └── floatsuite-app    (cpui 桌面工作台：views / state / backend / actions / 平台适配，聚合全部 crate)

floatsuite-terminal      (独立 PTY + vt100 状态机，仅被 floatsuite-app 依赖)
```

各 crate 版本与依赖详见根 [Cargo.toml](../Cargo.toml)。

## 线程模型与异步通信

`App::ui` 与 `App::paint` 运行在主 GUI 线程，**严禁在渲染路径执行磁盘 IO、网络请求、SQLite 查询、QuickJS 执行或长耗时计算**：

- **后台调度层**（[backend.rs](../crates/floatsuite-app/src/backend.rs)）：持有 Tokio runtime、SQLite 查询线程与插件执行通道，通过 `crossbeam-channel` 向主线程回传事件，并调用 `cpui::Waker` 唤醒下一帧重绘。
- **终端 PTY 线程**（[floatsuite-terminal](../crates/floatsuite-terminal/src/lib.rs)）：独立读取线程解析 VT 字节流并更新带 `revision` 版本号的屏幕快照；通过 `WakeCoalescer`（首帧立即唤醒，突发输出 8ms 合并）避免高频输出拖垮主线程。
- **QuickJS 插件池**（[pool.rs](../crates/floatsuite-plugin/src/pool.rs)）：多核隔离 worker 线程，按内存/栈上限和超时熔断运行；单个插件超时或报错时自动重置对应 worker，不阻塞代理主链路。

## 关键不变量与代码禁区

1. **性能底线**：根 [Cargo.toml](../Cargo.toml) 必须保留 `[profile.dev.package."*"] opt-level = 2`，避免纯 CPU 光栅化与 `rquickjs`/`ring` 在 debug 模式下卡顿。
2. **文件安全底线**：
   - `.floatsuite`、`.floatsuite/config`、`.floatsuite/history.flow`、`.floatsuite/stream.proxy` 为受保护路径（[workspace.rs](../crates/floatsuite-core/src/workspace.rs) `is_protected_path`），禁止删除、重命名或移出。
   - 无法读取的文本文件（`load_failed = true`）或格式损坏的 `.http` 文件禁止覆盖写回磁盘。
   - 插件 `saveFile` 仅允许写入工作区根目录内且不得落入 `.floatsuite` 或符号链接逃逸路径。
3. **二进制与大报文保护**：
   - Proxy 与 Repeater 对非 UTF-8 或超过 `512 KiB` 的请求体切换为“可编辑请求头 + 不可变原始 Body 预览”，禁止将原始二进制强转 UTF-8 导致静默损坏。
   - 超过 `10 MiB` 的 Proxy 请求/响应流式透传（不截断线缆流量、不阻塞拦截，历史记录标记 `truncated`）。
4. **平台隔离**：
   - `cpui-test::Harness` 无头测试（[workbench_harness.rs](../crates/floatsuite-app/tests/workbench_harness.rs)）必须能在无显示器、无系统剪贴板、无桌面环境的 Linux CI 上直接通过；平台专用逻辑统一隔离在 [macos_titlebar.rs](../crates/floatsuite-app/src/macos_titlebar.rs)、[file_dialog.rs](../crates/floatsuite-app/src/file_dialog.rs) 与 [clipboard.rs](../crates/floatsuite-app/src/clipboard.rs)。
