//! Interactive PTY terminal engine backed by `portable-pty` and `vt100`.

use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
#[cfg(windows)]
use portable_pty::ChildKiller;
use thiserror::Error;

const DEFAULT_SCROLLBACK: usize = 10_000;
const READ_BUFFER_BYTES: usize = 64 * 1024;
const WAKE_COALESCE_INTERVAL: Duration = Duration::from_millis(8);
const READER_JOIN_TIMEOUT: Duration = Duration::from_millis(200);
const WRITER_CHANNEL_CAP: usize = 256;

/// Small-buffer-optimized PTY write payload so interactive keystrokes, mouse reports, and
/// VT100 DSR/DA replies (<= 32 bytes) incur zero heap allocations.
enum WriteChunk {
    Inline { len: u8, buf: [u8; 32] },
    Heap(Vec<u8>),
}

impl WriteChunk {
    #[inline]
    fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= 32 {
            let mut buf = [0u8; 32];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Heap(bytes.to_vec())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

struct ReaderDoneSignal(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ReaderDoneSignal {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        cvar.notify_all();
    }
}

struct WakeState {
    last_wake: Option<Instant>,
    pending_deadline: Option<Instant>,
    closed: bool,
}

/// Coalesces rapid PTY output wakes while keeping interactive first-byte latency immediate.
///
/// The first output after an idle window (`>= WAKE_COALESCE_INTERVAL`) invokes `wake`
/// synchronously on the caller thread. Subsequent output within the coalescing window
/// schedules a single trailing wake on a lazily spawned timer thread so bursts never drop
/// their final frame and idle/interactive sessions spawn no extra thread.
struct WakeCoalescer {
    shared: Arc<(Mutex<WakeState>, Condvar)>,
    wake_armed: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
    dropped: Arc<AtomicBool>,
    timer_thread: Option<JoinHandle<()>>,
}

impl WakeCoalescer {
    #[cfg(test)]
    fn new(wake: Arc<dyn Fn() + Send + Sync>, dropped: Arc<AtomicBool>) -> Self {
        let shared = Arc::new((
            Mutex::new(WakeState {
                last_wake: None,
                pending_deadline: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        Self::with_shared(shared, wake, dropped)
    }

    fn with_shared(
        shared: Arc<(Mutex<WakeState>, Condvar)>,
        wake: Arc<dyn Fn() + Send + Sync>,
        dropped: Arc<AtomicBool>,
    ) -> Self {
        Self {
            shared,
            wake_armed: Arc::new(AtomicBool::new(false)),
            wake,
            dropped,
            timer_thread: None,
        }
    }

    fn notify_output(&mut self) {
        if self.dropped.load(Ordering::Acquire) {
            return;
        }
        // Fast path during bursts: a trailing timer wake is already armed, so skip
        // `Instant::now()` and the shared mutex until the timer thread clears the flag.
        if self.wake_armed.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        let fire_now = {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let due = state
                .last_wake
                .is_none_or(|last| now.saturating_duration_since(last) >= WAKE_COALESCE_INTERVAL);
            if due {
                state.last_wake = Some(now);
                state.pending_deadline = None;
                true
            } else {
                if state.pending_deadline.is_none() {
                    let last = state.last_wake.expect("checked above");
                    state.pending_deadline = Some(last + WAKE_COALESCE_INTERVAL);
                    self.wake_armed.store(true, Ordering::SeqCst);
                    cvar.notify_one();
                }
                false
            }
        };

        if fire_now {
            (self.wake)();
        } else if self.timer_thread.is_none() && !self.spawn_timer_thread() {
            // Fallback if OS rejects thread creation: clear pending and wake directly.
            let (lock, _) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.pending_deadline = None;
            state.last_wake = Some(Instant::now());
            self.wake_armed.store(false, Ordering::SeqCst);
            drop(state);
            (self.wake)();
        }
    }

    fn spawn_timer_thread(&mut self) -> bool {
        let shared = Arc::clone(&self.shared);
        let wake_armed = Arc::clone(&self.wake_armed);
        let wake = Arc::clone(&self.wake);
        let dropped = Arc::clone(&self.dropped);
        match std::thread::Builder::new()
            .name("floatsuite-pty-wake".to_owned())
            .spawn(move || {
                loop {
                    let should_wake = {
                        let (lock, cvar) = &*shared;
                        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if state.closed {
                                wake_armed.store(false, Ordering::SeqCst);
                                return;
                            }
                            match state.pending_deadline {
                                None => {
                                    state = cvar.wait(state).unwrap_or_else(PoisonError::into_inner);
                                }
                                Some(deadline) => {
                                    let now = Instant::now();
                                    if now >= deadline {
                                        state.pending_deadline = None;
                                        state.last_wake = Some(now);
                                        wake_armed.store(false, Ordering::SeqCst);
                                        break true;
                                    }
                                    let wait = deadline.saturating_duration_since(now);
                                    let (next_state, _) = cvar
                                        .wait_timeout(state, wait)
                                        .unwrap_or_else(PoisonError::into_inner);
                                    state = next_state;
                                }
                            }
                        }
                    };
                    if should_wake && !dropped.load(Ordering::Acquire) {
                        wake();
                    }
                }
            }) {
            Ok(handle) => {
                self.timer_thread = Some(handle);
                true
            }
            Err(_) => false,
        }
    }

    fn finish(mut self) {
        self.shutdown_timer();
        if !self.dropped.load(Ordering::Acquire) {
            (self.wake)();
        }
    }

    fn shutdown_timer(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.pending_deadline = None;
            state.closed = true;
            self.wake_armed.store(false, Ordering::SeqCst);
            cvar.notify_all();
        }
        if let Some(handle) = self.timer_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WakeCoalescer {
    fn drop(&mut self) {
        self.shutdown_timer();
    }
}

/// Configuration used to spawn a [`TerminalSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalConfig {
    pub cwd: PathBuf,
    pub rows: u16,
    pub cols: u16,
    pub shell: Option<String>,
    pub scrollback: usize,
    pub env: Vec<(String, String)>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            rows: 24,
            cols: 80,
            shell: None,
            scrollback: DEFAULT_SCROLLBACK,
            env: Vec::new(),
        }
    }
}

/// Terminal foreground or background color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Single rendered cell in a [`TerminalSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: TerminalColor,
    pub bg: TerminalColor,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub wide: bool,
    pub wide_continuation: bool,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: TerminalColor::Default,
            bg: TerminalColor::Default,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            inverse: false,
            wide: false,
            wide_continuation: false,
        }
    }
}

/// Immutable snapshot of the visible terminal grid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub rows: u16,
    pub cols: u16,
    pub cells: Vec<TerminalCell>,
    /// One scrollback line immediately above row 0 (populated when `scrollback_offset < scrollback_len`
    /// on the primary screen) so the UI canvas can render pixel-smooth sub-row scrolling with zero jump.
    pub peek_top_row: Vec<TerminalCell>,
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub scrollback_len: usize,
    pub scrollback_offset: usize,
    pub alternate_screen: bool,
    pub bracketed_paste: bool,
    pub application_cursor: bool,
    pub mouse_reporting: bool,
    pub mouse_sgr: bool,
    pub title: String,
    pub exited: bool,
}

/// Errors produced by [`TerminalSession`] operations.
#[derive(Debug, Error)]
pub enum TerminalError {
    #[error("invalid terminal dimensions: {rows}x{cols} (must be non-zero)")]
    InvalidSize { rows: u16, cols: u16 },
    #[error("pty error: {0}")]
    Pty(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("terminal state lock poisoned")]
    Poisoned,
}

/// VT100 callback state capturing live OSC 0/1/2 dynamic terminal titles (e.g. from zsh, bash,
/// fish, oh-my-zsh, starship, vim, ssh, claude, pi) and answering standard terminal queries
/// (DSR `\x1b[6n` / `\x1b[5n`, DA1 `\x1b[c`, DA2 `\x1b[>c`) required by Windows ConPTY
/// (`PSEUDOCONSOLE_INHERIT_CURSOR`) and interactive Unix TUIs.
#[derive(Default)]
struct TerminalCallbacks {
    window_title: String,
    icon_name: String,
    shared_title: Arc<Mutex<String>>,
    title_revision: Arc<AtomicU64>,
    scrollback_rev: Arc<AtomicU64>,
    reply_tx: Weak<Mutex<Option<SyncSender<WriteChunk>>>>,
}

impl TerminalCallbacks {
    fn new(
        shared_title: Arc<Mutex<String>>,
        title_revision: Arc<AtomicU64>,
        scrollback_rev: Arc<AtomicU64>,
        reply_tx: Weak<Mutex<Option<SyncSender<WriteChunk>>>>,
    ) -> Self {
        Self {
            window_title: String::new(),
            icon_name: String::new(),
            shared_title,
            title_revision,
            scrollback_rev,
            reply_tx,
        }
    }

    fn send_reply(&self, bytes: &[u8]) {
        if let Some(arc) = self.reply_tx.upgrade()
            && let Some(tx) = arc.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
        {
            let _ = tx.try_send(WriteChunk::from_slice(bytes));
        }
    }

    fn sanitize(raw: &[u8]) -> String {
        let lossy = String::from_utf8_lossy(raw);
        let mut clean = String::with_capacity(lossy.len().min(256));
        for ch in lossy.trim().chars() {
            if !ch.is_control() {
                if clean.len() + ch.len_utf8() > 256 {
                    break;
                }
                clean.push(ch);
            }
        }
        clean
    }

    fn publish(&self) {
        let next = if !self.window_title.is_empty() {
            self.window_title.as_str()
        } else {
            self.icon_name.as_str()
        };
        let mut guard = self
            .shared_title
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.as_str() != next {
            guard.clear();
            guard.push_str(next);
            self.title_revision.fetch_add(1, Ordering::Release);
        }
    }
}

impl vt100::Callbacks for TerminalCallbacks {
    fn set_window_title(&mut self, _screen: &mut vt100::Screen, title: &[u8]) {
        self.window_title = Self::sanitize(title);
        self.publish();
    }

    fn set_window_icon_name(&mut self, _screen: &mut vt100::Screen, icon_name: &[u8]) {
        self.icon_name = Self::sanitize(icon_name);
        self.publish();
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i2.is_some() {
            return;
        }
        let first_param = params.first().and_then(|p| p.first().copied()).unwrap_or(0);
        match (i1, c) {
            // DSR — Device Status Report (`CSI 5 n`: operating status, `CSI 6 n`: cursor position).
            // Windows ConPTY (`PSEUDOCONSOLE_INHERIT_CURSOR`) blocks all output until `CSI 6 n`
            // receives a `CSI <row>;<col> R` reply.
            (None, 'n') => match first_param {
                5 => self.send_reply(b"\x1b[0n"),
                6 => {
                    let (row, col) = screen.cursor_position();
                    let mut reply = [0u8; 32];
                    let mut cursor = std::io::Cursor::new(&mut reply[..]);
                    let _ = std::io::Write::write_fmt(
                        &mut cursor,
                        format_args!("\x1b[{};{}R", row + 1, col + 1),
                    );
                    let len = cursor.position() as usize;
                    self.send_reply(&reply[..len]);
                }
                _ => {}
            },
            // DA1 — Primary Device Attributes (`CSI c` or `CSI 0 c`): report VT220 compatible.
            (None, 'c') if first_param == 0 => {
                self.send_reply(b"\x1b[?62;c");
            }
            // DA2 — Secondary Device Attributes (`CSI > c` or `CSI > 0 c`).
            (Some(b'>'), 'c') if first_param == 0 => {
                self.send_reply(b"\x1b[>0;10;1c");
            }
            _ => {}
        }
    }

    fn on_scroll(&mut self, _contents: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if !alternate_screen {
            self.scrollback_rev.fetch_add(1, Ordering::Release);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeekRowCacheKey {
    scrollback_rev: u64,
    scrollback_len: usize,
    scrollback_offset: usize,
    cols: u16,
    alternate_screen: bool,
}

#[derive(Default)]
struct SnapshotCache {
    peek_key: Option<PeekRowCacheKey>,
    peek_row: Vec<TerminalCell>,
    title_rev: u64,
    title: String,
}

#[cfg(windows)]
struct WindowsChildKiller {
    pid: Option<u32>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

/// Headless interactive PTY terminal session.
///
/// All PTY handles are synchronized behind mutexes so `TerminalSession` is
/// `Send + Sync`. Dropping the session terminates any still-running child
/// process, closes the PTY handles, and waits for the reader thread to exit.
pub struct TerminalSession {
    shell_name: String,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    writer_tx: Arc<Mutex<Option<SyncSender<WriteChunk>>>>,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
    #[cfg(not(windows))]
    child: Mutex<Option<Box<dyn Child + Send + Sync>>>,
    #[cfg(windows)]
    child_killer: Mutex<Option<WindowsChildKiller>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    reader_done: Arc<(Mutex<bool>, Condvar)>,
    wake_shared: Arc<(Mutex<WakeState>, Condvar)>,
    parser: Arc<Mutex<vt100::Parser<TerminalCallbacks>>>,
    live_title: Arc<Mutex<String>>,
    title_revision: Arc<AtomicU64>,
    scrollback_rev: Arc<AtomicU64>,
    snapshot_cache: Mutex<SnapshotCache>,
    revision: Arc<AtomicU64>,
    exited: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl TerminalSession {
    /// Spawns a shell attached to a newly opened PTY and begins parsing output
    /// on a background thread.
    ///
    /// `wake` is invoked immediately for interactive output after an idle window,
    /// coalesced during sustained bursts, and once more after the stream hits
    /// EOF/exit so UI hosts can schedule a repaint.
    pub fn spawn(
        cfg: TerminalConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, TerminalError> {
        let (nz_rows, nz_cols) = validate_dimensions(cfg.rows, cfg.cols)?;

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: cfg.rows,
                cols: cfg.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| TerminalError::Pty(err.to_string()))?;

        let shell = resolve_shell(cfg.shell.as_deref());
        let shell_name = std::path::Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("shell")
            .to_owned();
        let mut cmd = CommandBuilder::new(shell);
        cmd.cwd(&cfg.cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "FloatSuite");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| TerminalError::Pty(err.to_string()))?;
        // Release the slave fd immediately so the master observes EOF/EIO when the child exits.
        drop(pair.slave);

        let mut reader = match pair.master.try_clone_reader() {
            Ok(reader) => reader,
            Err(err) => {
                terminate_and_reap(&mut *child);
                return Err(TerminalError::Pty(err.to_string()));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(writer) => writer,
            Err(err) => {
                terminate_and_reap(&mut *child);
                return Err(TerminalError::Pty(err.to_string()));
            }
        };

        let (writer_tx, writer_rx) = mpsc::sync_channel::<WriteChunk>(WRITER_CHANNEL_CAP);
        let writer_tx_shared = Arc::new(Mutex::new(Some(writer_tx)));
        let live_title = Arc::new(Mutex::new(String::new()));
        let title_revision = Arc::new(AtomicU64::new(0));
        let scrollback_rev = Arc::new(AtomicU64::new(0));
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            nz_rows,
            nz_cols,
            cfg.scrollback,
            TerminalCallbacks::new(
                Arc::clone(&live_title),
                Arc::clone(&title_revision),
                Arc::clone(&scrollback_rev),
                Arc::downgrade(&writer_tx_shared),
            ),
        )));
        let revision = Arc::new(AtomicU64::new(1));
        let exited = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::new((Mutex::new(false), Condvar::new()));
        let wake_shared = Arc::new((
            Mutex::new(WakeState {
                last_wake: None,
                pending_deadline: None,
                closed: false,
            }),
            Condvar::new(),
        ));

        let writer_dropped = Arc::clone(&dropped);
        let writer_handle = match std::thread::Builder::new()
            .name("floatsuite-pty-writer".to_owned())
            .spawn(move || {
                let mut writer = writer;
                while let Ok(first) = writer_rx.recv() {
                    if writer_dropped.load(Ordering::Acquire) {
                        break;
                    }
                    if writer.write_all(first.as_slice()).is_err() {
                        break;
                    }
                    // Coalesce immediately-queued chunks into a single flush during rapid input/paste bursts.
                    let mut write_failed = false;
                    while let Ok(next) = writer_rx.try_recv() {
                        if writer_dropped.load(Ordering::Acquire) {
                            write_failed = true;
                            break;
                        }
                        if writer.write_all(next.as_slice()).is_err() {
                            write_failed = true;
                            break;
                        }
                    }
                    if write_failed || writer.flush().is_err() {
                        break;
                    }
                }
            }) {
            Ok(handle) => handle,
            Err(err) => {
                terminate_and_reap(&mut *child);
                return Err(TerminalError::Io(err));
            }
        };

        let reader_parser = Arc::clone(&parser);
        let reader_revision = Arc::clone(&revision);
        let reader_exited = Arc::clone(&exited);
        let reader_dropped = Arc::clone(&dropped);
        let reader_done_tx = Arc::clone(&reader_done);
        let reader_wake_shared = Arc::clone(&wake_shared);
        let reader_handle = match std::thread::Builder::new()
            .name("floatsuite-pty-reader".to_owned())
            .spawn(move || {
                let _done_guard = ReaderDoneSignal(reader_done_tx);
                let mut coalescer =
                    WakeCoalescer::with_shared(reader_wake_shared, wake, reader_dropped);
                let mut buf = vec![0u8; READ_BUFFER_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            {
                                let mut guard =
                                    reader_parser.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.process(&buf[..n]);
                                reader_revision.fetch_add(1, Ordering::Release);
                            }
                            coalescer.notify_output();
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        // Treat non-EINTR read errors (e.g., Linux EIO on slave close or master
                        // teardown) as end-of-stream.
                        Err(_) => break,
                    }
                }
                // Mark exited and bump revision only after all preceding PTY bytes have been
                // fed into vt100 so callers observing the new revision always see `exited == true`.
                reader_exited.store(true, Ordering::Release);
                reader_revision.fetch_add(1, Ordering::Release);
                coalescer.finish();
            }) {
            Ok(handle) => handle,
            Err(err) => {
                dropped.store(true, Ordering::Release);
                terminate_and_reap(&mut *child);
                writer_tx_shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let _ = writer_handle.join();
                return Err(TerminalError::Io(err));
            }
        };

        let master_shared: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>> =
            Arc::new(Mutex::new(Some(pair.master)));

        #[cfg(windows)]
        let child_killer = {
            let pid = child.process_id();
            let killer = child.clone_killer();
            let master_for_waiter = Arc::clone(&master_shared);
            // On Windows ConPTY, `stdout.read` does not receive EOF when the child shell exits
            // until `ClosePseudoConsole` runs (when `ConPtyMasterPty` is dropped). Block on the
            // child handle at 0% CPU and drop `master` upon exit so ConPTY flushes final output
            // and signals clean EOF to the reader thread.
            let _ = std::thread::Builder::new()
                .name("floatsuite-pty-waiter".to_owned())
                .spawn(move || {
                    let _ = child.wait();
                    let master = master_for_waiter
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    drop(master);
                });
            Mutex::new(Some(WindowsChildKiller { pid, killer }))
        };

        Ok(Self {
            shell_name,
            master: master_shared,
            writer_tx: writer_tx_shared,
            writer_thread: Mutex::new(Some(writer_handle)),
            #[cfg(not(windows))]
            child: Mutex::new(Some(child)),
            #[cfg(windows)]
            child_killer,
            reader: Mutex::new(Some(reader_handle)),
            reader_done,
            wake_shared,
            parser,
            live_title,
            title_revision,
            scrollback_rev,
            snapshot_cache: Mutex::new(SnapshotCache::default()),
            revision,
            exited,
            dropped,
        })
    }

    /// Returns the short display name of the spawned shell (e.g. `"zsh"`, `"bash"`).
    pub fn shell_name(&self) -> &str {
        &self.shell_name
    }

    /// Monotonic counter incremented whenever the terminal's OSC 0/1/2 dynamic title changes.
    pub fn title_revision(&self) -> u64 {
        self.title_revision.load(Ordering::Acquire)
    }

    /// Returns the latest OSC 0/1/2 dynamic title emitted by the shell/program (empty if unset).
    pub fn title(&self) -> String {
        self.live_title
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns a monotonic revision counter (starting at `1`) that increments
    /// whenever PTY output, resize, scrollback offset, or process exit changes
    /// the visible terminal state.
    ///
    /// UI hosts can compare `revision()` against the revision of their cached
    /// [`TerminalSnapshot`] to skip snapshotting unchanged frames.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Enqueues raw input bytes (e.g. encoded keystrokes or pasted text) for the dedicated PTY
    /// writer thread without blocking the caller when the PTY input buffer is full.
    pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), TerminalError> {
        let guard = self.writer_tx.lock().map_err(|_| TerminalError::Poisoned)?;
        let tx = guard.as_ref().ok_or_else(|| {
            TerminalError::Io(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "terminal writer is closed",
            ))
        })?;
        if bytes.is_empty() {
            return Ok(());
        }
        match tx.try_send(WriteChunk::from_slice(bytes)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(TerminalError::Io(std::io::Error::new(
                ErrorKind::WouldBlock,
                "terminal input buffer full",
            ))),
            Err(TrySendError::Disconnected(_)) => Err(TerminalError::Io(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "terminal writer is closed",
            ))),
        }
    }

    /// Resizes both the underlying PTY and the VT100 grid.
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), TerminalError> {
        let (nz_rows, nz_cols) = validate_dimensions(rows, cols)?;
        let master_guard = self.master.lock().map_err(|_| TerminalError::Poisoned)?;
        let master = master_guard.as_ref().ok_or_else(|| {
            TerminalError::Io(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "terminal pty master is closed",
            ))
        })?;
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| TerminalError::Pty(err.to_string()))?;

        // Lock order is strictly `master` -> `parser` so concurrent resizes stay consistent.
        let mut parser_guard = self.parser.lock().map_err(|_| TerminalError::Poisoned)?;
        if parser_guard.screen().size() != (nz_rows, nz_cols) {
            parser_guard.set_size(nz_rows, nz_cols);
            self.scrollback_rev.fetch_add(1, Ordering::Release);
            self.revision.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Sets how many lines above the live viewport to view (`0` returns to live output).
    ///
    /// Out-of-range offsets are clamped to `scrollback_len` by `vt100`.
    pub fn set_scrollback_offset(&self, offset: usize) {
        let mut parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        let before = parser.screen().scrollback();
        parser.screen_mut().set_scrollback(offset);
        if parser.screen().scrollback() != before {
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    /// Clears accumulated scrollback history and bumps the revision counter.
    pub fn clear_scrollback(&self) {
        let mut parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        parser.screen_mut().clear_scrollback();
        self.scrollback_rev.fetch_add(1, Ordering::Release);
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Captures a snapshot of the currently visible grid (respecting scrollback offset).
    pub fn snapshot(&self) -> TerminalSnapshot {
        let mut snap = TerminalSnapshot::default();
        self.snapshot_into(&mut snap);
        snap
    }

    /// Captures a snapshot of the currently visible grid into `dst`, reusing `dst.cells`
    /// capacity across PTY bursts to avoid repeated heap allocations.
    pub fn snapshot_into(&self, dst: &mut TerminalSnapshot) {
        let mut parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        let screen = parser.screen();
        let (nz_rows, nz_cols) = screen.size();
        let rows = nz_rows.get();
        let cols = nz_cols.get();
        let cell_count = usize::from(rows) * usize::from(cols);
        dst.cells.resize(cell_count, TerminalCell::default());
        let cols_usize = usize::from(cols);
        for row in 0..rows {
            let row_slice = &mut dst.cells[usize::from(row) * cols_usize..][..cols_usize];
            for (col_idx, slot) in row_slice.iter_mut().enumerate() {
                *slot = convert_cell(screen.cell(row, col_idx as u16));
            }
        }
        let cursor = screen.cursor_position();
        let scrollback_offset = screen.scrollback();
        let cursor_visible = !screen.hide_cursor() && scrollback_offset == 0;
        let scrollback_len = screen.scrollback_len();
        let alternate_screen = screen.alternate_screen();
        let bracketed_paste = screen.bracketed_paste();
        let application_cursor = screen.application_cursor();
        let mouse_reporting = screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None;
        let mouse_sgr = screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr;
        let scrollback_rev = self.scrollback_rev.load(Ordering::Acquire);

        // Capture 1 extra line immediately above row 0 when more scrollback exists so the UI
        // can slide sub-row offsets pixel-by-pixel smoothly without snapping whole rows.
        // Cache keyed by `(scrollback_rev, scrollback_len, scrollback_offset, cols, alternate_screen)`
        // so in-place TUI redraws avoid `set_scrollback`/`grow_visible_scrollback` churn.
        let need_peek = !alternate_screen && scrollback_offset < scrollback_len;
        let peek_key = PeekRowCacheKey {
            scrollback_rev,
            scrollback_len,
            scrollback_offset,
            cols,
            alternate_screen,
        };
        let mut cache = self
            .snapshot_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        dst.peek_top_row.clear();
        if need_peek {
            if cache.peek_key == Some(peek_key) {
                drop(parser);
                dst.peek_top_row.extend_from_slice(&cache.peek_row);
            } else {
                parser.screen_mut().set_scrollback(scrollback_offset + 1);
                let peek_screen = parser.screen();
                let cols_u = usize::from(cols);
                if dst.peek_top_row.capacity() < cols_u {
                    dst.peek_top_row.reserve(cols_u - dst.peek_top_row.capacity());
                }
                for col in 0..cols {
                    dst.peek_top_row.push(convert_cell(peek_screen.cell(0, col)));
                }
                parser.screen_mut().set_scrollback(scrollback_offset);
                drop(parser);
                cache.peek_key = Some(peek_key);
                cache.peek_row.clear();
                cache.peek_row.extend_from_slice(&dst.peek_top_row);
            }
        } else {
            drop(parser);
            cache.peek_key = None;
            cache.peek_row.clear();
        }

        let cur_title_rev = self.title_revision.load(Ordering::Acquire);
        if cur_title_rev == 0 {
            dst.title.clear();
        } else {
            if cache.title_rev != cur_title_rev {
                let title_guard = self
                    .live_title
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                cache.title.clear();
                cache.title.push_str(&title_guard);
                cache.title_rev = cur_title_rev;
            }
            if dst.title != cache.title {
                dst.title.clear();
                dst.title.push_str(&cache.title);
            }
        }
        drop(cache);

        dst.rows = rows;
        dst.cols = cols;
        dst.cursor = cursor;
        dst.cursor_visible = cursor_visible;
        dst.scrollback_len = scrollback_len;
        dst.scrollback_offset = scrollback_offset;
        dst.alternate_screen = alternate_screen;
        dst.bracketed_paste = bracketed_paste;
        dst.application_cursor = application_cursor;
        dst.mouse_reporting = mouse_reporting;
        dst.mouse_sgr = mouse_sgr;
        dst.exited = self.exited.load(Ordering::Acquire);
    }

    /// Extracts plain text between two `(row, col)` coordinates in the visible viewport
    /// (order-independent, inclusive of start, exclusive of end column).
    pub fn text_between(&self, a: (u16, u16), b: (u16, u16)) -> String {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        let screen = parser.screen();
        let (nz_rows, nz_cols) = screen.size();
        let max_row = nz_rows.get().saturating_sub(1);
        let cols = nz_cols.get();
        let start_row = start.0.min(max_row);
        let end_row = end.0.min(max_row);
        let start_col = start.1.min(cols);
        let end_col = end.1.min(cols);
        if (start_row, start_col) >= (end_row, end_col) {
            return String::new();
        }
        screen.contents_between(start_row, start_col, end_row, end_col)
    }

    /// Returns the plain text contents of the currently visible grid.
    pub fn plain_text(&self) -> String {
        let parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        parser.screen().contents()
    }

    /// Returns `true` after the PTY reader has reached EOF/exit and finished parsing output.
    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
        // Immediately wake and stop any lazily-spawned `floatsuite-pty-wake` timer thread so it
        // never leaks even if a grandchild holds the slave fd past `READER_JOIN_TIMEOUT`.
        {
            let (lock, cvar) = &*self.wake_shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.pending_deadline = None;
            state.closed = true;
            cvar.notify_all();
        }

        // Release master PTY first so kernel teardown/SIGHUP begins promptly.
        let master = self
            .master
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(master);

        #[cfg(not(windows))]
        let child = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        #[cfg(windows)]
        let child_killer = self
            .child_killer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // Keep `writer_tx` alive until the child is terminated & reaped on the cleanup thread:
        // on Unix, `portable-pty`'s `UnixMasterWriter::drop` writes `\n` + `VEOF`, which would
        // execute any partial unsubmitted command if dropped while the shell is still alive.
        let writer_tx = self
            .writer_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let writer_thread = self
            .writer_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let reader = self
            .reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let reader_done = Arc::clone(&self.reader_done);

        // Offload child termination, writer teardown, and reader join to a background thread
        // so dropping a terminal session on the UI thread never blocks for 200ms+.
        let _ = std::thread::Builder::new()
            .name("floatsuite-pty-cleanup".to_owned())
            .spawn(move || {
                #[cfg(not(windows))]
                if let Some(mut child) = child {
                    terminate_and_reap(&mut *child);
                }
                #[cfg(windows)]
                if let Some(mut child_killer) = child_killer {
                    terminate_windows_killer(child_killer.pid, &mut *child_killer.killer);
                }
                drop(writer_tx);
                if let Some(handle) = writer_thread {
                    let _ = handle.join();
                }
                if let Some(reader) = reader {
                    let (lock, cvar) = &*reader_done;
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (guard, _) = cvar
                        .wait_timeout_while(guard, READER_JOIN_TIMEOUT, |done| !*done)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        drop(guard);
                        let _ = reader.join();
                    }
                }
            });
    }
}

fn validate_dimensions(rows: u16, cols: u16) -> Result<(NonZeroU16, NonZeroU16), TerminalError> {
    match (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
        (Some(r), Some(c)) => Ok((r, c)),
        _ => Err(TerminalError::InvalidSize { rows, cols }),
    }
}

#[cfg(windows)]
fn terminate_windows_killer(pid: Option<u32>, killer: &mut (dyn ChildKiller + Send + Sync)) {
    if let Some(pid) = pid
        && pid > 0
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let pid_str = pid.to_string();
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid_str, "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = killer.kill();
}

fn terminate_and_reap(child: &mut (dyn Child + Send + Sync)) {
    if matches!(child.try_wait(), Ok(None)) {
        // On Unix, `portable-pty` spawns the shell in its own session/process group (`pgid == pid`),
        // but `child.kill()` only signals the direct shell PID. Signal `-pgid` first so subcommands
        // holding the slave fd are terminated instead of orphaned.
        #[cfg(unix)]
        if let Some(pid) = child.process_id()
            && pid > 0
        {
            let pgid = format!("-{pid}");
            let _ = std::process::Command::new("kill")
                .args(["-9", &pgid])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        #[cfg(windows)]
        if let Some(pid) = child.process_id()
            && pid > 0
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let pid_str = pid.to_string();
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid_str, "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn resolve_shell(override_shell: Option<&str>) -> String {
    #[cfg(unix)]
    let env_shell = std::env::var("SHELL").ok();
    #[cfg(windows)]
    let env_shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(find_windows_preferred_shell)
        .or_else(|| std::env::var("COMSPEC").ok());
    #[cfg(not(any(unix, windows)))]
    let env_shell: Option<String> = None;

    resolve_shell_from(override_shell, env_shell.as_deref())
}

#[cfg(windows)]
fn find_windows_preferred_shell() -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for candidate in ["pwsh.exe", "powershell.exe"] {
        for dir in std::env::split_paths(&path_var) {
            let full = dir.join(candidate);
            if full.is_file() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn resolve_shell_from(override_shell: Option<&str>, env_shell: Option<&str>) -> String {
    if let Some(shell) = override_shell.map(str::trim).filter(|s| !s.is_empty()) {
        return shell.to_owned();
    }
    if let Some(shell) = env_shell.map(str::trim).filter(|s| !s.is_empty()) {
        return shell.to_owned();
    }
    #[cfg(windows)]
    {
        "powershell.exe".to_owned()
    }
    #[cfg(not(windows))]
    {
        "/bin/sh".to_owned()
    }
}

#[inline]
fn convert_color(color: vt100::Color) -> TerminalColor {
    match color {
        vt100::Color::Default => TerminalColor::Default,
        vt100::Color::Idx(idx) => TerminalColor::Indexed(idx),
        vt100::Color::Rgb(r, g, b) => TerminalColor::Rgb(r, g, b),
    }
}

#[inline]
fn convert_cell(cell: Option<&vt100::Cell>) -> TerminalCell {
    let Some(cell) = cell else {
        return TerminalCell::default();
    };
    let wide_continuation = cell.is_wide_continuation();
    let ch = if !wide_continuation && cell.has_contents() {
        let contents = cell.contents();
        let bytes = contents.as_bytes();
        if bytes.first().is_some_and(|&b| b.is_ascii()) {
            bytes[0] as char
        } else {
            contents.chars().next().unwrap_or(' ')
        }
    } else {
        ' '
    };
    TerminalCell {
        ch,
        fg: convert_color(cell.fgcolor()),
        bg: convert_color(cell.bgcolor()),
        bold: cell.bold(),
        dim: cell.dim(),
        italic: cell.italic(),
        underline: cell.underline(),
        inverse: cell.inverse(),
        wide: cell.is_wide(),
        wide_continuation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn test_shell() -> Option<String> {
        #[cfg(unix)]
        {
            Some("/bin/sh".to_owned())
        }
        #[cfg(windows)]
        {
            Some("cmd.exe".to_owned())
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }

    fn wait_for_exit(session: &TerminalSession, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !session.is_exited() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for terminal session to exit; screen was:\n{}",
                session.plain_text()
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn row_text(snapshot: &TerminalSnapshot, row: u16) -> String {
        let cols = usize::from(snapshot.cols);
        let start = usize::from(row) * cols;
        snapshot.cells[start..start + cols]
            .iter()
            .map(|c| c.ch)
            .collect()
    }

    #[test]
    fn public_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TerminalConfig>();
        assert_send_sync::<TerminalColor>();
        assert_send_sync::<TerminalCell>();
        assert_send_sync::<TerminalSnapshot>();
        assert_send_sync::<TerminalError>();
        assert_send_sync::<TerminalSession>();
    }

    #[test]
    fn resolve_shell_prefers_override_then_env_then_fallback() {
        assert_eq!(
            resolve_shell_from(Some("/bin/dash"), Some("/bin/zsh")),
            "/bin/dash"
        );
        assert_eq!(resolve_shell_from(Some("   "), Some("/bin/zsh")), "/bin/zsh");
        assert_eq!(resolve_shell_from(None, Some("/bin/bash")), "/bin/bash");
        #[cfg(windows)]
        let expected_fallback = "powershell.exe";
        #[cfg(not(windows))]
        let expected_fallback = "/bin/sh";
        assert_eq!(resolve_shell_from(None, Some("")), expected_fallback);
        assert_eq!(resolve_shell_from(None, None), expected_fallback);
    }

    #[test]
    fn converts_vt100_colors_and_styles() {
        let rows = NonZeroU16::new(4).unwrap();
        let cols = NonZeroU16::new(16).unwrap();
        let mut parser = vt100::Parser::new(rows, cols, 0);
        parser.process(b"\x1b[1;3;4;7;38;2;10;20;30;48;5;42mX\x1b[0;2mD\x1b[0m");
        let cell = convert_cell(parser.screen().cell(0, 0));
        assert_eq!(
            cell,
            TerminalCell {
                ch: 'X',
                fg: TerminalColor::Rgb(10, 20, 30),
                bg: TerminalColor::Indexed(42),
                bold: true,
                dim: false,
                italic: true,
                underline: true,
                inverse: true,
                wide: false,
                wide_continuation: false,
            }
        );
        let dim_cell = convert_cell(parser.screen().cell(0, 1));
        assert!(dim_cell.dim && !dim_cell.bold && dim_cell.ch == 'D');
        assert_eq!(convert_cell(None), TerminalCell::default());
    }

    #[test]
    fn runs_shell_command_in_cwd_captures_ansi_color_and_exits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_count);
        let cfg = TerminalConfig {
            cwd: dir.path().to_path_buf(),
            rows: 24,
            cols: 80,
            shell: test_shell(),
            ..TerminalConfig::default()
        };

        let session = TerminalSession::spawn(
            cfg,
            Arc::new(move || {
                wake_counter.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .expect("spawn shell");

        #[cfg(unix)]
        let cmd: &[u8] = b"pwd && printf '\\033[31mRED\\033[0m\\n' && exit\n";
        #[cfg(windows)]
        let cmd: &[u8] = b"cd & echo RED& exit\r\n";
        session.write_bytes(cmd).expect("write command");

        wait_for_exit(&session, Duration::from_secs(5));

        assert!(
            wake_count.load(Ordering::Relaxed) > 0,
            "expected wake callback to fire at least once"
        );

        let text = session.plain_text();
        let canonical = dir
            .path()
            .canonicalize()
            .unwrap_or_else(|_| dir.path().to_path_buf());
        let expected_cwd = dir.path().to_string_lossy();
        let expected_canonical = canonical.to_string_lossy();
        let expected_leaf = dir
            .path()
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        assert!(
            text.contains(expected_cwd.as_ref())
                || text.contains(expected_canonical.as_ref())
                || (!expected_leaf.is_empty() && text.contains(expected_leaf.as_ref())),
            "expected plain_text to contain temp dir {expected_cwd:?}, got:\n{text}"
        );
        assert!(
            text.contains("RED"),
            "expected plain_text to contain RED, got:\n{text}"
        );

        let snap = session.snapshot();
        assert!(snap.exited);
        let red_row = (0..snap.rows)
            .find(|&row| row_text(&snap, row).trim() == "RED")
            .unwrap_or_else(|| panic!("did not find RED output row in:\n{text}"));
        let cols = usize::from(snap.cols);
        let r_cell = snap.cells[usize::from(red_row) * cols];
        assert_eq!(r_cell.ch, 'R');
        #[cfg(unix)]
        assert_eq!(r_cell.fg, TerminalColor::Indexed(1));
    }

    #[test]
    fn resize_updates_snapshot_dimensions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = TerminalConfig {
            cwd: dir.path().to_path_buf(),
            rows: 24,
            cols: 80,
            shell: None,
            ..TerminalConfig::default()
        };

        let session = TerminalSession::spawn(cfg, Arc::new(|| {})).expect("spawn default shell");
        let initial = session.snapshot();
        assert_eq!((initial.rows, initial.cols), (24, 80));
        assert_eq!(initial.cells.len(), 24 * 80);

        session.resize(30, 100).expect("resize");
        let resized = session.snapshot();
        assert_eq!(resized.rows, 30);
        assert_eq!(resized.cols, 100);
        assert_eq!(resized.cells.len(), 30 * 100);
    }

    #[test]
    fn rejects_zero_dimensions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zero_cfg = TerminalConfig {
            cwd: dir.path().to_path_buf(),
            rows: 0,
            cols: 80,
            shell: test_shell(),
            ..TerminalConfig::default()
        };
        assert!(matches!(
            TerminalSession::spawn(zero_cfg, Arc::new(|| {})),
            Err(TerminalError::InvalidSize { rows: 0, cols: 80 })
        ));

        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 40,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn valid session");
        assert!(matches!(
            session.resize(10, 0),
            Err(TerminalError::InvalidSize { rows: 10, cols: 0 })
        ));
    }

    #[test]
    fn scrollback_offset_reveals_older_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 5,
                cols: 120,
                shell: test_shell(),
                scrollback: 100,
                env: Vec::new(),
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        #[cfg(unix)]
        let loop_cmd: &[u8] =
            b"i=1; while [ $i -le 15 ]; do printf 'LINE-%02d\\n' $i; i=$((i+1)); done; exit\n";
        #[cfg(windows)]
        let loop_cmd: &[u8] =
            b"for /L %i in (1,1,9) do @echo LINE-0%i\r\nfor /L %i in (10,1,15) do @echo LINE-%i\r\nexit\r\n";
        session.write_bytes(loop_cmd).expect("write loop");

        wait_for_exit(&session, Duration::from_secs(5));

        let live = session.snapshot();
        assert!(
            live.scrollback_len > 0,
            "expected scrollback_len > 0, got {}",
            live.scrollback_len
        );
        assert!(session.plain_text().contains("LINE-15"));

        // Older output (LINE-01) must become visible once scrolled back into scrollback history.
        // Check across offsets in case the shell's initial prompt/echo occupies top scrollback rows.
        let mut found_line_01 = false;
        let mut saw_hidden_cursor = false;
        for offset in (1..=live.scrollback_len).rev() {
            session.set_scrollback_offset(offset);
            let scrolled = session.snapshot();
            if !scrolled.cursor_visible {
                saw_hidden_cursor = true;
            }
            if session.plain_text().contains("LINE-01") {
                found_line_01 = true;
                break;
            }
        }
        assert!(saw_hidden_cursor, "scrolled viewport must hide live cursor");
        assert!(
            found_line_01,
            "expected scrollback history (len={}) to contain LINE-01",
            live.scrollback_len
        );

        session.set_scrollback_offset(0);
        assert!(session.plain_text().contains("LINE-15"));
    }

    #[test]
    fn drop_terminates_running_shell_promptly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 40,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        session.write_bytes(b"sleep 60\n").expect("start sleep");
        std::thread::sleep(Duration::from_millis(50));

        let start = Instant::now();
        drop(session);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "Drop took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn drop_does_not_submit_partial_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sentinel = dir.path().join("must-not-exist");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 120,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        // Ignore SIGHUP so portable-pty's UnixMasterWriter::drop (which writes "\n" + VEOF)
        // deterministically executes any unsubmitted line if writer is dropped before child dies.
        #[cfg(unix)]
        {
            session
                .write_bytes(b"trap '' HUP\n")
                .expect("ignore SIGHUP in test shell");
            let ready_deadline = Instant::now() + Duration::from_secs(2);
            while !session.plain_text().contains("trap '' HUP") {
                assert!(Instant::now() < ready_deadline, "timed out waiting for trap");
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let partial = format!("touch '{}'", sentinel.display());
        session
            .write_bytes(partial.as_bytes())
            .expect("write partial command");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !session.plain_text().contains("must-not-exist") {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for partial command echo; screen was:\n{}",
                session.plain_text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(session);
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !sentinel.exists(),
            "Drop unexpectedly submitted partial command and created {}",
            sentinel.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_does_not_hang_on_detached_grandchild() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 80,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        session
            .write_bytes(b"(sleep 2) & echo GRANDCHILD_STARTED\n")
            .expect("spawn detached grandchild");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session.plain_text().contains("GRANDCHILD_STARTED") {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grandchild marker; screen was:\n{}",
                session.plain_text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let start = Instant::now();
        drop(session);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "Drop blocked waiting for detached grandchild: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn revision_increments_on_output_resize_scrollback_and_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 5,
                cols: 40,
                shell: test_shell(),
                scrollback: 100,
                env: Vec::new(),
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        let rev0 = session.revision();
        assert!(rev0 >= 1);

        // Resize changes revision; identical resize is a no-op.
        session.resize(6, 50).expect("resize");
        let rev_after_resize = session.revision();
        assert!(rev_after_resize > rev0);
        session.resize(6, 50).expect("same resize");
        assert_eq!(session.revision(), rev_after_resize);

        // Output and exit advance revision monotonically.
        #[cfg(unix)]
        let rev_cmd: &[u8] =
            b"i=1; while [ $i -le 15 ]; do printf 'REV-%02d\\n' $i; i=$((i+1)); done; exit\n";
        #[cfg(windows)]
        let rev_cmd: &[u8] = b"for /L %i in (1,1,15) do @echo REV-%i\r\nexit\r\n";
        session.write_bytes(rev_cmd).expect("write loop");
        wait_for_exit(&session, Duration::from_secs(5));
        let rev_after_exit = session.revision();
        assert!(rev_after_exit > rev_after_resize);

        // Scrollback offset change increments revision; duplicate offset is a no-op.
        let snap = session.snapshot();
        assert!(snap.exited);
        assert!(snap.scrollback_len > 0);
        session.set_scrollback_offset(1);
        let rev_scrolled = session.revision();
        assert!(rev_scrolled > rev_after_exit);
        session.set_scrollback_offset(1);
        assert_eq!(session.revision(), rev_scrolled);
        session.set_scrollback_offset(0);
        assert!(session.revision() > rev_scrolled);
    }

    #[test]
    fn wake_coalescer_keeps_first_wake_immediate_and_coalesces_bursts() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let dropped = Arc::new(AtomicBool::new(false));
        let mut coalescer = WakeCoalescer::new(
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
            dropped,
        );

        // First wake after idle fires synchronously with sub-millisecond latency.
        let t0 = Instant::now();
        coalescer.notify_output();
        let first_latency = t0.elapsed();
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert!(
            first_latency < Duration::from_millis(5),
            "first wake should be immediate, took {first_latency:?}"
        );
        assert!(
            coalescer.timer_thread.is_none(),
            "idle/single output must not spawn a timer thread"
        );

        // Rapid burst of 1,000 outputs within the coalescing window schedules one trailing wake.
        for _ in 0..1000 {
            coalescer.notify_output();
        }
        assert!(
            wakes.load(Ordering::Relaxed) <= 2,
            "burst must be coalesced, got {} wakes",
            wakes.load(Ordering::Relaxed)
        );

        // Trailing wake must fire shortly after WAKE_COALESCE_INTERVAL so no frame is dropped.
        let deadline = Instant::now() + Duration::from_millis(200);
        while wakes.load(Ordering::Relaxed) < 2 {
            assert!(
                Instant::now() < deadline,
                "trailing wake did not fire within 200ms"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(wakes.load(Ordering::Relaxed), 2);

        // After idle interval elapses, next output wakes synchronously again.
        std::thread::sleep(WAKE_COALESCE_INTERVAL + Duration::from_millis(4));
        let t1 = Instant::now();
        coalescer.notify_output();
        assert_eq!(wakes.load(Ordering::Relaxed), 3);
        assert!(t1.elapsed() < Duration::from_millis(5));

        coalescer.finish();
        assert_eq!(wakes.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn pty_flood_coalesces_wakes_and_preserves_final_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 24,
                cols: 80,
                shell: test_shell(),
                scrollback: 500,
                env: Vec::new(),
            },
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .expect("spawn shell");

        #[cfg(unix)]
        let flood_cmd: &[u8] = b"i=1; while [ $i -le 1500 ]; do printf 'FLOOD_%04d\\n' $i; i=$((i+1)); done; echo FLOOD_END; exit\n";
        #[cfg(windows)]
        let flood_cmd: &[u8] = b"for /L %i in (1,1,1500) do @echo FLOOD_%i\r\necho FLOOD_END\r\nexit\r\n";
        session.write_bytes(flood_cmd).expect("write flood");
        wait_for_exit(&session, Duration::from_secs(10));

        let text = session.plain_text();
        assert!(text.contains("FLOOD_END"), "missing final output:\n{text}");
        assert!(
            text.contains("FLOOD_1500"),
            "missing last flood line:\n{text}"
        );
        let total_wakes = wakes.load(Ordering::Relaxed);
        assert!(total_wakes >= 1);
        assert!(
            total_wakes < 200,
            "expected wake coalescing to cap flood wakes well below line count, got {total_wakes}"
        );
    }

    #[test]
    fn rapid_resizes_keep_snapshots_consistent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 40,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        for (rows, cols) in [(1, 1), (40, 120), (24, 80), (50, 200), (12, 60)] {
            session.resize(rows, cols).expect("resize");
            let snap = session.snapshot();
            assert_eq!((snap.rows, snap.cols), (rows, cols));
            assert_eq!(snap.cells.len(), usize::from(rows) * usize::from(cols));
        }
        session.write_bytes(b"").expect("empty write is no-op");
    }

    #[test]
    fn text_between_clamps_out_of_bounds_coords_after_narrow_resize() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 80,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        #[cfg(unix)]
        let lines_cmd: &[u8] =
            b"printf 'LINE_ONE_LONG_CONTENT\\nLINE_TWO_LONG_CONTENT\\nLINE_THREE\\n'\n";
        #[cfg(windows)]
        let lines_cmd: &[u8] =
            b"echo LINE_ONE_LONG_CONTENT& echo LINE_TWO_LONG_CONTENT& echo LINE_THREE\r\n";
        session.write_bytes(lines_cmd).expect("write");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session.plain_text().contains("LINE_THREE") {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        // Narrow terminal below previously-selected column 60 and row 8.
        session.resize(4, 20).expect("narrow resize");

        // All of these previously panicked with `attempt to subtract with overflow` in vt100.
        let _ = session.text_between((0, 60), (2, 10));
        let _ = session.text_between((2, 10), (0, 60));
        let _ = session.text_between((20, 60), (25, 10));
        let _ = session.text_between((0, 999), (0, 1000));
        assert_eq!(session.text_between((20, 60), (25, 10)), "");
    }

    #[test]
    fn snapshot_into_reuses_cells_capacity_and_matches_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 24,
                cols: 80,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        let mut reusable = TerminalSnapshot::default();
        session.snapshot_into(&mut reusable);
        assert_eq!((reusable.rows, reusable.cols), (24, 80));
        assert_eq!(reusable.cells.len(), 24 * 80);
        let ptr_before = reusable.cells.as_ptr();
        let cap_before = reusable.cells.capacity();

        // Repeated snapshots at the same dimensions must reuse the existing Vec buffer.
        for _ in 0..10 {
            session.snapshot_into(&mut reusable);
            assert_eq!(reusable.cells.as_ptr(), ptr_before);
            assert_eq!(reusable.cells.capacity(), cap_before);
            assert_eq!(reusable.cells.len(), 24 * 80);
        }

        // Resize to smaller grid and verify snapshot_into matches snapshot().
        session.resize(12, 40).expect("resize");
        session.snapshot_into(&mut reusable);
        let fresh = session.snapshot();
        assert_eq!(reusable, fresh);
        assert!(reusable.cells.capacity() >= cap_before);
    }

    #[test]
    fn drop_closes_shared_wake_state_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 80,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        let wake_shared = Arc::clone(&session.wake_shared);
        session.write_bytes(b"sh -c 'sleep 30'\n").expect("spawn child");
        std::thread::sleep(Duration::from_millis(50));

        let start = Instant::now();
        drop(session);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "drop took too long: {:?}",
            start.elapsed()
        );
        let (lock, _) = &*wake_shared;
        let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(state.closed, "wake coalescer state must be marked closed on Drop");
    }

    #[test]
    fn drop_is_non_blocking_on_ui_thread_even_with_active_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 80,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        session
            .write_bytes(b"sh -c 'sleep 30'\n")
            .expect("spawn sleeping child");
        std::thread::sleep(Duration::from_millis(40));

        let start = Instant::now();
        drop(session);
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "Drop should offload teardown to background thread instead of stalling UI: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn write_bytes_does_not_block_when_writer_channel_is_saturated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 10,
                cols: 80,
                shell: test_shell(),
                ..TerminalConfig::default()
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        // Replace writer_tx with a capacity-1 channel whose receiver is never drained to simulate
        // a stalled PTY (e.g. XOFF / Ctrl+S with full kernel buffer).
        let (tx, _rx_held) = mpsc::sync_channel::<WriteChunk>(1);
        let old_tx = session
            .writer_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(tx);
        session.write_bytes(b"first").expect("first fits in channel");

        let start = Instant::now();
        let err = session
            .write_bytes(b"second")
            .expect_err("saturated channel must return WouldBlock instead of freezing");
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "write_bytes blocked on full channel: {:?}",
            start.elapsed()
        );
        assert!(matches!(
            err,
            TerminalError::Io(ref io_err) if io_err.kind() == ErrorKind::WouldBlock
        ));

        // Restore original tx so Drop tears down cleanly.
        *session
            .writer_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = old_tx;
    }

    #[test]
    fn osc_window_title_updates_live_title_and_snapshot() {
        let shared_title = Arc::new(Mutex::new(String::new()));
        let title_rev = Arc::new(AtomicU64::new(0));
        let scrollback_rev = Arc::new(AtomicU64::new(0));
        let (reply_tx, reply_rx) = mpsc::sync_channel::<WriteChunk>(8);
        let reply_tx_shared = Arc::new(Mutex::new(Some(reply_tx)));
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(10).unwrap(),
            NonZeroU16::new(80).unwrap(),
            100,
            TerminalCallbacks::new(
                Arc::clone(&shared_title),
                Arc::clone(&title_rev),
                Arc::clone(&scrollback_rev),
                Arc::downgrade(&reply_tx_shared),
            ),
        );

        // OSC 0 with BEL terminator
        parser.process(b"\x1b]0;~/Projects/FloatSuite\x07");
        assert_eq!(shared_title.lock().unwrap().as_str(), "~/Projects/FloatSuite");
        assert_eq!(title_rev.load(Ordering::Acquire), 1);

        // OSC 2 with ST terminator
        parser.process(b"\x1b]2;vim Cargo.toml\x1b\\");
        assert_eq!(shared_title.lock().unwrap().as_str(), "vim Cargo.toml");
        assert_eq!(title_rev.load(Ordering::Acquire), 2);

        // Clearing title falls back to empty (or icon name)
        parser.process(b"\x1b]0;\x07");
        assert!(shared_title.lock().unwrap().is_empty());
        assert_eq!(title_rev.load(Ordering::Acquire), 3);

        // DSR Cursor Position Report (`CSI 6 n`) required by Windows ConPTY
        parser.process(b"\x1b[3;6H\x1b[6n\x1b[5n\x1b[c");
        assert_eq!(reply_rx.try_recv().unwrap().as_slice(), b"\x1b[3;6R");
        assert_eq!(reply_rx.try_recv().unwrap().as_slice(), b"\x1b[0n");
        assert_eq!(reply_rx.try_recv().unwrap().as_slice(), b"\x1b[?62;c");

        // Scrollback capacity eviction bumps `scrollback_rev` via `Callbacks::on_scroll`.
        let rev_before = scrollback_rev.load(Ordering::Acquire);
        for i in 0..130 {
            parser.process(format!("line-{i}\r\n").as_bytes());
        }
        assert!(
            scrollback_rev.load(Ordering::Acquire) > rev_before,
            "expected scrollback_rev to increment once scrollback overflows capacity"
        );
    }

    #[test]
    fn snapshot_into_caches_peek_top_row_and_gates_live_title_updates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = TerminalSession::spawn(
            TerminalConfig {
                cwd: dir.path().to_path_buf(),
                rows: 4,
                cols: 40,
                shell: test_shell(),
                scrollback: 6,
                env: Vec::new(),
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        #[cfg(unix)]
        let cmd: &[u8] = b"printf '\\033]0;Title-One\\007'; i=1; while [ $i -le 12 ]; do printf 'ROW-%02d\\n' $i; i=$((i+1)); done; exit\n";
        #[cfg(windows)]
        let cmd: &[u8] = b"for /L %i in (1,1,12) do @echo ROW-%i\r\nexit\r\n";
        session.write_bytes(cmd).expect("write");
        wait_for_exit(&session, Duration::from_secs(5));

        let mut reused = TerminalSnapshot::default();
        session.snapshot_into(&mut reused);
        assert!(reused.scrollback_len > 0);
        assert_eq!(reused.peek_top_row.len(), usize::from(reused.cols));
        #[cfg(unix)]
        assert_eq!(reused.title, "Title-One");

        // Second snapshot_into hits peek_top_row & title caches and produces identical output.
        let expected_peek = reused.peek_top_row.clone();
        session.snapshot_into(&mut reused);
        assert_eq!(reused.peek_top_row, expected_peek);
        let fresh = session.snapshot();
        assert_eq!(fresh.peek_top_row, expected_peek);
        assert_eq!(fresh.title, reused.title);

        // Clearing scrollback invalidates peek_top_row cache immediately.
        session.clear_scrollback();
        session.snapshot_into(&mut reused);
        assert_eq!(reused.scrollback_len, 0);
        assert!(reused.peek_top_row.is_empty());
    }
}
