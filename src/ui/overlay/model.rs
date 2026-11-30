//! The pure parts of the toast overlay: what a toast says, where it sits and how long it lives.
//! No GPUI and no Win32 here, so these run in CI.

use std::time::Duration;

use zc_core::Hns;

use crate::ui::human_duration;
use crate::ui::theme;

/// Time at full opacity, after the fade-in and before the fade-out.
pub const HOLD: Duration = Duration::from_millis(2_600);
/// Time at full opacity for a share result.
pub const SHARE_HOLD: Duration = Duration::from_millis(6_000);
/// Fade-in and fade-out each. Hold + two fades is about 3 s on screen.
pub const FADE: Duration = Duration::from_millis(200);

/// The events the overlay reports. Each variant carries only what its text needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToastKind {
    /// The save hotkey was pressed; the clip is being written.
    Saving,
    /// A DVR clip was written; `length` is the real length of that clip. `event` names the
    /// in-game event that made it an auto clip.
    ClipSaved { length: Hns, event: Option<String> },
    /// A manual or session recording started.
    RecordingStarted,
    /// A manual or session recording finished; `length` is how long it ran.
    RecordingStopped { length: Hns },
    /// A screenshot was written.
    ScreenshotTaken,
    /// A moment of the running recording was marked, `at` into it.
    Bookmarked { at: Hns },
    /// A tracked game session is active with its DVR buffer window.
    GameReady { game: String, window: Hns },
    /// A clip is uploading for a share link; `name` is the file name.
    Sharing { name: String },
    /// The share link was copied to the clipboard.
    ShareCopied { url: String },
    /// The share upload failed; `reason` says why.
    ShareFailed { reason: String },
}

impl ToastKind {
    /// Share toasts answer a click, so they show even with the toast setting off.
    pub fn is_share(&self) -> bool {
        matches!(self, Self::Sharing { .. } | Self::ShareCopied { .. } | Self::ShareFailed { .. })
    }

    /// How long the card stays at full opacity. Share results outlast the usual toast so the
    /// link can be read.
    pub fn hold(&self) -> Duration {
        match self {
            Self::ShareCopied { .. } | Self::ShareFailed { .. } => SHARE_HOLD,
            _ => HOLD,
        }
    }
}

/// The two lines on a card. `detail` is optional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastText {
    pub title: String,
    pub detail: Option<String>,
}

/// Strips a trailing `.exe` suffix case-insensitively and trims surrounding whitespace.
fn clean_game_name(name: &str) -> &str {
    let trimmed = name.trim();
    let suffix_start = trimmed.len().saturating_sub(4);
    if trimmed.get(suffix_start..).is_some_and(|s| s.eq_ignore_ascii_case(".exe")) {
        &trimmed[..suffix_start]
    } else {
        trimmed
    }
}

/// What the card says.
pub fn toast_text(kind: &ToastKind) -> ToastText {
    match kind {
        ToastKind::Saving => ToastText { title: "Saving clip…".into(), detail: None },
        ToastKind::ClipSaved { length, event: Some(event) } => ToastText {
            title: format!("Auto \u{b7} {event}"),
            detail: Some(format!("{} saved to Clips", human_duration(*length))),
        },
        ToastKind::ClipSaved { length, event: None } => ToastText {
            title: format!("Clipped last {}", human_duration(*length)),
            detail: Some("Saved to Clips".into()),
        },
        ToastKind::RecordingStarted => {
            ToastText { title: "Recording started".into(), detail: None }
        }
        ToastKind::RecordingStopped { length } => ToastText {
            title: "Recording stopped".into(),
            detail: Some(format!("{} recorded", human_duration(*length))),
        },
        ToastKind::ScreenshotTaken => ToastText { title: "Screenshot saved".into(), detail: None },
        ToastKind::Bookmarked { at } => ToastText {
            title: "Bookmarked".into(),
            detail: Some(format!("{} into the recording", human_duration(*at))),
        },
        ToastKind::GameReady { game, window } => ToastText {
            title: format!("Clipping {}", clean_game_name(game)),
            detail: Some(format!("Last {} buffered", human_duration(*window))),
        },
        ToastKind::Sharing { name } => ToastText {
            title: "Uploading clip".into(),
            detail: Some(format!("{name} · link lasts 3 days")),
        },
        ToastKind::ShareCopied { url } => {
            ToastText { title: "Link copied".into(), detail: Some(url.clone()) }
        }
        ToastKind::ShareFailed { reason } => {
            ToastText { title: "Couldn't share".into(), detail: Some(reason.clone()) }
        }
    }
}

/// The colour of the status dot. Red marks recording, as it does in the top bar.
pub fn accent(kind: &ToastKind) -> u32 {
    match kind {
        ToastKind::Saving
        | ToastKind::ClipSaved { .. }
        | ToastKind::GameReady { .. }
        | ToastKind::Sharing { .. }
        | ToastKind::ShareCopied { .. } => theme::BRAND,
        ToastKind::ShareFailed { .. } => theme::DANGER,
        ToastKind::RecordingStarted => theme::DANGER,
        ToastKind::RecordingStopped { .. } => theme::MUTED_FG,
        ToastKind::ScreenshotTaken => theme::FG,
        ToastKind::Bookmarked { .. } => theme::WARN,
    }
}

/// The 1 px hairline border around the floating toast card, subtly tinted for active states.
pub fn border(kind: &ToastKind) -> u32 {
    match kind {
        ToastKind::Saving
        | ToastKind::ClipSaved { .. }
        | ToastKind::GameReady { .. }
        | ToastKind::Sharing { .. }
        | ToastKind::ShareCopied { .. } => theme::BRAND_BORDER,
        ToastKind::ShareFailed { .. } => theme::DANGER_BORDER,
        ToastKind::RecordingStarted => theme::DANGER_BORDER,
        ToastKind::Bookmarked { .. } => theme::WARN_BORDER,
        ToastKind::RecordingStopped { .. } | ToastKind::ScreenshotTaken => theme::BORDER_STRONG,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_text_names_the_real_length() {
        let text =
            toast_text(&ToastKind::ClipSaved { length: Hns::from_secs(20 * 60), event: None });
        assert_eq!(text.title, "Clipped last 20 min");
        let short = toast_text(&ToastKind::ClipSaved { length: Hns::from_secs(45), event: None });
        assert_eq!(short.title, "Clipped last 45 s");
    }

    #[test]
    fn an_auto_clip_toast_names_the_event() {
        let text = toast_text(&ToastKind::ClipSaved {
            length: Hns::from_secs(20),
            event: Some("Ace".into()),
        });
        assert_eq!(text.title, "Auto \u{b7} Ace");
        assert_eq!(text.detail.as_deref(), Some("20 s saved to Clips"));
    }

    #[test]
    fn each_event_has_its_own_text() {
        assert_eq!(toast_text(&ToastKind::Saving).title, "Saving clip…");
        assert_eq!(toast_text(&ToastKind::RecordingStarted).title, "Recording started");
        let stopped = toast_text(&ToastKind::RecordingStopped { length: Hns::from_secs(90) });
        assert_eq!(stopped.title, "Recording stopped");
        assert_eq!(stopped.detail.as_deref(), Some("1 min 30 s recorded"));
        assert_eq!(toast_text(&ToastKind::ScreenshotTaken).title, "Screenshot saved");
    }

    #[test]
    fn share_toasts_say_what_happened() {
        let up = toast_text(&ToastKind::Sharing { name: "a.mp4".into() });
        assert_eq!(up.title, "Uploading clip");
        assert_eq!(up.detail.as_deref(), Some("a.mp4 · link lasts 3 days"));
        let done = ToastKind::ShareCopied { url: "https://x/y".into() };
        assert_eq!(toast_text(&done).detail.as_deref(), Some("https://x/y"));
        assert!(done.is_share() && done.hold() == SHARE_HOLD);
        assert!(!ToastKind::Saving.is_share());
    }

    #[test]
    fn game_ready_strips_exe_and_formats_buffer_window() {
        let lower = ToastKind::GameReady {
            game: "Valorant-Win64-Shipping.exe".into(),
            window: Hns::from_secs(120),
        };
        let text = toast_text(&lower);
        assert_eq!(text.title, "Clipping Valorant-Win64-Shipping");
        assert_eq!(text.detail.as_deref(), Some("Last 2 min buffered"));
        assert_eq!(accent(&lower), theme::BRAND);
        assert_eq!(border(&lower), theme::BRAND_BORDER);

        let upper = ToastKind::GameReady { game: "HADES2.EXE".into(), window: Hns::from_secs(45) };
        let upper_text = toast_text(&upper);
        assert_eq!(upper_text.title, "Clipping HADES2");
        assert_eq!(upper_text.detail.as_deref(), Some("Last 45 s buffered"));

        let no_ext = ToastKind::GameReady { game: "Minecraft".into(), window: Hns::from_secs(30) };
        assert_eq!(toast_text(&no_ext).title, "Clipping Minecraft");
    }

    #[test]
    fn toast_lives_about_three_seconds() {
        assert_eq!(HOLD + FADE * 2, Duration::from_secs(3));
    }

    #[test]
    fn border_matches_semantic_state() {
        assert_eq!(border(&ToastKind::Saving), theme::BRAND_BORDER);
        assert_eq!(
            border(&ToastKind::ClipSaved { length: Hns::from_secs(30), event: None }),
            theme::BRAND_BORDER
        );
        assert_eq!(border(&ToastKind::RecordingStarted), theme::DANGER_BORDER);
        assert_eq!(border(&ToastKind::Bookmarked { at: Hns::from_secs(10) }), theme::WARN_BORDER);
        assert_eq!(
            border(&ToastKind::RecordingStopped { length: Hns::from_secs(30) }),
            theme::BORDER_STRONG
        );
        assert_eq!(border(&ToastKind::ScreenshotTaken), theme::BORDER_STRONG);
    }
}
