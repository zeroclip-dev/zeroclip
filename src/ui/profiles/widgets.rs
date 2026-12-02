//! Small UI building blocks shared across the Profiles screen tabs and panels.

use std::path::PathBuf;

use gpui::{
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ObjectFit, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div, img, px, rgb,
    transparent_black,
};

use super::super::components::toggle::toggle;
use super::super::icons;
use super::super::theme;
use super::validation::{PAGE_MAX_W, initials};

/// Attaches Enter and Space activation to a keyboard-focusable button or switch.
pub(super) fn on_activate_key<E: InteractiveElement>(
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
pub(super) fn all_games_tile(size: f32) -> gpui::Div {
    tile_frame(size).child(icons::icon("gamepad-2", theme::FG_SOFT))
}

/// A program's icon in a rounded tile, or its initials while it has none.
pub(super) fn icon_tile(file: Option<PathBuf>, name: &str, size: f32) -> gpui::Div {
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

pub(super) fn status_dot() -> gpui::Div {
    div().size(px(8.)).flex_none().rounded_full().bg(rgb(theme::BRAND))
}

/// "Running now" with a teal dot.
pub(super) fn running_tag(label: &'static str) -> gpui::Div {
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
pub(super) fn link_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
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

pub(super) fn page_tab(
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
        .child(icons::icon(glyph, theme::MUTED_FG).size(px(14.)))
        .child(label)
}

/// A bordered panel on the card surface.
pub(super) fn card() -> gpui::Div {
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
pub(super) fn section(first: bool) -> gpui::Div {
    let s = div().flex().flex_col().gap_2();
    if first { s } else { s.border_t_1().border_color(rgb(theme::BORDER_SUBTLE)).pt_6() }
}

pub(super) fn heading(text: &'static str) -> gpui::Div {
    theme::section_heading(text)
}

/// A switch with a label and a caption. The caller adds the click and key handlers.
pub(super) fn switch_row(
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
pub(super) fn event_chip(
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

/// Why some profiles are not being saved yet. Fixing them saves everything.
pub(super) fn problems_banner(problems: Vec<String>, pad_x: f32) -> impl IntoElement {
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
