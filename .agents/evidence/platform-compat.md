# 平台适配与离线测试覆盖不到的事实

记录单靠 Linux 无头 `cargo test` 无法直接验证的平台行为与已知边界；相关代码有改动时按“重验条件”复查。

## macOS：一体化标题栏与系统快捷键菜单

- **实现位置**：[macos_titlebar.rs](../../crates/floatsuite-app/src/macos_titlebar.rs)（`#[cfg(target_os = "macos")]` + `objc2 = "0.6"`）。
- **红绿灯对齐**（已真机验证）：通过平移 `NSTitlebarContainerView` 将三个交通灯垂直中心对齐到 `24.5 pt`（匹配 Winc 顶栏），不挂载 `NSToolbar`，避免拦截顶栏自定义按钮点击。
- **系统快捷键菜单**（**待 macOS 真机复验**，见 [macos-verify.md](../todos/macos-verify.md)）：
  - `winit` 默认只创建应用菜单（`Hide` / `Quit`），不注册 `View` 与 `[NSApp setWindowsMenu:]`，导致 macOS Sequoia 的 `Fn+Ctrl+F`（填充）、`Fn+Ctrl+C`、`Fn+Ctrl+方向键`、`Fn+F`/`⌃⌘F`（全屏）、`⌘M`（最小化）失效。
  - `ensure_macos_system_menus()` 在主线程首帧向 `NSApp.mainMenu` 注册 `Edit`（空壳，仅让系统挂载表情符号与听写，不抢占 `⌘C/V/X/A/Z`）、`View`（`toggleFullScreen:`）与 `Window`（`performMiniaturize:` / `performZoom:` / `arrangeInFront:` + `[NSApp setWindowsMenu:]`）。
- **重验条件**：修改 `macos_titlebar.rs`、升级 `cpui` / `winit` / `objc2` 或修改窗口样式选项时，需在 macOS 上实测编译与快捷键。

## Windows：无边框窗口与 STA 文件对话框

- **实现位置**：[main.rs](../../crates/floatsuite-app/src/main.rs)（`decorations(false)`）、[file_dialog.rs](../../crates/floatsuite-app/src/file_dialog.rs)（`rfd`）。
- **事实**：Windows 平台通过独立 STA 线程调用 `rfd` 原生文件/目录对话框，并在后台闭包中克隆发送通道与 `Waker`，避免阻塞主 GUI 线程。
- **重验条件**：修改 `file_dialog.rs` 或升级 `rfd` / `windows-sys` 时需在 Windows 上编译并实测打开文件夹与导出 CA 证书。

## Linux 无头测试与视觉截图

- **生成方式**：
  ```bash
  FLOATSUITE_CAPTURE_DIR="$PWD/tmp" cargo test -p floatsuite-app --test workbench_harness capture_visual_screenshots -- --ignored --nocapture
  ```
- **已知差异**：无头 Linux 环境未安装中文字体时，截图中的中文字符会显示为缺字占位框（`[]`），仅用于核对布局、间距、配色与英文/代码排版；macOS/Windows 桌面环境使用系统 CJK 字体正常渲染。
- **`tmp/` 目录**：已列入 `.gitignore`，仅用于本地视觉核对，不提交入仓。
