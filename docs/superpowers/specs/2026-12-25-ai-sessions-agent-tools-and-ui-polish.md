# AI 助手升级：会话历史管理、工作区文件 Agent 工具与 UI 细节打磨

## 意图与目标

1. **修复图片缩略图不显示 Bug**：`cpui 0.4.3` 对 `overflow_hidden()` 且未指定显式宽度的 `ui.row()` 会将宽度布局为 `0`（高度保留），导致图片与边框被裁掉。给裁剪容器补齐显式 `.w(w).h(h)` 即可完整渲染高清圆角缩略图。
2. **代码块操作按钮移至底部**：AI 生成的长代码/插件卡片中，顶栏仅保留文件名与行数，底栏放置 `[保存插件]` 与 `[复制]`，阅读到底部即可顺手点击。
3. **工作区隔离的历史会话管理**：
   - 在 `<workspace>/.floatsuite/data.db` 中新增系统保护表 `ai_sessions` 与 `ai_messages`（同步加入 `RESERVED_SYSTEM_TABLES`，禁止插件 SQL 读取）。
   - 打开工作区自动恢复最近一次活跃会话；AI 顶栏提供 **`+` 新会话** 与 **历史会话** 弹窗（按 `updated_at DESC` 排序，自动取首条提问作标题，支持切换与删除；切换时完整还原消息、图片缩略图、折叠思考与工具调用记录）。
4. **工作区文件读写 Agent 工具（OpenAI Function Calling，直接执行 + 自动热重载）**：
   - 升级 `backend.rs` SSE/JSON 响应解析，支持增量拼接 `delta.tool_calls` 与非流式 `message.tool_calls`，在后台 Tokio 任务中运行最多 12 轮的 Agent 工具循环（随时响应 `cancel_rx` 取消或 Steer 打断）。
   - 6 个严格锁死在工作区目录内的工具（`canonicalize` 越界检查，禁止写入 `history.flow` / `data.db` 等内部二进制库）：
     - `list_files(path?, max_depth?)`
     - `read_file(path, start_line?, end_line?)`
     - `search_files(query, path?)`
     - `get_active_context()`
     - `edit_file(path, target, replacement)`
     - `write_file(path, content, overwrite?)`
   - `edit_file` / `write_file` 成功后通过 `BackendEvent::AiWorkspaceMutated` 通知 UI 自动刷新文件树、重载未修改的已打开标签页，并在修改 `.floatsuite/plugins/` 时立即热重载插件；对话流中通过紧凑工具卡片实时展示每步工具调用状态与结果摘要。
