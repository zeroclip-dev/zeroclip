//! Turning pieces of the timeline into files with ffmpeg. Runs on a background thread. Video is
//! stream-copied; only a piece with an audio edit has that track re-encoded.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use zc_core::Hns;
use zc_core::media::Codec;
use zc_editor::concat::{StreamInfo, check_compatible};
use zc_editor::ffmpeg::{
    CancelToken, EncodeSnapshot, Ffmpeg, FfmpegError, GapSpec, encode_snapshot, gap_args_with,
    trim_args_ex, trim_exact_args_ex,
};

use super::model::{PiecePlan, scratch_name};

/// Shared progress and cancellation handle for an active export run.
pub struct ExportProgress {
    fraction: AtomicU32,
    cancel: CancelToken,
}

impl Default for ExportProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl ExportProgress {
    /// Creates a new progress tracker starting at `0.0`.
    #[must_use]
    pub fn new() -> Self {
        Self { fraction: AtomicU32::new(0.0_f32.to_bits()), cancel: CancelToken::new() }
    }

    /// Current overall export fraction (`0.0..=1.0`).
    #[must_use]
    pub fn fraction(&self) -> f32 {
        f32::from_bits(self.fraction.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// Stores the current overall export fraction (`0.0..=1.0`).
    pub fn set_fraction(&self, value: f32) {
        self.fraction.store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Requests cancellation and kills the active ffmpeg process tree.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// One piece made into a file. A `scratch` file is ours to delete; the source clip never is.
struct Made {
    path: PathBuf,
    scratch: bool,
}

/// Builds ffmpeg args for trimming `source` to `[start, end)`, preserving either every audio
/// track (`keep_all_audio = true`, for a subsequent Master rebuild) or track 0 only, and using
/// `encode` consistently when re-encoding an exact cut.
fn trim_piece_args(
    source: &Path,
    start: Hns,
    end: Hns,
    output: &Path,
    exact: Option<Codec>,
    keep_all_audio: bool,
    encode: EncodeSnapshot,
) -> Result<Vec<std::ffi::OsString>, FfmpegError> {
    match exact {
        Some(codec) => {
            trim_exact_args_ex(source, start, end, output, codec, keep_all_audio, encode)
        }
        None => trim_args_ex(source, start, end, output, keep_all_audio),
    }
}

/// What the ffmpeg-made gap of `plan` must look like to join the clip pieces beside it: the
/// clip's codec, size and frame rate, and as many silent audio tracks as the pieces carry.
fn gap_spec(plan: &PiecePlan, info: &StreamInfo) -> GapSpec {
    GapSpec {
        codec: info.codec,
        size: info.size,
        fps: info.fps,
        audio_tracks: plan.tracks.len(),
        audio_bitrate_bps: plan.tracks.first().map_or(160_000, |t| t.bitrate_bps),
        audio_rate: info.audio_rate,
        audio_channels: info.audio_channels,
        duration: plan.range.1 - plan.range.0,
    }
}

/// Relative work weights `(video_step, audio_step)` per piece plus finalization weight, for
/// smooth progress across trims, re-encodes, audio mixes, and concat/remux.
fn step_weights(plans: &[PiecePlan], exact: bool) -> (Vec<(f32, f32)>, f32) {
    let mut piece_weights = Vec::with_capacity(plans.len());
    let mut total_dur = 0.0_f32;
    for plan in plans {
        let dur = (plan.range.1 - plan.range.0).as_secs_f64().max(0.25) as f32;
        total_dur += dur;
        let video_w = if plan.gap || exact {
            dur
        } else if plan.trim.is_some() {
            dur * 0.25
        } else {
            0.0
        };
        let audio_w = if !plan.gap && plan.has_audio_edits() { dur * 0.6 } else { 0.0 };
        piece_weights.push((video_w, audio_w));
    }
    let finish_w = if plans.len() > 1 {
        (total_dur * 0.15).max(0.2)
    } else if plans.first().is_some_and(|p| !p.gap && p.trim.is_none() && !p.has_audio_edits()) {
        (total_dur * 0.25).max(0.2)
    } else {
        0.0
    };
    (piece_weights, finish_w)
}

/// Maps a local step fraction `[0, 1]` inside `(step_start, step_len)` of `total_weight` into
/// `[base_frac, base_frac + span_frac]`.
fn map_progress(
    base_frac: f32,
    span_frac: f32,
    step_start: f32,
    step_len: f32,
    total_weight: f32,
    local: f32,
) -> f32 {
    if total_weight <= 0.0 {
        return base_frac + span_frac;
    }
    let job_frac = ((step_start + step_len * local.clamp(0.0, 1.0)) / total_weight).clamp(0.0, 1.0);
    (base_frac + span_frac * job_frac).clamp(0.0, 1.0)
}

/// Makes one piece into a file next to `output`. A piece that is the whole clip with no edits is
/// the source file itself.
///
/// `exact` is the video codec when the video is re-encoded to start on the exact frame. Every
/// scratch path is pushed to `created` before ffmpeg writes it, so a failure leaves nothing behind
/// that the caller can't delete.
#[expect(clippy::too_many_arguments, reason = "internal helper with explicit progress slices")]
fn make(
    ffmpeg: &Ffmpeg,
    plan: &PiecePlan,
    source: &Path,
    output: &Path,
    info: &StreamInfo,
    tag: &str,
    exact: Option<Codec>,
    encode: EncodeSnapshot,
    created: &mut Vec<PathBuf>,
    cancel: &CancelToken,
    on_video_progress: &dyn Fn(f32),
    on_audio_progress: &dyn Fn(f32),
) -> Result<Made> {
    if plan.gap {
        // Black and silent from ffmpeg's own generators; no source file is read.
        let path = scratch_name(output, &format!("{tag}g"));
        created.push(path.clone());
        let spec = gap_spec(plan, info);
        let args = gap_args_with(&spec, &path, encode)?;
        ffmpeg.run_args_with_progress(args, spec.duration, cancel, on_video_progress)?;
        return Ok(Made { path, scratch: true });
    }
    let keep_all_audio = plan.rebuild_master && plan.tracks.len() > 1;
    let trimmed = match (exact, plan.trim) {
        (Some(codec), _) => {
            let path = scratch_name(output, &format!("{tag}t"));
            created.push(path.clone());
            let args = trim_piece_args(
                source,
                plan.range.0,
                plan.range.1,
                &path,
                Some(codec),
                keep_all_audio,
                encode,
            )?;
            ffmpeg.run_args_with_progress(
                args,
                plan.range.1 - plan.range.0,
                cancel,
                on_video_progress,
            )?;
            Made { path, scratch: true }
        }
        (None, Some((start, end))) => {
            let path = scratch_name(output, &format!("{tag}t"));
            created.push(path.clone());
            let args = trim_piece_args(source, start, end, &path, None, keep_all_audio, encode)?;
            ffmpeg.run_args_with_progress(args, end - start, cancel, on_video_progress)?;
            Made { path, scratch: true }
        }
        (None, None) => Made { path: source.to_owned(), scratch: false },
    };
    if !plan.has_audio_edits() {
        return Ok(trimmed);
    }
    let path = scratch_name(output, &format!("{tag}a"));
    created.push(path.clone());
    let expected = plan.range.1 - plan.range.0;
    let edited = if keep_all_audio {
        let master_bitrate_bps = plan.tracks[0].bitrate_bps;
        ffmpeg.edit_audio_rebuilding_master_with_progress(
            &trimmed.path,
            &path,
            &plan.tracks,
            master_bitrate_bps,
            expected,
            cancel,
            on_audio_progress,
        )
    } else {
        ffmpeg.edit_audio_with_progress(
            &trimmed.path,
            &path,
            &plan.tracks,
            expected,
            cancel,
            on_audio_progress,
        )
    };
    if trimmed.scratch {
        let _ = std::fs::remove_file(&trimmed.path);
    }
    edited?;
    Ok(Made { path, scratch: true })
}

/// Writes `plans` (in order) as one file at `output`. `sources` and `infos` are indexed by
/// `PiecePlan::source`. A failed or cancelled run leaves no half-written output behind.
///
/// # Errors
/// An ffmpeg or file error; pieces from clips whose streams differ can't be joined without re-encoding.
#[expect(clippy::too_many_arguments, reason = "adds progress slice parameters to export run")]
pub fn run(
    ffmpeg: &Ffmpeg,
    plans: &[PiecePlan],
    sources: &[PathBuf],
    infos: &[StreamInfo],
    output: &Path,
    base_frac: f32,
    span_frac: f32,
    progress: &ExportProgress,
) -> Result<Duration> {
    // Never touch a file that is already there: the cleanup below deletes `output` on failure and
    // the final rename would overwrite it. Callers pick a free name, so this is only a race.
    if output.exists() {
        anyhow::bail!("{} already exists", output.display());
    }
    if progress.is_cancelled() {
        return Err(FfmpegError::Cancelled.into());
    }
    let started = Instant::now();
    // Scratch names are unique per run, so a leftover from an earlier attempt never blocks `-n`.
    static RUNS: AtomicU32 = AtomicU32::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    // A gap is made from scratch by ffmpeg, so only re-encoding every clip piece the same way
    // (same codec, pixel format, parameter sets) gives one set of video parameters at the seams.
    // The same goes for a piece off a keyframe. A plain stream copy of the rest is safe.
    let exact = plans.iter().any(|p| p.reencode || p.gap);
    // Capture one encoder snapshot for the whole export run so a GPU probe completing mid-export
    // never mixes CPU and GPU segments across pieces or gaps.
    let encode = encode_snapshot();
    let mut created = Vec::new();
    let result = build(
        ffmpeg,
        plans,
        sources,
        infos,
        output,
        exact,
        encode,
        run,
        &mut created,
        base_frac,
        span_frac,
        progress,
    );
    let failed = result.is_err();
    discard(&mut created, failed.then_some(output));
    result.map(|()| started.elapsed())
}

/// Deletes our scratch files, and `output` when a failed run left it half-written.
fn discard(created: &mut Vec<PathBuf>, output: Option<&Path>) {
    for path in created.drain(..) {
        // The scratch files are ours (one may already be renamed to `output`); failing to delete
        // one must not fail the export.
        let _ = std::fs::remove_file(path);
    }
    if let Some(output) = output {
        let _ = std::fs::remove_file(output);
    }
}

/// One go at writing `plans` as `output`; `exact` re-encodes every clip piece's video.
#[expect(clippy::too_many_arguments, reason = "one call site; a struct would only rename them")]
fn build(
    ffmpeg: &Ffmpeg,
    plans: &[PiecePlan],
    sources: &[PathBuf],
    infos: &[StreamInfo],
    output: &Path,
    exact: bool,
    encode: EncodeSnapshot,
    run: u32,
    created: &mut Vec<PathBuf>,
    base_frac: f32,
    span_frac: f32,
    progress: &ExportProgress,
) -> Result<()> {
    let (weights, finish_w) = step_weights(plans, exact);
    let total_w: f32 = weights.iter().map(|(v, a)| v + a).sum::<f32>() + finish_w;
    let total_dur = plans.iter().fold(Hns::ZERO, |acc, p| acc + (p.range.1 - p.range.0));
    let cancel = &progress.cancel;
    let mut cursor_w = 0.0_f32;
    let mut made: Vec<Made> = Vec::new();
    for (n, plan) in plans.iter().enumerate() {
        let (vw, aw) = weights[n];
        let v_start = cursor_w;
        let a_start = v_start + vw;
        cursor_w = a_start + aw;
        let info = &infos[plan.source];
        let codec = exact.then_some(info.codec);
        let tag = format!("{run}-{n}");
        let on_v = |local: f32| {
            progress.set_fraction(map_progress(base_frac, span_frac, v_start, vw, total_w, local));
        };
        let on_a = |local: f32| {
            progress.set_fraction(map_progress(base_frac, span_frac, a_start, aw, total_w, local));
        };
        made.push(make(
            ffmpeg,
            plan,
            &sources[plan.source],
            output,
            info,
            &tag,
            codec,
            encode,
            created,
            cancel,
            &on_v,
            &on_a,
        )?);
        progress.set_fraction(map_progress(base_frac, span_frac, a_start, aw, total_w, 1.0));
    }
    let on_finish = |local: f32| {
        progress
            .set_fraction(map_progress(base_frac, span_frac, cursor_w, finish_w, total_w, local));
    };
    match made.as_slice() {
        [] => anyhow::bail!("nothing to save"),
        [only] if only.scratch => std::fs::rename(&only.path, output)?,
        [only] => ffmpeg
            .remux_for_export_with_progress(&only.path, output, total_dur, cancel, &on_finish)?,
        many => {
            // Each piece carries only the audio tracks its plan lists, so those are the ones compared.
            let used: Vec<StreamInfo> = plans
                .iter()
                .map(|p| StreamInfo { audio_tracks: p.tracks.len() as u8, ..infos[p.source] })
                .collect();
            check_compatible(&used)?;
            let paths: Vec<PathBuf> = many.iter().map(|m| m.path.clone()).collect();
            ffmpeg.concat_with_progress(&paths, output, total_dur, cancel, &on_finish)?;
        }
    }
    progress.set_fraction((base_frac + span_frac).clamp(0.0, 1.0));
    // Opening the output proves it is a real file before we report success.
    ffmpeg.probe(output).map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_piece_args_maps_all_audio_and_honours_encode_snapshot() {
        let snap = EncodeSnapshot { h264_gpu: Some("nvenc"), hevc_gpu: None, threads: 4 };
        let copy_all = trim_piece_args(
            Path::new("in.mp4"),
            Hns::from_secs(1),
            Hns::from_secs(5),
            Path::new("out.mp4"),
            None,
            true,
            snap,
        )
        .unwrap();
        let copy_strs: Vec<String> =
            copy_all.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(copy_strs.windows(2).any(|w| w == ["-map", "0:a?"]));
        assert!(!copy_strs.iter().any(|s| s == "0:a:0?"));

        let exact_h264 = trim_piece_args(
            Path::new("in.mp4"),
            Hns::from_secs(1),
            Hns::from_secs(5),
            Path::new("out.mp4"),
            Some(Codec::H264),
            true,
            snap,
        )
        .unwrap();
        let exact_strs: Vec<String> =
            exact_h264.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(exact_strs.windows(2).any(|w| w == ["-map", "0:a?"]));
        assert!(exact_strs.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));

        let exact_hevc = trim_piece_args(
            Path::new("in.mp4"),
            Hns::from_secs(1),
            Hns::from_secs(5),
            Path::new("out.mp4"),
            Some(Codec::Hevc),
            false,
            snap,
        )
        .unwrap();
        let hevc_strs: Vec<String> =
            exact_hevc.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(hevc_strs.windows(2).any(|w| w == ["-map", "0:a:0?"]));
        assert!(hevc_strs.windows(2).any(|w| w == ["-c:v", "libx265"]));
    }

    #[test]
    fn a_gap_copies_the_clips_format_and_the_pieces_track_count() {
        let info = StreamInfo {
            codec: Codec::H264,
            size: (2560, 1440),
            fps: (144, 1),
            audio_tracks: 3,
            audio_rate: 44_100,
            audio_channels: 1,
        };
        let plan = PiecePlan {
            source: 0,
            trim: None,
            range: (Hns::ZERO, Hns::from_secs(2)),
            reencode: false,
            rebuild_master: false,
            tracks: vec![zc_editor::ffmpeg::AudioTrack {
                edit: zc_editor::ffmpeg::AudioEdit::Keep,
                bitrate_bps: 96_000,
            }],
            gap: true,
        };
        let spec = gap_spec(&plan, &info);
        assert_eq!((spec.codec, spec.size, spec.fps), (Codec::H264, (2560, 1440), (144, 1)));
        assert_eq!((spec.audio_rate, spec.audio_channels), (44_100, 1));
        assert_eq!((spec.audio_tracks, spec.audio_bitrate_bps), (1, 96_000));
        assert_eq!(spec.duration, Hns::from_secs(2));
    }

    #[test]
    fn export_progress_maps_steps_monotonically_across_jobs() {
        let p = ExportProgress::new();
        assert_eq!(p.fraction(), 0.0);
        p.set_fraction(1.5);
        assert_eq!(p.fraction(), 1.0);
        p.set_fraction(-0.2);
        assert_eq!(p.fraction(), 0.0);

        let f0 = map_progress(0.2, 0.4, 2.0, 2.0, 10.0, 0.0);
        let f1 = map_progress(0.2, 0.4, 2.0, 2.0, 10.0, 0.5);
        let f2 = map_progress(0.2, 0.4, 2.0, 2.0, 10.0, 1.0);
        assert!((f0 - 0.28).abs() < 1e-5, "{f0}");
        assert!((f1 - 0.32).abs() < 1e-5, "{f1}");
        assert!((f2 - 0.36).abs() < 1e-5, "{f2}");
    }

    #[test]
    fn step_weights_account_for_reencode_audio_and_concat() {
        let plan_a = PiecePlan {
            source: 0,
            trim: Some((Hns::ZERO, Hns::from_secs(4))),
            range: (Hns::ZERO, Hns::from_secs(4)),
            reencode: true,
            rebuild_master: false,
            tracks: vec![zc_editor::ffmpeg::AudioTrack {
                edit: zc_editor::ffmpeg::AudioEdit::Gain { db: -3.0 },
                bitrate_bps: 160_000,
            }],
            gap: false,
        };
        let plan_b = PiecePlan {
            source: 0,
            trim: None,
            range: (Hns::ZERO, Hns::from_secs(2)),
            reencode: false,
            rebuild_master: false,
            tracks: vec![zc_editor::ffmpeg::AudioTrack {
                edit: zc_editor::ffmpeg::AudioEdit::Keep,
                bitrate_bps: 160_000,
            }],
            gap: true,
        };
        let (weights, finish_w) = step_weights(&[plan_a, plan_b], true);
        assert_eq!(weights.len(), 2);
        assert!(weights[0].0 > 0.0 && weights[0].1 > 0.0);
        assert!(weights[1].0 > 0.0 && weights[1].1 == 0.0);
        assert!(finish_w > 0.0);
    }
}
