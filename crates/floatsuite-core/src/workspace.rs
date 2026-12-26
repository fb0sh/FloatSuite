//! Folder-based workspace manager, config persistence, tree scanning, and `.http` creation.

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::http_file::{HttpFileDoc, serialize_http_file};

const WORKSPACE_META_DIR: &str = ".floatsuite";
const CONFIG_DIR: &str = "config";
const LEGACY_CONFIG_FILENAME: &str = "config.toml";
const PROXY_CONFIG_FILENAME: &str = "proxy.toml";
const PLUGINS_CONFIG_FILENAME: &str = "plugins.toml";
const WORKBENCH_CONFIG_FILENAME: &str = "workbench.toml";
const AI_CONFIG_FILENAME: &str = "ai.toml";

const DEFAULT_PROXY_META_TOML: &str = r#"
[meta]
title = "代理与 TLS"
subtitle = "保存后自动热重载"
description = "配置本地代理监听地址、启动拦截策略与上游 TLS 证书校验。"
icon = "shield"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["proxy", "ca"]

[layout.groups.proxy]
title = "监听与拦截"
items = ["listen_addr", "intercept_on_start", "strict_upstream_tls"]

[layout.groups.ca]
title = "根证书"
items = ["@slot:proxy.ca_export"]

[layout.fields.listen_addr]
label = "默认监听地址"
description = "代理服务器绑定的本地 IP 与端口，按回车或失焦后保存"
placeholder = "127.0.0.1:8080"
mono = true
locked = true
default = "127.0.0.1:8080"

[layout.fields.intercept_on_start]
label = "启动时自动开启拦截"
description = "打开工作区并启动代理后，立即拦截流经的 HTTP/HTTPS 请求"
locked = true
default = false

[layout.fields.strict_upstream_tls]
label = "严格校验上游 TLS 证书"
description = "开启后拒绝自签名或证书无效的上游 HTTPS 目标站点"
locked = true
default = false
"#;

const DEFAULT_PLUGINS_META_TOML: &str = r#"
[meta]
title = "插件控制"
subtitle = "保存后自动热重载"
description = "启用或禁用已加载的 QuickJS 插件，状态同步至 plugins.toml。"
icon = "plug"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["installed", "disabled_raw"]

[layout.groups.installed]
title = "工作区与全局插件"
items = [
  "@action:plugins.reload|重新加载|outline|refresh",
  "@slot:plugins.list",
]

[layout.groups.disabled_raw]
title = "已禁用插件 ID 列表"
collapsible = true
collapsed = true
items = ["disabled"]

[layout.fields.disabled]
label = "已禁用插件 ID"
description = "下方列出的插件 ID 将被禁用，不会在 Proxy、History 或右键菜单中执行"
placeholder = "输入要禁用的插件 ID..."
locked = true
default = []
"#;

const DEFAULT_WORKBENCH_META_TOML: &str = r#"
[meta]
title = "工作台与快捷键"
subtitle = "保存后自动热重载"
description = "外观主题为即时切换，键位方案同步至 workbench.toml。"
icon = "settings"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["appearance_and_keymap", "shortcuts", "session"]

[layout.groups.appearance_and_keymap]
title = "外观与键位"
items = ["@slot:workbench.appearance", "keymap_preset"]

[layout.groups.shortcuts]
title = "当前键位快捷键速查"
items = ["@slot:workbench.shortcuts"]

[layout.groups.session]
title = "恢复标签页"
collapsible = true
collapsed = true
items = ["open_tabs"]

[layout.fields.keymap_preset]
label = "键位方案"
description = "切换 VS Code 或 IntelliJ IDEA (Winc) 风格快捷键"
widget = "segmented"
options = [
  "VS Code | vscode",
  "IntelliJ IDEA | idea",
]
locked = true
default = "vscode"

[layout.fields.open_tabs]
label = "恢复标签页列表"
description = "打开工作区时自动恢复的标签路径或名称"
placeholder = "输入标签路径或名称..."
locked = true
default = []
"#;

const DEFAULT_AI_META_TOML: &str = r#"
[meta]
title = "AI 助手"
subtitle = "OpenAI 兼容接口 · 保存后自动热重载"
description = "配置 OpenAI 兼容对话接口、模型能力与推理强度，保存后立即生效。"
icon = "message"
locked = true
auto_save = false

[layout]
columns = 1
group_order = ["connection", "generation", "advanced"]

[layout.groups.connection]
title = "服务商与连接"
items = [
  "base_url",
  "api_key",
  "@action:ai.test_connection|测试连接并拉取模型|primary|refresh",
  "@slot:ai.connection_status",
]

[layout.groups.generation]
title = "模型与生成参数"
items = [
  "model",
  "@slot:ai.model_info",
  "reasoning_effort",
  "max_tokens",
]

[layout.groups.advanced]
title = "高级选项（models.dev 元数据目录）"
collapsible = true
collapsed = true
items = ["models_dev_url"]

[layout.fields.base_url]
label = "接口地址 (Base URL)"
description = "请求会发往 {base_url}/chat/completions 与 {base_url}/models"
placeholder = "https://api.openai.com/v1"
presets_label = "快捷预设"
presets = [
  "OpenAI | https://api.openai.com/v1",
  "DeepSeek | https://api.deepseek.com/v1",
  "OpenRouter | https://openrouter.ai/api/v1",
  "Ollama | http://127.0.0.1:11434/v1",
]
mono = true
locked = true
default = "https://api.openai.com/v1"

[layout.fields.api_key]
label = "API Key"
description = "留空自动继承全局 ~/.floatsuite/config/ai.toml；填写后仅覆盖当前工作区"
widget = "password"
placeholder = "sk-..."
locked = true
default = ""

[layout.fields.model]
label = "默认模型"
description = "可从接口返回的模型列表筛选，或直接输入任意模型 ID"
placeholder = "gpt-4.1-mini"
widget = "ai_model"
mono = true
locked = true
default = "gpt-4.1-mini"

[layout.fields.reasoning_effort]
label = "推理强度"
description = "推理模型启用思考深度；不传则由服务端默认决定"
widget = "segmented"
options = [
  "不传 | ",
  "低 | low",
  "中 | medium",
  "高 | high",
]
locked = true
default = ""

[layout.fields.max_tokens]
label = "最大输出 Tokens"
description = "0 表示不传；支持 models.dev 的模型会自动按输出上限填充"
placeholder = "0"
min = 0
locked = true
default = 0

[layout.fields.models_dev_url]
label = "models.dev 目录地址"
description = "用于自动匹配上下文/输出上限与推理档位；留空可关闭 models.dev 查询"
placeholder = "https://models.dev/api.json"
mono = true
locked = true
default = "https://models.dev/api.json"
"#;
const HISTORY_DB_FILENAME: &str = "history.flow";
const LEGACY_HISTORY_DB_FILENAME: &str = "history.db";
const DATA_DB_FILENAME: &str = "data.db";
const STREAM_PROXY_FILENAME: &str = "stream.proxy";
const LEGACY_STREAM_PROXY_CONTENT: &str = "# FloatSuite Proxy Intercept Stream\n";
/// Placeholder in `.floatsuite/stream.proxy` substituted with the live
/// `HTTPS_PROXY`/`HTTP_PROXY` export command when rendered in the idle Proxy view.
pub const STREAM_PROXY_CMD_PLACEHOLDER: &str = "{{HTTPS_PROXY_CMD}}";
/// Placeholder in `.floatsuite/stream.proxy` substituted with the local Root CA path.
pub const STREAM_PROXY_ROOT_CA_PLACEHOLDER: &str = "{{ROOT_CA_PATH}}";
/// Default content of `<root>/.floatsuite/stream.proxy`: human-readable usage notes rendered
/// in the idle Proxy view, with live values substituted for the placeholders.
pub const DEFAULT_STREAM_PROXY_CONTENT: &str = "\
# FloatSuite Proxy Intercept Stream
# 启动代理后，在终端执行以下命令，让 HTTP/HTTPS 流量经过本机代理：
#   {{HTTPS_PROXY_CMD}}
# 抓取 HTTPS 流量前请先信任 Root CA 证书（可在底部状态栏「CA 证书」导出并安装）：
#   Root CA: {{ROOT_CA_PATH}}
";
const REPEATER_DIR: &str = "repeater";
const PLUGINS_DIR: &str = "plugins";
const RECENT_FILENAME: &str = "recent.json";
const MAX_RECENT_WORKSPACES: usize = 20;
const MAX_SLUG_LEN: usize = 64;
const SKIPPED_DIRS: &[&str] = &[".git", ".floatsuite", "target", "node_modules"];

fn default_listen_addr() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_ai_base_url() -> String {
    "https://api.openai.com/v1".to_string()
}

fn default_ai_model() -> String {
    "gpt-4.1-mini".to_string()
}

fn default_models_dev_url() -> String {
    "https://models.dev/api.json".to_string()
}

/// Substitutes the live export command and Root CA path into raw `stream.proxy` content.
pub fn render_stream_proxy_content(raw: &str, proxy_cmd: &str, root_ca: &str) -> String {
    let source = if raw.trim().is_empty() {
        DEFAULT_STREAM_PROXY_CONTENT
    } else {
        raw
    };
    source
        .replace(STREAM_PROXY_CMD_PLACEHOLDER, proxy_cmd)
        .replace(STREAM_PROXY_ROOT_CA_PLACEHOLDER, root_ca)
}

fn default_keymap_preset() -> String {
    "vscode".to_string()
}

/// Proxy settings persisted in `<root>/.floatsuite/config/proxy.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyFileConfig {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    pub intercept_on_start: bool,
    pub strict_upstream_tls: bool,
}

impl Default for ProxyFileConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            intercept_on_start: false,
            strict_upstream_tls: false,
        }
    }
}

/// Plugin settings persisted in `<root>/.floatsuite/config/plugins.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsFileConfig {
    pub disabled: Vec<String>,
}

/// Workbench UI/keymap settings persisted in `<root>/.floatsuite/config/workbench.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkbenchFileConfig {
    #[serde(default = "default_keymap_preset")]
    pub keymap_preset: String,
    pub open_tabs: Vec<String>,
}

impl Default for WorkbenchFileConfig {
    fn default() -> Self {
        Self {
            keymap_preset: default_keymap_preset(),
            open_tabs: Vec::new(),
        }
    }
}

/// AI assistant settings persisted in `<root>/.floatsuite/config/ai.toml`.
///
/// Talks to any OpenAI-compatible Chat Completions endpoint (`POST {base_url}/chat/completions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiFileConfig {
    #[serde(default = "default_ai_base_url")]
    pub base_url: String,
    pub api_key: String,
    #[serde(default = "default_ai_model")]
    pub model: String,
    /// `0` omits `max_tokens` from chat requests (auto-filled from models.dev output limit).
    pub max_tokens: u64,
    /// Empty omits `reasoning_effort` from chat requests (auto-filled from models.dev levels).
    pub reasoning_effort: String,
    /// models.dev catalog endpoint used to auto-fill model metadata / reasoning levels;
    /// set to an empty string to disable.
    #[serde(default = "default_models_dev_url")]
    pub models_dev_url: String,
}

impl Default for AiFileConfig {
    fn default() -> Self {
        Self {
            base_url: default_ai_base_url(),
            api_key: String::new(),
            model: default_ai_model(),
            max_tokens: 0,
            reasoning_effort: String::new(),
            models_dev_url: default_models_dev_url(),
        }
    }
}

/// Unified workspace configuration loaded from `<root>/.floatsuite/config/*.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    pub intercept_on_start: bool,
    pub strict_upstream_tls: bool,
    pub open_tabs: Vec<String>,
    pub disabled_plugins: Vec<String>,
    #[serde(default = "default_keymap_preset")]
    pub keymap_preset: String,
    #[serde(default = "default_ai_base_url")]
    pub ai_base_url: String,
    #[serde(default)]
    pub ai_api_key: String,
    #[serde(default = "default_ai_model")]
    pub ai_model: String,
    #[serde(default)]
    pub ai_max_tokens: u64,
    #[serde(default)]
    pub ai_reasoning_effort: String,
    #[serde(default = "default_models_dev_url")]
    pub ai_models_dev_url: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            intercept_on_start: false,
            strict_upstream_tls: false,
            open_tabs: Vec::new(),
            disabled_plugins: Vec::new(),
            keymap_preset: default_keymap_preset(),
            ai_base_url: default_ai_base_url(),
            ai_api_key: String::new(),
            ai_model: default_ai_model(),
            ai_max_tokens: 0,
            ai_reasoning_effort: String::new(),
            ai_models_dev_url: default_models_dev_url(),
        }
    }
}

impl WorkspaceConfig {
    fn proxy_file(&self) -> ProxyFileConfig {
        ProxyFileConfig {
            listen_addr: self.listen_addr.clone(),
            intercept_on_start: self.intercept_on_start,
            strict_upstream_tls: self.strict_upstream_tls,
        }
    }

    fn plugins_file(&self) -> PluginsFileConfig {
        PluginsFileConfig {
            disabled: self.disabled_plugins.clone(),
        }
    }

    fn workbench_file(&self) -> WorkbenchFileConfig {
        WorkbenchFileConfig {
            keymap_preset: self.keymap_preset.clone(),
            open_tabs: self.open_tabs.clone(),
        }
    }

    fn ai_file(&self) -> AiFileConfig {
        AiFileConfig {
            base_url: self.ai_base_url.clone(),
            api_key: self.ai_api_key.clone(),
            model: self.ai_model.clone(),
            max_tokens: self.ai_max_tokens,
            reasoning_effort: self.ai_reasoning_effort.clone(),
            models_dev_url: self.ai_models_dev_url.clone(),
        }
    }

    fn from_parts(
        proxy: ProxyFileConfig,
        plugins: PluginsFileConfig,
        workbench: WorkbenchFileConfig,
        ai: AiFileConfig,
    ) -> Self {
        Self {
            listen_addr: proxy.listen_addr,
            intercept_on_start: proxy.intercept_on_start,
            strict_upstream_tls: proxy.strict_upstream_tls,
            open_tabs: workbench.open_tabs,
            disabled_plugins: plugins.disabled,
            keymap_preset: workbench.keymap_preset,
            ai_base_url: ai.base_url,
            ai_api_key: ai.api_key,
            ai_model: ai.model,
            ai_max_tokens: ai.max_tokens,
            ai_reasoning_effort: ai.reasoning_effort,
            ai_models_dev_url: ai.models_dev_url,
        }
    }

    /// Merges a global baseline configuration with workspace-level overrides on a per-field basis.
    ///
    /// Any workspace field left empty or equal to its built-in factory default inherits from
    /// `global`, while explicitly customized workspace fields override `global`.
    pub fn merge_with_global(global: &Self, workspace: &Self) -> Self {
        let def = Self::default();
        let pick_str = |ws_val: &str, global_val: &str, default_val: &str| -> String {
            let trimmed = ws_val.trim();
            if trimmed.is_empty() || ws_val == default_val {
                global_val.to_owned()
            } else {
                ws_val.to_owned()
            }
        };
        let mut disabled_plugins = global.disabled_plugins.clone();
        for id in &workspace.disabled_plugins {
            if !disabled_plugins.iter().any(|existing| existing == id) {
                disabled_plugins.push(id.clone());
            }
        }
        Self {
            listen_addr: pick_str(&workspace.listen_addr, &global.listen_addr, &def.listen_addr),
            intercept_on_start: workspace.intercept_on_start || global.intercept_on_start,
            strict_upstream_tls: workspace.strict_upstream_tls || global.strict_upstream_tls,
            open_tabs: workspace.open_tabs.clone(),
            disabled_plugins,
            keymap_preset: pick_str(
                &workspace.keymap_preset,
                &global.keymap_preset,
                &def.keymap_preset,
            ),
            ai_base_url: pick_str(&workspace.ai_base_url, &global.ai_base_url, &def.ai_base_url),
            ai_api_key: if workspace.ai_api_key.trim().is_empty() {
                global.ai_api_key.clone()
            } else {
                workspace.ai_api_key.clone()
            },
            ai_model: pick_str(&workspace.ai_model, &global.ai_model, &def.ai_model),
            ai_max_tokens: if workspace.ai_max_tokens == 0 {
                global.ai_max_tokens
            } else {
                workspace.ai_max_tokens
            },
            ai_reasoning_effort: if workspace.ai_reasoning_effort.trim().is_empty() {
                global.ai_reasoning_effort.clone()
            } else {
                workspace.ai_reasoning_effort.clone()
            },
            ai_models_dev_url: if workspace.ai_models_dev_url == def.ai_models_dev_url {
                global.ai_models_dev_url.clone()
            } else {
                workspace.ai_models_dev_url.clone()
            },
        }
    }
}

/// Global user configuration directory (`~/.floatsuite` in production, isolated temp dir in tests).
///
/// Mirrors the `<workspace>/.floatsuite/` layout (`config/{ai,proxy,workbench,plugins}.toml`,
/// `plugins/`, `data.db`) so global settings and plugins are first-class editable files mounted
/// virtually in the sidebar without creating OS symlinks inside user projects.
#[derive(Debug, Clone)]
pub struct GlobalConfigDir {
    pub root: PathBuf,
    pub config: WorkspaceConfig,
}

impl GlobalConfigDir {
    /// Opens or initializes the global `~/.floatsuite` directory, ensuring `config/*.toml` and
    /// `plugins/` exist with built-in `[meta]` + `[layout]` blocks.
    pub fn open(root: PathBuf) -> Result<Self, WorkspaceError> {
        let cfg_dir = root.join(CONFIG_DIR);
        fs::create_dir_all(&cfg_dir)?;
        fs::create_dir_all(root.join(PLUGINS_DIR))?;

        let proxy_path = cfg_dir.join(PROXY_CONFIG_FILENAME);
        let plugins_path = cfg_dir.join(PLUGINS_CONFIG_FILENAME);
        let workbench_path = cfg_dir.join(WORKBENCH_CONFIG_FILENAME);
        let ai_path = cfg_dir.join(AI_CONFIG_FILENAME);

        let proxy: ProxyFileConfig =
            read_or_create_toml_with_meta(&proxy_path, DEFAULT_PROXY_META_TOML)?;
        let plugins: PluginsFileConfig =
            read_or_create_toml_with_meta(&plugins_path, DEFAULT_PLUGINS_META_TOML)?;
        let workbench: WorkbenchFileConfig =
            read_or_create_toml_with_meta(&workbench_path, DEFAULT_WORKBENCH_META_TOML)?;
        let ai: AiFileConfig = read_or_create_toml_with_meta(&ai_path, DEFAULT_AI_META_TOML)?;
        let config = WorkspaceConfig::from_parts(proxy, plugins, workbench, ai);

        Ok(Self { root, config })
    }

    /// Returns the path to `<global_root>`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path to `<global_root>/config`.
    pub fn config_dir(&self) -> PathBuf {
        self.root.join(CONFIG_DIR)
    }

    /// Returns the path to `<global_root>/plugins`.
    pub fn plugins_dir(&self) -> PathBuf {
        self.root.join(PLUGINS_DIR)
    }

    /// Returns the path to `<global_root>/data.db` (global plugin SQLite store).
    pub fn data_db_path(&self) -> PathBuf {
        self.root.join(DATA_DB_FILENAME)
    }

    /// Returns the path to `<global_root>/config/proxy.toml`.
    pub fn proxy_config_path(&self) -> PathBuf {
        self.config_dir().join(PROXY_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/plugins.toml`.
    pub fn plugins_config_path(&self) -> PathBuf {
        self.config_dir().join(PLUGINS_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/workbench.toml`.
    pub fn workbench_config_path(&self) -> PathBuf {
        self.config_dir().join(WORKBENCH_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/ai.toml`.
    pub fn ai_config_path(&self) -> PathBuf {
        self.config_dir().join(AI_CONFIG_FILENAME)
    }

    /// Returns whether `path` is a protected built-in global item.
    pub fn is_protected_path(&self, path: &Path) -> bool {
        path == self.root
            || path == self.config_dir()
            || path == self.plugins_dir()
            || path == self.data_db_path()
            || path == self.proxy_config_path()
            || path == self.plugins_config_path()
            || path == self.workbench_config_path()
            || path == self.ai_config_path()
    }

    /// Returns all protected paths inside this global directory.
    pub fn protected_paths(&self) -> Vec<PathBuf> {
        vec![
            self.root.clone(),
            self.config_dir(),
            self.plugins_dir(),
            self.data_db_path(),
            self.proxy_config_path(),
            self.plugins_config_path(),
            self.workbench_config_path(),
            self.ai_config_path(),
        ]
    }

    /// Reloads all modular config files under `<global_root>/config/*.toml` without mutating
    /// `self.config` if any file fails to parse.
    pub fn load_config(&mut self) -> Result<WorkspaceConfig, WorkspaceError> {
        let proxy: ProxyFileConfig = read_or_default_toml(&self.proxy_config_path())?;
        let plugins: PluginsFileConfig = read_or_default_toml(&self.plugins_config_path())?;
        let workbench: WorkbenchFileConfig = read_or_default_toml(&self.workbench_config_path())?;
        let ai: AiFileConfig = read_or_default_toml(&self.ai_config_path())?;
        let next = WorkspaceConfig::from_parts(proxy, plugins, workbench, ai);
        self.config = next.clone();
        Ok(next)
    }

    /// Computes a lightweight metadata fingerprint over global `config/*.toml` files.
    pub fn config_mtime_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for path in [
            self.proxy_config_path(),
            self.plugins_config_path(),
            self.workbench_config_path(),
            self.ai_config_path(),
        ] {
            path.hash(&mut hasher);
            if let Ok(meta) = fs::metadata(&path) {
                meta.len().hash(&mut hasher);
                if let Ok(modified) = meta.modified()
                    && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
                {
                    dur.as_secs().hash(&mut hasher);
                    dur.subsec_nanos().hash(&mut hasher);
                }
            }
        }
        hasher.finish()
    }

    /// Persists `<global_root>/config/proxy.toml` atomically (preserving custom `[meta]`/`[layout]`).
    pub fn save_proxy_config(&self) -> Result<(), WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.proxy_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.proxy_file(),
            DEFAULT_PROXY_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists `<global_root>/config/plugins.toml` atomically.
    pub fn save_plugins_config(&self) -> Result<(), WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.plugins_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.plugins_file(),
            DEFAULT_PLUGINS_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists `<global_root>/config/workbench.toml` atomically.
    pub fn save_workbench_config(&self) -> Result<(), WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.workbench_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.workbench_file(),
            DEFAULT_WORKBENCH_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists `<global_root>/config/ai.toml` atomically.
    pub fn save_ai_config(&self) -> Result<(), WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.ai_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.ai_file(),
            DEFAULT_AI_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Resets `<global_root>/config/proxy.toml` on disk to its factory defaults.
    pub fn reset_proxy_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.proxy_config_path();
        let serialized =
            serialize_toml_with_meta(&ProxyFileConfig::default(), DEFAULT_PROXY_META_TOML, None)?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<global_root>/config/plugins.toml` on disk to its factory defaults.
    pub fn reset_plugins_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.plugins_config_path();
        let serialized = serialize_toml_with_meta(
            &PluginsFileConfig::default(),
            DEFAULT_PLUGINS_META_TOML,
            None,
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<global_root>/config/workbench.toml` on disk to its factory defaults.
    pub fn reset_workbench_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.workbench_config_path();
        let serialized = serialize_toml_with_meta(
            &WorkbenchFileConfig::default(),
            DEFAULT_WORKBENCH_META_TOML,
            None,
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<global_root>/config/ai.toml` on disk to its factory defaults.
    pub fn reset_ai_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.ai_config_path();
        let serialized =
            serialize_toml_with_meta(&AiFileConfig::default(), DEFAULT_AI_META_TOML, None)?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Recursively scans `<global_root>` as a single virtual mount node (`~/.floatsuite`) for
    /// the top sidebar section, hiding transient SQLite WAL/SHM/journal and temp files.
    pub fn scan_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        if !self.root.is_dir() {
            return Ok(Vec::new());
        }
        let children = scan_floatsuite_dir_recursive(&self.root)?;
        Ok(vec![FileTreeNode {
            name: "~/.floatsuite".to_owned(),
            path: self.root.clone(),
            is_dir: true,
            is_http_file: false,
            children,
        }])
    }

    fn ensure_within_global(&self, path: &Path) -> Result<(), WorkspaceError> {
        if !path.starts_with(&self.root) {
            return Err(WorkspaceError::OutsideWorkspace(path.to_path_buf()));
        }
        Ok(())
    }

    fn ensure_mutable_entry(&self, path: &Path) -> Result<(), WorkspaceError> {
        self.ensure_within_global(path)?;
        if self.is_protected_path(path) {
            return Err(WorkspaceError::ProtectedPath(path.to_path_buf()));
        }
        Ok(())
    }

    /// Creates a new file inside `parent_dir` (must be within `<global_root>`).
    pub fn create_file_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let name = validate_entry_name(name)?;
        self.ensure_within_global(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let dest = parent_dir.join(name);
        let initial: &[u8] = if dest
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"))
        {
            b"# @target https://example.com:443\n# @auto-content-length true\nGET / HTTP/1.1\nHost: example.com\n\n"
        } else {
            b""
        };
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut f) => {
                if !initial.is_empty() {
                    f.write_all(initial)?;
                }
                Ok(dest)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(WorkspaceError::AlreadyExists(dest))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Creates a new subdirectory inside `parent_dir` (must be within `<global_root>`).
    pub fn create_dir_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let name = validate_entry_name(name)?;
        self.ensure_within_global(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let dest = parent_dir.join(name);
        match fs::create_dir(&dest) {
            Ok(()) => Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(WorkspaceError::AlreadyExists(dest))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Renames a mutable file or directory within `<global_root>`.
    pub fn rename_entry(&self, src: &Path, new_name: &str) -> Result<PathBuf, WorkspaceError> {
        let new_name = validate_entry_name(new_name)?;
        self.ensure_mutable_entry(src)?;
        let parent = src
            .parent()
            .ok_or_else(|| WorkspaceError::OutsideWorkspace(src.to_path_buf()))?;
        let dest = parent.join(new_name);
        if dest == src {
            return Ok(dest);
        }
        if dest.exists() {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Moves a mutable file or directory within `<global_root>`.
    pub fn move_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_mutable_entry(src)?;
        self.ensure_within_global(dest_dir)?;
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        if src.is_dir() && (dest_dir == src || dest_dir.starts_with(src)) {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let file_name = src
            .file_name()
            .ok_or_else(|| WorkspaceError::InvalidName(src.display().to_string()))?;
        let dest = dest_dir.join(file_name);
        if dest == src {
            return Ok(dest);
        }
        if dest.exists() {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Copies a file or directory within `<global_root>`.
    pub fn copy_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_within_global(src)?;
        self.ensure_within_global(dest_dir)?;
        if src == self.root || src == self.data_db_path() {
            return Err(WorkspaceError::ProtectedPath(src.to_path_buf()));
        }
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        if src.is_dir() && (dest_dir == src || dest_dir.starts_with(src)) {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let dest = unique_copy_destination(src, dest_dir)?;
        copy_recursive(src, &dest)?;
        Ok(dest)
    }

    /// Deletes a mutable file or directory inside `<global_root>`.
    pub fn delete_entry(&self, target: &Path) -> Result<(), WorkspaceError> {
        self.ensure_mutable_entry(target)?;
        if target.is_dir() {
            fs::remove_dir_all(target)?;
        } else if target.exists() {
            fs::remove_file(target)?;
        }
        Ok(())
    }
}

/// Entry in the workspace file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_http_file: bool,
    pub children: Vec<FileTreeNode>,
}

/// Open folder workspace handle.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub name: String,
    pub config: WorkspaceConfig,
}

/// Recent workspace history stored in `<config_dir>/recent.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentWorkspaces {
    pub paths: Vec<PathBuf>,
}

/// Errors produced by workspace filesystem and config operations.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("workspace path is not a directory: {0}")]
    NotADirectory(PathBuf),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid entry name: {0}")]
    InvalidName(String),
    #[error("path is outside workspace: {0}")]
    OutsideWorkspace(PathBuf),
    #[error("cannot modify protected FloatSuite item: {0}")]
    ProtectedPath(PathBuf),
    #[error("target already exists: {0}")]
    AlreadyExists(PathBuf),
    #[error("cannot move or copy a directory into itself: {0}")]
    InvalidMoveTarget(PathBuf),
}

impl Workspace {
    /// Opens an existing folder as a FloatSuite workspace, creating `.floatsuite/config/*.toml`,
    /// `.floatsuite/plugins/`, and `.floatsuite/repeater/` if they do not yet exist.
    ///
    /// Automatically migrates legacy `.floatsuite/config.toml` and `.floatsuite/history.db`.
    pub fn open(root: PathBuf) -> Result<Self, WorkspaceError> {
        if !root.is_dir() {
            return Err(WorkspaceError::NotADirectory(root));
        }

        let meta_dir = root.join(WORKSPACE_META_DIR);
        let cfg_dir = meta_dir.join(CONFIG_DIR);
        fs::create_dir_all(&cfg_dir)?;
        fs::create_dir_all(meta_dir.join(REPEATER_DIR))?;
        fs::create_dir_all(meta_dir.join(PLUGINS_DIR))?;
        migrate_legacy_history_db(&meta_dir)?;
        migrate_legacy_config_toml(&meta_dir, &cfg_dir)?;

        let proxy_path = cfg_dir.join(PROXY_CONFIG_FILENAME);
        let plugins_path = cfg_dir.join(PLUGINS_CONFIG_FILENAME);
        let workbench_path = cfg_dir.join(WORKBENCH_CONFIG_FILENAME);
        let ai_path = cfg_dir.join(AI_CONFIG_FILENAME);

        let proxy: ProxyFileConfig =
            read_or_create_toml_with_meta(&proxy_path, DEFAULT_PROXY_META_TOML)?;
        let plugins: PluginsFileConfig =
            read_or_create_toml_with_meta(&plugins_path, DEFAULT_PLUGINS_META_TOML)?;
        let workbench: WorkbenchFileConfig =
            read_or_create_toml_with_meta(&workbench_path, DEFAULT_WORKBENCH_META_TOML)?;
        let ai: AiFileConfig = read_or_create_toml_with_meta(&ai_path, DEFAULT_AI_META_TOML)?;
        let config = WorkspaceConfig::from_parts(proxy, plugins, workbench, ai);

        let stream_proxy_path = meta_dir.join(STREAM_PROXY_FILENAME);
        if !stream_proxy_path.exists() {
            let _ = atomic_write(&stream_proxy_path, DEFAULT_STREAM_PROXY_CONTENT.as_bytes());
        } else if let Ok(existing) = fs::read_to_string(&stream_proxy_path)
            && (existing.trim().is_empty() || existing == LEGACY_STREAM_PROXY_CONTENT)
        {
            // Upgrade the old placeholder comment to the renderable usage template.
            let _ = atomic_write(&stream_proxy_path, DEFAULT_STREAM_PROXY_CONTENT.as_bytes());
        }

        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| root.display().to_string());

        Ok(Self { root, name, config })
    }

    /// Returns the path to `<root>/.floatsuite`.
    pub fn floatsuite_dir(&self) -> PathBuf {
        self.root.join(WORKSPACE_META_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/config`.
    pub fn config_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(CONFIG_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/config/proxy.toml`.
    pub fn proxy_config_path(&self) -> PathBuf {
        self.config_dir().join(PROXY_CONFIG_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/config/plugins.toml`.
    pub fn plugins_config_path(&self) -> PathBuf {
        self.config_dir().join(PLUGINS_CONFIG_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/config/workbench.toml`.
    pub fn workbench_config_path(&self) -> PathBuf {
        self.config_dir().join(WORKBENCH_CONFIG_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/config/ai.toml`.
    pub fn ai_config_path(&self) -> PathBuf {
        self.config_dir().join(AI_CONFIG_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/repeater`.
    pub fn repeater_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(REPEATER_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/plugins`.
    pub fn plugins_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(PLUGINS_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/history.flow`.
    pub fn history_db_path(&self) -> PathBuf {
        self.floatsuite_dir().join(HISTORY_DB_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/data.db` (workspace plugin SQLite store).
    pub fn data_db_path(&self) -> PathBuf {
        self.floatsuite_dir().join(DATA_DB_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/stream.proxy`.
    pub fn stream_proxy_path(&self) -> PathBuf {
        self.floatsuite_dir().join(STREAM_PROXY_FILENAME)
    }

    /// Returns the raw text of `<root>/.floatsuite/stream.proxy`, falling back to the default
    /// usage template when the file is missing, unreadable, or blank.
    pub fn read_stream_proxy_content(&self) -> String {
        match fs::read_to_string(self.stream_proxy_path()) {
            Ok(content) if !content.trim().is_empty() => content,
            _ => DEFAULT_STREAM_PROXY_CONTENT.to_owned(),
        }
    }

    /// Reloads all modular config files under `<root>/.floatsuite/config/*.toml` without mutating
    /// `self.config` if any file fails to parse.
    pub fn load_config(&mut self) -> Result<WorkspaceConfig, WorkspaceError> {
        let proxy: ProxyFileConfig = read_or_default_toml(&self.proxy_config_path())?;
        let plugins: PluginsFileConfig = read_or_default_toml(&self.plugins_config_path())?;
        let workbench: WorkbenchFileConfig = read_or_default_toml(&self.workbench_config_path())?;
        let ai: AiFileConfig = read_or_default_toml(&self.ai_config_path())?;
        let next = WorkspaceConfig::from_parts(proxy, plugins, workbench, ai);
        self.config = next.clone();
        Ok(next)
    }

    /// Computes a lightweight metadata fingerprint over the config files for external hot-reload.
    pub fn config_mtime_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for path in [
            self.proxy_config_path(),
            self.plugins_config_path(),
            self.workbench_config_path(),
            self.ai_config_path(),
        ] {
            path.hash(&mut hasher);
            if let Ok(meta) = fs::metadata(&path) {
                meta.len().hash(&mut hasher);
                if let Ok(modified) = meta.modified()
                    && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
                {
                    dur.as_secs().hash(&mut hasher);
                    dur.subsec_nanos().hash(&mut hasher);
                }
            }
        }
        hasher.finish()
    }

    /// Persists only `<root>/.floatsuite/config/proxy.toml` atomically (preserving custom `[_meta]`).
    pub fn save_proxy_config(&self) -> Result<(), WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.proxy_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.proxy_file(),
            DEFAULT_PROXY_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists only `<root>/.floatsuite/config/plugins.toml` atomically (preserving custom `[_meta]`).
    pub fn save_plugins_config(&self) -> Result<(), WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.plugins_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.plugins_file(),
            DEFAULT_PLUGINS_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists only `<root>/.floatsuite/config/workbench.toml` atomically (preserving custom `[_meta]`).
    pub fn save_workbench_config(&self) -> Result<(), WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.workbench_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.workbench_file(),
            DEFAULT_WORKBENCH_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists only `<root>/.floatsuite/config/ai.toml` atomically (preserving custom `[_meta]`).
    pub fn save_ai_config(&self) -> Result<(), WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.ai_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.ai_file(),
            DEFAULT_AI_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Resets `<root>/.floatsuite/config/proxy.toml` on disk to its default values and `[_meta]`.
    pub fn reset_proxy_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.proxy_config_path();
        let serialized =
            serialize_toml_with_meta(&ProxyFileConfig::default(), DEFAULT_PROXY_META_TOML, None)?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<root>/.floatsuite/config/plugins.toml` on disk to its default values and `[_meta]`.
    pub fn reset_plugins_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.plugins_config_path();
        let serialized = serialize_toml_with_meta(
            &PluginsFileConfig::default(),
            DEFAULT_PLUGINS_META_TOML,
            None,
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<root>/.floatsuite/config/workbench.toml` on disk to its default values and `[_meta]`.
    pub fn reset_workbench_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.workbench_config_path();
        let serialized = serialize_toml_with_meta(
            &WorkbenchFileConfig::default(),
            DEFAULT_WORKBENCH_META_TOML,
            None,
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<root>/.floatsuite/config/ai.toml` on disk to its default values and `[_meta]`.
    pub fn reset_ai_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.ai_config_path();
        let serialized =
            serialize_toml_with_meta(&AiFileConfig::default(), DEFAULT_AI_META_TOML, None)?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Persists all modular config files under `<root>/.floatsuite/config/` atomically.
    pub fn save_config(&self) -> Result<(), WorkspaceError> {
        self.save_proxy_config()?;
        self.save_plugins_config()?;
        self.save_workbench_config()?;
        self.save_ai_config()?;
        Ok(())
    }

    /// Writes a `.plugin/` directory bundle (`<stem>.plugin/index.js`) into
    /// `<root>/.floatsuite/plugins/`, normalizing any `.js`/`.plugin`/bare input name to
    /// `<stem>.plugin/index.js` and avoiding overwrites (`name-2.plugin/index.js`, ...).
    pub fn write_workspace_plugin(
        &self,
        file_name: &str,
        source: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let raw = Path::new(file_name.trim())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("ai-plugin.plugin");
        let stem_raw = raw
            .strip_suffix(".plugin")
            .or_else(|| raw.strip_suffix(".PLUGIN"))
            .or_else(|| raw.strip_suffix(".js"))
            .or_else(|| raw.strip_suffix(".JS"))
            .unwrap_or(raw);
        let stem: String = stem_raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '-'
                }
            })
            .take(MAX_SLUG_LEN)
            .collect();
        let stem = stem.trim_matches('-');
        let stem = if stem.is_empty() { "ai-plugin" } else { stem };
        let dir = self.plugins_dir();
        fs::create_dir_all(&dir)?;
        let mut dest = dir.join(format!("{stem}.plugin"));
        if dest.exists() {
            for idx in 2u32..=1000 {
                let candidate = dir.join(format!("{stem}-{idx}.plugin"));
                if !candidate.exists() {
                    dest = candidate;
                    break;
                }
            }
        }
        fs::create_dir_all(&dest)?;
        let entry = dest.join("index.js");
        fs::write(&entry, source.as_bytes())?;
        Ok(entry)
    }

    /// Recursively scans `<root>/.floatsuite` as a single root node for the top sidebar section,
    /// hiding transient SQLite WAL/SHM/journal and atomic-write temp files.
    pub fn scan_floatsuite_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        let meta_dir = self.floatsuite_dir();
        if !meta_dir.is_dir() {
            return Ok(Vec::new());
        }
        let children = scan_floatsuite_dir_recursive(&meta_dir)?;
        Ok(vec![FileTreeNode {
            name: WORKSPACE_META_DIR.to_string(),
            path: meta_dir,
            is_dir: true,
            is_http_file: false,
            children,
        }])
    }

    /// Recursively scans the workspace directory tree, excluding build/VCS/internal folders.
    pub fn scan_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        scan_dir_recursive(&self.root)
    }

    /// Writes `doc` to a unique sequential `.http` file under `<root>/.floatsuite/repeater/`.
    pub fn create_repeater_file(
        &self,
        suggested_slug: &str,
        doc: &HttpFileDoc,
    ) -> Result<PathBuf, WorkspaceError> {
        let repeater_dir = self.repeater_dir();
        fs::create_dir_all(&repeater_dir)?;

        let slug = sanitize_slug(suggested_slug);
        let serialized = serialize_http_file(doc);

        let mut seq = 1u32;
        loop {
            let candidate = repeater_dir.join(format!("{seq:03}-{slug}.http"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut file) => {
                    if let Err(err) = file.write_all(serialized.as_bytes()) {
                        drop(file);
                        let _ = fs::remove_file(&candidate);
                        return Err(err.into());
                    }
                    return Ok(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    seq = seq.checked_add(1).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "repeater filename sequence exhausted",
                        )
                    })?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Creates a new file inside `parent_dir` (must be within the workspace).
    /// If `name` ends with `.http`, initializes it with a minimal valid HTTP template.
    pub fn create_file_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let name = validate_entry_name(name)?;
        self.ensure_within_workspace(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let dest = parent_dir.join(name);
        let initial: &[u8] = if dest
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"))
        {
            b"# @target https://example.com:443\n# @auto-content-length true\nGET / HTTP/1.1\nHost: example.com\n\n"
        } else {
            b""
        };
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut f) => {
                if !initial.is_empty() {
                    f.write_all(initial)?;
                }
                Ok(dest)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(WorkspaceError::AlreadyExists(dest))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Creates a new subdirectory inside `parent_dir` (must be within the workspace).
    pub fn create_dir_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let name = validate_entry_name(name)?;
        self.ensure_within_workspace(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let dest = parent_dir.join(name);
        match fs::create_dir(&dest) {
            Ok(()) => Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(WorkspaceError::AlreadyExists(dest))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Renames a file or directory within its current parent directory.
    pub fn rename_entry(&self, src: &Path, new_name: &str) -> Result<PathBuf, WorkspaceError> {
        let new_name = validate_entry_name(new_name)?;
        self.ensure_mutable_entry(src)?;
        let parent = src
            .parent()
            .ok_or_else(|| WorkspaceError::OutsideWorkspace(src.to_path_buf()))?;
        let dest = parent.join(new_name);
        if dest == src {
            return Ok(dest);
        }
        if dest.exists() {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Moves a file or directory into `dest_dir`.
    pub fn move_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_mutable_entry(src)?;
        self.ensure_within_workspace(dest_dir)?;
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        if src.is_dir() && (dest_dir == src || dest_dir.starts_with(src)) {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let file_name = src
            .file_name()
            .ok_or_else(|| WorkspaceError::InvalidName(src.display().to_string()))?;
        let dest = dest_dir.join(file_name);
        if dest == src {
            return Ok(dest);
        }
        if dest.exists() {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Copies a file or directory recursively into `dest_dir`, deduplicating names on collision.
    pub fn copy_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_within_workspace(src)?;
        self.ensure_within_workspace(dest_dir)?;
        if src == self.root
            || src == self.floatsuite_dir()
            || src == self.history_db_path()
            || src == self.data_db_path()
            || src == self.stream_proxy_path()
        {
            return Err(WorkspaceError::ProtectedPath(src.to_path_buf()));
        }
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        if src.is_dir() && (dest_dir == src || dest_dir.starts_with(src)) {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let dest = unique_copy_destination(src, dest_dir)?;
        copy_recursive(src, &dest)?;
        Ok(dest)
    }

    /// Deletes a file or directory inside the workspace (protecting root, `.floatsuite`, and `history.flow`).
    pub fn delete_entry(&self, target: &Path) -> Result<(), WorkspaceError> {
        self.ensure_mutable_entry(target)?;
        if target.is_dir() {
            fs::remove_dir_all(target)?;
        } else if target.exists() {
            fs::remove_file(target)?;
        }
        Ok(())
    }

    /// Safely writes plugin output bytes to a workspace-relative path.
    ///
    /// Rejects absolute paths, `..` traversal, any `.floatsuite/` path, and symlink escapes outside
    /// the canonical workspace root. When `overwrite` is `false`, colliding filenames are
    /// auto-deduplicated (`name-2.ext`, `name-3.ext`, ...).
    pub fn save_plugin_file(
        &self,
        relative_path: &str,
        bytes: &[u8],
        overwrite: bool,
    ) -> Result<PathBuf, WorkspaceError> {
        let trimmed = relative_path.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(WorkspaceError::InvalidName(relative_path.to_string()));
        }
        let normalized_str = trimmed.replace('\\', "/");
        let rel = Path::new(&normalized_str);
        if rel.is_absolute() {
            return Err(WorkspaceError::OutsideWorkspace(rel.to_path_buf()));
        }

        let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(seg) => {
                    if seg.to_string_lossy().eq_ignore_ascii_case(WORKSPACE_META_DIR) {
                        return Err(WorkspaceError::ProtectedPath(self.root.join(rel)));
                    }
                    parts.push(seg);
                }
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {
                    return Err(WorkspaceError::OutsideWorkspace(rel.to_path_buf()));
                }
            }
        }
        if parts.is_empty() {
            return Err(WorkspaceError::InvalidName(relative_path.to_string()));
        }

        let canon_root = fs::canonicalize(&self.root)?;
        let canon_meta = fs::canonicalize(self.floatsuite_dir())
            .unwrap_or_else(|_| canon_root.join(WORKSPACE_META_DIR));
        let mut cur = self.root.clone();
        for seg in &parts[..parts.len() - 1] {
            cur.push(seg);
            if cur.exists() || fs::symlink_metadata(&cur).is_ok() {
                let canon_cur = fs::canonicalize(&cur)?;
                if !canon_cur.starts_with(&canon_root) {
                    return Err(WorkspaceError::OutsideWorkspace(cur));
                }
                if canon_cur.starts_with(&canon_meta) {
                    return Err(WorkspaceError::ProtectedPath(cur));
                }
            }
        }

        fs::create_dir_all(&cur)?;
        let canon_parent = fs::canonicalize(&cur)?;
        if !canon_parent.starts_with(&canon_root) {
            return Err(WorkspaceError::OutsideWorkspace(cur));
        }
        if canon_parent.starts_with(&canon_meta) {
            return Err(WorkspaceError::ProtectedPath(cur));
        }

        let file_name = parts[parts.len() - 1];
        if canon_parent.join(file_name) == canon_meta {
            return Err(WorkspaceError::ProtectedPath(cur.join(file_name)));
        }
        let initial = cur.join(file_name);
        if fs::symlink_metadata(&initial)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(WorkspaceError::OutsideWorkspace(initial));
        }

        let dest = if !overwrite && initial.exists() {
            unique_dash_destination(&cur, file_name)?
        } else {
            initial
        };

        atomic_write(&dest, bytes)?;
        Ok(dest)
    }

    /// Returns whether `path` is a protected workspace metadata item (`.floatsuite`, built-in
    /// metadata directories `config`/`plugins`/`repeater`, built-in `.floatsuite/config/*.toml`
    /// files, `history.flow`, `data.db`, or `stream.proxy`).
    pub fn is_protected_path(&self, path: &Path) -> bool {
        path == self.root
            || path == self.floatsuite_dir()
            || path == self.config_dir()
            || path == self.plugins_dir()
            || path == self.repeater_dir()
            || path == self.proxy_config_path()
            || path == self.plugins_config_path()
            || path == self.workbench_config_path()
            || path == self.ai_config_path()
            || path == self.history_db_path()
            || path == self.data_db_path()
            || path == self.stream_proxy_path()
    }

    fn ensure_within_workspace(&self, path: &Path) -> Result<(), WorkspaceError> {
        if !path.starts_with(&self.root) {
            return Err(WorkspaceError::OutsideWorkspace(path.to_path_buf()));
        }
        Ok(())
    }

    fn ensure_mutable_entry(&self, path: &Path) -> Result<(), WorkspaceError> {
        self.ensure_within_workspace(path)?;
        if self.is_protected_path(path) {
            return Err(WorkspaceError::ProtectedPath(path.to_path_buf()));
        }
        Ok(())
    }
}

fn serialize_toml_with_meta<T: Serialize>(
    value: &T,
    default_meta_toml: &str,
    existing_path: Option<&Path>,
) -> Result<String, WorkspaceError> {
    let mut table = toml::Table::try_from(value)?;
    let mut existing_doc = existing_path
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| toml::from_str::<toml::Table>(&raw).ok());
    let mut default_doc = toml::from_str::<toml::Table>(default_meta_toml).ok();

    for key in ["meta", "layout"] {
        let existing_section = existing_doc
            .as_mut()
            .and_then(|doc| doc.remove(key))
            .filter(|v| matches!(v, toml::Value::Table(_)));
        if let Some(sec_val) = existing_section {
            table.insert(key.to_owned(), sec_val);
        } else if let Some(sec_val) = default_doc.as_mut().and_then(|doc| doc.remove(key)) {
            table.insert(key.to_owned(), sec_val);
        }
    }
    Ok(toml::to_string_pretty(&table)?)
}

fn read_or_create_toml_with_meta<T>(
    path: &Path,
    default_meta_toml: &str,
) -> Result<T, WorkspaceError>
where
    T: Default + Serialize + for<'de> Deserialize<'de>,
{
    if path.is_file() {
        let content = fs::read_to_string(path)?;
        let parsed: T = toml::from_str(&content)?;
        // Backfill built-in `[meta]` + `[layout]` (and cleanly upgrade legacy `[_meta]` files)
        // without altering any existing user keys or values.
        if let Ok(mut raw_tbl) = toml::from_str::<toml::Table>(&content) {
            let has_legacy = raw_tbl.remove("_meta").is_some();
            let has_meta = matches!(raw_tbl.get("meta"), Some(toml::Value::Table(_)));
            let has_layout = matches!(raw_tbl.get("layout"), Some(toml::Value::Table(_)));
            // Also upgrade earlier pre-groups built-in config files once (detected by the exact
            // old built-in titles without `layout.groups`).
            let is_pre_groups_builtin = !raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .is_some_and(|l| l.contains_key("groups"))
                && raw_tbl
                    .get("meta")
                    .and_then(toml::Value::as_table)
                    .and_then(|m| m.get("title"))
                    .and_then(toml::Value::as_str)
                    .is_some_and(|t| {
                        matches!(
                            t,
                            "代理与 TLS 配置" | "AI 助手配置" | "插件启用控制" | "工作台与快捷键"
                        )
                    });
            if (has_legacy || !has_meta || !has_layout || is_pre_groups_builtin)
                && let Ok(mut default_doc) = toml::from_str::<toml::Table>(default_meta_toml)
            {
                if (!has_meta || is_pre_groups_builtin)
                    && let Some(v) = default_doc.remove("meta")
                {
                    raw_tbl.insert("meta".to_owned(), v);
                }
                if (!has_layout || is_pre_groups_builtin)
                    && let Some(v) = default_doc.remove("layout")
                {
                    raw_tbl.insert("layout".to_owned(), v);
                }
                if let Ok(updated) = toml::to_string_pretty(&raw_tbl) {
                    let _ = atomic_write(path, updated.as_bytes());
                }
            }
        }
        Ok(parsed)
    } else {
        let default_val = T::default();
        let serialized = serialize_toml_with_meta(&default_val, default_meta_toml, None)?;
        atomic_write(path, serialized.as_bytes())?;
        Ok(default_val)
    }
}

fn read_or_default_toml<T>(path: &Path) -> Result<T, WorkspaceError>
where
    T: Default + for<'de> Deserialize<'de>,
{
    if path.is_file() {
        let content = fs::read_to_string(path)?;
        Ok(toml::from_str(&content)?)
    } else {
        Ok(T::default())
    }
}

fn migrate_legacy_config_toml(meta_dir: &Path, cfg_dir: &Path) -> Result<(), WorkspaceError> {
    let legacy = meta_dir.join(LEGACY_CONFIG_FILENAME);
    let proxy_path = cfg_dir.join(PROXY_CONFIG_FILENAME);
    if !legacy.is_file() || proxy_path.exists() {
        return Ok(());
    }
    let content = fs::read_to_string(&legacy)?;
    let parsed: WorkspaceConfig = toml::from_str(&content)?;
    atomic_write(
        &proxy_path,
        toml::to_string_pretty(&parsed.proxy_file())?.as_bytes(),
    )?;
    let plugins_path = cfg_dir.join(PLUGINS_CONFIG_FILENAME);
    if !plugins_path.exists() {
        atomic_write(
            &plugins_path,
            toml::to_string_pretty(&parsed.plugins_file())?.as_bytes(),
        )?;
    }
    let workbench_path = cfg_dir.join(WORKBENCH_CONFIG_FILENAME);
    if !workbench_path.exists() {
        atomic_write(
            &workbench_path,
            toml::to_string_pretty(&parsed.workbench_file())?.as_bytes(),
        )?;
    }
    let _ = fs::remove_file(&legacy);
    Ok(())
}

fn migrate_legacy_history_db(meta_dir: &Path) -> Result<(), std::io::Error> {
    let legacy = meta_dir.join(LEGACY_HISTORY_DB_FILENAME);
    let current = meta_dir.join(HISTORY_DB_FILENAME);
    if !legacy.is_file() || current.exists() {
        return Ok(());
    }
    fs::rename(&legacy, &current)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let legacy_sidecar = meta_dir.join(format!("{LEGACY_HISTORY_DB_FILENAME}{suffix}"));
        let current_sidecar = meta_dir.join(format!("{HISTORY_DB_FILENAME}{suffix}"));
        if legacy_sidecar.is_file() && !current_sidecar.exists() {
            let _ = fs::rename(&legacy_sidecar, &current_sidecar);
        }
    }
    Ok(())
}

fn unique_dash_destination(
    dest_dir: &Path,
    file_name: &std::ffi::OsStr,
) -> Result<PathBuf, WorkspaceError> {
    let name = file_name
        .to_str()
        .ok_or_else(|| WorkspaceError::InvalidName(file_name.to_string_lossy().into_owned()))?;
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    for idx in 2u32..=10_000 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}-{idx}.{e}"),
            None => format!("{stem}-{idx}"),
        };
        let candidate = dest_dir.join(candidate_name);
        if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(WorkspaceError::AlreadyExists(dest_dir.join(file_name)))
}

fn validate_entry_name(raw: &str) -> Result<&str, WorkspaceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(WorkspaceError::InvalidName(raw.to_string()));
    }
    Ok(trimmed)
}

fn unique_copy_destination(src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| WorkspaceError::InvalidName(src.display().to_string()))?;
    let initial = dest_dir.join(name);
    if !initial.exists() {
        return Ok(initial);
    }

    let (stem, ext) = if src.is_dir() {
        (name.to_string(), None)
    } else {
        match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), Some(e.to_string())),
            _ => (name.to_string(), None),
        }
    };

    for idx in 1u32..=10_000 {
        let suffix = if idx == 1 {
            " copy".to_string()
        } else {
            format!(" copy {idx}")
        };
        let candidate_name = match &ext {
            Some(e) => format!("{stem}{suffix}.{e}"),
            None => format!("{stem}{suffix}"),
        };
        let candidate = dest_dir.join(candidate_name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(WorkspaceError::AlreadyExists(initial))
}

fn copy_recursive(src: &Path, dest: &Path) -> Result<(), std::io::Error> {
    if src.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dest = dest.join(entry.file_name());
            copy_recursive(&child_src, &child_dest)?;
        }
    } else {
        fs::copy(src, dest)?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let pid = std::process::id();

    let (mut file, tmp_path) = loop {
        let seq = TMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (f, candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };

    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn is_transient_meta_file(name: &str) -> bool {
    name.ends_with("-wal")
        || name.ends_with("-shm")
        || name.ends_with("-journal")
        || name.contains(".tmp.")
}

fn scan_floatsuite_dir_recursive(dir: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    let mut nodes = Vec::new();

    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_transient_meta_file(&name) {
            continue;
        }

        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_floatsuite_dir_recursive(&path).unwrap_or_default()
        } else {
            Vec::new()
        };

        nodes.push(FileTreeNode {
            name,
            path,
            is_dir,
            is_http_file,
            children,
        });
    }

    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| cmp_ascii_ci(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(nodes)
}

fn scan_dir_recursive(dir: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    let mut nodes = Vec::new();

    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIPPED_DIRS.contains(&name.as_str()) {
            continue;
        }

        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_dir_recursive(&path).unwrap_or_default()
        } else {
            Vec::new()
        };

        nodes.push(FileTreeNode {
            name,
            path,
            is_dir,
            is_http_file,
            children,
        });
    }

    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| cmp_ascii_ci(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(nodes)
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SLUG_LEN));
    let mut last_dash = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            if out.len() >= MAX_SLUG_LEN {
                break;
            }
            out.push(ch);
            last_dash = ch == '-';
        } else if !last_dash && !out.is_empty() && out.len() < MAX_SLUG_LEN {
            out.push('-');
            last_dash = true;
        }
    }

    let trimmed = out.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        "request".to_string()
    } else {
        trimmed.to_string()
    }
}

impl RecentWorkspaces {
    /// Loads recent workspaces from `<config_dir>/recent.json`, returning empty on error/missing.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(RECENT_FILENAME);
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_default()
    }

    /// Moves `path` to the front of recent workspaces (deduplicated) and persists `recent.json`.
    pub fn record_and_save(config_dir: &Path, path: PathBuf) -> Result<Self, WorkspaceError> {
        fs::create_dir_all(config_dir)?;
        let mut recent = Self::load(config_dir);
        recent.paths.retain(|p| p != &path);
        recent.paths.insert(0, path);
        recent.paths.truncate(MAX_RECENT_WORKSPACES);

        let serialized = serde_json::to_string_pretty(&recent)?;
        atomic_write(&config_dir.join(RECENT_FILENAME), serialized.as_bytes())?;
        Ok(recent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_file::parse_http_file;
    use crate::http_wire::{RequestBody, TargetEndpoint};

    #[test]
    fn workspace_open_creates_dot_floatsuite_scans_tree_and_generates_unique_http_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".git")).expect("create .git");
        std::fs::write(dir.path().join(".git/config"), "").expect("write .git/config");
        std::fs::create_dir_all(dir.path().join("target")).expect("create target");
        std::fs::create_dir_all(dir.path().join("node_modules")).expect("create node_modules");
        std::fs::write(dir.path().join("notes.md"), "hi").expect("write notes.md");
        std::fs::write(dir.path().join("probe.HTTP"), "GET / HTTP/1.1\nHost: a.test\n\n")
            .expect("write probe.HTTP");

        let ws = Workspace::open(dir.path().to_path_buf()).expect("workspace open");
        assert!(ws.proxy_config_path().is_file());
        assert!(ws.plugins_config_path().is_file());
        assert!(ws.workbench_config_path().is_file());
        assert_eq!(ws.history_db_path(), dir.path().join(".floatsuite/history.flow"));

        let tree = ws.scan_tree().expect("scan tree");
        let names: Vec<&str> = tree.iter().map(|n| n.name.as_str()).collect();
        assert!(!names.contains(&".floatsuite"));
        assert!(!names.contains(&".git"));
        assert!(!names.contains(&"target"));
        assert!(!names.contains(&"node_modules"));
        assert_eq!(names, vec!["notes.md", "probe.HTTP"]);
        assert!(!tree[0].is_http_file);
        assert!(tree[1].is_http_file);

        let doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_string(),
                host: "api.example.com".to_string(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "POST /v1/login HTTP/1.1\nHost: api.example.com".to_string(),
            body: RequestBody::Utf8("{}".to_string()),
        };

        let p1 = ws
            .create_repeater_file("POST-v1-login", &doc)
            .expect("create first repeater file");
        let p2 = ws
            .create_repeater_file("POST-v1-login", &doc)
            .expect("create second repeater file");
        assert_ne!(p1, p2);
        assert_eq!(
            p1.parent(),
            Some(dir.path().join(".floatsuite/repeater").as_path())
        );
        assert_eq!(
            p2.parent(),
            Some(dir.path().join(".floatsuite/repeater").as_path())
        );
        assert!(p1.file_name().unwrap().to_string_lossy().ends_with("POST-v1-login.http"));
        assert!(p2.file_name().unwrap().to_string_lossy().ends_with("POST-v1-login.http"));

        let reloaded = parse_http_file(&std::fs::read_to_string(&p1).expect("read p1"))
            .expect("parse generated .http");
        assert_eq!(reloaded, doc);

        // Project root stays clean (no top-level `repeater/` created outside `.floatsuite`).
        let updated_tree = ws.scan_tree().expect("rescan tree");
        let project_names: Vec<&str> = updated_tree.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(project_names, vec!["notes.md", "probe.HTTP"]);

        // `.floatsuite` tree exposes `config/`, `plugins/`, and `repeater/` (with both `.http`
        // files), skipping SQLite WAL/SHM transient files.
        std::fs::write(dir.path().join(".floatsuite/history.flow-wal"), "").expect("wal");
        std::fs::write(dir.path().join(".floatsuite/history.flow-shm"), "").expect("shm");
        let fs_tree = ws.scan_floatsuite_tree().expect("scan floatsuite tree");
        assert_eq!(fs_tree.len(), 1);
        assert_eq!(fs_tree[0].name, ".floatsuite");
        let meta_names: Vec<&str> = fs_tree[0]
            .children
            .iter()
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(meta_names, vec!["config", "plugins", "repeater", "stream.proxy"]);
        let cfg_names: Vec<&str> = fs_tree[0].children[0]
            .children
            .iter()
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(
            cfg_names,
            vec!["ai.toml", "plugins.toml", "proxy.toml", "workbench.toml"]
        );
        assert_eq!(fs_tree[0].children[2].children.len(), 2);

        // RecentWorkspaces round-trip and deduplication.
        let cfg_dir = tempfile::tempdir().expect("cfg tempdir");
        let other = tempfile::tempdir().expect("other tempdir");
        RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("record first");
        RecentWorkspaces::record_and_save(cfg_dir.path(), other.path().to_path_buf())
            .expect("record second");
        let saved = RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("record first again");
        assert_eq!(saved.paths, vec![dir.path().to_path_buf(), other.path().to_path_buf()]);
        assert_eq!(RecentWorkspaces::load(cfg_dir.path()), saved);
    }

    #[test]
    fn config_and_recent_writes_are_atomic_and_leave_no_temp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        ws.config.listen_addr = "127.0.0.1:9090".to_string();
        ws.config.strict_upstream_tls = true;
        ws.save_config().expect("save_config");

        let reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config, ws.config);

        let mut meta_entries: Vec<String> = std::fs::read_dir(dir.path().join(WORKSPACE_META_DIR))
            .expect("read .floatsuite")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        meta_entries.sort();
        assert_eq!(
            meta_entries,
            vec![
                CONFIG_DIR.to_string(),
                PLUGINS_DIR.to_string(),
                REPEATER_DIR.to_string(),
                STREAM_PROXY_FILENAME.to_string(),
            ]
        );
        let mut cfg_entries: Vec<String> = std::fs::read_dir(reopened.config_dir())
            .expect("read .floatsuite/config")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        cfg_entries.sort();
        assert_eq!(
            cfg_entries,
            vec![
                AI_CONFIG_FILENAME.to_string(),
                PLUGINS_CONFIG_FILENAME.to_string(),
                PROXY_CONFIG_FILENAME.to_string(),
                WORKBENCH_CONFIG_FILENAME.to_string(),
            ]
        );

        let cfg_dir = tempfile::tempdir().expect("cfg tempdir");
        RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("save recent 1");
        RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("save recent 2");
        let recent_entries: Vec<String> = std::fs::read_dir(cfg_dir.path())
            .expect("read cfg_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(recent_entries, vec![RECENT_FILENAME.to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn scan_tree_skips_unreadable_subdirectories_gracefully() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let locked = dir.path().join("locked_subdir");
        let readable = dir.path().join("readable_subdir");
        std::fs::create_dir(&locked).expect("create locked");
        std::fs::write(locked.join("secret.http"), "GET / HTTP/1.1\nHost: a\n\n")
            .expect("write secret");
        std::fs::create_dir(&readable).expect("create readable");
        std::fs::write(readable.join("ok.http"), "GET / HTTP/1.1\nHost: a\n\n")
            .expect("write ok");

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");

        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        let tree_res = ws.scan_tree();

        // Restore permissions before assertions/cleanup so TempDir can remove it cleanly.
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));

        let tree = tree_res.expect("scan_tree must not abort on unreadable subdir");
        let readable_node = tree
            .iter()
            .find(|n| n.name == "readable_subdir")
            .expect("readable_subdir present");
        assert_eq!(readable_node.children.len(), 1);
        assert_eq!(readable_node.children[0].name, "ok.http");
    }

    #[test]
    fn workspace_file_ops_create_rename_copy_move_delete_and_guard_protected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");

        // Create file & folder
        let sub = ws.create_dir_in(&ws.root, "scripts").expect("create dir");
        assert!(sub.is_dir());
        let http_file = ws
            .create_file_in(&ws.repeater_dir(), "probe.http")
            .expect("create http");
        let http_content = fs::read_to_string(&http_file).expect("read http");
        assert!(http_content.contains("# @target"));

        // Invalid names rejected
        assert!(matches!(
            ws.create_file_in(&ws.root, "../evil.txt"),
            Err(WorkspaceError::InvalidName(_))
        ));

        // Copy deduplicates automatically
        let copy1 = ws
            .copy_entry(&http_file, &ws.repeater_dir())
            .expect("copy 1");
        assert_eq!(
            copy1.file_name().and_then(|n| n.to_str()),
            Some("probe copy.http")
        );
        let copy2 = ws
            .copy_entry(&http_file, &ws.repeater_dir())
            .expect("copy 2");
        assert_eq!(
            copy2.file_name().and_then(|n| n.to_str()),
            Some("probe copy 2.http")
        );

        // Rename
        let renamed = ws.rename_entry(&copy1, "auth.http").expect("rename");
        assert!(renamed.is_file());
        assert!(!copy1.exists());

        // Move into subdir
        let moved = ws.move_entry(&renamed, &sub).expect("move");
        assert_eq!(moved, sub.join("auth.http"));
        assert!(moved.is_file());
        assert!(!renamed.exists());

        // Moving folder into itself rejected
        assert!(matches!(
            ws.move_entry(&sub, &sub),
            Err(WorkspaceError::InvalidMoveTarget(_))
        ));

        // Protected paths (including built-in config files and core `.floatsuite/` dirs) cannot be deleted or renamed
        for protected in [
            ws.floatsuite_dir(),
            ws.config_dir(),
            ws.plugins_dir(),
            ws.repeater_dir(),
            ws.proxy_config_path(),
            ws.plugins_config_path(),
            ws.workbench_config_path(),
            ws.ai_config_path(),
            ws.history_db_path(),
            ws.data_db_path(),
            ws.stream_proxy_path(),
        ] {
            assert!(
                matches!(ws.delete_entry(&protected), Err(WorkspaceError::ProtectedPath(_))),
                "expected protected delete guard for {}",
                protected.display()
            );
            assert!(
                matches!(
                    ws.rename_entry(&protected, "renamed-target"),
                    Err(WorkspaceError::ProtectedPath(_))
                ),
                "expected protected rename guard for {}",
                protected.display()
            );
        }

        // Delete file & directory cleanly
        ws.delete_entry(&copy2).expect("delete file");
        assert!(!copy2.exists());
        ws.delete_entry(&sub).expect("delete dir");
        assert!(!sub.exists());
    }

    #[test]
    fn workspace_open_creates_plugins_dir_and_persists_disabled_plugins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        assert!(ws.plugins_dir().is_dir());
        assert!(ws.config.disabled_plugins.is_empty());

        ws.config.disabled_plugins = vec!["noisy-plugin".to_string()];
        ws.save_config().expect("save");

        let reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config.disabled_plugins, vec!["noisy-plugin"]);

        // Legacy TOML without disabled_plugins deserializes cleanly
        let legacy: WorkspaceConfig = toml::from_str("listen_addr = \"127.0.0.1:9090\"\n")
            .expect("legacy config");
        assert!(legacy.disabled_plugins.is_empty());
    }

    #[test]
    fn save_plugin_file_blocks_dot_floatsuite_symlink_escape_and_deduplicates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");

        assert!(matches!(
            ws.save_plugin_file(".floatsuite/plugins/evil.js", b"1", true),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            ws.save_plugin_file(".floatsuite/config.toml", b"1", true),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            ws.save_plugin_file("../outside.txt", b"1", true),
            Err(WorkspaceError::OutsideWorkspace(_))
        ));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), ws.root.join("escape_link"))
                .expect("symlink");
            assert!(matches!(
                ws.save_plugin_file("escape_link/pwned.txt", b"1", true),
                Err(WorkspaceError::OutsideWorkspace(_))
            ));
            std::os::unix::fs::symlink(ws.plugins_dir(), ws.root.join("meta_link"))
                .expect("meta symlink");
            assert!(matches!(
                ws.save_plugin_file("meta_link/evil.js", b"1", true),
                Err(WorkspaceError::ProtectedPath(_))
            ));
        }

        let first = ws
            .save_plugin_file("reports/out.txt", b"first", false)
            .expect("first save");
        assert_eq!(fs::read(&first).expect("read first"), b"first");

        let second = ws
            .save_plugin_file("reports/out.txt", b"second", false)
            .expect("dedup save");
        assert_eq!(
            second.file_name().and_then(|n| n.to_str()),
            Some("out-2.txt")
        );
        assert_eq!(fs::read(&second).expect("read second"), b"second");

        let overwritten = ws
            .save_plugin_file("reports/out.txt", b"replaced", true)
            .expect("overwrite save");
        assert_eq!(overwritten, first);
        assert_eq!(fs::read(&overwritten).expect("read overwritten"), b"replaced");
    }

    #[test]
    fn workspace_open_migrates_legacy_history_db_to_history_flow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = dir.path().join(".floatsuite");
        fs::create_dir_all(&meta).expect("create .floatsuite");
        fs::write(meta.join("history.db"), b"legacy-db-bytes").expect("write legacy db");
        fs::write(meta.join("history.db-wal"), b"legacy-wal").expect("write legacy wal");
        fs::write(meta.join("history.db-shm"), b"legacy-shm").expect("write legacy shm");

        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        assert_eq!(ws.history_db_path(), meta.join("history.flow"));
        assert!(!meta.join("history.db").exists());
        assert_eq!(
            fs::read(meta.join("history.flow")).expect("read migrated flow"),
            b"legacy-db-bytes"
        );
        assert_eq!(
            fs::read(meta.join("history.flow-wal")).expect("read migrated wal"),
            b"legacy-wal"
        );
        assert_eq!(
            fs::read(meta.join("history.flow-shm")).expect("read migrated shm"),
            b"legacy-shm"
        );

        // If history.flow already exists, a stray history.db must not overwrite it.
        fs::write(meta.join("history.db"), b"stray-old").expect("write stray legacy");
        let _reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(
            fs::read(meta.join("history.flow")).expect("flow preserved"),
            b"legacy-db-bytes"
        );
    }

    #[test]
    fn ai_config_round_trips_and_write_workspace_plugin_sanitizes_and_avoids_overwrites() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        assert!(ws.ai_config_path().is_file());
        assert_eq!(ws.config.ai_base_url, "https://api.openai.com/v1");
        assert_eq!(ws.config.ai_model, "gpt-4.1-mini");
        assert!(ws.config.ai_api_key.is_empty());
        assert_eq!(ws.config.ai_max_tokens, 0);
        assert!(ws.config.ai_reasoning_effort.is_empty());
        assert_eq!(ws.config.ai_models_dev_url, "https://models.dev/api.json");

        ws.config.ai_base_url = "http://127.0.0.1:9000/v1".to_string();
        ws.config.ai_api_key = "sk-test".to_string();
        ws.config.ai_model = "local-model".to_string();
        ws.config.ai_max_tokens = 65536;
        ws.config.ai_reasoning_effort = "high".to_string();
        ws.config.ai_models_dev_url = "http://127.0.0.1:9000/api.json".to_string();
        ws.save_config().expect("save config");

        let mut reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config.ai_base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(reopened.config.ai_api_key, "sk-test");
        assert_eq!(reopened.config.ai_model, "local-model");
        assert_eq!(reopened.config.ai_max_tokens, 65536);
        assert_eq!(reopened.config.ai_reasoning_effort, "high");
        assert_eq!(reopened.config.ai_models_dev_url, "http://127.0.0.1:9000/api.json");
        let reloaded = reopened.load_config().expect("reload config");
        assert_eq!(reloaded.ai_model, "local-model");
        assert_eq!(reloaded.ai_max_tokens, 65536);
        assert_eq!(reloaded.ai_reasoning_effort, "high");

        let p1 = ws
            .write_workspace_plugin("../escape/evil name.js", "export const manifest = {};")
            .expect("write plugin");
        assert_eq!(p1, ws.plugins_dir().join("evil-name.plugin/index.js"));
        let p2 = ws
            .write_workspace_plugin("../escape/evil name.js", "export const manifest = {};")
            .expect("write duplicate plugin");
        assert_eq!(p2, ws.plugins_dir().join("evil-name-2.plugin/index.js"));
        let p3 = ws
            .write_workspace_plugin("中文 插件.js", "export const manifest = {};")
            .expect("write cjk plugin");
        assert!(p3.starts_with(ws.plugins_dir()));
        assert_eq!(p3.file_name().and_then(|n| n.to_str()), Some("index.js"));

        let b1 = ws
            .write_workspace_plugin("shiro-detect.plugin", "export const manifest = {};")
            .expect("write bundle plugin");
        assert_eq!(b1, ws.plugins_dir().join("shiro-detect.plugin/index.js"));
        assert!(b1.is_file());
        let b2 = ws
            .write_workspace_plugin("shiro-detect", "export const manifest = {};")
            .expect("write duplicate bundle plugin");
        assert_eq!(b2, ws.plugins_dir().join("shiro-detect-2.plugin/index.js"));
        assert!(b2.is_file());
    }

    #[test]
    fn workspace_open_migrates_legacy_config_toml_into_config_dir_and_reloads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = dir.path().join(".floatsuite");
        fs::create_dir_all(&meta).expect("create .floatsuite");
        fs::write(
            meta.join("config.toml"),
            "listen_addr = \"127.0.0.1:9999\"\nstrict_upstream_tls = true\ndisabled_plugins = [\"demo\"]\nkeymap_preset = \"idea\"\n",
        )
        .expect("write legacy config.toml");

        let mut ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        assert!(!meta.join("config.toml").exists());
        assert!(ws.proxy_config_path().is_file());
        assert!(ws.plugins_config_path().is_file());
        assert!(ws.workbench_config_path().is_file());
        assert_eq!(ws.config.listen_addr, "127.0.0.1:9999");
        assert!(ws.config.strict_upstream_tls);
        assert_eq!(ws.config.disabled_plugins, vec!["demo"]);
        assert_eq!(ws.config.keymap_preset, "idea");

        // Editing proxy.toml directly on disk reloads cleanly via load_config().
        fs::write(
            ws.proxy_config_path(),
            "listen_addr = \"127.0.0.1:7777\"\nintercept_on_start = true\nstrict_upstream_tls = false\n",
        )
        .expect("rewrite proxy.toml");
        let reloaded = ws.load_config().expect("reload config");
        assert_eq!(reloaded.listen_addr, "127.0.0.1:7777");
        assert!(reloaded.intercept_on_start);
        assert!(!reloaded.strict_upstream_tls);
        // Invalid TOML returns error without corrupting existing in-memory config.
        fs::write(ws.proxy_config_path(), "listen_addr = [broken").expect("corrupt proxy.toml");
        assert!(ws.load_config().is_err());
        assert_eq!(ws.config.listen_addr, "127.0.0.1:7777");
    }

    #[test]
    fn stream_proxy_file_holds_renderable_usage_template_and_upgrades_legacy_placeholder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        let content = ws.read_stream_proxy_content();
        assert!(content.contains(STREAM_PROXY_CMD_PLACEHOLDER));
        assert!(content.contains(STREAM_PROXY_ROOT_CA_PLACEHOLDER));
        let rendered = render_stream_proxy_content(
            &content,
            "export HTTPS_PROXY=http://127.0.0.1:8080 HTTP_PROXY=http://127.0.0.1:8080",
            "/tmp/floatsuite-ca.crt",
        );
        assert!(rendered.contains(
            "export HTTPS_PROXY=http://127.0.0.1:8080 HTTP_PROXY=http://127.0.0.1:8080"
        ));
        assert!(rendered.contains("Root CA: /tmp/floatsuite-ca.crt"));
        assert!(!rendered.contains(STREAM_PROXY_CMD_PLACEHOLDER));
        assert!(!rendered.contains(STREAM_PROXY_ROOT_CA_PLACEHOLDER));

        // Legacy placeholder comment and blank files are upgraded in place on reopen.
        fs::write(
            ws.stream_proxy_path(),
            "# FloatSuite Proxy Intercept Stream\n",
        )
        .expect("write legacy stream.proxy");
        let reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert!(reopened.read_stream_proxy_content().contains(STREAM_PROXY_CMD_PLACEHOLDER));

        // Custom user content is preserved verbatim.
        fs::write(reopened.stream_proxy_path(), "custom {{HTTPS_PROXY_CMD}}\n")
            .expect("write custom stream.proxy");
        let custom = Workspace::open(dir.path().to_path_buf()).expect("reopen custom");
        assert_eq!(custom.read_stream_proxy_content(), "custom {{HTTPS_PROXY_CMD}}\n");
    }

    #[test]
    fn builtin_config_tomls_include_default_meta_backfill_legacy_and_preserve_custom_meta() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");

        // All 4 built-in config TOMLs ship with `[meta]` + `[layout]` by default.
        for path in [
            ws.proxy_config_path(),
            ws.plugins_config_path(),
            ws.workbench_config_path(),
            ws.ai_config_path(),
        ] {
            let raw = fs::read_to_string(&path).expect("read config toml");
            let parsed: toml::Table = toml::from_str(&raw).expect("parse config toml");
            assert!(
                matches!(parsed.get("meta"), Some(toml::Value::Table(_))),
                "expected [meta] in {}",
                path.display()
            );
            assert!(
                matches!(parsed.get("layout"), Some(toml::Value::Table(_))),
                "expected [layout] in {}",
                path.display()
            );
            assert!(parsed.get("_meta").is_none());
        }

        // Legacy bare proxy.toml (and legacy `[_meta]`) gets upgraded on reopen without losing values.
        fs::write(
            ws.proxy_config_path(),
            "listen_addr = \"127.0.0.1:9191\"\nintercept_on_start = true\nstrict_upstream_tls = false\n\n[_meta]\ntitle = \"old\"\n",
        )
        .expect("write legacy proxy.toml");
        let mut reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config.listen_addr, "127.0.0.1:9191");
        assert!(reopened.config.intercept_on_start);
        let backfilled = fs::read_to_string(reopened.proxy_config_path()).expect("read backfilled");
        assert!(backfilled.contains("[meta]"));
        assert!(backfilled.contains("[layout]"));
        assert!(!backfilled.contains("[_meta]"));
        assert!(backfilled.contains("listen_addr = \"127.0.0.1:9191\""));

        // Customizing `[meta]` title and `[layout]` columns is preserved when saving data fields,
        // and reset restores factory defaults.
        let customized = backfilled
            .replace("代理与 TLS", "我的定制代理页")
            .replace("columns = 1", "columns = 2");
        fs::write(reopened.proxy_config_path(), customized).expect("write custom meta/layout");
        reopened.config.listen_addr = "127.0.0.1:9292".to_owned();
        reopened.save_proxy_config().expect("save proxy");
        let after_save = fs::read_to_string(reopened.proxy_config_path()).expect("read after save");
        assert!(after_save.contains("我的定制代理页"));
        assert!(after_save.contains("columns = 2"));
        assert!(after_save.contains("listen_addr = \"127.0.0.1:9292\""));

        reopened.reset_proxy_config_file().expect("reset proxy");
        let after_reset =
            fs::read_to_string(reopened.proxy_config_path()).expect("read after reset");
        assert!(after_reset.contains("代理与 TLS"));
        assert!(after_reset.contains("columns = 1"));
        assert!(after_reset.contains("listen_addr = \"127.0.0.1:8080\""));
    }

    #[test]
    fn global_config_dir_initializes_layout_protects_builtins_and_scans_virtual_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let global_root = dir.path().join(".floatsuite");
        let global = GlobalConfigDir::open(global_root.clone()).expect("open global dir");

        assert!(global.config_dir().is_dir());
        assert!(global.plugins_dir().is_dir());
        assert!(global.ai_config_path().is_file());
        assert!(global.proxy_config_path().is_file());
        assert!(global.workbench_config_path().is_file());
        assert!(global.plugins_config_path().is_file());

        // Built-in global items are protected from deletion and rename.
        assert!(global.is_protected_path(global.root()));
        assert!(global.is_protected_path(&global.config_dir()));
        assert!(global.is_protected_path(&global.plugins_dir()));
        assert!(global.is_protected_path(&global.data_db_path()));
        assert!(global.is_protected_path(&global.ai_config_path()));
        assert!(matches!(
            global.delete_entry(&global.ai_config_path()),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            global.rename_entry(&global.config_dir(), "cfg"),
            Err(WorkspaceError::ProtectedPath(_))
        ));

        // Custom files inside global config dir can be created, renamed, and deleted.
        let custom = global
            .create_file_in(&global.config_dir(), "custom.toml")
            .expect("create custom global toml");
        assert!(custom.is_file());
        let renamed = global
            .rename_entry(&custom, "custom2.toml")
            .expect("rename custom global toml");
        assert!(renamed.is_file());

        let tree = global.scan_tree().expect("scan global tree");
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].name, "~/.floatsuite");
        assert!(tree[0].children.iter().any(|n| n.name == "config"));
        assert!(tree[0].children.iter().any(|n| n.name == "plugins"));

        global.delete_entry(&renamed).expect("delete custom toml");
        assert!(!renamed.exists());
    }

    #[test]
    fn workspace_config_merge_with_global_inherits_defaults_and_overrides_customized_fields() {
        let global = WorkspaceConfig {
            listen_addr: "127.0.0.1:9090".to_owned(),
            intercept_on_start: true,
            strict_upstream_tls: false,
            open_tabs: vec!["ignored.http".to_owned()],
            disabled_plugins: vec!["global-off".to_owned()],
            keymap_preset: "idea".to_owned(),
            ai_base_url: "https://api.deepseek.com/v1".to_owned(),
            ai_api_key: "sk-global-key".to_owned(),
            ai_model: "deepseek-reasoner".to_owned(),
            ai_max_tokens: 8192,
            ai_reasoning_effort: "high".to_owned(),
            ai_models_dev_url: "https://models.dev/api.json".to_owned(),
        };

        // 1) Fresh workspace with factory defaults inherits all global fields (except open_tabs).
        let ws_default = WorkspaceConfig::default();
        let merged_default = WorkspaceConfig::merge_with_global(&global, &ws_default);
        assert_eq!(merged_default.listen_addr, "127.0.0.1:9090");
        assert!(merged_default.intercept_on_start);
        assert_eq!(merged_default.keymap_preset, "idea");
        assert_eq!(merged_default.disabled_plugins, vec!["global-off"]);
        assert_eq!(merged_default.ai_base_url, "https://api.deepseek.com/v1");
        assert_eq!(merged_default.ai_api_key, "sk-global-key");
        assert_eq!(merged_default.ai_model, "deepseek-reasoner");
        assert_eq!(merged_default.ai_max_tokens, 8192);
        assert_eq!(merged_default.ai_reasoning_effort, "high");
        assert!(merged_default.open_tabs.is_empty());

        // 2) Workspace overriding only `ai_model`, `listen_addr`, `disabled_plugins`, and disabling
        //    models_dev_url keeps global `ai_api_key`, `ai_base_url`, and `keymap_preset`.
        let ws_custom = WorkspaceConfig {
            listen_addr: "127.0.0.1:7777".to_owned(),
            disabled_plugins: vec!["ws-off".to_owned()],
            ai_model: "deepseek-chat".to_owned(),
            ai_models_dev_url: String::new(),
            ..WorkspaceConfig::default()
        };
        let merged_custom = WorkspaceConfig::merge_with_global(&global, &ws_custom);
        assert_eq!(merged_custom.listen_addr, "127.0.0.1:7777");
        assert_eq!(merged_custom.keymap_preset, "idea");
        assert_eq!(merged_custom.ai_base_url, "https://api.deepseek.com/v1");
        assert_eq!(merged_custom.ai_api_key, "sk-global-key");
        assert_eq!(merged_custom.ai_model, "deepseek-chat");
        assert_eq!(merged_custom.ai_models_dev_url, "");
        assert_eq!(merged_custom.disabled_plugins, vec!["global-off", "ws-off"]);
    }
}
