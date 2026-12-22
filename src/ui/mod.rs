//! The UI shell: top bar, optional focus banner, the active screen, status bar. Screens are
//! views registered in `components/screens.rs`; this file never needs to change for a new screen.

pub mod art;
pub(crate) mod audio_util;
pub mod clip_menu;
pub mod clips;
pub mod components;
pub mod editor;
pub mod focus_prompt;
pub mod home;
pub mod icons;
pub mod image_viewer;
pub mod links;
pub mod overlay;
pub mod profiles;
pub mod rescue;
pub mod settings;
pub mod theme;
pub mod update_banner;
pub mod video_player;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, FontFeatures, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Role, SharedString, StatefulInteractiveElement, Styled, WindowControlArea, div,
    px, rgb,
};
use zc_core::Hns;

use crate::app::{Tab, ZeroClipApp};
use zc_core::game_name::clean_exe_name;

use components::{mic_indicator::mic_indicator, status_dot::status_dot, tab_button::tab_button};
use icons::icon;

gpui::actions!(zeroclip, [ToggleFullscreen]);

/// OpenType tabular numerals so live counters, timers, and file sizes never jitter horizontally.
pub fn tabular_features() -> FontFeatures {
    FontFeatures(std::sync::Arc::new(vec![("tnum".to_owned(), 1)]))
}

/// Strips a trailing `.exe` suffix case-insensitively (e.g. `"cs2.EXE"` -> `"cs2"`).
#[must_use]
pub(crate) fn strip_exe_suffix(name: &str) -> &str {
    let suffix_start = name.len().saturating_sub(4);
    if name.get(suffix_start..).is_some_and(|s| s.eq_ignore_ascii_case(".exe")) {
        &name[..suffix_start]
    } else {
        name
    }
}

/// Whether the Stop button is active: a clip is loaded and playback is either running or parked
/// past the start of the clip (`!at_start`).
#[must_use]
pub(crate) fn can_stop(loaded: bool, playing: bool, at_start: bool) -> bool {
    loaded && (playing || !at_start)
}

/// A keyboard-shortcut legend entry: one or more tactile `kbd` chips plus a readable action label.
pub(crate) fn shortcut_hint(keys: &[&'static str], action: &'static str) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .children(keys.iter().map(|k| components::card::kbd(*k)))
        .child(
            div()
                .ml(px(2.))
                .text_size(px(theme::TEXT_CAPTION))
                .text_color(rgb(theme::MUTED_FG))
                .child(action),
        )
}

fn switch_tab(
    app: &mut ZeroClipApp,
    tab: Tab,
    window: &mut gpui::Window,
    cx: &mut Context<ZeroClipApp>,
) {
    // Fullscreen belongs to the Player and Editor; don't carry it to other tabs.
    if tab != app.tab && matches!(app.tab, Tab::Player | Tab::Editor) && window.is_fullscreen() {
        window.toggle_fullscreen();
    }
    // Leaving the Editor or Player stops its playback; it isn't drawn, so nothing else would.
    if app.tab == Tab::Editor && tab != Tab::Editor {
        app.screens.editor().clone().update(cx, |editor, cx| editor.pause(cx));
    }
    if app.tab == Tab::Player && tab != Tab::Player {
        app.screens.player().clone().update(cx, |player, cx| player.pause(cx));
    }
    app.tab = tab;
    cx.notify();
}

pub fn shell(
    app: &ZeroClipApp,
    window: &gpui::Window,
    cx: &mut Context<ZeroClipApp>,
) -> impl IntoElement {
    let fullscreen_media = window.is_fullscreen() && matches!(app.tab, Tab::Editor | Tab::Player);
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG))
        .text_color(rgb(theme::FG))
        .text_size(px(theme::TEXT_BODY))
        // F11 (bound in main.rs) toggles fullscreen.
        .on_action(|_: &ToggleFullscreen, window, _| window.toggle_fullscreen())
        .on_key_down(cx.listener(|app, ev: &KeyDownEvent, window, cx| {
            let m = &ev.keystroke.modifiers;
            if !m.control || m.alt || m.platform || m.shift {
                return;
            }
            let target = match ev.keystroke.key.as_str() {
                "1" => Tab::Home,
                "2" => Tab::Clips,
                "3" => Tab::Profiles,
                "4" => Tab::Editor,
                "5" => Tab::Settings,
                "6" => Tab::Player,
                _ => return,
            };
            cx.stop_propagation();
            switch_tab(app, target, window, cx);
        }))
        .when(!fullscreen_media, |d| {
            d.child(top_bar(app, window, cx))
                .children(focus_prompt::banner(app, cx))
                .children(focus_prompt::game_closed_banner(app, cx))
                .children(rescue::banner(app, cx))
                .children(clip_menu::permanent_banner(app, cx))
                .children(update_banner::banner(app, cx))
        })
        .child(div().flex_1().min_h_0().overflow_hidden().child(app.screens.view(app.tab)))
        .when(!fullscreen_media, |d| d.child(status_bar(app)))
        .children(clip_menu::layer(app, window, cx))
}

/// Below this window width the nav tabs drop their labels, so the bar keeps room to drag.
const COMPACT_NAV_BELOW: f32 = 960.;

fn top_bar(
    app: &ZeroClipApp,
    window: &gpui::Window,
    cx: &mut Context<ZeroClipApp>,
) -> impl IntoElement {
    let compact = f32::from(window.viewport_size().width) < COMPACT_NAV_BELOW;
    let status = &app.status;
    let (dot_color, text_color, pill_bg, pill_border, text) = if status.recording {
        (
            theme::DANGER,
            theme::DANGER,
            theme::DANGER_SOFT,
            theme::DANGER_BORDER,
            "Recording".to_owned(),
        )
    } else if status.capturing && status.buffered == Hns::ZERO {
        // Capturing, but the DVR has no footage yet, so there's no span to show.
        (theme::BRAND, theme::BRAND, theme::BRAND_SOFT, theme::BRAND_BORDER, "Capturing".to_owned())
    } else if status.capturing {
        (
            theme::BRAND,
            theme::BRAND,
            theme::BRAND_SOFT,
            theme::BRAND_BORDER,
            format!("Buffering {}", human_duration(status.buffered)),
        )
    } else {
        (theme::TEXT_DIM, theme::MUTED_FG, theme::SURFACE_RAISED, theme::BORDER, "Idle".to_owned())
    };
    let tabs = div()
        .id("top-nav-tabs")
        .role(Role::TabList)
        .aria_label("Main navigation")
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .children(Tab::ALL.into_iter().map(|tab| {
            tab_button(tab.icon(), tab.label(), app.tab == tab, compact)
                .on_click(cx.listener(move |app, _, window, cx| switch_tab(app, tab, window, cx)))
        }));
    let status_pill = div()
        .h(px(26.))
        .px(px(10.))
        .mr_3()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .rounded_full()
        .bg(rgb(pill_bg))
        .border_1()
        .border_color(rgb(pill_border))
        .text_size(px(theme::TEXT_CAPTION))
        .font_weight(FontWeight::MEDIUM)
        .font_features(tabular_features())
        .text_color(rgb(text_color))
        .child(status_dot(rgb(dot_color)))
        .child(text);
    div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(48.))
        .pl_4()
        .bg(rgb(theme::BG))
        .border_b_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .mr_5()
                .child(icons::logo(24.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::FG))
                        .child("ZeroClip"),
                ),
        )
        .child(tabs)
        // The empty stretch is what you grab to move the window.
        .child(div().flex_1().min_w(px(48.)).h_full().window_control_area(WindowControlArea::Drag))
        .child(status_pill)
        .child(window_button("win-min", "minus", "Minimize", WindowControlArea::Min, false))
        .child(window_button("win-max", "square", "Maximize", WindowControlArea::Max, false))
        .child(window_button("win-close", "x", "Close", WindowControlArea::Close, true))
}

/// A minimise, maximise or close button. Windows acts on the control area itself, so there is
/// no click handler.
fn window_button(
    id: &'static str,
    name: &str,
    aria: &'static str,
    area: WindowControlArea,
    close: bool,
) -> gpui::Stateful<gpui::Div> {
    let hover_icon = if close { theme::PRIMARY_FG } else { theme::FG };
    div()
        .id(id)
        .group(id)
        .role(Role::Button)
        .aria_label(aria)
        .w(px(46.))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(theme::MUTED_FG))
        .hover(move |s| {
            if close {
                s.bg(rgb(theme::DANGER)).text_color(rgb(theme::PRIMARY_FG))
            } else {
                s.bg(rgb(theme::ACCENT)).text_color(rgb(theme::FG))
            }
        })
        .active(move |s| {
            if close {
                s.bg(rgb(theme::DANGER)).opacity(0.85)
            } else {
                s.bg(rgb(theme::SURFACE_ACTIVE))
            }
        })
        .window_control_area(area)
        .child(icon(name, theme::MUTED_FG).group_hover(id, move |s| s.text_color(rgb(hover_icon))))
}

fn status_item(label: &'static str, value: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(div().text_color(rgb(theme::TEXT_DIM)).child(label))
        .child(
            div()
                .font_features(tabular_features())
                .text_color(rgb(theme::MUTED_FG))
                .child(value.into()),
        )
}

fn status_sep() -> gpui::Div {
    div().text_color(rgb(theme::BORDER_STRONG)).child("\u{00b7}")
}

fn status_bar(app: &ZeroClipApp) -> impl IntoElement {
    let status = &app.status;
    let mic = mic_indicator(status.mic);
    let mut bar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .h(px(28.))
        .px_4()
        .bg(rgb(theme::BG))
        .border_t_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .text_size(px(theme::TEXT_MICRO))
        .text_color(rgb(theme::MUTED_FG))
        .child(status_item(
            "Buffer",
            format!(
                "{} / {}",
                human_duration(status.buffered),
                human_duration(status.buffer_window)
            ),
        ));
    if let Some(game) = status.game.as_deref() {
        bar = bar.child(status_sep()).child(status_item("Game", clean_exe_name(game)));
    }
    if let Some(mic_el) = mic {
        bar = bar.child(status_sep()).child(mic_el);
    }
    bar.child(
        div()
            .ml_auto()
            .text_color(rgb(theme::TEXT_DIM))
            .child(concat!("v", env!("CARGO_PKG_VERSION"))),
    )
}

/// "0:05", "1:00": seconds as the clock reads them.
pub fn clock(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// "45 s", "2 min", "1 min 30 s".
pub fn human_duration(t: Hns) -> String {
    let secs = t.as_millis().max(0) / 1_000;
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// Active audio tracks configured by `settings`: game audio, mic, enabled app tracks, plus
/// Master when at least one source is enabled. Matches `zc_engine`'s sizing rule.
#[must_use]
pub fn configured_audio_tracks(settings: &zc_core::settings::Settings) -> usize {
    let mut sources = usize::from(settings.audio.game_audio)
        + usize::from(settings.audio.mic != zc_core::settings::MicMode::Off)
        + settings.audio.app_tracks.iter().filter(|t| t.enabled).count();
    if sources > 0 {
        sources += 1; // Master mix
    }
    sources.min(zc_core::media::TrackId::COUNT - 1)
}

/// Approximate DVR memory for `secs`, in MB, accounting for keyframe/GOP headroom and active
/// audio tracks just as `zc_engine` allocates the rings.
#[must_use]
pub fn dvr_ram_megabytes(
    secs: u32,
    keyframe_interval: Hns,
    max_kbps: u32,
    audio_kbps: u32,
    audio_tracks: usize,
) -> u64 {
    let window = Hns::from_secs(i64::from(secs));
    let config = zc_core::dvr::DvrConfig::for_window_gop(
        window,
        keyframe_interval,
        u64::from(max_kbps) * 1_000,
        u64::from(audio_kbps) * 1_000,
    );
    let slots = audio_tracks.min(zc_core::media::TrackId::COUNT - 1) as u64;
    let total_bytes = (config.video_bytes as u64)
        .saturating_add((config.audio_bytes as u64).saturating_mul(slots));
    total_bytes / 1_000_000
}

/// Size of the disk-mode ring file for `secs`, in MB. The engine sizes it the same way, scaling
/// with `audio_tracks` and keyframe headroom.
#[must_use]
pub fn dvr_ring_megabytes(
    secs: u32,
    keyframe_interval: Hns,
    max_kbps: u32,
    audio_kbps: u32,
    audio_tracks: usize,
) -> u64 {
    let window = Hns::from_secs(i64::from(secs));
    let config = zc_core::dvr::DvrConfig::for_window_gop(
        window,
        keyframe_interval,
        u64::from(max_kbps) * 1_000,
        u64::from(audio_kbps) * 1_000,
    );
    config.ring_file_bytes_for(audio_tracks) / 1_000_000
}

/// The DVR memory limit the engine really runs under: the setting, capped at a share of this
/// machine's RAM. The engine and the UI must agree on it, or the Profiles tab shows
/// windows the engine then cuts.
pub fn effective_ceiling(setting_mib: u32) -> zc_core::profile::RamCeiling {
    zc_core::profile::effective_ram_ceiling(setting_mib, zc_win::memory::total_physical_mib())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(human_duration(Hns::from_secs(45)), "45 s");
        assert_eq!(human_duration(Hns::from_secs(120)), "2 min");
        assert_eq!(human_duration(Hns::from_secs(90)), "1 min 30 s");
        assert_eq!(human_duration(Hns(-5)), "0 s");
    }

    #[test]
    fn strip_exe_suffix_is_case_insensitive_and_utf8_safe() {
        assert_eq!(strip_exe_suffix("cs2.exe"), "cs2");
        assert_eq!(strip_exe_suffix("HADES2.EXE"), "HADES2");
        assert_eq!(strip_exe_suffix("Game.Exe"), "Game");
        assert_eq!(strip_exe_suffix("Minecraft"), "Minecraft");
        assert_eq!(strip_exe_suffix("a"), "a");
        assert_eq!(strip_exe_suffix(""), "");
        assert_eq!(strip_exe_suffix("café.eXe"), "café");
        assert_eq!(strip_exe_suffix("日本語"), "日本語");
    }

    #[test]
    fn can_stop_requires_loaded_and_playing_or_past_start() {
        assert!(!can_stop(false, false, true));
        assert!(!can_stop(false, true, false));
        assert!(!can_stop(true, false, true));
        assert!(can_stop(true, true, true));
        assert!(can_stop(true, true, false));
        assert!(can_stop(true, false, false));
    }

    #[test]
    fn dvr_estimates_include_headroom_and_audio_tracks() {
        let gop = Hns::from_secs(1);
        let ram_no_audio = dvr_ram_megabytes(60, gop, 20_000, 192, 0);
        let ram_with_audio = dvr_ram_megabytes(60, gop, 20_000, 192, 3);
        // 20 Mbps for 60 s + 1 s GOP + 2 s headroom = 63 s -> 157.5 MB video alone.
        assert!((155..=165).contains(&ram_no_audio), "got {ram_no_audio}");
        assert!(ram_with_audio > ram_no_audio);

        let disk_no_audio = dvr_ring_megabytes(60, gop, 20_000, 192, 0);
        let disk_with_audio = dvr_ring_megabytes(60, gop, 20_000, 192, 3);
        assert!(disk_with_audio > disk_no_audio);
    }

    #[test]
    fn configured_audio_tracks_counts_sources_plus_master() {
        let mut s = zc_core::settings::Settings::default();
        s.audio.game_audio = false;
        s.audio.mic = zc_core::settings::MicMode::Off;
        s.audio.app_tracks.clear();
        assert_eq!(configured_audio_tracks(&s), 0);

        s.audio.game_audio = true;
        assert_eq!(configured_audio_tracks(&s), 2); // game + master
    }
}
