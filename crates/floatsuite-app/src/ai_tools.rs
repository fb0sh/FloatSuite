//! Workspace-jailed file tools exposed to the built-in AI assistant via OpenAI Function Calling:
//! `list_files`, `read_file`, `search_files`, `get_active_context`, `edit_file`, `write_file`.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Workspace context snapshot passed into an AI agent turn.
#[derive(Debug, Clone, Default)]
pub struct AiWorkspaceContext {
    pub workspace_root: PathBuf,
    pub active_tab_summary: String,
}

/// Result of executing one AI tool call against the workspace.
#[derive(Debug, Clone)]
pub struct AiToolOutcome {
    pub ok: bool,
    /// Compact one-line summary for the UI tool-call badge (e.g. `read_file .floatsuite/plugins/a.plugin`).
    pub summary: String,
    /// Short human-readable preview shown in the UI tool card.
    pub output_preview: String,
    /// Full JSON/text payload returned to the LLM as the `tool` role message.
    pub tool_result: String,
    /// Workspace file path created or modified by `edit_file` / `write_file`.
    pub mutated_path: Option<PathBuf>,
}

const MAX_LIST_ENTRIES: usize = 200;
const MAX_READ_LINES: usize = 500;
const MAX_READ_BYTES: usize = 32 * 1024;
const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_HITS: usize = 60;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;

/// OpenAI-compatible `tools` schema array advertised to the model.
pub fn tool_definitions_json() -> serde_json::Value {
    serde_json::json!([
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
                "description": "列出当前工作区目录或指定相对子目录中的文件和文件夹（包含 .floatsuite/plugins、.floatsuite/repeater、.floatsuite/config 及用户项目文件）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的路径，留空或 '.' 表示根目录"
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
                "description": "读取当前工作区内指定相对路径的文本文件内容（带行号），支持按行范围分页读取。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的文件路径，例如 .floatsuite/plugins/shiro-detect.plugin"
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
                "description": "在当前工作区文本文件中按关键词搜索匹配行（不区分大小写）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "要搜索的子串关键词"
                        },
                        "path": {
                            "type": "string",
                            "description": "可选，限定搜索的相对子目录或文件路径"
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
                "description": "对工作区已有文本文件执行精确查找替换（修改 .floatsuite/plugins/*.plugin 后会自动热重载生效）。target 必须与现有文本完全一致。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的文件路径"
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
                "description": "在当前工作区新建或覆写文本文件（如 .floatsuite/plugins/xxx.plugin、脚本或配置），会自动创建父目录并在修改插件时触发热重载。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相对工作区根目录的文件路径"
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
        }
    ])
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
        other => format!("调用 {other}"),
    }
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

    match name {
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
        "list_files" => tool_list_files(&ctx.workspace_root, &args, summary),
        "read_file" => tool_read_file(&ctx.workspace_root, &args, summary),
        "search_files" => tool_search_files(&ctx.workspace_root, &args, summary),
        "edit_file" => tool_edit_file(&ctx.workspace_root, &args, summary),
        "write_file" => tool_write_file(&ctx.workspace_root, &args, summary),
        other => AiToolOutcome {
            ok: false,
            summary,
            output_preview: format!("未知工具: {other}"),
            tool_result: format!("Error: unknown tool '{other}'"),
            mutated_path: None,
        },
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
    if first == ".git" {
        return true;
    }
    if first != ".floatsuite" {
        return false;
    }
    let Some(Component::Normal(second)) = comps.next() else {
        return true;
    };
    let s = second.to_string_lossy();
    s.starts_with("history.flow")
        || s.starts_with("history.db")
        || s.starts_with("data.db")
}

/// Validates and resolves a workspace-relative path without allowing `..`, absolute paths,
/// or symlink escapes outside `workspace_root`.
fn resolve_workspace_path(
    workspace_root: &Path,
    raw_rel: &str,
    allow_empty: bool,
    for_write: bool,
) -> Result<(PathBuf, PathBuf), String> {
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
    let full = if clean_rel.as_os_str().is_empty() {
        canon_root.clone()
    } else {
        canon_root.join(&clean_rel)
    };

    // Walk up until we find an existing ancestor and verify canonical containment (blocks symlink escape).
    let mut probe = full.as_path();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            return Err("invalid target path".to_owned());
        };
        probe = parent;
    }
    let canon_existing = fs::canonicalize(probe)
        .map_err(|e| format!("failed to canonicalize path: {e}"))?;
    if !canon_existing.starts_with(&canon_root) {
        return Err(format!(
            "path '{raw_rel}' escapes the workspace directory via symlink"
        ));
    }
    if full.exists() {
        let canon_full = fs::canonicalize(&full)
            .map_err(|e| format!("failed to canonicalize target: {e}"))?;
        if !canon_full.starts_with(&canon_root) {
            return Err(format!(
                "path '{raw_rel}' escapes the workspace directory via symlink"
            ));
        }
    }

    Ok((full, clean_rel))
}

fn tool_list_files(root: &Path, args: &serde_json::Value, summary: String) -> AiToolOutcome {
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let max_depth = args
        .get("max_depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(3)
        .clamp(1, 6) as usize;

    let (target, clean_rel) = match resolve_workspace_path(root, rel, true, false) {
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

    let mut entries = Vec::new();
    let mut truncated = false;
    collect_dir_entries(
        &target,
        &clean_rel,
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

fn collect_dir_entries(
    dir: &Path,
    rel_prefix: &Path,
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
        if ft.is_symlink() {
            continue;
        }
        let child_rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(&*name)
        } else {
            rel_prefix.join(&*name)
        };
        let display_rel = child_rel.to_string_lossy().replace('\\', "/");
        if ft.is_dir() {
            out.push(format!("{display_rel}/"));
            collect_dir_entries(
                &entry.path(),
                &child_rel,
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

fn tool_read_file(root: &Path, args: &serde_json::Value, summary: String) -> AiToolOutcome {
    let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let (target, clean_rel) = match resolve_workspace_path(root, rel, false, false) {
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
    let default_end = start_line.saturating_add(299);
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
                out.push_str("... (truncated at 32 KiB; pass start_line/end_line to read more)\n");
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

fn tool_search_files(root: &Path, args: &serde_json::Value, summary: String) -> AiToolOutcome {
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
    let (target, clean_rel) = match resolve_workspace_path(root, rel, true, false) {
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
    let needle = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    if target.is_file() {
        search_one_file(&target, &clean_rel, &needle, &mut hits);
    } else if target.is_dir() {
        search_dir_recursive(&target, &clean_rel, &needle, 0, &mut hits);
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
        if ft.is_symlink() {
            continue;
        }
        let child_rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(&*name)
        } else {
            rel_prefix.join(&*name)
        };
        if ft.is_dir() {
            search_dir_recursive(&entry.path(), &child_rel, needle, depth + 1, hits);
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

fn tool_edit_file(root: &Path, args: &serde_json::Value, summary: String) -> AiToolOutcome {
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

    let (full_path, clean_rel) = match resolve_workspace_path(root, rel, false, true) {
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
    if let Err(e) = fs::write(&full_path, updated.as_bytes()) {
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
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("已替换 {matches} 处 ({} B)", updated.len()),
        tool_result: format!("Edited '{rel_display}' ({matches} replacement(s), {} bytes).", updated.len()),
        mutated_path: Some(full_path),
    }
}

fn tool_write_file(root: &Path, args: &serde_json::Value, summary: String) -> AiToolOutcome {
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

    let (full_path, clean_rel) = match resolve_workspace_path(root, rel, false, true) {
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
    if full_path.exists() && !overwrite {
        let err = format!("file '{}' already exists and overwrite=false", clean_rel.display());
        return AiToolOutcome {
            ok: false,
            summary,
            output_preview: err.clone(),
            tool_result: format!("Error: {err}"),
            mutated_path: None,
        };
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
    if let Err(e) = fs::write(&full_path, content.as_bytes()) {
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
    AiToolOutcome {
        ok: true,
        summary,
        output_preview: format!("已写入 {lines} 行 ({} B)", content.len()),
        tool_result: format!("Wrote '{rel_display}' ({lines} lines, {} bytes).", content.len()),
        mutated_path: Some(full_path),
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
            active_tab_summary: "active_file: .floatsuite/plugins/demo.plugin".to_owned(),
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
                r#"{"path": ".floatsuite/data.db", "content": "corrupt"}"#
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
}
