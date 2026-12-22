//! User settings.
//!
//! Every field has a serde default, so settings files written by older versions
//! keep loading as options are added. The app stores this as TOML.

use std::ops::RangeInclusive;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::hotkey::Chord;
use crate::media::{Codec, ContainerFormat, MAX_AUDIO_TRACKS};
use crate::profile::ProfileSet;
use crate::time::Hns;

/// Everything the user can configure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where files go and in what container.
    pub recording: RecordingSettings,
    /// Retrospective DVR buffer.
    pub dvr: DvrSettings,
    /// Capture and encoding.
    pub video: VideoSettings,
    /// Game audio and microphone.
    pub audio: AudioSettings,
    /// Global hotkeys.
    pub hotkeys: HotkeySettings,
    /// Disk behaviour.
    pub storage: StorageSettings,
    /// Upload behaviour.
    pub uploads: UploadSettings,
    /// Per-game profiles.
    pub profiles: ProfileSet,
    /// The lightning editor's external tools.
    #[serde(default)]
    pub editor: EditorSettings,
    /// Tray and startup behaviour.
    #[serde(default)]
    pub app: AppSettings,
    /// Simple mode ("clip the last N minutes") or the full settings.
    #[serde(default)]
    pub ui_mode: UiMode,
    /// Small click-through cards for "clip saved", recording and screenshot events. They are
    /// excluded from capture, so they never end up in a recording.
    #[serde(default = "default_overlay_toasts")]
    pub overlay_toasts: bool,
    /// Video player playback preferences (volume and mute).
    #[serde(default)]
    pub player: PlayerSettings,
    /// The editor preview's volume and mute, kept apart from the clip player's.
    #[serde(default)]
    pub editor_volume: PlayerSettings,
    /// Update checks.
    #[serde(default)]
    pub updates: UpdateSettings,
    /// Clips saved by themselves when something happens in a game.
    #[serde(default)]
    pub auto_clips: AutoClipSettings,
}

/// Update checks. Installing is always a click, never automatic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    /// Look for a newer release at startup and once a day.
    pub check: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self { check: true }
    }
}

/// Auto clips: how long they are, how close events join, and what happens when one saves. Which
/// games and events save one is set per game in [`ProfileSet`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoClipSettings {
    /// Master switch for every game.
    pub enabled: bool,
    /// Footage before the event, in seconds.
    pub before_secs: u32,
    /// Footage after the event, in seconds.
    pub after_secs: u32,
    /// Events closer together than this become one clip, in seconds. 0 keeps them apart.
    pub join_secs: u32,
    /// Show a toast naming the event when the clip saves.
    pub toast: bool,
    /// Play a sound when the clip saves.
    pub sound: bool,
    /// The secret ZeroClip writes into CS2's config file, so only CS2 can feed it events.
    pub cs2_token: String,
}

impl std::fmt::Debug for AutoClipSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let token = if self.cs2_token.is_empty() { "" } else { "[redacted]" };
        f.debug_struct("AutoClipSettings")
            .field("enabled", &self.enabled)
            .field("before_secs", &self.before_secs)
            .field("after_secs", &self.after_secs)
            .field("join_secs", &self.join_secs)
            .field("toast", &self.toast)
            .field("sound", &self.sound)
            .field("cs2_token", &token)
            .finish()
    }
}

impl AutoClipSettings {
    /// Footage before the event the settings offer, in seconds.
    pub const BEFORE_CHOICES: [u32; 4] = [10, 15, 30, 60];
    /// Footage after the event the settings offer, in seconds.
    pub const AFTER_CHOICES: [u32; 3] = [0, 5, 10];
    /// Join windows the settings offer, in seconds.
    pub const JOIN_CHOICES: [u32; 5] = [0, 10, 20, 30, 45];
}

impl Default for AutoClipSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            before_secs: 15,
            after_secs: 5,
            join_secs: 30,
            toast: true,
            sound: false,
            cs2_token: String::new(),
        }
    }
}
fn default_overlay_toasts() -> bool {
    true
}

// Hand-written so `overlay_toasts` defaults to on, not to `bool::default()`.
impl Default for Settings {
    fn default() -> Self {
        Self {
            recording: RecordingSettings::default(),
            dvr: DvrSettings::default(),
            video: VideoSettings::default(),
            audio: AudioSettings::default(),
            hotkeys: HotkeySettings::default(),
            storage: StorageSettings::default(),
            uploads: UploadSettings::default(),
            profiles: ProfileSet::default(),
            editor: EditorSettings::default(),
            app: AppSettings::default(),
            ui_mode: UiMode::default(),
            overlay_toasts: default_overlay_toasts(),
            player: PlayerSettings::default(),
            editor_volume: PlayerSettings::default(),
            updates: UpdateSettings::default(),
            auto_clips: AutoClipSettings::default(),
        }
    }
}

/// How the app presents itself. Old settings files have no `ui_mode`, so they load as
/// [`Advanced`](UiMode::Advanced), the full settings they already had.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiMode {
    /// Just "clip the last N minutes"; the app only checks that storage is enough.
    Simple,
    /// The full settings.
    #[default]
    Advanced,
}

impl Settings {
    /// Highest video bitrate a loaded file may ask for, kbit/s. Sizes the DVR buffer, so an
    /// absurd value would otherwise ask for terabytes.
    const MAX_LOADED_BITRATE_KBPS: u32 = 500_000;
    /// Lowest video bitrate a loaded file may ask for, kbit/s. Zero would break the encoder.
    const MIN_LOADED_BITRATE_KBPS: u32 = 100;
    /// Largest RAM ceiling a loaded file may ask for: the top of the UI's memory limit stepper.
    const MAX_LOADED_RAM_CEILING_MIB: u32 = 16_384;
    /// Longest buffer a loaded file may ask for: the UI's 240 minutes.
    const MAX_LOADED_BUFFER_SECS: u32 = 240 * 60;

    /// Pulls numbers read from a hand-edited or damaged settings file into the ranges
    /// [`problems`](Self::problems) enforces, so a bad value can't size a buffer from nonsense
    /// or poison the mix with NaN. The UI never writes such values; the file can.
    pub fn sanitize_loaded(&mut self) {
        let video = &mut self.video;
        video.fps = video.fps.clamp(1, 240);
        video.max_bitrate_kbps = video
            .max_bitrate_kbps
            .clamp(Self::MIN_LOADED_BITRATE_KBPS, Self::MAX_LOADED_BITRATE_KBPS);
        video.min_bitrate_kbps =
            video.min_bitrate_kbps.clamp(Self::MIN_LOADED_BITRATE_KBPS, video.max_bitrate_kbps);
        // The nearest AAC bitrate the encoder offers.
        self.audio.bitrate_kbps = AAC_BITRATES_KBPS
            .into_iter()
            .min_by_key(|b| b.abs_diff(self.audio.bitrate_kbps))
            .unwrap_or(192);
        video.keyframe_interval_ms = video.keyframe_interval_ms.clamp(500, 4_000);
        self.dvr.ram_ceiling_mib =
            self.dvr.ram_ceiling_mib.clamp(64, Self::MAX_LOADED_RAM_CEILING_MIB);
        let profiles = &mut self.profiles;
        for profile in std::iter::once(&mut profiles.default).chain(&mut profiles.games) {
            profile.buffer_secs = profile.buffer_secs.min(Self::MAX_LOADED_BUFFER_SECS);
        }
        self.storage.write_chunk_mib = self.storage.write_chunk_mib.clamp(1, 64);
        self.storage.hdd_write_mb_per_sec = self.storage.hdd_write_mb_per_sec.clamp(1, 10_000);
        self.player.volume = self.player.volume.min(100);
        self.editor_volume.volume = self.editor_volume.volume.min(100);
        self.audio.app_tracks.truncate(MAX_APP_TRACKS);
        for gain in [&mut self.audio.mix_gain_db.game, &mut self.audio.mix_gain_db.mic] {
            // `clamp` passes NaN through, so catch it first.
            *gain = if gain.is_nan() {
                0.0
            } else {
                gain.clamp(*MIX_GAIN_DB.start(), *MIX_GAIN_DB.end())
            };
        }
        self.app.window_width = self
            .app
            .window_width
            .filter(|w| w.is_finite())
            .map(|w| w.max(AppSettings::MIN_WINDOW_WIDTH));
        self.app.window_height = self
            .app
            .window_height
            .filter(|h| h.is_finite())
            .map(|h| h.max(AppSettings::MIN_WINDOW_HEIGHT));
    }

    /// Problems that should block saving, as sentences for the UI. Empty when the
    /// settings are usable.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let video = &self.video;
        if !(1..=240).contains(&video.fps) {
            problems
                .push(format!("Frame rate must be between 1 and 240 fps (it is {}).", video.fps));
        }
        if video.min_bitrate_kbps == 0 || video.max_bitrate_kbps == 0 {
            problems.push("The video bitrate must be greater than zero.".to_owned());
        }
        if video.min_bitrate_kbps > video.max_bitrate_kbps {
            problems.push("The minimum bitrate is above the maximum.".to_owned());
        }
        if !(500..=4_000).contains(&video.keyframe_interval_ms) {
            problems.push("The keyframe interval must be between 0.5 and 4 seconds.".to_owned());
        }
        if self.dvr.ram_ceiling_mib < 64 {
            problems.push("The DVR memory ceiling must be at least 64 MiB.".to_owned());
        }
        if !(1..=64).contains(&self.storage.write_chunk_mib) {
            problems.push("The write chunk size must be between 1 and 64 MiB.".to_owned());
        }
        if self.storage.pace_hdd_writes && self.storage.hdd_write_mb_per_sec == 0 {
            problems.push("The hard disk write limit must be at least 1 MB/s.".to_owned());
        }
        if !AAC_BITRATES_KBPS.contains(&self.audio.bitrate_kbps) {
            problems.push("The audio bitrate must be 96, 128, 160 or 192 kbps.".to_owned());
        }
        for (source, db) in [
            ("game audio", self.audio.mix_gain_db.game),
            ("microphone", self.audio.mix_gain_db.mic),
        ] {
            if !MIX_GAIN_DB.contains(&db) {
                problems.push(format!(
                    "The {source} level in the Master track must be between -60 and +12 dB (it is {db})."
                ));
            }
        }
        if self.audio.mic == MicMode::PushToTalk && self.hotkeys.push_to_talk.is_none() {
            problems.push("Push-to-talk mode needs a push-to-talk hotkey.".to_owned());
        }
        if self.recording.container == ContainerFormat::Matroska {
            problems.push(
                "Matroska recordings aren't written. Choose Fragmented MP4 (.mp4).".to_owned(),
            );
        }
        problems.extend(app_track_problems(&self.audio.app_tracks));

        let hotkeys = &self.hotkeys;
        let bound = [
            ("Save clip", Some(&hotkeys.save_clip)),
            ("Start/stop recording", Some(&hotkeys.toggle_recording)),
            ("Screenshot", Some(&hotkeys.screenshot)),
            ("Bookmark", Some(&hotkeys.bookmark)),
            ("Push-to-talk", hotkeys.push_to_talk.as_ref()),
        ];
        for (i, (name_a, chord_a)) in bound.iter().enumerate() {
            for (name_b, chord_b) in &bound[i + 1..] {
                if let (Some(a), Some(b)) = (chord_a, chord_b)
                    && a == b
                {
                    problems.push(format!("{name_a} and {name_b} both use {a}."));
                }
            }
        }
        problems
    }
}

/// Tray, startup and window geometry behaviour.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Closing the window hides it to the tray instead of quitting. The tray's Quit still quits.
    pub close_to_tray: bool,
    /// Start ZeroClip with Windows, hidden in the tray (the HKCU Run key).
    pub start_with_windows: bool,
    /// Last windowed width in logical pixels. `None` uses the default.
    #[serde(default)]
    pub window_width: Option<f32>,
    /// Last windowed height in logical pixels. `None` uses the default.
    #[serde(default)]
    pub window_height: Option<f32>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            close_to_tray: true,
            start_with_windows: false,
            window_width: None,
            window_height: None,
        }
    }
}

impl AppSettings {
    /// Minimum allowed window width, in logical pixels.
    pub const MIN_WINDOW_WIDTH: f32 = 760.0;
    /// Minimum allowed window height, in logical pixels.
    pub const MIN_WINDOW_HEIGHT: f32 = 500.0;
    /// Default window width on a fresh install, in logical pixels.
    pub const DEFAULT_WINDOW_WIDTH: f32 = 980.0;
    /// Default window height on a fresh install, in logical pixels.
    pub const DEFAULT_WINDOW_HEIGHT: f32 = 660.0;

    /// Resolves initial window dimensions from persisted settings, clamped to at least
    /// `760x500` and (when known) within `max_bounds`.
    #[must_use]
    pub fn resolved_window_size(&self, max_bounds: Option<(f32, f32)>) -> (f32, f32) {
        let clamp_dim = |saved: Option<f32>, default: f32, min: f32, max: Option<f32>| -> f32 {
            let raw = saved.filter(|v| v.is_finite()).unwrap_or(default);
            let upper =
                max.filter(|v| v.is_finite() && *v > 0.0).map_or(f32::INFINITY, |m| m.max(min));
            raw.clamp(min, upper)
        };
        let (max_w, max_h) = match max_bounds {
            Some((w, h)) => (Some(w), Some(h)),
            None => (None, None),
        };
        (
            clamp_dim(self.window_width, Self::DEFAULT_WINDOW_WIDTH, Self::MIN_WINDOW_WIDTH, max_w),
            clamp_dim(
                self.window_height,
                Self::DEFAULT_WINDOW_HEIGHT,
                Self::MIN_WINDOW_HEIGHT,
                max_h,
            ),
        )
    }
}

/// The editor's external tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorSettings {
    /// Full path to `ffmpeg.exe`. `None` looks next to ZeroClip, then on `PATH`. A path that
    /// doesn't exist is an error, not a silent fallback. `ffprobe` is expected beside it.
    pub ffmpeg_path: Option<PathBuf>,
    /// What "Done" does. `Ask` shows the choice each time; the other two remember it.
    pub finish: FinishChoice,
    /// The audio track the preview plays (0 is Master). Remembered between sessions.
    pub listen_track: u8,
    /// Re-encode exact cuts on the GPU (NVIDIA, AMD or Intel) when one works, else the CPU.
    pub gpu_encode: bool,
    /// CPU encoder thread cap for exports; `0` lets the encoder choose.
    pub encode_threads: u32,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            ffmpeg_path: None,
            finish: FinishChoice::default(),
            listen_track: 0,
            gpu_encode: true,
            encode_threads: 0,
        }
    }
}

/// Video player playback preferences, remembered across clips and restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayerSettings {
    /// Output volume percentage (`0..=100`).
    pub volume: u8,
    /// Whether playback audio is muted.
    pub muted: bool,
}

impl Default for PlayerSettings {
    fn default() -> Self {
        Self { volume: 100, muted: false }
    }
}

/// What the editor does when you press Done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FinishChoice {
    /// Ask every time.
    #[default]
    Ask,
    /// Join the pieces into one new file.
    SaveAs,
    /// Save each piece as its own file and keep editing.
    Extract,
}

/// Output location and container.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    /// Output folder. `None` means `<Videos>\ZeroClip`.
    pub output_dir: Option<PathBuf>,
    /// Container for recordings. Only fragmented MP4 is written.
    pub container: ContainerFormat,
    /// How files are laid out inside the output folder.
    pub layout: StorageLayout,
}

/// How clips, recordings and screenshots are arranged in the output folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageLayout {
    /// Everything in the output folder itself.
    #[default]
    Single,
    /// `<folder>\<Game>\Clips`, `Recordings` and `Screenshots`. Without a game: the folder itself.
    PerGame,
}

/// DVR buffer settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DvrSettings {
    /// Keep a rolling buffer at all.
    pub enabled: bool,
    /// Upper bound on the buffer's RAM, in MiB. Profiles asking for more are clamped.
    pub ram_ceiling_mib: u32,
    /// Where the buffer lives. Applies when the engine starts.
    pub storage: DvrStorage,
    /// Folder of the ring file in [`DvrStorage::Disk`] mode. `None` is the recordings folder.
    pub ring_dir: Option<PathBuf>,
    /// Saving again within this many seconds of the last save extends that clip into one file
    /// with a bookmark at each save. 0 is off.
    pub merge_window_secs: u32,
}

impl Default for DvrSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            ram_ceiling_mib: 1_024,
            storage: DvrStorage::default(),
            ring_dir: None,
            merge_window_secs: 0,
        }
    }
}

/// Where the DVR buffer is kept. Hybrid is not built yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DvrStorage {
    /// Pre-allocated, page-locked RAM.
    Ram,
    /// A fixed-size ring file on disk; only a small staging area stays in RAM.
    #[default]
    Disk,
}

/// Capture and encoder settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoSettings {
    /// Force a codec. `None` picks the best one the GPU supports.
    pub codec: Option<Codec>,
    /// Target frame rate.
    pub fps: u32,
    /// VBR floor, kbit/s.
    pub min_bitrate_kbps: u32,
    /// VBR ceiling, kbit/s. Drives the DVR buffer's RAM use.
    pub max_bitrate_kbps: u32,
    /// Fixed keyframe interval, ms. Also the editor's trim granularity.
    pub keyframe_interval_ms: u32,
    /// Draw the mouse cursor into the capture.
    pub capture_cursor: bool,
    /// The screen to record, as an index in the order Windows lists displays. `None` is
    /// the primary display. An index that isn't connected falls back to the primary.
    pub monitor: Option<u32>,
    /// What to record: only profiled games (default), or the whole screen.
    #[serde(default)]
    pub capture_mode: CaptureMode,
    /// The height the video is encoded at. Smaller means smaller files.
    pub resolution: OutputResolution,
}

/// The height the video is encoded at. The width follows the source's aspect ratio.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputResolution {
    /// The size of what is captured.
    #[default]
    Native,
    /// 1440 pixels tall.
    P1440,
    /// 1080 pixels tall.
    P1080,
    /// 720 pixels tall.
    P720,
}

impl OutputResolution {
    /// Every choice, in the order the UI lists them.
    pub const ALL: [Self; 4] = [Self::Native, Self::P1440, Self::P1080, Self::P720];

    /// The UI label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }

    /// The target height, or `None` for the source's own.
    #[must_use]
    pub fn height(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P1440 => Some(1_440),
            Self::P1080 => Some(1_080),
            Self::P720 => Some(720),
        }
    }

    /// The encode size for a `source` of `(width, height)`: scaled down to the target height
    /// with the source's aspect ratio, never up, and rounded down to even numbers (encoders
    /// need even sizes).
    #[must_use]
    pub fn output_size(self, source: (u32, u32)) -> (u32, u32) {
        let (w, h) = source;
        let (w, h) = match self.height() {
            Some(target) if target < h => (
                u32::try_from(u64::from(w) * u64::from(target) / u64::from(h)).unwrap_or(w),
                target,
            ),
            _ => (w, h),
        };
        (w & !1, h & !1)
    }
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            codec: None,
            fps: 60,
            min_bitrate_kbps: 5_000,
            max_bitrate_kbps: 20_000,
            keyframe_interval_ms: 1_000,
            capture_cursor: false,
            monitor: None,
            capture_mode: CaptureMode::default(),
            resolution: OutputResolution::default(),
        }
    }
}

/// What the video source records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    /// Only the window of a game that has a profile, while it has focus. Nothing else is
    /// captured.
    #[default]
    Game,
    /// The whole screen (`video.monitor`), from the start.
    Screen,
}

impl VideoSettings {
    /// The keyframe interval as [`Hns`].
    #[must_use]
    pub fn keyframe_interval(&self) -> Hns {
        Hns::from_millis(i64::from(self.keyframe_interval_ms))
    }
}

/// How the microphone track behaves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MicMode {
    /// No microphone and no mic track.
    #[default]
    Off,
    /// Always recording.
    AlwaysOn,
    /// Only while the push-to-talk hotkey is held; silence otherwise.
    PushToTalk,
}

/// The AAC bitrates the Microsoft encoder supports, in kbit/s.
pub const AAC_BITRATES_KBPS: [u32; 4] = [96, 128, 160, 192];

/// Each source's level in the Master mix, in dB. Zero is the level the source is recorded at.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixGains {
    /// Game audio's level in Master.
    pub game: f32,
    /// The microphone's level in Master.
    pub mic: f32,
}

impl Default for MixGains {
    fn default() -> Self {
        Self { game: 0.0, mic: 0.0 }
    }
}

/// The range a Master mix level may take, in dB.
pub const MIX_GAIN_DB: RangeInclusive<f32> = -60.0..=12.0;

/// Audio slots left after Master, Game and Mic: the most per-app tracks a recording can hold.
pub const MAX_APP_TRACKS: usize = MAX_AUDIO_TRACKS as usize - 3;

/// One app whose audio is recorded as its own track. The app is found by its
/// executable name; a tree of processes counts as one app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppTrack {
    /// Name shown in the UI and written as the track's title. Unique, case-insensitively.
    pub label: String,
    /// Executable file name, such as `Discord.exe`. A path prefix is ignored.
    pub exe: String,
    /// Whether the track is recorded at all.
    pub enabled: bool,
}

impl Default for AppTrack {
    fn default() -> Self {
        Self { label: String::new(), exe: String::new(), enabled: true }
    }
}

/// The per-app tracks a fresh install records: Discord and Spotify.
fn default_app_tracks() -> Vec<AppTrack> {
    vec![
        AppTrack { label: "Discord".to_owned(), exe: "Discord.exe".to_owned(), enabled: true },
        AppTrack { label: "Spotify".to_owned(), exe: "Spotify.exe".to_owned(), enabled: true },
    ]
}

/// Problems with the per-app tracks, as sentences for the UI.
fn app_track_problems(tracks: &[AppTrack]) -> Vec<String> {
    let mut problems = Vec::new();
    if tracks.len() > MAX_APP_TRACKS {
        problems.push(format!(
            "At most {MAX_APP_TRACKS} app tracks are allowed (there are {}).",
            tracks.len()
        ));
    }
    let mut seen: Vec<String> = Vec::new();
    for track in tracks {
        let label = track.label.trim();
        if label.is_empty() {
            problems.push("Every app track needs a label.".to_owned());
            continue;
        }
        let key = label.to_lowercase();
        if seen.contains(&key) {
            problems.push(format!("Two app tracks are both called \"{label}\"."));
        } else {
            seen.push(key);
        }
        if track.exe.trim().is_empty() {
            problems.push(format!("The app track \"{label}\" needs an executable name."));
        }
    }
    problems
}

/// Audio settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    /// Record the focused game's audio (track 2).
    pub game_audio: bool,
    /// Microphone behaviour (track 3).
    pub mic: MicMode,
    /// Which microphone, as a Windows endpoint id. `None` follows the Windows
    /// default communications device.
    pub mic_device: Option<String>,
    /// Run the mic through the dynamics compressor.
    pub mic_compressor: bool,
    /// AAC bitrate per track, kbit/s.
    pub bitrate_kbps: u32,
    /// Each source's level in the Master track (track 1). Read when the sources start.
    pub mix_gain_db: MixGains,
    /// Apps recorded as their own tracks. Settings files from before this field
    /// get the defaults.
    #[serde(default = "default_app_tracks")]
    pub app_tracks: Vec<AppTrack>,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            game_audio: true,
            mic: MicMode::Off,
            mic_device: None,
            mic_compressor: true,
            bitrate_kbps: 192,
            mix_gain_db: MixGains::default(),
            app_tracks: default_app_tracks(),
        }
    }
}

/// Global hotkeys. Defaults mirror the ones most PC gamers already know from
/// GeForce Experience / NVIDIA App.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    /// Save the DVR buffer.
    pub save_clip: Chord,
    /// Start/stop manual recording.
    pub toggle_recording: Chord,
    /// Screenshot.
    pub screenshot: Chord,
    /// Mark a moment of the running recording.
    pub bookmark: Chord,
    /// Push-to-talk (only used when the mic is in push-to-talk mode).
    pub push_to_talk: Option<Chord>,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        use crate::hotkey::Key;
        let chord = |k: Key| Chord::new([Key::ALT, k]).expect("two keys is a valid chord");
        Self {
            save_clip: chord(Key::f(10)),
            toggle_recording: chord(Key::f(9)),
            screenshot: chord(Key::f(1)),
            bookmark: chord(Key::f(8)),
            push_to_talk: None,
        }
    }
}

/// Disk behaviour.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSettings {
    /// On a spinning disk, write DVR dumps at a gentle pace so the game doesn't stutter.
    pub pace_hdd_writes: bool,
    /// Pacing rate on HDDs, MB/s.
    pub hdd_write_mb_per_sec: u32,
    /// Size of each buffered write, MiB.
    pub write_chunk_mib: u32,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self { pace_hdd_writes: true, hdd_write_mb_per_sec: 40, write_chunk_mib: 16 }
    }
}

/// Upload behaviour.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadSettings {
    /// Delete the local file after an upload is *verified* (returned id plus a
    /// status check, never just an HTTP 200). Off by default, deliberately.
    pub delete_local_after_verified_upload: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_nonsense_is_pulled_into_range() {
        let mut s = Settings::default();
        s.audio.mix_gain_db.game = f32::NAN;
        s.audio.mix_gain_db.mic = 1e9;
        s.video.max_bitrate_kbps = u32::MAX;
        s.video.min_bitrate_kbps = u32::MAX;
        s.video.fps = 0;
        s.audio.bitrate_kbps = 140;
        s.sanitize_loaded();
        assert!(s.problems().is_empty(), "{:?}", s.problems());
        assert_eq!(s.audio.bitrate_kbps, 128, "snapped to the nearest AAC rate");
        assert_eq!(s.audio.mix_gain_db.game, 0.0);
        assert_eq!(s.audio.mix_gain_db.mic, 12.0);
    }

    #[test]
    fn a_zero_video_bitrate_is_raised_to_the_floor() {
        let mut s = Settings::default();
        s.video.min_bitrate_kbps = 0;
        s.video.max_bitrate_kbps = 0;
        s.sanitize_loaded();
        assert_eq!(s.video.min_bitrate_kbps, 100);
        assert_eq!(s.video.max_bitrate_kbps, 100);
    }

    #[test]
    fn defaults_have_the_expected_values() {
        let s = Settings::default();
        assert_eq!(s.video.max_bitrate_kbps, 20_000);
        assert_eq!(s.video.keyframe_interval(), Hns::from_secs(1));
        assert_eq!(s.hotkeys.save_clip.to_string(), "Alt+F10");
        assert!(!s.uploads.delete_local_after_verified_upload, "auto-delete must default off");
        assert_eq!(s.audio.mic, MicMode::Off);
    }

    #[test]
    fn audio_bitrate_must_be_one_the_encoder_supports() {
        let mut s = Settings::default();
        s.audio.bitrate_kbps = 200;
        assert!(s.problems().iter().any(|p| p.contains("audio bitrate")));
        s.audio.bitrate_kbps = 128;
        assert!(s.problems().is_empty());
    }

    #[test]
    fn default_settings_have_no_problems() {
        assert_eq!(Settings::default().problems(), Vec::<String>::new());
    }

    #[test]
    fn problems_catch_inconsistent_settings() {
        let mut s = Settings::default();
        s.video.min_bitrate_kbps = 30_000;
        s.audio.mic = MicMode::PushToTalk;
        s.hotkeys.screenshot = s.hotkeys.save_clip.clone();
        let problems = s.problems();
        assert_eq!(problems.len(), 3, "{problems:#?}");
        assert!(problems.iter().any(|p| p.contains("both use Alt+F10")));
    }

    #[test]
    fn a_settings_file_that_chose_matroska_still_loads_but_is_flagged() {
        let mut s: Settings = toml::from_str("[recording]\ncontainer = \"mkv\"\n").unwrap();
        assert_eq!(s.recording.container, ContainerFormat::Matroska);
        assert!(s.problems().iter().any(|p| p.contains("Matroska")));
        s.recording.container = ContainerFormat::FragmentedMp4;
        assert!(s.problems().is_empty());
    }

    #[test]
    fn settings_round_trip_through_toml() {
        let mut s = Settings::default();
        s.video.codec = Some(Codec::Hevc);
        s.hotkeys.push_to_talk = Some("Mouse5".parse().unwrap());
        s.recording.output_dir = Some(PathBuf::from("D:/Clips"));
        let text = toml::to_string_pretty(&s).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn master_mix_levels_default_to_zero_and_must_stay_in_range() {
        let mut s = Settings::default();
        assert_eq!(s.audio.mix_gain_db, MixGains::default());
        s.audio.mix_gain_db.mic = 13.0;
        assert!(s.problems().iter().any(|p| p.contains("microphone level")));
        s.audio.mix_gain_db.mic = -60.0;
        assert!(s.problems().is_empty(), "-60 dB is the bottom of the range");
        // A settings file from before the Master track has no levels: they read as zero.
        let older: Settings = toml::from_str("[audio]\nbitrate_kbps = 128\n").unwrap();
        assert_eq!(older.audio.mix_gain_db, MixGains::default());
    }

    #[test]
    fn overlay_toasts_default_on_for_new_and_old_files() {
        assert!(Settings::default().overlay_toasts);
        let older: Settings = toml::from_str("[video]\nfps = 60\n").unwrap();
        assert!(older.overlay_toasts);
        let off: Settings = toml::from_str("overlay_toasts = false\n").unwrap();
        assert!(!off.overlay_toasts);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        // An older settings file that only knows about one option.
        let s: Settings = toml::from_str("[video]\nfps = 144\n").unwrap();
        assert_eq!(s.video.fps, 144);
        assert_eq!(s.video.max_bitrate_kbps, 20_000);
        assert_eq!(s.hotkeys, HotkeySettings::default());
        assert!(s.app.close_to_tray);
    }

    #[test]
    fn a_settings_file_without_a_monitor_records_the_primary() {
        // Settings written before the Screen option existed have no `monitor` key.
        let older: Settings = toml::from_str("[video]\nfps = 60\ncapture_cursor = true\n").unwrap();
        assert_eq!(older.video.monitor, None);
        let picked: Settings = toml::from_str("[video]\nmonitor = 1\n").unwrap();
        assert_eq!(picked.video.monitor, Some(1));
    }

    #[test]
    fn old_settings_without_ui_mode_load_as_advanced() {
        let older: Settings = toml::from_str("[video]\nfps = 60\n").unwrap();
        assert_eq!(older.ui_mode, UiMode::Advanced);
        assert_eq!(Settings::default().ui_mode, UiMode::Advanced);
        let simple: Settings = toml::from_str("ui_mode = \"simple\"\n").unwrap();
        assert_eq!(simple.ui_mode, UiMode::Simple);
    }

    #[test]
    fn capture_mode_defaults_to_game_and_loads_from_older_files() {
        assert_eq!(Settings::default().video.capture_mode, CaptureMode::Game);
        let older: Settings = toml::from_str("[video]\nfps = 60\n").unwrap();
        assert_eq!(older.video.capture_mode, CaptureMode::Game);
        let screen: Settings = toml::from_str("[video]\ncapture_mode = \"screen\"\n").unwrap();
        assert_eq!(screen.video.capture_mode, CaptureMode::Screen);
    }

    #[test]
    fn dvr_storage_defaults_to_disk_and_loads_from_older_files() {
        assert_eq!(Settings::default().dvr.storage, DvrStorage::Disk);
        let older: Settings = toml::from_str(
            "[dvr]
enabled = true
ram_ceiling_mib = 512
",
        )
        .unwrap();
        assert_eq!(older.dvr.storage, DvrStorage::Disk);
        assert_eq!(older.dvr.ring_dir, None);
        let disk: Settings = toml::from_str(
            "[dvr]
storage = \"disk\"
",
        )
        .unwrap();
        assert_eq!(disk.dvr.storage, DvrStorage::Disk);
    }

    fn track(label: &str, exe: &str) -> AppTrack {
        AppTrack { label: label.to_owned(), exe: exe.to_owned(), enabled: true }
    }

    #[test]
    fn app_tracks_default_to_discord_and_spotify_enabled() {
        let tracks = Settings::default().audio.app_tracks;
        assert_eq!(tracks, vec![track("Discord", "Discord.exe"), track("Spotify", "Spotify.exe")]);
        assert!(tracks.iter().all(|t| t.enabled));
    }

    #[test]
    fn a_settings_file_without_app_tracks_gets_the_defaults() {
        let older: Settings = toml::from_str("[audio]\nbitrate_kbps = 128\n").unwrap();
        assert_eq!(older.audio.app_tracks, AudioSettings::default().app_tracks);
        assert_eq!(older.audio.app_tracks.len(), 2);
    }

    #[test]
    fn app_track_labels_must_be_unique_ignoring_case() {
        let mut s = Settings::default();
        s.audio.app_tracks = vec![track("Chat", "Discord.exe"), track("chat ", "Spotify.exe")];
        assert!(s.problems().iter().any(|p| p.contains("both called \"chat\"")));
        s.audio.app_tracks[1].label = "Music".to_owned();
        assert!(s.problems().is_empty());
    }

    #[test]
    fn app_tracks_beyond_the_audio_slots_are_rejected() {
        assert_eq!(MAX_APP_TRACKS, 13);
        let mut s = Settings::default();
        s.audio.app_tracks =
            (0..MAX_APP_TRACKS).map(|i| track(&format!("App {i}"), "a.exe")).collect();
        assert!(s.problems().is_empty(), "{:#?}", s.problems());
        s.audio.app_tracks.push(track("Extra", "b.exe"));
        assert!(s.problems().iter().any(|p| p.contains("At most 13 app tracks")));
    }

    #[test]
    fn app_tracks_need_a_label_and_an_executable() {
        let mut s = Settings::default();
        s.audio.app_tracks = vec![track("  ", "Discord.exe"), track("Spotify", " ")];
        let problems = s.problems();
        assert!(problems.iter().any(|p| p == "Every app track needs a label."));
        assert!(problems.iter().any(|p| p.contains("\"Spotify\" needs an executable name")));
        assert_eq!(problems.len(), 2, "{problems:#?}");
    }

    #[test]
    fn player_settings_default_and_round_trip() {
        assert_eq!(Settings::default().player, PlayerSettings { volume: 100, muted: false });
        let older: Settings = toml::from_str("[video]\nfps = 60\n").unwrap();
        assert_eq!(older.player, PlayerSettings { volume: 100, muted: false });
        let saved: Settings = toml::from_str("[player]\nvolume = 65\nmuted = true\n").unwrap();
        assert_eq!(saved.player, PlayerSettings { volume: 65, muted: true });
    }

    #[test]
    fn auto_clip_settings_default_and_load_from_older_files() {
        let d = AutoClipSettings::default();
        assert_eq!((d.enabled, d.before_secs, d.after_secs, d.join_secs), (true, 15, 5, 30));
        assert_eq!((d.toast, d.sound), (true, false));
        let older: Settings = toml::from_str("[video]\nfps = 60\n").unwrap();
        assert_eq!(older.auto_clips, d);
        let partial: Settings = toml::from_str("[auto_clips]\nbefore_secs = 30\n").unwrap();
        assert_eq!((partial.auto_clips.before_secs, partial.auto_clips.after_secs), (30, 5));
        let profile: Settings = toml::from_str(
            "[profiles]\ngames = []\n[profiles.default]\nexe = \"*\"\nbuffer_secs = 60\nsession_recording = false\n",
        )
        .unwrap();
        assert!(!profile.profiles.default.auto_clips.enabled);
    }

    #[test]
    fn output_size_scales_down_keeps_aspect_and_never_scales_up() {
        assert_eq!(OutputResolution::Native.output_size((2560, 1440)), (2560, 1440));
        assert_eq!(OutputResolution::P1080.output_size((2560, 1440)), (1920, 1080));
        assert_eq!(OutputResolution::P720.output_size((3440, 1440)), (1720, 720));
        assert_eq!(OutputResolution::P1440.output_size((1920, 1080)), (1920, 1080));
        assert_eq!(OutputResolution::P720.output_size((1366, 768)), (1280, 720));
        assert_eq!(OutputResolution::Native.output_size((1365, 767)), (1364, 766));
        let older: Settings = toml::from_str("[video]\nfps = 30\n").unwrap();
        assert_eq!(older.video.resolution, OutputResolution::Native);
    }

    #[test]
    fn window_size_defaults_to_none_and_loads_older_files_cleanly() {
        let defaults = Settings::default();
        assert_eq!(defaults.app.window_width, None);
        assert_eq!(defaults.app.window_height, None);
        assert_eq!(
            defaults.app.resolved_window_size(None),
            (AppSettings::DEFAULT_WINDOW_WIDTH, AppSettings::DEFAULT_WINDOW_HEIGHT)
        );

        let older: Settings = toml::from_str("[app]\nclose_to_tray = false\n").unwrap();
        assert!(!older.app.close_to_tray);
        assert_eq!(older.app.window_width, None);
        assert_eq!(older.app.window_height, None);
    }

    #[test]
    fn window_size_round_trips_and_clamps_to_minimum_and_display_bounds() {
        let mut s = Settings::default();
        s.app.window_width = Some(1280.0);
        s.app.window_height = Some(720.0);
        let text = toml::to_string_pretty(&s).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.app.window_width, Some(1280.0));
        assert_eq!(back.app.window_height, Some(720.0));
        assert_eq!(back.app.resolved_window_size(Some((1920.0, 1080.0))), (1280.0, 720.0));
        assert_eq!(back.app.resolved_window_size(Some((1024.0, 600.0))), (1024.0, 600.0));

        let mut tiny: Settings =
            toml::from_str("[app]\nwindow_width = 320.0\nwindow_height = 200.0\n").unwrap();
        assert_eq!(tiny.app.resolved_window_size(None), (760.0, 500.0));
        tiny.sanitize_loaded();
        assert_eq!(tiny.app.window_width, Some(760.0));
        assert_eq!(tiny.app.window_height, Some(500.0));

        let mut invalid = Settings::default();
        invalid.app.window_width = Some(f32::NAN);
        invalid.app.window_height = Some(-50.0);
        invalid.sanitize_loaded();
        assert_eq!(invalid.app.window_width, None);
        assert_eq!(invalid.app.window_height, Some(500.0));
    }

    #[test]
    fn cs2_token_is_redacted_in_debug_output() {
        let mut s = AutoClipSettings::default();
        assert!(format!("{s:?}").contains("cs2_token: \"\""));
        s.cs2_token = "super-secret-token-1234".into();
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("super-secret-token-1234"), "token leaked: {dbg}");
        assert!(dbg.contains("[redacted]"), "expected redaction marker: {dbg}");
    }

    #[test]
    fn partial_toml_app_tracks_and_profiles_deserialize_cleanly() {
        let partial = r#"
            [[audio.app_tracks]]
            label = "Voice"
            exe = "teamspeak.exe"

            [[profiles.games]]
            exe = "valorant.exe"
        "#;
        let s: Settings = toml::from_str(partial).unwrap();
        assert_eq!(s.audio.app_tracks.len(), 1);
        assert!(s.audio.app_tracks[0].enabled);
        assert_eq!(s.profiles.games.len(), 1);
        assert_eq!(s.profiles.games[0].buffer_secs, 60);
        assert_eq!(s.profiles.default, ProfileSet::default().default);
    }

    #[test]
    fn sanitize_loaded_bounds_the_ram_ceiling_and_buffer_lengths() {
        let mut s = Settings::default();
        s.dvr.ram_ceiling_mib = u32::MAX;
        s.profiles.default.buffer_secs = u32::MAX;
        s.profiles.games[0].buffer_secs = u32::MAX;
        s.sanitize_loaded();
        assert_eq!(s.dvr.ram_ceiling_mib, 16_384);
        assert_eq!(s.profiles.default.buffer_secs, 14_400);
        assert_eq!(s.profiles.games[0].buffer_secs, 14_400);
    }

    #[test]
    fn sanitize_loaded_clamps_volumes_app_tracks_and_hdd_rate() {
        let mut s = Settings::default();
        s.player.volume = 250;
        s.editor_volume.volume = 200;
        s.storage.hdd_write_mb_per_sec = 0;
        s.audio.app_tracks =
            (0..MAX_APP_TRACKS + 5).map(|i| track(&format!("App {i}"), "a.exe")).collect();
        s.sanitize_loaded();
        assert_eq!(s.player.volume, 100);
        assert_eq!(s.editor_volume.volume, 100);
        assert_eq!(s.storage.hdd_write_mb_per_sec, 1);
        assert_eq!(s.audio.app_tracks.len(), MAX_APP_TRACKS);
        assert!(s.problems().is_empty(), "{:?}", s.problems());
    }

    #[test]
    fn problems_reject_zero_bitrates_and_zero_hdd_pacing_rate() {
        let mut s = Settings::default();
        s.video.min_bitrate_kbps = 0;
        assert!(s.problems().iter().any(|p| p.contains("greater than zero")));

        let mut s = Settings::default();
        s.video.min_bitrate_kbps = 0;
        s.video.max_bitrate_kbps = 0;
        assert!(s.problems().iter().any(|p| p.contains("greater than zero")));

        let mut s = Settings::default();
        s.storage.pace_hdd_writes = true;
        s.storage.hdd_write_mb_per_sec = 0;
        assert!(s.problems().iter().any(|p| p.contains("hard disk write limit")));

        s.storage.pace_hdd_writes = false;
        assert!(s.problems().is_empty(), "pacing off ignores 0 HDD rate");
    }
}
