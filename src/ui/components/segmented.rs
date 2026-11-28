//! Pick one of a few options, shown as a recessed pill group (stands in for a dropdown); the chosen
//! segment sits raised on `SURFACE_RAISED`. `on_select` gets the option's index; wire it with
//! `cx.listener(|this, ix: &usize, _, cx| ..)`. `selected` is `None` when the current value isn't
//! in the list.

use gpui::{
    App, ElementId, FontWeight, InteractiveElement, KeyDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px, rgb, transparent_black,
};

use crate::ui::theme;

pub fn segmented(
    id: impl Into<SharedString>,
    options: Vec<SharedString>,
    selected: Option<usize>,
    enabled: bool,
    on_select: impl Fn(&usize, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    let id: SharedString = id.into();
    let len = options.len();
    let on_select = std::rc::Rc::new(on_select);
    let chips = options.into_iter().enumerate().map(|(i, label)| {
        let on_select = on_select.clone();
        let active = selected == Some(i);
        let chip = div()
            .id(ElementId::Name(format!("{id}-{i}").into()))
            .tab_stop(enabled)
            .focus_visible(|s| s.border_color(rgb(theme::RING)))
            .role(gpui::Role::RadioButton)
            .aria_label(label.clone())
            .h(px(24.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded(px(theme::RADIUS_SM))
            .text_size(px(theme::TEXT_BODY))
            .font_weight(FontWeight::MEDIUM)
            .border_1()
            .child(label);
        let chip = if active {
            chip.bg(rgb(theme::SURFACE_RAISED))
                .border_color(rgb(theme::BORDER_STRONG))
                .text_color(rgb(theme::FG))
                .aria_selected(true)
        } else {
            // Same border width as the active chip, so choosing one doesn't shift the row.
            chip.border_color(transparent_black()).text_color(rgb(theme::MUTED_FG))
        };
        if !enabled {
            return chip;
        }
        let chip = chip.cursor_pointer();
        let chip = if active {
            chip
        } else {
            chip.hover(|h| h.bg(rgb(theme::CARD)).text_color(rgb(theme::FG)))
                .active(|a| a.bg(rgb(theme::ACCENT)))
        };
        let on_key = on_select.clone();
        chip.on_click(move |_, window, cx| on_select(&i, window, cx)).on_key_down(
            move |ev: &KeyDownEvent, window, cx| {
                if len == 0 {
                    return;
                }
                let target = match ev.keystroke.key.as_str() {
                    "left" => {
                        if i == 0 {
                            len - 1
                        } else {
                            i - 1
                        }
                    }
                    "right" => {
                        if i + 1 >= len {
                            0
                        } else {
                            i + 1
                        }
                    }
                    "home" => 0,
                    "end" => len - 1,
                    _ => return,
                };
                cx.stop_propagation();
                if target > i {
                    for _ in 0..(target - i) {
                        window.focus_next(cx);
                    }
                } else if target < i {
                    for _ in 0..(i - target) {
                        window.focus_prev(cx);
                    }
                }
                on_key(&target, window, cx);
            },
        )
    });
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .min_h(px(theme::CONTROL_H))
        .gap(px(2.))
        .p(px(3.))
        .rounded(px(theme::RADIUS_MD))
        .bg(rgb(theme::SURFACE_INSET))
        .border_1()
        .border_color(rgb(theme::BORDER))
        .opacity(if enabled { 1.0 } else { 0.45 })
        .children(chips)
}
