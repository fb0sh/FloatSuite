//! Interactive PTY terminal engine backed by `portable-pty` and `vt100`.

use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use thiserror::Error;

const DEFAULT_SCROLLBACK: usize = 2000;
const READ_BUFFER_BYTES: usize = 8192;
const READER_JOIN_TIMEOUT: Duration = Duration::from_millis(200);

struct ReaderDoneSignal(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ReaderDoneSignal {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        cvar.notify_all();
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
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            rows: 24,
            cols: 80,
            shell: None,
            scrollback: DEFAULT_SCROLLBACK,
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
    pub inverse: bool,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: TerminalColor::Default,
            bg: TerminalColor::Default,
            bold: false,
            inverse: false,
        }
    }
}

/// Immutable snapshot of the visible terminal grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub rows: u16,
    pub cols: u16,
    pub cells: Vec<TerminalCell>,
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub scrollback_len: usize,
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

/// Headless interactive PTY terminal session.
///
/// All PTY handles are synchronized behind mutexes so `TerminalSession` is
/// `Send + Sync`. Dropping the session terminates any still-running child
/// process, closes the PTY handles, and waits for the reader thread to exit.
pub struct TerminalSession {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Option<Box<dyn Child + Send + Sync>>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    reader_done: Arc<(Mutex<bool>, Condvar)>,
    parser: Arc<Mutex<vt100::Parser>>,
    exited: Arc<AtomicBool>,
}

impl TerminalSession {
    /// Spawns a shell attached to a newly opened PTY and begins parsing output
    /// on a background thread.
    ///
    /// `wake` is invoked after each chunk of parsed output and once more after
    /// the stream hits EOF/exit so UI hosts can schedule a repaint.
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
        let mut cmd = CommandBuilder::new(shell);
        cmd.cwd(&cfg.cwd);
        cmd.env("TERM", "xterm-256color");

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

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            nz_rows,
            nz_cols,
            cfg.scrollback,
        )));
        let exited = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::new((Mutex::new(false), Condvar::new()));

        let reader_parser = Arc::clone(&parser);
        let reader_exited = Arc::clone(&exited);
        let reader_done_tx = Arc::clone(&reader_done);
        let reader_handle = match std::thread::Builder::new()
            .name("floatsuite-pty-reader".to_owned())
            .spawn(move || {
                let _done_guard = ReaderDoneSignal(reader_done_tx);
                let mut buf = [0u8; READ_BUFFER_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            {
                                let mut guard =
                                    reader_parser.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.process(&buf[..n]);
                            }
                            wake();
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        // On Linux, closing the slave end of a PTY yields EIO instead of Ok(0).
                        Err(_) => break,
                    }
                }
                // Mark exited only after all preceding PTY bytes have been fed into vt100.
                reader_exited.store(true, Ordering::Release);
                wake();
            }) {
            Ok(handle) => handle,
            Err(err) => {
                terminate_and_reap(&mut *child);
                return Err(TerminalError::Io(err));
            }
        };

        Ok(Self {
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader_handle)),
            reader_done,
            parser,
            exited,
        })
    }

    /// Writes raw input bytes (e.g. encoded keystrokes or pasted text) to the PTY.
    pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), TerminalError> {
        let mut guard = self.writer.lock().map_err(|_| TerminalError::Poisoned)?;
        let writer = guard.as_mut().ok_or_else(|| {
            TerminalError::Io(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "terminal writer is closed",
            ))
        })?;
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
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
        parser_guard.set_size(nz_rows, nz_cols);
        Ok(())
    }

    /// Sets how many lines above the live viewport to view (`0` returns to live output).
    ///
    /// Out-of-range offsets are clamped to `scrollback_len` by `vt100`.
    pub fn set_scrollback_offset(&self, offset: usize) {
        let mut parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        parser.screen_mut().set_scrollback(offset);
    }

    /// Captures a snapshot of the currently visible grid (respecting scrollback offset).
    pub fn snapshot(&self) -> TerminalSnapshot {
        let parser = self.parser.lock().unwrap_or_else(PoisonError::into_inner);
        let screen = parser.screen();
        let (nz_rows, nz_cols) = screen.size();
        let rows = nz_rows.get();
        let cols = nz_cols.get();
        let mut cells = Vec::with_capacity(usize::from(rows) * usize::from(cols));
        for row in 0..rows {
            for col in 0..cols {
                cells.push(convert_cell(screen.cell(row, col)));
            }
        }
        TerminalSnapshot {
            rows,
            cols,
            cells,
            cursor: screen.cursor_position(),
            cursor_visible: !screen.hide_cursor() && screen.scrollback() == 0,
            scrollback_len: screen.scrollback_len(),
            exited: self.exited.load(Ordering::Acquire),
        }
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
        // Terminate and reap the child before dropping `writer`: on Unix,
        // `portable-pty`'s `UnixMasterWriter::drop` writes `\n` + `VEOF`, which
        // would execute any partial unsubmitted command at a live shell prompt.
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            terminate_and_reap(&mut *child);
        }
        drop(
            self.writer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        drop(
            self.master
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        if let Some(reader) = self
            .reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let (lock, cvar) = &*self.reader_done;
            let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let (guard, _) = cvar
                .wait_timeout_while(guard, READER_JOIN_TIMEOUT, |done| !*done)
                .unwrap_or_else(PoisonError::into_inner);
            if *guard {
                drop(guard);
                let _ = reader.join();
            }
            // Otherwise detach so Drop returns promptly when a grandchild holds the slave fd.
        }
    }
}

fn validate_dimensions(rows: u16, cols: u16) -> Result<(NonZeroU16, NonZeroU16), TerminalError> {
    match (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
        (Some(r), Some(c)) => Ok((r, c)),
        _ => Err(TerminalError::InvalidSize { rows, cols }),
    }
}

fn terminate_and_reap(child: &mut (dyn Child + Send + Sync)) {
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn resolve_shell(override_shell: Option<&str>) -> String {
    #[cfg(unix)]
    let env_shell = std::env::var("SHELL").ok();
    #[cfg(windows)]
    let env_shell = std::env::var("COMSPEC").ok();
    #[cfg(not(any(unix, windows)))]
    let env_shell: Option<String> = None;

    resolve_shell_from(override_shell, env_shell.as_deref())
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

fn convert_color(color: vt100::Color) -> TerminalColor {
    match color {
        vt100::Color::Default => TerminalColor::Default,
        vt100::Color::Idx(idx) => TerminalColor::Indexed(idx),
        vt100::Color::Rgb(r, g, b) => TerminalColor::Rgb(r, g, b),
    }
}

fn convert_cell(cell: Option<&vt100::Cell>) -> TerminalCell {
    let Some(cell) = cell else {
        return TerminalCell::default();
    };
    let ch = if cell.has_contents() {
        cell.contents().chars().next().unwrap_or(' ')
    } else {
        ' '
    };
    TerminalCell {
        ch,
        fg: convert_color(cell.fgcolor()),
        bg: convert_color(cell.bgcolor()),
        bold: cell.bold(),
        inverse: cell.inverse(),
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
        #[cfg(not(unix))]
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
        parser.process(b"\x1b[1;7;38;2;10;20;30;48;5;42mX\x1b[0m");
        let cell = convert_cell(parser.screen().cell(0, 0));
        assert_eq!(
            cell,
            TerminalCell {
                ch: 'X',
                fg: TerminalColor::Rgb(10, 20, 30),
                bg: TerminalColor::Indexed(42),
                bold: true,
                inverse: true,
            }
        );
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

        session
            .write_bytes(b"pwd && printf '\\033[31mRED\\033[0m\\n' && exit\n")
            .expect("write command");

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
        assert!(
            text.contains(expected_cwd.as_ref()) || text.contains(expected_canonical.as_ref()),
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
                cols: 40,
                shell: test_shell(),
                scrollback: 100,
            },
            Arc::new(|| {}),
        )
        .expect("spawn shell");

        session
            .write_bytes(
                b"i=1; while [ $i -le 15 ]; do printf 'LINE-%02d\\n' $i; i=$((i+1)); done; exit\n",
            )
            .expect("write loop");

        wait_for_exit(&session, Duration::from_secs(5));

        let live = session.snapshot();
        assert!(
            live.scrollback_len > 0,
            "expected scrollback_len > 0, got {}",
            live.scrollback_len
        );
        assert!(session.plain_text().contains("LINE-15"));

        session.set_scrollback_offset(live.scrollback_len);
        let scrolled = session.snapshot();
        assert!(!scrolled.cursor_visible);
        assert!(
            session.plain_text().contains("LINE-01"),
            "expected scrollback view to contain LINE-01, got:\n{}",
            session.plain_text()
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
}
