//! Dedicated background task engine (`PluginTaskPool` + `fs.task.*`) executing exported
//! `onTask(name, payload, task)` handlers asynchronously off the proxy/UI lanes.
//!
//! Features:
//! - Fixed 4-thread worker pool (each owning an isolated QuickJS `WorkerVm`)
//! - Per-plugin in-flight quota (`8` queued+running) and global queue cap (`64`)
//! - Optional `dedupeKey` preventing duplicate background probes for the same target
//! - Cooperative cancellation (`task.isCancelled()`, QuickJS interrupt + native IO abort)
//! - Throttled progress updates (`>= 120ms`) notifying open plugin UI tabs via `StateChangeSink`
//! - `DryRun` capture queue so `verify::check_plugin_source` can synchronously validate `onTask`

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use floatsuite_core::workspace::PluginRuntimeConfig;

use crate::host_api::PluginStateStore;
use crate::quickjs::WorkerVm;
use crate::runtime::{CompiledPlugin, LogSink};
use crate::types::{PluginLogLevel, PluginTaskStatus, PluginTaskSummary};

pub const MAX_INFLIGHT_TASKS_PER_PLUGIN: usize = 8;
pub const MAX_GLOBAL_INFLIGHT_TASKS: usize = 64;
const MAX_FINISHED_TASKS_PER_PLUGIN: usize = 50;
pub const MAX_TASK_LOG_LINES: usize = 50;
pub const DEFAULT_TASK_TIMEOUT_MS: u64 = 600_000;
pub const MAX_TASK_TIMEOUT_MS: u64 = 1_800_000;
const PROGRESS_NOTIFY_MIN_INTERVAL: Duration = Duration::from_millis(120);

/// Callback resolving the latest `(generation, CompiledPlugin)` snapshot for a plugin ID.
pub type PluginLookup = Arc<dyn Fn(&str) -> Option<(u64, CompiledPlugin)> + Send + Sync>;

/// Queued dry-run task request captured when `PluginTaskManager` runs in `DryRun` mode.
#[derive(Debug, Clone)]
pub struct DryRunTaskRequest {
    pub id: String,
    pub plugin_id: String,
    pub name: String,
    pub title: String,
    pub task_ref: Option<String>,
    pub payload: serde_json::Value,
    pub cancel: Arc<AtomicBool>,
}

struct TaskRecord {
    summary: PluginTaskSummary,
    dedupe_key: Option<String>,
    cancel: Arc<AtomicBool>,
    last_progress_notify: Instant,
}

struct QueuedTask {
    id: String,
    plugin_id: String,
    name: String,
    title: String,
    task_ref: Option<String>,
    payload: serde_json::Value,
    timeout_ms: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct TaskManagerState {
    tasks: HashMap<String, TaskRecord>,
    order_by_plugin: HashMap<String, VecDeque<String>>,
    dry_run_queue: VecDeque<DryRunTaskRequest>,
}

const TASK_WORKER_IDLE_POLL: Duration = Duration::from_millis(250);

/// Thread-safe background task coordinator shared across `PluginManager`, `PluginStateStore`,
/// QuickJS worker threads, and the dynamically resizable `PluginTaskPool`.
pub struct PluginTaskManager {
    state: Arc<Mutex<TaskManagerState>>,
    seq: AtomicU64,
    tx: Mutex<Option<Sender<QueuedTask>>>,
    rx: Option<Receiver<QueuedTask>>,
    target_workers: Arc<AtomicUsize>,
    live_workers: Arc<AtomicUsize>,
    next_worker_idx: AtomicUsize,
    workers: Mutex<Vec<JoinHandle<()>>>,
    lookup: Option<PluginLookup>,
    log_sink: Option<LogSink>,
    state_store: PluginStateStore,
    dry_run: bool,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl PluginTaskManager {
    /// Creates a live background task pool sized from `state_store.runtime_config()`.
    pub fn new(
        lookup: PluginLookup,
        log_sink: LogSink,
        state_store: PluginStateStore,
    ) -> Arc<Self> {
        let initial_threads = state_store
            .runtime_config()
            .task_worker_threads
            .clamp(1, 64);
        let (tx, rx) = unbounded::<QueuedTask>();
        let mgr = Arc::new(Self {
            state: Arc::new(Mutex::new(TaskManagerState::default())),
            seq: AtomicU64::new(1),
            tx: Mutex::new(Some(tx)),
            rx: Some(rx),
            target_workers: Arc::new(AtomicUsize::new(initial_threads)),
            live_workers: Arc::new(AtomicUsize::new(0)),
            next_worker_idx: AtomicUsize::new(0),
            workers: Mutex::new(Vec::with_capacity(initial_threads)),
            lookup: Some(Arc::clone(&lookup)),
            log_sink: Some(Arc::clone(&log_sink)),
            state_store: state_store.clone(),
            dry_run: false,
        });
        mgr.resize_workers(initial_threads);
        mgr
    }

    /// Creates a threadless dry-run task manager used by `verify::check_plugin_source`.
    pub fn new_dry_run(state_store: PluginStateStore) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(TaskManagerState::default())),
            seq: AtomicU64::new(1),
            tx: Mutex::new(None),
            rx: None,
            target_workers: Arc::new(AtomicUsize::new(0)),
            live_workers: Arc::new(AtomicUsize::new(0)),
            next_worker_idx: AtomicUsize::new(0),
            workers: Mutex::new(Vec::new()),
            lookup: None,
            log_sink: None,
            state_store,
            dry_run: true,
        })
    }

    /// Dynamically resizes the background `onTask` worker pool without restarting or dropping tasks.
    pub fn resize_workers(self: &Arc<Self>, desired: usize) {
        if self.dry_run {
            return;
        }
        let desired = desired.clamp(1, 64);
        self.target_workers.store(desired, Ordering::Release);
        let (Some(rx), Some(lookup), Some(log_sink)) = (&self.rx, &self.lookup, &self.log_sink)
        else {
            return;
        };
        let mut handles = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        handles.retain(|h| !h.is_finished());
        while self.live_workers.load(Ordering::Acquire) < desired {
            let idx = self.next_worker_idx.fetch_add(1, Ordering::Relaxed);
            self.live_workers.fetch_add(1, Ordering::AcqRel);
            let rx_c = rx.clone();
            let mgr_weak = Arc::downgrade(self);
            let lookup_c = Arc::clone(lookup);
            let sink_c = Arc::clone(log_sink);
            let store_c = self.state_store.clone();
            let target_c = Arc::clone(&self.target_workers);
            let live_c = Arc::clone(&self.live_workers);
            match thread::Builder::new()
                .name(format!("floatsuite-qjs-task-{idx}"))
                .spawn(move || {
                    task_worker_loop(rx_c, mgr_weak, lookup_c, sink_c, store_c, target_c, live_c)
                }) {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    self.live_workers.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
            }
        }
    }

    /// Applies updated runtime pool configuration (resizing background workers live).
    pub fn apply_runtime_config(self: &Arc<Self>, config: &PluginRuntimeConfig) {
        self.resize_workers(config.normalized().task_worker_threads);
    }

    /// Returns the configured target worker thread count for the background task pool.
    pub fn target_worker_count(&self) -> usize {
        self.target_workers.load(Ordering::Acquire)
    }

    /// Returns the current number of live worker threads in the background task pool.
    pub fn live_worker_count(&self) -> usize {
        self.live_workers.load(Ordering::Acquire)
    }

    /// Spawns (or deduplicates) a background task for `plugin_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &self,
        plugin_id: &str,
        name: String,
        payload: serde_json::Value,
        title: Option<String>,
        timeout_ms: Option<u64>,
        dedupe_key: Option<String>,
        task_ref: Option<String>,
    ) -> Result<PluginTaskSummary, String> {
        if name.trim().is_empty() {
            return Err("fs.task.spawn requires non-empty task name".to_owned());
        }
        if !self.dry_run {
            let Some(lookup) = &self.lookup else {
                return Err("task manager is unavailable".to_owned());
            };
            let Some((_, compiled)) = lookup(plugin_id) else {
                return Err(format!("plugin '{plugin_id}' is not loaded"));
            };
            if !compiled.has_task_hook {
                return Err(format!(
                    "plugin '{plugin_id}' does not export onTask(name, payload, task)"
                ));
            }
        }

        let rt_cfg = self.state_store.runtime_config();
        let max_timeout_ms = rt_cfg.max_task_timeout_ms().max(50);
        let default_timeout_ms = rt_cfg.default_task_timeout_ms().clamp(50, max_timeout_ms);
        let eff_timeout = timeout_ms
            .unwrap_or(default_timeout_ms)
            .clamp(50, max_timeout_ms);
        let max_per_plugin = rt_cfg.max_inflight_tasks_per_plugin.max(1);
        let max_global = rt_cfg.max_global_inflight_tasks.max(max_per_plugin);
        let display_title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| name.clone());
        let dedupe_clean = dedupe_key.filter(|k| !k.trim().is_empty());
        let ref_clean = task_ref.filter(|r| !r.trim().is_empty());

        let (summary, cancel) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());

            // 1) Deduplicate against active (Queued/Running) task for this plugin.
            if let Some(ref key) = dedupe_clean
                && let Some(ids) = st.order_by_plugin.get(plugin_id)
            {
                for tid in ids.iter().rev() {
                    if let Some(rec) = st.tasks.get(tid)
                        && matches!(
                            rec.summary.status,
                            PluginTaskStatus::Queued | PluginTaskStatus::Running
                        )
                        && rec.dedupe_key.as_deref() == Some(key.as_str())
                    {
                        return Ok(rec.summary.clone());
                    }
                }
            }

            // 2) Enforce per-plugin and global in-flight caps.
            let mut plugin_inflight = 0usize;
            let mut global_inflight = 0usize;
            for rec in st.tasks.values() {
                if matches!(
                    rec.summary.status,
                    PluginTaskStatus::Queued | PluginTaskStatus::Running
                ) {
                    global_inflight += 1;
                    if rec.summary.plugin_id == plugin_id {
                        plugin_inflight += 1;
                    }
                }
            }
            if plugin_inflight >= max_per_plugin {
                return Err(format!(
                    "fs.task.spawn: plugin '{plugin_id}' reached max {max_per_plugin} concurrent/queued tasks"
                ));
            }
            if global_inflight >= max_global {
                return Err(format!(
                    "fs.task.spawn: global task queue reached limit ({max_global})"
                ));
            }

            let id = format!("task-{}", self.seq.fetch_add(1, Ordering::AcqRel));
            let cancel = Arc::new(AtomicBool::new(false));
            let summary = PluginTaskSummary {
                id: id.clone(),
                plugin_id: plugin_id.to_owned(),
                name: name.clone(),
                title: display_title.clone(),
                task_ref: ref_clean.clone(),
                payload: payload.clone(),
                status: PluginTaskStatus::Queued,
                progress: 0,
                total: 0,
                message: String::new(),
                logs: Vec::new(),
                created_at_ms: now_ms(),
                started_at_ms: None,
                finished_at_ms: None,
                error: None,
                result: None,
            };
            st.tasks.insert(
                id.clone(),
                TaskRecord {
                    summary: summary.clone(),
                    dedupe_key: dedupe_clean,
                    cancel: Arc::clone(&cancel),
                    last_progress_notify: Instant::now()
                        .checked_sub(Duration::from_secs(1))
                        .unwrap_or_else(Instant::now),
                },
            );
            let order = st.order_by_plugin.entry(plugin_id.to_owned()).or_default();
            order.push_back(id.clone());
            prune_finished_locked(&mut st, plugin_id);

            if self.dry_run {
                st.dry_run_queue.push_back(DryRunTaskRequest {
                    id,
                    plugin_id: plugin_id.to_owned(),
                    name: name.clone(),
                    title: display_title.clone(),
                    task_ref: ref_clean.clone(),
                    payload: payload.clone(),
                    cancel: Arc::clone(&cancel),
                });
            }
            (summary, cancel)
        };

        if !self.dry_run {
            let send_err = {
                let tx_guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
                match tx_guard.as_ref() {
                    None => Some("plugin task pool shut down".to_owned()),
                    Some(tx) => tx
                        .send(QueuedTask {
                            id: summary.id.clone(),
                            plugin_id: plugin_id.to_owned(),
                            name,
                            title: display_title,
                            task_ref: ref_clean,
                            payload,
                            timeout_ms: eff_timeout,
                            cancel,
                        })
                        .err()
                        .map(|_| "plugin task pool disconnected".to_owned()),
                }
            };
            if let Some(err) = send_err {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.tasks.remove(&summary.id);
                if let Some(order) = st.order_by_plugin.get_mut(plugin_id) {
                    order.retain(|id| id != &summary.id);
                }
                return Err(err);
            }
        }

        self.state_store.notify_plugin_changed(plugin_id);

        Ok(summary)
    }

    /// Pops the next queued dry-run task request (used by `verify::check_plugin_source`).
    pub fn pop_dry_run_task(&self) -> Option<DryRunTaskRequest> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dry_run_queue
            .pop_front()
    }

    /// Updates progress for a running task (throttled UI change notification unless `force` is
    /// `true`, which always flushes immediately).
    pub fn update_progress(
        &self,
        task_id: &str,
        progress: u64,
        total: u64,
        message: String,
        force: bool,
    ) {
        let notify_pid = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = st.tasks.get_mut(task_id) else {
                return;
            };
            rec.summary.progress = progress;
            rec.summary.total = total;
            rec.summary.message = message;
            if force || rec.last_progress_notify.elapsed() >= PROGRESS_NOTIFY_MIN_INTERVAL {
                rec.last_progress_notify = Instant::now();
                Some(rec.summary.plugin_id.clone())
            } else {
                None
            }
        };
        if let Some(pid) = notify_pid {
            self.state_store.notify_plugin_changed(&pid);
        }
    }

    /// Appends a log line emitted via `task.log(msg)` to the task's bounded ring buffer (retaining
    /// the last [`MAX_TASK_LOG_LINES`] lines).
    pub fn append_log(&self, task_id: &str, message: String) {
        let notify_pid = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = st.tasks.get_mut(task_id) else {
                return;
            };
            rec.summary.logs.push(message);
            if rec.summary.logs.len() > MAX_TASK_LOG_LINES {
                let excess = rec.summary.logs.len() - MAX_TASK_LOG_LINES;
                rec.summary.logs.drain(0..excess);
            }
            if rec.last_progress_notify.elapsed() >= PROGRESS_NOTIFY_MIN_INTERVAL {
                rec.last_progress_notify = Instant::now();
                Some(rec.summary.plugin_id.clone())
            } else {
                None
            }
        };
        if let Some(pid) = notify_pid {
            self.state_store.notify_plugin_changed(&pid);
        }
    }

    /// Marks a task as running. Returns `true` if the task transitioned to `Running`, or `false`
    /// if it was already cancelled or removed (callers must skip VM invocation when `false`).
    pub fn mark_running(&self, task_id: &str) -> bool {
        let (started, pid) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = st.tasks.get_mut(task_id) else {
                return false;
            };
            let started = if rec.cancel.load(Ordering::Acquire) {
                rec.summary.status = PluginTaskStatus::Cancelled;
                rec.summary.finished_at_ms = Some(now_ms());
                false
            } else {
                rec.summary.status = PluginTaskStatus::Running;
                rec.summary.started_at_ms = Some(now_ms());
                true
            };
            (started, rec.summary.plugin_id.clone())
        };
        self.state_store.notify_plugin_changed(&pid);
        started
    }

    /// Records terminal status (Done / Error / Cancelled) and triggers immediate UI refresh.
    pub fn mark_finished(
        &self,
        task_id: &str,
        status: PluginTaskStatus,
        result: Option<serde_json::Value>,
        error: Option<String>,
    ) {
        let pid = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = st.tasks.get_mut(task_id) else {
                return;
            };
            let plugin_id = rec.summary.plugin_id.clone();
            rec.summary.status = status;
            rec.summary.finished_at_ms = Some(now_ms());
            if let Some(res) = result {
                rec.summary.result = Some(res);
            }
            if let Some(err) = error {
                rec.summary.error = Some(err);
            }
            prune_finished_locked(&mut st, &plugin_id);
            plugin_id
        };
        self.state_store.notify_plugin_changed(&pid);
    }

    /// Lists tasks for `plugin_id` (most recent first).
    pub fn list_for_plugin(&self, plugin_id: &str) -> Vec<PluginTaskSummary> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(order) = st.order_by_plugin.get(plugin_id) else {
            return Vec::new();
        };
        order
            .iter()
            .rev()
            .filter_map(|id| st.tasks.get(id).map(|r| r.summary.clone()))
            .collect()
    }

    /// Fetches a single task summary belonging to `plugin_id`.
    pub fn get(&self, plugin_id: &str, task_id: &str) -> Option<PluginTaskSummary> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tasks
            .get(task_id)
            .filter(|r| r.summary.plugin_id == plugin_id)
            .map(|r| r.summary.clone())
    }

    /// Cancels a single in-flight task belonging to `plugin_id`.
    pub fn cancel(&self, plugin_id: &str, task_id: &str) -> bool {
        let cancelled = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = st.tasks.get_mut(task_id) else {
                return false;
            };
            if rec.summary.plugin_id != plugin_id {
                return false;
            }
            if !matches!(
                rec.summary.status,
                PluginTaskStatus::Queued | PluginTaskStatus::Running
            ) {
                return false;
            }
            rec.cancel.store(true, Ordering::Release);
            if rec.summary.status == PluginTaskStatus::Queued {
                rec.summary.status = PluginTaskStatus::Cancelled;
                rec.summary.finished_at_ms = Some(now_ms());
            }
            true
        };
        if cancelled {
            self.state_store.notify_plugin_changed(plugin_id);
        }
        cancelled
    }

    /// Cancels all in-flight tasks for `plugin_id`.
    pub fn cancel_plugin(&self, plugin_id: &str) -> usize {
        let count = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut n = 0usize;
            for rec in st.tasks.values_mut() {
                if rec.summary.plugin_id == plugin_id
                    && matches!(
                        rec.summary.status,
                        PluginTaskStatus::Queued | PluginTaskStatus::Running
                    )
                {
                    rec.cancel.store(true, Ordering::Release);
                    if rec.summary.status == PluginTaskStatus::Queued {
                        rec.summary.status = PluginTaskStatus::Cancelled;
                        rec.summary.finished_at_ms = Some(now_ms());
                    }
                    n += 1;
                }
            }
            n
        };
        if count > 0 {
            self.state_store.notify_plugin_changed(plugin_id);
        }
        count
    }

    /// Cancels all in-flight tasks across all plugins (e.g. on reload or workspace switch).
    /// Returns the total number of cancelled tasks.
    pub fn cancel_all(&self) -> usize {
        let (cancelled_count, affected_plugins): (usize, Vec<String>) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut count = 0usize;
            let mut pids = Vec::new();
            for rec in st.tasks.values_mut() {
                if matches!(
                    rec.summary.status,
                    PluginTaskStatus::Queued | PluginTaskStatus::Running
                ) {
                    rec.cancel.store(true, Ordering::Release);
                    if rec.summary.status == PluginTaskStatus::Queued {
                        rec.summary.status = PluginTaskStatus::Cancelled;
                        rec.summary.finished_at_ms = Some(now_ms());
                    }
                    count += 1;
                    if !pids.contains(&rec.summary.plugin_id) {
                        pids.push(rec.summary.plugin_id.clone());
                    }
                }
            }
            (count, pids)
        };
        for pid in affected_plugins {
            self.state_store.notify_plugin_changed(&pid);
        }
        cancelled_count
    }

    /// Cancels all in-flight tasks and removes all task records across every plugin
    /// (used on workspace close/switch so task history never leaks across workspaces).
    pub fn clear_all(&self) {
        let affected_plugins: Vec<String> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut pids = Vec::new();
            for rec in st.tasks.values() {
                if matches!(
                    rec.summary.status,
                    PluginTaskStatus::Queued | PluginTaskStatus::Running
                ) {
                    rec.cancel.store(true, Ordering::Release);
                }
                if !pids.contains(&rec.summary.plugin_id) {
                    pids.push(rec.summary.plugin_id.clone());
                }
            }
            st.tasks.clear();
            st.order_by_plugin.clear();
            st.dry_run_queue.clear();
            pids
        };
        for pid in affected_plugins {
            self.state_store.notify_plugin_changed(&pid);
        }
    }

    /// Cancels any in-flight tasks and removes all task records for a removed plugin.
    pub fn remove_plugin(&self, plugin_id: &str) {
        let had_any = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(order) = st.order_by_plugin.remove(plugin_id) else {
                return;
            };
            let any = !order.is_empty();
            for id in order {
                if let Some(rec) = st.tasks.remove(&id)
                    && matches!(
                        rec.summary.status,
                        PluginTaskStatus::Queued | PluginTaskStatus::Running
                    )
                {
                    rec.cancel.store(true, Ordering::Release);
                }
            }
            st.dry_run_queue.retain(|r| r.plugin_id != plugin_id);
            any
        };
        if had_any {
            self.state_store.notify_plugin_changed(plugin_id);
        }
    }

    /// Removes finished (`Done`/`Error`/`Cancelled`) tasks for `plugin_id`.
    pub fn clear_finished(&self, plugin_id: &str) -> usize {
        let removed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let TaskManagerState {
                tasks,
                order_by_plugin,
                ..
            } = &mut *st;
            let Some(order) = order_by_plugin.get_mut(plugin_id) else {
                return 0;
            };
            let mut keep = VecDeque::new();
            let mut to_remove = Vec::new();
            while let Some(id) = order.pop_front() {
                let is_inflight = tasks.get(&id).is_some_and(|r| {
                    matches!(
                        r.summary.status,
                        PluginTaskStatus::Queued | PluginTaskStatus::Running
                    )
                });
                if is_inflight {
                    keep.push_back(id);
                } else {
                    to_remove.push(id);
                }
            }
            *order = keep;
            let count = to_remove.len();
            for id in to_remove {
                tasks.remove(&id);
            }
            count
        };
        if removed > 0 {
            self.state_store.notify_plugin_changed(plugin_id);
        }
        removed
    }
}

impl Drop for PluginTaskManager {
    fn drop(&mut self) {
        self.target_workers.store(0, Ordering::Release);
        let _ = self.cancel_all();
        if let Ok(mut guard) = self.tx.lock() {
            guard.take();
        }
        if let Ok(mut workers) = self.workers.lock() {
            for handle in workers.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

fn prune_finished_locked(st: &mut TaskManagerState, plugin_id: &str) {
    let Some(order) = st.order_by_plugin.get_mut(plugin_id) else {
        return;
    };
    let finished_ids: Vec<String> = order
        .iter()
        .filter(|id| {
            st.tasks.get(*id).is_some_and(|r| {
                !matches!(
                    r.summary.status,
                    PluginTaskStatus::Queued | PluginTaskStatus::Running
                )
            })
        })
        .cloned()
        .collect();
    if finished_ids.len() <= MAX_FINISHED_TASKS_PER_PLUGIN {
        return;
    }
    let excess = finished_ids.len() - MAX_FINISHED_TASKS_PER_PLUGIN;
    let drop_set: Vec<String> = finished_ids.into_iter().take(excess).collect();
    order.retain(|id| !drop_set.contains(id));
    for id in drop_set {
        st.tasks.remove(&id);
    }
}

fn try_claim_task_shrink(live: &AtomicUsize, target: &AtomicUsize) -> bool {
    let mut cur = live.load(Ordering::Acquire);
    while cur > target.load(Ordering::Acquire) {
        match live.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

struct LiveTaskWorkerGuard {
    live: Arc<AtomicUsize>,
    decremented: bool,
}

impl LiveTaskWorkerGuard {
    fn new(live: Arc<AtomicUsize>) -> Self {
        Self {
            live,
            decremented: false,
        }
    }

    fn try_claim_shrink(&mut self, target: &AtomicUsize) -> bool {
        if self.decremented {
            return true;
        }
        if try_claim_task_shrink(&self.live, target) {
            self.decremented = true;
            true
        } else {
            false
        }
    }
}

impl Drop for LiveTaskWorkerGuard {
    fn drop(&mut self) {
        if !self.decremented {
            self.live.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn task_worker_loop(
    rx: Receiver<QueuedTask>,
    mgr_weak: Weak<PluginTaskManager>,
    lookup: PluginLookup,
    log_sink: LogSink,
    state_store: PluginStateStore,
    target_workers: Arc<AtomicUsize>,
    live_workers: Arc<AtomicUsize>,
) {
    let mut live_guard = LiveTaskWorkerGuard::new(live_workers);
    let mut vm: Option<WorkerVm> = None;

    loop {
        let task = match rx.recv_timeout(TASK_WORKER_IDLE_POLL) {
            Ok(task) => task,
            Err(RecvTimeoutError::Timeout) => {
                if live_guard.try_claim_shrink(&target_workers) {
                    return;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                return;
            }
        };
        let Some(mgr) = mgr_weak.upgrade() else {
            break;
        };
        if task.cancel.load(Ordering::Acquire) {
            mgr.mark_finished(&task.id, PluginTaskStatus::Cancelled, None, None);
            continue;
        }
        let Some((generation, compiled)) = lookup(&task.plugin_id) else {
            mgr.mark_finished(
                &task.id,
                PluginTaskStatus::Error,
                None,
                Some(format!("plugin '{}' is no longer loaded", task.plugin_id)),
            );
            continue;
        };
        if !compiled.has_task_hook {
            mgr.mark_finished(
                &task.id,
                PluginTaskStatus::Error,
                None,
                Some("plugin does not export onTask(name, payload, task)".to_owned()),
            );
            continue;
        }
        if vm.is_none() {
            match WorkerVm::new(Arc::clone(&log_sink), state_store.clone()) {
                Ok(created) => vm = Some(created),
                Err(err) => {
                    mgr.mark_finished(
                        &task.id,
                        PluginTaskStatus::Error,
                        None,
                        Some(err.to_string()),
                    );
                    continue;
                }
            }
        }
        if !mgr.mark_running(&task.id) {
            continue;
        }
        drop(mgr);

        let mgr_prog = Weak::clone(&mgr_weak);
        let tid_prog = task.id.clone();
        let progress_cb = Arc::new(move |done: u64, total: u64, msg: String, force: bool| {
            if let Some(m) = mgr_prog.upgrade() {
                m.update_progress(&tid_prog, done, total, msg, force);
            }
        });
        let mgr_log = Weak::clone(&mgr_weak);
        let tid_log = task.id.clone();
        let task_log_cb = Arc::new(move |msg: String| {
            if let Some(m) = mgr_log.upgrade() {
                m.append_log(&tid_log, msg);
            }
        });

        let active_vm = vm.as_mut().expect("vm initialized");
        let res = active_vm.invoke_task(
            generation,
            &compiled,
            &task.id,
            &task.name,
            &task.title,
            task.task_ref.as_deref(),
            &task.payload,
            task.timeout_ms,
            Arc::clone(&task.cancel),
            progress_cb,
            task_log_cb,
            &log_sink,
            &state_store,
        );

        let reset_vm = task.cancel.load(Ordering::Acquire) || crate::pool::should_reset_worker_vm(&res);

        if let Some(mgr) = mgr_weak.upgrade() {
            if task.cancel.load(Ordering::Acquire) {
                mgr.mark_finished(&task.id, PluginTaskStatus::Cancelled, None, None);
            } else {
                match res {
                    Ok(val) => mgr.mark_finished(&task.id, PluginTaskStatus::Done, val, None),
                    Err(err) => {
                        let msg = err.to_string();
                        log_sink(
                            &task.plugin_id,
                            PluginLogLevel::Error,
                            format!("onTask({}) error: {msg}", task.name),
                        );
                        mgr.mark_finished(&task.id, PluginTaskStatus::Error, None, Some(msg));
                    }
                }
            }
        }

        if reset_vm {
            vm = None;
        }
        if live_guard.try_claim_shrink(&target_workers) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_task_manager_has_no_arc_cycle_and_joins_workers() {
        let store = PluginStateStore::new();
        let lookup: PluginLookup = Arc::new(|_| None);
        let sink: LogSink = Arc::new(|_, _, _| {});
        let mgr = PluginTaskManager::new(lookup, sink, store.clone());
        store.attach_task_manager(Some(&mgr));
        let weak = Arc::downgrade(&mgr);
        assert!(store.task_manager().is_some());
        drop(mgr);
        assert!(
            weak.upgrade().is_none(),
            "PluginTaskManager must drop immediately without Arc reference cycle"
        );
        assert!(store.task_manager().is_none());

        let dry = PluginTaskManager::new_dry_run(store.clone());
        store.attach_task_manager(Some(&dry));
        let dry_weak = Arc::downgrade(&dry);
        drop(dry);
        assert!(dry_weak.upgrade().is_none());
    }

    #[test]
    fn task_manager_cancel_all_returns_task_count_and_mark_running_skips_cancelled() {
        let store = PluginStateStore::new();
        let dry = PluginTaskManager::new_dry_run(store);

        let t1 = dry
            .spawn("p1", "job1".to_owned(), serde_json::Value::Null, None, None, None, None)
            .expect("t1");
        let t2 = dry
            .spawn("p1", "job2".to_owned(), serde_json::Value::Null, None, None, None, None)
            .expect("t2");
        let _t3 = dry
            .spawn("p1", "job3".to_owned(), serde_json::Value::Null, None, None, None, None)
            .expect("t3");

        // Cancelling t1 before mark_running must cause mark_running to return false.
        assert!(dry.cancel("p1", &t1.id));
        assert!(
            !dry.mark_running(&t1.id),
            "mark_running must return false for already-cancelled task"
        );

        // cancel_all must return the count of cancelled tasks (2 remaining: t2 + t3), not 1 plugin!
        assert_eq!(dry.cancel_all(), 2);
        assert!(!dry.mark_running(&t2.id));

        // clear_all wipes all finished/cancelled task records cleanly.
        dry.clear_all();
        assert!(dry.list_for_plugin("p1").is_empty());
    }

    #[test]
    fn runtime_config_resizes_task_pool_and_updates_inflight_caps_dynamically() {
        let store = PluginStateStore::new();
        let lookup: PluginLookup = Arc::new(|_| None);
        let sink: LogSink = Arc::new(|_, _, _| {});
        let mgr = PluginTaskManager::new(lookup, sink, store.clone());
        assert_eq!(mgr.target_worker_count(), 4);
        assert_eq!(mgr.live_worker_count(), 4);

        // Scale UP live to 10 threads
        let mut cfg = PluginRuntimeConfig {
            task_worker_threads: 10,
            max_inflight_tasks_per_plugin: 2,
            ..Default::default()
        };
        store.set_runtime_config(cfg.clone());
        mgr.apply_runtime_config(&cfg);
        assert_eq!(mgr.target_worker_count(), 10);
        assert_eq!(mgr.live_worker_count(), 10);

        // Scale DOWN live to 2 threads; idle workers exit within poll interval
        cfg.task_worker_threads = 2;
        store.set_runtime_config(cfg.clone());
        mgr.apply_runtime_config(&cfg);
        assert_eq!(mgr.target_worker_count(), 2);
        let deadline = Instant::now() + Duration::from_secs(2);
        while mgr.live_worker_count() > 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(mgr.live_worker_count(), 2);

        // Dynamic per-plugin in-flight quota enforcement (set to 2 above)
        let dry = PluginTaskManager::new_dry_run(store.clone());
        assert!(
            dry.spawn("p1", "j1".to_owned(), serde_json::Value::Null, None, None, None, None)
                .is_ok()
        );
        assert!(
            dry.spawn("p1", "j2".to_owned(), serde_json::Value::Null, None, None, None, None)
                .is_ok()
        );
        let err = dry
            .spawn("p1", "j3".to_owned(), serde_json::Value::Null, None, None, None, None)
            .expect_err("3rd task must hit dynamic limit 2");
        assert!(err.contains("max 2"), "unexpected error: {err}");

        // Raising limit live allows spawning immediately
        cfg.max_inflight_tasks_per_plugin = 5;
        store.set_runtime_config(cfg);
        assert!(
            dry.spawn("p1", "j3".to_owned(), serde_json::Value::Null, None, None, None, None)
                .is_ok()
        );
    }

    #[test]
    fn task_ref_payload_log_ring_buffer_and_forced_progress_and_terminal_notify() {
        let notify_count = Arc::new(AtomicUsize::new(0));
        let notify_c = Arc::clone(&notify_count);
        let store = PluginStateStore::new();
        store.set_change_sink(Some(Arc::new(move |_pid, _rev| {
            notify_c.fetch_add(1, Ordering::SeqCst);
        })));
        let dry = PluginTaskManager::new_dry_run(store);

        // `ref` is independent of `dedupeKey`: two tasks with same `ref` but no `dedupeKey` do NOT dedupe.
        let t1 = dry
            .spawn(
                "p1",
                "scan".to_owned(),
                serde_json::json!({ "host": "a.test" }),
                Some("Scan A".to_owned()),
                None,
                None,
                Some("host:a.test".to_owned()),
            )
            .expect("t1");
        let t2 = dry
            .spawn(
                "p1",
                "scan".to_owned(),
                serde_json::json!({ "host": "a.test" }),
                Some("Scan A2".to_owned()),
                None,
                None,
                Some("host:a.test".to_owned()),
            )
            .expect("t2");
        assert_ne!(t1.id, t2.id, "ref must not implicitly dedupe without dedupeKey");
        assert_eq!(t1.task_ref.as_deref(), Some("host:a.test"));
        assert_eq!(t1.payload, serde_json::json!({ "host": "a.test" }));

        assert!(dry.mark_running(&t1.id));

        // Rapid unforced progress calls throttle UI notifications, while force=true always flushes.
        let before_prog = notify_count.load(Ordering::SeqCst);
        dry.update_progress(&t1.id, 1, 10, "step 1".to_owned(), false);
        let after_first = notify_count.load(Ordering::SeqCst);
        assert_eq!(after_first, before_prog + 1);
        dry.update_progress(&t1.id, 2, 10, "step 2".to_owned(), false);
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            after_first,
            "rapid unforced update should be throttled"
        );
        dry.update_progress(&t1.id, 3, 10, "step 3 forced".to_owned(), true);
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            after_first + 1,
            "force=true progress update must never be dropped by throttle"
        );

        // Bounded ring buffer keeps only the last MAX_TASK_LOG_LINES (50) log entries.
        for i in 0..65 {
            dry.append_log(&t1.id, format!("line-{i}"));
        }

        // Terminal mark_finished immediately notifies even right after a forced progress update.
        let before_finish = notify_count.load(Ordering::SeqCst);
        dry.mark_finished(
            &t1.id,
            PluginTaskStatus::Done,
            Some(serde_json::json!({ "hits": 3 })),
            None,
        );
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            before_finish + 1,
            "mark_finished must always notify immediately"
        );

        let snap = dry.get("p1", &t1.id).expect("summary");
        assert_eq!(snap.status, PluginTaskStatus::Done);
        assert_eq!(snap.logs.len(), MAX_TASK_LOG_LINES);
        assert_eq!(snap.logs.first().map(String::as_str), Some("line-15"));
        assert_eq!(snap.logs.last().map(String::as_str), Some("line-64"));

        // Verify JSON serialization uses canonical lowercase status and `ref` field name.
        let val = serde_json::to_value(&snap).expect("json");
        assert_eq!(val["status"], "done");
        assert_eq!(val["ref"], "host:a.test");
        assert_eq!(val["payload"]["host"], "a.test");
        assert_eq!(val["logs"].as_array().map(Vec::len), Some(50));
    }
}
