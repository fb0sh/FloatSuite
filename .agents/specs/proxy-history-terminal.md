# Proxy、History 与终端规范

## `stream.proxy`（HTTP/HTTPS MITM 与 Burp 风格拦截流）

实现位于 [floatsuite-proxy](../../crates/floatsuite-proxy/src/lib.rs) 与 [proxy.rs](../../crates/floatsuite-app/src/views/proxy.rs)：

- **协议与证书**：
  - 共享全局本地 Root CA（支持导出 PEM/DER），按主机名/IP 动态签发含 X.509 AKI 扩展的叶证书并 LRU 缓存。
  - 原始 HTTP/1.1 线缆解析保留 Header 大小写与顺序；非 TLS `CONNECT` 与 `101 Switching Protocols` 自动切入双向透明隧道；超过 `10 MiB` 的请求/响应流式透传且不阻塞拦截。
- **拦截队列与交互**：
  - 顶部单行控制条：`Intercept on/off`、`Forward`、`Drop`、`Forward All`、`Drop All`、`发送到 Repeater`、监听地址、启动/停止代理、导出 CA 证书。关闭 Intercept 时自动放行队列中全部待处理请求。
  - 上半区队列列表显示 `Time | Type | Direction | Method | URL | Length`；点击任意条目切换检视，**右键任意行**提供 `Forward`、`Drop`、`发送到 Repeater`、`复制为 cURL`、`Forward All`、`Drop All`。
  - 队列为空时的空闲态提示下方直接渲染 `.floatsuite/stream.proxy` 文件内容（[workspace.rs](../../crates/floatsuite-core/src/workspace.rs) `DEFAULT_STREAM_PROXY_CONTENT`）：`{{HTTPS_PROXY_CMD}}` 与 `{{ROOT_CA_PATH}}` 在渲染时替换为实时导出命令与 Root CA 路径，并保留一键复制 `HTTPS_PROXY` 命令；旧占位注释与空文件自动升级为新模板。外部修改 `.floatsuite/stream.proxy` 由后台工作区文件监视器实时同步到空闲态。
  - 侧栏不再重复展示代理控制（原左下角 `Proxy` 摘要区已移除），启停/拦截/监听地址统一走顶部控制条与底部状态栏。
  - 下半区可拖拽分栏请求区支持 `Raw`（无边框实时编辑）、`Pretty`（JSON 自动美化）、`Hex`（十六进制视图）与 `Auto Content-Length` 开关；二进制或 `> 512 KiB` 请求体自动进入只读 Body 保护模式。

## `history.flow`（抓包历史）

实现位于 [storage.rs](../../crates/floatsuite-core/src/storage.rs) 与 [history.rs](../../crates/floatsuite-app/src/views/history.rs)：

- SQLite WAL 持久化（单工作区独立存储），列表采用 `ui.table` 虚拟化渲染 + 后台异步索引查询，选中行后按需懒加载原始请求/响应体。
- 支持关键字搜索（匹配 Host / Path / Method / 状态码及 `≤ 2 MiB` 的 gzip/deflate/brotli 解压载荷）、方法/状态码段/静态资源筛选。
- 支持 `Shift` 多选与右键批量删除、`发送到 Repeater`、`复制为 cURL`、`复制 URL` 与插件右键动作。

## 浮动终端（Winc 风格）

实现位于 [floatsuite-terminal](../../crates/floatsuite-terminal/src/lib.rs) 与 [terminal.rs](../../crates/floatsuite-app/src/views/terminal.rs)：

- **终端能力**：`portable-pty` + `vt100`，支持 TrueColor/256/16 色、粗体/暗色/斜体/下划线/反显、宽字符、bracketed paste、alternate screen、application cursor 与 10,000 行滚回缓存；同样式单元格批量合并绘制以降低 CPU 光栅化开销。
- **Winc 风格终端绘制**：`14pt` 左槽 / `8pt` 右底留白（与 Winc `GUTTER`/`PAD` 对齐）；聚焦时为 `cursor` 色实心方块光标并在方块内用底色反绘字形，失焦时为细线轮廓方块；Light 光标黑色、Dark 浅灰。
- **工作台交互**：
  - 底部终端以独立浮动卡片呈现，顶部 `6px` 隐形分隔条支持拖拽调高与双击重置，支持多标签会话、最大化/还原、升级为右侧主标签页以及从主标签页降级回底部面板。
  - 卡片头部对齐 Winc 终端面板：36pt 扁平标签条（当前标签实心胶囊、相邻非当前标签细竖线分隔、灰色运行状态点/黄色结束点、仅当前或悬停标签显示 `18×18` 关闭按钮）、标签放不下时不显示滚动条而是 `+` 旁出现 `⌄`「全部终端标签」菜单、移除头部分隔线；右侧操作按钮使用 Winc 图标语义（`PanelBottomToEditor` 移至主标签、`Expand/Shrink` 最大化还原、`CollapseDown` 收起）。
  - 画布支持鼠标拖选/双击选词/三击选行、悬浮细滚动条与“回到底部”悬浮胶囊；默认工作目录为当前打开的项目目录。
  - **焦点仲裁**：终端获焦时仅 `Cmd::active_in_terminal()` 白名单快捷键（侧栏/终端切换、Tab 切换等）由工作台截获，其余按键（含 `Ctrl+C`、`Ctrl+D` 等）直接透传给 PTY。
