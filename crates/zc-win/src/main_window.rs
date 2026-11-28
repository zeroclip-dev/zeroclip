//! Hides and shows the app's main window, for the tray.
//!
//! The window is hidden with [`ShowWindowAsync`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-showwindowasync)
//! (`SW_HIDE`): it leaves the screen and the taskbar, and the process keeps running. Async show
//! avoids sending synchronous `WM_SHOWWINDOW` / `WM_WINDOWPOSCHANGED` into GPUI's `WndProc`
//! while `AppCell` is borrowed, and [`SetForegroundWindow`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow)
//! runs on a short-lived worker thread so it never re-enters `WndProc` on the UI call stack.
//! The window is found by title and owning process, because another program may have a window
//! with the same title (a folder named ZeroClip, for example).

use std::path::Path;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow,
    GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, SHOW_WINDOW_CMD,
    SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindowAsync, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;
use zc_core::ports::SourceError;

/// The title the app gives its main window.
pub const TITLE: &str = "ZeroClip";

struct Search {
    pid: u32,
    found: Option<HWND>,
}

struct OtherSearch<'a> {
    own_pid: u32,
    own_exe: &'a str,
    found: Option<(HWND, u32)>,
}

/// Chooses the `ShowWindowAsync` command when revealing a window (`SW_RESTORE` only if
/// minimized, so maximized windows stay maximized and tray-hidden windows unhide).
fn choose_show_cmd(iconic: bool) -> SHOW_WINDOW_CMD {
    if iconic { SW_RESTORE } else { SW_SHOW }
}

/// Whether a top-level window belongs to another running instance of this app rather than a
/// third-party folder or window with the same title.
fn matches_other_instance(
    pid: u32,
    own_pid: u32,
    title: &str,
    exe: Option<&str>,
    own_exe: &str,
) -> bool {
    pid != 0
        && pid != own_pid
        && title == TITLE
        && exe.is_some_and(|e| e.eq_ignore_ascii_case(own_exe))
}

/// Shows (`shown`) or hides this process's main window.
///
/// # Errors
/// No window titled [`TITLE`] belongs to this process (it was never created or was closed).
pub fn set_shown(shown: bool) -> Result<(), SourceError> {
    let hwnd = find_own_window().ok_or_else(|| SourceError::Platform {
        context: "FindMainWindow".to_owned(),
        code: 0,
        message: "the main window is not open".to_owned(),
    })?;
    let cmd = if shown {
        // SAFETY: `hwnd` came from `EnumWindows` in this process, so it names a live window,
        // and `IsIconic` only reads window style state without sending messages.
        choose_show_cmd(unsafe { IsIconic(hwnd) }.as_bool())
    } else {
        SW_HIDE
    };
    // SAFETY: `hwnd` is a live top-level window owned by this process.
    let _ = unsafe { ShowWindowAsync(hwnd, cmd) };
    if shown {
        // `SetForegroundWindow` sends synchronous activation messages on the calling thread;
        // hopping to a worker thread keeps it off GPUI's `AppCell` borrow stack.
        let raw = hwnd.0 as usize;
        let _ = std::thread::Builder::new().name("zc-foreground".into()).spawn(move || {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            // SAFETY: `hwnd` belongs to this process and `SetForegroundWindow` safely ignores
            // stale handles if the window closed in the meantime.
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
        });
    }
    Ok(())
}

/// Reveals (including from the tray or minimized state) and focuses an already-running
/// ZeroClip instance's main window. Returns `false` if no other instance's window could be
/// found after a brief wait for window creation.
#[must_use]
pub fn focus_existing() -> bool {
    // SAFETY: `GetCurrentProcessId` has no preconditions and only reads the process id.
    let own_pid = unsafe { GetCurrentProcessId() };
    let own_exe = current_exe_name();
    let mut target = None;
    for attempt in 0..10 {
        target = find_other_window(own_pid, &own_exe);
        if target.is_some() || attempt == 9 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let Some((hwnd, pid)) = target else {
        return false;
    };
    // SAFETY: `pid` is the owning process of `hwnd`, and allowing it foreground activation lets
    // the primary instance raise itself cleanly if it responds to activation.
    unsafe {
        let _ = AllowSetForegroundWindow(pid);
    }
    // SAFETY: `hwnd` came from `EnumWindows`; `IsIconic` only reads window style flags.
    let cmd = choose_show_cmd(unsafe { IsIconic(hwnd) }.as_bool());
    // SAFETY: `hwnd` is a live top-level window of the other instance, so async show un-hides
    // tray windows or restores minimized ones without blocking if that process is busy.
    unsafe {
        let _ = ShowWindowAsync(hwnd, cmd);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

fn current_exe_name() -> String {
    std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map_or_else(|| "zeroclip.exe".to_owned(), str::to_owned)
}

fn find_other_window(own_pid: u32, own_exe: &str) -> Option<(HWND, u32)> {
    let mut search = OtherSearch { own_pid, own_exe, found: None };
    // SAFETY: `search` lives on this stack frame until `EnumWindows` returns, and the callback
    // runs only inside that call, so `LPARAM` points to valid, unaliased memory. Stopping early
    // by returning `FALSE` makes `EnumWindows` return an error, which is expected here.
    let _ = unsafe {
        EnumWindows(Some(match_other_window), LPARAM(std::ptr::addr_of_mut!(search) as isize))
    };
    search.found
}

/// `EnumWindows` callback: finds an unowned, non-tool top-level window belonging to another
/// instance of the same executable titled [`TITLE`].
///
/// # Safety
/// Only called by `EnumWindows` with the `OtherSearch` pointer passed by `find_other_window`.
unsafe extern "system" fn match_other_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut OtherSearch` from `find_other_window`, valid and unaliased
    // for the duration of `EnumWindows`.
    let search = unsafe { &mut *(lparam.0 as *mut OtherSearch<'_>) };
    if !is_top_level_candidate(hwnd) {
        return BOOL(1);
    }
    let mut pid = 0_u32;
    // SAFETY: `hwnd` is a window handle from `EnumWindows` and `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == search.own_pid {
        return BOOL(1);
    }
    let title = window_title(hwnd);
    if title != TITLE {
        return BOOL(1);
    }
    let exe = crate::process::exe_name_for_pid(pid);
    if !matches_other_instance(pid, search.own_pid, &title, exe.as_deref(), search.own_exe) {
        return BOOL(1);
    }
    search.found = Some((hwnd, pid));
    BOOL(0)
}

fn is_top_level_candidate(hwnd: HWND) -> bool {
    // SAFETY: `GetWindow` / `GetWindowLongPtrW` safely inspect window relationship and style flags
    // on the `hwnd` provided by `EnumWindows`.
    unsafe {
        let has_owner = GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.0.is_null());
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        !has_owner && (style & WS_EX_TOOLWINDOW.0) == 0
    }
}

fn find_own_window() -> Option<HWND> {
    // SAFETY: `GetCurrentProcessId` has no preconditions and only reads the process id.
    let pid = unsafe { GetCurrentProcessId() };
    let mut search = Search { pid, found: None };
    // SAFETY: `search` lives on this stack frame until `EnumWindows` returns, and the callback
    // runs only inside that call, so the pointer in `LPARAM` is valid and not aliased while the
    // callback uses it. A callback that returns FALSE stops the walk early, which makes
    // `EnumWindows` report an error; that is expected, so the result is ignored.
    let _ = unsafe {
        EnumWindows(Some(match_own_window), LPARAM(std::ptr::addr_of_mut!(search) as isize))
    };
    search.found
}

/// `EnumWindows` callback: records the first top-level window of this process titled [`TITLE`]
/// and stops the walk.
///
/// # Safety
/// Only called by `EnumWindows` with the `Search` pointer passed by `find_own_window`.
unsafe extern "system" fn match_own_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut Search` from `find_own_window`, valid for this call (see
    // there), and nothing else touches it while the callback runs.
    let search = unsafe { &mut *(lparam.0 as *mut Search) };
    let mut pid = 0_u32;
    // SAFETY: `hwnd` is a window handle the system passed in; `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != search.pid || window_title(hwnd) != TITLE {
        return BOOL(1);
    }
    search.found = Some(hwnd);
    BOOL(0)
}

/// The window's title, or an empty string when it has none or the call fails.
fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0_u16; 256];
    // SAFETY: `buffer` is a writable array of `buffer.len()` UTF-16 units, and the call writes at
    // most that many (including the terminator).
    let length = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    usize::try_from(length).map_or_else(
        |_| String::new(),
        |n| String::from_utf16_lossy(&buffer[..n.min(buffer.len())]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_show_cmd_restores_only_when_minimized() {
        assert_eq!(choose_show_cmd(true), SW_RESTORE);
        assert_eq!(choose_show_cmd(false), SW_SHOW);
    }

    #[test]
    fn matches_other_instance_checks_pid_title_and_exe() {
        assert!(matches_other_instance(200, 100, TITLE, Some("ZeroClip.exe"), "zeroclip.exe"));
        assert!(!matches_other_instance(0, 100, TITLE, Some("zeroclip.exe"), "zeroclip.exe"));
        assert!(!matches_other_instance(100, 100, TITLE, Some("zeroclip.exe"), "zeroclip.exe"));
        assert!(!matches_other_instance(
            200,
            100,
            "ZeroClip Folder",
            Some("zeroclip.exe"),
            "zeroclip.exe"
        ));
        assert!(!matches_other_instance(200, 100, TITLE, Some("explorer.exe"), "zeroclip.exe"));
        assert!(!matches_other_instance(200, 100, TITLE, None, "zeroclip.exe"));
    }
}
