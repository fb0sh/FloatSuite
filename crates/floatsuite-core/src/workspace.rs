//! Folder-based workspace manager, config persistence, tree scanning, and `.http` creation.

use std::cmp::Ordering;
use std::collections::BTreeMap;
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
use crate::proxy_rules::ProxyRuntimeRules;

const WORKSPACE_META_DIR: &str = ".floatsuite";
const CONFIG_DIR: &str = "config";
const DOCS_DIR: &str = "docs";
const PLUGIN_HOME_DIR: &str = "plugin-home";
const AGENTS_DIR: &str = "agents";
const SKILLS_DIR: &str = "skills";
const MCP_CONFIG_FILENAME: &str = "mcp.json";
const PLUGIN_SDK_DOC_FILENAME: &str = "PLUGIN_SDK.md";
const PLUGIN_UI_DESIGN_DOC_FILENAME: &str = "PLUGIN_UI_DESIGN.md";
const TOML_UI_DOC_FILENAME: &str = "TOML_UI.md";
const AGENT_TOOLS_DOC_FILENAME: &str = "AGENT_TOOLS.md";
const BUILTIN_PLUGIN_UI_SKILL_DIR: &str = "plugin-ui-design";
const BUILTIN_PLUGIN_DEV_SKILL_DIR: &str = "plugin-dev";
const AGENTS_MD_FILENAME: &str = "AGENTS.md";
const PROXY_CONFIG_FILENAME: &str = "proxy.toml";
const PLUGINS_CONFIG_FILENAME: &str = "plugins.toml";
const BROWSER_CONFIG_FILENAME: &str = "browser.toml";
const UPDATES_CONFIG_FILENAME: &str = "updates.toml";
const WORKBENCH_CONFIG_FILENAME: &str = "workbench.toml";
const AI_CONFIG_FILENAME: &str = "ai.toml";

/// Built-in human- and AI-readable plugin SDK reference synced to `~/.floatsuite/docs/PLUGIN_SDK.md`.
pub const DEFAULT_PLUGIN_SDK_DOC_MD: &str = include_str!("plugin_sdk_doc.md");

/// Built-in Winc plugin UI design guide & DSL cheatsheet synced to `~/.floatsuite/docs/PLUGIN_UI_DESIGN.md`.
pub const DEFAULT_PLUGIN_UI_DESIGN_DOC_MD: &str = include_str!("plugin_ui_design_doc.md");

/// Built-in out-of-the-box Agent skill synced to `~/.floatsuite/agents/skills/plugin-ui-design/SKILL.md`.
pub const BUILTIN_SKILL_PLUGIN_UI_MD: &str = include_str!("builtin_skill_plugin_ui.md");

/// Built-in out-of-the-box Agent skill synced to `~/.floatsuite/agents/skills/plugin-dev/SKILL.md`.
pub const BUILTIN_SKILL_PLUGIN_DEV_MD: &str = include_str!("builtin_skill_plugin_dev.md");

/// Built-in visual `.toml` UI metadata reference synced to `~/.floatsuite/docs/TOML_UI.md`.
pub const DEFAULT_TOML_UI_DOC_MD: &str = include_str!("toml_ui_doc.md");

/// Built-in workspace AI tools & plugin verification guide synced to `~/.floatsuite/docs/AGENT_TOOLS.md`.
pub const DEFAULT_AGENT_TOOLS_DOC_MD: &str = include_str!("agent_tools_doc.md");

/// Built-in default AI assistant rules seeded to `~/.floatsuite/agents/AGENTS.md` on first launch.
///
/// Thin navigation & core-rules layer referencing `~/.floatsuite/docs/*.md`; never overwrites an
/// existing `~/.floatsuite/agents/AGENTS.md` so users can customize their own rules.
pub const DEFAULT_AGENTS_MD: &str = include_str!("default_agents.md");

const DEFAULT_PROXY_META_TOML: &str = r#"
[meta]
title = "代理与 TLS"
subtitle = "保存后自动热重载"
description = "配置本地代理监听、拦截过滤规则、上游代理与多下游代理（HTTP/SOCKS5）、Match & Replace、TLS 透传与自定义 Hosts。"
icon = "shield"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["proxy", "intercept_rules", "upstream", "downstream", "match_replace", "network", "ca"]

[layout.sections.rules]
hidden = true

[layout.groups.proxy]
title = "监听与基础策略"
items = ["listen_addr", "intercept_on_start", "strict_upstream_tls"]

[layout.groups.intercept_rules]
title = "拦截规则（Intercept Rules）"
items = ["@slot:proxy.intercept_rules"]

[layout.groups.upstream]
title = "全局上游代理（Upstream Proxy · HTTP / SOCKS5）"
items = ["@slot:proxy.upstream_proxies"]

[layout.groups.downstream]
title = "下游代理（Downstream · 多目标 / 可选默认 / 按需流转）"
items = ["@slot:proxy.downstreams"]

[layout.groups.match_replace]
title = "Match & Replace（自动匹配替换）"
items = ["@slot:proxy.match_replace"]

[layout.groups.network]
title = "TLS Pass-Through 与自定义 Hosts"
items = ["@slot:proxy.tls_passthrough", "@slot:proxy.host_overrides"]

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

/// Default official plugin registry index URL hosted on the orphan `registry` branch.
pub const DEFAULT_PLUGIN_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/fb0sh/FloatSuite/registry/index.json";

fn default_plugin_registry_url() -> String {
    DEFAULT_PLUGIN_REGISTRY_URL.to_owned()
}

const DEFAULT_PLUGINS_META_TOML: &str = r#"
[meta]
title = "插件控制"
subtitle = "保存后自动热重载"
description = "管理 QuickJS 插件商店源、启停状态、线程池并发规模、各钩子执行超时与单 VM 内存上限，修改后即时热生效。"
icon = "plug"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["installed", "store", "runtime_security", "runtime_pools", "runtime_timeouts", "disabled_raw"]

[layout.sections.runtime]
hidden = true

[layout.groups.installed]
title = "工作区与全局插件"
items = [
  "@action:plugins.reload|重新加载|outline|refresh",
  "@slot:plugins.list",
]

[layout.groups.store]
title = "插件商店源（Registry）"
description = "配置在线插件商店索引地址（支持官方 registry 分支或自建私有镜像）"
items = ["registry_url"]

[layout.fields.registry_url]
label = "Registry 索引地址"
description = "指向 registry 分支 index.json 的 HTTPS 地址，留空则恢复官方默认源"
placeholder = "https://raw.githubusercontent.com/fb0sh/FloatSuite/registry/index.json"
mono = true
locked = true
default = "https://raw.githubusercontent.com/fb0sh/FloatSuite/registry/index.json"

[layout.groups.runtime_security]
title = "高危宿主能力开关（慎用 · 故意开放）"
description = "FloatSuite 故意向受信任工作区插件开放本机命令执行能力（floatsuite.exec / floatsuite.shell），方便集成 java / python3 / sqlmap / nuclei 等本地工具；请仅运行来源可信的插件，也可随时在此全局关闭"
items = ["runtime.allow_exec"]

[layout.fields."runtime.allow_exec"]
label = "允许插件执行本机命令（exec / shell · 慎用）"
description = "默认开启（故意开放）。关闭后所有插件调用 floatsuite.exec / floatsuite.shell 将被立即拦截，无需重启"
locked = true
default = true

[layout.groups.runtime_pools]
title = "线程池与并发限制"
description = "所有插件池与并发上限均支持保存后即时动态调整，无需重启"
items = [
  "runtime.task_worker_threads",
  "runtime.max_inflight_tasks_per_plugin",
  "runtime.max_global_inflight_tasks",
  "runtime.fast_worker_threads",
  "runtime.interactive_worker_threads",
  "runtime.max_batch_concurrency",
]

[layout.groups.runtime_timeouts]
title = "执行超时与内存上限"
description = "按钩子类型独立控制最大执行时长与单个 QuickJS VM 内存上限"
collapsible = true
collapsed = false
items = [
  "runtime.default_task_timeout_secs",
  "runtime.max_task_timeout_secs",
  "runtime.proxy_hook_timeout_ms",
  "runtime.interactive_timeout_ms",
  "runtime.render_timeout_ms",
  "runtime.search_timeout_ms",
  "runtime.vm_memory_limit_mb",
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

[layout.fields."runtime.task_worker_threads"]
label = "后台任务池线程数 (onTask)"
description = "同时执行异步 onTask 后台探测/扫描任务的独立 QuickJS 线程数（1–64）"
unit = "线程"
min = 1
max = 64
locked = true
default = 4

[layout.fields."runtime.max_inflight_tasks_per_plugin"]
label = "单插件任务队列上限"
description = "单个插件允许同时运行和排队的 onTask 任务总数（1–256）"
unit = "个"
min = 1
max = 256
locked = true
default = 8

[layout.fields."runtime.max_global_inflight_tasks"]
label = "全局任务队列上限"
description = "所有插件共享的 onTask 运行中与排队任务总上限（1–1024）"
unit = "个"
min = 1
max = 1024
locked = true
default = 64

[layout.fields."runtime.fast_worker_threads"]
label = "热路径池线程数 (Proxy / Render / Search)"
description = "执行 onRequest、onResponse、render 与 onSearch 的线程数；填 0 表示按 CPU 核数自动选择（2–6）"
unit = "线程"
min = 0
max = 32
locked = true
default = 0

[layout.fields."runtime.interactive_worker_threads"]
label = "交互池线程数 (onAction / onEvent)"
description = "执行右键菜单动作与插件页面按钮事件的专用线程数（1–16）"
unit = "线程"
min = 1
max = 16
locked = true
default = 2

[layout.fields."runtime.max_batch_concurrency"]
label = "HTTP 批量请求最大并发 (http.batch)"
description = "单次 floatsuite.http.batch 调用允许的最大并发连接数（1–512）"
unit = "并发"
min = 1
max = 512
locked = true
default = 64

[layout.fields."runtime.default_task_timeout_secs"]
label = "onTask 默认超时"
description = "插件未指定 timeoutMs 时后台任务的默认最长运行时间（5–86400 秒）"
unit = "秒"
min = 5
max = 86400
locked = true
default = 600

[layout.fields."runtime.max_task_timeout_secs"]
label = "onTask 最大允许超时"
description = "插件通过 timeoutMs 可申请的后台任务最大运行时间上限（10–86400 秒）"
unit = "秒"
min = 10
max = 86400
locked = true
default = 1800

[layout.fields."runtime.proxy_hook_timeout_ms"]
label = "Proxy 钩子超时 (onRequest / onResponse)"
description = "拦截热路径钩子的单次执行时间上限，避免阻塞正常抓包转发（50–30000 ms）"
unit = "ms"
min = 50
max = 30000
locked = true
default = 200

[layout.fields."runtime.interactive_timeout_ms"]
label = "交互钩子超时 (onAction / onEvent)"
description = "右键菜单动作与插件页面事件的单次执行时间上限（500–600000 ms）"
unit = "ms"
min = 500
max = 600000
locked = true
default = 30000

[layout.fields."runtime.render_timeout_ms"]
label = "UI 渲染超时 (render)"
description = "插件页面 render(ctx) 纯函数渲染的最大执行时间（100–10000 ms）"
unit = "ms"
min = 100
max = 10000
locked = true
default = 500

[layout.fields."runtime.search_timeout_ms"]
label = "全局搜索超时 (onSearch)"
description = "插件 onSearch(query, ctx) 钩子的单次搜索时间上限（50–10000 ms）"
unit = "ms"
min = 50
max = 10000
locked = true
default = 250

[layout.fields."runtime.vm_memory_limit_mb"]
label = "单 VM 内存上限"
description = "每个 QuickJS 线程虚拟机的最大堆内存上限（16–2048 MB）"
unit = "MB"
min = 16
max = 2048
locked = true
default = 128
"#;

const DEFAULT_BROWSER_META_TOML: &str = r#"
[meta]
title = "浏览器"
subtitle = "代理浏览器与 Moli 无头引擎 · 保存后自动热重载"
description = "复用本机已安装的 Chrome / Edge / Brave 进行有界面代理抓包与 Browser Console 调试；可选按需下载 Moli 无头引擎供插件与 AI 助手动态渲染。"
icon = "globe"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["browser"]

[layout.groups.browser]
title = "浏览器与 Moli 无头引擎"
description = "检测本机可用浏览器、设置默认代理启动引擎，并管理按需下载的 Moli 无头引擎"
items = ["@slot:browser.engines"]

[layout.fields.preferred_browser]
hidden = true

[layout.fields.custom_browser_path]
hidden = true

[layout.fields.moli_path]
hidden = true

[layout.fields.moli_release_base_url]
hidden = true
"#;

const DEFAULT_UPDATES_META_TOML: &str = r#"
[meta]
title = "关于与更新"
subtitle = "版本信息、GPL-3.0 / 商业授权、Root CA 证书与软件更新"
description = "查看当前版本、许可协议、本地 Root CA 证书指纹与更新日志，手动或自动检查更新并配置镜像与独立代理。"
icon = "refresh"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["about", "strategy", "network"]

[layout.groups.about]
title = "关于 FloatSuite"
items = ["@slot:updates.about_and_status"]

[layout.groups.strategy]
title = "自动更新策略"
description = "默认后台自动下载并校验，就绪后在底部状态栏提示「重启以更新」；也可切换为仅提醒，点击后再下载"
items = ["auto_check", "mode", "check_interval", "channel"]

[layout.groups.network]
title = "下载加速与独立代理"
description = "仅用于软件更新检查与下载；镜像仅加速拉包，SHA-256 始终严格核对官方清单"
collapsible = true
collapsed = false
items = ["mirror_url", "update_proxy"]

[layout.fields.auto_check]
label = "启动与定时自动检查更新"
description = "启动 5 秒后首次静默检查，随后按所选周期定时检查"
widget = "switch"
locked = true
default = true

[layout.fields.mode]
label = "发现新版本时的动作"
description = "自动下载并提醒重启：后台下载并校验完成后在底部状态栏提示重启；仅提醒：仅亮出提示，点击后才下载"
widget = "segmented"
options = [
  "自动下载并提醒重启 | download",
  "仅提醒 | notify",
]
locked = true
default = "download"

[layout.fields.check_interval]
label = "后台检查周期"
description = "两次自动检查之间的最小间隔"
widget = "segmented"
options = [
  "30 分钟 | 30m",
  "1 小时 | 1h",
  "6 小时 | 6h",
  "24 小时 | 24h",
]
locked = true
default = "6h"

[layout.fields.channel]
label = "更新通道"
description = "稳定版仅跟踪正式 Release；预发布通道同时接收 Beta / RC 版本"
widget = "segmented"
options = [
  "稳定版 | stable",
  "含预发布 | prerelease",
]
locked = true
default = "stable"

[layout.fields.mirror_url]
label = "GitHub 下载镜像前缀（可选）"
description = "例如 https://gh-proxy.com/ ；留空直连 GitHub（镜像修改任意字节都会被 SHA-256 拒装）"
placeholder = "https://gh-proxy.com/"
widget = "text"
locked = true
default = ""

[layout.fields.update_proxy]
label = "独立更新代理（可选）"
description = "支持 http:// / https:// / socks5:// 或 direct（强制直连）；留空优先继承全局上游代理，否则自动识别系统代理"
placeholder = "http://127.0.0.1:7890"
widget = "text"
locked = true
default = ""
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
group_order = ["appearance_and_keymap", "shortcuts"]

[layout.groups.appearance_and_keymap]
title = "外观与键位"
items = ["@slot:workbench.appearance", "keymap_preset"]

[layout.groups.shortcuts]
title = "当前键位快捷键速查"
items = ["@slot:workbench.shortcuts"]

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
group_order = ["connection", "generation", "model_profiles", "agent_context", "advanced"]

[layout.fields.models]
hidden = true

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
  "context_window",
  "max_tokens",
  "temperature",
]

[layout.groups.model_profiles]
title = "自定义模型能力配置"
description = "为网关/私有模型独立配置上下文窗口（支持 1M / 200K）、最大输出（384K）、文本/图片输入与推理档位 API 映射；优先级高于 models.dev"
collapsible = true
collapsed = false
items = ["@slot:ai.model_profiles"]

[layout.groups.agent_context]
title = "Agent 与上下文"
description = "控制单次回复的最大工具调用轮数与上下文自动压缩阈值"
collapsible = true
collapsed = false
items = [
  "max_tool_rounds",
  "auto_compact_percent",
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
description = "保存在 ~/.floatsuite/config/ai.toml；本地无鉴权网关可留空"
widget = "password"
placeholder = "sk-..."
locked = true
default = ""

[layout.fields.model]
label = "默认模型"
description = "可从接口返回的模型列表或下方自定义模型筛选，也可直接输入任意模型 ID"
placeholder = "gpt-4.1-mini"
widget = "ai_model"
mono = true
locked = true
default = "gpt-4.1-mini"

[layout.fields.reasoning_effort]
label = "推理强度"
description = "推理模型思考深度（对齐 Pi ThinkingLevel + max）；若下方模型配置了档位映射，发送时自动按映射值转换"
widget = "segmented"
options = [
  "不传 | ",
  "极低 | minimal",
  "低 | low",
  "中 | medium",
  "高 | high",
  "极高 | xhigh",
  "最高 | max",
]
locked = true
default = ""

[layout.fields.context_window]
label = "默认上下文窗口 (Tokens)"
description = "0 表示自动（优先用下方模型能力配置，其次匹配 models.dev）；网关新模型查不到时可填如 1000000"
placeholder = "0"
min = 0
locked = true
default = 0

[layout.fields.max_tokens]
label = "默认最大输出 Tokens"
description = "0 表示自动（优先用下方模型能力配置，其次 models.dev 输出上限，兜底 32768 并按上下文窗口安全钳位）"
placeholder = "0"
min = 0
locked = true
default = 0

[layout.fields.temperature]
label = "采样温度 (Temperature)"
description = "留空表示不传（推荐，避免推理模型报错）；填写 0.0–2.0 时随请求下发"
placeholder = "留空（不传）"
mono = true
locked = true
default = ""

[layout.fields.max_tool_rounds]
label = "最大工具调用轮数"
description = "0 表示不限轮数（与 Pi 一致，可随时点停止中断）；设为正整数（1–1000）时作为安全上限"
unit = "轮"
placeholder = "0"
min = 0
max = 1000
locked = true
default = 0

[layout.fields.auto_compact_percent]
label = "自动压缩上下文阈值"
description = "上下文占用达到模型上限百分比时自动压缩较早消息（0 表示关闭，最大 95%）"
unit = "%"
min = 0
max = 95
locked = true
default = 80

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
const DATA_DIR: &str = "data";
const STREAM_PROXY_FILENAME: &str = "stream.proxy";
const CONSOLE_BROWSER_FILENAME: &str = "console.browser";
const LEGACY_STREAM_PROXY_CONTENT: &str = "# FloatSuite Proxy Intercept Stream\n";

/// A reusable JavaScript snippet stored inside `.floatsuite/console.browser`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConsoleSnippet {
    pub name: String,
    pub code: String,
}

fn default_browser_tunnel_addr() -> String {
    "127.0.0.1:8081".to_owned()
}

fn default_true_flag() -> bool {
    true
}

/// Persisted workspace configuration for `.floatsuite/console.browser` (Browser Console).
///
/// Stores the workspace's reusable JS snippets, optional manual CDP endpoint override, the
/// shared `pre_request_js` signing/auth hook executed before Repeater, Fuzzer, or Browser Tunnel
/// requests, and Browser Tunnel proxy relay settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConsoleWorkspaceFile {
    /// Optional manual CDP HTTP endpoint (e.g. `http://127.0.0.1:9222`). Empty = auto-attach.
    pub cdp_url: String,
    /// When `true`, Repeater and Fuzzer browser requests execute `pre_request_js` before `fetch()`.
    pub pre_request_enabled: bool,
    /// JavaScript body executed inside the browser page context as `async (req) => { ... }`.
    pub pre_request_js: String,
    /// Dedicated Browser Tunnel HTTP/HTTPS proxy listen address (default `127.0.0.1:8081`).
    #[serde(default = "default_browser_tunnel_addr")]
    pub tunnel_addr: String,
    /// Default in-page HTTP engine used by Browser Tunnel (`fetch` or `xhr`).
    #[serde(default)]
    pub tunnel_transport: crate::browser_cdp::CdpHttpTransport,
    /// When `true`, the main proxy (`:8080`) also relays requests carrying `X-FloatSuite-Browser`.
    #[serde(default = "default_true_flag")]
    pub tunnel_header_trigger: bool,
    /// When `true`, Browser Tunnel requests also invoke `pre_request_js` (if enabled).
    #[serde(default = "default_true_flag")]
    pub tunnel_use_pre_request: bool,
    /// Quick-run JavaScript snippets displayed inside the `console.browser` toolbar.
    pub snippets: Vec<BrowserConsoleSnippet>,
}

impl Default for BrowserConsoleWorkspaceFile {
    fn default() -> Self {
        Self {
            cdp_url: String::new(),
            pre_request_enabled: false,
            pre_request_js: DEFAULT_BROWSER_PRE_REQUEST_JS.to_owned(),
            tunnel_addr: default_browser_tunnel_addr(),
            tunnel_transport: crate::browser_cdp::CdpHttpTransport::Fetch,
            tunnel_header_trigger: true,
            tunnel_use_pre_request: true,
            snippets: vec![
                BrowserConsoleSnippet {
                    name: "Cookie".to_owned(),
                    code: "document.cookie".to_owned(),
                },
                BrowserConsoleSnippet {
                    name: "Storage".to_owned(),
                    code: "({ local: { ...localStorage }, session: { ...sessionStorage } })"
                        .to_owned(),
                },
                BrowserConsoleSnippet {
                    name: "页面信息".to_owned(),
                    code: "({ title: document.title, href: location.href, origin: location.origin })"
                        .to_owned(),
                },
                BrowserConsoleSnippet {
                    name: "脚本列表".to_owned(),
                    code: "Array.from(document.scripts).map(s => s.src).filter(Boolean)".to_owned(),
                },
            ],
        }
    }
}

/// Default `pre_request_js` template seeded into `.floatsuite/console.browser`.
pub const DEFAULT_BROWSER_PRE_REQUEST_JS: &str = "\
// 可选前置签名钩子（在 Repeater / Fuzzer 经 Browser Console 发包前于页面上下文执行）
// 参数 req = { method, url, headers: { ... }, body: string | null }
// 返回修改后的 req（支持 async / await），例如调用前端签名函数注入 X-Sign / Authorization：
return req;
";

/// Serializes [`BrowserConsoleWorkspaceFile`] to clean human-readable TOML.
pub fn serialize_browser_console_file(cfg: &BrowserConsoleWorkspaceFile) -> String {
    let header = "# FloatSuite Browser Console（CDP 实时浏览器控制台）\n\
# 连接本机 Chrome / Edge（自动开启回环 CDP）或按需启动无头 Moli，共享页面登录态、JS 函数与前置签名钩子。\n\n";
    let body = toml::to_string_pretty(cfg).unwrap_or_default();
    format!("{header}{body}")
}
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
const REPEATER_DIR: &str = "requests";
const LEGACY_REPEATER_DIR: &str = "repeater";
const CHAT_DIR: &str = "chat";
const PLUGINS_DIR: &str = "plugins";
const SITE_DIR: &str = "site";
const CONF_DIR: &str = "conf";
const RECENT_FILENAME: &str = "recent.json";
const TRUSTED_WORKSPACES_FILENAME: &str = "trusted-workspaces.json";
const SIDEBAR_PINS_FILENAME: &str = "sidebar-pins.json";
const MAX_RECENT_WORKSPACES: usize = 20;
const MAX_SLUG_LEN: usize = 64;
const SKIPPED_DIRS: &[&str] = &[".git", ".floatsuite", "target", "node_modules"];
/// Maximum directory recursion depth when scanning a user workspace tree.
pub const MAX_WORKSPACE_SCAN_DEPTH: usize = 16;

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

fn default_ai_max_tool_rounds() -> usize {
    0
}

fn default_ai_auto_compact_percent() -> u8 {
    80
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

/// Proxy settings persisted in `~/.floatsuite/config/proxy.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyFileConfig {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    pub intercept_on_start: bool,
    pub strict_upstream_tls: bool,
    #[serde(default)]
    pub rules: ProxyRuntimeRules,
}

impl Default for ProxyFileConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            intercept_on_start: false,
            strict_upstream_tls: false,
            rules: ProxyRuntimeRules::default(),
        }
    }
}

/// User-configurable QuickJS plugin worker pool, concurrency, timeout, and memory limits
/// persisted in `~/.floatsuite/config/plugins.toml` under `[runtime]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginRuntimeConfig {
    /// Background `onTask` worker pool thread count (`1..=64`, default `4`).
    pub task_worker_threads: usize,
    /// Maximum queued + running `onTask` tasks per plugin (`1..=256`, default `8`).
    pub max_inflight_tasks_per_plugin: usize,
    /// Maximum queued + running `onTask` tasks globally across all plugins (`1..=1024`, default `64`).
    pub max_global_inflight_tasks: usize,
    /// Fast-lane worker threads (`onRequest`/`onResponse`/`render`/`onSearch`); `0` = auto (`2..=6`).
    pub fast_worker_threads: usize,
    /// Interactive-lane worker threads (`onEvent`/`onAction`; `1..=16`, default `2`).
    pub interactive_worker_threads: usize,
    /// Maximum concurrent HTTP requests per `floatsuite.http.batch` call (`1..=512`, default `64`).
    pub max_batch_concurrency: usize,
    /// Default timeout in seconds for `onTask` (`5..=86400`, default `600`).
    pub default_task_timeout_secs: u64,
    /// Maximum allowed timeout in seconds for `onTask` (`10..=86400`, default `1800`).
    pub max_task_timeout_secs: u64,
    /// Timeout in milliseconds for `onRequest`/`onResponse` hooks (`50..=30000`, default `200`).
    pub proxy_hook_timeout_ms: u64,
    /// Timeout in milliseconds for `onAction`/`onEvent` hooks (`500..=600000`, default `30000`).
    pub interactive_timeout_ms: u64,
    /// Timeout in milliseconds for `render(ctx)` UI rendering (`100..=10000`, default `500`).
    pub render_timeout_ms: u64,
    /// Timeout in milliseconds for `onSearch(query, ctx)` global search hooks (`50..=10000`, default `250`).
    pub search_timeout_ms: u64,
    /// Per-QuickJS-VM memory limit in MiB (`16..=2048`, default `128`).
    pub vm_memory_limit_mb: usize,
    /// Intentionally open high-risk capability switch (`慎用`): allows plugins in trusted
    /// workspaces to invoke local binaries via `floatsuite.exec` / `floatsuite.shell`
    /// (default `true`; disabling immediately blocks all plugin process spawns).
    pub allow_exec: bool,
}

impl Default for PluginRuntimeConfig {
    fn default() -> Self {
        Self {
            task_worker_threads: 4,
            max_inflight_tasks_per_plugin: 8,
            max_global_inflight_tasks: 64,
            fast_worker_threads: 0,
            interactive_worker_threads: 2,
            max_batch_concurrency: 64,
            default_task_timeout_secs: 600,
            max_task_timeout_secs: 1_800,
            proxy_hook_timeout_ms: 200,
            interactive_timeout_ms: 30_000,
            render_timeout_ms: 500,
            search_timeout_ms: 250,
            vm_memory_limit_mb: 128,
            allow_exec: true,
        }
    }
}

impl PluginRuntimeConfig {
    /// Clamps every setting into its safe runtime bounds and enforces cross-field invariants
    /// (`max_task_timeout_secs >= default_task_timeout_secs`,
    /// `max_global_inflight_tasks >= max_inflight_tasks_per_plugin`).
    pub fn normalized(&self) -> Self {
        let task_worker_threads = self.task_worker_threads.clamp(1, 64);
        let max_inflight_tasks_per_plugin = self.max_inflight_tasks_per_plugin.clamp(1, 256);
        let max_global_inflight_tasks = self
            .max_global_inflight_tasks
            .clamp(max_inflight_tasks_per_plugin, 1_024);
        let fast_worker_threads = self.fast_worker_threads.min(32);
        let interactive_worker_threads = self.interactive_worker_threads.clamp(1, 16);
        let max_batch_concurrency = self.max_batch_concurrency.clamp(1, 512);
        let default_task_timeout_secs = self.default_task_timeout_secs.clamp(5, 86_400);
        let max_task_timeout_secs = self
            .max_task_timeout_secs
            .clamp(default_task_timeout_secs.max(10), 86_400);
        let proxy_hook_timeout_ms = self.proxy_hook_timeout_ms.clamp(50, 30_000);
        let interactive_timeout_ms = self.interactive_timeout_ms.clamp(500, 600_000);
        let render_timeout_ms = self.render_timeout_ms.clamp(100, 10_000);
        let search_timeout_ms = self.search_timeout_ms.clamp(50, 10_000);
        let vm_memory_limit_mb = self.vm_memory_limit_mb.clamp(16, 2_048);
        Self {
            task_worker_threads,
            max_inflight_tasks_per_plugin,
            max_global_inflight_tasks,
            fast_worker_threads,
            interactive_worker_threads,
            max_batch_concurrency,
            default_task_timeout_secs,
            max_task_timeout_secs,
            proxy_hook_timeout_ms,
            interactive_timeout_ms,
            render_timeout_ms,
            search_timeout_ms,
            vm_memory_limit_mb,
            allow_exec: self.allow_exec,
        }
    }

    /// Resolves `fast_worker_threads` (`0` = automatic `2..=6` by available CPU parallelism).
    pub fn effective_fast_worker_threads(&self) -> usize {
        if self.fast_worker_threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(2, 6)
        } else {
            self.fast_worker_threads.clamp(1, 32)
        }
    }

    /// Returns `default_task_timeout_secs` in milliseconds.
    pub fn default_task_timeout_ms(&self) -> u64 {
        self.default_task_timeout_secs.saturating_mul(1_000)
    }

    /// Returns `max_task_timeout_secs` in milliseconds.
    pub fn max_task_timeout_ms(&self) -> u64 {
        self.max_task_timeout_secs.saturating_mul(1_000)
    }

    /// Returns `vm_memory_limit_mb` in bytes.
    pub fn vm_memory_limit_bytes(&self) -> usize {
        self.vm_memory_limit_mb.saturating_mul(1024 * 1024)
    }
}

/// Plugin settings persisted in `<root>/.floatsuite/config/plugins.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsFileConfig {
    pub disabled: Vec<String>,
    #[serde(default = "default_plugin_registry_url")]
    pub registry_url: String,
    #[serde(default)]
    pub runtime: PluginRuntimeConfig,
}

/// Workbench UI/keymap settings persisted in `~/.floatsuite/config/workbench.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkbenchFileConfig {
    #[serde(default = "default_keymap_preset")]
    pub keymap_preset: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_tabs: Vec<String>,
    /// Legacy `[browser]` table migrated into dedicated `~/.floatsuite/config/browser.toml`.
    #[serde(default, skip_serializing)]
    pub browser: crate::browser::BrowserFileConfig,
}

impl Default for WorkbenchFileConfig {
    fn default() -> Self {
        Self {
            keymap_preset: default_keymap_preset(),
            open_tabs: Vec::new(),
            browser: crate::browser::BrowserFileConfig::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

/// Parses human-friendly token counts such as `"1M"`, `"1.5m"`, `"384K"`, `"128,000"`, or `"0"`.
/// Returns `Some(0)` for empty input so blank fields represent "auto".
pub fn parse_token_count_input(raw: &str) -> Option<u64> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ',' | '_' | ' '))
        .collect();
    if cleaned.is_empty() {
        return Some(0);
    }
    let lower = cleaned.to_ascii_lowercase();
    let (num_str, mult): (&str, f64) = if let Some(s) = lower.strip_suffix('m') {
        (s, 1_000_000.0)
    } else if let Some(s) = lower.strip_suffix('k') {
        (s, 1_000.0)
    } else {
        (lower.as_str(), 1.0)
    };
    if num_str.is_empty() {
        return None;
    }
    if mult == 1.0 {
        return num_str.parse::<u64>().ok();
    }
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

/// Formats a token count concisely for editable inputs (`1_000_000` -> `"1M"`, `384_000` -> `"384K"`,
/// `0` -> `""`), preserving exact numbers when not an even `K`/`M` multiple.
pub fn format_token_count_short(tokens: u64) -> String {
    if tokens == 0 {
        return String::new();
    }
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        return format!("{}M", tokens / 1_000_000);
    }
    if tokens >= 1_000_000 && tokens.is_multiple_of(100_000) {
        return format!("{:.1}M", tokens as f64 / 1_000_000.0);
    }
    if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        return format!("{}K", tokens / 1_000);
    }
    tokens.to_string()
}

/// One reasoning effort tier mapping (e.g. logical level `"max"` -> API parameter `"max"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiReasoningTierMapping {
    pub level: String,
    pub api_value: String,
}

impl Default for AiReasoningTierMapping {
    fn default() -> Self {
        Self {
            level: "high".to_owned(),
            api_value: "high".to_owned(),
        }
    }
}

/// Per-model capability profile stored under `[[models]]` in `~/.floatsuite/config/ai.toml`.
///
/// Overrides `models.dev` auto-detection for custom gateways or brand-new models so context
/// window (`1M`), max output (`384K`), image input capability, and custom reasoning tier API
/// mappings are always accurate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiModelProfile {
    /// Exact model ID sent in API requests (e.g. `"auto/deepseek-v4.1-flash"`).
    pub id: String,
    /// Optional friendly display name shown in the UI (e.g. `"Deepseek-V4.1-Flash-Auto"`).
    pub name: String,
    /// Context window in tokens (`0` = fall back to global `context_window` / `models.dev`).
    pub context_window: u64,
    /// Max output tokens (`0` = fall back to global `max_tokens` / `models.dev` / Pi auto).
    pub max_output_tokens: u64,
    /// Whether this model accepts text input (defaults to `true`).
    #[serde(default = "default_true")]
    pub input_text: bool,
    /// Whether this model accepts image input (`image_url` multimodal attachments).
    #[serde(default = "default_true")]
    pub input_image: bool,
    /// Whether reasoning effort control is enabled for this model.
    #[serde(default)]
    pub reasoning_enabled: bool,
    /// Ordered `tier -> API value` mappings (e.g. `low->low`, `high->high`, `max->max`).
    #[serde(default)]
    pub reasoning_levels: Vec<AiReasoningTierMapping>,
}

impl Default for AiModelProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            context_window: 0,
            max_output_tokens: 0,
            input_text: true,
            input_image: true,
            reasoning_enabled: false,
            reasoning_levels: Vec::new(),
        }
    }
}

impl AiModelProfile {
    /// Standard default tier list seeded when a user enables reasoning levels on a custom model.
    pub fn default_reasoning_levels() -> Vec<AiReasoningTierMapping> {
        vec![
            AiReasoningTierMapping {
                level: "low".to_owned(),
                api_value: "low".to_owned(),
            },
            AiReasoningTierMapping {
                level: "high".to_owned(),
                api_value: "high".to_owned(),
            },
            AiReasoningTierMapping {
                level: "max".to_owned(),
                api_value: "max".to_owned(),
            },
        ]
    }

    /// Returns the friendly display name if non-empty, otherwise the model `id`.
    pub fn display_name(&self) -> &str {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            self.id.trim()
        } else {
            trimmed
        }
    }

    /// Resolves the logical UI reasoning tier (e.g. `"high"`, `"max"`) to the configured API
    /// parameter value. Returns `None` when reasoning is disabled on this profile or the tier is
    /// empty / `"none"`.
    pub fn resolve_reasoning_api_value(&self, ui_level: &str) -> Option<String> {
        let lvl = ui_level.trim();
        if lvl.is_empty() || lvl.eq_ignore_ascii_case("none") || !self.reasoning_enabled {
            return None;
        }
        if let Some(mapped) = self
            .reasoning_levels
            .iter()
            .find(|m| m.level.trim().eq_ignore_ascii_case(lvl))
        {
            let v = mapped.api_value.trim();
            if !v.is_empty() {
                return Some(v.to_owned());
            }
        }
        Some(lvl.to_owned())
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
    /// `0` means auto (use matching `models` profile -> `models.dev` context window).
    #[serde(default)]
    pub context_window: u64,
    /// `0` means auto (use matching `models` profile -> `models.dev` output limit -> Pi default).
    pub max_tokens: u64,
    /// Empty omits `temperature` from requests; numeric string (`"0.0"`–`"2.0"`) sends it.
    #[serde(default)]
    pub temperature: String,
    /// Empty omits `reasoning_effort` from chat requests.
    pub reasoning_effort: String,
    /// models.dev catalog endpoint used to auto-fill model metadata / reasoning levels;
    /// set to an empty string to disable.
    #[serde(default = "default_models_dev_url")]
    pub models_dev_url: String,
    /// Maximum consecutive Agent tool-calling rounds per assistant turn (`0` = unlimited,
    /// matching Pi; `1..=1000` sets an optional safety cap).
    #[serde(default = "default_ai_max_tool_rounds")]
    pub max_tool_rounds: usize,
    /// Automatic context compaction trigger threshold in percent of model context limit
    /// (`0` = disabled, `1..=95`, default `80`).
    #[serde(default = "default_ai_auto_compact_percent")]
    pub auto_compact_percent: u8,
    /// Custom per-model capability profiles (`[[models]]`) overriding `models.dev`.
    #[serde(default)]
    pub models: Vec<AiModelProfile>,
}

impl Default for AiFileConfig {
    fn default() -> Self {
        Self {
            base_url: default_ai_base_url(),
            api_key: String::new(),
            model: default_ai_model(),
            context_window: 0,
            max_tokens: 0,
            temperature: String::new(),
            reasoning_effort: String::new(),
            models_dev_url: default_models_dev_url(),
            max_tool_rounds: default_ai_max_tool_rounds(),
            auto_compact_percent: default_ai_auto_compact_percent(),
            models: Vec::new(),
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
    #[serde(default)]
    pub proxy_rules: ProxyRuntimeRules,
    pub open_tabs: Vec<String>,
    pub disabled_plugins: Vec<String>,
    #[serde(default = "default_plugin_registry_url")]
    pub plugin_registry_url: String,
    #[serde(default)]
    pub plugin_runtime: PluginRuntimeConfig,
    #[serde(default = "default_keymap_preset")]
    pub keymap_preset: String,
    #[serde(default)]
    pub browser: crate::browser::BrowserFileConfig,
    #[serde(default)]
    pub updates: crate::updater::UpdatesFileConfig,
    #[serde(default = "default_ai_base_url")]
    pub ai_base_url: String,
    #[serde(default)]
    pub ai_api_key: String,
    #[serde(default = "default_ai_model")]
    pub ai_model: String,
    #[serde(default)]
    pub ai_context_window: u64,
    #[serde(default)]
    pub ai_max_tokens: u64,
    #[serde(default)]
    pub ai_temperature: String,
    #[serde(default)]
    pub ai_reasoning_effort: String,
    #[serde(default = "default_models_dev_url")]
    pub ai_models_dev_url: String,
    #[serde(default = "default_ai_max_tool_rounds")]
    pub ai_max_tool_rounds: usize,
    #[serde(default = "default_ai_auto_compact_percent")]
    pub ai_auto_compact_percent: u8,
    #[serde(default)]
    pub ai_models: Vec<AiModelProfile>,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            intercept_on_start: false,
            strict_upstream_tls: false,
            proxy_rules: ProxyRuntimeRules::default(),
            open_tabs: Vec::new(),
            disabled_plugins: Vec::new(),
            plugin_registry_url: default_plugin_registry_url(),
            plugin_runtime: PluginRuntimeConfig::default(),
            keymap_preset: default_keymap_preset(),
            browser: crate::browser::BrowserFileConfig::default(),
            updates: crate::updater::UpdatesFileConfig::default(),
            ai_base_url: default_ai_base_url(),
            ai_api_key: String::new(),
            ai_model: default_ai_model(),
            ai_context_window: 0,
            ai_max_tokens: 0,
            ai_temperature: String::new(),
            ai_reasoning_effort: String::new(),
            ai_models_dev_url: default_models_dev_url(),
            ai_max_tool_rounds: default_ai_max_tool_rounds(),
            ai_auto_compact_percent: default_ai_auto_compact_percent(),
            ai_models: Vec::new(),
        }
    }
}

impl WorkspaceConfig {
    /// Finds a custom [`AiModelProfile`] matching `model_id` (case-insensitive exact match).
    pub fn find_ai_model_profile(&self, model_id: &str) -> Option<&AiModelProfile> {
        let needle = model_id.trim();
        if needle.is_empty() {
            return None;
        }
        self.ai_models
            .iter()
            .find(|p| p.id.trim().eq_ignore_ascii_case(needle))
    }
    fn proxy_file(&self) -> ProxyFileConfig {
        ProxyFileConfig {
            listen_addr: self.listen_addr.clone(),
            intercept_on_start: self.intercept_on_start,
            strict_upstream_tls: self.strict_upstream_tls,
            rules: self.proxy_rules.clone(),
        }
    }

    fn plugins_file(&self) -> PluginsFileConfig {
        PluginsFileConfig {
            disabled: self.disabled_plugins.clone(),
            registry_url: if self.plugin_registry_url.trim().is_empty() {
                default_plugin_registry_url()
            } else {
                self.plugin_registry_url.clone()
            },
            runtime: self.plugin_runtime.normalized(),
        }
    }

    fn workbench_file(&self) -> WorkbenchFileConfig {
        WorkbenchFileConfig {
            keymap_preset: self.keymap_preset.clone(),
            open_tabs: self.open_tabs.clone(),
            browser: crate::browser::BrowserFileConfig::default(),
        }
    }

    fn browser_file(&self) -> crate::browser::BrowserFileConfig {
        self.browser.clone()
    }

    fn updates_file(&self) -> crate::updater::UpdatesFileConfig {
        self.updates.normalized()
    }

    fn ai_file(&self) -> AiFileConfig {
        AiFileConfig {
            base_url: self.ai_base_url.clone(),
            api_key: self.ai_api_key.clone(),
            model: self.ai_model.clone(),
            context_window: self.ai_context_window,
            max_tokens: self.ai_max_tokens,
            temperature: self.ai_temperature.clone(),
            reasoning_effort: self.ai_reasoning_effort.clone(),
            models_dev_url: self.ai_models_dev_url.clone(),
            max_tool_rounds: self.ai_max_tool_rounds.min(1000),
            auto_compact_percent: self.ai_auto_compact_percent.min(95),
            models: self.ai_models.clone(),
        }
    }

    fn from_parts(
        proxy: ProxyFileConfig,
        plugins: PluginsFileConfig,
        workbench: WorkbenchFileConfig,
        browser: crate::browser::BrowserFileConfig,
        updates: crate::updater::UpdatesFileConfig,
        ai: AiFileConfig,
    ) -> Self {
        let effective_browser = if browser == crate::browser::BrowserFileConfig::default()
            && workbench.browser != crate::browser::BrowserFileConfig::default()
        {
            workbench.browser
        } else {
            browser
        };
        Self {
            listen_addr: proxy.listen_addr,
            intercept_on_start: proxy.intercept_on_start,
            strict_upstream_tls: proxy.strict_upstream_tls,
            proxy_rules: proxy.rules,
            open_tabs: workbench.open_tabs,
            disabled_plugins: plugins.disabled,
            plugin_registry_url: if plugins.registry_url.trim().is_empty() {
                default_plugin_registry_url()
            } else {
                plugins.registry_url
            },
            plugin_runtime: plugins.runtime.normalized(),
            keymap_preset: workbench.keymap_preset,
            browser: effective_browser,
            updates: updates.normalized(),
            ai_base_url: ai.base_url,
            ai_api_key: ai.api_key,
            ai_model: ai.model,
            ai_context_window: ai.context_window,
            ai_max_tokens: ai.max_tokens,
            ai_temperature: ai.temperature,
            ai_reasoning_effort: ai.reasoning_effort,
            ai_models_dev_url: ai.models_dev_url,
            ai_max_tool_rounds: ai.max_tool_rounds.min(1000),
            ai_auto_compact_percent: ai.auto_compact_percent.min(95),
            ai_models: ai.models,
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
            proxy_rules: if workspace.proxy_rules == def.proxy_rules {
                global.proxy_rules.clone()
            } else {
                workspace.proxy_rules.clone()
            },
            open_tabs: workspace.open_tabs.clone(),
            disabled_plugins,
            plugin_registry_url: pick_str(
                &workspace.plugin_registry_url,
                &global.plugin_registry_url,
                &def.plugin_registry_url,
            ),
            plugin_runtime: if workspace.plugin_runtime == def.plugin_runtime {
                global.plugin_runtime.normalized()
            } else {
                workspace.plugin_runtime.normalized()
            },
            keymap_preset: pick_str(
                &workspace.keymap_preset,
                &global.keymap_preset,
                &def.keymap_preset,
            ),
            browser: if workspace.browser == def.browser {
                global.browser.clone()
            } else {
                workspace.browser.clone()
            },
            updates: global.updates.normalized(),
            ai_base_url: pick_str(&workspace.ai_base_url, &global.ai_base_url, &def.ai_base_url),
            ai_api_key: if workspace.ai_api_key.trim().is_empty() {
                global.ai_api_key.clone()
            } else {
                workspace.ai_api_key.clone()
            },
            ai_model: pick_str(&workspace.ai_model, &global.ai_model, &def.ai_model),
            ai_context_window: if workspace.ai_context_window == 0 {
                global.ai_context_window
            } else {
                workspace.ai_context_window
            },
            ai_max_tokens: if workspace.ai_max_tokens == 0 {
                global.ai_max_tokens
            } else {
                workspace.ai_max_tokens
            },
            ai_temperature: if workspace.ai_temperature.trim().is_empty() {
                global.ai_temperature.clone()
            } else {
                workspace.ai_temperature.clone()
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
            ai_max_tool_rounds: if workspace.ai_max_tool_rounds == def.ai_max_tool_rounds {
                global.ai_max_tool_rounds.min(1000)
            } else {
                workspace.ai_max_tool_rounds.min(1000)
            },
            ai_auto_compact_percent: if workspace.ai_auto_compact_percent
                == def.ai_auto_compact_percent
            {
                global.ai_auto_compact_percent.min(95)
            } else {
                workspace.ai_auto_compact_percent.min(95)
            },
            ai_models: if workspace.ai_models.is_empty() {
                global.ai_models.clone()
            } else {
                workspace.ai_models.clone()
            },
        }
    }
}

/// Global user configuration directory (`~/.floatsuite` in production, isolated temp dir in tests).
///
/// Mirrors the `<workspace>/.floatsuite/` layout (`config/{ai,proxy,workbench,plugins}.toml`,
/// `plugins/`, `docs/PLUGIN_SDK.md`) so global settings, plugins, and built-in SDK docs are
/// first-class files mounted virtually in the sidebar without creating OS symlinks inside user
/// projects.
#[derive(Debug, Clone)]
pub struct GlobalConfigDir {
    pub root: PathBuf,
    pub config: WorkspaceConfig,
}

impl GlobalConfigDir {
    /// Opens or initializes the global `~/.floatsuite` directory, ensuring `config/*.toml`,
    /// `plugins/`, and `docs/PLUGIN_SDK.md` exist and stay up to date.
    pub fn open(root: PathBuf) -> Result<Self, WorkspaceError> {
        let cfg_dir = root.join(CONFIG_DIR);
        let docs_dir = root.join(DOCS_DIR);
        fs::create_dir_all(&cfg_dir)?;
        fs::create_dir_all(root.join(PLUGINS_DIR))?;
        fs::create_dir_all(root.join(PLUGIN_HOME_DIR))?;
        fs::create_dir_all(&docs_dir)?;

        // Seed built-in out-of-the-box global plugins (`codec.plugin`, `framework-fingerprint.plugin`)
        // on first launch without resurrecting deleted bundles or overwriting user edits.
        let _ = crate::builtin_plugins::seed_builtin_plugins(&root);

        for (filename, content) in [
            (PLUGIN_SDK_DOC_FILENAME, DEFAULT_PLUGIN_SDK_DOC_MD),
            (PLUGIN_UI_DESIGN_DOC_FILENAME, DEFAULT_PLUGIN_UI_DESIGN_DOC_MD),
            (TOML_UI_DOC_FILENAME, DEFAULT_TOML_UI_DOC_MD),
            (AGENT_TOOLS_DOC_FILENAME, DEFAULT_AGENT_TOOLS_DOC_MD),
        ] {
            let doc_path = docs_dir.join(filename);
            let needs_doc_sync = match fs::read(&doc_path) {
                Ok(existing) => existing != content.as_bytes(),
                Err(_) => true,
            };
            if needs_doc_sync {
                atomic_write(&doc_path, content.as_bytes())?;
            }
        }

        // Seed `~/.floatsuite/agents/` (`AGENTS.md`, `skills/`, `mcp.json`), migrating legacy
        // `~/.floatsuite/AGENTS.md` cleanly on upgrade without losing user customizations.
        let agents_dir = root.join(AGENTS_DIR);
        let skills_dir = agents_dir.join(SKILLS_DIR);
        fs::create_dir_all(&skills_dir)?;
        // Sync built-in Agent skills on every launch (overwriting stale built-in copies just like
        // `docs/*.md`), while never touching user-created skill directories, `AGENTS.md`, or `mcp.json`.
        for (skill_dir_name, content) in [
            (BUILTIN_PLUGIN_UI_SKILL_DIR, BUILTIN_SKILL_PLUGIN_UI_MD),
            (BUILTIN_PLUGIN_DEV_SKILL_DIR, BUILTIN_SKILL_PLUGIN_DEV_MD),
        ] {
            let builtin_skill_dir = skills_dir.join(skill_dir_name);
            let builtin_skill_path = builtin_skill_dir.join("SKILL.md");
            let needs_sync = match fs::read(&builtin_skill_path) {
                Ok(existing) => existing != content.as_bytes(),
                Err(_) => true,
            };
            if needs_sync {
                let _ = fs::create_dir_all(&builtin_skill_dir);
                let _ = atomic_write(&builtin_skill_path, content.as_bytes());
            }
        }
        let agents_md_path = agents_dir.join(AGENTS_MD_FILENAME);
        let legacy_agents_md_path = root.join(AGENTS_MD_FILENAME);
        if !agents_md_path.exists() {
            if legacy_agents_md_path.is_file() {
                if fs::rename(&legacy_agents_md_path, &agents_md_path).is_err()
                    && let Ok(bytes) = fs::read(&legacy_agents_md_path)
                {
                    let _ = atomic_write(&agents_md_path, &bytes);
                    let _ = fs::remove_file(&legacy_agents_md_path);
                }
            } else {
                let _ = atomic_write(&agents_md_path, DEFAULT_AGENTS_MD.as_bytes());
            }
        }
        let mcp_json_path = agents_dir.join(MCP_CONFIG_FILENAME);
        if !mcp_json_path.exists() {
            let _ = atomic_write(
                &mcp_json_path,
                crate::agent_resources::DEFAULT_MCP_JSON.as_bytes(),
            );
        }

        let proxy_path = cfg_dir.join(PROXY_CONFIG_FILENAME);
        let plugins_path = cfg_dir.join(PLUGINS_CONFIG_FILENAME);
        let browser_path = cfg_dir.join(BROWSER_CONFIG_FILENAME);
        let updates_path = cfg_dir.join(UPDATES_CONFIG_FILENAME);
        let workbench_path = cfg_dir.join(WORKBENCH_CONFIG_FILENAME);
        let ai_path = cfg_dir.join(AI_CONFIG_FILENAME);

        let proxy: ProxyFileConfig =
            read_or_create_toml_with_meta(&proxy_path, DEFAULT_PROXY_META_TOML)?;
        let plugins: PluginsFileConfig =
            read_or_create_toml_with_meta(&plugins_path, DEFAULT_PLUGINS_META_TOML)?;
        let workbench: WorkbenchFileConfig =
            read_or_create_toml_with_meta(&workbench_path, DEFAULT_WORKBENCH_META_TOML)?;
        // One-time seamless migration: if `browser.toml` does not exist yet and an earlier
        // `workbench.toml` carried a `[browser]` section, seed `browser.toml` with those values.
        let browser: crate::browser::BrowserFileConfig = if !browser_path.exists()
            && workbench.browser != crate::browser::BrowserFileConfig::default()
        {
            let serialized = serialize_toml_with_meta(
                &workbench.browser,
                DEFAULT_BROWSER_META_TOML,
                None,
            )?;
            atomic_write(&browser_path, serialized.as_bytes())?;
            workbench.browser.clone()
        } else {
            read_or_create_toml_with_meta(&browser_path, DEFAULT_BROWSER_META_TOML)?
        };
        let updates: crate::updater::UpdatesFileConfig =
            read_or_create_toml_with_meta(&updates_path, DEFAULT_UPDATES_META_TOML)?;
        let ai: AiFileConfig = read_or_create_toml_with_meta(&ai_path, DEFAULT_AI_META_TOML)?;
        let config = WorkspaceConfig::from_parts(proxy, plugins, workbench, browser, updates, ai);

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

    /// Returns the path to `<global_root>/plugin-home` (cross-workspace persistent per-plugin home
    /// root exposed to plugins via `floatsuite.home.*`).
    pub fn plugin_home_dir(&self) -> PathBuf {
        self.root.join(PLUGIN_HOME_DIR)
    }

    /// Returns the dedicated persistent home directory `<global_root>/plugin-home/<plugin-id>` for
    /// a specific plugin ID (sanitizing any unsafe characters).
    pub fn plugin_home_for(&self, plugin_id: &str) -> PathBuf {
        let safe: String = plugin_id
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe = if safe.is_empty() || safe == "." || safe == ".." {
            "plugin".to_owned()
        } else {
            safe
        };
        self.plugin_home_dir().join(safe)
    }

    /// Restores missing (or optionally factory-resets modified) built-in global plugins into
    /// `<global_root>/plugins/`.
    pub fn restore_builtin_plugins(
        &self,
        overwrite_modified: bool,
    ) -> Result<crate::builtin_plugins::RestoreReport, WorkspaceError> {
        crate::builtin_plugins::restore_builtin_plugins(&self.root, overwrite_modified)
    }

    /// Reports live installation status for all built-in global plugins.
    pub fn builtin_plugin_statuses(
        &self,
    ) -> Vec<(
        &'static crate::builtin_plugins::BuiltinPluginSpec,
        crate::builtin_plugins::BuiltinPluginStatus,
    )> {
        crate::builtin_plugins::builtin_plugin_statuses(&self.root)
    }

    /// Returns the path to `<global_root>/docs`.
    pub fn docs_dir(&self) -> PathBuf {
        self.root.join(DOCS_DIR)
    }

    /// Returns the path to `<global_root>/docs/PLUGIN_SDK.md`.
    pub fn plugin_sdk_doc_path(&self) -> PathBuf {
        self.docs_dir().join(PLUGIN_SDK_DOC_FILENAME)
    }

    /// Returns the path to `<global_root>/docs/TOML_UI.md`.
    pub fn toml_ui_doc_path(&self) -> PathBuf {
        self.docs_dir().join(TOML_UI_DOC_FILENAME)
    }

    /// Returns the path to `<global_root>/docs/AGENT_TOOLS.md`.
    pub fn agent_tools_doc_path(&self) -> PathBuf {
        self.docs_dir().join(AGENT_TOOLS_DOC_FILENAME)
    }

    /// Returns the path to `<global_root>/agents` (housing `AGENTS.md`, `skills/`, and `mcp.json`).
    pub fn agents_dir(&self) -> PathBuf {
        self.root.join(AGENTS_DIR)
    }

    /// Returns the path to `<global_root>/agents/skills` (user-level Agent Skills directory).
    pub fn agents_skills_dir(&self) -> PathBuf {
        self.agents_dir().join(SKILLS_DIR)
    }

    /// Returns the path to `<global_root>/agents/mcp.json` (user-level MCP server configuration).
    pub fn agents_mcp_path(&self) -> PathBuf {
        self.agents_dir().join(MCP_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/agents/AGENTS.md` (user-editable AI system rules).
    pub fn agents_md_path(&self) -> PathBuf {
        self.agents_dir().join(AGENTS_MD_FILENAME)
    }

    /// Reads the live `~/.floatsuite/agents/AGENTS.md` rules file, falling back to
    /// [`DEFAULT_AGENTS_MD`] when missing, unreadable, or blank.
    pub fn read_agents_md(&self) -> String {
        match fs::read_to_string(self.agents_md_path()) {
            Ok(text) if !text.trim().is_empty() => text,
            _ => DEFAULT_AGENTS_MD.to_owned(),
        }
    }

    /// Returns the path to `<global_root>/config/proxy.toml`.
    pub fn proxy_config_path(&self) -> PathBuf {
        self.config_dir().join(PROXY_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/plugins.toml`.
    pub fn plugins_config_path(&self) -> PathBuf {
        self.config_dir().join(PLUGINS_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/browser.toml`.
    pub fn browser_config_path(&self) -> PathBuf {
        self.config_dir().join(BROWSER_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/updates.toml`.
    pub fn updates_config_path(&self) -> PathBuf {
        self.config_dir().join(UPDATES_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/workbench.toml`.
    pub fn workbench_config_path(&self) -> PathBuf {
        self.config_dir().join(WORKBENCH_CONFIG_FILENAME)
    }

    /// Returns the path to `<global_root>/config/ai.toml`.
    pub fn ai_config_path(&self) -> PathBuf {
        self.config_dir().join(AI_CONFIG_FILENAME)
    }

    /// Returns whether `path` is a protected built-in global item (`~/.floatsuite`, `AGENTS.md`,
    /// `config`, `plugins`, `docs`, `docs/PLUGIN_SDK.md`, and the 6 built-in `config/*.toml` files).
    pub fn is_protected_path(&self, path: &Path) -> bool {
        let resolved = canonicalize_for_containment(path, false);
        self.protected_paths()
            .into_iter()
            .any(|p| paths_equal_protected(&resolved, &canonicalize_for_containment(&p, false)))
    }

    /// Returns all protected paths inside this global directory.
    pub fn protected_paths(&self) -> Vec<PathBuf> {
        vec![
            self.root.clone(),
            self.agents_dir(),
            self.agents_skills_dir(),
            self.agents_mcp_path(),
            self.agents_md_path(),
            self.config_dir(),
            self.plugins_dir(),
            self.docs_dir(),
            self.plugin_sdk_doc_path(),
            self.toml_ui_doc_path(),
            self.agent_tools_doc_path(),
            self.proxy_config_path(),
            self.plugins_config_path(),
            self.browser_config_path(),
            self.updates_config_path(),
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
        let browser: crate::browser::BrowserFileConfig =
            read_or_default_toml(&self.browser_config_path())?;
        let updates: crate::updater::UpdatesFileConfig =
            read_or_default_toml(&self.updates_config_path())?;
        let ai: AiFileConfig = read_or_default_toml(&self.ai_config_path())?;
        let next = WorkspaceConfig::from_parts(proxy, plugins, workbench, browser, updates, ai);
        self.config = next.clone();
        Ok(next)
    }

    /// Computes a lightweight metadata fingerprint over global `config/*.toml` files.
    pub fn config_mtime_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for path in [
            self.proxy_config_path(),
            self.plugins_config_path(),
            self.browser_config_path(),
            self.updates_config_path(),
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

    /// Persists `<global_root>/config/browser.toml` atomically.
    pub fn save_browser_config(&self) -> Result<(), WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.browser_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.browser_file(),
            DEFAULT_BROWSER_META_TOML,
            Some(&path),
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(())
    }

    /// Persists `<global_root>/config/updates.toml` atomically.
    pub fn save_updates_config(&self) -> Result<(), WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.updates_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.updates_file(),
            DEFAULT_UPDATES_META_TOML,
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

    /// Resets `<global_root>/config/browser.toml` on disk to its factory defaults.
    pub fn reset_browser_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.browser_config_path();
        let serialized = serialize_toml_with_meta(
            &crate::browser::BrowserFileConfig::default(),
            DEFAULT_BROWSER_META_TOML,
            None,
        )?;
        atomic_write(&path, serialized.as_bytes())?;
        Ok(path)
    }

    /// Resets `<global_root>/config/updates.toml` on disk to its factory defaults.
    pub fn reset_updates_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        fs::create_dir_all(self.config_dir())?;
        let path = self.updates_config_path();
        let serialized = serialize_toml_with_meta(
            &crate::updater::UpdatesFileConfig::default(),
            DEFAULT_UPDATES_META_TOML,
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
        scan_global_tree_at(&self.root)
    }

    fn ensure_within_global(&self, path: &Path) -> Result<(), WorkspaceError> {
        ensure_entry_within_root(&self.root, path)
    }

    fn ensure_dir_within_global(&self, dir: &Path) -> Result<(), WorkspaceError> {
        ensure_dir_within_root(&self.root, dir)
    }

    fn ensure_mutable_entry(&self, path: &Path) -> Result<(), WorkspaceError> {
        self.ensure_within_global(path)?;
        if self.is_protected_path(path) {
            return Err(WorkspaceError::ProtectedPath(path.to_path_buf()));
        }
        Ok(())
    }

    /// Creates a new file inside `parent_dir` (must be within `<global_root>`).
    /// Supports `/` nested relative paths (e.g. `sub/file.txt`), creating missing parent dirs.
    pub fn create_file_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let segments = validate_relative_entry_path(name)?;
        self.ensure_dir_within_global(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let mut dest = parent_dir.to_path_buf();
        for seg in &segments {
            dest.push(seg);
        }
        self.ensure_within_global(&dest)?;
        if let Some(parent) = dest.parent()
            && parent != parent_dir
        {
            fs::create_dir_all(parent)?;
            self.ensure_dir_within_global(parent)?;
        }
        let initial: std::borrow::Cow<'static, [u8]> =
            match dest.extension().and_then(|e| e.to_str()) {
                Some(e) if e.eq_ignore_ascii_case("http") => std::borrow::Cow::Borrowed(
                    b"# @target https://example.com:443\n# @auto-content-length true\nGET / HTTP/1.1\nHost: example.com\n\n",
                ),
                Some(e) if e.eq_ignore_ascii_case("ws") => std::borrow::Cow::Owned(
                    crate::ws_file::serialize_ws_file(&crate::ws_file::default_ws_file_doc())
                        .into_bytes(),
                ),
                _ => std::borrow::Cow::Borrowed(b""),
            };
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut f) => {
                if !initial.is_empty() {
                    f.write_all(&initial)?;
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
    /// Supports `/` nested relative paths (e.g. `a/b`).
    pub fn create_dir_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let segments = validate_relative_entry_path(name)?;
        self.ensure_dir_within_global(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let mut dest = parent_dir.to_path_buf();
        for seg in &segments {
            dest.push(seg);
        }
        self.ensure_within_global(&dest)?;
        if let Some(parent) = dest.parent()
            && parent != parent_dir
        {
            fs::create_dir_all(parent)?;
            self.ensure_dir_within_global(parent)?;
        }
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
        if self.is_protected_path(&dest) {
            return Err(WorkspaceError::ProtectedPath(dest));
        }
        if dest == src {
            return Ok(dest);
        }
        if fs::symlink_metadata(&dest).is_ok() && !is_case_only_same_entry(src, &dest) {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Moves a mutable file or directory within `<global_root>`.
    pub fn move_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_mutable_entry(src)?;
        self.ensure_dir_within_global(dest_dir)?;
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        let canon_src = canonicalize_for_containment(src, false);
        let canon_dest_dir = canonicalize_for_containment(dest_dir, true);
        let src_is_real_dir = fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_dir());
        if src_is_real_dir
            && (canon_dest_dir == canon_src || canon_dest_dir.starts_with(&canon_src))
        {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let file_name = src
            .file_name()
            .ok_or_else(|| WorkspaceError::InvalidName(src.display().to_string()))?;
        let dest = dest_dir.join(file_name);
        if self.is_protected_path(&dest) {
            return Err(WorkspaceError::ProtectedPath(dest));
        }
        if canonicalize_for_containment(&dest, false) == canon_src {
            return Ok(dest);
        }
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Copies a file or directory within `<global_root>`.
    pub fn copy_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_within_global(src)?;
        self.ensure_dir_within_global(dest_dir)?;
        if paths_equal_protected(
            &canonicalize_for_containment(src, false),
            &canonicalize_for_containment(&self.root, false),
        ) {
            return Err(WorkspaceError::ProtectedPath(src.to_path_buf()));
        }
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        let canon_src = canonicalize_for_containment(src, false);
        let canon_dest_dir = canonicalize_for_containment(dest_dir, true);
        let src_is_real_dir = fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_dir());
        if src_is_real_dir
            && (canon_dest_dir == canon_src || canon_dest_dir.starts_with(&canon_src))
        {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let dest = unique_copy_destination(src, dest_dir)?;
        copy_recursive(src, &dest)?;
        Ok(dest)
    }

    /// Deletes a mutable file or directory inside `<global_root>`.
    ///
    /// Symlinks are unlinked directly without ever descending into their target.
    pub fn delete_entry(&self, target: &Path) -> Result<(), WorkspaceError> {
        self.ensure_mutable_entry(target)?;
        if is_path_symlink(target) {
            remove_symlink_only(target)?;
        } else if target.is_dir() {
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
    pub is_symlink: bool,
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

/// Persisted list of user-trusted workspaces stored in `<config_dir>/trusted-workspaces.json`.
///
/// Plugins are never loaded or executed until the active workspace root is present here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedWorkspaces {
    pub paths: Vec<PathBuf>,
}

/// Persisted per-workspace pinned sidebar entries stored in `<config_dir>/sidebar-pins.json`.
///
/// Workspaces without an explicit saved list default to pinning `.floatsuite/history.flow`,
/// `.floatsuite/stream.proxy`, and `.floatsuite/data.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarPins {
    pub workspaces: BTreeMap<String, Vec<PathBuf>>,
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
    /// Opens an existing folder as a FloatSuite workspace, creating `.floatsuite/plugins/`,
    /// `.floatsuite/repeater/`, and `.floatsuite/stream.proxy` if they do not yet exist.
    ///
    /// Configuration lives globally in `~/.floatsuite/config/`; project workspaces do not
    /// auto-create `.floatsuite/config/`.
    pub fn open(root: PathBuf) -> Result<Self, WorkspaceError> {
        if !root.is_dir() {
            return Err(WorkspaceError::NotADirectory(root));
        }

        let meta_dir = root.join(WORKSPACE_META_DIR);
        let legacy_rep_dir = meta_dir.join(LEGACY_REPEATER_DIR);
        let requests_dir = meta_dir.join(REPEATER_DIR);
        if legacy_rep_dir.is_dir() && !requests_dir.exists() {
            let _ = fs::rename(&legacy_rep_dir, &requests_dir);
        }
        fs::create_dir_all(&requests_dir)?;
        fs::create_dir_all(meta_dir.join(CHAT_DIR))?;
        fs::create_dir_all(meta_dir.join(CONF_DIR))?;
        fs::create_dir_all(meta_dir.join(PLUGINS_DIR))?;
        fs::create_dir_all(meta_dir.join(DATA_DIR))?;
        fs::create_dir_all(meta_dir.join(SITE_DIR))?;
        migrate_legacy_history_db(&meta_dir)?;

        let site_scope_path = meta_dir.join(SITE_DIR).join(crate::site::SITE_SCOPE_FILENAME);
        if !site_scope_path.exists() {
            let _ = atomic_write(
                &site_scope_path,
                crate::site::DEFAULT_SITE_SCOPE_TOML.as_bytes(),
            );
        } else if let Ok(existing) = fs::read_to_string(&site_scope_path) {
            if existing.contains("mode = \"in_scope\"")
                && existing.contains("include = []")
                && existing.contains("ignore_static = true")
                && existing.contains("*.googleapis.com")
            {
                // Upgrade untouched initial draft scope.toml to the default record-all policy.
                let _ = atomic_write(
                    &site_scope_path,
                    crate::site::DEFAULT_SITE_SCOPE_TOML.as_bytes(),
                );
            } else if existing.contains("\"all | 全部自动收录\"") {
                // Fix reversed `"value | label"` segmented option metadata in existing workspaces
                // without touching any user-configured scope values.
                let patched = existing
                    .replace("\"all | 全部自动收录\"", "\"全部自动收录 | all\"")
                    .replace("\"in_scope | 仅 Scope 内\"", "\"仅 Scope 内 | in_scope\"")
                    .replace("\"manual | 仅手动收录\"", "\"仅手动收录 | manual\"");
                let _ = atomic_write(&site_scope_path, patched.as_bytes());
            }
        }

        let config = WorkspaceConfig::default();

        let stream_proxy_path = meta_dir.join(STREAM_PROXY_FILENAME);
        if !stream_proxy_path.exists() {
            let _ = atomic_write(&stream_proxy_path, DEFAULT_STREAM_PROXY_CONTENT.as_bytes());
        } else if let Ok(existing) = fs::read_to_string(&stream_proxy_path)
            && (existing.trim().is_empty() || existing == LEGACY_STREAM_PROXY_CONTENT)
        {
            // Upgrade the old placeholder comment to the renderable usage template.
            let _ = atomic_write(&stream_proxy_path, DEFAULT_STREAM_PROXY_CONTENT.as_bytes());
        }

        let console_browser_path = meta_dir.join(CONSOLE_BROWSER_FILENAME);
        if !console_browser_path.exists() {
            let default_console =
                serialize_browser_console_file(&BrowserConsoleWorkspaceFile::default());
            let _ = atomic_write(&console_browser_path, default_console.as_bytes());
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

    /// Returns the path to `<root>/.floatsuite/config/browser.toml`.
    pub fn browser_config_path(&self) -> PathBuf {
        self.config_dir().join(BROWSER_CONFIG_FILENAME)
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

    /// Returns the path to `<root>/.floatsuite/chat` (JSONL `.chat` AI conversation files).
    pub fn chat_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(CHAT_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/plugins`.
    pub fn plugins_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(PLUGINS_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/history.flow`.
    pub fn history_db_path(&self) -> PathBuf {
        self.floatsuite_dir().join(HISTORY_DB_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/conf` (workspace-local preferences & session).
    pub fn conf_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(CONF_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/conf/sidebar-pins.json`.
    pub fn sidebar_pins_path(&self) -> PathBuf {
        self.conf_dir().join(SIDEBAR_PINS_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/data` (per-plugin isolated storage folders).
    pub fn data_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(DATA_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/site` (URI-nested Site Map directory tree).
    pub fn site_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(SITE_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/site/scope.toml`.
    pub fn site_scope_path(&self) -> PathBuf {
        self.site_dir().join(crate::site::SITE_SCOPE_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/stream.proxy`.
    pub fn stream_proxy_path(&self) -> PathBuf {
        self.floatsuite_dir().join(STREAM_PROXY_FILENAME)
    }

    /// Returns the path to `<root>/.floatsuite/console.browser`.
    pub fn console_browser_path(&self) -> PathBuf {
        self.floatsuite_dir().join(CONSOLE_BROWSER_FILENAME)
    }

    /// Reads `<root>/.floatsuite/console.browser`, falling back to defaults on missing/invalid TOML.
    pub fn read_console_browser_config(&self) -> BrowserConsoleWorkspaceFile {
        match fs::read_to_string(self.console_browser_path()) {
            Ok(raw) if !raw.trim().is_empty() => {
                toml::from_str(&raw).unwrap_or_default()
            }
            _ => BrowserConsoleWorkspaceFile::default(),
        }
    }

    /// Persists `<root>/.floatsuite/console.browser` atomically.
    pub fn save_console_browser_config(
        &self,
        cfg: &BrowserConsoleWorkspaceFile,
    ) -> Result<(), WorkspaceError> {
        let serialized = serialize_browser_console_file(cfg);
        atomic_write(&self.console_browser_path(), serialized.as_bytes())?;
        Ok(())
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
        let browser: crate::browser::BrowserFileConfig =
            read_or_default_toml(&self.browser_config_path())?;
        let ai: AiFileConfig = read_or_default_toml(&self.ai_config_path())?;
        let next = WorkspaceConfig::from_parts(
            proxy,
            plugins,
            workbench,
            browser,
            crate::updater::UpdatesFileConfig::default(),
            ai,
        );
        self.config = next.clone();
        Ok(next)
    }

    /// Computes a lightweight metadata fingerprint over the config files for external hot-reload.
    pub fn config_mtime_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for path in [
            self.proxy_config_path(),
            self.plugins_config_path(),
            self.browser_config_path(),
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

    /// Persists only `<root>/.floatsuite/config/browser.toml` atomically (preserving custom `[_meta]`).
    pub fn save_browser_config(&self) -> Result<(), WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.browser_config_path();
        let serialized = serialize_toml_with_meta(
            &self.config.browser_file(),
            DEFAULT_BROWSER_META_TOML,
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

    /// Resets `<root>/.floatsuite/config/browser.toml` on disk to its default values and `[_meta]`.
    pub fn reset_browser_config_file(&self) -> Result<PathBuf, WorkspaceError> {
        let cfg_dir = self.config_dir();
        fs::create_dir_all(&cfg_dir)?;
        let path = self.browser_config_path();
        let serialized = serialize_toml_with_meta(
            &crate::browser::BrowserFileConfig::default(),
            DEFAULT_BROWSER_META_TOML,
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
        self.save_browser_config()?;
        self.save_workbench_config()?;
        self.save_ai_config()?;
        Ok(())
    }

    /// Generates the minimal standard `package.json` for a newly scaffolded `.plugin/` bundle.
    pub fn default_plugin_package_json(pkg_name: &str) -> String {
        let safe_name: String = pkg_name
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let safe_name = safe_name.trim_matches('-');
        let safe_name = if safe_name.is_empty() {
            "floatsuite-plugin"
        } else {
            safe_name
        };
        serde_json::to_string_pretty(&serde_json::json!({
            "name": safe_name,
            "version": "0.1.0",
            "private": true,
            "type": "module",
            "main": "./index.js"
        }))
        .unwrap_or_else(|_| {
            "{\n  \"name\": \"floatsuite-plugin\",\n  \"version\": \"0.1.0\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"main\": \"./index.js\"\n}".to_owned()
        }) + "\n"
    }

    /// Writes a minimal standard `.plugin/` directory bundle (`<stem>.plugin/{package.json,index.js}`)
    /// into `<root>/.floatsuite/plugins/`, normalizing any `.js`/`.plugin`/bare input name and
    /// avoiding overwrites (`name-2.plugin/`, ...).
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
        let pkg_name = dest
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(stem);
        let pkg_path = dest.join("package.json");
        if !pkg_path.exists() {
            fs::write(&pkg_path, Self::default_plugin_package_json(pkg_name).as_bytes())?;
        }
        let entry = dest.join("index.js");
        fs::write(&entry, source.as_bytes())?;
        Ok(entry)
    }

    /// Recursively scans `<root>/.floatsuite` as a single root node for the top sidebar section,
    /// hiding transient SQLite WAL/SHM/journal and atomic-write temp files.
    pub fn scan_floatsuite_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        scan_floatsuite_tree_at(&self.root)
    }

    /// Recursively scans the workspace directory tree, excluding build/VCS/internal folders.
    pub fn scan_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        scan_workspace_tree_at(&self.root)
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
    /// Supports `/` nested relative paths (e.g. `api/login.http`), creating missing parent dirs.
    /// If `name` ends with `.http`, initializes it with a minimal valid HTTP template.
    pub fn create_file_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let segments = validate_relative_entry_path(name)?;
        self.ensure_dir_within_workspace(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let mut dest = parent_dir.to_path_buf();
        for seg in &segments {
            dest.push(seg);
        }
        self.ensure_within_workspace(&dest)?;
        if let Some(parent) = dest.parent()
            && parent != parent_dir
        {
            fs::create_dir_all(parent)?;
            self.ensure_dir_within_workspace(parent)?;
        }
        let initial: std::borrow::Cow<'static, [u8]> =
            match dest.extension().and_then(|e| e.to_str()) {
                Some(e) if e.eq_ignore_ascii_case("http") => std::borrow::Cow::Borrowed(
                    b"# @target https://example.com:443\n# @auto-content-length true\nGET / HTTP/1.1\nHost: example.com\n\n",
                ),
                Some(e) if e.eq_ignore_ascii_case("ws") => std::borrow::Cow::Owned(
                    crate::ws_file::serialize_ws_file(&crate::ws_file::default_ws_file_doc())
                        .into_bytes(),
                ),
                _ => std::borrow::Cow::Borrowed(b""),
            };
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut f) => {
                if !initial.is_empty() {
                    f.write_all(&initial)?;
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
    /// Supports `/` nested relative paths (e.g. `scripts/recon`).
    pub fn create_dir_in(
        &self,
        parent_dir: &Path,
        name: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let segments = validate_relative_entry_path(name)?;
        self.ensure_dir_within_workspace(parent_dir)?;
        if !parent_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(parent_dir.to_path_buf()));
        }
        let mut dest = parent_dir.to_path_buf();
        for seg in &segments {
            dest.push(seg);
        }
        self.ensure_within_workspace(&dest)?;
        if let Some(parent) = dest.parent()
            && parent != parent_dir
        {
            fs::create_dir_all(parent)?;
            self.ensure_dir_within_workspace(parent)?;
        }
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
        if self.is_protected_path(&dest) {
            return Err(WorkspaceError::ProtectedPath(dest));
        }
        if dest == src {
            return Ok(dest);
        }
        if fs::symlink_metadata(&dest).is_ok() && !is_case_only_same_entry(src, &dest) {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Moves a file or directory into `dest_dir`.
    pub fn move_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_mutable_entry(src)?;
        self.ensure_dir_within_workspace(dest_dir)?;
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        let canon_src = canonicalize_for_containment(src, false);
        let canon_dest_dir = canonicalize_for_containment(dest_dir, true);
        let src_is_real_dir = fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_dir());
        if src_is_real_dir
            && (canon_dest_dir == canon_src || canon_dest_dir.starts_with(&canon_src))
        {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let file_name = src
            .file_name()
            .ok_or_else(|| WorkspaceError::InvalidName(src.display().to_string()))?;
        let dest = dest_dir.join(file_name);
        if self.is_protected_path(&dest) {
            return Err(WorkspaceError::ProtectedPath(dest));
        }
        if canonicalize_for_containment(&dest, false) == canon_src {
            return Ok(dest);
        }
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(WorkspaceError::AlreadyExists(dest));
        }
        fs::rename(src, &dest)?;
        Ok(dest)
    }

    /// Copies a file or directory recursively into `dest_dir`, deduplicating names on collision.
    pub fn copy_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        self.ensure_within_workspace(src)?;
        self.ensure_dir_within_workspace(dest_dir)?;
        let canon_src = canonicalize_for_containment(src, false);
        if [
            self.root.clone(),
            self.floatsuite_dir(),
            self.config_dir(),
            self.data_dir(),
            self.history_db_path(),
            self.stream_proxy_path(),
            self.console_browser_path(),
        ]
        .into_iter()
        .any(|p| paths_equal_protected(&canon_src, &canonicalize_for_containment(&p, false)))
        {
            return Err(WorkspaceError::ProtectedPath(src.to_path_buf()));
        }
        if !dest_dir.is_dir() {
            return Err(WorkspaceError::NotADirectory(dest_dir.to_path_buf()));
        }
        let canon_dest_dir = canonicalize_for_containment(dest_dir, true);
        let src_is_real_dir = fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_dir());
        if src_is_real_dir
            && (canon_dest_dir == canon_src || canon_dest_dir.starts_with(&canon_src))
        {
            return Err(WorkspaceError::InvalidMoveTarget(dest_dir.to_path_buf()));
        }
        let dest = unique_copy_destination(src, dest_dir)?;
        copy_recursive(src, &dest)?;
        Ok(dest)
    }

    /// Deletes a file or directory inside the workspace (protecting root, `.floatsuite`, and `history.flow`).
    ///
    /// Symlinks (such as linked global `.plugin/` bundles) are unlinked directly without ever
    /// modifying or removing their target directory.
    pub fn delete_entry(&self, target: &Path) -> Result<(), WorkspaceError> {
        self.ensure_mutable_entry(target)?;
        if is_path_symlink(target) {
            remove_symlink_only(target)?;
        } else if target.is_dir() {
            fs::remove_dir_all(target)?;
        } else if target.exists() {
            fs::remove_file(target)?;
        }
        Ok(())
    }

    /// Enables a global `.plugin/` bundle in this workspace by creating a directory symlink
    /// (or NTFS directory junction on Windows without Developer Mode) inside
    /// `<workspace>/.floatsuite/plugins/<name>.plugin`.
    pub fn link_global_plugin(&self, global_bundle: &Path) -> Result<PathBuf, WorkspaceError> {
        if !global_bundle.is_dir() {
            return Err(WorkspaceError::NotADirectory(global_bundle.to_path_buf()));
        }
        let file_name = global_bundle
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| n.to_ascii_lowercase().ends_with(".plugin"))
            .ok_or_else(|| WorkspaceError::InvalidName(global_bundle.display().to_string()))?;

        let plugins_dir = self.plugins_dir();
        fs::create_dir_all(&plugins_dir)?;
        let link_path = plugins_dir.join(file_name);
        let canon_target = fs::canonicalize(global_bundle).unwrap_or_else(|_| global_bundle.to_path_buf());

        if fs::symlink_metadata(&link_path).is_ok() {
            if is_path_symlink(&link_path) {
                let existing_target = fs::canonicalize(&link_path).ok();
                if existing_target.as_deref() == Some(canon_target.as_path()) {
                    return Ok(link_path);
                }
            }
            return Err(WorkspaceError::AlreadyExists(link_path));
        }

        create_dir_link(&canon_target, &link_path)?;
        Ok(link_path)
    }

    /// Disables a symlinked global plugin in this workspace by removing ONLY the symlink inside
    /// `<workspace>/.floatsuite/plugins/<bundle_name>`.
    ///
    /// Returns `Ok(true)` if a symlink was removed, `Ok(false)` if no symlink existed at that path,
    /// and never deletes a real local plugin directory.
    pub fn unlink_global_plugin(&self, bundle_name: &str) -> Result<bool, WorkspaceError> {
        let name = validate_entry_name(bundle_name)?;
        let link_path = self.plugins_dir().join(name);
        if fs::symlink_metadata(&link_path).is_err() {
            return Ok(false);
        }
        if !is_path_symlink(&link_path) {
            return Err(WorkspaceError::ProtectedPath(link_path));
        }
        remove_symlink_only(&link_path)?;
        Ok(true)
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
    /// metadata directories `config`/`plugins`/`repeater`/`chat`/`data`, `history.flow`, or `stream.proxy`).
    pub fn is_protected_path(&self, path: &Path) -> bool {
        let resolved = canonicalize_for_containment(path, false);
        [
            self.root.clone(),
            self.floatsuite_dir(),
            self.config_dir(),
            self.plugins_dir(),
            self.repeater_dir(),
            self.chat_dir(),
            self.data_dir(),
            self.site_dir(),
            self.site_scope_path(),
            self.history_db_path(),
            self.stream_proxy_path(),
            self.console_browser_path(),
        ]
        .into_iter()
        .any(|p| paths_equal_protected(&resolved, &canonicalize_for_containment(&p, false)))
    }

    fn ensure_within_workspace(&self, path: &Path) -> Result<(), WorkspaceError> {
        ensure_entry_within_root(&self.root, path)
    }

    fn ensure_dir_within_workspace(&self, dir: &Path) -> Result<(), WorkspaceError> {
        ensure_dir_within_root(&self.root, dir)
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
        // Parse TOML into a `toml::Table` once (avoiding double-parsing every config file on startup),
        // then deserialize `T` directly from the parsed table.
        let mut raw_tbl: toml::Table = toml::from_str(&content)?;
        let has_legacy = raw_tbl.contains_key("_meta");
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
        // Also upgrade earlier built-in proxy.toml files that only had `proxy` + `ca` groups
        // so the new Burp-style proxy rule groups appear automatically without losing values.
        let is_pre_burp_proxy_builtin = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == PROXY_CONFIG_FILENAME)
            && raw_tbl
                .get("meta")
                .and_then(toml::Value::as_table)
                .and_then(|m| m.get("title"))
                .and_then(toml::Value::as_str)
                == Some("代理与 TLS")
            && !raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("groups"))
                .and_then(toml::Value::as_table)
                .is_some_and(|g| g.contains_key("upstream") && g.contains_key("downstream"));
        // Also upgrade earlier built-in plugins.toml files that lacked `[runtime]` pool/timeout
        // groups so users immediately get editable worker-pool & timeout controls without losing
        // their existing `disabled` list.
        let is_plugins_file = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == PLUGINS_CONFIG_FILENAME);
        let is_pre_runtime_plugins_builtin = is_plugins_file
            && raw_tbl
                .get("meta")
                .and_then(toml::Value::as_table)
                .and_then(|m| m.get("title"))
                .and_then(toml::Value::as_str)
                .is_some_and(|t| matches!(t, "插件控制" | "插件启用控制"))
            && !raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("groups"))
                .and_then(toml::Value::as_table)
                .is_some_and(|g| {
                    g.contains_key("runtime_pools") && g.contains_key("runtime_security")
                });
        let is_missing_runtime_plugins = is_plugins_file
            && !raw_tbl
                .get("runtime")
                .and_then(toml::Value::as_table)
                .is_some_and(|rt| rt.contains_key("allow_exec"));
        // Also upgrade earlier built-in ai.toml files that lacked the `agent_context` group
        // or `max_tool_rounds` / `auto_compact_percent` keys without touching user credentials.
        let is_ai_file = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == AI_CONFIG_FILENAME);
        let is_pre_agent_ai_builtin = is_ai_file
            && raw_tbl
                .get("meta")
                .and_then(toml::Value::as_table)
                .and_then(|m| m.get("title"))
                .and_then(toml::Value::as_str)
                .is_some_and(|t| matches!(t, "AI 助手" | "AI 助手配置"))
            && !raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("groups"))
                .and_then(toml::Value::as_table)
                .is_some_and(|g| g.contains_key("agent_context"));
        let is_pre_model_profiles_ai_builtin = is_ai_file
            && raw_tbl
                .get("meta")
                .and_then(toml::Value::as_table)
                .and_then(|m| m.get("title"))
                .and_then(toml::Value::as_str)
                .is_some_and(|t| matches!(t, "AI 助手" | "AI 助手配置"))
            && !raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("groups"))
                .and_then(toml::Value::as_table)
                .is_some_and(|g| g.contains_key("model_profiles"));
        let is_legacy_capped_ai_rounds = is_ai_file
            && raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("fields"))
                .and_then(toml::Value::as_table)
                .and_then(|f| f.get("max_tool_rounds"))
                .and_then(toml::Value::as_table)
                .and_then(|fld| fld.get("min"))
                .and_then(toml::Value::as_integer)
                == Some(1);
        let is_missing_ai_agent_keys = is_ai_file
            && (!raw_tbl.contains_key("max_tool_rounds")
                || !raw_tbl.contains_key("auto_compact_percent")
                || !raw_tbl.contains_key("context_window")
                || !raw_tbl.contains_key("temperature"));
        let is_legacy_workbench_with_browser_slot = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == WORKBENCH_CONFIG_FILENAME)
            && raw_tbl
                .get("meta")
                .and_then(toml::Value::as_table)
                .and_then(|m| m.get("title"))
                .and_then(toml::Value::as_str)
                == Some("工作台与快捷键")
            && raw_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("groups"))
                .and_then(toml::Value::as_table)
                .is_some_and(|g| g.contains_key("browser"));
        let needs_builtin_upgrade = is_pre_groups_builtin
            || is_pre_burp_proxy_builtin
            || is_pre_runtime_plugins_builtin
            || is_pre_agent_ai_builtin
            || is_pre_model_profiles_ai_builtin
            || is_legacy_capped_ai_rounds
            || is_legacy_workbench_with_browser_slot;
        let needs_rewrite = has_legacy
            || !has_meta
            || !has_layout
            || needs_builtin_upgrade
            || is_missing_runtime_plugins
            || is_missing_ai_agent_keys;

        if !needs_rewrite {
            return Ok(toml::Value::Table(raw_tbl).try_into()?);
        }

        // Validate schema against the existing file before mutating or rewriting on disk.
        let mut parsed: T = toml::Value::Table(raw_tbl.clone()).try_into()?;
        raw_tbl.remove("_meta");
        if let Ok(mut default_doc) = toml::from_str::<toml::Table>(default_meta_toml) {
            if (!has_meta || needs_builtin_upgrade)
                && let Some(v) = default_doc.remove("meta")
            {
                raw_tbl.insert("meta".to_owned(), v);
            }
            if (!has_layout || needs_builtin_upgrade)
                && let Some(v) = default_doc.remove("layout")
            {
                raw_tbl.insert("layout".to_owned(), v);
            }
            if is_plugins_file
                && let Ok(toml::Value::Table(default_val_tbl)) =
                    toml::Value::try_from(T::default())
                && let Some(runtime_val) = default_val_tbl.get("runtime")
            {
                match raw_tbl.get_mut("runtime") {
                    Some(toml::Value::Table(existing_rt)) => {
                        if let toml::Value::Table(def_rt) = runtime_val {
                            for (k, v) in def_rt {
                                existing_rt.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                    }
                    _ => {
                        raw_tbl.insert("runtime".to_owned(), runtime_val.clone());
                    }
                }
            }
            if is_ai_file
                && let Ok(toml::Value::Table(default_val_tbl)) =
                    toml::Value::try_from(T::default())
            {
                // Migrate untouched historical factory defaults (40 / 100) from the old
                // min=1 schema to 0 (unlimited, matching Pi) while preserving any custom cap.
                if is_legacy_capped_ai_rounds
                    && raw_tbl
                        .get("max_tool_rounds")
                        .and_then(toml::Value::as_integer)
                        .is_some_and(|v| matches!(v, 40 | 100))
                {
                    raw_tbl.insert("max_tool_rounds".to_owned(), toml::Value::Integer(0));
                }
                for key in [
                    "context_window",
                    "temperature",
                    "max_tool_rounds",
                    "auto_compact_percent",
                ] {
                    if let Some(val) = default_val_tbl.get(key) {
                        raw_tbl
                            .entry(key.to_owned())
                            .or_insert_with(|| val.clone());
                    }
                }
            }
            if let Ok(updated) = toml::to_string_pretty(&raw_tbl) {
                let _ = atomic_write(path, updated.as_bytes());
                if is_legacy_capped_ai_rounds
                    && let Ok(reparsed) = toml::Value::Table(raw_tbl).try_into()
                {
                    parsed = reparsed;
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

fn validate_relative_entry_path(raw: &str) -> Result<Vec<&str>, WorkspaceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(WorkspaceError::InvalidName(raw.to_string()));
    }
    let mut segments = Vec::new();
    for part in trimmed.split('/') {
        let seg = validate_entry_name(part)?;
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(WorkspaceError::InvalidName(raw.to_string()));
    }
    Ok(segments)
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

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            std::path::Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn canonicalize_deepest_existing(path: &Path) -> PathBuf {
    let norm = normalize_lexical(path);
    if let Ok(canon) = fs::canonicalize(&norm) {
        return canon;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = norm.as_path();
    while let Some(name) = cur.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut out = canon_parent;
            for seg in missing.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        cur = parent;
    }
    norm
}

/// Resolves `path` for containment/protected-path comparisons.
///
/// When `follow_final_symlink` is `false`, parent directories are canonicalized while preserving
/// the final path component so symlinks living *inside* the workspace (e.g. linked global plugins)
/// are still recognized as residing in their parent directory rather than in their target.
fn canonicalize_for_containment(path: &Path, follow_final_symlink: bool) -> PathBuf {
    let norm = normalize_lexical(path);
    if follow_final_symlink {
        return canonicalize_deepest_existing(&norm);
    }
    if let (Some(parent), Some(name)) = (norm.parent(), norm.file_name())
        && !parent.as_os_str().is_empty()
    {
        let canon_parent = canonicalize_deepest_existing(parent);
        return canon_parent.join(name);
    }
    canonicalize_deepest_existing(&norm)
}

fn paths_equal_protected(a: &Path, b: &Path) -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        a == b
    }
}

fn ensure_entry_within_root(root: &Path, path: &Path) -> Result<(), WorkspaceError> {
    let canon_root = canonicalize_deepest_existing(root);
    let resolved = canonicalize_for_containment(path, false);
    if !(resolved == canon_root || resolved.starts_with(&canon_root)) {
        return Err(WorkspaceError::OutsideWorkspace(path.to_path_buf()));
    }
    Ok(())
}

fn ensure_dir_within_root(root: &Path, dir: &Path) -> Result<(), WorkspaceError> {
    let canon_root = canonicalize_deepest_existing(root);
    let resolved = canonicalize_for_containment(dir, true);
    if !(resolved == canon_root || resolved.starts_with(&canon_root)) {
        return Err(WorkspaceError::OutsideWorkspace(dir.to_path_buf()));
    }
    Ok(())
}

/// Detects whether `src` and `dest` are the exact same directory entry differing only by filename
/// casing (so case-only renames like `foo.http` -> `Foo.http` succeed on case-insensitive APFS/NTFS
/// without overwriting distinct hard links or dangling symlinks).
fn is_case_only_same_entry(src: &Path, dest: &Path) -> bool {
    if src.parent() != dest.parent() {
        return false;
    }
    let (Some(src_name), Some(dest_name)) = (src.file_name(), dest.file_name()) else {
        return false;
    };
    if src_name == dest_name {
        return false;
    }
    if src_name.to_string_lossy().to_lowercase() != dest_name.to_string_lossy().to_lowercase() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(src), fs::symlink_metadata(dest)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        fs::symlink_metadata(src).is_ok() && fs::symlink_metadata(dest).is_ok()
    }
}

fn copy_recursive(src: &Path, dest: &Path) -> Result<(), std::io::Error> {
    copy_recursive_inner(src, dest, true)
}

fn copy_recursive_inner(src: &Path, dest: &Path, is_root: bool) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() || is_path_symlink(src) {
        if is_root {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to copy symlink: {}", src.display()),
            ));
        }
        // Never descend into or dereference symlinks inside copied directories (prevents
        // symlink loops and external filesystem exfiltration).
        return Ok(());
    }
    if meta.file_type().is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dest = dest.join(entry.file_name());
            copy_recursive_inner(&child_src, &child_dest, false)?;
        }
    } else if meta.file_type().is_file() {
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
        || name.contains(".floatsuite-tmp-")
}

fn scan_floatsuite_dir_recursive(
    dir: &Path,
    depth: usize,
) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    if depth > 14 {
        return Ok(Vec::new());
    }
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
        let is_symlink = file_type.is_symlink() || is_path_symlink(&path);
        let is_dir = if is_symlink {
            // Follow `.plugin/` directory symlinks inside `.floatsuite/` (e.g. linked global
            // plugins) while avoiding arbitrary symlink cycles elsewhere.
            name.to_ascii_lowercase().ends_with(".plugin") && path.is_dir()
        } else {
            file_type.is_dir()
        };
        if is_dir && matches!(name.as_str(), ".git" | "node_modules") {
            continue;
        }
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_floatsuite_dir_recursive(&path, depth + 1).unwrap_or_default()
        } else {
            Vec::new()
        };

        nodes.push(FileTreeNode {
            name,
            path,
            is_dir,
            is_http_file,
            is_symlink,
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

/// Standalone read-only scanner for a workspace root directory (bounded to
/// [`MAX_WORKSPACE_SCAN_DEPTH`]) without any [`Workspace::open`] disk-write side effects.
pub fn scan_workspace_tree_at(root: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    scan_dir_recursive(root, 0)
}

/// Standalone read-only scanner for `<root>/.floatsuite` without any [`Workspace::open`]
/// directory-creation or config-read side effects.
pub fn scan_floatsuite_tree_at(root: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    let meta_dir = root.join(WORKSPACE_META_DIR);
    if !meta_dir.is_dir() {
        return Ok(Vec::new());
    }
    let children = scan_floatsuite_dir_recursive(&meta_dir, 0)?;
    Ok(vec![FileTreeNode {
        name: WORKSPACE_META_DIR.to_string(),
        path: meta_dir,
        is_dir: true,
        is_http_file: false,
        is_symlink: false,
        children,
    }])
}

/// Standalone read-only scanner for `<global_root>` (`~/.floatsuite`) without calling
/// [`GlobalConfigDir::open`].
pub fn scan_global_tree_at(global_root: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    if !global_root.is_dir() {
        return Ok(Vec::new());
    }
    let children = scan_floatsuite_dir_recursive(global_root, 0)?;
    Ok(vec![FileTreeNode {
        name: "~/.floatsuite".to_owned(),
        path: global_root.to_path_buf(),
        is_dir: true,
        is_http_file: false,
        is_symlink: false,
        children,
    }])
}

fn scan_dir_recursive(dir: &Path, depth: usize) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    if depth > MAX_WORKSPACE_SCAN_DEPTH {
        return Ok(Vec::new());
    }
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
        let is_symlink = file_type.is_symlink();
        let is_dir = file_type.is_dir();
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_dir_recursive(&path, depth + 1).unwrap_or_default()
        } else {
            Vec::new()
        };

        nodes.push(FileTreeNode {
            name,
            path,
            is_dir,
            is_http_file,
            is_symlink,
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

impl TrustedWorkspaces {
    /// Normalizes a workspace path via `canonicalize` so symlinks or relative segments match
    /// consistently across restarts.
    pub fn normalize_path(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    /// Loads trusted workspaces from `<config_dir>/trusted-workspaces.json`, returning empty on
    /// missing or unreadable file.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(TRUSTED_WORKSPACES_FILENAME);
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_default()
    }

    /// Returns `true` when `workspace_root` (after normalization) is in the trusted list.
    pub fn is_trusted(&self, workspace_root: &Path) -> bool {
        let norm = Self::normalize_path(workspace_root);
        self.paths
            .iter()
            .any(|p| p == &norm || Self::normalize_path(p) == norm)
    }

    /// Adds `workspace_root` to the trusted list and persists `trusted-workspaces.json`.
    pub fn trust_and_save(
        config_dir: &Path,
        workspace_root: &Path,
    ) -> Result<Self, WorkspaceError> {
        fs::create_dir_all(config_dir)?;
        let mut trusted = Self::load(config_dir);
        let norm = Self::normalize_path(workspace_root);
        if !trusted.is_trusted(&norm) {
            trusted.paths.push(norm);
        }
        let serialized = serde_json::to_string_pretty(&trusted)?;
        atomic_write(
            &config_dir.join(TRUSTED_WORKSPACES_FILENAME),
            serialized.as_bytes(),
        )?;
        Ok(trusted)
    }

    /// Removes `workspace_root` from the trusted list and persists `trusted-workspaces.json`.
    pub fn untrust_and_save(
        config_dir: &Path,
        workspace_root: &Path,
    ) -> Result<Self, WorkspaceError> {
        fs::create_dir_all(config_dir)?;
        let mut trusted = Self::load(config_dir);
        let norm = Self::normalize_path(workspace_root);
        trusted
            .paths
            .retain(|p| p != &norm && Self::normalize_path(p) != norm);
        let serialized = serde_json::to_string_pretty(&trusted)?;
        atomic_write(
            &config_dir.join(TRUSTED_WORKSPACES_FILENAME),
            serialized.as_bytes(),
        )?;
        Ok(trusted)
    }
}

impl SidebarPins {
    /// Returns the default pinned entries for a workspace in order:
    /// `chat`, `stream.proxy`, `console.browser`, `requests`, `site`, `history.flow`.
    pub fn default_paths_for(ws: &Workspace) -> Vec<PathBuf> {
        vec![
            ws.chat_dir(),
            ws.stream_proxy_path(),
            ws.console_browser_path(),
            ws.repeater_dir(),
            ws.site_dir(),
            ws.history_db_path(),
        ]
    }

    /// Loads `<config_dir>/sidebar-pins.json`, returning empty on missing or unreadable file.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(SIDEBAR_PINS_FILENAME);
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_default()
    }

    fn workspace_key(ws_root: &Path) -> String {
        TrustedWorkspaces::normalize_path(ws_root)
            .to_string_lossy()
            .into_owned()
    }

    /// Loads the ordered list of existing pinned paths for `ws` from
    /// `<workspace>/.floatsuite/conf/sidebar-pins.json` (auto-migrating any legacy entry from
    /// global `<config_dir>/sidebar-pins.json`), falling back to [`Self::default_paths_for`]
    /// when this workspace has never customized its pins.
    pub fn load_for_workspace(config_dir: &Path, ws: &Workspace) -> Vec<PathBuf> {
        #[derive(Serialize, Deserialize)]
        struct VersionedPins {
            version: u32,
            pins: Vec<PathBuf>,
        }

        let local_path = ws.sidebar_pins_path();
        let mut loaded_version: Option<u32> = None;
        let stored: Option<Vec<PathBuf>> = if let Ok(content) = fs::read_to_string(&local_path) {
            if let Ok(v) = serde_json::from_str::<VersionedPins>(&content) {
                loaded_version = Some(v.version);
                Some(v.pins)
            } else if let Ok(legacy_arr) = serde_json::from_str::<Vec<PathBuf>>(&content) {
                loaded_version = Some(1);
                Some(legacy_arr)
            } else {
                None
            }
        } else {
            // Auto-migrate legacy global `<config_dir>/sidebar-pins.json` entry into
            // `<workspace>/.floatsuite/conf/sidebar-pins.json` and prune it from global state.
            let mut global_pins = Self::load(config_dir);
            let key = Self::workspace_key(&ws.root);
            if let Some(legacy_list) = global_pins.workspaces.remove(&key) {
                loaded_version = Some(1);
                let encoded: Vec<PathBuf> = legacy_list
                    .iter()
                    .map(|p| {
                        p.strip_prefix(&ws.root)
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|_| p.clone())
                    })
                    .collect();
                let global_path = config_dir.join(SIDEBAR_PINS_FILENAME);
                if global_pins.workspaces.is_empty() {
                    let _ = fs::remove_file(&global_path);
                } else if let Ok(json) = serde_json::to_string_pretty(&global_pins) {
                    let _ = atomic_write(&global_path, json.as_bytes());
                }
                Some(encoded)
            } else {
                None
            }
        };

        let Some(stored) = stored else {
            return Self::default_paths_for(ws);
        };
        let builtins = Self::default_paths_for(ws);
        let mut resolved = Vec::with_capacity(stored.len());
        let legacy_rep_dir = ws.floatsuite_dir().join(LEGACY_REPEATER_DIR);
        for entry in stored {
            let mut full = if entry.is_absolute() {
                entry.clone()
            } else {
                ws.root.join(entry)
            };
            if full == legacy_rep_dir && !full.exists() {
                full = ws.repeater_dir();
            }
            let valid = full.exists()
                || is_path_symlink(&full)
                || builtins.iter().any(|b| b == &full);
            if valid && !resolved.contains(&full) {
                resolved.push(full);
            }
        }
        // One-time migration to v3:
        // - v2 previously auto-prepended `.floatsuite` at index 0; remove that auto-pin so
        //   `.floatsuite` stays inside the normal file tree at absolute position #1 instead.
        // - v1 legacy arrays are persisted as v3 without adding `.floatsuite`.
        if let Some(ver) = loaded_version
            && ver < 3
        {
            if ver == 2 {
                let fs_dir = ws.floatsuite_dir();
                if resolved.first() == Some(&fs_dir) {
                    resolved.remove(0);
                }
            }
            let _ = Self::save_for_workspace(config_dir, ws, &resolved);
        }
        resolved
    }

    /// Persists the ordered pinned paths for `ws` into
    /// `<workspace>/.floatsuite/conf/sidebar-pins.json` using workspace-relative paths.
    pub fn save_for_workspace(
        _config_dir: &Path,
        ws: &Workspace,
        paths: &[PathBuf],
    ) -> Result<(), WorkspaceError> {
        #[derive(Serialize)]
        struct VersionedPins<'a> {
            version: u32,
            pins: &'a [PathBuf],
        }

        fs::create_dir_all(ws.conf_dir())?;
        let encoded: Vec<PathBuf> = paths
            .iter()
            .map(|p| {
                p.strip_prefix(&ws.root)
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|_| p.clone())
            })
            .collect();
        let payload = VersionedPins {
            version: 3,
            pins: &encoded,
        };
        let serialized = serde_json::to_string_pretty(&payload)?;
        atomic_write(&ws.sidebar_pins_path(), serialized.as_bytes())?;
        Ok(())
    }
}

/// Returns `true` if `path` is a symlink (or NTFS directory junction / reparse point on Windows).
pub fn is_path_symlink(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Returns `true` when `path` is a symlink whose canonical target resides inside `dir`.
pub fn is_symlink_pointing_into(path: &Path, dir: &Path) -> bool {
    if !is_path_symlink(path) {
        return false;
    }
    let Ok(canon_target) = fs::canonicalize(path) else {
        return false;
    };
    let Ok(canon_dir) = fs::canonicalize(dir) else {
        return false;
    };
    canon_target.starts_with(&canon_dir)
}

/// Removes ONLY a symlink / Windows directory junction without descending into its target.
pub fn remove_symlink_only(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        fs::remove_file(path)
    }
    #[cfg(windows)]
    {
        // On Windows, directory symlinks and NTFS junctions are unlinked via RemoveDirectoryW
        // (`fs::remove_dir`), which removes only the reparse point and never deletes target files.
        match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(_) => fs::remove_file(path),
        }
    }
}

/// Builds a Windows `REPARSE_DATA_BUFFER` payload for an NTFS mount point (directory junction,
/// `IO_REPARSE_TAG_MOUNT_POINT = 0xA000_0003`) targeting `target_path`.
///
/// Kept platform-independent so unit tests verify the binary wire layout on every OS.
#[cfg_attr(not(windows), allow(dead_code))]
fn build_ntfs_mount_point_reparse_buffer(target_path: &str) -> Result<Vec<u8>, std::io::Error> {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

    let normalized = target_path.replace('/', "\\");
    let (nt_prefix, print_raw) = if let Some(rest) = normalized.strip_prefix(r"\\?\UNC\") {
        (format!(r"\??\UNC\{rest}"), format!(r"\\{rest}"))
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        (format!(r"\??\{rest}"), rest.to_owned())
    } else if let Some(rest) = normalized.strip_prefix(r"\\.\") {
        (format!(r"\??\{rest}"), rest.to_owned())
    } else if let Some(rest) = normalized.strip_prefix(r"\??\") {
        (normalized.clone(), rest.to_owned())
    } else if let Some(rest) = normalized.strip_prefix(r"\\") {
        (format!(r"\??\UNC\{rest}"), normalized.clone())
    } else {
        (format!(r"\??\{normalized}"), normalized.clone())
    };

    let trim_trailing = |s: &str, keep_root_len: usize| -> String {
        if s.len() > keep_root_len && s.ends_with('\\') {
            s.trim_end_matches('\\').to_owned()
        } else {
            s.to_owned()
        }
    };
    let substitute_name = trim_trailing(&nt_prefix, 7);
    let print_name = trim_trailing(&print_raw, 3);

    let subst_u16: Vec<u16> = substitute_name.encode_utf16().collect();
    let print_u16: Vec<u16> = print_name.encode_utf16().collect();
    let subst_bytes = subst_u16.len().checked_mul(2).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "junction target too long")
    })?;
    let print_bytes = print_u16.len().checked_mul(2).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "junction target too long")
    })?;
    let reparse_data_len = 8usize
        .checked_add(subst_bytes)
        .and_then(|v| v.checked_add(2))
        .and_then(|v| v.checked_add(print_bytes))
        .and_then(|v| v.checked_add(2))
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "junction target too long")
        })?;
    let total_len = 8 + reparse_data_len;
    if total_len > MAXIMUM_REPARSE_DATA_BUFFER_SIZE || reparse_data_len > u16::MAX as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target exceeds NTFS reparse buffer limit",
        ));
    }

    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&(reparse_data_len as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&(subst_bytes as u16).to_le_bytes()); // SubstituteNameLength
    buf.extend_from_slice(&((subst_bytes + 2) as u16).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&(print_bytes as u16).to_le_bytes()); // PrintNameLength
    for unit in subst_u16 {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for unit in print_u16 {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    Ok(buf)
}

/// Creates an NTFS directory junction directly via Win32 `DeviceIoControl(FSCTL_SET_REPARSE_POINT)`
/// without invoking `cmd.exe` (immune to shell metacharacter command injection).
#[cfg(windows)]
fn create_ntfs_junction(target: &Path, link: &Path) -> Result<(), std::io::Error> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;

        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;

        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let abs_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let target_str = abs_target.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target path is not valid UTF-8",
        )
    })?;
    let reparse_buf = build_ntfs_mount_point_reparse_buffer(target_str)?;

    fs::create_dir(link)?;

    let link_wide: Vec<u16> = link
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: `link_wide` is NUL-terminated UTF-16 and `reparse_buf` stays live for the
    // duration of the synchronous `DeviceIoControl` call.
    let handle = unsafe {
        CreateFileW(
            link_wide.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_dir(link);
        return Err(err);
    }

    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_REPARSE_POINT,
            reparse_buf.as_ptr().cast::<c_void>(),
            reparse_buf.len() as u32,
            ptr::null_mut(),
            0,
            &mut bytes_returned,
            ptr::null_mut(),
        )
    };
    let io_err = if ok == 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    unsafe {
        CloseHandle(handle);
    }

    if let Some(err) = io_err {
        let _ = fs::remove_dir(link);
        return Err(err);
    }
    Ok(())
}

/// Creates a directory symlink from `link` -> `target` (falling back to an unprivileged NTFS
/// directory junction via direct Win32 `DeviceIoControl(FSCTL_SET_REPARSE_POINT)` on Windows when
/// Developer Mode / SeCreateSymbolicLinkPrivilege is absent).
pub fn create_dir_link(target: &Path, link: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => Ok(()),
            Err(symlink_err) => create_ntfs_junction(target, link).or(Err(symlink_err)),
        }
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
        assert!(!ws.config_dir().exists(), "workspace must not auto-create .floatsuite/config");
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
            Some(dir.path().join(".floatsuite/requests").as_path())
        );
        assert_eq!(
            p2.parent(),
            Some(dir.path().join(".floatsuite/requests").as_path())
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

        // `.floatsuite` tree exposes `plugins/`, `repeater/`, and `stream.proxy` (no `config/`),
        // skipping SQLite WAL/SHM transient files.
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
        assert_eq!(
            meta_names,
            vec![
                "chat",
                "conf",
                "data",
                "plugins",
                "requests",
                "site",
                "console.browser",
                "stream.proxy",
            ]
        );
        assert_eq!(fs_tree[0].children[4].children.len(), 2);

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
        let mut global = GlobalConfigDir::open(dir.path().join("global")).expect("open global");
        global.config.listen_addr = "127.0.0.1:9090".to_string();
        global.config.strict_upstream_tls = true;
        global.save_proxy_config().expect("save_proxy_config");

        let reopened = GlobalConfigDir::open(dir.path().join("global")).expect("reopen global");
        assert_eq!(reopened.config, global.config);

        let mut cfg_entries: Vec<String> = std::fs::read_dir(reopened.config_dir())
            .expect("read global config")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        cfg_entries.sort();
        assert_eq!(
            cfg_entries,
            vec![
                AI_CONFIG_FILENAME.to_string(),
                BROWSER_CONFIG_FILENAME.to_string(),
                PLUGINS_CONFIG_FILENAME.to_string(),
                PROXY_CONFIG_FILENAME.to_string(),
                UPDATES_CONFIG_FILENAME.to_string(),
                WORKBENCH_CONFIG_FILENAME.to_string(),
            ]
        );

        let ws_dir = tempfile::tempdir().expect("ws tempdir");
        let _ws = Workspace::open(ws_dir.path().to_path_buf()).expect("open ws");
        let mut meta_entries: Vec<String> = std::fs::read_dir(ws_dir.path().join(WORKSPACE_META_DIR))
            .expect("read .floatsuite")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        meta_entries.sort();
        assert_eq!(
            meta_entries,
            vec![
                CHAT_DIR.to_string(),
                CONF_DIR.to_string(),
                CONSOLE_BROWSER_FILENAME.to_string(),
                DATA_DIR.to_string(),
                PLUGINS_DIR.to_string(),
                REPEATER_DIR.to_string(),
                SITE_DIR.to_string(),
                STREAM_PROXY_FILENAME.to_string(),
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

        // Protected paths (core `.floatsuite/` project dirs & files) cannot be deleted or renamed
        for protected in [
            ws.floatsuite_dir(),
            ws.plugins_dir(),
            ws.repeater_dir(),
            ws.data_dir(),
            ws.history_db_path(),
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
    fn workspace_open_creates_plugins_dir_and_global_persists_disabled_plugins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        assert!(ws.plugins_dir().is_dir());

        let gdir = tempfile::tempdir().expect("global tempdir");
        let mut global = GlobalConfigDir::open(gdir.path().to_path_buf()).expect("open global");
        assert!(global.config.disabled_plugins.is_empty());

        global.config.disabled_plugins = vec!["noisy-plugin".to_string()];
        global.save_plugins_config().expect("save");

        let reopened = GlobalConfigDir::open(gdir.path().to_path_buf()).expect("reopen global");
        assert_eq!(reopened.config.disabled_plugins, vec!["noisy-plugin"]);

        // Legacy TOML without disabled_plugins deserializes cleanly
        let legacy: WorkspaceConfig = toml::from_str("listen_addr = \"127.0.0.1:9090\"\n")
            .expect("legacy config");
        assert!(legacy.disabled_plugins.is_empty());
    }

    #[test]
    fn save_plugin_file_blocks_dot_floatsuite_symlink_escape_and_deduplicates() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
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
        let gdir = tempfile::tempdir().expect("global tempdir");
        let mut global = GlobalConfigDir::open(gdir.path().to_path_buf()).expect("open global");
        assert!(global.ai_config_path().is_file());
        assert_eq!(global.config.ai_base_url, "https://api.openai.com/v1");
        assert_eq!(global.config.ai_model, "gpt-4.1-mini");
        assert!(global.config.ai_api_key.is_empty());
        assert_eq!(global.config.ai_max_tokens, 0);
        assert!(global.config.ai_reasoning_effort.is_empty());
        assert_eq!(global.config.ai_models_dev_url, "https://models.dev/api.json");
        assert_eq!(global.config.ai_max_tool_rounds, 0);
        assert_eq!(global.config.ai_auto_compact_percent, 80);

        global.config.ai_base_url = "http://127.0.0.1:9000/v1".to_string();
        global.config.ai_api_key = "sk-test".to_string();
        global.config.ai_model = "local-model".to_string();
        global.config.ai_max_tokens = 65536;
        global.config.ai_reasoning_effort = "high".to_string();
        global.config.ai_models_dev_url = "http://127.0.0.1:9000/api.json".to_string();
        global.config.ai_max_tool_rounds = 75;
        global.config.ai_auto_compact_percent = 65;
        global.save_ai_config().expect("save ai config");

        let mut reopened = GlobalConfigDir::open(gdir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config.ai_base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(reopened.config.ai_api_key, "sk-test");
        assert_eq!(reopened.config.ai_model, "local-model");
        assert_eq!(reopened.config.ai_max_tokens, 65536);
        assert_eq!(reopened.config.ai_reasoning_effort, "high");
        assert_eq!(reopened.config.ai_max_tool_rounds, 75);
        assert_eq!(reopened.config.ai_auto_compact_percent, 65);
        assert_eq!(
            reopened.config.ai_models_dev_url,
            "http://127.0.0.1:9000/api.json"
        );
        let reloaded = reopened.load_config().expect("reload config");
        assert_eq!(reloaded.ai_model, "local-model");
        assert_eq!(reloaded.ai_max_tokens, 65536);
        assert_eq!(reloaded.ai_reasoning_effort, "high");
        assert_eq!(reloaded.ai_max_tool_rounds, 75);
        assert_eq!(reloaded.ai_auto_compact_percent, 65);

        // Legacy ai.toml without max_tool_rounds / auto_compact_percent backfills cleanly
        // without clobbering user base_url / api_key / model.
        let legacy_dir = tempfile::tempdir().expect("legacy tempdir");
        let legacy_cfg_dir = legacy_dir.path().join("config");
        fs::create_dir_all(&legacy_cfg_dir).expect("mkdir config");
        let legacy_ai_path = legacy_cfg_dir.join("ai.toml");
        fs::write(
            &legacy_ai_path,
            r#"
base_url = "https://custom.gateway.example/v1"
api_key = "sk-keep-me"
model = "custom-model-v2"
max_tokens = 4096
reasoning_effort = "medium"

[meta]
title = "AI 助手"
locked = true

[layout]
columns = 1
group_order = ["connection", "generation", "advanced"]

[layout.groups.connection]
title = "服务商与连接"
items = ["base_url", "api_key"]
"#,
        )
        .expect("write legacy ai.toml");

        let upgraded = GlobalConfigDir::open(legacy_dir.path().to_path_buf()).expect("upgrade");
        assert_eq!(upgraded.config.ai_base_url, "https://custom.gateway.example/v1");
        assert_eq!(upgraded.config.ai_api_key, "sk-keep-me");
        assert_eq!(upgraded.config.ai_model, "custom-model-v2");
        assert_eq!(upgraded.config.ai_max_tokens, 4096);
        assert_eq!(upgraded.config.ai_max_tool_rounds, 0);
        assert_eq!(upgraded.config.ai_auto_compact_percent, 80);

        let disk_raw = fs::read_to_string(&legacy_ai_path).expect("read upgraded ai.toml");
        let disk_tbl: toml::Table = toml::from_str(&disk_raw).expect("parse upgraded ai.toml");
        assert_eq!(
            disk_tbl.get("base_url").and_then(toml::Value::as_str),
            Some("https://custom.gateway.example/v1")
        );
        assert_eq!(
            disk_tbl.get("api_key").and_then(toml::Value::as_str),
            Some("sk-keep-me")
        );
        assert_eq!(
            disk_tbl.get("model").and_then(toml::Value::as_str),
            Some("custom-model-v2")
        );
        assert_eq!(
            disk_tbl.get("max_tool_rounds").and_then(toml::Value::as_integer),
            Some(0)
        );
        assert_eq!(
            disk_tbl
                .get("auto_compact_percent")
                .and_then(toml::Value::as_integer),
            Some(80)
        );

        // Earlier min=1 ai.toml with old factory default `max_tool_rounds = 40` smoothly upgrades
        // to 0 (unlimited), while an explicit custom cap like `15` is preserved.
        let capped_dir = tempfile::tempdir().expect("capped tempdir");
        let capped_cfg_dir = capped_dir.path().join("config");
        fs::create_dir_all(&capped_cfg_dir).expect("mkdir capped config");
        fs::write(
            capped_cfg_dir.join("ai.toml"),
            r#"
base_url = "https://api.example/v1"
api_key = "sk-old"
model = "m"
max_tool_rounds = 40
auto_compact_percent = 80

[meta]
title = "AI 助手"
locked = true

[layout.fields.max_tool_rounds]
min = 1
max = 200
default = 40
"#,
        )
        .expect("write capped ai.toml");
        let migrated = GlobalConfigDir::open(capped_dir.path().to_path_buf()).expect("migrate");
        assert_eq!(migrated.config.ai_max_tool_rounds, 0);

        let custom_dir = tempfile::tempdir().expect("custom tempdir");
        let custom_cfg_dir = custom_dir.path().join("config");
        fs::create_dir_all(&custom_cfg_dir).expect("mkdir custom config");
        fs::write(
            custom_cfg_dir.join("ai.toml"),
            r#"
base_url = "https://api.example/v1"
api_key = "sk-custom"
model = "m"
max_tool_rounds = 15
auto_compact_percent = 80

[meta]
title = "AI 助手"
locked = true

[layout.fields.max_tool_rounds]
min = 1
max = 200
default = 40
"#,
        )
        .expect("write custom ai.toml");
        let kept = GlobalConfigDir::open(custom_dir.path().to_path_buf()).expect("keep custom");
        assert_eq!(kept.config.ai_max_tool_rounds, 15);
        assert!(
            disk_tbl
                .get("layout")
                .and_then(toml::Value::as_table)
                .and_then(|l| l.get("groups"))
                .and_then(toml::Value::as_table)
                .is_some_and(|g| g.contains_key("agent_context")),
            "upgraded ai.toml layout must include agent_context group"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");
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
        let pkg_raw = fs::read_to_string(ws.plugins_dir().join("shiro-detect.plugin/package.json"))
            .expect("package.json created");
        let pkg_json: serde_json::Value = serde_json::from_str(&pkg_raw).expect("valid package.json");
        assert_eq!(pkg_json["name"], "shiro-detect");
        assert_eq!(pkg_json["type"], "module");
        assert_eq!(pkg_json["main"], "./index.js");
        let b2 = ws
            .write_workspace_plugin("shiro-detect", "export const manifest = {};")
            .expect("write duplicate bundle plugin");
        assert_eq!(b2, ws.plugins_dir().join("shiro-detect-2.plugin/index.js"));
        assert!(b2.is_file());
    }

    #[test]
    fn global_config_reloads_and_preserves_state_on_parse_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut global = GlobalConfigDir::open(dir.path().to_path_buf()).expect("open");

        // Editing proxy.toml directly on disk reloads cleanly via load_config().
        fs::write(
            global.proxy_config_path(),
            "listen_addr = \"127.0.0.1:7777\"\nintercept_on_start = true\nstrict_upstream_tls = false\n",
        )
        .expect("rewrite proxy.toml");
        let reloaded = global.load_config().expect("reload config");
        assert_eq!(reloaded.listen_addr, "127.0.0.1:7777");
        assert!(reloaded.intercept_on_start);
        assert!(!reloaded.strict_upstream_tls);
        // Invalid TOML returns error without corrupting existing in-memory config.
        fs::write(global.proxy_config_path(), "listen_addr = [broken").expect("corrupt proxy.toml");
        assert!(global.load_config().is_err());
        assert_eq!(global.config.listen_addr, "127.0.0.1:7777");
    }

    #[test]
    fn legacy_workbench_browser_migrates_into_dedicated_browser_toml() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_dir = dir.path().join(CONFIG_DIR);
        fs::create_dir_all(&cfg_dir).expect("create config dir");
        fs::write(
            cfg_dir.join(WORKBENCH_CONFIG_FILENAME),
            r#"keymap_preset = "idea"

[browser]
preferred_browser = "brave"
custom_browser_path = "/opt/custom-chromium"
moli_path = "/opt/moli"

[meta]
title = "工作台与快捷键"
icon = "settings"

[layout]
columns = 1
group_order = ["appearance_and_keymap", "browser", "shortcuts"]

[layout.groups.browser]
title = "浏览器与 Moli 无头引擎"
items = ["@slot:workbench.browser"]
"#,
        )
        .expect("write legacy workbench.toml");

        let global = GlobalConfigDir::open(dir.path().to_path_buf()).expect("open global");
        assert!(global.browser_config_path().is_file());
        assert_eq!(global.config.keymap_preset, "idea");
        assert_eq!(global.config.browser.preferred_browser, "brave");
        assert_eq!(
            global.config.browser.custom_browser_path,
            "/opt/custom-chromium"
        );
        assert_eq!(global.config.browser.moli_path, "/opt/moli");

        let browser_raw =
            fs::read_to_string(global.browser_config_path()).expect("read browser.toml");
        assert!(browser_raw.contains("preferred_browser = \"brave\""));
        assert!(browser_raw.contains("@slot:browser.engines"));

        let wb_raw =
            fs::read_to_string(global.workbench_config_path()).expect("read workbench.toml");
        assert!(wb_raw.contains("keymap_preset = \"idea\""));
        assert!(!wb_raw.contains("@slot:workbench.browser"));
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
        let global = GlobalConfigDir::open(dir.path().to_path_buf()).expect("open global");

        // All 5 built-in config TOMLs ship with `[meta]` + `[layout]` by default.
        for path in [
            global.proxy_config_path(),
            global.plugins_config_path(),
            global.browser_config_path(),
            global.workbench_config_path(),
            global.ai_config_path(),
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
            global.proxy_config_path(),
            "listen_addr = \"127.0.0.1:9191\"\nintercept_on_start = true\nstrict_upstream_tls = false\n\n[_meta]\ntitle = \"old\"\n",
        )
        .expect("write legacy proxy.toml");
        let mut reopened = GlobalConfigDir::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config.listen_addr, "127.0.0.1:9191");
        assert!(reopened.config.intercept_on_start);
        let backfilled = fs::read_to_string(reopened.proxy_config_path()).expect("read backfilled");
        assert!(backfilled.contains("[meta]"));
        assert!(backfilled.contains("[layout]"));
        assert!(backfilled.contains("@slot:proxy.downstreams"));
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
        assert!(global.docs_dir().is_dir());
        assert!(global.plugin_sdk_doc_path().is_file());
        let sdk_doc = fs::read_to_string(global.plugin_sdk_doc_path()).expect("read PLUGIN_SDK.md");
        assert!(sdk_doc.contains("globalThis.floatsuite"));
        assert!(sdk_doc.contains("floatsuite.data.sqlite"));
        assert!(sdk_doc.contains("appendJsonl"));
        assert!(global.ai_config_path().is_file());
        assert!(global.proxy_config_path().is_file());
        assert!(global.browser_config_path().is_file());
        assert!(global.workbench_config_path().is_file());
        assert!(global.plugins_config_path().is_file());

        // Built-in global items are protected from deletion and rename.
        assert!(global.is_protected_path(global.root()));
        assert!(global.is_protected_path(&global.config_dir()));
        assert!(global.is_protected_path(&global.plugins_dir()));
        assert!(global.is_protected_path(&global.docs_dir()));
        assert!(global.is_protected_path(&global.plugin_sdk_doc_path()));
        assert!(global.is_protected_path(&global.ai_config_path()));
        assert!(global.is_protected_path(&global.browser_config_path()));
        assert!(matches!(
            global.delete_entry(&global.plugin_sdk_doc_path()),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            global.delete_entry(&global.ai_config_path()),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            global.rename_entry(&global.config_dir(), "cfg"),
            Err(WorkspaceError::ProtectedPath(_))
        ));

        // Outdated PLUGIN_SDK.md is refreshed automatically on next open.
        fs::write(global.plugin_sdk_doc_path(), "stale content").expect("write stale doc");
        let reopened = GlobalConfigDir::open(global_root).expect("reopen global dir");
        assert_eq!(
            fs::read_to_string(reopened.plugin_sdk_doc_path()).expect("read synced doc"),
            DEFAULT_PLUGIN_SDK_DOC_MD
        );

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
        let docs_node = tree[0]
            .children
            .iter()
            .find(|n| n.name == "docs")
            .expect("docs node in ~/.floatsuite tree");
        assert!(docs_node.children.iter().any(|n| n.name == "PLUGIN_SDK.md"));
        assert!(docs_node.children.iter().any(|n| n.name == "TOML_UI.md"));
        assert!(docs_node.children.iter().any(|n| n.name == "AGENT_TOOLS.md"));
        assert!(global.is_protected_path(&global.toml_ui_doc_path()));
        assert!(global.is_protected_path(&global.agent_tools_doc_path()));

        global.delete_entry(&renamed).expect("delete custom toml");
        assert!(!renamed.exists());
    }

    #[test]
    fn workspace_config_merge_with_global_inherits_defaults_and_overrides_customized_fields() {
        let global = WorkspaceConfig {
            listen_addr: "127.0.0.1:9090".to_owned(),
            intercept_on_start: true,
            strict_upstream_tls: false,
            proxy_rules: ProxyRuntimeRules::default(),
            open_tabs: vec!["ignored.http".to_owned()],
            disabled_plugins: vec!["global-off".to_owned()],
            plugin_registry_url: default_plugin_registry_url(),
            plugin_runtime: PluginRuntimeConfig::default(),
            keymap_preset: "idea".to_owned(),
            browser: crate::browser::BrowserFileConfig::default(),
            updates: crate::updater::UpdatesFileConfig::default(),
            ai_base_url: "https://api.deepseek.com/v1".to_owned(),
            ai_api_key: "sk-global-key".to_owned(),
            ai_model: "deepseek-reasoner".to_owned(),
            ai_context_window: 1_000_000,
            ai_max_tokens: 8192,
            ai_temperature: "0.2".to_owned(),
            ai_reasoning_effort: "high".to_owned(),
            ai_models_dev_url: "https://models.dev/api.json".to_owned(),
            ai_max_tool_rounds: 60,
            ai_auto_compact_percent: 70,
            ai_models: vec![AiModelProfile {
                id: "auto/deepseek-v4.1-flash".to_owned(),
                name: "Deepseek-V4.1-Flash-Auto".to_owned(),
                context_window: 1_000_000,
                max_output_tokens: 384_000,
                input_text: true,
                input_image: true,
                reasoning_enabled: true,
                reasoning_levels: AiModelProfile::default_reasoning_levels(),
            }],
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
        assert_eq!(merged_default.ai_context_window, 1_000_000);
        assert_eq!(merged_default.ai_max_tokens, 8192);
        assert_eq!(merged_default.ai_temperature, "0.2");
        assert_eq!(merged_default.ai_reasoning_effort, "high");
        assert_eq!(merged_default.ai_max_tool_rounds, 60);
        assert_eq!(merged_default.ai_auto_compact_percent, 70);
        assert_eq!(merged_default.ai_models.len(), 1);
        assert_eq!(
            merged_default
                .find_ai_model_profile("auto/deepseek-v4.1-flash")
                .map(|p| p.max_output_tokens),
            Some(384_000)
        );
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

    #[test]
    fn trusted_workspaces_persists_trust_and_untrust() {
        let cfg = tempfile::tempdir().expect("cfg");
        let ws_a = tempfile::tempdir().expect("ws_a");
        let ws_b = tempfile::tempdir().expect("ws_b");

        let empty = TrustedWorkspaces::load(cfg.path());
        assert!(!empty.is_trusted(ws_a.path()));
        assert!(!empty.is_trusted(ws_b.path()));

        let after_trust =
            TrustedWorkspaces::trust_and_save(cfg.path(), ws_a.path()).expect("trust ws_a");
        assert!(after_trust.is_trusted(ws_a.path()));
        assert!(!after_trust.is_trusted(ws_b.path()));

        // Reload from disk verifies persistence.
        let reloaded = TrustedWorkspaces::load(cfg.path());
        assert!(reloaded.is_trusted(ws_a.path()));
        assert!(!reloaded.is_trusted(ws_b.path()));

        let after_untrust =
            TrustedWorkspaces::untrust_and_save(cfg.path(), ws_a.path()).expect("untrust ws_a");
        assert!(!after_untrust.is_trusted(ws_a.path()));
        assert!(!TrustedWorkspaces::load(cfg.path()).is_trusted(ws_a.path()));
    }

    #[test]
    fn link_global_plugin_scans_as_symlink_dir_and_delete_preserves_global_source() {
        let global_tmp = tempfile::tempdir().expect("global");
        let ws_tmp = tempfile::tempdir().expect("ws");

        let global = GlobalConfigDir::open(global_tmp.path().join(".floatsuite")).expect("global");
        let global_bundle = global.plugins_dir().join("shiro-detect.plugin");
        fs::create_dir_all(&global_bundle).expect("create global bundle");
        let global_entry = global_bundle.join("index.js");
        fs::write(&global_entry, "export const manifest = { id: 'shiro' };")
            .expect("write global index.js");

        let ws = Workspace::open(ws_tmp.path().to_path_buf()).expect("open ws");
        let linked = ws
            .link_global_plugin(&global_bundle)
            .expect("link global plugin");
        assert!(is_path_symlink(&linked));
        assert!(is_symlink_pointing_into(&linked, &global.plugins_dir()));
        // Idempotent second call returns same link.
        let linked_again = ws
            .link_global_plugin(&global_bundle)
            .expect("idempotent link");
        assert_eq!(linked_again, linked);

        // scan_floatsuite_tree exposes symlinked `.plugin` as a directory node with is_symlink=true
        let tree = ws.scan_floatsuite_tree().expect("scan floatsuite tree");
        let plugins_node = tree[0]
            .children
            .iter()
            .find(|n| n.name == "plugins")
            .expect("plugins dir node");
        let linked_node = plugins_node
            .children
            .iter()
            .find(|n| n.name == "shiro-detect.plugin")
            .expect("linked plugin node");
        assert!(linked_node.is_dir);
        assert!(linked_node.is_symlink);
        assert!(linked_node.children.iter().any(|c| c.name == "index.js"));

        // CRITICAL SAFETY: Workspace::delete_entry on symlink unlinks ONLY the symlink,
        // leaving the global source bundle and index.js completely untouched!
        ws.delete_entry(&linked).expect("delete symlink entry");
        assert!(fs::symlink_metadata(&linked).is_err());
        assert!(global_bundle.is_dir());
        assert!(global_entry.is_file());

        // Re-link and test unlink_global_plugin.
        let relinked = ws.link_global_plugin(&global_bundle).expect("relink");
        assert!(ws.unlink_global_plugin("shiro-detect.plugin").expect("unlink"));
        assert!(fs::symlink_metadata(&relinked).is_err());
        assert!(global_entry.is_file());
    }

    #[test]
    fn sidebar_pins_default_to_history_and_stream_and_persist_edits() {
        let cfg = tempfile::tempdir().expect("cfg");
        let ws_tmp = tempfile::tempdir().expect("ws");
        let ws = Workspace::open(ws_tmp.path().to_path_buf()).expect("open ws");
        let custom = ws.root.join("notes.md");
        fs::write(&custom, "# notes").expect("write notes");

        let defaults = SidebarPins::load_for_workspace(cfg.path(), &ws);
        assert_eq!(
            defaults,
            vec![
                ws.chat_dir(),
                ws.stream_proxy_path(),
                ws.console_browser_path(),
                ws.repeater_dir(),
                ws.site_dir(),
                ws.history_db_path(),
            ]
        );

        let updated = vec![ws.history_db_path(), custom.clone()];
        SidebarPins::save_for_workspace(cfg.path(), &ws, &updated).expect("save pins");
        let reloaded = SidebarPins::load_for_workspace(cfg.path(), &ws);
        assert_eq!(reloaded, updated);

        // Legacy v2 payload that auto-prepended `.floatsuite` at index 0 migrates cleanly to v3
        // without `.floatsuite` (so `.floatsuite` stays at absolute #1 inside the file tree).
        let legacy_v2 = serde_json::json!({
            "version": 2,
            "pins": [".floatsuite", ".floatsuite/chat", ".floatsuite/history.flow"]
        })
        .to_string();
        fs::write(ws.sidebar_pins_path(), legacy_v2).expect("write v2");
        let migrated = SidebarPins::load_for_workspace(cfg.path(), &ws);
        assert_eq!(migrated, vec![ws.chat_dir(), ws.history_db_path()]);

        // Explicitly pinning `.floatsuite` in v3 is still respected across reloads.
        let explicit_v3 = vec![ws.floatsuite_dir(), ws.chat_dir()];
        SidebarPins::save_for_workspace(cfg.path(), &ws, &explicit_v3).expect("save v3");
        assert_eq!(
            SidebarPins::load_for_workspace(cfg.path(), &ws),
            explicit_v3
        );
    }

    #[test]
    fn ntfs_junction_reparse_buffer_handles_shell_metacharacters_safely() {
        let target = r"C:\Users\alice&calc^|echo %PATH%!\my.plugin";
        let buf = build_ntfs_mount_point_reparse_buffer(target).expect("build reparse buffer");
        assert!(buf.len() >= 16);
        let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        assert_eq!(tag, 0xA000_0003);
        let data_len = u16::from_le_bytes(buf[4..6].try_into().unwrap()) as usize;
        assert_eq!(buf.len(), 8 + data_len);

        let subst_off = u16::from_le_bytes(buf[8..10].try_into().unwrap()) as usize;
        let subst_len = u16::from_le_bytes(buf[10..12].try_into().unwrap()) as usize;
        let print_off = u16::from_le_bytes(buf[12..14].try_into().unwrap()) as usize;
        let print_len = u16::from_le_bytes(buf[14..16].try_into().unwrap()) as usize;
        assert_eq!(subst_off, 0);
        assert_eq!(print_off, subst_len + 2);

        let path_buf = &buf[16..];
        let decode = |off: usize, len: usize| -> String {
            let units: Vec<u16> = path_buf[off..off + len]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16(&units).expect("valid utf16")
        };
        assert_eq!(
            decode(subst_off, subst_len),
            r"\??\C:\Users\alice&calc^|echo %PATH%!\my.plugin"
        );
        assert_eq!(decode(print_off, print_len), target);

        // Extended-length `\\?\` prefix converts cleanly to `\??\`.
        let ext = build_ntfs_mount_point_reparse_buffer(r"\\?\D:\ws&1\p.plugin")
            .expect("extended path");
        let ext_subst_len = u16::from_le_bytes(ext[10..12].try_into().unwrap()) as usize;
        let ext_units: Vec<u16> = ext[16..16 + ext_subst_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(
            String::from_utf16(&ext_units).unwrap(),
            r"\??\D:\ws&1\p.plugin"
        );
    }

    #[test]
    fn containment_protected_paths_traversal_and_copy_recursive_symlink_guards() {
        let dir = tempfile::tempdir().expect("ws");
        #[cfg(unix)]
        let outside = tempfile::tempdir().expect("outside");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open ws");

        // `.floatsuite/config` is protected, along with `.` / `..` normalized paths.
        assert!(ws.is_protected_path(&ws.config_dir()));
        assert!(ws.is_protected_path(&ws.floatsuite_dir().join("./history.flow")));
        assert!(ws.is_protected_path(&ws.root.join("sub/../.floatsuite/plugins")));
        assert!(ws.is_protected_path(&ws.repeater_dir().join("../data")));
        assert!(matches!(
            ws.delete_entry(&ws.root.join("sub/../.floatsuite/plugins")),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            ws.delete_entry(&ws.root.join("../outside.txt")),
            Err(WorkspaceError::OutsideWorkspace(_))
        ));

        let gdir = tempfile::tempdir().expect("global");
        let global = GlobalConfigDir::open(gdir.path().to_path_buf()).expect("open global");
        assert!(global.is_protected_path(&global.config_dir().join("./ai.toml")));
        assert!(global.is_protected_path(&global.plugins_dir().join("../config/proxy.toml")));
        assert!(matches!(
            global.delete_entry(&global.root().join("../escape.txt")),
            Err(WorkspaceError::OutsideWorkspace(_))
        ));

        #[cfg(unix)]
        {
            // Symlink directory pointing outside must be rejected as create/move/copy target dir.
            let escape_dir = ws.root.join("escape_dir");
            std::os::unix::fs::symlink(outside.path(), &escape_dir).expect("symlink outside");
            assert!(matches!(
                ws.create_file_in(&escape_dir, "pwn.txt"),
                Err(WorkspaceError::OutsideWorkspace(_))
            ));
            let local_file = ws.create_file_in(&ws.root, "ok.txt").expect("create ok.txt");
            assert!(matches!(
                ws.move_entry(&local_file, &escape_dir),
                Err(WorkspaceError::OutsideWorkspace(_))
            ));

            // copy_recursive must refuse direct symlink copies and never loop on nested symlinks.
            assert!(ws.copy_entry(&escape_dir, &ws.root).is_err());

            let folder = ws.create_dir_in(&ws.root, "loopdir").expect("create loopdir");
            fs::write(folder.join("real.txt"), b"hello").expect("write real.txt");
            std::os::unix::fs::symlink(&folder, folder.join("self_loop")).expect("symlink loop");
            let copied = ws.copy_entry(&folder, &ws.root).expect("copy folder with loop");
            assert_eq!(fs::read(copied.join("real.txt")).unwrap(), b"hello");
            assert!(fs::symlink_metadata(copied.join("self_loop")).is_err());

            // rename_entry & move_entry must NOT overwrite a dangling symlink.
            let dangling = ws.root.join("dangling.txt");
            std::os::unix::fs::symlink(outside.path().join("does_not_exist"), &dangling)
                .expect("dangling symlink");
            assert!(matches!(
                ws.rename_entry(&local_file, "dangling.txt"),
                Err(WorkspaceError::AlreadyExists(_))
            ));
            assert!(fs::symlink_metadata(&dangling).is_ok());

            let subdir = ws.create_dir_in(&ws.root, "sub2").expect("create sub2");
            let sub_dangling = subdir.join("ok.txt");
            std::os::unix::fs::symlink(outside.path().join("nope"), &sub_dangling)
                .expect("sub dangling");
            assert!(matches!(
                ws.move_entry(&local_file, &subdir),
                Err(WorkspaceError::AlreadyExists(_))
            ));
        }
    }

    #[test]
    fn upgrades_pre_groups_plugins_toml_with_runtime_and_protects_agents_md() {
        let dir = tempfile::tempdir().expect("tempdir");
        let global_root = dir.path().join("global");
        let cfg_dir = global_root.join("config");
        fs::create_dir_all(&cfg_dir).expect("mkdir");

        // Legacy pre-groups plugins.toml with title = "插件启用控制" and no [runtime] section
        let legacy_plugins = r#"
disabled = ["demo-plugin"]

[meta]
title = "插件启用控制"
icon = "plug"

[layout]
columns = 1
"#;
        let plugins_path = cfg_dir.join("plugins.toml");
        fs::write(&plugins_path, legacy_plugins).expect("write legacy plugins.toml");

        let global = GlobalConfigDir::open(global_root.clone()).expect("open global");
        assert_eq!(global.config.disabled_plugins, vec!["demo-plugin"]);

        let upgraded_raw = fs::read_to_string(&plugins_path).expect("read upgraded");
        let parsed: toml::Table = toml::from_str(&upgraded_raw).expect("parse upgraded toml");
        let runtime_tbl = parsed
            .get("runtime")
            .and_then(toml::Value::as_table)
            .expect("upgraded pre-groups plugins.toml must backfill [runtime]");
        assert!(runtime_tbl.contains_key("task_worker_threads"));
        assert!(runtime_tbl.contains_key("vm_memory_limit_mb"));

        // GlobalConfigDir protects AGENTS.md against deletion/renaming
        let agents_md = global.agents_md_path();
        assert!(global.is_protected_path(&agents_md));
        assert!(matches!(
            global.delete_entry(&agents_md),
            Err(WorkspaceError::ProtectedPath(_))
        ));
        assert!(matches!(
            global.rename_entry(&agents_md, "HACKED.md"),
            Err(WorkspaceError::ProtectedPath(_))
        ));
    }

    #[test]
    fn ai_model_profiles_and_token_count_parser_roundtrip() {
        assert_eq!(parse_token_count_input("1M"), Some(1_000_000));
        assert_eq!(parse_token_count_input("1.5m"), Some(1_500_000));
        assert_eq!(parse_token_count_input("384K"), Some(384_000));
        assert_eq!(parse_token_count_input("128,000"), Some(128_000));
        assert_eq!(parse_token_count_input("  "), Some(0));
        assert_eq!(parse_token_count_input("abc"), None);

        assert_eq!(format_token_count_short(1_000_000), "1M");
        assert_eq!(format_token_count_short(1_500_000), "1.5M");
        assert_eq!(format_token_count_short(384_000), "384K");
        assert_eq!(format_token_count_short(131_072), "131072");
        assert_eq!(format_token_count_short(0), "");

        let dir = tempfile::tempdir().expect("tempdir");
        let mut global = GlobalConfigDir::open(dir.path().to_path_buf()).expect("open");
        let profile = AiModelProfile {
            id: "auto/deepseek-v4.1-flash".to_owned(),
            name: "Deepseek-V4.1-Flash-Auto".to_owned(),
            context_window: 1_000_000,
            max_output_tokens: 384_000,
            input_text: true,
            input_image: true,
            reasoning_enabled: true,
            reasoning_levels: vec![
                AiReasoningTierMapping {
                    level: "low".to_owned(),
                    api_value: "low".to_owned(),
                },
                AiReasoningTierMapping {
                    level: "high".to_owned(),
                    api_value: "high".to_owned(),
                },
                AiReasoningTierMapping {
                    level: "max".to_owned(),
                    api_value: "max_thinking".to_owned(),
                },
            ],
        };
        assert_eq!(
            profile.resolve_reasoning_api_value("max").as_deref(),
            Some("max_thinking")
        );
        assert_eq!(profile.resolve_reasoning_api_value("none"), None);

        global.config.ai_context_window = 200_000;
        global.config.ai_temperature = "0.2".to_owned();
        global.config.ai_models = vec![profile.clone()];
        global.save_ai_config().expect("save ai config");

        let reopened = GlobalConfigDir::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config.ai_context_window, 200_000);
        assert_eq!(reopened.config.ai_temperature, "0.2");
        assert_eq!(reopened.config.ai_models, vec![profile]);
    }

    #[test]
    fn migrates_legacy_global_agents_md_and_seeds_skills_and_mcp_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy = dir.path().join("AGENTS.md");
        fs::write(&legacy, "USER_LEGACY_CUSTOM_RULE_5566").expect("write legacy AGENTS.md");

        let global = GlobalConfigDir::open(dir.path().to_path_buf()).expect("open global");
        let new_agents = global.agents_md_path();
        assert!(new_agents.ends_with("agents/AGENTS.md"));
        assert!(new_agents.is_file());
        assert!(!legacy.exists(), "legacy ~/.floatsuite/AGENTS.md must be migrated away");
        assert_eq!(global.read_agents_md(), "USER_LEGACY_CUSTOM_RULE_5566");

        assert!(global.agents_skills_dir().is_dir());
        assert!(global.agents_mcp_path().is_file());
        assert!(global.is_protected_path(&global.agents_dir()));
        assert!(global.is_protected_path(&global.agents_skills_dir()));
        assert!(global.is_protected_path(&global.agents_mcp_path()));
        assert!(global.is_protected_path(&new_agents));

        // Built-in skills (`plugin-ui-design` & `plugin-dev`) are seeded and overwritten on
        // upgrade when stale, while user-created skills and `AGENTS.md` are never overwritten.
        let ui_skill = global.agents_skills_dir().join("plugin-ui-design/SKILL.md");
        let dev_skill = global.agents_skills_dir().join("plugin-dev/SKILL.md");
        assert_eq!(
            fs::read_to_string(&ui_skill).expect("read plugin-ui-design"),
            BUILTIN_SKILL_PLUGIN_UI_MD
        );
        assert_eq!(
            fs::read_to_string(&dev_skill).expect("read plugin-dev"),
            BUILTIN_SKILL_PLUGIN_DEV_MD
        );
        let custom_skill_dir = global.agents_skills_dir().join("my-custom-skill");
        fs::create_dir_all(&custom_skill_dir).expect("mkdir custom skill");
        let custom_skill = custom_skill_dir.join("SKILL.md");
        fs::write(&custom_skill, "---\nname: my-custom-skill\n---\ncustom").expect("write custom");
        fs::write(&ui_skill, "STALE_BUILTIN_CONTENT").expect("write stale ui skill");
        fs::write(&dev_skill, "STALE_DEV_CONTENT").expect("write stale dev skill");

        let reopened = GlobalConfigDir::open(dir.path().to_path_buf()).expect("reopen global");
        assert_eq!(reopened.read_agents_md(), "USER_LEGACY_CUSTOM_RULE_5566");
        assert_eq!(
            fs::read_to_string(&custom_skill).expect("read custom"),
            "---\nname: my-custom-skill\n---\ncustom"
        );
        assert_eq!(
            fs::read_to_string(&ui_skill).expect("read synced ui skill"),
            BUILTIN_SKILL_PLUGIN_UI_MD
        );
        assert_eq!(
            fs::read_to_string(&dev_skill).expect("read synced dev skill"),
            BUILTIN_SKILL_PLUGIN_DEV_MD
        );
    }

    #[test]
    fn standalone_tree_scanners_have_no_write_side_effects_and_enforce_depth_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Build a directory chain deeper than MAX_WORKSPACE_SCAN_DEPTH without `.floatsuite/`.
        let mut cur = root.to_path_buf();
        for i in 0..=(MAX_WORKSPACE_SCAN_DEPTH + 4) {
            cur = cur.join(format!("d{i}"));
            fs::create_dir(&cur).expect("mkdir deep");
        }
        fs::write(cur.join("too_deep.txt"), b"deep").expect("write deep file");
        fs::write(root.join("top.http"), b"GET / HTTP/1.1\n\n").expect("write top");

        // Standalone scans must NOT create `.floatsuite/` or write anything to disk.
        let ws_tree = scan_workspace_tree_at(root).expect("scan workspace tree");
        let fs_tree = scan_floatsuite_tree_at(root).expect("scan floatsuite tree");
        assert!(!root.join(".floatsuite").exists(), "standalone scan must not create .floatsuite");
        assert!(fs_tree.is_empty());
        assert!(ws_tree.iter().any(|n| n.name == "top.http" && n.is_http_file));

        // Walk down the tree to confirm recursion stopped at MAX_WORKSPACE_SCAN_DEPTH.
        fn max_depth(nodes: &[FileTreeNode]) -> usize {
            nodes
                .iter()
                .map(|n| 1 + max_depth(&n.children))
                .max()
                .unwrap_or(0)
        }
        assert_eq!(max_depth(&ws_tree), MAX_WORKSPACE_SCAN_DEPTH + 1);
    }

    #[test]
    fn create_file_in_seeds_valid_parseable_ws_template() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::open(dir.path().to_path_buf()).expect("open workspace");
        let created = ws
            .create_file_in(&ws.root, "demo.ws")
            .expect("create demo.ws");
        let content = fs::read_to_string(&created).expect("read demo.ws");
        let parsed = crate::ws_file::parse_ws_file(&content).expect("seeded .ws must parse");
        assert_eq!(parsed, crate::ws_file::default_ws_file_doc());
    }

    #[test]
    fn workspace_open_patches_reversed_site_scope_options_preserving_user_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let site_dir = dir.path().join(".floatsuite/site");
        fs::create_dir_all(&site_dir).expect("mkdir site");
        let scope_path = site_dir.join(crate::site::SITE_SCOPE_FILENAME);
        let legacy_reversed = concat!(
            "mode = \"in_scope\"\n",
            "include = [\"*.corp.test\"]\n",
            "exclude = []\n",
            "[layout.fields.mode]\n",
            "options = [\n",
            "  \"all | 全部自动收录\",\n",
            "  \"in_scope | 仅 Scope 内\",\n",
            "  \"manual | 仅手动收录\",\n",
            "]\n",
        );
        fs::write(&scope_path, legacy_reversed).expect("write legacy scope");

        let _ws = Workspace::open(dir.path().to_path_buf()).expect("open workspace");
        let updated = fs::read_to_string(&scope_path).expect("read patched scope");
        assert!(updated.contains("\"全部自动收录 | all\""));
        assert!(updated.contains("\"仅 Scope 内 | in_scope\""));
        assert!(updated.contains("\"仅手动收录 | manual\""));
        let parsed = crate::site::SiteScopeConfig::load_from_site_dir(&site_dir);
        assert_eq!(parsed.mode, crate::site::SiteCaptureMode::InScope);
        assert_eq!(parsed.include, vec!["*.corp.test".to_owned()]);
    }
}
