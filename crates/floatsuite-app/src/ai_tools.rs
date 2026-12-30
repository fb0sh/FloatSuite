//! Workspace-jailed file and plugin-verification tools exposed to the built-in AI assistant via
//! OpenAI Function Calling: `list_files`, `read_file`, `search_files`, `get_active_context`,
//! `edit_file`, `write_file`, `check_plugin`, and `get_plugin_diagnostics`.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_WRITE_COUNTER: AtomicU64 = AtomicU64::new(1);

use floatsuite_plugin::{
    PluginCheckAction, PluginCheckAiMock, PluginCheckBrowserMock, PluginCheckEvent,
    PluginCheckHttpMock, PluginCheckHttpRequest, PluginCheckHttpResponse, PluginCheckOptions,
    PluginCheckTask, PluginLogLevel, PluginManager, PluginStatus, bundle_dir_for_entry,
    bundle_dir_for_path, check_plugin_source, is_plugin_bundle_dir, resolve_plugin_bundle_entry,
};

/// User decision returned by the global-plugin write confirmation dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiWriteApprovalDecision {
    /// Approve this single global-plugin write operation.
    AllowOnce,
    /// Approve all global-plugin write operations for the rest of the active chat session.
    AllowSession,
    /// Reject writing to global `~/.floatsuite/plugins/`.
    Deny,
}

/// Category of privileged AI tool action requiring explicit user confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiApprovalKind {
    /// Writing or editing files inside global `~/.floatsuite/plugins/`.
    #[default]
    GlobalPluginWrite,
    /// Reading, listing, or searching files/directories outside the active workspace.
    ExternalRead,
}

/// Request metadata shown in the user confirmation modal before writing to `~/.floatsuite/plugins/`
/// or reading files/directories outside the active workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiWriteApprovalRequest {
    pub kind: AiApprovalKind,
    pub tool_name: String,
    pub display_path: String,
    pub via_workspace_symlink: bool,
    pub action_summary: String,
    pub preview: String,
}

/// Blocking callback invoked on the tool worker thread when AI tries to mutate `~/.floatsuite/plugins/`.
pub type AiWriteApprover =
    Arc<dyn Fn(AiWriteApprovalRequest) -> AiWriteApprovalDecision + Send + Sync>;

/// Execution permission level for AI workspace/filesystem tools, selectable per-session from
/// the AI composer toolbar (`仅可查看` / `工作区内修改` / `完全权限`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiPermissionMode {
    /// Read-only inspection: allows reading/listing/searching/checking, blocks all file writes.
    ReadOnly,
    /// Default balanced mode: workspace files are writable (when workspace is trusted), while
    /// global `~/.floatsuite/plugins/` edits and external reads require explicit confirmation.
    #[default]
    WorkspaceWrite,
    /// Unrestricted full access: bypasses workspace sandboxing and confirmation modals for all
    /// read, list, search, edit, and write operations on any path.
    FullAccess,
}

impl AiPermissionMode {
    pub const ALL: [AiPermissionMode; 3] = [
        AiPermissionMode::ReadOnly,
        AiPermissionMode::WorkspaceWrite,
        AiPermissionMode::FullAccess,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            AiPermissionMode::ReadOnly => "仅可查看",
            AiPermissionMode::WorkspaceWrite => "工作区内修改",
            AiPermissionMode::FullAccess => "完全权限",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            AiPermissionMode::ReadOnly => "仅允许读取与检索，禁止修改任何文件",
            AiPermissionMode::WorkspaceWrite => "工作区可读写，全局插件写入与工作区外读取需确认",
            AiPermissionMode::FullAccess => "放开全部读写与路径限制，无需弹窗确认",
        }
    }

    /// Encodes mode to `u8` with `WorkspaceWrite == 0` so `AtomicU8::default()` matches the
    /// default balanced mode safely.
    pub const fn as_u8(self) -> u8 {
        match self {
            AiPermissionMode::WorkspaceWrite => 0,
            AiPermissionMode::ReadOnly => 1,
            AiPermissionMode::FullAccess => 2,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => AiPermissionMode::ReadOnly,
            2 => AiPermissionMode::FullAccess,
            _ => AiPermissionMode::WorkspaceWrite,
        }
    }
}

/// Structured notification emitted by the AI agent via the `notify_user` tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiToolNotice {
    pub title: Option<String>,
    pub message: String,
    pub tone: String,
}

/// Callback invoked by `notify_user` to emit a clickable workbench notification linked to the
/// originating AI chat session/tab.
pub type AiNoticeSink = Arc<dyn Fn(AiToolNotice) + Send + Sync>;

/// Workspace context snapshot passed into an AI agent turn.
#[derive(Clone, Default)]
pub struct AiWorkspaceContext {
    pub workspace_root: PathBuf,
    /// Optional global `~/.floatsuite` root so read-only tools can inspect `~/.floatsuite/docs/*`
    /// and `~/.floatsuite/plugins/*`, while writes to `~/.floatsuite/plugins/*` require approval.
    pub global_root: Option<PathBuf>,
    pub active_tab_summary: String,
    pub plugin_manager: Option<Arc<PluginManager>>,
    /// Latest `render(ctx)` error per plugin ID observed on open plugin pages.
    pub plugin_render_errors: HashMap<String, String>,
    /// Confirmation gate for writes targeting `~/.floatsuite/plugins/` (default `None` = deny).
    pub global_write_approver: Option<AiWriteApprover>,
    /// Optional sink for `notify_user` tool calls emitted by the AI agent.
    pub notice_sink: Option<AiNoticeSink>,
    /// Whether the active workspace is trusted for AI file write/edit operations (fail-closed `false`).
    pub allow_workspace_writes: bool,
    /// Active AI tool permission mode (`ReadOnly`, `WorkspaceWrite` [default], or `FullAccess`).
    pub permission_mode: AiPermissionMode,
    /// Optional live atomic permission mode shared with the UI thread so switching to
    /// `FullAccess` (or `ReadOnly`) mid-turn takes effect immediately on the next tool call.
    pub live_permission_mode: Option<Arc<std::sync::atomic::AtomicU8>>,
}

impl AiWorkspaceContext {
    /// Returns the live effective permission mode (reading `live_permission_mode` when wired).
    pub fn effective_permission_mode(&self) -> AiPermissionMode {
        self.live_permission_mode
            .as_ref()
            .map(|a| AiPermissionMode::from_u8(a.load(std::sync::atomic::Ordering::Acquire)))
            .unwrap_or(self.permission_mode)
    }
}

impl fmt::Debug for AiWorkspaceContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiWorkspaceContext")
            .field("workspace_root", &self.workspace_root)
            .field("global_root", &self.global_root)
            .field("active_tab_summary", &self.active_tab_summary)
            .field("has_plugin_manager", &self.plugin_manager.is_some())
            .field("plugin_render_errors", &self.plugin_render_errors)
            .field("has_global_write_approver", &self.global_write_approver.is_some())
            .field("has_notice_sink", &self.notice_sink.is_some())
            .field("allow_workspace_writes", &self.allow_workspace_writes)
            .field("permission_mode", &self.permission_mode)
            .finish()
    }
}

/// Result of executing one AI tool call against the workspace.
#[derive(Debug, Clone)]
pub struct AiToolOutcome {
    pub ok: bool,
    /// Compact one-line summary for the UI tool-call badge (e.g. `read_file .floatsuite/plugins/a.plugin`).
    pub summary: String,
    /// Short human-readable preview shown on the right side of the collapsed UI tool row.
    pub output_preview: String,
    /// Full JSON/text payload returned to the LLM as the `tool` role message.
    pub tool_result: String,
    /// Workspace file path created or modified by `edit_file` / `write_file`.
    pub mutated_path: Option<PathBuf>,
}

impl AiToolOutcome {
    /// Builds a bounded, human-readable detail block for the expandable AI tool-call drawer
    /// (up to 45 lines / 4 KiB on UTF-8 char boundaries) from `self.tool_result`.
    pub fn detail_preview(&self) -> String {
        let trimmed = self.tool_result.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        const MAX_DETAIL_LINES: usize = 45;
        const MAX_DETAIL_BYTES: usize = 4096;
        let mut out = String::new();
        let mut truncated = false;
        for (line_count, line) in trimmed.lines().enumerate() {
            if line_count >= MAX_DETAIL_LINES {
                truncated = true;
                break;
            }
            let sep = if line_count > 0 { 1 } else { 0 };
            if out.len() + sep + line.len() > MAX_DETAIL_BYTES {
                let budget = MAX_DETAIL_BYTES.saturating_sub(out.len() + sep);
                if budget > 0 {
                    if sep > 0 {
                        out.push('\n');
                    }
                    let mut end = budget.min(line.len());
                    while end > 0 && !line.is_char_boundary(end) {
                        end -= 1;
                    }
                    out.push_str(&line[..end]);
                }
                truncated = true;
                break;
            }
            if sep > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        if truncated {
            let total_lines = trimmed.lines().count();
            out.push_str(&format!("\n… (共 {total_lines} 行，已截断预览)"));
        }
        out
    }
}

const MAX_LIST_ENTRIES: usize = 200;
const MAX_READ_LINES: usize = 2_000;
const MAX_READ_BYTES: usize = 50 * 1024;
const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;
const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_HITS: usize = 60;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;

/// OpenAI-compatible `tools` schema array advertised to the model.
pub fn tool_definitions_json() -> serde_json::Value {
    let mut base = serde_json::json!([
        {
            "type": "function",
            "function": {
                "name": "get_active_context",
                "description": "获取当前工作台正在打开的标签页/文件/插件路径以及选中的流量摘要。当用户提到“当前插件”、“这个文件”或“刚才的请求”时应优先调用。",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "列出当前工作区目录、指定相对子目录、全局插件库 `~/.floatsuite/plugins`、只读文档目录 `~/.floatsuite/docs` 或 Agent 技能目录 `~/.floatsuite/agents/skills` 中的文件和文件夹；如需列出工作区之外的绝对路径或 `~/...` 目录，也可直接传入路径并会弹窗向用户申请只读授权（`~/.floatsuite/config`、`ca`、`agents/mcp.json` 等敏感路径除外）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的路径（留空或 '.' 表示根目录），或 `~/.floatsuite/plugins` / `~/.floatsuite/docs` / `~/.floatsuite/agents/skills`，或工作区外的绝对/`~/...` 路径（需用户确认）"
                        },
                        "max_depth": {
                            "type": "integer",
                            "description": "最大递归深度，默认 3，最大 6"
                        }
                    },
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "读取当前工作区内指定相对路径的文本文件内容（带行号），支持按行范围分页读取；支持直接只读访问全局插件 `~/.floatsuite/plugins/<name>.plugin/...`、文档 `~/.floatsuite/docs/*.md`、全局规则 `~/.floatsuite/agents/AGENTS.md` 与技能说明 `~/.floatsuite/agents/skills/...`；如需读取工作区之外的绝对路径或 `~/...` 文件，也可传入路径并会弹窗向用户申请只读授权（`~/.floatsuite/config`、`ca`、`agents/mcp.json` 等敏感路径除外）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的文件路径、全局插件路径 `~/.floatsuite/plugins/...`、只读文档 `~/.floatsuite/docs/...`、Agent 规则/技能 `~/.floatsuite/agents/AGENTS.md` / `~/.floatsuite/agents/skills/...`，或工作区外绝对/`~/...` 路径（需用户确认）"
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "起始行号（从 1 开始，默认 1）"
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "结束行号（含，默认最多返回 300 行）"
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "在当前工作区、全局插件库 `~/.floatsuite/plugins`、只读文档 `~/.floatsuite/docs` 或 Agent 规则/技能 `~/.floatsuite/agents/AGENTS.md` / `~/.floatsuite/agents/skills` 的文本文件中按关键词搜索匹配行（不区分大小写）；也可传入工作区外的绝对/`~/...` 路径并在用户确认后只读搜索。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "要搜索的子串关键词"
                        },
                        "path": {
                            "type": "string",
                            "description": "可选，限定搜索的相对子目录、文件路径、`~/.floatsuite/plugins` / `~/.floatsuite/docs` / `~/.floatsuite/agents/skills`，或工作区外绝对/`~/...` 路径（需用户确认）"
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "对工作区文件执行精确查找替换（工作区默认可读写，修改插件后自动热重载）；也可对全局插件 `~/.floatsuite/plugins/<name>.plugin/...`（含工作区软链接指向的全局插件）发起修改，但全局目录默认只读，写入前会弹窗请求用户确认。target 必须与现有文本完全一致。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的文件路径，或全局插件路径 `~/.floatsuite/plugins/<name>.plugin/...`（修改全局插件会触发用户确认弹窗）"
                        },
                        "target": {
                            "type": "string",
                            "description": "要被替换的原始精确文本片段"
                        },
                        "replacement": {
                            "type": "string",
                            "description": "替换后的新文本"
                        },
                        "replace_all": {
                            "type": "boolean",
                            "description": "若有多处匹配是否全部替换（默认 false，要求唯一匹配）"
                        }
                    },
                    "required": ["path", "target", "replacement"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "在当前工作区新建或覆写文本文件（默认新建插件到工作区 `.floatsuite/plugins/<name>.plugin/index.js`，工作区默认可读写）；当用户明确要求写入/修改全局插件时，可传入 `~/.floatsuite/plugins/<name>.plugin/...`，全局目录默认只读，写入前会自动弹窗请求用户确认。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的文件路径，或全局插件路径 `~/.floatsuite/plugins/<name>.plugin/...`（写入全局插件会触发用户确认弹窗）"
                        },
                        "content": {
                            "type": "string",
                            "description": "完整的文件 UTF-8 文本内容"
                        },
                        "overwrite": {
                            "type": "boolean",
                            "description": "文件已存在时是否覆写（默认 true）"
                        }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "check_plugin",
                "description": "在独立隔离的 QuickJS + 临时 .floatsuite/data/ 沙箱中全面校验指定的 .plugin/ 目录包（支持工作区 `.floatsuite/plugins/<name>.plugin` 或全局 `~/.floatsuite/plugins/<name>.plugin` 目录、入口脚本或包内任意子模块路径，自动解析 package.json 入口、相对子模块与 node_modules 依赖，拒绝旧单文件格式）：编译语法、manifest 与 actions 契约、floatsuite.bundle 资源读取、render(ctx) 页面结构 Schema（含出错位置 JSON 片段、递归统计含 drawer/dialog 在内的 node_count/table_count/open_overlays），并支持传入模拟 test_request / test_response / test_action（覆盖右键 onAction）/ test_http（为 floatsuite.http.* 与 onTask 主动探测注入模拟响应）/ test_ai（为 floatsuite.ai.{chat,json,agent} 注入按序消费的模拟 AI/toolCalls 响应）/ test_event / test_events（多步事件序列，自动跨步透传 setValues）/ test_page_mount（模拟离开页面派发打开浮层的 page_leave closeEvent 并以 mountId+1 / isFirstRender:true 重挂复测）/ test_task 进行无副作用 dry-run。每次新建或修改插件后必须调用此工具确认通过。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "工作区 `.floatsuite/plugins/<name>.plugin` 或全局 `~/.floatsuite/plugins/<name>.plugin` 目录包路径、入口文件或包内子模块路径"
                        },
                        "test_request": {
                            "type": "object",
                            "description": "可选，模拟 HTTP 请求以测试 onRequest(req) 及流量写入后的 render(ctx)",
                            "properties": {
                                "scheme": { "type": "string" },
                                "host": { "type": "string" },
                                "port": { "type": "integer" },
                                "method": { "type": "string" },
                                "path": { "type": "string" },
                                "query": { "type": "string" },
                                "headers": { "type": "object" },
                                "body": { "type": "string" }
                            }
                        },
                        "test_response": {
                            "type": "object",
                            "description": "可选，模拟 HTTP 响应以测试 onResponse(req, res) 及流量写入后的 render(ctx)",
                            "properties": {
                                "status": { "type": "integer" },
                                "reason": { "type": "string" },
                                "headers": { "type": "object" },
                                "body": { "type": "string" }
                            }
                        },
                        "test_action": {
                            "type": "object",
                            "description": "可选，模拟一次右键菜单动作以测试 onAction(actionId, ctx)（若触发 task.spawn 会自动衔接执行 onTask 与重渲染）",
                            "properties": {
                                "action_id": { "type": "string" },
                                "target": { "type": "string", "description": "history | proxy | repeater | editor | file | folder" },
                                "selection": { "type": "string" },
                                "request": { "type": "object" },
                                "response": { "type": "object" }
                            },
                            "required": ["action_id"]
                        },
                        "test_http": {
                            "type": "array",
                            "description": "可选，为沙箱内 floatsuite.http.* / fetch() / onTask 主动发包注入按顺序匹配的模拟 HTTP 响应（method/url 省略或 '*' 匹配全部，url 为不区分大小写的子串匹配）",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "method": { "type": "string" },
                                    "url": { "type": "string" },
                                    "status": { "type": "integer" },
                                    "headers": { "type": "object" },
                                    "body": { "type": "string" }
                                }
                            }
                        },
                        "test_ai": {
                            "type": "array",
                            "description": "可选，为沙箱内 floatsuite.ai.{chat,json,agent} 注入按 FIFO 顺序消费的模拟 AI 响应（支持 content / json / reasoning / toolCalls / error，以及可选 model 与 match 子串匹配）",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "model": { "type": "string" },
                                    "match": { "type": "string" },
                                    "content": { "type": "string" },
                                    "json": {},
                                    "reasoning": { "type": "string" },
                                    "toolCalls": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "id": { "type": "string" },
                                                "name": { "type": "string" },
                                                "arguments": {}
                                            },
                                            "required": ["name"]
                                        }
                                    },
                                    "error": { "type": "string" }
                                }
                            }
                        },
                        "test_browser": {
                            "type": "array",
                            "description": "可选，为沙箱内 floatsuite.browser.fetch / render 注入按 FIFO 顺序消费的模拟 Moli 动态渲染响应",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "url": { "type": "string" },
                                    "status": { "type": "integer" },
                                    "finalUrl": { "type": "string" },
                                    "title": { "type": "string" },
                                    "content": { "type": "string" },
                                    "html": { "type": "string" },
                                    "network": {},
                                    "screenshotBase64": { "type": "string" },
                                    "error": { "type": "string" }
                                }
                            }
                        },
                        "test_event": {
                            "type": "object",
                            "description": "可选，模拟单次页面交互事件以测试 onEvent(eventId, payload, ctx) 与重渲染",
                            "properties": {
                                "event_id": { "type": "string" },
                                "payload": {},
                                "values": { "type": "object" }
                            },
                            "required": ["event_id"]
                        },
                        "test_events": {
                            "type": "array",
                            "description": "可选，按顺序执行的页面交互事件序列（每步自动保留并合并上一步返回的 setValues 到 ctx.values，并回传每步 render_summary 含 node_count/table_count/open_overlays，可用于验证打开→关闭→同 id 再打开等时序行为）",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "event_id": { "type": "string" },
                                    "payload": {},
                                    "values": { "type": "object" }
                                },
                                "required": ["event_id"]
                            }
                        },
                        "test_page_mount": {
                            "type": "boolean",
                            "description": "可选，为 true 时在事件执行后模拟一次「离开插件页 → 重新切回挂载」：自动对打开中的 ui.drawer/ui.dialog 派发 closeEvent（reason: 'page_leave'）、合并其 setValues，再以 ctx.page.mountId + 1 / isFirstRender: true 重跑 render(ctx) 并检查是否残留打开的浮层"
                        },
                        "test_task": {
                            "type": "object",
                            "description": "可选，直接触发一次 onTask(name, payload, task) dry-run 并复测 render(ctx)",
                            "properties": {
                                "name": { "type": "string" },
                                "payload": {},
                                "title": { "type": "string" },
                                "ref": { "type": "string" }
                            },
                            "required": ["name"]
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_plugin_diagnostics",
                "description": "读取当前工作台已加载插件的真实运行状态、命中次数、编译/渲染报错及最近 floatsuite.log 日志，用于排查线上插件问题。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "plugin": {
                            "type": "string",
                            "description": "可选，指定插件 ID 或相对文件路径；留空返回全部插件状态"
                        }
                    },
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "notify_user",
                "description": "向工作台右下角通知中心发送一条提示/进展/告警消息。用户点击该通知卡片后会直接跳转回当前 AI 对话标签页。适用于长任务阶段汇报、重要发现提醒或需要用户关注的结论。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "message": {
                            "type": "string",
                            "description": "通知正文内容（简洁明了，建议 1–2 句）"
                        },
                        "title": {
                            "type": "string",
                            "description": "可选短标题（省略时默认使用当前 AI 对话标题）"
                        },
                        "tone": {
                            "type": "string",
                            "enum": ["info", "success", "warning", "danger"],
                            "description": "通知语义色调，默认 info"
                        }
                    },
                    "required": ["message"],
                    "additionalProperties": false
                }
            }
        }
    ]);
    let browser_tools = serde_json::json!([
        {
            "type": "function",
            "function": {
                "name": "browser_fetch",
                "description": "使用已按需安装的 Moli 无头浏览器引擎动态渲染并抓取网页（执行 JS/DOM/SPA 路由，输出 Markdown、语义树 semantic_tree_text、HTML 或含网络追踪的 JSON）。若用户尚未安装 Moli，会明确提示前往「设置 → 工作台与快捷键 → 浏览器与 Moli 无头引擎」一键下载。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "目标 HTTP/HTTPS URL"
                        },
                        "format": {
                            "type": "string",
                            "enum": ["markdown", "semantic_tree_text", "json", "html"],
                            "description": "输出格式，默认 markdown（需要网络追踪或原始 HTML 元信息时选 json）"
                        },
                        "wait": {
                            "type": "string",
                            "enum": ["done", "networkidle", "domstable"],
                            "description": "页面就绪等待策略，默认 done（SPA 推荐 networkidle）"
                        },
                        "wait_selector": {
                            "type": "string",
                            "description": "可选，等待指定 CSS 选择器出现后再输出"
                        },
                        "eval": {
                            "type": "string",
                            "description": "可选，页面就绪后执行一段 JavaScript 表达式"
                        },
                        "trace_network": {
                            "type": "boolean",
                            "description": "当 format 为 json 时记录动态触发的网络请求轨迹"
                        },
                        "use_proxy": {
                            "type": "boolean",
                            "description": "是否通过当前运行中的 FloatSuite 本机代理抓包（默认 false）"
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "description": "超时毫秒数（默认 30000，上限 120000）"
                        }
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "browser_open",
                "description": "复用用户本机已安装的图形浏览器（Chrome / Edge / Brave / Chromium 等），以独立临时配置启动一个可视化窗口并自动挂载 FloatSuite 代理，适合需要人工登录或交互式抓包的场景；留空 browser 时启动默认浏览器。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "可选，启动后打开的初始 URL"
                        },
                        "browser": {
                            "type": "string",
                            "description": "可选，指定浏览器 ID 或名称（如 chrome / edge / brave / chromium）；留空使用默认浏览器"
                        },
                        "use_proxy": {
                            "type": "boolean",
                            "description": "是否自动挂载 FloatSuite 本机代理（默认 true）"
                        }
                    },
                    "additionalProperties": false
                }
            }
        }
    ]);
    if let (Some(arr), Some(extra)) = (base.as_array_mut(), browser_tools.as_array()) {
        arr.extend(extra.iter().cloned());
    }
    let browser_console_tools = serde_json::json!([
        {
            "type": "function",
            "function": {
                "name": "browser_console_targets",
                "description": "列出当前 FloatSuite Browser Console（console.browser）所连接的真实浏览器（可见 Chrome/Edge 或无头 Moli）中已打开的所有页面标签页，包含 id、title、url 与当前选中状态。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "cdp_url": {
                            "type": "string",
                            "description": "可选，显式指定 CDP HTTP 地址（如 http://127.0.0.1:9222）；留空复用 console.browser 当前已连接的浏览器"
                        }
                    },
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "browser_console_eval",
                "description": "像操作 Chrome DevTools Console 一样，直接在当前已连接浏览器页面上下文中执行任意 JavaScript（支持顶层 await、调用页面前端签名函数、读取运行时状态或发送复用 Cookie/登录态的 fetch 请求），结果会实时同步显示到 console.browser。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "要执行的 JavaScript 表达式或语句（支持顶层 await）"
                        },
                        "target_id": {
                            "type": "string",
                            "description": "可选，指定在哪个标签页 ID 中执行；留空使用 console.browser 当前选中的标签页"
                        },
                        "cdp_url": {
                            "type": "string",
                            "description": "可选，显式指定 CDP HTTP 地址；留空复用 console.browser 当前连接"
                        },
                        "await_promise": {
                            "type": "boolean",
                            "description": "是否等待 Promise 结果（默认 true）"
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "description": "执行超时毫秒数（默认 20000，上限 120000）"
                        }
                    },
                    "required": ["code"],
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "browser_console_navigate",
                "description": "控制当前已连接的浏览器标签页导航到指定 URL（或 new_tab=true 时新建标签页打开），便于在真实登录态或代理环境下切换页面后再用 browser_console_eval 提取运行时数据。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "目标 HTTP/HTTPS URL"
                        },
                        "target_id": {
                            "type": "string",
                            "description": "可选，指定导航的标签页 ID；留空使用当前选中标签页"
                        },
                        "new_tab": {
                            "type": "boolean",
                            "description": "是否新开一个浏览器标签页（默认 false）"
                        },
                        "cdp_url": {
                            "type": "string",
                            "description": "可选，显式指定 CDP HTTP 地址；留空复用 console.browser 当前连接"
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "description": "超时毫秒数（默认 15000，上限 120000）"
                        }
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }
            }
        }
    ]);
    if let (Some(arr), Some(extra)) = (base.as_array_mut(), browser_console_tools.as_array()) {
        arr.extend(extra.iter().cloned());
    }
    base
}

/// Builds a concise UI summary before executing a tool call.
pub fn summarize_tool_call(name: &str, args_json: &str) -> String {
    let args: serde_json::Value =
        serde_json::from_str(args_json).unwrap_or(serde_json::Value::Null);
    match name {
        "get_active_context" => "获取当前标签页上下文".to_owned(),
        "list_files" => {
            let p = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(".");
            format!("列出目录 {p}")
        }
        "read_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            format!("读取 {p}")
        }
        "search_files" => {
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            format!("搜索 \"{q}\"")
        }
        "edit_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            format!("编辑 {p}")
        }
        "write_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            format!("写入 {p}")
        }
        "check_plugin" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            format!("校验插件 {p}")
        }
        "get_plugin_diagnostics" => {
            let target = args
                .get("plugin")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match target {
                Some(t) => format!("读取插件诊断 {t}"),
                None => "读取全部插件运行诊断".to_owned(),
            }
        }
        "notify_user" => {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let msg = args
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let label = title.unwrap_or(msg);
            if label.is_empty() {
                "发送工作台通知".to_owned()
            } else {
                let mut end = label.len().min(36);
                while end > 0 && !label.is_char_boundary(end) {
                    end -= 1;
                }
                format!("发送通知 · {}", &label[..end])
            }
        }
        "browser_fetch" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if url.is_empty() {
                "Moli 动态抓取网页".to_owned()
            } else {
                format!("Moli 抓取 {}", url.chars().take(48).collect::<String>())
            }
        }
        "browser_open" => {
            let b = args
                .get("browser")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match b {
                Some(name) => format!("打开本机浏览器 {name}"),
                None => "打开代理浏览器".to_owned(),
            }
        }
        "browser_console_targets" => "列出 Browser Console 标签页".to_owned(),
        "browser_console_eval" => {
            let code = args
                .get("code")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let short: String = code.lines().next().unwrap_or("").chars().take(42).collect();
            if short.is_empty() {
                "Browser Console 执行 JS".to_owned()
            } else {
                format!("Browser Console 执行: {short}")
            }
        }
        "browser_console_navigate" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            format!("Browser Console 跳转 {}", url.chars().take(44).collect::<String>())
        }
        other => {
            if let Some(rest) = other.strip_prefix("mcp__")
                && let Some((server, tool)) = rest.split_once("__")
            {
                format!("MCP {server} · {tool}")
            } else {
                format!("调用 {other}")
            }
        }
    }
}

/// Returns `true` when tool `name` is purely read-only and safe to execute concurrently in a
/// parallel batch (aligned with Pi `pi-agent-core` tool execution policy).
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "get_active_context"
            | "list_files"
            | "read_file"
            | "search_files"
            | "get_plugin_diagnostics"
    )
}

fn cap_tool_result(mut out: AiToolOutcome) -> AiToolOutcome {
    if out.tool_result.len() > MAX_TOOL_RESULT_BYTES {
        let mut end = MAX_TOOL_RESULT_BYTES;
        while end > 0 && !out.tool_result.is_char_boundary(end) {
            end -= 1;
        }
        let omitted = out.tool_result.len().saturating_sub(end);
        out.tool_result.truncate(end);
        out.tool_result.push_str(&format!(
            "\n... (tool output truncated at 64 KiB; {omitted} bytes omitted)"
        ));
    }
    out
}

/// Executes one workspace-jailed AI tool call synchronously (run on a blocking thread pool).
pub fn execute_tool(
    ctx: &AiWorkspaceContext,
    name: &str,
    args_json: &str,
) -> AiToolOutcome {
    let summary = summarize_tool_call(name, args_json);
    let args: serde_json::Value = match serde_json::from_str(args_json) {
        Ok(v) => v,
        Err(_) if args_json.trim().is_empty() => serde_json::json!({}),
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: format!("参数 JSON 解析失败: {err}"),
                tool_result: format!("Error: invalid tool arguments JSON: {err}"),
                mutated_path: None,
            };
        }
    };

    let outcome = match name {
        "get_active_context" => {
            let ws_name = ctx
                .workspace_root
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("workspace");
            let text = if ctx.active_tab_summary.trim().is_empty() {
                format!("workspace: {ws_name}\nactive_tab: (none)")
            } else {
                format!("workspace: {ws_name}\n{}", ctx.active_tab_summary)
            };
            AiToolOutcome {
                ok: true,
                summary,
                output_preview: "已获取当前工作台上下文".to_owned(),
                tool_result: text,
                mutated_path: None,
            }
        }
        "list_files" => tool_list_files(
            &ctx.workspace_root,
            ctx.global_root.as_deref(),
            ctx.global_write_approver.as_ref(),
            ctx.effective_permission_mode(),
            &args,
            summary,
        ),
        "read_file" => tool_read_file(
            &ctx.workspace_root,
            ctx.global_root.as_deref(),
            ctx.global_write_approver.as_ref(),
            ctx.effective_permission_mode(),
            &args,
            summary,
        ),
        "search_files" => tool_search_files(
            &ctx.workspace_root,
            ctx.global_root.as_deref(),
            ctx.global_write_approver.as_ref(),
            ctx.effective_permission_mode(),
            &args,
            summary,
        ),
        "edit_file" => tool_edit_file(
            &ctx.workspace_root,
            ctx.global_root.as_deref(),
            ctx.global_write_approver.as_ref(),
            ctx.allow_workspace_writes,
            ctx.effective_permission_mode(),
            &args,
            summary,
        ),
        "write_file" => tool_write_file(
            &ctx.workspace_root,
            ctx.global_root.as_deref(),
            ctx.global_write_approver.as_ref(),
            ctx.allow_workspace_writes,
            ctx.effective_permission_mode(),
            &args,
            summary,
        ),
        "check_plugin" => tool_check_plugin(ctx, &args, summary),
        "get_plugin_diagnostics" => tool_get_plugin_diagnostics(ctx, &args, summary),
        "notify_user" => tool_notify_user(ctx, &args, summary),
        "browser_fetch" => tool_browser_fetch(ctx, &args, summary),
        "browser_open" => tool_browser_open(ctx, &args, summary),
        "browser_console_targets" => tool_browser_console_targets(ctx, &args, summary),
        "browser_console_eval" => tool_browser_console_eval(ctx, &args, summary),
        "browser_console_navigate" => tool_browser_console_navigate(ctx, &args, summary),
        other => AiToolOutcome {
            ok: false,
            summary,
            output_preview: format!("未知工具: {other}"),
            tool_result: format!("Error: unknown tool '{other}'"),
            mutated_path: None,
        },
    };
    cap_tool_result(outcome)
}

fn tool_notify_user(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let message = args
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if message.is_empty() {
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "缺少 message".to_owned(),
            tool_result: "Error: notify_user requires a non-empty 'message' string.".to_owned(),
            mutated_path: None,
        };
    }
    let title = args
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tone = args
        .get("tone")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "info" | "success" | "warning" | "danger"))
        .unwrap_or_else(|| "info".to_owned());
    if let Some(sink) = ctx.notice_sink.as_ref() {
        sink(AiToolNotice {
            title: title.clone(),
            message: message.clone(),
            tone: tone.clone(),
        });
    }
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: "已发送工作台通知".to_owned(),
        tool_result: serde_json::json!({
            "sent": true,
            "title": title,
            "message": message,
            "tone": tone,
        })
        .to_string(),
        mutated_path: None,
    }
}

fn should_skip_dir(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules" | ".DS_Store")
}

fn should_skip_transient_file(name: &str) -> bool {
    name.ends_with("-wal")
        || name.ends_with("-shm")
        || name.ends_with("-journal")
        || name.contains(".tmp.")
}

fn is_write_protected_internal(rel: &Path) -> bool {
    let mut comps = rel.components();
    let Some(Component::Normal(first)) = comps.next() else {
        return false;
    };
    let first_lower = first.to_string_lossy().to_ascii_lowercase();
    if first_lower == ".git" {
        return true;
    }
    if first_lower != ".floatsuite" {
        return false;
    }
    let Some(Component::Normal(second)) = comps.next() else {
        return true;
    };
    let s = second.to_string_lossy().to_ascii_lowercase();
    s.starts_with("history.flow")
        || s.starts_with("history.db")
        || s == "session.json"
        || s == "agents.md"
        || s == "mcp.json"
        || s == "stream.proxy"
        || s == "config"
        || s == "chat"
        || s == "ca"
}

fn is_global_root_protected_rel(rel: &Path) -> bool {
    let mut comps = rel.components();
    let Some(Component::Normal(first)) = comps.next() else {
        return true;
    };
    let s = first.to_string_lossy().to_ascii_lowercase();
    s == "agents"
        || s == "agents.md"
        || s == "config"
        || s == "docs"
        || s == "ca"
        || s == "stream.proxy"
        || s == "chat"
        || s.starts_with("history.flow")
        || s.starts_with("history.db")
}

/// Canonicalizes `path` if it exists; otherwise canonicalizes its deepest existing ancestor
/// and appends the remaining non-existent segments.
fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let mut missing = Vec::new();
    let mut cur = path;
    loop {
        let name = cur.file_name()?.to_os_string();
        missing.push(name);
        cur = cur.parent()?;
        if let Ok(mut base) = fs::canonicalize(cur) {
            for seg in missing.into_iter().rev() {
                base.push(seg);
            }
            return Some(base);
        }
    }
}

/// Writes `data` atomically to `path` via a unique sibling temp file, preserving existing file
/// permissions when overwriting and refusing to follow a symlink at `path`.
fn atomic_write_preserving_perms(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let existing_perms = match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to overwrite a symlink target",
                ));
            }
            Some(meta.permissions())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent dir")
    })?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let seq = ATOMIC_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{file_name}.fs-ai-tmp.{}.{seq}",
        std::process::id()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.flush()?;
        if let Some(perms) = existing_perms {
            let _ = f.set_permissions(perms);
        }
        drop(f);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

struct ResolvedWorkspacePath {
    full_path: PathBuf,
    clean_rel: PathBuf,
    in_global_plugins: bool,
    via_workspace_symlink: bool,
}

/// Validates and resolves a workspace-relative path (or a symlink inside `.floatsuite/plugins/`
/// targeting an enabled plugin inside `<global_root>/plugins/`) without allowing `..`, absolute
/// paths, or symlink escapes outside the allowed roots.
fn resolve_workspace_path(
    workspace_root: &Path,
    global_root: Option<&Path>,
    raw_rel: &str,
    allow_empty: bool,
    for_write: bool,
) -> Result<ResolvedWorkspacePath, String> {
    let trimmed = raw_rel.trim();
    if trimmed.contains('\0') {
        return Err("path cannot contain NUL bytes".to_owned());
    }
    let rel_str = if trimmed.is_empty() || trimmed == "." {
        if allow_empty {
            ""
        } else {
            return Err("path cannot be empty".to_owned());
        }
    } else {
        trimmed.trim_start_matches("./")
    };

    if rel_str == "~" || rel_str.starts_with("~/") || rel_str.starts_with("~\\") {
        return Err(format!(
            "path '{raw_rel}' is outside allowed scope (allowed: workspace relative paths, ~/.floatsuite/plugins/*, and read-only ~/.floatsuite/docs/* / ~/.floatsuite/agents/AGENTS.md / ~/.floatsuite/agents/skills/*)"
        ));
    }

    let rel_path = Path::new(rel_str);
    let mut clean_rel = PathBuf::new();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean_rel.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "path '{raw_rel}' must be a relative path inside the workspace (no '..' or absolute path)"
                ));
            }
        }
    }

    if for_write && (clean_rel.as_os_str().is_empty() || is_write_protected_internal(&clean_rel)) {
        return Err(format!(
            "writing to protected path '{}' is not permitted",
            clean_rel.display()
        ));
    }

    let canon_root = fs::canonicalize(workspace_root)
        .map_err(|e| format!("failed to resolve workspace root: {e}"))?;
    let canon_ws_plugins = canon_root.join(".floatsuite").join("plugins");
    let canon_global_root = global_root.and_then(canonicalize_best_effort);
    let canon_global_plugins = global_root
        .map(|gr| gr.join("plugins"))
        .and_then(|p| canonicalize_best_effort(&p));

    // Walk every path component with `symlink_metadata` so dangling symlinks (`exists() == false`),
    // symlink escapes outside `canon_root`, and internal symlinks aliasing protected paths
    // (e.g. `.floatsuite/history.flow` or `.git`) are all caught before any read/write.
    // The sole sanctioned cross-root symlink is `<workspace>/.floatsuite/plugins/<plugin>` ->
    // `<global_root>/plugins/<plugin>`, representing a workspace-enabled global plugin.
    let mut resolved = canon_root.clone();
    let mut via_workspace_symlink = false;
    let mut comps = clean_rel.components();
    while let Some(comp) = comps.next() {
        let Component::Normal(seg) = comp else {
            continue;
        };
        resolved.push(seg);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::canonicalize(&resolved).map_err(|_| {
                    format!(
                        "path '{raw_rel}' traverses a dangling or unresolvable symlink"
                    )
                })?;
                let is_ws_plugin_link = resolved.parent() == Some(canon_ws_plugins.as_path())
                    && canon_global_plugins
                        .as_deref()
                        .is_some_and(|gp| target.starts_with(gp));
                if is_ws_plugin_link {
                    resolved = target;
                    via_workspace_symlink = true;
                } else if target.starts_with(&canon_root) {
                    resolved = target;
                } else {
                    return Err(format!(
                        "path '{raw_rel}' escapes the workspace directory via symlink"
                    ));
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for rest in comps {
                    if let Component::Normal(s) = rest {
                        resolved.push(s);
                    }
                }
                break;
            }
            Err(e) => {
                return Err(format!("failed to inspect path '{raw_rel}': {e}"));
            }
        }
    }

    // Check `canon_global_plugins` containment on the FINAL resolved path regardless of
    // `canon_root` (blocks `$HOME` or `~/.floatsuite` workspace approval bypasses).
    let in_global_plugins = canon_global_plugins
        .as_deref()
        .is_some_and(|gp| resolved.starts_with(gp));

    if via_workspace_symlink && !in_global_plugins {
        return Err(format!(
            "path '{raw_rel}' escapes the global plugins directory via symlink"
        ));
    }
    if !in_global_plugins && !resolved.starts_with(&canon_root) {
        return Err(format!(
            "path '{raw_rel}' escapes the workspace directory via symlink"
        ));
    }

    if for_write && !in_global_plugins {
        let canon_rel = resolved
            .strip_prefix(&canon_root)
            .map_err(|_| format!("path '{raw_rel}' escapes the workspace directory"))?;
        if canon_rel.as_os_str().is_empty() || is_write_protected_internal(canon_rel) {
            return Err(format!(
                "writing to protected path '{}' is not permitted",
                canon_rel.display()
            ));
        }
        // If the workspace root is `$HOME` or `~/.floatsuite`, also guard protected global files.
        if let Some(gr) = canon_global_root.as_deref()
            && let Ok(gr_rel) = resolved.strip_prefix(gr)
            && is_global_root_protected_rel(gr_rel)
        {
            return Err(format!(
                "writing to protected global path '{}' is not permitted",
                clean_rel.display()
            ));
        }
    }

    Ok(ResolvedWorkspacePath {
        full_path: resolved,
        clean_rel,
        in_global_plugins,
        via_workspace_symlink,
    })
}

/// Resolves `~/.floatsuite/plugins` and `~/.floatsuite/plugins/<sub...>` strictly jailed inside
/// `<global_root>/plugins/` (never allowing traversal into `config/`, `ca/`, `docs/`, etc.).
///
/// Does NOT create `<global_root>/plugins/` on disk; directory creation is deferred until after
/// interactive user approval succeeds.
fn resolve_global_plugins_path(
    global_root: &Path,
    raw_path: &str,
    allow_empty: bool,
    for_write: bool,
) -> Option<Result<(PathBuf, PathBuf), String>> {
    let trimmed = raw_path.trim().replace('\\', "/");
    let sub = if trimmed == "~/.floatsuite/plugins" || trimmed == "~/.floatsuite/plugins/" {
        ""
    } else {
        trimmed.strip_prefix("~/.floatsuite/plugins/")?
    };
    let plugins_root = global_root.join("plugins");
    match fs::symlink_metadata(&plugins_root) {
        Ok(meta) if meta.file_type().is_symlink() => Some(Err(
            "global plugins directory cannot be a symlink".to_owned(),
        )),
        Ok(_) => Some(
            resolve_workspace_path(&plugins_root, None, sub, allow_empty, for_write).map(|res| {
                let display = if res.clean_rel.as_os_str().is_empty() {
                    PathBuf::from("~/.floatsuite/plugins")
                } else {
                    PathBuf::from("~/.floatsuite/plugins").join(res.clean_rel)
                };
                (res.full_path, display)
            }),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !for_write {
                return Some(Err("global plugins directory does not exist".to_owned()));
            }
            if sub.contains('\0') {
                return Some(Err("path cannot contain NUL bytes".to_owned()));
            }
            let rel_str = if sub.trim().is_empty() || sub.trim() == "." {
                if allow_empty {
                    ""
                } else {
                    return Some(Err("path cannot be empty".to_owned()));
                }
            } else {
                sub.trim().trim_start_matches("./")
            };
            let mut clean_sub = PathBuf::new();
            for comp in Path::new(rel_str).components() {
                match comp {
                    Component::CurDir => {}
                    Component::Normal(seg) => clean_sub.push(seg),
                    Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                        return Some(Err(format!(
                            "path '{raw_path}' must stay inside ~/.floatsuite/plugins/"
                        )));
                    }
                }
            }
            if clean_sub.as_os_str().is_empty() || is_write_protected_internal(&clean_sub) {
                return Some(Err(format!(
                    "writing to protected path '{}' is not permitted",
                    clean_sub.display()
                )));
            }
            let Some(canon_global) = canonicalize_best_effort(global_root) else {
                return Some(Err("failed to resolve global root directory".to_owned()));
            };
            let full = canon_global.join("plugins").join(&clean_sub);
            let display = PathBuf::from("~/.floatsuite/plugins").join(&clean_sub);
            Some(Ok((full, display)))
        }
        Err(e) => Some(Err(format!(
            "failed to inspect global plugins directory: {e}"
        ))),
    }
}

fn resolve_external_read_candidate(
    workspace_root: &Path,
    global_root: Option<&Path>,
    raw_path: &str,
) -> Option<Result<(PathBuf, PathBuf), String>> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed.contains('\0') {
        return None;
    }

    let expanded = if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let home = global_root
            .and_then(|gr| gr.parent().map(Path::to_path_buf))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))?;
        let rest = trimmed.trim_start_matches('~').trim_start_matches(['/', '\\']);
        if rest.is_empty() {
            home
        } else {
            home.join(rest)
        }
    } else {
        let p = Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else if p.components().any(|c| matches!(c, Component::ParentDir)) {
            workspace_root.join(p)
        } else {
            return None;
        }
    };

    let Some(canon) = canonicalize_best_effort(&expanded) else {
        return Some(Err(format!("failed to resolve external path '{raw_path}'")));
    };

    // Never allow reading sensitive FloatSuite global directories (`config/` with API keys,
    // `ca/` with CA private keys, or `agents/mcp.json` with MCP env/header secrets), even via
    // external-read approval.
    if let Some(canon_global) = global_root.and_then(canonicalize_best_effort)
        && let Ok(rel) = canon.strip_prefix(&canon_global)
    {
        let mut comps = rel.components();
        if let Some(Component::Normal(first)) = comps.next() {
            let seg = first.to_string_lossy().to_ascii_lowercase();
            if matches!(seg.as_str(), "config" | "ca") {
                return Some(Err(format!(
                    "path '{raw_path}' is inside protected global directory (~/.floatsuite/{seg}/) and cannot be read by AI"
                )));
            }
            if seg == "agents"
                && let Some(Component::Normal(second)) = comps.next()
                && second.to_string_lossy().eq_ignore_ascii_case("mcp.json")
            {
                return Some(Err(format!(
                    "path '{raw_path}' is a protected MCP credential file (~/.floatsuite/agents/mcp.json) and cannot be read by AI"
                )));
            }
        }
    }

    Some(Ok((canon, PathBuf::from(trimmed))))
}

/// Unrestricted path resolver used ONLY when `AiPermissionMode::FullAccess` is explicitly
/// selected by the user. Supports workspace-relative paths (including `..`), `~/` paths,
/// `~/.floatsuite/...`, and absolute paths with zero sandbox or approval restrictions.
fn resolve_full_access_path(
    workspace_root: &Path,
    global_root: Option<&Path>,
    raw_path: &str,
    allow_empty: bool,
) -> Result<(PathBuf, PathBuf), String> {
    let trimmed = raw_path.trim();
    if trimmed.contains('\0') {
        return Err("path cannot contain NUL bytes".to_owned());
    }
    if trimmed.is_empty() || trimmed == "." {
        if allow_empty {
            return Ok((workspace_root.to_path_buf(), PathBuf::new()));
        }
        return Err("path cannot be empty".to_owned());
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized == "~/.floatsuite" || normalized == "~/.floatsuite/" {
        if let Some(gr) = global_root {
            return Ok((gr.to_path_buf(), PathBuf::from("~/.floatsuite")));
        }
    } else if let Some(rest) = normalized.strip_prefix("~/.floatsuite/")
        && let Some(gr) = global_root
    {
        return Ok((gr.join(rest), PathBuf::from(trimmed)));
    }
    let full = if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let home = global_root
            .and_then(|gr| gr.parent().map(Path::to_path_buf))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .ok_or_else(|| "cannot resolve home directory for '~' path".to_owned())?;
        let rest = trimmed
            .trim_start_matches('~')
            .trim_start_matches(['/', '\\']);
        if rest.is_empty() {
            home
        } else {
            home.join(rest)
        }
    } else {
        let p = Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace_root.join(p)
        }
    };
    Ok((full, PathBuf::from(trimmed)))
}

#[allow(clippy::too_many_arguments)]
fn resolve_readable_path_with_approval(
    root: &Path,
    global_root: Option<&Path>,
    approver: Option<&AiWriteApprover>,
    permission_mode: AiPermissionMode,
    tool_name: &str,
    action_summary: &str,
    raw_path: &str,
    allow_empty: bool,
) -> Result<(PathBuf, PathBuf), String> {
    if permission_mode == AiPermissionMode::FullAccess {
        return resolve_full_access_path(root, global_root, raw_path, allow_empty);
    }
    if let Some(res) = global_root.and_then(|gr| {
        resolve_global_plugins_path(gr, raw_path, allow_empty, false)
            .or_else(|| resolve_global_docs_read_path(gr, raw_path, allow_empty))
    }) {
        return res;
    }

    match resolve_workspace_path(root, global_root, raw_path, allow_empty, false) {
        Ok(r) => Ok((r.full_path, r.clean_rel)),
        Err(ws_err) => {
            let Some(ext_res) = resolve_external_read_candidate(root, global_root, raw_path) else {
                return Err(ws_err);
            };
            let (full_path, display_path) = ext_res?;
            let Some(approver) = approver else {
                return Err(ws_err);
            };
            let req = AiWriteApprovalRequest {
                kind: AiApprovalKind::ExternalRead,
                tool_name: tool_name.to_owned(),
                display_path: display_path.to_string_lossy().replace('\\', "/"),
                via_workspace_symlink: false,
                action_summary: action_summary.to_owned(),
                preview: full_path.to_string_lossy().replace('\\', "/"),
            };
            match approver(req) {
                AiWriteApprovalDecision::AllowOnce | AiWriteApprovalDecision::AllowSession => {
                    Ok((full_path, display_path))
                }
                AiWriteApprovalDecision::Deny => Err(format!(
                    "user denied reading external path '{}'",
                    display_path.display()
                )),
            }
        }
    }
}

fn tool_list_files(
    root: &Path,
    global_root: Option<&Path>,
    approver: Option<&AiWriteApprover>,
    permission_mode: AiPermissionMode,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let max_depth = args
        .get("max_depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(3)
        .clamp(1, 6) as usize;

    let resolved = resolve_readable_path_with_approval(
        root,
        global_root,
        approver,
        permission_mode,
        "list_files",
        "列出工作区外目录",
        rel,
        true,
    );
    let (target, clean_rel) = match resolved {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    if !target.is_dir() {
        let err = format!("'{}' is not a directory", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let canon_ws_plugins = fs::canonicalize(root)
        .ok()
        .map(|r| r.join(".floatsuite").join("plugins"));
    let canon_global_plugins = global_root
        .map(|gr| gr.join("plugins"))
        .and_then(|p| fs::canonicalize(p).ok());

    let mut entries = Vec::new();
    let mut truncated = false;
    collect_dir_entries(
        &target,
        &clean_rel,
        canon_ws_plugins.as_deref(),
        canon_global_plugins.as_deref(),
        0,
        max_depth,
        &mut entries,
        &mut truncated,
    );
    let count = entries.len();
    let mut body = entries.join("\n");
    if truncated {
        body.push_str(&format!("\n... (truncated at {MAX_LIST_ENTRIES} entries)"));
    }
    if body.is_empty() {
        body = "(empty directory)".to_owned();
    }
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("{count} 项"),
        tool_result: body,
        mutated_path: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_dir_entries(
    dir: &Path,
    rel_prefix: &Path,
    canon_ws_plugins: Option<&Path>,
    canon_global_plugins: Option<&Path>,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
) {
    if depth >= max_depth || out.len() >= MAX_LIST_ENTRIES {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = read_dir.filter_map(Result::ok).collect();
    items.sort_by_key(|e| e.file_name());

    let in_ws_plugins_dir = canon_ws_plugins.is_some_and(|p| p == dir);

    for entry in items {
        if out.len() >= MAX_LIST_ENTRIES {
            *truncated = true;
            return;
        }
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if should_skip_dir(&name) || should_skip_transient_file(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let child_rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(&*name)
        } else {
            rel_prefix.join(&*name)
        };
        let display_rel = child_rel.to_string_lossy().replace('\\', "/");
        if ft.is_symlink() {
            // Traverse workspace-enabled global plugin symlinks inside `.floatsuite/plugins/`.
            if in_ws_plugins_dir
                && let Some(gp) = canon_global_plugins
                && let Ok(target) = fs::canonicalize(entry.path())
                && target.starts_with(gp)
                && target.is_dir()
            {
                out.push(format!("{display_rel}/ (symlink -> global plugin)"));
                collect_dir_entries(
                    &target,
                    &child_rel,
                    canon_ws_plugins,
                    canon_global_plugins,
                    depth + 1,
                    max_depth,
                    out,
                    truncated,
                );
            }
            continue;
        }
        if ft.is_dir() {
            out.push(format!("{display_rel}/"));
            collect_dir_entries(
                &entry.path(),
                &child_rel,
                canon_ws_plugins,
                canon_global_plugins,
                depth + 1,
                max_depth,
                out,
                truncated,
            );
        } else if ft.is_file() {
            out.push(display_rel);
        }
    }
}

fn resolve_global_docs_read_path(
    global_root: &Path,
    raw_path: &str,
    allow_dir_root: bool,
) -> Option<Result<(PathBuf, PathBuf), String>> {
    let trimmed = raw_path.trim().replace('\\', "/");
    if trimmed == "~/.floatsuite/agents/AGENTS.md" {
        return Some(
            resolve_workspace_path(global_root, None, "agents/AGENTS.md", false, false)
                .map(|r| (r.full_path, PathBuf::from("~/.floatsuite/agents/AGENTS.md"))),
        );
    }
    if trimmed == "~/.floatsuite/AGENTS.md" {
        let rel = if global_root.join("agents").join("AGENTS.md").exists() {
            "agents/AGENTS.md"
        } else {
            "AGENTS.md"
        };
        let display = if rel == "agents/AGENTS.md" {
            "~/.floatsuite/agents/AGENTS.md"
        } else {
            "~/.floatsuite/AGENTS.md"
        };
        return Some(
            resolve_workspace_path(global_root, None, rel, false, false)
                .map(|r| (r.full_path, PathBuf::from(display))),
        );
    }
    if trimmed == "~/.floatsuite/agents/skills"
        || trimmed == "~/.floatsuite/agents/skills/"
        || trimmed.starts_with("~/.floatsuite/agents/skills/")
    {
        let sub = if trimmed == "~/.floatsuite/agents/skills"
            || trimmed == "~/.floatsuite/agents/skills/"
        {
            if !allow_dir_root {
                return None;
            }
            ""
        } else {
            trimmed.strip_prefix("~/.floatsuite/agents/skills/")?
        };
        let skills_root = global_root.join("agents").join("skills");
        return match fs::symlink_metadata(&skills_root) {
            Ok(meta) if meta.file_type().is_symlink() => Some(Err(
                "global agents skills directory cannot be a symlink".to_owned(),
            )),
            Ok(_) => Some(
                resolve_workspace_path(&skills_root, None, sub, allow_dir_root, false).map(|r| {
                    let display = if r.clean_rel.as_os_str().is_empty() {
                        PathBuf::from("~/.floatsuite/agents/skills")
                    } else {
                        PathBuf::from("~/.floatsuite/agents/skills").join(r.clean_rel)
                    };
                    (r.full_path, display)
                }),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Err(
                "global agents skills directory does not exist".to_owned(),
            )),
            Err(e) => Some(Err(format!(
                "failed to inspect global agents skills directory: {e}"
            ))),
        };
    }
    let sub = if trimmed == "~/.floatsuite/docs" || trimmed == "~/.floatsuite/docs/" {
        if !allow_dir_root {
            return None;
        }
        ""
    } else {
        trimmed.strip_prefix("~/.floatsuite/docs/")?
    };
    let docs_root = global_root.join("docs");
    match fs::symlink_metadata(&docs_root) {
        Ok(meta) if meta.file_type().is_symlink() => Some(Err(
            "global docs directory cannot be a symlink".to_owned(),
        )),
        Ok(_) => Some(
            resolve_workspace_path(&docs_root, None, sub, allow_dir_root, false).map(|r| {
                let display = if r.clean_rel.as_os_str().is_empty() {
                    PathBuf::from("~/.floatsuite/docs")
                } else {
                    PathBuf::from("~/.floatsuite/docs").join(r.clean_rel)
                };
                (r.full_path, display)
            }),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Err(
            "global docs directory does not exist".to_owned(),
        )),
        Err(e) => Some(Err(format!("failed to inspect global docs directory: {e}"))),
    }
}

const MAX_MENTION_FILES: usize = 8;
const MAX_MENTION_BYTES_PER_FILE: usize = 24 * 1024;
const MAX_MENTION_TOTAL_BYTES: usize = 64 * 1024;

/// Extracts unique `@path` file mentions from a user prompt (supporting both bare `@src/main.rs`
/// and quoted `@"dir with spaces/file.txt"` tokens).
pub fn extract_file_mentions(prompt: &str) -> Vec<String> {
    let bytes = prompt.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ok = if i == 0 {
                true
            } else {
                prompt[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| {
                        c.is_whitespace()
                            || matches!(
                                c,
                                '(' | '[' | '{' | '"' | '\'' | '，' | '、' | '：' | '；' | '（' | '【'
                            )
                    })
            };
            if prev_ok {
                let start = i + 1;
                if start < bytes.len() && bytes[start] == b'"' {
                    if let Some(rel_end) = prompt[start + 1..].find('"') {
                        let raw = prompt[start + 1..start + 1 + rel_end].trim();
                        if !raw.is_empty() && !out.iter().any(|p| p == raw) {
                            out.push(raw.to_owned());
                            if out.len() >= MAX_MENTION_FILES {
                                break;
                            }
                        }
                        i = start + 1 + rel_end + 1;
                        continue;
                    }
                } else {
                    let mut end = start;
                    while end < bytes.len() {
                        let ch = prompt[end..].chars().next().unwrap();
                        if ch.is_whitespace()
                            || matches!(
                                ch,
                                ',' | ';'
                                    | ')'
                                    | ']'
                                    | '}'
                                    | '"'
                                    | '\''
                                    | '`'
                                    | '，'
                                    | '。'
                                    | '、'
                                    | '；'
                                    | '：'
                                    | '？'
                                    | '！'
                                    | '）'
                                    | '】'
                            )
                        {
                            break;
                        }
                        end += ch.len_utf8();
                    }
                    let raw = prompt[start..end].trim_end_matches(['.', ':', '?', '!']);
                    if !raw.is_empty() && !out.iter().any(|p| p == raw) {
                        out.push(raw.to_owned());
                        if out.len() >= MAX_MENTION_FILES {
                            break;
                        }
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += prompt[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

const MAX_MENTION_DIR_DEPTH: usize = 4;
const MAX_MENTION_DIR_ENTRIES: usize = 120;
const MAX_MENTION_INLINE_DIR_FILES: usize = 8;

/// Safely reads one `@`-mentioned text file using the exact same read-only scope rules as
/// `read_file` (workspace files, `~/.floatsuite/plugins/*`, `~/.floatsuite/docs/*`, and
/// `~/.floatsuite/AGENTS.md`; never secrets/config or escaping symlinks).
pub fn read_referenced_file_for_prompt(
    workspace_root: &Path,
    global_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
) -> Option<(String, String, bool)> {
    let resolved = global_root
        .and_then(|gr| {
            resolve_global_plugins_path(gr, raw_path, false, false)
                .or_else(|| resolve_global_docs_read_path(gr, raw_path, false))
        })
        .unwrap_or_else(|| {
            resolve_workspace_path(workspace_root, global_root, raw_path, false, false)
                .map(|r| (r.full_path, r.clean_rel))
        })
        .ok()?;
    let (target, clean_rel) = resolved;
    if !target.is_file() {
        return None;
    }
    let meta = fs::metadata(&target).ok()?;
    if meta.len() > MAX_WRITE_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(&target).ok()?;
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return None;
    }
    let display = clean_rel.to_string_lossy().replace('\\', "/");
    let text = String::from_utf8_lossy(&bytes);
    if text.len() <= max_bytes {
        Some((display, text.into_owned(), false))
    } else {
        let mut cut = max_bytes.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        Some((display, text[..cut].to_owned(), true))
    }
}

fn is_mention_skipped_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".venv" | "__pycache__"
    )
}

fn is_mention_skipped_file_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low == "history.flow"
        || low == "stream.proxy"
        || low == "session.json"
        || low.ends_with(".db")
        || low.ends_with(".sqlite")
        || low.ends_with(".sqlite3")
        || low.ends_with(".png")
        || low.ends_with(".jpg")
        || low.ends_with(".jpeg")
        || low.ends_with(".gif")
        || low.ends_with(".webp")
        || low.ends_with(".ico")
        || low.ends_with(".pdf")
        || low.ends_with(".zip")
        || low.ends_with(".wasm")
}

/// Safely summarizes one `@`-mentioned directory (workspace, `~/.floatsuite/plugins/*`, or
/// `~/.floatsuite/docs/*`) into a bounded tree listing plus inline contents for small folders.
pub fn read_referenced_folder_for_prompt(
    workspace_root: &Path,
    global_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
) -> Option<(String, String)> {
    let resolved = global_root
        .and_then(|gr| {
            resolve_global_plugins_path(gr, raw_path, true, false)
                .or_else(|| resolve_global_docs_read_path(gr, raw_path, true))
        })
        .unwrap_or_else(|| {
            resolve_workspace_path(workspace_root, global_root, raw_path, false, false)
                .map(|r| (r.full_path, r.clean_rel))
        })
        .ok()?;
    let (target, clean_rel) = resolved;
    if !target.is_dir() {
        return None;
    }

    let mut display = clean_rel.to_string_lossy().replace('\\', "/");
    if !display.ends_with('/') {
        display.push('/');
    }

    let mut tree_lines: Vec<String> = Vec::new();
    let mut text_files: Vec<(String, PathBuf)> = Vec::new();
    let mut truncated_tree = false;

    fn walk_dir_tree(
        dir: &Path,
        prefix: &str,
        depth: usize,
        tree_lines: &mut Vec<String>,
        text_files: &mut Vec<(String, PathBuf)>,
        truncated: &mut bool,
    ) {
        if depth > MAX_MENTION_DIR_DEPTH || tree_lines.len() >= MAX_MENTION_DIR_ENTRIES {
            *truncated = true;
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<(String, PathBuf, bool, u64)> = Vec::new();
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = ft.is_dir();
            if is_dir && is_mention_skipped_dir_name(&name) {
                continue;
            }
            if !is_dir && is_mention_skipped_file_name(&name) {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            entries.push((name, entry.path(), is_dir, size));
        }
        entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

        for (name, path, is_dir, size) in entries {
            if tree_lines.len() >= MAX_MENTION_DIR_ENTRIES {
                *truncated = true;
                break;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if is_dir {
                tree_lines.push(format!("- {rel}/"));
                if depth < MAX_MENTION_DIR_DEPTH {
                    walk_dir_tree(&path, &rel, depth + 1, tree_lines, text_files, truncated);
                }
            } else {
                tree_lines.push(format!("- {rel} ({size} B)"));
                if size <= MAX_MENTION_BYTES_PER_FILE as u64 {
                    text_files.push((rel, path));
                }
            }
        }
    }

    walk_dir_tree(
        &target,
        "",
        0,
        &mut tree_lines,
        &mut text_files,
        &mut truncated_tree,
    );

    let mut out = String::new();
    if tree_lines.is_empty() {
        out.push_str("(empty directory)");
    } else {
        out.push_str(&tree_lines.join("\n"));
        if truncated_tree {
            out.push_str("\n... (truncated; call list_files / read_file for more)");
        }
    }

    // For compact folders (e.g., a `.floatsuite/site/<host>/<port>/<path>/` endpoint folder or a
    // small plugin/module directory), also inline small UTF-8 text files within the byte budget.
    if !text_files.is_empty() && text_files.len() <= MAX_MENTION_INLINE_DIR_FILES {
        let mut remaining = max_bytes.saturating_sub(out.len());
        for (rel, path) in text_files {
            if remaining < 128 {
                break;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if bytes.iter().take(4096).any(|&b| b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let per_file_cap = remaining.min(8 * 1024);
            let (slice, cut_note) = if text.len() <= per_file_cap {
                (text.as_ref(), "")
            } else {
                let mut cut = per_file_cap.min(text.len());
                while cut > 0 && !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                (&text[..cut], "\n... (truncated)")
            };
            let snippet = format!("\n\n<file path=\"{display}{rel}\">\n{slice}{cut_note}\n</file>");
            if snippet.len() > remaining {
                break;
            }
            remaining = remaining.saturating_sub(snippet.len());
            out.push_str(&snippet);
        }
    } else if out.len() > max_bytes {
        let mut cut = max_bytes.min(out.len());
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n... (truncated)");
    }

    Some((display, out))
}

/// Expands valid `@path` workspace/plugin/docs file and folder mentions in `prompt` into a
/// prepended `<referenced_files>` context block for the wire payload sent to the LLM.
pub fn expand_prompt_file_mentions(
    workspace_root: &Path,
    global_root: Option<&Path>,
    prompt: &str,
) -> String {
    expand_prompt_file_mentions_with_attached(workspace_root, global_root, &[], prompt)
}

/// Expands explicitly attached `@` file/folder chips (`attached_mentions`) together with any
/// inline `@path` tokens in `prompt` into a prepended `<referenced_files>` context block.
pub fn expand_prompt_file_mentions_with_attached(
    workspace_root: &Path,
    global_root: Option<&Path>,
    attached_mentions: &[String],
    prompt: &str,
) -> String {
    let mut mentions: Vec<String> = Vec::new();
    for m in attached_mentions {
        let trimmed = m.trim();
        if !trimmed.is_empty() && !mentions.iter().any(|e| e == trimmed) {
            mentions.push(trimmed.to_owned());
            if mentions.len() >= MAX_MENTION_FILES {
                break;
            }
        }
    }
    for m in extract_file_mentions(prompt) {
        if mentions.len() >= MAX_MENTION_FILES {
            break;
        }
        if !mentions.iter().any(|e| e == &m) {
            mentions.push(m);
        }
    }
    if mentions.is_empty() {
        return prompt.to_owned();
    }
    let mut blocks = Vec::new();
    let mut remaining = MAX_MENTION_TOTAL_BYTES;
    for raw in mentions {
        if remaining == 0 {
            break;
        }
        let budget = remaining.min(MAX_MENTION_BYTES_PER_FILE);
        if let Some((display, content, truncated)) =
            read_referenced_file_for_prompt(workspace_root, global_root, &raw, budget)
        {
            remaining = remaining.saturating_sub(content.len());
            let note = if truncated {
                "\n... (truncated; call read_file with start_line/end_line for more)"
            } else {
                ""
            };
            blocks.push(format!(
                "<file path=\"{display}\">\n{content}{note}\n</file>"
            ));
        } else if let Some((display, summary)) =
            read_referenced_folder_for_prompt(workspace_root, global_root, &raw, budget)
        {
            remaining = remaining.saturating_sub(summary.len());
            blocks.push(format!(
                "<folder path=\"{display}\">\n{summary}\n</folder>"
            ));
        }
    }
    if blocks.is_empty() {
        prompt.to_owned()
    } else {
        format!(
            "<referenced_files>\n{}\n</referenced_files>\n\n{}",
            blocks.join("\n"),
            prompt
        )
    }
}

fn tool_read_file(
    root: &Path,
    global_root: Option<&Path>,
    approver: Option<&AiWriteApprover>,
    permission_mode: AiPermissionMode,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let resolved = resolve_readable_path_with_approval(
        root,
        global_root,
        approver,
        permission_mode,
        "read_file",
        "读取工作区外文件",
        rel,
        false,
    );
    let (target, clean_rel) = match resolved {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    if !target.is_file() {
        let err = format!("file '{}' does not exist", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let meta = match fs::metadata(&target) {
        Ok(m) => m,
        Err(e) => {
            let err = format!("failed to stat file: {e}");
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    if meta.len() > MAX_WRITE_BYTES as u64 {
        let err = format!(
            "file '{}' is too large to read directly ({} bytes)",
            clean_rel.display(),
            meta.len()
        );
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let bytes = match fs::read(&target) {
        Ok(b) => b,
        Err(e) => {
            let err = format!("failed to read file: {e}");
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    if bytes.iter().take(4096).any(|&b| b == 0) {
        let err = format!("file '{}' appears to be binary", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let start_line = args
        .get("start_line")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let default_end = start_line.saturating_add(MAX_READ_LINES - 1);
    let requested_end = args
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(default_end)
        .max(start_line);
    let end_line = requested_end
        .min(start_line.saturating_add(MAX_READ_LINES - 1))
        .min(total_lines);

    let mut out = format!(
        "File: {} (lines {}-{} of {})\n",
        clean_rel.to_string_lossy().replace('\\', "/"),
        start_line.min(total_lines.max(1)),
        end_line,
        total_lines
    );
    let mut shown = 0usize;
    if total_lines > 0 && start_line <= total_lines {
        for (idx, line) in lines[start_line - 1..end_line].iter().enumerate() {
            let line_no = start_line + idx;
            let formatted = format!("{line_no}: {line}\n");
            if out.len() + formatted.len() > MAX_READ_BYTES {
                out.push_str("... (truncated at 50 KiB; pass start_line/end_line to read more)\n");
                break;
            }
            out.push_str(&formatted);
            shown += 1;
        }
    }
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("{shown} / {total_lines} 行"),
        tool_result: out,
        mutated_path: None,
    }
}

fn tool_search_files(
    root: &Path,
    global_root: Option<&Path>,
    approver: Option<&AiWriteApprover>,
    permission_mode: AiPermissionMode,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if query.is_empty() {
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "搜索关键词不能为空".to_owned(),
            tool_result: "Error: query cannot be empty".to_owned(),
            mutated_path: None,
        };
    }
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let resolved = resolve_readable_path_with_approval(
        root,
        global_root,
        approver,
        permission_mode,
        "search_files",
        "搜索工作区外内容",
        rel,
        true,
    );
    let (target, clean_rel) = match resolved {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    let canon_ws_plugins = fs::canonicalize(root)
        .ok()
        .map(|r| r.join(".floatsuite").join("plugins"));
    let canon_global_plugins = global_root
        .map(|gr| gr.join("plugins"))
        .and_then(|p| fs::canonicalize(p).ok());
    let needle = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    if target.is_file() {
        search_one_file(&target, &clean_rel, &needle, &mut hits);
    } else if target.is_dir() {
        search_dir_recursive(
            &target,
            &clean_rel,
            canon_ws_plugins.as_deref(),
            canon_global_plugins.as_deref(),
            &needle,
            0,
            &mut hits,
        );
    }
    let count = hits.len();
    let body = if hits.is_empty() {
        format!("No matches for '{query}'")
    } else {
        hits.join("\n")
    };
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("{count} 处匹配"),
        tool_result: body,
        mutated_path: None,
    }
}

fn search_dir_recursive(
    dir: &Path,
    rel_prefix: &Path,
    canon_ws_plugins: Option<&Path>,
    canon_global_plugins: Option<&Path>,
    needle: &str,
    depth: usize,
    hits: &mut Vec<String>,
) {
    if depth > 8 || hits.len() >= MAX_SEARCH_HITS {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = rd.filter_map(Result::ok).collect();
    items.sort_by_key(|e| e.file_name());
    let in_ws_plugins_dir = canon_ws_plugins.is_some_and(|p| p == dir);
    for entry in items {
        if hits.len() >= MAX_SEARCH_HITS {
            return;
        }
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if should_skip_dir(&name) || should_skip_transient_file(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let child_rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(&*name)
        } else {
            rel_prefix.join(&*name)
        };
        if ft.is_symlink() {
            if in_ws_plugins_dir
                && let Some(gp) = canon_global_plugins
                && let Ok(target) = fs::canonicalize(entry.path())
                && target.starts_with(gp)
                && target.is_dir()
            {
                search_dir_recursive(
                    &target,
                    &child_rel,
                    canon_ws_plugins,
                    canon_global_plugins,
                    needle,
                    depth + 1,
                    hits,
                );
            }
            continue;
        }
        if ft.is_dir() {
            search_dir_recursive(
                &entry.path(),
                &child_rel,
                canon_ws_plugins,
                canon_global_plugins,
                needle,
                depth + 1,
                hits,
            );
        } else if ft.is_file() {
            search_one_file(&entry.path(), &child_rel, needle, hits);
        }
    }
}

fn search_one_file(path: &Path, rel: &Path, needle: &str, hits: &mut Vec<String>) {
    if hits.len() >= MAX_SEARCH_HITS {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        return;
    }
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    if bytes.iter().take(2048).any(|&b| b == 0) {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    let display_rel = rel.to_string_lossy().replace('\\', "/");
    for (idx, line) in text.lines().enumerate() {
        if line.to_ascii_lowercase().contains(needle) {
            let snippet: String = line.trim().chars().take(160).collect();
            hits.push(format!("{display_rel}:{}: {snippet}", idx + 1));
            if hits.len() >= MAX_SEARCH_HITS {
                break;
            }
        }
    }
}

fn format_approval_snippet(text: &str, max_lines: usize, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        if idx >= max_lines || count >= max_chars {
            out.push_str("\n…");
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        let budget = max_chars.saturating_sub(count);
        let chunk: String = line.chars().take(budget).collect();
        count += chunk.chars().count();
        out.push_str(&chunk);
    }
    out
}

fn request_global_write_approval(
    approver: Option<&AiWriteApprover>,
    req: AiWriteApprovalRequest,
) -> Result<(), String> {
    let Some(approver) = approver else {
        return Err(format!(
            "writing to global plugin '{}' is denied: global ~/.floatsuite/plugins/ is read-only by default and requires interactive user confirmation",
            req.display_path
        ));
    };
    match approver(req.clone()) {
        AiWriteApprovalDecision::AllowOnce | AiWriteApprovalDecision::AllowSession => Ok(()),
        AiWriteApprovalDecision::Deny => Err(format!(
            "user denied writing to global plugin '{}'; global ~/.floatsuite/plugins/ remains read-only unless approved by the user",
            req.display_path
        )),
    }
}

fn tool_edit_file(
    root: &Path,
    global_root: Option<&Path>,
    global_write_approver: Option<&AiWriteApprover>,
    allow_workspace_writes: bool,
    permission_mode: AiPermissionMode,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    if permission_mode == AiPermissionMode::ReadOnly {
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "当前为「仅可查看」模式，已禁止编辑文件".to_owned(),
            tool_result: "Error: AI permission mode is set to ReadOnly ('仅可查看'); editing files is disabled".to_owned(),
            mutated_path: None,
        };
    }
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let target_str = args.get("target").and_then(|v| v.as_str()).unwrap_or("");
    let replacement = args.get("replacement").and_then(|v| v.as_str()).unwrap_or("");
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if target_str.is_empty() {
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "target 不能为空".to_owned(),
            tool_result: "Error: target cannot be empty".to_owned(),
            mutated_path: None,
        };
    }

    let full_access = permission_mode == AiPermissionMode::FullAccess;
    let resolved = if full_access {
        resolve_full_access_path(root, global_root, rel, false).map(|(p, c)| (p, c, false, false))
    } else if let Some(res) =
        global_root.and_then(|gr| resolve_global_plugins_path(gr, rel, false, true))
    {
        res.map(|(p, c)| (p, c, true, false))
    } else {
        resolve_workspace_path(root, global_root, rel, false, true).map(|r| {
            (
                r.full_path,
                r.clean_rel,
                r.in_global_plugins,
                r.via_workspace_symlink,
            )
        })
    };
    let (full_path, clean_rel, is_global_target, via_workspace_symlink) = match resolved {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    if !full_access && (!is_global_target || via_workspace_symlink) && !allow_workspace_writes {
        let err = "current workspace is untrusted; trust the workspace before allowing AI to edit workspace files".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "工作区未信任，已禁止写入".to_owned(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    if !full_path.is_file() {
        let err = format!("file '{}' does not exist", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let pre_meta = match fs::metadata(&full_path) {
        Ok(m) => m,
        Err(e) => {
            let err = format!("failed to stat file: {e}");
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    let pre_stamp = (pre_meta.modified().ok(), pre_meta.len());
    let original = match fs::read_to_string(&full_path) {
        Ok(s) => s,
        Err(e) => {
            let err = format!("failed to read file as UTF-8: {e}");
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };

    let matches = original.matches(target_str).count();
    if matches == 0 {
        let err = format!(
            "target text not found in '{}'; call read_file to inspect exact contents",
            clean_rel.display()
        );
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "未找到匹配的原始文本".to_owned(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    if matches > 1 && !replace_all {
        let err = format!(
            "target matched {matches} occurrences in '{}'; include more context lines or set replace_all: true",
            clean_rel.display()
        );
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: format!("存在 {matches} 处重复匹配"),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let updated = if replace_all {
        original.replace(target_str, replacement)
    } else {
        original.replacen(target_str, replacement, 1)
    };
    if updated.len() > MAX_WRITE_BYTES {
        let err = format!("edited file exceeds {} MiB limit", MAX_WRITE_BYTES / (1024 * 1024));
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    if is_global_target {
        let display_path = clean_rel.to_string_lossy().replace('\\', "/");
        let preview = format!(
            "--- 替换前 ---\n{}\n+++ 替换后 +++\n{}",
            format_approval_snippet(target_str, 6, 360),
            format_approval_snippet(replacement, 6, 360),
        );
        if let Err(err) = request_global_write_approval(
            global_write_approver,
            AiWriteApprovalRequest {
                kind: AiApprovalKind::GlobalPluginWrite,
                tool_name: "edit_file".to_owned(),
                display_path,
                via_workspace_symlink,
                action_summary: format!("替换 {matches} 处内容（结果 {} B）", updated.len()),
                preview,
            },
        ) {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "已拒绝写入全局插件".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
        // Re-verify target file mtime & content after blocking on modal approval so concurrent
        // user edits are never silently clobbered.
        let post_sym = fs::symlink_metadata(&full_path);
        let post_meta = fs::metadata(&full_path);
        let post_content = fs::read_to_string(&full_path);
        let unchanged = post_sym
            .ok()
            .is_some_and(|m| !m.file_type().is_symlink())
            && post_meta
                .ok()
                .is_some_and(|m| (m.modified().ok(), m.len()) == pre_stamp)
            && post_content.ok().as_deref() == Some(original.as_str());
        if !unchanged {
            let err = format!(
                "file '{}' changed on disk while waiting for write approval; re-read the file and retry",
                clean_rel.display()
            );
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "文件在确认期间已被外部修改，已中止写入".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    }
    if let Err(e) = atomic_write_preserving_perms(&full_path, updated.as_bytes()) {
        let err = format!("failed to write edited file: {e}");
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let rel_display = clean_rel.to_string_lossy().replace('\\', "/");
    let mut tool_result = format!(
        "Edited '{rel_display}' ({matches} replacement(s), {} bytes).",
        updated.len()
    );
    if is_plugin_source_rel(&clean_rel) {
        tool_result.push_str(
            "\nReminder: this is a plugin file. Call check_plugin on it (with test_request/test_response if it exports traffic hooks) to verify compile, manifest, and render(ctx) schema before finishing.",
        );
    }
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("已替换 {matches} 处 ({} B)", updated.len()),
        tool_result,
        mutated_path: Some(full_path),
    }
}

fn tool_write_file(
    root: &Path,
    global_root: Option<&Path>,
    global_write_approver: Option<&AiWriteApprover>,
    allow_workspace_writes: bool,
    permission_mode: AiPermissionMode,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    if permission_mode == AiPermissionMode::ReadOnly {
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "当前为「仅可查看」模式，已禁止写入文件".to_owned(),
            tool_result: "Error: AI permission mode is set to ReadOnly ('仅可查看'); writing files is disabled".to_owned(),
            mutated_path: None,
        };
    }
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let overwrite = args
        .get("overwrite")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    if content.len() > MAX_WRITE_BYTES {
        let err = format!(
            "content exceeds {} MiB limit",
            MAX_WRITE_BYTES / (1024 * 1024)
        );
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let full_access = permission_mode == AiPermissionMode::FullAccess;
    let resolved = if full_access {
        resolve_full_access_path(root, global_root, rel, false).map(|(p, c)| (p, c, false, false))
    } else if let Some(res) =
        global_root.and_then(|gr| resolve_global_plugins_path(gr, rel, false, true))
    {
        res.map(|(p, c)| (p, c, true, false))
    } else {
        resolve_workspace_path(root, global_root, rel, false, true).map(|r| {
            (
                r.full_path,
                r.clean_rel,
                r.in_global_plugins,
                r.via_workspace_symlink,
            )
        })
    };
    let (full_path, clean_rel, is_global_target, via_workspace_symlink) = match resolved {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    if !full_access && (!is_global_target || via_workspace_symlink) && !allow_workspace_writes {
        let err = "current workspace is untrusted; trust the workspace before allowing AI to write workspace files".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "工作区未信任，已禁止写入".to_owned(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let pre_exists = full_path.exists();
    if pre_exists && !overwrite {
        let err = format!("file '{}' already exists and overwrite=false", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let pre_stamp = if pre_exists {
        fs::metadata(&full_path)
            .ok()
            .map(|m| (m.modified().ok(), m.len()))
    } else {
        None
    };
    let pre_bytes = if pre_exists {
        fs::read(&full_path).ok()
    } else {
        None
    };
    if is_global_target {
        let display_path = clean_rel.to_string_lossy().replace('\\', "/");
        let lines = content.lines().count();
        let verb = if pre_exists { "覆写" } else { "新建" };
        if let Err(err) = request_global_write_approval(
            global_write_approver,
            AiWriteApprovalRequest {
                kind: AiApprovalKind::GlobalPluginWrite,
                tool_name: "write_file".to_owned(),
                display_path,
                via_workspace_symlink,
                action_summary: format!("{verb}文件（{lines} 行，{} B）", content.len()),
                preview: format_approval_snippet(content, 10, 600),
            },
        ) {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "已拒绝写入全局插件".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
        // Re-verify disk state after modal approval to prevent clobbering concurrent edits.
        if pre_exists {
            let post_sym = fs::symlink_metadata(&full_path);
            let post_stamp = fs::metadata(&full_path)
                .ok()
                .map(|m| (m.modified().ok(), m.len()));
            let post_bytes = fs::read(&full_path).ok();
            let unchanged = post_sym
                .ok()
                .is_some_and(|m| !m.file_type().is_symlink())
                && post_stamp == pre_stamp
                && post_bytes == pre_bytes;
            if !unchanged {
                let err = format!(
                    "file '{}' changed on disk while waiting for write approval; re-read and retry",
                    clean_rel.display()
                );
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: "文件在确认期间已被外部修改，已中止写入".to_owned(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        } else if fs::symlink_metadata(&full_path).is_ok() {
            let err = format!(
                "file '{}' was created on disk while waiting for write approval; re-read and retry",
                clean_rel.display()
            );
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "目标文件在确认期间已出现，已中止覆写".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    }
    if let Some(parent) = full_path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        let err = format!("failed to create parent directories: {e}");
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    if let Err(e) = atomic_write_preserving_perms(&full_path, content.as_bytes()) {
        let err = format!("failed to write file: {e}");
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let rel_display = clean_rel.to_string_lossy().replace('\\', "/");
    let lines = content.lines().count();
    let mut tool_result = format!("Wrote '{rel_display}' ({lines} lines, {} bytes).", content.len());
    if is_plugin_source_rel(&clean_rel) {
        tool_result.push_str(
            "\nReminder: this is a plugin file. Call check_plugin on it (with test_request/test_response if it exports traffic hooks) to verify compile, manifest, and render(ctx) schema before finishing.",
        );
    }
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("已写入 {lines} 行 ({} B)", content.len()),
        tool_result,
        mutated_path: Some(full_path),
    }
}

fn is_plugin_source_rel(rel: &Path) -> bool {
    bundle_dir_for_entry(rel).is_some() || bundle_dir_for_path(rel).is_some()
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let first_line = s.lines().next().unwrap_or(s).trim();
    let mut out: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn tool_check_plugin(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let resolved = ctx
        .global_root
        .as_deref()
        .and_then(|gr| resolve_global_plugins_path(gr, rel, false, false))
        .unwrap_or_else(|| {
            resolve_workspace_path(
                &ctx.workspace_root,
                ctx.global_root.as_deref(),
                rel,
                false,
                false,
            )
            .map(|r| (r.full_path, r.clean_rel))
        });
    let (resolved_path, clean_rel) = match resolved {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    let full_path = if is_plugin_bundle_dir(&resolved_path) {
        match resolve_plugin_bundle_entry(&resolved_path) {
            Some(entry) => entry,
            None => {
                let err = format!(
                    "plugin bundle '{}' is missing entry file (index.js or package.json main/module)",
                    clean_rel.display()
                );
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        }
    } else if resolved_path.is_file() && bundle_dir_for_entry(&resolved_path).is_some() {
        resolved_path
    } else if resolved_path.is_file()
        && let Some(bundle_dir) = bundle_dir_for_path(&resolved_path)
    {
        match resolve_plugin_bundle_entry(&bundle_dir) {
            Some(entry) => entry,
            None => {
                let err = format!(
                    "plugin bundle '{}' is missing entry file (index.js or package.json main/module)",
                    bundle_dir.display()
                );
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        }
    } else if resolved_path.is_file() {
        let err = format!(
            "'{}' is a standalone file; FloatSuite only supports .plugin/ directory bundles (e.g. .floatsuite/plugins/my-tool.plugin/index.js)",
            clean_rel.display()
        );
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "仅支持 .plugin/ 目录包格式".to_owned(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    } else {
        let err = format!("plugin bundle '{}' does not exist", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    };
    let source = match fs::read_to_string(&full_path) {
        Ok(s) => s,
        Err(e) => {
            let err = format!("failed to read plugin file as UTF-8: {e}");
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.clone(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };

    let test_request: Option<PluginCheckHttpRequest> = match args.get("test_request") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                let err = format!("invalid test_request parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => None,
    };
    let test_response: Option<PluginCheckHttpResponse> = match args.get("test_response") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                let err = format!("invalid test_response parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => None,
    };
    let test_action: Option<PluginCheckAction> = match args.get("test_action") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                let err = format!("invalid test_action parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => None,
    };
    let test_http: Vec<PluginCheckHttpMock> = match args.get("test_http") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err = format!("invalid test_http parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => Vec::new(),
    };
    let test_ai: Vec<PluginCheckAiMock> = match args.get("test_ai") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err = format!("invalid test_ai parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => Vec::new(),
    };
    let test_browser: Vec<PluginCheckBrowserMock> = match args.get("test_browser") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err = format!("invalid test_browser parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => Vec::new(),
    };
    let test_event: Option<PluginCheckEvent> = match args.get("test_event") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                let err = format!("invalid test_event parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => None,
    };
    let test_events: Vec<PluginCheckEvent> = match args.get("test_events") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err = format!("invalid test_events parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => Vec::new(),
    };
    let test_page_mount = args
        .get("test_page_mount")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let test_task: Option<PluginCheckTask> = match args.get("test_task") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                let err = format!("invalid test_task parameter: {e}");
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.clone(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        },
        _ => None,
    };

    let workspace_name = ctx
        .workspace_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned);
    let report = check_plugin_source(
        full_path,
        source,
        PluginCheckOptions {
            workspace_name,
            test_request,
            test_response,
            test_action,
            test_http,
            test_ai,
            test_browser,
            test_event,
            test_events,
            test_page_mount,
            test_task,
            initial_values: HashMap::new(),
        },
    );

    let err_log_count = report
        .logs
        .iter()
        .filter(|l| l.level == PluginLogLevel::Error)
        .count();

    let output_preview = if report.ok {
        let mut parts = vec!["校验通过".to_owned()];
        if let Some(rc) = report.post_hook_render_check.as_ref().or(report.render_check.as_ref()) {
            parts.push(format!("render {} 节点", rc.node_count));
            if !rc.table_row_counts.is_empty() {
                let rows_sum: usize = rc.table_row_counts.iter().sum();
                parts.push(format!("表格 {rows_sum} 行"));
            }
        }
        if !report.task_checks.is_empty() {
            parts.push(format!("onTask {} 次", report.task_checks.len()));
        }
        if !report.unreached_hooks.is_empty() {
            parts.push(format!("未覆盖: {}", report.unreached_hooks.join(", ")));
        }
        if err_log_count > 0 {
            parts.push(format!("捕获 {err_log_count} 条 error 日志"));
        }
        if !report.warnings.is_empty() {
            parts.push(format!("{} 条警告", report.warnings.len()));
        }
        parts.join(" · ")
    } else {
        let stage = report.stage_failed.as_deref().unwrap_or("error");
        let first_err = report
            .errors
            .first()
            .map(|e| truncate_preview(e, 96))
            .unwrap_or_else(|| "未知错误".to_owned());
        format!("校验失败 ({stage}): {first_err}")
    };

    let mut tool_result = serde_json::to_string_pretty(&report)
        .unwrap_or_else(|e| format!("Error serializing check report: {e}"));
    if !report.unreached_hooks.is_empty() || err_log_count > 0 {
        let mut notes = Vec::new();
        if !report.unreached_hooks.is_empty() {
            notes.push(format!(
                "Unreached exported hooks: {} (supply test_request / test_response / test_event / test_task to exercise them).",
                report.unreached_hooks.join(", ")
            ));
        }
        if err_log_count > 0 {
            notes.push(format!(
                "Captured {err_log_count} error log(s) in report.logs — inspect them to ensure no exceptions were silently swallowed."
            ));
        }
        tool_result.push_str("\n\n");
        tool_result.push_str(&notes.join("\n"));
    }
    AiToolOutcome {
        ok: report.ok,
        summary,
        output_preview,
        tool_result,
        mutated_path: None,
    }
}

fn tool_get_plugin_diagnostics(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let Some(pm) = ctx.plugin_manager.as_ref() else {
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "插件管理器不可用".to_owned(),
            tool_result: "Error: plugin manager is not available in this context".to_owned(),
            mutated_path: None,
        };
    };
    let filter = args
        .get("plugin")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_start_matches("./").replace('\\', "/"));

    let canon_root = fs::canonicalize(&ctx.workspace_root).ok();
    let plugins = pm.list_plugins();
    let mut items = Vec::new();
    for info in plugins {
        let rel_path = info
            .path
            .strip_prefix(&ctx.workspace_root)
            .ok()
            .or_else(|| {
                canon_root
                    .as_deref()
                    .and_then(|r| info.path.strip_prefix(r).ok())
            })
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| info.path.to_string_lossy().replace('\\', "/"));
        let bundle_rel = info.bundle_dir.as_ref().map(|b| {
            b.strip_prefix(&ctx.workspace_root)
                .ok()
                .or_else(|| canon_root.as_deref().and_then(|r| b.strip_prefix(r).ok()))
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| b.to_string_lossy().replace('\\', "/"))
        });
        let bundle_name = info
            .bundle_dir
            .as_ref()
            .and_then(|b| b.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let file_name = info
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if let Some(f) = filter.as_deref() {
            let matched = info.manifest.id.eq_ignore_ascii_case(f)
                || rel_path.eq_ignore_ascii_case(f)
                || file_name.eq_ignore_ascii_case(f)
                || rel_path.ends_with(f)
                || (!bundle_name.is_empty() && bundle_name.eq_ignore_ascii_case(f))
                || bundle_rel
                    .as_deref()
                    .is_some_and(|b| b.eq_ignore_ascii_case(f) || b.ends_with(f));
            if !matched {
                continue;
            }
        }
        let (status, compile_error) = match &info.status {
            PluginStatus::Loaded => ("loaded", None),
            PluginStatus::Error(err) => ("error", Some(err.clone())),
        };
        let render_error = ctx.plugin_render_errors.get(&info.manifest.id).cloned();
        let logs: Vec<serde_json::Value> = pm
            .logs_for_plugin(&info.manifest.id)
            .into_iter()
            .rev()
            .take(30)
            .map(|entry| {
                let level = match entry.level {
                    PluginLogLevel::Info => "info",
                    PluginLogLevel::Warn => "warn",
                    PluginLogLevel::Error => "error",
                };
                serde_json::json!({
                    "timestampMs": entry.timestamp_ms,
                    "level": level,
                    "message": entry.message,
                })
            })
            .collect();
        items.push(serde_json::json!({
            "id": info.manifest.id,
            "name": info.manifest.name,
            "version": info.manifest.version,
            "path": rel_path,
            "enabled": info.enabled,
            "status": status,
            "compile_error": compile_error,
            "render_error": render_error,
            "hits": info.hits,
            "last_error": info.last_error,
            "hooks": {
                "onRequest": info.has_request_hook,
                "onResponse": info.has_response_hook,
                "onAction": info.has_action_hook,
                "render": info.has_render_hook,
                "onEvent": info.has_event_hook,
            },
            "recent_logs": logs,
        }));
    }

    let err_count = items
        .iter()
        .filter(|it| {
            it.get("status").and_then(|v| v.as_str()) == Some("error")
                || !it.get("render_error").is_none_or(serde_json::Value::is_null)
                || !it.get("last_error").is_none_or(serde_json::Value::is_null)
        })
        .count();
    let output_preview = if items.is_empty() {
        "未匹配到已加载插件".to_owned()
    } else if err_count > 0 {
        format!("共 {} 个插件（{} 个含错误）", items.len(), err_count)
    } else {
        format!("共 {} 个插件，状态正常", items.len())
    };
    let tool_result = serde_json::to_string_pretty(&serde_json::json!({
        "plugins": items,
    }))
    .unwrap_or_else(|e| format!("Error serializing plugin diagnostics: {e}"));
    AiToolOutcome {
        ok: true,
        summary,
        output_preview,
        tool_result,
        mutated_path: None,
    }
}

fn tool_browser_fetch(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if url.is_empty() {
        let err = "browser_fetch 需要非空 url 参数".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let browser_cfg = ctx
        .plugin_manager
        .as_ref()
        .map(|pm| pm.browser_config())
        .unwrap_or_default();
    let moli_path = browser_cfg
        .browsers
        .iter()
        .find(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli)
        .map(|b| b.path.clone())
        .or_else(|| {
            ctx.global_root.as_deref().and_then(|gr| {
                floatsuite_core::browser::resolve_moli_binary(
                    &floatsuite_core::browser::BrowserFileConfig::default(),
                    gr,
                )
                .map(|(p, _)| p)
            })
        });

    let Some(moli_bin) = moli_path else {
        let err = "未安装 Moli 无头浏览器引擎。请引导用户在 FloatSuite「设置 → 工作台与快捷键 → 浏览器与 Moli 无头引擎」中点击「下载 Moli」按需安装（或手动指定本地路径）。".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "未安装 Moli".to_owned(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    };

    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("markdown")
        .trim()
        .to_ascii_lowercase();
    let use_proxy = args
        .get("use_proxy")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let proxy_url = if use_proxy {
        ctx.plugin_manager.as_ref().and_then(|pm| pm.proxy_addr())
    } else {
        None
    };
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(30_000)
        .clamp(2_000, 120_000);

    let req = floatsuite_core::browser::MoliFetchRequest {
        url: url.clone(),
        format: if format.is_empty() {
            "markdown".to_owned()
        } else {
            format
        },
        wait: args
            .get("wait")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        wait_selector: args
            .get("wait_selector")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        eval: args
            .get("eval")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        trace_network: args
            .get("trace_network")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        proxy_url,
        insecure: use_proxy,
        timeout_ms,
        ..Default::default()
    };

    let res = floatsuite_core::browser::run_moli_fetch(
        &moli_bin,
        &req,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    if !res.ok {
        let err = res.error.unwrap_or_else(|| "Moli 执行失败".to_owned());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.chars().take(60).collect(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    let preview = format!(
        "HTTP {} · {} chars · {}ms",
        res.status.unwrap_or(200),
        res.content.chars().count(),
        res.elapsed_ms
    );
    let payload = serde_json::to_string_pretty(&res)
        .unwrap_or_else(|_| res.content.clone());
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: preview,
        tool_result: payload,
        mutated_path: None,
    }
}

fn tool_browser_open(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let browser = args
        .get("browser")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let use_proxy = args
        .get("use_proxy")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let Some(pm) = ctx.plugin_manager.as_ref() else {
        let err = "当前会话未连接工作台浏览器宿主，无法拉起图形浏览器".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    };

    let cfg = pm.browser_config();
    let gui_names: Vec<String> = cfg
        .browsers
        .iter()
        .filter(|b| b.supports_gui)
        .map(|b| format!("{} ({})", b.name, b.id))
        .collect();
    if gui_names.is_empty() {
        let err = "未检测到本机可用图形浏览器（Chrome / Edge / Brave / Chromium），请在「设置 → 工作台与快捷键 → 浏览器」手动指定路径".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: "未检测到浏览器".to_owned(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }

    pm.emit_open_browser(url.clone(), browser.clone(), use_proxy);
    let chosen_label = browser.as_deref().unwrap_or("默认浏览器");
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("已请求启动 {chosen_label}"),
        tool_result: serde_json::json!({
            "ok": true,
            "requestedBrowser": chosen_label,
            "url": url,
            "useProxy": use_proxy,
            "availableGuiBrowsers": gui_names,
        })
        .to_string(),
        mutated_path: None,
    }
}

fn block_on_cdp_val_tool<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = T>,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return Ok(handle.block_on(fut));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化 CDP 异步运行时失败: {e}"))?;
    Ok(rt.block_on(fut))
}

fn block_on_cdp_tool<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    block_on_cdp_val_tool(fut)?
}

fn resolve_agent_cdp_endpoint(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
) -> Result<(String, Option<String>, Option<String>, String), String> {
    let explicit_cdp = args
        .get("cdp_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let cfg = ctx
        .plugin_manager
        .as_ref()
        .map(|pm| pm.browser_config())
        .unwrap_or_default();
    let cdp_url = explicit_cdp.or(cfg.active_cdp_url).ok_or_else(|| {
        "当前未连接 Browser Console：请先调用 browser_open 启动本机浏览器（会自动开启 CDP 并附着到 console.browser），或在 console.browser 顶部连接 CDP 端口"
            .to_owned()
    })?;
    Ok((
        cdp_url,
        cfg.active_cdp_target_id,
        cfg.active_cdp_ws_url,
        cfg.active_cdp_target_title,
    ))
}

fn tool_browser_console_targets(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let (cdp_url, active_id, _, _) = match resolve_agent_cdp_endpoint(ctx, args) {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "未连接 Browser Console".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };
    match block_on_cdp_tool(floatsuite_core::browser_cdp::cdp_list_targets(
        &cdp_url,
        std::time::Duration::from_secs(5),
    )) {
        Ok(targets) => {
            let items: Vec<serde_json::Value> = targets
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "id": t.id,
                        "title": t.title,
                        "url": t.url,
                        "isActive": active_id.as_deref() == Some(t.id.as_str()),
                    })
                })
                .collect();
            let count = items.len();
            AiToolOutcome {
                ok: true,
                summary,
                output_preview: format!("{count} 个标签页"),
                tool_result: serde_json::json!({
                    "ok": true,
                    "cdpUrl": cdp_url,
                    "targets": items,
                })
                .to_string(),
                mutated_path: None,
            }
        }
        Err(err) => AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.chars().take(60).collect(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        },
    }
}

fn tool_browser_console_eval(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let code = args
        .get("code")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if code.is_empty() {
        let err = "browser_console_eval 需要非空 code 参数".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let await_promise = args
        .get("await_promise")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(20_000)
        .clamp(1_000, 120_000);
    let requested_target_id = args
        .get("target_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (cdp_url, active_id, active_ws, active_title) = match resolve_agent_cdp_endpoint(ctx, args)
    {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "未连接 Browser Console".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };

    let (ws_url, target_title) = if requested_target_id.is_none()
        && let Some(ws) = active_ws
    {
        (ws, active_title)
    } else {
        match block_on_cdp_tool(floatsuite_core::browser_cdp::cdp_list_targets(
            &cdp_url,
            std::time::Duration::from_secs(5),
        )) {
            Ok(targets) => {
                let wanted = requested_target_id.as_deref().or(active_id.as_deref());
                let chosen = wanted
                    .and_then(|id| targets.iter().find(|t| t.id == id))
                    .or_else(|| targets.first());
                let Some(t) = chosen else {
                    let err = "当前浏览器没有任何已打开的页面标签页".to_owned();
                    return AiToolOutcome {
                        ok: false,
                        summary,
                        output_preview: err.clone(),
                        tool_result: format!("Error: {err}"),
                        mutated_path: None,
                    };
                };
                if t.ws_debugger_url.trim().is_empty() {
                    let err = "选中的浏览器标签页缺少 webSocketDebuggerUrl".to_owned();
                    return AiToolOutcome {
                        ok: false,
                        summary,
                        output_preview: err.clone(),
                        tool_result: format!("Error: {err}"),
                        mutated_path: None,
                    };
                }
                let ws = t.ws_debugger_url.clone();
                let title = if !t.title.is_empty() {
                    t.title.clone()
                } else {
                    t.url.clone()
                };
                (ws, title)
            }
            Err(err) => {
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.chars().take(60).collect(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        }
    };

    match block_on_cdp_val_tool(floatsuite_core::browser_cdp::cdp_eval_js(
        &ws_url,
        code,
        await_promise,
        std::time::Duration::from_millis(timeout_ms),
    )) {
        Ok(res) => {
            let ok = res.ok && res.exception.is_none();
            let result_text = res
                .exception
                .clone()
                .unwrap_or_else(|| res.value_text.clone());
            if let Some(pm) = ctx.plugin_manager.as_ref() {
                pm.emit_browser_console_log(
                    "AI Agent".to_owned(),
                    target_title.clone(),
                    code.to_owned(),
                    result_text.clone(),
                    ok,
                    res.elapsed_ms,
                );
            }
            let preview: String = result_text.chars().take(64).collect();
            let console_logs: Vec<String> = res
                .console_logs
                .iter()
                .map(|c| format!("[{}] {}", c.level, c.text))
                .collect();
            let dialogs: Vec<String> = res
                .dialogs
                .iter()
                .map(|d| format!("[{}] {}", d.dialog_type, d.message))
                .collect();
            AiToolOutcome {
                ok,
                summary,
                output_preview: format!("{preview} ({}ms)", res.elapsed_ms),
                tool_result: serde_json::json!({
                    "ok": ok,
                    "target": target_title,
                    "value": res.value_text,
                    "valueType": res.value_type,
                    "exception": res.exception,
                    "consoleLogs": console_logs,
                    "dialogs": dialogs,
                    "elapsedMs": res.elapsed_ms,
                })
                .to_string(),
                mutated_path: None,
            }
        }
        Err(err) => {
            if let Some(pm) = ctx.plugin_manager.as_ref() {
                pm.emit_browser_console_log(
                    "AI Agent".to_owned(),
                    target_title,
                    code.to_owned(),
                    err.clone(),
                    false,
                    0,
                );
            }
            AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.chars().take(60).collect(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            }
        }
    }
}

fn tool_browser_console_navigate(
    ctx: &AiWorkspaceContext,
    args: &serde_json::Value,
    summary: String,
) -> AiToolOutcome {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if url.is_empty() {
        let err = "browser_console_navigate 需要非空 url 参数".to_owned();
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
    }
    let new_tab = args
        .get("new_tab")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(15_000)
        .clamp(1_000, 120_000);
    let requested_target_id = args
        .get("target_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (cdp_url, active_id, active_ws, active_title) = match resolve_agent_cdp_endpoint(ctx, args)
    {
        Ok(v) => v,
        Err(err) => {
            return AiToolOutcome {
                ok: false,
                summary,
                output_preview: "未连接 Browser Console".to_owned(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            };
        }
    };

    let started = std::time::Instant::now();
    if new_tab {
        match block_on_cdp_tool(floatsuite_core::browser_cdp::cdp_create_target(
            &cdp_url,
            url,
            std::time::Duration::from_millis(timeout_ms),
        )) {
            Ok(created) => {
                let elapsed = started.elapsed().as_millis() as u64;
                if let Some(pm) = ctx.plugin_manager.as_ref() {
                    pm.emit_browser_console_log(
                        "AI Agent".to_owned(),
                        created.url.clone(),
                        format!("newTab({url})"),
                        format!("已新建标签页 → {}", created.url),
                        true,
                        elapsed,
                    );
                }
                return AiToolOutcome {
                    ok: true,
                    summary,
                    output_preview: format!("已新建标签页 {}", created.id),
                    tool_result: serde_json::json!({
                        "ok": true,
                        "targetId": created.id,
                        "url": created.url,
                        "title": created.title,
                    })
                    .to_string(),
                    mutated_path: None,
                };
            }
            Err(err) => {
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.chars().take(60).collect(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        }
    }

    let ws_url = if requested_target_id.is_none()
        && let Some(ws) = active_ws
    {
        ws
    } else {
        match block_on_cdp_tool(floatsuite_core::browser_cdp::cdp_list_targets(
            &cdp_url,
            std::time::Duration::from_secs(5),
        )) {
            Ok(targets) => {
                let wanted = requested_target_id.as_deref().or(active_id.as_deref());
                match wanted
                    .and_then(|id| targets.iter().find(|t| t.id == id))
                    .or_else(|| targets.first())
                    .filter(|t| !t.ws_debugger_url.trim().is_empty())
                    .map(|t| t.ws_debugger_url.clone())
                {
                    Some(ws) => ws,
                    None => {
                        let err = "未找到可导航的浏览器标签页，请传入 new_tab: true".to_owned();
                        return AiToolOutcome {
                            ok: false,
                            summary,
                            output_preview: err.clone(),
                            tool_result: format!("Error: {err}"),
                            mutated_path: None,
                        };
                    }
                }
            }
            Err(err) => {
                return AiToolOutcome {
                    ok: false,
                    summary,
                    output_preview: err.chars().take(60).collect(),
                    tool_result: format!("Error: {err}"),
                    mutated_path: None,
                };
            }
        }
    };

    match block_on_cdp_val_tool(floatsuite_core::browser_cdp::cdp_navigate(
        &ws_url,
        url,
        std::time::Duration::from_millis(timeout_ms),
    )) {
        Ok(nav) if nav.ok => {
            let final_url = nav.url;
            if let Some(pm) = ctx.plugin_manager.as_ref() {
                pm.emit_browser_console_log(
                    "AI Agent".to_owned(),
                    if active_title.is_empty() {
                        final_url.clone()
                    } else {
                        active_title
                    },
                    format!("goto({url})"),
                    format!("已跳转 → {final_url}"),
                    true,
                    nav.elapsed_ms,
                );
            }
            AiToolOutcome {
                ok: true,
                summary,
                output_preview: format!("已跳转 → {final_url}"),
                tool_result: serde_json::json!({
                    "ok": true,
                    "url": final_url,
                    "title": nav.title,
                })
                .to_string(),
                mutated_path: None,
            }
        }
        Ok(nav) => {
            let err = nav.error.unwrap_or_else(|| "页面跳转失败".to_owned());
            AiToolOutcome {
                ok: false,
                summary,
                output_preview: err.chars().take(60).collect(),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            }
        }
        Err(err) => AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.chars().take(60).collect(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_tools_read_search_edit_write_and_enforce_sandbox() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join(".floatsuite/plugins")).expect("plugins dir");
        fs::write(
            dir.path().join(".floatsuite/plugins/demo.plugin"),
            "export const manifest = { id: \"demo\" };\nconst A = 1;\n",
        )
        .expect("write plugin");

        let ctx = AiWorkspaceContext {
            workspace_root: dir.path().to_path_buf(),
            global_root: None,
            active_tab_summary: "active_file: .floatsuite/plugins/demo.plugin".to_owned(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        // 1) list_files & read_file & search_files & get_active_context
        let listed = execute_tool(&ctx, "list_files", r#"{"path": ".floatsuite/plugins"}"#);
        assert!(listed.ok);
        assert!(listed.tool_result.contains("demo.plugin"));

        let read = execute_tool(&ctx, "read_file", r#"{"path": ".floatsuite/plugins/demo.plugin"}"#);
        assert!(read.ok);
        assert!(read.tool_result.contains("2: const A = 1;"));

        let found = execute_tool(&ctx, "search_files", r#"{"query": "const A"}"#);
        assert!(found.ok);
        assert!(found.tool_result.contains("demo.plugin:2:"));

        let active = execute_tool(&ctx, "get_active_context", "{}");
        assert!(active.ok);
        assert!(active.tool_result.contains("demo.plugin"));

        // 2) edit_file updates existing plugin cleanly
        let edited = execute_tool(
            &ctx,
            "edit_file",
            r#"{"path": ".floatsuite/plugins/demo.plugin", "target": "const A = 1;", "replacement": "const A = 42;"}"#,
        );
        assert!(edited.ok);
        assert!(edited.mutated_path.is_some());
        assert!(
            fs::read_to_string(dir.path().join(".floatsuite/plugins/demo.plugin"))
                .unwrap()
                .contains("const A = 42;")
        );

        // 3) write_file creates nested file cleanly
        let written = execute_tool(
            &ctx,
            "write_file",
            r#"{"path": "pocs/check.py", "content": "print(1)\n"}"#,
        );
        assert!(written.ok);
        assert!(dir.path().join("pocs/check.py").is_file());

        // 4) Sandbox blocks parent escape, absolute paths, and internal SQLite DB overwrites
        assert!(!execute_tool(&ctx, "read_file", r#"{"path": "../etc/passwd"}"#).ok);
        assert!(!execute_tool(&ctx, "write_file", r#"{"path": "/tmp/evil.txt", "content": "x"}"#).ok);
        assert!(
            !execute_tool(
                &ctx,
                "write_file",
                r#"{"path": ".floatsuite/history.flow", "content": "corrupt"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx,
                "edit_file",
                r#"{"path": ".floatsuite/history.flow", "target": "a", "replacement": "b"}"#
            )
            .ok
        );
    }

    #[test]
    fn check_plugin_and_diagnostics_tools_validate_and_report_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugins_dir = dir.path().join(".floatsuite/plugins");
        let bundle_dir = plugins_dir.join("broken.plugin");
        fs::create_dir_all(&bundle_dir).expect("bundle dir");
        let plugin_entry = bundle_dir.join("index.js");
        fs::write(
            &plugin_entry,
            r#"
export const manifest = { id: "broken", name: "Broken", version: "1.0.0", scopes: ["*"] };
export function render() {
  return {
    title: "Broken",
    body: [{
      type: "table",
      columns: [{ key: "host", title: "Host" }],
      rows: [{ id: "1", cells: ["example.com"] }]
    }]
  };
}
"#,
        )
        .expect("write broken plugin");

        // Legacy standalone single-file .plugin must be rejected by check_plugin!
        fs::write(
            plugins_dir.join("legacy-single.plugin"),
            "export const manifest = { id: \"legacy\" };\n",
        )
        .expect("write legacy single");

        let pm = Arc::new(PluginManager::new(dir.path().join("global-plugins")));
        pm.reload(Some(&plugins_dir), &[]);

        let mut render_errors = HashMap::new();
        render_errors.insert(
            "broken".to_owned(),
            "render() error: invalid type: sequence, expected a map".to_owned(),
        );
        let ctx = AiWorkspaceContext {
            workspace_root: dir.path().to_path_buf(),
            global_root: None,
            active_tab_summary: "active_tab: file (.floatsuite/plugins/broken.plugin/index.js)"
                .to_owned(),
            plugin_manager: Some(pm),
            plugin_render_errors: render_errors,
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        // 0) Legacy single-file .plugin is explicitly rejected
        let legacy = execute_tool(
            &ctx,
            "check_plugin",
            r#"{"path": ".floatsuite/plugins/legacy-single.plugin"}"#,
        );
        assert!(!legacy.ok);
        assert!(legacy.tool_result.contains(".plugin/ directory bundles"));

        // 1) check_plugin accepts .plugin/ directory bundle and catches the cells array schema bug
        let bad = execute_tool(
            &ctx,
            "check_plugin",
            r#"{"path": ".floatsuite/plugins/broken.plugin"}"#,
        );
        assert!(!bad.ok);
        assert!(bad.tool_result.contains("expected a map"));
        assert!(bad.tool_result.contains("<<<"));

        // 2) get_plugin_diagnostics reports the live render_error
        let diag = execute_tool(&ctx, "get_plugin_diagnostics", r#"{"plugin": "broken"}"#);
        assert!(diag.ok);
        assert!(diag.tool_result.contains("invalid type: sequence"));

        // 3) edit_file fixes index.js inside the bundle and reminds to call check_plugin
        let fixed = execute_tool(
            &ctx,
            "edit_file",
            r#"{"path": ".floatsuite/plugins/broken.plugin/index.js", "target": "cells: [\"example.com\"]", "replacement": "cells: { host: \"example.com\" }"}"#,
        );
        assert!(fixed.ok);
        assert!(fixed.tool_result.contains("check_plugin"));

        // 4) check_plugin now passes (both directory path and index.js path)!
        let good = execute_tool(
            &ctx,
            "check_plugin",
            r#"{"path": ".floatsuite/plugins/broken.plugin"}"#,
        );
        assert!(good.ok, "expected ok, got: {}", good.tool_result);
        assert!(good.output_preview.contains("校验通过"));
    }

    #[test]
    fn read_file_supports_global_plugin_sdk_doc_read_only_and_blocks_escape() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        let global_tmp = tempfile::tempdir().expect("global tempdir");
        let global = floatsuite_core::workspace::GlobalConfigDir::open(
            global_tmp.path().join(".floatsuite"),
        )
        .expect("open global");

        let ctx = AiWorkspaceContext {
            workspace_root: ws.path().to_path_buf(),
            global_root: Some(global.root.clone()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        let doc = execute_tool(
            &ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/docs/PLUGIN_SDK.md", "start_line": 1, "end_line": 40}"#,
        );
        assert!(doc.ok, "expected ok reading PLUGIN_SDK.md, got: {}", doc.tool_result);
        assert!(doc.tool_result.contains("globalThis.floatsuite"));

        // Traversal out of ~/.floatsuite/docs/ into config/ai.toml must be blocked.
        let escape = execute_tool(
            &ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/docs/../config/ai.toml"}"#,
        );
        assert!(!escape.ok);

        // Writes to ~/.floatsuite/docs/ must remain blocked by workspace jail.
        let write_attempt = execute_tool(
            &ctx,
            "write_file",
            r#"{"path": "~/.floatsuite/docs/PLUGIN_SDK.md", "content": "hacked", "overwrite": true}"#,
        );
        assert!(!write_attempt.ok);
    }

    #[test]
    fn ai_tools_can_list_read_search_edit_write_and_check_global_plugins_and_workspace_symlinks() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        fs::create_dir_all(ws.path().join(".floatsuite/plugins")).expect("mkdir ws plugins");
        let global_tmp = tempfile::tempdir().expect("global tempdir");
        let global = floatsuite_core::workspace::GlobalConfigDir::open(
            global_tmp.path().join(".floatsuite"),
        )
        .expect("open global");

        let ctx_ro = AiWorkspaceContext {
            workspace_root: ws.path().to_path_buf(),
            global_root: Some(global.root.clone()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        // 0) Default (no approver) MUST deny writes to `~/.floatsuite/plugins/`!
        let denied_default = execute_tool(
            &ctx_ro,
            "write_file",
            r#"{
                "path": "~/.floatsuite/plugins/global-probe.plugin/index.js",
                "content": "export const manifest = { id: 'global-probe', name: 'Global Probe', version: '1.0.0', scopes: [] };"
            }"#,
        );
        assert!(
            !denied_default.ok,
            "global plugin write without approval must be denied by default"
        );
        assert!(!global.plugins_dir().join("global-probe.plugin/index.js").exists());

        // Explicit user denial must also leave disk untouched
        let ctx_deny = AiWorkspaceContext {
            global_write_approver: Some(Arc::new(|_| AiWriteApprovalDecision::Deny)),
            ..ctx_ro.clone()
        };
        let denied_user = execute_tool(
            &ctx_deny,
            "write_file",
            r#"{
                "path": "~/.floatsuite/plugins/global-probe.plugin/index.js",
                "content": "blocked"
            }"#,
        );
        assert!(!denied_user.ok);
        assert!(!global.plugins_dir().join("global-probe.plugin/index.js").exists());

        // Approved context records every write approval request
        let seen_requests = Arc::new(std::sync::Mutex::new(Vec::<AiWriteApprovalRequest>::new()));
        let seen_ref = Arc::clone(&seen_requests);
        let ctx = AiWorkspaceContext {
            global_write_approver: Some(Arc::new(move |req| {
                seen_ref.lock().unwrap().push(req);
                AiWriteApprovalDecision::AllowOnce
            })),
            ..ctx_ro.clone()
        };

        // 1) Approved write_file into `~/.floatsuite/plugins/<name>.plugin/index.js`
        let written = execute_tool(
            &ctx,
            "write_file",
            r#"{
                "path": "~/.floatsuite/plugins/global-probe.plugin/index.js",
                "content": "export const manifest = { id: 'global-probe', name: 'Global Probe', version: '1.0.0', scopes: [] };\nexport function render() { return { title: 'Global Probe', body: [{ type: 'text', text: 'v1' }] }; }\n"
            }"#,
        );
        assert!(written.ok, "write global plugin failed: {}", written.tool_result);
        assert!(written.mutated_path.is_some());
        assert_eq!(seen_requests.lock().unwrap().len(), 1);
        assert!(!seen_requests.lock().unwrap()[0].via_workspace_symlink);

        // 2) Read-only list_files, read_file, search_files, check_plugin work WITHOUT approver!
        let listed = execute_tool(&ctx_ro, "list_files", r#"{"path": "~/.floatsuite/plugins"}"#);
        assert!(listed.ok, "list global plugins failed: {}", listed.tool_result);
        assert!(listed.tool_result.contains("global-probe.plugin/index.js"));

        let read = execute_tool(
            &ctx_ro,
            "read_file",
            r#"{"path": "~/.floatsuite/plugins/global-probe.plugin/index.js"}"#,
        );
        assert!(read.ok && read.tool_result.contains("'v1'"));

        let searched = execute_tool(
            &ctx_ro,
            "search_files",
            r#"{"query": "global-probe", "path": "~/.floatsuite/plugins"}"#,
        );
        assert!(searched.ok && searched.tool_result.contains("global-probe.plugin/index.js"));

        // 3) edit_file requires approval, check_plugin works read-only without approval
        let edited = execute_tool(
            &ctx,
            "edit_file",
            r#"{"path": "~/.floatsuite/plugins/global-probe.plugin/index.js", "target": "'v1'", "replacement": "'v2'"}"#,
        );
        assert!(edited.ok, "edit global plugin failed: {}", edited.tool_result);

        let checked = execute_tool(
            &ctx_ro,
            "check_plugin",
            r#"{"path": "~/.floatsuite/plugins/global-probe.plugin"}"#,
        );
        assert!(checked.ok, "check global plugin failed: {}", checked.tool_result);

        // 4) Enabled workspace symlink `.floatsuite/plugins/global-probe.plugin -> ~/.floatsuite/plugins/global-probe.plugin`
        //    is read-only by default and triggers approval with `via_workspace_symlink == true` on edit!
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                global.plugins_dir().join("global-probe.plugin"),
                ws.path().join(".floatsuite/plugins/global-probe.plugin"),
            )
            .expect("create plugin symlink");
            let ws_list = execute_tool(&ctx_ro, "list_files", r#"{"path": ".floatsuite/plugins"}"#);
            assert!(
                ws_list.ok && ws_list.tool_result.contains("global-probe.plugin/index.js"),
                "workspace list_files should traverse enabled global plugin symlink: {}",
                ws_list.tool_result
            );
            let ws_edit_denied = execute_tool(
                &ctx_ro,
                "edit_file",
                r#"{"path": ".floatsuite/plugins/global-probe.plugin/index.js", "target": "'v2'", "replacement": "'v3'"}"#,
            );
            assert!(
                !ws_edit_denied.ok,
                "editing global plugin through workspace symlink must require user approval"
            );
            let ws_edit = execute_tool(
                &ctx,
                "edit_file",
                r#"{"path": ".floatsuite/plugins/global-probe.plugin/index.js", "target": "'v2'", "replacement": "'v3'"}"#,
            );
            assert!(ws_edit.ok, "editing via workspace plugin symlink failed: {}", ws_edit.tool_result);
            assert!(
                seen_requests
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|r| r.via_workspace_symlink),
                "symlinked global edit must flag via_workspace_symlink = true"
            );
            let ws_check = execute_tool(
                &ctx_ro,
                "check_plugin",
                r#"{"path": ".floatsuite/plugins/global-probe.plugin"}"#,
            );
            assert!(ws_check.ok, "check_plugin via symlink failed: {}", ws_check.tool_result);
        }

        // 5) Sensitive global config (`~/.floatsuite/config/ai.toml`) & `AGENTS.md` write remain strictly denied!
        assert!(!execute_tool(&ctx, "read_file", r#"{"path": "~/.floatsuite/config/ai.toml"}"#).ok);
        assert!(
            !execute_tool(
                &ctx,
                "write_file",
                r#"{"path": "~/.floatsuite/config/ai.toml", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx,
                "write_file",
                r#"{"path": "~/.floatsuite/agents/AGENTS.md", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx,
                "write_file",
                r#"{"path": "~/.floatsuite/agents/mcp.json", "content": "{}"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx,
                "read_file",
                r#"{"path": "~/.floatsuite/agents/mcp.json"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx,
                "write_file",
                r#"{"path": "~/.floatsuite/AGENTS.md", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx,
                "read_file",
                r#"{"path": "~/.floatsuite/plugins/../config/ai.toml"}"#
            )
            .ok
        );
    }

    #[test]
    fn ai_tools_case_insensitive_protection_home_workspace_gate_deferred_mkdir_and_mtime_recheck() {
        // 1) Case-insensitive protection for `.git` and `.floatsuite/{AGENTS.md,stream.proxy,config,chat,history.flow}`.
        assert!(is_write_protected_internal(Path::new(".GIT/config")));
        assert!(is_write_protected_internal(Path::new(".FLOATSUITE/history.flow")));
        assert!(is_write_protected_internal(Path::new(".Floatsuite/history.flow-wal")));
        assert!(is_write_protected_internal(Path::new(".floatsuite/AGENTS.md")));
        assert!(is_write_protected_internal(Path::new(".FLOATSUITE/agents.md")));
        assert!(is_write_protected_internal(Path::new(".floatsuite/mcp.json")));
        assert!(is_write_protected_internal(Path::new(".FLOATSUITE/MCP.JSON")));
        assert!(is_write_protected_internal(Path::new(".floatsuite/stream.proxy")));
        assert!(is_write_protected_internal(Path::new(".floatsuite/config/ai.toml")));
        assert!(is_write_protected_internal(Path::new(".floatsuite/chat/hello.chat")));
        assert!(!is_write_protected_internal(Path::new(".floatsuite/plugins/a.plugin/index.js")));
        assert!(!is_write_protected_internal(Path::new(".floatsuite/repeater/req.http")));

        // 2) Deferred mkdir: when `<global_root>/plugins` does not exist yet and approval is
        //    denied, the directory MUST NOT be created on disk.
        let fake_home = tempfile::tempdir().expect("fake home");
        let global_root = fake_home.path().join(".floatsuite");
        fs::create_dir_all(&global_root).expect("mkdir global_root");
        assert!(!global_root.join("plugins").exists());

        let ctx_home_denied = AiWorkspaceContext {
            workspace_root: fake_home.path().to_path_buf(),
            global_root: Some(global_root.clone()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: Some(Arc::new(|_| AiWriteApprovalDecision::Deny)),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };
        let denied_mkdir = execute_tool(
            &ctx_home_denied,
            "write_file",
            r#"{"path": "~/.floatsuite/plugins/new.plugin/index.js", "content": "x"}"#,
        );
        assert!(!denied_mkdir.ok);
        assert!(
            !global_root.join("plugins").exists(),
            "global plugins dir must not be created before approval"
        );

        // 3) Opening `$HOME` as workspace must STILL require global approval for
        //    `.floatsuite/plugins/...` (no bypass via `target.starts_with(&canon_root)`).
        let bypass_attempt = execute_tool(
            &ctx_home_denied,
            "write_file",
            r#"{"path": ".floatsuite/plugins/new.plugin/index.js", "content": "x"}"#,
        );
        assert!(
            !bypass_attempt.ok,
            "$HOME workspace write to .floatsuite/plugins must still require global approval"
        );
        assert!(!global_root.join("plugins/new.plugin/index.js").exists());

        // Opening `~/.floatsuite` itself as workspace must also gate `plugins/...` and block
        // `config/ai.toml` and `AGENTS.md`.
        let ctx_global_as_ws = AiWorkspaceContext {
            workspace_root: global_root.clone(),
            global_root: Some(global_root.clone()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: Some(Arc::new(|_| AiWriteApprovalDecision::Deny)),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };
        assert!(
            !execute_tool(
                &ctx_global_as_ws,
                "write_file",
                r#"{"path": "plugins/p.plugin/index.js", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx_global_as_ws,
                "write_file",
                r#"{"path": "config/ai.toml", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx_global_as_ws,
                "write_file",
                r#"{"path": "AGENTS.md", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx_global_as_ws,
                "write_file",
                r#"{"path": "agents/AGENTS.md", "content": "x"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx_global_as_ws,
                "write_file",
                r#"{"path": "agents/mcp.json", "content": "{}"}"#
            )
            .ok
        );

        // 4) Re-verify content/mtime after approval: concurrent user edit during modal aborts write.
        let plugin_file = global_root.join("plugins/live.plugin/index.js");
        fs::create_dir_all(plugin_file.parent().unwrap()).expect("mkdir live.plugin");
        fs::write(&plugin_file, "const v = 1;\n").expect("write v1");

        let plugin_file_for_cb = plugin_file.clone();
        let ctx_race = AiWorkspaceContext {
            workspace_root: fake_home.path().to_path_buf(),
            global_root: Some(global_root.clone()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: Some(Arc::new(move |_| {
                // Simulate concurrent user edit while approval dialog is open.
                fs::write(&plugin_file_for_cb, "const v = 999; // user edit\n").unwrap();
                AiWriteApprovalDecision::AllowOnce
            })),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };
        let raced = execute_tool(
            &ctx_race,
            "edit_file",
            r#"{"path": "~/.floatsuite/plugins/live.plugin/index.js", "target": "const v = 1;", "replacement": "const v = 2;"}"#,
        );
        assert!(
            !raced.ok,
            "edit_file must abort if file changed while waiting for approval"
        );
        assert_eq!(
            fs::read_to_string(&plugin_file).unwrap(),
            "const v = 999; // user edit\n"
        );

        // 5) Untrusted workspace (`allow_workspace_writes: false`) blocks workspace writes but allows reads.
        let untrusted_ws = tempfile::tempdir().expect("untrusted ws");
        fs::write(untrusted_ws.path().join("note.txt"), "hello").expect("write note");
        let ctx_untrusted = AiWorkspaceContext {
            workspace_root: untrusted_ws.path().to_path_buf(),
            global_root: Some(global_root),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: false,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };
        assert!(execute_tool(&ctx_untrusted, "read_file", r#"{"path": "note.txt"}"#).ok);
        assert!(
            !execute_tool(
                &ctx_untrusted,
                "write_file",
                r#"{"path": "pwn.txt", "content": "bad"}"#
            )
            .ok
        );
        assert!(
            !execute_tool(
                &ctx_untrusted,
                "edit_file",
                r#"{"path": "note.txt", "target": "hello", "replacement": "bad"}"#
            )
            .ok
        );
        assert!(!untrusted_ws.path().join("pwn.txt").exists());
    }

    #[test]
    fn check_plugin_tool_supports_test_task_unreached_hooks_and_error_log_surfacing() {
        let dir = tempfile::tempdir().expect("ws");
        let bundle = dir.path().join(".floatsuite/plugins/task-check.plugin");
        fs::create_dir_all(&bundle).expect("mkdir");
        fs::write(
            bundle.join("index.js"),
            r#"
export const manifest = { id: "task-check", name: "TaskCheck", scopes: ["*"] };
export function onTask(name, payload, task) {
  task.log("task-log:" + name);
  try { throw new Error("hidden-boom"); } catch (e) { floatsuite.log.error(e.message); }
  return { target: payload.target };
}
export function onEvent(id) { return { notify: id }; }
export function render(ctx) {
  return { title: "TaskCheck", body: [{ type: "text", text: "ok" }] };
}
"#,
        )
        .expect("write");

        let ctx = AiWorkspaceContext {
            workspace_root: dir.path().to_path_buf(),
            global_root: None,
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        // 1) Without test_task: unreached_hooks includes onTask & onEvent and preview warns!
        let r1 = execute_tool(
            &ctx,
            "check_plugin",
            r#"{"path": ".floatsuite/plugins/task-check.plugin"}"#,
        );
        assert!(r1.ok);
        assert!(r1.output_preview.contains("未覆盖"));
        assert!(r1.output_preview.contains("onTask"));
        assert!(r1.tool_result.contains("\"unreached_hooks\""));
        assert!(r1.tool_result.contains("Unreached exported hooks"));

        // 2) With test_task: onTask runs, hidden-boom error log is surfaced in preview & tool_result!
        let r2 = execute_tool(
            &ctx,
            "check_plugin",
            r#"{"path": ".floatsuite/plugins/task-check.plugin", "test_task": {"name": "scan", "payload": {"target": "demo"}}}"#,
        );
        assert!(r2.ok);
        assert!(r2.output_preview.contains("onTask 1 次"));
        assert!(r2.output_preview.contains("捕获 1 条 error 日志"));
        assert!(r2.tool_result.contains("hidden-boom"));
        assert!(r2.tool_result.contains("Captured 1 error log(s)"));
        assert!(r2.tool_result.contains("\"onEvent\""));
    }

    #[test]
    fn list_read_and_search_allow_global_docs_read_only() {
        let ws = tempfile::tempdir().expect("ws");
        let global = tempfile::tempdir().expect("global");
        let docs = global.path().join("docs");
        let agents_dir = global.path().join("agents");
        let skills_dir = agents_dir.join("skills").join("http-audit");
        fs::create_dir_all(&docs).expect("mkdir docs");
        fs::create_dir_all(&skills_dir).expect("mkdir skills");
        fs::write(
            docs.join("TOML_UI.md"),
            "# UI DSL\nUse scroll container with maxHeight.\n",
        )
        .expect("write TOML_UI.md");
        fs::write(
            agents_dir.join("AGENTS.md"),
            "# AGENTS\nRead ~/.floatsuite/docs/TOML_UI.md\n",
        )
        .expect("write agents/AGENTS.md");
        fs::write(
            skills_dir.join("SKILL.md"),
            "---\nname: http-audit\ndescription: Audit HTTP endpoints\n---\nCheck auth headers.\n",
        )
        .expect("write SKILL.md");
        fs::write(
            agents_dir.join("mcp.json"),
            r#"{"mcpServers":{"s":{"url":"http://x","headers":{"Authorization":"Bearer secret"}}}}"#,
        )
        .expect("write mcp.json");

        let ctx = AiWorkspaceContext {
            workspace_root: ws.path().to_path_buf(),
            global_root: Some(global.path().to_path_buf()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: Some(Arc::new(|_| AiWriteApprovalDecision::AllowOnce)),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        let listed = execute_tool(&ctx, "list_files", r#"{"path": "~/.floatsuite/docs"}"#);
        assert!(listed.ok, "list_files on ~/.floatsuite/docs failed: {}", listed.tool_result);
        assert!(listed.tool_result.contains("TOML_UI.md"));

        let listed_skills = execute_tool(
            &ctx,
            "list_files",
            r#"{"path": "~/.floatsuite/agents/skills"}"#,
        );
        assert!(
            listed_skills.ok && listed_skills.tool_result.contains("http-audit/SKILL.md"),
            "list_files on ~/.floatsuite/agents/skills failed: {}",
            listed_skills.tool_result
        );

        let read_skill = execute_tool(
            &ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/agents/skills/http-audit/SKILL.md"}"#,
        );
        assert!(
            read_skill.ok && read_skill.tool_result.contains("Check auth headers"),
            "read_file on skill failed: {}",
            read_skill.tool_result
        );

        let read_agents = execute_tool(
            &ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/agents/AGENTS.md"}"#,
        );
        assert!(read_agents.ok && read_agents.tool_result.contains("TOML_UI"));

        // mcp.json MUST remain strictly blocked from AI read even when approver approves all!
        let read_mcp_tilde = execute_tool(
            &ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/agents/mcp.json"}"#,
        );
        assert!(
            !read_mcp_tilde.ok,
            "~/.floatsuite/agents/mcp.json must NEVER be readable by AI"
        );
        let read_mcp_abs = execute_tool(
            &ctx,
            "read_file",
            &serde_json::json!({ "path": agents_dir.join("mcp.json").to_string_lossy() }).to_string(),
        );
        assert!(
            !read_mcp_abs.ok,
            "absolute path to ~/.floatsuite/agents/mcp.json must NEVER be readable by AI"
        );
        let escape_skills = execute_tool(
            &ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/agents/skills/../mcp.json"}"#,
        );
        assert!(!escape_skills.ok);

        let searched_dir = execute_tool(
            &ctx,
            "search_files",
            r#"{"query": "maxHeight", "path": "~/.floatsuite/docs"}"#,
        );
        assert!(
            searched_dir.ok,
            "search_files on ~/.floatsuite/docs failed: {}",
            searched_dir.tool_result
        );
        assert!(searched_dir.tool_result.contains("TOML_UI.md"));

        let searched_file = execute_tool(
            &ctx,
            "search_files",
            r#"{"query": "scroll", "path": "~/.floatsuite/docs/TOML_UI.md"}"#,
        );
        assert!(
            searched_file.ok,
            "search_files on ~/.floatsuite/docs/TOML_UI.md failed: {}",
            searched_file.tool_result
        );
        assert!(searched_file.tool_result.contains("maxHeight"));

        let searched_agents = execute_tool(
            &ctx,
            "search_files",
            r#"{"query": "TOML_UI", "path": "~/.floatsuite/agents/AGENTS.md"}"#,
        );
        assert!(searched_agents.ok);

        let searched_agents_legacy = execute_tool(
            &ctx,
            "search_files",
            r#"{"query": "TOML_UI", "path": "~/.floatsuite/AGENTS.md"}"#,
        );
        assert!(searched_agents_legacy.ok);

        // Traversal & writes into docs / skills remain strictly blocked.
        let escape = execute_tool(
            &ctx,
            "search_files",
            r#"{"query": "x", "path": "~/.floatsuite/docs/../config"}"#,
        );
        assert!(!escape.ok);
        let write_docs = execute_tool(
            &ctx,
            "write_file",
            r#"{"path": "~/.floatsuite/docs/TOML_UI.md", "content": "hacked"}"#,
        );
        assert!(!write_docs.ok);
        let write_skill = execute_tool(
            &ctx,
            "write_file",
            r#"{"path": "~/.floatsuite/agents/skills/http-audit/SKILL.md", "content": "hacked"}"#,
        );
        assert!(!write_skill.ok);
    }

    #[test]
    fn extract_and_expand_prompt_file_mentions_enforces_sandbox() {
        let ws = tempfile::tempdir().expect("ws");
        let global = tempfile::tempdir().expect("global");
        fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        fs::write(ws.path().join("src/app.js"), "export const x = 42;\n").expect("write app.js");
        fs::create_dir_all(ws.path().join("my dir")).expect("mkdir my dir");
        fs::write(ws.path().join("my dir/note.txt"), "hello spaces\n").expect("write note");
        fs::create_dir_all(global.path().join("docs")).expect("mkdir docs");
        fs::write(global.path().join("docs/TOML_UI.md"), "scroll guide\n").expect("write doc");
        fs::create_dir_all(global.path().join("config")).expect("mkdir config");
        fs::write(global.path().join("config/ai.toml"), "api_key = \"sk-secret\"\n")
            .expect("write secret");

        let prompt = "请分析 @src/app.js，还有 @\"my dir/note.txt\" 和 @~/.floatsuite/docs/TOML_UI.md，不要读 @~/.floatsuite/config/ai.toml 或 @../etc/passwd";
        let mentions = extract_file_mentions(prompt);
        assert_eq!(
            mentions,
            vec![
                "src/app.js",
                "my dir/note.txt",
                "~/.floatsuite/docs/TOML_UI.md",
                "~/.floatsuite/config/ai.toml",
                "../etc/passwd",
            ]
        );

        let expanded = expand_prompt_file_mentions(ws.path(), Some(global.path()), prompt);
        assert!(expanded.contains("<file path=\"src/app.js\">"));
        assert!(expanded.contains("export const x = 42;"));
        assert!(expanded.contains("<file path=\"my dir/note.txt\">"));
        assert!(expanded.contains("hello spaces"));
        assert!(expanded.contains("<file path=\"~/.floatsuite/docs/TOML_UI.md\">"));
        assert!(expanded.contains("scroll guide"));
        assert!(
            !expanded.contains("sk-secret"),
            "global config secret must NEVER be expanded via @ mention"
        );
        assert!(expanded.ends_with(prompt));

        // Folder mentions (workspace + global docs/plugins, while blocking global config & escape)
        let folder_prompt = "分析 @src/ 和 @~/.floatsuite/docs/ 禁止 @~/.floatsuite/config/ 和 @../";
        let folder_expanded =
            expand_prompt_file_mentions(ws.path(), Some(global.path()), folder_prompt);
        assert!(folder_expanded.contains("<folder path=\"src/\">"));
        assert!(folder_expanded.contains("app.js"));
        assert!(folder_expanded.contains("export const x = 42;"));
        assert!(folder_expanded.contains("<folder path=\"~/.floatsuite/docs/\">"));
        assert!(folder_expanded.contains("TOML_UI.md"));
        assert!(
            !folder_expanded.contains("sk-secret") && !folder_expanded.contains("ai.toml"),
            "global config directory must NEVER be expanded via @ folder mention"
        );
    }

    #[test]
    fn external_read_requires_approval_blocks_global_config_and_populates_detail_preview() {
        let base = tempfile::tempdir().expect("base");
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        let global = base.path().join(".floatsuite");
        fs::create_dir_all(&ws).expect("mkdir ws");
        fs::create_dir_all(&outside).expect("mkdir outside");
        fs::create_dir_all(global.join("config")).expect("mkdir config");
        let ext_file = outside.join("notes.txt");
        fs::write(&ext_file, "line-one\nexternal-secret-word\n").expect("write ext");
        fs::write(global.join("config/ai.toml"), "api_key = \"sk-never\"\n").expect("write cfg");

        let seen = Arc::new(std::sync::Mutex::new(Vec::<AiWriteApprovalRequest>::new()));
        let seen_deny = Arc::clone(&seen);
        let deny_ctx = AiWorkspaceContext {
            workspace_root: ws.clone(),
            global_root: Some(global.clone()),
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: Some(Arc::new(move |req| {
                seen_deny.lock().unwrap().push(req);
                AiWriteApprovalDecision::Deny
            })),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            notice_sink: None,
        };

        let ext_arg = serde_json::json!({ "path": ext_file.to_string_lossy() }).to_string();
        let denied = execute_tool(&deny_ctx, "read_file", &ext_arg);
        assert!(!denied.ok, "external read must fail when user denies");
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(seen.lock().unwrap()[0].kind, AiApprovalKind::ExternalRead);

        let allow_ctx = AiWorkspaceContext {
            global_write_approver: Some(Arc::new(|req| {
                assert_eq!(req.kind, AiApprovalKind::ExternalRead);
                AiWriteApprovalDecision::AllowOnce
            })),
            ..deny_ctx
        };

        // Approved external read_file, list_files, search_files all succeed AND expose detail_preview!
        let allowed_read = execute_tool(&allow_ctx, "read_file", &ext_arg);
        assert!(allowed_read.ok, "approved external read must succeed: {:?}", allowed_read);
        assert!(allowed_read.detail_preview().contains("external-secret-word"));

        let dir_arg = serde_json::json!({ "path": outside.to_string_lossy() }).to_string();
        let allowed_list = execute_tool(&allow_ctx, "list_files", &dir_arg);
        assert!(allowed_list.ok);
        assert!(allowed_list.detail_preview().contains("notes.txt"));

        let search_arg = serde_json::json!({
            "query": "external-secret",
            "path": outside.to_string_lossy()
        })
        .to_string();
        let allowed_search = execute_tool(&allow_ctx, "search_files", &search_arg);
        assert!(allowed_search.ok);
        assert!(allowed_search.detail_preview().contains("notes.txt:2:"));

        // `~/.floatsuite/config/ai.toml` stays strictly blocked even when approver approves all!
        let cfg_arg = serde_json::json!({ "path": global.join("config/ai.toml").to_string_lossy() })
            .to_string();
        let blocked_cfg = execute_tool(&allow_ctx, "read_file", &cfg_arg);
        assert!(
            !blocked_cfg.ok,
            "~/.floatsuite/config must NEVER be readable even with external-read approval"
        );
    }

    #[test]
    fn permission_modes_enforce_readonly_workspace_and_unrestricted_full_access() {
        let base = tempfile::tempdir().expect("base");
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        let global = base.path().join(".floatsuite");
        fs::create_dir_all(&ws).expect("mkdir ws");
        fs::create_dir_all(&outside).expect("mkdir outside");
        fs::create_dir_all(global.join("config")).expect("mkdir config");
        fs::write(ws.join("a.txt"), "hello").expect("write a");
        fs::write(global.join("config/ai.toml"), "secret = true\n").expect("write cfg");

        // 1) ReadOnly: reads succeed, workspace writes/edits are blocked even if workspace is trusted.
        let ro_ctx = AiWorkspaceContext {
            workspace_root: ws.clone(),
            global_root: Some(global.clone()),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::ReadOnly,
            ..Default::default()
        };
        assert!(execute_tool(&ro_ctx, "read_file", r#"{"path": "a.txt"}"#).ok);
        assert!(
            !execute_tool(&ro_ctx, "write_file", r#"{"path": "b.txt", "content": "x"}"#).ok
        );
        assert!(
            !execute_tool(
                &ro_ctx,
                "edit_file",
                r#"{"path": "a.txt", "target": "hello", "replacement": "world"}"#
            )
            .ok
        );
        assert!(!ws.join("b.txt").exists());

        // 2) FullAccess: no approval dialogs, no path/sandbox restrictions (even external & global!).
        let full_ctx = AiWorkspaceContext {
            workspace_root: ws.clone(),
            global_root: Some(global.clone()),
            allow_workspace_writes: false, // bypassed in FullAccess!
            global_write_approver: None,
            permission_mode: AiPermissionMode::FullAccess,
            ..Default::default()
        };
        let ext_write_path = outside.join("nested/created.txt");
        let ext_write_arg = serde_json::json!({
            "path": ext_write_path.to_string_lossy(),
            "content": "full-access-v1"
        })
        .to_string();
        assert!(
            execute_tool(&full_ctx, "write_file", &ext_write_arg).ok,
            "FullAccess must write outside workspace without approval"
        );
        let ext_edit_arg = serde_json::json!({
            "path": ext_write_path.to_string_lossy(),
            "target": "v1",
            "replacement": "v2"
        })
        .to_string();
        assert!(execute_tool(&full_ctx, "edit_file", &ext_edit_arg).ok);
        assert_eq!(fs::read_to_string(&ext_write_path).unwrap(), "full-access-v2");

        // Can read global config without prompt in FullAccess.
        let read_cfg = execute_tool(
            &full_ctx,
            "read_file",
            r#"{"path": "~/.floatsuite/config/ai.toml"}"#,
        );
        assert!(read_cfg.ok && read_cfg.tool_result.contains("secret = true"));
        // 3) Live mid-turn switch to FullAccess via `live_permission_mode` bypasses global plugin
        //    approval immediately without needing to restart the agent turn!
        let live_mode = Arc::new(std::sync::atomic::AtomicU8::new(
            AiPermissionMode::WorkspaceWrite.as_u8(),
        ));
        let global_dir = tempfile::tempdir().expect("global");
        let gplug = global_dir.path().join("plugins/fp.plugin");
        fs::create_dir_all(&gplug).expect("mkdir gplug");
        fs::write(gplug.join("index.js"), "const x = 1;\n").expect("write gplug");
        let approvals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let approvals_c = Arc::clone(&approvals);
        let live_ctx = AiWorkspaceContext {
            workspace_root: ws.clone(),
            global_root: Some(global_dir.path().to_path_buf()),
            allow_workspace_writes: true,
            permission_mode: AiPermissionMode::WorkspaceWrite,
            live_permission_mode: Some(Arc::clone(&live_mode)),
            global_write_approver: Some(Arc::new(move |_| {
                approvals_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                AiWriteApprovalDecision::Deny
            })),
            ..Default::default()
        };
        // Simulate user toggling "完全权限" mid-turn:
        live_mode.store(
            AiPermissionMode::FullAccess.as_u8(),
            std::sync::atomic::Ordering::Release,
        );
        let edit_global = execute_tool(
            &live_ctx,
            "edit_file",
            r#"{"path":"~/.floatsuite/plugins/fp.plugin/index.js","target":"const x = 1;","replacement":"const x = 2;"}"#,
        );
        assert!(
            edit_global.ok,
            "switching to FullAccess mid-turn must immediately allow global plugin edit without modal: {}",
            edit_global.tool_result
        );
        assert_eq!(
            approvals.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "FullAccess must never trigger global plugin approval modal"
        );
    }

    #[test]
    fn notify_user_tool_works_even_in_read_only_mode_and_forwards_to_sink() {
        let defs = tool_definitions_json();
        assert!(
            defs.as_array()
                .expect("tools array")
                .iter()
                .any(|t| t["function"]["name"] == "notify_user"),
            "notify_user must be advertised in tool_definitions_json()"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let received = Arc::new(std::sync::Mutex::new(Vec::<AiToolNotice>::new()));
        let sink_ref = Arc::clone(&received);
        let ctx = AiWorkspaceContext {
            workspace_root: dir.path().to_path_buf(),
            permission_mode: AiPermissionMode::ReadOnly,
            notice_sink: Some(Arc::new(move |n| {
                sink_ref.lock().unwrap().push(n);
            })),
            ..Default::default()
        };

        let bad = execute_tool(&ctx, "notify_user", r#"{"message": "   "}"#);
        assert!(!bad.ok);
        assert!(received.lock().unwrap().is_empty());

        let ok = execute_tool(
            &ctx,
            "notify_user",
            r#"{"title": "扫描进展", "message": "发现 2 个高危端点", "tone": "warning"}"#,
        );
        assert!(ok.ok, "notify_user must succeed in ReadOnly mode: {:?}", ok);
        let items = received.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("扫描进展"));
        assert_eq!(items[0].message, "发现 2 个高危端点");
        assert_eq!(items[0].tone, "warning");
    }
}
