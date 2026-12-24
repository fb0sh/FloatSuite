# 待办：macOS 原生系统菜单编译与快捷键真机验证

关联证据：[platform-compat.md](../evidence/platform-compat.md) · 相关实现：[macos_titlebar.rs](../../crates/floatsuite-app/src/macos_titlebar.rs)

## 现状与阻塞

提交 `6f93096` 为 macOS 补充了 `ensure_macos_system_menus()`（通过 `objc2 = "0.6"` 注册 `Edit` / `View` / `Window` 菜单并调用 `[NSApp setWindowsMenu:]`）。由于当前开发机为 Linux，`#[cfg(target_os = "macos")]` 分支尚未在 macOS 宿主上实际编译与运行。

## 下一步验证项

1. 在 macOS 上执行 `cargo check --all-targets && cargo clippy --all-targets -- -D warnings && cargo run -p floatsuite-app`，确认 `macos_titlebar.rs` 零警告编译通过。
2. 实测以下系统快捷键生效且不与编辑器/终端冲突：
   - `Fn + Control + F`（填充）、`Fn + Control + C`（居中）、`Fn + Control + 方向键`（分屏）、`Fn + Control + R`（还原）
   - `Fn + F` / `⌃⌘F`（进入/退出全屏）与退出全屏后交通灯位置自动回正
   - `⌘M`（最小化）、`⌘H`（隐藏）、`⌘Q`（退出）
   - 编辑器与终端内 `⌘C` / `⌘V` / `⌘X` / `⌘A` / `⌘Z` / `⌘W` 仍正常响应
3. 全部确认通过后，更新 [platform-compat.md](../evidence/platform-compat.md) 中的状态为“已真机验证”，并直接删除本待办文件。
