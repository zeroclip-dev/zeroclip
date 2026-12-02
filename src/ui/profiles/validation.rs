//! Pure validation, layout geometry, duration formatting, and DVR memory estimate helpers for
//! the Profiles screen.

use gpui::{AnyElement, IntoElement, ParentElement, Styled, div, px, rgb};
use zc_core::Hns;
use zc_core::auto_clip::AutoClips;
use zc_core::display::format_size;
use zc_core::profile::{GameProfile, ProfileSet, clamp_window_with_overhead, exe_name};
use zc_core::settings::DvrStorage;

use super::super::components::open_apps::same_exe;
use super::super::{dvr_ram_megabytes, dvr_ring_megabytes, human_duration, theme};
use crate::app::ZeroClipApp;

/// Widest the page content grows, so lines stay readable on ultrawide monitors.
pub(super) const PAGE_MAX_W: f32 = 1040.0;
/// Viewport width above which page horizontal padding expands from 16 px to 24 px (as Settings).
pub(super) const WIDE_MIN_W: f32 = 760.0;
/// Content width from which the list and the settings sit side by side.
pub(super) const SPLIT_MIN_W: f32 = 880.0;
/// Width of the games list when side by side.
pub(super) const LIST_W: f32 = 300.0;
/// Widest the settings column grows.
pub(super) const DETAIL_MAX_W: f32 = 720.0;
/// Widest the add-game popover grows.
pub(super) const PICKER_MAX_W: f32 = 360.0;

/// Buffer lengths offered as presets, in seconds.
pub(super) const PRESETS: [u32; 7] = [30, 60, 120, 300, 600, 900, 1_800];
pub(super) const MIN_CUSTOM_MINUTES: u32 = 1;
pub(super) const MAX_CUSTOM_MINUTES: u32 = 30;

/// Characters forbidden in Windows file names.
const INVALID_EXE_CHARS: &str = "<>:\"/\\|?*";

/// Validation outcome for a per-game executable name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExeValidation {
    /// Well-formed executable name ending in `.exe`.
    Valid,
    /// Non-empty and syntactically valid, but missing a `.exe` extension (advisory only).
    MissingExeExtension,
    /// Blank or whitespace-only (blocks saving).
    Empty,
    /// Contains path separators or characters Windows forbids in file names (blocks saving).
    InvalidChars,
    /// Repeats an earlier game row (1-based display index of the first match; blocks saving).
    Duplicate { first_row: usize },
}

/// Horizontal page padding for a window `viewport_w` px wide.
pub(super) fn page_pad(viewport_w: f32) -> f32 {
    if viewport_w > WIDE_MIN_W { 24.0 } else { 16.0 }
}

/// Width of the page content for a window `viewport_w` px wide.
pub(super) fn content_width(viewport_w: f32) -> f32 {
    (viewport_w - 2.0 * page_pad(viewport_w)).clamp(0.0, PAGE_MAX_W)
}

/// Whether the games list and the selected game's settings sit side by side (true) or the page
/// shows one at a time (false), for a page content `content_w` px wide.
pub(super) fn is_split(content_w: f32) -> bool {
    content_w >= SPLIT_MIN_W
}

/// Width of the add-game popover: its column's width, but never wider than [`PICKER_MAX_W`].
pub(super) fn picker_width(column_w: f32) -> f32 {
    column_w.min(PICKER_MAX_W)
}

/// Tallest the add-game popover grows in a window `viewport_h` px high; it scrolls beyond that.
pub(super) fn picker_max_h(viewport_h: f32) -> f32 {
    (viewport_h - 300.0).clamp(120.0, 420.0)
}

/// "30 sec", "5 min", "1 min 30 sec".
pub(super) fn duration_words(secs: u32) -> String {
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} sec"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} sec"),
    }
}

/// Validates a custom duration entered in minutes (`1..=30`) and returns seconds.
pub(super) fn parse_custom_minutes(raw: &str) -> Result<u32, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter 1\u{2013}30 minutes.");
    }
    let minutes = trimmed.parse::<u32>().map_err(|_| "Enter a whole number (1\u{2013}30).")?;
    if !(MIN_CUSTOM_MINUTES..=MAX_CUSTOM_MINUTES).contains(&minutes) {
        return Err("Enter a value between 1 and 30 min.");
    }
    Ok(minutes * 60)
}

/// Cleans pasted text for the executable name field: keeps the first line, strips any folder path
/// prefix, and trims surrounding whitespace.
pub(super) fn sanitize_pasted_exe(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or("").trim();
    let unquoted = first_line.trim_matches('"').trim();
    exe_name(unquoted).trim().to_owned()
}

/// Validates `profiles.games[game_idx].exe` against empty, illegal Windows characters, duplicate
/// entries above it, and missing `.exe` suffix.
pub(super) fn validate_game_exe(profiles: &ProfileSet, game_idx: usize) -> ExeValidation {
    let Some(game) = profiles.games.get(game_idx) else {
        return ExeValidation::Valid;
    };
    let trimmed = game.exe.trim();
    if trimmed.is_empty() {
        return ExeValidation::Empty;
    }
    if trimmed.chars().any(|c| c.is_control() || INVALID_EXE_CHARS.contains(c))
        || trimmed.ends_with('.')
    {
        return ExeValidation::InvalidChars;
    }
    if let Some(first) = profiles.games[..game_idx]
        .iter()
        .position(|earlier| !earlier.exe.trim().is_empty() && same_exe(earlier.exe.trim(), trimmed))
    {
        return ExeValidation::Duplicate { first_row: first + 1 };
    }
    if !trimmed.to_ascii_lowercase().ends_with(".exe") {
        return ExeValidation::MissingExeExtension;
    }
    ExeValidation::Valid
}

/// The sentence for a problem with a game's executable name, and whether it blocks saving.
pub(super) fn exe_problem(validation: ExeValidation) -> Option<(String, bool)> {
    match validation {
        ExeValidation::Valid => None,
        ExeValidation::MissingExeExtension => {
            Some(("Windows executables usually end in .exe.".to_owned(), false))
        }
        ExeValidation::Empty => {
            Some(("Enter an executable file name, such as cs2.exe.".to_owned(), true))
        }
        ExeValidation::InvalidChars => Some((
            "Remove invalid filename characters (< > : \" / \\ | ? *) or trailing dot.".to_owned(),
            true,
        )),
        ExeValidation::Duplicate { first_row } => Some((
            format!("Duplicate of profile {first_row} above \u{2014} rename or remove this row."),
            true,
        )),
    }
}

/// The executable name to add for `raw` (a file name or a pasted path), or why it can't be added.
pub(super) fn validate_new_exe(profiles: &ProfileSet, raw: &str) -> Result<String, String> {
    let exe = sanitize_pasted_exe(raw);
    let mut probe = profiles.clone();
    probe.games.push(GameProfile {
        exe: exe.clone(),
        buffer_secs: profiles.default.buffer_secs,
        session_recording: false,
        auto_clips: AutoClips::default(),
    });
    match validate_game_exe(&probe, probe.games.len() - 1) {
        ExeValidation::Duplicate { .. } => Err("That game is already in your list.".to_owned()),
        other => match exe_problem(other) {
            Some((message, true)) => Err(message),
            _ => Ok(exe),
        },
    }
}

/// Blocking validation errors across all per-game profiles, as sentences for the banner.
pub(super) fn blocking_profile_problems(profiles: &ProfileSet) -> Vec<String> {
    let mut problems = Vec::new();
    for (idx, game) in profiles.games.iter().enumerate() {
        let row = idx + 1;
        let name = game.exe.trim();
        match validate_game_exe(profiles, idx) {
            ExeValidation::Empty => {
                problems.push(format!("Game profile {row} needs an executable name."));
            }
            ExeValidation::InvalidChars => {
                problems.push(format!(
                    "\"{name}\" contains characters Windows doesn't allow in an executable name."
                ));
            }
            ExeValidation::Duplicate { first_row } => {
                problems.push(format!(
                    "\"{name}\" is already configured in profile {first_row}; remove or rename the duplicate."
                ));
            }
            ExeValidation::Valid | ExeValidation::MissingExeExtension => {}
        }
    }
    problems
}

/// Whether a list row called `name` (running `exe`) matches the search text.
pub(super) fn matches_query(name: &str, exe: &str, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    needle.is_empty()
        || name.to_lowercase().contains(&needle)
        || exe.to_lowercase().contains(&needle)
}

/// Whether the currently active game matches row `i` (0 = default fallback, 1.. = game override).
pub(super) fn is_active_profile(
    profiles: &ProfileSet,
    active_game: Option<&str>,
    i: usize,
) -> bool {
    let Some(active) = active_game.map(str::trim).filter(|g| !g.is_empty()) else {
        return false;
    };
    let matched_idx = profiles.games.iter().position(|g| {
        let trimmed = g.exe.trim();
        !trimmed.is_empty() && same_exe(trimmed, active)
    });
    match matched_idx {
        Some(idx) => i == idx + 1,
        None => i == 0,
    }
}

/// One or two letters standing in for a game's icon until it has one: the first letters of the
/// first two words, or the first two letters of a single word.
pub(super) fn initials(name: &str) -> String {
    let words: Vec<&str> =
        name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let mut letters: Vec<char> = match words.as_slice() {
        [] => return "?".to_owned(),
        [one] => one.chars().take(2).collect(),
        [first, second, ..] => first.chars().take(1).chain(second.chars().take(1)).collect(),
    };
    letters[0] = letters[0].to_ascii_uppercase();
    letters.into_iter().collect()
}

/// Row 0 is the default profile; rows 1.. are `games[i - 1]`.
pub(super) fn profile_mut(profiles: &mut ProfileSet, i: usize) -> &mut GameProfile {
    if i == 0 { &mut profiles.default } else { &mut profiles.games[i - 1] }
}

pub(super) fn set_secs(app: &mut ZeroClipApp, i: usize, secs: u32) {
    profile_mut(&mut app.draft.settings.profiles, i).buffer_secs = secs;
}

#[allow(clippy::too_many_arguments)]
pub(super) fn memory_note(
    secs: u32,
    dvr_enabled: bool,
    storage: DvrStorage,
    keyframe_interval: Hns,
    max_kbps: u32,
    audio_kbps: u32,
    audio_tracks: usize,
    ceiling_mib: u32,
) -> AnyElement {
    if !dvr_enabled {
        return theme::caption("Rolling DVR buffer is off in Settings").into_any_element();
    }
    if storage == DvrStorage::Disk {
        let mb = dvr_ring_megabytes(secs, keyframe_interval, max_kbps, audio_kbps, audio_tracks);
        return theme::caption(format!("About {} on disk", format_size(mb * 1_000_000)))
            .into_any_element();
    }
    let mb = dvr_ram_megabytes(secs, keyframe_interval, max_kbps, audio_kbps, audio_tracks);
    let ceiling_bytes = u64::from(ceiling_mib) * 1_048_576;
    let ceiling_mb = ceiling_bytes / 1_000_000;
    let clamped = clamp_window_with_overhead(
        Hns::from_secs(i64::from(secs)),
        keyframe_interval,
        u64::from(max_kbps) * 1_000,
        u64::from(audio_kbps) * 1_000,
        audio_tracks,
        ceiling_bytes,
    );
    if clamped.clamped {
        div()
            .px_2()
            .py(px(3.))
            .rounded(px(theme::RADIUS_SM))
            .bg(rgb(theme::WARN_SOFT))
            .border_1()
            .border_color(rgb(theme::WARN_BORDER))
            .text_size(px(theme::TEXT_CAPTION))
            .line_height(px(17.))
            .text_color(rgb(theme::WARN))
            .child(format!(
                "~{mb} MB exceeds the {ceiling_mb} MB RAM limit \u{2014} shortened to {}",
                human_duration(clamped.window)
            ))
            .into_any_element()
    } else {
        theme::caption(format!("About {} of RAM", format_size(mb * 1_000_000))).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(exe: &str) -> GameProfile {
        GameProfile {
            exe: exe.to_owned(),
            buffer_secs: 60,
            session_recording: false,
            auto_clips: AutoClips::default(),
        }
    }

    fn set_with(exes: &[&str]) -> ProfileSet {
        ProfileSet {
            default: GameProfile {
                exe: "*".into(),
                buffer_secs: 60,
                session_recording: false,
                auto_clips: AutoClips::default(),
            },
            games: exes.iter().map(|e| profile(e)).collect(),
        }
    }

    #[test]
    fn layout_splits_from_880_px_of_content_and_never_below_the_minimum_window() {
        // The minimum window is 760 px wide: one column.
        assert!(!is_split(content_width(760.0)));
        assert!(!is_split(content_width(900.0)));
        // 880 px of content (+ 2 x 24 px padding) is the first split width.
        assert!(!is_split(content_width(927.0)));
        assert!(is_split(content_width(928.0)));
        assert!(is_split(content_width(1280.0)));
        // Ultrawide: the content stops growing, the layout stays split.
        assert_eq!(content_width(2560.0), PAGE_MAX_W);
        assert!(is_split(content_width(2560.0)));
        // Never negative, whatever the window reports.
        assert_eq!(content_width(10.0), 0.0);
    }

    #[test]
    fn popover_stays_inside_its_column_and_the_window() {
        assert_eq!(picker_width(LIST_W - 16.0), LIST_W - 16.0);
        assert_eq!(picker_width(728.0), PICKER_MAX_W);
        // The 500 px high minimum window leaves room for the popover under the Add button.
        assert_eq!(picker_max_h(500.0), 200.0);
        assert_eq!(picker_max_h(2000.0), 420.0);
        assert_eq!(picker_max_h(100.0), 120.0);
    }

    #[test]
    fn durations_read_as_words() {
        assert_eq!(duration_words(30), "30 sec");
        assert_eq!(duration_words(60), "1 min");
        assert_eq!(duration_words(300), "5 min");
        assert_eq!(duration_words(90), "1 min 30 sec");
    }

    #[test]
    fn custom_minutes_validation_enforces_range() {
        assert_eq!(parse_custom_minutes("5"), Ok(300));
        assert_eq!(parse_custom_minutes(" 1 "), Ok(60));
        assert_eq!(parse_custom_minutes("30"), Ok(1_800));
        assert!(parse_custom_minutes("").is_err());
        assert!(parse_custom_minutes("0").is_err());
        assert!(parse_custom_minutes("31").is_err());
        assert!(parse_custom_minutes("abc").is_err());
    }

    #[test]
    fn pasted_exe_strips_paths_quotes_and_newlines() {
        assert_eq!(sanitize_pasted_exe(r#"  "C:\Program Files\Steam\cs2.exe"  "#), "cs2.exe");
        assert_eq!(
            sanitize_pasted_exe("D:/Games/League of Legends.exe\nother"),
            "League of Legends.exe"
        );
        assert_eq!(sanitize_pasted_exe("  valorant.exe "), "valorant.exe");
    }

    #[test]
    fn exe_validation_catches_empty_illegal_duplicates_and_missing_extension() {
        let profiles = set_with(&[
            "cs2.exe",
            "League of Legends.exe",
            "CS2.EXE ",
            "   ",
            "bad/path.exe",
            "bad?.exe",
            "trailing.",
            "valorant",
        ]);
        assert_eq!(validate_game_exe(&profiles, 0), ExeValidation::Valid);
        assert_eq!(validate_game_exe(&profiles, 1), ExeValidation::Valid);
        assert_eq!(validate_game_exe(&profiles, 2), ExeValidation::Duplicate { first_row: 1 });
        assert_eq!(validate_game_exe(&profiles, 3), ExeValidation::Empty);
        assert_eq!(validate_game_exe(&profiles, 4), ExeValidation::InvalidChars);
        assert_eq!(validate_game_exe(&profiles, 5), ExeValidation::InvalidChars);
        assert_eq!(validate_game_exe(&profiles, 6), ExeValidation::InvalidChars);
        assert_eq!(validate_game_exe(&profiles, 7), ExeValidation::MissingExeExtension);

        // Missing `.exe` is advisory only; empty, illegal chars, and duplicates block saving.
        let problems = blocking_profile_problems(&profiles);
        assert_eq!(problems.len(), 5, "{problems:#?}");
    }

    #[test]
    fn a_new_game_is_checked_before_it_is_added() {
        let profiles = set_with(&["cs2.exe"]);
        assert_eq!(
            validate_new_exe(&profiles, r"C:\Games\Valorant.exe"),
            Ok("Valorant.exe".into())
        );
        // No .exe is only advisory.
        assert_eq!(validate_new_exe(&profiles, "valorant"), Ok("valorant".into()));
        assert!(validate_new_exe(&profiles, "  ").is_err());
        assert!(validate_new_exe(&profiles, "bad?.exe").is_err());
        assert!(validate_new_exe(&profiles, "CS2.EXE").is_err());
    }

    #[test]
    fn search_matches_name_or_file_name_ignoring_case() {
        assert!(matches_query("Counter-Strike 2", "cs2.exe", ""));
        assert!(matches_query("Counter-Strike 2", "cs2.exe", "  strike "));
        assert!(matches_query("Counter-Strike 2", "cs2.exe", "CS2"));
        assert!(!matches_query("Counter-Strike 2", "cs2.exe", "apex"));
    }

    #[test]
    fn initials_use_two_words_or_two_letters() {
        assert_eq!(initials("Counter-Strike 2"), "CS");
        assert_eq!(initials("Apex Legends"), "AL");
        assert_eq!(initials("valorant"), "Va");
        assert_eq!(initials("---"), "?");
    }

    #[test]
    fn active_profile_matches_first_override_or_falls_back_to_default() {
        let profiles = set_with(&["cs2.exe", "RainbowSix.exe"]);
        assert!(!is_active_profile(&profiles, None, 0));
        assert!(is_active_profile(&profiles, Some("notepad.exe"), 0));
        assert!(!is_active_profile(&profiles, Some("notepad.exe"), 1));
        assert!(!is_active_profile(&profiles, Some(r"C:\Games\CS2.EXE"), 0));
        assert!(is_active_profile(&profiles, Some(r"C:\Games\CS2.EXE"), 1));
        assert!(!is_active_profile(&profiles, Some(r"C:\Games\CS2.EXE"), 2));
    }
}
