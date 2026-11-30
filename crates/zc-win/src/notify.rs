//! A Windows desktop notification for a failure, for when the user is in a game and ZeroClip's
//! window is not in front.
//!
//! It is a tray balloon: a short-lived notification-area icon added with
//! [`Shell_NotifyIconW`](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shell_notifyiconw)
//! and `NIF_INFO`, which Windows 10 and 11 show as a toast in the action centre. No new
//! `windows` feature is needed (`Win32_UI_Shell` is on). The icon is removed again after a
//! few seconds. The owner window is the toast overlay's, so it needs no window of its own.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;

use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_ERROR, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, IDI_ERROR, LoadIconW,
};

/// Our own icon id, so it can't clash with the tray's.
const ICON_ID: u32 = 0x5a43;
/// How long the balloon's icon stays in the tray before it is removed.
const LIFETIME: Duration = Duration::from_secs(10);

static GENERATION: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WORKER: OnceLock<Result<Mutex<Sender<NotifyRequest>>, String>> = OnceLock::new();

struct NotifyRequest {
    generation: u64,
    owner: isize,
    title: String,
    text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotifyOp {
    Add,
    Modify,
}

fn decide_op(active: bool) -> NotifyOp {
    if active { NotifyOp::Modify } else { NotifyOp::Add }
}

fn should_delete(current_gen: u64, active_gen: u64, active: bool) -> bool {
    active && current_gen == active_gen
}

/// Whether a window of this process has the keyboard focus.
pub fn app_is_foreground() -> bool {
    // SAFETY: both calls take plain values and write only to the local `pid`.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        pid == std::process::id()
    }
}

fn fill<const N: usize>(dst: &mut [u16; N], text: &str) {
    // Leave room for the closing NUL; the array starts zeroed.
    for (slot, unit) in dst.iter_mut().zip(text.encode_utf16().take(N - 1)) {
        *slot = unit;
    }
}

fn spawn_worker() -> Result<Mutex<Sender<NotifyRequest>>, String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("zc-notify".into())
        .spawn(move || worker_loop(rx))
        .map_err(|e| e.to_string())?;
    Ok(Mutex::new(tx))
}

fn worker_loop(rx: mpsc::Receiver<NotifyRequest>) {
    let mut deadline: Option<Instant> = None;
    let mut active_gen: u64 = 0;

    loop {
        let next = match deadline {
            Some(at) => {
                let wait = at.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(req) => Some(req),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match rx.recv() {
                Ok(req) => Some(req),
                Err(_) => return,
            },
        };

        match next {
            Some(req) => {
                if show_balloon(&req) {
                    active_gen = req.generation;
                    deadline = Some(Instant::now() + LIFETIME);
                } else {
                    ACTIVE.store(false, Ordering::Release);
                    deadline = None;
                }
            }
            None => {
                let current_gen = GENERATION.load(Ordering::Acquire);
                let active = ACTIVE.load(Ordering::Acquire);
                if should_delete(current_gen, active_gen, active) {
                    if let Some(hwnd) = super::toast::window() {
                        delete_balloon(hwnd);
                    }
                    ACTIVE.store(false, Ordering::Release);
                }
                deadline = None;
            }
        }
    }
}

fn show_balloon(req: &NotifyRequest) -> bool {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(req.owner as *mut c_void),
        uID: ICON_ID,
        uFlags: NIF_ICON | NIF_TIP | NIF_INFO,
        dwInfoFlags: NIIF_ERROR,
        ..Default::default()
    };
    // SAFETY: loads a stock system icon, which needs no freeing.
    let Ok(icon) = (unsafe { LoadIconW(None, IDI_ERROR) }) else {
        return false;
    };
    data.hIcon = icon;
    fill(&mut data.szTip, "ZeroClip");
    fill(&mut data.szInfoTitle, &req.title);
    fill(&mut data.szInfo, &req.text);

    let op = decide_op(ACTIVE.load(Ordering::Acquire));
    // SAFETY: `data` is fully initialised and lives across the call.
    let shown = unsafe {
        match op {
            NotifyOp::Modify => {
                Shell_NotifyIconW(NIM_MODIFY, &data).as_bool()
                    || Shell_NotifyIconW(NIM_ADD, &data).as_bool()
            }
            NotifyOp::Add => Shell_NotifyIconW(NIM_ADD, &data).as_bool(),
        }
    };
    if shown {
        ACTIVE.store(true, Ordering::Release);
    }
    shown
}

fn delete_balloon(hwnd: HWND) {
    // The shell finds the icon by window and id alone.
    let gone = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    };
    // SAFETY: removes the icon added above; `gone` lives across the call.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &gone) };
}

/// Shows a desktop notification with `title` and `text`.
///
/// Offloads `Shell_NotifyIconW` onto a background worker thread so Explorer RPC never blocks the
/// UI thread, and updates any active notification in place instead of colliding on `ICON_ID`.
///
/// # Errors
/// There is no overlay window to own the icon, or the worker thread could not start.
pub fn error(title: &str, text: &str) -> Result<(), String> {
    let hwnd = super::toast::window().ok_or("no window to own the notification")?;
    let tx = WORKER.get_or_init(spawn_worker).as_ref().map_err(Clone::clone)?;
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let req = NotifyRequest {
        generation,
        owner: hwnd.0 as isize,
        title: title.to_owned(),
        text: text.to_owned(),
    };
    tx.lock().map_err(|e| e.to_string())?.send(req).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_notification_uses_modify_instead_of_add() {
        assert_eq!(decide_op(false), NotifyOp::Add);
        assert_eq!(decide_op(true), NotifyOp::Modify);
    }

    #[test]
    fn stale_generation_never_deletes_newer_notification() {
        assert!(!should_delete(2, 1, true));
        assert!(!should_delete(1, 1, false));
        assert!(should_delete(2, 2, true));
    }

    #[test]
    fn fill_truncates_and_nul_terminates() {
        let mut buf = [0u16; 6];
        fill(&mut buf, "ZeroClip");
        assert_eq!(buf[5], 0);
        assert_eq!(String::from_utf16_lossy(&buf[..5]), "ZeroC");
    }
}
