mod dumps;
mod focus;
mod settings;
#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zc_core::Hns;
use zc_core::bookmarks::Marker;
use zc_core::control::{Command, EngineEvent, EngineStatus};
use zc_core::dvr::DvrConfig;
use zc_core::focus_prompt::{self, is_shell_or_overlay};
use zc_core::game_exit::{ExitChoice, ExitPrompt};
use zc_core::hotkey::{ChordMatcher, HotkeyEvent};
use zc_core::media::TrackInfo;
use zc_core::ports::{
    AudioSource, Emit, InputSource, LockMemory, OsEvent, SeekPenalty, TotalMemory, VideoSource,
    VideoStart,
};
use zc_core::profile::exe_name;
use zc_core::save_merge::LastSave;
use zc_core::settings::{CaptureMode, DvrStorage, MicMode, Settings};
use zc_core::watchdog::{HealthEvent, Watchdog};
use zc_mux::pacing::DriveKind;

use crate::auto_feed::{Feeds, Sink};
use crate::disk_dvr::Persister;
use crate::recorder::{Recorder, RecorderStats};

use self::dumps::{
    ActiveRecording, AutoPending, ClipError, Dump, LastAutoSave, WaitingRescue, past_anchor,
};
#[cfg(test)]
use self::dumps::{RING_RETRIES, file_stamp, save_clip_file, wait_for, write_streamed};
use self::focus::{Candidate, Focus, GameCapture, PauseGrace, PendingFocus, PendingKind, Tracked};
#[cfg(test)]
use self::focus::{CaptureDecision, PAUSE_GRACE, capture_decision};
use self::settings::{audio_restart_needed, bindings, dvr_config, resolve_output_dir};
#[cfg(test)]
use self::settings::{
    clamp_for, configured_audio_tracks, dvr_for, screen_target, staging_config,
    video_format_changed, video_start,
};
/// Rebuilt audio adapters returned by [`Ports::rebuild_audio`].
#[derive(Default)]
pub struct AudioPorts {
    /// Game audio loopback (`zc-audio`).
    pub game_audio: Option<Box<dyn AudioSource>>,
    /// Microphone (`zc-audio`).
    pub mic: Option<Box<dyn AudioSource>>,
    /// Per-app audio tracks (`zc-audio`), one per enabled `AppTrack` in settings order.
    pub app_audio: Vec<(String, Box<dyn AudioSource>)>,
    /// The Master mix, track 1 (`zc-audio`).
    pub master_audio: Option<Box<dyn AudioSource>>,
}

impl fmt::Debug for AudioPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioPorts")
            .field("game_audio", &self.game_audio.is_some())
            .field("mic", &self.mic.is_some())
            .field("app_audio", &self.app_audio.len())
            .field("master_audio", &self.master_audio.is_some())
            .finish()
    }
}

/// The platform adapters the engine drives. Every one is optional: the app runs,
/// and the UI works, before the phase that delivers a given adapter lands.
#[derive(Default)]
pub struct Ports {
    /// GPU capture + encode (`zc-video`, Phase 1).
    pub video: Option<Box<dyn VideoSource>>,
    /// Game audio loopback (`zc-audio`, Phase 2).
    pub game_audio: Option<Box<dyn AudioSource>>,
    /// Microphone (`zc-audio`, Phase 2).
    pub mic: Option<Box<dyn AudioSource>>,
    /// Per-app audio tracks (`zc-audio`), one per enabled `AppTrack` in settings order, each
    /// with the label its container track gets. They start after the mic and before Master.
    pub app_audio: Vec<(String, Box<dyn AudioSource>)>,
    /// The Master mix, track 1 (`zc-audio`). Starts after the sources above, and only if
    /// one of them started.
    pub master_audio: Option<Box<dyn AudioSource>>,
    /// Rebuilds the audio sources and Master mix when audio settings change. `None` keeps the
    /// initial adapters (used by synthetic tests).
    pub rebuild_audio: Option<fn(&Settings) -> AudioPorts>,
    /// Raw Input hotkeys + foreground tracking (`zc-input`, Phase 2).
    pub input: Option<Box<dyn InputSource>>,
    /// Drive-type probe for the output folder (`zc-win`). Without it the drive is
    /// unknown, and DVR dumps are not paced.
    pub seek_penalty: Option<SeekPenalty>,
    /// Pins the DVR rings in RAM (`zc-win`). Without it the rings can be paged out.
    pub lock_memory: Option<LockMemory>,
    /// Reports the machine's physical RAM (`zc-win`). Without it the settings' RAM ceiling
    /// stands unchanged.
    pub total_memory: Option<TotalMemory>,
}

impl fmt::Debug for Ports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ports")
            .field("video", &self.video.is_some())
            .field("game_audio", &self.game_audio.is_some())
            .field("mic", &self.mic.is_some())
            .field("app_audio", &self.app_audio.len())
            .field("master_audio", &self.master_audio.is_some())
            .field("rebuild_audio", &self.rebuild_audio.is_some())
            .field("input", &self.input.is_some())
            .field("seek_penalty", &self.seek_penalty.is_some())
            .field("lock_memory", &self.lock_memory.is_some())
            .field("total_memory", &self.total_memory.is_some())
            .finish()
    }
}

/// Everything the engine needs to start.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// User settings.
    pub settings: Settings,
    /// Where files go when the settings don't name a folder (the app passes
    /// `<Videos>\ZeroClip`).
    pub default_output_dir: PathBuf,
}

/// Engine failures.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The engine thread has exited; commands can't be delivered.
    #[error("the engine has stopped")]
    Stopped,
    /// The OS refused to start the engine thread.
    #[error("couldn't start the engine thread: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Starts engines. See the [crate docs](crate).
#[derive(Debug)]
pub struct Engine;

impl Engine {
    /// Starts the engine on its own thread.
    ///
    /// `wake` is called after each event is queued, so a UI that sleeps until
    /// something happens (the UI does) knows to repaint.
    ///
    /// # Errors
    /// [`EngineError::Spawn`] if the thread can't be created.
    pub fn spawn(
        config: EngineConfig,
        ports: Ports,
        wake: Emit<()>,
    ) -> Result<EngineHandle, EngineError> {
        let (inbox, rx) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        // Read once: the machine's RAM doesn't change while the engine runs.
        let total_mib = ports.total_memory.and_then(|total| total());
        let (dvr, _) = dvr_config(&config.settings, total_mib);
        let storage = config.settings.dvr.storage;
        let actor = Actor {
            total_mib,
            storage,
            persister: None,
            output_dir: resolve_output_dir(
                config.settings.recording.output_dir.as_deref(),
                &config.default_output_dir,
            ),
            default_output_dir: config.default_output_dir,
            hotkeys: ChordMatcher::new(bindings(&config.settings)),
            hotkeys_suspended: false,
            settings: config.settings,
            ports,
            inbox: inbox.clone(),
            events: events_tx,
            wake,
            status: EngineStatus::default(),
            recorder: Arc::new(Recorder::new(dvr)),
            dvr_applied: dvr,
            stats_seen: RecorderStats::default(),
            audio_tracks: Vec::new(),
            recording: None,
            saving: None,
            drive: DriveKind::default(),
            mic_running: false,
            ptt_held: false,
            video_track: None,
            game_capture: None,
            tracked: None,
            audio_running: false,
            watchdog: None,
            video_config: None,
            flushing: false,
            flush_deferred: false,
            pace_dumps: false,
            rescue_waiting: None,
            focus_pending: None,
            focus_prompt: None,
            prompted: HashSet::new(),
            pause_grace: PauseGrace::default(),
            exit_prompt: None,
            exit_saving: false,
            feeds: Feeds::default(),
            auto_pending: None,
            auto_queue: VecDeque::new(),
            recent_autos: Vec::new(),
            capture_paused_since: None,
            markers: Vec::new(),
            last_save: None,
        };
        let thread =
            thread::Builder::new().name("zc-engine".into()).spawn(move || actor.run(&rx))?;
        Ok(EngineHandle { inbox, events, thread: Some(thread) })
    }
}

/// Messages to the engine thread.
enum Msg {
    Command(Command),
    Os(OsEvent),
    Health(HealthEvent),
    /// The recording's IO thread has finished: the saved file and its duration, or why it failed.
    RecordingEnded(io::Result<(PathBuf, Hns)>),
    /// The clip's IO thread has finished: which dump it wrote, and the saved file and its
    /// duration, or why there isn't one.
    ClipWritten(Dump, Result<(PathBuf, Hns), ClipError>),
}

/// A handle to a running engine. Dropping it shuts the engine down.
#[derive(Debug)]
pub struct EngineHandle {
    inbox: Sender<Msg>,
    events: Receiver<EngineEvent>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Msg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(c) => write!(f, "Command({c:?})"),
            // Never print which key: the input thread sees every keystroke on the
            // system, passwords included, and `run` traces every message.
            Self::Os(OsEvent::Key { .. }) => write!(f, "Os(Key)"),
            Self::Os(e) => write!(f, "Os({e:?})"),
            Self::Health(e) => write!(f, "Health({e:?})"),
            Self::RecordingEnded(result) => write!(f, "RecordingEnded({result:?})"),
            Self::ClipWritten(dump, result) => write!(f, "ClipWritten({dump:?}, {result:?})"),
        }
    }
}

impl EngineHandle {
    /// Sends a command.
    ///
    /// # Errors
    /// [`EngineError::Stopped`] if the engine thread has exited.
    pub fn send(&self, command: Command) -> Result<(), EngineError> {
        self.inbox.send(Msg::Command(command)).map_err(|_| EngineError::Stopped)
    }

    /// Events queued since the last call. Never blocks.
    pub fn poll_events(&self) -> impl Iterator<Item = EngineEvent> + '_ {
        self.events.try_iter()
    }

    /// Waits up to `timeout` for the next event. For tests and headless use.
    #[must_use]
    pub fn wait_event(&self, timeout: Duration) -> Option<EngineEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Stops every source, ends the engine thread and waits for it.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        if let Some(thread) = self.thread.take() {
            // If the send fails the thread is already gone; joining is still right.
            let _ = self.inbox.send(Msg::Command(Command::Shutdown));
            if thread.join().is_err() {
                tracing::error!("engine thread panicked");
            }
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// How often the engine looks at the recorder: the status bar's buffered span and the
/// DVR's error counter. A fixed schedule, so a stream of key and health messages during
/// gameplay can't postpone it.
const STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// How long a save waits before it copies the buffer, when the Master mix runs. The mix trails
/// real time by 200 ms. Waiting this long lets it reach the press, where the clip ends,
/// and the extra 100 ms covers a late wake-up of the mixer thread.
const MASTER_CATCH_UP: Duration = Duration::from_millis(300);

/// State owned by the engine thread.
struct Actor {
    settings: Settings,
    /// The machine's physical RAM in MiB, if the port could read it.
    total_mib: Option<u64>,
    /// Where the DVR buffer really lives this run. Starts as the setting; `start_ring` drops it to
    /// RAM if the ring file can't be made, and a change in settings applies at the next start.
    storage: DvrStorage,
    /// The thread that writes finished GOPs to the ring file, in disk mode.
    persister: Option<Persister>,
    output_dir: PathBuf,
    /// The size the RAM buffer was last given, so a change of bitrate or of `enabled` resizes it
    /// even when the window stays the same.
    dvr_applied: DvrConfig,
    /// Where output goes when the setting is cleared.
    default_output_dir: PathBuf,
    ports: Ports,
    /// Our own inbox, for the emitters handed to sources.
    inbox: Sender<Msg>,
    events: Sender<EngineEvent>,
    wake: Emit<()>,
    status: EngineStatus,
    /// Where every source's packets go: the DVR buffer, then any disk writers.
    recorder: Arc<Recorder>,
    /// The recorder's counters at the last tick, so a rise is reported once.
    stats_seen: RecorderStats,
    /// Audio tracks that started: Master first when it runs, then the sources. The containers
    /// take them.
    audio_tracks: Vec<TrackInfo>,
    hotkeys: ChordMatcher<HotkeyAction>,
    /// Ignore matched hotkey actions while the UI is capturing a new hotkey binding.
    hotkeys_suspended: bool,
    /// The one recording in progress, if any.
    recording: Option<ActiveRecording>,
    /// The IO thread of the clip being snapshotted and written. One at a time, so a dump's copy
    /// of the window never exists twice at once. Joined at shutdown, so a clip the user
    /// asked for is never cut short by quitting.
    saving: Option<thread::JoinHandle<()>>,
    /// What kind of drive the output folder is on, which sets the write pacing for dumps.
    drive: DriveKind,
    /// Whether the mic source started, so it is running. Set by `start_audio`, cleared by
    /// `stop_sources`.
    mic_running: bool,
    /// Whether the push-to-talk key is down, as the last `Command::PushToTalk` said.
    ptt_held: bool,
    /// The video track of the encoder that last started. Kept while capture is paused, so a clip
    /// can still be cut from the buffer.
    video_track: Option<TrackInfo>,
    /// The game whose buffer is held: its window and exe file name. Set when capture starts for a
    /// profiled game, and kept while paused. Only used in Game mode.
    game_capture: Option<GameCapture>,
    /// The game whose profile is in effect. Sticky: other apps don't change it, so the
    /// buffer keeps the game's window while the user is elsewhere.
    tracked: Option<Tracked>,
    /// Whether the audio sources are running. Set by `start_audio`, cleared by `stop_capture`.
    audio_running: bool,
    /// Decides the encoder recovery sequence. Created when the video source starts
    /// and dropped when capture stops, so it is `Some` exactly while video is meant to run, also
    /// mid-recovery when the encoder itself is down.
    watchdog: Option<Watchdog>,
    /// What the video source was last started with, so a watchdog re-init rebuilds the same
    /// capture, only with the codec the watchdog picks.
    video_config: Option<VideoStart>,
    /// The clip being written is the watchdog's flush, so its end moves recovery on (`Flushed`).
    flushing: bool,
    /// The watchdog's flush finished while a waiting crash rescue started streaming from the
    /// ring; `Flushed` waits until that rescue finishes so `reinit()` won't clear `DiskRing`.
    flush_deferred: bool,
    /// The watchdog saw a slow disk: dumps are paced at the HDD rate whatever the drive probe
    /// said.
    pace_dumps: bool,
    /// A crash rescue that found the dump slot busy. It runs when that dump ends, before a
    /// flush waiting there too, because the flush ends in RESUMING, which clears the buffer.
    rescue_waiting: Option<WaitingRescue>,
    /// A candidate waiting out a debounce: either a focus-prompt switch or auto-tracking an
    /// unprofiled fullscreen game.
    focus_pending: Option<PendingFocus>,
    /// The candidate the user was asked about. Switch applies to it; it is dropped once focus
    /// moves to another app.
    focus_prompt: Option<Candidate>,
    /// (tracked, candidate) pairs already prompted this session, by lowercase file name.
    prompted: HashSet<(String, String)>,
    /// 2-second grace debounce before pausing capture when focus leaves the tracked game.
    pause_grace: PauseGrace,
    /// The tracked game quit normally and the user is being asked whether to save its buffer.
    /// The game stays tracked (its profile keeps the buffer's window) until this ends.
    exit_prompt: Option<ExitPrompt>,
    /// The answer was Save and the clip is being written; its end clears the buffer.
    exit_saving: bool,
    /// The sources that watch games for auto clip events.
    feeds: Feeds,
    /// The auto clip waiting for its footage after the event, if any.
    auto_pending: Option<AutoPending>,
    /// Queued non-joining auto clips waiting behind `auto_pending`.
    auto_queue: VecDeque<AutoPending>,
    /// Recent auto clips written, so follow-up or full-round events can merge into one extended
    /// clip.
    recent_autos: Vec<LastAutoSave>,
    /// When capture paused while keeping the DVR buffer (used to adjust late `AutoClipAgo`).
    capture_paused_since: Option<Instant>,
    /// Recent bookmarks and auto clip events in the DVR's time, for the clips cut from the buffer.
    /// ponytail: a capture restart that clears the DVR leaves stale entries; the window filter
    /// drops most, a per-restart clear is the upgrade.
    markers: Vec<Marker>,
    /// The last clip the user saved, for [`merge_plan`] to extend.
    last_save: Option<LastSave>,
}

/// What a hotkey does. Engine-local: only the matcher's bindings use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HotkeyAction {
    SaveClip,
    ToggleRecording,
    Bookmark,
    Screenshot,
    PushToTalk,
}

impl Actor {
    fn run(mut self, rx: &Receiver<Msg>) {
        tracing::info!(output_dir = %self.output_dir.display(), "engine started");
        // Before the profile: it sizes the ring file or the RAM buffer, whichever this run uses.
        self.start_ring();
        self.reapply_profile();
        self.detect_drive();
        // Before the sources start: pinning holds the recorder lock while Windows commits the
        // whole buffer, which would stall the encoder and audio threads if they were running.
        self.page_lock_dvr();
        self.sync_auto_feeds();
        self.start_sources();
        self.publish_status();
        let mut next_tick = Instant::now() + STATUS_INTERVAL;
        loop {
            let now = Instant::now();
            if now >= next_tick {
                self.on_tick();
                next_tick = now + STATUS_INTERVAL;
            }
            if self.focus_pending.as_ref().is_some_and(|pending| now >= pending.due) {
                self.on_focus_settled();
            }
            if self.pause_grace.poll(now) {
                self.on_pause_grace_elapsed();
            }
            if self.auto_pending.as_ref().is_some_and(|p| now >= p.due) {
                self.finish_auto_clip(now);
            }
            // An unanswered game-closed question gives up. Not while its save is being written.
            if !self.exit_saving && self.exit_prompt.as_ref().is_some_and(|p| now >= p.due()) {
                self.step_exit(None);
            }
            // Wake for the next tick, or for a debounce / pause grace / unanswered question if
            // one comes first.
            let mut wake = next_tick;
            if let Some(pending) = &self.focus_pending {
                wake = wake.min(pending.due);
            }
            if let Some(due) = self.pause_grace.due() {
                wake = wake.min(due);
            }
            if let Some(pending) = &self.auto_pending {
                wake = wake.min(pending.due);
            }
            if let (false, Some(prompt)) = (self.exit_saving, self.exit_prompt.as_ref()) {
                wake = wake.min(prompt.due());
            }
            let mut msg = match rx.recv_timeout(wake.saturating_duration_since(now)) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            loop {
                tracing::trace!(?msg, "engine message");
                match msg {
                    Msg::Command(Command::Shutdown) => {
                        self.stop_sources();
                        self.finish_recording();
                        self.finish_dumps();
                        drop(self.persister.take());
                        tracing::info!("engine stopped");
                        return;
                    }
                    Msg::Command(command) => self.on_command(command),
                    Msg::Os(event) => self.on_os_event(event),
                    Msg::Health(event) => self.on_health(event),
                    Msg::RecordingEnded(result) => self.on_recording_ended(result),
                    Msg::ClipWritten(dump, result) => self.on_clip_written(dump, result),
                }
                match rx.try_recv() {
                    Ok(next) => msg = next,
                    Err(_) => break,
                }
            }
        }
        self.stop_sources();
        self.finish_recording();
        self.finish_dumps();
        // After the dumps: a clip being written may still read the ring. The file stays on disk.
        drop(self.persister.take());
        tracing::info!("engine stopped");
    }

    fn emit(&self, event: EngineEvent) {
        if self.events.send(event).is_ok() {
            (self.wake)(());
        }
    }

    /// Empties the DVR buffer and drops any pending auto clip whose timestamps belonged to it.
    fn clear_dvr(&mut self) {
        self.recorder.clear();
        self.auto_pending = None;
        self.auto_queue.clear();
        self.recent_autos.clear();
        self.last_save = None;
        self.capture_paused_since = None;
        self.markers.clear();
    }

    fn publish_status(&self) {
        let mut status = self.status.clone();
        status.tracked_game = self.tracked.as_ref().map(|t| t.exe.clone());
        self.emit(EngineEvent::Status(status));
    }

    fn on_command(&mut self, command: Command) {
        match command {
            // While the game-closed question is open, the hotkey is the same as answering Save,
            // so the clip is followed by a fresh buffer. Otherwise it would save and leave the
            // old game's footage behind.
            Command::SaveClip if self.exit_prompt.is_some() => {
                self.on_exit_choice(ExitChoice::Save);
            }
            Command::SaveClip => {
                self.save_clip();
            }
            Command::AutoClip { label, at, before, after } => {
                let at = at.unwrap_or_else(|| self.recorder.video_end());
                self.on_auto_batch(vec![(label, at)], before, after, false);
            }
            Command::AutoClipAgo { label, ago, before, after } => {
                let adj = self.adjust_ago_for_pause(ago);
                match past_anchor(self.recorder.video_end(), adj) {
                    Some(at) => self.on_auto_batch(vec![(label, at)], before, after, false),
                    None => tracing::info!(%label, "auto clip event is older than the buffer"),
                }
            }
            Command::AutoClipBatch { events, before, after, full_round } => {
                let video_end = self.recorder.video_end();
                let mut anchored = Vec::with_capacity(events.len());
                for (label, ago) in events {
                    let adj = self.adjust_ago_for_pause(ago);
                    if let Some(at) = past_anchor(video_end, adj) {
                        anchored.push((label, at));
                    } else {
                        tracing::info!(%label, "auto clip event is older than the buffer");
                    }
                }
                if !anchored.is_empty() {
                    self.on_auto_batch(anchored, before, after, full_round);
                }
            }
            Command::FocusChoice(choice) => self.on_focus_choice(choice),
            Command::GameClosedChoice(choice) => self.on_exit_choice(choice),
            Command::SetHotkeysSuspended(suspended) => {
                self.hotkeys_suspended = suspended;
                if suspended && self.ptt_held {
                    self.ptt_held = false;
                    if let Some(mic) = self.ports.mic.as_mut() {
                        mic.set_gate(false);
                    }
                    self.refresh_mic_state();
                }
            }
            Command::ToggleRecording => self.toggle_recording(),
            Command::Screenshot => self.take_screenshot(),
            Command::Bookmark => self.bookmark(),
            Command::PushToTalk(down) => {
                self.ptt_held = down;
                if let Some(mic) = self.ports.mic.as_mut() {
                    mic.set_gate(down);
                }
                self.refresh_mic_state();
            }
            Command::ApplySettings(settings) => {
                // Phase 4: also re-size the DVR buffer. Until then it keeps its startup size.
                let video_changed = self.settings.video != settings.video;
                let audio_restart = audio_restart_needed(&self.settings.audio, &settings.audio);
                let dvr_toggled = self.settings.dvr.enabled != settings.dvr.enabled;
                self.settings = *settings;
                if !self.settings.auto_clips.enabled {
                    self.auto_pending = None;
                    self.auto_queue.clear();
                    self.recent_autos.clear();
                }
                self.sync_auto_feeds();
                if dvr_toggled {
                    self.toggle_dvr();
                }
                self.reapply_profile();
                if dvr_toggled && self.settings.dvr.enabled {
                    // After the profile sized the RAM buffer: pins the rings it just made.
                    self.page_lock_dvr();
                }
                self.hotkeys = ChordMatcher::new(bindings(&self.settings));
                // Switching modes must never leave the push-to-talk gate open.
                if let Some(mic) = self.ports.mic.as_mut() {
                    mic.set_gate(self.settings.audio.mic == MicMode::AlwaysOn);
                }
                // The gate was just set for the new mode, and the matcher was rebuilt above, so
                // it has forgotten any push-to-talk key that was down.
                self.ptt_held = false;
                // In Game mode with nothing captured, the next game focus starts capture with the
                // new settings, so there is nothing to restart now.
                let restart = self.settings.video.capture_mode == CaptureMode::Screen
                    || self.status.capturing;
                if self.settings.video.capture_mode != CaptureMode::Game {
                    self.pause_grace.clear();
                    if self.focus_pending.as_ref().is_some_and(|p| p.kind == PendingKind::AutoTrack)
                    {
                        self.focus_pending = None;
                    }
                }
                let video_restarted = video_changed && self.ports.video.is_some() && restart;
                if audio_restart && self.audio_running && video_restarted {
                    // Stop old audio before `restart_capture` clears the DVR buffer so stale
                    // audio packets don't mix with the restarted video.
                    self.stop_audio();
                }
                if video_restarted {
                    self.restart_capture();
                }
                if audio_restart {
                    if video_restarted && self.status.capturing {
                        self.rebuild_audio_ports();
                        self.start_audio();
                    } else if self.audio_running {
                        self.restart_audio(true);
                    } else {
                        self.rebuild_audio_ports();
                    }
                }
                let dir = resolve_output_dir(
                    self.settings.recording.output_dir.as_deref(),
                    &self.default_output_dir,
                );
                if dir != self.output_dir {
                    self.output_dir = dir;
                    self.detect_drive();
                }
                tracing::info!("settings applied");
                self.status.mic = self.mic_state();
                self.publish_status();
            }
            Command::Shutdown => unreachable!("handled by the run loop"),
        }
    }

    /// Starts and stops the game event sources to match the settings.
    fn sync_auto_feeds(&mut self) {
        let inbox = self.inbox.clone();
        let sink: Sink = Arc::new(move |command| {
            // Fails only while the engine is shutting down.
            let _ = inbox.send(Msg::Command(command));
        });
        let reader = self.ports.video.as_ref().and_then(|video| video.region_reader());
        let game_path = self.tracked.as_ref().map(|t| t.path.as_str());
        self.feeds.sync(&self.settings, game_path, &sink, reader.as_ref());
    }

    fn on_os_event(&mut self, event: OsEvent) {
        match event {
            OsEvent::Key { key, down } => {
                // A hotkey field is listening: hand it the raw key (a bool check otherwise).
                if self.hotkeys_suspended {
                    self.emit(EngineEvent::CaptureKey { key, down });
                }
                let Some(event) = self.hotkeys.on_key(key, down) else {
                    return;
                };
                if self.hotkeys_suspended {
                    return;
                }
                tracing::debug!(?event, "hotkey");
                let command = match event {
                    HotkeyEvent::Pressed(HotkeyAction::SaveClip) => Command::SaveClip,
                    HotkeyEvent::Pressed(HotkeyAction::ToggleRecording) => Command::ToggleRecording,
                    HotkeyEvent::Pressed(HotkeyAction::Screenshot) => Command::Screenshot,
                    HotkeyEvent::Pressed(HotkeyAction::Bookmark) => Command::Bookmark,
                    HotkeyEvent::Pressed(HotkeyAction::PushToTalk) => Command::PushToTalk(true),
                    HotkeyEvent::Released(HotkeyAction::PushToTalk) => Command::PushToTalk(false),
                    HotkeyEvent::Released(_) => return,
                };
                self.on_command(command);
            }
            OsEvent::Foreground { pid, hwnd, exe, fullscreen } => {
                tracing::debug!(pid, exe, fullscreen, "foreground changed");
                // A key-up can be lost around a focus change (alt-tab, UAC, an elevated or
                // exclusive-fullscreen game). A modifier stuck "held" would turn the game's own
                // F9/F10/F1 into a hotkey, so forget held keys. Release a held push-to-talk first.
                if self.hotkeys.reset() {
                    self.on_command(Command::PushToTalk(false));
                }
                // Another profiled game (or a relaunch) ends the closed game's question as a
                // discard before it is tracked: its buffer must not carry the old footage.
                if !self.exit_saving
                    && pid != std::process::id()
                    && self.exit_prompt.as_ref().is_some_and(|p| p.pid != pid)
                    && self.settings.profiles.find(&exe).is_some()
                {
                    self.finish_exit();
                }
                let name = exe_name(&exe);
                let ours = pid == std::process::id();
                if !ours && !name.is_empty() {
                    self.status.foreground_exe = Some(name.to_owned());
                }
                if ours || is_shell_or_overlay(&exe) || name.is_empty() {
                    self.publish_status();
                    return;
                }
                let profiled = self.settings.profiles.find(&exe).is_some();
                let is_candidate = focus_prompt::classify_game_exe(&exe, profiled, fullscreen)
                    != focus_prompt::GameDetection::NotGame;
                self.settle_candidates(&exe, is_candidate);
                let newly_tracked = self.on_profile_focus(pid, hwnd, &exe, fullscreen);
                self.on_capture_focus(Focus { pid, hwnd, exe: &exe });
                // After capture focus: in Game mode the encoder starts there, and a recording
                // needs its video track.
                if newly_tracked {
                    self.start_session();
                }
                self.status.game = self.active_game_name();
                self.publish_status();
            }
            OsEvent::ProcessExited { pid, exit_code } => self.on_process_exited(pid, exit_code),
        }
    }

    /// Runs once a second while no message arrives. Refreshes the buffered span on the
    /// status bar when it moved, and warns when the DVR refused video since the last tick.
    fn on_tick(&mut self) {
        // The ring is sized for the maximum bitrate, so at a lower one it holds more than the
        // window. A save only takes the window, so that's the most worth showing.
        let buffered = self.recorder.buffered().min(self.status.buffer_window);
        if buffered != self.status.buffered {
            self.status.buffered = buffered;
            self.publish_status();
        }
        let stats = self.recorder.stats();
        if stats.dvr_errors > self.stats_seen.dvr_errors {
            self.emit(EngineEvent::Warning(
                "A keyframe interval's worth of video didn't fit in the DVR buffer; \
                 raise the memory limit or lower the bitrate."
                    .into(),
            ));
        }
        if stats.ring_errors > self.stats_seen.ring_errors {
            self.emit(EngineEvent::Warning(
                "The DVR ring file couldn't be written; the buffer is not keeping older footage."
                    .into(),
            ));
        }
        // Only a recording still attached can overflow its spool. After a stop, or after its
        // IO thread gave up, a rise in the count is from a spool nobody reads, so it isn't news.
        let attached = self.recording.as_ref().is_some_and(|recording| recording.id.is_some());
        if stats.writer_errors > self.stats_seen.writer_errors && attached {
            self.emit(EngineEvent::Warning(
                "The disk couldn't keep up; the recording skipped ahead to the next keyframe."
                    .into(),
            ));
        }
        self.stats_seen = stats;
    }
}
