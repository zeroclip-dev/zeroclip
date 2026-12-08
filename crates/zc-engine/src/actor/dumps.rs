use std::fs::File;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use time::OffsetDateTime;
use time::macros::format_description;

use zc_core::Hns;
use zc_core::auto_clip;
use zc_core::bookmarks::Marker;
use zc_core::control::EngineEvent;
use zc_core::dvr::{DvrClip, DvrError};
use zc_core::media::{PacketRef, TrackId, TrackInfo};
use zc_core::ports::SourceError;
use zc_core::save_merge::{LastSave, MergePlan, merge_plan};
use zc_core::sink::SinkId;
use zc_core::watchdog::{HealthEvent, WatchdogState};
use zc_mux::pacing::WritePacer;

use crate::disk_dvr;
use crate::output::{self, OutputConfig};
use crate::recorder::{Copied, Recorder};
use crate::spool;

use super::{Actor, MASTER_CATCH_UP, Msg};
/// A tracked game that died while another dump was being written: what its rescue needs once the
/// slot is free.
pub(super) struct WaitingRescue {
    pub(super) pid: u32,
    pub(super) game: String,
    pub(super) exit_code: u32,
}

/// What a clip IO thread writes, which decides what its end reports.
#[derive(Debug)]
pub(super) enum Dump {
    /// A clip: the user's save, an auto clip, or the watchdog's flush (`Actor::flushing` tells them apart).
    Clip {
        game: Option<String>,
        auto: Option<String>,
        end: Hns,
        merge: Option<Merge>,
        auto_merge: Option<AutoMerge>,
    },
    /// The tracked game died: its window, rescued to a `recovery-*.tmp` file.
    Rescue { game: String, exit_code: u32 },
}

/// An auto clip that extended or superseded earlier auto clip(s) on disk.
#[derive(Debug)]
pub(super) struct AutoMerge {
    pub(super) prev: Vec<PathBuf>,
    pub(super) start: Hns,
    pub(super) first_event: Hns,
    pub(super) last_event: Hns,
    pub(super) events: Vec<String>,
}

/// A recent auto clip written to disk, kept so a follow-up or full-round event can merge into
/// one extended clip.
#[derive(Clone, Debug)]
pub(super) struct LastAutoSave {
    pub(super) start: Hns,
    pub(super) end: Hns,
    pub(super) first_event: Hns,
    pub(super) last_event: Hns,
    pub(super) path: PathBuf,
    pub(super) events: Vec<String>,
    pub(super) game: Option<String>,
}

/// A user save: the save moments the clip holds, and the file it replaces when it merged.
#[derive(Debug)]
pub(super) struct Merge {
    /// The previous clip, deleted once this one is written.
    pub(super) prev: Option<PathBuf>,
    /// Save moments in stream time, earliest first.
    pub(super) saves: Vec<Hns>,
}

/// Maximum number of queued non-joining auto clips waiting behind `auto_pending`.
const MAX_AUTO_QUEUE: usize = 16;
/// Maximum number of recent auto clips remembered for post-write merging / round superseding.
const MAX_RECENT_AUTOS: usize = 16;

fn is_kill_family(id: &str) -> bool {
    matches!(id, "kill" | "headshot" | "multi_kill" | "ace")
}

/// An auto clip waiting for the footage after its event, all in the DVR's own time. Events that
/// come close together join it instead of starting another.
pub(super) struct AutoPending {
    /// All event ids included in this clip.
    pub(super) events: Vec<String>,
    /// Where the clip starts: `before` the first event.
    pub(super) start: Hns,
    /// Where the clip ends: `after` the last event.
    pub(super) end: Hns,
    /// When the earliest event happened.
    pub(super) first: Hns,
    /// When the latest event happened.
    pub(super) last: Hns,
    /// Whether this pending clip holds a full-round summary that replaces earlier kill-family ids.
    pub(super) full_round: bool,
    /// When the footage up to `end` exists, on the wall clock.
    pub(super) due: Instant,
}

impl AutoPending {
    /// Summarized display title for all events in this clip.
    #[cfg(test)]
    pub(super) fn title(&self) -> String {
        auto_clip::summarize_events(&self.events)
    }

    /// Joins a batch of events `[batch_first..=batch_last]` if within `window` of `[first..=last]`
    /// (and within `max_span`), or if `full_round` overlaps the same round. Returns whether it
    /// joined.
    #[expect(clippy::too_many_arguments, reason = "pure join check over DVR timestamps")]
    pub(super) fn join_batch(
        &mut self,
        events: &[String],
        batch_first: Hns,
        batch_last: Hns,
        before: Hns,
        after: Hns,
        window: Hns,
        max_span: Hns,
        full_round: bool,
    ) -> bool {
        let gap = if batch_first > self.last {
            batch_first - self.last
        } else if self.first > batch_last {
            self.first - batch_last
        } else {
            Hns::ZERO
        };
        let same_round_overlap = full_round
            && batch_first <= self.last + Hns::from_secs(1)
            && batch_last + Hns::from_secs(1) >= self.first;
        let new_start = self.start.min(batch_first.saturating_sub(before));
        let new_end = self.end.max(batch_last + after);
        if !same_round_overlap {
            if window <= Hns::ZERO || gap > window {
                return false;
            }
            if max_span > Hns::ZERO && (new_end - new_start) > max_span {
                return false;
            }
        }
        self.first = self.first.min(batch_first);
        self.last = self.last.max(batch_last);
        self.start = new_start;
        self.end = new_end;
        if full_round {
            self.events.retain(|e| !is_kill_family(e));
            self.full_round = true;
        }
        self.events.extend(events.iter().cloned());
        true
    }
}

/// Removes a superseded clip and its `.bookmarks`, `.game`, and `.zc-plain.mp4` sidecars,
/// retrying briefly if background remuxing or indexing holds the file open on Windows.
fn remove_superseded_clip(prev: &PathBuf) {
    let _ = std::fs::remove_file(zc_core::bookmarks::sidecar(prev));
    zc_core::game_tag::remove(prev);
    let _ = std::fs::remove_file(prev.with_extension("zc-plain.mp4"));
    for attempt in 0..6 {
        match std::fs::remove_file(prev) {
            Ok(()) => return,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) if attempt < 5 => thread::sleep(Duration::from_millis(50)),
            Err(_) => return,
        }
    }
}

/// How long until the footage up to `end` exists, when the buffer holds footage up to
/// `buffered_to`. Nothing for a time that is already buffered.
pub(super) fn wait_for(end: Hns, buffered_to: Hns) -> Duration {
    end.saturating_sub(buffered_to).to_duration().unwrap_or_default()
}

/// Where an event that happened `ago` before now sits in the DVR's time, when the buffer's newest
/// footage ends at `video_end`. `None` when the buffer holds nothing from that far back.
pub(super) fn past_anchor(video_end: Hns, ago: Hns) -> Option<Hns> {
    if video_end > ago { Some(video_end - ago) } else { None }
}

/// A manual recording, from its start until its IO thread has finished the file.
pub(super) struct ActiveRecording {
    /// The recorder's tee slot. `None` once the recording has been stopped: the spool is
    /// closed and the IO thread is finishing the file.
    pub(super) id: Option<SinkId>,
    /// The file the recording ends up as.
    pub(super) path: PathBuf,
    /// The IO thread that drains the spool into the file.
    pub(super) thread: JoinHandle<()>,
    /// PTS (ticks) of the file's first video keyframe, which is what a bookmark counts from.
    /// `i64::MIN` until the spool has taken one.
    pub(super) origin: Arc<std::sync::atomic::AtomicI64>,
    /// The game active when the recording started, preserved if `release_game` runs before the
    /// IO thread finishes.
    pub(super) game: Option<String>,
}

/// Why a DVR save produced no clip, as its IO thread reports it.
#[derive(Debug, thiserror::Error)]
pub(super) enum ClipError {
    /// The DVR buffer holds no video yet.
    #[error("nothing is buffered yet")]
    NothingBuffered,
    /// The snapshot or the file write failed. The text says why.
    #[error("{0}")]
    Failed(String),
}

/// `2026-10-05 14-03-22.123`: sortable, no colons (Windows forbids them in file
/// names), and milliseconds so two screenshots in one second don't collide.
pub(super) fn file_stamp(t: OffsetDateTime) -> String {
    let format =
        format_description!("[year]-[month]-[day] [hour]-[minute]-[second].[subsecond digits:3]");
    t.format(format).unwrap_or_else(|_| t.unix_timestamp().to_string())
}

/// How many times a save starts over when the ring file is overwritten under it.
pub(super) const RING_RETRIES: u32 = 2;

/// Copies the DVR window that ends at `end` and writes it to a new clip file. Runs on the clip's
/// IO thread, so the copy's short lock holds, the ring reads and the paced disk write all stay
/// off the actor.
pub(super) fn save_clip_file(
    recorder: &Recorder,
    window: Hns,
    end: Hns,
    cfg: &OutputConfig,
    tracks: &[TrackInfo],
    label: &str,
) -> Result<(PathBuf, Hns), ClipError> {
    let copied = recorder
        .plan_clip(window, Some(end))
        .and_then(|plan| recorder.copy_plan(plan))
        .map_err(|e| match e {
            DvrError::Empty => ClipError::NothingBuffered,
            other => ClipError::Failed(other.to_string()),
        })?;
    let create = || output::create_file(&cfg.dir, label, cfg.format.extension());
    write_copied(copied, create, tracks, cfg)
}

/// Writes a crash rescue that was already copied out of the DVR to `path`, a new file.
/// Runs on the clip's IO thread. `create_new` means an unanswered rescue is never overwritten.
fn save_rescue_file(
    copied: Copied,
    path: PathBuf,
    cfg: &OutputConfig,
    tracks: &[TrackInfo],
) -> Result<(PathBuf, Hns), ClipError> {
    // The folder exists from startup, but the user may have removed it since.
    std::fs::create_dir_all(&cfg.dir).map_err(|e| ClipError::Failed(e.to_string()))?;
    let create = || File::create_new(&path).map(|file| (path.clone(), file));
    write_copied(copied, create, tracks, cfg)
}

/// Writes a copied clip to the new file `create` makes. A clip in RAM is written as it is. A
/// disk-mode clip is streamed from the ring file (see [`write_streamed`]).
fn write_copied(
    copied: Copied,
    mut create: impl FnMut() -> io::Result<(PathBuf, File)>,
    tracks: &[TrackInfo],
    cfg: &OutputConfig,
) -> Result<(PathBuf, Hns), ClipError> {
    match copied {
        Copied::Ram(clip) => {
            let (path, file) = create().map_err(|e| ClipError::Failed(e.to_string()))?;
            write_dump(&clip, path, file, tracks, cfg)
        }
        Copied::Disk(mut clip) => write_streamed(create, tracks, cfg, |attempt, write| {
            if attempt > 0 {
                clip.replan();
            }
            clip.stream(write)
        }),
    }
}

/// Writes the packets `stream` hands to its writer into a new file. `stream` gets the attempt
/// number, 0 first. If it fails with [`disk_dvr::Lapped`], some of the clip was overwritten after
/// packets were written: the partial file is removed and `stream` runs again into a fresh file,
/// at most [`RING_RETRIES`] more times. It returns the clip's length.
pub(super) fn write_streamed(
    mut create: impl FnMut() -> io::Result<(PathBuf, File)>,
    tracks: &[TrackInfo],
    cfg: &OutputConfig,
    mut stream: impl FnMut(u32, &mut dyn FnMut(PacketRef<'_>) -> io::Result<()>) -> io::Result<Hns>,
) -> Result<(PathBuf, Hns), ClipError> {
    let failed = |e: io::Error| ClipError::Failed(e.to_string());
    for attempt in 0..=RING_RETRIES {
        let (path, file) = create().map_err(failed)?;
        match output::write_clip_with(file, tracks, cfg, |write| stream(attempt, write)) {
            Ok(duration) => return Ok(finish_dump(path, duration)),
            Err(e) if disk_dvr::is_lapped(&e) => {
                tracing::debug!(attempt, "DVR ring overwritten while saving");
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => return Err(failed(e)),
        }
    }
    Err(ClipError::Failed(
        "The DVR ring file was overwritten while saving, every time it was tried. The disk may \
         be too slow for the buffer; try again."
            .into(),
    ))
}

/// Writes `clip` into `file` at `path` and syncs it (DurableFile::dump, then `sync_all`), so the
/// file is complete on disk before its event goes out.
fn write_dump(
    clip: &DvrClip,
    path: PathBuf,
    file: File,
    tracks: &[TrackInfo],
    cfg: &OutputConfig,
) -> Result<(PathBuf, Hns), ClipError> {
    output::write_clip(clip, file, tracks, cfg).map_err(|e| ClipError::Failed(e.to_string()))?;
    Ok(finish_dump(path, clip.duration()))
}

/// The clip is written. It still plays without its length in the mehd, so a failure to set it is
/// only logged.
fn finish_dump(path: PathBuf, duration: Hns) -> (PathBuf, Hns) {
    if let Err(error) = zc_mux::repair::set_fragment_duration(&path) {
        tracing::warn!(error = %error, "could not set a clip's length");
    }
    (path, duration)
}

impl Actor {
    /// At shutdown, waits for the dump being written, then writes a crash rescue that was waiting
    /// for it. Quitting right after Alt+F10 must not cut the clip short, and quitting right after a
    /// game crash must not lose the rescue: its file stays for the next start's scan.
    pub(super) fn finish_dumps(&mut self) {
        loop {
            if let Some(thread) = self.saving.take() {
                tracing::info!("finishing the clip being saved before exiting");
                if thread.join().is_err() {
                    tracing::error!("clip thread panicked");
                }
            }
            // The slot is free now, so the rescue starts at once and the loop joins it.
            let Some(waiting) = self.rescue_waiting.take() else { break };
            self.run_waiting_rescue(waiting);
        }
    }

    /// Runs a rescue that waited for the dump slot, then lets go of its game, unless another
    /// profiled game took over while it waited. That game's focus already replaced the tracking,
    /// and its buffer is what the rescue gets. A different game's focus skips the Game-mode clear
    /// while a rescue waits, so the dead game's footage is still there.
    pub(super) fn run_waiting_rescue(&mut self, waiting: WaitingRescue) {
        self.rescue(&waiting.game, waiting.exit_code);
        if self.tracked.as_ref().is_some_and(|tracked| tracked.pid == waiting.pid) {
            self.release_game();
        }
    }

    /// Crash rescue: copies the game's window out of the DVR and starts the clip IO
    /// thread writing it to `recovery-<unix_ms>.<ext>.tmp` in the output folder. The file stays
    /// there so Keep is a same-volume rename, and `.tmp` keeps it out of the Clips list until the
    /// user answers. `RecoveryReady` goes out once the file is on disk.
    ///
    /// The copy runs here, not on the IO thread as a save's does: the caller reverts to the
    /// default profile right after, and a resize under a copy in progress would fail it
    /// (`DvrError::Changed`). It is a few short lock holds, once per crash. The caller
    /// checks the dump slot is free, so this is the only copy of the window.
    ///
    /// In disk mode only the staged part is copied here (at most the staging area). The older
    /// footage is streamed from the ring file on the IO thread, like a save's: reading a whole
    /// ring here would block the actor and fill the RAM. The profile switch doesn't touch the
    /// ring (it is sized for the largest window), so the file is still there when it is read.
    pub(super) fn rescue(&mut self, game: &str, exit_code: u32) {
        if !self.settings.dvr.enabled {
            tracing::info!(game, exit_code, "game exited unexpectedly; the DVR buffer is off");
            return;
        }
        let snapshot = match self.video_track.clone() {
            Some(video) => self
                .recorder
                .plan_clip(self.status.buffer_window, None)
                .and_then(|plan| self.recorder.copy_plan(plan))
                .map(|copied| (video, copied)),
            None => Err(DvrError::Empty),
        };
        let (video, copied) = match snapshot {
            Ok(found) => found,
            Err(DvrError::Empty) => {
                self.emit(EngineEvent::Warning(format!(
                    "{game} closed unexpectedly, but nothing was buffered yet."
                )));
                return;
            }
            Err(error) => {
                tracing::error!(game, %error, "crash rescue: the buffer couldn't be copied");
                self.emit(EngineEvent::Error(format!("Couldn't rescue {game}'s footage: {error}")));
                return;
            }
        };
        let (tracks, cfg) = self.dump_output(video, None, Some(game));
        // Milliseconds, so two rescues never share a name. `create_new` still refuses a name in
        // use rather than overwrite an unanswered rescue.
        let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let path = cfg.dir.join(format!("recovery-{unix_ms}.{}.tmp", cfg.format.extension()));
        let dump = Dump::Rescue { game: game.to_owned(), exit_code };
        self.spawn_dump(dump, move || save_rescue_file(copied, path, &cfg, &tracks));
    }

    /// Runs on the engine thread, off the hot path, so a ~100 ms PNG encode is fine.
    pub(super) fn take_screenshot(&mut self) {
        let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
        let dir = self.media_dir("Screenshots");
        let path = dir.join(format!("ZeroClip {}.png", file_stamp(now)));
        let result = match self.ports.video.as_mut() {
            Some(video) if self.status.capturing => std::fs::create_dir_all(&dir)
                .map_err(|e| SourceError::Other(e.to_string()))
                .and_then(|()| video.screenshot(&path)),
            _ => Err(SourceError::Other("capture isn't running".into())),
        };
        match result {
            Ok(()) => self.emit(EngineEvent::ScreenshotSaved { path }),
            Err(e) => self.emit(EngineEvent::Error(format!("Screenshot failed: {e}"))),
        }
    }

    /// Marks this moment of the running recording (a manual one or the game's session), for the
    /// editor and the player to show. The time is on the video's own clock: the end of the newest
    /// frame, from the recording's first keyframe.
    pub(super) fn bookmark(&mut self) {
        let Some(recording) = self.recording.as_ref().filter(|r| r.id.is_some()) else {
            // No file to mark, but a clip cut from the buffer can still keep it.
            let video_end = self.recorder.video_end();
            self.remember_marker(None, video_end);
            self.emit(EngineEvent::Warning(
                "Bookmarks need a recording: start one, or turn on session recording in the game's profile."
                    .into(),
            ));
            return;
        };
        // The file's clock starts at its first keyframe, so count from there on the session
        // timeline. Before the first keyframe the mark is the file's start.
        let video_end = self.recorder.video_end();
        let at = self.session_time(recording, video_end);
        let path = recording.path.clone();
        self.remember_marker(None, video_end);
        match zc_core::bookmarks::add(&path, at) {
            Ok(()) => self.emit(EngineEvent::BookmarkAdded { at }),
            Err(e) => self.emit(EngineEvent::Error(format!("Couldn't save the bookmark: {e}"))),
        }
    }

    /// `dvr_at` on `recording`'s own clock, which starts at its first keyframe (zero before it).
    fn session_time(&self, recording: &ActiveRecording, dvr_at: Hns) -> Hns {
        let origin = recording.origin.load(std::sync::atomic::Ordering::Relaxed);
        if origin == i64::MIN {
            Hns::ZERO
        } else {
            dvr_at.saturating_sub(Hns(origin)).max(Hns::ZERO)
        }
    }

    /// Keeps a marker at `dvr_at` for the clips cut from the buffer, deduping identical
    /// `(kind, dvr_at)` within 100 ms. Returns `true` if a new marker was added.
    pub(super) fn remember_marker(&mut self, kind: Option<String>, dvr_at: Hns) -> bool {
        const KEEP: usize = 256;
        let dup = self.markers.iter().rev().take(32).any(|m| {
            m.kind == kind && (m.at - dvr_at).ticks().abs() <= Hns::from_millis(100).ticks()
        });
        if dup {
            return false;
        }
        if self.markers.len() >= KEEP {
            self.markers.remove(0);
        }
        self.markers.push(Marker { at: dvr_at, kind });
        true
    }

    /// An auto clip event at `dvr_at`: kept for buffer clips, and written to the session
    /// recording's file when one is running.
    pub(super) fn note_marker(&mut self, kind: Option<String>, dvr_at: Hns) {
        if !self.remember_marker(kind.clone(), dvr_at) {
            return;
        }
        if let Some(recording) = self.recording.as_ref().filter(|r| r.id.is_some()) {
            let marker = Marker { at: self.session_time(recording, dvr_at), kind };
            if let Err(e) = zc_core::bookmarks::add_marker(&recording.path, &marker) {
                tracing::warn!(error = %e, "couldn't save an event marker");
            }
        }
    }

    /// Starts a manual recording, or stops it. One recording at a time.
    pub(super) fn toggle_recording(&mut self) {
        match &self.recording {
            None => self.start_recording("recording"),
            Some(ActiveRecording { id: Some(_), .. }) => self.stop_recording(),
            // The last recording is still being finished, so its file isn't free yet.
            Some(ActiveRecording { id: None, .. }) => {
                self.emit(EngineEvent::Warning("Still finishing the last recording.".into()));
            }
        }
    }

    /// Starts a recording into a new file in the output folder. Packets reach it through the
    /// spool, which an IO thread drains into the file. The DVR keeps buffering.
    pub(super) fn start_recording(&mut self, label: &str) {
        let Some(video) = self.ports.video.as_ref().and_then(|video| video.format()) else {
            self.emit(EngineEvent::Warning("Nothing to record yet.".into()));
            return;
        };
        let game = self.active_game_name();
        let tracks: Vec<TrackInfo> =
            std::iter::once(video).chain(self.audio_tracks.iter().cloned()).collect();
        // Recordings stream at the encode bitrate. Pacing is for DVR dumps, which come in bursts.
        let cfg = OutputConfig {
            pacer: WritePacer::unlimited(),
            ..OutputConfig::from_settings(&self.settings, self.media_dir("Recordings"), self.drive)
        };
        let (partial, container) = match output::create_recording(&cfg, &tracks, label) {
            Ok(created) => created,
            Err(e) => {
                self.emit(EngineEvent::Error(format!("Couldn't start the recording: {e}")));
                return;
            }
        };

        let (tee_writer, reader) = spool::spool();
        let origin = tee_writer.origin();
        let path = spool::final_path(&partial);
        let inbox = self.inbox.clone();
        let io_partial = partial.clone();
        let spawned = thread::Builder::new().name("zc-io-recording".into()).spawn(move || {
            // A panic must still end the recording, or the actor would wait for it forever.
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                spool::drain(reader, container, &io_partial)
            }))
            .unwrap_or_else(|_| Err(io::Error::other("the recording thread panicked")));
            // Fails only while the engine is shutting down, when nobody needs the result.
            let _ = inbox.send(Msg::RecordingEnded(result));
        });
        let io_thread = match spawned {
            Ok(io_thread) => io_thread,
            Err(e) => {
                output::discard_recording(&partial);
                self.emit(EngineEvent::Error(format!("Couldn't start the recording: {e}")));
                return;
            }
        };
        // Attached only once the IO thread exists, so a failed spawn never leaves a writer
        // feeding a spool that nothing reads.
        let id = self.recorder.attach(Box::new(tee_writer));
        self.recording = Some(ActiveRecording {
            id: Some(id),
            path: path.clone(),
            thread: io_thread,
            origin,
            game,
        });
        self.status.recording = true;
        self.publish_status();
        tracing::info!(path = %path.display(), "recording started");
        self.emit(EngineEvent::RecordingStarted { path });
    }

    /// Stops the recording. Closing the spool lets the IO thread drain what is left, finish the
    /// file, and report back with `Msg::RecordingEnded`. The actor doesn't wait for that.
    pub(super) fn stop_recording(&mut self) {
        let Some(recording) = self.recording.as_mut() else { return };
        let Some(id) = recording.id.take() else { return };
        drop(self.recorder.detach(id));
        tracing::info!(path = %recording.path.display(), "recording stopped");
    }

    /// The IO thread has finished the file, or has given up on it. The thread sends this just
    /// before it exits, so the join returns at once.
    pub(super) fn on_recording_ended(&mut self, result: io::Result<(PathBuf, Hns)>) {
        let Some(recording) = self.recording.take() else {
            tracing::warn!("a recording ended that the engine wasn't tracking");
            return;
        };
        if recording.thread.join().is_err() {
            tracing::error!("recording thread panicked");
        }
        // Still attached only if the IO thread gave up on a disk error. Detach it, so the
        // recorder stops feeding a spool that nothing reads.
        if let Some(id) = recording.id {
            drop(self.recorder.detach(id));
        }
        self.status.recording = false;
        self.publish_status();
        if self.tracked.as_mut().is_some_and(|t| std::mem::take(&mut t.session_pending)) {
            self.start_session();
        }
        match result {
            Ok((path, duration)) => {
                tracing::info!(path = %path.display(), "recording saved");
                self.emit(EngineEvent::RecordingStopped { path, duration, game: recording.game });
            }
            Err(e) => {
                tracing::error!(error = %e, "recording failed");
                self.emit(EngineEvent::Error(format!("Recording failed: {e}")));
            }
        }
    }

    /// At shutdown, stops the recording and waits for its IO thread, so the file is finished
    /// before the engine exits. The engine is exiting anyway, so this is the one wait on a drain.
    pub(super) fn finish_recording(&mut self) {
        let Some(mut recording) = self.recording.take() else { return };
        if let Some(id) = recording.id.take() {
            drop(self.recorder.detach(id));
        }
        if recording.thread.join().is_err() {
            tracing::error!("recording thread panicked");
        }
        tracing::info!(path = %recording.path.display(), "recording closed at shutdown");
    }

    /// Saves the DVR's last `buffer_window` to a new clip file. The actor only checks the state
    /// and starts the IO thread. The snapshot and the disk write happen there, and the result
    /// comes back as `Msg::ClipWritten`.
    /// Returns whether the clip thread started.
    pub(super) fn save_clip(&mut self) -> bool {
        if !self.settings.dvr.enabled {
            self.emit(EngineEvent::Warning("The DVR buffer is off (Settings, DVR buffer).".into()));
            return false;
        }
        // A press during a save is refused, not queued: two copies of the window at once would
        // double the RAM a dump takes.
        if self.saving.is_some() {
            self.emit(EngineEvent::Warning("Still saving the previous clip.".into()));
            return false;
        }
        // The buffer outlives a pause, so the track comes from the last encoder, not the
        // running one.
        let Some(video) = self.video_track.clone() else {
            self.emit(EngineEvent::Warning("Nothing to save yet: capture hasn't started.".into()));
            return false;
        };
        self.emit(EngineEvent::ClipSaving);
        let end = self.recorder.video_end();
        let oldest = end.saturating_sub(self.recorder.buffered());
        // ponytail: a stat on the actor thread; a file deleted after this check just fails the
        // later remove, which is ignored.
        let prev = self.last_save.as_ref().filter(|l| l.path.exists());
        let plan = merge_plan(prev, end, self.settings.dvr.merge_window_secs, oldest);
        let (window, merge) = match (plan, prev) {
            (MergePlan::Extend { from, saves }, Some(prev)) => {
                (end - from, Merge { prev: Some(prev.path.clone()), saves })
            }
            _ => (self.status.buffer_window, Merge { prev: None, saves: vec![end] }),
        };
        self.spawn_clip("clip".into(), window, video, Some(end), None, Some(merge), None)
    }

    /// Subtracts time spent with capture paused (e.g., alt-tabbed during scoreboard) from a
    /// wall-clock `ago` so late `AutoClipAgo` events still land at the right DVR timestamp.
    pub(super) fn adjust_ago_for_pause(&self, ago: Hns) -> Hns {
        let Some(paused_at) = self.capture_paused_since else {
            return ago;
        };
        let paused_hns = Hns::from(Instant::now().saturating_duration_since(paused_at));
        ago.saturating_sub(paused_hns)
    }

    /// Buffers or joins one or more auto-clip events `[ (event_id, dvr_at) ]`.
    pub(super) fn on_auto_batch(
        &mut self,
        events: Vec<(String, Hns)>,
        before: Hns,
        after: Hns,
        full_round: bool,
    ) {
        let a = &self.settings.auto_clips;
        if !a.enabled
            || !self.settings.dvr.enabled
            || self.video_track.is_none()
            || events.is_empty()
        {
            return;
        }
        let join = Hns::from_secs(i64::from(a.join_secs));
        let buffered_to = self.recorder.video_end();
        let max_span = self.status.buffer_window.max(before + after);

        let mut ids = Vec::with_capacity(events.len());
        let mut batch_first = events[0].1;
        let mut batch_last = events[0].1;
        // For `full_round` updates, match incoming events 1-to-1 against markers that existed
        // before this batch so previously recorded round kills aren't duplicated while new rapid
        // kills in the same batch are still recorded.
        let mut matched_markers: Vec<usize> = Vec::new();
        let mut to_note: Vec<(String, Hns)> = Vec::new();
        for (id, at) in events {
            let already_recorded = if full_round {
                let tol = Hns::from_secs(1).ticks();
                if let Some(idx) = self.markers.iter().enumerate().position(|(idx, m)| {
                    !matched_markers.contains(&idx)
                        && m.kind.as_deref() == Some(id.as_str())
                        && (m.at - at).ticks().abs() <= tol
                }) {
                    matched_markers.push(idx);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !already_recorded {
                to_note.push((id.clone(), at));
            }
            batch_first = batch_first.min(at);
            batch_last = batch_last.max(at);
            ids.push(id);
        }
        for (id, at) in to_note {
            self.note_marker(Some(id), at);
        }

        if let Some(pending) = &mut self.auto_pending {
            if (join > Hns::ZERO || full_round)
                && pending.join_batch(
                    &ids,
                    batch_first,
                    batch_last,
                    before,
                    after,
                    join,
                    max_span,
                    full_round,
                )
            {
                pending.due = Instant::now() + wait_for(pending.end, buffered_to);
                return;
            }
            if let Some(last_q) = self.auto_queue.back_mut()
                && (join > Hns::ZERO || full_round)
                && last_q.join_batch(
                    &ids,
                    batch_first,
                    batch_last,
                    before,
                    after,
                    join,
                    max_span,
                    full_round,
                )
            {
                last_q.due = Instant::now() + wait_for(last_q.end, buffered_to);
                return;
            }
            if self.auto_queue.len() < MAX_AUTO_QUEUE {
                let end = batch_last + after;
                self.auto_queue.push_back(AutoPending {
                    events: ids,
                    start: batch_first.saturating_sub(before),
                    end,
                    first: batch_first,
                    last: batch_last,
                    full_round,
                    due: Instant::now() + wait_for(end, buffered_to),
                });
            }
        } else {
            let end = batch_last + after;
            self.auto_pending = Some(AutoPending {
                events: ids,
                start: batch_first.saturating_sub(before),
                end,
                first: batch_first,
                last: batch_last,
                full_round,
                due: Instant::now() + wait_for(end, buffered_to),
            });
        }
    }

    /// Cuts the waiting auto clip, from where it starts to where its last event's footage ends,
    /// merging into previous auto clip(s) on disk when within `join_secs` or superseded by a
    /// `full_round` summary.
    pub(super) fn finish_auto_clip(&mut self, now: Instant) {
        if !self.settings.dvr.enabled || !self.settings.auto_clips.enabled {
            self.auto_pending = None;
            self.auto_queue.clear();
            return;
        }
        // One dump at a time: a save already being written finishes first.
        if self.saving.is_some() {
            if let Some(pending) = &mut self.auto_pending {
                pending.due = now + Duration::from_millis(250);
            }
            return;
        }
        let Some(pending) = self.auto_pending.take() else { return };
        self.auto_pending = self.auto_queue.pop_front();
        let Some(video) = self.video_track.clone() else { return };

        let video_end = self.recorder.video_end();
        let buffer_oldest = video_end.saturating_sub(self.recorder.buffered());
        let join = Hns::from_secs(i64::from(self.settings.auto_clips.join_secs));
        let active_game = self.active_game_name();
        let max_span = self.status.buffer_window.max(pending.end.saturating_sub(pending.start));

        let mut superseded: Vec<usize> = Vec::new();
        if pending.full_round {
            let tol = Hns::from_secs(1);
            for (idx, last) in self.recent_autos.iter().enumerate() {
                if last.game != active_game || !last.path.exists() || last.start < buffer_oldest {
                    continue;
                }
                let same_round = last.first_event >= pending.first.saturating_sub(tol)
                    && last.last_event <= pending.last + tol;
                let gap = if pending.first > last.last_event {
                    pending.first - last.last_event
                } else if last.first_event > pending.last {
                    last.first_event - pending.last
                } else {
                    Hns::ZERO
                };
                let merged_start = last.start.min(pending.start).max(buffer_oldest);
                let merged_end = last.end.max(pending.end).min(video_end);
                let within_join = join > Hns::ZERO
                    && gap <= join
                    && merged_end > merged_start
                    && (merged_end - merged_start) <= max_span;
                if same_round || within_join {
                    superseded.push(idx);
                }
            }
        } else if let Some((idx, last)) =
            self.recent_autos.iter().enumerate().next_back().filter(|(_, last)| {
                if join <= Hns::ZERO || last.game != active_game || !last.path.exists() {
                    return false;
                }
                if last.start < buffer_oldest {
                    return false;
                }
                let gap = if pending.first > last.last_event {
                    pending.first - last.last_event
                } else if last.last_event > pending.last {
                    // Past-anchored events arriving out of order must not merge across huge gaps.
                    last.last_event - pending.last
                } else {
                    Hns::ZERO
                };
                let overlaps = pending.start <= last.end && pending.end >= last.start;
                if gap > join && !overlaps {
                    return false;
                }
                let merged_start = last.start.min(pending.start);
                let merged_end = last.end.max(pending.end).min(video_end);
                merged_end > merged_start && (merged_end - merged_start) <= max_span
            })
        {
            let _ = last;
            superseded.push(idx);
        }

        let (start, end, first_event, last_event, events, prev) = if superseded.is_empty() {
            (
                pending.start.max(buffer_oldest),
                pending.end.min(video_end),
                pending.first,
                pending.last,
                pending.events.clone(),
                Vec::new(),
            )
        } else {
            let mut start = pending.start;
            let mut end = pending.end;
            let mut first_event = pending.first;
            let mut last_event = pending.last;
            let mut combined = Vec::new();
            let mut prev = Vec::with_capacity(superseded.len());
            for idx in superseded {
                let last = &self.recent_autos[idx];
                start = start.min(last.start);
                end = end.max(last.end);
                first_event = first_event.min(last.first_event);
                last_event = last_event.max(last.last_event);
                if pending.full_round {
                    combined.extend(last.events.iter().filter(|e| !is_kill_family(e)).cloned());
                } else {
                    combined.extend(last.events.iter().cloned());
                }
                prev.push(last.path.clone());
            }
            combined.extend(pending.events.iter().cloned());
            (start.max(buffer_oldest), end.min(video_end), first_event, last_event, combined, prev)
        };

        if end <= start {
            return;
        }
        let title = auto_clip::summarize_events(&events);
        let label = auto_clip::file_label(&title);
        let auto_merge = AutoMerge { prev, start, first_event, last_event, events };
        self.spawn_clip(label, end - start, video, Some(end), Some(title), None, Some(auto_merge));
    }

    /// Starts the clip IO thread, which snapshots the last `window` of the DVR and writes it to a
    /// new `label` file, then reports `Msg::ClipWritten`. Returns whether the thread started; if
    /// not, the error has been reported.
    #[expect(clippy::too_many_arguments, reason = "internal clip IO spawner")]
    fn spawn_clip(
        &mut self,
        label: String,
        window: Hns,
        video: TrackInfo,
        end: Option<Hns>,
        auto: Option<String>,
        merge: Option<Merge>,
        auto_merge: Option<AutoMerge>,
    ) -> bool {
        let game = self.active_game_name();
        let (tracks, cfg) = self.dump_output(video, Some(window), game.as_deref());
        // The clip ends at the press. The Master mix trails real time, so when it runs the
        // copy waits until the mix has reached that point.
        let end = end.unwrap_or_else(|| self.recorder.video_end());
        let catch_up = if self.audio_tracks.iter().any(|t| t.track == TrackId::Master) {
            MASTER_CATCH_UP
        } else {
            Duration::ZERO
        };
        let recorder = Arc::clone(&self.recorder);
        let mut prev_paths: Vec<PathBuf> = Vec::new();
        if let Some(p) = merge.as_ref().and_then(|m| m.prev.clone()) {
            prev_paths.push(p);
        }
        if let Some(m) = auto_merge.as_ref() {
            prev_paths.extend(m.prev.iter().cloned());
        }
        let merge_saves = merge.as_ref().filter(|m| m.prev.is_some()).map(|m| m.saves.clone());
        let markers = self.markers.clone();
        self.spawn_dump(Dump::Clip { game, auto, end, merge, auto_merge }, move || {
            if !catch_up.is_zero() {
                thread::sleep(catch_up);
            }
            let written = save_clip_file(&recorder, window, end, &cfg, &tracks, &label)?;
            let (ref path, duration) = written;
            let start = end.saturating_sub(duration);
            // Write `.bookmarks` sidecars on the IO thread so shutdown never loses them and the
            // actor thread stays off the disk.
            for m in zc_core::bookmarks::shifted_window(&markers, start, end) {
                if let Err(e) = zc_core::bookmarks::add_marker(path, &m) {
                    tracing::warn!(error = %e, "couldn't save a clip marker");
                    break;
                }
            }
            if let Some(saves) = &merge_saves {
                for at in saves {
                    let marker = Marker { at: at.saturating_sub(start), kind: None };
                    if let Err(e) = zc_core::bookmarks::add_marker(path, &marker) {
                        tracing::warn!(error = %e, "couldn't save a save marker");
                        break;
                    }
                }
            }
            // The merged clip replaces the previous one(s), but only once it is fully written and
            // really on disk. On IO thread, like the write.
            if !prev_paths.is_empty() && std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
                for prev in &prev_paths {
                    remove_superseded_clip(prev);
                }
            }
            Ok(written)
        })
    }

    /// The tracks and output settings for a dump whose video track is `video`. Dumps come in
    /// bursts, so they are paced on a spinning disk, and always once the watchdog saw a slow one.
    fn dump_output(
        &self,
        video: TrackInfo,
        window: Option<Hns>,
        game_override: Option<&str>,
    ) -> (Vec<TrackInfo>, OutputConfig) {
        // An app that made no sound in the clip's window gets no track. `None` keeps them all.
        let silent: Vec<TrackId> = window
            .map(|w| {
                self.ports
                    .app_audio
                    .iter()
                    .filter(|(_, source)| !source.audible_within(w))
                    .map(|(_, source)| source.track())
                    .collect()
            })
            .unwrap_or_default();
        let tracks: Vec<TrackInfo> = std::iter::once(video)
            .chain(self.audio_tracks.iter().filter(|t| !silent.contains(&t.track)).cloned())
            .collect();
        let dir = if game_override.is_some() {
            self.media_dir_for("Clips", game_override)
        } else {
            self.media_dir("Clips")
        };
        let mut cfg = OutputConfig::from_settings(&self.settings, dir, self.drive);
        if self.pace_dumps {
            let hdd_rate = u64::from(self.settings.storage.hdd_write_mb_per_sec) * 1_000_000;
            cfg.pacer = WritePacer::limited(hdd_rate);
        }
        (tracks, cfg)
    }

    /// Starts the clip IO thread on `job`, which writes one dump, and reports what it returns as
    /// `Msg::ClipWritten` with `dump`. Takes the one dump slot (`saving`), so callers check
    /// it is free. Returns whether the thread started; if not, the error has been reported.
    fn spawn_dump(
        &mut self,
        dump: Dump,
        job: impl FnOnce() -> Result<(PathBuf, Hns), ClipError> + Send + 'static,
    ) -> bool {
        let inbox = self.inbox.clone();
        let spawned = thread::Builder::new().name("zc-io-clip".into()).spawn(move || {
            // A panic must still report back, or `saving` stays set and refuses every later save.
            let result = panic::catch_unwind(AssertUnwindSafe(job))
                .unwrap_or_else(|_| Err(ClipError::Failed("the clip thread panicked".into())));
            // Fails only while the engine is shutting down, when nobody needs the result.
            let _ = inbox.send(Msg::ClipWritten(dump, result));
        });
        match spawned {
            // The result comes back through the inbox; the handle is joined then, or at shutdown.
            Ok(thread) => {
                self.saving = Some(thread);
                true
            }
            Err(e) => {
                self.emit(EngineEvent::Error(format!("Couldn't save the clip: {e}")));
                false
            }
        }
    }

    /// The watchdog's FLUSHING step: writes everything the DVR holds to its own
    /// `recovered` file, because the buffer restarts empty when capture resumes. It is a normal
    /// dump on the clip IO thread, so `Flushed` comes from [`on_clip_written`](Self::on_clip_written)
    /// and the actor never waits on the disk. Returns `Flushed` at once when there is nothing to
    /// write, and `None` while the write (or a save it waits behind) runs.
    pub(super) fn start_flush(&mut self) -> Option<HealthEvent> {
        // One dump at a time: a save already running finishes first, and its end starts this.
        if self.saving.is_some() {
            return None;
        }
        match self.video_track.clone() {
            Some(video) if self.settings.dvr.enabled => {
                // The whole buffer, not the profile's window: the ring may hold more, and all of
                // it is about to be cleared.
                self.flushing = self.spawn_clip(
                    "recovered".into(),
                    Hns(i64::MAX),
                    video,
                    None,
                    None,
                    None,
                    None,
                );
                (!self.flushing).then_some(HealthEvent::Flushed)
            }
            _ => Some(HealthEvent::Flushed),
        }
    }

    /// The clip's IO thread has finished, or given up. Clears `saving`, so the next press is taken,
    /// and starts a rescue or a flush that was waiting for it.
    pub(super) fn on_clip_written(
        &mut self,
        dump: Dump,
        result: Result<(PathBuf, Hns), ClipError>,
    ) {
        // The thread sends this just before it exits, so the join returns at once.
        if let Some(thread) = self.saving.take()
            && thread.join().is_err()
        {
            tracing::error!("clip thread panicked");
        }
        let flushed =
            std::mem::take(&mut self.flushing) || std::mem::take(&mut self.flush_deferred);
        match dump {
            Dump::Rescue { game, exit_code } => self.on_rescue_written(game, exit_code, result),
            Dump::Clip { game, auto, end, merge, auto_merge } => {
                self.on_dump_written(flushed, game, auto, end, merge, auto_merge, result);
                // The save the user chose for a closed game is written (or failed): start fresh.
                if self.exit_saving {
                    self.finish_exit();
                }
            }
        }
        // The rescue first: a flush moving on below ends in RESUMING, which clears the buffer.
        // The flush then waits behind the rescue's write, and starts at its end.
        if let Some(waiting) = self.rescue_waiting.take() {
            self.run_waiting_rescue(waiting);
        }
        if flushed {
            if self.saving.is_some() {
                // A waiting rescue is still streaming from DiskRing; defer `Flushed` until it
                // finishes so `reinit()` -> `recorder.clear()` does not invalidate the ring.
                self.flush_deferred = true;
            } else {
                // Even a failed flush moves on: staying stuck in FLUSHING would end capture for good.
                self.on_health(HealthEvent::Flushed);
            }
        } else if self.watchdog.as_ref().is_some_and(|w| w.state() == WatchdogState::Flushing)
            && let Some(event) = self.start_flush()
        {
            // The flush was waiting behind this save. `start_flush` found nothing to write.
            self.on_health(event);
        }
    }

    /// Reports a written rescue: the prompt's `RecoveryReady`, or why there is no file.
    fn on_rescue_written(
        &mut self,
        game: String,
        exit_code: u32,
        result: Result<(PathBuf, Hns), ClipError>,
    ) {
        match result {
            Ok((path, duration)) => {
                tracing::warn!(
                    game,
                    exit_code,
                    path = %path.display(),
                    "game exited unexpectedly; buffer rescued"
                );
                self.emit(EngineEvent::RecoveryReady { path, game, duration });
            }
            Err(error) => {
                tracing::error!(game, exit_code, %error, "crash rescue failed");
                self.emit(EngineEvent::Error(format!("Couldn't rescue {game}'s footage: {error}")));
            }
        }
    }

    /// Reports a written clip or flush.
    #[expect(clippy::too_many_arguments, reason = "internal completion handler")]
    fn on_dump_written(
        &mut self,
        flushed: bool,
        game: Option<String>,
        auto: Option<String>,
        end: Hns,
        merge: Option<Merge>,
        auto_merge: Option<AutoMerge>,
        result: Result<(PathBuf, Hns), ClipError>,
    ) {
        match result {
            Ok((path, duration)) => {
                tracing::info!(path = %path.display(), "clip saved");
                // The clip is the `duration` of footage that ends at `end`.
                let start = end.saturating_sub(duration);
                let mut merged = false;
                if let Some(Merge { prev, saves }) = merge {
                    merged = prev.is_some();
                    self.last_save = Some(LastSave { start, at: end, path: path.clone(), saves });
                }
                if let Some(AutoMerge {
                    prev,
                    start: auto_start,
                    first_event,
                    last_event,
                    events,
                }) = auto_merge
                {
                    merged = merged || !prev.is_empty();
                    if !prev.is_empty() {
                        self.recent_autos.retain(|a| !prev.contains(&a.path));
                    }
                    self.recent_autos.push(LastAutoSave {
                        start: auto_start.max(start),
                        end,
                        first_event,
                        last_event,
                        path: path.clone(),
                        events,
                        game: game.clone(),
                    });
                    while self.recent_autos.len() > MAX_RECENT_AUTOS {
                        self.recent_autos.remove(0);
                    }
                }
                if flushed {
                    self.emit(EngineEvent::Warning(format!(
                        "The encoder failed and is restarting; the footage so far was saved to {}.",
                        path.display()
                    )));
                }
                self.emit(EngineEvent::ClipSaved { path, duration, game, auto, merged });
            }
            // An empty buffer has nothing to rescue, so the flush says nothing about it.
            Err(ClipError::NothingBuffered) if flushed => {}
            Err(ClipError::NothingBuffered) => {
                self.emit(EngineEvent::Warning("Nothing to save yet.".into()));
            }
            Err(ClipError::Failed(reason)) => {
                tracing::error!(error = %reason, "clip save failed");
                self.emit(EngineEvent::Error(format!("Couldn't save the clip: {reason}")));
            }
        }
    }
}
