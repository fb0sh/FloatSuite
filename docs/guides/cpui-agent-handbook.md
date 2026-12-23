# CPUI Agent 开发手册（v0.4.3）

> **目标读者**：编写、修改与调试 `cpui` Rust GUI 代码的 AI Agent。  
> **基准版本**：`cpui = "0.4.3"`、`cpui-desktop = "0.4.3"`、`cpui-notify = "0.4.3"`、`cpui-test = "0.4.3"`（Rust `edition = "2024"`，MSRV `1.89`）。  
> **原则**：本文所有签名与模式均核验自 `DEEIX-AI/cpui` `v0.4.3` 源码。编写代码时严格按本手册的 API 与约束实现，不要套用 `egui` / `iced` / `gpui` 的命名习惯。

---

## 0. 项目脚手架与必配 `Cargo.toml`

`cpui` 是纯 CPU 光栅化引擎，debug 构建下 `opt-level = 0` 会导致软件光栅化明显卡顿。**新建项目时必须对依赖开启 `opt-level = 2`**：

```toml
[package]
edition = "2024"
rust-version = "1.89"

[dependencies]
cpui = "0.4.3"
# 按需启用 features: "jpeg", "webp", "i18n", "word-break"（泰/老/高棉/缅词典 +1.1 MB）
cpui-desktop = "0.4.3"   # 单实例 / 全局快捷键 / 系统托盘
cpui-notify = "0.4.3"    # 系统原生通知

[dev-dependencies]
cpui-test = "0.4.3"      # 无头 UI 与快照测试

[profile.dev.package."*"]
opt-level = 2
```

---

## 1. 八条硬性不变量（Writing Invariants）

写任何 CPUI 代码前，将以下 8 条作为强约束执行：

1. **单帧多轮收敛（`ui()` 可执行多次）**：框架在收到输入或布局变化时，会在单帧内重新运行 `App::ui`（最多 4 轮）直到界面稳定；事件结果（`.clicked()`/`.changed()`/`.submitted()`）仅在首轮返回 `true`。**将状态变更严格放在事件分支内**，不要在 `ui()` 顶层做无条件计数、累加或 IO。
2. **构建器借用与语句块规则**：每个控件构建器在 drop 或读取结果前一直可变借用 `&mut Ui`：
   - 链式构建前先调用 `let t = ui.theme();`。
   - 仅声明子控件的闭包一律写成**语句块并以分号结尾**：`|ui| { ui.text("hi"); }`（禁止把借用 `ui` 的 builder 当作闭包返回值）。
   - `match` 分支声明不同控件时，各分支以分号结尾或统一返回 `.response()`。
   - 需同时读取 `&self` 和传递 `&mut self.field` 给控件时，先拷贝局部 `let mut v = self.field;`，声明完控件后再写回 `self.field = v;`。
3. **零分配稳态与零空闲绘制**：
   - 动态文本统一传 `format_args!(...)`，避免每帧 `format!(...)` 堆分配。
   - 长数据列表使用 `ui.list` / `ui.table` / `ui.tree`（虚拟化），避免在 `for` 循环中声明上千个节点。
   - 图片预先解码为 `Bitmap` 保存在 `App` 中，不要在 `ui()` 内每帧解码。
   - **空闲时不调用 `ui.request_repaint()`**。定时刷新用 `ui.request_repaint_after(Duration)`；后台事件用 `Waker::wake()`。
4. **动态列表必须加 `ui.key`**：任何会增删、过滤、重排的循环项，必须包裹 `ui.key(stable_id, |ui| { ... })`（使用业务稳定 ID，不用数组下标 `i`），否则焦点、输入光标与 `ui.local` 状态会错位。
5. **尺寸与滚动容器契约**：
   - `w_fill()` / `h_fill()` / `Sizing::Grow` 只分配**父容器已确定的空间**。若父容器默认按内容收缩（Fit），需沿祖先链向上直到窗口逐层设置 `w_fill()` / `h_fill()` / 固定尺寸。
   - `ui.scroll()` 和 `.overflow_hidden()` 在滚动/主轴方向上**必须显式设置 `h(...)`、`h_fill()` 或 `max_h(...)`**（横向滚动设 `w`/`w_fill`/`max_w`；`.both_axes()` 宽高都设），否则会坍缩到仅剩 padding。
6. **异步与耗时任务严禁阻塞主线程**：耗时 IO、网络请求或 `tokio` 任务放在后台线程/运行时，通过 `mpsc` / `crossbeam` channel 发送结果并调用 `waker.wake()`；在 `App::update`（含无窗口场景）或 `App::ui` 中用 `try_recv()` / `try_iter()` 非阻塞消费。
7. **可测试性即无障碍性**：`cpui-test` 按 AccessKit `Role` + 名称查找控件。每个无可见文字的交互控件（图标按钮、开关、`slider`、`text_input`、自绘 `canvas`）**必须放入 `ui.field("标签")` 或显式标注 `.aria_label("...")`**。
8. **平台硬边界处理**：
   - **Linux Wayland 浮窗**：不支持 `zwlr_layer_shell_v1`；Wayland 下 `position`、`set_window_position`、`always_on_top`、`hide_window` 均无效，`skip_taskbar` 仅 Windows 生效。不可假设 `ui.window_position()` 返回 `Some`。
   - **Linux Wayland 剪贴板**：`cpui` 内置 `Ui::clipboard_text()` 在 Linux 仅走 X11 `CLIPBOARD`（依赖 XWayland）。若需原生 Wayland 稳定读写剪贴板，在 Linux 上改用 `arboard`（开启 `wayland-data-control` feature）封装剪贴板层。
   - **缺失能力**：不支持背景毛玻璃（backdrop blur / vibrancy / acrylic）；无 macOS 原生顶部 `NSMenu`（仅窗口内自绘 `ui.menu_bar()`）；`ui.drag_out()` 仅 Windows / macOS 支持。

---

## 2. 标准代码骨架（Verified Templates）

### 2.1 最小应用骨架

```rust
use cpui::{App, Options, Ui};

#[derive(Default)]
struct Counter {
    count: u32,
    name: String,
}

impl App for Counter {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().p(20).gap(12).children(|ui| {
            ui.heading(format_args!("计数: {}", self.count));
            ui.row().w_fill().gap(8).children(|ui| {
                if ui.button("加一").primary().clicked() {
                    self.count += 1;
                }
                let input = ui.text_input(&mut self.name).placeholder("输入名称");
                if input.submitted() {
                    self.count += 1;
                }
            });
        });
    }
}

fn main() -> Result<(), cpui::Error> {
    cpui::run(Options::new("Counter").size(420, 240), Counter::default())
}
```

### 2.2 多窗口 + 无边框透明置顶可穿透悬浮窗

```rust
use cpui::{App, IconName, Options, Ui, Window};

struct FloatApp {
    locked: bool,
    overlay_pos: Option<(f32, f32)>,
}

impl FloatApp {
    fn overlay_win() -> Window {
        Window::named("overlay")
    }

    fn draw_main(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().p(20).gap(12).children(|ui| {
            let open = ui.is_window_open(Self::overlay_win());
            if ui.button("打开浮窗").primary().disabled(open).clicked() {
                let mut opts = Options::new("Overlay")
                    .size(240, 56)
                    .resizable(false)
                    .decorations(false)
                    .transparent(true)
                    .always_on_top(true)
                    .focused(false)
                    .skip_taskbar(true);
                if let Some((x, y)) = self.overlay_pos {
                    opts = opts.position(x, y);
                }
                ui.open_window(Self::overlay_win(), opts);
            }
            ui.switch(&mut self.locked, "锁定浮窗（点击穿透）");
        });
    }

    fn draw_overlay(&mut self, ui: &mut Ui<'_>) {
        ui.set_click_through(self.locked);
        self.overlay_pos = ui.window_position().or(self.overlay_pos);

        // 透明窗口无默认底色，必须显式设置背景（如 .bg_surface()）
        ui.row()
            .fill()
            .px(14)
            .gap(8)
            .items_center()
            .rounded_full()
            .bg_surface()
            .bordered()
            .drag_window()
            .children(|ui| {
                ui.text("悬浮条");
                ui.spacer();
                if ui.button("关闭").icon(IconName::Close).icon_only().small().ghost().clicked() {
                    ui.close_window();
                }
            });
    }
}

impl App for FloatApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() == Self::overlay_win() {
            self.draw_overlay(ui);
        } else {
            self.draw_main(ui);
        }
    }
}
```

> **透明窗细节**：Windows 上 `transparent(true)` 强制无系统边框，全透明像素天然穿透点击；Linux X11 无合成器时退化为不透明。若仅想让小浮窗主体可拖拽且保留点击/右键处理，不在容器挂 `.drag_window()`，改为在该区域被按住时调用 `ui.drag_window()`。

### 2.3 后台常驻 + 单实例 + 托盘 + 全局热键（`cpui-desktop`）

> 关键规则：
> - `SingleInstance::acquire` 在 `main` 最前调用，持有实例直到退出。
> - `Tray::new` 在 `App::update` 内（事件循环启动后）创建，失败时优雅降级为直接打开主窗口（例如 GNOME 无 AppIndicator 扩展）。
> - `GlobalShortcuts::new(app_id)` 与 `Options::app_id(app_id)` 必须一致（Linux Wayland 要求匹配 `.desktop` 文件名）。
> - 重写 `App::update` 后关闭所有窗口不会自动退出，必须显式调用 `app.quit()`。

```rust
use cpui::{App, AppControl, Bitmap, Options, Shortcut, Ui, Window};
use cpui_desktop::{
    Acquired, Event as ShortcutEvent, GlobalShortcuts, SingleInstance, Tray, TrayEvent, TrayItem,
    TrayMenu,
};

const APP_ID: &str = "com.example.floatsuite";

struct SuiteApp {
    instance: SingleInstance,
    shortcuts: Option<GlobalShortcuts>,
    tray: Option<Tray>,
    tray_tried: bool,
}

impl App for SuiteApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().p(20).gap(10).children(|ui| {
            ui.heading("FloatSuite");
            if ui.button("隐藏到托盘").clicked() {
                ui.hide_window();
            }
        });
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        let waker = app.waker();
        self.instance.wake_with(waker.clone());
        if let Some(sc) = &self.shortcuts {
            sc.wake_with(waker.clone());
        }

        // 1) 懒初始化托盘（失败则直接开窗降级）
        if !self.tray_tried {
            self.tray_tried = true;
            let icon = Bitmap::from_rgba(32, 32, [37, 99, 235, 255].repeat(32 * 32)).unwrap();
            match Tray::new(APP_ID, &icon) {
                Ok(tray) => {
                    tray.wake_with(waker);
                    tray.set_tooltip("FloatSuite");
                    tray.set_menu(
                        &TrayMenu::new()
                            .item(TrayItem::new("show", "显示主窗口"))
                            .separator()
                            .item(TrayItem::new("quit", "退出")),
                    );
                    self.tray = Some(tray);
                }
                Err(_) => app.open_window(Window::MAIN, Options::new("FloatSuite").size(400, 300)),
            }
        }

        // 2) 单实例二次启动唤起（含 Wayland XDG_ACTIVATION_TOKEN）
        for act in self.instance.activations() {
            app.focus_window_with_token(Window::MAIN, act.activation_token());
        }

        // 3) 全局快捷键事件
        if let Some(sc) = &self.shortcuts {
            for ev in sc.events() {
                if let ShortcutEvent::Pressed(_) = ev {
                    if app.is_window_visible(Window::MAIN) {
                        app.hide_window(Window::MAIN);
                    } else {
                        app.open_window(Window::MAIN, Options::new("FloatSuite").size(400, 300));
                        app.focus_window(Window::MAIN);
                    }
                }
            }
        }

        // 4) 托盘事件
        let tray_events: Vec<_> = self.tray.iter().flat_map(Tray::events).collect();
        for ev in tray_events {
            match ev {
                TrayEvent::Clicked => {
                    app.open_window(Window::MAIN, Options::new("FloatSuite").size(400, 300));
                }
                TrayEvent::Menu(id) if id == "show" => {
                    app.open_window(Window::MAIN, Options::new("FloatSuite").size(400, 300));
                }
                TrayEvent::Menu(id) if id == "quit" => app.quit(),
                _ => {}
            }
        }

        // 5) macOS 点击 Dock 重开
        if app.reopened() && app.windows().is_empty() {
            app.open_window(Window::MAIN, Options::new("FloatSuite").size(400, 300));
        }
    }
}

fn main() -> Result<(), cpui::Error> {
    let instance = match SingleInstance::acquire(APP_ID) {
        Ok(Acquired::Held(inst)) => inst,
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(e) => panic!("single instance failed: {e}"),
    };
    let shortcuts = GlobalShortcuts::new(APP_ID).ok().inspect(|sc| {
        if let Some(k) = Shortcut::parse("mod-shift-space") {
            let _ = sc.register(k, "Toggle FloatSuite");
        }
    });
    cpui::run_in_background(
        Options::new("FloatSuite").app_id(APP_ID),
        SuiteApp { instance, shortcuts, tray: None, tray_tried: false },
    )
}
```

### 2.4 后台线程 / Tokio 异步任务 + `Waker`

```rust
use std::sync::mpsc::{self, Receiver};
use cpui::{App, AppControl, Ui};

enum BgMsg {
    Loaded(String),
}

struct AsyncApp {
    rx: Receiver<BgMsg>,
    tx: mpsc::Sender<BgMsg>,
    status: String,
    loading: bool,
}

impl App for AsyncApp {
    fn update(&mut self, _app: &mut AppControl<'_>) {
        // 即使当前没有窗口打开，Waker 也会先触发 update()
        for msg in self.rx.try_iter() {
            match msg {
                BgMsg::Loaded(s) => {
                    self.status = s;
                    self.loading = false;
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.button("拉取").loading(self.loading).clicked() {
            self.loading = true;
            let tx = self.tx.clone();
            let waker = ui.waker(); // Clone + Send + Sync
            std::thread::spawn(move || {
                // 或在 tokio::runtime::Handle::spawn 中执行异步请求
                let _ = tx.send(BgMsg::Loaded("完成".into()));
                waker.wake();
            });
        }
        ui.text(&self.status);
    }
}
```

### 2.5 动作系统（`actions!` + `Keymap` + `MenuBar` + `Toast`）

按钮、菜单项、全局窗内快捷键和 Toast 动作共享同一枚举，命令逻辑只写一次：

```rust
use cpui::{App, Keymap, Options, Ui};

cpui::actions! {
    enum Cmd {
        Save = "save",
        Undo = "undo",
    }
}

struct DocApp { dirty: bool }

impl App for DocApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.set_action_enabled(Cmd::Save, self.dirty);
        if ui.action(Cmd::Save) {
            self.dirty = false;
            ui.toast("已保存").action("撤销", Cmd::Undo);
        }
        if ui.action(Cmd::Undo) {
            self.dirty = true;
        }
        ui.menu_bar().children(|ui| {
            ui.menu("文件").children(|ui| {
                ui.menu_item("保存").action(Cmd::Save);
            });
        });
        ui.button("保存").primary().action(Cmd::Save);
    }
}

// 启动时注入键位表：mod = macOS Cmd / 其他平台 Ctrl
// let keymap = Keymap::new().bind("mod-s", Cmd::Save).bind("mod-z", Cmd::Undo);
// cpui::run(Options::new("Doc").keymap(keymap), DocApp { dirty: true })
```

---

## 3. 核心 API 速查表

### 3.1 `App` 生命周期与 `AppControl`

| 方法 | 触发时机与职责 |
|---|---|
| `App::ui(&mut self, ui: &mut Ui<'_>)` | 必实现。声明当前窗口界面并处理原地交互（一帧可运行多次）。 |
| `App::paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect)` | 可选。绘制 `ui.custom_area(tag, w, h)` 区域；只做纯绘制，不改业务状态。 |
| `App::close_requested(&mut self, window: Window) -> bool` | 可选。用户关闭窗口时询问；返回 `false` 拦截关闭（可借机打开确认 `alert_dialog`）。 |
| `App::update(&mut self, app: &mut AppControl<'_>)` | 可选。启动时、`Waker::wake()` 后、窗口关闭后触发（无窗口时也会跑）。默认实现为无窗口时 `app.quit()`。 |

`AppControl` 常用方法：`windows()`、`is_window_visible(w)`、`is_window_minimized(w)`、`reopened()`、`open_window(w, opts)`、`close_window(w)`、`request_close(w)`、`hide_window(w)`、`show_window(w)`、`focus_window(w)`、`focus_window_with_token(w, token)`、`minimize_window(w)`、`quit()`、`waker()`。

### 3.2 窗口配置（`Options`）与运行时控制（`Ui`）

| 能力 | 启动选项 (`Options`) | 运行时 (`Ui`) | 平台限制 |
|---|---|---|---|
| 尺寸与位置 | `.size(w, h)` `.min_size` `.max_size` `.position(x, y)` `.centered()` `.resizable(bool)` | `window_size()` `window_position()` `set_window_size(w, h)` `set_window_position(x, y)` `monitors()` `window_monitor()` | **Wayland**：忽略定位，`window_position()` 返回 `None` |
| 状态 | `.maximized(bool)` `.fullscreen(bool)` `.visible(bool)` `.focused(bool)` | `window_maximized()` `set_window_maximized(b)` `set_fullscreen(b)` `minimize_window()` `hide_window()` `focus_window()` `window_focused()` | **Wayland**：显示后不可 `hide_window()`；`focused(false)` 仅 Win/macOS |
| 浮窗与无边框 | `.decorations(bool)` `.transparent(bool)` `.always_on_top(bool)` `.click_through(bool)` `.skip_taskbar(bool)` `.parent(Window)` | `set_decorations(b)` `set_always_on_top(b)` `set_click_through(b)` `drag_window()` `show_window_menu(x, y)` | **Wayland**：不支持 `always_on_top` 与 layer-shell；`skip_taskbar` **仅 Windows**；Win 透明窗强制无边框 |
| macOS 集成栏 | `.integrated_title_bar(true)` | `title_bar_insets()` | 仅 macOS 生效；容器上加 `.drag_window()` |
| 提醒与角标 | `.icon(Bitmap)` `.app_id(id)` | `request_attention(Attention)` `cancel_attention()` `set_badge(d)` `clear_badge()` | Linux 不支持角标 |
| 主题与本地化 | `.appearance(Appearance)` `.theme(t)` `.themes(l, d)` `.keymap(k)` `.locale(l)` `.zoom(f)` `.font(s)` `.mono_font(s)` `.fonts(set)` | `set_appearance` `set_theme` `set_themes` `set_keymap` `set_locale` `set_language` `set_zoom` `set_text_scale` | 跨所有窗口全局生效 |

### 3.3 布局与样式链（`Ui` 容器 & `Style`）

| 类别 | 常用方法 |
|---|---|
| **容器** | `ui.row()`（横排交叉居中）、`ui.column()`（竖排左对齐）、`ui.flow()`（自动换行 + `ui.line_break()`）、`ui.stack()`（叠放）、`ui.grid(min_col_w)`、`ui.grid_cols(n)`（支持 `.col_weights(&[...])` / `.row_weights(&[...])` 与子项 `.col_span(k)`）、`ui.scroll()`（加 `.flex_row()` 横滚、`.both_axes()` 双向）、`ui.card()`、`ui.container(Style::...)`、`ui.resizable(...)` |
| **尺寸** | `.w(x)` `.h(x)` `.size(w, h)` `.w_fill()` `.h_fill()` `.fill()` `.w(Sizing::Grow(2.0))` `.w(Sizing::Percent(0.5))` `.min_w` `.max_w` `.min_h` `.max_h` `.aspect_ratio(r)` `.layout_priority(p)` |
| **内外边距与间距** | `.p(v)` `.px(v)` `.py(v)` `.pt/pr/pb/pl(v)` `.padding(Edges::xy(x, y))`；`.m/mx/my/mt/mr/mb/ml(v)`；`.gap(v)` `.gap_x(v)` `.gap_y(v)`；`ui.spacer()` |
| **对齐与定位** | `.justify_start/center/end/between/around/evenly()`；`.items_start/center/end/stretch/baseline()`；`.center()`；子项 `.self_start/center/end/stretch()` `.justify_self_*()`；脱离流 `.absolute().top/right/bottom/left/inset/inset_x/inset_y(v)`；视觉偏移 `.offset(x, y)` |
| **子树变换与响应** | `.scale(z)` `.translate(x, y)`（坐标换算用 `ui.subtree_scale()`）；容器内响应宽度用 `ui.available_width()` |
| **外观快捷** | `.bg(color)` `.bg_surface()` `.bg_muted()` `.bordered()` `.border(w, color)` `.rounded(r)` `.rounded_md()` `.rounded_lg()` `.rounded_full()` `.shadow_md()` `.opacity(a)` `.overflow_hidden()`；交互态 `.hover(|s| ...)` `.active(|s| ...)`；条件链 `.when(cond, \|x\| ...)` `.when_some(opt, \|x, v\| ...)` |
| **文字继承与修饰** | 容器/文字均可用：`.text_sm()` `.muted()` `.text_color(c)` `.text_size(px)` `.line_height(px)` `.tabular_nums(true)`；文字专用：`.mono()` `.truncate()` `.line_clamp(n)` `.text_align(Align::End)` `.letter_spacing(px)` |

### 3.4 内置组件签名速查

| 分类 | 精确调用方式与高频修饰 |
|---|---|
| **文字** | `ui.text(d)`、`ui.heading(d)`、`ui.title(d)`、`ui.rich_text::<Key>(\|t\| { t.text(..); t.bold(..); t.code(..); t.link(.., k); t.tag(.., k); }).selectable().clicked_key()` |
| **按钮与切换** | `ui.button(d)`（`.primary()` `.outline()` `.ghost()` `.danger()` `.link()` `.small()` `.large()` `.icon(IconName::..)` `.icon_only()` `.loading(bool)` `.disabled(bool)` `.action(Cmd)` `.tooltip(d)`）；`ui.checkbox(&mut bool, d)`；`ui.switch(&mut bool, d)`；`ui.radio(&mut v, val, d)`；`ui.radio_group(&mut v)`；`ui.toggle(&mut bool, d)`；`ui.toggle_group(&mut Option<V>)`；`ui.segmented(&mut v)` |
| **文本与数值** | `ui.text_input(&mut String)`（`.placeholder(d)` `.multiline(rows)` `.max_rows(n)` `.h_fill()` `.no_wrap()` `.mono()` `.autofocus()`；另有 `ui.textarea(&mut String)`）；`ui.number_input(&mut n, min..=max)`（`.no_steppers()`）；`ui.slider(&mut n, min..=max)`；`ui.range_slider(&mut lo, &mut hi, min..=max)`；`ui.color_picker(...)` |
| **选择与日期** | `ui.select(&mut v, &[(val, label)])`；`ui.combobox(&mut v, &items)`（`.creatable(&mut Option<String>)`）；`ui.multi_combobox(&mut Vec<V>, &items)`；`ui.tabs(&mut v, &items)`（`.closable()`）；`ui.date_picker(&mut Option<Date>)`；`ui.date_range_picker(&mut Option<(Date, Date)>)`；`ui.time_input(&mut Option<Time>)` |
| **虚拟化数据** | `ui.list(len).row_height(28).fill().show(\|ui, i\| { ... })`（变高用 `.estimated_row_height(h)`）；`ui.table(&[TableColumn::new("列")], len).selected(&mut opt).show(\|row, i\| { row.text(..); })`；`ui.tree(...)`；`ui.reorderable(&mut slice, key_fn)` |
| **浮层与对话框** | 锚定式：`let trig = ui.button("..").response(); ui.popover(&trig).side(Side::Bottom).children(\|ui\| { ... });`（同理 `hover_card` / `dropdown_menu` / `context_menu`）；键控式：`ui.open_dialog("k")` + `ui.dialog("k").children(...)` 或 `ui.alert_dialog("k", "标题").description(..).confirm("确认").danger().confirmed()`；淡出保持状态：`ui.reveal("k", open).restore_focus(&trig).children(\|ui, shown\| { ... })`；窗内可拖拽缩放面板：`ui.floating_panel(&mut (x, y)).resizable().closable().children(...)` |
| **表单与状态** | `ui.form().children(...)`；`ui.field("标签").required().error(..).children(...)`；`ui.progress(Option<f64>)`；`ui.badge(d)`；`ui.alert(d)`；`ui.spinner()`；`ui.kbd("⌘K")`；`ui.empty("无数据")`；`ui.toast(d)`（`.persistent().key("k")` + `ui.close_toast("k")`） |
| **文件对话框与拖放** | `ui.show_file_dialog("k", FileDialog::open_files().filter("PNG", &["png"]))` + `ui.file_dialog_result("k")` / `ui.file_dialog_outcome("k")`；拖入：`ui.dropped_files()` / `ui.files_hovering()` / `ui.dropped_text()`；窗内拖拽：`ui.drag_source(&res, \|\| payload)` + `ui.drop_target::<T>(&res).drop()`；跨应用拖出（Win/macOS）：`ui.drag_out(&res, \|\| DragOut::files(paths))` |

### 3.5 `Response` 与输入查询

- **常用 `Response` 方法**：`clicked()`、`double_clicked()`、`clicks()`、`secondary_clicked()`、`middle_clicked()`、`hovered()`、`pressed()`、`released()`、`changed()`、`submitted()`、`focused()`、`lost_focus()`、`pasted()`、`rect()`、`mark_changed()`。
- **焦点与键盘**：`ui.focus(&res)`、`ui.focus_on_open(&res)`、`ui.clear_focus()`、`ui.scroll_into_view(&res)`、`ui.key_pressed(Key::Escape)`、`ui.take_key(Key::Enter)`、`ui.shortcut_pressed(Shortcut::command('s'))`、`ui.key_pressed_on(&res, Key::Right)`、`ui.input()`。
- **输入框程序化编辑**：`ui.text_selection(&input)`、`ui.replace_text(&input, range, text)`、`ui.select_text(&input, range)`。
- **剪贴板**：`ui.copy_text(d)`、`ui.clipboard_text()`（仅在用户操作时调用，勿每帧读）、`ui.copy_image(ClipboardImage)`、`ui.clipboard_image()`。

### 3.6 自定义组件三阶梯与动画

1. **函数抽取**（首选）：`fn stat_card(ui: &mut Ui<'_>, title: &str, val: impl Display)`。
2. **组合 `impl Widget`**（多配置项/独立状态）：实现 `fn show(self, ui: &mut Ui<'_>) -> Response`，通过 `ui.add(MyWidget::new(...))` 放置；私有临时状态用 `ui.local(key, init)` / `ui.local_mut(key, init, |s| ...)`（按实例隔离，销毁自动 `Drop`）。
3. **自绘**：
   - 常规图形/图表：`ui.canvas(w, h).focusable().keys(&[...]).aria_role(Role::Slider).paint(|p| { ... })`（命令未变自动跳过重绘；不透明画布加 `p.opaque()` 启用遮挡裁剪；仅装饰加 `.pointer_events_none()`）。
   - 大内容/位图/裁剪：`ui.custom_area(tag, w, h)` + `App::paint(tag, frame, rect)`。
   - 自定义编辑器 IME：加 `.ime()`，用 `ui.ime_on(&res)` 读已提交文字，`p.ime()` / `p.ime_caret(rect)`（或 `ui.set_ime_caret(&res, rect)`）渲染预编辑文本并定位候选窗。
- **动画**：`ui.animate(key, target)` / `ui.animate_with(key, target, Motion)` / `ui.spring(key, target)` / `ui.spring_with(key, target, Spring)` / `ui.snap_spring(key, val)`。

### 3.7 主题与国际化

- **主题**：用 `Theme::light()` / `Theme::dark()` 配合 `.with_base_color(BaseColor::Slate)`、`.with_accent(Color::hex(0x2563eb))`、`.with_font_size(14.0)`、`.with_radius(8.0)`、`.compact()`；中间色用 `t.background.mix(t.accent, 0.12)` 避免硬编码色值（确保深浅色自适应）。
- **字号跨平台注意**：默认字号 macOS 为 `13px`，Win/Linux 为 `14px`；紧凑布局建议统一 `.with_font_size(14.0)` 或在 14px 下验测防截断。
- **i18n**：开启 `features = ["i18n"]`，用 `cpui::i18n::Translations::new().add("zh-CN", ftl).install()` + `t!("key", name = val)`；内置控件文案用 `Options::locale(Locale::zh_cn())` / `ui.set_locale(...)`。

---

## 4. 无头测试与验证闭环（`cpui-test`）

任何 UI 改动必须通过 `cpui-test` 行为测试（无需显示器，可在终端/CI 直接运行）。

### 4.1 角色映射速查

| 控件 | `Role` | 查找名称来源 |
|---|---|---|
| `ui.button` | `Role::Button` | 按钮文字（纯图标按钮需设标签或 `.aria_label`） |
| `ui.checkbox` / `ui.switch` | `Role::CheckBox` / `Role::Switch` | 控件标签或 `.aria_label` |
| `ui.text_input` / `ui.textarea` | `Role::TextInput` | 外层 `ui.field("名称")` 的标签，或 `.aria_label` |
| `ui.slider` | `Role::Slider` | `.aria_label` |
| `ui.text` / `ui.heading` | `Role::Label` / `Role::Heading` | 显示文本内容 |

### 4.2 标准行为与时间测试模板

```rust
#[cfg(test)]
mod tests {
    use std::time::Duration;
    use cpui::{Key, Shortcut};
    use cpui_test::{Harness, Role, Setup};

    #[test]
    fn workflow_behaves_correctly() {
        // 默认 800x600, scale=1, 浅色, 动效关闭；自定义用 Harness::with(Setup::new()..., app)
        let mut h = Harness::new(super::MyApp::default());

        // 严格查找（0 个或多个都会 panic，防止误点）
        h.click(Role::TextInput, "名称");
        h.type_text("Float");
        h.key(Key::Backspace);
        h.click(Role::Button, "保存");

        assert_eq!(h.app.name, "Floa");
        assert!(h.find(Role::Label, "已保存").is_some());

        // 测试延时提示/动画
        h.hover(Role::Button, "保存");
        h.advance(Duration::from_secs(1)); // 或 h.settle() 等过渡结束（勿用于无限 spinner）

        // 剪贴板复制结果在 FrameOutput 中验证
        let out = h.shortcut(Shortcut::command('c'));
        let _copied = out.clipboard.as_deref();

        // 视觉回归快照（按平台存 tests/snapshots/{linux,macos,windows}/name.png）
        // 录制/更新：CPUI_UPDATE_SNAPSHOTS=1 cargo test
        // h.assert_snapshot("main_view");
    }
}
```

> **中文字体测试提示**：`cpui_test::fonts()` 默认仅内嵌 Inter 与 Geist Mono（拉丁/希腊/西里尔）。如需在快照测试中渲染中文，通过 `Setup::new().fonts(fonts)` 在 `fonts.ui` 末尾追加项目内嵌中文字体。

### 4.3 交付完成标准（Definition of Done）

完成任意 CPUI 功能修改后，按顺序全部满足才算完成：
1. `cargo check --all-targets` 与 `cargo clippy --all-targets -- -D warnings` 零报错零警告。
2. `cargo test` 全绿，且新增/修改的交互逻辑均有对应的 `cpui-test::Harness` 行为测试（验证状态变化 + 无障碍 `Role`/名称可达性）。
3. 核查 4 项静态红线：
   - 无条件 `request_repaint()` 是否已清除（除非明确处于持续动画态）；
   - 动态列表循环是否全部包裹 `ui.key(stable_id, ...)`；
   - 所有 `ui.scroll()` 是否设置了滚动轴尺寸/上限；
   - 平台特性（透明/置顶/定位/剪贴板/托盘/热键）是否具备降级处理。

---

## 5. 常见编译与运行故障速查

| 症状 / 报错 | 根因 | 直接修复 |
|---|---|---|
| `cannot return value referencing local variable ui` | 闭包最后一行直接写了 `ui.text(...)` 且漏写分号，试图返回借用 `ui` 的 builder | 写成语句块并加分号：`\|ui\| { ui.text(...); }`；若需返回响应加 `.response()` |
| `cannot borrow *ui as immutable/mutable` 在链式调用中 | 在 builder 链中间调用了 `ui.theme()` 或读取 `ui` 其他方法 | 链式开始前先 `let t = ui.theme();` |
| `w_fill()` / `h_fill()` 不撑开 | 中间某层祖先容器是默认 Fit 尺寸，没有剩余空间可分 | 沿父链一直到根容器补全 `.w_fill()` / `.h_fill()` / `.fill()` |
| `ui.scroll()` 内容消失或高度坍缩为 0 | 滚动容器未指定滚动方向尺寸 | 补 `.h_fill()`、`.h(px)` 或 `.max_h(px)`（`.both_axes()` 宽高都补） |
| 某计数器每点击一次加 2 或动画异常快 | 状态变更写在了 `ui()` 主体而非事件返回值分支内，受单帧多轮收敛影响 | 移入 `if res.clicked()` / `if res.changed()` 或 `App::update` |
| 删除列表项后，下一项抢走焦点或残留旧输入状态 | 循环内未用 `ui.key`，按位置复用旧 ID | 用业务稳定 ID 包裹 `ui.key(item.id, \|ui\| { ... })` |
| Debug 运行掉帧/拖拽卡顿 | 纯 CPU 光栅化在 `opt-level = 0` 下编译 | 在根 `Cargo.toml` 加 `[profile.dev.package."*"] opt-level = 2` |
| `cpui-test` 找不到 `TextInput` / `Slider` | 控件缺少无障碍名称 | 将 `text_input` 放进 `ui.field("名称")`，或给控件加 `.aria_label("名称")` |
| `harness.settle()` 超时 panic（10s） | 界面上存在无限循环动画（如 `ui.spinner()` 或常驻 `request_repaint()`） | 改用 `harness.advance(Duration::from_millis(...))` |
| Linux Wayland 读不到其他应用复制的文本 | `cpui` 内置剪贴板仅走 X11 `CLIPBOARD` | Linux 上改用 `arboard` + `wayland-data-control` feature 替代 `ui.clipboard_text()` |
| Linux Wayland 浮窗定位/置顶/隐藏无效 | Wayland 协议限制且 `cpui` 未实现 `zwlr_layer_shell_v1` | 设计优雅降级，或引导在 XWayland 下运行（`WINIT_UNIX_BACKEND=x11`） |

---

## 6. 挂接到 `AGENTS.md` 的上下文指针（可直接复用）

按需将下面两行加入项目根目录 `AGENTS.md`，避免每次对话全量占用上下文：

```markdown
- **CPUI GUI 开发**：编写或修改任何 `cpui` / `cpui-desktop` / `cpui-notify` / `cpui-test` 代码（含布局、浮窗、后台唤醒、自定义控件、无头测试或修复编译/Wayland 兼容问题）前，先阅读 `docs/guides/cpui-agent-handbook.md`。
```
