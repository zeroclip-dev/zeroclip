//! Buttons in consistent 32 px height (36 px for `button_hero_icon`) and 8 px radius: `button`
//! (secondary outline, the default), `button_primary`, `button_hero_icon`, `button_ghost`, and
//! `button_danger`. Add `.on_click(cx.listener(..))` at the call site. `button_icon`,
//! `button_primary_icon` and `button_ghost_icon` put a 14 px icon before the label.

use gpui::{
    ElementId, FontWeight, InteractiveElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div, px, rgb, transparent_black,
};

use crate::ui::{icons, theme};

/// The shared shell. `icon` is a (name, colour) pair drawn before the label, since GPUI paints an
/// SVG in its own colour, not the button's.
fn base_with(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    icon: Option<(&'static str, u32)>,
) -> gpui::Stateful<gpui::Div> {
    let label = label.into();
    let shell = div()
        .id(id)
        // Keyboard: reachable with Tab, ringed when focused that way; screen readers: a button.
        .tab_stop(true)
        .border_1()
        .border_color(transparent_black())
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .role(Role::Button)
        .aria_label(label.clone())
        .h(px(theme::CONTROL_H))
        .px_3()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(px(theme::RADIUS_MD))
        .text_size(px(theme::TEXT_BODY))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer();
    let shell = match icon {
        Some((name, color)) => shell.child(icons::icon(name, color).size(px(14.))),
        None => shell,
    };
    shell.child(label)
}

fn base(id: impl Into<ElementId>, label: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    base_with(id, label, None)
}

/// Secondary / outline: lifted surface with a crisp 1 px border and clear hover/press states.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    secondary(base(id, label))
}

/// [`button`] with a leading icon.
pub fn button_icon(
    id: impl Into<ElementId>,
    icon: &'static str,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    secondary(base_with(id, label, Some((icon, theme::FG))))
}

fn secondary(b: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    b.bg(rgb(theme::SURFACE_RAISED))
        .border_color(rgb(theme::INPUT))
        .text_color(rgb(theme::FG))
        .hover(|s| s.bg(rgb(theme::ACCENT)).border_color(rgb(theme::BORDER_STRONG)))
        .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)).border_color(rgb(theme::BORDER_STRONG)))
}

/// The one main high-contrast action on a card or bar.
pub fn button_primary(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    primary(base(id, label))
}

/// [`button_primary`] with a leading icon.
pub fn button_primary_icon(
    id: impl Into<ElementId>,
    icon: &'static str,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    primary(base_with(id, label, Some((icon, theme::PRIMARY_FG))))
}

fn primary(b: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    b.bg(rgb(theme::PRIMARY))
        .text_color(rgb(theme::PRIMARY_FG))
        .font_weight(FontWeight::SEMIBOLD)
        .hover(|s| s.bg(rgb(theme::PRIMARY_HOVER)))
        .active(|s| s.bg(rgb(theme::PRIMARY_ACTIVE)))
}

/// Larger 36 px primary CTA with a leading icon, reserved for hero-level actions.
pub fn button_hero_icon(
    id: impl Into<ElementId>,
    icon: &'static str,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    button_primary_icon(id, icon, label)
        .h(px(theme::CONTROL_H_LG))
        .px_4()
        .text_size(px(theme::TEXT_HEADING))
}

/// Quiet action: no border or fill until hovered.
pub fn button_ghost(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    ghost(base(id, label))
}

/// [`button_ghost`] with a leading icon.
pub fn button_ghost_icon(
    id: impl Into<ElementId>,
    icon: &'static str,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    ghost(base_with(id, label, Some((icon, theme::FG_SOFT))))
}

fn ghost(b: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    b.text_color(rgb(theme::FG_SOFT))
        .hover(|s| s.bg(rgb(theme::ACCENT)).text_color(rgb(theme::FG)))
        .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)).text_color(rgb(theme::FG)))
}

/// Destructive action (delete, discard, stop-and-erase). Red is reserved for recording and danger.
pub fn button_danger(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    base(id, label)
        .bg(rgb(theme::DANGER_SOFT))
        .border_color(rgb(theme::DANGER_BORDER))
        .text_color(rgb(theme::DANGER))
        .hover(|s| {
            s.bg(rgb(theme::DANGER))
                .border_color(rgb(theme::DANGER))
                .text_color(rgb(theme::PRIMARY_FG))
        })
        .active(|s| s.opacity(0.88))
}

/// Disabled secondary button: matches [`button`]'s geometry with no tab stop, hover, or click.
pub fn button_disabled(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    disabled(base(id, label))
}

/// [`button_disabled`] with a leading dimmed icon.
pub fn button_icon_disabled(
    id: impl Into<ElementId>,
    icon: &'static str,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    disabled(base_with(id, label, Some((icon, theme::TEXT_DIM))))
}

fn disabled(b: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    b.tab_stop(false)
        .bg(rgb(theme::MUTED))
        .border_color(rgb(theme::BORDER_SUBTLE))
        .text_color(rgb(theme::TEXT_DIM))
        .cursor_default()
}

/// The primary button, or a quiet muted one while there is nothing to do (a dimmed white button
/// shouts louder than the active one beside it).
pub fn button_primary_if(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    if enabled { button_primary(id, label) } else { button_disabled(id, label) }
}
