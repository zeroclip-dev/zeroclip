//! The QueryPerformanceCounter clock, in [`Hns`].
//!
//! WGC's `SystemRelativeTime` and WASAPI's `u64QPCPosition` are both QPC-based
//! and already in 100 ns units; this clock reads "now" on the same timeline, e.g.
//! to timestamp a placeholder frame during an HDCP pause. QPC is monotonic and
//! high-resolution, and it's the timeline the capture APIs already report on
//! ([`QueryPerformanceCounter`](https://learn.microsoft.com/en-us/windows/win32/api/profileapi/nf-profileapi-queryperformancecounter)).

use std::sync::OnceLock;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentThread, INFINITE,
    SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};
use zc_core::Hns;

/// Current QPC time, in 100 ns ticks.
#[must_use]
pub fn now() -> Hns {
    let mut ticks = 0_i64;
    // SAFETY: `ticks` is a valid, writable i64 for the duration of the call.
    // QPC cannot fail on Windows XP and later; if it somehow does, 0 is harmless.
    if unsafe { QueryPerformanceCounter(&raw mut ticks) }.is_err() {
        return Hns::ZERO;
    }
    ticks_to_hns(ticks, frequency())
}

/// QPC ticks per second. Fixed at boot, so read once, from
/// [`QueryPerformanceFrequency`](https://learn.microsoft.com/en-us/windows/win32/api/profileapi/nf-profileapi-queryperformancefrequency).
#[must_use]
pub fn frequency() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut freq = 0_i64;
        // SAFETY: `freq` is a valid, writable i64 for the duration of the call.
        // Cannot fail on Windows XP and later; fall back to the common 10 MHz.
        match unsafe { QueryPerformanceFrequency(&raw mut freq) } {
            Ok(()) if freq > 0 => freq,
            _ => Hns::PER_SECOND,
        }
    })
}

/// Converts QPC ticks at `frequency` Hz into 100 ns ticks, without overflow.
#[must_use]
pub fn ticks_to_hns(ticks: i64, frequency: i64) -> Hns {
    let hns = i128::from(ticks) * i128::from(Hns::PER_SECOND) / i128::from(frequency.max(1));
    Hns(i64::try_from(hns).unwrap_or(i64::MAX))
}

/// High-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) so short sleeps
/// (~1 ms) don't round up to Windows' default 15.6 ms system tick.
pub struct HighResTimer {
    handle: HANDLE,
}

// SAFETY: A Win32 waitable timer handle is thread-safe to own and wait on from the thread that
// owns it, and `CloseHandle` can be called from any thread on drop.
unsafe impl Send for HighResTimer {}

impl HighResTimer {
    /// Creates a high-resolution waitable timer, or `None` if the OS version doesn't support it.
    #[must_use]
    pub fn new() -> Option<Self> {
        // SAFETY: null security attributes and name; `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` is
        // supported on Windows 10 1803+.
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()?;
        Some(Self { handle })
    }

    /// Sleeps for `duration` using the high-resolution timer, falling back to `thread::sleep` if
    /// `SetWaitableTimer` fails.
    pub fn sleep(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let ticks = i64::try_from((duration.as_nanos() / 100).max(1)).unwrap_or(i64::MAX);
        // Negative `due_time` is relative in 100 ns units.
        let due_time = -ticks;
        // SAFETY: `self.handle` is a live waitable timer handle owned by `self`.
        let ok = unsafe { SetWaitableTimer(self.handle, &due_time, 0, None, None, false) }.is_ok();
        if ok {
            // SAFETY: `self.handle` is a valid waitable timer handle armed above.
            let _ = unsafe { WaitForSingleObject(self.handle, INFINITE) };
        } else {
            std::thread::sleep(duration);
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is owned exclusively by `self` and closed once on drop.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// Raises the current thread's scheduling priority slightly (`THREAD_PRIORITY_ABOVE_NORMAL`)
/// so the video encoder loop isn't starved by game threads. Best-effort.
pub fn boost_current_thread_priority() {
    // SAFETY: `GetCurrentThread()` returns a valid pseudo-handle for the calling thread.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_common_frequencies() {
        assert_eq!(ticks_to_hns(10_000_000, 10_000_000), Hns::from_secs(1));
        assert_eq!(ticks_to_hns(3_000_000, 3_000_000), Hns::from_secs(1));
        // A day of uptime at 24 MHz doesn't overflow the intermediate product.
        let day = 24_000_000_i64 * 86_400;
        assert_eq!(ticks_to_hns(day, 24_000_000), Hns::from_secs(86_400));
    }

    #[test]
    fn clock_moves_forward() {
        let a = now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(now() > a);
    }
}
