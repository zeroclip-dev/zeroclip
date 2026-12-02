//! # zc-win — shared Windows plumbing
//!
//! Small, boring, correct helpers the Windows adapter crates share:
//!
//! - [`com`]: per-thread COM/WinRT apartment guard.
//! - [`mf`]: Media Foundation startup/shutdown guard.
//! - [`clock`]: the QPC clock, in [`Hns`](zc_core::Hns).
//! - [`error`]: turning `windows::core::Error` into [`SourceError`](zc_core::ports::SourceError).
//! - [`message_thread`]: a thread with a message-only window and a message loop,
//!   which Raw Input and `SetWinEventHook` both need.
//! - [`drive`]: "is this path on a spinning disk?".
//! - [`memory`]: page-locking the DVR buffer, so Windows can't page it out.
//! - [`process`]: open windows and process trees, for per-app audio.
//! - [`single_instance`]: a named mutex, so two copies can't share the DVR file.
//! - [`overlay`]: click-through, capture-excluded toast windows.
//!
//! Every `unsafe` block must carry a `// SAFETY:` comment.

pub mod autostart;
pub mod chime;
pub mod clock;
pub mod com;
pub mod drag;
pub mod drive;
pub mod error;
pub mod icon;
pub mod main_window;
pub mod memory;
pub mod message_thread;
pub mod mf;
pub mod notify;
pub mod overlay;
pub mod process;
pub mod shell;
pub mod single_instance;
pub mod toast;

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

pub use process::window_extended_bounds;

/// Returns the Windows system directory (typically `C:\Windows\System32`) via
/// [`GetSystemDirectoryW`](https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/nf-sysinfoapi-getsystemdirectoryw),
/// falling back to `%SystemRoot%\System32` and then `C:\Windows\System32`.
#[must_use]
pub fn system_directory() -> PathBuf {
    let mut buf = [0_u16; 260];
    // SAFETY: `buf` is a writable UTF-16 buffer; `GetSystemDirectoryW` writes at most `buf.len()`
    // units including the NUL terminator and returns the character count.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len > 0 && len < buf.len() {
        return PathBuf::from(OsString::from_wide(&buf[..len]));
    }
    if len >= buf.len() {
        let mut big = vec![0_u16; len + 1];
        // SAFETY: `big` has room for `len` characters plus NUL.
        let len2 = unsafe { GetSystemDirectoryW(Some(&mut big)) } as usize;
        if len2 > 0 && len2 < big.len() {
            return PathBuf::from(OsString::from_wide(&big[..len2]));
        }
    }
    if let Some(root) = std::env::var_os("SystemRoot") {
        return PathBuf::from(root).join("System32");
    }
    PathBuf::from(r"C:\Windows\System32")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_directory_points_to_existing_system32() {
        let dir = system_directory();
        assert!(dir.is_dir(), "{dir:?} should exist");
    }
}
