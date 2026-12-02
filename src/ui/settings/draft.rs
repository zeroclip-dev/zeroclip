//! Editable settings draft, section tabs, hotkey slots, and pure validation/layout helpers.

use std::path::PathBuf;
use std::time::Instant;

use zc_audio::MicDevice;
use zc_core::hotkey::Chord;
use zc_core::settings::Settings;
use zc_video::capture::MonitorInfo;

/// Width above which Advanced settings uses a two-column nav + content layout. At 760 px and
/// narrower it collapses to one column.
const TWO_COL_MIN_W: f32 = 760.0;

/// Frame-rate presets, in segment order; the segment after them is "Custom".
pub(super) const FPS_PRESETS: [u32; 3] = [30, 60, 120];

/// Settings sections shown in Advanced view's navigation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SettingsSection {
    #[default]
    Capture,
    Audio,
    AutoClips,
    Hotkeys,
    Storage,
    Advanced,
}

impl SettingsSection {
    pub(super) const ALL: [Self; 6] =
        [Self::Capture, Self::Audio, Self::AutoClips, Self::Hotkeys, Self::Storage, Self::Advanced];

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Capture => "nav-capture",
            Self::Audio => "nav-audio",
            Self::AutoClips => "nav-auto-clips",
            Self::Hotkeys => "nav-hotkeys",
            Self::Storage => "nav-storage",
            Self::Advanced => "nav-advanced",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Capture => "Capture",
            Self::Audio => "Audio",
            Self::AutoClips => "Auto clips",
            Self::Hotkeys => "Hotkeys",
            Self::Storage => "Storage",
            Self::Advanced => "Advanced",
        }
    }

    pub(super) fn icon(self) -> &'static str {
        match self {
            Self::Capture => "film",
            Self::Audio => "headphones",
            Self::AutoClips => "gamepad-2",
            Self::Hotkeys => "sliders-horizontal",
            Self::Storage => "folder-open",
            Self::Advanced => "settings",
        }
    }
}

pub(super) fn is_two_column(viewport_width: f32) -> bool {
    viewport_width > TWO_COL_MIN_W
}

/// Which frame-rate segment is selected: the preset equal to `fps`, else (or when the user chose
/// Custom) the Custom segment, whose index is `FPS_PRESETS.len()`.
pub(super) fn fps_segment(fps: u32, custom: bool) -> usize {
    if custom {
        return FPS_PRESETS.len();
    }
    FPS_PRESETS.iter().position(|p| *p == fps).unwrap_or(FPS_PRESETS.len())
}

/// Where the ring file goes: its own folder, else the output folder (as typed), else the default.
pub(super) fn ring_dir_text(draft: &Draft, default_dir: &str) -> String {
    draft.settings.dvr.ring_dir.as_ref().map_or_else(
        || {
            let typed = draft.output_dir.trim();
            if typed.is_empty() { default_dir.to_owned() } else { typed.to_owned() }
        },
        |dir| dir.display().to_string(),
    )
}

/// Settings being edited. Free-text fields (paths, hotkeys) stay strings until saved.
#[derive(Clone, Debug)]
pub struct Draft {
    pub settings: Settings,
    pub output_dir: String,
    pub(super) save_clip: String,
    pub(super) toggle_recording: String,
    pub(super) screenshot: String,
    pub(super) bookmark: String,
    pub(super) push_to_talk: String,
    /// Path to `ffmpeg.exe` for the Editor; empty looks next to ZeroClip, then on `PATH`.
    pub(super) ffmpeg_path: String,
    /// Microphones Windows reports, re-listed every `MIC_POLL` while the screen is open.
    pub(super) mics: Vec<MicDevice>,
    pub(super) mics_listed: Instant,
    /// Displays Windows reports. Listed when the draft is made, and by the Refresh button.
    pub(super) monitors: Vec<MonitorInfo>,
    /// Whether the ring folder named here (as typed) is on a spinning disk. Probed when the folder
    /// changes, not on every frame.
    pub(super) ring_drive: Option<(String, bool)>,
    /// Problems from the last save attempt.
    pub problems: Vec<String>,
    /// The user picked "Custom" for the frame rate. UI state only; never saved.
    pub(super) fps_custom: bool,
}

impl Draft {
    pub fn from_settings(settings: &Settings) -> Self {
        let hotkeys = &settings.hotkeys;
        Self {
            settings: settings.clone(),
            output_dir: settings
                .recording
                .output_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            save_clip: hotkeys.save_clip.to_string(),
            toggle_recording: hotkeys.toggle_recording.to_string(),
            screenshot: hotkeys.screenshot.to_string(),
            bookmark: hotkeys.bookmark.to_string(),
            push_to_talk: hotkeys.push_to_talk.as_ref().map(Chord::to_string).unwrap_or_default(),
            ffmpeg_path: settings
                .editor
                .ffmpeg_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            mics: zc_audio::list_microphones(),
            mics_listed: Instant::now(),
            monitors: zc_video::capture::list_monitors(),
            ring_drive: None,
            problems: Vec::new(),
            fps_custom: false,
        }
    }

    /// The settings this draft describes, or everything wrong with it.
    pub fn build(&self) -> Result<Settings, Vec<String>> {
        let mut settings = self.settings.clone();
        let mut problems = Vec::new();

        let dir = self.output_dir.trim();
        settings.recording.output_dir = (!dir.is_empty()).then(|| PathBuf::from(dir));

        let ffmpeg = self.ffmpeg_path.trim();
        settings.editor.ffmpeg_path = (!ffmpeg.is_empty()).then(|| PathBuf::from(ffmpeg));

        let mut chord = |label: &str, text: &str| match text.parse::<Chord>() {
            Ok(chord) => Some(chord),
            Err(e) => {
                problems.push(format!("{label} hotkey: {e}."));
                None
            }
        };
        if let Some(c) = chord("Save clip", &self.save_clip) {
            settings.hotkeys.save_clip = c;
        }
        if let Some(c) = chord("Recording", &self.toggle_recording) {
            settings.hotkeys.toggle_recording = c;
        }
        if let Some(c) = chord("Screenshot", &self.screenshot) {
            settings.hotkeys.screenshot = c;
        }
        if let Some(c) = chord("Bookmark", &self.bookmark) {
            settings.hotkeys.bookmark = c;
        }
        settings.hotkeys.push_to_talk = if self.push_to_talk.trim().is_empty() {
            None
        } else {
            chord("Push-to-talk", &self.push_to_talk)
        };

        problems.extend(settings.problems());
        if problems.is_empty() { Ok(settings) } else { Err(problems) }
    }

    /// Whether saving would change anything.
    pub fn is_dirty(&self, saved: &Settings) -> bool {
        self.build().map_or(true, |settings| &settings != saved)
    }
}

/// The five configurable global hotkey slots on the Settings screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HotkeySlot {
    SaveClip,
    ToggleRecording,
    Screenshot,
    Bookmark,
    PushToTalk,
}

impl HotkeySlot {
    pub(super) const ALL: [Self; 5] =
        [Self::SaveClip, Self::ToggleRecording, Self::Screenshot, Self::Bookmark, Self::PushToTalk];

    pub(super) const fn index(self) -> usize {
        match self {
            Self::SaveClip => 0,
            Self::ToggleRecording => 1,
            Self::Screenshot => 2,
            Self::Bookmark => 3,
            Self::PushToTalk => 4,
        }
    }

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::SaveClip => "f-save",
            Self::ToggleRecording => "f-rec",
            Self::Screenshot => "f-shot",
            Self::Bookmark => "f-mark",
            Self::PushToTalk => "f-ptt",
        }
    }

    pub(super) const fn action_label(self) -> &'static str {
        match self {
            Self::SaveClip => "Save clip",
            Self::ToggleRecording => "Start or stop recording",
            Self::Screenshot => "Screenshot",
            Self::Bookmark => "Bookmark",
            Self::PushToTalk => "Push-to-talk",
        }
    }

    pub(super) const fn optional(self) -> bool {
        matches!(self, Self::PushToTalk)
    }

    pub(super) fn get(self, draft: &Draft) -> &str {
        match self {
            Self::SaveClip => &draft.save_clip,
            Self::ToggleRecording => &draft.toggle_recording,
            Self::Screenshot => &draft.screenshot,
            Self::Bookmark => &draft.bookmark,
            Self::PushToTalk => &draft.push_to_talk,
        }
    }

    pub(super) fn set(self, draft: &mut Draft, value: String) {
        match self {
            Self::SaveClip => draft.save_clip = value,
            Self::ToggleRecording => draft.toggle_recording = value,
            Self::Screenshot => draft.screenshot = value,
            Self::Bookmark => draft.bookmark = value,
            Self::PushToTalk => draft.push_to_talk = value,
        }
    }
}

/// Live duplicate-hotkey check over the current draft strings. Mirrors `Settings::problems()` so
/// conflicting bindings are surfaced immediately inside the Hotkeys card before clicking Save.
pub(super) fn duplicate_hotkeys(draft: &Draft) -> (Vec<String>, [bool; 5]) {
    let parsed: [Option<Chord>; 5] =
        HotkeySlot::ALL.map(|slot| slot.get(draft).trim().parse::<Chord>().ok());
    let mut warnings = Vec::new();
    let mut conflicting = [false; 5];
    for i in 0..HotkeySlot::ALL.len() {
        for j in (i + 1)..HotkeySlot::ALL.len() {
            if let (Some(a), Some(b)) = (&parsed[i], &parsed[j])
                && a == b
            {
                conflicting[i] = true;
                conflicting[j] = true;
                warnings.push(format!(
                    "{} and {} both use {a}.",
                    HotkeySlot::ALL[i].action_label(),
                    HotkeySlot::ALL[j].action_label(),
                ));
            }
        }
    }
    (warnings, conflicting)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_presets_select_themselves_everything_else_is_custom() {
        for (fps, seg) in [(30, 0), (60, 1), (120, 2), (144, 3), (1, 3), (240, 3)] {
            assert_eq!(fps_segment(fps, false), seg, "{fps}");
        }
        // Choosing Custom keeps the stepper open even on a preset value.
        assert_eq!(fps_segment(60, true), 3);
    }

    #[test]
    fn untouched_draft_is_clean() {
        let settings = Settings::default();
        let draft = Draft::from_settings(&settings);
        assert!(!draft.is_dirty(&settings));
        assert_eq!(draft.build(), Ok(settings));
    }

    #[test]
    fn bad_hotkeys_block_saving() {
        let mut draft = Draft::from_settings(&Settings::default());
        draft.save_clip = "Alt+Nope".to_owned();
        let problems = draft.build().unwrap_err();
        assert!(problems[0].starts_with("Save clip hotkey"), "{problems:?}");
    }

    #[test]
    fn empty_output_dir_means_default() {
        let mut draft = Draft::from_settings(&Settings::default());
        draft.output_dir = "  ".to_owned();
        assert_eq!(draft.build().unwrap().recording.output_dir, None);
        draft.output_dir = r"D:\Clips".to_owned();
        assert_eq!(draft.build().unwrap().recording.output_dir, Some(PathBuf::from(r"D:\Clips")));
    }

    #[test]
    fn settings_collapses_to_one_column_at_760px() {
        assert!(!is_two_column(760.0));
        assert!(!is_two_column(640.0));
        assert!(is_two_column(761.0));
        assert!(is_two_column(1280.0));
    }

    #[test]
    fn duplicate_hotkeys_flags_conflicts_live_before_save() {
        let mut draft = Draft::from_settings(&Settings::default());
        let (warnings, flags) = duplicate_hotkeys(&draft);
        assert!(warnings.is_empty());
        assert_eq!(flags, [false; 5]);

        // Order-independent duplicate between Save clip (Alt+F10) and Screenshot (f10+alt).
        draft.screenshot = "f10+alt".to_owned();
        let (warnings, flags) = duplicate_hotkeys(&draft);
        assert_eq!(warnings, vec!["Save clip and Screenshot both use Alt+F10."]);
        assert_eq!(flags, [true, false, true, false, false]);

        // Duplicate involving optional push-to-talk is also flagged; clearing removes it.
        draft.screenshot = "Alt+F1".to_owned();
        draft.push_to_talk = "Alt+F9".to_owned();
        let (warnings, flags) = duplicate_hotkeys(&draft);
        assert_eq!(warnings, vec!["Start or stop recording and Push-to-talk both use Alt+F9."]);
        assert_eq!(flags, [false, true, false, false, true]);

        draft.push_to_talk.clear();
        let (warnings, flags) = duplicate_hotkeys(&draft);
        assert!(warnings.is_empty());
        assert_eq!(flags, [false; 5]);
    }
}
