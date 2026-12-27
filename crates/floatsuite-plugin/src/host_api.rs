//! Rust-native `globalThis.fs` acceleration API injected into QuickJS contexts:
//! `fs.crypto`, `fs.encoding`, `fs.compress`, and `fs.log`.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use floatsuite_core::plugin_data::{
    NewPluginRecord, PluginDataStore, PluginRecordFilter, PluginRecordOrder, PluginSqlExecResult,
    PluginSqlParams, PluginSqlRow, PluginSqlValue, PluginTableIndexSpec, PluginTableInfo,
    RegisterTableResult, resolve_plugin_table_name, validate_sql_column_name,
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
    NewRepeaterSpec, PLUGIN_BUNDLE_ENTRY_FILES, PluginBadgeSpec, PluginLogLevel,
    PluginNoticeAction, PluginNoticePatch, PluginNoticeSpec, PluginUiButtonVariant, PluginUiTone,
    SendToTerminalSpec,
};

/// Maximum decompressed size allowed for `fs.compress.*` (32 MiB) to prevent zip bombs.
pub(crate) const MAX_GZIP_DECOMPRESS_BYTES: usize = 32 * 1024 * 1024;
/// Maximum size allowed for `fs.crypto.randomBytes` (1 MiB).
const MAX_RANDOM_BYTES: usize = 1024 * 1024;
/// Maximum size allowed for a single `fs.bundle` read/write file (16 MiB).
pub const MAX_PLUGIN_BUNDLE_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum serialized JSON state size per plugin (16 MiB).
pub const MAX_PLUGIN_STATE_BYTES: usize = 16 * 1024 * 1024;
/// Default and hard ceiling for `fs.state.push(key, item, maxItems?)`.
const DEFAULT_STATE_PUSH_MAX_ITEMS: usize = 200;
const HARD_STATE_PUSH_MAX_ITEMS: usize = 2000;

/// Callback invoked whenever any plugin mutates `fs.state`.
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
    RunTerminal(SendToTerminalSpec),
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
#[derive(Default)]
pub struct SystemClipboardProvider;

impl ClipboardProvider for SystemClipboardProvider {
    fn read_text(&self) -> std::result::Result<Option<String>, String> {
        let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
        match cb.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(format!("clipboard read failed: {e}")),
        }
    }

    fn write_text(&self, text: &str) -> std::result::Result<(), String> {
        let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
        cb.set_text(text.to_owned())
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

/// Which plugin hook is currently executing on a QuickJS worker thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HookKind {
    #[default]
    Load,
    Request,
    Response,
    Render,
    Search,
    Event,
    Action,
    Task,
}

/// Persistence scope for `PluginStateStore` (strictly workspace-isolated `<workspace>/.floatsuite/data.db`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageScope {
    /// Current workspace (`<workspace>/.floatsuite/data.db`), cleared on workspace switch/close.
    Workspace,
}

#[derive(Default)]
struct PluginStateBucket {
    entries: HashMap<String, serde_json::Value>,
    entry_sizes: HashMap<String, usize>,
    total_bytes: usize,
    revision: u64,
}

#[derive(Default)]
struct WorkspaceKvState {
    db: Option<Arc<PluginDataStore>>,
    buckets: HashMap<String, PluginStateBucket>,
}

type SandboxBundleOverlay = HashMap<(String, PathBuf), Vec<u8>>;
type DryRunFileOverlay = HashMap<PathBuf, Option<Vec<u8>>>;

/// Thread-safe per-plugin KV, structured records, and live host services handle shared across
/// all QuickJS workers, proxy hooks, and background task workers.
#[derive(Clone)]
pub struct PluginStateStore {
    workspace_kv: Arc<RwLock<WorkspaceKvState>>,
    /// Lock-free-readable per-plugin revision cache so UI queries (`plugin_state_revision`)
    /// never block behind SQLite writes holding `workspace_kv`.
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
    plugin_internal_token: Arc<RwLock<Option<String>>>,
    network_rules: Arc<RwLock<floatsuite_core::proxy_rules::ProxyRuntimeRules>>,
    runtime_config: Arc<RwLock<floatsuite_core::workspace::PluginRuntimeConfig>>,
    host_event_sink: Arc<RwLock<Option<HostEventSink>>>,
    clipboard: Arc<RwLock<Arc<dyn ClipboardProvider>>>,
    dry_run_file_overlay: Arc<RwLock<DryRunFileOverlay>>,
    task_manager: Arc<RwLock<Weak<crate::tasks::PluginTaskManager>>>,
}

impl Default for PluginStateStore {
    fn default() -> Self {
        Self {
            workspace_kv: Arc::new(RwLock::new(WorkspaceKvState::default())),
            revisions: Arc::new(RwLock::new(HashMap::new())),
            on_change: Arc::new(RwLock::new(None)),
            bundle_roots: Arc::new(RwLock::new(HashMap::new())),
            sandbox_bundle_overlay: Arc::new(RwLock::new(None)),
            mode: Arc::new(RwLock::new(PluginHostMode::Live)),
            history_store: Arc::new(RwLock::new(None)),
            workspace_root: Arc::new(RwLock::new(None)),
            proxy_addr: Arc::new(RwLock::new(None)),
            plugin_internal_token: Arc::new(RwLock::new(None)),
            network_rules: Arc::new(RwLock::new(
                floatsuite_core::proxy_rules::ProxyRuntimeRules::default(),
            )),
            runtime_config: Arc::new(RwLock::new(
                floatsuite_core::workspace::PluginRuntimeConfig::default(),
            )),
            host_event_sink: Arc::new(RwLock::new(None)),
            clipboard: Arc::new(RwLock::new(Arc::new(MemoryClipboardProvider::default()))),
            dry_run_file_overlay: Arc::new(RwLock::new(HashMap::new())),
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
        *self.proxy_addr.write().unwrap_or_else(|e| e.into_inner()) = addr;
    }

    pub fn proxy_addr(&self) -> Option<String> {
        self.proxy_addr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

    fn set_cached_revision(&self, plugin_id: &str, rev: u64) {
        if let Some(atom) = self
            .revisions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(plugin_id)
        {
            atom.store(rev, Ordering::Release);
            return;
        }
        let mut map = self.revisions.write().unwrap_or_else(|e| e.into_inner());
        map.entry(plugin_id.to_owned())
            .and_modify(|a| a.store(rev, Ordering::Release))
            .or_insert_with(|| Arc::new(AtomicU64::new(rev)));
    }

    /// Attaches (or detaches) the current workspace SQLite store (`<workspace>/.floatsuite/data.db`),
    /// atomically swapping the DB handle and hydrating persisted KV entries under a single lock so
    /// in-flight hooks/tasks can never write Workspace A's state into Workspace B's `data.db`.
    pub fn attach_workspace_store(&self, store: Option<Arc<PluginDataStore>>) {
        let loaded = store
            .as_ref()
            .and_then(|db| db.load_all_kv().ok())
            .unwrap_or_default();
        let hydrated_pids: Vec<String> = {
            let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
            kv.db = store;
            kv.buckets.clear();
            let mut pids = Vec::with_capacity(loaded.len());
            for (pid, entries) in loaded {
                let mut bucket = PluginStateBucket {
                    revision: 1,
                    ..Default::default()
                };
                for (k, (v, sz)) in entries {
                    bucket.total_bytes = bucket.total_bytes.saturating_add(sz);
                    bucket.entry_sizes.insert(k.clone(), sz);
                    bucket.entries.insert(k, v);
                }
                pids.push(pid.clone());
                kv.buckets.insert(pid, bucket);
            }
            pids
        };
        let mut revs = self.revisions.write().unwrap_or_else(|e| e.into_inner());
        revs.clear();
        for pid in hydrated_pids {
            revs.insert(pid, Arc::new(AtomicU64::new(1)));
        }
    }

    fn db_for(&self, _scope: StorageScope) -> Option<Arc<PluginDataStore>> {
        self.workspace_kv
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .db
            .clone()
    }

    fn bump_revision_and_notify(&self, plugin_id: &str) {
        let rev = {
            let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
            let bucket = kv.buckets.entry(plugin_id.to_owned()).or_default();
            bucket.revision = bucket.revision.saturating_add(1);
            bucket.revision
        };
        self.set_cached_revision(plugin_id, rev);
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

    pub fn get(&self, plugin_id: &str, key: &str) -> Option<serde_json::Value> {
        self.get_scoped(StorageScope::Workspace, plugin_id, key)
    }

    pub fn get_scoped(
        &self,
        _scope: StorageScope,
        plugin_id: &str,
        key: &str,
    ) -> Option<serde_json::Value> {
        let kv = self.workspace_kv.read().unwrap_or_else(|e| e.into_inner());
        kv.buckets
            .get(plugin_id)
            .and_then(|b| b.entries.get(key))
            .cloned()
    }

    pub fn set(
        &self,
        plugin_id: &str,
        key: String,
        value: serde_json::Value,
    ) -> std::result::Result<u64, String> {
        self.set_scoped(StorageScope::Workspace, plugin_id, key, value)
    }

    pub fn set_scoped(
        &self,
        _scope: StorageScope,
        plugin_id: &str,
        key: String,
        value: serde_json::Value,
    ) -> std::result::Result<u64, String> {
        let scope_label = "floatsuite.state";
        let serialized = serde_json::to_string(&value)
            .map_err(|e| format!("{scope_label}.set serialize error: {e}"))?;
        let serialized_len = serialized.len();

        let rev = {
            let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
            let WorkspaceKvState { db, buckets } = &mut *kv;
            let bucket = buckets.entry(plugin_id.to_owned()).or_default();
            let prev_len = bucket.entry_sizes.get(&key).copied().unwrap_or(0);
            let next_total = bucket
                .total_bytes
                .saturating_sub(prev_len)
                .saturating_add(serialized_len);
            if next_total > MAX_PLUGIN_STATE_BYTES {
                return Err(format!(
                    "{scope_label} exceeded {} MiB limit for plugin {plugin_id:?}",
                    MAX_PLUGIN_STATE_BYTES / (1024 * 1024)
                ));
            }
            if let Some(db) = db.as_ref() {
                db.set_kv(plugin_id, &key, &serialized, serialized_len)
                    .map_err(|e| format!("{scope_label}.set persistence error: {e}"))?;
            }
            bucket.total_bytes = next_total;
            bucket.entry_sizes.insert(key.clone(), serialized_len);
            bucket.entries.insert(key, value);
            bucket.revision = bucket.revision.saturating_add(1);
            bucket.revision
        };
        self.set_cached_revision(plugin_id, rev);
        self.notify_change(plugin_id, rev);
        Ok(rev)
    }

    pub fn delete(&self, plugin_id: &str, key: &str) -> bool {
        self.delete_scoped(StorageScope::Workspace, plugin_id, key)
            .unwrap_or(false)
    }

    pub fn delete_scoped(
        &self,
        _scope: StorageScope,
        plugin_id: &str,
        key: &str,
    ) -> std::result::Result<bool, String> {
        let scope_label = "floatsuite.state";
        let changed_rev = {
            let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
            let WorkspaceKvState { db, buckets } = &mut *kv;
            let mut existed_in_db = false;
            if let Some(db) = db.as_ref() {
                existed_in_db = db
                    .delete_kv(plugin_id, key)
                    .map_err(|e| format!("{scope_label}.delete persistence error: {e}"))?;
            }
            let Some(bucket) = buckets.get_mut(plugin_id) else {
                return Ok(existed_in_db);
            };
            let existed_in_mem = bucket.entries.remove(key).is_some();
            if let Some(sz) = bucket.entry_sizes.remove(key) {
                bucket.total_bytes = bucket.total_bytes.saturating_sub(sz);
            }
            if !existed_in_mem && !existed_in_db {
                return Ok(false);
            }
            bucket.revision = bucket.revision.saturating_add(1);
            bucket.revision
        };
        self.set_cached_revision(plugin_id, changed_rev);
        self.notify_change(plugin_id, changed_rev);
        Ok(true)
    }

    pub fn clear_plugin(&self, plugin_id: &str) {
        let _ = self.clear_plugin_scoped(StorageScope::Workspace, plugin_id);
    }

    pub fn clear_plugin_scoped(
        &self,
        _scope: StorageScope,
        plugin_id: &str,
    ) -> std::result::Result<(), String> {
        let scope_label = "floatsuite.state";
        let rev = {
            let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
            let WorkspaceKvState { db, buckets } = &mut *kv;
            if let Some(db) = db.as_ref() {
                db.clear_kv(plugin_id)
                    .map_err(|e| format!("{scope_label}.clear persistence error: {e}"))?;
            }
            let bucket = buckets.entry(plugin_id.to_owned()).or_default();
            bucket.entries.clear();
            bucket.entry_sizes.clear();
            bucket.total_bytes = 0;
            bucket.revision = bucket.revision.saturating_add(1);
            bucket.revision
        };
        self.set_cached_revision(plugin_id, rev);
        self.notify_change(plugin_id, rev);
        Ok(())
    }

    pub fn clear_all(&self) {
        let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
        kv.buckets.clear();
        drop(kv);
        self.revisions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn keys(&self, plugin_id: &str) -> Vec<String> {
        self.keys_scoped(StorageScope::Workspace, plugin_id)
    }

    pub fn keys_scoped(&self, _scope: StorageScope, plugin_id: &str) -> Vec<String> {
        let kv = self.workspace_kv.read().unwrap_or_else(|e| e.into_inner());
        let Some(bucket) = kv.buckets.get(plugin_id) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = bucket.entries.keys().cloned().collect();
        keys.sort();
        keys
    }

    pub fn push(
        &self,
        plugin_id: &str,
        key: String,
        item: serde_json::Value,
        max_items: Option<usize>,
    ) -> std::result::Result<usize, String> {
        self.push_scoped(StorageScope::Workspace, plugin_id, key, item, max_items)
    }

    pub fn push_scoped(
        &self,
        _scope: StorageScope,
        plugin_id: &str,
        key: String,
        item: serde_json::Value,
        max_items: Option<usize>,
    ) -> std::result::Result<usize, String> {
        let scope_label = "floatsuite.state";
        let cap = max_items
            .unwrap_or(DEFAULT_STATE_PUSH_MAX_ITEMS)
            .clamp(1, HARD_STATE_PUSH_MAX_ITEMS);
        let (len, rev) = {
            let mut kv = self.workspace_kv.write().unwrap_or_else(|e| e.into_inner());
            let WorkspaceKvState { db, buckets } = &mut *kv;
            let bucket = buckets.entry(plugin_id.to_owned()).or_default();
            let mut list = match bucket.entries.get(&key) {
                Some(serde_json::Value::Array(arr)) => arr.clone(),
                _ => Vec::new(),
            };
            list.push(item);
            if list.len() > cap {
                let drop_n = list.len() - cap;
                list.drain(..drop_n);
            }
            let new_val = serde_json::Value::Array(list);
            let serialized = serde_json::to_string(&new_val)
                .map_err(|e| format!("{scope_label}.push serialize error: {e}"))?;
            let serialized_len = serialized.len();
            let prev_len = bucket.entry_sizes.get(&key).copied().unwrap_or(0);
            let next_total = bucket
                .total_bytes
                .saturating_sub(prev_len)
                .saturating_add(serialized_len);
            if next_total > MAX_PLUGIN_STATE_BYTES {
                return Err(format!(
                    "{scope_label} exceeded {} MiB limit for plugin {plugin_id:?}",
                    MAX_PLUGIN_STATE_BYTES / (1024 * 1024)
                ));
            }
            if let Some(db) = db.as_ref() {
                db.set_kv(plugin_id, &key, &serialized, serialized_len)
                    .map_err(|e| format!("{scope_label}.push persistence error: {e}"))?;
            }
            let len = new_val.as_array().map_or(0, Vec::len);
            bucket.total_bytes = next_total;
            bucket.entry_sizes.insert(key.clone(), serialized_len);
            bucket.entries.insert(key, new_val);
            bucket.revision = bucket.revision.saturating_add(1);
            (len, bucket.revision)
        };
        self.set_cached_revision(plugin_id, rev);
        self.notify_change(plugin_id, rev);
        Ok(len)
    }

    pub fn revision(&self, plugin_id: &str) -> u64 {
        self.revisions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(plugin_id)
            .map_or(0, |a| a.load(Ordering::Acquire))
    }

    fn require_records_db(&self, scope: StorageScope) -> std::result::Result<Arc<PluginDataStore>, String> {
        self.db_for(scope)
            .ok_or_else(|| "floatsuite.records requires an open workspace".to_owned())
    }

    pub fn append_record(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        record: NewPluginRecord,
    ) -> std::result::Result<i64, String> {
        let db = self.require_records_db(scope)?;
        let id = db
            .append_record(plugin_id, record)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(id)
    }

    pub fn query_records(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        filter: &PluginRecordFilter,
    ) -> std::result::Result<Vec<floatsuite_core::plugin_data::PluginRecord>, String> {
        let db = self.require_records_db(scope)?;
        db.query_records(plugin_id, filter).map_err(|e| e.to_string())
    }

    pub fn count_records(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        filter: &PluginRecordFilter,
    ) -> std::result::Result<u64, String> {
        let db = self.require_records_db(scope)?;
        db.count_records(plugin_id, filter).map_err(|e| e.to_string())
    }

    pub fn get_record(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        id: i64,
    ) -> std::result::Result<Option<floatsuite_core::plugin_data::PluginRecord>, String> {
        let db = self.require_records_db(scope)?;
        db.get_record(plugin_id, id).map_err(|e| e.to_string())
    }

    pub fn delete_record(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        id: i64,
    ) -> std::result::Result<bool, String> {
        let db = self.require_records_db(scope)?;
        let deleted = db.delete_record(plugin_id, id).map_err(|e| e.to_string())?;
        if deleted {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(deleted)
    }

    pub fn clear_records(
        &self,
        scope: StorageScope,
        plugin_id: &str,
    ) -> std::result::Result<u64, String> {
        let db = self.require_records_db(scope)?;
        let removed = db.clear_records(plugin_id).map_err(|e| e.to_string())?;
        if removed > 0 {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(removed)
    }

    fn require_custom_db(
        &self,
        scope: StorageScope,
    ) -> std::result::Result<Arc<PluginDataStore>, String> {
        self.db_for(scope)
            .ok_or_else(|| "floatsuite.db requires an open workspace".to_owned())
    }

    pub fn register_plugin_table(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        table_name: &str,
        definition: &str,
        indexes: &[PluginTableIndexSpec],
    ) -> std::result::Result<RegisterTableResult, String> {
        let db = self.require_custom_db(scope)?;
        let res = db
            .register_plugin_table(plugin_id, table_name, definition, indexes)
            .map_err(|e| e.to_string())?;
        if res.created {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(res)
    }

    pub fn drop_plugin_table(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        table_name: &str,
    ) -> std::result::Result<bool, String> {
        let db = self.require_custom_db(scope)?;
        let dropped = db
            .drop_plugin_table(plugin_id, table_name)
            .map_err(|e| e.to_string())?;
        if dropped {
            self.bump_revision_and_notify(plugin_id);
        }
        Ok(dropped)
    }

    pub fn list_plugin_tables(
        &self,
        scope: StorageScope,
        plugin_id: &str,
    ) -> std::result::Result<Vec<PluginTableInfo>, String> {
        let db = self.require_custom_db(scope)?;
        db.list_plugin_tables(plugin_id).map_err(|e| e.to_string())
    }

    pub fn exec_plugin_sql(
        &self,
        scope: StorageScope,
        plugin_id: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<PluginSqlExecResult, String> {
        let db = self.require_custom_db(scope)?;
        let res = db
            .exec_plugin_sql(plugin_id, sql, params)
            .map_err(|e| e.to_string())?;
        self.bump_revision_and_notify(plugin_id);
        Ok(res)
    }

    pub fn query_plugin_sql(
        &self,
        scope: StorageScope,
        sql: &str,
        params: &PluginSqlParams,
    ) -> std::result::Result<Vec<PluginSqlRow>, String> {
        let db = self.require_custom_db(scope)?;
        db.query_plugin_sql(sql, params).map_err(|e| e.to_string())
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
                    HookKind::Request | HookKind::Response => {
                        "hook deadline exceeded (200ms limit in onRequest/onResponse; use floatsuite.task.spawn() for active network requests)"
                    }
                    HookKind::Action | HookKind::Event => {
                        "hook deadline exceeded (30s limit in onAction/onEvent; use floatsuite.task.spawn() for long-running operations)"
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
        "state",
        build_kv_obj(
            ctx,
            active_plugin.clone(),
            state_store.clone(),
            StorageScope::Workspace,
        )?,
    )?;
    api_obj.set(
        "records",
        build_records_obj(
            ctx,
            active_plugin.clone(),
            state_store.clone(),
            StorageScope::Workspace,
        )?,
    )?;
    api_obj.set(
        "db",
        build_db_obj(
            ctx,
            active_plugin.clone(),
            state_store.clone(),
            StorageScope::Workspace,
        )?,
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
                move |ctx: Ctx<'js>, message: String, tone: Opt<String>| -> Result<bool> {
                    inv.ensure_not_render("floatsuite.notify")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let parsed_tone = match tone
                        .0
                        .as_deref()
                        .unwrap_or("info")
                        .trim()
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "success" | "ok" => PluginUiTone::Success,
                        "warning" | "warn" => PluginUiTone::Warning,
                        "danger" | "error" => PluginUiTone::Danger,
                        "accent" | "info" => PluginUiTone::Accent,
                        _ => PluginUiTone::Default,
                    };
                    st.emit_host_event(PluginHostEvent::Notify {
                        plugin_id: inv.get(),
                        message,
                        tone: parsed_tone,
                    });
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
    crate::sys_api::install_sys_api(ctx, &api_obj, active_plugin.clone(), state_store)?;
    crate::util_api::install_util_api(ctx, &api_obj, active_plugin)?;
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
        let id = obj
            .get::<_, Option<String>>("id")
            .ok()
            .flatten()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let label = obj
            .get::<_, Option<String>>("label")
            .ok()
            .flatten()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if id.is_empty() || label.is_empty() {
            continue;
        }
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
        let payload = if let Ok(pv) = obj.get::<_, Value>("payload")
            && !pv.is_undefined()
            && !pv.is_null()
            && let Some(json_str) = ctx.json_stringify(pv)?
            && let Ok(text) = json_str.to_string()
        {
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        };
        actions.push(PluginNoticeAction {
            id,
            label,
            variant,
            payload,
            dismiss,
            remove,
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

    let parse_filter = |val: Opt<Value<'js>>| -> Result<(HistoryFilter, Option<String>, usize, usize)> {
        let mut filter = HistoryFilter::default();
        let mut host_filter: Option<String> = None;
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
            if let Ok(v) = obj.get::<_, Value>("statusClass")
                && let Some(n) = v.as_int()
                && n > 0
            {
                filter.status_class = Some(n as u16);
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
                    host_filter = Some(h.trim().to_ascii_lowercase());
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
        Ok((filter, host_filter, limit, offset))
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
                    let (filter, host_filter, limit, offset) = parse_filter(filter_val)?;
                    let rows = store
                        .query_summaries(&filter, None)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.query failed: {e}")))?;
                    let filtered = rows
                        .into_iter()
                        .filter(|r| match &host_filter {
                            Some(h) => r.host.to_ascii_lowercase().contains(h),
                            None => true,
                        })
                        .skip(offset)
                        .take(limit);
                    let arr = Array::new(ctx.clone())?;
                    for (idx, row) in filtered.enumerate() {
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
                    let (filter, host_filter, _, _) = parse_filter(filter_val)?;
                    if filter == HistoryFilter::default() && host_filter.is_none() {
                        let n = store
                            .count()
                            .map_err(|e| throw_err(&ctx, format!("fs.history.count failed: {e}")))?;
                        return Ok(n as f64);
                    }
                    let rows = store
                        .query_summaries(&filter, None)
                        .map_err(|e| throw_err(&ctx, format!("fs.history.count failed: {e}")))?;
                    let count = rows
                        .into_iter()
                        .filter(|r| match &host_filter {
                            Some(h) => r.host.to_ascii_lowercase().contains(h),
                            None => true,
                        })
                        .count();
                    Ok(count as f64)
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
    rep.set(
        "open",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<bool> {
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
    Ok(rep)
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
                            .get::<_, Value>("execute")?
                            .as_bool()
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
                    }
                    let summary = mgr
                        .spawn(&inv.get(), name, payload, title, timeout_ms, dedupe_key)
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

fn json_to_js_val<'js>(ctx: &Ctx<'js>, val: &serde_json::Value) -> Result<Value<'js>> {
    let text = serde_json::to_string(val)
        .map_err(|e| throw_err(ctx, format!("serialize state error: {e}")))?;
    ctx.json_parse(text)
}

fn build_kv_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    store: PluginStateStore,
    scope: StorageScope,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    let tag_get = active_plugin.clone();
    let store_get = store.clone();
    obj.set(
        "get",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String, default_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                let pid = tag_get.get();
                match store_get.get_scoped(scope, &pid, &key) {
                    Some(v) => json_to_js_val(&ctx, &v),
                    None => Ok(default_val
                        .0
                        .unwrap_or_else(|| Value::new_undefined(ctx.clone()))),
                }
            },
        )?,
    )?;

    let tag_set = active_plugin.clone();
    let store_set = store.clone();
    obj.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String, val: Value<'js>| -> Result<()> {
                tag_set
                    .ensure_not_render("fs.state.set")
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = tag_set.get();
                if val.is_undefined() {
                    store_set
                        .delete_scoped(scope, &pid, &key)
                        .map_err(|e| throw_err(&ctx, e))?;
                    return Ok(());
                }
                let json = js_val_to_json(&ctx, val)?;
                store_set
                    .set_scoped(scope, &pid, key, json)
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(())
            },
        )?,
    )?;

    let tag_del = active_plugin.clone();
    let store_del = store.clone();
    obj.set(
        "delete",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String| -> Result<bool> {
                tag_del
                    .ensure_not_render("fs.state.delete")
                    .map_err(|e| throw_err(&ctx, e))?;
                store_del
                    .delete_scoped(scope, &tag_del.get(), &key)
                    .map_err(|e| throw_err(&ctx, e))
            },
        )?,
    )?;

    let tag_clear = active_plugin.clone();
    let store_clear = store.clone();
    obj.set(
        "clear",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<()> {
            tag_clear
                .ensure_not_render("fs.state.clear")
                .map_err(|e| throw_err(&ctx, e))?;
            store_clear
                .clear_plugin_scoped(scope, &tag_clear.get())
                .map_err(|e| throw_err(&ctx, e))
        })?,
    )?;

    let tag_keys = active_plugin.clone();
    let store_keys = store.clone();
    obj.set(
        "keys",
        Function::new(ctx.clone(), move || -> Vec<String> {
            store_keys.keys_scoped(scope, &tag_keys.get())
        })?,
    )?;

    let tag_push = active_plugin;
    let store_push = store;
    obj.set(
        "push",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  key: String,
                  item: Value<'js>,
                  max_items: Opt<usize>|
                  -> Result<usize> {
                tag_push
                    .ensure_not_render("fs.state.push")
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = tag_push.get();
                let json = js_val_to_json(&ctx, item)?;
                store_push
                    .push_scoped(scope, &pid, key, json, max_items.0)
                    .map_err(|e| throw_err(&ctx, e))
            },
        )?,
    )?;

    Ok(obj)
}

fn parse_record_filter<'js>(
    ctx: &Ctx<'js>,
    opts: Opt<Value<'js>>,
) -> Result<PluginRecordFilter> {
    let Some(val) = opts.0 else {
        return Ok(PluginRecordFilter::default());
    };
    if val.is_null() || val.is_undefined() {
        return Ok(PluginRecordFilter::default());
    }
    let json = js_val_to_json(ctx, val)?;
    let Some(map) = json.as_object() else {
        return Ok(PluginRecordFilter::default());
    };
    let str_opt = |k: &str| {
        map.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned())
    };
    let order = match map.get("order").and_then(|v| v.as_str()) {
        Some(s) if s.eq_ignore_ascii_case("asc") => PluginRecordOrder::Asc,
        _ => PluginRecordOrder::Desc,
    };
    Ok(PluginRecordFilter {
        search: str_opt("search"),
        kind: str_opt("kind"),
        host: str_opt("host"),
        tag: str_opt("tag"),
        limit: map
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        offset: map
            .get("offset")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        order,
    })
}

fn build_records_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    store: PluginStateStore,
    scope: StorageScope,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    let tag_app = active_plugin.clone();
    let store_app = store.clone();
    obj.set(
        "append",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, rec: Value<'js>| -> Result<i64> {
            tag_app
                .ensure_not_render("fs.records.append")
                .map_err(|e| throw_err(&ctx, e))?;
            let json = js_val_to_json(&ctx, rec)?;
            let Some(map) = json.as_object() else {
                return Err(throw_err(&ctx, "records.append expects an object"));
            };
            let str_field = |k: &str| {
                map.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned()
            };
            let tags = map
                .get("tags")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let data = map
                .get("data")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let new_rec = NewPluginRecord {
                kind: str_field("kind"),
                host: str_field("host"),
                path: str_field("path"),
                title: str_field("title"),
                summary: str_field("summary"),
                tags,
                data,
            };
            store_app
                .append_record(scope, &tag_app.get(), new_rec)
                .map_err(|e| throw_err(&ctx, e))
        })?,
    )?;

    let tag_q = active_plugin.clone();
    let store_q = store.clone();
    obj.set(
        "query",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                let filter = parse_record_filter(&ctx, opts)?;
                let rows = store_q
                    .query_records(scope, &tag_q.get(), &filter)
                    .map_err(|e| throw_err(&ctx, e))?;
                let json = serde_json::to_value(&rows)
                    .map_err(|e| throw_err(&ctx, format!("serialize records error: {e}")))?;
                json_to_js_val(&ctx, &json)
            },
        )?,
    )?;

    let tag_cnt = active_plugin.clone();
    let store_cnt = store.clone();
    obj.set(
        "count",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> Result<f64> {
                let filter = parse_record_filter(&ctx, opts)?;
                let n = store_cnt
                    .count_records(scope, &tag_cnt.get(), &filter)
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(n as f64)
            },
        )?,
    )?;

    let tag_get = active_plugin.clone();
    let store_get = store.clone();
    obj.set(
        "get",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: i64| -> Result<Value<'js>> {
            match store_get
                .get_record(scope, &tag_get.get(), id)
                .map_err(|e| throw_err(&ctx, e))?
            {
                Some(rec) => {
                    let json = serde_json::to_value(&rec)
                        .map_err(|e| throw_err(&ctx, format!("serialize record error: {e}")))?;
                    json_to_js_val(&ctx, &json)
                }
                None => Ok(Value::new_null(ctx.clone())),
            }
        })?,
    )?;

    let tag_del = active_plugin.clone();
    let store_del = store.clone();
    obj.set(
        "delete",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: i64| -> Result<bool> {
            tag_del
                .ensure_not_render("fs.records.delete")
                .map_err(|e| throw_err(&ctx, e))?;
            store_del
                .delete_record(scope, &tag_del.get(), id)
                .map_err(|e| throw_err(&ctx, e))
        })?,
    )?;

    let tag_clr = active_plugin;
    let store_clr = store;
    obj.set(
        "clear",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<f64> {
            tag_clr
                .ensure_not_render("fs.records.clear")
                .map_err(|e| throw_err(&ctx, e))?;
            let n = store_clr
                .clear_records(scope, &tag_clr.get())
                .map_err(|e| throw_err(&ctx, e))?;
            Ok(n as f64)
        })?,
    )?;

    Ok(obj)
}

fn parse_register_table_def<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
) -> Result<(String, Vec<PluginTableIndexSpec>)> {
    if let Some(s) = val.as_string() {
        return Ok((s.to_string()?, Vec::new()));
    }
    let Some(obj) = val.as_object() else {
        return Err(Exception::throw_type(
            ctx,
            "registerPluginTable expects a column-definition string, CREATE TABLE DDL, or { columns, indexes? } object",
        ));
    };

    let cols_val: Value<'js> = obj.get("columns")?;
    let Some(cols_obj) = cols_val.as_object() else {
        return Err(Exception::throw_type(
            ctx,
            "registerPluginTable schema object requires a 'columns' map",
        ));
    };
    let mut col_defs = Vec::new();
    for entry in cols_obj.props::<String, String>() {
        let (col_name, col_type) = entry?;
        validate_sql_column_name(&col_name).map_err(|e| throw_err(ctx, e.to_string()))?;
        let trimmed = col_type.trim();
        if trimmed.is_empty()
            || trimmed.contains(';')
            || trimmed.contains("--")
            || trimmed.contains("/*")
        {
            return Err(throw_err(
                ctx,
                format!("invalid SQL definition for column '{col_name}'"),
            ));
        }
        col_defs.push(format!("\"{col_name}\" {trimmed}"));
    }
    if col_defs.is_empty() {
        return Err(throw_err(
            ctx,
            "registerPluginTable schema requires at least one column",
        ));
    }

    let mut indexes = Vec::new();
    let idx_val: Value<'js> = obj.get("indexes")?;
    if !idx_val.is_undefined() && !idx_val.is_null() {
        let Some(arr) = idx_val.as_array() else {
            return Err(Exception::throw_type(
                ctx,
                "registerPluginTable 'indexes' must be an array",
            ));
        };
        for item in arr.iter::<Value<'js>>() {
            let item = item?;
            if let Some(col) = item.as_string() {
                indexes.push(PluginTableIndexSpec {
                    name: None,
                    columns: vec![col.to_string()?],
                    unique: false,
                });
            } else if let Some(col_arr) = item.as_array() {
                let mut cols = Vec::new();
                for c in col_arr.iter::<String>() {
                    cols.push(c?);
                }
                indexes.push(PluginTableIndexSpec {
                    name: None,
                    columns: cols,
                    unique: false,
                });
            } else if let Some(spec) = item.as_object() {
                let name: Option<String> = spec.get("name")?;
                let unique: Option<bool> = spec.get("unique")?;
                let columns_val: Value<'js> = spec.get("columns")?;
                let mut cols = Vec::new();
                if let Some(single) = columns_val.as_string() {
                    cols.push(single.to_string()?);
                } else if let Some(col_arr) = columns_val.as_array() {
                    for c in col_arr.iter::<String>() {
                        cols.push(c?);
                    }
                } else {
                    return Err(Exception::throw_type(
                        ctx,
                        "index object requires 'columns' (string or string[])",
                    ));
                }
                indexes.push(PluginTableIndexSpec {
                    name,
                    columns: cols,
                    unique: unique.unwrap_or(false),
                });
            } else {
                return Err(Exception::throw_type(
                    ctx,
                    "each item in 'indexes' must be a column name, string[], or { name?, columns, unique? }",
                ));
            }
        }
    }

    Ok((col_defs.join(", "), indexes))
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
        return Ok(PluginSqlParams::None);
    };
    if val.is_undefined() || val.is_null() {
        return Ok(PluginSqlParams::None);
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

fn sql_row_to_js<'js>(ctx: &Ctx<'js>, row: &PluginSqlRow) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    for (col, val) in row {
        let js_val = match val {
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
        };
        obj.set(col.as_str(), js_val)?;
    }
    Ok(obj)
}

fn build_db_obj<'js>(
    ctx: &Ctx<'js>,
    active_plugin: ActivePluginTag,
    store: PluginStateStore,
    scope: StorageScope,
) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;

    let make_register_fn = |active_plugin: ActivePluginTag, store: PluginStateStore| {
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, first: Value<'js>, second: Opt<Value<'js>>| -> Result<Value<'js>> {
                active_plugin
                    .ensure_not_render("fs.db.registerTable")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (name, def_val) = match second.0 {
                    Some(v) if !v.is_undefined() => {
                        let name = if v.is_null() {
                            return Err(Exception::throw_type(
                                &ctx,
                                "registerPluginTable requires a table definition as the second argument",
                            ));
                        } else if first.is_null() || first.is_undefined() {
                            String::new()
                        } else if let Some(s) = first.as_string() {
                            s.to_string()?
                        } else {
                            return Err(Exception::throw_type(
                                &ctx,
                                "registerPluginTable table name must be a string",
                            ));
                        };
                        (name, v)
                    }
                    _ => (String::new(), first),
                };
                let (definition, indexes) = parse_register_table_def(&ctx, def_val)?;
                let res = store
                    .register_plugin_table(scope, &active_plugin.get(), &name, &definition, &indexes)
                    .map_err(|e| throw_err(&ctx, e))?;
                let json = serde_json::to_value(&res)
                    .map_err(|e| throw_err(&ctx, format!("serialize register result error: {e}")))?;
                json_to_js_val(&ctx, &json)
            },
        )
    };

    obj.set(
        "registerPluginTable",
        make_register_fn(active_plugin.clone(), store.clone())?,
    )?;
    obj.set(
        "registerTable",
        make_register_fn(active_plugin.clone(), store.clone())?,
    )?;

    let tag_tname = active_plugin.clone();
    obj.set(
        "tableName",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, short_name: Opt<String>| -> Result<String> {
                resolve_plugin_table_name(&tag_tname.get(), short_name.0.as_deref())
                    .map_err(|e| throw_err(&ctx, e.to_string()))
            },
        )?,
    )?;

    let tag_exec = active_plugin.clone();
    let store_exec = store.clone();
    obj.set(
        "exec",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, sql: String, params: Opt<Value<'js>>| -> Result<Value<'js>> {
                tag_exec
                    .ensure_not_render("fs.db.exec")
                    .map_err(|e| throw_err(&ctx, e))?;
                let bound = parse_sql_params(&ctx, params)?;
                let res = store_exec
                    .exec_plugin_sql(scope, &tag_exec.get(), &sql, &bound)
                    .map_err(|e| throw_err(&ctx, e))?;
                let json = serde_json::to_value(&res)
                    .map_err(|e| throw_err(&ctx, format!("serialize exec result error: {e}")))?;
                json_to_js_val(&ctx, &json)
            },
        )?,
    )?;

    let store_q = store.clone();
    obj.set(
        "query",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, sql: String, params: Opt<Value<'js>>| -> Result<Value<'js>> {
                let bound = parse_sql_params(&ctx, params)?;
                let rows = store_q
                    .query_plugin_sql(scope, &sql, &bound)
                    .map_err(|e| throw_err(&ctx, e))?;
                let arr = Array::new(ctx.clone())?;
                for (i, row) in rows.iter().enumerate() {
                    arr.set(i, sql_row_to_js(&ctx, row)?)?;
                }
                Ok(arr.into_value())
            },
        )?,
    )?;

    let store_q1 = store.clone();
    obj.set(
        "queryOne",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, sql: String, params: Opt<Value<'js>>| -> Result<Value<'js>> {
                let bound = parse_sql_params(&ctx, params)?;
                let rows = store_q1
                    .query_plugin_sql(scope, &sql, &bound)
                    .map_err(|e| throw_err(&ctx, e))?;
                match rows.first() {
                    Some(row) => Ok(sql_row_to_js(&ctx, row)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;

    let tag_tables = active_plugin.clone();
    let store_tables = store.clone();
    obj.set(
        "tables",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
            let list = store_tables
                .list_plugin_tables(scope, &tag_tables.get())
                .map_err(|e| throw_err(&ctx, e))?;
            let json = serde_json::to_value(&list)
                .map_err(|e| throw_err(&ctx, format!("serialize tables error: {e}")))?;
            json_to_js_val(&ctx, &json)
        })?,
    )?;

    let tag_drop = active_plugin;
    let store_drop = store;
    obj.set(
        "dropTable",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: Opt<String>| -> Result<bool> {
                tag_drop
                    .ensure_not_render("fs.db.dropTable")
                    .map_err(|e| throw_err(&ctx, e))?;
                store_drop
                    .drop_plugin_table(scope, &tag_drop.get(), name.0.as_deref().unwrap_or(""))
                    .map_err(|e| throw_err(&ctx, e))
            },
        )?,
    )?;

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

        ctx.with(|ctx| {
            let store = PluginStateStore::new();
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

                        // fs.state roundtrip + push cap
                        if (fs.state.get("missing", 42) !== 42) throw new Error("state default");
                        fs.state.set("cfg", { enabled: true, tag: "shiro" });
                        if (fs.state.get("cfg").tag !== "shiro") throw new Error("state set/get");
                        fs.state.push("hits", { n: 1 }, 2);
                        fs.state.push("hits", { n: 2 }, 2);
                        fs.state.push("hits", { n: 3 }, 2);
                        const hits = fs.state.get("hits");
                        if (hits.length !== 2 || hits[0].n !== 2 || hits[1].n !== 3) throw new Error("state push cap");
                        if (!fs.state.delete("cfg")) throw new Error("state delete");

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
                r#"fs.state.set("k", 1)"#,
                r#"fs.state.delete("k")"#,
                r#"fs.state.clear()"#,
                r#"fs.state.push("arr", 1)"#,
                r#"fs.records.append({ kind: "k", title: "t" })"#,
                r#"fs.records.delete(1)"#,
                r#"fs.records.clear()"#,
                r#"fs.db.exec("SELECT 1")"#,
                r#"fs.db.registerTable("t", "id INTEGER")"#,
                r#"fs.db.dropTable("t")"#,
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
            assert!(c.eval::<Value, _>(r#"fs.state.set("k", 1)"#).is_err());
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
                        if (!Object.isFrozen(globalThis.floatsuite.state)) return false;
                        try { globalThis.floatsuite.state.get = () => "hacked"; } catch (_) {}
                        try { globalThis.floatsuite = {}; } catch (_) {}
                        return typeof globalThis.floatsuite.state.get === "function"
                            && globalThis.floatsuite.state.get("x") !== "hacked";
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
    fn attach_workspace_store_atomically_swaps_db_and_buckets() {
        let dir_a = tempfile::tempdir().expect("ws a");
        let dir_b = tempfile::tempdir().expect("ws b");
        let db_a = Arc::new(PluginDataStore::open(&dir_a.path().join("data.db")).expect("db a"));
        let db_b = Arc::new(PluginDataStore::open(&dir_b.path().join("data.db")).expect("db b"));

        let store = PluginStateStore::new();
        store.attach_workspace_store(Some(Arc::clone(&db_a)));
        store
            .push("p1", "items".to_owned(), serde_json::json!("from-A"), None)
            .expect("push a");
        assert_eq!(store.revision("p1"), 1);

        // Concurrent writer hammering push while swapping to Workspace B.
        let writer_store = store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut i = 0u32;
            while !stop_w.load(Ordering::Acquire) && i < 200 {
                let _ = writer_store.push("p1", "items".to_owned(), serde_json::json!(i), None);
                i += 1;
            }
        });
        std::thread::sleep(Duration::from_millis(2));
        store.attach_workspace_store(Some(Arc::clone(&db_b)));
        stop.store(true, Ordering::Release);
        handle.join().expect("join");

        // Workspace B's DB must NEVER contain Workspace A's `"from-A"` sentinel!
        let b_kv = db_b.load_all_kv().expect("load b");
        if let Some(p1_map) = b_kv.get("p1")
            && let Some((val, _)) = p1_map.get("items")
        {
            let text = serde_json::to_string(val).unwrap();
            assert!(
                !text.contains("from-A"),
                "Workspace A data leaked into Workspace B DB: {text}"
            );
        }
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
}
