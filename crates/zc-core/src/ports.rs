//! The ports: traits the platform adapters implement, and the engine drives.
//!
//! ```text
//!             zc-engine  ──drives──►  VideoSource / AudioSource / InputSource
//!                 ▲                               ▲
//!                 │ packets (PacketSink)          │ implemented by
//!                 └───────────────────────────── zc-video, zc-audio, zc-input (Windows)
//!                                                 SyntheticVideoSource (tests, any OS)
//! ```
//!
//! Adapters depend only on `zc-core`, never on the engine, and the engine never
//! depends on Windows. The app (the composition root) plugs real adapters in;
//! tests plug in synthetic ones. This is what keeps the whole recording engine
//! testable without a GPU.

use std::path::Path;
use std::sync::Arc;

use crate::hotkey::Key;
use crate::media::{Codec, TrackId, TrackInfo};
use crate::sink::SharedSink;
use crate::time::Hns;
use crate::watchdog::HealthEvent;

/// A callback adapters use to report events without depending on the engine's
/// channel types. Must be cheap and non-blocking.
pub type Emit<T> = Arc<dyn Fn(T) + Send + Sync>;

/// Reads the text in one part of the newest captured frame. The part is `[x, y, width, height]`
/// as fractions of the frame (0.0 to 1.0). `None` when there is no frame or no text reader.
/// Blocks for up to a second, so call it from a worker thread, never the engine thread.
pub type RegionReader = Arc<dyn Fn([f32; 4]) -> Option<String> + Send + Sync>;

/// What to capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureTarget {
    /// The primary monitor.
    #[default]
    PrimaryMonitor,
    /// A monitor by index, in the OS's enumeration order.
    Monitor(u32),
    /// A window, by its `HWND` value.
    Window(isize),
}

/// Parameters for starting the GPU video pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoStart {
    /// What to capture.
    pub target: CaptureTarget,
    /// Codec to try first; the adapter walks down the ladder if it can't.
    pub codec: Codec,
    /// Target frame rate.
    pub fps: u32,
    /// VBR floor, bits per second.
    pub min_bitrate_bps: u32,
    /// VBR ceiling, bits per second. Also what the DVR buffer is sized against.
    pub max_bitrate_bps: u32,
    /// Fixed IDR interval.
    pub keyframe_interval: Hns,
    /// Draw the mouse cursor into the capture (WGC `IsCursorCaptureEnabled`).
    pub capture_cursor: bool,
    /// Encode height; the size is picked from the capture size when capture starts.
    pub resolution: crate::settings::OutputResolution,
}

/// Parameters for starting an audio source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioStart {
    /// Sample rate, Hz.
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u16,
    /// AAC bitrate, bits per second.
    pub bitrate_bps: u32,
}

/// Why a source couldn't start or keep running.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// The OS or hardware can't do this (e.g. no hardware encoder, Windows too old).
    #[error("not supported on this system: {0}")]
    Unsupported(String),
    /// Protected content (HDCP/DRM) is blocking capture; retry with backoff.
    #[error("protected content is blocking capture")]
    Protected,
    /// A platform API call failed.
    #[error("{context} failed with {code:#010x}: {message}")]
    Platform {
        /// What was being attempted.
        context: String,
        /// The raw error code (an `HRESULT` on Windows).
        code: i32,
        /// The system's description of the error.
        message: String,
    },
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

/// The GPU video pipeline: capture → hardware encode → packets.
pub trait VideoSource: Send {
    /// Starts capturing and encoding. Packets go to `sink`, health signals to
    /// `health`. Returns the codec actually in use after the capability ladder.
    ///
    /// # Errors
    /// See [`SourceError`].
    fn start(
        &mut self,
        config: &VideoStart,
        sink: SharedSink,
        health: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError>;

    /// The video track's format: codec, encoded size and fps, and `codec_private` when
    /// it is known up front. Available once `start` has succeeded, `None` while stopped.
    /// The engine reads it to declare the video track of a recording.
    fn format(&self) -> Option<TrackInfo>;

    /// Stops and releases GPU resources. Idempotent.
    fn stop(&mut self);

    /// Asks the encoder for an IDR frame as soon as possible.
    fn request_keyframe(&mut self);

    /// Writes the current frame to `path` as PNG.
    ///
    /// # Errors
    /// See [`SourceError`].
    fn screenshot(&mut self, path: &Path) -> Result<(), SourceError>;

    /// A reader for text on screen (OCR), valid across restarts of the source. Default: none.
    fn region_reader(&self) -> Option<RegionReader> {
        None
    }
}

/// An audio track: capture → AAC → packets.
pub trait AudioSource: Send {
    /// Which track this source produces.
    fn track(&self) -> TrackId;

    /// Prepares the source before audio sources start (used by the Master mix to
    /// reanchor its bus before any source writes). Default: no-op.
    fn prepare(&mut self) {}

    /// Starts capturing and encoding into `sink`.
    ///
    /// # Errors
    /// See [`SourceError`].
    fn start(
        &mut self,
        config: &AudioStart,
        sink: SharedSink,
        health: Emit<HealthEvent>,
    ) -> Result<(), SourceError>;

    /// Stops capture. Idempotent.
    fn stop(&mut self);

    /// Opens or closes the push-to-talk gate. A closed gate writes silence, so
    /// the track keeps its length and PTS alignment holds. Default: always open.
    fn set_gate(&mut self, open: bool) {
        let _ = open;
    }

    /// Whether this source made any sound in the last `window`. A clip leaves out the per-app
    /// tracks that did not, so a closed or silent app has no track. Default: always.
    fn audible_within(&self, window: Hns) -> bool {
        let _ = window;
        true
    }

    /// Follows a new game: loopback capture of that process tree (include mode).
    /// `None` means no game has focus. Default: ignored.
    fn set_target_process(&mut self, pid: Option<u32>) {
        let _ = pid;
    }
}

/// Events from the OS input thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsEvent {
    /// A key or mouse button changed state.
    Key {
        /// Which key.
        key: Key,
        /// `true` for down.
        down: bool,
    },
    /// Another window got focus.
    Foreground {
        /// Owning process id.
        pid: u32,
        /// The window, as its `HWND` value (for window capture).
        hwnd: isize,
        /// Full path of its executable.
        exe: String,
        /// The window covers its monitor, or is borderless on it (a fullscreen app can
        /// prompt the user even without a profile).
        fullscreen: bool,
    },
    /// A process passed to [`InputSource::watch_process`] ended. `exit_code` is
    /// `GetExitCodeProcess`'s value: 0 is a clean quit; Task Manager and `taskkill` give 1;
    /// a crash gives an NTSTATUS such as `0xC0000005`.
    ProcessExited {
        /// The process that ended.
        pid: u32,
        /// Its exit code.
        exit_code: u32,
    },
}

/// The OS input thread: Raw Input hotkeys plus foreground tracking.
pub trait InputSource: Send {
    /// Starts the input thread, reporting through `events`.
    ///
    /// # Errors
    /// See [`SourceError`].
    fn start(&mut self, events: Emit<OsEvent>) -> Result<(), SourceError>;

    /// Stops the input thread. Idempotent.
    fn stop(&mut self);

    /// Reports [`OsEvent::ProcessExited`] when `pid` ends (crash rescue).
    /// Default: ignored.
    ///
    /// # Errors
    /// See [`SourceError`].
    fn watch_process(&mut self, pid: u32) -> Result<(), SourceError> {
        let _ = pid;
        Ok(())
    }
}

/// The drive-type probe the app injects: whether the drive holding a path has a seek penalty,
/// which means a spinning disk. `Ok(None)` means the drive doesn't say. The engine can't call
/// Windows itself, so the app passes `zc_win::drive::seek_penalty`.
pub type SeekPenalty = fn(&Path) -> Result<Option<bool>, SourceError>;

/// Pins a region of memory in RAM, so Windows can't page it out. The returned guard
/// keeps the region pinned, and dropping it unpins the region. The engine calls this on the DVR
/// rings, so the guard must be dropped before the memory is freed.
pub type LockMemory = fn(&[u8]) -> Result<Box<dyn Send>, SourceError>;

/// Reports this machine's physical RAM in MiB (`zc-win`). `None` means the OS didn't say.
/// The engine caps the DVR's RAM ceiling at a share of it.
pub type TotalMemory = fn() -> Option<u64>;
