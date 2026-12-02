//! Shared layout blocks and row widgets used across the Simple and Advanced Settings screens.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Role, SharedString, StatefulInteractiveElement, Styled, Window, div, px, rgb,
    transparent_black,
};
use zc_core::settings::{OutputResolution, UiMode};

use super::super::components::{
    button::{button_icon, button_icon_disabled},
    number_stepper::Stepper,
    segmented::segmented,
    toggle::toggle,
};
use super::super::icons::icon;
use super::super::theme;
use super::SettingsView;
use super::draft::{Draft, SettingsSection};
use crate::update::UpdateState;

/// A settings section: heading + one-line description above a bordered card of rows.
pub(super) fn section_block(
    title: &'static str,
    description: impl Into<SharedString>,
    rows: Vec<AnyElement>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(theme::section_heading(title))
                .child(theme::caption(description)),
        )
        .child(settings_card(rows))
        .into_any_element()
}

/// A bordered card containing rows separated by 1 px hairlines (never after the last row).
pub(super) fn settings_card(rows: Vec<AnyElement>) -> gpui::Div {
    let mut children: Vec<AnyElement> = Vec::with_capacity(rows.len() * 2);
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(div().h(px(1.)).bg(rgb(theme::BORDER_SUBTLE)).into_any_element());
        }
        children.push(row);
    }
    div()
        .flex()
        .flex_col()
        .rounded(px(theme::RADIUS))
        .bg(rgb(theme::CARD))
        .border_1()
        .border_color(rgb(theme::BORDER))
        .overflow_hidden()
        .children(children)
}

/// One row inside a settings card: label + helper copy on the left, control on the right.
pub(super) fn setting_row(
    label: &'static str,
    helper: impl Into<SharedString>,
    control: impl IntoElement,
) -> AnyElement {
    let helper: SharedString = helper.into();
    div()
        .px_4()
        .py_3()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x_4()
        .gap_y_2()
        .child(
            div()
                .flex_1()
                .min_w(px(200.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::FG))
                        .child(label),
                )
                .children((!helper.is_empty()).then(|| theme::caption(helper))),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// Quiet informational footnote row inside a settings card.
pub(super) fn info_row(text: impl Into<SharedString>) -> AnyElement {
    div()
        .px_4()
        .py(px(10.))
        .bg(rgb(theme::SURFACE_INSET))
        .text_size(px(theme::TEXT_CAPTION))
        .line_height(px(17.))
        .text_color(rgb(theme::MUTED_FG))
        .child(text.into())
        .into_any_element()
}

/// Calm amber warning row inside a settings card.
pub(super) fn warn_row(text: impl Into<SharedString>) -> AnyElement {
    div()
        .px_4()
        .py(px(10.))
        .bg(rgb(theme::WARN_SOFT))
        .text_size(px(theme::TEXT_CAPTION))
        .line_height(px(17.))
        .text_color(rgb(theme::WARN))
        .child(text.into())
        .into_any_element()
}

/// Output resolution, in both views. Applies the next time capture starts.
pub(super) fn resolution_row(
    id: &'static str,
    current: OutputResolution,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    setting_row(
        "Resolution",
        "Scales the video down to this height, keeping its shape. Never scales up.",
        segmented(
            id,
            OutputResolution::ALL.iter().map(|r| r.label().into()).collect(),
            OutputResolution::ALL.iter().position(|r| *r == current),
            true,
            bind!(cx, |d, i: &usize| d.settings.video.resolution = OutputResolution::ALL[*i]),
        ),
    )
}

/// "Check now": looks for a newer release immediately and installs it if there is one.
pub(super) fn update_now_row(state: &UpdateState, cx: &mut Context<SettingsView>) -> AnyElement {
    let label = match state {
        UpdateState::Checking => "Checking…",
        UpdateState::Downloading(_) => "Downloading…",
        UpdateState::Available(_) | UpdateState::Ready { .. } => "Install update",
        UpdateState::None => "Check now",
    };
    let idle = !matches!(state, UpdateState::Checking | UpdateState::Downloading(_));
    let b = if idle {
        button_icon("update-now", "refresh", label).on_click(cx.listener(|this, _, _, cx| {
            if let Some(app) = this.app.upgrade() {
                app.update(cx, |app, cx| app.check_update_now(cx));
            }
        }))
    } else {
        button_icon_disabled("update-now", "refresh", label)
    };
    setting_row(
        "Update now",
        format!(
            "You have v{}. Installs right away when a newer one is out.",
            env!("CARGO_PKG_VERSION")
        ),
        b,
    )
}

pub(super) fn toggle_row(
    id: &'static str,
    label: &'static str,
    helper: impl Into<SharedString>,
    on: bool,
    enabled: bool,
    on_toggle: impl Fn(&bool, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let mut sw = toggle(id, on, enabled).aria_label(label);
    if enabled {
        sw = sw.on_click(move |_, window, cx| on_toggle(&!on, window, cx));
    }
    setting_row(label, helper, sw)
}

pub(super) fn labels<const N: usize>(items: [&str; N]) -> Vec<SharedString> {
    items.into_iter().map(|s| SharedString::from(s.to_owned())).collect()
}

pub(super) fn stepper(
    min: f64,
    max: f64,
    step: f64,
    suffix: &'static str,
    enabled: bool,
) -> Stepper {
    Stepper { min, max, step, suffix, enabled }
}

/// The Simple | Advanced switch. Picking a view saves it like any other setting.
pub(super) fn view_switch(mode: UiMode, cx: &mut Context<SettingsView>) -> gpui::Div {
    let selected = match mode {
        UiMode::Simple => 0,
        UiMode::Advanced => 1,
    };
    segmented(
        "settings-view",
        labels(["Simple", "Advanced"]),
        Some(selected),
        true,
        cx.listener(|this: &mut SettingsView, ix: &usize, _, cx| {
            this.stop_listening(false, cx);
            let mode = if *ix == 0 { UiMode::Simple } else { UiMode::Advanced };
            if let Some(app) = this.app.upgrade() {
                app.update(cx, |app, cx| {
                    app.set_ui_mode(mode);
                    cx.notify();
                });
            }
            cx.notify();
        }),
    )
}

/// Top header bar shared by both Simple and Advanced views.
pub(super) fn page_header(mode: UiMode, wide: bool, cx: &mut Context<SettingsView>) -> gpui::Div {
    let subtitle = match mode {
        UiMode::Simple => "Quick setup for buffer length, quality and shortcuts",
        UiMode::Advanced => "Capture, audio, hotkeys and storage",
    };
    div()
        .px(px(if wide { 24. } else { 16. }))
        .py(px(14.))
        .bg(rgb(theme::BG))
        .border_b_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(theme::page_title("Settings"))
                .child(theme::caption(subtitle)),
        )
        .child(view_switch(mode, cx))
}

/// One quiet section-navigation button, used vertically on wide windows and horizontally on narrow ones.
pub(super) fn nav_item(
    item: SettingsSection,
    active: bool,
    vertical: bool,
    cx: &mut Context<SettingsView>,
) -> gpui::Stateful<gpui::Div> {
    let label = item.label();
    let base = div()
        .id(item.id())
        .tab_stop(true)
        .role(Role::Tab)
        .aria_label(label)
        .aria_selected(active)
        .border_1()
        .border_color(transparent_black())
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .h(px(theme::CONTROL_H))
        .px(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .rounded(px(theme::RADIUS_MD))
        .text_size(px(theme::TEXT_BODY))
        .font_weight(if active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
        .cursor_pointer();
    let base = if vertical { base.w_full() } else { base };
    let (styled, icon_color) = if active {
        (
            base.bg(rgb(theme::SURFACE_RAISED))
                .border_color(rgb(theme::BORDER))
                .text_color(rgb(theme::FG))
                .hover(|s| s.bg(rgb(theme::ACCENT)))
                .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE))),
            theme::BRAND,
        )
    } else {
        (
            base.text_color(rgb(theme::MUTED_FG))
                .hover(|s| s.bg(rgb(theme::SURFACE_RAISED)).text_color(rgb(theme::FG)))
                .active(|s| s.bg(rgb(theme::ACCENT))),
            theme::MUTED_FG,
        )
    };
    styled
        .child(icon(item.icon(), icon_color))
        .child(label)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.stop_listening(false, cx);
            this.section = item;
            cx.notify();
        }))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                this.stop_listening(false, cx);
                this.section = item;
                cx.notify();
            }
        }))
}
