//! Foreground-window tracking for the profile engine.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND, GWL_STYLE, GetClassNameW,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, IsIconic, IsZoomed,
    OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_CAPTION, WS_THICKFRAME,
};
use zc_core::ports::{OsEvent, SourceError};
use zc_win::error::platform_error;

/// Minimum window dimensions accepted for foreground reporting / WGC window capture, so tiny
/// splash/launcher popups don't stall capture.
pub const MIN_CAPTURE_WIDTH: i32 = 320;
/// Minimum window height accepted for foreground reporting / WGC window capture.
pub const MIN_CAPTURE_HEIGHT: i32 = 240;

type Emitter = Box<dyn FnMut(OsEvent)>;

/// Deduplicates foreground reports by `(hwnd, pid, fullscreen)` and caches the last resolved
/// `(hwnd, pid, exe)` so `EVENT_OBJECT_LOCATIONCHANGE` does not call `OpenProcess` repeatedly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ForegroundDedup {
    last: Option<(isize, u32, bool)>,
    cached_proc: Option<(isize, u32, String)>,
}

impl ForegroundDedup {
    fn would_emit(&self, hwnd: isize, pid: u32, fullscreen: bool) -> bool {
        self.last != Some((hwnd, pid, fullscreen))
    }

    fn accept(&mut self, hwnd: isize, pid: u32, fullscreen: bool) -> bool {
        let key = (hwnd, pid, fullscreen);
        if self.last == Some(key) {
            return false;
        }
        self.last = Some(key);
        true
    }

    fn cached_exe(&self, hwnd: isize, pid: u32) -> Option<String> {
        self.cached_proc
            .as_ref()
            .filter(|(h, p, _)| *h == hwnd && *p == pid)
            .map(|(_, _, exe)| exe.clone())
    }

    fn cache_exe(&mut self, hwnd: isize, pid: u32, exe: String) {
        self.cached_proc = Some((hwnd, pid, exe));
    }

    fn reset(&mut self) {
        self.last = None;
        self.cached_proc = None;
    }
}

/// Scoped `EVENT_OBJECT_LOCATIONCHANGE` hook bound to one `(pid, thread_id)`.
struct ScopedLocationHook {
    pid: u32,
    thread_id: u32,
    hook: HWINEVENTHOOK,
}

impl Drop for ScopedLocationHook {
    fn drop(&mut self) {
        if !self.hook.is_invalid() {
            // SAFETY: `self.hook` was installed on this thread by `SetWinEventHook` and is
            // unhooked once here on the same thread.
            let _ = unsafe { UnhookWinEvent(self.hook) };
        }
    }
}

thread_local! {
    // The WinEvent callback has no user-data pointer, so it finds the emitter here.
    // It only runs on the thread that installed the hook.
    static EMIT: RefCell<Option<Emitter>> = const { RefCell::new(None) };
    static DEDUP: RefCell<ForegroundDedup> = const {
        RefCell::new(ForegroundDedup { last: None, cached_proc: None })
    };
    static LOC_HOOK: RefCell<Option<ScopedLocationHook>> = const { RefCell::new(None) };
}

/// RAII guard for installed WinEvent hooks. Dropping it on the installing message thread unhooks
/// both the foreground hook and any scoped location-change hook and clears thread-local state.
pub struct ForegroundGuard {
    fg_hook: HWINEVENTHOOK,
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        if !self.fg_hook.is_invalid() {
            // SAFETY: `fg_hook` was created on this thread by `SetWinEventHook` and is unhooked
            // once here on teardown.
            let _ = unsafe { UnhookWinEvent(self.fg_hook) };
        }
        LOC_HOOK.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = None;
            }
        });
        EMIT.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = None;
            }
        });
        DEDUP.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                slot.reset();
            }
        });
    }
}

fn is_tiny_window(width: i32, height: i32) -> bool {
    width < MIN_CAPTURE_WIDTH || height < MIN_CAPTURE_HEIGHT
}

fn is_taskbar_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Shell_TrayWnd")
        || class_name.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
}

fn is_taskbar_window(hwnd: HWND) -> bool {
    let mut buf = [0_u16; 64];
    // SAFETY: `buf` is a writable UTF-16 buffer; `GetClassNameW` writes at most `buf.len()` units.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 || len > buf.len() {
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..len]);
    is_taskbar_class(&class_name)
}

fn window_dimensions(hwnd: HWND) -> Option<(i32, i32)> {
    let rect = zc_win::window_extended_bounds(hwnd)?;
    Some((rect.right - rect.left, rect.bottom - rect.top))
}

fn scope_location_hook(pid: u32, thread_id: u32) {
    // SAFETY: `GetCurrentProcessId` takes no pointers and has no preconditions.
    let own_pid = unsafe { GetCurrentProcessId() };
    LOC_HOOK.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else { return };
        if pid == 0 || pid == own_pid {
            *slot = None;
            return;
        }
        if slot.as_ref().is_some_and(|h| h.pid == pid && h.thread_id == thread_id) {
            return;
        }
        // Unhook previous target before installing the new scoped hook.
        *slot = None;
        // SAFETY: `on_win_event` has the `WINEVENTPROC` signature; out-of-context and scoped to
        // only the foreground window's `(pid, thread_id)` so mouse-cursor or background process
        // location events are never delivered.
        let hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(on_win_event),
                pid,
                thread_id,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !hook.is_invalid() {
            *slot = Some(ScopedLocationHook { pid, thread_id, hook });
        }
    });
}

fn report(hwnd: HWND, rehook_location: bool) {
    let mut pid = 0_u32;
    // SAFETY: `pid` is a valid out-parameter; an invalid window gives 0.
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return;
    }
    if rehook_location {
        scope_location_hook(pid, thread_id);
    }

    let taskbar = is_taskbar_window(hwnd);
    if !taskbar {
        let Some((width, height)) = window_dimensions(hwnd) else {
            return;
        };
        if is_tiny_window(width, height) {
            return;
        }
    }

    let fullscreen = if taskbar { false } else { covers_its_monitor(hwnd) };
    let raw_hwnd = hwnd.0 as isize;

    // Fast path: check dedup before calling `OpenProcess` / `QueryFullProcessImageNameW`.
    let needs_emit = DEDUP.with(|cell| {
        cell.try_borrow().ok().is_some_and(|dedup| dedup.would_emit(raw_hwnd, pid, fullscreen))
    });
    if !needs_emit {
        return;
    }

    let exe = DEDUP
        .with(|cell| cell.try_borrow().ok().and_then(|dedup| dedup.cached_exe(raw_hwnd, pid)))
        .or_else(|| {
            let resolved = zc_win::process::exe_path_for_pid(pid)?;
            DEDUP.with(|cell| {
                if let Ok(mut dedup) = cell.try_borrow_mut() {
                    dedup.cache_exe(raw_hwnd, pid, resolved.clone());
                }
            });
            Some(resolved)
        });
    let Some(exe) = exe else {
        return;
    };

    let changed = DEDUP.with(|cell| {
        cell.try_borrow_mut().is_ok_and(|mut dedup| dedup.accept(raw_hwnd, pid, fullscreen))
    });
    if !changed {
        return;
    }
    EMIT.with(|cell| {
        if let Ok(mut emit) = cell.try_borrow_mut()
            && let Some(emit) = emit.as_mut()
        {
            emit(OsEvent::Foreground { pid, hwnd: raw_hwnd, exe, fullscreen });
        }
    });
}

fn is_decorated_chrome(style: u32) -> bool {
    (style & WS_CAPTION.0) == WS_CAPTION.0 || (style & WS_THICKFRAME.0) != 0
}

fn rect_covers_monitor(window: RECT, monitor: RECT) -> bool {
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// Whether the window covers its whole monitor: fullscreen, or borderless on it.
///
/// Minimised windows (`IsIconic`) and maximised windows with standard decorated chrome
/// (`WS_CAPTION` or `WS_THICKFRAME`) return `false`. Visible bounds come from
/// [`zc_win::window_extended_bounds`] (`DWMWA_EXTENDED_FRAME_BOUNDS` with `GetWindowRect`
/// fallback), compared against the monitor's `rcMonitor` from
/// [MONITORINFO](https://learn.microsoft.com/windows/win32/api/winuser/ns-winuser-monitorinfo).
/// Returns `false` when either can't be read (the window closed already).
#[must_use]
pub fn covers_its_monitor(hwnd: HWND) -> bool {
    // SAFETY: plain FFI call; a bad handle gives FALSE.
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return false;
    }
    // SAFETY: plain FFI call; a bad handle gives FALSE.
    if unsafe { IsZoomed(hwnd) }.as_bool() {
        // SAFETY: `GetWindowLongPtrW` reads the style of `hwnd`; a bad handle gives 0.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        if is_decorated_chrome(style) {
            return false;
        }
    }
    let Some(window) = zc_win::window_extended_bounds(hwnd) else {
        return false;
    };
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
    rect_covers_monitor(window, info.rcMonitor)
}

/// `SetWinEventHook` callback for foreground switches and foreground-scoped location changes.
///
/// # Safety
/// Invoked by Win32 message dispatch on the `zc-input` thread. Panics are caught so unwinding
/// never crosses the FFI boundary.
unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // Filter out non-window objects (e.g. OBJID_CURSOR / child controls) before any Win32 calls.
    if id_object != OBJID_WINDOW.0
        || hwnd.0.is_null()
        || (event != EVENT_SYSTEM_FOREGROUND && event != EVENT_OBJECT_LOCATIONCHANGE)
    {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: plain FFI call returning the current foreground HWND.
        if unsafe { GetForegroundWindow() } == hwnd {
            report(hwnd, event == EVENT_SYSTEM_FOREGROUND);
        }
    }));
}

/// Installs the foreground hook on the current (message) thread
/// ([SetWinEventHook](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-setwineventhook)),
/// scopes a location-change hook to the active foreground window's thread, and reports the window
/// that has focus right now.
///
/// Out-of-context, so nothing is injected into other processes, and our own windows are skipped.
/// Drop the returned [`ForegroundGuard`] on the same thread to unhook and release the emitter.
///
/// # Errors
/// The foreground hook couldn't be installed.
pub fn install(emit: impl FnMut(OsEvent) + 'static) -> Result<ForegroundGuard, SourceError> {
    EMIT.with(|cell| *cell.borrow_mut() = Some(Box::new(emit)));
    DEDUP.with(|cell| cell.borrow_mut().reset());
    LOC_HOOK.with(|cell| *cell.borrow_mut() = None);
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
        EMIT.with(|cell| *cell.borrow_mut() = None);
        return Err(platform_error("SetWinEventHook", &windows::core::Error::from_thread()));
    }
    // SAFETY: plain FFI calls.
    let (current, own_pid) = unsafe { (GetForegroundWindow(), GetCurrentProcessId()) };
    // At start-up ZeroClip itself usually has focus; that isn't a game.
    if !current.0.is_null() && process_for_window(current).is_some_and(|(pid, _)| pid != own_pid) {
        report(current, true);
    }
    Ok(ForegroundGuard { fg_hook })
}

/// The process behind a window: its id and full executable path. `None` for
/// windows we can't inspect (elevated processes, or it closed already).
#[must_use]
pub fn process_for_window(hwnd: HWND) -> Option<(u32, String)> {
    let mut pid = 0_u32;
    // SAFETY: `pid` is a valid out-parameter; an invalid window gives 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let exe = zc_win::process::exe_path_for_pid(pid)?;
    Some((pid, exe))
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

    #[test]
    fn taskbar_classes_are_recognized() {
        assert!(is_taskbar_class("Shell_TrayWnd"));
        assert!(is_taskbar_class("shell_secondarytraywnd"));
        assert!(!is_taskbar_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn dedup_caches_exe_by_hwnd_and_pid() {
        let mut dedup = ForegroundDedup::default();
        assert_eq!(dedup.cached_exe(10, 42), None);
        dedup.cache_exe(10, 42, r"C:\Games\game.exe".into());
        assert_eq!(dedup.cached_exe(10, 42).as_deref(), Some(r"C:\Games\game.exe"));
        assert_eq!(dedup.cached_exe(11, 42), None);
        assert_eq!(dedup.cached_exe(10, 43), None);
        dedup.reset();
        assert_eq!(dedup.cached_exe(10, 42), None);
    }
}
