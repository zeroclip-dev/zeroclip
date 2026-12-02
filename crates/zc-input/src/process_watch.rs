//! Watching a game process until it exits, for crash rescue.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HANDLE, WAIT_EVENT, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use zc_core::ports::{Emit, OsEvent, SourceError};
use zc_win::error::WinResultExt;

/// A manual-reset Win32 event shared across process watcher threads so [`RawInputSource`](crate::RawInputSource)'s `stop`
/// can wake and join them cleanly.
#[derive(Clone, Debug)]
pub struct StopSignal {
    event: Arc<OwnedHandle>,
}

impl StopSignal {
    /// Creates a new unsignalled manual-reset stop event.
    ///
    /// # Errors
    /// `CreateEventW` failed.
    pub fn new() -> Result<Self, SourceError> {
        // SAFETY: manual-reset, initially unsignalled, unnamed event; the returned handle is
        // owned exclusively by the `OwnedHandle` created immediately below.
        let handle = unsafe { CreateEventW(None, true, false, None) }.context("CreateEventW")?;
        // SAFETY: `handle` is a fresh, valid event handle from `CreateEventW`.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        Ok(Self { event: Arc::new(owned) })
    }

    /// Signals all waiting watcher threads to exit without emitting a synthetic exit event.
    pub fn signal(&self) {
        let handle = HANDLE(self.event.as_raw_handle());
        // SAFETY: `handle` is a live manual-reset event kept alive by `self.event`.
        let _ = unsafe { SetEvent(handle) };
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.event.as_raw_handle())
    }
}

/// Reports [`OsEvent::ProcessExited`] once `pid` ends.
///
/// Opens the process with only `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`, rights
/// Windows grants even for most protected and anti-cheat processes, then parks a thread waiting
/// for the process handle to signal. Only then is
/// [GetExitCodeProcess](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getexitcodeprocess)
/// asked: before exit it returns `STILL_ACTIVE` (259), which would look like a crash code.
///
/// If the wait or the exit-code query fails, the event is still sent (so the caller stops
/// tracking the pid) with [`UNKNOWN_EXIT_CODE`]: not 0, so it is never mistaken for a clean
/// quit and crash rescue errs on the side of saving the footage.
///
/// # Errors
/// The process couldn't be opened (already gone, or access denied), or the watcher thread
/// couldn't start.
pub fn watch(pid: u32, emit: Emit<OsEvent>) -> Result<(), SourceError> {
    let owned = open_watch_handle(pid)?;
    std::thread::Builder::new()
        .name(format!("zc-procwatch-{pid}"))
        .spawn(move || {
            let handle = HANDLE(owned.as_raw_handle());
            emit(OsEvent::ProcessExited { pid, exit_code: wait_for_exit(handle) });
        })
        .map_err(|e| {
            SourceError::Other(format!("couldn't start the process watcher thread: {e}"))
        })?;
    Ok(())
}

/// Like [`watch`], but cancels the wait cleanly when `stop` is signalled and returns the
/// [`JoinHandle`] so the caller can join the thread on shutdown.
///
/// # Errors
/// The process couldn't be opened, or the watcher thread couldn't start.
pub fn watch_cancellable(
    pid: u32,
    emit: Emit<OsEvent>,
    stop: StopSignal,
) -> Result<JoinHandle<()>, SourceError> {
    let owned = open_watch_handle(pid)?;
    std::thread::Builder::new()
        .name(format!("zc-procwatch-{pid}"))
        .spawn(move || {
            let proc_handle = HANDLE(owned.as_raw_handle());
            if let Some(exit_code) = wait_for_exit_or_stop(proc_handle, stop.raw()) {
                emit(OsEvent::ProcessExited { pid, exit_code });
            }
        })
        .map_err(|e| SourceError::Other(format!("couldn't start the process watcher thread: {e}")))
}

fn open_watch_handle(pid: u32) -> Result<OwnedHandle, SourceError> {
    // SAFETY: OpenProcess takes no pointers; a bad pid just returns an error.
    let handle =
        unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .context("OpenProcess")?;
    // SAFETY: OpenProcess succeeded, so this is a valid, non-null handle we own; nothing else
    // closes it. OwnedHandle is Send (HANDLE isn't) and closes it on drop, including when the
    // thread fails to start and the closure is dropped unrun.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// `exit_code` when the wait or [GetExitCodeProcess] failed. Never a real exit code in
/// practice (it would be NTSTATUS severity "error", facility 0xFFF).
///
/// [GetExitCodeProcess]: https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getexitcodeprocess
pub const UNKNOWN_EXIT_CODE: u32 = u32::MAX;

/// Blocks until `handle`'s process ends and returns its exit code, or [`UNKNOWN_EXIT_CODE`].
fn wait_for_exit(handle: HANDLE) -> u32 {
    // SAFETY: `handle` is a live process handle with SYNCHRONIZE, owned by the caller for the
    // whole call.
    if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
        return UNKNOWN_EXIT_CODE;
    }
    read_exit_code(handle)
}

/// Blocks until either `proc_handle` exits (`Some(exit_code)`) or `stop_handle` signals (`None`).
fn wait_for_exit_or_stop(proc_handle: HANDLE, stop_handle: HANDLE) -> Option<u32> {
    let handles = [proc_handle, stop_handle];
    // SAFETY: both handles are valid and owned/kept alive by the caller for the duration of the
    // wait. `bWaitAll = false` returns as soon as either signals.
    let waited = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
    if waited == WAIT_OBJECT_0 {
        Some(read_exit_code(proc_handle))
    } else if waited == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
        None
    } else {
        Some(UNKNOWN_EXIT_CODE)
    }
}

fn read_exit_code(handle: HANDLE) -> u32 {
    let mut code = 0u32;
    // SAFETY: a live handle with PROCESS_QUERY_LIMITED_INFORMATION; `code` is a valid
    // out-pointer.
    match unsafe { GetExitCodeProcess(handle, &raw mut code) } {
        Ok(()) => code,
        Err(_) => UNKNOWN_EXIT_CODE,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use super::*;

    #[test]
    fn reports_the_exit_code_of_a_watched_process() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 2 127.0.0.1 >nul & exit 3"])
            .spawn()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        watch(child.id(), Arc::new(move |e| tx.send(e).unwrap())).unwrap();
        let event = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, OsEvent::ProcessExited { exit_code: 3, .. }), "{event:?}");
        let _ = child.wait();
    }

    #[test]
    fn cancellable_watcher_exits_without_emitting_when_stopped() {
        let stop = StopSignal::new().unwrap();
        let (tx, rx) = mpsc::channel();
        // Watch our own live process so it won't exit on its own.
        let handle = watch_cancellable(
            std::process::id(),
            Arc::new(move |e| tx.send(e).unwrap()),
            stop.clone(),
        )
        .unwrap();
        stop.signal();
        handle.join().expect("watcher thread joins cleanly");
        assert!(rx.try_recv().is_err(), "cancelled watcher must not emit ProcessExited");
    }
}
