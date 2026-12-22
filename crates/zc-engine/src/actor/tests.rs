use zc_core::Codec;
use zc_core::control::{FocusChoice, MicState};
use zc_core::media::{TrackId, TrackKind};
use zc_core::ports::{AudioStart, CaptureTarget, SourceError};
use zc_core::profile::ProfileSet;
use zc_core::settings::StorageLayout;
use zc_core::sink::SharedSink;
use zc_core::watchdog::WatchdogState;

use crate::disk_dvr;
use crate::output::{self, OutputConfig};

#[test]
fn close_auto_clip_events_join_and_the_most_notable_names_the_clip() {
    let s = Hns::from_secs;
    let (before, after, window, max_span) = (s(15), s(5), s(10), s(300));
    let mut p = super::AutoPending {
        events: vec!["kill".into()],
        start: s(85),
        end: s(105),
        first: s(100),
        last: s(100),
        full_round: false,
        due: std::time::Instant::now(),
    };
    assert!(
        p.join_batch(&["ace".into()], s(108), s(108), before, after, window, max_span, false),
        "8 s after the last"
    );
    assert_eq!((p.title().as_str(), p.start, p.end, p.last), ("Ace", s(85), s(113), s(108)));
    assert!(p.join_batch(&["kill".into()], s(115), s(115), before, after, window, max_span, false));
    assert_eq!((p.title().as_str(), p.end), ("Ace", s(120)), "ace stays the name");
    assert!(
        !p.join_batch(&["kill".into()], s(140), s(140), before, after, window, max_span, false),
        "too late"
    );
    // An event reported late, from before the clip's first one, grows it backwards.
    assert!(p.join_batch(&["kill".into()], s(110), s(110), before, after, window, max_span, false));
    assert!(p.join_batch(&["death".into()], s(108), s(108), s(30), after, window, max_span, false));
    assert_eq!((p.start, p.last), (s(78), s(115)));
    assert_eq!(super::wait_for(s(120), s(100)), std::time::Duration::from_secs(20));
    assert_eq!(super::wait_for(s(100), s(120)), std::time::Duration::ZERO, "already past");
}

#[test]
fn a_late_reported_event_lands_in_the_past_and_its_clip_is_ready_at_once() {
    let s = Hns::from_secs;
    assert_eq!(super::past_anchor(s(300), s(40)), Some(s(260)));
    assert_eq!(super::past_anchor(s(30), s(40)), None, "buffer is younger than the event");
    assert_eq!(super::past_anchor(Hns::ZERO, Hns::ZERO), None, "empty buffer");
    let at = super::past_anchor(s(300), s(40)).unwrap();
    // 15 s before and 5 s after, with footage up to 300 s already buffered.
    assert_eq!(super::wait_for(at + s(5), s(300)), std::time::Duration::ZERO);
    let mut p = super::AutoPending {
        events: vec!["kill".into()],
        start: at.saturating_sub(s(15)),
        end: at + s(5),
        first: at,
        last: at,
        full_round: false,
        due: std::time::Instant::now(),
    };
    // A second kill 6 s later, reported at the same time, joins and extends the clip.
    assert!(p.join_batch(
        &["multi_kill".into()],
        s(266),
        s(266),
        s(15),
        s(5),
        s(10),
        s(300),
        false
    ));
    assert_eq!((p.title().as_str(), p.start, p.end), ("Multi-kill", s(245), s(271)));
}

#[test]
fn a_cleared_output_dir_falls_back_to_the_default() {
    let default = Path::new("default");
    assert_eq!(super::resolve_output_dir(Some(Path::new("custom")), default), Path::new("custom"));
    assert_eq!(super::resolve_output_dir(None, default), default);
}

#[test]
fn a_new_codec_or_size_changes_the_video_format() {
    let track = |codec, width, height| TrackInfo {
        track: TrackId::Video,
        label: "Video".into(),
        kind: TrackKind::Video { codec, width, height, fps: 60 },
        codec_private: Vec::new(),
    };
    let base = track(Codec::H264, 1920, 1080);
    assert!(!super::video_format_changed(Some(&base), Some(&base)));
    assert!(super::video_format_changed(Some(&base), Some(&track(Codec::H264, 1280, 720))));
    assert!(super::video_format_changed(Some(&base), Some(&track(Codec::Hevc, 1920, 1080))));
    assert!(!super::video_format_changed(None, Some(&base)), "no earlier track");
}

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use zc_core::hotkey::Key;

use crate::synthetic::{SyntheticInput, SyntheticVideoSource};

use super::*;

/// A video source that never touches a GPU and can be told to fail. It records the target of
/// every start.
struct FakeVideo {
    fail: bool,
    targets: Arc<Mutex<Vec<CaptureTarget>>>,
}

impl VideoSource for FakeVideo {
    fn start(
        &mut self,
        config: &VideoStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError> {
        self.targets.lock().unwrap().push(config.target);
        if self.fail {
            Err(SourceError::Unsupported("no GPU in this test".into()))
        } else {
            Ok(Codec::Hevc)
        }
    }
    fn format(&self) -> Option<TrackInfo> {
        (!self.fail).then(|| TrackInfo {
            track: TrackId::Video,
            label: "Video".into(),
            kind: TrackKind::Video { codec: Codec::Hevc, width: 1920, height: 1080, fps: 60 },
            codec_private: Vec::new(),
        })
    }
    fn stop(&mut self) {}
    fn request_keyframe(&mut self) {}
    fn screenshot(&mut self, path: &Path) -> Result<(), SourceError> {
        std::fs::write(path, b"png").map_err(|e| SourceError::Other(e.to_string()))
    }
}

fn with_video(fail: bool) -> Ports {
    Ports { video: Some(Box::new(FakeVideo { fail, targets: Arc::default() })), ..Ports::default() }
}

/// The default settings, in Screen mode, for tests about the whole screen.
fn screen_settings() -> Settings {
    let mut settings = Settings::default();
    settings.video.capture_mode = CaptureMode::Screen;
    settings.dvr.storage = DvrStorage::Ram; // the RAM-ceiling tests need the RAM buffer, not the disk default
    settings
}

#[test]
fn changed_video_settings_restart_capture_once() {
    let targets = Arc::new(Mutex::new(Vec::new()));
    let video = FakeVideo { fail: false, targets: Arc::clone(&targets) };
    let (engine, _) =
        spawn_in(screen_settings(), Ports { video: Some(Box::new(video)), ..Ports::default() });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));

    let mut settings = screen_settings();
    settings.profiles.default.buffer_secs = 90; // not a video setting
    engine.send(Command::ApplySettings(Box::new(settings.clone()))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert_eq!(targets.lock().unwrap().len(), 1, "unchanged video settings keep capturing");

    settings.video.fps = 30;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));
    assert_eq!(targets.lock().unwrap().len(), 2);
}

const TIMEOUT: Duration = Duration::from_secs(5);

fn spawn(ports: Ports) -> (EngineHandle, Arc<AtomicUsize>) {
    spawn_in(Settings::default(), ports)
}

fn spawn_in(settings: Settings, ports: Ports) -> (EngineHandle, Arc<AtomicUsize>) {
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    let config =
        EngineConfig { settings, default_output_dir: std::env::temp_dir().join("zeroclip-test") };
    let engine = Engine::spawn(
        config,
        ports,
        Arc::new(move |()| {
            counter.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .expect("spawn");
    (engine, wakes)
}

/// Waits for the first event matching `pred`.
fn wait_for(engine: &EngineHandle, pred: impl Fn(&EngineEvent) -> bool) -> EngineEvent {
    loop {
        let event = engine.wait_event(TIMEOUT).expect("timed out waiting for an event");
        if pred(&event) {
            return event;
        }
    }
}

#[test]
fn starts_reports_status_and_shuts_down() {
    let (engine, wakes) = spawn(Ports::default());
    let status = wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let EngineEvent::Status(status) = status else { unreachable!() };
    assert!(!status.capturing);
    // The wake fires just after the event is queued, so give it a moment.
    let deadline = std::time::Instant::now() + TIMEOUT;
    while wakes.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(wakes.load(Ordering::Relaxed) > 0, "UI must be woken for every event");
    engine.shutdown();
}

#[test]
fn applying_settings_publishes_a_new_status() {
    let (engine, _) = spawn(Ports::default());
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let mut settings = Settings::default();
    settings.profiles.default.buffer_secs = 90;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let EngineEvent::Status(status) = event else { unreachable!() };
    assert_eq!(status.buffer_window, zc_core::Hns::from_secs(90));
}

#[test]
fn reports_the_codec_once_capture_starts() {
    let (engine, _) = spawn_in(screen_settings(), with_video(false));
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.capturing && s.codec == Some(Codec::Hevc)),
    );
}

#[test]
fn capture_failure_is_reported_not_fatal() {
    let (engine, _) = spawn_in(screen_settings(), with_video(true));
    wait_for(&engine, |e| matches!(e, EngineEvent::Error(m) if m.starts_with("Capture")));
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let EngineEvent::Status(status) = event else { unreachable!() };
    assert!(!status.capturing);
}

#[test]
fn audio_does_not_start_when_video_failed() {
    let game = FakeAudio::default();
    let ports = Ports {
        video: Some(Box::new(FakeVideo { fail: true, targets: Arc::default() })),
        game_audio: Some(Box::new(game.clone())),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(screen_settings(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Error(m) if m.starts_with("Capture")));
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert_eq!(game.0.lock().unwrap().0, 0, "no audio without video");
    engine.shutdown();
}

#[test]
fn game_mode_capture_stops_when_the_game_exits() {
    let (targets, input) = (Arc::new(Mutex::new(Vec::new())), FakeInput::default());
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(FakeVideo { fail: false, targets })),
        ..Ports::default()
    };
    let mut settings = Settings::default();
    settings.profiles.games.iter_mut().for_each(|game| game.session_recording = false);
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let emit = input.0.lock().unwrap().clone().expect("input started");
    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for_focus(&engine, CS2, true);
    emit(OsEvent::ProcessExited { pid: 42, exit_code: 0 });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.game.is_none() && !s.capturing));
    engine.shutdown();
}

#[test]
fn video_start_follows_settings() {
    let start = video_start(&Settings::default(), CaptureTarget::PrimaryMonitor);
    assert_eq!(start.codec, Codec::Av1, "Auto asks for the best codec");
    assert_eq!(start.min_bitrate_bps, 5_000_000);
    assert_eq!(start.max_bitrate_bps, 20_000_000);
    assert_eq!(start.keyframe_interval, zc_core::Hns::from_secs(1));
    assert!(!start.capture_cursor);
    assert_eq!(start.target, CaptureTarget::PrimaryMonitor);
}

#[test]
fn screen_mode_targets_the_chosen_monitor() {
    let mut settings = Settings::default();
    settings.video.monitor = Some(1);
    assert_eq!(screen_target(&settings), CaptureTarget::Monitor(1));
    assert_eq!(video_start(&settings, screen_target(&settings)).target, CaptureTarget::Monitor(1));
}

fn focus(pid: u32, hwnd: isize, exe: &str) -> Focus<'_> {
    Focus { pid, hwnd, exe }
}

const CS2: &str = r"C:\Games\cs2.exe";
const DISCORD: &str = r"C:\Apps\Discord.exe";

#[test]
fn screen_mode_never_changes_capture() {
    let decision = capture_decision(
        CaptureMode::Screen,
        &ProfileSet::default(),
        None,
        None,
        true,
        1,
        focus(9, 5, DISCORD),
    );
    assert_eq!(decision, CaptureDecision::Keep);
}

#[test]
fn game_mode_starts_on_a_profiled_game() {
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        Some("cs2.exe"),
        None,
        false,
        1,
        focus(42, 100, CS2),
    );
    assert_eq!(decision, CaptureDecision::Start { hwnd: 100, clear_buffer: false });
}

#[test]
fn game_mode_pauses_on_any_other_app() {
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        Some("cs2.exe"),
        Some((100, "cs2.exe")),
        true,
        1,
        focus(8, 5, DISCORD),
    );
    assert_eq!(decision, CaptureDecision::Pause);
}

#[test]
fn same_game_after_a_pause_keeps_the_buffer() {
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        Some("cs2.exe"),
        Some((100, "cs2.exe")),
        false,
        1,
        focus(42, 100, CS2),
    );
    assert_eq!(decision, CaptureDecision::Start { hwnd: 100, clear_buffer: false });
}

#[test]
fn a_candidate_game_does_not_move_capture_while_one_is_tracked() {
    // The prompt decides, so capture stays off the second game and keeps its buffer.
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        Some("cs2.exe"),
        Some((100, "cs2.exe")),
        true,
        1,
        focus(77, 300, r"D:\Games\RainbowSix.exe"),
    );
    assert_eq!(decision, CaptureDecision::Pause);
}

#[test]
fn a_different_game_clears_the_buffer_when_none_is_tracked() {
    // After the tracked game exited, the next game is tracked at once and takes the buffer.
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        None,
        Some((100, "cs2.exe")),
        false,
        1,
        focus(77, 300, r"D:\Games\RainbowSix.exe"),
    );
    assert_eq!(decision, CaptureDecision::Start { hwnd: 300, clear_buffer: true });
}

#[test]
fn another_window_of_the_same_game_moves_capture_and_keeps_the_buffer() {
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        Some("cs2.exe"),
        Some((100, "cs2.exe")),
        true,
        1,
        focus(42, 200, CS2),
    );
    assert_eq!(decision, CaptureDecision::Start { hwnd: 200, clear_buffer: false });
}

#[test]
fn the_game_being_captured_is_left_alone() {
    let decision = capture_decision(
        CaptureMode::Game,
        &ProfileSet::default(),
        Some("cs2.exe"),
        Some((100, "cs2.exe")),
        true,
        1,
        focus(42, 100, CS2),
    );
    assert_eq!(decision, CaptureDecision::Keep);
}

#[test]
fn zeroclip_and_shell_overlays_never_pause_capture() {
    let (profiles, kept) = (ProfileSet::default(), Some((100, "cs2.exe")));
    let own = capture_decision(
        CaptureMode::Game,
        &profiles,
        Some("cs2.exe"),
        kept,
        true,
        1,
        focus(1, 5, DISCORD),
    );
    assert_eq!(own, CaptureDecision::Keep, "our own window is ignored");
    for exe in [
        r"C:\Windows\explorer.exe",
        r"C:\Windows\SystemApps\SearchHost.exe",
        "GameBar.exe",
        "GameOverlayUI.exe",
        "NVIDIA Overlay.exe",
        "OpenCrosshair.exe",
    ] {
        let decision = capture_decision(
            CaptureMode::Game,
            &profiles,
            Some("cs2.exe"),
            kept,
            true,
            1,
            focus(3, 6, exe),
        );
        assert_eq!(decision, CaptureDecision::Keep, "{exe} must never pause capture");
    }
}

#[test]
fn a_game_without_a_profile_is_captured_only_when_tracked() {
    let mut settings = Settings::default();
    settings.profiles.games.clear();
    let untracked = capture_decision(
        CaptureMode::Game,
        &settings.profiles,
        None,
        None,
        false,
        1,
        focus(42, 100, CS2),
    );
    assert_eq!(untracked, CaptureDecision::Pause, "untracked without profile is not captured");

    let tracked = capture_decision(
        CaptureMode::Game,
        &settings.profiles,
        Some("cs2.exe"),
        None,
        false,
        1,
        focus(42, 100, CS2),
    );
    assert_eq!(
        tracked,
        CaptureDecision::Start { hwnd: 100, clear_buffer: false },
        "tracked unprofiled game (Switch or auto-track) must be captured"
    );
}

#[test]
fn pause_grace_debounces_focus_loss_and_cancels_on_return() {
    let t0 = Instant::now();
    let mut grace = PauseGrace::default();

    // Leaving to Discord arms the 2-second grace deadline.
    grace.on_decision(CaptureDecision::Pause, true, false, t0);
    assert_eq!(grace.due(), Some(t0 + PAUSE_GRACE));
    assert!(!grace.poll(t0 + Duration::from_millis(1500)));

    // Switching to another desktop app keeps the original deadline rather than resetting.
    grace.on_decision(CaptureDecision::Pause, true, false, t0 + Duration::from_millis(1600));
    assert_eq!(grace.due(), Some(t0 + PAUSE_GRACE));

    // Returning to the captured game before 2s cancels the pending pause cleanly.
    grace.on_decision(CaptureDecision::Keep, true, true, t0 + Duration::from_millis(1800));
    assert_eq!(grace.due(), None);
    assert!(!grace.poll(t0 + Duration::from_secs(3)));

    // Staying away for >= 2s fires once.
    grace.on_decision(CaptureDecision::Pause, true, false, t0);
    assert!(grace.poll(t0 + PAUSE_GRACE));
    assert_eq!(grace.due(), None);
    assert!(!grace.poll(t0 + PAUSE_GRACE + Duration::from_secs(1)));
}
#[test]
fn file_stamp_is_sortable_and_has_no_colons() {
    let t = time::macros::datetime!(2023-11-14 22:13:20.5 UTC);
    assert_eq!(file_stamp(t), "2023-11-14 22-13-20.500");
}

#[test]
fn screenshot_is_saved_in_the_output_folder() {
    let (engine, _) = spawn_in(screen_settings(), with_video(false));
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));
    engine.send(Command::Screenshot).unwrap();
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::ScreenshotSaved { .. }));
    let EngineEvent::ScreenshotSaved { path } = event else { unreachable!() };
    assert_eq!(path.parent(), Some(std::env::temp_dir().join("zeroclip-test").as_path()));
    assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
    assert!(path.is_file());
    let _ = std::fs::remove_file(path);
}

#[test]
fn saving_with_nothing_buffered_writes_no_file() {
    let dir = std::env::temp_dir().join(format!("zeroclip-clip-empty-{}", std::process::id()));
    let cfg = OutputConfig::from_settings(&Settings::default(), dir.clone(), DriveKind::Ssd);
    let recorder = Recorder::new(DvrConfig { video_bytes: 10_000_000, audio_bytes: 1_000_000 });
    let result =
        save_clip_file(&recorder, Hns::from_secs(60), Hns::from_secs(60), &cfg, &[], "clip");
    assert!(matches!(result, Err(ClipError::NothingBuffered)));
    assert!(!dir.exists(), "the file is only created once there is a clip to write");
}

#[test]
fn a_save_starts_over_when_the_ring_is_lapped_and_gives_up_after_the_retries() {
    let dir = std::env::temp_dir().join(format!("zeroclip-clip-lapped-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = OutputConfig::from_settings(&Settings::default(), dir.clone(), DriveKind::Ssd);
    let video = TrackInfo {
        track: TrackId::Video,
        label: "Video".into(),
        kind: TrackKind::Video { codec: Codec::H264, width: 1920, height: 1080, fps: 60 },
        codec_private: Vec::new(),
    };
    let packets = zc_core::testing::SyntheticStream::new().take_secs(2);
    let create = || output::create_file(&dir, "clip", "mp4");
    let lapped = || io::Error::other(disk_dvr::Lapped);
    let files = || std::fs::read_dir(&dir).map_or(0, Iterator::count);

    // Lapped twice, after packets were written: each partial file is removed, the third
    // attempt is kept.
    let mut attempts = Vec::new();
    let (path, length) =
        write_streamed(create, std::slice::from_ref(&video), &cfg, |attempt, write| {
            attempts.push(attempt);
            for packet in packets.iter().filter(|p| p.meta.track == TrackId::Video) {
                write(packet.view())?;
            }
            if attempt < 2 { Err(lapped()) } else { Ok(Hns::from_secs(2)) }
        })
        .unwrap();
    assert_eq!(attempts, [0, 1, 2]);
    assert_eq!(length, Hns::from_secs(2));
    assert_eq!(files(), 1, "only the last file is left");
    assert!(path.is_file());
    std::fs::remove_file(path).unwrap();

    // Lapped every time: a clear error, and no partial file.
    let mut attempts = 0;
    let result = write_streamed(create, std::slice::from_ref(&video), &cfg, |_, write| {
        attempts += 1;
        write(packets[0].view())?;
        Err(lapped())
    });
    assert!(matches!(result, Err(ClipError::Failed(m)) if m.contains("overwritten")));
    assert_eq!(attempts, RING_RETRIES + 1);
    assert_eq!(files(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn screenshot_without_capture_is_an_error() {
    let (engine, _) = spawn(Ports::default());
    engine.send(Command::Screenshot).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Error(m) if m.starts_with("Screenshot")));
}

/// An input source whose emitter the test can fire.
#[derive(Clone, Default)]
struct FakeInput(Arc<Mutex<Option<Emit<OsEvent>>>>);

impl InputSource for FakeInput {
    fn start(&mut self, events: Emit<OsEvent>) -> Result<(), SourceError> {
        *self.0.lock().unwrap() = Some(events);
        Ok(())
    }
    fn stop(&mut self) {}
}

impl FakeInput {
    fn key(&self, key: zc_core::hotkey::Key, down: bool) {
        let emit = self.0.lock().unwrap().clone().expect("input started");
        emit(OsEvent::Key { key, down });
    }
}

/// A mic that records every gate change.
#[derive(Clone, Default)]
struct FakeMic(Arc<Mutex<Vec<bool>>>);

impl AudioSource for FakeMic {
    fn track(&self) -> zc_core::TrackId {
        zc_core::TrackId::Mic
    }
    fn start(
        &mut self,
        _: &zc_core::ports::AudioStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<(), SourceError> {
        Ok(())
    }
    fn stop(&mut self) {}
    fn set_gate(&mut self, open: bool) {
        self.0.lock().unwrap().push(open);
    }
}

#[test]
fn alt_f10_saves_a_clip() {
    use zc_core::hotkey::Key;
    let input = FakeInput::default();
    let (engine, _) = spawn(Ports { input: Some(Box::new(input.clone())), ..Ports::default() });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    input.key(Key::ALT, true);
    input.key(Key::f(10), true);
    // No capture runs here, so the save is refused. That still shows the hotkey reached it.
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Warning(m) if m.starts_with("Nothing to save yet")),
    );
}

#[test]
fn a_modifier_left_held_across_a_focus_change_does_not_arm_hotkeys() {
    use zc_core::hotkey::Key;
    let input = FakeInput::default();
    let (engine, _) = spawn(Ports { input: Some(Box::new(input.clone())), ..Ports::default() });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    input.key(Key::ALT, true); // its key-up never arrives
    let emit = input.0.lock().unwrap().clone().expect("input started");
    emit(OsEvent::Foreground {
        pid: 9,
        hwnd: 1,
        exe: r"C:\Apps\Notepad.exe".into(),
        fullscreen: false,
    });
    input.key(Key::f(10), true); // the game's own key, Alt is not really down
    engine.send(Command::Screenshot).unwrap(); // barrier
    loop {
        match engine.wait_event(TIMEOUT).expect("timed out") {
            EngineEvent::Warning(m) if m.starts_with("Nothing to save") => {
                panic!("stale Alt turned F10 into Save clip")
            }
            EngineEvent::Error(m) if m.starts_with("Screenshot") => break,
            _ => {}
        }
    }
}

#[test]
fn push_to_talk_opens_and_closes_the_mic_gate() {
    use zc_core::hotkey::{Chord, Key};
    let mut settings = Settings::default();
    settings.audio.mic = MicMode::PushToTalk;
    settings.hotkeys.push_to_talk = Some(Chord::new([Key::MOUSE5]).unwrap());
    let (input, mic) = (FakeInput::default(), FakeMic::default());
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        mic: Some(Box::new(mic.clone())),
        ..Ports::default()
    };
    let engine = Engine::spawn(
        EngineConfig { settings, default_output_dir: std::env::temp_dir().join("zeroclip-test") },
        ports,
        Arc::new(|()| {}),
    )
    .expect("spawn");
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    input.key(Key::MOUSE5, true);
    input.key(Key::MOUSE5, false);
    // A barrier: once this is answered, the key events before it were handled.
    engine.send(Command::SaveClip).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m.starts_with("Nothing to save")));
    assert!(mic.0.lock().unwrap().ends_with(&[true, false]));
}

#[test]
fn mic_indicator_follows_the_push_to_talk_key() {
    use zc_core::hotkey::{Chord, Key};
    let mut settings = screen_settings();
    settings.audio.mic = MicMode::PushToTalk;
    settings.hotkeys.push_to_talk = Some(Chord::new([Key::MOUSE5]).unwrap());
    let input = FakeInput::default();
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        mic: Some(Box::new(FakeMic::default())),
        ..Ports::default()
    };
    let engine = Engine::spawn(
        EngineConfig { settings, default_output_dir: std::env::temp_dir().join("zeroclip-test") },
        ports,
        Arc::new(|()| {}),
    )
    .expect("spawn");
    // The mic runs with the key up, so it is muted.
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.mic == MicState::Muted));
    input.key(Key::MOUSE5, true);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.mic == MicState::Live));
    // A repeated press changes nothing, so it publishes no status. The barrier shows that.
    engine.send(Command::PushToTalk(true)).unwrap();
    engine.send(Command::SaveClip).unwrap();
    let mut statuses = 0;
    loop {
        match engine.wait_event(TIMEOUT).expect("timed out waiting for the barrier") {
            EngineEvent::Status(_) => statuses += 1,
            EngineEvent::Warning(m) if m.starts_with("Nothing to save") => break,
            _ => {}
        }
    }
    assert_eq!(statuses, 0, "a repeated press publishes nothing");
    input.key(Key::MOUSE5, false);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.mic == MicState::Muted));
    engine.shutdown();
}

#[test]
fn mic_indicator_stays_live_while_the_mic_is_always_on() {
    let mut settings = screen_settings();
    settings.audio.mic = MicMode::AlwaysOn;
    let ports = Ports { mic: Some(Box::new(FakeMic::default())), ..Ports::default() };
    let engine = Engine::spawn(
        EngineConfig {
            settings: settings.clone(),
            default_output_dir: std::env::temp_dir().join("zeroclip-test"),
        },
        ports,
        Arc::new(|()| {}),
    )
    .expect("spawn");
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.mic == MicState::Live));
    // Applying settings publishes a status again, and the mic is still live.
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let EngineEvent::Status(status) = event else { unreachable!() };
    assert_eq!(status.mic, MicState::Live);
    engine.shutdown();
}

#[test]
fn mic_indicator_is_off_while_the_mic_is_off() {
    // The mode is Off, so the mic stays off even with a source attached.
    let ports = Ports { mic: Some(Box::new(FakeMic::default())), ..Ports::default() };
    let (engine, _) = spawn(ports);
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let EngineEvent::Status(status) = event else { unreachable!() };
    assert_eq!(status.mic, MicState::Off);
    engine.shutdown();
}

#[test]
fn keystrokes_never_reach_the_log() {
    let msg = Msg::Os(OsEvent::Key { key: zc_core::hotkey::Key(0x41), down: true });
    assert_eq!(format!("{msg:?}"), "Os(Key)");
}

/// An audio source that records what the engine asked of it.
#[derive(Clone, Default)]
struct FakeAudio(Arc<Mutex<(usize, Vec<Option<u32>>)>>);

impl AudioSource for FakeAudio {
    fn track(&self) -> zc_core::TrackId {
        zc_core::TrackId::GameAudio
    }
    fn start(
        &mut self,
        _: &AudioStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<(), SourceError> {
        self.0.lock().unwrap().0 += 1;
        Ok(())
    }
    fn stop(&mut self) {}
    fn set_target_process(&mut self, pid: Option<u32>) {
        self.0.lock().unwrap().1.push(pid);
    }
}

#[test]
fn game_audio_follows_the_tracked_game_only() {
    let (input, game) = (FakeInput::default(), FakeAudio::default());
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        game_audio: Some(Box::new(game.clone())),
        ..Ports::default()
    };
    // Screen mode, so the audio starts with the engine. Game mode would wait for a profiled game.
    let (engine, _) = spawn_in(screen_settings(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let emit = input.0.lock().unwrap().clone().expect("input started");
    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    // Clicking the taskbar and alt-tabbing to an app without a profile must not take the audio.
    emit(OsEvent::Foreground {
        pid: 7,
        hwnd: 200,
        exe: r"C:\Windows\Explorer.EXE".into(),
        fullscreen: false,
    });
    emit(OsEvent::Foreground { pid: 9, hwnd: 300, exe: DISCORD.into(), fullscreen: false });
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.foreground_exe.as_deref() == Some("Discord.exe")),
    );
    let state = game.0.lock().unwrap();
    assert_eq!(state.0, 1, "started once");
    assert_eq!(state.1, [Some(42)], "set once, for the game");
}

#[test]
fn synthetic_input_reaches_the_engine() {
    let input = SyntheticInput::default();
    let ports = Ports { input: Some(Box::new(input.clone())), ..Ports::default() };
    let (engine, _) = spawn(ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let injected = input.inject(OsEvent::Foreground {
        pid: 1,
        hwnd: 1,
        exe: r"C:\x\cs2.exe".into(),
        fullscreen: false,
    });
    assert!(injected, "the engine started the input source");
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.game.is_some()));
}

/// Starts an engine in Screen mode with a synthetic input, and returns the input too.
fn spawn_with_input(settings: Settings) -> (EngineHandle, SyntheticInput) {
    let input = SyntheticInput::default();
    let ports = Ports { input: Some(Box::new(input.clone())), ..Ports::default() };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    (engine, input)
}

#[test]
fn foreground_game_applies_its_profile() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    let EngineEvent::ProfileApplied { exe, window, clamped } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }))
    else {
        unreachable!()
    };
    assert_eq!((exe.as_str(), window, clamped), ("cs2.exe", Hns::from_secs(120), false));
    assert_eq!(input.watched(), [42], "the game's process is watched");
    engine.shutdown();
}

#[test]
fn unknown_apps_keep_the_current_profile() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));
    input.inject(OsEvent::Foreground {
        pid: 9,
        hwnd: 300,
        exe: r"C:\Windows\notepad.exe".into(),
        fullscreen: false,
    });
    // Collect what the engine says up to the status for the new focus.
    let mut events = Vec::new();
    loop {
        let event = engine.wait_event(TIMEOUT).expect("timed out waiting for an event");
        let done = matches!(&event, EngineEvent::Status(s) if s.foreground_exe.as_deref() == Some("notepad.exe"));
        events.push(event);
        if done {
            break;
        }
    }
    assert!(
        !events.iter().any(|e| matches!(e, EngineEvent::ProfileApplied { .. })),
        "an unknown app must not change the profile"
    );
    let EngineEvent::Status(status) = events.pop().expect("the status") else { unreachable!() };
    assert_eq!(status.buffer_window, Hns::from_secs(120), "the game's window stays");
    assert_eq!(status.game.as_deref(), Some("cs2.exe"), "active tracked game stays");
    assert_eq!(status.recent_games, ["cs2.exe"], "unknown apps never enter recent_games");
    engine.shutdown();
}

#[test]
fn profile_window_is_clamped_to_the_ram_ceiling() {
    let mut settings = screen_settings();
    settings.dvr.ram_ceiling_mib = 64;
    let expected = clamp_for(&settings, &settings.profiles.games[1], 64).window;
    let (engine, input) = spawn_with_input(settings);
    input.inject(OsEvent::Foreground {
        pid: 42,
        hwnd: 100,
        exe: r"C:\Games\RainbowSix.exe".into(),
        fullscreen: false,
    });
    let EngineEvent::ProfileApplied { window, clamped, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }))
    else {
        unreachable!()
    };
    assert!(clamped, "5 min at this bitrate doesn't fit in 64 MiB");
    assert_eq!(window, expected);
    engine.shutdown();
}

#[test]
fn game_exit_reverts_to_the_default_window() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));
    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 0 });
    let EngineEvent::Status(status) =
        wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.game.is_none()))
    else {
        unreachable!()
    };
    assert_eq!(status.buffer_window, Hns::from_secs(60), "back to the default profile");
    engine.shutdown();
}

#[test]
fn exit_of_an_untracked_process_is_ignored() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.game.is_some()));
    input.inject(OsEvent::ProcessExited { pid: 7, exit_code: 1 });
    // Give cs2 a window no status published so far has, so only a status made after the exit
    // was handled (one inbox, in order) can show it. It needs cs2 to still be tracked.
    let mut settings = screen_settings();
    for game in &mut settings.profiles.games {
        if game.exe.eq_ignore_ascii_case("cs2.exe") {
            game.buffer_secs = 150;
        }
    }
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    let EngineEvent::Status(status) = wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffer_window == Hns::from_secs(150)),
    ) else {
        unreachable!()
    };
    assert_eq!(status.game.as_deref(), Some("cs2.exe"), "cs2 is still tracked");
    engine.shutdown();
}

#[test]
fn session_profile_records_for_the_life_of_the_game() {
    let dir = std::env::temp_dir().join(format!("zeroclip-session-{}", std::process::id()));
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    settings
        .profiles
        .games
        .iter_mut()
        .filter(|g| g.exe == "cs2.exe")
        .for_each(|g| g.session_recording = true);
    let input = SyntheticInput::default();
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        input: Some(Box::new(input.clone())),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));

    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    let EngineEvent::RecordingStarted { path } =
        wait_for(&engine, |e| matches!(e, EngineEvent::RecordingStarted { .. }))
    else {
        unreachable!()
    };
    assert!(path.to_string_lossy().contains("session"), "{}", path.display());

    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 0 });
    wait_for(&engine, |e| matches!(e, EngineEvent::RecordingStopped { .. }));
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

/// Waits until the status names `exe` (by file name) as the focused app, with capture
/// `capturing`. That status is published after the focus change is handled.
fn wait_for_focus(engine: &EngineHandle, exe: &str, capturing: bool) {
    wait_for(engine, |e| {
        matches!(e, EngineEvent::Status(s)
            if s.game.as_deref() == Some(exe_name(exe)) && s.capturing == capturing)
    });
}

#[test]
fn game_mode_captures_a_profiled_game_window_only() {
    let (targets, input) = (Arc::new(Mutex::new(Vec::new())), FakeInput::default());
    let video = FakeVideo { fail: false, targets: Arc::clone(&targets) };
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(video)),
        ..Ports::default()
    };
    // No session recording: the fake video pushes nothing, so it would leave an empty file.
    let mut settings = Settings::default();
    settings.profiles.games.iter_mut().for_each(|game| game.session_recording = false);
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert!(targets.lock().unwrap().is_empty(), "nothing is captured before a game");

    let emit = input.0.lock().unwrap().clone().expect("input started");
    emit(OsEvent::Foreground { pid: 7, hwnd: 900, exe: DISCORD.into(), fullscreen: false });
    wait_for(&engine, |e| {
        matches!(
            e,
            EngineEvent::Status(s)
                if s.foreground_exe.as_deref() == Some("Discord.exe")
                    && s.game.is_none()
                    && !s.capturing
        )
    });
    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for_focus(&engine, CS2, true);
    assert_eq!(*targets.lock().unwrap(), [CaptureTarget::Window(100)]);

    emit(OsEvent::Foreground { pid: 7, hwnd: 900, exe: DISCORD.into(), fullscreen: false });
    // Focus-loss pause waits for the 2-second grace debounce before stopping capture.
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if !s.capturing));
    // Alt+F10 still saves while capture is paused: the buffer is kept, so the save is only
    // "nothing buffered yet", not "capture hasn't started".
    engine.send(Command::SaveClip).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m == "Nothing to save yet."));

    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for_focus(&engine, CS2, true);
    assert_eq!(targets.lock().unwrap().len(), 2, "the same game resumes on its window");
    engine.shutdown();
}

/// A video source whose window is smaller every time capture starts again.
struct ResizingVideo {
    starts: u32,
}

impl VideoSource for ResizingVideo {
    fn start(
        &mut self,
        _: &VideoStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError> {
        self.starts += 1;
        Ok(Codec::Hevc)
    }
    fn format(&self) -> Option<TrackInfo> {
        let width = 1920 - 2 * self.starts;
        Some(TrackInfo {
            track: TrackId::Video,
            label: "Video".into(),
            kind: TrackKind::Video { codec: Codec::Hevc, width, height: 1080, fps: 60 },
            codec_private: Vec::new(),
        })
    }
    fn stop(&mut self) {}
    fn request_keyframe(&mut self) {}
    fn screenshot(&mut self, _: &Path) -> Result<(), SourceError> {
        Err(SourceError::Unsupported("none".into()))
    }
}

#[test]
fn a_recording_stops_when_capture_resumes_in_another_size() {
    let dir = std::env::temp_dir().join(format!("zeroclip-resize-{}", std::process::id()));
    let mut settings = Settings::default();
    settings.dvr.storage = DvrStorage::Ram;
    settings.profiles.games.iter_mut().for_each(|game| game.session_recording = false);
    settings.recording.output_dir = Some(dir.clone());
    let input = FakeInput::default();
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(ResizingVideo { starts: 0 })),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let emit = input.0.lock().unwrap().clone().expect("input started");
    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for_focus(&engine, CS2, true);
    engine.send(Command::ToggleRecording).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::RecordingStarted { .. }));
    emit(OsEvent::Foreground { pid: 7, hwnd: 900, exe: DISCORD.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if !s.capturing));
    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Warning(m) if m.ends_with("the recording was stopped.")),
    );
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

/// Focus `exe` as `pid` on the synthetic input, and wait until the engine has handled it.
fn focus_app(
    engine: &EngineHandle,
    input: &SyntheticInput,
    pid: u32,
    hwnd: isize,
    exe: &str,
    fullscreen: bool,
) {
    input.inject(OsEvent::Foreground { pid, hwnd, exe: exe.into(), fullscreen });
    let name = exe_name(exe).to_owned();
    wait_for(
        engine,
        move |e| matches!(e, EngineEvent::Status(s) if s.foreground_exe.as_deref() == Some(name.as_str())),
    );
}

/// Collects events for `period` and reports whether any of them is a focus prompt.
fn a_focus_prompt_within(engine: &EngineHandle, period: Duration) -> bool {
    let deadline = Instant::now() + period;
    while let Some(event) = engine.wait_event(deadline.saturating_duration_since(Instant::now())) {
        if matches!(event, EngineEvent::FocusPrompt { .. }) {
            return true;
        }
    }
    false
}

const R6: &str = r"D:\Games\RainbowSix.exe";
const WINDOWED: &str = r"E:\Games\Windowed.exe";

#[test]
fn a_second_game_waits_for_the_user_before_it_takes_over() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));

    input.inject(OsEvent::Foreground { pid: 77, hwnd: 300, exe: R6.into(), fullscreen: false });
    let EngineEvent::FocusPrompt { current, candidate } =
        wait_for(&engine, |e| matches!(e, EngineEvent::FocusPrompt { .. }))
    else {
        unreachable!()
    };
    assert_eq!((current.as_str(), candidate.as_str()), ("cs2.exe", "RainbowSix.exe"));
    assert!(!input.watched().contains(&77), "the candidate is not tracked before the answer");

    engine.send(Command::FocusChoice(FocusChoice::Switch)).unwrap();
    let EngineEvent::ProfileApplied { exe, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }))
    else {
        unreachable!()
    };
    assert_eq!(exe, "RainbowSix.exe", "Switch applies the candidate's profile");
    assert!(input.watched().contains(&77), "and watches its process");
    engine.shutdown();
}

#[test]
fn the_shell_keeps_the_prompt_and_switch_still_tracks_the_candidate() {
    const EXPLORER: &str = r"C:\Windows\explorer.exe";
    let (engine, input) = spawn_with_input(screen_settings());
    focus_app(&engine, &input, 42, 100, CS2, false);
    input.inject(OsEvent::Foreground { pid: 77, hwnd: 300, exe: R6.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::FocusPrompt { .. }));

    // The taskbar takes focus while the banner is up: the prompt must survive it.
    input.inject(OsEvent::Foreground { pid: 5, hwnd: 50, exe: EXPLORER.into(), fullscreen: false });
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.foreground_exe.as_deref() == Some("explorer.exe") && s.game.as_deref() == Some("cs2.exe")),
    );

    engine.send(Command::FocusChoice(FocusChoice::Switch)).unwrap();
    let EngineEvent::ProfileApplied { exe, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }))
    else {
        unreachable!()
    };
    assert_eq!(exe, "RainbowSix.exe", "Switch still applies the candidate's profile");
    assert!(input.watched().contains(&77), "and watches its process");
    engine.shutdown();
}

#[test]
fn a_quick_alt_tab_and_an_ordinary_app_never_prompt() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));

    // Flick through a second game, then leave it before the debounce ends.
    input.inject(OsEvent::Foreground { pid: 77, hwnd: 300, exe: R6.into(), fullscreen: false });
    input.inject(OsEvent::Foreground { pid: 9, hwnd: 900, exe: DISCORD.into(), fullscreen: false });
    // A windowed app without a profile is never a candidate.
    assert!(!a_focus_prompt_within(&engine, Duration::from_millis(3_500)));
    engine.shutdown();
}

#[test]
fn a_fullscreen_app_without_a_profile_is_a_candidate() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));

    input.inject(OsEvent::Foreground {
        pid: 55,
        hwnd: 500,
        exe: WINDOWED.into(),
        fullscreen: true,
    });
    let EngineEvent::FocusPrompt { candidate, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::FocusPrompt { .. }))
    else {
        unreachable!()
    };
    assert_eq!(candidate, "Windowed.exe");
    engine.shutdown();
}

#[test]
fn a_pair_prompts_once_per_session() {
    let (engine, input) = spawn_with_input(screen_settings());
    focus_app(&engine, &input, 42, 100, CS2, false);
    input.inject(OsEvent::Foreground { pid: 77, hwnd: 300, exe: R6.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::FocusPrompt { .. }));
    engine.send(Command::FocusChoice(FocusChoice::Keep)).unwrap();

    // Back to the tracked game, then to the candidate again: the pair has been asked.
    focus_app(&engine, &input, 42, 100, CS2, false);
    input.inject(OsEvent::Foreground { pid: 77, hwnd: 300, exe: R6.into(), fullscreen: false });
    assert!(!a_focus_prompt_within(&engine, Duration::from_millis(3_500)));
    engine.shutdown();
}
#[test]
fn screen_mode_records_the_primary_monitor_from_the_start() {
    let targets = Arc::new(Mutex::new(Vec::new()));
    let video = FakeVideo { fail: false, targets: Arc::clone(&targets) };
    let ports = Ports { video: Some(Box::new(video)), ..Ports::default() };
    let (engine, _) = spawn_in(screen_settings(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));
    assert_eq!(*targets.lock().unwrap(), [CaptureTarget::PrimaryMonitor]);
    engine.shutdown();
}

/// An audio source that pushes a 20 ms synthetic packet of its track about every 20 ms, from
/// its own thread, until stopped. Real time, so the packets line up with the synthetic video.
struct FeedAudio {
    track: zc_core::TrackId,
    halt: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FeedAudio {
    fn new(track: zc_core::TrackId) -> Self {
        Self { track, halt: Arc::new(AtomicBool::new(false)), thread: None }
    }
}

impl AudioSource for FeedAudio {
    fn track(&self) -> zc_core::TrackId {
        self.track
    }
    fn start(
        &mut self,
        _: &AudioStart,
        sink: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<(), SourceError> {
        let halt = Arc::new(AtomicBool::new(false));
        self.halt = Arc::clone(&halt);
        let track = self.track;
        self.thread = Some(thread::spawn(move || {
            let mut stream = zc_core::testing::SyntheticStream::new();
            while !halt.load(Ordering::Relaxed) {
                sink.push(stream.next_audio(track).view());
                thread::sleep(Duration::from_millis(20));
            }
        }));
        Ok(())
    }
    fn stop(&mut self) {
        self.halt.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Game mode with a synthetic encoder: cs2 takes focus and fills the buffer, then quits
/// normally. Returns once the engine asks whether to save. Capture stops at the exit, so the
/// buffer holds still until the answer.
fn quit_cs2_with_footage(dir: &Path) -> (EngineHandle, SyntheticInput) {
    let mut settings = Settings::default();
    settings.profiles.games.iter_mut().for_each(|game| game.session_recording = false);
    settings.recording.output_dir = Some(dir.to_path_buf());
    let input = SyntheticInput::default();
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        input: Some(Box::new(input.clone())),
        ..Ports::default()
    };
    let config = EngineConfig { settings, default_output_dir: dir.to_path_buf() };
    let engine = Engine::spawn(config, ports, Arc::new(|()| {})).expect("spawn");
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered >= zc_core::Hns::from_secs(1)),
    );
    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 0 });
    let EngineEvent::GameClosed { game, duration } =
        wait_for(&engine, |e| matches!(e, EngineEvent::GameClosed { .. }))
    else {
        unreachable!()
    };
    assert_eq!(game, "cs2.exe");
    assert!(duration >= zc_core::Hns::from_secs(1));
    (engine, input)
}

/// Waits for the status that shows the old game let go and an empty buffer.
fn wait_for_fresh_buffer(engine: &EngineHandle) {
    wait_for(
        engine,
        |e| matches!(e, EngineEvent::Status(s) if s.game.is_none() && s.buffered == Hns::ZERO),
    );
}

#[test]
fn closing_a_game_and_discarding_starts_a_fresh_buffer() {
    let dir = std::env::temp_dir().join(format!("zeroclip-exit-d-{}", std::process::id()));
    let (engine, _input) = quit_cs2_with_footage(&dir);
    engine.send(Command::GameClosedChoice(ExitChoice::Discard)).unwrap();
    wait_for_fresh_buffer(&engine);
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn closing_a_game_and_saving_writes_a_clip_then_starts_a_fresh_buffer() {
    let dir = std::env::temp_dir().join(format!("zeroclip-exit-s-{}", std::process::id()));
    let (engine, _input) = quit_cs2_with_footage(&dir);
    engine.send(Command::GameClosedChoice(ExitChoice::Save)).unwrap();
    let EngineEvent::ClipSaved { path, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }))
    else {
        unreachable!()
    };
    assert!(path.exists());
    wait_for_fresh_buffer(&engine);
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_save_hotkey_while_asked_answers_save() {
    let dir = std::env::temp_dir().join(format!("zeroclip-exit-h-{}", std::process::id()));
    let (engine, _input) = quit_cs2_with_footage(&dir);
    engine.send(Command::SaveClip).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }));
    wait_for_fresh_buffer(&engine);
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_game_closing_with_nothing_buffered_is_not_asked_about() {
    let (engine, input) = spawn_with_input(screen_settings());
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));
    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 0 });
    // No video source here, so the buffer is empty: the game is let go without a question.
    let seen = wait_for(&engine, |e| {
        matches!(e, EngineEvent::GameClosed { .. })
            || matches!(e, EngineEvent::Status(s) if s.game.is_none())
    });
    assert!(matches!(seen, EngineEvent::Status(_)), "{seen:?}");
    engine.shutdown();
}

#[test]
fn master_leads_the_audio_tracks_of_a_saved_clip() {
    let dir = std::env::temp_dir().join(format!("zeroclip-master-{}", std::process::id()));
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    let config = EngineConfig { settings, default_output_dir: dir.clone() };
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        game_audio: Some(Box::new(FeedAudio::new(zc_core::TrackId::GameAudio))),
        master_audio: Some(Box::new(FeedAudio::new(zc_core::TrackId::Master))),
        ..Ports::default()
    };
    let engine = Engine::spawn(config, ports, Arc::new(|()| {})).expect("spawn");
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered >= zc_core::Hns::from_secs(1)),
    );
    engine.send(Command::SaveClip).unwrap();
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }));
    let EngineEvent::ClipSaved { path, .. } = event else { unreachable!() };
    engine.shutdown();

    // A track's name is in its handler box, in declaration order, so the first mention of
    // each name says where that track is declared.
    let file = std::fs::read(&path).expect("the clip is readable");
    let first = |name: &[u8]| {
        file.windows(name.len())
            .position(|w| w == name)
            .unwrap_or_else(|| panic!("{} is not in the clip", String::from_utf8_lossy(name)))
    };
    assert!(first(b"Video") < first(b"Master"), "video is track 0");
    assert!(first(b"Master") < first(b"Game"), "Master is the first audio track");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_app_track_is_started_and_named_by_its_label_in_a_saved_clip() {
    let dir = std::env::temp_dir().join(format!("zeroclip-app-{}", std::process::id()));
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    let config = EngineConfig { settings, default_output_dir: dir.clone() };
    let app = FeedAudio::new(zc_core::TrackId::audio(3).expect("slot 3 is an audio track"));
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        game_audio: Some(Box::new(FeedAudio::new(zc_core::TrackId::GameAudio))),
        app_audio: vec![("Discord".to_owned(), Box::new(app) as Box<dyn AudioSource>)],
        ..Ports::default()
    };
    let engine = Engine::spawn(config, ports, Arc::new(|()| {})).expect("spawn");
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered >= zc_core::Hns::from_secs(1)),
    );
    engine.send(Command::SaveClip).unwrap();
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }));
    let EngineEvent::ClipSaved { path, .. } = event else { unreachable!() };
    engine.shutdown();

    // The app track is declared after Game, and carries its settings label.
    let file = std::fs::read(&path).expect("the clip is readable");
    let first = |name: &[u8]| {
        file.windows(name.len())
            .position(|w| w == name)
            .unwrap_or_else(|| panic!("{} is not in the clip", String::from_utf8_lossy(name)))
    };
    assert!(first(b"Game") < first(b"Discord"), "the app track follows the game track");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn dvr_is_sized_for_the_clamped_window_and_off_when_disabled() {
    let mut settings = Settings::default();
    settings.profiles.default.buffer_secs = 600;
    settings.dvr.ram_ceiling_mib = 64;
    settings.dvr.storage = DvrStorage::Ram;
    let (config, clamp) = dvr_config(&settings, None);
    assert!(clamp.clamped);
    assert_eq!(config, DvrConfig::for_window(clamp.window, 20_000_000, 192_000));

    settings.dvr.enabled = false;
    let (config, _) = dvr_config(&settings, None);
    assert_eq!(config, DvrConfig { video_bytes: 0, audio_bytes: 0 });
}

#[test]
fn disk_mode_keeps_only_staging_in_ram_and_ignores_the_ram_ceiling() {
    let mut settings = Settings::default();
    settings.profiles.default.buffer_secs = 600;
    settings.dvr.ram_ceiling_mib = 64;
    settings.dvr.storage = DvrStorage::Disk;
    let (config, clamp) = dvr_config(&settings, Some(4_096));
    assert!(!clamp.clamped);
    assert_eq!(clamp.window, Hns::from_secs(600));
    assert_eq!(config, staging_config(&settings));
    assert!(config.video_bytes < 64 << 20, "{config:?}");
}

#[test]
fn the_ring_file_is_sized_once_for_the_largest_profile() {
    let dir = std::env::temp_dir().join(format!("zeroclip-ring-size-{}", std::process::id()));
    let mut settings = Settings::default();
    settings.dvr.storage = DvrStorage::Disk;
    settings.dvr.ring_dir = Some(dir.clone());
    settings.profiles.default.buffer_secs = 30;
    settings.profiles.games[0].buffer_secs = 900;
    let tracks = configured_audio_tracks(&settings);
    let biggest = dvr_for(&settings, Hns::from_secs(900)).ring_file_bytes_for(tracks);
    let default = dvr_for(&settings, Hns::from_secs(30)).ring_file_bytes_for(tracks);
    assert!(biggest > default);

    let (engine, _) = spawn_in(settings, Ports::default());
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let ring = dir.join(disk_dvr::RING_FILE_NAME);
    assert_eq!(std::fs::metadata(&ring).unwrap().len(), biggest);
    engine.shutdown();
    assert!(ring.is_file(), "the ring file stays after a clean shutdown");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unusable_ring_folder_falls_back_to_ram_with_a_warning() {
    // A file where the folder should be: the ring file can't be created under it.
    let blocker =
        std::env::temp_dir().join(format!("zeroclip-ring-blocker-{}", std::process::id()));
    std::fs::write(&blocker, b"x").unwrap();
    let mut settings = Settings::default();
    settings.dvr.storage = DvrStorage::Disk;
    settings.dvr.ring_dir = Some(blocker.clone());
    let (engine, _) = spawn_in(settings, Ports::default());
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m.contains("ring file")));
    engine.shutdown();
    let _ = std::fs::remove_file(blocker);
}

#[test]
fn the_system_ram_share_caps_the_window_when_it_is_smaller() {
    // 4 GiB of RAM: the 5% share (204 MiB) is under the 1024 MiB setting, so a 10 min window
    // at 20 Mbps (1500 MB) is cut to what 204 MiB holds.
    let mut settings = Settings::default();
    settings.profiles.default.buffer_secs = 600;
    settings.dvr.storage = DvrStorage::Ram;
    let (_, clamp) = dvr_config(&settings, Some(4_096));
    assert!(clamp.clamped);
    assert_eq!(clamp.window, clamp_for(&settings, &settings.profiles.default, 204).window);
    let cfg = dvr_for(&settings, clamp.window);
    let total = (cfg.video_bytes as u64)
        + (configured_audio_tracks(&settings) as u64) * (cfg.audio_bytes as u64);
    assert!(total <= (204u64 << 20), "allocated {total} exceeded 204 MiB ceiling");
}

#[test]
fn a_ram_ceiling_that_cuts_the_window_is_announced() {
    let mut settings = Settings::default();
    settings.profiles.default.buffer_secs = 600;
    settings.dvr.ram_ceiling_mib = 64;
    settings.dvr.storage = DvrStorage::Ram;
    let config =
        EngineConfig { settings, default_output_dir: std::env::temp_dir().join("zeroclip-test") };
    let engine = Engine::spawn(config, Ports::default(), Arc::new(|()| {})).expect("spawn");
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m.contains("MiB")));
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let EngineEvent::Status(status) = event else { unreachable!() };
    assert!(status.buffer_window < zc_core::Hns::from_secs(600));
}

#[test]
fn status_reports_the_buffered_footage_each_second() {
    // Frames arrive at 60 fps in real time, so a tick a second in sees about a second.
    let video = SyntheticVideoSource::new().realtime(true);
    let (engine, _) =
        spawn_in(screen_settings(), Ports { video: Some(Box::new(video)), ..Ports::default() });
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered >= zc_core::Hns::from_secs(1)),
    );
    engine.shutdown();
}

#[test]
fn status_keeps_refreshing_while_keys_flood_in() {
    // During gameplay the inbox is never quiet for a second: every key press is a
    // message. The status tick must still run.
    let input = FakeInput::default();
    let video = SyntheticVideoSource::new().realtime(true);
    let ports = Ports {
        video: Some(Box::new(video)),
        input: Some(Box::new(input.clone())),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(screen_settings(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let emit = input.0.lock().unwrap().clone().expect("input started");
    let stop = Arc::new(AtomicBool::new(false));
    let flood = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let key = Key::letter('W').expect("a letter");
            while !stop.load(Ordering::Relaxed) {
                emit(OsEvent::Key { key, down: true });
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered >= zc_core::Hns::from_secs(1)),
    );
    stop.store(true, Ordering::Relaxed);
    flood.join().expect("flood thread");
    engine.shutdown();
}

#[test]
fn toggling_a_recording_before_capture_says_so() {
    let (engine, _) = spawn(Ports::default());
    engine.send(Command::ToggleRecording).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m == "Nothing to record yet."));
    engine.shutdown();
}

#[test]
fn a_bookmark_without_a_recording_says_so() {
    let (engine, _) = spawn(Ports::default());
    engine.send(Command::Bookmark).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m.starts_with("Bookmarks need")));
    engine.shutdown();
}

#[test]
fn a_recording_that_cannot_create_its_file_is_an_error() {
    // The output folder is a plain file, so no recording file can be created in it.
    let blocker = std::env::temp_dir().join(format!("zeroclip-blocker-{}", std::process::id()));
    std::fs::write(&blocker, b"").unwrap();
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(blocker.clone());
    let config = EngineConfig { settings, default_output_dir: blocker.clone() };
    let video = SyntheticVideoSource::new().realtime(true);
    let ports = Ports { video: Some(Box::new(video)), ..Ports::default() };
    let engine = Engine::spawn(config, ports, Arc::new(|()| {})).expect("spawn");
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));

    engine.send(Command::ToggleRecording).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Error(m) if m.starts_with("Couldn't start")));
    engine.shutdown();
    let _ = std::fs::remove_file(blocker);
}

#[test]
fn changing_video_settings_ends_the_recording_and_empties_the_dvr() {
    let dir = std::env::temp_dir().join(format!("zeroclip-restart-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    let config = EngineConfig { settings: settings.clone(), default_output_dir: dir.clone() };
    let video = SyntheticVideoSource::new().realtime(true);
    let ports = Ports { video: Some(Box::new(video)), ..Ports::default() };
    let engine = Engine::spawn(config, ports, Arc::new(|()| {})).expect("spawn");
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered >= zc_core::Hns::from_secs(1)),
    );
    engine.send(Command::ToggleRecording).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::RecordingStarted { .. }));

    // A new frame rate means a new encoder: the old file and the old GOPs end here.
    settings.video.fps = 30;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Warning(m) if m.contains("recording was stopped")),
    );
    wait_for(&engine, |e| matches!(e, EngineEvent::RecordingStopped { .. }));
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.buffered < zc_core::Hns::from_secs(1)),
    );
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

/// A drive probe that answers the way a spinning disk does.
fn spinning_disk(_: &Path) -> Result<Option<bool>, SourceError> {
    Ok(Some(true))
}

#[test]
fn a_hard_disk_output_folder_is_announced_at_start_and_on_change() {
    let ports = Ports { seek_penalty: Some(spinning_disk), ..Ports::default() };
    let (engine, _) = spawn(ports);
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Warning(m) if m.starts_with("Clips go to a hard disk")),
    );
    // A new output folder is probed again, so the notice comes again.
    let other = std::env::temp_dir().join(format!("zeroclip-drive-{}", std::process::id()));
    let mut settings = Settings::default();
    settings.recording.output_dir = Some(other.clone());
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Warning(m) if m.starts_with("Clips go to a hard disk")),
    );
    engine.shutdown();
    let _ = std::fs::remove_dir(other);
}

/// A page lock that refuses, as Windows does when the working-set quota can't grow.
fn refuse_lock(_: &[u8]) -> Result<Box<dyn Send>, SourceError> {
    Err(SourceError::Other("no working-set quota".into()))
}

/// Set by [`record_pin`]. Only `the_dvr_is_pinned_before_any_source_starts` pins with it.
static PINNED: AtomicBool = AtomicBool::new(false);

fn record_pin(_: &[u8]) -> Result<Box<dyn Send>, SourceError> {
    PINNED.store(true, Ordering::SeqCst);
    Ok(Box::new(()))
}

/// A video source that notes whether the DVR was already pinned when it was started.
struct PinOrderVideo(Arc<AtomicBool>);

impl VideoSource for PinOrderVideo {
    fn start(
        &mut self,
        _: &VideoStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError> {
        self.0.store(PINNED.load(Ordering::SeqCst), Ordering::SeqCst);
        Ok(Codec::Hevc)
    }
    fn format(&self) -> Option<TrackInfo> {
        None
    }
    fn stop(&mut self) {}
    fn request_keyframe(&mut self) {}
    fn screenshot(&mut self, _: &Path) -> Result<(), SourceError> {
        Err(SourceError::Unsupported("no pixels".into()))
    }
}

#[test]
fn the_dvr_is_pinned_before_any_source_starts() {
    // Pinning holds the recorder lock while Windows commits the whole buffer, so a source
    // that was already pushing would stall (audio drops after 100 ms).
    let pinned_first = Arc::new(AtomicBool::new(false));
    let ports = Ports {
        video: Some(Box::new(PinOrderVideo(Arc::clone(&pinned_first)))),
        lock_memory: Some(record_pin),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(screen_settings(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));
    assert!(pinned_first.load(Ordering::SeqCst), "the pin ran after a source had started");
    engine.shutdown();
}

#[test]
fn a_refused_page_lock_is_one_warning_and_capture_goes_on() {
    let video = SyntheticVideoSource::new().realtime(true);
    let ports =
        Ports { video: Some(Box::new(video)), lock_memory: Some(refuse_lock), ..Ports::default() };
    let (engine, _) = spawn_in(screen_settings(), ports);
    let mut warnings = 0;
    loop {
        match engine.wait_event(TIMEOUT).expect("status") {
            EngineEvent::Status(status) if status.capturing => break,
            EngineEvent::Warning(m) if m.starts_with("Couldn't page-lock") => warnings += 1,
            _ => {}
        }
    }
    assert_eq!(warnings, 1);
    engine.shutdown();
}

#[test]
fn a_failed_drive_probe_is_silent_and_leaves_writes_unpaced() {
    fn probe_fails(_: &Path) -> Result<Option<bool>, SourceError> {
        Err(SourceError::Other("no volume".into()))
    }
    let ports = Ports { seek_penalty: Some(probe_fails), ..Ports::default() };
    let (engine, _) = spawn(ports);
    // The drive notice is sent before the first status, so reading up to it sees every one.
    loop {
        match engine.wait_event(TIMEOUT).expect("status") {
            EngineEvent::Status(_) => break,
            EngineEvent::Warning(m) => assert!(!m.contains("hard disk"), "unexpected: {m}"),
            _ => {}
        }
    }
    engine.shutdown();
}

#[test]
fn suspended_hotkeys_do_not_dispatch_until_resumed() {
    let input = SyntheticInput::default();
    let ports = Ports { input: Some(Box::new(input.clone())), ..Ports::default() };
    let (engine, _) = spawn(ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    // Suspend global hotkeys, then press the default Save clip chord (Alt+F10).
    engine.send(Command::SetHotkeysSuspended(true)).unwrap();
    input.inject(OsEvent::Key { key: Key::ALT, down: true });
    input.inject(OsEvent::Key { key: Key::f(10), down: true });
    input.inject(OsEvent::Key { key: Key::f(10), down: false });
    input.inject(OsEvent::Key { key: Key::ALT, down: false });
    // Each raw transition is forwarded to the UI while suspended, in order.
    for (key, down) in
        [(Key::ALT, true), (Key::f(10), true), (Key::f(10), false), (Key::ALT, false)]
    {
        let seen = wait_for(&engine, |e| matches!(e, EngineEvent::CaptureKey { .. }));
        assert_eq!(seen, EngineEvent::CaptureKey { key, down });
    }

    // Resume, then press the default Toggle recording chord (Alt+F9). Because inbox messages
    // are FIFO, the Alt+F10 events were already processed while suspended and must not have
    // emitted "Nothing to save yet".
    engine.send(Command::SetHotkeysSuspended(false)).unwrap();
    input.inject(OsEvent::Key { key: Key::ALT, down: true });
    input.inject(OsEvent::Key { key: Key::f(9), down: true });
    input.inject(OsEvent::Key { key: Key::f(9), down: false });
    input.inject(OsEvent::Key { key: Key::ALT, down: false });

    loop {
        match engine.wait_event(TIMEOUT).expect("recording warning") {
            EngineEvent::Warning(m) if m == "Nothing to record yet." => break,
            EngineEvent::Warning(m) if m.starts_with("Nothing to save") => {
                panic!("suspended Save clip hotkey fired: {m}");
            }
            EngineEvent::CaptureKey { .. } => panic!("CaptureKey sent while not suspended"),
            _ => {}
        }
    }
    engine.shutdown();
}

#[test]
fn dropping_the_handle_stops_the_engine() {
    let (engine, _) = spawn(Ports::default());
    drop(engine); // must not hang
}

#[test]
fn audio_restart_needed_only_skips_live_mic_mode_toggle() {
    use zc_core::settings::AudioSettings;

    let base = AudioSettings { mic: MicMode::AlwaysOn, ..AudioSettings::default() };
    assert!(!audio_restart_needed(&base, &base));

    let ptt = AudioSettings { mic: MicMode::PushToTalk, ..base.clone() };
    assert!(!audio_restart_needed(&base, &ptt), "AlwaysOn <-> PushToTalk flips the gate live");

    let off = AudioSettings { mic: MicMode::Off, ..base.clone() };
    assert!(audio_restart_needed(&base, &off), "turning mic off restarts audio");

    let bitrate = AudioSettings { bitrate_kbps: 128, ..base.clone() };
    assert!(audio_restart_needed(&base, &bitrate));

    let game_off = AudioSettings { game_audio: false, ..base.clone() };
    assert!(audio_restart_needed(&base, &game_off));

    let comp = AudioSettings { mic_compressor: false, ..base.clone() };
    assert!(audio_restart_needed(&base, &comp));

    let dev = AudioSettings { mic_device: Some("dev-1".into()), ..base.clone() };
    assert!(audio_restart_needed(&base, &dev));

    let mut gain = base.clone();
    gain.mix_gain_db.mic = -6.0;
    assert!(audio_restart_needed(&base, &gain));

    let mut apps = base.clone();
    apps.app_tracks[0].enabled = false;
    assert!(audio_restart_needed(&base, &apps));
}

#[derive(Clone, Default)]
struct TrackedAudio {
    track: Option<TrackId>,
    starts: Arc<Mutex<Vec<u32>>>,
    stops: Arc<AtomicUsize>,
}

impl AudioSource for TrackedAudio {
    fn track(&self) -> TrackId {
        self.track.unwrap_or(TrackId::GameAudio)
    }
    fn start(
        &mut self,
        config: &AudioStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<(), SourceError> {
        self.starts.lock().unwrap().push(config.bitrate_bps);
        Ok(())
    }
    fn stop(&mut self) {
        self.stops.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn changed_audio_settings_restart_running_audio_with_new_config() {
    let mut settings = screen_settings();
    settings.audio.mic = MicMode::AlwaysOn;
    let game = TrackedAudio { track: Some(TrackId::GameAudio), ..TrackedAudio::default() };
    let mic = TrackedAudio { track: Some(TrackId::Mic), ..TrackedAudio::default() };
    let ports = Ports {
        game_audio: Some(Box::new(game.clone())),
        mic: Some(Box::new(mic.clone())),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings.clone(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.mic == MicState::Live));
    assert_eq!(*game.starts.lock().unwrap(), [192_000]);
    assert_eq!(*mic.starts.lock().unwrap(), [192_000]);

    // Toggling AlwaysOn -> PushToTalk only flips the gate without restarting audio.
    settings.audio.mic = MicMode::PushToTalk;
    engine.send(Command::ApplySettings(Box::new(settings.clone()))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.mic == MicState::Muted));
    assert_eq!(game.starts.lock().unwrap().len(), 1);
    assert_eq!(mic.starts.lock().unwrap().len(), 1);

    // Changing bitrate restarts running audio with the new bitrate.
    settings.audio.bitrate_kbps = 128;
    engine.send(Command::ApplySettings(Box::new(settings.clone()))).unwrap();
    // Barrier: wait for status after ApplySettings.
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert_eq!(*game.starts.lock().unwrap(), [192_000, 128_000]);
    assert_eq!(*mic.starts.lock().unwrap(), [192_000, 128_000]);

    // Disabling game_audio stops it and does not restart it.
    settings.audio.game_audio = false;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert_eq!(game.starts.lock().unwrap().len(), 2, "game audio stayed stopped");
    assert_eq!(mic.starts.lock().unwrap().len(), 3, "mic restarted");
    assert_eq!(game.stops.load(Ordering::Relaxed), 2);
    engine.shutdown();
}

#[test]
fn rebuild_audio_runs_when_running_and_idle_and_preserves_game_pid() {
    static REBUILDS: AtomicUsize = AtomicUsize::new(0);
    static REBUILT_PIDS: Mutex<Vec<Option<u32>>> = Mutex::new(Vec::new());

    #[derive(Clone)]
    struct RebuiltGame;
    impl AudioSource for RebuiltGame {
        fn track(&self) -> TrackId {
            TrackId::GameAudio
        }
        fn start(
            &mut self,
            _: &AudioStart,
            _: SharedSink,
            _: Emit<HealthEvent>,
        ) -> Result<(), SourceError> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn set_target_process(&mut self, pid: Option<u32>) {
            REBUILT_PIDS.lock().unwrap().push(pid);
        }
    }

    fn rebuild(_: &Settings) -> AudioPorts {
        REBUILDS.fetch_add(1, Ordering::Relaxed);
        AudioPorts { game_audio: Some(Box::new(RebuiltGame)), ..AudioPorts::default() }
    }

    // Idle Game mode (not capturing, audio not running): rebuild_audio still runs so the
    // next game focus starts with the new audio settings.
    let mut settings = Settings::default();
    settings.profiles.games.iter_mut().for_each(|g| g.session_recording = false);
    let input = FakeInput::default();
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(FakeVideo { fail: false, targets: Arc::default() })),
        game_audio: Some(Box::new(FakeAudio::default())),
        rebuild_audio: Some(rebuild),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings.clone(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    settings.audio.bitrate_kbps = 128;
    engine.send(Command::ApplySettings(Box::new(settings.clone()))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert_eq!(REBUILDS.load(Ordering::Relaxed), 1, "rebuilt while idle");

    // Now focus a profiled game so `tracked` is Some(42) and audio is running.
    let emit = input.0.lock().unwrap().clone().expect("input started");
    emit(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for_focus(&engine, CS2, true);

    // Changing audio settings while running rebuilds again and re-applies pid 42.
    settings.audio.bitrate_kbps = 256;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    assert_eq!(REBUILDS.load(Ordering::Relaxed), 2, "rebuilt while running");
    assert!(
        REBUILT_PIDS.lock().unwrap().contains(&Some(42)),
        "rebuilt game_audio got tracked game pid"
    );
    engine.shutdown();
}

#[test]
fn start_audio_calls_master_prepare_before_source_start() {
    static EVENTS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    struct OrderedSource(TrackId, &'static str);
    impl AudioSource for OrderedSource {
        fn track(&self) -> TrackId {
            self.0
        }
        fn prepare(&mut self) {
            EVENTS.lock().unwrap().push("master.prepare");
        }
        fn start(
            &mut self,
            _: &AudioStart,
            _: SharedSink,
            _: Emit<HealthEvent>,
        ) -> Result<(), SourceError> {
            EVENTS.lock().unwrap().push(self.1);
            Ok(())
        }
        fn stop(&mut self) {}
    }

    let ports = Ports {
        game_audio: Some(Box::new(OrderedSource(TrackId::GameAudio, "game.start"))),
        master_audio: Some(Box::new(OrderedSource(TrackId::Master, "master.start"))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(screen_settings(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));
    let events = EVENTS.lock().unwrap().clone();
    assert_eq!(events, vec!["master.prepare", "game.start", "master.start"]);
    engine.shutdown();
}

#[test]
fn watchdog_reinit_preserves_new_encoders_first_idr_gop() {
    struct ReinitIdrVideo {
        starts: usize,
    }
    impl VideoSource for ReinitIdrVideo {
        fn start(
            &mut self,
            _: &VideoStart,
            sink: SharedSink,
            health: Emit<HealthEvent>,
        ) -> Result<Codec, SourceError> {
            self.starts += 1;
            let mut stream = zc_core::testing::SyntheticStream::new();
            if self.starts == 1 {
                // First start: push 1s of video, then inject an encoder fault.
                for p in stream.take_secs(1) {
                    sink.push(p.view());
                }
                health(HealthEvent::EncoderFault { hresult: -1 });
            } else {
                // Rebuilt encoder: immediately emit its first IDR GOP (1s) and KeyframeEmitted.
                let offset = Hns::from_secs(5);
                for mut p in stream.take_secs(1) {
                    p.meta.pts += offset;
                    sink.push(p.view());
                }
                health(HealthEvent::KeyframeEmitted);
            }
            Ok(Codec::Hevc)
        }
        fn format(&self) -> Option<TrackInfo> {
            Some(TrackInfo {
                track: TrackId::Video,
                label: "Video".into(),
                kind: TrackKind::Video { codec: Codec::Hevc, width: 1920, height: 1080, fps: 60 },
                codec_private: Vec::new(),
            })
        }
        fn stop(&mut self) {}
        fn request_keyframe(&mut self) {}
        fn screenshot(&mut self, _: &Path) -> Result<(), SourceError> {
            Err(SourceError::Unsupported("none".into()))
        }
    }

    let dir = std::env::temp_dir().join(format!("zeroclip-reinit-idr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    let ports = Ports { video: Some(Box::new(ReinitIdrVideo { starts: 0 })), ..Ports::default() };
    let (engine, _) = spawn_in(settings, ports);

    // Wait until recovery finishes (back in Running after Resuming).
    let mut saw_resuming = false;
    loop {
        match engine.wait_event(TIMEOUT).expect("watchdog recovery event") {
            EngineEvent::Status(s) if s.watchdog == WatchdogState::Resuming => {
                saw_resuming = true;
            }
            EngineEvent::Status(s)
                if saw_resuming && s.watchdog == WatchdogState::Running && s.capturing =>
            {
                break;
            }
            _ => {}
        }
    }

    // The new encoder's first IDR GOP pushed during `reinit` must still be in the DVR buffer.
    engine.send(Command::SaveClip).unwrap();
    let event = wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }));
    let EngineEvent::ClipSaved { path, duration, .. } = event else { unreachable!() };
    assert!(path.is_file());
    assert!(duration > Hns::ZERO, "first IDR GOP was preserved: {duration:?}");
    engine.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Video source that counts starts and stops so grace-period tests can prove zero teardown.
struct CountingVideo {
    targets: Arc<Mutex<Vec<CaptureTarget>>>,
    stops: Arc<AtomicUsize>,
}

impl VideoSource for CountingVideo {
    fn start(
        &mut self,
        config: &VideoStart,
        _: SharedSink,
        _: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError> {
        self.targets.lock().unwrap().push(config.target);
        Ok(Codec::Hevc)
    }
    fn format(&self) -> Option<TrackInfo> {
        Some(TrackInfo {
            track: TrackId::Video,
            label: "Video".into(),
            kind: TrackKind::Video { codec: Codec::Hevc, width: 1920, height: 1080, fps: 60 },
            codec_private: Vec::new(),
        })
    }
    fn stop(&mut self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }
    fn request_keyframe(&mut self) {}
    fn screenshot(&mut self, path: &Path) -> Result<(), SourceError> {
        std::fs::write(path, b"png").map_err(|e| SourceError::Other(e.to_string()))
    }
}

#[test]
fn quick_alt_tab_and_transient_overlays_cause_zero_teardown() {
    let targets = Arc::new(Mutex::new(Vec::new()));
    let stops = Arc::new(AtomicUsize::new(0));
    let input = SyntheticInput::default();
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(CountingVideo {
            targets: Arc::clone(&targets),
            stops: Arc::clone(&stops),
        })),
        ..Ports::default()
    };
    let mut settings = Settings::default();
    settings.profiles.games.iter_mut().for_each(|g| g.session_recording = false);
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    focus_app(&engine, &input, 42, 100, CS2, false);
    assert_eq!(targets.lock().unwrap().len(), 1);

    // Transient overlays never trigger pause grace or pollute status.
    for overlay in [r"C:\Windows\SystemApps\SearchHost.exe", "GameBar.exe", "NVIDIA Overlay.exe"] {
        focus_app(&engine, &input, 90, 910, overlay, false);
    }
    // Quick alt-tab to Discord and back before PAUSE_GRACE (2s) elapses.
    focus_app(&engine, &input, 7, 900, DISCORD, false);
    std::thread::sleep(Duration::from_millis(200));
    focus_app(&engine, &input, 42, 100, CS2, false);

    // Wait past PAUSE_GRACE to prove the pending pause was cancelled.
    std::thread::sleep(Duration::from_millis(2100));
    assert_eq!(stops.load(Ordering::SeqCst), 0, "no teardown on quick alt-tab or overlays");
    assert_eq!(targets.lock().unwrap().len(), 1, "capture stayed on the same pipeline");

    // Actual process exit still stops capture immediately.
    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 0 });
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if !s.capturing && s.game.is_none()));
    assert_eq!(stops.load(Ordering::SeqCst), 1);
    engine.shutdown();
}

#[test]
fn switching_to_an_unprofiled_fullscreen_game_captures_its_window() {
    let targets = Arc::new(Mutex::new(Vec::new()));
    let input = SyntheticInput::default();
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(FakeVideo { fail: false, targets: Arc::clone(&targets) })),
        ..Ports::default()
    };
    let mut settings = Settings::default();
    settings.profiles.games.iter_mut().for_each(|g| g.session_recording = false);
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    focus_app(&engine, &input, 42, 100, CS2, false);
    input.inject(OsEvent::Foreground {
        pid: 55,
        hwnd: 500,
        exe: WINDOWED.into(),
        fullscreen: true,
    });
    wait_for(&engine, |e| matches!(e, EngineEvent::FocusPrompt { .. }));

    engine.send(Command::FocusChoice(FocusChoice::Switch)).unwrap();
    let EngineEvent::ProfileApplied { exe, window, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }))
    else {
        unreachable!()
    };
    assert_eq!(exe, "Windowed.exe");
    assert_eq!(window, Hns::from_secs(60), "falls back to profiles.default");
    wait_for(&engine, |e| {
        matches!(
            e,
            EngineEvent::Status(s)
                if s.capturing && s.game.as_deref() == Some("Windowed.exe")
        )
    });
    assert_eq!(*targets.lock().unwrap(), [CaptureTarget::Window(100), CaptureTarget::Window(500)]);
    engine.shutdown();
}

#[test]
fn game_mode_auto_tracks_store_and_fullscreen_games_after_debounce() {
    let targets = Arc::new(Mutex::new(Vec::new()));
    let input = SyntheticInput::default();
    let ports = Ports {
        input: Some(Box::new(input.clone())),
        video: Some(Box::new(FakeVideo { fail: false, targets: Arc::clone(&targets) })),
        ..Ports::default()
    };
    let mut settings = Settings::default();
    settings.profiles.games.clear();
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    // Non-game fullscreen tools and excluded utilities under store paths never auto-track.
    focus_app(&engine, &input, 10, 101, r"C:\Program Files\Google\Chrome\chrome.exe", true);
    focus_app(
        &engine,
        &input,
        11,
        102,
        r"E:\SteamLibrary\steamapps\common\Lossless Scaling\LosslessScaling.exe",
        false,
    );
    // Transient splash that loses focus before 1.5 s never auto-tracks.
    focus_app(&engine, &input, 12, 103, r"D:\MyGames\Splash.exe", true);
    focus_app(&engine, &input, 13, 104, DISCORD, false);
    std::thread::sleep(Duration::from_millis(1700));
    assert!(targets.lock().unwrap().is_empty(), "splash and utilities must not start capture");

    // Windowed Steam library game auto-tracks after ~1.5 s debounce using profiles.default.
    const DEADLOCK: &str = r"E:\SteamLibrary\steamapps\common\Deadlock\deadlock.exe";
    focus_app(&engine, &input, 88, 800, DEADLOCK, false);
    let EngineEvent::ProfileApplied { exe, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }))
    else {
        unreachable!()
    };
    assert_eq!(exe, "deadlock.exe");
    let EngineEvent::Status(status) = wait_for(&engine, |e| {
        matches!(
            e,
            EngineEvent::Status(s) if s.capturing && s.game.as_deref() == Some("deadlock.exe")
        )
    }) else {
        unreachable!()
    };
    assert_eq!(status.recent_games, ["deadlock.exe"]);
    assert_eq!(*targets.lock().unwrap(), [CaptureTarget::Window(800)]);
    engine.shutdown();
}

struct ScreenshotableSynthetic(SyntheticVideoSource);

impl VideoSource for ScreenshotableSynthetic {
    fn start(
        &mut self,
        config: &VideoStart,
        sink: SharedSink,
        health: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError> {
        self.0.start(config, sink, health)
    }
    fn format(&self) -> Option<TrackInfo> {
        self.0.format()
    }
    fn stop(&mut self) {
        self.0.stop();
    }
    fn request_keyframe(&mut self) {
        self.0.request_keyframe();
    }
    fn screenshot(&mut self, path: &Path) -> Result<(), SourceError> {
        std::fs::write(path, b"png").map_err(|e| SourceError::Other(e.to_string()))
    }
}

#[test]
fn per_game_media_dir_and_events_keep_the_game_even_after_exit() {
    let dir = std::env::temp_dir().join(format!("zeroclip-per-game-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = Settings::default();
    settings.recording.output_dir = Some(dir.clone());
    settings.recording.layout = StorageLayout::PerGame;
    settings
        .profiles
        .games
        .iter_mut()
        .filter(|g| g.exe == "cs2.exe")
        .for_each(|g| g.session_recording = true);
    let input = SyntheticInput::default();
    let ports = Ports {
        video: Some(Box::new(ScreenshotableSynthetic(SyntheticVideoSource::new().realtime(true)))),
        input: Some(Box::new(input.clone())),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    // Focus cs2, then alt-tab to WindowsTerminal during grace.
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    let EngineEvent::RecordingStarted { path: rec_start } =
        wait_for(&engine, |e| matches!(e, EngineEvent::RecordingStarted { .. }))
    else {
        unreachable!()
    };
    assert!(
        rec_start.starts_with(dir.join("cs2").join("Recordings")),
        "session recording went to {}",
        rec_start.display()
    );

    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered > Hns::ZERO));
    // Alt-tab to WindowsTerminal before saving clip & screenshot (still within 2s grace).
    focus_app(&engine, &input, 77, 700, r"C:\Windows\System32\WindowsTerminal.exe", false);

    engine.send(Command::Screenshot).unwrap();
    let EngineEvent::ScreenshotSaved { path: shot_path } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ScreenshotSaved { .. }))
    else {
        unreachable!()
    };
    assert!(
        shot_path.starts_with(dir.join("cs2").join("Screenshots")),
        "screenshot went to {}",
        shot_path.display()
    );

    engine.send(Command::SaveClip).unwrap();
    let EngineEvent::ClipSaved { path: clip_path, game: clip_game, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }))
    else {
        unreachable!()
    };
    assert!(
        clip_path.starts_with(dir.join("cs2").join("Clips")),
        "clip went to {}",
        clip_path.display()
    );
    assert_eq!(clip_game.as_deref(), Some("cs2.exe"));

    // Unexpected exit triggers crash rescue in cs2/Clips and stops session recording with game tag.
    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 1 });
    let mut rec_game = None;
    let mut rescue_path = None;
    while rec_game.is_none() || rescue_path.is_none() {
        match engine.wait_event(TIMEOUT).expect("recording stopped and rescue ready") {
            EngineEvent::RecordingStopped { game, .. } => rec_game = Some(game),
            EngineEvent::RecoveryReady { path, game, .. } => {
                assert_eq!(game, "cs2.exe");
                rescue_path = Some(path);
            }
            _ => {}
        }
    }
    assert_eq!(rec_game.flatten().as_deref(), Some("cs2.exe"));
    let rescue_path = rescue_path.unwrap();
    assert!(
        rescue_path.starts_with(dir.join("cs2").join("Clips")),
        "rescue went to {}",
        rescue_path.display()
    );

    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn disabling_dvr_in_disk_mode_detaches_ring_when_switching_to_ram() {
    let dir = std::env::temp_dir().join(format!("zeroclip-detach-ring-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    settings.dvr.storage = DvrStorage::Disk;
    settings.dvr.ring_dir = Some(dir.clone());
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings.clone(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(1)));

    // Disable DVR in Disk mode, then switch to RAM mode and re-enable.
    settings.dvr.enabled = false;
    engine.send(Command::ApplySettings(Box::new(settings.clone()))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered == Hns::ZERO));

    settings.dvr.storage = DvrStorage::Ram;
    settings.dvr.enabled = true;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(1)));

    engine.send(Command::SaveClip).unwrap();
    let EngineEvent::ClipSaved { path, duration, .. } =
        wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }))
    else {
        unreachable!()
    };
    assert!(path.is_file());
    assert!(duration > Hns::ZERO);
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn crash_rescue_in_screen_disk_mode_defers_watchdog_flush_clear() {
    struct BurstFaultVideo {
        starts: Arc<AtomicUsize>,
        fault_tx: Arc<Mutex<Option<Emit<HealthEvent>>>>,
        sink_tx: Arc<Mutex<Option<SharedSink>>>,
    }
    impl VideoSource for BurstFaultVideo {
        fn start(
            &mut self,
            _: &VideoStart,
            sink: SharedSink,
            health: Emit<HealthEvent>,
        ) -> Result<Codec, SourceError> {
            let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                *self.fault_tx.lock().unwrap() = Some(health);
                *self.sink_tx.lock().unwrap() = Some(sink);
            } else {
                health(HealthEvent::KeyframeEmitted);
            }
            Ok(Codec::Hevc)
        }
        fn format(&self) -> Option<TrackInfo> {
            Some(TrackInfo {
                track: TrackId::Video,
                label: "Video".into(),
                kind: TrackKind::Video { codec: Codec::Hevc, width: 1920, height: 1080, fps: 60 },
                codec_private: Vec::new(),
            })
        }
        fn stop(&mut self) {}
        fn request_keyframe(&mut self) {}
        fn screenshot(&mut self, _: &Path) -> Result<(), SourceError> {
            Err(SourceError::Unsupported("none".into()))
        }
    }

    let dir = std::env::temp_dir().join(format!("zeroclip-rescue-defer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    settings.dvr.storage = DvrStorage::Disk;
    settings.dvr.ring_dir = Some(dir.clone());
    settings.storage.pace_hdd_writes = true;
    settings.storage.hdd_write_mb_per_sec = 40;
    settings.profiles.games.iter_mut().for_each(|g| g.session_recording = false);

    let starts = Arc::new(AtomicUsize::new(0));
    let fault_tx: Arc<Mutex<Option<Emit<HealthEvent>>>> = Arc::default();
    let sink_tx: Arc<Mutex<Option<SharedSink>>> = Arc::default();
    let input = SyntheticInput::default();
    let ports = Ports {
        video: Some(Box::new(BurstFaultVideo {
            starts: Arc::clone(&starts),
            fault_tx: Arc::clone(&fault_tx),
            sink_tx: Arc::clone(&sink_tx),
        })),
        input: Some(Box::new(input.clone())),
        seek_penalty: Some(spinning_disk),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.capturing));

    // Track CS2 so unexpected exit triggers crash rescue.
    input.inject(OsEvent::Foreground { pid: 42, hwnd: 100, exe: CS2.into(), fullscreen: false });
    wait_for(&engine, |e| matches!(e, EngineEvent::ProfileApplied { .. }));

    // Feed >32 MiB of footage in two bursts so older GOPs are persisted to DiskRing and
    // evicted from staging.
    let sink = sink_tx.lock().unwrap().clone().expect("sink");
    let mut stream = zc_core::testing::SyntheticStream::new().frame_bytes(20_000);
    for _ in 0..18 {
        for p in stream.take_secs(1) {
            sink.push(p.view());
        }
    }
    // Let the persister (250 ms poll) flush those GOPs to DiskRing.
    std::thread::sleep(Duration::from_millis(600));
    for _ in 0..16 {
        for p in stream.take_secs(1) {
            sink.push(p.view());
        }
    }
    std::thread::sleep(Duration::from_millis(600));

    // Fault the encoder so the watchdog enters Flushing and starts writing the flush dump.
    let health = fault_tx.lock().unwrap().clone().expect("health");
    health(HealthEvent::EncoderFault { hresult: -1 });
    wait_for(
        &engine,
        |e| matches!(e, EngineEvent::Status(s) if s.watchdog == WatchdogState::Flushing),
    );

    // While the flush dump is being written, the tracked game crashes.
    input.inject(OsEvent::ProcessExited { pid: 42, exit_code: 1 });

    // Rescue must complete with ring footage intact (>20s, larger than ~13s staging alone)
    // AND the watchdog must still recover afterwards (`starts == 2`).
    let mut rescue_duration = None;
    let mut recovered = false;
    while rescue_duration.is_none() || !recovered {
        match engine.wait_event(Duration::from_secs(10)).expect("rescue and recovery") {
            EngineEvent::RecoveryReady { duration, .. } => rescue_duration = Some(duration),
            EngineEvent::Status(s)
                if s.watchdog == WatchdogState::Running && starts.load(Ordering::SeqCst) >= 2 =>
            {
                recovered = true;
            }
            _ => {}
        }
    }
    let duration = rescue_duration.unwrap();
    assert!(duration >= Hns::from_secs(20), "crash rescue lost DiskRing footage: got {duration:?}");
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn clearing_dvr_while_auto_clip_waits_cancels_pending_auto_clip() {
    let dir = std::env::temp_dir().join(format!("zeroclip-auto-clear-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings.clone(), ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(1)));

    // Arm an auto clip waiting 500 ms for trailing footage, then immediately clear the DVR
    // via a video settings restart before it fires.
    engine
        .send(Command::AutoClip {
            label: "kill".into(),
            at: None,
            before: Hns::from_secs(1),
            after: Hns::from_millis(500),
        })
        .unwrap();
    settings.video.fps = 30;
    engine.send(Command::ApplySettings(Box::new(settings))).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(_)));

    // Wait past the old due time; no stale auto clip should save or fail.
    let deadline = Instant::now() + Duration::from_millis(900);
    while Instant::now() < deadline {
        if let Some(ev) = engine.wait_event(Duration::from_millis(50)) {
            assert!(
                !matches!(ev, EngineEvent::ClipSaved { auto: Some(_), .. } | EngineEvent::Error(_)),
                "unexpected event after DVR clear: {ev:?}"
            );
        }
    }
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn bookmarks_sidecar_is_written_even_when_engine_shuts_down_during_save() {
    let dir = std::env::temp_dir().join(format!("zeroclip-bm-shutdown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(1)));

    // Record a marker in DVR time, trigger a save, and shut down as soon as saving starts.
    engine.send(Command::Bookmark).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::Warning(m) if m.starts_with("Bookmarks need")));
    engine.send(Command::SaveClip).unwrap();
    wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaving));
    engine.shutdown();

    let mp4 = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "mp4"))
        .expect("clip mp4 was finished at shutdown");
    let markers = zc_core::bookmarks::load_markers(&mp4);
    assert!(!markers.is_empty(), "bookmarks sidecar must be written before shutdown exits");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn disk_ring_sizing_scales_with_configured_audio_tracks() {
    let mut settings = Settings::default();
    let default_tracks = configured_audio_tracks(&settings);
    assert_eq!(default_tracks, 4, "Game + Discord + Spotify + Master");

    settings.audio.game_audio = false;
    settings.audio.mic = MicMode::Off;
    settings.audio.app_tracks.clear();
    assert_eq!(configured_audio_tracks(&settings), 0);

    let full = dvr_for(&settings, Hns::from_secs(60)).ring_file_bytes_for(default_tracks);
    let none = dvr_for(&settings, Hns::from_secs(60)).ring_file_bytes_for(0);
    assert!(none < full, "fewer configured audio tracks use a smaller ring file");
}

#[test]
fn auto_clips_merge_post_write_into_combined_title_and_delete_superseded_file() {
    let dir = std::env::temp_dir().join(format!("zeroclip-auto-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    settings.auto_clips.join_secs = 30;
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(2)));

    // First kill saves immediately (after = 0).
    engine
        .send(Command::AutoClip {
            label: "kill".into(),
            at: None,
            before: Hns::from_secs(1),
            after: Hns::ZERO,
        })
        .unwrap();
    let first = match wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. })) {
        EngineEvent::ClipSaved { path, auto, merged, .. } => {
            assert_eq!(auto.as_deref(), Some("Kill"));
            assert!(!merged);
            path
        }
        other => unreachable!("{other:?}"),
    };
    assert!(first.exists());

    // Second event (kill + bomb_defused) arrives within join_secs: merges post-write into one
    // combined clip and removes the superseded first file.
    std::thread::sleep(Duration::from_millis(600));
    engine
        .send(Command::AutoClipBatch {
            events: vec![("kill".into(), Hns::ZERO), ("bomb_defused".into(), Hns::ZERO)],
            before: Hns::from_secs(1),
            after: Hns::ZERO,
            full_round: false,
        })
        .unwrap();
    let second = match wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. })) {
        EngineEvent::ClipSaved { path, auto, merged, .. } => {
            assert_eq!(auto.as_deref(), Some("2 Kills + Bomb defused"));
            assert!(merged, "second clip must report merged=true");
            path
        }
        other => unreachable!("{other:?}"),
    };
    assert!(second.exists());
    assert!(!first.exists(), "superseded first auto clip must be removed");
    assert!(!zc_core::bookmarks::sidecar(&first).exists());

    let markers = zc_core::bookmarks::load_markers(&second);
    assert!(markers.len() >= 2, "merged clip keeps markers from both events: {markers:?}");

    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn non_joining_auto_clip_batches_queue_without_double_clipping() {
    let dir = std::env::temp_dir().join(format!("zeroclip-auto-queue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    settings.auto_clips.join_secs = 0; // Off: keep separate clips, do not drop the second.
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(2)));

    engine
        .send(Command::AutoClipBatch {
            events: vec![
                ("kill".into(), Hns::from_millis(800)),
                ("headshot".into(), Hns::from_millis(800)),
            ],
            before: Hns::from_millis(500),
            after: Hns::ZERO,
            full_round: false,
        })
        .unwrap();
    engine
        .send(Command::AutoClipBatch {
            events: vec![("kill".into(), Hns::ZERO), ("multi_kill".into(), Hns::ZERO)],
            before: Hns::from_millis(500),
            after: Hns::ZERO,
            full_round: false,
        })
        .unwrap();

    let mut titles = Vec::new();
    for _ in 0..2 {
        if let EngineEvent::ClipSaved { auto: Some(t), .. } =
            wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. }))
        {
            titles.push(t);
        }
    }
    assert_eq!(titles, vec!["Headshot".to_owned(), "Multi-kill".to_owned()]);

    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn full_round_multikill_and_ace_supersede_same_round_clips_across_gaps_without_touching_prior_round()
 {
    let dir = std::env::temp_dir().join(format!("zeroclip-full-round-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut settings = screen_settings();
    settings.recording.output_dir = Some(dir.clone());
    // Disable join_secs so only `full_round` superseding can merge clips from the same round.
    settings.auto_clips.join_secs = 0;
    let ports = Ports {
        video: Some(Box::new(SyntheticVideoSource::new().realtime(true))),
        ..Ports::default()
    };
    let (engine, _) = spawn_in(settings, ports);
    wait_for(&engine, |e| matches!(e, EngineEvent::Status(s) if s.buffered >= Hns::from_secs(2)));

    // Round 1 clip: must remain untouched when Round 2 supersedes its own partial clips.
    engine
        .send(Command::AutoClip {
            label: "kill".into(),
            at: None,
            before: Hns::from_millis(400),
            after: Hns::ZERO,
        })
        .unwrap();
    let r1_path = match wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. })) {
        EngineEvent::ClipSaved { path, .. } => path,
        other => unreachable!("{other:?}"),
    };
    assert!(r1_path.exists());

    // Advance into Round 2 (~2 s later so Round 2's Kill 1 is clearly after Round 1).
    std::thread::sleep(Duration::from_secs(2));
    let r2_start = std::time::Instant::now();

    // Round 2 Kill 1 + Kill 2 -> `2 Kills` clip.
    engine
        .send(Command::AutoClipBatch {
            events: vec![
                ("kill".into(), Hns::from_millis(400)),
                ("kill".into(), Hns::ZERO),
                ("multi_kill".into(), Hns::ZERO),
            ],
            before: Hns::from_millis(400),
            after: Hns::ZERO,
            full_round: true,
        })
        .unwrap();
    let r2_2k = match wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. })) {
        EngineEvent::ClipSaved { path, auto, .. } => {
            assert_eq!(auto.as_deref(), Some("2 Kills"));
            path
        }
        other => unreachable!("{other:?}"),
    };
    assert!(r2_2k.exists());

    // Round 2 Bomb planted in between.
    std::thread::sleep(Duration::from_millis(300));
    engine
        .send(Command::AutoClip {
            label: "bomb_planted".into(),
            at: None,
            before: Hns::from_millis(300),
            after: Hns::ZERO,
        })
        .unwrap();
    let r2_plant = match wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. })) {
        EngineEvent::ClipSaved { path, auto, .. } => {
            assert_eq!(auto.as_deref(), Some("Bomb planted"));
            path
        }
        other => unreachable!("{other:?}"),
    };
    assert!(r2_plant.exists());

    // Round 2 Kill 5 (Ace) arrives later, spanning back to Round 2 Kill 1.
    std::thread::sleep(Duration::from_millis(600));
    let k1_ago = Hns::from(r2_start.elapsed()) + Hns::from_millis(400);
    let k2_ago = Hns::from(r2_start.elapsed());
    engine
        .send(Command::AutoClipBatch {
            events: vec![
                ("kill".into(), k1_ago),
                ("kill".into(), k2_ago),
                ("kill".into(), Hns::from_millis(300)),
                ("kill".into(), Hns::from_millis(150)),
                ("kill".into(), Hns::ZERO),
                ("ace".into(), Hns::ZERO),
            ],
            before: Hns::from_millis(400),
            after: Hns::ZERO,
            full_round: true,
        })
        .unwrap();
    let r2_ace = match wait_for(&engine, |e| matches!(e, EngineEvent::ClipSaved { .. })) {
        EngineEvent::ClipSaved { path, auto, merged, .. } => {
            assert_eq!(auto.as_deref(), Some("Ace + Bomb planted"));
            assert!(merged, "full_round Ace must supersede Round 2 partial clips");
            path
        }
        other => unreachable!("{other:?}"),
    };

    assert!(r2_ace.exists());
    assert!(r1_path.exists(), "Round 1 clip must not be deleted by Round 2 Ace");
    assert!(!r2_2k.exists(), "superseded Round 2 2K clip must be deleted");
    assert!(!r2_plant.exists(), "superseded Round 2 Bomb planted clip must be deleted");

    let markers = zc_core::bookmarks::load_markers(&r2_ace);
    let kill_markers = markers.iter().filter(|m| m.kind.as_deref() == Some("kill")).count();
    let plant_markers =
        markers.iter().filter(|m| m.kind.as_deref() == Some("bomb_planted")).count();
    assert_eq!(kill_markers, 5, "expected 5 kill markers without duplicates: {markers:?}");
    assert_eq!(plant_markers, 1, "expected 1 bomb_planted marker: {markers:?}");

    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
