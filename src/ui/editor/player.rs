//! The editor's player: decodes the timeline's pieces with ffmpeg into raw frames and shows them
//! in step with a clock. Sound is played in-process through WASAPI ([`PcmPlayer`]).
//!
//! One ffmpeg video decoder runs at a time. Each unmuted audio track is decoded by `ffmpeg` to raw
//! `f32le` stereo PCM, mixed in Rust via [`mix_audio_chunk`] (applying per-track mute, gain,
//! volume envelopes, silence ranges and limiting), scaled by the preview's master volume (see
//! [`scale_pcm_chunk`]) and written to the piece's [`PcmPlayer`]. Every piece takes this path, so
//! the volume can change while it plays. A gap piece has no decoder and no sound: the picture is
//! black and the wall clock runs on.
//!
//! One clock: while a piece has sound, the picture follows what the audio device has played
//! (`played() * rate` is source time, because `atempo` already stretched the PCM), and holds its
//! first frame until the device starts, so sound and picture can't drift or start apart. A piece
//! with no sound (a gap, muted tracks, a file without audio, or a device that failed or never
//! started) runs on the wall clock instead.
//!
//! Seeking, pausing or moving on to the next piece stops the audio device and kills every decoder
//! on a background thread so pausing never stalls the UI and never leaves background decode
//! running.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui::RenderImage;
use image::{Frame, Rgba, RgbaImage};
use zc_audio::{PCM_CHANNELS, PCM_RATE, PcmPlayer};
use zc_core::Hns;
use zc_editor::ffmpeg::{
    EnvelopePoint, Ffmpeg, SILENT_DB, ffmpeg_time, frames_args, preview_frames_args, thumb_args,
};

/// Default preview frame dimensions (max 720p): cuts pipe bandwidth >2x vs 1080p while keeping
/// crisp editorial playback. Export always runs at the source clip's native full resolution.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FPS: u32 = 60;
/// Frames that may wait between the reader thread and the screen.
const BACKLOG: usize = 6;

/// Sample rate and channel count used by the multi-track PCM mixer (`48 kHz` stereo `f32le`).
pub const MIX_SAMPLE_RATE: u32 = PCM_RATE;
/// Stereo channels for the multi-track PCM mixer.
pub const MIX_CHANNELS: usize = PCM_CHANNELS;
/// Audio frames processed per mixer iteration (~21 ms at 48 kHz: low latency, small buffers).
const MIX_CHUNK_FRAMES: usize = 1024;

/// How long the picture waits for the audio device to start before it gives up on the sound.
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(3);

/// The size of the black picture a gap shows. It is stretched to fit, so only the aspect matters.
const BLACK_SIZE: (u32, u32) = (16, 9);

pub(crate) use crate::ui::audio_util::{clamp_volume, step_volume, volume_gain, volume_icon};

/// Scales interleaved samples in place, ramping the gain in a straight line from `start` to `end`
/// across the chunk's frames, so a change of volume never clicks.
pub fn scale_pcm_chunk(samples: &mut [f32], start: f32, end: f32, channels: usize) {
    let frames = samples.len() / channels.max(1);
    if frames == 0 {
        return;
    }
    if start == end {
        if end != 1.0 {
            samples.iter_mut().for_each(|s| *s *= end);
        }
        return;
    }
    for (f, frame) in samples.chunks_exact_mut(channels).enumerate() {
        let gain = start + (end - start) * (f + 1) as f32 / frames as f32;
        frame.iter_mut().for_each(|s| *s *= gain);
    }
}

/// Maximum number of per-track slots in [`LiveMixState`].
pub const MAX_LIVE_TRACKS: usize = 32;

/// Lock-free atomic state for one audio track in the live mixer.
pub struct LiveTrackMix {
    mute: AtomicBool,
    gain_db_bits: AtomicU32,
}

impl Default for LiveTrackMix {
    fn default() -> Self {
        Self { mute: AtomicBool::new(false), gain_db_bits: AtomicU32::new(0.0_f32.to_bits()) }
    }
}

/// Lock-free shared mixer state read on every audio chunk by the preview PCM mixer thread, so
/// toggling Mute, Solo, Track Gain, or Preview Volume never restarts `ffmpeg` or WASAPI.
pub struct LiveMixState {
    enabled: AtomicBool,
    preview_gain: AtomicU32,
    solo: AtomicI32,
    tracks: [LiveTrackMix; MAX_LIVE_TRACKS],
}

impl Default for LiveMixState {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            preview_gain: AtomicU32::new(1.0_f32.to_bits()),
            solo: AtomicI32::new(-1),
            tracks: std::array::from_fn(|_| LiveTrackMix::default()),
        }
    }
}

/// Plain-value snapshot of [`LiveMixState`] captured once per audio chunk.
#[derive(Clone, Debug)]
pub struct LiveMixSnapshot {
    pub preview_gain: f32,
    pub solo: Option<usize>,
    pub track_mute: [bool; MAX_LIVE_TRACKS],
    pub track_gain_db: [f64; MAX_LIVE_TRACKS],
}

impl Default for LiveMixSnapshot {
    fn default() -> Self {
        Self {
            preview_gain: 1.0,
            solo: None,
            track_mute: [false; MAX_LIVE_TRACKS],
            track_gain_db: [0.0; MAX_LIVE_TRACKS],
        }
    }
}

impl LiveMixState {
    /// Enables live-mix mode (used by the multi-track editor; `VideoPlayerView` leaves it off).
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
    }

    /// Returns whether live-mix mode is active.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Sets the preview monitor's linear volume multiplier (`0.0..=1.0`).
    pub fn set_preview_gain(&self, gain: f32) {
        self.preview_gain.store(gain.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Reads the current preview monitor linear gain.
    #[must_use]
    pub fn preview_gain(&self) -> f32 {
        f32::from_bits(self.preview_gain.load(Ordering::Relaxed))
    }

    /// Sets the soloed track index (`None` = all unmuted tracks).
    pub fn set_solo(&self, solo: Option<usize>) {
        let val = solo.and_then(|s| i32::try_from(s).ok()).unwrap_or(-1);
        self.solo.store(val, Ordering::Release);
    }

    /// Updates track `t`'s mute and gain in dB atomically.
    pub fn set_track(&self, t: usize, mute: bool, gain_db: f64) {
        if let Some(slot) = self.tracks.get(t) {
            slot.mute.store(mute, Ordering::Release);
            let db = if gain_db.is_finite() { gain_db as f32 } else { 0.0 };
            slot.gain_db_bits.store(db.to_bits(), Ordering::Release);
        }
    }

    /// Captures a consistent per-chunk snapshot without locks or allocations.
    #[must_use]
    pub fn snapshot(&self) -> LiveMixSnapshot {
        let preview_gain = self.preview_gain();
        let solo_raw = self.solo.load(Ordering::Acquire);
        let solo = usize::try_from(solo_raw).ok();
        let mut track_mute = [false; MAX_LIVE_TRACKS];
        let mut track_gain_db = [0.0_f64; MAX_LIVE_TRACKS];
        for (idx, slot) in self.tracks.iter().enumerate() {
            track_mute[idx] = slot.mute.load(Ordering::Acquire);
            let db = f64::from(f32::from_bits(slot.gain_db_bits.load(Ordering::Relaxed)));
            track_gain_db[idx] = if db.is_finite() { db } else { 0.0 };
        }
        LiveMixSnapshot { preview_gain, solo, track_mute, track_gain_db }
    }
}

/// The preview's master gain, shared with the audio mixer thread. Starts at unity (1.0).
#[derive(Clone)]
pub struct MasterGain(Arc<AtomicU32>);

impl Default for MasterGain {
    fn default() -> Self {
        Self(Arc::new(AtomicU32::new(1.0_f32.to_bits())))
    }
}

impl MasterGain {
    /// Sets the gain; the mixer picks it up on its next chunk.
    pub fn set(&self, gain: f32) {
        self.0.store(gain.to_bits(), Ordering::Relaxed);
    }

    fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// What to hear for one audio track while a piece plays.
#[derive(Clone, Debug, PartialEq)]
pub struct Sound {
    /// Which audio track of the file (`0` is Master, `1..` are individual tracks).
    pub track: usize,
    /// When `true`, this track is muted and excluded from the mix.
    pub mute: bool,
    /// Flat gain in decibels when `line` is `None`.
    pub gain_db: f64,
    /// A volume line, counted from where the piece starts playing. It replaces `gain_db`.
    pub line: Option<Vec<EnvelopePoint>>,
    /// Explicit `[start, end)` silence ranges relative to where the piece starts playing.
    pub silence_ranges: Vec<(Hns, Hns)>,
}

impl Sound {
    /// Convenience constructor for a single unmuted track with optional gain and volume envelope.
    #[must_use]
    pub fn track(track: usize, gain_db: f64, line: Option<Vec<EnvelopePoint>>) -> Self {
        Self { track, mute: false, gain_db, line, silence_ranges: Vec::new() }
    }
}

/// One piece to play: `[from, to)` of a file, with the audio tracks to mix and an optional solo
/// track index (matching [`Sound::track`]).
#[derive(Clone, Debug)]
pub struct Item {
    /// Path to the media file.
    pub path: PathBuf,
    /// Start position in the source file.
    pub from: Hns,
    /// End position in the source file.
    pub to: Hns,
    /// Candidate audio tracks for this piece.
    pub sounds: Vec<Sound>,
    /// When `Some(track_id)`, only the entry with `sound.track == track_id` plays (solo).
    pub solo: Option<usize>,
}

impl Item {
    /// A black, silent gap `from..to` long: no file (an empty path), nothing decoded, only the
    /// clock runs. (Marked by the path so the other player, which builds items by hand, is
    /// untouched.)
    #[must_use]
    pub fn gap(from: Hns, to: Hns) -> Self {
        Self { path: PathBuf::new(), from, to, sounds: Vec::new(), solo: None }
    }

    fn is_gap(&self) -> bool {
        self.path.as_os_str().is_empty()
    }
}

/// Decides whether playback should pause when window activation changes, and remembers whether
/// playback was active when the window lost focus.
///
/// Losing OS focus while playing sets `*paused_on_blur = true` and returns `true` (caller must
/// pause). Regaining focus never auto-resumes (returns `false`).
#[must_use]
pub fn pause_on_focus_loss(
    was_playing: bool,
    window_active: bool,
    paused_on_blur: &mut bool,
) -> bool {
    if !window_active && was_playing {
        *paused_on_blur = true;
        true
    } else {
        false
    }
}

/// Picks which tracks from `sounds` are audible given `solo`:
/// - `solo == Some(id)`: only the matching track (if unmuted).
/// - `solo == None`: every unmuted track.
#[must_use]
pub fn active_sounds(sounds: &[Sound], solo: Option<usize>) -> Vec<Sound> {
    sounds.iter().filter(|s| !s.mute && solo.is_none_or(|id| s.track == id)).cloned().collect()
}

/// Evaluates the linear gain multiplier for `sound` at `time_secs` seconds into playback,
/// adding `db_offset` (from the live track mixer) to non-silent levels.
///
/// Respects `mute`, explicit `silence_ranges`, and envelope dips at or below [`SILENT_DB`]
/// (all returning exact `0.0`).
#[must_use]
pub fn sound_gain_at_with_offset(sound: &Sound, time_secs: f64, db_offset: f64) -> f32 {
    if sound.mute || !time_secs.is_finite() {
        return 0.0;
    }
    let t_hns = Hns::from_secs_f64(time_secs.max(0.0));
    if sound.silence_ranges.iter().any(|&(start, end)| t_hns >= start && t_hns < end) {
        return 0.0;
    }
    let base_db = match sound.line.as_deref() {
        Some(points) if !points.is_empty() => eval_envelope_db(points, time_secs),
        _ => sound.gain_db,
    };
    if !base_db.is_finite() || base_db <= SILENT_DB {
        return 0.0;
    }
    let db = (base_db + db_offset).clamp(SILENT_DB, 12.0);
    if db <= SILENT_DB {
        return 0.0;
    }
    10.0_f64.powf(db / 20.0) as f32
}

/// Evaluates the linear gain multiplier for `sound` at `time_secs` seconds into playback.
#[must_use]
pub fn sound_gain_at(sound: &Sound, time_secs: f64) -> f32 {
    sound_gain_at_with_offset(sound, time_secs, 0.0)
}

/// Piecewise-linear interpolation of an envelope in dB, flat before the first point and after
/// the last (matching `TrackEdit::db_at` and `zc_editor::ffmpeg::envelope_expr`).
fn eval_envelope_db(points: &[EnvelopePoint], time_secs: f64) -> f64 {
    if time_secs <= points[0].secs {
        return points[0].db;
    }
    for w in points.windows(2) {
        if time_secs <= w[1].secs {
            let dt = w[1].secs - w[0].secs;
            if dt <= 0.0 {
                return w[1].db;
            }
            let frac = (time_secs - w[0].secs) / dt;
            return w[0].db + (w[1].db - w[0].db) * frac;
        }
    }
    points[points.len() - 1].db
}

/// Clamps a summed sample into `[-1.0, 1.0]` and guards against non-finite samples.
///
/// Leaves audio below 0 dBFS untouched so unity-gain tracks keep exact levels, while preventing
/// clipping above full scale when multiple tracks sum together.
#[must_use]
pub fn limit_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 }
}

/// Mixes interleaved PCM streams into `out` (zero allocations).
///
/// Each entry in `tracks` pairs with the corresponding slice in `streams` (interleaved with
/// `channels` samples per frame). Respects `solo` (plays only the matching `track`), `mute`
/// (excluded), `gain_db`, volume `line` envelopes, and `silence_ranges`. Summed samples are
/// clamped to `[-1.0, 1.0]` via [`limit_sample`].
pub fn mix_audio_chunk(
    tracks: &[Sound],
    streams: &[&[f32]],
    solo: Option<usize>,
    start_frame: u64,
    sample_rate: u32,
    channels: usize,
    out: &mut [f32],
) {
    out.fill(0.0);
    if channels == 0 || sample_rate == 0 || out.is_empty() {
        return;
    }
    let frames = out.len() / channels;
    let inv_rate = 1.0 / f64::from(sample_rate);
    for (track, pcm) in tracks.iter().zip(streams.iter()) {
        if track.mute || solo.is_some_and(|id| track.track != id) {
            continue;
        }
        let avail_frames = (pcm.len() / channels).min(frames);
        for f in 0..avail_frames {
            let time_secs = (start_frame + f as u64) as f64 * inv_rate;
            let gain = sound_gain_at(track, time_secs);
            if gain == 0.0 {
                continue;
            }
            let base = f * channels;
            for ch in 0..channels {
                out[base + ch] += pcm[base + ch] * gain;
            }
        }
    }
    for sample in out.iter_mut() {
        *sample = limit_sample(*sample);
    }
}

/// Mixes interleaved PCM streams into `out` using lock-free [`LiveMixSnapshot`] settings
/// (per-track mute/gain + solo), smoothly ramping per-track gain changes over up to 128 frames
/// (~2.7 ms at 48 kHz) so toggling Mute, Solo, or Track Gain never clicks.
#[expect(clippy::too_many_arguments, reason = "hot-path chunk mixer avoiding allocations")]
pub fn mix_audio_chunk_live(
    tracks: &[Sound],
    streams: &[&[f32]],
    item_solo: Option<usize>,
    live: &LiveMixSnapshot,
    prev_gains: &mut [f32],
    start_frame: u64,
    sample_rate: u32,
    channels: usize,
    out: &mut [f32],
) {
    out.fill(0.0);
    if channels == 0 || sample_rate == 0 || out.is_empty() {
        return;
    }
    let frames = out.len() / channels;
    let inv_rate = 1.0 / f64::from(sample_rate);
    let solo = if live.solo.is_some() { live.solo } else { item_solo };
    let ramp_frames = frames.min(128);

    for (idx, (track, pcm)) in tracks.iter().zip(streams.iter()).enumerate() {
        let track_muted = track.mute
            || live.track_mute.get(track.track).copied().unwrap_or(false)
            || solo.is_some_and(|id| track.track != id);
        let db_offset = live.track_gain_db.get(track.track).copied().unwrap_or(0.0);
        let avail_frames = (pcm.len() / channels).min(frames);
        if avail_frames == 0 {
            continue;
        }
        let prev = prev_gains.get(idx).copied().unwrap_or(0.0);
        let mut last_gain = prev;
        let is_flat = track.line.is_none() && track.silence_ranges.is_empty();
        if is_flat {
            let target = if track_muted {
                0.0
            } else {
                sound_gain_at_with_offset(track, start_frame as f64 * inv_rate, db_offset)
            };
            last_gain = target;
            if prev == 0.0 && target == 0.0 {
                if let Some(slot) = prev_gains.get_mut(idx) {
                    *slot = 0.0;
                }
                continue;
            }
            for f in 0..avail_frames {
                let gain = if f < ramp_frames && prev != target {
                    prev + (target - prev) * (f + 1) as f32 / ramp_frames as f32
                } else {
                    target
                };
                if gain != 0.0 {
                    let base = f * channels;
                    for ch in 0..channels {
                        out[base + ch] += pcm[base + ch] * gain;
                    }
                }
            }
        } else {
            for f in 0..avail_frames {
                let time_secs = (start_frame + f as u64) as f64 * inv_rate;
                let target = if track_muted {
                    0.0
                } else {
                    sound_gain_at_with_offset(track, time_secs, db_offset)
                };
                let gain = if f < ramp_frames {
                    prev + (target - prev) * (f + 1) as f32 / ramp_frames as f32
                } else {
                    target
                };
                last_gain = target;
                if gain != 0.0 {
                    let base = f * channels;
                    for ch in 0..channels {
                        out[base + ch] += pcm[base + ch] * gain;
                    }
                }
            }
        }
        if let Some(slot) = prev_gains.get_mut(idx) {
            *slot = last_gain;
        }
    }
    for sample in out.iter_mut() {
        *sample = limit_sample(*sample);
    }
}

/// One small picture of `path` at `at`, `w` x `h` pixels, for the timeline's thumbnails. `None`
/// when ffmpeg can't make it.
pub fn still(ffmpeg: &Ffmpeg, path: &Path, at: Hns, w: u32, h: u32) -> Option<Arc<RenderImage>> {
    let mut cmd = Command::new(&ffmpeg.exe);
    cmd.args(thumb_args(path, at, w, h)).stdin(Stdio::null()).stderr(Stdio::null());
    no_window(&mut cmd);
    let out = cmd.output().ok()?;
    let buffer = RgbaImage::from_raw(w, h, out.stdout)?;
    Some(Arc::new(RenderImage::new(vec![Frame::new(buffer)])))
}

/// The picture of a gap.
fn black_frame() -> Arc<RenderImage> {
    let black = RgbaImage::from_pixel(BLACK_SIZE.0, BLACK_SIZE.1, Rgba([0, 0, 0, 255]));
    Arc::new(RenderImage::new(vec![Frame::new(black)]))
}

/// Background work handled sequentially by the single persistent process/audio reaper thread.
enum ReapTask {
    Child(Child),
    Audio { pcm: Option<PcmPlayer>, decoders: Vec<Child> },
}

/// Returns the channel to the single persistent reaper thread, spawning it lazily once.
/// Using one long-lived thread instead of spawning per-drop avoids thread storms while scrubbing.
fn reaper_tx() -> Option<&'static Sender<ReapTask>> {
    static REAPER: OnceLock<Option<Sender<ReapTask>>> = OnceLock::new();
    REAPER
        .get_or_init(|| {
            let (tx, rx) = channel::<ReapTask>();
            match std::thread::Builder::new().name("zc-proc-reaper".into()).spawn(move || {
                while let Ok(task) = rx.recv() {
                    match task {
                        ReapTask::Child(mut child) => {
                            let _ = child.wait();
                        }
                        ReapTask::Audio { pcm, mut decoders } => {
                            // Dropping the player stops the WASAPI device and joins its thread.
                            drop(pcm);
                            for dec in &mut decoders {
                                let _ = dec.wait();
                            }
                        }
                    }
                }
            }) {
                Ok(_) => Some(tx),
                Err(error) => {
                    tracing::warn!(%error, "could not spawn process reaper thread");
                    None
                }
            }
        })
        .as_ref()
}

/// Kills `child` immediately and hands it to the persistent reaper thread to `wait()`.
fn reap_child(mut child: Child) {
    let _ = child.kill();
    if let Some(tx) = reaper_tx() {
        if let Err(err) = tx.send(ReapTask::Child(child))
            && let ReapTask::Child(mut c) = err.0
        {
            let _ = c.wait();
        }
    } else {
        let _ = child.wait();
    }
}

/// A running ffmpeg decode, killed when dropped.
struct Decoder {
    /// `None` only once dropped, when it has been handed to the reaper thread.
    child: Option<Child>,
    frames: Receiver<Arc<RenderImage>>,
    /// Frames taken from `frames` so far.
    taken: u32,
}

impl Decoder {
    fn start(
        ffmpeg: &Ffmpeg,
        path: &Path,
        at: Hns,
        src_size: Option<(u32, u32)>,
        max_frames: Option<u32>,
    ) -> std::io::Result<Self> {
        let (args, w, h) = match src_size {
            Some((sw, sh)) if sw > 0 && sh > 0 => {
                preview_frames_args(path, at, (sw, sh), FPS, max_frames)
            }
            _ => (frames_args(path, at, WIDTH, HEIGHT, FPS, max_frames), WIDTH, HEIGHT),
        };
        let mut cmd = Command::new(&ffmpeg.exe);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        no_window(&mut cmd);
        let mut child = cmd.spawn()?;
        let Some(mut stdout) = child.stdout.take() else {
            reap_child(child);
            return Err(std::io::Error::other("ffmpeg gave no output pipe"));
        };
        let (tx, frames) = sync_channel(BACKLOG);
        if let Err(error) =
            std::thread::Builder::new().name("zc-video-dec".into()).spawn(move || {
                // Ends when ffmpeg exits or is killed (the read fails), or the player is gone.
                loop {
                    // Each frame gets its own buffer, which the image then owns: no copy.
                    let mut raw = vec![0u8; (w * h * 4) as usize];
                    if stdout.read_exact(&mut raw).is_err() {
                        break;
                    }
                    // ffmpeg's BGRA is the byte order GPUI wants, so the bytes go in as they are.
                    let Some(buffer) = RgbaImage::from_raw(w, h, raw) else {
                        break;
                    };
                    if tx.send(Arc::new(RenderImage::new(vec![Frame::new(buffer)]))).is_err() {
                        break;
                    }
                }
            })
        {
            tracing::warn!(%error, "could not spawn video decoder reader thread");
            reap_child(child);
            return Err(error);
        }
        Ok(Self { child: Some(child), frames, taken: 0 })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Killed synchronously here so quitting/scrubbing stops ffmpeg at once; only the wait
        // runs on the persistent background reaper thread.
        if let Some(child) = self.child.take() {
            reap_child(child);
        }
    }
}

/// One piece's audio decoding job pushed to a persistent [`AudioPlayback`] mixer thread.
struct MixerJob {
    /// One `ffmpeg` pipe carrying every sound's stereo frames interleaved, in `sounds` order.
    pipe: ChildStdout,
    sounds: Vec<Sound>,
    item_solo: Option<usize>,
    expected_frames: u64,
    timing_rate: u32,
    finish_after: bool,
    abort: Arc<AtomicBool>,
}

/// Running preview audio: `ffmpeg` PCM decoders -> a mixer thread -> the piece's [`PcmPlayer`].
/// Reuses the open [`PcmPlayer`] across consecutive pieces when [`MixerJob`] queuing is active.
pub(crate) struct AudioPlayback {
    pcm: Option<PcmPlayer>,
    /// The `ffmpeg` decoder processes feeding the mixer thread.
    decoders: Vec<Child>,
    /// Signals the mixer thread to stop immediately on pause/seek.
    stop: Arc<AtomicBool>,
    began: Instant,
    /// Optional channel for queuing the next piece onto the same open WASAPI stream.
    job_tx: Option<Sender<MixerJob>>,
    /// Abort handle for the currently queued piece on `job_tx`.
    current_abort: Option<Arc<AtomicBool>>,
    /// Exact output duration of the current piece (for `audio_offset` across piece seams).
    current_output_hns: Hns,
}

/// Where the audio clock stands.
#[derive(Debug, PartialEq)]
enum AudioClock {
    /// The device hasn't started yet: the picture holds its first frame.
    Waiting,
    /// Output time the device has played.
    At(Hns),
    /// No sound will come (device failed, or never started): use the wall clock.
    Lost,
}

/// The audio clock from the player's state. `waited` is the time since the audio was started.
fn audio_clock(failed: bool, started: bool, waited: Duration, played: Hns) -> AudioClock {
    if failed {
        AudioClock::Lost
    } else if started {
        AudioClock::At(played)
    } else if waited > AUDIO_START_TIMEOUT {
        AudioClock::Lost
    } else {
        AudioClock::Waiting
    }
}

/// Source seconds for `played` output time at playback `rate`: the PCM is already stretched by
/// `atempo` (output time = source time / rate), so source time = output time * rate.
fn source_elapsed(played: Hns, rate: f64) -> f64 {
    played.as_secs_f64() * rate
}

/// Kills and hands decoder child processes to the persistent reaper thread without stalling the UI.
fn reap_decoders(decoders: Vec<Child>) {
    for dec in decoders {
        reap_child(dec);
    }
}

impl AudioPlayback {
    /// Takes over a player and the decoders and mixer thread that feed it.
    pub(crate) fn new(pcm: PcmPlayer, decoders: Vec<Child>, stop: Arc<AtomicBool>) -> Self {
        Self {
            pcm: Some(pcm),
            decoders,
            stop,
            began: Instant::now(),
            job_tx: None,
            current_abort: None,
            current_output_hns: Hns::ZERO,
        }
    }

    fn clock(&self) -> AudioClock {
        let Some(pcm) = self.pcm.as_ref() else {
            return AudioClock::Lost;
        };
        let started = pcm.started();
        // `played` is only read once started, so a zero is never mistaken for a position.
        let played = if started { pcm.played() } else { Hns::ZERO };
        audio_clock(pcm.failed(), started, self.began.elapsed(), played)
    }

    /// Stops the sound and kills all decoders; idempotent so both `shutdown` and `Drop` share it.
    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(abort) = self.current_abort.take() {
            abort.store(true, Ordering::Relaxed);
        }
        drop(self.job_tx.take());
        let pcm = self.pcm.take();
        let mut decoders = std::mem::take(&mut self.decoders);
        if pcm.is_none() && decoders.is_empty() {
            return;
        }
        for dec in &mut decoders {
            let _ = dec.kill();
        }
        if let Some(tx) = reaper_tx() {
            if let Err(err) = tx.send(ReapTask::Audio { pcm, decoders })
                && let ReapTask::Audio { pcm, mut decoders } = err.0
            {
                drop(pcm);
                for dec in &mut decoders {
                    let _ = dec.wait();
                }
            }
        } else {
            drop(pcm);
            for dec in &mut decoders {
                let _ = dec.wait();
            }
        }
    }

    /// Stops the sound and the decoders; the waiting happens on the persistent reaper thread.
    fn shutdown(mut self) {
        self.stop_inner();
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Keeps a child process from opening a console window (release builds are GUI-subsystem).
/// <https://learn.microsoft.com/windows/win32/procthread/process-creation-flags>
pub(crate) fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// What the player shows and where it is on the timeline.
#[derive(Default)]
pub struct Player {
    /// The current position on the timeline.
    pub playhead: Hns,
    /// Whether the clock is running.
    pub playing: bool,
    /// The frame on screen.
    pub shown: Option<Arc<RenderImage>>,
    /// Frames that were on screen and can leave the GPU cache; the view drops them on render.
    pub spent: Vec<Arc<RenderImage>>,
    ffmpeg: Option<Ffmpeg>,
    decoder: Option<Decoder>,
    /// Decoded frames and their time since the piece began, waiting for the clock.
    queue: VecDeque<(f64, Arc<RenderImage>)>,
    audio: Option<AudioPlayback>,
    /// Cumulative `PcmPlayer::played()` output time before the current piece (for seamless reuse).
    audio_offset: Hns,
    /// The pieces still to play, the one playing first.
    items: VecDeque<Item>,
    /// Timeline time at which the current piece began.
    base: Hns,
    /// When the current piece began (or when the wall clock took over from the audio).
    started: Option<Instant>,
    /// Source seconds already played when `started` was set (non-zero only after the audio clock
    /// was lost mid-piece).
    anchor: f64,
    /// The last elapsed time read from the audio clock, so a lost clock hands over seamlessly.
    last_elapsed: f64,
    /// How fast it plays: 1.0 is normal. Zero (a fresh player) reads as 1.0. Takes effect on the
    /// next `play`.
    pub speed: f64,
    /// The master volume of the preview.
    gain: MasterGain,
    /// Lock-free per-track mixer state shared with the audio thread.
    live_mix: Arc<LiveMixState>,
    /// Native source dimensions `(width, height)` per clip path for clean 720p preview scaling.
    source_sizes: HashMap<PathBuf, (u32, u32)>,
}

impl Player {
    /// Enables lock-free live multi-track mixing (all candidate tracks stay decoded so Mute,
    /// Solo, Track Gain, and Preview Volume apply immediately with zero restarts).
    pub fn enable_live_mix(&self) {
        self.live_mix.set_enabled(true);
    }

    /// Returns the shared lock-free mixer state handle.
    #[must_use]
    pub fn live_mix(&self) -> Arc<LiveMixState> {
        Arc::clone(&self.live_mix)
    }

    /// Registers a clip's native video dimensions so preview decoding scales to max 720p cleanly.
    pub fn set_source_size(&mut self, path: &Path, size: (u32, u32)) {
        self.source_sizes.insert(path.to_path_buf(), size);
    }

    /// Sets the preview's master volume (linear, `0.0..=1.0`). Heard at once, mid-playback.
    pub fn set_gain(&self, gain: f32) {
        self.gain.set(gain);
        self.live_mix.set_preview_gain(gain);
    }

    /// Shows black at timeline time `at` (the picture of a gap).
    pub fn show_black(&mut self, at: Hns) {
        self.halt();
        self.playhead = at;
        self.set_shown(black_frame());
    }

    /// The playback speed, 1.0 when none was set.
    fn rate(&self) -> f64 {
        if self.speed > 0.0 { self.speed } else { 1.0 }
    }

    /// Whether the view still needs ticks: playing, or a still frame is still on its way.
    pub fn busy(&self) -> bool {
        self.playing || self.decoder.is_some()
    }

    /// Forgets everything for a new project.
    pub fn reset(&mut self) {
        self.halt();
        self.source_sizes.clear();
        if let Some(old) = self.shown.take() {
            self.spent.push(old);
        }
        self.playhead = Hns::ZERO;
    }

    /// Stops decoding and sound. The picture and playhead stay.
    fn halt(&mut self) {
        self.decoder = None;
        self.queue.clear();
        self.items.clear();
        if let Some(audio) = self.audio.take() {
            audio.shutdown();
        }
        self.audio_offset = Hns::ZERO;
        self.playing = false;
        self.started = None;
        self.anchor = 0.0;
        self.last_elapsed = 0.0;
    }

    /// Pauses where the clock is now. Stops decoding and audio immediately.
    pub fn pause(&mut self) {
        self.halt();
    }

    /// Moves to timeline time `at` and shows the frame of `path` at source time `src`.
    pub fn show_at(&mut self, ffmpeg: &Ffmpeg, path: &Path, src: Hns, at: Hns) {
        self.halt();
        self.playhead = at;
        let src_size = self.source_sizes.get(path).copied();
        self.decoder = Decoder::start(ffmpeg, path, src, src_size, Some(1)).ok();
    }

    /// Plays `items` in order, the first beginning at timeline time `at`.
    pub fn play(&mut self, ffmpeg: &Ffmpeg, items: Vec<Item>, at: Hns) {
        self.halt();
        self.ffmpeg = Some(ffmpeg.clone());
        self.items = items.into();
        self.playhead = at;
        self.base = at;
        self.playing = self.start_item();
    }

    /// Starts decoding and sound for the piece at the front. `false` when there is none.
    fn start_item(&mut self) -> bool {
        self.decoder = None;
        self.queue.clear();
        self.anchor = 0.0;
        self.last_elapsed = 0.0;
        let (Some(item), Some(ffmpeg)) = (self.items.front(), self.ffmpeg.as_ref()) else {
            if let Some(audio) = self.audio.take() {
                audio.shutdown();
            }
            self.audio_offset = Hns::ZERO;
            return false;
        };
        if item.is_gap() {
            if let Some(audio) = self.audio.take() {
                audio.shutdown();
            }
            self.audio_offset = Hns::ZERO;
            self.set_shown(black_frame());
            self.started = Some(Instant::now());
            return true;
        }
        let src_size = self.source_sizes.get(&item.path).copied();
        self.decoder = Decoder::start(ffmpeg, &item.path, item.from, src_size, None).ok();
        if self.decoder.is_none() {
            if let Some(audio) = self.audio.take() {
                audio.shutdown();
            }
            self.audio_offset = Hns::ZERO;
            return false;
        }
        let rate = self.rate();
        let live_mode = self.live_mix.is_enabled();
        let has_next_audio = self
            .items
            .get(1)
            .is_some_and(|next| !next.is_gap() && !candidate_sounds(next, live_mode).is_empty());
        let finish_after = !has_next_audio;

        // Reuse the open WASAPI PcmPlayer across consecutive audio pieces to avoid seam pops/stutter.
        let can_reuse = self
            .audio
            .as_ref()
            .is_some_and(|a| a.pcm.as_ref().is_some_and(|p| !p.failed()) && a.job_tx.is_some());
        if can_reuse {
            if let Some((decoders, job, output_hns)) =
                prepare_mixer_job(ffmpeg, item, rate, finish_after, live_mode)
                && let Some(existing) = self.audio.as_mut()
                && let Some(tx) = existing.job_tx.as_ref()
            {
                let next_abort = job.abort.clone();
                if tx.send(job).is_ok() {
                    self.audio_offset += existing.current_output_hns;
                    existing.current_abort = Some(next_abort);
                    existing.current_output_hns = output_hns;
                    reap_decoders(std::mem::replace(&mut existing.decoders, decoders));
                    self.started = Some(Instant::now());
                    return true;
                }
                reap_decoders(decoders);
            }
            if let Some(old) = self.audio.take() {
                old.shutdown();
            }
            self.audio_offset = Hns::ZERO;
        } else if let Some(old) = self.audio.take() {
            old.shutdown();
            self.audio_offset = Hns::ZERO;
        }

        self.audio = spawn_audio_mix(
            ffmpeg,
            item,
            rate,
            &self.gain,
            &self.live_mix,
            finish_after,
            live_mode,
        );
        self.started = Some(Instant::now());
        true
    }

    /// Hands the player the sound of the piece it is playing, so the picture follows it (the
    /// clip player decodes its own audio). Replaces any sound the piece already had.
    pub(crate) fn attach_audio(&mut self, audio: AudioPlayback) {
        if let Some(old) = self.audio.replace(audio) {
            old.shutdown();
        }
        self.audio_offset = Hns::ZERO;
        self.anchor = 0.0;
        self.last_elapsed = 0.0;
    }

    /// Source seconds played in the current piece: what the audio device has played while the
    /// piece has sound (0 until it starts), else the wall clock.
    fn elapsed(&mut self, rate: f64) -> f64 {
        match self.audio.as_ref().map(AudioPlayback::clock) {
            Some(AudioClock::At(played)) => {
                let piece_played = (played - self.audio_offset).max(Hns::ZERO);
                self.last_elapsed = source_elapsed(piece_played, rate);
                return self.last_elapsed;
            }
            Some(AudioClock::Waiting) => return self.last_elapsed,
            Some(AudioClock::Lost) => {
                tracing::warn!("the preview's sound is unavailable; using the wall clock");
                if let Some(audio) = self.audio.take() {
                    audio.shutdown();
                }
                self.audio_offset = Hns::ZERO;
                self.anchor = self.last_elapsed;
                self.started = Some(Instant::now());
            }
            None => {}
        }
        self.anchor + self.started.map_or(0.0, |began| began.elapsed().as_secs_f64() * rate)
    }

    /// Advances the clock and picks the frame to show. Returns whether it is still busy.
    pub fn tick(&mut self) -> bool {
        if !self.busy() {
            return false;
        }
        let mut ended = false;
        if let Some(decoder) = self.decoder.as_mut() {
            // Take frames only while the queue has room, so the bounded channel pushes back on the
            // reader thread and ffmpeg (decoding runs faster than playback; each frame is ~8 MB).
            while self.queue.len() < BACKLOG {
                match decoder.frames.try_recv() {
                    Ok(image) => {
                        let time = f64::from(decoder.taken) / f64::from(FPS);
                        decoder.taken += 1;
                        self.queue.push_back((time, image));
                    }
                    Err(TryRecvError::Empty) => break,
                    // The decode is over and everything it made has been taken.
                    Err(TryRecvError::Disconnected) => {
                        ended = true;
                        break;
                    }
                }
            }
        }
        if self.playing {
            if self.started.is_none() {
                return self.busy();
            }
            let rate = self.rate();
            let mut elapsed = self.elapsed(rate);
            while let Some(item) = self.items.front() {
                let len = (item.to - item.from).as_secs_f64();
                if elapsed < len {
                    break;
                }
                // This piece is done: on to the next one, or stop at the end.
                self.base += item.to - item.from;
                self.items.pop_front();
                if self.items.is_empty() || !self.start_item() {
                    self.playhead = self.base;
                    self.halt();
                    return false;
                }
                ended = false;
                elapsed = 0.0;
            }
            self.playhead = self.base + Hns::from_secs_f64(elapsed);
            while self.queue.len() >= 2 && self.queue[1].0 <= elapsed {
                self.queue.pop_front();
            }
            // Only a frame whose time has come goes on screen.
            if self.queue.front().is_some_and(|(time, _)| *time <= elapsed)
                && let Some((_, image)) = self.queue.pop_front()
            {
                self.set_shown(image);
            }
        } else if let Some((_, image)) = self.queue.pop_back() {
            // Paused on a still: once the single frame arrives, drop the decoder immediately so
            // nothing keeps decoding or ticking while paused.
            self.queue.clear();
            self.set_shown(image);
            self.decoder = None;
        }
        if ended && !self.playing {
            self.decoder = None;
        }
        self.busy()
    }

    fn set_shown(&mut self, image: Arc<RenderImage>) {
        if let Some(old) = self.shown.replace(image) {
            self.spent.push(old);
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Picks candidate tracks to decode: in live-mix mode, all candidate tracks in `item.sounds`
/// stay decoded so Mute/Solo/Gain changes apply instantaneously without restarts.
fn candidate_sounds(item: &Item, live_mode: bool) -> Vec<Sound> {
    if live_mode { item.sounds.clone() } else { active_sounds(&item.sounds, item.solo) }
}

/// Spawns the PCM decoder for `item` and packs a [`MixerJob`] plus its exact output duration.
fn prepare_mixer_job(
    ffmpeg: &Ffmpeg,
    item: &Item,
    rate: f64,
    finish_after: bool,
    live_mode: bool,
) -> Option<(Vec<Child>, MixerJob, Hns)> {
    let duration_secs = (item.to - item.from).as_secs_f64();
    if duration_secs <= 0.0 {
        return None;
    }
    let sounds = candidate_sounds(item, live_mode);
    if sounds.is_empty() {
        return None;
    }
    let tracks: Vec<usize> = sounds.iter().map(|sound| sound.track).collect();
    let (child, pipe) =
        spawn_merged_decoder(ffmpeg, &item.path, item.from, duration_secs, &tracks, rate)?;
    let decoders = vec![child];
    let expected_frames =
        ((duration_secs / rate) * f64::from(MIX_SAMPLE_RATE)).round().max(1.0) as u64;
    let output_ticks = (i128::from(expected_frames) * i128::from(Hns::PER_SECOND)
        / i128::from(MIX_SAMPLE_RATE)) as i64;
    let timing_rate = ((f64::from(MIX_SAMPLE_RATE) / rate).round() as u32).max(1);
    let job = MixerJob {
        pipe,
        sounds,
        item_solo: item.solo,
        expected_frames,
        timing_rate,
        finish_after,
        abort: Arc::new(AtomicBool::new(false)),
    };
    Some((decoders, job, Hns::from_ticks(output_ticks)))
}

/// Starts preview audio for `item`: one `ffmpeg` decoding every candidate track, mixed in Rust,
/// scaled by the master `gain`/`live_mix` and written to a reusable [`PcmPlayer`]. `None` when
/// no track is available.
fn spawn_audio_mix(
    ffmpeg: &Ffmpeg,
    item: &Item,
    rate: f64,
    gain: &MasterGain,
    live_mix: &Arc<LiveMixState>,
    finish_after: bool,
    live_mode: bool,
) -> Option<AudioPlayback> {
    let (decoders, first_job, output_hns) =
        prepare_mixer_job(ffmpeg, item, rate, finish_after, live_mode)?;
    Some(spawn_multi_track_mixer(
        decoders,
        first_job,
        output_hns,
        gain.clone(),
        Arc::clone(live_mix),
    ))
}

/// Appends chained `atempo` filters for playback speed `rate` (`atempo` accepts `0.5..=2.0`).
fn push_atempo_filters(filters: &mut Vec<String>, rate: f64) {
    let mut left = rate;
    while left > 2.0 {
        filters.push("atempo=2.0".to_owned());
        left /= 2.0;
    }
    while left < 0.5 {
        filters.push("atempo=0.5".to_owned());
        left /= 0.5;
    }
    if (left - 1.0).abs() > 1e-6 {
        filters.push(format!("atempo={left:.4}"));
    }
}

/// Starts an `ffmpeg` decode of audio stream `track` of `path`, `duration_secs` of source from
/// `from`, stretched for playback `rate`, to raw `48 kHz` stereo `f32le` on the returned pipe.
/// Uses `-accurate_seek` + `ffmpeg_time` matching [`frames_args`] so A/V stays aligned after
/// scrubbing or stepping. Shared by the editor's mixer and the clip player's live-volume pipe.
pub(crate) fn spawn_pcm_decoder(
    ffmpeg: &Ffmpeg,
    path: &Path,
    from: Hns,
    duration_secs: f64,
    track: usize,
    rate: f64,
) -> Option<(Child, ChildStdout)> {
    let mut tempo = Vec::new();
    push_atempo_filters(&mut tempo, if rate > 0.0 { rate } else { 1.0 });
    let mut cmd = Command::new(&ffmpeg.exe);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-accurate_seek"])
        .arg("-ss")
        .arg(ffmpeg_time(from))
        // `-t` before `-i` counts source time; after it, output time, which `atempo` stretches
        // (a slow speed would cut the sound short).
        .arg("-t")
        .arg(ffmpeg_time(Hns::from_secs_f64(duration_secs.max(0.0))))
        .arg("-i")
        .arg(zc_editor::ffmpeg::input_arg(path))
        .args(["-vn", "-sn", "-map"])
        .arg(format!("0:a:{track}"));
    if !tempo.is_empty() {
        cmd.arg("-af").arg(tempo.join(","));
    }
    cmd.args(["-ar", &MIX_SAMPLE_RATE.to_string(), "-ac", &MIX_CHANNELS.to_string()])
        .args(["-f", "f32le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    no_window(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    Some((child, stdout))
}

/// Like [`spawn_pcm_decoder`], but decodes every stream in `tracks` in one `ffmpeg` and
/// interleaves them on one pipe: frame `i` holds each track's stereo pair, in `tracks` order.
/// One process instead of one per track: a 6-track clip used ~213 MB private across six
/// decoders, ~45 MB as one, with sample-identical output. `apad` holds every track to the same
/// length, since `amerge` stops at the shortest and the tracks end a few ms apart.
fn spawn_merged_decoder(
    ffmpeg: &Ffmpeg,
    path: &Path,
    from: Hns,
    duration_secs: f64,
    tracks: &[usize],
    rate: f64,
) -> Option<(Child, ChildStdout)> {
    let duration = ffmpeg_time(Hns::from_secs_f64(duration_secs.max(0.0)));
    let mut graph: String = tracks
        .iter()
        .enumerate()
        .map(|(i, track)| {
            format!(
                "[0:a:{track}]aresample={MIX_SAMPLE_RATE},\
                 aformat=sample_fmts=flt:channel_layouts=stereo,apad=whole_dur={duration}[a{i}];"
            )
        })
        .collect();
    graph.extend((0..tracks.len()).map(|i| format!("[a{i}]")));
    graph.push_str(&format!("amerge=inputs={}", tracks.len()));
    let mut tempo = Vec::new();
    push_atempo_filters(&mut tempo, if rate > 0.0 { rate } else { 1.0 });
    for filter in tempo {
        graph.push(',');
        graph.push_str(&filter);
    }
    graph.push_str("[out]");
    let mut cmd = Command::new(&ffmpeg.exe);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-accurate_seek"])
        .arg("-ss")
        .arg(ffmpeg_time(from))
        .arg("-t")
        .arg(&duration)
        .arg("-i")
        .arg(zc_editor::ffmpeg::input_arg(path))
        .args(["-vn", "-sn", "-filter_complex"])
        .arg(graph)
        .args(["-map", "[out]", "-f", "f32le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    no_window(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    Some((child, stdout))
}

/// Spawns the persistent [`PcmPlayer`] and mixer thread for one or more consecutive pieces.
fn spawn_multi_track_mixer(
    decoders: Vec<Child>,
    first_job: MixerJob,
    output_hns: Hns,
    gain: MasterGain,
    live_mix: Arc<LiveMixState>,
) -> AudioPlayback {
    let pcm = PcmPlayer::new();
    let writer = pcm.writer();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let (job_tx, job_rx) = channel::<MixerJob>();
    let first_abort = first_job.abort.clone();

    if let Err(error) = std::thread::Builder::new().name("zc-audio-mix".into()).spawn(move || {
        let chunk_samples = MIX_CHUNK_FRAMES * MIX_CHANNELS;
        let chunk_bytes = chunk_samples * size_of::<f32>();
        let mut mix_out = vec![0.0_f32; chunk_samples];
        let mut last_gain =
            if live_mix.is_enabled() { live_mix.preview_gain() } else { gain.get() };
        let mut prev_track_gains = vec![0.0_f32; MAX_LIVE_TRACKS];
        let mut job = first_job;

        'session: loop {
            let n_tracks = job.sounds.len();
            // One merged frame: each track's stereo pair, in `job.sounds` order.
            let stride = n_tracks * MIX_CHANNELS;
            let frame_bytes = stride * size_of::<f32>();
            let mut raw = vec![0u8; chunk_bytes * n_tracks];
            let mut merged = vec![0.0_f32; chunk_samples * n_tracks];
            let mut pcm_bufs: Vec<Vec<f32>> =
                (0..n_tracks).map(|_| vec![0.0_f32; chunk_samples]).collect();
            let mut eof = false;
            let mut frame_cursor: u64 = 0;

            while !stop_flag.load(Ordering::Relaxed) && !job.abort.load(Ordering::Relaxed) {
                if frame_cursor >= job.expected_frames {
                    break;
                }
                let remaining_frames = (job.expected_frames - frame_cursor) as usize;
                let max_chunk_frames = remaining_frames.min(MIX_CHUNK_FRAMES);
                let got = if eof {
                    0
                } else {
                    read_chunk(&mut job.pipe, &mut raw[..max_chunk_frames * frame_bytes])
                };
                let frames = got / frame_bytes;
                eof |= frames == 0;
                decode_f32le(&raw[..frames * frame_bytes], &mut merged);
                deinterleave_tracks(&merged[..frames * stride], &mut pcm_bufs);
                let max_samples = frames * MIX_CHANNELS;
                if max_samples == 0 {
                    // Audio track ended slightly before video: pad silence up to `expected_frames`
                    // so `PcmPlayer`'s clock keeps advancing seamlessly across piece seams.
                    let pad_frames = remaining_frames.min(MIX_CHUNK_FRAMES);
                    if pad_frames == 0 {
                        break;
                    }
                    let pad_samples = pad_frames * MIX_CHANNELS;
                    mix_out[..pad_samples].fill(0.0);
                    if !writer.write(&mix_out[..pad_samples]) {
                        break 'session;
                    }
                    frame_cursor += pad_frames as u64;
                    continue;
                }
                let streams: Vec<&[f32]> = pcm_bufs.iter().map(|buf| &buf[..max_samples]).collect();
                let target = if live_mix.is_enabled() {
                    let snap = live_mix.snapshot();
                    mix_audio_chunk_live(
                        &job.sounds,
                        &streams,
                        job.item_solo,
                        &snap,
                        &mut prev_track_gains,
                        frame_cursor,
                        job.timing_rate,
                        MIX_CHANNELS,
                        &mut mix_out[..max_samples],
                    );
                    snap.preview_gain
                } else {
                    mix_audio_chunk(
                        &job.sounds,
                        &streams,
                        None,
                        frame_cursor,
                        job.timing_rate,
                        MIX_CHANNELS,
                        &mut mix_out[..max_samples],
                    );
                    gain.get()
                };
                scale_pcm_chunk(&mut mix_out[..max_samples], last_gain, target, MIX_CHANNELS);
                last_gain = target;
                if !writer.write(&mix_out[..max_samples]) {
                    break 'session;
                }
                frame_cursor += (max_samples / MIX_CHANNELS) as u64;
            }

            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            if job.finish_after {
                writer.finish();
                break;
            }
            match job_rx.recv() {
                Ok(next_job) => {
                    job = next_job;
                }
                Err(_) => {
                    writer.finish();
                    break;
                }
            }
        }
    }) {
        tracing::warn!(%error, "could not spawn audio mixer thread");
    }

    AudioPlayback {
        pcm: Some(pcm),
        decoders,
        stop,
        began: Instant::now(),
        job_tx: Some(job_tx),
        current_abort: Some(first_abort),
        current_output_hns: output_hns,
    }
}

/// Splits [`spawn_merged_decoder`]'s interleaved frames into one stereo buffer per track.
fn deinterleave_tracks(merged: &[f32], tracks: &mut [Vec<f32>]) {
    let stride = tracks.len() * MIX_CHANNELS;
    for (i, frame) in merged.chunks_exact(stride).enumerate() {
        for (buf, pair) in tracks.iter_mut().zip(frame.as_chunks::<MIX_CHANNELS>().0) {
            buf[i * MIX_CHANNELS..(i + 1) * MIX_CHANNELS].copy_from_slice(pair);
        }
    }
}

/// Converts little-endian `f32` bytes into `dst`; returns the samples written.
pub(crate) fn decode_f32le(src: &[u8], dst: &mut [f32]) -> usize {
    let mut n = 0;
    for (sample, bytes) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
        *sample = f32::from_le_bytes(*bytes);
        n += 1;
    }
    n
}

/// Reads up to `buf.len()` bytes from `reader`, looping across short pipe reads until `buf` is
/// full or EOF/error is reached.
pub(crate) fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: usize, gain_db: f64, mute: bool) -> Sound {
        Sound { track: id, mute, gain_db, line: None, silence_ranges: Vec::new() }
    }

    #[test]
    fn deinterleave_splits_merged_frames_per_track() {
        // Two frames of three stereo tracks: [t0L t0R t1L t1R t2L t2R] per frame.
        let merged = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0];
        let mut tracks = vec![vec![0.0_f32; 4]; 3];
        deinterleave_tracks(&merged, &mut tracks);
        assert_eq!(tracks[0], [1.0, 2.0, 7.0, 8.0]);
        assert_eq!(tracks[1], [3.0, 4.0, 9.0, 10.0]);
        assert_eq!(tracks[2], [5.0, 6.0, 11.0, 12.0]);
    }

    #[test]
    fn mix_excludes_muted_tracks() {
        let tracks = [track(1, 0.0, false), track(2, 0.0, true)];
        let s1 = [0.25_f32, -0.25, 0.5, -0.5];
        let s2 = [0.6_f32, 0.6, 0.6, 0.6];
        let mut out = [0.0_f32; 4];

        mix_audio_chunk(&tracks, &[&s1, &s2], None, 0, 48_000, 2, &mut out);
        assert_eq!(out, [0.25, -0.25, 0.5, -0.5]);
    }

    #[test]
    fn mix_applies_per_track_gain_and_limits_peaks() {
        // Track 1 at -6.0206 dB (~0.5x), Track 2 at 0 dB (1.0x).
        let half_db = 20.0 * 0.5_f64.log10();
        let tracks = [track(1, half_db, false), track(2, 0.0, false)];
        let s1 = [0.4_f32, -0.4, 0.8, -0.8];
        let s2 = [0.3_f32, -0.3, 0.9, -0.9];
        let mut out = [0.0_f32; 4];

        mix_audio_chunk(&tracks, &[&s1, &s2], None, 0, 48_000, 2, &mut out);
        // Frame 0: 0.4 * 0.5 + 0.3 = 0.5
        assert!((out[0] - 0.5).abs() < 1e-5, "got {}", out[0]);
        assert!((out[1] + 0.5).abs() < 1e-5, "got {}", out[1]);
        // Frame 1: 0.8 * 0.5 + 0.9 = 1.3 -> clamped to 1.0
        assert_eq!(out[2], 1.0);
        assert_eq!(out[3], -1.0);
    }

    #[test]
    fn mix_respects_silence_ranges_and_envelope_dips() {
        // Explicit silence range [1.0 s, 2.0 s) on track 1, and envelope dip to SILENT_DB on track 2.
        let mut t1 = track(1, 0.0, false);
        t1.silence_ranges.push((Hns::from_secs(1), Hns::from_secs(2)));
        let t2 = Sound {
            track: 2,
            mute: false,
            gain_db: 0.0,
            line: Some(vec![
                EnvelopePoint { secs: 0.0, db: 0.0 },
                EnvelopePoint { secs: 0.5, db: 0.0 },
                EnvelopePoint { secs: 1.0, db: SILENT_DB },
                EnvelopePoint { secs: 2.0, db: SILENT_DB },
                EnvelopePoint { secs: 2.5, db: 0.0 },
            ]),
            silence_ranges: Vec::new(),
        };
        // 1 Hz sample rate: frame k is at t = k seconds.
        let s1 = [0.3_f32, 0.3, 0.3, 0.3, 0.3, 0.3];
        let s2 = [0.4_f32, 0.4, 0.4, 0.4, 0.4, 0.4];
        let mut out = [0.0_f32; 6];

        mix_audio_chunk(&[t1, t2], &[&s1, &s2], None, 0, 1, 2, &mut out);
        // t = 0 s: both audible (0.3 + 0.4 = 0.7)
        assert!((out[0] - 0.7).abs() < 1e-5, "t=0 got {}", out[0]);
        // t = 1 s: both silenced (0.0)
        assert_eq!(out[2], 0.0);
        assert_eq!(out[3], 0.0);
        // t = 2 s: t1 back on (range is half-open [1, 2)), t2 still silent at 2.0 s
        assert!((out[4] - 0.3).abs() < 1e-5, "t=2 got {}", out[4]);
    }

    #[test]
    fn mix_solo_plays_only_the_solo_track() {
        let tracks = [track(1, 0.0, false), track(2, 0.0, false), track(3, 0.0, false)];
        let s1 = [0.2_f32, 0.2];
        let s2 = [0.5_f32, -0.5];
        let s3 = [0.1_f32, 0.1];
        let mut out = [0.0_f32; 2];

        mix_audio_chunk(&tracks, &[&s1, &s2, &s3], Some(2), 0, 48_000, 2, &mut out);
        assert_eq!(out, [0.5, -0.5]);

        // Active selector agrees with mix_audio_chunk.
        let active = active_sounds(&tracks, Some(2));
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].track, 2);
    }

    #[test]
    fn focus_loss_pauses_and_remembers_without_auto_resuming() {
        let mut paused_on_blur = false;
        // Focus lost while playing -> pauses and remembers.
        assert!(pause_on_focus_loss(true, false, &mut paused_on_blur));
        assert!(paused_on_blur);
        // Regaining focus does NOT auto-resume.
        assert!(!pause_on_focus_loss(false, true, &mut paused_on_blur));
        assert!(paused_on_blur);
        // Losing focus while already paused -> no action and flag unchanged if fresh.
        let mut fresh = false;
        assert!(!pause_on_focus_loss(false, false, &mut fresh));
        assert!(!fresh);
    }

    #[test]
    fn volume_follows_a_squared_taper_and_mute_is_silence() {
        assert_eq!(volume_gain(100, false), 1.0);
        assert_eq!(volume_gain(0, false), 0.0);
        assert_eq!(volume_gain(50, false), 0.25);
        assert_eq!(volume_gain(100, true), 0.0);
        // Above 100 is clamped to unity.
        assert_eq!(volume_gain(250, false), 1.0);
        assert_eq!(step_volume(98, 5), 100);
        assert_eq!(step_volume(3, -5), 0);
        assert_eq!(step_volume(50, 5), 55);
    }

    #[test]
    fn the_speaker_icon_tracks_mute_and_level() {
        assert_eq!(volume_icon(100, true), "volume-x");
        assert_eq!(volume_icon(0, false), "volume-x");
        assert_eq!(volume_icon(1, false), "volume-1");
        assert_eq!(volume_icon(50, false), "volume-1");
        assert_eq!(volume_icon(51, false), "volume-2");
        assert_eq!(volume_icon(100, false), "volume-2");
    }

    #[test]
    fn a_volume_change_ramps_across_the_chunk_and_mute_silences_it() {
        let mut ramp = [1.0_f32; 8]; // 4 stereo frames
        scale_pcm_chunk(&mut ramp, 0.0, 1.0, 2);
        assert_eq!(ramp, [0.25, 0.25, 0.5, 0.5, 0.75, 0.75, 1.0, 1.0]);
        let mut muted = [0.5_f32, -0.5, 0.25, -0.25];
        scale_pcm_chunk(&mut muted, 0.0, 0.0, 2);
        assert_eq!(muted, [0.0; 4]);
        // Steady unity leaves the samples exactly as they were.
        let mut same = [0.3_f32, -0.3];
        scale_pcm_chunk(&mut same, 1.0, 1.0, 2);
        assert_eq!(same, [0.3, -0.3]);
        let mut empty: [f32; 0] = [];
        scale_pcm_chunk(&mut empty, 0.0, 1.0, 2);
    }

    #[test]
    fn the_master_gain_starts_at_unity_and_is_shared() {
        let gain = MasterGain::default();
        assert_eq!(gain.get(), 1.0);
        let other = gain.clone();
        other.set(0.25);
        assert_eq!(gain.get(), 0.25);
    }

    #[test]
    fn audio_clock_waits_then_follows_the_device_and_gives_up() {
        let t = Duration::from_millis;
        let played = Hns::from_millis(40);
        assert_eq!(audio_clock(false, false, t(100), played), AudioClock::Waiting);
        assert_eq!(audio_clock(false, true, t(100), played), AudioClock::At(played));
        assert_eq!(audio_clock(true, true, t(100), played), AudioClock::Lost);
        assert_eq!(audio_clock(false, false, AUDIO_START_TIMEOUT + t(1), played), AudioClock::Lost);
        // Once started, a slow start no longer matters.
        assert_eq!(
            audio_clock(false, true, AUDIO_START_TIMEOUT * 2, played),
            AudioClock::At(played)
        );
    }

    #[test]
    fn source_time_is_output_time_times_rate() {
        // 2x: the PCM is half as long, so 1 s heard is 2 s of source.
        assert!((source_elapsed(Hns::from_secs(1), 2.0) - 2.0).abs() < 1e-9);
        assert!((source_elapsed(Hns::from_secs(1), 0.5) - 0.5).abs() < 1e-9);
        assert_eq!(source_elapsed(Hns::ZERO, 1.5), 0.0);
    }

    #[test]
    fn f32le_bytes_decode_whole_samples_only() {
        let mut bytes = Vec::new();
        for v in [0.5_f32, -0.25, 1.0] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.push(0xFF); // a stray byte is ignored
        let mut out = [0.0_f32; 4];
        assert_eq!(decode_f32le(&bytes, &mut out), 3);
        assert_eq!(&out[..3], &[0.5, -0.25, 1.0]);
    }

    #[test]
    fn live_mix_state_applies_mute_solo_gain_and_ramps_without_clicks() {
        let live = LiveMixState::default();
        live.set_enabled(true);
        live.set_preview_gain(0.5);
        live.set_track(1, false, 0.0);
        live.set_track(2, true, 0.0);
        let snap = live.snapshot();
        assert_eq!(snap.preview_gain, 0.5);
        assert!(!snap.track_mute[1]);
        assert!(snap.track_mute[2]);

        let tracks = [track(1, 0.0, false), track(2, 0.0, false)];
        let s1 = [0.4_f32; 4]; // 2 stereo frames
        let s2 = [0.6_f32; 4];
        let mut prev = [1.0_f32, 0.0];
        let mut out = [0.0_f32; 4];
        mix_audio_chunk_live(&tracks, &[&s1, &s2], None, &snap, &mut prev, 0, 48_000, 2, &mut out);
        // Track 1 stays at 1.0, track 2 stays muted at 0.0.
        assert_eq!(out, [0.4, 0.4, 0.4, 0.4]);

        // Unmute track 2 and solo track 2: track 1 ramps down to 0, track 2 ramps up to 1.0.
        live.set_track(2, false, 0.0);
        live.set_solo(Some(2));
        let snap2 = live.snapshot();
        mix_audio_chunk_live(&tracks, &[&s1, &s2], None, &snap2, &mut prev, 2, 48_000, 2, &mut out);
        assert_eq!(prev, [0.0, 1.0]);
        // Frame 0 ramps halfway (2 frames total), frame 1 reaches soloed track 2 at full 0.6.
        assert!((out[0] - (0.4 * 0.5 + 0.6 * 0.5)).abs() < 1e-5, "{out:?}");
        assert!((out[2] - 0.6).abs() < 1e-5, "{out:?}");
    }
}
