//! Driving `ffmpeg.exe`.
//!
//! Every job is a stream copy (`-c copy`): no decoding, no encoding, so a
//! 5-minute clip trims in well under a second. Output is written to a new file;
//! the source is never overwritten, and is only removed once the export has been
//! verified to play.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zc_core::Hns;
use zc_core::media::Codec;

use crate::concat::StreamInfo;

/// The ffmpeg executable name on this platform.
const EXE: &str = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
/// The ffprobe executable name on this platform. It sits beside ffmpeg.
const PROBE_EXE: &str = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

/// A located `ffmpeg.exe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ffmpeg {
    /// Path to the executable.
    pub exe: PathBuf,
}

/// Why an ffmpeg job failed.
#[derive(Debug, thiserror::Error)]
pub enum FfmpegError {
    /// No `ffmpeg.exe` on `PATH` or in the configured location.
    #[error("ffmpeg was not found; install it or set its location in Settings")]
    NotFound,
    /// Couldn't start the process.
    #[error("couldn't run ffmpeg: {0}")]
    Io(#[from] std::io::Error),
    /// ffmpeg exited with an error; `stderr` is its last lines.
    #[error("ffmpeg failed: {stderr}")]
    Failed {
        /// The tail of ffmpeg's stderr.
        stderr: String,
    },
    /// Export was cancelled by the user.
    #[error("export cancelled")]
    Cancelled,
}

/// Shared cancellation handle for long-running ffmpeg export jobs.
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    active_pid: Arc<AtomicU32>,
}

impl CancelToken {
    /// Creates a fresh cancellation token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the job as cancelled and terminates any active ffmpeg child process tree.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let pid = self.active_pid.swap(0, Ordering::AcqRel);
        if pid != 0 {
            kill_pid_tree(pid);
        }
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl Ffmpeg {
    /// Finds `ffmpeg.exe`: the configured path if given, else on `PATH`.
    ///
    /// # Errors
    /// [`FfmpegError::NotFound`].
    pub fn locate(configured: Option<&Path>) -> Result<Self, FfmpegError> {
        let exe = match configured {
            // A configured path that's missing is an error, not a silent fallback.
            Some(path) if path.is_file() => path.to_path_buf(),
            Some(_) => return Err(FfmpegError::NotFound),
            None => {
                beside_current_exe(EXE).or_else(|| search_path(EXE)).ok_or(FfmpegError::NotFound)?
            }
        };
        Ok(Self { exe: shim_target(&exe).unwrap_or(exe) })
    }

    /// Stream-copies `[start, end)` of `input` into `output`. `start` must already be
    /// snapped to a keyframe (`crate::snap::snap_in_point`).
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn trim(
        &self,
        input: &Path,
        start: Hns,
        end: Hns,
        output: &Path,
    ) -> Result<(), FfmpegError> {
        run(&self.exe, &trim_args(input, start, end, output)?).map(drop)
    }

    /// Stream-copies `[start, end)` of `input` into `output` with progress and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn trim_with_progress(
        &self,
        input: &Path,
        start: Hns,
        end: Hns,
        output: &Path,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(trim_args(input, start, end, output)?);
        run_with_progress(&self.exe, &args, end - start, cancel, on_progress)
    }

    /// Like [`trim`](Self::trim) but frame-exact: `start` may be anywhere, so the video is
    /// re-encoded (visually lossless) as `codec`; audio and other streams are copied.
    ///
    /// # Errors
    /// See [`FfmpegError`]; AV1 isn't supported here.
    pub fn trim_exact(
        &self,
        input: &Path,
        start: Hns,
        end: Hns,
        output: &Path,
        codec: Codec,
    ) -> Result<(), FfmpegError> {
        run(&self.exe, &trim_exact_args(input, start, end, output, codec)?).map(drop)
    }

    /// Like [`trim_exact`](Self::trim_exact) with progress reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    #[expect(clippy::too_many_arguments, reason = "adds cancel + progress callback to trim_exact")]
    pub fn trim_exact_with_progress(
        &self,
        input: &Path,
        start: Hns,
        end: Hns,
        output: &Path,
        codec: Codec,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(trim_exact_args(input, start, end, output, codec)?);
        run_with_progress(&self.exe, &args, end - start, cancel, on_progress)
    }

    /// Makes a black, silent gap at `output` (see [`gap_args`]).
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn make_gap(&self, spec: &GapSpec, output: &Path) -> Result<(), FfmpegError> {
        run(&self.exe, &gap_args(spec, output)?).map(drop)
    }

    /// Makes a black, silent gap at `output` with progress reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn make_gap_with_progress(
        &self,
        spec: &GapSpec,
        output: &Path,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(gap_args(spec, output)?);
        run_with_progress(&self.exe, &args, spec.duration, cancel, on_progress)
    }

    /// Joins clips with the concat demuxer (check `crate::concat::check_compatible` first).
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn concat(&self, inputs: &[PathBuf], output: &Path) -> Result<(), FfmpegError> {
        self.concat_with_progress(inputs, output, Hns::ZERO, &CancelToken::new(), &|_| {})
    }

    /// Joins clips with the concat demuxer with progress reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn concat_with_progress(
        &self,
        inputs: &[PathBuf],
        output: &Path,
        expected_duration: Hns,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        // The list lives in the temp dir under a pid+time name, so runs never collide.
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let list = std::env::temp_dir()
            .join(format!("zeroclip-concat-{}-{nanos}.txt", std::process::id()));
        // The list sits in the temp dir, so a relative input would resolve against the wrong place.
        let body: String = inputs
            .iter()
            .map(|p| concat_line(&std::path::absolute(p).unwrap_or_else(|_| p.clone())) + "\n")
            .collect();
        std::fs::write(&list, body)?;
        let args = with_progress_args(concat_args(&list, output));
        let result = run_with_progress(&self.exe, &args, expected_duration, cancel, on_progress);
        // The list is scratch; failing to delete it must not fail the export.
        let _ = std::fs::remove_file(&list);
        result
    }

    /// Remuxes a fragmented recording into a plain MP4 with the index up front, for sharing.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn remux_for_export(&self, input: &Path, output: &Path) -> Result<(), FfmpegError> {
        run(&self.exe, &remux_args(input, output)).map(drop)
    }

    /// Remuxes into a plain MP4 with progress reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn remux_for_export_with_progress(
        &self,
        input: &Path,
        output: &Path,
        expected_duration: Hns,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(remux_args(input, output));
        run_with_progress(&self.exe, &args, expected_duration, cancel, on_progress)
    }

    /// Rewrites `input` as a plain MP4 at `output`, keeping every track ([`faststart_args`]).
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn faststart(&self, input: &Path, output: &Path) -> Result<(), FfmpegError> {
        run(&self.exe, &faststart_args(input, output)).map(drop)
    }

    /// Reads the first video stream, the audio track count, the duration and the keyframe
    /// times of `path` (ffprobe, demux only).
    ///
    /// # Errors
    /// See [`FfmpegError`]. A video codec other than H.264, HEVC or AV1 is `Failed`.
    pub fn probe(&self, path: &Path) -> Result<ProbeInfo, FfmpegError> {
        let ffprobe = self.exe.with_file_name(PROBE_EXE);
        let streams = run_for(&ffprobe, &stream_args(path), Some(PROBE_LIMIT), None)?;
        let (stream, duration, start) = parse_streams(&String::from_utf8_lossy(&streams))
            .map_err(|stderr| FfmpegError::Failed { stderr })?;
        let packets = run_for(&ffprobe, &keyframe_args(path), Some(PROBE_LIMIT), None)?;
        let keyframes = parse_keyframes(&String::from_utf8_lossy(&packets), start);
        let audio_names = parse_audio_names(&String::from_utf8_lossy(&streams));
        // A second, small query: the format section of the first one would blur which `duration`
        // belongs to which stream. An unreadable span just means that track gets the whole clip.
        let spans = run_for(&ffprobe, &audio_span_args(path), Some(PROBE_LIMIT), None)
            .map(|out| parse_audio_spans(&String::from_utf8_lossy(&out)))
            .unwrap_or_default();
        let audio_spans = (0..usize::from(stream.audio_tracks))
            .map(|i| spans.get(i).copied().flatten().unwrap_or((Hns::ZERO, duration)))
            .collect();
        Ok(ProbeInfo { stream, duration, keyframes, audio_names, audio_spans })
    }

    /// Writes the frame of `input` at `at` to `output` as a small JPEG, for the clip list.
    ///
    /// # Errors
    /// See [`FfmpegError`]. A time past the end of the clip writes nothing and is not an error,
    /// so callers check that `output` exists.
    pub fn thumbnail(
        &self,
        input: &Path,
        at: Hns,
        width: u32,
        output: &Path,
    ) -> Result<(), FfmpegError> {
        run(&self.exe, &thumbnail_args(input, at, width, output)).map(drop)
    }

    /// Edits audio tracks and stream-copies the video; see [`audio_edit_args`].
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn edit_audio(
        &self,
        input: &Path,
        output: &Path,
        tracks: &[AudioTrack],
    ) -> Result<(), FfmpegError> {
        run(&self.exe, &audio_edit_args(input, output, tracks)?).map(drop)
    }

    /// Edits audio tracks with progress reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn edit_audio_with_progress(
        &self,
        input: &Path,
        output: &Path,
        tracks: &[AudioTrack],
        expected_duration: Hns,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(audio_edit_args(input, output, tracks)?);
        run_with_progress(&self.exe, &args, expected_duration, cancel, on_progress)
    }

    /// Like [`edit_audio`](Self::edit_audio), but rebuilds track 0 (Master) by mixing the
    /// edited per-source tracks `1..`; see [`audio_edit_args_rebuilding_master`].
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn edit_audio_rebuilding_master(
        &self,
        input: &Path,
        output: &Path,
        tracks: &[AudioTrack],
        master_bitrate_bps: u32,
    ) -> Result<(), FfmpegError> {
        run(
            &self.exe,
            &audio_edit_args_rebuilding_master(input, output, tracks, master_bitrate_bps)?,
        )
        .map(drop)
    }

    /// Like [`edit_audio_rebuilding_master`](Self::edit_audio_rebuilding_master) with progress
    /// reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    #[expect(
        clippy::too_many_arguments,
        reason = "adds cancel + progress callback to edit_audio_rebuilding_master"
    )]
    pub fn edit_audio_rebuilding_master_with_progress(
        &self,
        input: &Path,
        output: &Path,
        tracks: &[AudioTrack],
        master_bitrate_bps: u32,
        expected_duration: Hns,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(audio_edit_args_rebuilding_master(
            input,
            output,
            tracks,
            master_bitrate_bps,
        )?);
        run_with_progress(&self.exe, &args, expected_duration, cancel, on_progress)
    }

    /// Runs raw ffmpeg arguments with progress reporting and cancellation.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn run_args_with_progress(
        &self,
        args: Vec<OsString>,
        expected_duration: Hns,
        cancel: &CancelToken,
        on_progress: &dyn Fn(f32),
    ) -> Result<(), FfmpegError> {
        let args = with_progress_args(args);
        run_with_progress(&self.exe, &args, expected_duration, cancel, on_progress)
    }

    /// Decodes the first audio track to mono f32 samples at `sample_rate`, for the waveform.
    /// A clip without audio is an `Err`; callers treat that as "no waveform".
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn audio_samples(&self, path: &Path, sample_rate: u32) -> Result<Vec<f32>, FfmpegError> {
        self.track_samples(path, 0, sample_rate, &|| false)
    }

    /// Like [`Self::audio_samples`] for audio track `track` (0-based), for a per-track waveform.
    ///
    /// # Errors
    /// See [`FfmpegError`].
    pub fn track_samples(
        &self,
        path: &Path,
        track: usize,
        sample_rate: u32,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<f32>, FfmpegError> {
        let mut args = common_args();
        args.push("-i".into());
        args.push(os(path));
        args.push("-map".into());
        args.push(format!("0:a:{track}").into());
        args.extend(["-ac", "1", "-ar"].map(OsString::from));
        args.push(sample_rate.to_string().into());
        args.extend(["-f", "f32le", "-"].map(OsString::from));
        let bytes = run_for(&self.exe, &args, None, Some(stop))?;
        Ok(f32_samples(&bytes))
    }
}

/// What [`Ffmpeg::probe`] learned about a clip.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeInfo {
    /// The first video stream, plus the audio track count.
    pub stream: StreamInfo,
    /// Container duration.
    pub duration: Hns,
    /// Keyframe times, relative to the first frame (sorted).
    pub keyframes: Vec<Hns>,
    /// The name of each audio track (the recorder writes Master, Game, Mic, then app labels).
    /// Empty when the file has none, or only the muxer's default.
    pub audio_names: Vec<String>,
    /// Where each audio track starts in the file and how long it runs. The tracks start a few
    /// milliseconds late and can end well before the video, so a waveform is placed by these, not
    /// by the container's length.
    pub audio_spans: Vec<(Hns, Hns)>,
}

/// The first existing `name` beside the running executable (a bundled ffmpeg).
fn beside_current_exe(name: &str) -> Option<PathBuf> {
    let candidate = std::env::current_exe().ok()?.parent()?.join(name);
    candidate.is_file().then_some(candidate)
}

/// The first existing `name` on `PATH`.
fn search_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|p| p.is_file())
}

/// Runs `exe` with `args` and returns its stdout. Non-zero exit is `Failed` with the last
/// lines of stderr.
fn run(exe: &Path, args: &[OsString]) -> Result<Vec<u8>, FfmpegError> {
    run_for(exe, args, None, None)
}

/// How long a probe may take before it is killed: a hung or stuck file must not hold a reader
/// thread (and the clip's tab) forever.
const PROBE_LIMIT: Duration = Duration::from_secs(60);

/// [`run`], killing the process and failing when it is still going after `limit`, or as soon as
/// `stop` returns true ([`FfmpegError::Cancelled`]).
fn run_for(
    exe: &Path,
    args: &[OsString],
    limit: Option<Duration>,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<Vec<u8>, FfmpegError> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW (winbase.h): release builds are GUI-subsystem, so without this every
        // job would flash a console window.
        // https://learn.microsoft.com/windows/win32/procthread/process-creation-flags
        cmd.creation_flags(0x0800_0000);
    }
    if limit.is_none() && stop.is_none() {
        let out = cmd.output()?;
        return finish(out.status.success(), out.stdout, &out.stderr);
    }
    let mut child = cmd.spawn()?;
    // Both pipes are drained on threads, or a chatty process would fill one and never exit.
    // The bytes come back over a channel so a pipe held open by a stray grandchild (a shim's real
    // ffprobe) can be given up on instead of joined forever.
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = tx.send(bytes);
        });
        rx
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if stop.is_some_and(|stop| stop()) {
            kill_tree(&mut child);
            let _ = child.wait();
            return Err(FfmpegError::Cancelled);
        }
        if limit.is_some_and(|limit| started.elapsed() >= limit) {
            kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let pipe_wait = Duration::from_secs(5);
    let stdout = stdout.recv_timeout(pipe_wait).unwrap_or_default();
    let stderr = stderr.recv_timeout(pipe_wait).unwrap_or_default();
    match status {
        Some(status) => finish(status.success(), stdout, &stderr),
        None => {
            let secs = limit.map_or(0, |l| l.as_secs());
            Err(FfmpegError::Failed { stderr: format!("timed out after {secs} s") })
        }
    }
}

/// Prepends `-progress pipe:1 -nostats` so ffmpeg streams `out_time_us=...` progress lines to
/// stdout while keeping errors on stderr.
fn with_progress_args(mut args: Vec<OsString>) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len() + 3);
    out.push("-nostats".into());
    out.push("-progress".into());
    out.push("pipe:1".into());
    out.append(&mut args);
    out
}

/// Parses a single line of ffmpeg `-progress pipe:1` output (`out_time_us=...`) into [`Hns`].
/// Returns `None` for other progress keys, `N/A`, or negative values.
#[must_use]
pub fn parse_progress_out_time_us(line: &str) -> Option<Hns> {
    let value = line.trim().strip_prefix("out_time_us=")?;
    let us: i64 = value.trim().parse().ok()?;
    if us < 0 {
        return None;
    }
    Some(Hns::from_ticks(us.saturating_mul(10)))
}

/// Runs `exe` with `-progress pipe:1`, reporting `0.0..=1.0` against `expected_duration` and
/// aborting promptly if `cancel` is triggered.
fn run_with_progress(
    exe: &Path,
    args: &[OsString],
    expected_duration: Hns,
    cancel: &CancelToken,
    on_progress: &dyn Fn(f32),
) -> Result<(), FfmpegError> {
    if cancel.is_cancelled() {
        return Err(FfmpegError::Cancelled);
    }
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW (winbase.h): release builds are GUI-subsystem, so without this every
        // job would flash a console window.
        // https://learn.microsoft.com/windows/win32/procthread/process-creation-flags
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn()?;
    cancel.active_pid.store(child.id(), Ordering::Release);

    let (prog_tx, prog_rx) = std::sync::mpsc::channel::<Hns>();
    let stdout = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        if let Some(out) = stdout {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(t) = parse_progress_out_time_us(&line) {
                    let _ = prog_tx.send(t);
                }
            }
        }
    });

    let stderr_rx = {
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = stderr {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = tx.send(bytes);
        });
        rx
    };

    let denom = expected_duration.ticks().max(1) as f32;
    let mut last_sent = -1.0_f32;
    let status = loop {
        while let Ok(t) = prog_rx.try_recv() {
            let frac = (t.ticks() as f32 / denom).clamp(0.0, 1.0);
            if frac - last_sent >= 0.005 || frac >= 1.0 {
                last_sent = frac;
                on_progress(frac);
            }
        }
        if cancel.is_cancelled() {
            kill_tree(&mut child);
            let _ = child.wait();
            cancel.active_pid.store(0, Ordering::Release);
            let _ = stdout_thread.join();
            return Err(FfmpegError::Cancelled);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    cancel.active_pid.store(0, Ordering::Release);
    let _ = stdout_thread.join();
    while let Ok(t) = prog_rx.try_recv() {
        let frac = (t.ticks() as f32 / denom).clamp(0.0, 1.0);
        if frac > last_sent {
            last_sent = frac;
            on_progress(frac);
        }
    }
    let stderr = stderr_rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(FfmpegError::Cancelled);
    }
    finish(status.success(), Vec::new(), &stderr).map(drop)
}

/// The real ffmpeg behind a package-manager shim, so every run is one process, not two (a shim
/// starts the real exe as a child, and killing the shim leaves that child decoding). Scoop writes
/// `<name>.shim` beside the shim; a Chocolatey shim names its target in `--shimgen-help`, asked
/// once per path and remembered. `None` for a plain ffmpeg.
fn shim_target(exe: &Path) -> Option<PathBuf> {
    static SEEN: std::sync::Mutex<Vec<(PathBuf, Option<PathBuf>)>> =
        std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, target)) = seen.iter().find(|(p, _)| p == exe) {
        return target.clone();
    }
    let target = scoop_shim_target(exe).or_else(|| choco_shim_target(exe)).filter(|t| t.is_file());
    seen.push((exe.to_path_buf(), target.clone()));
    target
}

fn scoop_shim_target(exe: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(exe.with_extension("shim")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("path")?.trim_start().strip_prefix('='))
        .map(|v| PathBuf::from(v.trim().trim_matches('"')))
}

fn choco_shim_target(exe: &Path) -> Option<PathBuf> {
    // Only Chocolatey's bin folder holds shimgen shims; a real ffmpeg is never asked.
    let lower = exe.to_string_lossy().to_ascii_lowercase();
    if !lower.contains("chocolatey") {
        return None;
    }
    let mut cmd = Command::new(exe);
    cmd.arg("--shimgen-help").stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().ok()?;
    parse_shimgen_target(&String::from_utf8_lossy(&out.stdout))
}

/// The ` Target: '<path>'` line of `--shimgen-help`.
fn parse_shimgen_target(help: &str) -> Option<PathBuf> {
    help.lines()
        .find_map(|l| l.trim().strip_prefix("Target:"))
        .map(|v| PathBuf::from(v.trim().trim_matches('\'')))
        .filter(|p| !p.as_os_str().is_empty())
}

/// Kills `pid` and its child processes on Windows.
fn kill_pid_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let taskkill = Path::new(&root).join("System32").join("taskkill.exe");
        let _ = Command::new(taskkill)
            .args(["/F", "/T", "/PID"])
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    #[cfg(not(windows))]
    let _ = pid;
}

/// Kills `child` and everything it started. A shim (Chocolatey) runs the real tool as a child, and
/// that one keeps the pipes open after the shim dies.
fn kill_tree(child: &mut Child) {
    kill_pid_tree(child.id());
    // Also covers a failed taskkill, and non-Windows builds.
    let _ = child.kill();
}

fn finish(success: bool, stdout: Vec<u8>, stderr: &[u8]) -> Result<Vec<u8>, FfmpegError> {
    if success {
        Ok(stdout)
    } else {
        Err(FfmpegError::Failed { stderr: last_lines(&String::from_utf8_lossy(stderr), 20) })
    }
}

/// The last `n` lines of `text`.
fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// ffprobe arguments listing every stream's type and the first video stream's shape, plus the
/// container duration and start time. Parsed by [`parse_streams`].
fn stream_args(path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", "error", "-show_entries"].map(OsString::from).to_vec();
    args.push(
        "stream=codec_type,codec_name,width,height,avg_frame_rate,sample_rate,channels:stream_tags=handler_name:format=duration,start_time"
            .into(),
    );
    args.extend(["-of", "default=noprint_wrappers=1"].map(OsString::from));
    args.push(os(path));
    args
}

/// ffprobe arguments listing the first video stream's packet times and flags. Packet level only,
/// so it demuxes without decoding and is fast even for long clips. Parsed by [`parse_keyframes`].
fn keyframe_args(path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> =
        ["-v", "error", "-select_streams", "v:0", "-show_entries"].map(OsString::from).to_vec();
    args.push("packet=pts_time,flags".into());
    args.extend(["-of", "csv=print_section=0"].map(OsString::from));
    args.push(os(path));
    args
}

/// Parses `default=noprint_wrappers=1` output for [`STREAM_ENTRIES`]. Returns the stream info,
/// the container duration and its start time. Each stream block starts with `codec_name`, then
/// `codec_type` (ffprobe's order, checked against real ffprobe 8 output).
fn parse_streams(text: &str) -> Result<(StreamInfo, Hns, Hns), String> {
    let mut video_seen = false;
    let mut in_first_video = false;
    let mut codec_name = None;
    // The codec of the stream block being read. ffprobe prints `codec_name` before
    // `codec_type`, so it is held here until the type says whether it is the first video.
    let mut block_codec = None;
    let mut width = None;
    let mut height = None;
    let mut fps_rate = None;
    let mut audio = 0usize;
    let mut in_first_audio = false;
    let mut audio_rate = None;
    let mut audio_channels = None;
    let mut duration = None;
    let mut start = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        match key {
            // Each stream block starts with `codec_name`.
            "codec_name" => {
                block_codec = Some(value);
                in_first_video = false;
            }
            "codec_type" => {
                in_first_audio = value == "audio" && audio == 0;
                in_first_video = value == "video" && !video_seen;
                if in_first_video {
                    codec_name = block_codec;
                }
                video_seen |= value == "video";
                if value == "audio" {
                    audio += 1;
                }
            }
            "width" if in_first_video => width = Some(value),
            "height" if in_first_video => height = Some(value),
            "avg_frame_rate" if in_first_video => fps_rate = Some(value),
            "sample_rate" if in_first_audio => audio_rate = value.parse::<u32>().ok(),
            "channels" if in_first_audio => audio_channels = value.parse::<u8>().ok(),
            // Only the format section asks for these, and it comes after every stream block.
            "duration" => duration = value.parse::<f64>().ok(),
            "start_time" => start = value.parse::<f64>().ok(),
            _ => {}
        }
    }
    let codec = match codec_name.ok_or("no video stream")? {
        "h264" => Codec::H264,
        "hevc" => Codec::Hevc,
        "av1" => Codec::Av1,
        other => return Err(format!("unsupported video codec {other}")),
    };
    let size = (parse_dim(width)?, parse_dim(height)?);
    let fps = fps_rate.and_then(parse_rate).unwrap_or((0, 0));
    let duration = duration.ok_or("no duration")?;
    if !duration.is_finite() || duration <= 0.0 {
        return Err(format!("invalid duration {duration}"));
    }
    let duration = Hns::from_secs_f64(duration);
    // A missing start time (N/A) means the file starts at zero.
    let start = Hns::from_secs_f64(start.unwrap_or(0.0));
    let stream = StreamInfo {
        codec,
        size,
        fps,
        audio_tracks: u8::try_from(audio).unwrap_or(u8::MAX),
        audio_rate: audio_rate.unwrap_or(0),
        audio_channels: audio_channels.unwrap_or(0),
    };
    Ok((stream, duration, start))
}

/// ffprobe arguments for each audio stream's start time and duration, in stream order.
fn audio_span_args(path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> =
        ["-v", "error", "-select_streams", "a", "-show_entries"].map(OsString::from).to_vec();
    args.push("stream=start_time,duration".into());
    args.extend(["-of", "default=noprint_wrappers=1"].map(OsString::from));
    args.push(os(path));
    args
}

/// Start and length of each audio stream from [`audio_span_args`] output. `None` for a stream
/// whose values ffprobe reports as `N/A`.
fn parse_audio_spans(text: &str) -> Vec<Option<(Hns, Hns)>> {
    let mut spans: Vec<(Option<f64>, Option<f64>)> = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        match key {
            "start_time" => spans.push((value.parse().ok(), None)),
            "duration" => {
                if let Some(last) = spans.last_mut() {
                    last.1 = value.parse().ok();
                }
            }
            _ => {}
        }
    }
    spans
        .into_iter()
        .map(|(start, len)| Some((Hns::from_secs_f64(start?), Hns::from_secs_f64(len?))))
        .collect()
}

/// The track name of each audio stream, from the `handler_name` tag, in stream order. A stream
/// with no tag, or only the default `SoundHandler`, gets an empty name.
fn parse_audio_names(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut in_audio = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        match key {
            "codec_name" => in_audio = false,
            "codec_type" if value == "audio" => {
                in_audio = true;
                names.push(String::new());
            }
            "TAG:handler_name" if in_audio && value != "SoundHandler" => {
                if let Some(last) = names.last_mut() {
                    *last = value.to_owned();
                }
            }
            _ => {}
        }
    }
    names
}

fn parse_dim(value: Option<&str>) -> Result<u32, String> {
    value.and_then(|v| v.parse().ok()).ok_or_else(|| "missing video size".into())
}

/// Parses an ffprobe rate such as `60/1` or `60000/1001` into a reduced fraction, so NTSC and
/// whole rates stay different. `0/0` (unknown) gives `None`.
fn parse_rate(rate: &str) -> Option<(u32, u32)> {
    let (num, den) = rate.split_once('/')?;
    let (num, den): (u32, u32) = (num.parse().ok()?, den.parse().ok()?);
    if num == 0 || den == 0 {
        return None;
    }
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Some((num / a, den / a))
}

/// Parses `pts_time,flags` CSV lines from [`KEYFRAME_ENTRIES`]. Keeps keyframes (flags start with
/// `K`), subtracts `start` (ffmpeg's `-ss` counts from the first frame), and sorts.
fn parse_keyframes(text: &str, start: Hns) -> Vec<Hns> {
    let mut keys: Vec<Hns> = text
        .lines()
        .filter_map(|line| {
            let (pts, flags) = line.split_once(',')?;
            if !flags.starts_with('K') {
                return None;
            }
            let secs: f64 = pts.parse().ok()?;
            Some(Hns::from_secs_f64(secs) - start)
        })
        .collect();
    keys.sort();
    keys
}

/// Converts little-endian f32 PCM bytes to samples. A trailing partial sample is dropped.
fn f32_samples(bytes: &[u8]) -> Vec<f32> {
    bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

/// Flags every job starts with: quiet, never read stdin, and never overwrite. Exports are
/// always new files, so `-n` makes a name clash an error instead of data loss.
fn common_args() -> Vec<OsString> {
    ["-hide_banner", "-nostdin", "-loglevel", "error", "-n"]
        .into_iter()
        .map(OsString::from)
        .collect()
}

/// The GPU encoder vendor ffmpeg can actually use here (`nvenc`, `amf` or `qsv`), once probed.
static GPU: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);
/// CPU encoder thread cap; `0` lets the encoder choose.
static THREADS: AtomicU32 = AtomicU32::new(0);

/// Sets how exports re-encode video (only exact cuts and gaps re-encode; stream copies don't).
/// With `gpu`, probes NVIDIA, AMD then Intel encoders in the background and uses the first that
/// works, falling back to the CPU until then or if none does. `threads` caps CPU encoding (`0` =
/// auto).
pub fn set_encode(exe: Option<&Path>, gpu: bool, threads: u32) {
    THREADS.store(threads, Ordering::Relaxed);
    if let Ok(mut g) = GPU.lock() {
        *g = None;
    }
    let Some(exe) = exe.filter(|_| gpu).map(Path::to_path_buf) else { return };
    std::thread::spawn(move || {
        let found = ["nvenc", "amf", "qsv"].into_iter().find(|v| {
            let mut args = common_args();
            args.extend(
                ["-f", "lavfi", "-i", "color=c=black:s=256x256:r=30:d=0.2", "-c:v"]
                    .map(OsString::from),
            );
            args.push(format!("h264_{v}").into());
            args.extend(["-f", "null", "-"].map(OsString::from));
            run(&exe, &args).is_ok()
        });
        if let Ok(mut g) = GPU.lock() {
            *g = found;
        }
    });
}

/// Video encoder arguments for `codec`: the probed GPU encoder if any, else libx264/libx265.
/// `None` for AV1, which can't be encoded here.
fn video_encode_args(codec: Codec) -> Option<Vec<OsString>> {
    let hevc = match codec {
        Codec::Hevc => true,
        Codec::H264 => false,
        Codec::Av1 => return None,
    };
    let gpu = GPU.lock().ok().and_then(|g| *g);
    let (name, quality): (String, &[&str]) = match gpu {
        Some(v) => (
            format!("{}_{v}", if hevc { "hevc" } else { "h264" }),
            match v {
                "nvenc" => &["-rc", "vbr", "-cq", "16", "-b:v", "0", "-preset", "p4"],
                "amf" => &["-rc", "cqp", "-qp_i", "16", "-qp_p", "16", "-quality", "quality"],
                _ => &["-global_quality", "16", "-preset", "veryfast"],
            },
        ),
        None => (
            (if hevc { "libx265" } else { "libx264" }).into(),
            &["-crf", "16", "-preset", "veryfast"],
        ),
    };
    let mut a = vec!["-c:v".to_owned(), name];
    a.extend(quality.iter().map(|s| (*s).to_owned()));
    let threads = THREADS.load(Ordering::Relaxed);
    if gpu.is_none() && threads > 0 {
        a.extend(["-threads".to_owned(), threads.to_string()]);
    }
    if hevc {
        a.extend(["-tag:v".to_owned(), "hvc1".to_owned()]);
    }
    Some(a.into_iter().map(OsString::from).collect())
}

fn os(path: &Path) -> OsString {
    input_arg(path)
}

/// `path` as a command-line argument ffmpeg takes for a file: a relative path that would read as
/// an option (`-x.mp4`) or a protocol (`concat:a|b`, `http:`...) gets a `./` in front. Absolute
/// paths (all the app passes) are untouched.
#[must_use]
pub fn input_arg(path: &Path) -> OsString {
    if !path.is_absolute() {
        let text = path.to_string_lossy();
        let first = text.split(['/', '\\']).next().unwrap_or_default();
        if text.starts_with('-') || first.contains(':') {
            return format!("./{text}").into();
        }
    }
    path.as_os_str().to_os_string()
}

/// Formats a time as ffmpeg's `SS.fffffff` seconds. Seven digits keep every 100 ns tick exact.
/// Negative times clamp to zero.
#[must_use]
pub fn ffmpeg_time(t: Hns) -> String {
    let ticks = t.ticks().max(0);
    format!("{}.{:07}", ticks / Hns::PER_SECOND, ticks % Hns::PER_SECOND)
}

/// One line of an ffmpeg concat list: `file '<path>'`, with `'` escaped as `'\''`.
#[must_use]
pub fn concat_line(path: &Path) -> String {
    format!("file '{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Where a stream-copy `-ss` should seek for a keyframe at `start`. ffprobe rounds keyframe times
/// to microseconds, which can land a hair before the real keyframe and make ffmpeg's backward seek
/// pick the one before it; half a millisecond past it is safe (frames are at least ~1 ms apart).
fn copy_seek(start: Hns) -> Hns {
    if start > Hns::ZERO { start + Hns::from_ticks(5_000) } else { start }
}

/// Arguments for a stream-copy trim of `[start, end)`. `-t` goes after `-i`: input seeking
/// resets timestamps, so a duration is what's needed (works on every ffmpeg version).
///
/// # Errors
/// [`FfmpegError::Failed`] when `end <= start`; nothing is run.
pub fn trim_args(
    input: &Path,
    start: Hns,
    end: Hns,
    output: &Path,
) -> Result<Vec<OsString>, FfmpegError> {
    if end <= start {
        return Err(FfmpegError::Failed { stderr: "empty selection".into() });
    }
    let mut args = common_args();
    args.push("-ss".into());
    args.push(ffmpeg_time(copy_seek(start)).into());
    args.push("-i".into());
    args.push(os(input));
    args.push("-t".into());
    args.push(ffmpeg_time(end - start).into());
    args.extend(["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"].map(OsString::from));
    args.extend(["-avoid_negative_ts", "make_zero"].map(OsString::from));
    args.extend(["-movflags", "+faststart"].map(OsString::from));
    args.push(os(output));
    Ok(args)
}

/// Arguments for [`Ffmpeg::trim_exact`]: seek to `start` before the input (ffmpeg then decodes up
/// to the exact frame), re-encode the video, copy everything else.
///
/// # Errors
/// [`FfmpegError::Failed`] when `end <= start` or the codec can't be re-encoded here.
pub fn trim_exact_args(
    input: &Path,
    start: Hns,
    end: Hns,
    output: &Path,
    codec: Codec,
) -> Result<Vec<OsString>, FfmpegError> {
    if end <= start {
        return Err(FfmpegError::Failed { stderr: "empty selection".into() });
    }
    let Some(video) = video_encode_args(codec) else {
        return Err(FfmpegError::Failed {
            stderr: "AV1 clips can only be cut on a keyframe".into(),
        });
    };
    let mut args = common_args();
    args.push("-ss".into());
    args.push(ffmpeg_time(start).into());
    args.push("-i".into());
    args.push(os(input));
    args.push("-t".into());
    args.push(ffmpeg_time(end - start).into());
    args.extend(["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"].map(OsString::from));
    args.extend(video.iter().map(OsString::from));
    // Same pixel format as the gap pieces, so the joined file has one set of video parameters.
    args.extend(["-pix_fmt", "yuv420p"].map(OsString::from));
    args.extend(["-avoid_negative_ts", "make_zero", "-movflags", "+faststart"].map(OsString::from));
    args.push(os(output));
    Ok(args)
}

/// The audio sample rate every ZeroClip recording is mixed at (`zc_core::mix::MIX_RATE`).
const GAP_AUDIO_RATE: u32 = 48_000;

/// What a black, silent gap must look like so it can be joined to a clip's pieces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GapSpec {
    /// The video codec of the clip the gap goes beside.
    pub codec: Codec,
    /// Frame size, pixels.
    pub size: (u32, u32),
    /// Frame rate as a fraction (a `0` denominator, unknown, reads as 30).
    pub fps: (u32, u32),
    /// How many silent audio tracks to make (the clip pieces' count).
    pub audio_tracks: usize,
    /// The audio bitrate, bits per second.
    pub audio_bitrate_bps: u32,
    /// Audio sample rate, Hz (`0` reads as 48 kHz).
    pub audio_rate: u32,
    /// Audio channel count (`0` reads as stereo).
    pub audio_channels: u8,
    /// How long the gap runs.
    pub duration: Hns,
}

/// Arguments for [`Ffmpeg::make_gap`]: a black picture (`color`) and one silent stereo track per
/// audio track (`anullsrc`), both generated by ffmpeg's `lavfi` source filters, so no input file
/// is read. The video is encoded as the clip's codec at the clip's size and frame rate (8-bit
/// 4:2:0), the audio as AAC at the clip's rate and channels (48 kHz stereo if unknown), so the
/// concat demuxer can join it to the clip pieces.
///
/// # Errors
/// [`FfmpegError::Failed`] for a zero duration or size, or AV1 (which can't be encoded here).
pub fn gap_args(spec: &GapSpec, output: &Path) -> Result<Vec<OsString>, FfmpegError> {
    if spec.duration <= Hns::ZERO || spec.size.0 == 0 || spec.size.1 == 0 {
        return Err(FfmpegError::Failed { stderr: "empty gap".into() });
    }
    let Some(video) = video_encode_args(spec.codec) else {
        return Err(FfmpegError::Failed {
            stderr: "a gap can't be made beside an AV1 clip".into(),
        });
    };
    let secs = ffmpeg_time(spec.duration);
    let (fps_num, fps_den) = if spec.fps.0 == 0 || spec.fps.1 == 0 { (30, 1) } else { spec.fps };
    let rate = if spec.audio_rate == 0 { GAP_AUDIO_RATE } else { spec.audio_rate };
    let channels = if spec.audio_channels == 0 { 2 } else { spec.audio_channels };
    let mut args = common_args();
    args.extend(["-f", "lavfi", "-i"].map(OsString::from));
    let fps = if fps_den == 1 { fps_num.to_string() } else { format!("{fps_num}/{fps_den}") };
    args.push(format!("color=c=black:s={}x{}:r={fps}", spec.size.0, spec.size.1).into());
    if spec.audio_tracks > 0 {
        args.extend(["-f", "lavfi", "-i"].map(OsString::from));
        args.push(format!("anullsrc=r={rate}:cl=stereo").into());
    }
    args.extend(["-map", "0:v:0"].map(OsString::from));
    // One input stream can feed every output track.
    for _ in 0..spec.audio_tracks {
        args.extend(["-map", "1:a:0"].map(OsString::from));
    }
    args.extend(video.iter().map(OsString::from));
    args.extend(["-pix_fmt", "yuv420p"].map(OsString::from));
    if spec.audio_tracks > 0 {
        args.extend(["-c:a", "aac", "-b:a"].map(OsString::from));
        args.push(spec.audio_bitrate_bps.to_string().into());
        args.extend(["-ar"].map(OsString::from));
        args.push(rate.to_string().into());
        args.extend(["-ac"].map(OsString::from));
        args.push(channels.to_string().into());
    }
    args.extend(["-t"].map(OsString::from));
    args.push(secs.into());
    args.extend(["-movflags", "+faststart"].map(OsString::from));
    args.push(os(output));
    Ok(args)
}

/// Arguments for joining the clips listed in `list` (see [`concat_line`]).
#[must_use]
pub fn concat_args(list: &Path, output: &Path) -> Vec<OsString> {
    let mut args = common_args();
    args.extend(["-f", "concat", "-safe", "0", "-i"].map(OsString::from));
    args.push(os(list));
    args.extend(["-map", "0", "-c", "copy", "-movflags", "+faststart"].map(OsString::from));
    args.push(os(output));
    args
}

/// Arguments for a stream-copy remux of the video and the Master audio track (others are left out) to a plain MP4 with the index up front.
#[must_use]
pub fn remux_args(input: &Path, output: &Path) -> Vec<OsString> {
    let mut args = common_args();
    args.push("-i".into());
    args.push(os(input));
    args.extend(
        ["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy", "-movflags", "+faststart"]
            .map(OsString::from),
    );
    args.push(os(output));
    args
}

/// Arguments for a stream-copy remux that keeps every stream (all audio tracks and their names)
/// as a plain MP4 with the index up front. Only the first audio track (Master) is marked
/// default, so players that pick one track play the mix.
#[must_use]
pub fn faststart_args(input: &Path, output: &Path) -> Vec<OsString> {
    let mut args = common_args();
    args.push("-i".into());
    args.push(os(input));
    args.extend(
        [
            "-map",
            "0",
            "-c",
            "copy",
            "-disposition:a",
            "0",
            "-disposition:a:0",
            "default",
            "-movflags",
            "+faststart",
        ]
        .map(OsString::from),
    );
    args.push(os(output));
    args
}

/// Arguments that decode the first video frame at `at` and write it to `output` (a `.jpg`),
/// scaled to `width` px wide. Seeking before `-i` is fast and lands on the nearest earlier keyframe.
#[must_use]
pub fn thumbnail_args(input: &Path, at: Hns, width: u32, output: &Path) -> Vec<OsString> {
    let mut args = common_args();
    args.push("-ss".into());
    args.push(ffmpeg_time(at).into());
    args.push("-i".into());
    args.push(os(input));
    args.extend(["-map", "0:v:0", "-frames:v", "1", "-vf"].map(OsString::from));
    args.push(format!("scale={width}:-2").into());
    args.extend(["-q:v", "3"].map(OsString::from));
    args.push(os(output));
    args
}

/// Computes the preview decode dimensions for a source of `(src_w, src_h)` capped at
/// `max_w` x `max_h` (e.g. `1280x720`), preserving aspect ratio with even pixel dimensions and
/// never upscaling smaller sources.
#[must_use]
pub fn preview_scale_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (max_w.max(2), max_h.max(2));
    }
    let scale =
        (f64::from(max_w) / f64::from(src_w)).min(f64::from(max_h) / f64::from(src_h)).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(f64::from(src_w) * scale), even(f64::from(src_h) * scale))
}

/// Arguments that decode video from `at` onward and write raw BGRA frames to stdout, `fps` a
/// second, scaled cleanly to `width` x `height` with `fast_bilinear` (preserving aspect ratio and
/// letterboxing only when `pad` is true). `max_frames` stops after that many frames (one makes a
/// still). The editor's player reads these frames.
#[must_use]
pub fn frames_args(
    input: &Path,
    at: Hns,
    width: u32,
    height: u32,
    fps: u32,
    max_frames: Option<u32>,
) -> Vec<OsString> {
    let mut args = common_args();
    args.push("-accurate_seek".into());
    args.push("-ss".into());
    args.push(ffmpeg_time(at).into());
    args.push("-i".into());
    args.push(os(input));
    args.extend(["-an", "-sn", "-map", "0:v:0", "-vf"].map(OsString::from));
    args.push(
        format!(
            "fps={fps},scale={width}:{height}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
             pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black"
        )
        .into(),
    );
    if let Some(n) = max_frames {
        args.push("-frames:v".into());
        args.push(n.to_string().into());
    }
    args.extend(["-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"].map(OsString::from));
    args
}

/// One small timeline thumbnail near `at`, as cheap as ffmpeg gets: only keyframes are decoded
/// (`-skip_frame nokey`, so no decoding forward to the exact frame), on one thread (each decoder
/// thread holds its own full-size frames: ~150 MB for a 1440p clip with default threads).
/// The picture is the keyframe at or before `at`, which is plenty for a 72 px slot.
#[must_use]
pub fn thumb_args(input: &Path, at: Hns, width: u32, height: u32) -> Vec<OsString> {
    let mut args = common_args();
    args.extend(
        ["-threads", "1", "-skip_frame", "nokey", "-noaccurate_seek", "-ss"].map(OsString::from),
    );
    args.push(ffmpeg_time(at).into());
    args.push("-i".into());
    args.push(os(input));
    args.extend(["-an", "-sn", "-map", "0:v:0", "-frames:v", "1", "-vf"].map(OsString::from));
    args.push(
        format!(
            "scale={width}:{height}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
             pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black"
        )
        .into(),
    );
    args.extend(["-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"].map(OsString::from));
    args
}

/// Like [`frames_args`], but scales directly to an aspect-matched preview size capped at 720p
/// (`scale='min(1280,iw)':-2:flags=fast_bilinear` when width-constrained, or exact `(out_w, out_h)`
/// when height-constrained) with zero letterbox padding overhead.
#[must_use]
pub fn preview_frames_args(
    input: &Path,
    at: Hns,
    src_size: (u32, u32),
    fps: u32,
    max_frames: Option<u32>,
) -> (Vec<OsString>, u32, u32) {
    let (out_w, out_h) = preview_scale_dimensions(src_size.0, src_size.1, 1280, 720);
    let mut args = common_args();
    args.push("-accurate_seek".into());
    args.push("-ss".into());
    args.push(ffmpeg_time(at).into());
    args.push("-i".into());
    args.push(os(input));
    args.extend(["-an", "-sn", "-map", "0:v:0", "-vf"].map(OsString::from));
    // Use `scale='min(1280,iw)':-2:flags=fast_bilinear` when width-constrained and `-2`
    // rounds to the exact same `out_h`, otherwise explicit `out_w:out_h` so byte reads match.
    let uses_auto_h = src_size.0 > 0
        && src_size.1 > 0
        && out_w == src_size.0.min(1280)
        && (u64::from(src_size.1) * u64::from(out_w)) % (2 * u64::from(src_size.0)) == 0
        && (u64::from(src_size.1) * u64::from(out_w)) / u64::from(src_size.0) == u64::from(out_h);
    let scale = if uses_auto_h {
        "scale='min(1280,iw)':-2:flags=fast_bilinear".to_owned()
    } else {
        format!("scale={out_w}:{out_h}:flags=fast_bilinear")
    };
    args.push(format!("fps={fps},{scale}").into());
    if let Some(n) = max_frames {
        args.push("-frames:v".into());
        args.push(n.to_string().into());
    }
    args.extend(["-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"].map(OsString::from));
    (args, out_w, out_h)
}

/// What the editor does to one audio track. Anything but `Keep` re-encodes that track to
/// AAC; video is never re-encoded.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioEdit {
    /// Stream-copy the track as it is.
    Keep,
    /// Change its volume by `db` decibels (negative is quieter).
    Gain {
        /// Decibels; finite.
        db: f64,
    },
    /// Silence the whole track.
    Mute,
    /// A volume that follows a line through `points`: straight between them in decibels, flat
    /// before the first and after the last. At least two, in time order. A level at or below
    /// [`SILENT_DB`] is silence.
    Envelope {
        /// The points of the line.
        points: Vec<EnvelopePoint>,
    },
    /// Silence `[start, end)`. The track keeps its length, so it stays in sync with the video.
    Silence {
        /// Where the silence starts.
        start: Hns,
        /// Where it ends; must be after `start`.
        end: Hns,
    },
    /// Cut `[start, end)` out of this track only. The track gets shorter, so it ends earlier
    /// than the video after the cut.
    Remove {
        /// Where the cut starts.
        start: Hns,
        /// Where the cut ends; must be after `start`.
        end: Hns,
    },
}

/// The level at and below which an [`AudioEdit::Envelope`] is silent, in decibels.
pub const SILENT_DB: f64 = -60.0;

/// One point of a volume line: a time into the piece (seconds) and a level (decibels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnvelopePoint {
    /// Seconds from the start of the piece.
    pub secs: f64,
    /// Decibels; finite.
    pub db: f64,
}

/// One audio track of the source, with its bitrate so a re-encode can match it.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioTrack {
    /// What to do to this track.
    pub edit: AudioEdit,
    /// The source track's bitrate, bits per second. Used only when the track is re-encoded.
    pub bitrate_bps: u32,
}

/// Arguments that edit audio tracks and stream-copy the video. `tracks` lists every audio
/// track of `input` in order. Untouched tracks are stream-copied. Each edited track gets its own
/// `-filter_complex` chain and is re-encoded to AAC at its source bitrate.
///
/// # Errors
/// [`FfmpegError::Failed`] for a cut that is empty or starts before zero, or a non-finite gain.
pub fn audio_edit_args(
    input: &Path,
    output: &Path,
    tracks: &[AudioTrack],
) -> Result<Vec<OsString>, FfmpegError> {
    build_audio_edit_args(input, output, tracks, None)
}

/// Like [`audio_edit_args`], but when `tracks.len() > 1` replaces output audio track 0 (Master) with the mix of the individually edited tracks `1..`, re-encoded to AAC at
/// `master_bitrate_bps`.
///
/// Players play track 0 by default, so muting or silencing a per-source track (Game, Mic, app)
/// would still be heard in the pre-mixed Master unless track 0 is rebuilt:
/// - **2+ unmuted source tracks:** mixed with `amix=inputs=N:normalize=0:duration=longest`
///   (`normalize=0` keeps unity gain so levels match the original mix instead of dividing by `N`;
///   `duration=longest` keeps the mix full length if one track was shortened by
///   [`AudioEdit::Remove`]), followed by `alimiter=limit=1:level=disabled` so summing unity-gain
///   tracks above 0 dBFS cannot clip the AAC encoder (matching the live soft-clipper, while
///   leaving audio below 0 dBFS untouched).
/// - **1 unmuted source track:** passed directly to `[a0]` without `amix`; an edited track uses
///   `asplit=2` so its chain runs once for both its own output stream and Master.
/// - **All source tracks muted:** `[0:a:0]volume=0[a0]` silences the original Master so duration,
///   sample rate, channel layout and timestamps stay in sync with the video.
/// - **`tracks.len() <= 1`:** no separate source tracks exist, so delegates to the same behaviour
///   as [`audio_edit_args`].
///
/// Tracks `1..` keep their normal handling (stream-copied when [`AudioEdit::Keep`], re-encoded
/// when edited). Stream metadata (`handler_name` titles such as `Master`, `Game`, `Mic`) is
/// explicitly mapped from each matching input stream so `-filter_complex` outputs keep their
/// track names.
///
/// # Errors
/// [`FfmpegError::Failed`] for a cut that is empty or starts before zero, or a non-finite gain.
pub fn audio_edit_args_rebuilding_master(
    input: &Path,
    output: &Path,
    tracks: &[AudioTrack],
    master_bitrate_bps: u32,
) -> Result<Vec<OsString>, FfmpegError> {
    build_audio_edit_args(input, output, tracks, Some(master_bitrate_bps))
}

/// Shared builder for [`audio_edit_args`] and [`audio_edit_args_rebuilding_master`].
fn build_audio_edit_args(
    input: &Path,
    output: &Path,
    tracks: &[AudioTrack],
    rebuild_master_bps: Option<u32>,
) -> Result<Vec<OsString>, FfmpegError> {
    let rebuild_master = rebuild_master_bps.filter(|_| tracks.len() > 1);
    let mut chains = Vec::new();
    if rebuild_master.is_some() {
        let active_count = tracks[1..].iter().filter(|t| t.edit != AudioEdit::Mute).count();
        let mut mix_inputs = Vec::with_capacity(active_count);
        for (offset, track) in tracks[1..].iter().enumerate() {
            let i = offset + 1;
            match track.edit {
                AudioEdit::Keep => {
                    // Untouched tracks are stream-copied to output track `i` and enter the Master
                    // mix directly from input `0:a:{i}`.
                    mix_inputs.push(format!("[0:a:{i}]"));
                }
                AudioEdit::Mute => {
                    // Muted tracks stay as silenced output streams but are dropped from the mix.
                    if let Some(chain) = track_chain_into(i, &track.edit, &format!("[a{i}]"))? {
                        chains.push(chain);
                    }
                }
                _ => {
                    // An FFmpeg filter output pad can only be consumed once, so `asplit=2` fans
                    // the edited track out to its own output `[a{i}]` and the Master branch.
                    let suffix = if active_count == 1 {
                        format!(",asplit=2[a{i}][a0]")
                    } else {
                        mix_inputs.push(format!("[m{i}]"));
                        format!(",asplit=2[a{i}][m{i}]")
                    };
                    if let Some(chain) = track_chain_into(i, &track.edit, &suffix)? {
                        chains.push(chain);
                    }
                }
            }
        }
        match active_count {
            // Silencing the original Master keeps exact length, sample rate, channel layout and
            // sync with the video (unlike `anullsrc`, which is unbounded).
            0 => chains.push("[0:a:0]volume=0[a0]".into()),
            // If the sole unmuted track is `Keep`, pass it through `anull` to `[a0]`. If it was
            // edited, its `asplit=2[a{i}][a0]` above already created `[a0]`.
            1 => {
                if let Some(src) = mix_inputs.first() {
                    chains.push(format!("{src}anull[a0]"));
                }
            }
            n => {
                // `normalize=0` sums at unity gain to match the original mix; `alimiter` with
                // `level=disabled` prevents clipping above 0 dBFS without boosting quieter audio.
                chains.push(format!(
                    "{}amix=inputs={n}:normalize=0:duration=longest,\
                     alimiter=limit=1:level=disabled[a0]",
                    mix_inputs.concat()
                ));
            }
        }
    } else {
        for (i, track) in tracks.iter().enumerate() {
            if let Some(chain) = track_chain_into(i, &track.edit, &format!("[a{i}]"))? {
                chains.push(chain);
            }
        }
    }

    let mut args = common_args();
    args.push("-i".into());
    args.push(os(input));
    if !chains.is_empty() {
        args.push("-filter_complex".into());
        args.push(chains.join(";").into());
    }
    args.extend(["-map", "0:v:0", "-c:v", "copy"].map(OsString::from));
    // Output audio tracks are mapped in input order, so output index `i` is input track `i`.
    for (i, track) in tracks.iter().enumerate() {
        if i == 0
            && let Some(master_bps) = rebuild_master
        {
            args.push("-map".into());
            args.push("[a0]".into());
            args.push("-c:a:0".into());
            args.push("aac".into());
            args.push("-b:a:0".into());
            args.push(master_bps.to_string().into());
        } else if track.edit == AudioEdit::Keep {
            args.push("-map".into());
            args.push(format!("0:a:{i}").into());
            args.push(format!("-c:a:{i}").into());
            args.push("copy".into());
        } else {
            args.push("-map".into());
            args.push(format!("[a{i}]").into());
            args.push(format!("-c:a:{i}").into());
            args.push("aac".into());
            args.push(format!("-b:a:{i}").into());
            args.push(track.bitrate_bps.to_string().into());
        }
    }
    if rebuild_master.is_some() {
        // FFmpeg does not copy per-stream metadata (such as `handler_name` track titles) onto
        // `-filter_complex` outputs by default; mapping each stream explicitly preserves all
        // track titles and keeps video metadata intact once manual stream mapping is enabled.
        args.extend(["-map_metadata:s:v:0", "0:s:v:0"].map(OsString::from));
        for i in 0..tracks.len() {
            args.push(format!("-map_metadata:s:a:{i}").into());
            args.push(format!("0:s:a:{i}").into());
        }
    }
    args.extend(["-movflags", "+faststart"].map(OsString::from));
    args.push(os(output));
    Ok(args)
}

/// The filter chain for audio track `i`, ending with `out_suffix` (for example `[a1]` or
/// `,asplit=2[a1][m1]`). `None` for `Keep`.
fn track_chain_into(
    i: usize,
    edit: &AudioEdit,
    out_suffix: &str,
) -> Result<Option<String>, FfmpegError> {
    let input = format!("[0:a:{i}]");
    let chain = match *edit {
        AudioEdit::Keep => return Ok(None),
        AudioEdit::Gain { db } => {
            if !db.is_finite() {
                return Err(bad_audio("gain must be a finite number of decibels"));
            }
            format!("{input}volume={db}dB{out_suffix}")
        }
        AudioEdit::Mute => format!("{input}volume=0{out_suffix}"),
        AudioEdit::Envelope { ref points } => {
            format!("{input}volume=volume='{}':eval=frame{out_suffix}", envelope_expr(points)?)
        }
        AudioEdit::Silence { start, end } => {
            let (a, b) = cut_times(start, end)?;
            // `\,` keeps the comma inside `between(...)` from ending the filter option.
            format!("{input}volume=0:enable='between(t\\,{a}\\,{b})'{out_suffix}")
        }
        AudioEdit::Remove { start, end } => {
            let (a, b) = cut_times(start, end)?;
            if start == Hns::ZERO {
                // Cutting from the start just drops the head, so no join is needed.
                format!("{input}atrim=start={b},asetpts=PTS-STARTPTS{out_suffix}")
            } else {
                // Split the track, keep the part before the cut and the part after it, and join.
                format!(
                    "{input}asplit=2[s{i}a][s{i}b];\
                     [s{i}a]atrim=end={a},asetpts=PTS-STARTPTS[p{i}a];\
                     [s{i}b]atrim=start={b},asetpts=PTS-STARTPTS[p{i}b];\
                     [p{i}a][p{i}b]concat=n=2:v=0:a=1{out_suffix}"
                )
            }
        }
    };
    Ok(Some(chain))
}

/// The `volume` filter that follows a volume line, for a live preview (`t` starts at 0).
pub fn envelope_filter(points: &[EnvelopePoint]) -> Result<String, FfmpegError> {
    Ok(format!("volume=volume='{}':eval=frame", envelope_expr(points)?))
}

/// The `volume` filter expression for a volume line: the gain (linear) at time `t`. The level in
/// decibels is a chain of `if(lt(t,..))` straight pieces, and silence is written as exactly 0.
/// Commas are escaped (`\,`) so they don't end the filter option.
fn envelope_expr(points: &[EnvelopePoint]) -> Result<String, FfmpegError> {
    if points.len() < 2 {
        return Err(bad_audio("a volume line needs at least two points"));
    }
    if points.iter().any(|p| !p.secs.is_finite() || !p.db.is_finite() || p.secs < 0.0)
        || points.windows(2).any(|w| w[1].secs <= w[0].secs)
    {
        return Err(bad_audio("volume line points must be finite and in time order"));
    }
    let last = points[points.len() - 1];
    let mut db = format!("{:.3}", last.db);
    for w in points.windows(2).rev() {
        let (a, b) = (w[0], w[1]);
        // A segment too short to print as a nonzero length would divide by zero (NaN gain).
        if format!("{:.6}", b.secs - a.secs).parse::<f64>().unwrap_or(0.0) <= 0.0 {
            continue;
        }
        db = format!(
            r"if(lt(t\,{:.6})\,{:.3}+({:.3})*(t-{:.6})/{:.6}\,{db})",
            b.secs,
            a.db,
            b.db - a.db,
            a.secs,
            b.secs - a.secs
        );
    }
    let first = points[0];
    let db = format!(r"if(lt(t\,{:.6})\,{:.3}\,{db})", first.secs, first.db);
    Ok(format!(r"if(lte({db}\,{SILENT_DB})\,0\,pow(10\,({db})/20))"))
}

/// Checks a cut range and formats both ends as ffmpeg seconds.
fn cut_times(start: Hns, end: Hns) -> Result<(String, String), FfmpegError> {
    if start < Hns::ZERO || end <= start {
        return Err(bad_audio("audio cut must start at or after zero and end after it"));
    }
    Ok((ffmpeg_time(start), ffmpeg_time(end)))
}

fn bad_audio(message: &str) -> FfmpegError {
    FfmpegError::Failed { stderr: message.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(args: &[OsString]) -> Vec<String> {
        args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[cfg(windows)]
    #[test]
    fn run_for_kills_the_process_once_stop_says_so() {
        // ~30 s of pings, unless `stop` ends it.
        let args = ["/c", "ping", "-n", "30", "127.0.0.1"].map(OsString::from);
        let started = Instant::now();
        let result = run_for(Path::new("cmd"), &args, None, Some(&|| true));
        assert!(matches!(result, Err(FfmpegError::Cancelled)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn thumbnail_takes_one_scaled_frame_and_ends_with_the_output() {
        let args = strs(&thumbnail_args(
            Path::new("in.mp4"),
            Hns::from_millis(500),
            192,
            Path::new("out.jpg"),
        ));
        assert!(args.contains(&"scale=192:-2".to_string()));
        let at = args.iter().position(|a| a == "-ss").unwrap();
        assert_eq!(args[at + 1], "0.5000000");
        assert!(args.windows(2).any(|w| w == ["-frames:v", "1"]));
        assert_eq!(args.last().map(String::as_str), Some("out.jpg"));
    }

    #[test]
    fn frames_are_raw_bgra_of_a_fixed_size_on_stdout() {
        let still =
            strs(&frames_args(Path::new("in.mp4"), Hns::from_millis(500), 640, 360, 24, Some(1)));
        assert!(still.windows(2).any(|w| w == ["-frames:v", "1"]));
        assert!(still.windows(2).any(|w| w == ["-pix_fmt", "bgra"]));
        assert!(still.iter().any(|a| a.contains("pad=640:360")));
        assert_eq!(still.last().map(String::as_str), Some("pipe:1"));
        let open = strs(&frames_args(Path::new("in.mp4"), Hns::ZERO, 640, 360, 24, None));
        assert!(!open.iter().any(|a| a == "-frames:v"));
    }

    #[test]
    fn ffmpeg_time_is_exact_to_the_tick() {
        assert_eq!(ffmpeg_time(Hns::from_millis(2_700)), "2.7000000");
        assert_eq!(ffmpeg_time(Hns(1)), "0.0000001");
        assert_eq!(ffmpeg_time(Hns(-5)), "0.0000000");
    }

    #[test]
    fn trim_is_a_stream_copy_with_duration_after_input() {
        let args = trim_args(
            Path::new("in.mp4"),
            Hns::from_millis(2_700),
            Hns::from_secs(5),
            Path::new("out.mp4"),
        )
        .unwrap();
        assert_eq!(
            strs(&args),
            [
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-n",
                "-ss",
                "2.7005000",
                "-i",
                "in.mp4",
                "-t",
                "2.3000000",
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c",
                "copy",
                "-avoid_negative_ts",
                "make_zero",
                "-movflags",
                "+faststart",
                "out.mp4",
            ]
        );
    }

    fn gap_spec() -> GapSpec {
        GapSpec {
            codec: Codec::Hevc,
            size: (1920, 1080),
            fps: (60, 1),
            audio_tracks: 2,
            audio_bitrate_bps: 160_000,
            audio_rate: 0,
            audio_channels: 0,
            duration: Hns::from_millis(2_500),
        }
    }

    #[test]
    fn a_gap_is_generated_black_and_silent_in_the_clips_format() {
        let args = strs(&gap_args(&gap_spec(), Path::new("gap.mp4")).unwrap());
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w == pair);
        assert!(has(["-i", "color=c=black:s=1920x1080:r=60"]));
        assert!(has(["-i", "anullsrc=r=48000:cl=stereo"]));
        // One picture, one silent track per audio track of the clips.
        assert!(has(["-map", "0:v:0"]));
        assert_eq!(args.windows(2).filter(|w| w == &["-map", "1:a:0"]).count(), 2);
        assert!(
            has(["-c:v", "libx265"]) && has(["-tag:v", "hvc1"]) && has(["-pix_fmt", "yuv420p"])
        );
        assert!(has(["-c:a", "aac"]) && has(["-b:a", "160000"]) && has(["-ar", "48000"]));
        assert!(has(["-t", "2.5000000"]));
        assert_eq!(args.last().unwrap(), "gap.mp4");
        // H.264 clips get an H.264 gap.
        let h264 = GapSpec { codec: Codec::H264, ..gap_spec() };
        assert!(strs(&gap_args(&h264, Path::new("g.mp4")).unwrap()).contains(&"libx264".into()));
    }

    #[test]
    fn a_gap_with_no_audio_tracks_has_no_audio_input_and_unknown_fps_reads_as_30() {
        let spec = GapSpec { audio_tracks: 0, fps: (0, 0), ..gap_spec() };
        let args = strs(&gap_args(&spec, Path::new("g.mp4")).unwrap());
        assert!(!args.iter().any(|a| a.starts_with("anullsrc")));
        assert!(!args.contains(&"-c:a".into()));
        assert!(args.contains(&"color=c=black:s=1920x1080:r=30".into()));
    }

    #[test]
    fn a_gap_refuses_nothing_to_make_and_av1() {
        let zero = GapSpec { duration: Hns::ZERO, ..gap_spec() };
        assert!(gap_args(&zero, Path::new("g.mp4")).is_err());
        let av1 = GapSpec { codec: Codec::Av1, ..gap_spec() };
        assert!(gap_args(&av1, Path::new("g.mp4")).is_err());
    }

    #[test]
    fn trim_refuses_an_empty_selection() {
        let err = trim_args(
            Path::new("in.mp4"),
            Hns::from_secs(3),
            Hns::from_secs(3),
            Path::new("o.mp4"),
        )
        .unwrap_err();
        assert!(matches!(err, FfmpegError::Failed { ref stderr } if stderr == "empty selection"));
    }

    #[test]
    fn concat_reads_the_list_and_copies_streams() {
        let args = concat_args(Path::new("list.txt"), Path::new("out.mp4"));
        assert_eq!(
            strs(&args),
            [
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-n",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
                "list.txt",
                "-map",
                "0",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "out.mp4",
            ]
        );
    }

    #[test]
    fn remux_copies_streams_with_faststart() {
        let args = remux_args(Path::new("in.mp4"), Path::new("out.mp4"));
        assert_eq!(
            strs(&args),
            [
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-n",
                "-i",
                "in.mp4",
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "out.mp4",
            ]
        );
    }

    const KEEP: AudioTrack = AudioTrack { edit: AudioEdit::Keep, bitrate_bps: 128_000 };

    #[test]
    fn audio_edit_copies_untouched_tracks_and_the_video() {
        let tracks =
            [KEEP, AudioTrack { edit: AudioEdit::Gain { db: -6.0 }, bitrate_bps: 160_000 }];
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("out.mp4"), &tracks).unwrap();
        assert_eq!(
            strs(&args),
            [
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-n",
                "-i",
                "in.mp4",
                "-filter_complex",
                "[0:a:1]volume=-6dB[a1]",
                "-map",
                "0:v:0",
                "-c:v",
                "copy",
                "-map",
                "0:a:0",
                "-c:a:0",
                "copy",
                "-map",
                "[a1]",
                "-c:a:1",
                "aac",
                "-b:a:1",
                "160000",
                "-movflags",
                "+faststart",
                "out.mp4",
            ]
        );
    }

    #[test]
    fn audio_edit_with_no_changes_has_no_filter_graph() {
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("o.mp4"), &[KEEP]).unwrap();
        let s = strs(&args);
        assert!(!s.contains(&"-filter_complex".to_string()));
        assert!(s.windows(2).any(|w| w == ["-c:a:0", "copy"]));
    }

    #[test]
    fn an_envelope_becomes_a_timed_volume_expression() {
        let points =
            vec![EnvelopePoint { secs: 0.0, db: 0.0 }, EnvelopePoint { secs: 2.0, db: -60.0 }];
        let tracks = [AudioTrack { edit: AudioEdit::Envelope { points }, bitrate_bps: 128_000 }];
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("o.mp4"), &tracks).unwrap();
        let chain = &strs(&args)[8];
        assert!(chain.starts_with("[0:a:0]volume=volume='if(lte("), "{chain}");
        assert!(chain.ends_with(":eval=frame[a0]"), "{chain}");
        assert!(
            chain.contains(r"if(lt(t\,2.000000)\,0.000+(-60.000)*(t-0.000000)/2.000000\,-60.000)")
        );
        let one = [EnvelopePoint { secs: 0.0, db: 0.0 }];
        assert!(envelope_expr(&one).is_err());
        let backwards =
            [EnvelopePoint { secs: 1.0, db: 0.0 }, EnvelopePoint { secs: 1.0, db: -3.0 }];
        assert!(envelope_expr(&backwards).is_err());
    }

    #[test]
    fn mute_silences_the_whole_track() {
        let tracks = [AudioTrack { edit: AudioEdit::Mute, bitrate_bps: 96_000 }];
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("o.mp4"), &tracks).unwrap();
        let s = strs(&args);
        assert_eq!(s[7], "-filter_complex");
        assert_eq!(s[8], "[0:a:0]volume=0[a0]");
        assert!(s.windows(2).any(|w| w == ["-b:a:0", "96000"]));
    }

    #[test]
    fn silence_uses_a_timed_volume_filter_with_escaped_commas() {
        let edit = AudioEdit::Silence { start: Hns::from_millis(2_500), end: Hns::from_secs(4) };
        let tracks = [AudioTrack { edit, bitrate_bps: 128_000 }];
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("o.mp4"), &tracks).unwrap();
        assert_eq!(
            strs(&args)[8],
            r"[0:a:0]volume=0:enable='between(t\,2.5000000\,4.0000000)'[a0]"
        );
    }

    #[test]
    fn remove_splits_joins_and_cuts_the_middle() {
        let edit = AudioEdit::Remove { start: Hns::from_secs(1), end: Hns::from_secs(2) };
        let tracks = [AudioTrack { edit, bitrate_bps: 128_000 }];
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("o.mp4"), &tracks).unwrap();
        assert_eq!(
            strs(&args)[8],
            "[0:a:0]asplit=2[s0a][s0b];[s0a]atrim=end=1.0000000,asetpts=PTS-STARTPTS[p0a];\
             [s0b]atrim=start=2.0000000,asetpts=PTS-STARTPTS[p0b];[p0a][p0b]concat=n=2:v=0:a=1[a0]"
        );
    }

    #[test]
    fn remove_from_zero_only_drops_the_head() {
        let edit = AudioEdit::Remove { start: Hns::ZERO, end: Hns::from_secs(2) };
        let tracks = [AudioTrack { edit, bitrate_bps: 128_000 }];
        let args = audio_edit_args(Path::new("in.mp4"), Path::new("o.mp4"), &tracks).unwrap();
        assert_eq!(strs(&args)[8], "[0:a:0]atrim=start=2.0000000,asetpts=PTS-STARTPTS[a0]");
    }

    #[test]
    fn audio_edit_refuses_bad_ranges_and_gains() {
        let bad_cut = AudioEdit::Silence { start: Hns::from_secs(3), end: Hns::from_secs(3) };
        let negative = AudioEdit::Remove { start: Hns(-1), end: Hns::from_secs(1) };
        let nan = AudioEdit::Gain { db: f64::NAN };
        for edit in [bad_cut, negative, nan] {
            let tracks = [AudioTrack { edit: edit.clone(), bitrate_bps: 128_000 }];
            assert!(audio_edit_args(Path::new("i"), Path::new("o"), &tracks).is_err(), "{edit:?}");
        }
    }

    fn filter_graph(args: &[String]) -> &str {
        let pos =
            args.iter().position(|a| a == "-filter_complex").expect("expected -filter_complex");
        &args[pos + 1]
    }

    #[test]
    fn rebuild_master_mixes_active_tracks_excludes_muted_and_copies_untouched() {
        let tracks = [
            KEEP,                                                                    // Master (replaced)
            KEEP, // Game (untouched -> stream copy + straight into mix)
            AudioTrack { edit: AudioEdit::Mute, bitrate_bps: 96_000 }, // Mic (muted -> dropped)
            AudioTrack { edit: AudioEdit::Gain { db: -6.0 }, bitrate_bps: 160_000 }, // Discord
        ];
        let args = strs(
            &audio_edit_args_rebuilding_master(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &tracks,
                192_000,
            )
            .unwrap(),
        );
        let graph = filter_graph(&args);
        assert_eq!(
            graph,
            "[0:a:2]volume=0[a2];\
             [0:a:3]volume=-6dB,asplit=2[a3][m3];\
             [0:a:1][m3]amix=inputs=2:normalize=0:duration=longest,\
             alimiter=limit=1:level=disabled[a0]"
        );
        // Muted track 2 must not enter amix.
        assert!(!graph.contains("[m2]"));
        assert!(!graph.contains("[a2]amix"));
        // Video stays stream-copy.
        assert!(args.windows(4).any(|w| w == ["-map", "0:v:0", "-c:v", "copy"]));
        // Track 0 (rebuilt Master) re-encoded at master_bitrate_bps.
        assert!(
            args.windows(6).any(|w| w == ["-map", "[a0]", "-c:a:0", "aac", "-b:a:0", "192000"])
        );
        // Track 1 (Game, Keep) stays stream-copied.
        assert!(args.windows(4).any(|w| w == ["-map", "0:a:1", "-c:a:1", "copy"]));
        // Tracks 2 and 3 keep their own re-encoded streams.
        assert!(args.windows(6).any(|w| w == ["-map", "[a2]", "-c:a:2", "aac", "-b:a:2", "96000"]));
        assert!(
            args.windows(6).any(|w| w == ["-map", "[a3]", "-c:a:3", "aac", "-b:a:3", "160000"])
        );
        // Stream metadata (`handler_name` titles) preserved for video and every audio track.
        assert!(args.windows(2).any(|w| w == ["-map_metadata:s:v:0", "0:s:v:0"]));
        for i in 0..tracks.len() {
            let out_spec = format!("-map_metadata:s:a:{i}");
            let in_spec = format!("0:s:a:{i}");
            assert!(args.windows(2).any(|w| w == [out_spec.as_str(), in_spec.as_str()]));
        }
    }

    #[test]
    fn rebuild_master_with_single_edited_source_track_skips_amix() {
        let edit = AudioEdit::Silence { start: Hns::from_secs(1), end: Hns::from_secs(2) };
        let tracks = [KEEP, AudioTrack { edit, bitrate_bps: 160_000 }];
        let args = strs(
            &audio_edit_args_rebuilding_master(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &tracks,
                192_000,
            )
            .unwrap(),
        );
        let graph = filter_graph(&args);
        assert!(!graph.contains("amix"), "{graph}");
        assert_eq!(
            graph,
            r"[0:a:1]volume=0:enable='between(t\,1.0000000\,2.0000000)',asplit=2[a1][a0]"
        );
        assert!(
            args.windows(6).any(|w| w == ["-map", "[a0]", "-c:a:0", "aac", "-b:a:0", "192000"])
        );
        assert!(
            args.windows(6).any(|w| w == ["-map", "[a1]", "-c:a:1", "aac", "-b:a:1", "160000"])
        );
    }

    #[test]
    fn rebuild_master_with_single_surviving_keep_track_skips_amix_and_copies_track() {
        let tracks = [
            KEEP,
            KEEP, // Game (only surviving track)
            AudioTrack { edit: AudioEdit::Mute, bitrate_bps: 96_000 }, // Mic (muted)
        ];
        let args = strs(
            &audio_edit_args_rebuilding_master(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &tracks,
                192_000,
            )
            .unwrap(),
        );
        let graph = filter_graph(&args);
        assert!(!graph.contains("amix"), "{graph}");
        assert_eq!(graph, "[0:a:2]volume=0[a2];[0:a:1]anull[a0]");
        assert!(
            args.windows(6).any(|w| w == ["-map", "[a0]", "-c:a:0", "aac", "-b:a:0", "192000"])
        );
        assert!(args.windows(4).any(|w| w == ["-map", "0:a:1", "-c:a:1", "copy"]));
        assert!(args.windows(6).any(|w| w == ["-map", "[a2]", "-c:a:2", "aac", "-b:a:2", "96000"]));
    }

    #[test]
    fn rebuild_master_with_all_source_tracks_muted_silences_original_master() {
        let tracks = [
            KEEP,
            AudioTrack { edit: AudioEdit::Mute, bitrate_bps: 128_000 },
            AudioTrack { edit: AudioEdit::Mute, bitrate_bps: 96_000 },
        ];
        let args = strs(
            &audio_edit_args_rebuilding_master(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &tracks,
                192_000,
            )
            .unwrap(),
        );
        let graph = filter_graph(&args);
        assert!(!graph.contains("amix"), "{graph}");
        assert_eq!(graph, "[0:a:1]volume=0[a1];[0:a:2]volume=0[a2];[0:a:0]volume=0[a0]");
        assert!(
            args.windows(6).any(|w| w == ["-map", "[a0]", "-c:a:0", "aac", "-b:a:0", "192000"])
        );
    }

    #[test]
    fn rebuild_master_with_one_or_zero_tracks_matches_audio_edit_args() {
        let one_keep = [KEEP];
        assert_eq!(
            audio_edit_args_rebuilding_master(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &one_keep,
                192_000
            )
            .unwrap(),
            audio_edit_args(Path::new("in.mp4"), Path::new("out.mp4"), &one_keep).unwrap()
        );
        let one_edited = [AudioTrack { edit: AudioEdit::Gain { db: -3.0 }, bitrate_bps: 128_000 }];
        assert_eq!(
            audio_edit_args_rebuilding_master(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &one_edited,
                192_000
            )
            .unwrap(),
            audio_edit_args(Path::new("in.mp4"), Path::new("out.mp4"), &one_edited).unwrap()
        );
    }

    #[test]
    fn rebuild_master_rejects_bad_source_edits() {
        let tracks =
            [KEEP, AudioTrack { edit: AudioEdit::Gain { db: f64::NAN }, bitrate_bps: 128_000 }];
        assert!(
            audio_edit_args_rebuilding_master(Path::new("i"), Path::new("o"), &tracks, 192_000)
                .is_err()
        );
    }

    #[test]
    fn option_and_protocol_like_paths_are_made_plain_files() {
        assert_eq!(input_arg(Path::new("-y.mp4")), OsString::from("./-y.mp4"));
        assert_eq!(input_arg(Path::new("concat:a|b")), OsString::from("./concat:a|b"));
        assert_eq!(input_arg(Path::new("clip.mp4")), OsString::from("clip.mp4"));
    }

    #[test]
    fn concat_line_escapes_single_quotes() {
        assert_eq!(concat_line(Path::new(r"C:\clips\a.mp4")), r"file 'C:\clips\a.mp4'");
        assert_eq!(concat_line(Path::new("it's.mp4")), r"file 'it'\''s.mp4'");
    }

    /// Canned `stream_args` output in ffprobe's real order (`codec_name` first in each block):
    /// an audio track first, then video, then another audio track, then the format.
    const STREAMS: &str = "\
codec_name=aac
codec_type=audio
sample_rate=48000
channels=2
avg_frame_rate=0/0
codec_name=h264
codec_type=video
width=1920
height=1080
avg_frame_rate=60/1
codec_name=aac
codec_type=audio
avg_frame_rate=0/0
duration=12.500000
start_time=0.250000
";

    #[test]
    fn parse_streams_reads_the_first_video_and_the_container() {
        let (stream, duration, start) = parse_streams(STREAMS).unwrap();
        assert_eq!(stream.codec, Codec::H264);
        assert_eq!(stream.size, (1920, 1080));
        assert_eq!(stream.fps, (60, 1));
        assert_eq!((stream.audio_rate, stream.audio_channels), (48_000, 2));
        assert_eq!(stream.audio_tracks, 2);
        assert_eq!(duration, Hns::from_millis(12_500));
        assert_eq!(start, Hns::from_millis(250));
    }

    #[test]
    fn audio_spans_pair_each_start_with_its_duration() {
        let text = "start_time=0.020904\nduration=2.132904\nstart_time=N/A\nduration=1.0\n";
        let spans = parse_audio_spans(text);
        assert_eq!(spans[0], Some((Hns::from_secs_f64(0.020904), Hns::from_secs_f64(2.132904))));
        assert_eq!(spans[1], None);
    }

    #[test]
    fn audio_track_names_come_from_the_handler_tags() {
        let text = [
            "codec_name=h264",
            "codec_type=video",
            "codec_name=aac",
            "codec_type=audio",
            "TAG:handler_name=Master",
            "codec_name=aac",
            "codec_type=audio",
            "TAG:handler_name=SoundHandler",
            "codec_name=aac",
            "codec_type=audio",
            "TAG:handler_name=Spotify",
            "duration=5.0",
        ]
        .join(
            "
",
        );
        assert_eq!(parse_audio_names(&text), ["Master", "", "Spotify"]);
    }

    #[test]
    fn parse_streams_rejects_unsupported_codecs_and_missing_video() {
        let vp9 = STREAMS.replace("h264", "vp9");
        assert_eq!(parse_streams(&vp9).unwrap_err(), "unsupported video codec vp9");
        let audio_only = "codec_name=aac\ncodec_type=audio\nduration=1.0\nstart_time=0.0\n";
        assert_eq!(parse_streams(audio_only).unwrap_err(), "no video stream");
    }

    #[test]
    fn parse_rate_keeps_ntsc_apart_from_whole_rates_and_rejects_unknown() {
        assert_eq!(parse_rate("60/1"), Some((60, 1)));
        assert_eq!(parse_rate("120/2"), Some((60, 1)));
        assert_eq!(parse_rate("60000/1001"), Some((60_000, 1001)));
        assert_eq!(parse_rate("0/0"), None);
    }

    #[test]
    fn parse_streams_rejects_bad_durations() {
        for bad in ["0.000000", "-1.0", "NaN", "inf"] {
            let text = STREAMS.replace("12.500000", bad);
            assert!(parse_streams(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_copy_trim_seeks_just_past_the_keyframe_but_not_at_zero() {
        let seek = |start| {
            let args = strs(
                &trim_args(Path::new("i.mp4"), start, Hns::from_secs(9), Path::new("o.mp4"))
                    .unwrap(),
            );
            args[args.iter().position(|a| a == "-ss").unwrap() + 1].clone()
        };
        assert_eq!(seek(Hns::from_secs(2)), "2.0005000");
        assert_eq!(seek(Hns::ZERO), "0.0000000");
    }

    #[test]
    fn a_volume_line_skips_segments_too_short_to_print() {
        let pts = [
            EnvelopePoint { secs: 1.0, db: 0.0 },
            EnvelopePoint { secs: 1.000_000_01, db: -6.0 },
            EnvelopePoint { secs: 3.0, db: -12.0 },
        ];
        let expr = envelope_expr(&pts).unwrap();
        assert!(!expr.contains("/0.000000"), "{expr}");
    }

    #[test]
    fn a_gap_takes_the_clips_ntsc_rate_and_audio_format() {
        let spec =
            GapSpec { fps: (60_000, 1001), audio_rate: 44_100, audio_channels: 1, ..gap_spec() };
        let args = strs(&gap_args(&spec, Path::new("g.mp4")).unwrap());
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w == pair);
        assert!(has(["-i", "color=c=black:s=1920x1080:r=60000/1001"]));
        assert!(has(["-i", "anullsrc=r=44100:cl=stereo"]));
        assert!(has(["-ar", "44100"]) && has(["-ac", "1"]));
    }

    #[test]
    fn keyframes_are_relative_to_the_start_time_and_sorted() {
        // Packets arrive in decode order; only the `K` ones count, and the 0.25 s start is removed.
        let packets = "1.250000,K__\n1.500000,___\n0.250000,K_\n2.250000,K__\n";
        let keys = parse_keyframes(packets, Hns::from_millis(250));
        assert_eq!(keys, [Hns::ZERO, Hns::from_secs(1), Hns::from_secs(2)]);
    }

    #[test]
    fn f32_samples_decodes_little_endian_and_drops_a_partial_tail() {
        let mut bytes = Vec::new();
        bytes.extend(0.5_f32.to_le_bytes());
        bytes.extend((-0.25_f32).to_le_bytes());
        bytes.push(0xff);
        assert_eq!(f32_samples(&bytes), [0.5, -0.25]);
    }

    #[test]
    fn locate_refuses_a_missing_configured_path() {
        let missing = std::env::temp_dir().join("zc-no-such-ffmpeg-for-tests.exe");
        assert!(matches!(Ffmpeg::locate(Some(&missing)), Err(FfmpegError::NotFound)));
    }

    #[test]
    fn locate_accepts_a_configured_file() {
        let path = std::env::temp_dir().join(format!("zc-fake-ffmpeg-{}.exe", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let found = Ffmpeg::locate(Some(&path));
        let _ = std::fs::remove_file(&path);
        assert_eq!(found.unwrap().exe, path);
    }

    #[test]
    fn progress_parser_reads_out_time_us_and_ignores_other_lines() {
        assert_eq!(parse_progress_out_time_us("out_time_us=1500000"), Some(Hns::from_millis(1500)));
        assert_eq!(parse_progress_out_time_us("out_time_us=0\n"), Some(Hns::ZERO));
        assert_eq!(parse_progress_out_time_us("out_time_us=N/A"), None);
        assert_eq!(parse_progress_out_time_us("out_time_us=-500"), None);
        assert_eq!(parse_progress_out_time_us("frame=120"), None);
        assert_eq!(parse_progress_out_time_us("progress=continue"), None);
    }

    #[test]
    fn with_progress_args_prepends_nostats_and_pipe_progress() {
        let raw = remux_args(Path::new("in.mp4"), Path::new("out.mp4"));
        let args = strs(&with_progress_args(raw));
        assert_eq!(&args[..3], ["-nostats", "-progress", "pipe:1"]);
        assert_eq!(args.last().map(String::as_str), Some("out.mp4"));
    }

    #[test]
    fn cancel_token_tracks_cancellation_state() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn preview_scale_caps_at_720p_without_upscaling_and_stays_even() {
        assert_eq!(preview_scale_dimensions(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(preview_scale_dimensions(2560, 1440, 1280, 720), (1280, 720));
        assert_eq!(preview_scale_dimensions(3840, 2160, 1280, 720), (1280, 720));
        assert_eq!(preview_scale_dimensions(2560, 1080, 1280, 720), (1280, 540));
        assert_eq!(preview_scale_dimensions(800, 600, 1280, 720), (800, 600));
        assert_eq!(preview_scale_dimensions(720, 1280, 1280, 720), (404, 720));
        assert_eq!(preview_scale_dimensions(0, 0, 1280, 720), (1280, 720));
    }

    #[test]
    fn preview_frames_args_uses_fast_bilinear_and_accurate_seek() {
        let (args_1080, w, h) =
            preview_frames_args(Path::new("in.mp4"), Hns::from_secs(2), (1920, 1080), 60, None);
        let s = strs(&args_1080);
        assert_eq!((w, h), (1280, 720));
        assert!(s.contains(&"-accurate_seek".to_owned()));
        assert!(s.windows(2).any(|w| w == ["-ss", "2.0000000"]));
        assert!(s.iter().any(|a| a.contains("fast_bilinear")));
        assert!(s.iter().any(|a| a.contains("scale='min(1280,iw)':-2:flags=fast_bilinear")));
    }
}

#[cfg(test)]
mod shim_tests {
    use super::*;

    #[test]
    fn reads_the_target_from_shimgen_help() {
        let help = " Target: 'C:\\choco\\lib\\ffmpeg\\bin\\ffmpeg.exe'\n Target exists: 'True'\n";
        assert_eq!(
            parse_shimgen_target(help),
            Some(PathBuf::from(r"C:\choco\lib\ffmpeg\bin\ffmpeg.exe"))
        );
        assert_eq!(parse_shimgen_target("ffmpeg version 7.1"), None);
    }
}
