//! The Profiles screen. Two tabs: "Games" (a list of games on the left, the selected game's
//! settings on the right) and "Extra audio tracks" (apps that get their own audio track in every
//! clip). Edits go to `app.draft` and are written to disk a moment after the last change, with no
//! save button.
//!
//! Sizes: at 880 px of content width or more the list and the settings sit side by side; below that
//! the page shows one of them at a time, with a back button on the settings. See [`is_split`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{collections::HashMap, collections::HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ObjectFit, ParentElement, PathPromptOptions, Render, Role, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, WeakEntity, Window, div, img, px, rgb,
    transparent_black,
};
use zc_core::Hns;
use zc_core::auto_clip::{AutoClips, AutoGame, CS2_CFG_FILE, cs2_cfg, new_token};
use zc_core::display::format_size;
use zc_core::game_name::clean_exe_name;
use zc_core::profile::{GameProfile, ProfileSet, clamp_window, exe_name};
use zc_core::settings::{AppTrack, AutoClipSettings, DvrStorage, MAX_APP_TRACKS};

use super::components::button::{
    button_danger, button_ghost, button_ghost_icon, button_icon, button_primary_icon,
};
use super::components::exe_icon;
use super::components::open_apps::{
    has_live_track, live_tracks, same_exe, set_audio_track, set_game_profile, track_slot_free,
};
use super::components::segmented::segmented;
use super::components::text_field::text_field;
use super::components::toggle::toggle;
use super::theme;
use super::{clock, dvr_megabytes, dvr_ring_megabytes, effective_ceiling, human_duration};
use crate::app::ZeroClipApp;

/// Widest the page content grows, so lines stay readable on ultrawide monitors.
const PAGE_MAX_W: f32 = 1040.0;
/// Viewport width above which page horizontal padding expands from 16 px to 24 px (as Settings).
const WIDE_MIN_W: f32 = 760.0;
/// Content width from which the list and the settings sit side by side.
const SPLIT_MIN_W: f32 = 880.0;
/// Width of the games list when side by side.
const LIST_W: f32 = 300.0;
/// Widest the settings column grows.
const DETAIL_MAX_W: f32 = 720.0;
/// Widest the add-game popover grows.
const PICKER_MAX_W: f32 = 360.0;
/// How long after the last edit the profiles are written to disk.
const AUTOSAVE_DELAY: Duration = Duration::from_millis(600);

/// Buffer lengths offered as presets, in seconds.
const PRESETS: [u32; 7] = [30, 60, 120, 300, 600, 900, 1_800];
const MIN_CUSTOM_MINUTES: u32 = 1;
const MAX_CUSTOM_MINUTES: u32 = 30;

/// Characters forbidden in Windows file names.
const INVALID_EXE_CHARS: &str = "<>:\"/\\|?*";

/// Validation outcome for a per-game executable name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExeValidation {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Games,
    Tracks,
}

/// Which "pick a running app" popover is open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Picker {
    Game,
    Track,
}

/// Everything the page reads from the app, copied once per frame so the app isn't borrowed while
/// the listeners are built.
struct Snapshot {
    profiles: ProfileSet,
    tracks: Vec<AppTrack>,
    max_kbps: u32,
    audio_kbps: u32,
    dvr_enabled: bool,
    dvr_storage: DvrStorage,
    ceiling_mib: u32,
    icons_dir: PathBuf,
    active_game: Option<String>,
    auto: AutoClipSettings,
    /// `(exe, window title)` of the windows open now; only filled while something shows them.
    open: Vec<(String, String)>,
}

/// One entry of the games list (row 0 is "All other games", rows 1.. are `games[i - 1]`).
struct RowData {
    i: usize,
    name: String,
    exe: String,
    secs: u32,
    active: bool,
    icon: Option<PathBuf>,
    /// Auto clips are on for this game.
    auto: bool,
}

/// The Profiles screen.
pub struct ProfilesView {
    app: WeakEntity<ZeroClipApp>,
    tab: Tab,
    /// The selected list row (0 = "All other games", 1.. = `games[sel - 1]`).
    sel: usize,
    /// Narrow layout only: show the selected game's settings instead of the list.
    show_detail: bool,
    search: String,
    search_focus: FocusHandle,
    picker: Option<Picker>,
    /// Text typed into the add-game popover.
    manual: String,
    manual_error: Option<String>,
    manual_focus: FocusHandle,
    /// The selected game's executable name is being edited.
    editing_exe: bool,
    exe_focus: FocusHandle,
    /// Minutes typed into the Custom field, and whether the field is showing.
    custom: String,
    custom_open: bool,
    custom_error: Option<&'static str>,
    custom_focus: FocusHandle,
    /// Which row `custom` / `custom_open` belong to; reset when the selection moves.
    custom_for: Option<usize>,
    confirm_remove: bool,
    confirm_cancel_focus: FocusHandle,
    remove_focus: FocusHandle,
    /// Counts edits, so only the newest one's timer saves.
    save_gen: u64,
    /// When each executable's icon was last looked for, so a game that isn't running isn't
    /// searched for on every frame.
    icon_tried: HashMap<String, Instant>,
    /// Cached icon PNG paths confirmed present on disk.
    icon_ready: HashSet<PathBuf>,
    /// Executables currently being probed/captured in the background.
    icon_in_flight: HashSet<String>,
    /// Looked-up game titles by lower-case exe name; `None` while the lookup runs or found nothing.
    titles: HashMap<String, Option<String>>,
    /// Where CS2 keeps its config files, and whether ZeroClip's is there. `None` until looked up.
    cs2: Option<Cs2Setup>,
    cs2_looking: bool,
    /// CS2 was just set up: it must restart to read the file.
    cs2_restart: bool,
    cs2_error: Option<String>,
    nick_focus: FocusHandle,
}

/// What the CS2 lookup found.
struct Cs2Setup {
    /// CS2's `game/csgo/cfg` folder, if CS2 is installed.
    dir: Option<PathBuf>,
    /// ZeroClip's config file is in it.
    present: bool,
}

impl ProfilesView {
    /// Creates a new Profiles screen bound to `app`.
    pub fn new(app: WeakEntity<ZeroClipApp>, cx: &mut Context<Self>) -> Self {
        Self {
            app,
            tab: Tab::Games,
            sel: 0,
            show_detail: false,
            search: String::new(),
            search_focus: cx.focus_handle(),
            picker: None,
            manual: String::new(),
            manual_error: None,
            manual_focus: cx.focus_handle(),
            editing_exe: false,
            exe_focus: cx.focus_handle(),
            custom: String::new(),
            custom_open: false,
            custom_error: None,
            custom_focus: cx.focus_handle(),
            custom_for: None,
            confirm_remove: false,
            confirm_cancel_focus: cx.focus_handle(),
            remove_focus: cx.focus_handle(),
            save_gen: 0,
            icon_tried: HashMap::new(),
            icon_ready: HashSet::new(),
            icon_in_flight: HashSet::new(),
            titles: HashMap::new(),
            cs2: None,
            cs2_looking: false,
            cs2_restart: false,
            cs2_error: None,
            nick_focus: cx.focus_handle(),
        }
    }

    /// Runs `f` on the app (where the draft lives) and repaints it and this screen.
    fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut ZeroClipApp)) {
        self.app
            .update(cx, |app, cx| {
                f(app);
                cx.notify();
            })
            .ok();
        self.save_soon(cx);
        cx.notify();
    }

    /// A readable name for `exe`: the Steam or Epic title once found, meanwhile the cleaned file
    /// name. The lookup runs once per exe, off the UI thread, and the page repaints when it lands.
    fn game_title(&mut self, exe: &str, cx: &mut Context<Self>) -> String {
        if exe.trim().is_empty() {
            return "New game".to_owned();
        }
        let key = exe_name(exe).to_ascii_lowercase();
        if let Some(found) = self.titles.get(&key) {
            return found.clone().unwrap_or_else(|| clean_exe_name(exe));
        }
        self.titles.insert(key.clone(), None);
        let Some(cache_file) =
            self.app.upgrade().map(|app| app.read(cx).paths.game_names_file.clone())
        else {
            return clean_exe_name(exe);
        };
        let job = exe.to_owned();
        cx.spawn(async move |this, cx| {
            let title = cx
                .background_executor()
                .spawn(async move { crate::game_names::lookup(&cache_file, &job) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.titles.insert(key, title);
                cx.notify();
            });
        })
        .detach();
        clean_exe_name(exe)
    }

    /// The cached icon of `exe` once it exists on disk. While it doesn't, looks for it in the
    /// background (at most every few seconds) and repaints when it lands.
    fn icon_file(
        &mut self,
        exe: &str,
        icons_dir: &Path,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        let file = exe_icon::cached(icons_dir, exe)?;
        if self.icon_ready.contains(&file) {
            return Some(file);
        }
        let exe_key = exe.to_owned();
        let due =
            self.icon_tried.get(&exe_key).is_none_or(|t| t.elapsed() > Duration::from_secs(3));
        if due && !self.icon_in_flight.contains(&exe_key) {
            self.icon_in_flight.insert(exe_key.clone());
            self.icon_tried.insert(exe_key.clone(), Instant::now());
            let dir = icons_dir.to_path_buf();
            let ready_path = file.clone();
            cx.spawn(async move |this, cx| {
                let exe_for_bg = exe_key.clone();
                let ok = cx
                    .background_executor()
                    .spawn(
                        async move { ready_path.is_file() || exe_icon::capture(&dir, &exe_for_bg) },
                    )
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.icon_in_flight.remove(&exe_key);
                    if ok {
                        this.icon_ready.insert(file);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        None
    }

    /// Writes the profiles once edits have stopped for [`AUTOSAVE_DELAY`], so typing a name is one
    /// write. Rows with problems are held back until they are fixed.
    fn save_soon(&mut self, cx: &mut Context<Self>) {
        self.save_gen += 1;
        let gen_now = self.save_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if this.save_gen != gen_now {
                    return;
                }
                if let Some(app) = this.app.upgrade() {
                    app.update(cx, |app, cx| {
                        if blocking_profile_problems(&app.draft.settings.profiles).is_empty() {
                            app.save_profiles();
                            cx.notify();
                        }
                    });
                }
            });
        })
        .detach();
    }

    /// Moves the selection to list row `i` and drops everything that belonged to the old one.
    fn select(&mut self, i: usize, cx: &mut Context<Self>) {
        self.sel = i;
        self.show_detail = true;
        self.picker = None;
        self.editing_exe = false;
        self.confirm_remove = false;
        self.custom_for = None;
        cx.notify();
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.picker = None;
        self.editing_exe = false;
        self.confirm_remove = false;
        if tab == Tab::Tracks {
            self.refresh_open_apps(cx);
        }
        cx.notify();
    }

    fn refresh_open_apps(&mut self, cx: &mut Context<Self>) {
        self.app.update(cx, |app, _| app.open_apps.refresh()).ok();
    }

    fn toggle_picker(&mut self, kind: Picker, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker == Some(kind) {
            self.picker = None;
        } else {
            self.picker = Some(kind);
            self.manual.clear();
            self.manual_error = None;
            self.refresh_open_apps(cx);
            window.blur(cx);
        }
        cx.notify();
    }

    /// Adds `raw` (a file name or a pasted path) as a new game and selects it, or says why not.
    fn add_game(&mut self, raw: &str, cx: &mut Context<Self>) {
        let Some(profiles) =
            self.app.upgrade().map(|app| app.read(cx).draft.settings.profiles.clone())
        else {
            return;
        };
        match validate_new_exe(&profiles, raw) {
            Err(message) => {
                self.manual_error = Some(message);
                cx.notify();
            }
            Ok(exe) => {
                self.edit(cx, |app| set_game_profile(&mut app.draft.settings.profiles, &exe, true));
                let index = self.app.upgrade().and_then(|app| {
                    app.read(cx)
                        .draft
                        .settings
                        .profiles
                        .games
                        .iter()
                        .position(|g| same_exe(&g.exe, &exe))
                });
                self.manual.clear();
                self.manual_error = None;
                self.search.clear();
                self.select(index.map_or(0, |i| i + 1), cx);
            }
        }
    }

    /// Opens the system file picker and adds the chosen program. GPUI runs the dialog off the event
    /// handler; a blocking `IFileOpenDialog::Show` inside a click handler re-enters GPUI's window
    /// while it is borrowed and aborts the app (see `app::pick_folder`).
    fn browse_for_exe(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select game program".into()),
        });
        cx.spawn(async move |this, cx| match chosen.await {
            Ok(Ok(Some(mut paths))) => {
                if let Some(path) = paths.pop() {
                    let _ = this.update(cx, |this, cx| {
                        this.add_game(&path.to_string_lossy(), cx);
                    });
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "file picker failed"),
            _ => {}
        })
        .detach();
    }

    fn begin_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_remove = true;
        // Focus Cancel by default so a stray Enter cannot accidentally delete a profile.
        window.focus(&self.confirm_cancel_focus, cx);
        cx.notify();
    }

    fn cancel_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_remove {
            self.confirm_remove = false;
            window.focus(&self.remove_focus, cx);
            cx.notify();
        }
    }

    fn confirm_remove_game(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.sel.checked_sub(1) else { return };
        self.select(0, cx);
        self.show_detail = false;
        self.edit(cx, |app| {
            let games = &mut app.draft.settings.profiles.games;
            if index < games.len() {
                games.remove(index);
            }
        });
    }

    /// Makes the Custom field's state belong to the selected row.
    fn sync_custom(&mut self, secs: u32) {
        if self.custom_for != Some(self.sel) {
            self.custom_for = Some(self.sel);
            self.custom_open = !PRESETS.contains(&secs);
            self.custom =
                if secs.is_multiple_of(60) { (secs / 60).to_string() } else { String::new() };
            self.custom_error = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Horizontal page padding for a window `viewport_w` px wide.
fn page_pad(viewport_w: f32) -> f32 {
    if viewport_w > WIDE_MIN_W { 24.0 } else { 16.0 }
}

/// Width of the page content for a window `viewport_w` px wide.
fn content_width(viewport_w: f32) -> f32 {
    (viewport_w - 2.0 * page_pad(viewport_w)).clamp(0.0, PAGE_MAX_W)
}

/// Whether the games list and the selected game's settings sit side by side (true) or the page
/// shows one at a time (false), for a page content `content_w` px wide.
fn is_split(content_w: f32) -> bool {
    content_w >= SPLIT_MIN_W
}

/// Width of the add-game popover: its column's width, but never wider than [`PICKER_MAX_W`].
fn picker_width(column_w: f32) -> f32 {
    column_w.min(PICKER_MAX_W)
}

/// Tallest the add-game popover grows in a window `viewport_h` px high; it scrolls beyond that.
fn picker_max_h(viewport_h: f32) -> f32 {
    (viewport_h - 300.0).clamp(120.0, 420.0)
}

/// "30 sec", "5 min", "1 min 30 sec".
fn duration_words(secs: u32) -> String {
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} sec"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} sec"),
    }
}

/// Validates a custom duration entered in minutes (`1..=30`) and returns seconds.
fn parse_custom_minutes(raw: &str) -> Result<u32, &'static str> {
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
fn sanitize_pasted_exe(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or("").trim();
    let unquoted = first_line.trim_matches('"').trim();
    exe_name(unquoted).trim().to_owned()
}

/// Validates `profiles.games[game_idx].exe` against empty, illegal Windows characters, duplicate
/// entries above it, and missing `.exe` suffix.
fn validate_game_exe(profiles: &ProfileSet, game_idx: usize) -> ExeValidation {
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
fn exe_problem(validation: ExeValidation) -> Option<(String, bool)> {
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
fn validate_new_exe(profiles: &ProfileSet, raw: &str) -> Result<String, String> {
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
fn blocking_profile_problems(profiles: &ProfileSet) -> Vec<String> {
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
fn matches_query(name: &str, exe: &str, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    needle.is_empty()
        || name.to_lowercase().contains(&needle)
        || exe.to_lowercase().contains(&needle)
}

/// Whether the currently active game matches row `i` (0 = default fallback, 1.. = game override).
fn is_active_profile(profiles: &ProfileSet, active_game: Option<&str>, i: usize) -> bool {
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
fn initials(name: &str) -> String {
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
fn profile_mut(profiles: &mut ProfileSet, i: usize) -> &mut zc_core::profile::GameProfile {
    if i == 0 { &mut profiles.default } else { &mut profiles.games[i - 1] }
}

fn set_secs(app: &mut ZeroClipApp, i: usize, secs: u32) {
    profile_mut(&mut app.draft.settings.profiles, i).buffer_secs = secs;
}

fn memory_note(
    secs: u32,
    dvr_enabled: bool,
    storage: DvrStorage,
    max_kbps: u32,
    audio_kbps: u32,
    ceiling_mib: u32,
) -> AnyElement {
    if !dvr_enabled {
        return theme::caption("Rolling DVR buffer is off in Settings").into_any_element();
    }
    if storage == DvrStorage::Disk {
        let mb = dvr_ring_megabytes(secs, max_kbps, audio_kbps);
        return theme::caption(format!("About {} on disk", format_size(mb * 1_000_000)))
            .into_any_element();
    }
    let mb = dvr_megabytes(secs, max_kbps);
    let ceiling_bytes = u64::from(ceiling_mib) * 1_048_576;
    let ceiling_mb = ceiling_bytes / 1_000_000;
    let clamped =
        clamp_window(Hns::from_secs(i64::from(secs)), u64::from(max_kbps) * 1_000, ceiling_bytes);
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

// ---------------------------------------------------------------------------
// Small pieces
// ---------------------------------------------------------------------------

/// Attaches Enter and Space activation to a keyboard-focusable button or switch.
fn on_activate_key<E: InteractiveElement>(
    el: E,
    handler: impl Fn(&(), &mut Window, &mut gpui::App) + 'static,
) -> E {
    el.on_key_down(move |ev: &KeyDownEvent, window, cx| {
        if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
            cx.stop_propagation();
            handler(&(), window, cx);
        }
    })
}

/// The rounded tile behind a game's icon.
fn tile_frame(size: f32) -> gpui::Div {
    div()
        .size(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(if size > 40.0 { theme::RADIUS_MD } else { theme::RADIUS_SM }))
        .bg(rgb(theme::MUTED))
        .border_1()
        .border_color(rgb(theme::BORDER))
        .overflow_hidden()
}

/// The "All other games" row's tile: a generic gamepad, since it stands for no one program.
fn all_games_tile(size: f32) -> gpui::Div {
    tile_frame(size).child(super::icons::icon("gamepad-2", theme::FG_SOFT))
}

/// A program's icon in a rounded tile, or its initials while it has none.
fn icon_tile(file: Option<PathBuf>, name: &str, size: f32) -> gpui::Div {
    let tile = tile_frame(size);
    match file {
        Some(file) => tile.child(img(file).size(px(size - 10.0)).object_fit(ObjectFit::Contain)),
        None => tile.child(
            div()
                .text_size(px(if size > 40.0 { theme::TEXT_HEADING } else { theme::TEXT_CAPTION }))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::FG_SOFT))
                .child(initials(name)),
        ),
    }
}

fn status_dot() -> gpui::Div {
    div().size(px(8.)).flex_none().rounded_full().bg(rgb(theme::BRAND))
}

/// "Running now" with a teal dot.
fn running_tag(label: &'static str) -> gpui::Div {
    div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .text_size(px(theme::TEXT_MICRO))
        .text_color(rgb(theme::BRAND))
        .child(status_dot())
        .child(label)
}

/// A quiet text-only action.
fn link_button(id: impl Into<gpui::ElementId>, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .tab_stop(true)
        .role(Role::Button)
        .aria_label(label)
        .border_1()
        .border_color(transparent_black())
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .flex_none()
        .px(px(6.))
        .rounded(px(theme::RADIUS_SM))
        .text_size(px(theme::TEXT_CAPTION))
        .text_color(rgb(theme::MUTED_FG))
        .cursor_pointer()
        .hover(|s| s.text_color(rgb(theme::FG)).bg(rgb(theme::ACCENT)))
        .child(label)
}

fn page_tab(
    id: &'static str,
    glyph: &'static str,
    label: &'static str,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .tab_stop(true)
        .role(Role::Tab)
        .aria_label(label)
        .aria_selected(active)
        .focus_visible(|s| s.bg(rgb(theme::ACCENT)))
        .px(px(12.))
        .h(px(36.))
        .flex()
        .items_center()
        .gap_2()
        .border_b_2()
        .border_color(if active { rgb(theme::BRAND).into() } else { transparent_black() })
        .text_size(px(theme::TEXT_BODY))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(if active { theme::FG } else { theme::MUTED_FG }))
        .cursor_pointer()
        .hover(|s| s.text_color(rgb(theme::FG)))
        .child(super::icons::icon(glyph, theme::MUTED_FG).size(px(14.)))
        .child(label)
}

/// A bordered panel on the card surface.
fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .min_h_0()
        .rounded(px(theme::RADIUS))
        .bg(rgb(theme::CARD))
        .border_1()
        .border_color(rgb(theme::BORDER))
}

/// A settings section: separated from the previous one by a hairline.
fn section(first: bool) -> gpui::Div {
    let s = div().flex().flex_col().gap_2();
    if first { s } else { s.border_t_1().border_color(rgb(theme::BORDER_SUBTLE)).pt_6() }
}

fn heading(text: &'static str) -> gpui::Div {
    theme::section_heading(text)
}

/// A switch with a label and a caption. The caller adds the click and key handlers.
fn switch_row(
    id: &'static str,
    label: &'static str,
    caption: impl Into<SharedString>,
    on: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .tab_stop(true)
        .role(Role::Switch)
        .aria_label(label)
        .aria_toggled(if on { gpui::Toggled::True } else { gpui::Toggled::False })
        .border_1()
        .border_color(transparent_black())
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .rounded(px(theme::RADIUS_MD))
        .flex()
        .flex_row()
        .items_start()
        .gap_3()
        .cursor_pointer()
        .child(div().pt(px(1.)).child(toggle(
            SharedString::from(format!("{id}-switch")),
            on,
            false,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::FG))
                        .child(label),
                )
                .child(theme::caption(caption)),
        )
}

/// A toggle chip for one event. Dimmed and inert while `enabled` is false.
fn event_chip(
    ix: usize,
    label: &'static str,
    on: bool,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let chip = div()
        .id(("event-chip", ix))
        .tab_stop(enabled)
        .role(Role::Switch)
        .aria_label(label)
        .aria_toggled(if on { gpui::Toggled::True } else { gpui::Toggled::False })
        .h(px(theme::CONTROL_H))
        .px(px(12.))
        .flex()
        .flex_none()
        .items_center()
        .whitespace_nowrap()
        .rounded_full()
        .border_1()
        .text_size(px(theme::TEXT_BODY))
        .font_weight(FontWeight::MEDIUM)
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .child(label);
    let chip = if on {
        chip.bg(rgb(theme::BRAND_SOFT))
            .border_color(rgb(theme::BRAND_BORDER))
            .text_color(rgb(theme::FG))
    } else {
        chip.bg(rgb(theme::CARD)).border_color(rgb(theme::BORDER)).text_color(rgb(theme::FG_SOFT))
    };
    if !enabled {
        return chip.opacity(0.45);
    }
    if on {
        chip.cursor_pointer().hover(|s| s.border_color(rgb(theme::BRAND)))
    } else {
        chip.cursor_pointer()
            .hover(|s| s.bg(rgb(theme::SURFACE_RAISED)).border_color(rgb(theme::BORDER_STRONG)))
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

impl Render for ProfilesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(app_entity) = self.app.upgrade() else { return div().into_any_element() };

        let needs_apps = self.picker.is_some() || self.tab == Tab::Tracks;
        let snap = {
            let (profiles, tracks, max_kbps, audio_kbps, dvr_enabled, dvr_storage, ceiling_mib) = {
                let d = &app_entity.read(cx).draft;
                (
                    d.settings.profiles.clone(),
                    d.settings.audio.app_tracks.clone(),
                    d.settings.video.max_bitrate_kbps,
                    d.settings.audio.bitrate_kbps,
                    d.settings.dvr.enabled,
                    d.settings.dvr.storage,
                    effective_ceiling(d.settings.dvr.ram_ceiling_mib).mib,
                )
            };
            let (icons_dir, active_game) = {
                let app = app_entity.read(cx);
                (app.paths.icons_dir.clone(), app.status.game.clone())
            };
            let auto = app_entity.read(cx).draft.settings.auto_clips.clone();
            let open = if needs_apps {
                app_entity.update(cx, |app, _| {
                    app.open_apps.apps().iter().map(|a| (a.exe.clone(), a.title.clone())).collect()
                })
            } else {
                Vec::new()
            };
            Snapshot {
                profiles,
                tracks,
                max_kbps,
                audio_kbps,
                dvr_enabled,
                dvr_storage,
                ceiling_mib,
                icons_dir,
                active_game,
                auto,
                open,
            }
        };

        if self.sel > snap.profiles.games.len() {
            self.select(0, cx);
            self.show_detail = false;
        }

        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let pad_x = page_pad(vw);
        let content_w = content_width(vw);
        let split = is_split(content_w);

        let body = match self.tab {
            Tab::Games => self.games_tab(&snap, split, content_w, vh, window, cx),
            Tab::Tracks => self.tracks_tab(&snap, vh, window, cx),
        };

        let tabs = div()
            .flex_none()
            .flex()
            .flex_row()
            .gap_1()
            .border_b_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .child(on_activate_key(
                page_tab("tab-games", "gamepad-2", "Games", self.tab == Tab::Games)
                    .on_click(cx.listener(|this, _, _, cx| this.set_tab(Tab::Games, cx))),
                cx.listener(|this, _, _, cx| this.set_tab(Tab::Games, cx)),
            ))
            .child(on_activate_key(
                page_tab("tab-tracks", "headphones", "Extra audio tracks", self.tab == Tab::Tracks)
                    .on_click(cx.listener(|this, _, _, cx| this.set_tab(Tab::Tracks, cx))),
                cx.listener(|this, _, _, cx| this.set_tab(Tab::Tracks, cx)),
            ));

        let problems = blocking_profile_problems(&snap.profiles);

        div()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key != "escape" {
                    return;
                }
                if this.picker.is_some() {
                    cx.stop_propagation();
                    this.picker = None;
                    cx.notify();
                } else if this.editing_exe {
                    cx.stop_propagation();
                    this.editing_exe = false;
                    cx.notify();
                } else if this.confirm_remove {
                    cx.stop_propagation();
                    this.cancel_remove(window, cx);
                }
            }))
            .child(
                div().flex_1().min_h_0().w_full().px(px(pad_x)).pt(px(20.)).pb(px(16.)).child(
                    div()
                        .size_full()
                        .max_w(px(PAGE_MAX_W))
                        .mx_auto()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(theme::page_title("Game profiles"))
                                .child(theme::caption(
                                    "Choose how much of each game ZeroClip keeps ready to save.",
                                )),
                        )
                        .child(tabs)
                        .child(div().flex_1().min_h_0().flex().flex_col().child(body)),
                ),
            )
            .children((!problems.is_empty()).then(|| problems_banner(problems, pad_x)))
            .into_any_element()
    }
}

impl ProfilesView {
    /// The Games tab: list and settings side by side, or one at a time when narrow.
    fn games_tab(
        &mut self,
        snap: &Snapshot,
        split: bool,
        content_w: f32,
        vh: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // One entry per list row, with names and icons looked up (in the background) once each.
        let mut rows = Vec::with_capacity(snap.profiles.games.len() + 1);
        rows.push(RowData {
            i: 0,
            name: "All other games".to_owned(),
            exe: String::new(),
            secs: snap.profiles.default.buffer_secs,
            active: is_active_profile(&snap.profiles, snap.active_game.as_deref(), 0),
            icon: None,
            auto: false,
        });
        for (idx, game) in snap.profiles.games.iter().enumerate() {
            rows.push(RowData {
                i: idx + 1,
                name: self.game_title(&game.exe, cx),
                exe: game.exe.clone(),
                secs: game.buffer_secs,
                active: is_active_profile(&snap.profiles, snap.active_game.as_deref(), idx + 1),
                icon: self.icon_file(&game.exe, &snap.icons_dir, cx),
                auto: game.auto_clips.enabled && AutoGame::from_exe(&game.exe).is_some(),
            });
        }

        let list_w = if split { LIST_W } else { content_w };
        let show_list = split || !self.show_detail;
        let show_detail = split || self.show_detail;

        let list = show_list.then(|| self.list_column(snap, &rows, list_w, vh, window, cx));
        let detail = show_detail.then(|| {
            let row = &rows[self.sel.min(rows.len() - 1)];
            self.detail_column(snap, row, !split, window, cx)
        });

        if split {
            div()
                .size_full()
                .flex()
                .flex_row()
                .gap_4()
                .children(list.map(|l| l.w(px(LIST_W)).flex_none()))
                .children(detail.map(|d| d.flex_1().min_w_0().max_w(px(DETAIL_MAX_W))))
                .into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .flex_col()
                .children(list.map(|l| l.flex_1()))
                .children(detail.map(|d| d.flex_1()))
                .into_any_element()
        }
    }

    /// The left column: Add game, search, "All other games" pinned, then the games.
    fn list_column(
        &mut self,
        snap: &Snapshot,
        rows: &[RowData],
        width: f32,
        vh: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let add = on_activate_key(
            button_primary_icon("add-game", "plus", "Add game")
                .w_full()
                .aria_label("Add a game")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_picker(Picker::Game, window, cx);
                })),
            cx.listener(|this, _, window, cx| this.toggle_picker(Picker::Game, window, cx)),
        );
        let search = text_field(
            "games-search",
            &self.search_focus,
            window,
            &self.search,
            "Search games",
            0.0,
            cx.listener(|this, v: &String, _, cx| {
                this.search = v.clone();
                this.picker = None;
                cx.notify();
            }),
        )
        .w_full();

        let default_row = &rows[0];
        let matching: Vec<&RowData> =
            rows[1..].iter().filter(|r| matches_query(&r.name, &r.exe, &self.search)).collect();

        let mut items: Vec<AnyElement> = vec![
            self.list_row(default_row, cx),
            div().h(px(1.)).mx_2().my_1().bg(rgb(theme::BORDER_SUBTLE)).into_any_element(),
        ];
        items.extend(matching.iter().map(|r| self.list_row(r, cx)));
        if rows.len() == 1 {
            items.push(
                theme::caption("No games added yet. Add one to give it its own settings.")
                    .p_2()
                    .into_any_element(),
            );
        } else if matching.is_empty() {
            items.push(
                theme::caption(format!("No games match \u{201c}{}\u{201d}.", self.search.trim()))
                    .p_2()
                    .into_any_element(),
            );
        }

        card()
            .relative()
            .child(
                div()
                    .flex_none()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .child(add)
                    .child(search),
            )
            .child(
                div()
                    .id("games-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(div().p_2().flex().flex_col().gap(px(2.)).children(items)),
            )
            .children((self.picker == Some(Picker::Game)).then(|| {
                // Under the Add button; as wide as its column allows, so it never leaves the window.
                self.picker_panel(Picker::Game, snap, picker_max_h(vh), window, cx)
                    .absolute()
                    .top(px(52.))
                    .left(px(8.))
                    .w(px(picker_width(width - 16.0)))
            }))
    }

    fn list_row(&self, row: &RowData, cx: &mut Context<Self>) -> AnyElement {
        let i = row.i;
        let selected = self.sel == i;
        let tile = if i == 0 {
            all_games_tile(32.0)
        } else {
            icon_tile(row.icon.clone(), &row.name, 32.0)
        };
        on_activate_key(
            div()
                .id(("game-row", i))
                .tab_stop(true)
                .role(Role::ListBoxOption)
                .aria_label(row.name.clone())
                .aria_selected(selected)
                .focus_visible(|s| s.border_color(rgb(theme::RING)))
                .w_full()
                .p(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .rounded(px(theme::RADIUS_MD))
                .border_1()
                .border_color(if selected {
                    rgb(theme::BORDER_STRONG).into()
                } else {
                    transparent_black()
                })
                .when(selected, |s| s.bg(rgb(theme::SURFACE_RAISED)))
                .when(!selected, |s| {
                    s.hover(|h| h.bg(rgb(theme::ACCENT)))
                        .active(|a| a.bg(rgb(theme::SURFACE_ACTIVE)))
                })
                .cursor_pointer()
                .child(tile)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::FG))
                                .child(row.name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(theme::TEXT_CAPTION))
                                .text_color(rgb(theme::MUTED_FG))
                                .child(if row.auto {
                                    format!("Keeps {} \u{b7} Auto clips", duration_words(row.secs))
                                } else {
                                    format!("Keeps {}", duration_words(row.secs))
                                }),
                        ),
                )
                .children(row.active.then(|| {
                    status_dot().id(("running-dot", i)).role(Role::Image).aria_label("Running now")
                }))
                .on_click(cx.listener(move |this, _, _, cx| this.select(i, cx))),
            cx.listener(move |this, _, _, cx| this.select(i, cx)),
        )
        .into_any_element()
    }

    /// The right column: the selected row's settings.
    fn detail_column(
        &mut self,
        snap: &Snapshot,
        row: &RowData,
        with_back: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let i = row.i;
        let is_default = i == 0;
        self.sync_custom(row.secs);

        let back = with_back.then(|| {
            on_activate_key(
                button_ghost_icon("back-to-list", "chevron-left", "All games")
                    .aria_label("Back to all games")
                    .self_start()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_detail = false;
                        cx.notify();
                    })),
                cx.listener(|this, _, _, cx| {
                    this.show_detail = false;
                    cx.notify();
                }),
            )
        });

        // Title: icon, name, and the executable (or what the default is for).
        let sub: AnyElement = if is_default {
            theme::caption("Used for any game that isn't listed.").into_any_element()
        } else if self.editing_exe {
            self.exe_editor(i, &row.exe, window, cx)
        } else {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family("Consolas")
                        .text_size(px(theme::TEXT_CAPTION))
                        .text_color(rgb(theme::FG_SOFT))
                        .child(if row.exe.trim().is_empty() {
                            "no executable".to_owned()
                        } else {
                            row.exe.clone()
                        }),
                )
                .child(on_activate_key(
                    link_button("edit-exe", "Edit").aria_label("Edit executable name").on_click(
                        cx.listener(|this, _, window, cx| {
                            this.editing_exe = true;
                            window.focus(&this.exe_focus, cx);
                            cx.notify();
                        }),
                    ),
                    cx.listener(|this, _, window, cx| {
                        this.editing_exe = true;
                        window.focus(&this.exe_focus, cx);
                        cx.notify();
                    }),
                ))
                .children(row.active.then(|| running_tag("Running now")))
                .into_any_element()
        };
        let problem = (!is_default)
            .then(|| exe_problem(validate_game_exe(&snap.profiles, i - 1)))
            .flatten()
            .map(|(message, blocking)| {
                div()
                    .text_size(px(theme::TEXT_CAPTION))
                    .line_height(px(17.))
                    .text_color(rgb(if blocking { theme::DANGER } else { theme::WARN }))
                    .child(message)
            });

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_4()
            .child(if is_default {
                all_games_tile(48.0)
            } else {
                icon_tile(row.icon.clone(), &row.name, 48.0)
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(theme::TEXT_TITLE))
                            .line_height(px(26.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::FG))
                            .child(row.name.clone()),
                    )
                    .child(sub)
                    .children(problem),
            );

        // Keep the last.
        let selected_preset = PRESETS.iter().position(|&p| p == row.secs);
        let seg_selected = if self.custom_open {
            Some(PRESETS.len())
        } else {
            selected_preset.or(Some(PRESETS.len()))
        };
        let mut labels: Vec<SharedString> =
            PRESETS.iter().map(|&s| duration_words(s).into()).collect();
        labels.push("Custom".into());
        let keep = section(true)
            .child(heading("Keep the last"))
            .child(
                div().flex().flex_row().child(
                    segmented(
                        "keep-last",
                        labels,
                        seg_selected,
                        true,
                        cx.listener(|this, ix: &usize, window, cx| {
                            if let Some(&secs) = PRESETS.get(*ix) {
                                this.custom_open = false;
                                this.custom_error = None;
                                let i = this.sel;
                                this.edit(cx, |app| set_secs(app, i, secs));
                            } else {
                                this.custom_open = true;
                                window.focus(&this.custom_focus, cx);
                                cx.notify();
                            }
                        }),
                    )
                    .max_w_full(),
                ),
            )
            .children(self.custom_open.then(|| self.custom_field(row.secs, window, cx)))
            .child(memory_note(
                row.secs,
                snap.dvr_enabled,
                snap.dvr_storage,
                snap.max_kbps,
                snap.audio_kbps,
                snap.ceiling_mib,
            ));

        // Record the whole session.
        let session = if is_default {
            snap.profiles.default.session_recording
        } else {
            snap.profiles.games[i - 1].session_recording
        };
        let flip_session = move |this: &mut Self, cx: &mut Context<Self>| {
            let i = this.sel;
            this.edit(cx, |app| {
                let p = profile_mut(&mut app.draft.settings.profiles, i);
                p.session_recording = !p.session_recording;
            });
        };
        let session_row = switch_row(
            "session-row",
            "Record the whole session to disk",
            "Records from launch until the game closes, in addition to the replay buffer.",
            session,
        )
        .on_click(cx.listener(move |this, _, _, cx| flip_session(this, cx)))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                flip_session(this, cx);
            }
        }));
        let session = section(false).child(session_row);

        let auto = self.auto_clips_section(snap, row, window, cx);

        let foot = (!is_default).then(|| self.remove_area(&row.name, cx));

        card().child(
            div().id("detail-scroll").flex_1().min_h_0().overflow_y_scroll().child(
                div()
                    .p_6()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .children(back)
                    .child(header)
                    .child(keep)
                    .child(session)
                    .child(auto)
                    .children(foot),
            ),
        )
    }

    /// The Auto clips section: the switch, where the game's events come from, and which events save.
    fn auto_clips_section(
        &mut self,
        snap: &Snapshot,
        row: &RowData,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let i = row.i;
        let s = section(false).child(heading("Auto clips"));
        if i == 0 {
            return s.child(theme::caption(
                "Saves a clip by itself when something happens in the game. Works in \
                 Counter-Strike 2, War Thunder and Deadlock. Add one of them to turn it on.",
            ));
        }
        let profile = &snap.profiles.games[i - 1];
        let Some(game) = AutoGame::from_exe(&profile.exe) else {
            return s.child(theme::caption(format!(
                "Not available for {}. It doesn't share game events, so ZeroClip can't tell when \
                 something happens.",
                row.name
            )));
        };
        let auto = &profile.auto_clips;
        let on = auto.enabled;

        let flip = move |this: &mut Self, cx: &mut Context<Self>| {
            let i = this.sel;
            this.edit(cx, |app| {
                let a = &mut profile_mut(&mut app.draft.settings.profiles, i).auto_clips;
                a.enabled = !a.enabled;
            });
        };
        let master = if snap.auto.enabled {
            format!(
                "Saves {} before and {} after (Settings \u{203a} Auto clips).",
                clock(snap.auto.before_secs),
                clock(snap.auto.after_secs)
            )
        } else {
            "Auto clips are off for every game. Turn them on in Settings \u{203a} Auto clips."
                .to_owned()
        };
        let switch = switch_row("auto-row", "Save a clip when something happens", master, on)
            .on_click(cx.listener(move |this, _, _, cx| flip(this, cx)))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    flip(this, cx);
                }
            }));

        let feed = match game {
            AutoGame::Cs2 => self.cs2_feed(cx),
            AutoGame::Deadlock => div()
                .child(theme::caption(
                    "ZeroClip reads the kill banner off the captured picture, so the game must \
                     be what ZeroClip records. Windows needs an OCR language installed.",
                ))
                .into_any_element(),
            AutoGame::WarThunder => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(theme::caption("Your War Thunder name"))
                .child(
                    div().max_w(px(280.)).child(
                        text_field(
                            "wt-nickname",
                            &self.nick_focus,
                            window,
                            &auto.nickname,
                            "Nickname",
                            0.0,
                            cx.listener(move |this, v: &String, _, cx| {
                                let name = v.clone();
                                this.edit(cx, |app| {
                                    profile_mut(&mut app.draft.settings.profiles, i)
                                        .auto_clips
                                        .nickname = name;
                                });
                            }),
                        )
                        .w_full(),
                    ),
                )
                .child(theme::caption(
                    "The kill feed lists names, so ZeroClip needs yours to find your kills.",
                ))
                .into_any_element(),
            AutoGame::Siege => theme::caption(
                "ZeroClip reads the round replay Siege saves in its MatchReplay folder a few                  seconds after each round. Turn on match replays in the game's settings.",
            )
            .into_any_element(),
        };

        let chips = game.events().iter().enumerate().map(|(ix, info)| {
            let id = info.id;
            let chip = event_chip(ix, info.chip, auto.is_on(game, id), on);
            if on {
                chip.on_click(cx.listener(move |this, _, _, cx| {
                    this.edit(cx, |app| {
                        profile_mut(&mut app.draft.settings.profiles, i)
                            .auto_clips
                            .toggle(game, id);
                    });
                }))
            } else {
                chip
            }
        });

        s.child(switch)
            .child(feed)
            .child(theme::caption("Save a clip on"))
            .child(div().flex().flex_row().flex_wrap().gap(px(6.)).children(chips))
    }

    /// The CS2 line under the switch: connected, needs setup, or CS2 not found.
    fn cs2_feed(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.cs2.is_none() && !self.cs2_looking {
            self.look_for_cs2(cx);
        }
        let line = div().flex().flex_row().flex_wrap().items_center().gap_2();
        let mut col = div().flex().flex_col().gap_1();
        match &self.cs2 {
            None => col = col.child(theme::caption("Looking for Counter-Strike 2\u{2026}")),
            Some(Cs2Setup { dir: None, .. }) => {
                col = col.child(theme::caption(
                    "Couldn't find Counter-Strike 2 in your Steam libraries.",
                ));
            }
            Some(Cs2Setup { present: true, .. }) => {
                col = col.child(
                    line.child(theme::caption("Connected to CS2's game data feed.")).child(
                        on_activate_key(
                            link_button("cs2-setup-again", "Set up again")
                                .on_click(cx.listener(|this, _, _, cx| this.set_up_cs2(cx))),
                            cx.listener(|this, _: &(), _, cx| this.set_up_cs2(cx)),
                        ),
                    ),
                );
            }
            Some(_) => {
                col = col.child(
                    line.child(theme::caption(
                        "Needs a one-time setup. ZeroClip adds one config file to CS2.",
                    ))
                    .child(on_activate_key(
                        button_icon("cs2-setup", "settings", "Set up")
                            .on_click(cx.listener(|this, _, _, cx| this.set_up_cs2(cx))),
                        cx.listener(|this, _: &(), _, cx| this.set_up_cs2(cx)),
                    )),
                );
            }
        }
        if self.cs2_restart {
            col = col.child(theme::caption("Restart CS2 to finish."));
        }
        if let Some(error) = &self.cs2_error {
            col = col.child(
                div()
                    .text_size(px(theme::TEXT_CAPTION))
                    .text_color(rgb(theme::DANGER))
                    .child(error.clone()),
            );
        }
        col.into_any_element()
    }

    /// Looks for CS2's config folder in the background, once.
    fn look_for_cs2(&mut self, cx: &mut Context<Self>) {
        self.cs2_looking = true;
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async {
                    let dir = super::art::cs2_cfg_dir();
                    let present = dir.as_ref().is_some_and(|d| d.join(CS2_CFG_FILE).is_file());
                    Cs2Setup { dir, present }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.cs2 = Some(found);
                cx.notify();
            });
        })
        .detach();
    }

    /// Writes ZeroClip's config file into CS2's folder, with the secret the engine checks.
    fn set_up_cs2(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.cs2.as_ref().and_then(|c| c.dir.clone()) else { return };
        let mut token = String::new();
        self.edit(cx, |app| {
            let t = &mut app.draft.settings.auto_clips.cs2_token;
            if t.is_empty() {
                *t = new_token();
            }
            token.clone_from(t);
        });
        match std::fs::write(dir.join(CS2_CFG_FILE), cs2_cfg(&token)) {
            Ok(()) => {
                self.cs2 = Some(Cs2Setup { dir: Some(dir), present: true });
                self.cs2_restart = true;
                self.cs2_error = None;
            }
            Err(e) => self.cs2_error = Some(format!("Couldn't write the config file: {e}")),
        }
        cx.notify();
    }

    /// The inline editor for the selected game's executable name. Enter or Done finishes it.
    fn exe_editor(
        &mut self,
        i: usize,
        exe: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let field = text_field(
            "exe-edit",
            &self.exe_focus,
            window,
            exe,
            "game.exe",
            0.0,
            cx.listener(move |this, v: &String, _, cx| {
                // A pasted path becomes the file name; anything typed stays as typed.
                let text = if v.contains(['\\', '/']) {
                    Some(sanitize_pasted_exe(v)).filter(|s| !s.is_empty()).unwrap_or(v.clone())
                } else {
                    v.clone()
                };
                this.edit(cx, |app| profile_mut(&mut app.draft.settings.profiles, i).exe = text);
            }),
        )
        .w_full();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "enter" {
                    cx.stop_propagation();
                    this.editing_exe = false;
                    window.blur(cx);
                    cx.notify();
                }
            }))
            .child(div().flex_1().min_w_0().max_w(px(280.)).child(field))
            .child(on_activate_key(
                button_ghost("exe-done", "Done").on_click(cx.listener(|this, _, _, cx| {
                    this.editing_exe = false;
                    cx.notify();
                })),
                cx.listener(|this, _, _, cx| {
                    this.editing_exe = false;
                    cx.notify();
                }),
            ))
            .into_any_element()
    }

    /// The minutes box under the presets.
    fn custom_field(&mut self, secs: u32, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let field = text_field(
            "custom-minutes",
            &self.custom_focus,
            window,
            &self.custom,
            "5",
            72.0,
            cx.listener(|this, v: &String, _, cx| {
                this.custom = v.chars().filter(char::is_ascii_digit).collect();
                match parse_custom_minutes(&this.custom) {
                    Ok(secs) => {
                        this.custom_error = None;
                        let i = this.sel;
                        this.edit(cx, |app| set_secs(app, i, secs));
                    }
                    Err(message) => {
                        this.custom_error = (!this.custom.is_empty()).then_some(message);
                        cx.notify();
                    }
                }
            }),
        );
        let hint = match self.custom_error {
            Some(message) => div()
                .text_size(px(theme::TEXT_CAPTION))
                .text_color(rgb(theme::DANGER))
                .child(message),
            None if !secs.is_multiple_of(60) => theme::caption(format!(
                "Now {}. Enter whole minutes to change it.",
                duration_words(secs)
            )),
            None => theme::caption(format!("{MIN_CUSTOM_MINUTES} to {MAX_CUSTOM_MINUTES}")),
        };
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(theme::caption("Minutes"))
            .child(field.text_color(rgb(theme::FG)))
            .child(hint)
            .into_any_element()
    }

    /// "Remove `<game>`", and its inline confirmation.
    fn remove_area(&mut self, name: &str, cx: &mut Context<Self>) -> gpui::Div {
        let foot = div().mt_auto().pt_6().border_t_1().border_color(rgb(theme::BORDER_SUBTLE));
        if !self.confirm_remove {
            return foot.child(
                div().flex().flex_row().child(on_activate_key(
                    div()
                        .id("remove-game")
                        .tab_stop(true)
                        .track_focus(&self.remove_focus)
                        .role(Role::Button)
                        .aria_label(format!("Remove {name}"))
                        .border_1()
                        .border_color(transparent_black())
                        .focus_visible(|s| s.border_color(rgb(theme::RING)))
                        .max_w_full()
                        .h(px(theme::CONTROL_H))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(px(theme::RADIUS_MD))
                        .text_size(px(theme::TEXT_BODY))
                        .text_color(rgb(theme::DANGER))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::DANGER_SOFT)))
                        .active(|s| s.opacity(0.82))
                        .child(super::icons::icon("trash-2", theme::DANGER).size(px(14.)))
                        .child(div().truncate().child(format!("Remove {name}")))
                        .on_click(cx.listener(|this, _, window, cx| this.begin_remove(window, cx))),
                    cx.listener(|this, _, window, cx| this.begin_remove(window, cx)),
                )),
            );
        }
        let cancel = button_ghost("cancel-remove", "Cancel")
            .track_focus(&self.confirm_cancel_focus)
            .on_click(cx.listener(|this, _, window, cx| this.cancel_remove(window, cx)))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if matches!(ev.keystroke.key.as_str(), "enter" | "space" | "escape") {
                    cx.stop_propagation();
                    this.cancel_remove(window, cx);
                }
            }));
        let confirm = button_danger("confirm-remove", "Remove")
            .aria_label(format!("Confirm removing {name}"))
            .on_click(cx.listener(|this, _, _, cx| this.confirm_remove_game(cx)))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                match ev.keystroke.key.as_str() {
                    "enter" | "space" => {
                        cx.stop_propagation();
                        this.confirm_remove_game(cx);
                    }
                    "escape" => {
                        cx.stop_propagation();
                        this.cancel_remove(window, cx);
                    }
                    _ => {}
                }
            }));
        foot.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(px(theme::RADIUS_MD))
                .bg(rgb(theme::DANGER_SOFT))
                .border_1()
                .border_color(rgb(theme::DANGER_BORDER))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(180.))
                        .text_size(px(theme::TEXT_BODY))
                        .text_color(rgb(theme::FG))
                        .child("Remove this game? It will use All other games afterwards."),
                )
                .child(confirm)
                .child(cancel),
        )
    }

    /// The popover listing running apps. `Picker::Game` also offers Browse and a typed name.
    fn picker_panel(
        &mut self,
        kind: Picker,
        snap: &Snapshot,
        max_h: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        // One entry per program (a program can own several windows), minus what is already added.
        let mut seen: Vec<&str> = Vec::new();
        let mut apps: Vec<&str> = Vec::new();
        for (exe, _) in &snap.open {
            if seen.iter().any(|s| same_exe(s, exe)) {
                continue;
            }
            seen.push(exe);
            let taken = match kind {
                Picker::Game => snap.profiles.find(exe).is_some(),
                Picker::Track => has_live_track(&snap.tracks, exe),
            };
            if !taken {
                apps.push(exe);
            }
        }

        let rows: Vec<AnyElement> = apps
            .into_iter()
            .enumerate()
            .map(|(n, exe)| {
                let name = self.game_title(exe, cx);
                let file = self.icon_file(exe, &snap.icons_dir, cx);
                let exe_owned = exe.to_owned();
                let pick = {
                    let exe = exe_owned.clone();
                    move |this: &mut Self, cx: &mut Context<Self>| match kind {
                        Picker::Game => this.add_game(&exe, cx),
                        Picker::Track => {
                            this.picker = None;
                            this.edit(cx, |app| {
                                set_audio_track(
                                    &mut app.draft.settings.audio.app_tracks,
                                    &exe,
                                    true,
                                );
                            });
                        }
                    }
                };
                let pick_key = pick.clone();
                on_activate_key(
                    div()
                        .id(("picker-row", n))
                        .tab_stop(true)
                        .role(Role::Button)
                        .aria_label(format!("Add {name}"))
                        .border_1()
                        .border_color(transparent_black())
                        .focus_visible(|s| s.border_color(rgb(theme::RING)))
                        .w_full()
                        .p(px(6.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .rounded(px(theme::RADIUS_MD))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::ACCENT)))
                        .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)))
                        .child(icon_tile(file, &name, 28.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(theme::TEXT_BODY))
                                        .text_color(rgb(theme::FG))
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(theme::TEXT_MICRO))
                                        .text_color(rgb(theme::MUTED_FG))
                                        .child(exe_owned),
                                ),
                        )
                        .child(theme::caption("Add"))
                        .on_click(cx.listener(move |this, _, _, cx| pick(this, cx))),
                    cx.listener(move |this, _, _, cx| pick_key(this, cx)),
                )
                .into_any_element()
            })
            .collect();

        let empty = rows.is_empty().then(|| {
            theme::caption("No other apps are running. Start the app, then open this again.")
                .p(px(8.))
        });

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(6.))
            .child(theme::caption("Running now"))
            .child(on_activate_key(
                link_button("picker-refresh", "Refresh").on_click(cx.listener(|this, _, _, cx| {
                    this.refresh_open_apps(cx);
                    cx.notify();
                })),
                cx.listener(|this, _, _, cx| {
                    this.refresh_open_apps(cx);
                    cx.notify();
                }),
            ));

        let manual = (kind == Picker::Game).then(|| self.manual_section(window, cx));

        div()
            .occlude()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::SURFACE_RAISED))
            .border_1()
            .border_color(rgb(theme::BORDER_STRONG))
            .shadow(theme::floating_shadow())
            .child(
                div()
                    .id(("picker-scroll", kind as usize))
                    .max_h(px(max_h))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .p_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(header)
                            .children(rows)
                            .children(empty)
                            .children(manual),
                    ),
            )
    }

    /// "Browse for .exe…" and a typed file name, at the foot of the add-game popover.
    fn manual_section(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let field = text_field(
            "manual-exe",
            &self.manual_focus,
            window,
            &self.manual,
            "eldenring.exe",
            0.0,
            cx.listener(|this, v: &String, _, cx| {
                this.manual = v.clone();
                this.manual_error = None;
                cx.notify();
            }),
        )
        .w_full();
        let submit = |this: &mut Self, cx: &mut Context<Self>| {
            let raw = this.manual.clone();
            this.add_game(&raw, cx);
        };
        div()
            .mt_1()
            .pt_2()
            .px(px(6.))
            .border_t_1()
            .border_color(rgb(theme::BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .child(on_activate_key(
                button_icon("browse-exe", "folder-open", "Browse for .exe\u{2026}")
                    .w_full()
                    .on_click(cx.listener(|this, _, _, cx| this.browse_for_exe(cx))),
                cx.listener(|this, _, _, cx| this.browse_for_exe(cx)),
            ))
            .child(theme::caption("Or type the file name"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        if ev.keystroke.key == "enter" {
                            cx.stop_propagation();
                            submit(this, cx);
                        }
                    }))
                    .child(div().flex_1().min_w_0().child(field))
                    .child(on_activate_key(
                        button_icon("manual-add", "plus", "Add")
                            .on_click(cx.listener(move |this, _, _, cx| submit(this, cx))),
                        cx.listener(move |this, _, _, cx| submit(this, cx)),
                    )),
            )
            .children(self.manual_error.clone().map(|message| {
                div()
                    .text_size(px(theme::TEXT_CAPTION))
                    .line_height(px(17.))
                    .text_color(rgb(theme::DANGER))
                    .child(message)
            }))
            .into_any_element()
    }

    /// The Extra audio tracks tab.
    fn tracks_tab(
        &mut self,
        snap: &Snapshot,
        vh: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let used = live_tracks(&snap.tracks);
        let full = used >= MAX_APP_TRACKS;

        let rows: Vec<AnyElement> = snap
            .tracks
            .iter()
            .enumerate()
            .map(|(n, track)| {
                let running = snap.open.iter().any(|(exe, _)| same_exe(exe, &track.exe));
                let can_enable = track_slot_free(&snap.tracks, &track.exe);
                let enabled = track.enabled;
                let usable = enabled || can_enable;
                let exe = track.exe.clone();
                let flip = move |this: &mut Self, cx: &mut Context<Self>| {
                    let exe = exe.clone();
                    this.edit(cx, |app| {
                        let tracks = &mut app.draft.settings.audio.app_tracks;
                        let on = !has_live_track(tracks, &exe);
                        set_audio_track(tracks, &exe, on);
                    });
                };
                let name = if track.label.trim().is_empty() {
                    exe_name(&track.exe).to_owned()
                } else {
                    track.label.clone()
                };
                let icon = self.icon_file(&track.exe, &snap.icons_dir, cx);
                let switch = toggle(("track-switch", n), enabled, usable).aria_label(if usable {
                    format!("Record a separate audio track for {name}")
                } else {
                    format!("{name} can't be turned on: all {MAX_APP_TRACKS} slots are used")
                });
                let switch = if usable {
                    let flip_key = flip.clone();
                    on_activate_key(
                        switch.on_click(cx.listener(move |this, _, _, cx| flip(this, cx))),
                        cx.listener(move |this, _, _, cx| flip_key(this, cx)),
                    )
                } else {
                    switch
                };
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py(px(10.))
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::SURFACE_INSET))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(icon_tile(icon, &name, 32.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(theme::TEXT_BODY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::FG))
                                    .child(name),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(theme::TEXT_CAPTION))
                                    .text_color(rgb(theme::MUTED_FG))
                                    .child(exe_name(&track.exe).to_owned()),
                            ),
                    )
                    .child(if running {
                        running_tag("Running").into_any_element()
                    } else {
                        div().flex_none().child(theme::caption("Not running")).into_any_element()
                    })
                    .child(switch)
                    .into_any_element()
            })
            .collect();

        let add = if full {
            button_icon("add-track", "plus", "Add app track")
                .opacity(0.45)
                .cursor_default()
                .tab_stop(false)
        } else {
            on_activate_key(
                button_icon("add-track", "plus", "Add app track").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.toggle_picker(Picker::Track, window, cx);
                    },
                )),
                cx.listener(|this, _, window, cx| this.toggle_picker(Picker::Track, window, cx)),
            )
        };
        // Inline rather than floating: this tab scrolls, which would clip a floating panel.
        let panel = (self.picker == Some(Picker::Track) && !full).then(|| {
            self.picker_panel(Picker::Track, snap, picker_max_h(vh).max(200.0), window, cx)
                .max_w(px(PICKER_MAX_W))
        });

        card().child(
            div().id("tracks-scroll").flex_1().min_h_0().overflow_y_scroll().child(
                div()
                    .p_6()
                    .max_w(px(DETAIL_MAX_W))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(heading("Extra audio tracks"))
                            .child(
                                div()
                                    .max_w(px(520.))
                                    .text_size(px(theme::TEXT_BODY))
                                    .line_height(px(18.))
                                    .text_color(rgb(theme::FG_SOFT))
                                    .child(
                                        "Apps you add here get their own audio track in every clip, for all games. Game audio and your mic are always recorded. These settings are not per game.",
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(if full { theme::WARN } else { theme::MUTED_FG }))
                            .child(format!("{used} of {MAX_APP_TRACKS} slots used")),
                    )
                    .children(rows)
                    .child(div().flex().flex_row().child(add))
                    .children(panel)
                    .child(theme::caption(
                        "Apps must be running to be captured. Windows 11 required.",
                    )),
            ),
        )
        .into_any_element()
    }
}

/// Why some profiles are not being saved yet. Fixing them saves everything.
fn problems_banner(problems: Vec<String>, pad_x: f32) -> impl IntoElement {
    div()
        .px(px(pad_x))
        .py_3()
        .bg(rgb(theme::BG))
        .border_t_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .child(
            div()
                .w_full()
                .max_w(px(PAGE_MAX_W))
                .mx_auto()
                .px_3()
                .py_2()
                .rounded(px(theme::RADIUS_MD))
                .bg(rgb(theme::DANGER_SOFT))
                .border_1()
                .border_color(rgb(theme::DANGER_BORDER))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::TEXT_CAPTION))
                        .text_color(rgb(theme::DANGER))
                        .child("Not saved until fixed:"),
                )
                .children(problems.into_iter().map(|p| {
                    div()
                        .text_size(px(theme::TEXT_CAPTION))
                        .line_height(px(17.))
                        .text_color(rgb(theme::DANGER))
                        .child(p)
                })),
        )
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
