//! Drag a file out of the app, so it can be dropped on a browser's upload box or Explorer.
//!
//! The Shell builds the data object for a file: [`IShellItem::BindToHandler`] with
//! `BHID_DataObject` gives an `IDataObject` that carries it the way Explorer does (file drop,
//! shell id list), which browsers accept. [`SHDoDragDrop`] runs the drag with the Shell's own drop
//! source on an OLE STA thread.
//!
//! Running `SHDoDragDrop` directly on GPUI's UI thread pumps a nested Win32 modal loop while
//! `on_mouse_move` still holds `AppCell` mutably borrowed, causing `RefCell already borrowed`
//! aborts when async task wakes or `WndProc` fire. Offloading the modal loop to a guarded
//! background STA thread (attached to the caller's input queue via [`AttachThreadInput`]) keeps
//! `AppCell` unborrowed while allowing normal drag-and-drop capture.
//!
//! <https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shdodragdrop>

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{
    DROPEFFECT_COPY, DROPEFFECT_LINK, OleInitialize, OleUninitialize,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::{
    BHID_DataObject, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop,
};
use windows::core::HSTRING;

/// Prevents overlapping drags from spawning multiple OLE modal loops at once.
static DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);

struct DragGuard;

impl Drop for DragGuard {
    fn drop(&mut self) {
        DRAG_ACTIVE.store(false, Ordering::Release);
    }
}

struct OleGuard;

impl Drop for OleGuard {
    fn drop(&mut self) {
        // SAFETY: balances the `OleInitialize` call that succeeded on this STA thread.
        unsafe { OleUninitialize() };
    }
}

struct ThreadInputAttach {
    self_tid: u32,
    ui_tid: u32,
}

impl ThreadInputAttach {
    fn new(ui_tid: u32) -> Option<Self> {
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        let self_tid = unsafe { GetCurrentThreadId() };
        if self_tid == ui_tid {
            return None;
        }
        // SAFETY: attaches this drag thread's input queue to the UI thread while the drag modal
        // loop runs so `SHDoDragDrop` can capture mouse input from the active button press.
        unsafe { AttachThreadInput(self_tid, ui_tid, true) }
            .as_bool()
            .then_some(Self { self_tid, ui_tid })
    }
}

impl Drop for ThreadInputAttach {
    fn drop(&mut self) {
        // SAFETY: detaches the thread input pair previously attached in `ThreadInputAttach::new`.
        unsafe {
            let _ = AttachThreadInput(self.self_tid, self.ui_tid, false);
        }
    }
}

/// Starts a drag of `file` on a dedicated OLE STA thread so the UI thread never enters a nested
/// modal message loop while GPUI's `AppCell` is borrowed.
///
/// Overlapping drags while one is already in flight are skipped cleanly.
///
/// # Errors
/// The drag worker thread couldn't be spawned.
pub fn drag_file(file: &Path) -> windows::core::Result<()> {
    if DRAG_ACTIVE.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return Ok(());
    }
    let path = file.to_path_buf();
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let ui_tid = unsafe { GetCurrentThreadId() };
    let spawned = std::thread::Builder::new().name("zc-ole-drag".into()).spawn(move || {
        let _drag_guard = DragGuard;
        let _ = run_drag(&path, ui_tid);
    });
    if spawned.is_err() {
        DRAG_ACTIVE.store(false, Ordering::Release);
        return Err(windows::core::Error::from_thread());
    }
    Ok(())
}

fn run_drag(file: &Path, ui_tid: u32) -> windows::core::Result<()> {
    // SAFETY: initializes OLE as STA on this dedicated worker thread; balanced by `OleGuard`.
    unsafe { OleInitialize(None) }?;
    let _ole = OleGuard;
    let path = HSTRING::from(file.as_os_str());
    // SAFETY: `path` is a valid wide string that lives across the call.
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&path, None) }?;
    // SAFETY: `item` is a live shell item; no bind context is needed.
    let data: IDataObject = unsafe { item.BindToHandler(None, &BHID_DataObject) }?;
    let _attach = ThreadInputAttach::new(ui_tid);
    // SAFETY: `data` is live for the whole call. A null drop source makes the Shell use its own.
    unsafe { SHDoDragDrop(None, &data, None, DROPEFFECT_COPY | DROPEFFECT_LINK) }?;
    Ok(())
}
