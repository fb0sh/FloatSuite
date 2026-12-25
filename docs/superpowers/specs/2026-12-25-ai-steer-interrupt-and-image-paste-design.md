# AI 助手交互优化：排队插入 / 打断 Steer / 图片粘贴支持

## 意图与背景

当前 AI 侧栏在流式生成期间会锁死发送（按 `Enter` 无效，右下角仅剩「停止」按钮），用户无法边看输出边补充下一句指令或中途纠偏；同时输入框仅支持纯文本粘贴，无法直接粘贴报错截图、页面截图等图片给多模态模型分析。

## 方案选型（已确认）

- **流式生成期间按键约定（方案 2，用户已确认）**：
  - `Enter`：**排队插入（Queue Follow-up）**——不打断当前正在生成的回复，将输入框中的文字/图片/流量上下文加入待发队列胶囊，等本轮回复自然结束后自动无缝续发。
  - `Cmd/Ctrl + Enter`（或点击按钮「立即打断发送」）：**打断插入（Interrupt & Steer）**——立即取消当前流式请求，保留已生成的半截内容并标记「已打断」（若尚无输出则移除空占位），立刻将新消息（含队列/输入内容）发出以实时纠偏。
  - `Esc` 或点红色「停止」按钮：纯停止当前输出。
- **图片粘贴与多模态发送（零新增依赖）**：
  - 直接复用 `cpui 0.4.3` 原生跨平台 `Ui::clipboard_image()`（Linux 同步兼容 `arboard::Clipboard::get_image()`）与 `cpui::Bitmap::from_png` + `ui.image(&bitmap)` 缩略图渲染。
  - 输入框聚焦按 `Cmd/Ctrl+V` 时优先检测剪贴板图片，有图则生成缩略图芯片贴在输入框上方（单条最多 4 张、单张上限 4 MiB），无图则放行给 `TextInput` 正常粘贴文本；工具栏增加「添加图片」按钮走系统文件选择器（支持 PNG 缩略图预览及 JPEG/WebP/GIF 原图发送）。
  - OpenAI 兼容协议：纯文本消息维持 `{ role, content: "..." }`，含图片消息自动编码为 `{ role, content: [{ type: "text", ... }, { type: "image_url", image_url: { url: "data:image/...;base64,..." } }] }`。

## 核心改动

1. `crates/floatsuite-app/src/clipboard.rs`：新增 `Clipboard::read_image(ui)`。
2. `crates/floatsuite-app/src/file_dialog.rs`：新增 `DialogPurpose::AttachAiImage`。
3. `crates/floatsuite-app/src/backend.rs`：新增 `AiWireImage` / `AiWireMessage`，多模态序列化与单测。
4. `crates/floatsuite-app/src/state.rs`：`AiImageAttachment`、`AiQueuedPrompt`、`AiChatMessage.{images, interrupted}`、`AiState.{pending_images, queued_prompts}`，以及 `queue_ai_message`、`steer_ai_message`、`steer_queued_ai_message`、`remove_queued_ai_message`、`attach_ai_clipboard_image`、`attach_ai_image_file`、流完成后自动续发队列。
5. `crates/floatsuite-app/src/views/ai_sidebar.rs`：待发队列胶囊（含「立即插队」与「撤销」）、输入框缩略图条、用户气泡图片展示、「已打断」状态徽标、流式期间 `Enter` 排队 / `Mod+Enter` 打断 Steer 按钮与 `Mod+V` 图片粘贴捕获。
6. `crates/floatsuite-app/tests/workbench_harness.rs`：端到端 UI 行为测试覆盖排队自动续发、打断插入 Steer 与剪贴板图片粘贴发送。
