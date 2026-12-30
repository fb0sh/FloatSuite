//! Pi-aligned Agent context (`AGENTS.md`), Skills (`SKILL.md`), and MCP (`mcp.json`) loaders.
//!
//! Global agent assets live under `~/.floatsuite/agents/`:
//! - `~/.floatsuite/agents/AGENTS.md` — global assistant rules
//! - `~/.floatsuite/agents/skills/` — user-level Agent Skills (`SKILL.md` or root `*.md`)
//! - `~/.floatsuite/agents/mcp.json` — user-level MCP server definitions (`mcpServers`)
//!
//! Project-level assets (loaded ONLY when the active workspace is trusted):
//! - `<workspace>/AGENTS.md` (plus Pi candidate order `AGENTS.override.md` / `AGENTS.md` /
//!   `AGENTS.MD` / `CLAUDE.md` / `CLAUDE.MD`, plus git-repo ancestor files and legacy
//!   `<workspace>/.floatsuite/AGENTS.md`)
//! - `<workspace>/.floatsuite/skills/` & `<workspace>/.agents/skills/`
//! - `<workspace>/.floatsuite/mcp.json` (full servers or Pi-style `{ "enabled": false }` overrides)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Pi's exact per-directory context-file candidate priority.
pub const CONTEXT_FILE_CANDIDATES: &[&str] = &[
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// Maximum bytes read from a single project context file (`AGENTS.md` / `CLAUDE.md`).
const MAX_CONTEXT_FILE_BYTES: usize = 128 * 1024;
/// Maximum bytes read from a single skill markdown file.
const MAX_SKILL_FILE_BYTES: usize = 256 * 1024;
/// Maximum directory depth when scanning for `SKILL.md`.
const MAX_SKILL_SCAN_DEPTH: usize = 6;

/// Default empty `mcp.json` seeded into `~/.floatsuite/agents/mcp.json` on first launch.
pub const DEFAULT_MCP_JSON: &str = r#"{
  "mcpServers": {}
}
"#;

/// One discovered project instruction file (`AGENTS.md` / `CLAUDE.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectContextFile {
    pub path: PathBuf,
    pub display_path: String,
    pub content: String,
}

/// Origin scope of a discovered Agent Skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillSource {
    User,
    Project,
}

/// Parsed Agent Skill metadata (compatible with Pi / Agent Skills standard).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSkill {
    pub name: String,
    pub description: String,
    pub file_path: PathBuf,
    pub base_dir: PathBuf,
    pub source: SkillSource,
    pub disable_model_invocation: bool,
}

/// Result of scanning Agent Skills directories.
#[derive(Debug, Clone, Default)]
pub struct SkillLoadResult {
    pub skills: Vec<AgentSkill>,
    pub warnings: Vec<String>,
}

/// Transport definition for one MCP server in `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

/// Resolved, validated MCP server configuration ready for the MCP runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransportConfig,
    pub description: String,
    pub enabled: bool,
    pub timeout_secs: u64,
}

/// Result of loading global + optional project `mcp.json`.
#[derive(Debug, Clone, Default)]
pub struct McpConfigLoadResult {
    pub servers: Vec<McpServerConfig>,
    pub warnings: Vec<String>,
}

fn canonical_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn read_text_capped(path: &Path, max_bytes: usize) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let slice = if raw.len() > max_bytes {
        &raw[..max_bytes]
    } else {
        raw.as_slice()
    };
    let text = String::from_utf8_lossy(slice);
    let cleaned = strip_bom(&text).trim().to_owned();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn load_context_file_from_dir(dir: &Path) -> Option<(PathBuf, String)> {
    for candidate in CONTEXT_FILE_CANDIDATES {
        let p = dir.join(candidate);
        if p.is_file()
            && let Some(content) = read_text_capped(&p, MAX_CONTEXT_FILE_BYTES)
        {
            return Some((p, content));
        }
    }
    None
}

/// Finds the enclosing git repository root for `start`, if any (checks `.git` directory or file).
fn find_enclosing_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    loop {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
}

/// Discovers project `AGENTS.md` / `CLAUDE.md` files for a trusted workspace (aligned with Pi's
/// `loadProjectContextFiles`), deduplicated against `global_agents_md` and ordered from outermost
/// ancestor to innermost workspace directory, followed by optional `.floatsuite/AGENTS.md`.
pub fn load_project_context_files(
    workspace_root: &Path,
    global_agents_md: &Path,
) -> Vec<ProjectContextFile> {
    let mut seen = HashSet::new();
    seen.insert(canonical_key(global_agents_md));

    let ws_canon = fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let stop_root = find_enclosing_git_root(&ws_canon).unwrap_or_else(|| ws_canon.clone());

    let mut dirs_inner_to_outer = Vec::new();
    let mut cur = ws_canon.clone();
    loop {
        dirs_inner_to_outer.push(cur.clone());
        if canonical_key(&cur) == canonical_key(&stop_root) {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    dirs_inner_to_outer.reverse();

    let mut out = Vec::new();
    for dir in dirs_inner_to_outer {
        if let Some((path, content)) = load_context_file_from_dir(&dir) {
            let key = canonical_key(&path);
            if seen.insert(key) {
                let display_path = path
                    .strip_prefix(&ws_canon)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
                out.push(ProjectContextFile {
                    path,
                    display_path,
                    content,
                });
            }
        }
    }

    // Legacy / FloatSuite-specific supplement: `<workspace>/.floatsuite/AGENTS.md`
    let dot_fs_dir = ws_canon.join(".floatsuite");
    if let Some((path, content)) = load_context_file_from_dir(&dot_fs_dir) {
        let key = canonical_key(&path);
        if seen.insert(key) {
            let display_path = path
                .strip_prefix(&ws_canon)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
            out.push(ProjectContextFile {
                path,
                display_path,
                content,
            });
        }
    }

    out
}

/// Renders discovered project context files into Pi's `<project_context>` XML block.
pub fn format_project_context_for_prompt(files: &[ProjectContextFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n<project_context>\nProject-specific instructions and guidelines:\n",
    );
    for file in files {
        out.push_str(&format!(
            "\n<project_instructions path=\"{}\">\n{}\n</project_instructions>\n",
            escape_xml(&file.display_path),
            file.content
        ));
    }
    out.push_str("</project_context>");
    out
}

// ---------------------------------------------------------------------------
// Agent Skills discovery & formatting (Pi / Agent Skills standard)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct SkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
    disable_model_invocation: bool,
}

/// Parses lightweight YAML frontmatter (`---\n...\n---`) from a `SKILL.md` file,
/// supporting plain strings, quoted strings, and YAML folded/literal block scalars (`>` / `|`).
fn parse_skill_frontmatter(raw: &str) -> (SkillFrontmatter, &str) {
    let text = strip_bom(raw);
    let Some(after_open) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    else {
        return (SkillFrontmatter::default(), text);
    };

    let mut fm_end_offset = None;
    let mut body_start_offset = None;
    let mut pos = 0usize;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).trim();
        if trimmed == "---" || trimmed == "..." {
            fm_end_offset = Some(pos);
            body_start_offset = Some(pos + line.len());
            break;
        }
        pos += line.len();
    }
    let (Some(fm_end), Some(body_start)) = (fm_end_offset, body_start_offset) else {
        return (SkillFrontmatter::default(), text);
    };

    let fm_block = &after_open[..fm_end];
    let body = &after_open[body_start..];
    let lines: Vec<&str> = fm_block.lines().collect();
    let mut fm = SkillFrontmatter::default();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            i += 1;
            continue;
        }
        if let Some((raw_key, raw_val)) = line.split_once(':') {
            let key = raw_key.trim();
            let val_trimmed = raw_val.trim();
            let resolved_val = if matches!(val_trimmed, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
                let fold = val_trimmed.starts_with('>');
                let mut block_lines = Vec::new();
                i += 1;
                while i < lines.len() {
                    let next = lines[i];
                    if next.starts_with(' ') || next.starts_with('\t') {
                        block_lines.push(next.trim());
                        i += 1;
                    } else if next.trim().is_empty() {
                        block_lines.push("");
                        i += 1;
                    } else {
                        break;
                    }
                }
                if fold {
                    block_lines
                        .into_iter()
                        .filter(|l| !l.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    block_lines.join("\n").trim().to_owned()
                }
            } else {
                i += 1;
                unquote_yaml_scalar(val_trimmed)
            };

            match key {
                "name" if !resolved_val.is_empty() => fm.name = Some(resolved_val),
                "description" if !resolved_val.is_empty() => fm.description = Some(resolved_val),
                "disable-model-invocation" | "disableModelInvocation" => {
                    fm.disable_model_invocation = resolved_val.eq_ignore_ascii_case("true");
                }
                _ => {}
            }
        } else {
            i += 1;
        }
    }

    (fm, body)
}

fn unquote_yaml_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_owned()
    } else {
        t.to_owned()
    }
}

fn load_skill_file(path: &Path, source: SkillSource, warnings: &mut Vec<String>) -> Option<AgentSkill> {
    let is_declared = path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md");
    let raw = match read_text_capped(path, MAX_SKILL_FILE_BYTES) {
        Some(t) => t,
        None => {
            if is_declared {
                warnings.push(format!("skill file empty or unreadable: {}", path.display()));
            }
            return None;
        }
    };
    let (fm, _) = parse_skill_frontmatter(&raw);
    let description = fm.description.map(|s| s.trim().to_owned()).unwrap_or_default();
    if description.is_empty() {
        if is_declared {
            warnings.push(format!(
                "skill '{}' missing required frontmatter description",
                path.display()
            ));
        }
        return None;
    }
    let base_dir = path.parent().unwrap_or(path).to_path_buf();
    let fallback_name = if is_declared {
        base_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("skill")
            .to_owned()
    } else {
        path.file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("skill")
            .to_owned()
    };
    let name = fm.name.unwrap_or(fallback_name);
    Some(AgentSkill {
        name,
        description,
        file_path: path.to_path_buf(),
        base_dir,
        source,
        disable_model_invocation: fm.disable_model_invocation,
    })
}

fn scan_skills_dir(
    dir: &Path,
    source: SkillSource,
    include_root_md: bool,
    depth: usize,
    out: &mut Vec<AgentSkill>,
    warnings: &mut Vec<String>,
) {
    if depth > MAX_SKILL_SCAN_DEPTH || !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|de| de.path())).collect();
    entries.sort();

    // Pi rule: if this directory contains `SKILL.md`, treat it as a skill root and do not recurse further.
    for path in &entries {
        if path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") && path.is_file() {
            if let Some(skill) = load_skill_file(path, source, warnings) {
                out.push(skill);
            }
            return;
        }
    }

    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            scan_skills_dir(&path, source, false, depth + 1, out, warnings);
        } else if include_root_md
            && path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && let Some(skill) = load_skill_file(&path, source, warnings)
        {
            out.push(skill);
        }
    }
}

/// Loads Agent Skills from `~/.floatsuite/agents/skills/` and (when trusted)
/// `<workspace>/.floatsuite/skills/` and `<workspace>/.agents/skills/`.
pub fn load_skills(
    global_skills_dir: &Path,
    workspace_root: Option<&Path>,
    workspace_trusted: bool,
) -> SkillLoadResult {
    let mut raw_skills = Vec::new();
    let mut warnings = Vec::new();

    scan_skills_dir(
        global_skills_dir,
        SkillSource::User,
        true,
        0,
        &mut raw_skills,
        &mut warnings,
    );

    if workspace_trusted && let Some(ws) = workspace_root {
        scan_skills_dir(
            &ws.join(".floatsuite").join("skills"),
            SkillSource::Project,
            true,
            0,
            &mut raw_skills,
            &mut warnings,
        );
        scan_skills_dir(
            &ws.join(".agents").join("skills"),
            SkillSource::Project,
            true,
            0,
            &mut raw_skills,
            &mut warnings,
        );
    }

    let mut skills = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut seen_names: HashMap<String, PathBuf> = HashMap::new();
    for skill in raw_skills {
        let pkey = canonical_key(&skill.file_path);
        if !seen_paths.insert(pkey) {
            continue;
        }
        if let Some(winner) = seen_names.get(&skill.name) {
            warnings.push(format!(
                "skill name '{}' collision: keeping {}, ignoring {}",
                skill.name,
                winner.display(),
                skill.file_path.display()
            ));
            continue;
        }
        seen_names.insert(skill.name.clone(), skill.file_path.clone());
        skills.push(skill);
    }

    SkillLoadResult { skills, warnings }
}

/// Computes the `read_file`-compatible path string for a skill file (using
/// `~/.floatsuite/agents/skills/...` for global skills and workspace-relative paths for project skills).
pub fn skill_read_location(
    skill: &AgentSkill,
    global_root: &Path,
    workspace_root: Option<&Path>,
) -> String {
    let file_canon = fs::canonicalize(&skill.file_path).unwrap_or_else(|_| skill.file_path.clone());
    let global_canon = fs::canonicalize(global_root).unwrap_or_else(|_| global_root.to_path_buf());
    if let Ok(rel) = skill.file_path.strip_prefix(global_root) {
        return format!("~/.floatsuite/{}", rel.to_string_lossy().replace('\\', "/"));
    }
    if let Ok(rel) = file_canon.strip_prefix(&global_canon) {
        return format!("~/.floatsuite/{}", rel.to_string_lossy().replace('\\', "/"));
    }
    if let Some(ws) = workspace_root {
        let ws_canon = fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
        if let Ok(rel) = skill.file_path.strip_prefix(ws) {
            return rel.to_string_lossy().replace('\\', "/");
        }
        if let Ok(rel) = file_canon.strip_prefix(&ws_canon) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    skill.file_path.to_string_lossy().replace('\\', "/")
}

/// Formats visible skills into Pi's exact `<available_skills>` XML block for the system prompt.
pub fn format_skills_for_prompt(
    skills: &[AgentSkill],
    global_root: &Path,
    workspace_root: Option<&Path>,
) -> String {
    let visible: Vec<&AgentSkill> = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        String::new(),
        "<skills>".to_owned(),
        "The following skills provide specialized instructions for specific tasks.".to_owned(),
        "Use the read_file tool to load a skill's file when the task matches its description."
            .to_owned(),
        "Resolve relative paths against the skill's directory (parent of SKILL.md).".to_owned(),
        String::new(),
        "<available_skills>".to_owned(),
    ];
    for skill in visible {
        let loc = skill_read_location(skill, global_root, workspace_root);
        lines.push("  <skill>".to_owned());
        lines.push(format!("    <name>{}</name>", escape_xml(&skill.name)));
        lines.push(format!(
            "    <description>{}</description>",
            escape_xml(&skill.description)
        ));
        lines.push(format!("    <location>{}</location>", escape_xml(&loc)));
        lines.push("  </skill>".to_owned());
    }
    lines.push("</available_skills>".to_owned());
    lines.push("</skills>".to_owned());
    lines.join("\n")
}

/// Extracts all `/skill:<name>` tokens preceded by start-of-string or whitespace, returning
/// `(start_byte, end_byte, raw_name)` ranges in source order.
pub fn find_skill_command_tokens(input: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let prefix = b"/skill:";
    let mut i = 0usize;
    while i + prefix.len() <= bytes.len() {
        if &bytes[i..i + prefix.len()] == prefix {
            let prev_ok = i == 0
                || input[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if prev_ok {
                let name_start = i + prefix.len();
                let name_end = input[name_start..]
                    .find(char::is_whitespace)
                    .map_or(input.len(), |rel| name_start + rel);
                let raw_name = &input[name_start..name_end];
                if !raw_name.is_empty() {
                    out.push((i, name_end, raw_name));
                    i = name_end;
                    continue;
                }
            }
        }
        i += input[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

/// Expands one or more Pi-style `/skill:<name>` tokens anywhere in a user message (single-line
/// `/skill:a /skill:b ...` or multi-line `/skill:a\n/skill:b\n...`) into loaded `<skill>` blocks
/// while preserving the remaining user prompt intact.
pub fn expand_skill_commands(
    input: &str,
    skills: &[AgentSkill],
    global_root: &Path,
    workspace_root: Option<&Path>,
) -> Option<(Vec<String>, String)> {
    let tokens = find_skill_command_tokens(input);
    if tokens.is_empty() {
        return None;
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut matched_names = Vec::new();
    let mut blocks = Vec::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();

    for (start, end, raw_name) in tokens {
        let Some(skill) = skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(raw_name))
        else {
            continue;
        };
        remove_ranges.push((start, end));
        let key = skill.name.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let Some(raw) = read_text_capped(&skill.file_path, MAX_SKILL_FILE_BYTES) else {
            continue;
        };
        let (_, body) = parse_skill_frontmatter(&raw);
        let loc = skill_read_location(skill, global_root, workspace_root);
        matched_names.push(skill.name.clone());
        blocks.push(format!(
            "<skill name=\"{}\" location=\"{}\">\n{}\n</skill>",
            escape_xml(&skill.name),
            escape_xml(&loc),
            body.trim()
        ));
    }

    if matched_names.is_empty() {
        return None;
    }

    // Strip matched `/skill:<name>` tokens while keeping all remaining prompt text intact.
    let mut remaining = String::with_capacity(input.len());
    let mut cursor = 0usize;
    for (start, mut end) in remove_ranges {
        if start < cursor {
            continue;
        }
        remaining.push_str(&input[cursor..start]);
        if input[end..].starts_with("\r\n") {
            end += 2;
        } else if input[end..].starts_with('\n') || input[end..].starts_with(' ') {
            end += 1;
        }
        cursor = end;
    }
    remaining.push_str(&input[cursor..]);
    let tail = remaining.trim();

    let mut expanded = blocks.join("\n\n");
    if !tail.is_empty() {
        expanded.push_str("\n\n");
        expanded.push_str(tail);
    }
    Some((matched_names, expanded))
}

/// Expands Pi-style `/skill:<name> [args]` user messages into the loaded skill instructions.
pub fn expand_skill_command(
    input: &str,
    skills: &[AgentSkill],
    global_root: &Path,
    workspace_root: Option<&Path>,
) -> Option<(String, String)> {
    let (names, expanded) = expand_skill_commands(input, skills, global_root, workspace_root)?;
    Some((names.into_iter().next()?, expanded))
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// MCP `mcp.json` configuration loader (compatible with Pi ~/.pi/agent/mcp.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMcpFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, RawMcpServerEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMcpServerEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    timeout: Option<u64>,
}

fn is_valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Expands `${ENV_VAR}` placeholders in `mcp.json` env & header values.
pub fn expand_env_placeholders(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var_name = after[..end].trim();
            if !var_name.is_empty()
                && var_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                if let Ok(val) = std::env::var(var_name) {
                    out.push_str(&val);
                }
            } else {
                out.push_str("${");
                out.push_str(&after[..end]);
                out.push('}');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Expands a leading `~/` to the user's home directory (matching Pi's `mcp.json` contract).
pub fn expand_leading_tilde(raw: &str) -> String {
    if let Some(tail) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
    {
        return PathBuf::from(home)
            .join(tail)
            .to_string_lossy()
            .into_owned();
    }
    raw.to_owned()
}

fn parse_mcp_entry(
    name: &str,
    entry: RawMcpServerEntry,
) -> Result<McpServerConfig, String> {
    if !is_valid_server_name(name) {
        return Err(format!(
            "MCP server '{name}' name must contain only ASCII letters, digits, '_' or '-'"
        ));
    }
    let enabled = entry.enabled.unwrap_or(true);
    let timeout_secs = entry.timeout.unwrap_or(60).clamp(5, 600);
    let description = entry.description.unwrap_or_default().trim().to_owned();

    if let Some(url) = entry.url.map(|u| u.trim().to_owned()).filter(|u| !u.is_empty()) {
        let headers = entry
            .headers
            .into_iter()
            .map(|(k, v)| (k, expand_env_placeholders(&v)))
            .collect();
        return Ok(McpServerConfig {
            name: name.to_owned(),
            transport: McpTransportConfig::Http { url, headers },
            description,
            enabled,
            timeout_secs,
        });
    }

    if let Some(cmd) = entry
        .command
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
    {
        let command = expand_leading_tilde(&cmd);
        let env = entry
            .env
            .into_iter()
            .map(|(k, v)| (k, expand_env_placeholders(&v)))
            .collect();
        let cwd = entry
            .cwd
            .map(|c| expand_leading_tilde(c.trim()))
            .filter(|c| !c.is_empty());
        return Ok(McpServerConfig {
            name: name.to_owned(),
            transport: McpTransportConfig::Stdio {
                command,
                args: entry.args,
                env,
                cwd,
            },
            description,
            enabled,
            timeout_secs,
        });
    }

    Err(format!(
        "MCP server '{name}' must define either 'command' (stdio) or 'url' (http)"
    ))
}

/// Loads `~/.floatsuite/agents/mcp.json` and merges optional trusted `<workspace>/.floatsuite/mcp.json`.
pub fn load_mcp_configs(
    global_mcp_path: &Path,
    workspace_root: Option<&Path>,
    workspace_trusted: bool,
) -> McpConfigLoadResult {
    let mut map: BTreeMap<String, McpServerConfig> = BTreeMap::new();
    let mut warnings = Vec::new();

    if global_mcp_path.is_file() {
        match fs::read_to_string(global_mcp_path) {
            Ok(raw) => match serde_json::from_str::<RawMcpFile>(&raw) {
                Ok(file) => {
                    for (name, entry) in file.mcp_servers {
                        match parse_mcp_entry(&name, entry) {
                            Ok(cfg) => {
                                map.insert(name, cfg);
                            }
                            Err(err) => warnings.push(err),
                        }
                    }
                }
                Err(err) => warnings.push(format!(
                    "failed to parse {}: {err}",
                    global_mcp_path.display()
                )),
            },
            Err(err) => warnings.push(format!(
                "failed to read {}: {err}",
                global_mcp_path.display()
            )),
        }
    }

    if workspace_trusted && let Some(ws) = workspace_root {
        let proj_path = ws.join(".floatsuite").join("mcp.json");
        if proj_path.is_file() {
            match fs::read_to_string(&proj_path) {
                Ok(raw) => match serde_json::from_str::<RawMcpFile>(&raw) {
                    Ok(file) => {
                        for (name, entry) in file.mcp_servers {
                            // Pi-style override-only entry: only toggles `enabled` of an existing global server.
                            let is_override_only = entry
                                .command
                                .as_deref()
                                .is_none_or(|s| s.trim().is_empty())
                                && entry.url.as_deref().is_none_or(|s| s.trim().is_empty());
                            if is_override_only {
                                if let Some(existing) = map.get_mut(&name) {
                                    if let Some(en) = entry.enabled {
                                        existing.enabled = en;
                                    }
                                    if let Some(desc) = entry.description {
                                        existing.description = desc.trim().to_owned();
                                    }
                                    if let Some(t) = entry.timeout {
                                        existing.timeout_secs = t.clamp(5, 600);
                                    }
                                } else {
                                    warnings.push(format!(
                                        "project mcp.json override '{name}' has no matching user server"
                                    ));
                                }
                            } else {
                                match parse_mcp_entry(&name, entry) {
                                    Ok(cfg) => {
                                        map.insert(name, cfg);
                                    }
                                    Err(err) => warnings.push(err),
                                }
                            }
                        }
                    }
                    Err(err) => warnings.push(format!(
                        "failed to parse {}: {err}",
                        proj_path.display()
                    )),
                },
                Err(err) => warnings.push(format!(
                    "failed to read {}: {err}",
                    proj_path.display()
                )),
            }
        }
    }

    McpConfigLoadResult {
        servers: map.into_values().collect(),
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_project_agents_md_in_pi_priority_order_and_deduplicates_global() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let global_agents = tmp.path().join("global/agents/AGENTS.md");
        fs::create_dir_all(global_agents.parent().unwrap()).expect("mkdir");
        fs::write(&global_agents, "GLOBAL").expect("write global");

        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).expect("mkdir .git");
        fs::write(repo.join("AGENTS.md"), "REPO_ROOT_RULE").expect("write repo AGENTS");
        fs::write(repo.join("CLAUDE.md"), "IGNORED_LOWER_PRIORITY").expect("write CLAUDE");

        let sub = repo.join("packages/api");
        fs::create_dir_all(sub.join(".floatsuite")).expect("mkdir sub");
        fs::write(sub.join("AGENTS.override.md"), "SUB_OVERRIDE_RULE").expect("write override");
        fs::write(sub.join("AGENTS.md"), "SUB_BASE_SHADOWED").expect("write base");
        fs::write(sub.join(".floatsuite/AGENTS.md"), "DOT_FLOATSUITE_RULE")
            .expect("write .floatsuite");

        let files = load_project_context_files(&sub, &global_agents);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].content, "REPO_ROOT_RULE");
        assert_eq!(files[1].content, "SUB_OVERRIDE_RULE");
        assert_eq!(files[2].content, "DOT_FLOATSUITE_RULE");

        let formatted = format_project_context_for_prompt(&files);
        assert!(formatted.contains("<project_context>"));
        assert!(formatted.contains("<project_instructions path="));
        assert!(formatted.contains("REPO_ROOT_RULE"));
        assert!(formatted.contains("SUB_OVERRIDE_RULE"));
    }

    #[test]
    fn discovers_skills_parses_frontmatter_and_expands_slash_command() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let global_root = tmp.path().join(".floatsuite");
        let global_skills = global_root.join("agents/skills");
        let ws = tmp.path().join("proj");

        // User skill in directory with SKILL.md (nested child md must NOT be scanned separately)
        let s1 = global_skills.join("vuln-triage");
        fs::create_dir_all(s1.join("sub")).expect("mkdir s1");
        fs::write(
            s1.join("SKILL.md"),
            "---\nname: vuln-triage\ndescription: >\n  Triage HTTP vulnerabilities\n  with structured steps.\n---\n# Triage\nCheck headers first.\n",
        )
        .expect("write s1");
        fs::write(
            s1.join("sub/SKILL.md"),
            "---\nname: nested-ignored\ndescription: should not load\n---\n",
        )
        .expect("write nested");

        // Hidden-from-model skill (`disable-model-invocation: true`)
        fs::write(
            global_skills.join("manual-only.md"),
            "---\nname: manual-only\ndescription: Manual workflow\ndisable-model-invocation: true\n---\nRun manual check.\n",
        )
        .expect("write manual");

        // Project skill in `.agents/skills/`
        let ps = ws.join(".agents/skills/proj-audit");
        fs::create_dir_all(&ps).expect("mkdir ps");
        fs::write(
            ps.join("SKILL.md"),
            "---\ndescription: Project specific audit\n---\nAudit body.\n",
        )
        .expect("write ps");

        // Untrusted workspace only loads global skills
        let untrusted = load_skills(&global_skills, Some(&ws), false);
        assert_eq!(untrusted.skills.len(), 2);
        assert!(untrusted.skills.iter().any(|s| s.name == "vuln-triage"));
        assert!(untrusted.skills.iter().any(|s| s.name == "manual-only"));

        // Trusted workspace loads both global & project skills
        let trusted = load_skills(&global_skills, Some(&ws), true);
        assert_eq!(trusted.skills.len(), 3);
        assert!(trusted.skills.iter().any(|s| s.name == "proj-audit"));

        // Prompt omits `disable-model-invocation: true` skills and formats `~/.floatsuite/agents/skills/...`
        let prompt = format_skills_for_prompt(&trusted.skills, &global_root, Some(&ws));
        assert!(prompt.contains("<available_skills>"));
        assert!(prompt.contains("<name>vuln-triage</name>"));
        assert!(prompt.contains("~/.floatsuite/agents/skills/vuln-triage/SKILL.md"));
        assert!(prompt.contains("<name>proj-audit</name>"));
        assert!(prompt.contains(".agents/skills/proj-audit/SKILL.md"));
        assert!(!prompt.contains("manual-only"));

        // `/skill:manual-only` still works even with `disable-model-invocation: true`
        let (name, expanded) =
            expand_skill_command("/skill:manual-only check /login", &trusted.skills, &global_root, Some(&ws))
                .expect("expand skill");
        assert_eq!(name, "manual-only");
        assert!(expanded.contains("Run manual check."));
        assert!(expanded.contains("check /login"));

        // Multiple `/skill:` tokens on one line or across lines expand ALL matched skills
        let (names, multi_expanded) = expand_skill_commands(
            "/skill:manual-only /skill:proj-audit\n请结合两者分析 /api/v1",
            &trusted.skills,
            &global_root,
            Some(&ws),
        )
        .expect("expand multiple skills");
        assert_eq!(names, vec!["manual-only".to_owned(), "proj-audit".to_owned()]);
        assert!(multi_expanded.contains("Run manual check."));
        assert!(multi_expanded.contains("Audit body."));
        assert!(multi_expanded.contains("请结合两者分析 /api/v1"));
    }

    #[test]
    fn loads_and_merges_pi_style_mcp_json_with_env_expansion_and_project_override() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let global_mcp = tmp.path().join("agents/mcp.json");
        fs::create_dir_all(global_mcp.parent().unwrap()).expect("mkdir");
        fs::write(
            &global_mcp,
            r#"{
  "mcpServers": {
    "demo-stdio": {
      "command": "node",
      "args": ["server.js"],
      "env": { "STATIC": "ok" },
      "description": "Demo stdio server"
    },
    "demo-http": {
      "url": "http://127.0.0.1:9000/mcp",
      "headers": { "X-Test": "1" },
      "timeout": 30
    }
  }
}"#,
        )
        .expect("write global mcp.json");

        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join(".floatsuite")).expect("mkdir ws");
        fs::write(
            ws.join(".floatsuite/mcp.json"),
            r#"{
  "mcpServers": {
    "demo-http": { "enabled": false }
  }
}"#,
        )
        .expect("write project mcp.json");

        let res = load_mcp_configs(&global_mcp, Some(&ws), true);
        assert!(res.warnings.is_empty(), "unexpected warnings: {:?}", res.warnings);
        assert_eq!(res.servers.len(), 2);
        let http = res
            .servers
            .iter()
            .find(|s| s.name == "demo-http")
            .expect("demo-http");
        assert!(!http.enabled, "project override should disable demo-http");
        assert_eq!(http.timeout_secs, 30);
    }
}
