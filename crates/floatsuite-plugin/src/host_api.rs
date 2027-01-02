//! Rust-native `globalThis.fs` acceleration API injected into QuickJS contexts:
//! `fs.crypto`, `fs.encoding`, `fs.compress`, and `fs.log`.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes128Gcm, Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use floatsuite_core::http_wire::{decompress_body_prefix, split_head_and_body};
use floatsuite_core::plugin_storage::{
    PluginDirEntry, PluginFileStat, PluginSqlExecResult, PluginSqlParams, PluginSqlRow,
    PluginSqlValue, PluginStorageManager,
};
use floatsuite_core::storage::{HistoryFilter, HistoryStore};
use hmac::{Hmac, Mac};
use md5::Md5;
use rand::RngCore;
use rquickjs::function::Opt;
use rquickjs::{Array, ArrayBuffer, Ctx, Error, Exception, Function, Object, Result, TypedArray, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

use crate::runtime::LogSink;
use crate::types::{
    NewRepeaterSpec, NewWsRepeaterSpec, OpenDiffSpec, PLUGIN_BUNDLE_ENTRY_FILES, PluginBadgeSpec,
    PluginDialogFilter, PluginDialogKind, PluginDialogRequest, PluginLogLevel, PluginNoticeAction,
    PluginNoticePatch, PluginNoticeSpec, PluginNoticeTarget, PluginUiButtonVariant, PluginUiTone,
    SendToTerminalSpec,
};

/// Maximum decompressed size allowed for `fs.compress.*` (32 MiB) to prevent zip bombs.
pub(crate) const MAX_GZIP_DECOMPRESS_BYTES: usize = 32 * 1024 * 1024;
/// Maximum size allowed for `fs.crypto.randomBytes` (1 MiB).
const MAX_RANDOM_BYTES: usize = 1024 * 1024;
/// Maximum size allowed for a single `fs.bundle` read/write file (16 MiB).
pub const MAX_PLUGIN_BUNDLE_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum keys stored per plugin in the shared cross-pool in-memory `floatsuite.cache`.
const MAX_PLUGIN_CACHE_KEYS: usize = 4_096;
/// Maximum serialized byte size of a single `floatsuite.cache` value (256 KiB).
const MAX_PLUGIN_CACHE_VALUE_BYTES: usize = 256 * 1024;
/// Relative filename inside each plugin's data dir used for UI `stateKey` persistence.
const PLUGIN_UI_STATE_FILE: &str = ".ui-state.json";

#[derive(Debug, Clone)]
struct MemCacheEntry {
    json: String,
    expires_at: Option<Instant>,
    updated_at: Instant,
}

impl MemCacheEntry {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|exp| now >= exp)
    }
}

type PluginMemCacheMap = HashMap<String, HashMap<String, MemCacheEntry>>;

/// Callback invoked whenever any plugin mutates its `.floatsuite/data/<plugin-id>/` storage.
pub type StateChangeSink = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// Execution mode for plugin host services (`Live` is unrestricted; `DryRun` is used only by
/// `check_plugin_source` to mock network/exec and isolate disk writes in memory).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PluginHostMode {
    #[default]
    Live,
    DryRun,
}

/// Immediate host UI/workbench action emitted by a plugin from any non-render hook or task.
#[derive(Debug, Clone, PartialEq)]
pub enum PluginHostEvent {
    Notify {
        plugin_id: String,
        message: String,
        tone: PluginUiTone,
    },
    NoticePush {
        plugin_id: String,
        spec: PluginNoticeSpec,
    },
    NoticeUpdate {
        plugin_id: String,
        key: String,
        patch: PluginNoticePatch,
    },
    NoticeDismiss {
        plugin_id: String,
        key: String,
    },
    NoticeClear {
        plugin_id: String,
    },
    SetBadge {
        plugin_id: String,
        badge: Option<PluginBadgeSpec>,
    },
    CopyClipboard {
        text: String,
    },
    OpenRepeater(NewRepeaterSpec),
    OpenWsRepeater(NewWsRepeaterSpec),
    OpenDiff(OpenDiffSpec),
    RunTerminal(SendToTerminalSpec),
    OpenWorkspaceFile {
        relative_path: String,
    },
    OpenBrowser {
        url: Option<String>,
        browser: Option<String>,
        use_proxy: bool,
    },
    BrowserConsoleLog {
        source_label: String,
        target_title: String,
        code: String,
        result_text: String,
        ok: bool,
        elapsed_ms: u64,
    },
    HistoryChanged,
}

/// Callback sink invoked when a plugin triggers an immediate host action (`fs.notify`, etc.).
pub type HostEventSink = Arc<dyn Fn(PluginHostEvent) + Send + Sync>;

/// Cross-platform clipboard abstraction for synchronous `fs.clipboard.{read,write}`.
pub trait ClipboardProvider: Send + Sync {
    fn read_text(&self) -> std::result::Result<Option<String>, String>;
    fn write_text(&self, text: &str) -> std::result::Result<(), String>;
}

/// Desktop clipboard provider backed by `arboard` (safe from worker threads on macOS/Win/Linux).
///
/// Keeps a persistent `arboard::Clipboard` handle across calls so Linux X11/Wayland clipboard
/// ownership is not immediately revoked when `write_text` returns.
#[derive(Default)]
pub struct SystemClipboardProvider {
    handle: Mutex<Option<arboard::Clipboard>>,
}

impl SystemClipboardProvider {
    fn should_drop_handle(err: &arboard::Error) -> bool {
        !matches!(
            err,
            arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure
        )
    }

    fn with_clipboard<R>(
        &self,
        f: impl FnOnce(&mut arboard::Clipboard) -> std::result::Result<R, arboard::Error>,
    ) -> std::result::Result<R, arboard::Error> {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(arboard::Clipboard::new()?);
        }
        let res = f(slot.as_mut().expect("clipboard initialized"));
        if let Err(ref err) = res
            && Self::should_drop_handle(err)
        {
            *slot = None;
        }
        res
    }
}

impl ClipboardProvider for SystemClipboardProvider {
    fn read_text(&self) -> std::result::Result<Option<String>, String> {
        match self.with_clipboard(arboard::Clipboard::get_text) {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(format!("clipboard read failed: {e}")),
        }
    }

    fn write_text(&self, text: &str) -> std::result::Result<(), String> {
        self.with_clipboard(|cb| cb.set_text(text.to_owned()))
            .map_err(|e| format!("clipboard write failed: {e}"))
    }
}

/// Pure in-memory clipboard provider for headless CI tests and `DryRun` verification.
#[derive(Default)]
pub struct MemoryClipboardProvider {
    text: Mutex<Option<String>>,
}

impl MemoryClipboardProvider {
    pub fn new(initial: Option<String>) -> Self {
        Self {
            text: Mutex::new(initial),
        }
    }
}

impl ClipboardProvider for MemoryClipboardProvider {
    fn read_text(&self) -> std::result::Result<Option<String>, String> {
        Ok(self
            .text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn write_text(&self, text: &str) -> std::result::Result<(), String> {
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
        Ok(())
    }
}

/// Cross-platform native file/folder dialog abstraction for `floatsuite.dialog.*`.
pub trait DialogProvider: Send + Sync {
    /// Opens an interactive file/folder picker and returns the chosen paths (or `Ok(None)` when
    /// the user cancels).
    fn pick(
        &self,
        req: &PluginDialogRequest,
    ) -> std::result::Result<Option<Vec<PathBuf>>, String>;
}

/// Pure in-memory dialog provider for headless tests and `DryRun` verification.
#[derive(Default)]
pub struct MemoryDialogProvider {
    queue: Mutex<std::collections::VecDeque<Option<Vec<PathBuf>>>>,
}

impl MemoryDialogProvider {
    pub fn new(responses: Vec<Option<Vec<PathBuf>>>) -> Self {
        Self {
            queue: Mutex::new(responses.into_iter().collect()),
        }
    }

    pub fn push(&self, resp: Option<Vec<PathBuf>>) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(resp);
    }
}

impl DialogProvider for MemoryDialogProvider {
    fn pick(
        &self,
        _req: &PluginDialogRequest,
    ) -> std::result::Result<Option<Vec<PathBuf>>, String> {
        Ok(self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .flatten())
    }
}

/// Synthetic WebSocket server script injected during `check_plugin` dry-runs (`test_ws`) so
/// plugins using `floatsuite.ws.connect(...)` can be verified offline without real sockets.
#[derive(Debug, Clone, Default)]
pub struct DryRunWsMock {
    pub url_pattern: Option<String>,
    pub recv_messages: Vec<String>,
    pub error: Option<String>,
}

/// Synthetic native dialog response injected during `check_plugin` dry-runs (`test_dialog`).
#[derive(Debug, Clone, Default)]
pub struct DryRunDialogMock {
    pub kind: Option<PluginDialogKind>,
    pub paths: Vec<PathBuf>,
}

/// Which plugin hook is currently executing on a QuickJS worker thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HookKind {
    #[default]
    Load,
    Request,
    Response,
    WsMessage,
    Render,
    Search,
    Event,
    Action,
    Task,
    Lifecycle,
}

type SandboxBundleOverlay = HashMap<(String, PathBuf), Vec<u8>>;
type DryRunFileOverlay = HashMap<PathBuf, Option<Vec<u8>>>;

/// Synthetic HTTP response stub injected during `check_plugin` dry-runs (`test_http`) so active
/// probes, detectors, and `onTask` workflows can be verified deterministically without network IO.
#[derive(Debug, Clone)]
pub struct DryRunHttpMock {
    pub method: Option<String>,
    pub url_pattern: Option<String>,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Sanitized + host-internal AI configuration snapshot synced from FloatSuite's user settings
/// (`ai.toml` + discovered `/models`) into [`PluginStateStore`].
///
/// Plugins can inspect sanitized model metadata (`floatsuite.ai.config()` / `listModels()`) and
/// borrow any configured model/reasoning tier without ever seeing `api_key`.
#[derive(Debug, Clone, Default)]
pub struct PluginAiHostConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning_effort: String,
    pub temperature: Option<f64>,
    pub max_tokens: u64,
    pub context_window: u64,
    pub max_tool_rounds: usize,
    pub models: Vec<floatsuite_core::workspace::AiModelProfile>,
    pub discovered_models: Vec<String>,
}

impl PluginAiHostConfig {
    /// Returns `true` when the user has configured an AI endpoint (base URL + API key or local
    /// Ollama/vLLM-style localhost URL where keys are optional).
    pub fn is_configured(&self) -> bool {
        let base = self.base_url.trim();
        if base.is_empty() {
            return false;
        }
        if !self.api_key.trim().is_empty() {
            return true;
        }
        let low = base.to_ascii_lowercase();
        low.contains("://127.0.0.1")
            || low.contains("://localhost")
            || low.contains("://[::1]")
            || low.contains("://0.0.0.0")
    }
}

/// Synthetic tool call returned by a [`DryRunAiMock`] in `check_plugin` dry-runs.
#[derive(Debug, Clone)]
pub struct DryRunAiToolCall {
    pub id: Option<String>,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Synthetic AI completion stub injected during `check_plugin` dry-runs (`test_ai`) so plugins
/// using `floatsuite.ai.{chat,json,agent}` can be verified offline without network calls.
#[derive(Debug, Clone, Default)]
pub struct DryRunAiMock {
    pub model: Option<String>,
    pub match_text: Option<String>,
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<DryRunAiToolCall>,
    pub error: Option<String>,
}

/// Snapshot of detected system GUI browsers + optional on-demand Moli headless engine synced from
/// FloatSuite's workbench into [`PluginStateStore`].
#[derive(Debug, Clone, Default)]
pub struct PluginBrowserHostConfig {
    pub browsers: Vec<floatsuite_core::browser::DetectedBrowser>,
    pub preferred_browser: String,
    /// Active CDP HTTP endpoint currently connected in `console.browser`.
    pub active_cdp_url: Option<String>,
    /// Active browser Tab target ID selected in `console.browser`.
    pub active_cdp_target_id: Option<String>,
    /// Active browser Tab WebSocket debugger URL selected in `console.browser`.
    pub active_cdp_ws_url: Option<String>,
    /// Active browser Tab title selected in `console.browser`.
    pub active_cdp_target_title: String,
}

/// Synthetic Moli headless render stub injected during `check_plugin` dry-runs (`test_browser`).
#[derive(Debug, Clone, Default)]
pub struct DryRunBrowserMock {
    pub url_pattern: Option<String>,
    pub status: Option<u16>,
    pub final_url: Option<String>,
    pub title: Option<String>,
    pub content: Option<String>,
    pub html: Option<String>,
    pub network: Option<serde_json::Value>,
    pub screenshot_base64: Option<String>,
    pub error: Option<String>,
}

/// Synthetic local command execution stub injected during `check_plugin` dry-runs (`test_exec`)
/// so plugins invoking `floatsuite.exec` / `floatsuite.shell` can be verified offline without
/// spawning real OS processes.
#[derive(Debug, Clone, Default)]
pub struct DryRunExecMock {
    pub program: Option<String>,
    pub match_text: Option<String>,
    pub code: Option<i32>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub timed_out: bool,
    pub error: Option<String>,
}

/// Thread-safe per-plugin data storage (`.floatsuite/data/<plugin-id>/`) and live host services
/// handle shared across all QuickJS workers, proxy hooks, and background task workers.
#[derive(Clone)]
pub struct PluginStateStore {
    storage: PluginStorageManager,
    /// Cross-workspace persistent per-plugin home directory root (`~/.floatsuite/plugin-home/<id>/`).
    home_storage: PluginStorageManager,
    /// Lightweight per-plugin cache for declarative UI `stateKey` bindings (backed by
    /// `<workspace>/.floatsuite/data/<plugin-id>/.ui-state.json`).
    ui_state_cache: Arc<RwLock<HashMap<String, HashMap<String, serde_json::Value>>>>,
    /// Zero-disk-IO in-memory cache (`floatsuite.cache`) shared across all 4 QuickJS worker
    /// pools (Fast / Render / Interactive / Task), isolated per plugin and cleared on workspace
    /// switch.
    mem_cache: Arc<RwLock<PluginMemCacheMap>>,
    /// Lock-free-readable per-plugin revision cache so UI queries (`plugin_state_revision`)
    /// never block behind disk or SQLite writes.
    revisions: Arc<RwLock<HashMap<String, Arc<AtomicU64>>>>,
    on_change: Arc<RwLock<Option<StateChangeSink>>>,
    bundle_roots: Arc<RwLock<HashMap<String, PathBuf>>>,
    /// When `Some`, `fs.bundle.write*` writes into this in-memory overlay instead of disk
    /// (used by isolated `check_plugin` sandbox dry-runs).
    sandbox_bundle_overlay: Arc<RwLock<Option<SandboxBundleOverlay>>>,
    mode: Arc<RwLock<PluginHostMode>>,
    history_store: Arc<RwLock<Option<Arc<HistoryStore>>>>,
    workspace_root: Arc<RwLock<Option<PathBuf>>>,
    proxy_addr: Arc<RwLock<Option<String>>>,
    proxy_listen_port: Arc<AtomicU16>,
    plugin_internal_token: Arc<RwLock<Option<String>>>,
    network_rules: Arc<RwLock<floatsuite_core::proxy_rules::ProxyRuntimeRules>>,
    runtime_config: Arc<RwLock<floatsuite_core::workspace::PluginRuntimeConfig>>,
    host_event_sink: Arc<RwLock<Option<HostEventSink>>>,
    clipboard: Arc<RwLock<Arc<dyn ClipboardProvider>>>,
    dialog: Arc<RwLock<Arc<dyn DialogProvider>>>,
    dry_run_file_overlay: Arc<RwLock<DryRunFileOverlay>>,
    dry_run_http_mocks: Arc<RwLock<Vec<DryRunHttpMock>>>,
    ai_config: Arc<RwLock<PluginAiHostConfig>>,
    dry_run_ai_mocks: Arc<Mutex<std::collections::VecDeque<DryRunAiMock>>>,
    browser_config: Arc<RwLock<PluginBrowserHostConfig>>,
    dry_run_browser_mocks: Arc<Mutex<std::collections::VecDeque<DryRunBrowserMock>>>,
    dry_run_exec_mocks: Arc<Mutex<std::collections::VecDeque<DryRunExecMock>>>,
    dry_run_ws_mocks: Arc<Mutex<std::collections::VecDeque<DryRunWsMock>>>,
    dry_run_dialog_mocks: Arc<Mutex<std::collections::VecDeque<DryRunDialogMock>>>,
    task_manager: Arc<RwLock<Weak<crate::tasks::PluginTaskManager>>>,
}

impl Default for PluginStateStore {
    fn default() -> Self {
        Self {
            storage: PluginStorageManager::new(),
            home_storage: PluginStorageManager::new(),
            ui_state_cache: Arc::new(RwLock::new(HashMap::new())),
            mem_cache: Arc::new(RwLock::new(HashMap::new())),
            revisions: Arc::new(RwLock::new(HashMap::new())),
            on_change: Arc::new(RwLock::new(None)),
            bundle_roots: Arc::new(RwLock::new(HashMap::new())),
            sandbox_bundle_overlay: Arc::new(RwLock::new(None)),
            mode: Arc::new(RwLock::new(PluginHostMode::Live)),
            history_store: Arc::new(RwLock::new(None)),
            workspace_root: Arc::new(RwLock::new(None)),
            proxy_addr: Arc::new(RwLock::new(None)),
            proxy_listen_port: Arc::new(AtomicU16::new(0)),
            plugin_internal_token: Arc::new(RwLock::new(None)),
            network_rules: Arc::new(RwLock::new(
                floatsuite_core::proxy_rules::ProxyRuntimeRules::default(),
            )),
            runtime_config: Arc::new(RwLock::new(
                floatsuite_core::workspace::PluginRuntimeConfig::default(),
            )),
            host_event_sink: Arc::new(RwLock::new(None)),
            clipboard: Arc::new(RwLock::new(Arc::new(MemoryClipboardProvider::default()))),
            dialog: Arc::new(RwLock::new(Arc::new(MemoryDialogProvider::default()))),
            dry_run_file_overlay: Arc::new(RwLock::new(HashMap::new())),
            dry_run_http_mocks: Arc::new(RwLock::new(Vec::new())),
            ai_config: Arc::new(RwLock::new(PluginAiHostConfig::default())),
            dry_run_ai_mocks: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            browser_config: Arc::new(RwLock::new(PluginBrowserHostConfig::default())),
            dry_run_browser_mocks: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            dry_run_exec_mocks: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            dry_run_ws_mocks: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            dry_run_dialog_mocks: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            task_manager: Arc::new(RwLock::new(Weak::new())),
        }
    }
}

impl PluginStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_mode(&self, mode: PluginHostMode) {
        *self.mode.write().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    pub fn mode(&self) -> PluginHostMode {
        *self.mode.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_dry_run(&self) -> bool {
        self.mode() == PluginHostMode::DryRun
    }

    /// Registers synthetic HTTP mock responses used exclusively when `mode == DryRun`.
    pub fn set_dry_run_http_mocks(&self, mocks: Vec<DryRunHttpMock>) {
        *self
            .dry_run_http_mocks
            .write()
            .unwrap_or_else(|e| e.into_inner()) = mocks;
    }

    /// Finds the first matching [`DryRunHttpMock`] for `(method, url)` (empty/wildcard pattern
    /// matches any URL; substring match is case-insensitive).
    pub fn match_dry_run_http_mock(&self, method: &str, url: &str) -> Option<DryRunHttpMock> {
        let guard = self
            .dry_run_http_mocks
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let url_low = url.to_ascii_lowercase();
        for mock in guard.iter() {
            if let Some(m) = mock.method.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && m != "*"
                && !m.eq_ignore_ascii_case(method)
            {
                continue;
            }
            if let Some(pat) = mock
                .url_pattern
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                && !url_low.contains(&pat.to_ascii_lowercase())
            {
                continue;
            }
            return Some(mock.clone());
        }
        None
    }

    /// Updates the host AI configuration snapshot synced from FloatSuite's user settings.
    pub fn set_ai_config(&self, cfg: PluginAiHostConfig) {
        *self.ai_config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    /// Returns a cloned snapshot of the current host AI configuration.
    pub fn ai_config(&self) -> PluginAiHostConfig {
        self.ai_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Registers queued synthetic AI completion mocks used exclusively when `mode == DryRun`.
    pub fn set_dry_run_ai_mocks(&self, mocks: Vec<DryRunAiMock>) {
        *self
            .dry_run_ai_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mocks.into_iter().collect();
    }

    /// Returns `true` when at least one `DryRun` AI mock is currently registered.
    pub fn has_dry_run_ai_mocks(&self) -> bool {
        !self
            .dry_run_ai_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Consumes the first matching [`DryRunAiMock`] in FIFO order for `(model, combined_prompt)`.
    pub fn pop_dry_run_ai_mock(&self, model: &str, combined_prompt: &str) -> Option<DryRunAiMock> {
        let mut queue = self
            .dry_run_ai_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prompt_low = combined_prompt.to_ascii_lowercase();
        let idx = queue.iter().position(|mock| {
            if let Some(m) = mock.model.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "*")
                && !m.eq_ignore_ascii_case(model)
            {
                return false;
            }
            if let Some(pat) = mock
                .match_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                && !prompt_low.contains(&pat.to_ascii_lowercase())
            {
                return false;
            }
            true
        })?;
        queue.remove(idx)
    }

    /// Updates the detected browser & Moli snapshot synced from the workbench host.
    pub fn set_browser_config(&self, cfg: PluginBrowserHostConfig) {
        *self
            .browser_config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    /// Returns a cloned snapshot of the current browser host config.
    pub fn browser_config(&self) -> PluginBrowserHostConfig {
        self.browser_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Registers queued synthetic browser render mocks used exclusively when `mode == DryRun`.
    pub fn set_dry_run_browser_mocks(&self, mocks: Vec<DryRunBrowserMock>) {
        *self
            .dry_run_browser_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mocks.into_iter().collect();
    }

    /// Returns `true` when at least one `DryRun` browser mock is currently registered.
    pub fn has_dry_run_browser_mocks(&self) -> bool {
        !self
            .dry_run_browser_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Consumes the first matching [`DryRunBrowserMock`] in FIFO order for `url`.
    pub fn pop_dry_run_browser_mock(&self, url: &str) -> Option<DryRunBrowserMock> {
        let mut queue = self
            .dry_run_browser_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let url_low = url.to_ascii_lowercase();
        let idx = queue.iter().position(|mock| {
            if let Some(pat) = mock
                .url_pattern
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                && !url_low.contains(&pat.to_ascii_lowercase())
            {
                return false;
            }
            true
        })?;
        queue.remove(idx)
    }

    /// Registers queued synthetic local-exec mocks used exclusively when `mode == DryRun`.
    pub fn set_dry_run_exec_mocks(&self, mocks: Vec<DryRunExecMock>) {
        *self
            .dry_run_exec_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mocks.into_iter().collect();
    }

    /// Consumes the first matching [`DryRunExecMock`] in FIFO order for `(program, cmdline)`.
    pub fn pop_dry_run_exec_mock(&self, program: &str, cmdline: &str) -> Option<DryRunExecMock> {
        let mut queue = self
            .dry_run_exec_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prog_low = program.to_ascii_lowercase();
        let cmd_low = cmdline.to_ascii_lowercase();
        let idx = queue.iter().position(|mock| {
            if let Some(p) = mock
                .program
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                && !prog_low.contains(&p.to_ascii_lowercase())
            {
                return false;
            }
            if let Some(pat) = mock
                .match_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                && !cmd_low.contains(&pat.to_ascii_lowercase())
            {
                return false;
            }
            true
        })?;
        queue.remove(idx)
    }

    pub fn attach_history_store(&self, store: Option<Arc<HistoryStore>>) {
        *self
            .history_store
            .write()
            .unwrap_or_else(|e| e.into_inner()) = store;
    }

    pub fn history_store(&self) -> Option<Arc<HistoryStore>> {
        self.history_store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_workspace_root(&self, root: Option<PathBuf>) {
        *self
            .workspace_root
            .write()
            .unwrap_or_else(|e| e.into_inner()) = root;
    }

    pub fn workspace_root(&self) -> Option<PathBuf> {
        self.workspace_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_proxy_addr(&self, addr: Option<String>) {
        let port = addr
            .as_deref()
            .and_then(|raw| {
                let trimmed = raw.trim();
                let without_scheme = trimmed
                    .split_once("://")
                    .map(|(_, rest)| rest)
                    .unwrap_or(trimmed);
                let authority = without_scheme
                    .split(['/', '?', '#'])
                    .next()
                    .unwrap_or(without_scheme)
                    .rsplit('@')
                    .next()
                    .unwrap_or(without_scheme)
                    .trim();
                let port_str = if let Some(after_bracket) = authority.strip_prefix('[') {
                    let end = after_bracket.find(']')?;
                    after_bracket[end + 1..].strip_prefix(':')?
                } else {
                    authority.rsplit_once(':')?.1
                };
                port_str.parse::<u16>().ok()
            })
            .unwrap_or(0);
        *self.proxy_addr.write().unwrap_or_else(|e| e.into_inner()) = addr;
        self.proxy_listen_port.store(port, Ordering::Release);
    }

    pub fn proxy_addr(&self) -> Option<String> {
        self.proxy_addr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Lock-free fast-path self-proxy target check: compares `target_port` against the cached
    /// `AtomicU16` proxy listen port first so 99.9% of traffic returns `false` with zero locks
    /// and zero `String` allocations.
    #[inline]
    pub(crate) fn is_self_proxy_target(&self, target_host: &str, target_port: u16) -> bool {
        let listen_port = self.proxy_listen_port.load(Ordering::Acquire);
        if listen_port == 0 || target_port != listen_port {
            return false;
        }
        let guard = self.proxy_addr.read().unwrap_or_else(|e| e.into_inner());
        crate::manager::is_self_proxy_target(guard.as_deref(), target_host, target_port)
    }

    /// Sets the per-session secret token attached to `X-FloatSuite-Plugin-Internal` when plugins
    /// send active HTTP probes through the local FloatSuite proxy (`proxy: true`).
    pub fn set_plugin_internal_token(&self, token: Option<String>) {
        *self
            .plugin_internal_token
            .write()
            .unwrap_or_else(|e| e.into_inner()) = token.filter(|t| !t.trim().is_empty());
    }

    /// Returns the configured per-session secret token for local proxy internal bypass, if set.
    pub fn plugin_internal_token(&self) -> Option<String> {
        self.plugin_internal_token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Updates FloatSuite-wide upstream proxy & hostname resolution rules used by plugin
    /// `fs.http.*`, `fetch()`, and `fs.net.tcp*` calls.
    pub fn set_network_rules(&self, rules: floatsuite_core::proxy_rules::ProxyRuntimeRules) {
        *self.network_rules.write().unwrap_or_else(|e| e.into_inner()) = rules;
    }

    /// Returns a snapshot of the active FloatSuite-wide upstream proxy & hostname rules.
    pub fn network_rules(&self) -> floatsuite_core::proxy_rules::ProxyRuntimeRules {
        self.network_rules
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Updates live plugin runtime limits (pool sizes, timeouts, batch concurrency, VM memory).
    pub fn set_runtime_config(&self, config: floatsuite_core::workspace::PluginRuntimeConfig) {
        *self
            .runtime_config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = config.normalized();
    }

    /// Returns a snapshot of the active normalized plugin runtime limits.
    pub fn runtime_config(&self) -> floatsuite_core::workspace::PluginRuntimeConfig {
        self.runtime_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_host_event_sink(&self, sink: Option<HostEventSink>) {
        *self
            .host_event_sink
            .write()
            .unwrap_or_else(|e| e.into_inner()) = sink;
    }

    pub fn emit_host_event(&self, event: PluginHostEvent) {
        if self.is_dry_run() {
            return;
        }
        let sink = self
            .host_event_sink
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = sink {
            cb(event);
        }
    }

    pub fn set_clipboard_provider(&self, provider: Arc<dyn ClipboardProvider>) {
        *self.clipboard.write().unwrap_or_else(|e| e.into_inner()) = provider;
    }

    pub fn clipboard_provider(&self) -> Arc<dyn ClipboardProvider> {
        self.clipboard
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_dialog_provider(&self, provider: Arc<dyn DialogProvider>) {
        *self.dialog.write().unwrap_or_else(|e| e.into_inner()) = provider;
    }

    pub fn dialog_provider(&self) -> Arc<dyn DialogProvider> {
        self.dialog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_dry_run_ws_mocks(&self, mocks: Vec<DryRunWsMock>) {
        *self
            .dry_run_ws_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mocks.into_iter().collect();
    }

    pub fn pop_dry_run_ws_mock(&self, url: &str) -> Option<DryRunWsMock> {
        let mut queue = self
            .dry_run_ws_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let url_low = url.to_ascii_lowercase();
        let idx = queue.iter().position(|mock| {
            if let Some(pat) = mock
                .url_pattern
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                && !url_low.contains(&pat.to_ascii_lowercase())
            {
                return false;
            }
            true
        })?;
        queue.remove(idx)
    }

    pub fn set_dry_run_dialog_mocks(&self, mocks: Vec<DryRunDialogMock>) {
        *self
            .dry_run_dialog_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mocks.into_iter().collect();
    }

    pub fn pop_dry_run_dialog_mock(&self, kind: PluginDialogKind) -> Option<DryRunDialogMock> {
        let mut queue = self
            .dry_run_dialog_mocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let idx = queue
            .iter()
            .position(|mock| mock.kind.is_none_or(|k| k == kind))?;
        queue.remove(idx)
    }

    pub(crate) fn dry_run_file_overlay(&self) -> &Arc<RwLock<DryRunFileOverlay>> {
        &self.dry_run_file_overlay
    }

    pub(crate) fn bundle_root_opt(&self, plugin_id: &str) -> Option<PathBuf> {
        self.bundle_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(plugin_id)
            .cloned()
    }

    pub(crate) fn notify_plugin_changed(&self, plugin_id: &str) {
        self.bump_revision_and_notify(plugin_id);
    }

    pub fn attach_task_manager(&self, mgr: Option<&Arc<crate::tasks::PluginTaskManager>>) {
        *self
            .task_manager
            .write()
            .unwrap_or_else(|e| e.into_inner()) = mgr.map(Arc::downgrade).unwrap_or_default();
    }

    pub fn task_manager(&self) -> Option<Arc<crate::tasks::PluginTaskManager>> {
        self.task_manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
    }

    pub fn set_change_sink(&self, sink: Option<StateChangeSink>) {
        let mut guard = self.on_change.write().unwrap_or_else(|e| e.into_inner());
        *guard = sink;
    }

    /// Attaches (or detaches) the current workspace plugin data root (`<workspace>/.floatsuite/data`),
    /// closing cached per-plugin SQLite handles and clearing UI state & in-memory caches atomically.
    pub fn attach_workspace_data_dir(&self, data_dir: Option<PathBuf>) {
        self.storage.set_data_root(data_dir);
        self.ui_state_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.mem_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.revisions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn cache_get(&self, plugin_id: &str, key: &str) -> Option<String> {
        let now = Instant::now();
        let guard = self.mem_cache.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(plugin_id)?.get(key)?;
        if entry.is_expired(now) {
            None
        } else {
            Some(entry.json.clone())
        }
    }

    pub fn cache_has(&self, plugin_id: &str, key: &str) -> bool {
        let now = Instant::now();
        let guard = self.mem_cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(plugin_id)
            .and_then(|m| m.get(key))
            .is_some_and(|e| !e.is_expired(now))
    }

    fn prune_plugin_cache(map: &mut HashMap<String, MemCacheEntry>, now: Instant) {
        map.retain(|_, v| !v.is_expired(now));
        if map.len() >= MAX_PLUGIN_CACHE_KEYS {
            let excess = map.len() - MAX_PLUGIN_CACHE_KEYS + 1;
            let mut oldest: Vec<(String, Instant)> = map
                .iter()
                .map(|(k, v)| (k.clone(), v.updated_at))
                .collect();
            oldest.sort_by_key(|(_, ts)| *ts);
            for (k, _) in oldest.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    pub fn cache_set(
        &self,
        plugin_id: &str,
        key: String,
        json: String,
        ttl_ms: Option<u64>,
    ) -> std::result::Result<(), String> {
        if json.len() > MAX_PLUGIN_CACHE_VALUE_BYTES {
            return Err(format!(
                "floatsuite.cache value exceeds {} KiB limit",
                MAX_PLUGIN_CACHE_VALUE_BYTES / 1024
            ));
        }
        let now = Instant::now();
        let expires_at = ttl_ms
            .filter(|&ms| ms > 0)
            .and_then(|ms| now.checked_add(Duration::from_millis(ms)));
        let mut guard = self.mem_cache.write().unwrap_or_else(|e| e.into_inner());
        let map = guard.entry(plugin_id.to_owned()).or_default();
        if !map.contains_key(&key) && map.len() >= MAX_PLUGIN_CACHE_KEYS {
            Self::prune_plugin_cache(map, now);
        }
        map.insert(
            key,
            MemCacheEntry {
                json,
                expires_at,
                updated_at: now,
            },
        );
        Ok(())
    }

    pub fn cache_set_if_absent(
        &self,
        plugin_id: &str,
        key: String,
        json: String,
        ttl_ms: Option<u64>,
    ) -> std::result::Result<bool, String> {
        if json.len() > MAX_PLUGIN_CACHE_VALUE_BYTES {
            return Err(format!(
                "floatsuite.cache value exceeds {} KiB limit",
                MAX_PLUGIN_CACHE_VALUE_BYTES / 1024
            ));
        }
        let now = Instant::now();
        let expires_at = ttl_ms
            .filter(|&ms| ms > 0)
            .and_then(|ms| now.checked_add(Duration::from_millis(ms)));
        let mut guard = self.mem_cache.write().unwrap_or_else(|e| e.into_inner());
        let map = guard.entry(plugin_id.to_owned()).or_default();
        if let Some(existing) = map.get(&key)
            && !existing.is_expired(now)
        {
            return Ok(false);
        }
        if !map.contains_key(&key) && map.len() >= MAX_PLUGIN_CACHE_KEYS {
            Self::prune_plugin_cache(map, now);
        }
        map.insert(
            key,
            MemCacheEntry {
                json,
                expires_at,
                updated_at: now,
            },
        );
        Ok(true)
    }

    pub fn cache_incr(
        &self,
        plugin_id: &str,
        key: String,
        delta: f64,
        ttl_ms: Option<u64>,
    ) -> f64 {
        let now = Instant::now();
        let mut guard = self.mem_cache.write().unwrap_or_else(|e| e.into_inner());
        let map = guard.entry(plugin_id.to_owned()).or_default();
        let (prev_val, prev_exp) = match map.get(&key) {
            Some(e) if !e.is_expired(now) => (
                serde_json::from_str::<f64>(&e.json).unwrap_or(0.0),
                e.expires_at,
            ),
            _ => (0.0, None),
        };
        let next = prev_val + delta;
        let expires_at = match ttl_ms {
            Some(ms) if ms > 0 => now.checked_add(Duration::from_millis(ms)),
            Some(_) => None,
            None => prev_exp,
        };
        if !map.contains_key(&key) && map.len() >= MAX_PLUGIN_CACHE_KEYS {
            Self::prune_plugin_cache(map, now);
        }
        let json = if next.fract() == 0.0 && next.abs() <= 9_007_199_254_740_991.0 {
            (next as i64).to_string()
        } else {
            next.to_string()
        };
        map.insert(
            key,
            MemCacheEntry {
                json,
                expires_at,
                updated_at: now,
            },
        );
        next
    }

    pub fn cache_delete(&self, plugin_id: &str, key: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.mem_cache.write().unwrap_or_else(|e| e.into_inner());
        guard
            .get_mut(plugin_id)
            .and_then(|m| m.remove(key))
            .is_some_and(|e| !e.is_expired(now))
    }

    pub fn cache_clear(&self, plugin_id: &str) {
        let mut guard = self.mem_cache.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(plugin_id);
    }

    pub fn cache_keys(&self, plugin_id: &str, prefix: Option<&str>) -> Vec<String> {
        let now = Instant::now();
        let guard = self.mem_cache.read().unwrap_or_else(|e| e.into_inner());
        let Some(map) = guard.get(plugin_id) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = map
            .iter()
            .filter(|(k, v)| !v.is_expired(now) && prefix.is_none_or(|p| k.starts_with(p)))
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    }

    pub fn cache_size(&self, plugin_id: &str) -> usize {
        let now = Instant::now();
        let guard = self.mem_cache.read().unwrap_or_else(|e| e.into_inner());
        guard.get(plugin_id).map_or(0, |m| {
            m.values().filter(|v| !v.is_expired(now)).count()
        })
    }

    pub fn workspace_data_dir(&self) -> Option<PathBuf> {
        self.storage.data_root()
    }

    /// Attaches (or detaches) the cross-workspace persistent per-plugin home root
    /// (`~/.floatsuite/plugin-home` in production, isolated temp dir in `DryRun`).
    pub fn attach_plugin_home_dir(&self, home_dir: Option<PathBuf>) {
        self.home_storage.set_data_root(home_dir);
    }

    pub fn plugin_home_root(&self) -> Option<PathBuf> {
        self.home_storage.data_root()
    }

    pub fn home_dir_path(&self, plugin_id: &str) -> std::result::Result<PathBuf, String> {
        self.home_storage
            .plugin_dir(plugin_id)
            .map_err(|_| "plugin home directory is not configured".to_owned())
    }

    pub fn home_resolve_path(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<PathBuf, String> {
        self.home_storage
            .resolve_path(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn home_ensure_dir(&self, plugin_id: &str) -> std::result::Result<PathBuf, String> {
        self.home_storage
            .ensure_plugin_dir(plugin_id)
            .map_err(|e| e.to_string())
    }

    pub fn home_exists(&self, plugin_id: &str, rel: &str) -> std::result::Result<bool, String> {
        self.home_storage
            .exists(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn home_stat(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Option<PluginFileStat>, String> {
        self.home_storage
            .stat(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn home_list(
        &self,
        plugin_id: &str,
        rel_dir: &str,
    ) -> std::result::Result<Vec<PluginDirEntry>, String> {
        self.home_storage
            .list(plugin_id, rel_dir)
            .map_err(|e| e.to_string())
    }

    pub fn home_mkdir(&self, plugin_id: &str, rel_dir: &str) -> std::result::Result<bool, String> {
        let created = self
            .home_storage
            .mkdir(plugin_id, rel_dir)
            .map_err(|e| e.to_string())?;
        if created {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(created)
    }

    pub fn home_read_text(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Option<String>, String> {
        self.home_storage
            .read_text(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn home_read_bytes(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        self.home_storage
            .read_bytes(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn home_write_text(
        &self,
        plugin_id: &str,
        rel: &str,
        text: &str,
    ) -> std::result::Result<(), String> {
        self.home_storage
            .write_text(plugin_id, rel, text)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn home_append_text(
        &self,
        plugin_id: &str,
        rel: &str,
        text: &str,
    ) -> std::result::Result<(), String> {
        self.home_storage
            .append_text(plugin_id, rel, text)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn home_write_bytes(
        &self,
        plugin_id: &str,
        rel: &str,
        bytes: &[u8],
    ) -> std::result::Result<(), String> {
        self.home_storage
            .write_bytes(plugin_id, rel, bytes)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn home_remove(&self, plugin_id: &str, rel: &str) -> std::result::Result<bool, String> {
        let removed = self
            .home_storage
            .remove(plugin_id, rel)
            .map_err(|e| e.to_string())?;
        if removed {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(removed)
    }

    pub fn home_clear(&self, plugin_id: &str) -> std::result::Result<bool, String> {
        let cleared = self
            .home_storage
            .clear(plugin_id)
            .map_err(|e| e.to_string())?;
        if cleared {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(cleared)
    }

    pub fn home_sqlite_exec(
        &self,
        plugin_id: &str,
        db_rel: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<PluginSqlExecResult, String> {
        let res = self
            .home_storage
            .sqlite_exec(plugin_id, db_rel, sql, params)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(res)
    }

    pub fn home_sqlite_query(
        &self,
        plugin_id: &str,
        db_rel: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<Vec<PluginSqlRow>, String> {
        self.home_storage
            .sqlite_query(plugin_id, db_rel, sql, params)
            .map_err(|e| e.to_string())
    }

    pub fn home_sqlite_query_table(
        &self,
        plugin_id: &str,
        db_rel: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<(Vec<String>, Vec<Vec<PluginSqlValue>>), String> {
        self.home_storage
            .sqlite_query_table(plugin_id, db_rel, sql, params)
            .map_err(|e| e.to_string())
    }

    pub fn home_sqlite_tables(
        &self,
        plugin_id: &str,
        db_rel: &str,
    ) -> std::result::Result<Vec<String>, String> {
        self.home_storage
            .sqlite_tables(plugin_id, db_rel)
            .map_err(|e| e.to_string())
    }

    fn bump_revision_and_notify(&self, plugin_id: &str) {
        let rev = {
            if let Some(atom) = self
                .revisions
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(plugin_id)
            {
                atom.fetch_add(1, Ordering::AcqRel).saturating_add(1)
            } else {
                let mut map = self.revisions.write().unwrap_or_else(|e| e.into_inner());
                let atom = map
                    .entry(plugin_id.to_owned())
                    .or_insert_with(|| Arc::new(AtomicU64::new(0)));
                atom.fetch_add(1, Ordering::AcqRel).saturating_add(1)
            }
        };
        self.notify_change(plugin_id, rev);
    }

    fn notify_change(&self, plugin_id: &str, rev: u64) {
        let sink = self
            .on_change
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = sink {
            cb(plugin_id, rev);
        }
    }

    /// Runs `f` with a borrowed reference to `plugin_id`'s cached UI state map (loading
    /// `.ui-state.json` at most once), avoiding repeated RwLock acquisitions and value clones
    /// when hydrating an entire rendered UI page tree.
    pub(crate) fn with_ui_state_map<R>(
        &self,
        plugin_id: &str,
        f: impl FnOnce(&HashMap<String, serde_json::Value>) -> R,
    ) -> R {
        {
            let guard = self
                .ui_state_cache
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(map) = guard.get(plugin_id) {
                return f(map);
            }
        }
        let loaded: HashMap<String, serde_json::Value> = self
            .storage
            .read_text(plugin_id, PLUGIN_UI_STATE_FILE)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let mut guard = self
            .ui_state_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let map = guard.entry(plugin_id.to_owned()).or_insert(loaded);
        f(map)
    }

    /// Reads a persisted UI `stateKey` value for `plugin_id` (backed by `.ui-state.json`).
    pub fn get_ui_state(&self, plugin_id: &str, key: &str) -> Option<serde_json::Value> {
        self.with_ui_state_map(plugin_id, |map| map.get(key).cloned())
    }

    /// Persists a UI `stateKey` value for `plugin_id` into `<data>/<plugin-id>/.ui-state.json`.
    pub fn set_ui_state(
        &self,
        plugin_id: &str,
        key: String,
        value: serde_json::Value,
    ) -> std::result::Result<(), String> {
        let snapshot = {
            let mut cache = self
                .ui_state_cache
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let entry = cache.entry(plugin_id.to_owned()).or_insert_with(|| {
                self.storage
                    .read_text(plugin_id, PLUGIN_UI_STATE_FILE)
                    .ok()
                    .flatten()
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default()
            });
            entry.insert(key, value);
            entry.clone()
        };
        if self.storage.data_root().is_some() {
            let text = serde_json::to_string_pretty(&snapshot)
                .map_err(|e| format!("serialize ui state error: {e}"))?;
            self.storage
                .write_text(plugin_id, PLUGIN_UI_STATE_FILE, &text)
                .map_err(|e| e.to_string())?;
        }
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn clear_all(&self) {
        self.ui_state_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.mem_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.revisions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn revision(&self, plugin_id: &str) -> u64 {
        self.revisions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(plugin_id)
            .map_or(0, |a| a.load(Ordering::Acquire))
    }

    // ---- Per-plugin `.floatsuite/data/<plugin-id>/` storage facades ----

    pub fn data_dir_display(&self, plugin_id: &str) -> std::result::Result<String, String> {
        self.storage
            .dir_display(plugin_id)
            .map_err(|e| e.to_string())
    }

    pub fn data_exists(&self, plugin_id: &str, rel: &str) -> std::result::Result<bool, String> {
        self.storage
            .exists(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn data_stat(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Option<PluginFileStat>, String> {
        self.storage.stat(plugin_id, rel).map_err(|e| e.to_string())
    }

    pub fn data_list(
        &self,
        plugin_id: &str,
        rel_dir: &str,
    ) -> std::result::Result<Vec<PluginDirEntry>, String> {
        self.storage
            .list(plugin_id, rel_dir)
            .map_err(|e| e.to_string())
    }

    pub fn data_mkdir(&self, plugin_id: &str, rel_dir: &str) -> std::result::Result<bool, String> {
        let created = self
            .storage
            .mkdir(plugin_id, rel_dir)
            .map_err(|e| e.to_string())?;
        if created {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(created)
    }

    pub fn data_read_text(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Option<String>, String> {
        self.storage
            .read_text(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn data_read_bytes(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        self.storage
            .read_bytes(plugin_id, rel)
            .map_err(|e| e.to_string())
    }

    pub fn data_write_text(
        &self,
        plugin_id: &str,
        rel: &str,
        text: &str,
    ) -> std::result::Result<(), String> {
        self.storage
            .write_text(plugin_id, rel, text)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn data_append_text(
        &self,
        plugin_id: &str,
        rel: &str,
        text: &str,
    ) -> std::result::Result<(), String> {
        self.storage
            .append_text(plugin_id, rel, text)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn data_write_bytes(
        &self,
        plugin_id: &str,
        rel: &str,
        bytes: &[u8],
    ) -> std::result::Result<(), String> {
        self.storage
            .write_bytes(plugin_id, rel, bytes)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(())
    }

    pub fn data_remove(&self, plugin_id: &str, rel: &str) -> std::result::Result<bool, String> {
        let removed = self
            .storage
            .remove(plugin_id, rel)
            .map_err(|e| e.to_string())?;
        if removed {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(removed)
    }

    pub fn data_clear(&self, plugin_id: &str) -> std::result::Result<bool, String> {
        self.ui_state_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(plugin_id);
        let cleared = self.storage.clear(plugin_id).map_err(|e| e.to_string())?;
        if cleared {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(cleared)
    }

    pub fn data_sqlite_exec(
        &self,
        plugin_id: &str,
        db_rel: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<PluginSqlExecResult, String> {
        let res = self
            .storage
            .sqlite_exec(plugin_id, db_rel, sql, params)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(res)
    }

    pub fn data_sqlite_query(
        &self,
        plugin_id: &str,
        db_rel: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<Vec<PluginSqlRow>, String> {
        self.storage
            .sqlite_query(plugin_id, db_rel, sql, params)
            .map_err(|e| e.to_string())
    }

    pub fn data_sqlite_query_table(
        &self,
        plugin_id: &str,
        db_rel: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<(Vec<String>, Vec<Vec<PluginSqlValue>>), String> {
        self.storage
            .sqlite_query_table(plugin_id, db_rel, sql, params)
            .map_err(|e| e.to_string())
    }

    pub fn data_sqlite_tables(
        &self,
        plugin_id: &str,
        db_rel: &str,
    ) -> std::result::Result<Vec<String>, String> {
        self.storage
            .sqlite_tables(plugin_id, db_rel)
            .map_err(|e| e.to_string())
    }

    /// Replaces the authoritative `plugin_id -> .plugin/ bundle root` map after a plugin reload.
    pub fn set_bundle_roots(&self, roots: HashMap<String, PathBuf>) {
        let mut guard = self.bundle_roots.write().unwrap_or_else(|e| e.into_inner());
        *guard = roots;
    }

    /// Sets (or clears) a single plugin's `.plugin/` bundle root (used during module inspect/check).
    pub fn set_bundle_root(&self, plugin_id: &str, root: Option<PathBuf>) {
        let mut guard = self.bundle_roots.write().unwrap_or_else(|e| e.into_inner());
        match root {
            Some(dir) => {
                guard.insert(plugin_id.to_owned(), dir);
            }
            None => {
                guard.remove(plugin_id);
            }
        }
    }

    /// Enables an ephemeral in-memory write overlay for `fs.bundle.write*` so sandbox checks
    /// never mutate real files on disk.
    pub fn enable_sandbox_bundle_overlay(&self) {
        let mut guard = self
            .sandbox_bundle_overlay
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(HashMap::new());
    }

    fn bundle_root_for(&self, plugin_id: &str) -> std::result::Result<PathBuf, String> {
        self.bundle_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "fs.bundle requires a .plugin/ directory bundle (plugin '{plugin_id}' is loaded as a single file)"
                )
            })
    }

    fn bundle_read_bytes(
        &self,
        plugin_id: &str,
        rel: &str,
    ) -> std::result::Result<Vec<u8>, String> {
        let root = self.bundle_root_for(plugin_id)?;
        let (full, clean_rel) = resolve_bundle_path(&root, rel, false, false)?;
        if let Some(overlay) = self
            .sandbox_bundle_overlay
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && let Some(bytes) = overlay.get(&(plugin_id.to_owned(), clean_rel.clone()))
        {
            return Ok(bytes.clone());
        }
        let meta = fs::metadata(&full)
            .map_err(|e| format!("fs.bundle: cannot read '{}': {e}", clean_rel.display()))?;
        if !meta.is_file() {
            return Err(format!("fs.bundle: '{}' is not a file", clean_rel.display()));
        }
        if meta.len() > MAX_PLUGIN_BUNDLE_FILE_BYTES as u64 {
            return Err(format!(
                "fs.bundle: '{}' exceeds {} MiB limit",
                clean_rel.display(),
                MAX_PLUGIN_BUNDLE_FILE_BYTES / (1024 * 1024)
            ));
        }
        fs::read(&full)
            .map_err(|e| format!("fs.bundle: failed to read '{}': {e}", clean_rel.display()))
    }

    fn bundle_exists(&self, plugin_id: &str, rel: &str) -> std::result::Result<bool, String> {
        let root = self.bundle_root_for(plugin_id)?;
        let (full, clean_rel) = resolve_bundle_path(&root, rel, false, false)?;
        if let Some(overlay) = self
            .sandbox_bundle_overlay
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && overlay.contains_key(&(plugin_id.to_owned(), clean_rel))
        {
            return Ok(true);
        }
        Ok(full.exists())
    }

    fn bundle_list(
        &self,
        plugin_id: &str,
        sub_dir: Option<&str>,
    ) -> std::result::Result<Vec<String>, String> {
        let root = self.bundle_root_for(plugin_id)?;
        let (target, clean_rel) =
            resolve_bundle_path(&root, sub_dir.unwrap_or(""), true, false)?;
        let mut out: Vec<String> = Vec::new();
        if target.is_dir() {
            let entries = fs::read_dir(&target).map_err(|e| {
                format!(
                    "fs.bundle.list: failed to read '{}': {e}",
                    clean_rel.display()
                )
            })?;
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let item_rel = if clean_rel.as_os_str().is_empty() {
                    name.clone()
                } else {
                    format!("{}/{}", clean_rel.to_string_lossy().replace('\\', "/"), name)
                };
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                out.push(if is_dir {
                    format!("{item_rel}/")
                } else {
                    item_rel
                });
            }
        }
        if let Some(overlay) = self
            .sandbox_bundle_overlay
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            for (pid, rel_path) in overlay.keys() {
                if pid != plugin_id {
                    continue;
                }
                if rel_path.parent().unwrap_or(Path::new("")) == clean_rel.as_path() {
                    let s = rel_path.to_string_lossy().replace('\\', "/");
                    if !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn bundle_write_bytes(
        &self,
        plugin_id: &str,
        rel: &str,
        bytes: &[u8],
    ) -> std::result::Result<usize, String> {
        if bytes.len() > MAX_PLUGIN_BUNDLE_FILE_BYTES {
            return Err(format!(
                "fs.bundle: write exceeds {} MiB limit",
                MAX_PLUGIN_BUNDLE_FILE_BYTES / (1024 * 1024)
            ));
        }
        let root = self.bundle_root_for(plugin_id)?;
        let (full, clean_rel) = resolve_bundle_path(&root, rel, false, true)?;
        {
            let mut overlay_guard = self
                .sandbox_bundle_overlay
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(overlay) = overlay_guard.as_mut() {
                overlay.insert((plugin_id.to_owned(), clean_rel), bytes.to_vec());
                return Ok(bytes.len());
            }
        }
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("fs.bundle: failed to create parent directory: {e}"))?;
        }
        fs::write(&full, bytes)
            .map_err(|e| format!("fs.bundle: failed to write '{}': {e}", clean_rel.display()))?;
        self.bump_revision_and_notify(plugin_id);
        Ok(bytes.len())
    }
}

fn is_bundle_entry_rel(rel: &Path) -> Option<&str> {
    if rel.components().count() != 1 {
        return None;
    }
    let name = rel.file_name().and_then(|s| s.to_str())?;
    PLUGIN_BUNDLE_ENTRY_FILES
        .iter()
        .find(|e| e.eq_ignore_ascii_case(name))
        .copied()
}

fn resolve_bundle_path(
    bundle_root: &Path,
    raw_rel: &str,
    allow_empty: bool,
    for_write: bool,
) -> std::result::Result<(PathBuf, PathBuf), String> {
    let trimmed = raw_rel.trim();
    if trimmed.contains('\0') {
        return Err("fs.bundle: path cannot contain NUL bytes".to_owned());
    }
    let rel_str = if trimmed.is_empty() || trimmed == "." {
        if allow_empty {
            ""
        } else {
            return Err("fs.bundle: path cannot be empty".to_owned());
        }
    } else {
        trimmed.trim_start_matches("./")
    };
    let mut clean_rel = PathBuf::new();
    for comp in Path::new(rel_str).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean_rel.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "fs.bundle: path '{raw_rel}' must stay inside the .plugin/ bundle directory"
                ));
            }
        }
    }
    if for_write {
        if clean_rel.as_os_str().is_empty() {
            return Err("fs.bundle: write path cannot be empty".to_owned());
        }
        if let Some(entry_name) = is_bundle_entry_rel(&clean_rel) {
            return Err(format!(
                "fs.bundle: overwriting plugin entry script '{entry_name}' is not permitted"
            ));
        }
    }
    let canon_root = fs::canonicalize(bundle_root)
        .map_err(|e| format!("fs.bundle: failed to resolve bundle root: {e}"))?;

    // Walk path components using `symlink_metadata` so dangling symlinks and intermediate
    // symlinks escaping `canon_root` (or pointing at `index.js`/`plugin.js`) are always caught.
    let mut cur = canon_root.clone();
    let mut iter = clean_rel.components();
    while let Some(comp) = iter.next() {
        let Component::Normal(seg) = comp else {
            continue;
        };
        let next = cur.join(seg);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::canonicalize(&next).map_err(|_| {
                    format!(
                        "fs.bundle: path '{raw_rel}' traverses a dangling symlink and is not permitted"
                    )
                })?;
                if !target.starts_with(&canon_root) {
                    return Err(format!(
                        "fs.bundle: path '{raw_rel}' escapes the .plugin/ bundle via symlink"
                    ));
                }
                cur = target;
            }
            Ok(_) => {
                cur = next;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                cur = next;
                for rem in iter {
                    if let Component::Normal(rem_seg) = rem {
                        cur.push(rem_seg);
                    }
                }
                break;
            }
            Err(e) => {
                return Err(format!("fs.bundle: failed to inspect '{raw_rel}': {e}"));
            }
        }
    }

    if !cur.starts_with(&canon_root) {
        return Err(format!(
            "fs.bundle: path '{raw_rel}' escapes the .plugin/ bundle via symlink"
        ));
    }
    let resolved_rel = cur
        .strip_prefix(&canon_root)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| clean_rel.clone());
    if for_write {
        if resolved_rel.as_os_str().is_empty() {
            return Err("fs.bundle: write path cannot target the bundle root".to_owned());
        }
        if let Some(entry_name) = is_bundle_entry_rel(&resolved_rel) {
            return Err(format!(
                "fs.bundle: overwriting plugin entry script '{entry_name}' is not permitted"
            ));
        }
    }
    Ok((cur, resolved_rel))
}

struct ActiveInvocationInner {
    plugin_id: String,
    hook_kind: HookKind,
    deadline: Option<Instant>,
    cancel: Arc<AtomicBool>,
}

/// Shared per-worker active invocation context updated before each hook or task run so native
/// APIs know the active plugin ID, hook kind (`render()` purity guard), remaining deadline, and
/// cooperative cancellation token.
#[derive(Clone)]
pub(crate) struct ActiveInvocationContext {
    inner: Arc<Mutex<ActiveInvocationInner>>,
}

/// Backward-compatible alias for `ActiveInvocationContext`.
pub(crate) type ActivePluginTag = ActiveInvocationContext;

impl Default for ActiveInvocationContext {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ActiveInvocationInner {
                plugin_id: String::new(),
                hook_kind: HookKind::Load,
                deadline: None,
                cancel: Arc::new(AtomicBool::new(false)),
            })),
        }
    }
}

impl ActiveInvocationContext {
    #[cfg(test)]
    pub(crate) fn set(&self, plugin_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.plugin_id.clear();
        guard.plugin_id.push_str(plugin_id);
    }

    pub(crate) fn begin(
        &self,
        plugin_id: &str,
        hook_kind: HookKind,
        timeout_ms: u64,
        cancel: Option<Arc<AtomicBool>>,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.plugin_id.clear();
        guard.plugin_id.push_str(plugin_id);
        guard.hook_kind = hook_kind;
        guard.deadline = Some(Instant::now() + Duration::from_millis(timeout_ms));
        guard.cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    }

    pub(crate) fn set_hook_phase(&self, hook_kind: HookKind, timeout_ms: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.hook_kind = hook_kind;
        guard.deadline = Some(Instant::now() + Duration::from_millis(timeout_ms));
    }

    pub(crate) fn end(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.deadline = None;
        guard.hook_kind = HookKind::Load;
        guard.cancel = Arc::new(AtomicBool::new(false));
    }

    pub(crate) fn get(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .plugin_id
            .clone()
    }

    pub(crate) fn hook_kind(&self) -> HookKind {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hook_kind
    }

    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(
            &self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel,
        )
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel
            .load(Ordering::Acquire)
    }

    pub(crate) fn ensure_not_render(&self, api: &str) -> std::result::Result<(), String> {
        match self.hook_kind() {
            HookKind::Render => Err(format!(
                "{api} cannot be called inside render(); use onEvent() or fs.task.spawn()"
            )),
            HookKind::Search => Err(format!(
                "{api} cannot be called inside onSearch(); onSearch() is read-only"
            )),
            HookKind::Load => Err(format!(
                "{api} cannot be called at module top-level during plugin load; call it inside a hook or onTask()"
            )),
            _ => Ok(()),
        }
    }

    /// Guard for local process execution (`floatsuite.exec` / `floatsuite.shell`): blocks
    /// `render()`, `onSearch()`, module top-level `Load`, and proxy hot-path
    /// `onRequest()`/`onResponse()` so spawning OS processes never stalls live traffic.
    pub(crate) fn ensure_exec_hook_allowed(&self, api: &str) -> std::result::Result<(), String> {
        self.ensure_not_render(api)?;
        match self.hook_kind() {
            HookKind::Request | HookKind::Response | HookKind::WsMessage => Err(format!(
                "{api} cannot be called inside onRequest()/onResponse()/onWsMessage() proxy hot-path; spawn a background task via floatsuite.task.spawn() instead"
            )),
            _ => Ok(()),
        }
    }

    /// Clamps `requested_ms` against the active hook's remaining deadline and checks cancellation.
    ///
    /// Returns `(effective_duration, clamped_by_hook_budget, hook_kind)` so callers can format
    /// actionable timeout diagnostics distinguishing hook-budget expiry (`200ms` in
    /// `onRequest`/`onResponse`, `30s` in `onAction`/`onEvent`) from network timeouts.
    pub(crate) fn remaining_timeout_detailed(
        &self,
        requested_ms: u64,
    ) -> std::result::Result<(Duration, bool, HookKind), String> {
        let (deadline, cancel, hook_kind) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.deadline, Arc::clone(&guard.cancel), guard.hook_kind)
        };
        if cancel.load(Ordering::Acquire) {
            return Err("operation cancelled".to_owned());
        }
        let requested = Duration::from_millis(requested_ms.max(1));
        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                let msg = match hook_kind {
                    HookKind::Request | HookKind::Response | HookKind::WsMessage => {
                        "hook deadline exceeded (200ms limit in onRequest/onResponse/onWsMessage; use floatsuite.task.spawn() for active network requests)"
                    }
                    HookKind::Action | HookKind::Event | HookKind::Lifecycle => {
                        "hook deadline exceeded (30s limit in onAction/onEvent/lifecycle; use floatsuite.task.spawn() for long-running operations)"
                    }
                    HookKind::Task => "task deadline exceeded",
                    HookKind::Render => "render() deadline exceeded (500ms limit)",
                    HookKind::Search => "onSearch() deadline exceeded (250ms limit)",
                    HookKind::Load => "plugin load deadline exceeded (1000ms limit)",
                };
                return Err(msg.to_owned());
            }
            let rem = dl.saturating_duration_since(now);
            let clamped = rem < requested;
            Ok((requested.min(rem), clamped, hook_kind))
        } else {
            Ok((requested, false, hook_kind))
        }
    }

    /// Clamps `requested_ms` against the active hook's remaining deadline and checks cancellation.
    pub(crate) fn remaining_timeout(&self, requested_ms: u64) -> std::result::Result<Duration, String> {
        self.remaining_timeout_detailed(requested_ms).map(|(d, _, _)| d)
    }
}

/// Converts a JS `string`, `Uint8Array`, or `ArrayBuffer` into owned Rust bytes.
pub(crate) fn value_to_bytes<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<Vec<u8>> {
    if let Some(s) = val.as_string() {
        return Ok(s.to_string()?.into_bytes());
    }
    if let Some(obj) = val.as_object() {
        if let Ok(ta) = TypedArray::<u8>::from_object(obj.clone()) {
            // SAFETY: No JS executes while we immediately copy the underlying bytes into a `Vec`.
            let bytes = unsafe { ta.as_bytes() }.map(|s| s.to_vec()).unwrap_or_default();
            return Ok(bytes);
        }
        if let Some(ab) = ArrayBuffer::from_object(obj.clone()) {
            // SAFETY: No JS executes while we immediately copy the underlying bytes into a `Vec`.
            let bytes = unsafe { ab.as_bytes() }.map(|s| s.to_vec()).unwrap_or_default();
            return Ok(bytes);
        }
    }
    Err(Exception::throw_type(
        ctx,
        "expected string, Uint8Array, or ArrayBuffer",
    ))
}

pub(crate) fn bytes_to_js<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
    Ok(TypedArray::<u8>::new_copy(ctx.clone(), bytes)?.into_value())
}

pub(crate) fn throw_err<'js>(ctx: &Ctx<'js>, msg: impl AsRef<str>) -> Error {
    Exception::throw_message(ctx, msg.as_ref())
}

/// Installs `globalThis.floatsuite` (and backwards-compatible alias `globalThis.fs`)
/// with all project-level plugin APIs (`state`, `records`, `db`, `bundle`, `http`, `net`,
/// `dns`, `task`, `exec`, `shell`, `file`, `env`, `history`, `notice`, `notify`, `clipboard`,
/// `repeater`, `terminal`, `crypto`, `encoding`, `compress`, `httpUtil`, `log`).
pub(crate) fn install_host_api<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    log_sink: LogSink,
    state_store: PluginStateStore,
) -> Result<()> {
    let api_obj = Object::new(ctx.clone())?;
    api_obj.set("crypto", build_crypto_obj(ctx)?)?;
    api_obj.set("encoding", build_encoding_obj(ctx)?)?;
    api_obj.set("compress", build_compress_obj(ctx)?)?;
    api_obj.set("log", build_log_obj(ctx, active_plugin.clone(), log_sink)?)?;
    api_obj.set(
        "data",
        build_data_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "home",
        build_home_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "cache",
        build_cache_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "bundle",
        build_bundle_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "history",
        build_history_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "clipboard",
        build_clipboard_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "dialog",
        build_dialog_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "diff",
        build_diff_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "repeater",
        build_repeater_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "terminal",
        build_terminal_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "task",
        build_task_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        api_obj.set(
            "notify",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      message: String,
                      tone_or_opts: Opt<Value<'js>>,
                      extra_opts: Opt<Value<'js>>|
                      -> Result<bool> {
                    inv.ensure_not_render("floatsuite.notify")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut parsed_tone = PluginUiTone::Accent;
                    let mut opts_val: Option<Value<'js>> = None;

                    if let Some(second) = tone_or_opts.0
                        && !second.is_undefined()
                        && !second.is_null()
                    {
                        if let Some(s) = second.as_string() {
                            parsed_tone = parse_notice_tone_str(&s.to_string()?);
                        } else if second.is_object() {
                            opts_val = Some(second);
                        }
                    }
                    if let Some(third) = extra_opts.0
                        && !third.is_undefined()
                        && !third.is_null()
                    {
                        opts_val = Some(third);
                    }

                    if let Some(ov) = opts_val {
                        let mut spec = if let Some(obj) = ov.as_object() {
                            let is_direct_target = obj
                                .get::<_, Option<String>>("type")
                                .ok()
                                .flatten()
                                .is_some()
                                && obj
                                    .get::<_, Option<String>>("message")
                                    .ok()
                                    .flatten()
                                    .is_none()
                                && obj
                                    .get::<_, Option<String>>("title")
                                    .ok()
                                    .flatten()
                                    .is_none();
                            if is_direct_target {
                                let on_click = parse_js_notice_target(&ctx, ov)?;
                                PluginNoticeSpec {
                                    key: None,
                                    title: None,
                                    message: message.clone(),
                                    tone: parsed_tone,
                                    sticky: false,
                                    duration_ms: None,
                                    progress: None,
                                    badge: None,
                                    count_unread: true,
                                    actions: Vec::new(),
                                    on_click,
                                }
                            } else {
                                let title = obj
                                    .get::<_, Option<String>>("title")
                                    .ok()
                                    .flatten()
                                    .map(|s| s.trim().to_owned())
                                    .filter(|s| !s.is_empty());
                                let key = obj
                                    .get::<_, Option<String>>("key")
                                    .ok()
                                    .flatten()
                                    .map(|s| s.trim().to_owned())
                                    .filter(|s| !s.is_empty());
                                let tone = obj
                                    .get::<_, Option<String>>("tone")
                                    .ok()
                                    .flatten()
                                    .as_deref()
                                    .map(parse_notice_tone_str)
                                    .unwrap_or(parsed_tone);
                                let sticky = obj
                                    .get::<_, Option<bool>>("sticky")
                                    .ok()
                                    .flatten()
                                    .unwrap_or(false);
                                let duration_ms = obj
                                    .get::<_, Option<f64>>("durationMs")
                                    .ok()
                                    .flatten()
                                    .filter(|v| v.is_finite() && *v > 0.0)
                                    .map(|v| (v as u64).clamp(1_500, 30_000));
                                let badge = obj
                                    .get::<_, Option<String>>("badge")
                                    .ok()
                                    .flatten()
                                    .map(|s| s.trim().to_owned())
                                    .filter(|s| !s.is_empty());
                                let count_unread = obj
                                    .get::<_, Option<bool>>("countUnread")
                                    .ok()
                                    .flatten()
                                    .unwrap_or(true);
                                let actions = match obj.get::<_, Value>("actions") {
                                    Ok(av) if !av.is_undefined() && !av.is_null() => {
                                        parse_notice_actions(&ctx, av)?
                                    }
                                    _ => Vec::new(),
                                };
                                let on_click = parse_js_notice_target_from_obj(&ctx, obj)?;
                                PluginNoticeSpec {
                                    key,
                                    title,
                                    message: message.clone(),
                                    tone,
                                    sticky,
                                    duration_ms,
                                    progress: None,
                                    badge,
                                    count_unread,
                                    actions,
                                    on_click,
                                }
                            }
                        } else {
                            let on_click = parse_js_notice_target(&ctx, ov)?;
                            PluginNoticeSpec {
                                key: None,
                                title: None,
                                message: message.clone(),
                                tone: parsed_tone,
                                sticky: false,
                                duration_ms: None,
                                progress: None,
                                badge: None,
                                count_unread: true,
                                actions: Vec::new(),
                                on_click,
                            }
                        };
                        if spec.key.is_none() {
                            let seq = AUTO_NOTICE_KEY_SEQ.fetch_add(1, Ordering::Relaxed);
                            spec.key = Some(format!("n-{seq}"));
                        }
                        st.emit_host_event(PluginHostEvent::NoticePush {
                            plugin_id: inv.get(),
                            spec,
                        });
                    } else {
                        st.emit_host_event(PluginHostEvent::Notify {
                            plugin_id: inv.get(),
                            message,
                            tone: parsed_tone,
                        });
                    }
                    Ok(true)
                },
            )?,
        )?;
    }
    api_obj.set(
        "notice",
        build_notice_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    api_obj.set(
        "badge",
        build_badge_obj(ctx, active_plugin.clone(), state_store.clone())?,
    )?;
    {
        let ui_obj = Object::new(ctx.clone())?;
        let inv = active_plugin.clone();
        let st = state_store.clone();
        ui_obj.set(
            "refresh",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool> {
                inv.ensure_not_render("floatsuite.ui.refresh")
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = inv.get();
                if !pid.is_empty() {
                    st.notify_plugin_changed(&pid);
                }
                Ok(true)
            })?,
        )?;
        api_obj.set("ui", ui_obj)?;
    }
    crate::net_api::install_net_api(ctx, &api_obj, active_plugin.clone(), state_store.clone())?;
    crate::ws_sse_api::install_ws_sse_api(ctx, &api_obj, active_plugin.clone(), state_store.clone())?;
    crate::sys_api::install_sys_api(ctx, &api_obj, active_plugin.clone(), state_store.clone())?;
    crate::archive_api::install_archive_api(ctx, &api_obj, active_plugin.clone(), state_store.clone())?;
    crate::ai_api::install_ai_api(ctx, &api_obj, active_plugin.clone(), state_store.clone())?;
    crate::browser_api::install_browser_api(ctx, &api_obj, active_plugin.clone(), state_store)?;
    crate::util_api::install_util_api(ctx, &api_obj, active_plugin)?;
    if let Ok(crypto_obj) = api_obj.get::<_, Object>("crypto") {
        crate::crypto_ext::install_crypto_ext(ctx, &crypto_obj)?;
    }
    ctx.globals().set("floatsuite", api_obj.clone())?;
    // Temporary compatibility alias for existing `.plugin` bundles written against `fs.*`.
    ctx.globals().set("fs", api_obj)?;
    crate::sdk_v2_js::install_sdk_v2_js(ctx)?;
    // Freeze `globalThis.floatsuite`/`fs` bindings and all nested host API namespaces to block
    // cross-plugin API/prototype tampering on shared QuickJS worker contexts.
    ctx.eval::<(), _>(
        r#"(function () {
          const seen = new Set();
          function deepFreeze(obj) {
            if (!obj || (typeof obj !== "object" && typeof obj !== "function") || seen.has(obj)) {
              return;
            }
            seen.add(obj);
            Object.freeze(obj);
            for (const key of Reflect.ownKeys(obj)) {
              const desc = Object.getOwnPropertyDescriptor(obj, key);
              if (desc && "value" in desc) {
                deepFreeze(desc.value);
              }
            }
          }
          const api = globalThis.floatsuite;
          if (api) {
            deepFreeze(api);
            Object.defineProperty(globalThis, "floatsuite", {
              value: api,
              writable: false,
              configurable: false,
              enumerable: true,
            });
            Object.defineProperty(globalThis, "fs", {
              value: api,
              writable: false,
              configurable: false,
              enumerable: true,
            });
          }
          for (const key of [
            "__floatsuite_http_resp_proto",
            "__floatsuite_hook_req_proto",
            "__floatsuite_hook_res_proto",
            "__floatsuite_hook_ctx_proto",
          ]) {
            if (globalThis[key]) {
              deepFreeze(globalThis[key]);
            }
          }
        })();"#,
    )?;
    Ok(())
}

static AUTO_NOTICE_KEY_SEQ: AtomicU64 = AtomicU64::new(1);

fn parse_notice_tone_str(raw: &str) -> PluginUiTone {
    match raw.trim().to_ascii_lowercase().as_str() {
        "success" | "ok" => PluginUiTone::Success,
        "warning" | "warn" => PluginUiTone::Warning,
        "danger" | "error" => PluginUiTone::Danger,
        "accent" | "info" => PluginUiTone::Accent,
        _ => PluginUiTone::Default,
    }
}

fn parse_notice_button_variant(raw: &str) -> PluginUiButtonVariant {
    match raw.trim().to_ascii_lowercase().as_str() {
        "primary" => PluginUiButtonVariant::Primary,
        "danger" | "destructive" => PluginUiButtonVariant::Danger,
        "ghost" => PluginUiButtonVariant::Ghost,
        _ => PluginUiButtonVariant::Outline,
    }
}

fn parse_json_payload<'js>(ctx: &Ctx<'js>, obj: &Object<'js>, key: &str) -> Result<serde_json::Value> {
    if let Ok(pv) = obj.get::<_, Value>(key)
        && !pv.is_undefined()
        && !pv.is_null()
        && let Some(json_str) = ctx.json_stringify(pv)?
        && let Ok(text) = json_str.to_string()
    {
        Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
    } else {
        Ok(serde_json::Value::Null)
    }
}

fn parse_js_notice_target<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
) -> Result<Option<PluginNoticeTarget>> {
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    if let Some(b) = val.as_bool() {
        return Ok(if b {
            Some(PluginNoticeTarget::Plugin {
                plugin_id: None,
                event: None,
                payload: serde_json::Value::Null,
            })
        } else {
            Some(PluginNoticeTarget::None)
        });
    }
    if let Some(s) = val.as_string() {
        let raw = s.to_string()?;
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(sec) = lower.strip_prefix("settings:") {
            let section = sec.trim().to_owned();
            return Ok(Some(PluginNoticeTarget::Settings {
                section: (!section.is_empty()).then_some(section),
            }));
        }
        return Ok(match lower.as_str() {
            "none" | "off" | "false" => Some(PluginNoticeTarget::None),
            "plugin" | "self" | "page" => Some(PluginNoticeTarget::Plugin {
                plugin_id: None,
                event: None,
                payload: serde_json::Value::Null,
            }),
            "history" => Some(PluginNoticeTarget::History {
                id: None,
                search: None,
                method: None,
                status_class: None,
            }),
            "proxy" => Some(PluginNoticeTarget::Proxy),
            "plugins" => Some(PluginNoticeTarget::Plugins { plugin_id: None }),
            "site" => Some(PluginNoticeTarget::Site { path: None }),
            "database" | "db" => Some(PluginNoticeTarget::Database {
                path: None,
                table: None,
            }),
            "settings" => Some(PluginNoticeTarget::Settings { section: None }),
            _ => None,
        });
    }
    let Some(obj) = val.into_object() else {
        return Ok(None);
    };
    let explicit_kind = obj
        .get::<_, Option<String>>("type")
        .ok()
        .flatten()
        .or_else(|| obj.get::<_, Option<String>>("kind").ok().flatten())
        .or_else(|| obj.get::<_, Option<String>>("page").ok().flatten())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let str_field = |names: &[&str]| -> Option<String> {
        for &k in names {
            if let Ok(Some(v)) = obj.get::<_, Option<String>>(k) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_owned());
                }
            }
        }
        None
    };
    let i64_field = |names: &[&str]| -> Option<i64> {
        for &k in names {
            if let Ok(Some(v)) = obj.get::<_, Option<f64>>(k)
                && v.is_finite()
                && v >= 1.0
            {
                return Some(v as i64);
            }
        }
        None
    };

    let inferred_kind = explicit_kind.or_else(|| {
        if i64_field(&["historyId", "flowId"]).is_some() {
            Some("history".to_owned())
        } else if str_field(&["pluginId"]).is_some()
            || str_field(&["event", "eventId"]).is_some()
        {
            Some("plugin".to_owned())
        } else if str_field(&["actionId"]).is_some() {
            Some("event".to_owned())
        } else if str_field(&["path", "relativePath"]).is_some() {
            Some("file".to_owned())
        } else if str_field(&["table"]).is_some() {
            Some("database".to_owned())
        } else if str_field(&["section"]).is_some() {
            Some("settings".to_owned())
        } else {
            None
        }
    });

    let Some(kind) = inferred_kind else {
        return Ok(None);
    };

    let payload = parse_json_payload(ctx, &obj, "payload")?;

    let target = match kind.as_str() {
        "none" | "off" => PluginNoticeTarget::None,
        "plugin" | "self" | "page" => PluginNoticeTarget::Plugin {
            plugin_id: str_field(&["pluginId", "plugin"]),
            event: str_field(&["event", "eventId"]),
            payload,
        },
        "history" => PluginNoticeTarget::History {
            id: i64_field(&["id", "flowId", "historyId"]),
            search: str_field(&["search", "query"]),
            method: str_field(&["method"]),
            status_class: str_field(&["statusClass", "status"]),
        },
        "proxy" => PluginNoticeTarget::Proxy,
        "plugins" => PluginNoticeTarget::Plugins {
            plugin_id: str_field(&["pluginId", "id"]),
        },
        "site" => PluginNoticeTarget::Site {
            path: str_field(&["path", "relativePath"]),
        },
        "file" => {
            let Some(path) = str_field(&["path", "relativePath"]) else {
                return Ok(None);
            };
            PluginNoticeTarget::File { path }
        }
        "database" | "db" => PluginNoticeTarget::Database {
            path: str_field(&["path", "relativePath"]),
            table: str_field(&["table"]),
        },
        "settings" => PluginNoticeTarget::Settings {
            section: str_field(&["section"]),
        },
        "event" => {
            let Some(action_id) = str_field(&["actionId", "id", "event"]) else {
                return Ok(None);
            };
            let open_page = obj
                .get::<_, Option<bool>>("openPage")
                .ok()
                .flatten()
                .unwrap_or(false);
            PluginNoticeTarget::Event {
                action_id,
                payload,
                open_page,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(target))
}

fn parse_js_notice_target_from_obj<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
) -> Result<Option<PluginNoticeTarget>> {
    for key in ["onClick", "target", "navigate"] {
        if let Ok(v) = obj.get::<_, Value>(key)
            && !v.is_undefined()
            && !v.is_null()
        {
            return parse_js_notice_target(ctx, v);
        }
    }
    Ok(None)
}

fn parse_notice_actions<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<Vec<PluginNoticeAction>> {
    let Some(arr) = val.into_array() else {
        return Ok(Vec::new());
    };
    let mut actions = Vec::new();
    for item in arr.iter::<Value<'js>>() {
        if actions.len() >= 3 {
            break;
        }
        let Ok(v) = item else { continue };
        let Some(obj) = v.into_object() else { continue };
        let label = obj
            .get::<_, Option<String>>("label")
            .ok()
            .flatten()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let target = parse_js_notice_target_from_obj(ctx, &obj)?;
        let raw_id = obj
            .get::<_, Option<String>>("id")
            .ok()
            .flatten()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if label.is_empty() || (raw_id.is_empty() && target.is_none()) {
            continue;
        }
        let id = if raw_id.is_empty() {
            format!("act-{}", actions.len())
        } else {
            raw_id
        };
        let variant = obj
            .get::<_, Option<String>>("variant")
            .ok()
            .flatten()
            .as_deref()
            .map(parse_notice_button_variant)
            .unwrap_or(PluginUiButtonVariant::Outline);
        let dismiss = obj
            .get::<_, Option<bool>>("dismiss")
            .ok()
            .flatten()
            .unwrap_or(true);
        let remove = obj
            .get::<_, Option<bool>>("remove")
            .ok()
            .flatten()
            .unwrap_or(false);
        let payload = parse_json_payload(ctx, &obj, "payload")?;
        actions.push(PluginNoticeAction {
            id,
            label,
            variant,
            payload,
            dismiss,
            remove,
            target,
        });
    }
    Ok(actions)
}

pub(crate) fn parse_js_notice_spec<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
) -> Result<Option<PluginNoticeSpec>> {
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    if let Some(s) = val.as_string() {
        let message = s.to_string()?.trim().to_owned();
        if message.is_empty() {
            return Ok(None);
        }
        return Ok(Some(PluginNoticeSpec {
            key: None,
            title: None,
            message,
            tone: PluginUiTone::Accent,
            sticky: false,
            duration_ms: None,
            progress: None,
            badge: None,
            count_unread: true,
            actions: Vec::new(),
            on_click: None,
        }));
    }
    let Some(obj) = val.into_object() else {
        return Ok(None);
    };
    let key = obj
        .get::<_, Option<String>>("key")
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let title = obj
        .get::<_, Option<String>>("title")
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let message = obj
        .get::<_, Option<String>>("message")
        .ok()
        .flatten()
        .or_else(|| obj.get::<_, Option<String>>("body").ok().flatten())
        .unwrap_or_default()
        .trim()
        .to_owned();
    if message.is_empty() && title.is_none() {
        return Ok(None);
    }
    let tone = obj
        .get::<_, Option<String>>("tone")
        .ok()
        .flatten()
        .as_deref()
        .map(parse_notice_tone_str)
        .unwrap_or(PluginUiTone::Accent);
    let sticky = obj
        .get::<_, Option<bool>>("sticky")
        .ok()
        .flatten()
        .unwrap_or(false);
    let duration_ms = obj
        .get::<_, Option<f64>>("durationMs")
        .ok()
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v as u64).clamp(1_500, 30_000));
    let progress = obj
        .get::<_, Option<f64>>("progress")
        .ok()
        .flatten()
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0));
    let badge = obj
        .get::<_, Option<String>>("badge")
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let count_unread = obj
        .get::<_, Option<bool>>("countUnread")
        .ok()
        .flatten()
        .unwrap_or(true);
    let actions = match obj.get::<_, Value>("actions") {
        Ok(av) if !av.is_undefined() && !av.is_null() => parse_notice_actions(ctx, av)?,
        _ => Vec::new(),
    };
    let on_click = parse_js_notice_target_from_obj(ctx, &obj)?;
    Ok(Some(PluginNoticeSpec {
        key,
        title,
        message,
        tone,
        sticky,
        duration_ms,
        progress,
        badge,
        count_unread,
        actions,
        on_click,
    }))
}

fn parse_js_notice_patch<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<PluginNoticePatch> {
    let Some(obj) = val.into_object() else {
        return Ok(PluginNoticePatch::default());
    };
    let title = obj
        .get::<_, Option<String>>("title")
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let message = obj
        .get::<_, Option<String>>("message")
        .ok()
        .flatten()
        .or_else(|| obj.get::<_, Option<String>>("body").ok().flatten())
        .map(|s| s.trim().to_owned());
    let tone = obj
        .get::<_, Option<String>>("tone")
        .ok()
        .flatten()
        .as_deref()
        .map(parse_notice_tone_str);
    let sticky = obj.get::<_, Option<bool>>("sticky").ok().flatten();
    let duration_ms = obj
        .get::<_, Option<f64>>("durationMs")
        .ok()
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v as u64).clamp(1_500, 30_000));
    let mut clear_progress = obj
        .get::<_, Option<bool>>("clearProgress")
        .ok()
        .flatten()
        .unwrap_or(false);
    let progress = match obj.get::<_, Value>("progress") {
        Ok(v) if v.is_null() => {
            clear_progress = true;
            None
        }
        Ok(v) => v
            .as_number()
            .filter(|n| n.is_finite())
            .map(|n| n.clamp(0.0, 1.0)),
        Err(_) => None,
    };
    let mut clear_badge = obj
        .get::<_, Option<bool>>("clearBadge")
        .ok()
        .flatten()
        .unwrap_or(false);
    let badge = match obj.get::<_, Value>("badge") {
        Ok(v) if v.is_null() => {
            clear_badge = true;
            None
        }
        Ok(v) => v
            .as_string()
            .and_then(|s| s.to_string().ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| {
                if s.is_empty() {
                    clear_badge = true;
                    false
                } else {
                    true
                }
            }),
        Err(_) => None,
    };
    let actions = match obj.get::<_, Value>("actions") {
        Ok(av) if !av.is_undefined() => {
            if av.is_null() {
                Some(Vec::new())
            } else {
                Some(parse_notice_actions(ctx, av)?)
            }
        }
        _ => None,
    };
    let mut clear_on_click = obj
        .get::<_, Option<bool>>("clearOnClick")
        .ok()
        .flatten()
        .unwrap_or(false);
    let mut on_click = None;
    for key in ["onClick", "target", "navigate"] {
        if let Ok(v) = obj.get::<_, Value>(key)
            && !v.is_undefined()
        {
            if v.is_null() {
                clear_on_click = true;
            } else {
                on_click = parse_js_notice_target(ctx, v)?;
            }
            break;
        }
    }
    let reopen_popup = obj
        .get::<_, Option<bool>>("reopenPopup")
        .ok()
        .flatten()
        .unwrap_or(false);
    Ok(PluginNoticePatch {
        title,
        message,
        tone,
        sticky,
        duration_ms,
        progress,
        clear_progress,
        badge,
        clear_badge,
        actions,
        on_click,
        clear_on_click,
        reopen_popup,
    })
}

fn build_notice_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActiveInvocationContext,
    state_store: PluginStateStore,
) -> Result<Object<'js>> {
    let notice = Object::new(ctx.clone())?;

    {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        notice.set(
            "push",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, spec_val: Value<'js>| -> Result<String> {
                    inv.ensure_not_render("fs.notice.push")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let Some(mut spec) = parse_js_notice_spec(&ctx, spec_val)? else {
                        return Err(throw_err(
                            &ctx,
                            "fs.notice.push requires a non-empty message or { title, message }",
                        ));
                    };
                    let resolved_key = spec.key.clone().unwrap_or_else(|| {
                        let seq = AUTO_NOTICE_KEY_SEQ.fetch_add(1, Ordering::Relaxed);
                        format!("n-{seq}")
                    });
                    spec.key = Some(resolved_key.clone());
                    st.emit_host_event(PluginHostEvent::NoticePush {
                        plugin_id: inv.get(),
                        spec,
                    });
                    Ok(resolved_key)
                },
            )?,
        )?;
    }

    {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        notice.set(
            "update",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, key: String, patch_val: Value<'js>| -> Result<bool> {
                    inv.ensure_not_render("fs.notice.update")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let key = key.trim().to_owned();
                    if key.is_empty() {
                        return Ok(false);
                    }
                    let patch = parse_js_notice_patch(&ctx, patch_val)?;
                    st.emit_host_event(PluginHostEvent::NoticeUpdate {
                        plugin_id: inv.get(),
                        key,
                        patch,
                    });
                    Ok(true)
                },
            )?,
        )?;
    }

    {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        notice.set(
            "dismiss",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, key: String| -> Result<bool> {
                    inv.ensure_not_render("fs.notice.dismiss")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let key = key.trim().to_owned();
                    if key.is_empty() {
                        return Ok(false);
                    }
                    st.emit_host_event(PluginHostEvent::NoticeDismiss {
                        plugin_id: inv.get(),
                        key,
                    });
                    Ok(true)
                },
            )?,
        )?;
    }

    {
        let inv = active_plugin;
        let st = state_store;
        notice.set(
            "clear",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool> {
                inv.ensure_not_render("fs.notice.clear")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.emit_host_event(PluginHostEvent::NoticeClear {
                    plugin_id: inv.get(),
                });
                Ok(true)
            })?,
        )?;
    }

    Ok(notice)
}

fn format_badge_number(n: f64) -> Option<String> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let rounded = n.round() as u64;
    if rounded == 0 {
        return None;
    }
    if rounded > 999 {
        Some("999+".to_owned())
    } else {
        Some(rounded.to_string())
    }
}

fn trim_badge_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(12).collect();
    Some(truncated)
}

fn parse_badge_spec<'js>(
    val: Value<'js>,
    tone_opt: Opt<String>,
) -> Result<Option<PluginBadgeSpec>> {
    let fallback_tone = tone_opt
        .0
        .as_deref()
        .map(parse_notice_tone_str)
        .unwrap_or(PluginUiTone::Accent);
    if val.is_null() || val.is_undefined() {
        return Ok(None);
    }
    if let Some(n) = val.as_number() {
        return Ok(format_badge_number(n).map(|text| PluginBadgeSpec {
            text,
            tone: fallback_tone,
        }));
    }
    if let Some(s) = val.as_string() {
        let raw = s.to_string()?;
        return Ok(trim_badge_text(&raw).map(|text| PluginBadgeSpec {
            text,
            tone: fallback_tone,
        }));
    }
    if let Some(obj) = val.as_object() {
        let tone = obj
            .get::<_, Value>("tone")
            .ok()
            .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
            .map(|s| parse_notice_tone_str(&s))
            .unwrap_or(fallback_tone);
        if let Ok(t) = obj.get::<_, Value>("text")
            && let Some(s) = t.as_string()
        {
            let raw = s.to_string()?;
            return Ok(trim_badge_text(&raw).map(|text| PluginBadgeSpec { text, tone }));
        }
        if let Ok(c) = obj.get::<_, Value>("count")
            && let Some(n) = c.as_number()
        {
            return Ok(format_badge_number(n).map(|text| PluginBadgeSpec { text, tone }));
        }
        return Ok(None);
    }
    Ok(None)
}

fn build_badge_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActiveInvocationContext,
    state_store: PluginStateStore,
) -> Result<Object<'js>> {
    let badge = Object::new(ctx.clone())?;

    {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        badge.set(
            "set",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, value: Value<'js>, tone: Opt<String>| -> Result<bool> {
                    inv.ensure_not_render("floatsuite.badge.set")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let spec = parse_badge_spec(value, tone)?;
                    st.emit_host_event(PluginHostEvent::SetBadge {
                        plugin_id: inv.get(),
                        badge: spec,
                    });
                    Ok(true)
                },
            )?,
        )?;
    }

    {
        let inv = active_plugin;
        let st = state_store;
        badge.set(
            "clear",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool> {
                inv.ensure_not_render("floatsuite.badge.clear")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.emit_host_event(PluginHostEvent::SetBadge {
                    plugin_id: inv.get(),
                    badge: None,
                });
                Ok(true)
            })?,
        )?;
    }

    Ok(badge)
}

fn build_history_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let history = Object::new(ctx.clone())?;

    let parse_filter = |val: Opt<Value<'js>>| -> Result<(HistoryFilter, usize, usize)> {
        let mut filter = HistoryFilter::default();
        let mut limit = 100usize;
        let mut offset = 0usize;
        if let Some(v) = val.0
            && let Some(obj) = v.as_object()
        {
            if let Ok(s) = obj.get::<_, Value>("search")
                && let Some(st) = s.as_string()
            {
                filter.search = st.to_string()?;
            }
            if let Ok(v) = obj.get::<_, Value>("searchPayload")
                && let Some(b) = v.as_bool()
            {
                filter.search_payload = b;
            }
            if let Ok(v) = obj.get::<_, Value>("method")
                && let Some(st) = v.as_string()
            {
                let m = st.to_string()?;
                if !m.trim().is_empty() {
                    filter.method = Some(m);
                }
            }
            if let Ok(v) = obj.get::<_, Value>("statusClass") {
                if let Some(n) = v.as_int()
                    && n > 0
                {
                    let cls = if n >= 100 { n / 100 } else { n };
                    if (1..=5).contains(&cls) {
                        filter.status_class = Some(cls as u16);
                    }
                } else if let Some(st) = v.as_string() {
                    let s = st.to_string()?;
                    let trimmed = s.trim().to_ascii_lowercase();
                    let digit = trimmed
                        .strip_suffix("xx")
                        .unwrap_or(&trimmed)
                        .parse::<u16>()
                        .ok()
                        .map(|n| if n >= 100 { n / 100 } else { n });
                    if let Some(cls) = digit
                        && (1..=5).contains(&cls)
                    {
                        filter.status_class = Some(cls);
                    }
                }
            }
            if let Ok(v) = obj.get::<_, Value>("hideStatic")
                && let Some(b) = v.as_bool()
            {
                filter.hide_static = b;
            }
            if let Ok(v) = obj.get::<_, Value>("host")
                && let Some(st) = v.as_string()
            {
                let h = st.to_string()?;
                if !h.trim().is_empty() {
                    filter.host = Some(h.trim().to_ascii_lowercase());
                }
            }
            if let Ok(v) = obj.get::<_, Value>("limit")
                && let Some(n) = v.as_int()
                && n > 0
            {
                limit = (n as usize).min(2_000);
            }
            if let Ok(v) = obj.get::<_, Value>("offset")
                && let Some(n) = v.as_int()
                && n >= 0
            {
                offset = n as usize;
            }
        }
        Ok((filter, limit, offset))
    };

    // fs.history.query(filter?)
    {
        let state = state.clone();
        history.set(
            "query",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, filter_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    let Some(store) = state.history_store() else {
                        return Ok(Array::new(ctx)?.into_value());
                    };
                    let (filter, limit, offset) = parse_filter(filter_val)?;
                    let rows = store
                        .query_summaries_page(&filter, limit, offset, None)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.query failed: {e}")))?;
                    let arr = Array::new(ctx.clone())?;
                    for (idx, row) in rows.into_iter().enumerate() {
                        arr.set(idx, history_summary_to_js(&ctx, &row)?)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    // fs.history.count(filter?)
    {
        let state = state.clone();
        history.set(
            "count",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, filter_val: Opt<Value<'js>>| -> Result<f64> {
                    let Some(store) = state.history_store() else {
                        return Ok(0.0);
                    };
                    let (filter, _, _) = parse_filter(filter_val)?;
                    let n = if filter == HistoryFilter::default() {
                        store
                            .count()
                            .map_err(|e| throw_err(&ctx, format!("fs.history.count failed: {e}")))?
                    } else {
                        store
                            .count_filtered(&filter, None)
                            .map_err(|e| throw_err(&ctx, format!("fs.history.count failed: {e}")))?
                    };
                    Ok(n as f64)
                },
            )?,
        )?;
    }

    // fs.history.get(id)
    {
        let state = state.clone();
        history.set(
            "get",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: f64| -> Result<Value<'js>> {
                if !id.is_finite() || id <= 0.0 {
                    return Ok(Value::new_null(ctx));
                }
                let Some(store) = state.history_store() else {
                    return Ok(Value::new_null(ctx));
                };
                let Some(detail) = store
                    .get_detail(id as i64)
                    .map_err(|e| throw_err(&ctx, format!("fs.history.get failed: {e}")))?
                else {
                    return Ok(Value::new_null(ctx));
                };
                let obj = history_summary_to_js(&ctx, &detail.summary)?
                    .into_object()
                    .expect("summary object");

                let req_obj = Object::new(ctx.clone())?;
                let (req_head, req_body) = split_head_and_body(&detail.request_raw)
                    .unwrap_or((&detail.request_raw, &[]));
                let (req_headers, req_headers_list) =
                    raw_head_headers_and_list_to_js(&ctx, req_head)?;
                req_obj.set("method", detail.summary.method.as_str())?;
                req_obj.set("path", detail.summary.path.as_str())?;
                req_obj.set("query", detail.summary.query.as_str())?;
                req_obj.set("headers", req_headers)?;
                req_obj.set("headersList", req_headers_list)?;
                req_obj.set("body", String::from_utf8_lossy(req_body).as_ref())?;
                req_obj.set("bodyBytes", bytes_to_js(&ctx, req_body)?)?;
                req_obj.set("rawBytes", bytes_to_js(&ctx, &detail.request_raw)?)?;
                obj.set("request", req_obj)?;

                let resp_obj = Object::new(ctx.clone())?;
                let (resp_head, resp_body) = split_head_and_body(&detail.response_raw)
                    .unwrap_or((&detail.response_raw, &[]));
                let decoded_resp_body = decompress_body_prefix(
                    resp_body,
                    detail.response_content_encoding.as_deref(),
                    MAX_GZIP_DECOMPRESS_BYTES,
                )
                .unwrap_or_else(|| resp_body.to_vec());
                let (resp_headers, resp_headers_list) =
                    raw_head_headers_and_list_to_js(&ctx, resp_head)?;
                resp_obj.set("status", i32::from(detail.summary.status_code))?;
                resp_obj.set("headers", resp_headers)?;
                resp_obj.set("headersList", resp_headers_list)?;
                resp_obj.set("body", String::from_utf8_lossy(&decoded_resp_body).as_ref())?;
                resp_obj.set("bodyBytes", bytes_to_js(&ctx, &decoded_resp_body)?)?;
                resp_obj.set("rawBytes", bytes_to_js(&ctx, &detail.response_raw)?)?;
                obj.set("response", resp_obj)?;
                Ok(obj.into_value())
            })?,
        )?;
    }

    // fs.history.addTag(id, tag)
    {
        let inv = inv.clone();
        let state = state.clone();
        history.set(
            "addTag",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, id: f64, tag: String| -> Result<bool> {
                    inv.ensure_not_render("fs.history.addTag")
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        return Ok(true);
                    }
                    let Some(store) = state.history_store() else {
                        return Err(throw_err(&ctx, "fs.history requires an open workspace"));
                    };
                    let ok = store
                        .add_tag(id as i64, &tag)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.addTag failed: {e}")))?;
                    if ok {
                        state.emit_host_event(PluginHostEvent::HistoryChanged);
                    }
                    Ok(ok)
                },
            )?,
        )?;
    }

    // fs.history.setTags(id, tags[])
    {
        let inv = inv.clone();
        let state = state.clone();
        history.set(
            "setTags",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, id: f64, tags_val: Value<'js>| -> Result<bool> {
                    inv.ensure_not_render("fs.history.setTags")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut tags = Vec::new();
                    if let Some(arr) = tags_val.as_array() {
                        for i in 0..arr.len() {
                            let el: Value = arr.get(i)?;
                            if let Some(s) = el.as_string() {
                                tags.push(s.to_string()?);
                            }
                        }
                    }
                    if state.is_dry_run() {
                        return Ok(true);
                    }
                    let Some(store) = state.history_store() else {
                        return Err(throw_err(&ctx, "fs.history requires an open workspace"));
                    };
                    let ok = store
                        .update_tags(id as i64, &tags)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.setTags failed: {e}")))?;
                    if ok {
                        state.emit_host_event(PluginHostEvent::HistoryChanged);
                    }
                    Ok(ok)
                },
            )?,
        )?;
    }

    // fs.history.setNote(id, note)
    {
        let inv = inv.clone();
        let state = state.clone();
        history.set(
            "setNote",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, id: f64, note: String| -> Result<bool> {
                    inv.ensure_not_render("fs.history.setNote")
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        return Ok(true);
                    }
                    let Some(store) = state.history_store() else {
                        return Err(throw_err(&ctx, "fs.history requires an open workspace"));
                    };
                    let ok = store
                        .update_note(id as i64, &note)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.setNote failed: {e}")))?;
                    if ok {
                        state.emit_host_event(PluginHostEvent::HistoryChanged);
                    }
                    Ok(ok)
                },
            )?,
        )?;
    }

    // fs.history.appendNote(id, text, sep?)
    {
        let inv = inv.clone();
        let state = state.clone();
        history.set(
            "appendNote",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      id: f64,
                      text: String,
                      sep: Opt<String>|
                      -> Result<bool> {
                    inv.ensure_not_render("fs.history.appendNote")
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        return Ok(true);
                    }
                    let Some(store) = state.history_store() else {
                        return Err(throw_err(&ctx, "fs.history requires an open workspace"));
                    };
                    let sep_str = sep.0.unwrap_or_else(|| "; ".to_owned());
                    let ok = store
                        .append_note(id as i64, &text, &sep_str)
                        .map_err(|e| {
                            throw_err(&ctx, format!("fs.history.appendNote failed: {e}"))
                        })?;
                    if ok {
                        state.emit_host_event(PluginHostEvent::HistoryChanged);
                    }
                    Ok(ok)
                },
            )?,
        )?;
    }

    // fs.history.wsList(filter?) — query captured WebSocket frames from `history.flow`
    {
        let state = state.clone();
        history.set(
            "wsList",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, filter_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    let Some(store) = state.history_store() else {
                        return Ok(Array::new(ctx)?.into_value());
                    };
                    let mut filter = floatsuite_core::storage::WsMessageFilter::default();
                    if let Some(v) = filter_val.0
                        && let Some(obj) = v.as_object()
                    {
                        if let Ok(sv) = obj.get::<_, Value>("search")
                            && let Some(s) = sv.as_string()
                        {
                            filter.search = s.to_string()?;
                        }
                        if let Ok(dv) = obj.get::<_, Value>("direction")
                            && let Some(s) = dv.as_string()
                        {
                            let d = s.to_string()?.trim().to_ascii_lowercase();
                            filter.direction = match d.as_str() {
                                "c2s" | "out" | "client" | "client_to_server" => {
                                    Some(floatsuite_core::ws_wire::WsDirection::ClientToServer)
                                }
                                "s2c" | "in" | "server" | "server_to_client" => {
                                    Some(floatsuite_core::ws_wire::WsDirection::ServerToClient)
                                }
                                _ => None,
                            };
                        }
                        if let Ok(cv) = obj.get::<_, Value>("connectionId") {
                            if let Some(i) = cv.as_int() {
                                filter.connection_id = Some(i64::from(i));
                            } else if let Some(f) = cv.as_float()
                                && f.is_finite()
                                && f > 0.0
                            {
                                filter.connection_id = Some(f as i64);
                            }
                        }
                        if let Ok(lv) = obj.get::<_, Value>("limit") {
                            if let Some(i) = lv.as_int()
                                && i > 0
                            {
                                filter.limit = Some((i as usize).min(2_000));
                            } else if let Some(f) = lv.as_float()
                                && f.is_finite()
                                && f >= 1.0
                            {
                                filter.limit = Some((f as usize).min(2_000));
                            }
                        }
                    }
                    let rows = store
                        .query_ws_messages(&filter)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.wsList failed: {e}")))?;
                    let arr = Array::new(ctx.clone())?;
                    for (idx, row) in rows.into_iter().enumerate() {
                        let o = Object::new(ctx.clone())?;
                        o.set("id", row.id as f64)?;
                        o.set("connectionId", row.connection_id as f64)?;
                        o.set("timestampMs", row.timestamp_ms as f64)?;
                        o.set("scheme", row.scheme.as_str())?;
                        o.set("host", row.host.as_str())?;
                        o.set("port", i32::from(row.port))?;
                        o.set("path", row.path.as_str())?;
                        o.set(
                            "direction",
                            match row.direction {
                                floatsuite_core::ws_wire::WsDirection::ClientToServer => "c2s",
                                floatsuite_core::ws_wire::WsDirection::ServerToClient => "s2c",
                            },
                        )?;
                        o.set("opcode", row.opcode.label())?;
                        o.set("payloadLen", row.payload_len as f64)?;
                        o.set("preview", row.preview.as_str())?;
                        o.set("edited", row.edited)?;
                        o.set("dropped", row.dropped)?;
                        o.set("truncated", row.truncated)?;
                        o.set("note", row.note.as_str())?;
                        arr.set(idx, o)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    // fs.history.wsGet(id) — load full captured WebSocket message detail & handshake
    {
        let state = state.clone();
        history.set(
            "wsGet",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: f64| -> Result<Value<'js>> {
                if !id.is_finite() || id <= 0.0 {
                    return Ok(Value::new_null(ctx));
                }
                let Some(store) = state.history_store() else {
                    return Ok(Value::new_null(ctx));
                };
                let Some(detail) = store
                    .load_ws_message_detail(id as i64)
                    .map_err(|e| throw_err(&ctx, format!("fs.history.wsGet failed: {e}")))?
                else {
                    return Ok(Value::new_null(ctx));
                };
                let s = &detail.summary;
                let o = Object::new(ctx.clone())?;
                o.set("id", s.id as f64)?;
                o.set("connectionId", s.connection_id as f64)?;
                o.set("timestampMs", s.timestamp_ms as f64)?;
                o.set("scheme", s.scheme.as_str())?;
                o.set("host", s.host.as_str())?;
                o.set("port", i32::from(s.port))?;
                o.set("path", s.path.as_str())?;
                o.set(
                    "direction",
                    match s.direction {
                        floatsuite_core::ws_wire::WsDirection::ClientToServer => "c2s",
                        floatsuite_core::ws_wire::WsDirection::ServerToClient => "s2c",
                    },
                )?;
                o.set("opcode", s.opcode.label())?;
                o.set("payloadLen", s.payload_len as f64)?;
                o.set("text", String::from_utf8_lossy(&detail.payload).as_ref())?;
                o.set("bytes", bytes_to_js(&ctx, &detail.payload)?)?;
                o.set("edited", s.edited)?;
                o.set("dropped", s.dropped)?;
                o.set("truncated", s.truncated)?;
                o.set("note", s.note.as_str())?;
                let conn = Object::new(ctx.clone())?;
                conn.set("id", detail.connection.id as f64)?;
                match detail.connection.history_id {
                    Some(hid) => conn.set("historyId", hid as f64)?,
                    None => conn.set("historyId", Value::new_null(ctx.clone()))?,
                }
                conn.set("scheme", detail.connection.scheme.as_str())?;
                conn.set("host", detail.connection.host.as_str())?;
                conn.set("port", i32::from(detail.connection.port))?;
                conn.set("path", detail.connection.path.as_str())?;
                conn.set("query", detail.connection.query.as_str())?;
                conn.set("tls", detail.connection.tls)?;
                conn.set(
                    "requestHead",
                    String::from_utf8_lossy(&detail.connection.request_head).as_ref(),
                )?;
                conn.set(
                    "responseHead",
                    String::from_utf8_lossy(&detail.connection.response_head).as_ref(),
                )?;
                o.set("connection", conn)?;
                Ok(o.into_value())
            })?,
        )?;
    }

    Ok(history)
}

fn history_summary_to_js<'js>(
    ctx: &Ctx<'js>,
    row: &floatsuite_core::storage::HistorySummary,
) -> Result<Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("id", row.id as f64)?;
    obj.set("timestampMs", row.timestamp_ms as f64)?;
    obj.set("scheme", row.scheme.as_str())?;
    obj.set("host", row.host.as_str())?;
    obj.set("port", i32::from(row.port))?;
    obj.set("method", row.method.as_str())?;
    obj.set("path", row.path.as_str())?;
    obj.set("query", row.query.as_str())?;
    obj.set("statusCode", i32::from(row.status_code))?;
    obj.set("responseLen", row.response_len as f64)?;
    obj.set("mimeType", row.mime_type.as_str())?;
    obj.set("durationMs", row.duration_ms as f64)?;
    obj.set("tls", row.tls)?;
    obj.set("note", row.note.as_str())?;
    let tags = Array::new(ctx.clone())?;
    for (i, t) in row.tags.iter().enumerate() {
        tags.set(i, t.as_str())?;
    }
    obj.set("tags", tags)?;
    Ok(obj.into_value())
}

fn raw_head_headers_and_list_to_js<'js>(
    ctx: &Ctx<'js>,
    raw_head: &[u8],
) -> Result<(Value<'js>, Value<'js>)> {
    let obj = Object::new(ctx.clone())?;
    let list_arr = Array::new(ctx.clone())?;
    let text = String::from_utf8_lossy(raw_head);
    let mut grouped: Vec<(&str, &str, Option<Vec<&str>>)> = Vec::new();
    let mut list_idx = 0usize;
    for line in text.lines().skip(1) {
        let trimmed = line.trim_end_matches('\r');
        if let Some((raw_k, raw_v)) = trimmed.split_once(':') {
            let k = raw_k.trim();
            let v = raw_v.trim();
            let pair = Array::new(ctx.clone())?;
            pair.set(0, k)?;
            pair.set(1, v)?;
            list_arr.set(list_idx, pair)?;
            list_idx += 1;
            if let Some((_, first, extra)) = grouped
                .iter_mut()
                .find(|(ek, _, _)| ek.eq_ignore_ascii_case(k))
            {
                let vec = extra.get_or_insert_with(|| vec![*first]);
                vec.push(v);
            } else {
                grouped.push((k, v, None));
            }
        }
    }
    for (k, first, extra) in grouped {
        if let Some(vals) = extra {
            let arr = Array::new(ctx.clone())?;
            for (idx, val) in vals.iter().enumerate() {
                arr.set(idx, *val)?;
            }
            obj.set(k, arr)?;
        } else {
            obj.set(k, first)?;
        }
    }
    Ok((obj.into_value(), list_arr.into_value()))
}

fn build_clipboard_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let clip = Object::new(ctx.clone())?;
    {
        let inv = inv.clone();
        let state = state.clone();
        clip.set(
            "read",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render("fs.clipboard.read")
                    .map_err(|e| throw_err(&ctx, e))?;
                match state.clipboard_provider().read_text() {
                    Ok(Some(text)) => Ok(rquickjs::String::from_str(ctx, &text)?.into_value()),
                    Ok(None) => Ok(Value::new_null(ctx)),
                    Err(e) => Err(throw_err(&ctx, e)),
                }
            })?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        clip.set(
            "write",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, text: String| -> Result<bool> {
                inv.ensure_not_render("fs.clipboard.write")
                    .map_err(|e| throw_err(&ctx, e))?;
                state
                    .clipboard_provider()
                    .write_text(&text)
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(true)
            })?,
        )?;
    }
    Ok(clip)
}

fn parse_url_parts_simple(raw: &str) -> std::result::Result<(String, String, u16, String, String), String> {
    let trimmed = raw.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https".to_owned(), r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http".to_owned(), r)
    } else if let Some((sc, r)) = trimmed.split_once("://") {
        let low = sc.to_ascii_lowercase();
        if low == "http" || low == "https" {
            (low, r)
        } else {
            return Err(format!("unsupported URL scheme '{sc}'"));
        }
    } else {
        return Err(format!("invalid URL '{trimmed}': expected http:// or https://"));
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_q) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let auth = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(after) = auth.strip_prefix('[') {
        let end = after
            .find(']')
            .ok_or_else(|| format!("invalid IPv6 host in URL '{trimmed}'"))?;
        let h = after[..end].to_owned();
        let p = after[end + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h, p)
    } else if let Some((h, p)) = auth.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{p}' in URL '{trimmed}'"))?;
        (h.to_owned(), port)
    } else {
        (auth.to_owned(), default_port)
    };
    if host.is_empty() {
        return Err(format!("invalid URL '{trimmed}': empty host"));
    }
    let (path, query) = if let Some(q) = path_q.strip_prefix('?') {
        ("/".to_owned(), q.to_owned())
    } else if let Some((p, q)) = path_q.split_once('?') {
        (
            if p.is_empty() { "/".to_owned() } else { p.to_owned() },
            q.to_owned(),
        )
    } else {
        (
            if path_q.is_empty() { "/".to_owned() } else { path_q.to_owned() },
            String::new(),
        )
    };
    Ok((scheme, host, port, path, query))
}

fn encode_js_query_params<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<String> {
    let Some(obj) = val.as_object() else {
        return Ok(String::new());
    };
    let mut parts = Vec::new();
    for prop in obj.props::<String, Value<'js>>() {
        let (k, v) = prop?;
        if v.is_undefined() || v.is_null() {
            continue;
        }
        if let Some(arr) = v.as_array() {
            for i in 0..arr.len() {
                let elem: Value = arr.get(i)?;
                if elem.is_undefined() || elem.is_null() {
                    continue;
                }
                let s = js_scalar_to_string(ctx, elem)?;
                parts.push(format!("{}={}", percent_encode(&k), percent_encode(&s)));
            }
        } else {
            let s = js_scalar_to_string(ctx, v)?;
            parts.push(format!("{}={}", percent_encode(&k), percent_encode(&s)));
        }
    }
    Ok(parts.join("&"))
}

fn js_scalar_to_string<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> Result<String> {
    if let Some(s) = v.as_string() {
        return s.to_string();
    }
    if let Some(b) = v.as_bool() {
        return Ok(b.to_string());
    }
    if let Some(i) = v.as_int() {
        return Ok(i.to_string());
    }
    if let Some(f) = v.as_float() {
        return Ok(f.to_string());
    }
    if let Some(js) = ctx.json_stringify(v)? {
        return js.to_string();
    }
    Ok(String::new())
}

fn build_repeater_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let rep = Object::new(ctx.clone())?;
    let inv_open = inv.clone();
    let state_open = state.clone();
    rep.set(
        "open",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<bool> {
            let inv = &inv_open;
            let state = &state_open;
            inv.ensure_not_render("fs.repeater.open")
                .map_err(|e| throw_err(&ctx, e))?;

            let obj = if let Some(s) = val.as_string() {
                let o = Object::new(ctx.clone())?;
                o.set("url", s.to_string()?)?;
                o
            } else if let Some(o) = val.as_object() {
                o.clone()
            } else {
                return Err(throw_err(&ctx, "fs.repeater.open expects an object or URL string"));
            };

            // Allow passing a `floatsuite.history.get(id)` object `{ scheme, host, port, request: { ... } }`.
            let req_sub: Option<Object<'js>> = obj
                .get::<_, Value>("request")?
                .as_object()
                .cloned();

            let mut scheme = obj
                .get::<_, Value>("scheme")?
                .as_string()
                .and_then(|s| s.to_string().ok());
            let mut host = obj
                .get::<_, Value>("host")?
                .as_string()
                .and_then(|s| s.to_string().ok());
            let mut port = obj
                .get::<_, Value>("port")?
                .as_int()
                .filter(|&p| (1..=65535).contains(&p))
                .map(|p| p as u16);
            let mut method = obj
                .get::<_, Value>("method")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .or_else(|| {
                    req_sub.as_ref().and_then(|r| {
                        r.get::<_, Value>("method")
                            .ok()
                            .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
                    })
                });
            let mut path = obj
                .get::<_, Value>("path")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .or_else(|| {
                    req_sub.as_ref().and_then(|r| {
                        r.get::<_, Value>("path")
                            .ok()
                            .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
                    })
                });
            let mut query = obj
                .get::<_, Value>("query")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .or_else(|| {
                    req_sub.as_ref().and_then(|r| {
                        r.get::<_, Value>("query")
                            .ok()
                            .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
                    })
                });
            let name = obj
                .get::<_, Value>("name")?
                .as_string()
                .and_then(|s| s.to_string().ok());

            let mut headers: Vec<(String, String)> = Vec::new();
            let mut body: Vec<u8> = Vec::new();
            let mut body_set = false;

            // 1) Parse `url` if provided
            if let Some(url_str) = obj
                .get::<_, Value>("url")?
                .as_string()
                .and_then(|s| s.to_string().ok())
                .filter(|s| !s.trim().is_empty())
            {
                let (u_scheme, u_host, u_port, u_path, u_query) =
                    parse_url_parts_simple(&url_str).map_err(|e| throw_err(&ctx, e))?;
                if scheme.is_none() {
                    scheme = Some(u_scheme);
                }
                if host.is_none() {
                    host = Some(u_host);
                }
                if port.is_none() {
                    port = Some(u_port);
                }
                if path.is_none() {
                    path = Some(u_path);
                }
                if query.is_none() {
                    query = Some(u_query);
                }
            }

            // 2) Parse `raw` HTTP wire request if provided
            let raw_val: Value = obj.get("raw")?;
            if !raw_val.is_undefined() && !raw_val.is_null() {
                let raw_bytes = value_to_bytes(&ctx, raw_val)?;
                let (head_bytes, body_bytes) = split_head_and_body(&raw_bytes)
                    .unwrap_or((raw_bytes.as_slice(), &[][..]));
                let head_str = String::from_utf8_lossy(head_bytes);
                let mut lines = head_str.lines();
                if let Some(first) = lines.next() {
                    let mut parts = first.split_whitespace();
                    if let Some(m) = parts.next()
                        && method.is_none()
                    {
                        method = Some(m.to_ascii_uppercase());
                    }
                    if let Some(tgt) = parts.next() {
                        let (tp, tq) = match tgt.split_once('?') {
                            Some((p, q)) => (p.to_owned(), q.to_owned()),
                            None => (tgt.to_owned(), String::new()),
                        };
                        if path.is_none() {
                            path = Some(tp);
                        }
                        if query.is_none() {
                            query = Some(tq);
                        }
                    }
                }
                for line in lines {
                    let trimmed = line.trim_end_matches('\r');
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let k_t = k.trim().to_owned();
                        let v_t = v.trim().to_owned();
                        if k_t.eq_ignore_ascii_case("host") && host.is_none() {
                            if let Some(after) = v_t.strip_prefix('[') {
                                if let Some(end) = after.find(']') {
                                    host = Some(after[..end].to_owned());
                                    if port.is_none()
                                        && let Some(p_str) = after[end + 1..].strip_prefix(':')
                                        && let Ok(p) = p_str.parse::<u16>()
                                    {
                                        port = Some(p);
                                    }
                                }
                            } else if let Some((h, p_str)) = v_t.rsplit_once(':')
                                && let Ok(p) = p_str.parse::<u16>()
                            {
                                host = Some(h.to_owned());
                                if port.is_none() {
                                    port = Some(p);
                                }
                            } else {
                                host = Some(v_t.clone());
                            }
                        }
                        headers.push((k_t, v_t));
                    }
                }
                if !body_bytes.is_empty() {
                    body = body_bytes.to_vec();
                    body_set = true;
                }
            }

            // 3) Parse `headers` (supporting single values, `string[]`, and `[k, v][]`)
            let hval: Value = {
                let top: Value = obj.get("headers")?;
                if (!top.is_undefined() && !top.is_null()) || req_sub.is_none() {
                    top
                } else {
                    req_sub
                        .as_ref()
                        .and_then(|r| r.get::<_, Value>("headers").ok())
                        .unwrap_or_else(|| Value::new_undefined(ctx.clone()))
                }
            };
            if let Some(arr) = hval.as_array() {
                for idx in 0..arr.len() {
                    let pair_val: Value = arr.get(idx)?;
                    if let Some(pair) = pair_val.as_array()
                        && pair.len() >= 2
                    {
                        let k = js_scalar_to_string(&ctx, pair.get(0)?)?;
                        let v = js_scalar_to_string(&ctx, pair.get(1)?)?;
                        headers.push((k, v));
                    }
                }
            } else if let Some(hobj) = hval.as_object() {
                for prop in hobj.props::<String, Value>() {
                    let (k, v) = prop?;
                    if v.is_undefined() || v.is_null() {
                        continue;
                    }
                    if let Some(arr) = v.as_array() {
                        for idx in 0..arr.len() {
                            let el: Value = arr.get(idx)?;
                            if !el.is_undefined() && !el.is_null() {
                                headers.push((k.clone(), js_scalar_to_string(&ctx, el)?));
                            }
                        }
                    } else {
                        headers.push((k, js_scalar_to_string(&ctx, v)?));
                    }
                }
            }

            // 4) Merge `params` into `query`
            let params_val: Value = obj.get("params")?;
            if !params_val.is_undefined() && !params_val.is_null() {
                let extra_q = encode_js_query_params(&ctx, params_val)?;
                if !extra_q.is_empty() {
                    let existing = query.unwrap_or_default();
                    query = Some(if existing.is_empty() {
                        extra_q
                    } else {
                        format!("{existing}&{extra_q}")
                    });
                }
            }

            // 5) Merge `cookies` into `Cookie` header
            let cookies_val: Value = obj.get("cookies")?;
            if let Some(cobj) = cookies_val.as_object() {
                let mut pairs = Vec::new();
                for prop in cobj.props::<String, Value>() {
                    let (k, v) = prop?;
                    if !v.is_undefined() && !v.is_null() {
                        pairs.push(format!("{k}={}", js_scalar_to_string(&ctx, v)?));
                    }
                }
                if !pairs.is_empty() {
                    let added = pairs.join("; ");
                    if let Some((_, existing)) = headers
                        .iter_mut()
                        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
                    {
                        if existing.trim().is_empty() {
                            *existing = added;
                        } else {
                            existing.push_str("; ");
                            existing.push_str(&added);
                        }
                    } else {
                        headers.push(("Cookie".to_owned(), added));
                    }
                }
            }

            // 6) Body (`json` > `form` > `body` > `req.body`)
            let json_val: Value = obj.get("json")?;
            let form_val: Value = obj.get("form")?;
            let bval: Value = obj.get("body")?;
            if !json_val.is_undefined() && !json_val.is_null() {
                let text = ctx
                    .json_stringify(json_val)?
                    .ok_or_else(|| throw_err(&ctx, "fs.repeater.open: failed to serialize json"))?
                    .to_string()?;
                if !headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                {
                    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
                }
                body = text.into_bytes();
            } else if !form_val.is_undefined() && !form_val.is_null() {
                let encoded = encode_js_query_params(&ctx, form_val)?;
                if !headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                {
                    headers.push((
                        "Content-Type".to_owned(),
                        "application/x-www-form-urlencoded".to_owned(),
                    ));
                }
                body = encoded.into_bytes();
            } else if !bval.is_undefined() && !bval.is_null() {
                body = value_to_bytes(&ctx, bval)?;
            } else if !body_set
                && let Some(sub) = req_sub.as_ref()
                && let Ok(sb) = sub.get::<_, Value>("body")
                && !sb.is_undefined()
                && !sb.is_null()
            {
                body = value_to_bytes(&ctx, sb)?;
            }

            let resolved_scheme = scheme.unwrap_or_else(|| "http".to_owned());
            let resolved_host = host.unwrap_or_default();
            if resolved_host.trim().is_empty() {
                return Err(throw_err(
                    &ctx,
                    "fs.repeater.open requires 'url', 'host', or a 'raw' request with Host header",
                ));
            }
            let default_port = if resolved_scheme.eq_ignore_ascii_case("https") {
                443
            } else {
                80
            };
            let resolved_port = port.unwrap_or(default_port);
            let resolved_method = method.unwrap_or_else(|| "GET".to_owned()).to_ascii_uppercase();
            let resolved_path = path
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "/".to_owned());
            let resolved_query = query.unwrap_or_default();

            state.emit_host_event(PluginHostEvent::OpenRepeater(NewRepeaterSpec {
                name,
                scheme: resolved_scheme,
                host: resolved_host,
                port: resolved_port,
                method: resolved_method,
                path: resolved_path,
                query: resolved_query,
                headers,
                body,
            }));
            Ok(true)
        })?,
    )?;

    // fs.repeater.openWs(urlOrSpec, opts?)
    {
        let inv_ws = inv.clone();
        let state_ws = state.clone();
        rep.set(
            "openWs",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, val: Value<'js>, opts: Opt<Value<'js>>| -> Result<bool> {
                    inv_ws
                        .ensure_not_render("floatsuite.repeater.openWs")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut spec = NewWsRepeaterSpec::default();
                    let opts_obj = if let Some(s) = val.as_string() {
                        spec.url = s.to_string()?.trim().to_owned();
                        opts.0.and_then(|v| v.as_object().cloned())
                    } else if let Some(obj) = val.as_object() {
                        if let Ok(uv) = obj.get::<_, Value>("url")
                            && let Some(s) = uv.as_string()
                        {
                            spec.url = s.to_string()?.trim().to_owned();
                        }
                        Some(obj.clone())
                    } else {
                        None
                    };
                    if let Some(obj) = opts_obj {
                        let name_val = obj
                            .get::<_, Value>("name")
                            .ok()
                            .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                obj.get::<_, Value>("title")
                                    .ok()
                                    .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
                                    .map(|s| s.trim().to_owned())
                                    .filter(|s| !s.is_empty())
                            });
                        if let Some(t) = name_val {
                            spec.name = Some(t);
                        }
                        if let Ok(hv) = obj.get::<_, Value>("headers") {
                            if let Some(arr) = hv.as_array() {
                                for idx in 0..arr.len() {
                                    if let Ok(pair) = arr.get::<Value>(idx)
                                        && let Some(pa) = pair.as_array()
                                        && pa.len() >= 2
                                    {
                                        let k = js_scalar_to_string(&ctx, pa.get(0)?)?;
                                        let v = js_scalar_to_string(&ctx, pa.get(1)?)?;
                                        spec.headers.push((k, v));
                                    }
                                }
                            } else if let Some(hobj) = hv.as_object() {
                                for prop in hobj.props::<String, Value>() {
                                    let (k, v) = prop?;
                                    if !v.is_undefined() && !v.is_null() {
                                        spec.headers.push((k, js_scalar_to_string(&ctx, v)?));
                                    }
                                }
                            }
                        }
                        if let Ok(sv) = obj.get::<_, Value>("subprotocols")
                            && let Some(arr) = sv.as_array()
                        {
                            for idx in 0..arr.len() {
                                if let Ok(el) = arr.get::<Value>(idx)
                                    && let Some(s) = el.as_string()
                                {
                                    let proto = s.to_string()?.trim().to_owned();
                                    if !proto.is_empty() {
                                        spec.subprotocols.push(proto);
                                    }
                                }
                            }
                        }
                    }
                    let lower_url = spec.url.to_ascii_lowercase();
                    if !(lower_url.starts_with("ws://") || lower_url.starts_with("wss://")) {
                        return Err(throw_err(
                            &ctx,
                            "floatsuite.repeater.openWs requires a ws:// or wss:// url",
                        ));
                    }
                    state_ws.emit_host_event(PluginHostEvent::OpenWsRepeater(spec));
                    Ok(true)
                },
            )?,
        )?;
    }
    Ok(rep)
}

fn parse_dialog_request<'js>(
    kind: PluginDialogKind,
    opts_val: Option<Value<'js>>,
) -> Result<PluginDialogRequest> {
    let mut req = PluginDialogRequest {
        kind,
        title: None,
        default_dir: None,
        default_name: None,
        filters: Vec::new(),
    };
    let Some(v) = opts_val else {
        return Ok(req);
    };
    let Some(obj) = v.as_object() else {
        return Ok(req);
    };
    if let Ok(tv) = obj.get::<_, Value>("title")
        && let Some(s) = tv.as_string()
    {
        let t = s.to_string()?.trim().to_owned();
        if !t.is_empty() {
            req.title = Some(t);
        }
    }
    if let Ok(dv) = obj.get::<_, Value>("defaultDir")
        && let Some(s) = dv.as_string()
    {
        let d = s.to_string()?.trim().to_owned();
        if !d.is_empty() {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
            let path = if d == "~" {
                home.map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&d))
            } else if let Some(rest) = d.strip_prefix("~/").or_else(|| d.strip_prefix("~\\")) {
                home.map(|h| PathBuf::from(h).join(rest))
                    .unwrap_or_else(|| PathBuf::from(&d))
            } else {
                PathBuf::from(d)
            };
            req.default_dir = Some(path);
        }
    }
    if let Ok(nv) = obj.get::<_, Value>("defaultName")
        && let Some(s) = nv.as_string()
    {
        let n = s.to_string()?.trim().to_owned();
        if !n.is_empty() {
            req.default_name = Some(n);
        }
    }
    if let Ok(fv) = obj.get::<_, Value>("filters")
        && let Some(arr) = fv.as_array()
    {
        for i in 0..arr.len() {
            if let Ok(el) = arr.get::<Value>(i)
                && let Some(fo) = el.as_object()
            {
                let name = fo
                    .get::<_, Value>("name")
                    .ok()
                    .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
                    .unwrap_or_else(|| "Files".to_owned());
                let mut exts = Vec::new();
                if let Ok(ev) = fo.get::<_, Value>("extensions")
                    && let Some(earr) = ev.as_array()
                {
                    for j in 0..earr.len() {
                        if let Ok(x) = earr.get::<Value>(j)
                            && let Some(xs) = x.as_string()
                        {
                            let cleaned = xs.to_string()?.trim().trim_start_matches('.').to_owned();
                            if !cleaned.is_empty() {
                                exts.push(cleaned);
                            }
                        }
                    }
                }
                if !exts.is_empty() {
                    req.filters.push(PluginDialogFilter {
                        name,
                        extensions: exts,
                    });
                }
            }
        }
    }
    Ok(req)
}

fn run_dialog_pick<'js>(
    ctx: &Ctx<'js>,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
    api_name: &str,
    kind: PluginDialogKind,
    opts_val: Option<Value<'js>>,
) -> Result<Option<Vec<PathBuf>>> {
    inv.ensure_exec_hook_allowed(api_name)
        .map_err(|e| throw_err(ctx, e))?;
    let req = parse_dialog_request(kind, opts_val)?;
    if state.is_dry_run() {
        if let Some(mock) = state.pop_dry_run_dialog_mock(kind) {
            return Ok(if mock.paths.is_empty() {
                None
            } else {
                Some(mock.paths)
            });
        }
        return Ok(None);
    }
    state
        .dialog_provider()
        .pick(&req)
        .map_err(|e| throw_err(ctx, format!("{api_name} failed: {e}")))
}

fn build_dialog_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let dlg = Object::new(ctx.clone())?;
    {
        let inv = inv.clone();
        let state = state.clone();
        dlg.set(
            "openFile",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    match run_dialog_pick(
                        &ctx,
                        &inv,
                        &state,
                        "floatsuite.dialog.openFile",
                        PluginDialogKind::OpenFile,
                        opts.0,
                    )? {
                        Some(mut paths) if !paths.is_empty() => {
                            let p = paths.remove(0).display().to_string();
                            Ok(rquickjs::String::from_str(ctx, &p)?.into_value())
                        }
                        _ => Ok(Value::new_null(ctx)),
                    }
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        dlg.set(
            "openFiles",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    let arr = Array::new(ctx.clone())?;
                    if let Some(paths) = run_dialog_pick(
                        &ctx,
                        &inv,
                        &state,
                        "floatsuite.dialog.openFiles",
                        PluginDialogKind::OpenFiles,
                        opts.0,
                    )? {
                        for (i, p) in paths.into_iter().enumerate() {
                            arr.set(i, p.display().to_string())?;
                        }
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        dlg.set(
            "openFolder",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    match run_dialog_pick(
                        &ctx,
                        &inv,
                        &state,
                        "floatsuite.dialog.openFolder",
                        PluginDialogKind::OpenFolder,
                        opts.0,
                    )? {
                        Some(mut paths) if !paths.is_empty() => {
                            let p = paths.remove(0).display().to_string();
                            Ok(rquickjs::String::from_str(ctx, &p)?.into_value())
                        }
                        _ => Ok(Value::new_null(ctx)),
                    }
                },
            )?,
        )?;
    }
    {
        let inv = inv.clone();
        let state = state.clone();
        dlg.set(
            "saveFile",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    match run_dialog_pick(
                        &ctx,
                        &inv,
                        &state,
                        "floatsuite.dialog.saveFile",
                        PluginDialogKind::SaveFile,
                        opts.0,
                    )? {
                        Some(mut paths) if !paths.is_empty() => {
                            let p = paths.remove(0).display().to_string();
                            Ok(rquickjs::String::from_str(ctx, &p)?.into_value())
                        }
                        _ => Ok(Value::new_null(ctx)),
                    }
                },
            )?,
        )?;
    }
    Ok(dlg)
}

fn build_diff_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let diff = Object::new(ctx.clone())?;
    diff.set(
        "open",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  left: String,
                  right: String,
                  opts: Opt<Value<'js>>|
                  -> Result<bool> {
                inv.ensure_not_render("floatsuite.diff.open")
                    .map_err(|e| throw_err(&ctx, e))?;
                let mut spec = OpenDiffSpec {
                    left,
                    right,
                    ..Default::default()
                };
                if let Some(v) = opts.0
                    && let Some(obj) = v.as_object()
                {
                    if let Ok(tv) = obj.get::<_, Value>("title")
                        && let Some(s) = tv.as_string()
                    {
                        let t = s.to_string()?.trim().to_owned();
                        if !t.is_empty() {
                            spec.title = Some(t);
                        }
                    }
                    if let Ok(lv) = obj.get::<_, Value>("leftTitle")
                        && let Some(s) = lv.as_string()
                    {
                        let t = s.to_string()?.trim().to_owned();
                        if !t.is_empty() {
                            spec.left_title = Some(t);
                        }
                    }
                    if let Ok(rv) = obj.get::<_, Value>("rightTitle")
                        && let Some(s) = rv.as_string()
                    {
                        let t = s.to_string()?.trim().to_owned();
                        if !t.is_empty() {
                            spec.right_title = Some(t);
                        }
                    }
                }
                state.emit_host_event(PluginHostEvent::OpenDiff(spec));
                Ok(true)
            },
        )?,
    )?;
    Ok(diff)
}

fn build_terminal_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let term = Object::new(ctx.clone())?;
    term.set(
        "run",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, command: String, opts: Opt<Value<'js>>| -> Result<bool> {
                inv.ensure_not_render("fs.terminal.run")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (execute, new_tab) = match opts.0 {
                    Some(v) if v.is_object() => {
                        let o = v.into_object().expect("object");
                        let ex = o
                            .get::<_, Value>("run")?
                            .as_bool()
                            .or_else(|| {
                                o.get::<_, Value>("execute").ok().and_then(|v| v.as_bool())
                            })
                            .unwrap_or(true);
                        let nt = o
                            .get::<_, Value>("newTab")?
                            .as_bool()
                            .unwrap_or(false);
                        (ex, nt)
                    }
                    _ => (true, false),
                };
                state.emit_host_event(PluginHostEvent::RunTerminal(SendToTerminalSpec {
                    command,
                    run: execute,
                    new_tab,
                }));
                Ok(true)
            },
        )?,
    )?;
    Ok(term)
}

fn task_summary_to_js<'js>(
    ctx: &Ctx<'js>,
    summary: &crate::types::PluginTaskSummary,
) -> Result<Value<'js>> {
    let text = serde_json::to_string(summary).map_err(|e| throw_err(ctx, e.to_string()))?;
    ctx.json_parse(text)
}

fn build_task_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let task = Object::new(ctx.clone())?;

    // fs.task.spawn(name, payload?, opts?)
    {
        let inv = inv.clone();
        let state = state.clone();
        task.set(
            "spawn",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      name: String,
                      payload_val: Opt<Value<'js>>,
                      opts_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("fs.task.spawn")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let Some(mgr) = state.task_manager() else {
                        return Err(throw_err(&ctx, "fs.task manager is unavailable"));
                    };
                    let payload = match payload_val.0 {
                        Some(v) if !v.is_undefined() && !v.is_null() => {
                            let s = ctx
                                .json_stringify(v)?
                                .ok_or_else(|| throw_err(&ctx, "fs.task.spawn payload must be JSON-serializable"))?
                                .to_string()?;
                            serde_json::from_str(&s)
                                .map_err(|e| throw_err(&ctx, e.to_string()))?
                        }
                        _ => serde_json::Value::Null,
                    };
                    let mut title = None;
                    let mut timeout_ms = None;
                    let mut dedupe_key = None;
                    let mut task_ref = None;
                    if let Some(ov) = opts_val.0
                        && let Some(obj) = ov.as_object()
                    {
                        if let Ok(v) = obj.get::<_, Value>("title")
                            && let Some(s) = v.as_string()
                        {
                            title = Some(s.to_string()?);
                        }
                        if let Ok(v) = obj.get::<_, Value>("timeoutMs") {
                            if let Some(i) = v.as_int()
                                && i > 0
                            {
                                timeout_ms = Some(i as u64);
                            } else if let Some(f) = v.as_float()
                                && f.is_finite()
                                && f > 0.0
                            {
                                timeout_ms = Some(f as u64);
                            }
                        }
                        if let Ok(v) = obj.get::<_, Value>("dedupeKey")
                            && let Some(s) = v.as_string()
                        {
                            dedupe_key = Some(s.to_string()?);
                        }
                        if let Ok(v) = obj.get::<_, Value>("ref") {
                            if let Some(s) = v.as_string() {
                                task_ref = Some(s.to_string()?);
                            } else if let Some(i) = v.as_int() {
                                task_ref = Some(i.to_string());
                            } else if let Some(f) = v.as_float()
                                && f.is_finite()
                            {
                                task_ref = Some(f.to_string());
                            }
                        }
                    }
                    let summary = mgr
                        .spawn(&inv.get(), name, payload, title, timeout_ms, dedupe_key, task_ref)
                        .map_err(|e| throw_err(&ctx, e))?;
                    task_summary_to_js(&ctx, &summary)
                },
            )?,
        )?;
    }

    // fs.task.list()
    {
        let inv = inv.clone();
        let state = state.clone();
        task.set(
            "list",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let items = state
                    .task_manager()
                    .map(|m| m.list_for_plugin(&inv.get()))
                    .unwrap_or_default();
                let text = serde_json::to_string(&items)
                    .map_err(|e| throw_err(&ctx, e.to_string()))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    // fs.task.get(id)
    {
        let inv = inv.clone();
        let state = state.clone();
        task.set(
            "get",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: String| -> Result<Value<'js>> {
                let Some(mgr) = state.task_manager() else {
                    return Ok(Value::new_null(ctx));
                };
                match mgr.get(&inv.get(), &id) {
                    Some(summary) => task_summary_to_js(&ctx, &summary),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }

    // fs.task.cancel(id)
    {
        let inv = inv.clone();
        let state = state.clone();
        task.set(
            "cancel",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: String| -> Result<bool> {
                inv.ensure_not_render("fs.task.cancel")
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(state
                    .task_manager()
                    .is_some_and(|m| m.cancel(&inv.get(), &id)))
            })?,
        )?;
    }

    // fs.task.cancelAll()
    {
        let inv = inv.clone();
        let state = state.clone();
        task.set(
            "cancelAll",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<i32> {
                inv.ensure_not_render("fs.task.cancelAll")
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(state
                    .task_manager()
                    .map(|m| m.cancel_plugin(&inv.get()) as i32)
                    .unwrap_or(0))
            })?,
        )?;
    }

    // fs.task.clearFinished()
    {
        let inv = inv.clone();
        let state = state.clone();
        task.set(
            "clearFinished",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<i32> {
                inv.ensure_not_render("fs.task.clearFinished")
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(state
                    .task_manager()
                    .map(|m| m.clear_finished(&inv.get()) as i32)
                    .unwrap_or(0))
            })?,
        )?;
    }

    Ok(task)
}

fn build_bundle_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    store: PluginStateStore,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "readText",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, rel: String| -> Result<String> {
                let pid = tag.get();
                let bytes = st
                    .bundle_read_bytes(&pid, &rel)
                    .map_err(|e| throw_err(&ctx, e))?;
                String::from_utf8(bytes)
                    .map_err(|e| throw_err(&ctx, format!("fs.bundle.readText invalid UTF-8: {e}")))
            })?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "readBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, rel: String| -> Result<TypedArray<'js, u8>> {
                    let pid = tag.get();
                    let bytes = st
                        .bundle_read_bytes(&pid, &rel)
                        .map_err(|e| throw_err(&ctx, e))?;
                    TypedArray::new(ctx.clone(), bytes)
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "readJson",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, rel: String| -> Result<Value<'js>> {
                let pid = tag.get();
                let bytes = st
                    .bundle_read_bytes(&pid, &rel)
                    .map_err(|e| throw_err(&ctx, e))?;
                let text = String::from_utf8(bytes)
                    .map_err(|e| throw_err(&ctx, format!("fs.bundle.readJson invalid UTF-8: {e}")))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "exists",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, rel: String| -> Result<bool> {
                let pid = tag.get();
                st.bundle_exists(&pid, &rel).map_err(|e| throw_err(&ctx, e))
            })?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "list",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, sub_dir: Opt<String>| -> Result<Array<'js>> {
                    let pid = tag.get();
                    let entries = st
                        .bundle_list(&pid, sub_dir.0.as_deref())
                        .map_err(|e| throw_err(&ctx, e))?;
                    let arr = Array::new(ctx.clone())?;
                    for (idx, item) in entries.into_iter().enumerate() {
                        arr.set(idx, item)?;
                    }
                    Ok(arr)
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "writeText",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, rel: String, text: String| -> Result<u32> {
                    tag.ensure_not_render("fs.bundle.writeText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let pid = tag.get();
                    let n = st
                        .bundle_write_bytes(&pid, &rel, text.as_bytes())
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(n.min(u32::MAX as usize) as u32)
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin;
        let st = store;
        obj.set(
            "writeBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, rel: String, data: Value<'js>| -> Result<u32> {
                    tag.ensure_not_render("fs.bundle.writeBytes")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let pid = tag.get();
                    let bytes = value_to_bytes(&ctx, data)?;
                    let n = st
                        .bundle_write_bytes(&pid, &rel, &bytes)
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(n.min(u32::MAX as usize) as u32)
                },
            )?,
        )?;
    }

    Ok(obj)
}

fn build_cache_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    state_store: PluginStateStore,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    // get(key, defaultValue?)
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "get",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, key: String, default_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    let pid = tag.get();
                    if let Some(raw) = store.cache_get(&pid, &key) {
                        return ctx.json_parse(raw);
                    }
                    Ok(default_val
                        .0
                        .filter(|v| !v.is_undefined())
                        .unwrap_or_else(|| Value::new_null(ctx.clone())))
                },
            )?,
        )?;
    }

    // has(key)
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "has",
            Function::new(ctx.clone(), move |key: String| -> bool {
                store.cache_has(&tag.get(), &key)
            })?,
        )?;
    }

    // set(key, value, ttlMs?)
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "set",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, key: String, val: Value<'js>, ttl_ms: Opt<f64>| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.cache.set")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let json = match ctx.json_stringify(val)? {
                        Some(s) => s.to_string()?,
                        None => "null".to_owned(),
                    };
                    let ttl = ttl_ms
                        .0
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .map(|v| v.round() as u64);
                    store
                        .cache_set(&tag.get(), key, json, ttl)
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(true)
                },
            )?,
        )?;
    }

    // setIfAbsent(key, value, ttlMs?) -> boolean
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "setIfAbsent",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, key: String, val: Value<'js>, ttl_ms: Opt<f64>| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.cache.setIfAbsent")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let json = match ctx.json_stringify(val)? {
                        Some(s) => s.to_string()?,
                        None => "null".to_owned(),
                    };
                    let ttl = ttl_ms
                        .0
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .map(|v| v.round() as u64);
                    store
                        .cache_set_if_absent(&tag.get(), key, json, ttl)
                        .map_err(|e| throw_err(&ctx, e))
                },
            )?,
        )?;
    }

    // incr(key, delta = 1, ttlMs?) -> number
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "incr",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, key: String, delta: Opt<f64>, ttl_ms: Opt<f64>| -> Result<f64> {
                    tag.ensure_not_render("floatsuite.cache.incr")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let d = delta.0.filter(|v| v.is_finite()).unwrap_or(1.0);
                    let ttl = ttl_ms
                        .0
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .map(|v| v.round() as u64);
                    Ok(store.cache_incr(&tag.get(), key, d, ttl))
                },
            )?,
        )?;
    }

    // delete(key) -> boolean
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "delete",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String| -> Result<bool> {
                tag.ensure_not_render("floatsuite.cache.delete")
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(store.cache_delete(&tag.get(), &key))
            })?,
        )?;
    }

    // clear()
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "clear",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool> {
                tag.ensure_not_render("floatsuite.cache.clear")
                    .map_err(|e| throw_err(&ctx, e))?;
                store.cache_clear(&tag.get());
                Ok(true)
            })?,
        )?;
    }

    // keys(prefix?) -> string[]
    {
        let tag = active_plugin.clone();
        let store = state_store.clone();
        obj.set(
            "keys",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, prefix: Opt<String>| -> Result<Array<'js>> {
                    let keys = store.cache_keys(&tag.get(), prefix.0.as_deref());
                    let arr = Array::new(ctx.clone())?;
                    for (i, k) in keys.into_iter().enumerate() {
                        arr.set(i, k)?;
                    }
                    Ok(arr)
                },
            )?,
        )?;
    }

    // size() -> number
    {
        let tag = active_plugin;
        let store = state_store;
        obj.set(
            "size",
            Function::new(ctx.clone(), move || -> usize {
                store.cache_size(&tag.get())
            })?,
        )?;
    }

    Ok(obj)
}

fn js_val_to_json<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<serde_json::Value> {
    if val.is_undefined() || val.is_null() {
        return Ok(serde_json::Value::Null);
    }
    let Some(s) = ctx.json_stringify(val)? else {
        return Ok(serde_json::Value::Null);
    };
    let text = s.to_string()?;
    serde_json::from_str(&text).map_err(|e| throw_err(ctx, format!("invalid JSON value: {e}")))
}

fn js_val_to_sql_value<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<PluginSqlValue> {
    if val.is_undefined() || val.is_null() {
        return Ok(PluginSqlValue::Null);
    }
    if let Some(b) = val.as_bool() {
        return Ok(PluginSqlValue::Integer(if b { 1 } else { 0 }));
    }
    if let Some(i) = val.as_int() {
        return Ok(PluginSqlValue::Integer(i as i64));
    }
    if let Some(f) = val.as_float() {
        if f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
            return Ok(PluginSqlValue::Integer(f as i64));
        }
        return Ok(PluginSqlValue::Real(f));
    }
    if let Some(s) = val.as_string() {
        return Ok(PluginSqlValue::Text(s.to_string()?));
    }
    if let Some(obj) = val.as_object() {
        if let Ok(ta) = TypedArray::<u8>::from_object(obj.clone()) {
            // SAFETY: No JS executes while we copy bytes immediately into a `Vec`.
            let bytes = unsafe { ta.as_bytes() }.map(|s| s.to_vec()).unwrap_or_default();
            return Ok(PluginSqlValue::Blob(bytes));
        }
        if let Some(ab) = ArrayBuffer::from_object(obj.clone()) {
            // SAFETY: No JS executes while we copy bytes immediately into a `Vec`.
            let bytes = unsafe { ab.as_bytes() }.map(|s| s.to_vec()).unwrap_or_default();
            return Ok(PluginSqlValue::Blob(bytes));
        }
    }
    let json = js_val_to_json(ctx, val)?;
    let text = serde_json::to_string(&json)
        .map_err(|e| throw_err(ctx, format!("serialize SQL param error: {e}")))?;
    Ok(PluginSqlValue::Text(text))
}

fn parse_sql_params<'js>(ctx: &Ctx<'js>, params: Opt<Value<'js>>) -> Result<PluginSqlParams> {
    let Some(val) = params.0 else {
        return Ok(PluginSqlParams::default());
    };
    if val.is_undefined() || val.is_null() {
        return Ok(PluginSqlParams::default());
    }
    if let Some(arr) = val.as_array() {
        let mut out = Vec::new();
        for item in arr.iter::<Value<'js>>() {
            out.push(js_val_to_sql_value(ctx, item?)?);
        }
        return Ok(PluginSqlParams::Positional(out));
    }
    if let Some(obj) = val.as_object() {
        let mut out = Vec::new();
        for entry in obj.props::<String, Value<'js>>() {
            let (k, v) = entry?;
            out.push((k, js_val_to_sql_value(ctx, v)?));
        }
        return Ok(PluginSqlParams::Named(out));
    }
    Err(Exception::throw_type(
        ctx,
        "SQL params must be an array (positional) or plain object (named)",
    ))
}

fn sql_value_to_js<'js>(ctx: &Ctx<'js>, val: &PluginSqlValue) -> Result<Value<'js>> {
    Ok(match val {
        PluginSqlValue::Null => Value::new_null(ctx.clone()),
        PluginSqlValue::Integer(n) => {
            if let Ok(i) = i32::try_from(*n) {
                Value::new_int(ctx.clone(), i)
            } else {
                Value::new_float(ctx.clone(), *n as f64)
            }
        }
        PluginSqlValue::Real(f) => Value::new_float(ctx.clone(), *f),
        PluginSqlValue::Text(s) => rquickjs::String::from_str(ctx.clone(), s)?.into_value(),
        PluginSqlValue::Blob(bytes) => bytes_to_js(ctx, bytes)?,
    })
}

/// Converts a columnar SQL result table into a JS array of row objects, interning each column
/// name into a QuickJS `Atom` once instead of re-hashing column strings on every cell.
fn sql_table_to_js<'js>(
    ctx: &Ctx<'js>,
    cols: &[String],
    rows: &[Vec<PluginSqlValue>],
) -> Result<Value<'js>> {
    let arr = Array::new(ctx.clone())?;
    if rows.is_empty() {
        return Ok(arr.into_value());
    }
    let mut atoms = Vec::with_capacity(cols.len());
    for col in cols {
        atoms.push(rquickjs::Atom::from_str(ctx.clone(), col)?);
    }
    for (row_idx, vals) in rows.iter().enumerate() {
        let obj = Object::new(ctx.clone())?;
        for (atom, val) in atoms.iter().zip(vals.iter()) {
            obj.set(atom.clone(), sql_value_to_js(ctx, val)?)?;
        }
        arr.set(row_idx, obj)?;
    }
    Ok(arr.into_value())
}

fn build_data_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    store: PluginStateStore,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    // floatsuite.data.dir()
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "dir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String> {
                st.data_dir_display(&tag.get())
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.data.dir: {e}")))
            })?,
        )?;
    }

    // floatsuite.data.exists(path)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "exists",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> Result<bool> {
                st.data_exists(&tag.get(), &path)
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.data.exists: {e}")))
            })?,
        )?;
    }

    // floatsuite.data.stat(path)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "stat",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<Value<'js>> {
                    match st
                        .data_stat(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.stat: {e}")))?
                    {
                        Some(stat) => {
                            let o = Object::new(ctx.clone())?;
                            o.set("exists", true)?;
                            o.set("isFile", stat.is_file)?;
                            o.set("isDir", stat.is_dir)?;
                            o.set("size", stat.size as f64)?;
                            o.set("modifiedAt", stat.modified_at_ms as f64)?;
                            Ok(o.into_value())
                        }
                        None => Ok(Value::new_null(ctx.clone())),
                    }
                },
            )?,
        )?;
    }

    // floatsuite.data.list(dir?)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "list",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, dir: Opt<String>| -> Result<Value<'js>> {
                    let rel = dir.0.unwrap_or_default();
                    let entries = st
                        .data_list(&tag.get(), &rel)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.list: {e}")))?;
                    let arr = Array::new(ctx.clone())?;
                    for (idx, item) in entries.into_iter().enumerate() {
                        let o = Object::new(ctx.clone())?;
                        o.set("name", item.name)?;
                        o.set("path", item.path)?;
                        o.set("isDir", item.is_dir)?;
                        o.set("size", item.size as f64)?;
                        o.set("modifiedAt", item.modified_at_ms as f64)?;
                        arr.set(idx, o)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    // floatsuite.data.mkdir(dir)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "mkdir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, dir: String| -> Result<bool> {
                tag.ensure_not_render("floatsuite.data.mkdir")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.data_mkdir(&tag.get(), &dir)
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.data.mkdir: {e}")))
            })?,
        )?;
    }

    // floatsuite.data.readText(path) & read(path)
    {
        let make_read = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<Value<'js>> {
                    match st
                        .data_read_text(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.readText: {e}")))?
                    {
                        Some(text) => Ok(rquickjs::String::from_str(ctx.clone(), &text)?.into_value()),
                        None => Ok(Value::new_null(ctx.clone())),
                    }
                },
            )
        };
        obj.set("readText", make_read(active_plugin.clone(), store.clone())?)?;
        obj.set("read", make_read(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.data.writeText(path, text) & write(path, text)
    {
        let make_write = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, text: String| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.data.writeText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    st.data_write_text(&tag.get(), &path, &text)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.writeText: {e}")))?;
                    Ok(true)
                },
            )
        };
        obj.set("writeText", make_write(active_plugin.clone(), store.clone())?)?;
        obj.set("write", make_write(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.data.appendText(path, text) & append(path, text)
    {
        let make_append = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, text: String| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.data.appendText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    st.data_append_text(&tag.get(), &path, &text)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.appendText: {e}")))?;
                    Ok(true)
                },
            )
        };
        obj.set("appendText", make_append(active_plugin.clone(), store.clone())?)?;
        obj.set("append", make_append(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.data.readBytes(path)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "readBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<Value<'js>> {
                    match st
                        .data_read_bytes(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.readBytes: {e}")))?
                    {
                        Some(bytes) => bytes_to_js(&ctx, &bytes),
                        None => Ok(Value::new_null(ctx.clone())),
                    }
                },
            )?,
        )?;
    }

    // floatsuite.data.writeBytes(path, bytes)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "writeBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, val: Value<'js>| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.data.writeBytes")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let bytes = value_to_bytes(&ctx, val)?;
                    st.data_write_bytes(&tag.get(), &path, &bytes)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.writeBytes: {e}")))?;
                    Ok(true)
                },
            )?,
        )?;
    }

    // floatsuite.data.remove(path) & delete(path)
    {
        let make_remove = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.data.remove")
                        .map_err(|e| throw_err(&ctx, e))?;
                    st.data_remove(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.remove: {e}")))
                },
            )
        };
        obj.set("remove", make_remove(active_plugin.clone(), store.clone())?)?;
        obj.set("delete", make_remove(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.data.clear()
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "clear",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool> {
                tag.ensure_not_render("floatsuite.data.clear")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.data_clear(&tag.get())
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.data.clear: {e}")))
            })?,
        )?;
    }

    // Internal per-plugin SQLite bridges wrapped by sdk_v2_js `floatsuite.data.sqlite(relPath)`
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "__sqliteExec",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      db_rel: String,
                      sql: String,
                      params: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    tag.ensure_not_render("floatsuite.data.sqlite.exec")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let bound = parse_sql_params(&ctx, params)?;
                    let res = st
                        .data_sqlite_exec(&tag.get(), &db_rel, &sql, &bound)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.sqlite.exec: {e}")))?;
                    let o = Object::new(ctx.clone())?;
                    o.set("changes", res.changes as f64)?;
                    o.set("lastInsertRowId", res.last_insert_rowid as f64)?;
                    Ok(o.into_value())
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "__sqliteQuery",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      db_rel: String,
                      sql: String,
                      params: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    let bound = parse_sql_params(&ctx, params)?;
                    let (cols, rows) = st
                        .data_sqlite_query_table(&tag.get(), &db_rel, &sql, &bound)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.sqlite.query: {e}")))?;
                    sql_table_to_js(&ctx, &cols, &rows)
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin;
        let st = store;
        obj.set(
            "__sqliteTables",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, db_rel: String| -> Result<Value<'js>> {
                    let tables = st
                        .data_sqlite_tables(&tag.get(), &db_rel)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.data.sqlite.tables: {e}")))?;
                    let arr = Array::new(ctx.clone())?;
                    for (i, name) in tables.into_iter().enumerate() {
                        arr.set(i, name)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    Ok(obj)
}

fn build_home_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    store: PluginStateStore,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    // floatsuite.home.dir() & root() — pure path calculation, safe inside render()
    for alias in ["dir", "root"] {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            alias,
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String> {
                st.home_dir_path(&tag.get())
                    .map(|p| p.display().to_string())
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.home.{alias}: {e}")))
            })?,
        )?;
    }

    // floatsuite.home.path(relPath?) — jailed absolute path inside ~/.floatsuite/plugin-home/<id>
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "path",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, rel: Opt<String>| -> Result<String> {
                    let rel_str = rel.0.unwrap_or_default();
                    st.home_resolve_path(&tag.get(), &rel_str)
                        .map(|p| p.display().to_string())
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.path: {e}")))
                },
            )?,
        )?;
    }

    // floatsuite.home.ensure() — creates ~/.floatsuite/plugin-home/<id> on disk if absent
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "ensure",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String> {
                tag.ensure_not_render("floatsuite.home.ensure")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.home_ensure_dir(&tag.get())
                    .map(|p| p.display().to_string())
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.home.ensure: {e}")))
            })?,
        )?;
    }

    // floatsuite.home.exists(path?)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "exists",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: Opt<String>| -> Result<bool> {
                    st.home_exists(&tag.get(), path.0.as_deref().unwrap_or(""))
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.exists: {e}")))
                },
            )?,
        )?;
    }

    // floatsuite.home.stat(path?)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "stat",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: Opt<String>| -> Result<Value<'js>> {
                    let rel = path.0.unwrap_or_default();
                    match st
                        .home_stat(&tag.get(), &rel)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.stat: {e}")))?
                    {
                        Some(stat) => {
                            let o = Object::new(ctx.clone())?;
                            o.set("exists", true)?;
                            o.set("isFile", stat.is_file)?;
                            o.set("isDir", stat.is_dir)?;
                            o.set("size", stat.size as f64)?;
                            o.set("modifiedAt", stat.modified_at_ms as f64)?;
                            if let Ok(abs) = st.home_resolve_path(&tag.get(), &rel) {
                                o.set("path", abs.display().to_string())?;
                            }
                            Ok(o.into_value())
                        }
                        None => Ok(Value::new_null(ctx.clone())),
                    }
                },
            )?,
        )?;
    }

    // floatsuite.home.list(dir?)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "list",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, dir: Opt<String>| -> Result<Value<'js>> {
                    let rel = dir.0.unwrap_or_default();
                    let entries = st
                        .home_list(&tag.get(), &rel)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.list: {e}")))?;
                    let arr = Array::new(ctx.clone())?;
                    for (idx, item) in entries.into_iter().enumerate() {
                        let o = Object::new(ctx.clone())?;
                        o.set("name", item.name)?;
                        o.set("path", item.path)?;
                        o.set("isDir", item.is_dir)?;
                        o.set("size", item.size as f64)?;
                        o.set("modifiedAt", item.modified_at_ms as f64)?;
                        arr.set(idx, o)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    // floatsuite.home.mkdir(dir)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "mkdir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, dir: String| -> Result<bool> {
                tag.ensure_not_render("floatsuite.home.mkdir")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.home_mkdir(&tag.get(), &dir)
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.home.mkdir: {e}")))
            })?,
        )?;
    }

    // floatsuite.home.readText(path) & read(path)
    {
        let make_read = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<Value<'js>> {
                    match st
                        .home_read_text(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.readText: {e}")))?
                    {
                        Some(text) => Ok(rquickjs::String::from_str(ctx.clone(), &text)?.into_value()),
                        None => Ok(Value::new_null(ctx.clone())),
                    }
                },
            )
        };
        obj.set("readText", make_read(active_plugin.clone(), store.clone())?)?;
        obj.set("read", make_read(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.home.writeText(path, text) & write(path, text)
    {
        let make_write = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, text: String| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.home.writeText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    st.home_write_text(&tag.get(), &path, &text)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.writeText: {e}")))?;
                    Ok(true)
                },
            )
        };
        obj.set("writeText", make_write(active_plugin.clone(), store.clone())?)?;
        obj.set("write", make_write(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.home.appendText(path, text) & append(path, text)
    {
        let make_append = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, text: String| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.home.appendText")
                        .map_err(|e| throw_err(&ctx, e))?;
                    st.home_append_text(&tag.get(), &path, &text)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.appendText: {e}")))?;
                    Ok(true)
                },
            )
        };
        obj.set("appendText", make_append(active_plugin.clone(), store.clone())?)?;
        obj.set("append", make_append(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.home.readBytes(path)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "readBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<Value<'js>> {
                    match st
                        .home_read_bytes(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.readBytes: {e}")))?
                    {
                        Some(bytes) => bytes_to_js(&ctx, &bytes),
                        None => Ok(Value::new_null(ctx.clone())),
                    }
                },
            )?,
        )?;
    }

    // floatsuite.home.writeBytes(path, bytes)
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "writeBytes",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, val: Value<'js>| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.home.writeBytes")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let bytes = value_to_bytes(&ctx, val)?;
                    st.home_write_bytes(&tag.get(), &path, &bytes)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.writeBytes: {e}")))?;
                    Ok(true)
                },
            )?,
        )?;
    }

    // floatsuite.home.remove(path) & delete(path)
    {
        let make_remove = |tag: ActivePluginTag, st: PluginStateStore| {
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String| -> Result<bool> {
                    tag.ensure_not_render("floatsuite.home.remove")
                        .map_err(|e| throw_err(&ctx, e))?;
                    st.home_remove(&tag.get(), &path)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.remove: {e}")))
                },
            )
        };
        obj.set("remove", make_remove(active_plugin.clone(), store.clone())?)?;
        obj.set("delete", make_remove(active_plugin.clone(), store.clone())?)?;
    }

    // floatsuite.home.clear()
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "clear",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool> {
                tag.ensure_not_render("floatsuite.home.clear")
                    .map_err(|e| throw_err(&ctx, e))?;
                st.home_clear(&tag.get())
                    .map_err(|e| throw_err(&ctx, format!("floatsuite.home.clear: {e}")))
            })?,
        )?;
    }

    // Internal cross-workspace SQLite bridges wrapped by sdk_v2_js `floatsuite.home.sqlite(relPath)`
    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "__sqliteExec",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      db_rel: String,
                      sql: String,
                      params: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    tag.ensure_not_render("floatsuite.home.sqlite.exec")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let bound = parse_sql_params(&ctx, params)?;
                    let res = st
                        .home_sqlite_exec(&tag.get(), &db_rel, &sql, &bound)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.sqlite.exec: {e}")))?;
                    let o = Object::new(ctx.clone())?;
                    o.set("changes", res.changes as f64)?;
                    o.set("lastInsertRowId", res.last_insert_rowid as f64)?;
                    Ok(o.into_value())
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin.clone();
        let st = store.clone();
        obj.set(
            "__sqliteQuery",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      db_rel: String,
                      sql: String,
                      params: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    let bound = parse_sql_params(&ctx, params)?;
                    let (cols, rows) = st
                        .home_sqlite_query_table(&tag.get(), &db_rel, &sql, &bound)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.sqlite.query: {e}")))?;
                    sql_table_to_js(&ctx, &cols, &rows)
                },
            )?,
        )?;
    }

    {
        let tag = active_plugin;
        let st = store;
        obj.set(
            "__sqliteTables",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, db_rel: String| -> Result<Value<'js>> {
                    let tables = st
                        .home_sqlite_tables(&tag.get(), &db_rel)
                        .map_err(|e| throw_err(&ctx, format!("floatsuite.home.sqlite.tables: {e}")))?;
                    let arr = Array::new(ctx.clone())?;
                    for (i, name) in tables.into_iter().enumerate() {
                        arr.set(i, name)?;
                    }
                    Ok(arr.into_value())
                },
            )?,
        )?;
    }

    Ok(obj)
}

fn build_crypto_obj<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    obj.set(
        "md5",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Md5::digest(&data)))
        })?,
    )?;
    obj.set(
        "md5Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Md5::digest(&data))
        })?,
    )?;
    obj.set(
        "sha1",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sha1::digest(&data)))
        })?,
    )?;
    obj.set(
        "sha1Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sha1::digest(&data))
        })?,
    )?;
    obj.set(
        "sha256",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sha256::digest(&data)))
        })?,
    )?;
    obj.set(
        "sha256Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sha256::digest(&data))
        })?,
    )?;
    obj.set(
        "sha512",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(Sha512::digest(&data)))
        })?,
    )?;
    obj.set(
        "sha512Bytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            bytes_to_js(&ctx, &Sha512::digest(&data))
        })?,
    )?;

    obj.set(
        "hmacSha1",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                let k = value_to_bytes(&ctx, key)?;
                let d = value_to_bytes(&ctx, data)?;
                let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("hmacSha1 key error: {e}")))?;
                mac.update(&d);
                Ok(hex::encode(mac.finalize().into_bytes()))
            },
        )?,
    )?;
    obj.set(
        "hmacSha256",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                let k = value_to_bytes(&ctx, key)?;
                let d = value_to_bytes(&ctx, data)?;
                let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("hmacSha256 key error: {e}")))?;
                mac.update(&d);
                Ok(hex::encode(mac.finalize().into_bytes()))
            },
        )?,
    )?;
    obj.set(
        "hmacSha512",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, data: Value<'js>| -> Result<String> {
                let k = value_to_bytes(&ctx, key)?;
                let d = value_to_bytes(&ctx, data)?;
                let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(&k)
                    .map_err(|e| throw_err(&ctx, format!("hmacSha512 key error: {e}")))?;
                mac.update(&d);
                Ok(hex::encode(mac.finalize().into_bytes()))
            },
        )?,
    )?;

    obj.set(
        "aesCbcEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let p = value_to_bytes(&ctx, plain)?;
                let out = aes_cbc_encrypt(&k, &iv_b, &p).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesCbcDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, iv: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let iv_b = value_to_bytes(&ctx, iv)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let out = aes_cbc_decrypt(&k, &iv_b, &c).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesEcbEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, plain: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let p = value_to_bytes(&ctx, plain)?;
                let out = aes_ecb_encrypt(&k, &p).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesEcbDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: Value<'js>, cipher: Value<'js>| -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let out = aes_ecb_decrypt(&k, &c).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesGcmEncrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             key: Value<'js>,
             nonce: Value<'js>,
             plain: Value<'js>,
             aad: Opt<Value<'js>>|
             -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let n = value_to_bytes(&ctx, nonce)?;
                let p = value_to_bytes(&ctx, plain)?;
                let a = match aad.0 {
                    Some(v) if !v.is_null() && !v.is_undefined() => value_to_bytes(&ctx, v)?,
                    _ => Vec::new(),
                };
                let out = aes_gcm_encrypt(&k, &n, &p, &a).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "aesGcmDecrypt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             key: Value<'js>,
             nonce: Value<'js>,
             cipher: Value<'js>,
             aad: Opt<Value<'js>>|
             -> Result<Value<'js>> {
                let k = value_to_bytes(&ctx, key)?;
                let n = value_to_bytes(&ctx, nonce)?;
                let c = value_to_bytes(&ctx, cipher)?;
                let a = match aad.0 {
                    Some(v) if !v.is_null() && !v.is_undefined() => value_to_bytes(&ctx, v)?,
                    _ => Vec::new(),
                };
                let out = aes_gcm_decrypt(&k, &n, &c, &a).map_err(|e| throw_err(&ctx, e))?;
                bytes_to_js(&ctx, &out)
            },
        )?,
    )?;
    obj.set(
        "randomBytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, len: usize| -> Result<Value<'js>> {
            if len > MAX_RANDOM_BYTES {
                return Err(throw_err(
                    &ctx,
                    format!("randomBytes length {len} exceeds maximum {MAX_RANDOM_BYTES}"),
                ));
            }
            let mut buf = vec![0u8; len];
            rand::rng().fill_bytes(&mut buf);
            bytes_to_js(&ctx, &buf)
        })?,
    )?;

    Ok(obj)
}

fn build_encoding_obj<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    obj.set(
        "base64Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(B64_STD.encode(data))
        })?,
    )?;
    obj.set(
        "base64Decode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
            let decoded = B64_STD
                .decode(cleaned)
                .map_err(|e| throw_err(&ctx, format!("base64Decode error: {e}")))?;
            bytes_to_js(&ctx, &decoded)
        })?,
    )?;
    obj.set(
        "base64UrlEncode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(B64_URL.encode(data))
        })?,
    )?;
    obj.set(
        "base64UrlDecode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            let cleaned: String = input
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '=')
                .collect();
            let decoded = B64_URL
                .decode(cleaned)
                .map_err(|e| throw_err(&ctx, format!("base64UrlDecode error: {e}")))?;
            bytes_to_js(&ctx, &decoded)
        })?,
    )?;
    obj.set(
        "hexEncode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(hex::encode(data))
        })?,
    )?;
    obj.set(
        "hexDecode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
            let decoded = hex::decode(cleaned)
                .map_err(|e| throw_err(&ctx, format!("hexDecode error: {e}")))?;
            bytes_to_js(&ctx, &decoded)
        })?,
    )?;
    obj.set(
        "urlEncode",
        Function::new(ctx.clone(), |input: String| -> String {
            percent_encode(&input)
        })?,
    )?;
    obj.set(
        "urlDecode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<String> {
            percent_decode(&input).map_err(|e| throw_err(&ctx, e))
        })?,
    )?;
    obj.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: String| -> Result<Value<'js>> {
            bytes_to_js(&ctx, input.as_bytes())
        })?,
    )?;
    obj.set(
        "utf8Decode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<String> {
            let data = value_to_bytes(&ctx, val)?;
            Ok(String::from_utf8_lossy(&data).into_owned())
        })?,
    )?;

    Ok(obj)
}

fn build_compress_obj<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    obj.set(
        "gzipCompress",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&data)
                .map_err(|e| throw_err(&ctx, format!("gzipCompress error: {e}")))?;
            let out = enc
                .finish()
                .map_err(|e| throw_err(&ctx, format!("gzipCompress finish error: {e}")))?;
            bytes_to_js(&ctx, &out)
        })?,
    )?;
    obj.set(
        "gzipDecompress",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
            let data = value_to_bytes(&ctx, val)?;
            let dec = GzDecoder::new(data.as_slice());
            let mut out = Vec::new();
            let mut limited = dec.take((MAX_GZIP_DECOMPRESS_BYTES + 1) as u64);
            limited
                .read_to_end(&mut out)
                .map_err(|e| throw_err(&ctx, format!("gzipDecompress error: {e}")))?;
            if out.len() > MAX_GZIP_DECOMPRESS_BYTES {
                return Err(throw_err(
                    &ctx,
                    format!("gzipDecompress exceeded {MAX_GZIP_DECOMPRESS_BYTES} byte limit"),
                ));
            }
            bytes_to_js(&ctx, &out)
        })?,
    )?;

    Ok(obj)
}

fn build_log_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    log_sink: LogSink,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    let install = |level: PluginLogLevel, name: &str| -> Result<()> {
        let tag = active_plugin.clone();
        let sink = Arc::clone(&log_sink);
        obj.set(
            name,
            Function::new(ctx.clone(), move |msg: String| {
                let id = tag.get();
                sink(&id, level, msg);
            })?,
        )?;
        Ok(())
    };

    install(PluginLogLevel::Info, "info")?;
    install(PluginLogLevel::Warn, "warn")?;
    install(PluginLogLevel::Error, "error")?;
    Ok(obj)
}

fn aes_cbc_encrypt(key: &[u8], iv: &[u8], plain: &[u8]) -> std::result::Result<Vec<u8>, String> {
    if iv.len() != 16 {
        return Err(format!("aesCbcEncrypt requires 16-byte IV, got {}", iv.len()));
    }
    match key.len() {
        16 => Ok(cbc::Encryptor::<Aes128>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        24 => Ok(cbc::Encryptor::<Aes192>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        32 => Ok(cbc::Encryptor::<Aes256>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], cipher: &[u8]) -> std::result::Result<Vec<u8>, String> {
    if iv.len() != 16 {
        return Err(format!("aesCbcDecrypt requires 16-byte IV, got {}", iv.len()));
    }
    match key.len() {
        16 => cbc::Decryptor::<Aes128>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesCbcDecrypt padding error: {e}")),
        24 => cbc::Decryptor::<Aes192>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesCbcDecrypt padding error: {e}")),
        32 => cbc::Decryptor::<Aes256>::new_from_slices(key, iv)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesCbcDecrypt padding error: {e}")),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_ecb_encrypt(key: &[u8], plain: &[u8]) -> std::result::Result<Vec<u8>, String> {
    match key.len() {
        16 => Ok(ecb::Encryptor::<Aes128>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        24 => Ok(ecb::Encryptor::<Aes192>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        32 => Ok(ecb::Encryptor::<Aes256>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt_padded_vec_mut::<Pkcs7>(plain)),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_ecb_decrypt(key: &[u8], cipher: &[u8]) -> std::result::Result<Vec<u8>, String> {
    match key.len() {
        16 => ecb::Decryptor::<Aes128>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesEcbDecrypt padding error: {e}")),
        24 => ecb::Decryptor::<Aes192>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesEcbDecrypt padding error: {e}")),
        32 => ecb::Decryptor::<Aes256>::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt_padded_vec_mut::<Pkcs7>(cipher)
            .map_err(|e| format!("aesEcbDecrypt padding error: {e}")),
        n => Err(format!("AES key must be 16, 24, or 32 bytes, got {n}")),
    }
}

fn aes_gcm_encrypt(
    key: &[u8],
    nonce: &[u8],
    plain: &[u8],
    aad: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!(
            "aesGcmEncrypt requires 12-byte nonce, got {}",
            nonce.len()
        ));
    }
    let nonce_arr = Nonce::from_slice(nonce);
    let payload = Payload { msg: plain, aad };
    match key.len() {
        16 => Aes128Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt(nonce_arr, payload)
            .map_err(|e| format!("aesGcmEncrypt failed: {e}")),
        32 => Aes256Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .encrypt(nonce_arr, payload)
            .map_err(|e| format!("aesGcmEncrypt failed: {e}")),
        n => Err(format!("AES-GCM key must be 16 or 32 bytes, got {n}")),
    }
}

fn aes_gcm_decrypt(
    key: &[u8],
    nonce: &[u8],
    cipher: &[u8],
    aad: &[u8],
) -> std::result::Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!(
            "aesGcmDecrypt requires 12-byte nonce, got {}",
            nonce.len()
        ));
    }
    let nonce_arr = Nonce::from_slice(nonce);
    let payload = Payload { msg: cipher, aad };
    match key.len() {
        16 => Aes128Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt(nonce_arr, payload)
            .map_err(|_| "aesGcmDecrypt authentication failed".to_string()),
        32 => Aes256Gcm::new_from_slice(key)
            .map_err(|e| e.to_string())?
            .decrypt(nonce_arr, payload)
            .map_err(|_| "aesGcmDecrypt authentication failed".to_string()),
        n => Err(format!("AES-GCM key must be 16 or 32 bytes, got {n}")),
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn percent_decode(input: &str) -> std::result::Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_nibble(bytes[i + 1])
                    .ok_or_else(|| format!("invalid percent-encoding at offset {i}"))?;
                let lo = hex_nibble(bytes[i + 2])
                    .ok_or_else(|| format!("invalid percent-encoding at offset {i}"))?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'%' => return Err(format!("truncated percent-encoding at offset {i}")),
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rquickjs::{Context, Runtime};

    #[test]
    fn crypto_encoding_compress_roundtrips() {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let logs_ref = Arc::clone(&logs);
        let sink: LogSink = Arc::new(move |id, _lvl, msg| {
            logs_ref.lock().expect("lock").push(format!("{id}:{msg}"));
        });
        let tag = ActivePluginTag::default();
        tag.begin("crypto-test", HookKind::Event, 5_000, None);

        let tmp_data = tempfile::tempdir().expect("temp data");
        ctx.with(|ctx| {
            let store = PluginStateStore::new();
            store.attach_workspace_data_dir(Some(tmp_data.path().to_path_buf()));
            install_host_api(&ctx, tag, sink, store).expect("install host api");
            let ok: bool = ctx
                .eval(
                    r#"
                    (() => {
                        if (fs.crypto.md5("hello") !== "5d41402abc4b2a76b9719d911017c592") throw new Error("md5");
                        if (fs.crypto.sha1("hello") !== "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d") throw new Error("sha1");
                        if (fs.crypto.sha256("hello") !== "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824") throw new Error("sha256");
                        if (fs.crypto.hmacSha256("key", "The quick brown fox jumps over the lazy dog") !== "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8") throw new Error("hmac");

                        const key16 = "0123456789abcdef";
                        const iv16 = "fedcba9876543210";
                        const cbc = fs.crypto.aesCbcEncrypt(key16, iv16, "FloatSuite!");
                        if (fs.encoding.utf8Decode(fs.crypto.aesCbcDecrypt(key16, iv16, cbc)) !== "FloatSuite!") throw new Error("cbc");

                        const ecb = fs.crypto.aesEcbEncrypt(key16, "secret-block");
                        if (fs.encoding.utf8Decode(fs.crypto.aesEcbDecrypt(key16, ecb)) !== "secret-block") throw new Error("ecb");

                        const nonce12 = "123456789012";
                        const gcm = fs.crypto.aesGcmEncrypt(key16, nonce12, "gcm-msg", "aad-1");
                        if (fs.encoding.utf8Decode(fs.crypto.aesGcmDecrypt(key16, nonce12, gcm, "aad-1")) !== "gcm-msg") throw new Error("gcm");

                        if (fs.crypto.randomBytes(16).length !== 16) throw new Error("rand");

                        const b64 = fs.encoding.base64Encode("a+b/c=");
                        if (fs.encoding.utf8Decode(fs.encoding.base64Decode(b64)) !== "a+b/c=") throw new Error("b64");
                        const b64u = fs.encoding.base64UrlEncode("hello?world");
                        if (fs.encoding.utf8Decode(fs.encoding.base64UrlDecode(b64u)) !== "hello?world") throw new Error("b64u");
                        const hx = fs.encoding.hexEncode("AB");
                        if (hx !== "4142" || fs.encoding.utf8Decode(fs.encoding.hexDecode(hx)) !== "AB") throw new Error("hex");
                        const enc = fs.encoding.urlEncode("a b&c=1");
                        if (fs.encoding.urlDecode(enc) !== "a b&c=1") throw new Error("url");

                        const gz = fs.compress.gzipCompress("hello gzip ".repeat(20));
                        if (fs.encoding.utf8Decode(fs.compress.gzipDecompress(gz)) !== "hello gzip ".repeat(20)) throw new Error("gzip");

                        // floatsuite.data JSON/JSONL roundtrip
                        if (floatsuite.data.readJson("missing.json", 42) !== 42) throw new Error("data default");
                        floatsuite.data.writeJson("cfg.json", { enabled: true, tag: "shiro" });
                        if (floatsuite.data.readJson("cfg.json").tag !== "shiro") throw new Error("data json");
                        floatsuite.data.appendJsonl("hits.jsonl", { n: 1 });
                        floatsuite.data.appendJsonl("hits.jsonl", { n: 2 });
                        floatsuite.data.appendJsonl("hits.jsonl", { n: 3 });
                        const hits = floatsuite.data.readJsonl("hits.jsonl", { reverse: true, limit: 2 });
                        if (hits.length !== 2 || hits[0].n !== 3 || hits[1].n !== 2) throw new Error("data jsonl");
                        if (!floatsuite.data.remove("cfg.json")) throw new Error("data remove");

                        fs.log.info("all-ok");
                        return true;
                    })()
                "#,
                )
                .expect("eval crypto test");
            assert!(ok);
        });

        assert_eq!(logs.lock().expect("lock").as_slice(), &["crypto-test:all-ok"]);
    }

    #[test]
    fn active_invocation_context_clamps_timeout_and_blocks_render_side_effects() {
        let inv = ActiveInvocationContext::default();
        let cancel = Arc::new(AtomicBool::new(false));
        inv.begin("p1", HookKind::Render, 120, Some(Arc::clone(&cancel)));
        assert_eq!(inv.get(), "p1");
        assert_eq!(inv.hook_kind(), HookKind::Render);
        assert!(
            inv.ensure_not_render("fs.http.get")
                .expect_err("render must block fs.http.get")
                .contains("cannot be called inside render()")
        );
        let rem = inv.remaining_timeout(10_000).expect("clamped timeout");
        assert!(rem <= Duration::from_millis(120));

        inv.set_hook_phase(HookKind::Event, 5_000);
        assert!(inv.ensure_not_render("fs.http.get").is_ok());

        cancel.store(true, Ordering::Release);
        assert!(inv.is_cancelled());
        assert!(inv.remaining_timeout(1000).is_err());
        inv.end();
    }

    #[test]
    fn history_clipboard_notify_repeater_and_terminal_host_apis_work_and_guard_render() {
        use floatsuite_core::storage::{HistoryStore, NewHistoryEntry};

        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(HistoryStore::open(&dir.path().join("h.db")).expect("history"));
        let inserted = history
            .insert(NewHistoryEntry {
                timestamp_ms: 1_700_000_000_000,
                scheme: "https".to_owned(),
                host: "shiro.local".to_owned(),
                port: 443,
                method: "GET".to_owned(),
                path: "/login".to_owned(),
                query: "a=1".to_owned(),
                status_code: 200,
                mime_type: "text/html".to_owned(),
                duration_ms: 15,
                tls: true,
                edited: false,
                truncated: false,
                tags: vec!["seed".to_owned()],
                note: String::new(),
                request_raw: b"GET /login?a=1 HTTP/1.1\r\nHost: shiro.local\r\n\r\n".to_vec(),
                response_raw: b"HTTP/1.1 200 OK\r\nSet-Cookie: rememberMe=deleteMe\r\n\r\nhello"
                    .to_vec(),
                response_content_encoding: None,
            })
            .expect("insert");

        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_ref = Arc::clone(&events);
        let state = PluginStateStore::new();
        state.attach_history_store(Some(Arc::clone(&history)));
        state.set_clipboard_provider(Arc::new(MemoryClipboardProvider::new(Some(
            "initial".to_owned(),
        ))));
        state.set_host_event_sink(Some(Arc::new(move |ev| {
            ev_ref.lock().expect("lock").push(ev);
        })));

        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("host-test", HookKind::Event, 5_000, None);
        let sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink.clone(), state.clone()).expect("install");
            let ok: bool = c
                .eval(format!(
                    r#"(function() {{
                        if (fs.history.count() !== 1) throw new Error("count");
                        const rows = fs.history.query({{ host: "shiro" }});
                        if (rows.length !== 1 || rows[0].id !== {id}) throw new Error("query");
                        const detail = fs.history.get({id});
                        if (!detail || detail.response.body !== "hello") throw new Error("get");
                        if (!fs.history.addTag({id}, "shiro")) throw new Error("addTag");
                        if (!fs.history.setNote({id}, "verified")) throw new Error("setNote");
                        const d2 = fs.history.get({id});
                        if (!d2.tags.includes("shiro") || d2.note !== "verified") throw new Error("after tag/note");

                        if (fs.clipboard.read() !== "initial") throw new Error("clip read");
                        fs.clipboard.write("updated-clip");
                        if (fs.clipboard.read() !== "updated-clip") throw new Error("clip write");

                        fs.notify("found shiro", "success");
                        fs.repeater.open({{ scheme: "https", host: "shiro.local", port: 443, path: "/login" }});
                        fs.terminal.run("echo test", {{ execute: true }});
                        return true;
                    }})()"#,
                    id = inserted.id
                ))
                .expect("eval host apis");
            assert!(ok);

            // Switch to Render phase -> side-effecting calls and clipboard.read must throw
            inv.set_hook_phase(HookKind::Render, 500);
            for call in [
                r#"fs.notify("x")"#,
                r#"fs.clipboard.read()"#,
                r#"fs.clipboard.write("x")"#,
                r#"floatsuite.data.writeText("a.txt", "1")"#,
                r#"floatsuite.data.appendText("a.txt", "2")"#,
                r#"floatsuite.data.writeBytes("a.bin", "1")"#,
                r#"floatsuite.data.mkdir("sub")"#,
                r#"floatsuite.data.remove("a.txt")"#,
                r#"floatsuite.data.clear()"#,
                r#"floatsuite.data.sqlite("t.db").exec("CREATE TABLE t (id INTEGER)")"#,
                r#"fs.repeater.open({host:"a"})"#,
                r#"fs.terminal.run("ls")"#,
            ] {
                assert!(
                    c.eval::<Value, _>(call).is_err(),
                    "render() must reject {call}"
                );
                let _ = c.catch();
            }

            // Switch to Search phase -> mutations must report onSearch() read-only error
            inv.set_hook_phase(HookKind::Search, 250);
            assert!(
                c.eval::<Value, _>(r#"floatsuite.data.writeText("a.txt", "1")"#)
                    .is_err()
            );
            let search_err = format!("{:?}", c.catch());
            assert!(
                search_err.contains("onSearch()"),
                "expected onSearch() error message, got: {search_err}"
            );

            // Global floatsuite/fs bindings & nested APIs are frozen against tampering
            let frozen_ok: bool = c
                .eval(
                    r#"(function() {
                        if (!Object.isFrozen(globalThis.floatsuite)) return false;
                        if (!Object.isFrozen(globalThis.floatsuite.data)) return false;
                        if (globalThis.floatsuite.state !== undefined) return false;
                        if (globalThis.floatsuite.records !== undefined) return false;
                        if (globalThis.floatsuite.db !== undefined) return false;
                        try { globalThis.floatsuite.data.readText = () => "hacked"; } catch (_) {}
                        try { globalThis.floatsuite = {}; } catch (_) {}
                        return typeof globalThis.floatsuite.data.readText === "function"
                            && globalThis.floatsuite.data.dir() !== "hacked";
                    })()"#,
                )
                .expect("eval freeze check");
            assert!(frozen_ok, "globalThis.floatsuite/fs must be frozen");
        });

        let emitted = events.lock().expect("lock");
        assert!(emitted.iter().any(|e| matches!(e, PluginHostEvent::Notify { message, .. } if message == "found shiro")));
        assert!(
            !emitted
                .iter()
                .any(|e| matches!(e, PluginHostEvent::CopyClipboard { .. })),
            "fs.clipboard.write must not double-write via CopyClipboard host event"
        );
        assert!(emitted.iter().any(|e| matches!(e, PluginHostEvent::OpenRepeater(_))));
        assert!(emitted.iter().any(|e| matches!(e, PluginHostEvent::RunTerminal(_))));
        assert!(emitted.iter().any(|e| matches!(e, PluginHostEvent::HistoryChanged)));
    }

    #[test]
    fn fs_notice_api_pushes_updates_dismisses_clears_and_blocks_in_render() {
        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.set("shiro-detect");
        inv.set_hook_phase(HookKind::Event, 1_000);

        let state = PluginStateStore::default();
        let events: Arc<Mutex<Vec<PluginHostEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        state.set_host_event_sink(Some(Arc::new(move |ev| {
            events_sink.lock().expect("lock").push(ev);
        })));

        let sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink.clone(), state.clone()).expect("install");
            let key: String = c
                .eval(
                    r#"(function() {
                        const k = fs.notice.push({
                            key: "shiro-scan",
                            title: "发现 Shiro 默认密钥",
                            message: "target.local 可解密",
                            tone: "danger",
                            sticky: true,
                            progress: 0.5,
                            badge: "2",
                            actions: [
                                { id: "open-probe", label: "发到 Repeater", variant: "primary", payload: { host: "target.local" } }
                            ]
                        });
                        fs.notice.update(k, { message: "已完成验证", progress: 1.0, badge: "3", reopenPopup: true });
                        fs.notice.dismiss(k);
                        fs.notice.clear();
                        floatsuite.badge.set(7);
                        floatsuite.badge.set({ text: "3", tone: "warning" });
                        floatsuite.badge.clear();
                        return k;
                    })()"#,
                )
                .expect("eval fs.notice");
            assert_eq!(key, "shiro-scan");

            inv.set_hook_phase(HookKind::Render, 500);
            for call in [
                r#"fs.notice.push("x")"#,
                r#"fs.notice.update("k", { message: "y" })"#,
                r#"fs.notice.dismiss("k")"#,
                r#"fs.notice.clear()"#,
                r#"floatsuite.badge.set(1)"#,
                r#"floatsuite.badge.clear()"#,
            ] {
                assert!(
                    c.eval::<Value, _>(call).is_err(),
                    "render() must reject {call}"
                );
                let _ = c.catch();
            }
        });

        let emitted = events.lock().expect("lock");
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticePush { plugin_id, spec }
                if plugin_id == "shiro-detect"
                    && spec.key.as_deref() == Some("shiro-scan")
                    && spec.title.as_deref() == Some("发现 Shiro 默认密钥")
                    && spec.sticky
                    && spec.badge.as_deref() == Some("2")
                    && spec.actions.len() == 1
                    && spec.actions[0].id == "open-probe"
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeUpdate { plugin_id, key, patch }
                if plugin_id == "shiro-detect"
                    && key == "shiro-scan"
                    && patch.badge.as_deref() == Some("3")
                    && patch.reopen_popup
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeDismiss { plugin_id, key }
                if plugin_id == "shiro-detect" && key == "shiro-scan"
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeClear { plugin_id } if plugin_id == "shiro-detect"
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::SetBadge { plugin_id, badge: Some(b) }
                if plugin_id == "shiro-detect" && b.text == "7" && b.tone == PluginUiTone::Accent
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::SetBadge { plugin_id, badge: Some(b) }
                if plugin_id == "shiro-detect" && b.text == "3" && b.tone == PluginUiTone::Warning
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::SetBadge { plugin_id, badge: None }
                if plugin_id == "shiro-detect"
        )));
    }

    #[test]
    fn fs_notice_and_notify_parse_onclick_navigation_targets() {
        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.set("vuln-scan");
        inv.set_hook_phase(HookKind::Event, 1_000);

        let state = PluginStateStore::default();
        let events: Arc<Mutex<Vec<PluginHostEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        state.set_host_event_sink(Some(Arc::new(move |ev| {
            events_sink.lock().expect("lock").push(ev);
        })));

        let sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink.clone(), state.clone()).expect("install");
            c.eval::<(), _>(
                r#"(function() {
                    fs.notice.push({
                        key: "k-plugin",
                        title: "漏洞发现",
                        message: "Shiro rememberMe",
                        onClick: { type: "plugin", event: "focus-finding", payload: { id: "f-1" } },
                        actions: [
                            { label: "看流量", target: { type: "history", id: 42, search: "login" } }
                        ]
                    });
                    fs.notice.update("k-plugin", {
                        onClick: { type: "file", path: ".floatsuite/requests/001.http" }
                    });
                    fs.notice.update("k-plugin", { onClick: null });
                    fs.notice.push({
                        key: "k-none",
                        message: "不可点击",
                        onClick: false
                    });
                    fs.notify("直达代理", "warning", { onClick: "proxy" });
                    fs.notify("直达设置", "info", { type: "settings", section: "ai" });
                })()"#,
            )
            .expect("eval notice targets");
        });

        let emitted = events.lock().expect("lock");
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticePush { plugin_id, spec }
                if plugin_id == "vuln-scan"
                    && spec.key.as_deref() == Some("k-plugin")
                    && matches!(
                        &spec.on_click,
                        Some(PluginNoticeTarget::Plugin { plugin_id: None, event: Some(ev), payload })
                            if ev == "focus-finding" && payload["id"] == "f-1"
                    )
                    && spec.actions.len() == 1
                    && matches!(
                        &spec.actions[0].target,
                        Some(PluginNoticeTarget::History { id: Some(42), search: Some(s), .. })
                            if s == "login"
                    )
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeUpdate { key, patch, .. }
                if key == "k-plugin"
                    && matches!(
                        &patch.on_click,
                        Some(PluginNoticeTarget::File { path }) if path == ".floatsuite/requests/001.http"
                    )
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeUpdate { key, patch, .. }
                if key == "k-plugin" && patch.clear_on_click
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticePush { spec, .. }
                if spec.key.as_deref() == Some("k-none")
                    && matches!(spec.on_click, Some(PluginNoticeTarget::None))
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticePush { spec, .. }
                if spec.message == "直达代理"
                    && spec.tone == PluginUiTone::Warning
                    && matches!(spec.on_click, Some(PluginNoticeTarget::Proxy))
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticePush { spec, .. }
                if spec.message == "直达设置"
                    && matches!(
                        &spec.on_click,
                        Some(PluginNoticeTarget::Settings { section: Some(sec) }) if sec == "ai"
                    )
        )));
    }

    #[cfg(unix)]
    #[test]
    fn bundle_sandbox_rejects_dangling_and_entry_alias_symlinks() {
        use std::os::unix::fs::symlink;

        let outer = tempfile::tempdir().expect("outer");
        let bundle = outer.path().join("demo.plugin");
        fs::create_dir_all(bundle.join("sub")).expect("mkdir");
        fs::write(bundle.join("index.js"), "export const manifest = { id: 'demo' };").expect("entry");
        fs::write(bundle.join("allowed.txt"), "ok").expect("allowed");

        let outside_nonexistent = outer.path().join("pwned.txt");
        let outside_dir = outer.path().join("outside_dir");
        fs::create_dir_all(&outside_dir).expect("mkdir outside");

        symlink(&outside_nonexistent, bundle.join("dangling_out")).expect("dangling symlink");
        symlink(&outside_dir, bundle.join("ext_dir")).expect("ext dir symlink");
        symlink(bundle.join("index.js"), bundle.join("alias_entry")).expect("alias symlink");
        symlink("../index.js", bundle.join("sub/rel_entry")).expect("rel alias symlink");
        symlink("allowed.txt", bundle.join("internal_ok")).expect("internal ok symlink");

        let store = PluginStateStore::new();
        store.set_bundle_root("demo", Some(bundle.clone()));

        assert!(
            store.bundle_write_bytes("demo", "dangling_out", b"pwn").is_err(),
            "dangling symlink write must be rejected"
        );
        assert!(!outside_nonexistent.exists(), "must not create file outside bundle");

        assert!(
            store.bundle_write_bytes("demo", "ext_dir/escape.txt", b"pwn").is_err(),
            "external dir symlink write must be rejected"
        );
        assert!(!outside_dir.join("escape.txt").exists());

        assert!(
            store.bundle_write_bytes("demo", "alias_entry", b"hijacked").is_err(),
            "direct internal symlink to index.js must be blocked"
        );
        assert!(
            store.bundle_write_bytes("demo", "sub/rel_entry", b"hijacked").is_err(),
            "relative internal symlink to index.js must be blocked"
        );
        assert!(
            fs::read_to_string(bundle.join("index.js"))
                .unwrap()
                .contains("manifest")
        );

        // Internal symlink to a normal file inside the bundle remains allowed.
        store
            .bundle_write_bytes("demo", "internal_ok", b"updated")
            .expect("internal non-entry symlink allowed");
        assert_eq!(fs::read_to_string(bundle.join("allowed.txt")).unwrap(), "updated");
    }

    #[test]
    fn floatsuite_data_api_supports_files_json_jsonl_sqlite_and_workspace_isolation() {
        let dir_a = tempfile::tempdir().expect("ws a");
        let dir_b = tempfile::tempdir().expect("ws b");
        let data_a = dir_a.path().join(".floatsuite/data");
        let data_b = dir_b.path().join(".floatsuite/data");

        let store = PluginStateStore::new();
        store.attach_workspace_data_dir(Some(data_a.clone()));

        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("fp-demo", HookKind::Event, 5_000, None);
        let sink: LogSink = Arc::new(|_, _, _| {});

        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink, store.clone()).expect("install");
            let ok: bool = c
                .eval(
                    r#"(function () {
                        if (floatsuite.data.dir() !== ".floatsuite/data/fp-demo") {
                            throw new Error("bad dir: " + floatsuite.data.dir());
                        }
                        floatsuite.data.writeJson("cfg.json", { active: true, count: 2 });
                        const cfg = floatsuite.data.readJson("cfg.json");
                        if (!cfg || !cfg.active || cfg.count !== 2) throw new Error("json mismatch");

                        floatsuite.data.appendJsonl("events.jsonl", { id: 1, host: "a.test" });
                        floatsuite.data.appendJsonl("events.jsonl", { id: 2, host: "b.test" });
                        const rev = floatsuite.data.readJsonl("events.jsonl", { reverse: true, limit: 1 });
                        if (rev.length !== 1 || rev[0].id !== 2) throw new Error("jsonl mismatch");

                        const db = floatsuite.data.sqlite("findings.db");
                        db.exec("CREATE TABLE findings (id INTEGER PRIMARY KEY, host TEXT, kind TEXT)");
                        db.transaction((tx) => {
                            tx.exec("INSERT INTO findings (host, kind) VALUES (?, ?)", ["a.test", "shiro"]);
                            tx.exec("INSERT INTO findings (host, kind) VALUES (?, ?)", ["b.test", "spring"]);
                        });
                        const row = db.queryOne("SELECT host, kind FROM findings WHERE host = ?", ["a.test"]);
                        if (!row || row.kind !== "shiro") throw new Error("sqlite queryOne mismatch");
                        if (!db.tables().includes("findings")) throw new Error("tables missing findings");
                        return true;
                    })()"#,
                )
                .expect("eval floatsuite.data");
            assert!(ok);
        });

        assert!(data_a.join("fp-demo/cfg.json").is_file());
        assert!(data_a.join("fp-demo/events.jsonl").is_file());
        assert!(data_a.join("fp-demo/findings.db").is_file());

        // Switching to Workspace B isolates storage completely.
        store.attach_workspace_data_dir(Some(data_b.clone()));
        assert_eq!(store.data_read_text("fp-demo", "cfg.json").unwrap(), None);
        assert!(store.data_sqlite_tables("fp-demo", "findings.db").unwrap().is_empty());
        assert!(!data_b.join("fp-demo/findings.db").exists());
    }

    #[test]
    fn bundle_write_blocked_in_render_and_load_and_dry_run_suppresses_host_events() {
        let dir = tempfile::tempdir().expect("bundle");
        let bundle = dir.path().join("g.plugin");
        fs::create_dir_all(&bundle).expect("mkdir");
        fs::write(bundle.join("index.js"), "").expect("entry");

        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_ref = Arc::clone(&events);
        let state = PluginStateStore::new();
        state.set_bundle_root("g", Some(bundle));
        state.set_host_event_sink(Some(Arc::new(move |ev| {
            ev_ref.lock().expect("lock").push(ev);
        })));
        state.set_mode(PluginHostMode::DryRun);
        state.emit_host_event(PluginHostEvent::Notify {
            plugin_id: "g".to_owned(),
            message: "must-not-deliver".to_owned(),
            tone: PluginUiTone::Info,
        });
        assert!(
            events.lock().expect("lock").is_empty(),
            "DryRun must suppress emit_host_event"
        );

        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        let sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink, state).expect("install");
            for phase in [HookKind::Render, HookKind::Load] {
                inv.begin("g", phase, 500, None);
                assert!(c.eval::<u32, _>(r#"fs.bundle.writeText("x.txt", "hi")"#).is_err());
                let _ = c.catch();
                assert!(c.eval::<u32, _>(r#"fs.bundle.writeBytes("x.bin", "hi")"#).is_err());
                let _ = c.catch();
            }
        });
    }

    #[test]
    fn history_get_groups_duplicate_headers_and_exposes_headers_list() {
        use floatsuite_core::storage::{HistoryStore, NewHistoryEntry};

        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(HistoryStore::open(&dir.path().join("h.db")).expect("history"));
        let inserted = history
            .insert(NewHistoryEntry {
                timestamp_ms: 1_700_000_000_000,
                scheme: "https".to_owned(),
                host: "multi.local".to_owned(),
                port: 443,
                method: "GET".to_owned(),
                path: "/cookies".to_owned(),
                query: String::new(),
                status_code: 200,
                mime_type: "text/plain".to_owned(),
                duration_ms: 5,
                tls: true,
                request_raw: b"GET /cookies HTTP/1.1\r\nHost: multi.local\r\nX-Dup: a\r\nx-dup: b\r\n\r\n".to_vec(),
                response_raw: b"HTTP/1.1 200 OK\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nContent-Type: text/plain\r\n\r\nok".to_vec(),
                response_content_encoding: None,
                edited: false,
                truncated: false,
                tags: Vec::new(),
                note: String::new(),
            })
            .expect("insert");

        let state = PluginStateStore::new();
        state.attach_history_store(Some(history));
        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("h-test", HookKind::Event, 5_000, None);
        let sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv, sink, state).expect("install");
            let ok: bool = c
                .eval(format!(
                    r#"(function() {{
                        const d = fs.history.get({id});
                        if (!Array.isArray(d.request.headers["X-Dup"]) || d.request.headers["X-Dup"].length !== 2) {{
                            throw new Error("req dup headers: " + JSON.stringify(d.request.headers));
                        }}
                        if (!Array.isArray(d.response.headers["Set-Cookie"]) || d.response.headers["Set-Cookie"].length !== 2) {{
                            throw new Error("resp dup headers: " + JSON.stringify(d.response.headers));
                        }}
                        if (!Array.isArray(d.response.headersList) || d.response.headersList.length !== 3) {{
                            throw new Error("resp headersList: " + JSON.stringify(d.response.headersList));
                        }}
                        if (d.response.headersList[0][0] !== "Set-Cookie" || d.response.headersList[1][1] !== "b=2") {{
                            throw new Error("resp headersList order mismatch");
                        }}
                        return true;
                    }})()"#,
                    id = inserted.id
                ))
                .expect("eval history multi-header");
            assert!(ok);
        });
    }

    #[test]
    fn floatsuite_cache_shares_across_isolated_vm_pools_respects_ttl_and_clears_on_workspace_switch() {
        let store = PluginStateStore::new();
        let sink: LogSink = Arc::new(|_, _, _| {});

        // Simulate two completely separate QuickJS VMs (e.g. Fast pool vs Task pool).
        let rt_fast = rquickjs::Runtime::new().expect("rt fast");
        let ctx_fast = rquickjs::Context::full(&rt_fast).expect("ctx fast");
        let inv_fast = ActiveInvocationContext::default();
        inv_fast.begin("fp-plugin", HookKind::Request, 5_000, None);

        let rt_task = rquickjs::Runtime::new().expect("rt task");
        let ctx_task = rquickjs::Context::full(&rt_task).expect("ctx task");
        let inv_task = ActiveInvocationContext::default();
        inv_task.begin("fp-plugin", HookKind::Task, 5_000, None);

        ctx_fast.with(|c| {
            install_host_api(&c, inv_fast.clone(), sink.clone(), store.clone()).expect("install");
            let ok: bool = c
                .eval(
                    r#"(function() {
                        if (!floatsuite.cache.setIfAbsent("seen:10.0.0.1", { hit: true }, 60000)) {
                            throw new Error("first setIfAbsent must return true");
                        }
                        if (floatsuite.cache.setIfAbsent("seen:10.0.0.1", { hit: false }, 60000)) {
                            throw new Error("duplicate setIfAbsent must return false");
                        }
                        if (floatsuite.cache.incr("hits", 2) !== 2) throw new Error("incr 1");
                        if (floatsuite.cache.incr("hits") !== 3) throw new Error("incr 2");
                        floatsuite.cache.set("short", "bye", 15);
                        return true;
                    })()"#,
                )
                .expect("fast eval");
            assert!(ok);
        });

        // Task VM sees values written by Fast VM immediately with zero disk IO!
        ctx_task.with(|c| {
            install_host_api(&c, inv_task.clone(), sink.clone(), store.clone()).expect("install");
            let ok: bool = c
                .eval(
                    r#"(function() {
                        const v = floatsuite.cache.get("seen:10.0.0.1");
                        if (!v || v.hit !== true) throw new Error("missing cross-pool cache");
                        if (floatsuite.cache.get("hits") !== 3) throw new Error("missing incr");
                        if (floatsuite.cache.keys("seen:").length !== 1) throw new Error("keys prefix");
                        if (floatsuite.cache.size() < 2) throw new Error("size");
                        return true;
                    })()"#,
                )
                .expect("task eval");
            assert!(ok);
        });

        std::thread::sleep(Duration::from_millis(30));
        assert!(
            store.cache_get("fp-plugin", "short").is_none(),
            "TTL entry must expire after 15ms"
        );

        // Switching workspaces clears mem_cache so project A never leaks into project B.
        store.attach_workspace_data_dir(None);
        assert_eq!(store.cache_size("fp-plugin"), 0);

        // clear_all() must also clear mem_cache (e.g. when resetting plugin state or entering untrusted workspace).
        store
            .cache_set("fp-plugin", "session:tok".to_owned(), "\"secret\"".to_owned(), None)
            .expect("cache_set");
        assert_eq!(
            store.cache_get("fp-plugin", "session:tok").as_deref(),
            Some("\"secret\"")
        );
        store.clear_all();
        assert!(
            store.cache_get("fp-plugin", "session:tok").is_none(),
            "clear_all() must clear mem_cache entries"
        );
        assert_eq!(store.cache_size("fp-plugin"), 0);
    }

    #[test]
    fn floatsuite_home_api_persists_across_workspaces_and_jails_paths() {
        let home_root = tempfile::tempdir().expect("home root");
        let ws_a = tempfile::tempdir().expect("ws a");
        let ws_b = tempfile::tempdir().expect("ws b");

        let store = PluginStateStore::new();
        store.attach_plugin_home_dir(Some(home_root.path().to_path_buf()));
        store.attach_workspace_data_dir(Some(ws_a.path().join(".floatsuite/data")));

        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        let sink: LogSink = Arc::new(|_, _, _| {});

        ctx.with(|c| {
            inv.begin("tool-bridge", HookKind::Event, 5_000, None);
            install_host_api(&c, inv.clone(), sink.clone(), store.clone()).expect("install");

            let ok: bool = c
                .eval(
                    r#"(function () {
                        const dir = floatsuite.home.dir();
                        if (dir !== floatsuite.home.root() || !dir.endsWith("tool-bridge")) {
                            throw new Error("unexpected home dir: " + dir);
                        }
                        const ensured = floatsuite.home.ensure();
                        if (ensured !== dir) throw new Error("ensure mismatch");

                        const jarPath = floatsuite.home.path("tools/helper.jar");
                        if (!jarPath.includes("tool-bridge") || !jarPath.endsWith("helper.jar")) {
                            throw new Error("unexpected home.path: " + jarPath);
                        }

                        // Path traversal and absolute escape must be rejected
                        let escaped = false;
                        try { floatsuite.home.path("../other/secret"); escaped = true; } catch (_) {}
                        if (escaped) throw new Error("traversal should be blocked");
                        try { floatsuite.home.path("/etc/passwd"); escaped = true; } catch (_) {}
                        if (escaped) throw new Error("absolute path should be blocked");

                        floatsuite.home.writeJson("settings.json", { javaBin: "/usr/bin/java", retries: 3 });
                        floatsuite.home.appendJsonl("history.jsonl", { n: 1 });
                        floatsuite.home.appendJsonl("history.jsonl", { n: 2 });
                        const db = floatsuite.home.sqlite("shared.db");
                        db.exec("CREATE TABLE IF NOT EXISTS tools (name TEXT PRIMARY KEY, ver TEXT)");
                        db.exec("INSERT OR REPLACE INTO tools (name, ver) VALUES (?, ?)", ["helper", "1.0"]);
                        return true;
                    })()"#,
                )
                .expect("home write ok");
            assert!(ok);
        });

        // Switch workspace from A -> B: workspace `data` switches, but `home` persists!
        store.attach_workspace_data_dir(Some(ws_b.path().join(".floatsuite/data")));

        ctx.with(|c| {
            inv.begin("tool-bridge", HookKind::Render, 5_000, None);
            let render_ok: bool = c
                .eval(
                    r#"(function () {
                        const cfg = floatsuite.home.readJson("settings.json");
                        if (!cfg || cfg.javaBin !== "/usr/bin/java" || cfg.retries !== 3) {
                            throw new Error("home settings did not persist across workspaces");
                        }
                        const lines = floatsuite.home.readJsonl("history.jsonl", { reverse: true, limit: 1 });
                        if (lines.length !== 1 || lines[0].n !== 2) throw new Error("jsonl mismatch");
                        const row = floatsuite.home.sqlite("shared.db").queryOne("SELECT ver FROM tools WHERE name = ?", ["helper"]);
                        if (!row || row.ver !== "1.0") throw new Error("home sqlite did not persist");
                        // Writes inside render() must still be blocked
                        let wroteInRender = false;
                        try { floatsuite.home.writeText("bad.txt", "x"); wroteInRender = true; } catch (_) {}
                        if (wroteInRender) throw new Error("writeText in render must be blocked");
                        return true;
                    })()"#,
                )
                .expect("home read in render after workspace switch");
            assert!(render_ok);
        });
    }
}
