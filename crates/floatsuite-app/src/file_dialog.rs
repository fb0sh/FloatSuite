//! Cross-platform file/folder dialog dispatcher.
//!
//! On Windows, `cpui 0.4.3`'s built-in `SHBrowseForFolderW` dialog uses a throwaway thread with
//! `CoUninitialize()`, which can hang on Windows 11 Shell extensions (leaving the main window
//! disabled) or fail to resolve modern virtual folders. Following Winc's battle-tested approach,
//! live Win32 windows dispatch modern `IFileOpenDialog` / `IFileSaveDialog` (`rfd`) on a
//! persistent STA background worker thread that initializes COM once and wakes `cpui` via `Waker`.
//! Headless tests (`cpui-test::Harness`) and macOS/Linux fall through to `Ui::show_file_dialog`.

use std::path::PathBuf;

use cpui::{FileDialog, FileDialogOutcome, Ui};
use crossbeam_channel::{Receiver, Sender, unbounded};

/// Logical purpose of a system file or folder dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialogPurpose {
    OpenFolder,
    ExportCa,
    ImportPlugin,
    AttachAiImage,
    SaveScratchFile,
    PickFuzzWordlist,
    PluginPick,
}

impl DialogPurpose {
    pub const ALL: [DialogPurpose; 7] = [
        DialogPurpose::OpenFolder,
        DialogPurpose::ExportCa,
        DialogPurpose::ImportPlugin,
        DialogPurpose::AttachAiImage,
        DialogPurpose::SaveScratchFile,
        DialogPurpose::PickFuzzWordlist,
        DialogPurpose::PluginPick,
    ];

    /// Stable key passed to `Ui::show_file_dialog` / `Ui::file_dialog_outcome`.
    pub const fn key(self) -> &'static str {
        match self {
            DialogPurpose::OpenFolder => "open_folder",
            DialogPurpose::ExportCa => "export_ca",
            DialogPurpose::ImportPlugin => "import_plugin",
            DialogPurpose::AttachAiImage => "attach_ai_image",
            DialogPurpose::SaveScratchFile => "save_scratch_file",
            DialogPurpose::PickFuzzWordlist => "pick_fuzz_wordlist",
            DialogPurpose::PluginPick => "plugin_pick",
        }
    }
}

/// Completed outcome from a file/folder dialog.
#[derive(Debug, Clone)]
pub struct DialogResult {
    pub purpose: DialogPurpose,
    pub path: Option<PathBuf>,
    pub paths: Vec<PathBuf>,
    pub cancelled: bool,
    pub unavailable: bool,
}

/// Channel pair carrying asynchronous native dialog results back to the UI thread.
pub struct FileDialogChannel {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    tx: Sender<DialogResult>,
    rx: Receiver<DialogResult>,
}

impl Default for FileDialogChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl FileDialogChannel {
    pub fn new() -> Self {
        let (tx, rx) = unbounded();
        Self { tx, rx }
    }
}

/// Opens a file/folder dialog using the platform-appropriate implementation.
pub fn show_dialog(
    ui: &mut Ui<'_>,
    channel: &FileDialogChannel,
    purpose: DialogPurpose,
    dialog: FileDialog,
) {
    #[cfg(target_os = "windows")]
    {
        if win32::try_show_dialog(ui, &channel.tx, purpose, &dialog) {
            return;
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = channel;

    ui.show_file_dialog(purpose.key(), dialog);
}

/// Drains all completed dialog outcomes from both the native channel and `cpui`.
pub fn poll_results(ui: &Ui<'_>, channel: &FileDialogChannel) -> Vec<DialogResult> {
    let mut results = Vec::new();
    while let Ok(res) = channel.rx.try_recv() {
        results.push(res);
    }
    for purpose in DialogPurpose::ALL {
        match ui.file_dialog_outcome(purpose.key()) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                results.push(DialogResult {
                    purpose,
                    path: paths.first().cloned(),
                    paths: paths.to_vec(),
                    cancelled: false,
                    unavailable: false,
                });
            }
            Some(FileDialogOutcome::Unavailable) => {
                results.push(DialogResult {
                    purpose,
                    path: None,
                    paths: Vec::new(),
                    cancelled: false,
                    unavailable: true,
                });
            }
            Some(FileDialogOutcome::Cancelled) => {
                if matches!(
                    purpose,
                    DialogPurpose::PluginPick
                        | DialogPurpose::ExportCa
                        | DialogPurpose::SaveScratchFile
                        | DialogPurpose::PickFuzzWordlist
                ) {
                    results.push(DialogResult {
                        purpose,
                        path: None,
                        paths: Vec::new(),
                        cancelled: true,
                        unavailable: false,
                    });
                }
            }
            None => {}
            Some(_) => {}
        }
    }
    results
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::num::NonZeroIsize;
    use std::ptr::{null, null_mut};
    use std::sync::{OnceLock, mpsc};

    use cpui::raw_window_handle::{
        DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
        Win32WindowHandle, WindowHandle,
    };
    use cpui::{FileDialog, FileDialogKind, Ui};
    use crossbeam_channel::Sender;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, EnumThreadWindows, GetPropW,
        GetWindowRect, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, RemovePropW,
        SetForegroundWindow, SetPropW, TranslateMessage, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::{DialogPurpose, DialogResult};

    const DIALOG_THREAD: &str = "FloatSuiteFileDialogThread";
    const DIALOG_PENDING: usize = 1;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    #[derive(Clone, Copy)]
    struct MainWindow(isize);

    impl MainWindow {
        fn hwnd(self) -> HWND {
            self.0 as HWND
        }
    }

    fn begin_file_dialog(main: MainWindow) -> bool {
        let name = wide(DIALOG_THREAD);
        // SAFETY: `name` is NUL-terminated; `main` is a live HWND on the UI thread.
        let existing = unsafe { GetPropW(main.hwnd(), name.as_ptr()) } as usize;
        if existing != 0 {
            if existing > DIALOG_PENDING {
                // SAFETY: callback only reads HWNDs and brings the visible dialog forward.
                unsafe { EnumThreadWindows(existing as u32, Some(raise_visible), 0) };
            }
            return false;
        }
        // SAFETY: `name` is NUL-terminated; disabling own HWND on UI thread cannot deadlock.
        unsafe {
            SetPropW(main.hwnd(), name.as_ptr(), DIALOG_PENDING as _);
            EnableWindow(main.hwnd(), 0);
        }
        true
    }

    fn restore_main(main: MainWindow) {
        let name = wide(DIALOG_THREAD);
        // SAFETY: `RemovePropW`, `IsWindowEnabled`, `EnableWindow`, `SetForegroundWindow` are
        // safe to invoke on a valid Win32 HWND from the dialog worker thread.
        unsafe {
            RemovePropW(main.hwnd(), name.as_ptr());
            if IsWindowEnabled(main.hwnd()) == 0 {
                EnableWindow(main.hwnd(), 1);
            }
            SetForegroundWindow(main.hwnd());
        }
    }

    unsafe extern "system" fn raise_visible(hwnd: HWND, _: LPARAM) -> BOOL {
        // SAFETY: `hwnd` is supplied by Windows during `EnumThreadWindows`.
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            SetForegroundWindow(hwnd);
        }
        0
    }

    struct MainRestoreGuard(MainWindow);

    impl Drop for MainRestoreGuard {
        fn drop(&mut self) {
            restore_main(self.0);
        }
    }

    struct DialogOwner {
        owner: NonZeroIsize,
    }

    impl DialogOwner {
        fn new(main: MainWindow) -> Option<Self> {
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let class = wide("STATIC");
            // SAFETY: `rect` is stack-allocated and `class` is NUL-terminated UTF-16.
            let owner = unsafe {
                GetWindowRect(main.hwnd(), &mut rect);
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class.as_ptr(),
                    null(),
                    WS_POPUP,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            let owner = NonZeroIsize::new(owner as isize)?;
            let name = wide(DIALOG_THREAD);
            // SAFETY: `name` is NUL-terminated; stores current STA worker thread ID.
            unsafe {
                SetPropW(
                    main.hwnd(),
                    name.as_ptr(),
                    GetCurrentThreadId() as usize as _,
                );
                if IsWindowEnabled(main.hwnd()) != 0 {
                    EnableWindow(main.hwnd(), 0);
                }
            }
            Some(DialogOwner { owner })
        }
    }

    impl Drop for DialogOwner {
        fn drop(&mut self) {
            // SAFETY: `owner` was created on this STA thread and is destroyed once.
            unsafe {
                DestroyWindow(self.owner.get() as HWND);
            }
        }
    }

    impl HasWindowHandle for DialogOwner {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let raw = RawWindowHandle::Win32(Win32WindowHandle::new(self.owner));
            // SAFETY: `owner` remains valid until `self` is dropped.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    impl HasDisplayHandle for DialogOwner {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            Ok(DisplayHandle::windows())
        }
    }

    fn drain_thread_messages() {
        // SAFETY: zeroed `MSG` is valid; pumps residual messages on this STA thread only.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn run_on_sta_worker(task: impl FnOnce() + Send + 'static) -> bool {
        type Job = Box<dyn FnOnce() + Send>;
        static WORKER: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
        let tx = WORKER.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            let _ = std::thread::Builder::new()
                .name("floatsuite-win-dialog".into())
                .spawn(move || {
                    // SAFETY: Dedicated STA thread initialized once for process lifetime (never
                    // calling `CoUninitialize`, avoiding Win11 Shell extension teardown hangs).
                    let _ = unsafe {
                        CoInitializeEx(
                            null(),
                            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                        )
                    };
                    while let Ok(job) = rx.recv() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                        drain_thread_messages();
                    }
                });
            tx
        });
        tx.send(Box::new(task)).is_ok()
    }

    /// Dispatches a modern Win32 COM dialog (`rfd`) if a live HWND exists; returns `false` in
    /// headless test mode so `cpui::Ui::show_file_dialog` handles it instead.
    pub(super) fn try_show_dialog(
        ui: &Ui<'_>,
        tx: &Sender<DialogResult>,
        purpose: DialogPurpose,
        dialog: &FileDialog,
    ) -> bool {
        let Ok(handle) = ui.window_handle() else {
            return false;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return false;
        };
        let main = MainWindow(win32.hwnd.get());
        if !begin_file_dialog(main) {
            // Another native modal dialog is already open. Immediately resolve `PluginPick` as
            // cancelled so `app.pending_plugin_dialog` never stalls forever waiting on a result
            // that will not arrive.
            if purpose == DialogPurpose::PluginPick {
                let _ = tx.send(DialogResult {
                    purpose,
                    path: None,
                    paths: Vec::new(),
                    cancelled: true,
                    unavailable: false,
                });
                ui.waker().wake();
            }
            return true;
        }

        let waker = ui.waker();
        let waker_worker = waker.clone();
        let tx_worker = tx.clone();
        let kind = dialog.kind;
        let title = dialog.title.clone();
        let directory = dialog.directory.clone();
        let file_name = dialog.file_name.clone();
        let filters: Vec<(String, Vec<String>)> = dialog
            .filters
            .iter()
            .map(|f| (f.name.clone(), f.extensions.clone()))
            .collect();

        let dispatched = run_on_sta_worker(move || {
            // Unconditional guard ensures `restore_main(main)` always runs even if
            // `DialogOwner::new` fails (`CreateWindowExW` returns null) or the dialog panics.
            let restore_guard = MainRestoreGuard(main);
            let owner = DialogOwner::new(main);
            let mut rfd = rfd::FileDialog::new();
            if let Some(title) = &title {
                rfd = rfd.set_title(title);
            }
            if let Some(dir) = &directory {
                rfd = rfd.set_directory(dir);
            }
            for (name, exts) in &filters {
                let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
                rfd = rfd.add_filter(name, &ext_refs);
            }
            if let Some(owner) = &owner {
                rfd = rfd.set_parent(owner);
            }

            let paths = match kind {
                FileDialogKind::OpenFolder => rfd.pick_folder().into_iter().collect::<Vec<_>>(),
                FileDialogKind::OpenFile => rfd.pick_file().into_iter().collect::<Vec<_>>(),
                FileDialogKind::OpenFiles => rfd.pick_files().unwrap_or_default(),
                FileDialogKind::SaveFile => {
                    if let Some(name) = &file_name {
                        rfd = rfd.set_file_name(name);
                    }
                    rfd.save_file().into_iter().collect::<Vec<_>>()
                }
                _ => Vec::new(),
            };

            drop(owner);
            drop(restore_guard);
            let cancelled = paths.is_empty();
            let _ = tx_worker.send(DialogResult {
                purpose,
                path: paths.first().cloned(),
                paths,
                cancelled,
                unavailable: false,
            });
            waker_worker.wake();
        });

        if !dispatched {
            restore_main(main);
            let _ = tx.send(DialogResult {
                purpose,
                path: None,
                paths: Vec::new(),
                cancelled: false,
                unavailable: true,
            });
            waker.wake();
        }
        true
    }
}
