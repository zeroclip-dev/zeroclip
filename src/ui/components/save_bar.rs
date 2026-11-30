//! Bottom Save / Revert action bar with inline validation problems and save confirmation,
//! shared by the Settings and Profiles screens.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Role, SharedString, StatefulInteractiveElement, Styled, Window, div, px, rgb,
};

use super::button::{button, button_primary_if};
use super::status_dot::status_dot;
use crate::ui::icons::icon;
use crate::ui::theme;

/// How long the inline `"Changes saved"` confirmation remains visible in the save bar.
pub const SAVED_NOTICE_DURATION: Duration = Duration::from_millis(2_500);

/// Display inputs for [`save_bar`].
pub struct SaveBarProps {
    pub dirty: bool,
    pub summary: Option<SharedString>,
    pub saved_recently: bool,
    pub issue_count: usize,
    pub problems: Vec<String>,
    pub pad_x: f32,
    pub max_width: Option<f32>,
}

fn constrain_width(el: gpui::Div, max_width: Option<f32>) -> gpui::Div {
    match max_width {
        Some(w) => el.w_full().max_w(px(w)).mx_auto(),
        None => el,
    }
}

fn on_activate(
    el: gpui::Stateful<gpui::Div>,
    handler: impl Fn(&(), &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let handler = Rc::new(handler);
    let on_click = Rc::clone(&handler);
    el.on_click(move |_, window, cx| on_click(&(), window, cx)).on_key_down(
        move |ev: &KeyDownEvent, window, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                handler(&(), window, cx);
            }
        },
    )
}

/// Renders the bottom bar with Save/Revert buttons, inline validation errors, and save status.
pub fn save_bar(
    props: SaveBarProps,
    on_save: impl Fn(&(), &mut Window, &mut App) + 'static,
    on_revert: impl Fn(&(), &mut Window, &mut App) + 'static,
) -> gpui::Div {
    let save: AnyElement = if props.dirty {
        on_activate(button_primary_if("save", "Save changes", true), on_save).into_any_element()
    } else {
        button_primary_if("save", "Save changes", false).into_any_element()
    };

    let revert: AnyElement = if props.dirty {
        on_activate(button("revert", "Revert"), on_revert).into_any_element()
    } else {
        div()
            .id("revert")
            .tab_stop(false)
            .role(Role::Button)
            .aria_label("Revert")
            .h(px(theme::CONTROL_H))
            .px_3()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS_MD))
            .bg(rgb(theme::MUTED))
            .border_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .text_size(px(theme::TEXT_BODY))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(theme::TEXT_DIM))
            .cursor_default()
            .child("Revert")
            .into_any_element()
    };

    let status_note: Option<AnyElement> =
        if props.dirty && props.issue_count > 0 && !props.problems.is_empty() {
            let label = if props.issue_count == 1 {
                "1 issue to fix before saving".to_owned()
            } else {
                format!("{} issues to fix before saving", props.issue_count)
            };
            Some(
                div()
                    .ml_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(status_dot(rgb(theme::DANGER)))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(theme::DANGER))
                            .child(label),
                    )
                    .into_any_element(),
            )
        } else if let Some(text) = props.summary.filter(|_| props.dirty) {
            Some(
                div()
                    .ml_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(status_dot(rgb(theme::BRAND)))
                    .child(theme::caption(text))
                    .into_any_element(),
            )
        } else if props.saved_recently {
            Some(
                div()
                    .ml_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(icon("check", theme::BRAND))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(theme::FG_SOFT))
                            .child("Changes saved"),
                    )
                    .into_any_element(),
            )
        } else {
            None
        };

    let problems_box = (!props.problems.is_empty()).then(|| {
        constrain_width(
            div()
                .px_3()
                .py_2()
                .rounded(px(theme::RADIUS_MD))
                .bg(rgb(theme::DANGER_SOFT))
                .border_1()
                .border_color(rgb(theme::DANGER_BORDER))
                .flex()
                .flex_col()
                .gap_1()
                .children(props.problems.into_iter().map(|p| {
                    div()
                        .text_size(px(theme::TEXT_CAPTION))
                        .line_height(px(17.))
                        .text_color(rgb(theme::DANGER))
                        .child(p)
                })),
            props.max_width,
        )
    });

    let actions_row = constrain_width(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(save)
            .child(revert)
            .children(status_note),
        props.max_width,
    );

    div()
        .flex()
        .flex_col()
        .gap_2()
        .px(px(props.pad_x))
        .py_3()
        .bg(rgb(theme::BG))
        .border_t_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .children(problems_box)
        .child(actions_row)
}
