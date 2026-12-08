use std::path::PathBuf;
use std::time::{Duration, Instant};

use zc_core::Hns;
use zc_core::control::{EngineEvent, FocusChoice};
use zc_core::focus_prompt::{
    self, AUTO_TRACK_DEBOUNCE, DEBOUNCE, FocusAction, Focused, is_shell_or_overlay, pair_key,
};
use zc_core::game_exit::{self, ExitChoice, ExitPrompt, ExitStep, OnExit};
use zc_core::ports::CaptureTarget;
use zc_core::profile::{ProfileSet, exe_name};
use zc_core::settings::{CaptureMode, StorageLayout};
use zc_core::sink::SinkId;

use super::Actor;
use super::dumps::WaitingRescue;
/// How long capture stays alive after focus leaves the tracked game before tearing down the
/// pipeline, so quick alt-tabs or transient focus flickers don't rebuild D3D11 + WGC + NVENC.
pub(super) const PAUSE_GRACE: Duration = Duration::from_secs(2);

/// What a pending focus debounce will do when it expires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingKind {
    /// Emit `FocusPrompt` so the user can switch from the tracked game.
    Prompt,
    /// Auto-track an unprofiled fullscreen game with the default profile.
    AutoTrack,
}

/// An app waiting out its focus debounce.
#[derive(Clone, Debug)]
pub(super) struct PendingFocus {
    pub(super) kind: PendingKind,
    pub(super) candidate: Candidate,
    pub(super) due: Instant,
}

/// Pure 2-second grace debounce for focus-loss capture pauses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PauseGrace {
    pub(super) due: Option<Instant>,
}

impl PauseGrace {
    /// Updates the grace timer from a [`CaptureDecision`]. Returns `true` if a new pause timer
    /// was armed, or `false` otherwise.
    pub(super) fn on_decision(
        &mut self,
        decision: CaptureDecision,
        active: bool,
        returned_to_kept: bool,
        now: Instant,
    ) {
        match decision {
            CaptureDecision::Start { .. } => self.due = None,
            CaptureDecision::Keep if returned_to_kept => self.due = None,
            CaptureDecision::Keep => {}
            CaptureDecision::Pause if active => {
                self.due.get_or_insert(now + PAUSE_GRACE);
            }
            CaptureDecision::Pause => self.due = None,
        }
    }

    /// Returns `true` once when the grace deadline has elapsed and clears the timer.
    pub(super) fn poll(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.due = None;
            true
        } else {
            false
        }
    }

    pub(super) fn clear(&mut self) {
        self.due = None;
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }
}

/// An app that could take over the tracked game: what a switch needs.
#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub(super) pid: u32,
    pub(super) hwnd: isize,
    /// The executable's file name.
    pub(super) exe: String,
    /// Full path as reported by the foreground hook (for games like Siege that read beside the exe).
    pub(super) path: String,
}

/// The game window capture follows, and its exe file name.
pub(super) struct GameCapture {
    pub(super) hwnd: isize,
    pub(super) exe: String,
}

/// The game with a profile in effect: its process, and its exe file name.
pub(super) struct Tracked {
    pub(super) pid: u32,
    pub(super) exe: String,
    /// The exe as the focus event gave it: a full path when the game was tracked from focus,
    /// else just the file name. Where a game's own files are looked for.
    pub(super) path: String,
    /// The tee slot of the session recording this game's profile started. Kept so the
    /// game's exit stops that recording, and not a manual one the user started after stopping it.
    pub(super) session: Option<SinkId>,
    /// The profile wants a session but the recording slot was still finishing the previous
    /// session's file; [`Engine::on_recording_ended`] starts it once the slot is free.
    pub(super) session_pending: bool,
}

/// How many recently focused games without a profile the status keeps.
const RECENT_GAMES: usize = 8;

/// The window that took focus, as a foreground change reports it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Focus<'a> {
    pub(super) pid: u32,
    pub(super) hwnd: isize,
    pub(super) exe: &'a str,
}

/// What a foreground change does to capture in Game mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureDecision {
    /// Capture this window. `clear_buffer` when the buffer holds a different game.
    Start { hwnd: isize, clear_buffer: bool },
    /// Stop capture, and keep the buffer.
    Pause,
    /// Leave capture as it is.
    Keep,
}

/// Decides what a focus change does to capture. `tracked` is the tracked game, if any, and
/// `kept` is the game whose buffer is held (window, exe file name), and `capturing` says whether
/// its window is being captured now.
///
/// In Screen mode nothing changes. In Game mode, any actively tracked game (profiled, switched to,
/// or auto-tracked) or profiled game starts capture (or moves it to its new window), and any other
/// app pauses it. While a game is tracked, another game doesn't move capture: it is a candidate for
/// a prompt, so it pauses like any other app. ZeroClip's own windows and shell/transient overlays
/// are ignored, so opening ZeroClip, the Start menu, or Game Bar mid-game doesn't pause capture.
pub(super) fn capture_decision(
    mode: CaptureMode,
    profiles: &ProfileSet,
    tracked: Option<&str>,
    kept: Option<(isize, &str)>,
    capturing: bool,
    own_pid: u32,
    focus: Focus<'_>,
) -> CaptureDecision {
    if mode == CaptureMode::Screen || focus.pid == own_pid || is_shell_or_overlay(focus.exe) {
        return CaptureDecision::Keep;
    }
    let is_tracked = tracked.is_some_and(|game| focus_prompt::same_game(game, focus.exe));
    let is_profiled = profiles.find(focus.exe).is_some();
    if tracked.is_some() && !is_tracked {
        return CaptureDecision::Pause;
    }
    if !is_tracked && !is_profiled {
        return CaptureDecision::Pause;
    }
    let same_game =
        kept.is_some_and(|(_, exe)| exe_name(exe).eq_ignore_ascii_case(exe_name(focus.exe)));
    let same_window = kept.is_some_and(|(hwnd, _)| hwnd == focus.hwnd);
    if capturing && same_window && same_game {
        return CaptureDecision::Keep;
    }
    CaptureDecision::Start { hwnd: focus.hwnd, clear_buffer: kept.is_some() && !same_game }
}

impl Actor {
    /// Handles a focus change for profiles. A profiled game becomes the tracked game when
    /// nothing is tracked: its profile applies, and its process gets the input watch and the game
    /// audio. An unprofiled fullscreen game (not on the non-game denylist) is auto-tracked in Game
    /// mode after [`AUTO_TRACK_DEBOUNCE`] using the default profile. Any other app keeps the
    /// current profile (sticky), so alt-tabbing to Discord or opening Task Manager can't shrink the
    /// buffer before a crash rescue. A second game, or a fullscreen game without a profile, is a
    /// candidate: after the debounce the user is asked, and nothing moves until they answer.
    ///
    /// Returns whether this focus started tracking a game immediately, so the caller can start its
    /// session recording once capture is running.
    pub(super) fn on_profile_focus(
        &mut self,
        pid: u32,
        hwnd: isize,
        exe: &str,
        fullscreen: bool,
    ) -> bool {
        let name = exe_name(exe);
        let ours = pid == std::process::id();
        let focused =
            Focused { exe, profiled: self.settings.profiles.find(exe).is_some(), fullscreen, ours };
        let action = {
            let tracked = self.tracked.as_ref().map(|t| t.exe.as_str());
            let asked = tracked.is_some_and(|t| self.prompted.contains(&pair_key(t, name)));
            focus_prompt::on_focus(tracked, focused, asked)
        };
        match action {
            FocusAction::Ignore => false,
            FocusAction::Track => {
                if self.tracked.as_ref().is_some_and(|tracked| tracked.pid == pid) {
                    return false;
                }
                self.track_game(pid, exe);
                true
            }
            FocusAction::TrackAfterDebounce => {
                if self.settings.video.capture_mode != CaptureMode::Game {
                    return false;
                }
                self.schedule_pending(
                    PendingKind::AutoTrack,
                    pid,
                    hwnd,
                    name,
                    exe,
                    AUTO_TRACK_DEBOUNCE,
                );
                false
            }
            FocusAction::Ask => {
                self.schedule_pending(PendingKind::Prompt, pid, hwnd, name, exe, DEBOUNCE);
                false
            }
        }
    }

    /// Arms or updates the pending focus debounce without resetting the deadline if the same
    /// candidate and kind are already waiting.
    fn schedule_pending(
        &mut self,
        kind: PendingKind,
        pid: u32,
        hwnd: isize,
        name: &str,
        path: &str,
        debounce: Duration,
    ) {
        if let Some(pending) = self.focus_pending.as_mut()
            && pending.kind == kind
            && focus_prompt::same_game(&pending.candidate.exe, name)
        {
            pending.candidate.pid = pid;
            pending.candidate.hwnd = hwnd;
            if path.len() > pending.candidate.path.len() {
                pending.candidate.path = path.to_owned();
            }
            return;
        }
        let candidate = Candidate { pid, hwnd, exe: name.to_owned(), path: path.to_owned() };
        self.focus_pending = Some(PendingFocus { kind, candidate, due: Instant::now() + debounce });
    }

    /// Makes the app behind `pid` the tracked game: its process gets the input watch and
    /// the game audio, and its profile (the default for an app without one) applies. Used for a
    /// profiled game when nothing is tracked, auto-tracked fullscreen games, and a user switch.
    fn track_game(&mut self, pid: u32, exe: &str) {
        let name = exe_name(exe);
        let profile = self.settings.profiles.resolve(exe).clone();
        // The previous game's session ends with its tracking: only the tracked game's exit is
        // acted on, so nothing else would ever stop it.
        self.stop_session();
        // Never merge a newly tracked game's save into an earlier game's clip (e.g. in Screen mode).
        self.last_save = None;
        self.recent_autos.clear();
        self.tracked = Some(Tracked {
            pid,
            exe: name.to_owned(),
            path: exe.to_owned(),
            session: None,
            session_pending: false,
        });
        self.sync_auto_feeds();
        self.status.game = Some(name.to_owned());
        self.remember_recent(name);
        if let Some(input) = self.ports.input.as_mut()
            && let Err(error) = input.watch_process(pid)
        {
            tracing::warn!(pid, %error, "couldn't watch the game's process");
        }
        if let Some(audio) = self.ports.game_audio.as_mut() {
            audio.set_target_process(Some(pid));
        }
        self.apply_profile(&profile, name, true);
    }

    /// A focus change to `exe` ends a candidate's wait and its prompt, unless `exe` is that
    /// candidate (and still qualifies for its pending kind). The tracked game is unchanged either
    /// way. Shell hosts and transient overlays never end them.
    pub(super) fn settle_candidates(&mut self, exe: &str, is_candidate: bool) {
        if is_shell_or_overlay(exe) {
            return;
        }
        let name = exe_name(exe);
        if let Some(pending) = &self.focus_pending {
            let same = focus_prompt::same_game(&pending.candidate.exe, name);
            if !(same && is_candidate) {
                self.focus_pending = None;
            }
        }
        if self.focus_prompt.as_ref().is_some_and(|c| !focus_prompt::same_game(&c.exe, name)) {
            self.focus_prompt = None;
        }
    }

    /// The pending focus debounce expired: either auto-track an unprofiled fullscreen game or emit
    /// the focus prompt for a second candidate.
    pub(super) fn on_focus_settled(&mut self) {
        let Some(pending) = self.focus_pending.take() else { return };
        match pending.kind {
            PendingKind::AutoTrack => {
                if self.tracked.is_some() || self.settings.video.capture_mode != CaptureMode::Game {
                    return;
                }
                let candidate = pending.candidate;
                self.track_game(candidate.pid, &candidate.path);
                self.on_capture_focus(Focus {
                    pid: candidate.pid,
                    hwnd: candidate.hwnd,
                    exe: &candidate.path,
                });
                self.start_session();
                self.status.game = self.active_game_name();
                self.publish_status();
            }
            PendingKind::Prompt => {
                let candidate = pending.candidate;
                let Some(current) = self.tracked.as_ref().map(|t| t.exe.clone()) else { return };
                self.prompted.insert(pair_key(&current, &candidate.exe));
                self.emit(EngineEvent::FocusPrompt { current, candidate: candidate.exe.clone() });
                self.focus_prompt = Some(candidate);
            }
        }
    }

    /// The user's answer to the focus prompt. Switch tracks the candidate as a profiled
    /// focus would, and starts its capture. Keep, or a prompt that already went away, does
    /// nothing to the tracked game.
    pub(super) fn on_focus_choice(&mut self, choice: FocusChoice) {
        let Some(candidate) = self.focus_prompt.take() else { return };
        if choice == FocusChoice::Switch {
            self.track_game(candidate.pid, &candidate.path);
            self.on_capture_focus(Focus {
                pid: candidate.pid,
                hwnd: candidate.hwnd,
                exe: &candidate.path,
            });
            self.start_session();
            self.status.game = self.active_game_name();
        }
        self.publish_status();
    }

    /// Starts the tracked game's session recording when its profile asks for one. It takes the one recording slot, so it gets the same `.partial` + repair
    /// robustness as a manual recording, and the DVR keeps buffering alongside it. A recording
    /// already running is left alone: the user started it, so it isn't ours to replace.
    pub(super) fn start_session(&mut self) {
        let Some(tracked) = self.tracked.as_ref() else { return };
        let wanted = self.settings.profiles.resolve(&tracked.exe).session_recording;
        if !wanted {
            return;
        }
        if let Some(recording) = self.recording.as_ref() {
            // `id` is None once a stop was asked for: the file is only being finished, so the
            // session can start as soon as the slot frees up.
            if recording.id.is_none() {
                if let Some(tracked) = self.tracked.as_mut() {
                    tracked.session_pending = true;
                }
            } else {
                tracing::debug!("session recording skipped: a recording is already running");
            }
            return;
        }
        self.start_recording("session");
        let id = self.recording.as_ref().and_then(|recording| recording.id);
        if let Some(tracked) = self.tracked.as_mut() {
            tracked.session = id;
        }
    }

    /// Stops the tracked game's session recording, if it is still the one running. The IO thread
    /// finishes the file and reports `RecordingStopped`, as for a manual stop.
    pub(super) fn stop_session(&mut self) {
        let Some(id) = self.tracked.as_mut().and_then(|tracked| tracked.session.take()) else {
            return;
        };
        if self.recording.as_ref().is_some_and(|recording| recording.id == Some(id)) {
            self.stop_recording();
        }
    }

    /// A watched process ended. Only the tracked game's exit matters: an unexpected exit
    /// rescues the buffer first, then its session recording stops, game audio lets go of
    /// its process, and the default profile applies again. Any other pid is a game tracked
    /// earlier, whose profile has already been replaced.
    pub(super) fn on_process_exited(&mut self, pid: u32, exit_code: u32) {
        let Some(game) =
            self.tracked.as_ref().filter(|tracked| tracked.pid == pid).map(|t| t.exe.clone())
        else {
            tracing::debug!(pid, exit_code, "an untracked process exited");
            return;
        };
        tracing::info!(pid, exit_code, "the tracked game exited");
        let has_footage = self.settings.dvr.enabled
            && self.video_track.is_some()
            && self.recorder.buffered() > Hns::ZERO;
        // 0 is a clean quit. Task Manager's End task (Details tab) and `taskkill` report 1, and a
        // crash reports its NTSTATUS, such as 0xC0000005 for an access violation. So anything but
        // 0 is unexpected.
        match game_exit::on_exit(exit_code, has_footage) {
            OnExit::Rescue => {
                // One dump at a time. The game stays tracked while the rescue waits, so its
                // profile keeps the buffer at the game's window; `on_clip_written` comes back
                // for it.
                if self.saving.is_some() {
                    tracing::info!(pid, "crash rescue waits for the dump being written");
                    self.rescue_waiting = Some(WaitingRescue { pid, game, exit_code });
                    return;
                }
                // Before anything below: the default profile can shrink the buffer and drop the
                // footage the rescue exists to save.
                self.rescue(&game, exit_code);
            }
            OnExit::Ask => {
                self.ask_to_save(pid, game);
                return;
            }
            OnExit::Release => {}
        }
        self.release_game();
    }

    /// The game quit normally and its footage is still buffered: ask whether to save it. The
    /// buffer keeps the old game until the answer, a timeout or another game's focus ends the
    /// question ([`finish_exit`](Self::finish_exit)), so the next clip never holds it.
    fn ask_to_save(&mut self, pid: u32, game: String) {
        // The game's window is gone: stop the encoder and its session recording now, keep the
        // buffer. `release_game` does the rest once the question ends.
        self.stop_session();
        self.stop_dead_game_capture(&game);
        let duration = self.recorder.buffered().min(self.status.buffer_window);
        self.exit_prompt = Some(ExitPrompt::new(pid, game.clone(), Instant::now()));
        self.exit_saving = false;
        self.publish_status();
        self.emit(EngineEvent::GameClosed { game, duration });
    }

    /// The user's answer to the game-closed prompt.
    pub(super) fn on_exit_choice(&mut self, choice: ExitChoice) {
        if !self.exit_saving {
            self.step_exit(Some(choice));
        }
    }

    /// Carries out the open question's next step. Save starts the clip and waits for its end;
    /// Discard ends the question now.
    pub(super) fn step_exit(&mut self, answer: Option<ExitChoice>) {
        let Some(prompt) = self.exit_prompt.as_ref() else { return };
        match prompt.step(answer, Instant::now()) {
            ExitStep::Wait => {}
            // The normal save path: its `ClipSaved` is tagged with the still-tracked game. A
            // busy dump slot has said so and leaves the question open for another try.
            ExitStep::Save => self.exit_saving = self.save_clip(),
            ExitStep::Discard => self.finish_exit(),
        }
    }

    /// Ends the question: the old game's buffer is cleared and the game is let go, so the next
    /// clip starts fresh. If another game was tracked meanwhile, that game owns the buffer now
    /// and is left alone.
    pub(super) fn finish_exit(&mut self) {
        self.exit_saving = false;
        let Some(prompt) = self.exit_prompt.take() else { return };
        if self.tracked.as_ref().is_some_and(|t| t.pid == prompt.pid) {
            tracing::info!(game = prompt.game, "game closed; starting a fresh buffer");
            self.clear_dvr();
            self.release_game();
        }
    }

    /// Lets go of the tracked game after it exited: its session recording stops, game audio
    /// releases its process, and the default profile applies again.
    pub(super) fn release_game(&mut self) {
        self.stop_session();
        self.pause_grace.clear();
        if let Some(audio) = self.ports.game_audio.as_mut() {
            audio.set_target_process(None);
        }
        if let Some(gone) = self.tracked.as_ref().map(|t| t.exe.clone()) {
            self.stop_dead_game_capture(&gone);
        }
        self.tracked = None;
        self.last_save = None;
        self.recent_autos.clear();
        self.sync_auto_feeds();
        // A prompt about the game that just exited has nothing left to switch away from.
        self.focus_pending = None;
        self.focus_prompt = None;
        self.status.game = None;
        let default = self.settings.profiles.default.clone();
        self.apply_profile(&default, "*", false);
        self.publish_status();
    }

    /// Game mode captures the game's window, which is gone now: stop instead of leaving the
    /// encoder running on a dead target. The buffer stays for clips.
    fn stop_dead_game_capture(&mut self, gone: &str) {
        if self.game_capture.as_ref().is_some_and(|c| gone.eq_ignore_ascii_case(&c.exe)) {
            self.game_capture = None;
            self.stop_capture();
        }
    }

    /// Moves `exe` to the front of the recent games, dropping an older entry for it, and keeps
    /// the newest [`RECENT_GAMES`].
    fn remember_recent(&mut self, exe: &str) {
        let recent = &mut self.status.recent_games;
        recent.retain(|game| !game.eq_ignore_ascii_case(exe));
        recent.insert(0, exe.to_owned());
        recent.truncate(RECENT_GAMES);
    }

    /// Starts, pauses (after [`PAUSE_GRACE`]) or keeps capture for the window that took focus.
    pub(super) fn on_capture_focus(&mut self, focus: Focus<'_>) {
        let kept = self.game_capture.as_ref().map(|game| (game.hwnd, game.exe.as_str()));
        // `status.capturing` is false mid-recovery, but the capture session is still alive.
        let active = self.status.capturing || self.watchdog.is_some();
        let tracked = self.tracked.as_ref().map(|t| t.exe.as_str());
        let decision = capture_decision(
            self.settings.video.capture_mode,
            &self.settings.profiles,
            tracked,
            kept,
            active,
            std::process::id(),
            focus,
        );
        let returned_to_kept = kept.is_some_and(|(hwnd, exe)| {
            hwnd == focus.hwnd && focus_prompt::same_game(exe, focus.exe)
        });
        // Not `status.capturing`: that is false mid-recovery, and a recovery left running would
        // restart the encoder while the user is in another app.
        let pipeline_alive = self.watchdog.is_some();
        self.pause_grace.on_decision(decision, pipeline_alive, returned_to_kept, Instant::now());
        match decision {
            CaptureDecision::Keep | CaptureDecision::Pause => {}
            CaptureDecision::Start { hwnd, clear_buffer } => {
                if active {
                    // The file's header holds the old window's size and codec, so it can't
                    // carry the new window's frames (as in `restart_capture`).
                    if self.recording.as_ref().is_some_and(|r| r.id.is_some()) {
                        self.stop_recording();
                        self.emit(EngineEvent::Warning(
                            "Capture moved to another window, so the recording was stopped.".into(),
                        ));
                    }
                    self.stop_capture();
                }
                // A rescue waiting for the dump slot still needs the dead game's footage, so it
                // isn't cleared. Trade-off: the new game's first clips can hold the old game too.
                if clear_buffer && self.rescue_waiting.is_none() {
                    self.clear_dvr();
                }
                let exe = exe_name(focus.exe).to_owned();
                tracing::info!(exe, hwnd, clear_buffer, "capturing the game window");
                self.game_capture = Some(GameCapture { hwnd, exe });
                self.start_capture(CaptureTarget::Window(hwnd));
            }
        }
    }

    /// Focus stayed away from the captured game for [`PAUSE_GRACE`], so tear down capture now.
    pub(super) fn on_pause_grace_elapsed(&mut self) {
        if self.settings.video.capture_mode == CaptureMode::Game && self.watchdog.is_some() {
            tracing::info!("focus left the game for {:?}; capture paused", PAUSE_GRACE);
            self.stop_capture();
            self.publish_status();
        }
    }

    /// Executable file name of the active tracked or captured game, if any. Never returns a
    /// non-game foreground app.
    pub(super) fn active_game_name(&self) -> Option<String> {
        self.tracked
            .as_ref()
            .map(|t| t.exe.clone())
            .or_else(|| self.game_capture.as_ref().map(|g| g.exe.clone()))
    }

    /// Where a `kind` file ("Clips", "Recordings", "Screenshots") goes under the chosen layout.
    pub(super) fn media_dir(&self, kind: &str) -> PathBuf {
        self.media_dir_for(kind, self.active_game_name().as_deref())
    }

    /// Where a `kind` file goes for an explicit `game` name (used by crash rescue so a dump
    /// always lands in the crashed game's folder even if focus moved elsewhere).
    pub(super) fn media_dir_for(&self, kind: &str, game: Option<&str>) -> PathBuf {
        match (self.settings.recording.layout, game) {
            (StorageLayout::PerGame, Some(game)) => {
                self.output_dir.join(zc_core::fs_name::safe_folder_name(game)).join(kind)
            }
            _ => self.output_dir.clone(),
        }
    }
}
