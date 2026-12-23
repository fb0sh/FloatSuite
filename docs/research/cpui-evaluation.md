# Rust GUI 框架 `cpui` 及其参考应用 `Winc` 深度调研与选型评估

> **调研日期**：2026-12-23  
> **调研对象**：[`DEEIX-AI/cpui`](https://github.com/DEEIX-AI/cpui)（`v0.4.3`，commit `19c602d`）、官方文档 [`cpui.io`](https://cpui.io/zh-cn/guides/design/)、[`DEEIX-AI/Winc`](https://github.com/DEEIX-AI/Winc)（commit `3d56b3a`）  
> **评估目标**：评估采用 `cpui` 作为桌面 GUI 框架开发 **FloatSuite** 的技术可行性、能力边界、潜在坑点与风险。

---

## 1. TL;DR 与选型结论

### 一句话定位
`cpui` 是一个**纯 CPU 光栅化、立即模式（Immediate-mode）、自带自研 Flexbox-like 布局与 40+ 现代组件**的原生 Rust 桌面 GUI 框架，其底层渲染引擎 `cpui-render` 拆分自编辑器 `Winc`，主打**极低内存占用（空闲 ~28 MB）、零 GPU 上下文依赖、单文件小体积（~2–3 MB）、出色的 CJK/IME 支持及零分配稳态帧**。

### 核心反常识发现（务必关注）
1. **官方“参考应用” `Winc` 并未使用 `cpui` 框架层**：虽然 `Winc` 首页挂有“Built with CPUI”徽章，但源码实查表明 `Winc` **零引用 `cpui` crate**，仅依赖底层的 `cpui-render = "0.4.3"` 与 `cpui-icons = "0.4.1"`，其窗口管理、布局、控件、菜单栏与部分系统集成均为自建。这意味着 **`cpui-render` 已在重型编辑器中充分实战验证，但 `cpui` 上层 UI 框架本身尚无同等级别的超大型生产应用背书**。
2. **悬浮窗能力强于多数 Rust GUI，但 Linux Wayland 存在硬边界**：`cpui` 原生提供无边框、per-pixel 透明、置顶（`always_on_top`）、点击穿透（`click_through`）、无焦点启动、窗口拖拽及 `cpui-desktop`（托盘/全局热键/单实例），且内置 `examples/overlay.rs` 悬浮秒表示例；但**不支持 Wayland `zwlr_layer_shell_v1`**，在 Wayland 上定位、置顶、隐藏窗口均失效，且不支持毛玻璃/背景模糊（backdrop blur）。
3. **Linux 原生 Wayland 剪贴板存在已确认短板**：`cpui` 的 Linux 剪贴板仅走 X11 `CLIPBOARD`（依赖 XWayland），未实现 Wayland `data-control` 协议；而同一团队在 `Winc` 中明确通过 `arboard` 的 `wayland-data-control` 特性绕过了该问题。

### 适用与不适用场景

| 维度 | 适合场景 | 不适合场景 |
|---|---|---|
| **产品形态** | 轻量桌面工具、常驻后台/托盘工具、多浮窗工具套件（Windows / macOS / Linux X11）、设置面板、列表/表格/树型信息工具、中小型自定义画布工具 | 3D/视频/重度特效/Shader 应用、强依赖毛玻璃（Acrylic/Vibrancy/Backdrop Blur）视觉风格的应用、Web 为一等公民的跨端应用 |
| **系统平台** | Windows 10+、macOS 13+、Linux X11（及常规窗口形态的 Linux Wayland） | 以 **Linux Wayland 桌面级绝对定位/置顶浮窗（HUD/挂件/Dock）** 为核心卖点的应用；需要生产级 iOS/Android 移动端支持的应用 |
| **生态与稳定度** | 能接受跟随 0.x 快速迭代、愿意在必要时阅读源码或小幅提 PR/fork 的团队 | 要求“长期 API 冻结、庞大第三方组件/图表生态、零踩坑”的保守型商业项目 |

### 成熟度评级与 FloatSuite 选型建议

- **成熟度评级**：**Early Beta（架构完成度高、工程细节考究，但项目极年轻、单核维护、外部生态极早期）**。
  - `cpui-render` 渲染层：**B+（生产可用）**
  - `cpui` 上层框架与生态：**C+（快速演进期，存在 0.x API 演进与平台边缘坑点）**
- **对 FloatSuite 的建议**：
  - **若 FloatSuite 主要面向 Windows + macOS + Linux X11，且定位为低内存、多悬浮实用工具套件（注重启动速度、常驻内存与表单/列表/面板交互）**：**推荐纳入首要候选**，先进行 2–3 天针对性 PoC（验证多浮窗透明+穿透+置顶、全局热键/托盘、IME、剪贴板），确认无阻塞项后再锁定次版本（`cpui = "0.4"`）投入开发。
  - **若 FloatSuite 强依赖 Linux Wayland 原生置顶/自定位浮窗、系统级毛玻璃材质（Vibrancy/Mica/Acrylic）或 macOS 原生顶部系统菜单栏**：**需谨慎评估**——要么准备用 `raw_window_handle` 自行写平台补丁（甚至绕过 `cpui` 直接基于 `cpui-render` + `winit`/`smithay-client-toolkit`），要么对比 `tauri` / `iced` / `gpui` 等备选方案。

---

## 2. 项目概况与健康度

### 2.1 基础信息与 Workspace 结构

基于 `DEEIX-AI/cpui` 源码根 `Cargo.toml` 与 GitHub / crates.io API（采集于 2026-12-23）：

| 项目 | 实查结果 | 一手出处 |
|---|---|---|
| **仓库与官网** | `https://github.com/DEEIX-AI/cpui` / `https://cpui.io` | GitHub API / `Cargo.toml:12-13` |
| **License** | `Apache-2.0`（`cpui-test` 为 `Apache-2.0 AND OFL-1.1`）；注：`Winc` 为 `GPL-3.0-or-later` | `Cargo.toml:11`、`crates/cpui-test/Cargo.toml:9`、`winc/Cargo.toml:10` |
| **Rust Edition / MSRV** | Rust `edition = "2024"`，`rust-version = "1.89"` | `Cargo.toml:8-9` |
| **代码安全规范** | Workspace 级 `unsafe_code = "deny"`、`missing_docs = "warn"`、严格 clippy lints（仅平台 FFI 与行带并行模块局部 `#![allow(unsafe_code)]` 且强制 `// SAFETY:`） | `Cargo.toml:85-103` |
| **代码规模** | `crates/cpui/src` 非测试代码 ~70,000 行；`crates/cpui-render/src` 非测试代码 ~22,641 行 | 本地 `wc -l` 统计 |
| **支持平台最低版本** | macOS 13、Windows 10、Linux (glibc 2.28)；iOS 16 / Android 8 为实验性（仅模拟器验证）；Web/WASM 非正式支持 | `https://cpui.io/zh-cn/guides/roadmap/`、`versioning/` |

**Workspace 发布的 6 个 crate（均同步发至 crates.io `0.4.3`）**：

| Crate | 职责 | crates.io 累计下载量 |
|---|---|---|
| `cpui` | 核心 UI 框架（帧循环、布局、50+ 组件模块、输入、主题、多窗口、AccessKit 无障碍） | 19,133 |
| `cpui-render` | 纯 CPU 渲染层（HarfRust 整形、Skrifa 轮廓/hinting、Zeno 光栅化、脏区与多线程合成、平台呈现） | 24,573 |
| `cpui-icons` | 零依赖线性图标几何数据与 SVG 输出 | 24,871 |
| `cpui-desktop` | 单实例（`SingleInstance`）、全局快捷键（`GlobalShortcuts`）、系统托盘（`Tray`） | 848 |
| `cpui-notify` | 跨平台系统原生通知（macOS/iOS `UNUserNotificationCenter`、Windows Toast、Linux D-Bus） | 310 |
| `cpui-test` | 无头 UI 测试框架（按 AccessKit Role/Name 驱动交互 + PNG 截图快照对比） | 753 |

### 2.2 活跃度、社区生态与风险指标

| 指标 | 数据（2026-12-23） | 风险解读 |
|---|---|---|
| **建库时间** | `2026-11-28`（仅 **25 天**） | 极度年轻，尚未经历长周期生产环境的自然沉淀 |
| **GitHub 热度** | 2,649 Stars / 162 Forks / 50 Open Issues & PRs（流水号已达 `#624`） | 社区关注度高、PR 吞吐极快（含大量近期高频组件 PR，如 `#605`–`#624`） |
| **发布节奏** | 25 天内连续发布 **12 个版本**：`0.1.0` (11-28) → `0.1.4` → `0.2.0` → `0.2.1` → `0.3.0` → `0.4.0` → `0.4.3` (12-21) | 迭代极快，平均每 2 天发版一次，每 4–5 天升一个 minor 版本 |
| **贡献者集中度** | 共 19 位贡献者：`chenyme`（189 commits，绝对核心）、`CPU-JIA`（23）、`richerfu`（9）、其余均 ≤ 6 | **Bus Factor 较低**，项目方向与维护高度依赖单一核心作者及 DEEIX-AI 团队 |
| **外部生态** | crates.io 反向依赖：`cpui` 仅 **10** 个、`cpui-render` 仅 **2** 个 | 第三方插件、图表库、富文本/节点编辑器等周边生态几乎为零 |

### 2.3 版本稳定性与破坏性变更记录

- 官方文档在 [`guides/versioning/`](https://cpui.io/zh-cn/guides/versioning/) 制定了清晰的 0.x 兼容规范：大量易扩展枚举/结构体标注 `#[non_exhaustive]`，先 `#[deprecated]` 后在下一 minor 删除，`cpui` 与 `cpui-render` 同步版本号。
- **实查 `CHANGELOG.md`**：截至 `v0.4.3` 共记录 **4 处明确 `Breaking`** 变更，均遵守规范落在 minor 升级中（如 `0.2.0` 修改 `Style::radius` 为 `Corners`、`.icon()` 泛型改为 `Into<IconSource>`、移除 `Ui::custom`；`0.3.0` 修改 `Ui::progress` 参数为 `Into<Option<f64>>`）。
- **高频迭代带来的架构波动实例**：
  - `v0.4.2`（2026-12-20，commit `1cabdc1`）为 Windows 引入硬件 D3D11/DXGI flip-model 交换链与线性 sRGB 文字混合；
  - 仅 1 天后，`v0.4.3`（2026-12-21，commit `9b81701` / `#579`）**全面回退**了 Windows DXGI 呈现器与文字混合曲线，恢复为 GDI `softbuffer` + `0.4.0` sRGB 混合，以消除 Windows 11 MPO/FXAA 悬停抖动、无边框 DWM 拉伸模糊及 D3D11 驱动内存开销。
  - 同时官网文档 [`cpui.io/zh-cn/guides/design/`](https://cpui.io/zh-cn/guides/design/) 仍残留“Windows 经 DXGI flip-model 交换链呈现”的旧描述，反映出文档与高频代码变动间存在滞后。

---

## 3. 核心架构与设计理念（对照源码核实）

### 3.1 渲染架构：纯 CPU 光栅化 + 脏区合成 + 分平台呈现

实查 `Cargo.toml` 与 `crates/cpui-render/src/`，CPUI **未使用 `swash` 或 `tiny-skia`**，而是组合了现代 Fontations/HarfRust 生态与自研 CPU 合成器：

- **文字与矢量技术栈**（`Cargo.toml:20-26`、`crates/cpui-render/src/text/`）：
  - 整形（Shaping）：`harfrust = "0.16.2"`（纯 Rust HarfBuzz 实现，支持 OpenType `liga`/`calt`/`tnum`/`kern` 及自定义 OpenType features，见 `text/shaper.rs`）
  - 字体解析与 Hinting：`skrifa = "0.50"`（读取字体表、微调轮廓、位图/彩色 emoji 字形；macOS 上对 `hvgl`-only 字体如苹方通过 `objc2-core-text`/`CoreGraphics` 补全轮廓）
  - 路径光栅化：`zeno = "0.3.3"`（抗锯齿矢量路径与圆角/图标填充）
  - 双向与断行：`unicode-bidi` + `unicode-segmentation` + `icu_segmenter`（泰/老/高棉/缅甸语词边界，位于可选 feature `word-break`，开启增加约 1.1 MB 词典体积）
- **平台呈现管线实查**（`crates/cpui-render/src/present.rs` 及 `present/*.rs`）：

| 平台 | 实际呈现机制（`v0.4.3` 源码核实） | 透明窗口处理 | 脏区局部提交 / 空闲缓冲释放 |
|---|---|---|---|
| **macOS / iOS** | `IOSurface` + `CALayer`（`present/apple.rs`） | 直接支持 premultiplied alpha | 支持局部重绘；空闲/遮挡归还缓冲 |
| **Windows** | 不透明窗走 GDI `softbuffer`（`present_with_damage` + `GdiFlush`，`present/soft.rs`） | 切换至 `WS_EX_LAYERED` + `UpdateLayeredWindow` DIBSection（`present/layered.rs`），强制无系统边框，全透明像素自动点击穿透 | 不透明窗支持局部提交且空闲 2s（`RELEASE_IDLE`）释放缓冲；Layered 窗整窗提交（保留上一帧位图，无变化不重绘） |
| **Linux Wayland** | **自研 `wl_shm` 呈现器**（`present/wayland.rs`），取代 `softbuffer`（规避其紧凑 stride 导致 KWin+nouveau 画面撕裂及 resize 后 age 错误） | 切换 `wl_shm::Format::Argb8888`（premultiplied）与 `Xrgb8888` | 256 字节行对齐、最多 3 个 buffer slots、支持 `wl_surface::damage_buffer`；**不主动释放空闲缓冲**（`releasable: !wayland`） |
| **Linux X11** | `softbuffer`（`present/soft.rs`），无 MIT-SHM 时自动走 `present/x11.rs` 的 `Wire` 分带上传（支持 `ssh -X`） | 依赖 X11 32-bit visual 及桌面合成器（检查 `_NET_WM_CM_Sn`，`platform/linux.rs:211`） | X11 无合成器时丢弃遮挡区域，整窗提交（`partial: !x11`）；空闲 2s 释放缓冲 |
| **Android / Web** | `ANativeWindow` / `<canvas>` `putImageData` | 不透明 | 实验性 / 演示用途 |

- **性能核心机制**（`crates/cpui/src/context/damage.rs`、`crates/cpui-render/src/parallel.rs`、`renderer.rs`）：
  1. **节点级脏区比对**：`Context::declare_damage` 为每个节点计算视觉哈希（`Paint::hash`）与绘制边界（`ink`），与上一帧逐节点对比，仅向渲染器提交发生变化的矩形区域。
  2. **滚动像素搬移优化**：`moved_area` 检测纯整数物理像素滚动区域，直接触发 `scroll_next_frame` / `parallel::move_rows` 搬移已有像素，仅光栅化新露出的窄带。
  3. **遮挡裁剪提示**：`declare_hints` 识别大块纯色底层容器（`base_next_frame`）与不透明自绘区（`cover_next_frame`），避免无效背景填充。
  4. **受控多线程行带并行**：`parallel.rs` 维护懒创建线程池（最多 `MAX_THREADS = 4` 线程，256 KB 栈），仅当重绘像素量达到阈值（`MIN_BAND_PIXELS = 1 << 20`，约 100 万像素/带）时切分行带并行绘制，避免小帧线程唤醒开销。
  5. **缓存上限与 dev 构建提示**：字形缓存按帧代淘汰，常规 2 MiB、HiDPI 上限 `4 MiB`（`text/glyphs.rs:33-36`）。需注意：`cpui` 和 `Winc` 的 `Cargo.toml` 均配置 `[profile.dev.package."*"] opt-level = 2` 及 `[profile.dev.package.cpui-render] opt-level = 2`，因为纯 CPU 光栅化在 `opt-level = 0` 下交互延迟会明显恶化。
  6. **动画与帧率控制**：支持 `Motion`（Linear/EaseIn/EaseOut/EaseInOut/CubicBezier）、`Spring`（携带速度的物理弹簧，支持反向平滑过渡）和按类别关闭的 `MotionEffects`（Scroll/Reorder/Popup/Feedback）。窗口完全事件驱动，空闲 5 秒出帧数预算为 **0**，动画结束后自动停止重绘。

> **基准数据核注**：官网 [`guides/performance/`](https://cpui.io/zh-cn/guides/performance/) 给出 Apple M4 Pro (macOS, 2× HiDPI) 上 800×600 空闲内存 28 MB、整帧 p95 0.093 ms、10 万行虚拟列表滚动 0.202 ms、6K 全屏滚动 0.613 ms；同时官方诚实标注其与 egui/iced/gpui/slint 的对比程序较简单（单处文本变化，天然利好脏区重绘），且测试脚本不在仓库内，跨平台尤其是 Linux/Windows 下的真实负载需自行基准验证。

### 3.2 编程范式：立即模式 + 多轮收敛 + 托管临时状态

- **单帧多轮收敛（Settle Loop）**：传统立即模式框架（如 `egui`）常见“点击按钮改变前面已声明元素的状态时，视觉变化晚一帧”的问题。`cpui` 在 `Context::run_passes`（`crates/cpui/src/context.rs:72, 1230-1280`）中引入了最多 `MAX_PASSES = 4` 轮的同帧重建循环：当本轮输入、焦点变化、AccessKit 请求或布局宽度改变导致界面未收敛时，在同一帧内重新执行 `App::ui` 直至稳定后再光栅化。
- **状态归属清晰**：
  - 业务数据归应用所有，以 `&mut` 传入控件（如 `ui.text_input(&mut self.name)`）；
  - 临时交互状态（焦点、滚动偏移、弹窗开关、动画进度、`ui.local`/`ui.local_mut` 组件私有状态）由框架按 `Id` 托管，组件不再声明时自动释放并执行 `Drop`。
- **ID 生成机制**（`crates/cpui/src/id.rs`）：基于无分配 64 位 `FxHasher`，由 `(父节点 Id, 组件种类 Kind, 同类兄弟序号)` 组合派生。优势在于**条件渲染一段提示文本不会破坏后续按钮的 ID**；但动态增删/重排列表仍需显式使用 `ui.key(item.id, |ui| ...)`。
- **零分配稳态**：构建器全部位于栈上，文本接受 `impl Display`（推荐传 `format_args!(...)` 直接写入复用字符缓冲区），布局节点以先序扁平 `Vec<Node>` 存储并跨帧复用。

### 3.3 布局引擎：完全自研 Flexbox-like 引擎（非 Taffy）

源码实查 `crates/cpui/src/layout.rs`（1,678 行）及 `Cargo.toml` 确认：**CPUI 未依赖 `taffy`**，布局引擎为全自研，采用“先序扁平树 → 自底向上测内容 → 自顶向下分空间 → 放置坐标”的经典单遍/两遍 Flexbox-like 算法：

- **已支持能力**：
  - 方向容器：`row`、`column`、`flow`（自动换行 + `ui.line_break()`）、`stack`（叠放）
  - 网格：`grid(min_col_width)`（自适应列数）、`grid_cols(n)`（支持 `col_span` 及 `v0.4.1` 新增的 `col_weights` / `row_weights` 比例拉伸）
  - 尺寸规则（`Sizing`）：Fit（默认）、Fixed（逻辑像素）、Fill / `Grow(weight)`、`Percent(0.0..=1.0)`、`min_w/max_w/min_h/max_h`、`aspect_ratio`、`layout_priority`（空间不足时的收缩优先级）
  - 对齐与定位：主/交叉轴对齐、`items_baseline()` 基线对齐、`absolute()` + `top/right/bottom/left/inset` 脱离文档流定位、`offset(x, y)` 视觉偏移、`overlay(Place::Anchored/Below/At/Center/Fill/Edge)` 浮层定位与自动翻转防溢出
  - 子树变换与响应式：`v0.4.0` 新增容器级 `.scale()` / `.translate()`（联动命中测试、焦点和无障碍坐标，适合缩放画布/节点图）；`ui.available_width()` 支持组件级响应式断行。
- **当前局限**：不支持旋转/斜切等通用 2D 矩阵变换；不支持 CSS Grid 命名区域（`grid-template-areas`）；不支持 RTL 布局自动镜像（仅文字内部支持 BiDi 排版，界面镜像在 Roadmap 中）。

### 3.4 事件、焦点与输入法体系

- **事件与快捷键**：无回调，所有交互通过返回值（`Response`）原地判断；应用级快捷键由 `Keymap` + `Action` 管理（`crates/cpui/src/action.rs`），支持 `mod`（macOS 为 Command，他平台为 Control）跨平台绑定；自绘组件通过 `.focusable().keys(&[...])` 与 `ui.key_pressed_on(&res, key)` 消费按键。
- **焦点系统**：内置完整 Tab/Shift+Tab 顺序、单选/切换组方向键导航、对话框焦点陷阱与关闭后焦点恢复、仅键盘触发焦点环、纵向滚动区 Tab 自动滚入视口；提供 `ui.inspect_focus(true)` 与 `ui.focus_history()` 开发者调试能力。
- **输入法（IME）**：
  - 内置 `text_input` / `textarea` / `combobox` 原生支持 CJK 组合输入；
  - 自绘区 `Canvas::ime()` 与 `CustomArea::ime()` 允许编辑器等自定义控件直接读取 `ime.text()` / `ime.preedit()` 并上报候选窗光标位置（`ime_caret` / `set_ime_caret`）；
  - **Linux X11 专项工程**：由于 `libX11 < 1.8.2` 对 `XIMPreeditCallbacks` 拒绝 `XNSpotLocation`（freedesktop bug 1580），CPUI 在 `crates/cpui/src/platform/linux/xim.rs`（1,197 行）中基于 `zed-xim` 自建独立 XIM 客户端直发候选窗坐标，并在 `v0.4.3` 用 `encoding_rs` 修复了 `COMPOUND_TEXT` 解码 panic；Wayland 则交给 `winit` 原生 IME（`zwp_text_input_v3`）。

---

## 4. 内置组件与桌面能力清单（逐项源码验证）

### 4.1 内置 Widgets 清点与质量评估

经扫描 `crates/cpui/src/ui/`（共 50+ 模块文件、219 个 `Ui` 公开方法），组件覆盖面已接近现代 Web 组件库（设计语言明显受 shadcn/ui + Tailwind 启发）：

| 类别 | 已内置组件（源码核实） | 工程质量评估 |
|---|---|---|
| **展示与反馈** | `text`, `heading`, `title`, `rich_text`, `icon`, `image`, `avatar`, `avatar_group`, `badge`, `alert`, `kbd`, `skeleton`, `spinner`, `progress`（含不确定态）, `empty`, `description_list`, `steps` | 高。支持 `truncate` / `line_clamp` / `tabular_nums` / `letter_spacing`；内置 `Bitmap` 现原生支持 PNG，JPEG/WebP 为可选 feature |
| **表单与输入** | `button`, `toggle`, `toggle_group`, `multi_toggle_group`, `checkbox`, `radio`, `radio_group`, `switch`, `slider`, `range_slider`, `color_picker`, `number_input`, `time_input`, `text_input`, `textarea`, `select`, `combobox`, `multi_combobox`, `date_picker`, `date_range_picker`, `calendar`, `calendar_range`, `field`, `form`, `segmented` | 高。`text_input`/`textarea` 支持撤销重做、等宽/不换行、选中与程序化替换；`select`/`combobox` 已虚拟化，千级选项打开仅 ~0.05 ms |
| **数据与导航** | `list`（虚拟列表）, `table`（排序/多选/列宽/横滚）, `tree`（虚拟化树）, `tabs`（可关闭）, `sidebar_item`, `collapsible`, `accordion`, `breadcrumb`, `pagination`, `reorderable`（拖拽+键盘重排） | 高。`list`/`table`/`tree` 仅构建视口附近行，10 万行列表滚动实测预算 ≤ 0.5 ms，1 万项树 ≤ 2.3 ms |
| **浮层与菜单** | `popover`, `hover_card`, `tooltip`, `dropdown_menu`, `context_menu`, `menu_bar`（窗口内自绘）, `dialog`, `alert_dialog`, `sheet`, `drawer`, `toast`, `floating_panel`（窗口内可拖拽/8向缩放面板）, `reveal` | 高。支持锚点翻转、Esc 关闭、焦点恢复与进出场动效；注意 `menu_bar` 为自绘而非系统原生菜单栏 |
| **布局与自绘** | `row`, `column`, `flow`, `grid`, `grid_cols`, `stack`, `container`, `card`, `scroll`, `resizable`, `overlay`, `separator`, `spacer`, `canvas`, `custom_area` | 高。`canvas` 缓存绘制指令自动参与脏区裁剪；`custom_area` 直通 `cpui_render::Frame` 实现极致性能自绘 |

### 4.2 桌面系统集成能力清单（重点评估 FloatSuite 浮窗需求）

| 能力项 | 支持度 | 源码实查细节与各平台边界 | 一手出处 |
|---|---|---|---|
| **多窗口** | **有** | 所有窗口共享同一 `App` 实例，通过 `Window::named(key)` 区分；`ui.open_window` / `AppControl::open_window` 动态开关；支持 `Options::parent(Window)` 建立父子窗口层级与联动最小化/关闭（含 Wayland `xdg_toplevel::set_parent` 与 X11 `WM_TRANSIENT_FOR`） | `window.rs:117-240`、`examples/windows.rs`、`platform/linux.rs:101-112` |
| **无边框 / 自定义标题栏** | **有** | `Options::decorations(false)` + 运行时 `Ui::set_decorations`；`Container::drag_window()` / `Ui::drag_window()` 拖拽移动；非 macOS 下框架自动提供 5px 边缘 / 14px 边角缩放热区；macOS 支持 `integrated_title_bar(true)` + `title_bar_insets()`；Windows 支持 `show_window_menu(x, y)` | `app.rs:845-874`、`app/view.rs:34-43`、`window.rs:451-530` |
| **透明 / 异形悬浮窗** | **有（无毛玻璃）** | `Options::transparent(true)` 在 macOS、Windows、Linux Wayland、Linux X11（检测到合成器 `_NET_WM_CM_Sn`）下开启 per-pixel alpha；Windows 走 `UpdateLayeredWindow`（强制无边框，全透明像素天然穿透点击）；**不支持毛玻璃 / Backdrop Blur / Vibrancy / Mica / Acrylic**（Roadmap 仅规划“阴影以外的模糊效果”） | `app.rs:876-897`、`platform.rs:386-400`、`present/layered.rs`、`present/wayland.rs` |
| **置顶 / 点击穿透 / 窗口定位 / 隐藏任务栏** | **部分有（Wayland 严重受限）** | 1. **置顶** `always_on_top` / `set_always_on_top`：macOS / Windows / X11 支持；**Wayland 忽略**。<br>2. **点击穿透** `click_through` / `set_click_through`：调 `winit::Window::set_cursor_hittest`（Windows 非透明窗额外切 layered）。<br>3. **绝对定位** `position(x,y)` / `centered()` / `window_position()` / `set_window_position()`：macOS / Windows / X11 支持；**Wayland 全部忽略/返回 `None`**。<br>4. **无焦点启动** `focused(false)`：仅 macOS / Windows。<br>5. **隐藏任务栏** `skip_taskbar(true)`：**仅 Windows**（`view.rs:484`），macOS/Linux 忽略。<br>6. **隐藏窗口** `hide_window()`：macOS / Windows / X11 支持；**Wayland 显示后不可隐藏**。<br>7. **Wayland Layer-Shell**：**无**（全仓无 `zwlr_layer_shell`）。 | `app.rs:820-976`、`window.rs:250-500`、`app/view.rs:479-485`、`platform.rs:405-412`、`examples/overlay.rs` |
| **原生系统菜单栏** | **无** | 仅有窗口内自绘 `Ui::menu_bar`；macOS `platform/apple/` 下无任何 `NSMenu` 代码，原生系统菜单尚在 Roadmap 远期规划中 | `ui/menu_bar.rs`、`guides/roadmap/` |
| **系统托盘** | **有（独立 crate）** | `cpui-desktop::Tray`：macOS (`NSStatusItem`+`NSMenu`)、Windows (通知区域，支持 Explorer 重启恢复)、Linux (`StatusNotifierItem` + `dbusmenu`，Plasma/Waybar/XFCE 可用，**GNOME 需 AppIndicator 扩展否则报 `Unavailable`**) | `crates/cpui-desktop/src/tray/`、`guides/desktop/` |
| **全局快捷键** | **有（独立 crate）** | `cpui-desktop::GlobalShortcuts`：macOS (Carbon HotKey)、Windows (`RegisterHotKey`)、Linux X11 (XGrabKey)、Linux Wayland (xdg-desktop-portal，要求 `.desktop` 文件与 `app_id` 匹配，且 **wlroots 系合成器 portal 不支持**) | `crates/cpui-desktop/src/global_shortcuts/`、`guides/desktop/` |
| **单实例与参数转发** | **有（独立 crate）** | `cpui-desktop::SingleInstance`：Unix 文件锁+Domain Socket、Windows 命名管道；支持传递命令行参数、`cwd` 与 Wayland `XDG_ACTIVATION_TOKEN` 配合 `focus_window_with_token` 唤起前台 | `crates/cpui-desktop/src/single_instance/`、`platform/linux/wayland.rs:86` |
| **系统通知** | **有（独立 crate）** | `cpui-notify::Notifications`：macOS/iOS (`UNUserNotificationCenter`)、Windows (WinRT Toast)、Linux (`org.freedesktop.Notifications`)，支持按 key 替换/移除与点击回调唤醒 | `crates/cpui-notify/src/lib.rs` |
| **剪贴板（文本 + 图片）** | **部分有（Wayland 有坑）** | 支持文本与 PNG 图片（`copy_text`, `clipboard_text`, `copy_image`, `clipboard_image`）；macOS/Windows 走原生 API；**Linux 仅走 X11 `CLIPBOARD`（支持 INCR 分片传输），在 Wayland 下依赖 XWayland，未实现 `ext/wlr-data-control`，纯 Wayland 或无 X11 焦点同步场景会读不到其他应用剪贴板** | `clipboard.rs`、`platform.rs:106-140`、`platform/linux.rs:1-7, 380-480` |
| **文件对话框** | **有** | `Ui::show_file_dialog`（非阻塞，支持打开文件/多选/目录/保存/过滤器）：macOS 原生面板、Windows Win32 对话框、Linux 优先 XDG Desktop Portal（Wayland 下用 `zxdg_exporter_v2` 绑定父窗），回退 `kdialog` / `zenity` | `file_dialog.rs`、`platform/linux/file_dialog.rs`、`wayland.rs:64` |
| **拖拽文件 / 文本（DnD）** | **部分有** | **拖入**：支持桌面全平台（`dropped_files`, `files_hovering`, `dropped_text`）；**拖出**（`Ui::drag_out`）：源码 `#[cfg(any(windows, target_os = "macos"))]`，**Linux 完全不支持** | `drag_out.rs`、`platform.rs:151-167`、`app/view.rs:1497-1510` |
| **无障碍（Accessibility）** | **有** | 深度集成 `accesskit = "0.25"` + `accesskit_winit = "0.34"`，支持 macOS VoiceOver、Windows Narrator/NVDA、Linux Orca；辅助技术未开启时零构建开销；支持自定义画布声明 `aria_role`/`aria_label`/`aria_range` | `access.rs`、`guides/accessibility/` |
| **国际化 / CJK 字体与 IME** | **有** | 内置 5 套 `Locale`（含简繁中文），可选 `i18n` feature 集成 Fluent `.ftl`（零分配 `t!` 宏 + 完整性检查）；Linux 通过 `dlopen` 加载 `libfontconfig` 实现系统字体回退（2s 超时保护 + 无 fontconfig 回退目录扫描），支持 `FontSet::cjk_language` 地区字形区分；完整 IME + X11 独立 XIM 客户端 | `i18n.rs`、`locale.rs`、`cpui-render/src/text/fontconfig.rs`、`platform/linux/xim.rs` |
| **原生窗口句柄逃生舱** | **有** | `Ui` 直接实现 `HasWindowHandle` 与 `HasDisplayHandle`（`raw_window_handle`），便于调用平台原生 API | `window.rs:675-698` |
| **异步 / 后台线程通信** | **有（无运行时耦合）** | 不依赖 `tokio`，通过 `Ui::waker()` / `AppControl::waker()` 获取线程安全的 `Waker`（内部 `EventLoopProxy::send_event(Event::Wake)`），任意后台线程或 `tokio` 任务完成后发送数据到 channel 并调用 `waker.wake()`，触发主线程执行 `App::update` 与重绘 | `app.rs:455-510`、`app/runner.rs:92-95` |

---

## 5. 真实案例分析：`Winc` 如何使用 CPUI

### 5.1 核心事实：只用了 `cpui-render` 与 `cpui-icons`，未使用 `cpui` 框架

源码核实结果（`winc/Cargo.toml:36-38` 及全仓库检索）：
```toml
# CPUI 的渲染层：文字整形、字形光栅化和 CPU 合成。
cpui-render = "0.4.3"
# CPUI 的图标集：零依赖的线性图标几何数据。
cpui-icons = "0.4.1"
```
- 全仓 20+ workspace crates 中，**没有任何文件 `use cpui::`**；仅 `winc-app`、`winc-layout`、`winc-theme`、`winc-typeset` 四个 crate 引入了 `cpui-render`（从 crates.io 正常语义化版本依赖，未用 git/path）。
- **历史原因**：`Winc` 建库于 `2026-11-04`，早于 `cpui`（`2026-11-28`）。`cpui` 的 `README.md:159` 与 `guides/design/` 明确说明：*“`cpui-render` 是从 `Winc` 拆分出来的渲染层”*。因此 `Winc` 是 **`cpui-render` 的原生母体与最佳实践案例**，而非 `cpui` 组件框架的应用案例。

### 5.2 `Winc` 基于 `cpui-render` 的架构实践

`Winc` 整体约 31.1 万行 `winc-app` 代码 + 9,262 行 `winc-layout` 代码，展现了直接基于 `cpui-render` + `winit` 构建超大型桌面应用的完整模式：

1. **启动优化与字体预加载**：主线程启动早期即在后台线程调用 `cpui_render::FontPreload::new(&set)`（`winc-app/src/lib.rs:279`），将耗时字体发现/加载移出冷启动关键路径，实现 macOS ~95 ms 首帧。
2. **自定义精细增量重绘**：`winc-app/src/app/lifecycle/damage.rs` 与 `window.rs:528` 直接调用 `renderer.base_next_frame(...)` 声明侧栏/顶栏/编辑区底色，在光标闪烁等高频局部变化时仅向 `renderer.damage_next_frame(rect)` 提交精确矩形，实现滚动 0.6 ms / 键入 1.0 ms。
3. **多窗口与跨窗口状态移交**：`winc-app/src/winc.rs` 自行实现 `winit::ApplicationHandler`，每个编辑窗口持有独立 `App`，通过 `WindowKey`、`WindowProxy`（带 `Recipient::Window`/`Active`）与 `Request` 枚举统一编排新建窗口、全局单例设置窗口、标签页跨窗口移交（`Handoff`）及配置广播。
4. **复杂视图与自建布局**：文件树、代码编辑器、分栏终端、Markdown/PDF/表格预览均由 `winc-layout` 计算几何、由 `winc-app/src/view/*` 直接通过 `cpui_render::Frame` 绘制，并手工收集每帧命中区（`app.hits`）。

### 5.3 `Winc` 暴露出的 `cpui` 能力缺口与 Workaround 启示

对比 `Winc` 与 `cpui` 的平台层代码，可以非常清晰地看出“重型真实桌面产品”需要、但 `cpui` 框架当前尚未覆盖或存在瑕疵的地方：

1. **Wayland 剪贴板 Workaround（关键！）**：`winc-app/Cargo.toml:70-74` 弃用了 X11-only 剪贴板方案，改用 `arboard = { features = ["wayland-data-control"] }`，并留下极其精准的工程注释：
   > *“不开时 arboard 只走 XWayland 的 X11 剪贴板，而合成器只在 X11 窗口获得焦点时才把 Wayland 剪贴板同步过去，winc 是原生 Wayland 窗口，读不到其他应用复制的内容。”*  
   而 `cpui` 当前（`v0.4.3`）的 `platform/linux.rs` 恰恰仍只走了 X11 `CLIPBOARD`！
2. **macOS 原生系统菜单栏**：`Winc` 在 `winc-app/src/macos/app_menu.rs`、`command_menus.rs`、`window_menu.rs` 中用 `objc2` 运行时注入 `winit` AppDelegate 构建了完整的 macOS 原生顶部菜单栏与 ⌘Q 拦截；而 `cpui` 目前没有原生菜单栏 API。
3. **Linux 无边框窗口视觉边界**：`winc-app/src/view.rs:172`（`draw_linux_window_border`）专门为 Linux 无边框窗口手工绘制 1px 外边框 + 柔和内边对比线，解决 Linux 无边框窗口在非最大化时缺少系统阴影与清晰边界的问题。
4. **macOS 内存立即归还系统**：`winc-app/src/lib.rs:52` 为 macOS 配置了自定义全局分配器 `LargeAlloc`（`mmap`/`munmap`），大块内存释放后立即归还操作系统以压低常驻内存；`cpui` 本身未包含自定义分配器。
5. **打包与自动更新**：`cpui` 官网推荐 `cargo-packager`，而 `Winc` 在 `xtask/` 与 `release/` 下投入了完整工程化的全平台打包与签名更新管线（macOS Sparkle + DMG + Homebrew、Windows NSIS/MSI + SignPath、Linux AppImage/deb/rpm/Arch repo）。

---

## 6. 主流 Rust GUI 框架横向对比

| 维度 | **cpui (`0.4.3`)** | **egui (`eframe`)** | **iced** | **gpui (Zed)** | **Slint** | **Tauri v2** |
|---|---|---|---|---|---|---|
| **渲染方式** | 纯 CPU 光栅化（`cpui-render`: HarfRust + Skrifa + Zeno） | GPU（wgpu/glow）为主 | GPU（wgpu）为主，可选 `tiny-skia` CPU（性能明显弱于 cpui） | 纯 GPU（Metal / DirectX / Vulkan / Blade） | CPU software 或 GPU（FemtoVG / Skia） | 系统 WebView（WKWebView / WebView2 / WebKitGTK） |
| **空闲内存 / 发布体积** | **极优**：~28 MB / 2–3 MB 单文件（零 GPU 驱动内存） | 中高：GPU 上下文下常 70–200+ MB / 5–10 MB | 中：wgpu 下常 50–150+ MB / 8–15 MB | 中高：GPU 管线与着色器下 ~50–170 MB / 10+ MB | 优~中：software ~50 MB，FemtoVG ~75+ MB / 3–8 MB | 体积小（~5–15 MB），但每个 WebView 进程常驻内存高（常 80–200+ MB，多浮窗尤为吃内存） |
| **编程范式与学习曲线** | 立即模式 + 栈上链式样式（Tailwind/shadcn 风格），无回调，**上手极快** | 立即模式，上手快，但布局能力弱于 Flexbox，默认视觉较朴素 | Elm/MVU 架构，消息枚举较繁琐，异步融合好 | 混合 Retained/Entity + Tailwind 风格，概念重、学习曲线陡峭 | 专属 `.slint` DSL + Rust 逻辑分离，跨语言友好 | Web 前端技术栈（React/Vue/Svelte + CSS），前端团队零门槛 |
| **生态与成熟度** | **极早期**（发布 <1 个月，外部 crate ~10 个，Bus Factor 低） | **高**（Rust IMGUI 事实标准，插件/图表/节点库丰富） | **中高**（System76 COSMIC 桌面采用，社区活跃） | **中**（Zed 生产验证，但 API 变动快、曾需 nightly、无内置基础输入框需依赖 gpui-component） | **高**（商业公司全职维护，API 稳定，文档完善） | **极高**（前端生态无限，桌面插件生态最全） |
| **中文 / CJK / IME / Linux** | **极强**：原生 CJK 排版/地区字形、X11 自研 XIM 候选窗定位、内置简繁 Locale；**但 Wayland 剪贴板依赖 XWayland** | 弱~中：默认不含 CJK 字体需自打包，IME 候选窗定位及 Linux 细节长期偏弱 | 中：借助 `cosmic-text` 排版不错，但 IME 尤其是 Linux/Wayland 边缘问题偶发 | 中高：CJK 排版强，但 Linux GPU 驱动兼容性与部分 IME 细节历史上坑较多 | 中高：支持系统字体与 IME，但自定义 CJK 细节控制不如自研渲染器 | **极强**：继承浏览器完整排版、CSS、IME 与无障碍能力（Linux WebKitGTK 偶有 Wayland/Nvidia 坑） |
| **悬浮窗 / 透明 / 置顶 / 穿透** | **强（Wayland 除外）**：内置全套 `Options` + `overlay.rs` 示例 + `cpui-desktop` 托盘/全局热键；**不支持毛玻璃与 Wayland layer-shell** | 一般：依赖 `winit`/`eframe` 透传，透明窗在多平台 GPU 驱动下兼容性参差 | 中：基于 `winit`，System76 生态有 `iced_layershell` 社区方案支持 Wayland layer-shell | 中：Zed 偏单/多主窗口编辑器，浮窗穿透/托盘并非重点 | 中：可通过底层后端定制，非开箱主打 | **强**：多窗口/透明/置顶/穿透/托盘/全局热键插件齐全，支持 Vibrancy/Acrylic 插件；但**多浮窗开多个 WebView 内存爆炸** |
| **License** | `Apache-2.0` | `MIT OR Apache-2.0` | `MIT` | `Apache-2.0` | GPLv3 / Royalty-Free（需署品牌）/ 商业授权 | `MIT OR Apache-2.0` |

> **针对 FloatSuite 的关键洞察**：如果 FloatSuite 需要同时开启 **多个轻量常驻悬浮窗**（例如悬浮便签、剪贴板、倒计时、快捷工具条等），Tauri 每个独立窗口都会带来可观的 WebView 内存开销，而 GPU 框架（egui/iced/gpui）也会因多窗口 swapchain/GPU 上下文显著抬高常驻内存。`cpui` 在**“多浮窗常驻 + 极低内存 + 现代组件视觉”**这一细分象限具有极强差异化优势。

---

## 7. 风险清单与落地建议（面向 FloatSuite）

### 7.1 风险清单与缓解策略

| 风险级别 | 风险项 | 具体表现与源码依据 | 缓解策略 |
|---|---|---|---|
| **高** | **Linux Wayland 浮窗能力缺失** | `cpui` 不支持 `zwlr_layer_shell_v1`；Wayland 下 `position`、`set_window_position`、`always_on_top`、`hide_window` 均失效，`skip_taskbar` 仅 Windows 生效（`app.rs:820-976`、`window.rs:250-350`） | 若 Linux 目标包含 Wayland 浮窗，需明确产品降级策略（如引导 XWayland 运行 `WINIT_UNIX_BACKEND=x11`，或自行通过 `raw_window_handle` / 独立 Wayland 适配层评估） |
| **高** | **项目极年轻与 Bus Factor 风险** | 建库仅 25 天，189+ commits 集中在单一核心作者；2 天内曾发生 Windows DXGI 引入并立即回退（`v0.4.2`→`v0.4.3`）；第三方生态近乎空白 | 架构上将业务逻辑与 UI 视图严格解耦（参考 Winc 将核心域逻辑拆成无 UI 依赖 crate）；锁定 `Cargo.lock` 与 minor 版本，做好必要时小幅维护 fork 的心理预期 |
| **中** | **Linux Wayland 原生剪贴板失效** | `platform/linux.rs` 仅走 X11 `CLIPBOARD`，在原生 Wayland 会话下可能无法读取其他 Wayland 应用复制内容（已由同团队 `Winc` 注释佐证） | 在 Linux 上绕过 `Ui::clipboard_text()`，直接集成 `arboard`（开启 `wayland-data-control`）作为剪贴板抽象层，或向上游贡献 Wayland 剪贴板 PR |
| **中** | **无系统原生菜单栏 & 无毛玻璃效果** | 无 macOS 顶部 `NSMenu`（仅窗口内自绘 `menu_bar`）；无 backdrop blur / vibrancy / acrylic 模糊特效 | 若 FloatSuite 为浮窗套件，通常可依靠系统托盘菜单（`cpui-desktop::Tray`）+ 窗口内菜单替代系统菜单栏；视觉上以高对比实色/微透明卡片 + 适度阴影替代毛玻璃（并谨记官方案例提示：大面积阴影滚动开销约 1.7×） |
| **中** | **Linux 不支持跨应用拖出 (`drag_out`) & Wayland 托盘/热键碎片化** | `drag_out` 仅编译于 Windows/macOS；GNOME 无 AppIndicator 扩展时托盘不可用；wlroots 合成器不支持 portal 全局热键 | 托盘与全局热键均做优雅降级（如 `Tray::new` 失败时直接展示主控浮窗，符合官方 `guides/desktop` 建议）；若需要 Linux 文件拖出，需自行补齐 Xdnd/Wayland data source |
| **低** | **纯 CPU 渲染的大面积高频重绘瓶颈** | 全屏持续动画、频繁缩放视频帧或高分辨率大面积阴影叠加会明显拉高 CPU 占用（如 6K 全屏持续重绘需注意帧预算） | 严格遵循 `cpui` 性能规范：空闲不调 `request_repaint`、大列表用 `ui.list`/`table`/`tree`、文字用 `format_args!`、图片预先解码为 `Bitmap`、重绘密集区减少阴影 |

### 7.2 落地前 PoC 验证清单（建议 2–3 天完成）

在正式决定采用 `cpui` 前，建议在 FloatSuite 的**首要目标操作系统与桌面环境**上搭建最小 PoC 仓库，逐项验证以下 5 个硬指标：

1. **多悬浮窗核心交互 PoC**（基于 `examples/overlay.rs` + `examples/windows.rs` 扩展）：
   - 同时开启 1 个控制窗 + 3 个无边框透明置顶浮窗（`decorations(false).transparent(true).always_on_top(true).focused(false).skip_taskbar(true)`）。
   - 验证：圆角外透明区域是否干净无黑边/锯齿；动态切换 `set_click_through(true/false)` 是否即时生效；无边框拖拽 `drag_window()` 与边缘缩放体验；多显示器不同 DPI（如 100% + 150%/200%）跨屏拖拽是否清晰无模糊。
   - **重点区分**：在 Linux 下分别测试 **X11** 与 **Wayland（GNOME / KDE / Hyprland 等）** 的实际表现差异。
2. **后台常驻套件联动 PoC**（集成 `cpui-desktop` + `cpui-notify` + `cpui::run_in_background`）：
   - 验证：无窗口启动常驻托盘 → 全局热键唤起/隐藏浮窗 → 单实例二次启动聚焦已有窗口 → 系统通知点击唤起对应浮窗。
3. **中文 IME 与跨应用剪贴板 PoC**：
   - 在 `text_input`、`textarea` 及 `canvas().ime()` 中使用系统中文输入法（fcitx5 / ibus / 微软拼音 / macOS 拼音），核实候选窗是否紧跟光标、快速上屏与退格无吞字/崩溃。
   - 测试从 Firefox/Chrome/终端复制文本和截图粘贴进 `cpui` 窗口，以及反向复制出去（重点测 Linux Wayland 会话，确认是否需要换用 `arboard`）。
4. **后台异步任务（Tokio）驱动与资源压测 PoC**：
   - 启动独立 `tokio` 运行时定时/高频通过 `mpsc` + `Waker::wake()` 推送状态到多个浮窗。
   - 测量：**空闲 60 秒 CPU 占用（应接近 0%）与常驻物理内存（RSS / phys_footprint）**、单浮窗 60Hz 局部数值更新时的 CPU 占用、3 个浮窗同时打开时的内存增量。
5. **工程构建与分发基准 PoC**：
   - 测量首次冷编译耗时、修改单个 UI 文件后的增量编译耗时（开启 `[profile.dev.package."*"] opt-level = 2`）、`release`（fat LTO + strip）二进制体积，以及 `cargo-packager` 在目标平台的打包产物可用性。

---

## 附录：关键一手参考出处索引

- **官方文档站点**：
  - 设计与分层：`https://cpui.io/zh-cn/guides/design/`
  - 布局指南：`https://cpui.io/zh-cn/guides/layout/`
  - 自定义组件与自绘 IME：`https://cpui.io/zh-cn/guides/widgets/`
  - 桌面集成（单实例/全局热键/托盘）：`https://cpui.io/zh-cn/guides/desktop/`
  - 国际化：`https://cpui.io/zh-cn/guides/i18n/`
  - 无障碍：`https://cpui.io/zh-cn/guides/accessibility/`
  - 性能预算与对比：`https://cpui.io/zh-cn/guides/performance/`
  - 路线图与版本策略：`https://cpui.io/zh-cn/guides/roadmap/`、`https://cpui.io/zh-cn/guides/versioning/`
  - 打包与分发：`https://cpui.io/zh-cn/guides/distribution/`
- **`DEEIX-AI/cpui` 核心源码（commit `19c602d` / `v0.4.3`）**：
  - 依赖与编译配置：`Cargo.toml`、`crates/cpui/Cargo.toml`、`crates/cpui-render/Cargo.toml`、`crates/cpui-desktop/Cargo.toml`
  - 变更记录：`CHANGELOG.md`（含 `#579` Windows DXGI 回退与 `#582` XIM 修复）
  - 窗口与浮窗选项：`crates/cpui/src/app.rs`、`crates/cpui/src/window.rs`、`crates/cpui/src/app/view.rs`、`crates/cpui/examples/overlay.rs`、`crates/cpui/examples/windows.rs`
  - 帧收敛、脏区与布局：`crates/cpui/src/context.rs`、`crates/cpui/src/context/damage.rs`、`crates/cpui/src/id.rs`、`crates/cpui/src/layout.rs`
  - 平台实现：`crates/cpui/src/platform.rs`、`crates/cpui/src/platform/linux.rs`、`crates/cpui/src/platform/linux/wayland.rs`、`crates/cpui/src/platform/linux/xim.rs`
  - 渲染与呈现：`crates/cpui-render/src/renderer.rs`、`parallel.rs`、`present.rs`、`present/soft.rs`、`present/layered.rs`、`present/wayland.rs`、`text/shaper.rs`、`text/fontconfig.rs`、`text/glyphs.rs`
- **`DEEIX-AI/Winc` 核心源码（commit `3d56b3a`）**：
  - 依赖核验：`Cargo.toml:36-38`、`crates/winc-app/Cargo.toml:17-18, 70-74`
  - 架构与绕过项：`crates/winc-app/src/lib.rs`、`crates/winc-app/src/winc.rs`、`crates/winc-app/src/view.rs`、`crates/winc-app/src/app/lifecycle/damage.rs`、`crates/winc-app/src/macos/app_menu.rs`
