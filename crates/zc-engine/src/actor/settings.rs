use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use zc_core::control::{EngineEvent, MicState};
use zc_core::dvr::DvrConfig;
use zc_core::hotkey::{Binding, Trigger};
use zc_core::media::{TrackId, TrackInfo, TrackKind};
use zc_core::ports::{AudioStart, CaptureTarget, Emit, OsEvent, VideoStart};
use zc_core::profile::{
    GameProfile, WindowClamp, clamp_window_with_overhead, effective_ram_ceiling,
};
use zc_core::settings::{CaptureMode, DvrStorage, MicMode, Settings};
use zc_core::sink::SharedSink;
use zc_core::watchdog::{HealthEvent, Watchdog, WatchdogAction, WatchdogConfig, WatchdogState};
use zc_core::{Codec, Hns};
use zc_mux::pacing::{DriveKind, WritePacer};

use crate::disk_dvr::{DiskRing, Persister, STAGING_BYTES};

use super::{Actor, HotkeyAction, Msg, Ports};
/// Whether the video track a capture start produced can't share a clip with the one before it:
/// another codec or size.
pub(super) fn video_format_changed(old: Option<&TrackInfo>, new: Option<&TrackInfo>) -> bool {
    let key = |t: &TrackInfo| match t.kind {
        TrackKind::Video { codec, width, height, .. } => Some((codec, width, height)),
        _ => None,
    };
    match (old.and_then(key), new.and_then(key)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// The hotkey bindings for these settings. Push-to-talk is bound only in
/// push-to-talk mode.
pub(super) fn bindings(settings: &Settings) -> Vec<Binding<HotkeyAction>> {
    let h = &settings.hotkeys;
    let press = |chord: &zc_core::hotkey::Chord, action| Binding {
        chord: chord.clone(),
        action,
        trigger: Trigger::Press,
    };
    let mut bindings = vec![
        press(&h.save_clip, HotkeyAction::SaveClip),
        press(&h.toggle_recording, HotkeyAction::ToggleRecording),
        press(&h.screenshot, HotkeyAction::Screenshot),
        press(&h.bookmark, HotkeyAction::Bookmark),
    ];
    if settings.audio.mic == MicMode::PushToTalk
        && let Some(chord) = &h.push_to_talk
    {
        bindings.push(Binding {
            chord: chord.clone(),
            action: HotkeyAction::PushToTalk,
            trigger: Trigger::Hold,
        });
    }
    bindings
}

/// Sizes the DVR for these settings, and says how the RAM ceiling clamped the window the
/// profile asks for. With the DVR off, both rings are zero bytes, which
/// `DvrBuffer` treats as off. In disk mode the buffer is only the staging area, and the window
/// isn't limited by RAM.
pub(super) fn dvr_config(settings: &Settings, total_mib: Option<u64>) -> (DvrConfig, WindowClamp) {
    let disk = settings.dvr.storage == DvrStorage::Disk;
    let ceiling = if disk {
        u32::MAX
    } else {
        effective_ram_ceiling(settings.dvr.ram_ceiling_mib, total_mib).mib
    };
    let clamp = clamp_for(settings, &settings.profiles.default, ceiling);
    let config = match (settings.dvr.enabled, disk) {
        (false, _) => DvrConfig { video_bytes: 0, audio_bytes: 0 },
        (true, true) => staging_config(settings),
        (true, false) => dvr_for(settings, clamp.window),
    };
    (config, clamp)
}

/// The RAM disk mode keeps: four GOPs at the worst-case bitrate, and at least `STAGING_BYTES`.
pub(super) fn staging_config(settings: &Settings) -> DvrConfig {
    let window = Hns(settings.video.keyframe_interval().ticks().saturating_mul(4));
    let config = dvr_for(settings, window);
    DvrConfig {
        video_bytes: config.video_bytes.max(STAGING_BYTES),
        audio_bytes: config.audio_bytes.max(STAGING_BYTES / 16),
    }
}

/// The DVR rings for a `window` at the bitrates in these settings.
pub(super) fn dvr_for(settings: &Settings, window: Hns) -> DvrConfig {
    let max_video_bps = u64::from(settings.video.max_bitrate_kbps) * 1_000;
    let audio_bps = u64::from(settings.audio.bitrate_kbps) * 1_000;
    DvrConfig::for_window_gop(window, settings.video.keyframe_interval(), max_video_bps, audio_bps)
}

/// Active audio tracks configured by `settings`: game audio, mic, enabled app tracks, plus
/// Master when at least one source is enabled.
pub(super) fn configured_audio_tracks(settings: &Settings) -> usize {
    let mut sources = usize::from(settings.audio.game_audio)
        + usize::from(settings.audio.mic != MicMode::Off)
        + settings.audio.app_tracks.iter().filter(|t| t.enabled).count();
    if sources > 0 {
        sources += 1; // Master mix
    }
    sources.min(TrackId::COUNT - 1)
}

/// The DVR window a profile asks for, limited by the effective RAM ceiling (`ram_ceiling_mib`, the
/// output of [`effective_ram_ceiling`]), accounting for keyframe headroom and active audio tracks.
pub(super) fn clamp_for(
    settings: &Settings,
    profile: &GameProfile,
    ram_ceiling_mib: u32,
) -> WindowClamp {
    let max_video_bps = u64::from(settings.video.max_bitrate_kbps) * 1_000;
    let audio_bps = u64::from(settings.audio.bitrate_kbps) * 1_000;
    let ram_ceiling = u64::from(ram_ceiling_mib) << 20;
    clamp_window_with_overhead(
        profile.buffer(),
        settings.video.keyframe_interval(),
        max_video_bps,
        audio_bps,
        configured_audio_tracks(settings),
        ram_ceiling,
    )
}

/// The container track for an audio source that has started. `codec_private` stays
/// empty: the muxer builds the AAC config from the rate and channel count.
fn audio_track(track: TrackId, label: &str, config: &AudioStart) -> TrackInfo {
    TrackInfo {
        track,
        label: label.into(),
        kind: TrackKind::Audio { sample_rate: config.sample_rate, channels: config.channels },
        codec_private: Vec::new(),
    }
}

/// What Screen mode records: the chosen monitor, or the primary one.
pub(super) fn screen_target(settings: &Settings) -> CaptureTarget {
    settings.video.monitor.map_or(CaptureTarget::PrimaryMonitor, CaptureTarget::Monitor)
}

/// What the video source is asked to do: `target` comes from the capture mode (see
/// `Actor::capture_target`), the rest from the user's settings.
pub(super) fn video_start(settings: &Settings, target: CaptureTarget) -> VideoStart {
    let v = &settings.video;
    VideoStart {
        target,
        // "Auto" asks for the best codec; the adapter walks down the ladder.
        codec: v.codec.unwrap_or(Codec::LADDER[0]),
        fps: v.fps,
        min_bitrate_bps: v.min_bitrate_kbps.saturating_mul(1_000),
        max_bitrate_bps: v.max_bitrate_kbps.saturating_mul(1_000),
        keyframe_interval: v.keyframe_interval(),
        capture_cursor: v.capture_cursor,
        resolution: v.resolution,
    }
}

/// The folder output goes to: the configured one, or the default when the setting is cleared.
pub(super) fn resolve_output_dir(configured: Option<&Path>, default: &Path) -> PathBuf {
    configured.unwrap_or(default).to_path_buf()
}

/// Whether changing audio settings from `old` to `new` requires restarting running audio
/// sources. Toggling only between `AlwaysOn` and `PushToTalk` flips the mic gate live without
/// interrupting capture.
pub(super) fn audio_restart_needed(
    old: &zc_core::settings::AudioSettings,
    new: &zc_core::settings::AudioSettings,
) -> bool {
    if old == new {
        return false;
    }
    let only_live_mic_mode = old.game_audio == new.game_audio
        && old.mic_device == new.mic_device
        && old.mic_compressor == new.mic_compressor
        && old.bitrate_kbps == new.bitrate_kbps
        && old.mix_gain_db == new.mix_gain_db
        && old.app_tracks == new.app_tracks
        && old.mic != MicMode::Off
        && new.mic != MicMode::Off;
    !only_live_mic_mode
}

impl Actor {
    /// Makes `profile` the one in effect: the DVR window is the profile's, limited by the RAM
    /// ceiling. A window that changed resizes the buffer. `announce` says a game took focus,
    /// so the UI hears about it. A settings change re-applies quietly. The status keeps the active
    /// window, so there is only one copy of it to go stale.
    pub(super) fn apply_profile(&mut self, profile: &GameProfile, exe: &str, announce: bool) {
        let ram = effective_ram_ceiling(self.settings.dvr.ram_ceiling_mib, self.total_mib);
        let disk = self.storage == DvrStorage::Disk;
        let clamp = clamp_for(&self.settings, profile, if disk { u32::MAX } else { ram.mib });
        let config = dvr_for(&self.settings, clamp.window);
        if self.settings.dvr.enabled {
            if disk {
                let staging = staging_config(&self.settings);
                if staging != self.dvr_applied {
                    self.recorder.resize(staging);
                    self.dvr_applied = staging;
                }
                let ring_bytes =
                    config.ring_file_bytes_for(configured_audio_tracks(&self.settings));
                // Sized at start for the largest saved window, so this is a no-op unless a
                // settings change since then asked for more (and then it keeps the footage).
                match self.recorder.grow_ring(ring_bytes) {
                    Ok(true) => tracing::info!(window = ?clamp.window, "DVR ring file grown"),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "DVR ring file not grown");
                        self.emit(EngineEvent::Warning(format!(
                            "Couldn't grow the DVR ring file ({error}). The buffer keeps its old size."
                        )));
                    }
                }
            } else {
                let changed =
                    clamp.window != self.status.buffer_window || config != self.dvr_applied;
                if changed {
                    self.recorder.resize(config);
                    self.dvr_applied = config;
                }
            }
        }
        self.status.buffer_window = clamp.window;
        if clamp.clamped {
            let source = if ram.from_system_ram { ", set from your system RAM," } else { "" };
            self.emit(EngineEvent::Warning(format!(
                "The {} MiB DVR memory limit{source} cuts the buffer to {:.0} s.",
                ram.mib,
                clamp.window.as_secs_f64(),
            )));
        }
        if announce {
            self.emit(EngineEvent::ProfileApplied {
                exe: exe.to_owned(),
                window: clamp.window,
                clamped: clamp.clamped,
            });
        }
    }

    /// Applies the tracked game's profile again after the settings changed, or the default when no
    /// game is tracked or its profile was removed.
    /// The DVR was switched on or off in the settings, so the buffer follows now rather than at
    /// the next start. Off: the rings shrink to nothing, which also releases their page locks,
    /// and the disk writer stops. On: the ring file starts in disk mode (the staging area is
    /// sized here), and the RAM buffer is sized by the profile that `reapply_profile` applies next.
    pub(super) fn toggle_dvr(&mut self) {
        if self.settings.dvr.enabled {
            self.storage = self.settings.dvr.storage;
            if self.storage == DvrStorage::Disk {
                self.start_ring();
                if self.storage == DvrStorage::Disk {
                    let staging = staging_config(&self.settings);
                    self.recorder.resize(staging);
                    self.dvr_applied = staging;
                }
            } else {
                drop(self.persister.take());
                self.recorder.detach_ring();
            }
        } else {
            drop(self.persister.take());
            self.recorder.detach_ring();
            self.auto_pending = None;
            self.auto_queue.clear();
            self.recent_autos.clear();
            let off = DvrConfig { video_bytes: 0, audio_bytes: 0 };
            self.recorder.resize(off);
            self.dvr_applied = off;
            self.status.buffered = Hns::ZERO;
        }
    }

    pub(super) fn reapply_profile(&mut self) {
        let profile = self
            .tracked
            .as_ref()
            .and_then(|tracked| self.settings.profiles.find(&tracked.exe))
            .unwrap_or(&self.settings.profiles.default)
            .clone();
        self.apply_profile(&profile, "", false);
    }

    /// Asks the drive probe whether the output folder is on a spinning disk, which sets the
    /// pacing for DVR dumps. Runs on the engine thread: it makes a few quick
    /// device calls, at startup and when the output folder changes. An unknown or failed answer
    /// leaves the writes unpaced.
    pub(super) fn detect_drive(&mut self) {
        // Create the folder now, as the first recording would. The probe itself doesn't need it.
        let _ = std::fs::create_dir_all(&self.output_dir);
        self.drive = match self.ports.seek_penalty {
            Some(probe) => match probe(&self.output_dir) {
                Ok(answer) => DriveKind::from_seek_penalty(answer),
                Err(e) => {
                    tracing::warn!(error = %e, "drive probe failed");
                    DriveKind::Unknown
                }
            },
            None => DriveKind::Unknown,
        };
        tracing::info!(
            drive = ?self.drive,
            output_dir = %self.output_dir.display(),
            "output drive detected",
        );
        if self.drive == DriveKind::Hdd && self.settings.storage.pace_hdd_writes {
            self.emit(EngineEvent::Warning(format!(
                "Clips go to a hard disk, so they're written at {} MB/s to keep games smooth.",
                self.settings.storage.hdd_write_mb_per_sec,
            )));
        }
    }

    /// Disk mode: creates the ring file and starts the thread that fills it. If the file
    /// can't be created or sized (disk full, no permission), says so and keeps the buffer in RAM
    /// for this run: `apply_profile` then sizes the RAM buffer as it always does.
    pub(super) fn start_ring(&mut self) {
        if self.storage != DvrStorage::Disk || !self.settings.dvr.enabled {
            return;
        }
        let dir = self.settings.dvr.ring_dir.clone().unwrap_or_else(|| self.output_dir.clone());
        // The largest window of any profile, so a profile switch never needs a bigger file (RAM
        // isn't the limit here, and a switch must not wipe the footage a rescue is about to read).
        let profiles = &self.settings.profiles;
        let window = std::iter::once(&profiles.default)
            .chain(&profiles.games)
            .map(GameProfile::buffer)
            .max()
            .unwrap_or(Hns::ZERO);
        let bytes = dvr_for(&self.settings, window)
            .ring_file_bytes_for(configured_audio_tracks(&self.settings));
        let started = Instant::now();
        let started_ring = DiskRing::create(&dir, bytes).and_then(|ring| {
            Persister::start(&self.recorder, &Arc::new(ring), self.ring_pacer(&dir))
        });
        match started_ring {
            Ok(persister) => {
                self.persister = Some(persister);
                tracing::info!(
                    dir = %dir.display(),
                    mib = bytes >> 20,
                    took = ?started.elapsed(),
                    "DVR ring file ready",
                );
            }
            Err(error) => {
                tracing::warn!(%error, dir = %dir.display(), "DVR ring file not created");
                self.storage = DvrStorage::Ram;
                self.recorder.detach_ring();
                self.emit(EngineEvent::Warning(format!(
                    "Couldn't create the DVR ring file in {} ({error}). The buffer is kept in RAM \
                     for this run.",
                    dir.display(),
                )));
            }
        }
    }

    /// Ring writes are paced like dumps on a spinning disk. The ring may sit on another
    /// drive than the clips, so it asks the probe about its own folder.
    fn ring_pacer(&self, dir: &Path) -> WritePacer {
        let storage = &self.settings.storage;
        if !storage.pace_hdd_writes {
            return WritePacer::unlimited();
        }
        let answer = self.ports.seek_penalty.and_then(|probe| probe(dir).ok()).flatten();
        let rate = u64::from(storage.hdd_write_mb_per_sec) * 1_000_000;
        WritePacer::for_drive(DriveKind::from_seek_penalty(answer), rate)
    }

    /// Pins the DVR rings of the tracks that have a source: video, and each audio source this run
    /// was built with. The other audio slots stay unpinned (pitfall 26). Runs
    /// once, before the sources start; a video restart keeps the same rings, so their pins stay.
    /// A ring that can't be pinned is reported once, and recording goes on unpinned.
    pub(super) fn page_lock_dvr(&mut self) {
        let Some(lock) = self.ports.lock_memory else { return };
        // Disk mode keeps almost nothing in RAM, so there is nothing worth pinning.
        if !self.settings.dvr.enabled || self.storage == DvrStorage::Disk {
            return;
        }
        let video = self.ports.video.is_some().then_some(TrackId::Video);
        let audio = [&self.ports.game_audio, &self.ports.mic, &self.ports.master_audio]
            .into_iter()
            .filter_map(|source| source.as_ref().map(|source| source.track()))
            .chain(self.ports.app_audio.iter().map(|(_, source)| source.track()));
        let tracks: Vec<TrackId> = video.into_iter().chain(audio).collect();
        let started = Instant::now();
        match self.recorder.lock_memory(lock, &tracks) {
            Ok(bytes) => tracing::info!(
                mib = bytes >> 20,
                took = ?started.elapsed(),
                "DVR buffer page-locked",
            ),
            Err(e) => {
                tracing::warn!(error = %e, "DVR buffer not page-locked");
                self.emit(EngineEvent::Warning(format!(
                    "Couldn't page-lock the DVR buffer ({e}). Clipping still works, but Windows \
                     may page it out under memory pressure."
                )));
            }
        }
    }

    /// The mic's state for the status bar: `Live` while it captures, `Muted` in push-to-talk with
    /// the key up, and `Off` when the mic is off or didn't start.
    pub(super) fn mic_state(&self) -> MicState {
        if !self.mic_running {
            return MicState::Off;
        }
        match self.settings.audio.mic {
            MicMode::Off => MicState::Off,
            MicMode::AlwaysOn => MicState::Live,
            MicMode::PushToTalk if self.ptt_held => MicState::Live,
            MicMode::PushToTalk => MicState::Muted,
        }
    }

    /// Publishes the status only if the mic's state moved. A held key auto-repeats its press, and
    /// those repeats must not flood the UI with identical statuses.
    pub(super) fn refresh_mic_state(&mut self) {
        let state = self.mic_state();
        if state != self.status.mic {
            self.status.mic = state;
            self.publish_status();
        }
    }

    /// Posts health signals from source threads into the engine's inbox.
    fn health_emitter(&self) -> Emit<HealthEvent> {
        let inbox = self.inbox.clone();
        Arc::new(move |event| {
            // Fails only while the engine is shutting down; nothing to do then.
            let _ = inbox.send(Msg::Health(event));
        })
    }

    pub(super) fn start_sources(&mut self) {
        // Game mode starts nothing here: capture begins when a profiled game takes focus.
        if let Some(target) = self.capture_target() {
            self.start_capture(target);
        }

        let inbox = self.inbox.clone();
        let os_events: Emit<OsEvent> = Arc::new(move |event| {
            // Fails only while the engine is shutting down; nothing to do then.
            let _ = inbox.send(Msg::Os(event));
        });
        if let Some(Err(e)) = self.ports.input.as_mut().map(|input| input.start(os_events)) {
            self.emit(EngineEvent::Error(format!("Hotkeys unavailable: {e}")));
        }
    }

    /// The audio tracks: 48 kHz stereo AAC at the configured bitrate. The sources start first,
    /// then the Master mix, which runs only if one of them did. Master leads
    /// `audio_tracks`, so it is the first audio track: browsers and Discord play only that one.
    pub(super) fn start_audio(&mut self) {
        let config = AudioStart {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: self.settings.audio.bitrate_kbps.saturating_mul(1_000),
        };
        let health = self.health_emitter();
        let sink: SharedSink = self.recorder.clone();
        let gate_open = self.settings.audio.mic == MicMode::AlwaysOn;
        // Reanchor the Master mix bus before any source starts so initial blocks land in place.
        if let Some(master) = self.ports.master_audio.as_mut() {
            master.prepare();
        }
        let mut errors = Vec::new();
        let mut tracks = Vec::new();
        if self.settings.audio.game_audio
            && let Some(game) = self.ports.game_audio.as_mut()
        {
            match game.start(&config, Arc::clone(&sink), Arc::clone(&health)) {
                Ok(()) => tracks.push(audio_track(game.track(), "Game", &config)),
                Err(e) => errors.push(format!("Game audio unavailable: {e}")),
            }
        }
        if self.settings.audio.mic != MicMode::Off
            && let Some(mic) = self.ports.mic.as_mut()
        {
            match mic.start(&config, Arc::clone(&sink), Arc::clone(&health)) {
                Ok(()) => {
                    mic.set_gate(gate_open);
                    tracks.push(audio_track(mic.track(), "Microphone", &config));
                    self.mic_running = true;
                }
                Err(e) => errors.push(format!("Microphone unavailable: {e}")),
            }
        }
        // An app track that fails is reported and skipped; it never stops the recording.
        for (label, app) in &mut self.ports.app_audio {
            let enabled = self
                .settings
                .audio
                .app_tracks
                .iter()
                .find(|t| t.label.eq_ignore_ascii_case(label))
                .is_none_or(|t| t.enabled);
            if !enabled {
                continue;
            }
            match app.start(&config, Arc::clone(&sink), Arc::clone(&health)) {
                Ok(()) => tracks.push(audio_track(app.track(), label, &config)),
                Err(e) => errors.push(format!("{label} audio unavailable: {e}")),
            }
        }
        // Only when a source runs, so Master is never a track of silence alone. It starts after
        // them, so its mix point is set before any source writes.
        if !tracks.is_empty()
            && let Some(master) = self.ports.master_audio.as_mut()
        {
            match master.start(&config, sink, health) {
                Ok(()) => tracks.insert(0, audio_track(master.track(), "Master", &config)),
                Err(e) => errors.push(format!("Master mix unavailable: {e}")),
            }
        }
        self.audio_tracks = tracks;
        self.audio_running = true;
        // `run` publishes the first status once the sources have started.
        self.status.mic = self.mic_state();
        for error in errors {
            self.emit(EngineEvent::Error(error));
        }
    }

    /// What the video source should record now, or `None` when nothing should be: in Game mode
    /// that is only the game window while it is captured.
    fn capture_target(&self) -> Option<CaptureTarget> {
        match self.settings.video.capture_mode {
            CaptureMode::Screen => Some(screen_target(&self.settings)),
            CaptureMode::Game if self.status.capturing => {
                self.game_capture.as_ref().map(|game| CaptureTarget::Window(game.hwnd))
            }
            CaptureMode::Game => None,
        }
    }

    /// Starts the video source on `target`, and the audio sources unless they already run.
    pub(super) fn start_capture(&mut self, target: CaptureTarget) {
        // No audio without video: it would fill the buffer with tracks no clip can use.
        if self.start_video(target) && !self.audio_running {
            self.start_audio();
        }
    }

    /// Returns false when a video source exists but failed to start.
    fn start_video(&mut self, target: CaptureTarget) -> bool {
        let health = self.health_emitter();
        let config = video_start(&self.settings, target);
        let sink: SharedSink = self.recorder.clone();
        match self.ports.video.as_mut().map(|video| video.start(&config, sink, health)) {
            Some(Ok(codec)) => {
                tracing::info!(codec = codec.name(), ?target, "capture started");
                self.capture_paused_since = None;
                // A fresh start is a healthy pipeline, so any recovery in progress is over.
                self.watchdog = Some(Watchdog::new(WatchdogConfig::default(), codec));
                self.video_config = Some(config);
                self.status.watchdog = WatchdogState::Running;
                self.status.capturing = true;
                let format = self.ports.video.as_ref().and_then(|video| video.format());
                let changed = video_format_changed(self.video_track.as_ref(), format.as_ref());
                // A recording left open while capture was paused has the old size and codec in
                // its header, so it can't carry the new frames.
                if changed && self.recording.as_ref().is_some_and(|r| r.id.is_some()) {
                    self.stop_recording();
                    self.emit(EngineEvent::Warning(
                        "The video size or codec changed, so the recording was stopped.".into(),
                    ));
                }
                // Same game, but a new size or codec (window resized, fullscreen toggled): the
                // buffered GOPs can't share a clip's sample description with the new ones. A
                // rescue waiting for the dump slot still needs the old footage, as in
                // `on_capture_focus`.
                if self.rescue_waiting.is_none() && changed {
                    tracing::info!("video format changed; clearing the DVR buffer");
                    self.clear_dvr();
                }
                self.status.codec = Some(codec);
                self.video_track = format;
            }
            Some(Err(e)) => {
                self.emit(EngineEvent::Error(format!("Capture couldn't start: {e}")));
                return false;
            }
            None => self.emit(EngineEvent::Warning(
                "No capture source is attached, so nothing is captured or buffered.".into(),
            )),
        }
        true
    }

    pub(super) fn stop_sources(&mut self) {
        if let Some(input) = self.ports.input.as_mut() {
            input.stop();
        }
        self.stop_capture();
    }

    /// Restarts capture after a video setting or the capture mode changed. The DVR buffer
    /// restarts from empty, since GOPs from the old encoder can't share a clip with the new one.
    pub(super) fn restart_capture(&mut self) {
        tracing::info!("video settings changed; restarting capture");
        let target = self.capture_target();
        let was_capturing = self.status.capturing;
        if let Some(video) = self.ports.video.as_mut() {
            video.stop();
        }
        if self.recording.as_ref().is_some_and(|r| r.id.is_some()) {
            self.stop_recording();
            self.emit(EngineEvent::Warning(
                "Video settings changed, so the recording was stopped.".into(),
            ));
        }
        // `clear` keeps the rings' memory, so the pins taken at startup still hold.
        self.clear_dvr();
        self.status.capturing = false;
        match target {
            // Audio keeps running when only the video restarts.
            Some(target) if was_capturing => {
                self.start_video(target);
            }
            Some(target) => self.start_capture(target),
            None => self.stop_capture(),
        }
    }

    /// Stops every audio source (Master last) and resets the running audio state.
    pub(super) fn stop_audio(&mut self) {
        let Ports { game_audio, mic, app_audio, master_audio, .. } = &mut self.ports;
        // Master last: it still mixes what the sources wrote before they stopped.
        let sources = [game_audio, mic]
            .into_iter()
            .flatten()
            .chain(app_audio.iter_mut().map(|(_, source)| source))
            .chain(master_audio.as_mut());
        for audio in sources {
            audio.stop();
        }
        self.audio_tracks.clear();
        self.audio_running = false;
        self.mic_running = false;
        self.status.mic = self.mic_state();
    }

    /// Rebuilds the audio adapters for the current settings, preserving the tracked game's PID.
    pub(super) fn rebuild_audio_ports(&mut self) {
        let Some(rebuild) = self.ports.rebuild_audio else {
            return;
        };
        if self.audio_running {
            self.stop_audio();
        }
        let audio = rebuild(&self.settings);
        self.ports.game_audio = audio.game_audio;
        self.ports.mic = audio.mic;
        self.ports.app_audio = audio.app_audio;
        self.ports.master_audio = audio.master_audio;
        if let (Some(tracked), Some(game_audio)) =
            (self.tracked.as_ref(), self.ports.game_audio.as_mut())
        {
            game_audio.set_target_process(Some(tracked.pid));
        }
    }

    /// Restarts running audio sources after an audio setting changed.
    pub(super) fn restart_audio(&mut self, clear_buffer: bool) {
        tracing::info!("audio settings changed; restarting audio sources");
        if self.recording.as_ref().is_some_and(|r| r.id.is_some()) {
            self.stop_recording();
            self.emit(EngineEvent::Warning(
                "Audio settings changed, so the recording was stopped.".into(),
            ));
        }
        self.stop_audio();
        self.rebuild_audio_ports();
        if clear_buffer {
            self.clear_dvr();
        }
        self.start_audio();
    }

    /// Stops the video and audio sources and keeps the DVR buffer. The input thread keeps running,
    /// so the hotkeys work and the next game focus can start capture again.
    pub(super) fn stop_capture(&mut self) {
        self.pause_grace.clear();
        self.stop_audio();
        if let Some(video) = self.ports.video.as_mut() {
            video.stop();
        }
        // The next start carries on from the end of the buffered footage, not from the wall clock.
        self.recorder.pause();
        self.capture_paused_since.get_or_insert_with(Instant::now);
        // A recovery cut short here must not restart the encoder later (a pending flush's
        // `Flushed` then finds no watchdog and is dropped).
        self.watchdog = None;
        // A flush still writing ends through `on_clip_written`; its `Flushed` must not reach a
        // watchdog created later.
        self.flushing = false;
        self.flush_deferred = false;
        self.status.watchdog = WatchdogState::Running;
        tracing::info!(stats = ?self.recorder.stats(), "recorder totals");
        self.status.capturing = false;
    }

    /// Feeds a health signal to the watchdog and carries out what it decides. Most
    /// steps finish at once and answer with the next event, which goes straight back in. The
    /// flush and the first IDR come back later through the inbox. Without a watchdog (video not
    /// started, or capture paused) the signal is dropped.
    pub(super) fn on_health(&mut self, mut event: HealthEvent) {
        tracing::trace!(?event, "health");
        loop {
            let Some(watchdog) = self.watchdog.as_mut() else { return };
            let before = watchdog.state();
            let action = watchdog.on_event(event);
            let after = watchdog.state();
            if after != before {
                tracing::info!(?before, ?after, ?action, "watchdog");
                self.status.watchdog = after;
                // RESUMING has a running encoder again; only the first IDR is still to come.
                self.status.capturing =
                    matches!(after, WatchdogState::Running | WatchdogState::Resuming);
                self.publish_status();
                if before == WatchdogState::Running && after == WatchdogState::Draining {
                    self.emit(EngineEvent::Warning(
                        "Video encoder failed: restarting capture. Footage already buffered is \
                         kept."
                            .into(),
                    ));
                }
            }
            match self.perform(action) {
                Some(next) => event = next,
                None => return,
            }
        }
    }

    /// Carries out one watchdog step. Returns the health event that answers it when the step is
    /// done already, or `None` when nothing follows or the answer comes later.
    fn perform(&mut self, action: WatchdogAction) -> Option<HealthEvent> {
        match action {
            WatchdogAction::None => None,
            WatchdogAction::Drain => {
                // `VideoSource::stop` drains the encoder's in-flight samples into the sink and
                // releases the device, so once it returns the buffer holds everything encoded.
                if let Some(video) = self.ports.video.as_mut() {
                    video.stop();
                }
                Some(HealthEvent::Drained)
            }
            WatchdogAction::FlushToDisk => self.start_flush(),
            WatchdogAction::Reinit { codec } => Some(self.reinit(codec)),
            WatchdogAction::Resume => {
                // The buffer was already cleared in `reinit` before the rebuilt encoder started,
                // so its initial IDR keyframe stays intact while we request an immediate keyframe.
                if let Some(video) = self.ports.video.as_mut() {
                    video.request_keyframe();
                }
                None
            }
            WatchdogAction::PaceDiskWrites => {
                if !self.pace_dumps {
                    self.pace_dumps = true;
                    self.emit(EngineEvent::Warning(
                        "The disk is slow; clips will be written more gently.".into(),
                    ));
                }
                None
            }
            WatchdogAction::GiveUp => {
                tracing::error!("watchdog gave up: no codec could be re-initialised");
                // Audio and a recording would otherwise run on with no video behind them.
                self.stop_recording();
                self.stop_capture();
                self.emit(EngineEvent::Error(
                    "Capture stopped: no hardware encoder could be restarted. Update the GPU \
                     driver or restart ZeroClip."
                        .into(),
                ));
                None
            }
        }
    }

    /// The watchdog's REINIT step: starts the video source again as it was last started, with
    /// `codec`, which is lower on the ladder after repeated failures.
    fn reinit(&mut self, codec: Codec) -> HealthEvent {
        let Some(config) = self.video_config else { return HealthEvent::ReinitFailed };
        let config = VideoStart { codec, ..config };
        // Before the new encoder starts: the tee would otherwise write its packets under the old
        // track header, as `restart_capture` avoids.
        if self.recording.as_ref().is_some_and(|r| r.id.is_some()) {
            self.stop_recording();
            self.emit(EngineEvent::Warning(
                "The encoder restarted, so the recording was stopped.".into(),
            ));
        }
        // Clear the flushed pre-fault GOPs BEFORE starting the rebuilt encoder so its first IDR
        // keyframe and initial packets are never wiped at `Resume`. `clear` keeps the master clock
        // anchored so PTS carries on from before the fault.
        self.clear_dvr();
        let sink: SharedSink = self.recorder.clone();
        let health = self.health_emitter();
        let Some(video) = self.ports.video.as_mut() else { return HealthEvent::ReinitFailed };
        match video.start(&config, sink, health) {
            Ok(actual) => {
                tracing::info!(codec = actual.name(), "encoder re-initialised");
                let format = video.format();
                if self.status.codec.is_some_and(|before| before != actual) {
                    self.emit(EngineEvent::Warning(format!(
                        "Encoder changed: now recording with {}. Quality may differ.",
                        actual.name()
                    )));
                }
                self.status.codec = Some(actual);
                // A step down the ladder changes the track; the buffer was cleared before start,
                // so later clips hold only the new format.
                self.video_track = format;
                HealthEvent::ReinitSucceeded
            }
            Err(error) => {
                tracing::warn!(codec = codec.name(), %error, "encoder re-init failed");
                HealthEvent::ReinitFailed
            }
        }
    }
}
