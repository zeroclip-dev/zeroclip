//! Foreground-window tracking for the profile engine.

use std::cell::RefCell;

use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND, GWL_STYLE, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsZoomed, OBJID_WINDOW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_CAPTION, WS_THICKFRAME,
};
use windows::core::PWSTR;
use zc_core::ports::{OsEvent, SourceError};
use zc_win::error::platform_error;

/// Minimum window dimensions accepted for foreground reporting / WGC window capture, so tiny
/// splash/launcher popups don't stall capture.
pub const MIN_CAPTURE_WIDTH: i32 = 320;
/// Minimum window height accepted for foreground reporting / WGC window capture.
pub const MIN_CAPTURE_HEIGHT: i32 = 240;

type Emitter = Box<dyn FnMut(OsEvent)>;

/// Deduplicates foreground reports by `(hwnd, pid, fullscreen)` so `EVENT_OBJECT_LOCATIONCHANGE`
/// only emits when focus or fullscreen state actually changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ForegroundDedup {
    last: Option<(isize, u32, bool)>,
}

impl ForegroundDedup {
    fn accept(&mut self, hwnd: isize, pid: u32, fullscreen: bool) -> bool {
        let key = (hwnd, pid, fullscreen);
        if self.last == Some(key) {
            return false;
        }
        self.last = Some(key);
        true
    }

    fn reset(&mut self) {
        self.last = None;
    }
}

thread_local! {
    // The WinEvent callback has no user-data pointer, so it finds the emitter here.
    // It only runs on the thread that installed the hook.
    static EMIT: RefCell<Option<Emitter>> = const { RefCell::new(None) };
    static DEDUP: RefCell<ForegroundDedup> = const { RefCell::new(ForegroundDedup { last: None }) };
}

fn is_tiny_window(width: i32, height: i32) -> bool {
    width < MIN_CAPTURE_WIDTH || height < MIN_CAPTURE_HEIGHT
}

fn window_dimensions(hwnd: HWND) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-parameter for the call; it is only read on success.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some((rect.right - rect.left, rect.bottom - rect.top))
}

fn report(hwnd: HWND) {
    let Some((width, height)) = window_dimensions(hwnd) else {
        return;
    };
    if is_tiny_window(width, height) {
        return;
    }
    if let Some((pid, exe)) = process_for_window(hwnd) {
        let fullscreen = covers_its_monitor(hwnd);
        let changed = DEDUP.with(|cell| {
            // try_borrow_mut: a panic must never unwind out of the extern callback.
            cell.try_borrow_mut()
                .is_ok_and(|mut dedup| dedup.accept(hwnd.0 as isize, pid, fullscreen))
        });
        if !changed {
            return;
        }
        EMIT.with(|cell| {
            // try_borrow: a panic must never unwind out of the extern callback.
            if let Ok(mut emit) = cell.try_borrow_mut()
                && let Some(emit) = emit.as_mut()
            {
                emit(OsEvent::Foreground { pid, hwnd: hwnd.0 as isize, exe, fullscreen });
            }
        });
    }
}

fn is_decorated_chrome(style: u32) -> bool {
    (style & WS_CAPTION.0) == WS_CAPTION.0 || (style & WS_THICKFRAME.0) != 0
}

/// Whether the window covers its whole monitor: fullscreen, or borderless on it. A
/// maximised window with standard decorated chrome (`WS_CAPTION` or `WS_THICKFRAME`) doesn't
/// count, even when it overshoots the monitor by its frame (no taskbar on that monitor, or an
/// auto-hide taskbar): it is checked with
/// [IsZoomed](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-iszoomed) and
/// [GetWindowLongPtrW](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getwindowlongptrw)
/// first. Borderless maximised windows that cover `rcMonitor` still count as fullscreen.
/// Otherwise compares [GetWindowRect](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getwindowrect)
/// with the monitor's `rcMonitor` from [MONITORINFO](https://learn.microsoft.com/windows/win32/api/winuser/ns-winuser-monitorinfo).
/// `false` when either can't be read (the window closed already).
#[must_use]
pub fn covers_its_monitor(hwnd: HWND) -> bool {
    // SAFETY: plain FFI call; a bad handle gives FALSE.
    if unsafe { IsZoomed(hwnd) }.as_bool() {
        // SAFETY: `GetWindowLongPtrW` reads the style of `hwnd`; a bad handle gives 0.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        if is_decorated_chrome(style) {
            return false;
        }
    }
    let mut window = RECT::default();
    // SAFETY: `window` is a valid out-parameter for the call; it is only read on success.
    if unsafe { GetWindowRect(hwnd, &mut window) }.is_err() {
        return false;
    }
    // SAFETY: plain FFI call; for any window it returns the nearest monitor, and a bad handle
    // makes `GetMonitorInfoW` below fail instead.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
        ..MONITORINFO::default()
    };
    // SAFETY: `info` is a valid out-parameter, and its `cbSize` is set as the API requires.
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    let m = info.rcMonitor;
    window.left <= m.left
        && window.top <= m.top
        && window.right >= m.right
        && window.bottom >= m.bottom
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if (event == EVENT_SYSTEM_FOREGROUND || event == EVENT_OBJECT_LOCATIONCHANGE)
        && id_object == OBJID_WINDOW.0
        && !hwnd.0.is_null()
        // SAFETY: plain FFI call returning the current foreground HWND.
        && unsafe { GetForegroundWindow() } == hwnd
    {
        report(hwnd);
    }
}

/// Installs the foreground and location-change hooks on the current (message) thread
/// ([SetWinEventHook](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-setwineventhook)),
/// and reports the window that has focus right now.
///
/// Out-of-context, so nothing is injected into other processes, and our own
/// windows are skipped. The hooks go away with the thread that installed them, so
/// stopping the message thread is enough.
///
/// # Errors
/// A hook couldn't be installed.
pub fn install(emit: impl FnMut(OsEvent) + 'static) -> Result<(), SourceError> {
    EMIT.with(|cell| *cell.borrow_mut() = Some(Box::new(emit)));
    DEDUP.with(|cell| cell.borrow_mut().reset());
    // SAFETY: a valid callback with the WINEVENTPROC signature; out-of-context, so
    // it runs on this thread's message loop.
    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if fg_hook.is_invalid() {
        return Err(platform_error("SetWinEventHook", &windows::core::Error::from_thread()));
    }
    // SAFETY: a valid callback with the WINEVENTPROC signature; scoped strictly to
    // EVENT_OBJECT_LOCATIONCHANGE so non-location events aren't delivered, catching games that
    // open windowed and resize to fullscreen seconds later.
    let loc_hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if loc_hook.is_invalid() {
        let err = windows::core::Error::from_thread();
        // SAFETY: `fg_hook` was just created on this thread and is valid.
        let _ = unsafe { UnhookWinEvent(fg_hook) };
        return Err(platform_error("SetWinEventHook", &err));
    }
    // SAFETY: plain FFI calls.
    let (current, own_pid) = unsafe { (GetForegroundWindow(), GetCurrentProcessId()) };
    // At start-up ZeroClip itself usually has focus; that isn't a game.
    if process_for_window(current).is_some_and(|(pid, _)| pid != own_pid) {
        report(current);
    }
    Ok(())
}

/// The process behind a window: its id and full executable path. `None` for
/// windows we can't inspect (elevated processes, or it closed already).
#[must_use]
pub fn process_for_window(hwnd: HWND) -> Option<(u32, String)> {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-parameter; an invalid window gives 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    // SAFETY: plain FFI calls; the handle is closed on every path.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        ok.ok()?;
        Some((pid, String::from_utf16_lossy(&buf[..len as usize])))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use zc_win::message_thread::MessageThread;

    use super::*;

    #[test]
    fn process_for_window_finds_our_own_exe() {
        let (tx, rx) = mpsc::channel();
        let _thread = MessageThread::spawn(
            "test-fg",
            move |hwnd| {
                let _ = tx.send(hwnd.0 as isize);
                Ok(())
            },
            |_| {},
        )
        .expect("spawn");
        let hwnd = HWND(rx.recv().expect("hwnd") as *mut std::ffi::c_void);
        let (pid, exe) = process_for_window(hwnd).expect("our own window");
        assert_eq!(pid, std::process::id());
        assert!(exe.to_ascii_lowercase().ends_with(".exe"), "{exe}");
    }

    #[test]
    fn borderless_maximized_is_not_rejected_as_decorated_chrome() {
        use windows::Win32::UI::WindowsAndMessaging::{WS_BORDER, WS_OVERLAPPEDWINDOW, WS_POPUP};
        assert!(is_decorated_chrome(WS_OVERLAPPEDWINDOW.0));
        assert!(is_decorated_chrome(WS_CAPTION.0));
        assert!(is_decorated_chrome(WS_THICKFRAME.0));
        assert!(!is_decorated_chrome(WS_POPUP.0));
        assert!(!is_decorated_chrome(WS_POPUP.0 | WS_BORDER.0));
    }

    #[test]
    fn tiny_splash_windows_are_skipped() {
        assert!(is_tiny_window(0, 0));
        assert!(is_tiny_window(319, 240));
        assert!(is_tiny_window(320, 239));
        assert!(!is_tiny_window(320, 240));
        assert!(!is_tiny_window(1920, 1080));
    }

    #[test]
    fn foreground_dedup_emits_only_when_hwnd_pid_or_fullscreen_changes() {
        let mut dedup = ForegroundDedup::default();
        assert!(dedup.accept(100, 42, false));
        assert!(!dedup.accept(100, 42, false), "identical location change is suppressed");
        assert!(dedup.accept(100, 42, true), "delayed transition to fullscreen emits");
        assert!(!dedup.accept(100, 42, true), "repeat fullscreen location change is suppressed");
        assert!(dedup.accept(200, 99, false), "focus moving to another window emits");
        assert!(dedup.accept(100, 42, true), "returning to the game emits again");
        dedup.reset();
        assert!(dedup.accept(100, 42, true), "reset clears prior state");
    }
}
