//! A single-line text box. Stateless: the caller owns the string and a `FocusHandle` (made with
//! `cx.focus_handle()`), and `on_change` gets the whole new text. Typing appends, Backspace deletes
//! the last character, Ctrl+Backspace clears, Ctrl+A marks all for replacement, Ctrl+V pastes, and
//! Escape blurs.

use std::cell::RefCell;

use gpui::{
    App, ElementId, FocusHandle, InteractiveElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, WeakFocusHandle, Window, div, px, rgb,
};

use crate::ui::theme;

thread_local! {
    static SELECTED_ALL: RefCell<Option<WeakFocusHandle>> = const { RefCell::new(None) };
}

fn is_selected_all(focus: &FocusHandle) -> bool {
    SELECTED_ALL.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(WeakFocusHandle::upgrade)
            .is_some_and(|handle| &handle == focus)
    })
}

fn set_selected_all(focus: Option<&FocusHandle>) {
    SELECTED_ALL.with(|cell| {
        *cell.borrow_mut() = focus.map(FocusHandle::downgrade);
    });
}

fn caret_bar() -> gpui::Div {
    div().w(px(1.5)).h(px(16.)).flex_none().bg(rgb(theme::RING))
}

pub fn text_field(
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    window: &Window,
    value: &str,
    placeholder: &str,
    width: f32,
    on_change: impl Fn(&String, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let focused = focus.is_focused(window);
    if !focused && is_selected_all(focus) {
        set_selected_all(None);
    }
    let selected_all = focused && !value.is_empty() && is_selected_all(focus);
    let shown: SharedString = if value.is_empty() { placeholder } else { value }.to_owned().into();
    let current = value.to_owned();
    let handle = focus.clone();
    let key_handle = focus.clone();

    let content = if focused {
        if value.is_empty() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .overflow_hidden()
                .child(caret_bar())
                .child(div().min_w_0().truncate().child(shown))
        } else if selected_all {
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .overflow_hidden()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .px(px(2.))
                        .rounded(px(3.))
                        .bg(rgb(theme::BRAND_SOFT))
                        .text_color(rgb(theme::FG))
                        .child(shown),
                )
                .child(caret_bar())
        } else {
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .overflow_hidden()
                .child(div().min_w_0().truncate().child(shown))
                .child(caret_bar())
        }
    } else {
        div().min_w_0().truncate().child(shown)
    };

    let field = div()
        .id(id)
        .tab_stop(true)
        .role(Role::TextInput)
        .aria_label(placeholder.to_owned())
        .track_focus(focus)
        .w(px(width))
        .h(px(theme::CONTROL_H))
        .px(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .whitespace_nowrap()
        .rounded(px(theme::RADIUS_MD))
        .bg(rgb(theme::SURFACE_INSET))
        .border_1()
        .border_color(rgb(if focused { theme::RING } else { theme::INPUT }))
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .text_size(px(theme::TEXT_BODY))
        .cursor_text()
        .text_color(rgb(if value.is_empty() { theme::MUTED_FG } else { theme::FG }));
    let field = if focused {
        field
    } else {
        field
            .hover(|s| s.border_color(rgb(theme::BORDER_STRONG)))
            .active(|s| s.border_color(rgb(theme::RING)))
    };
    field
        .on_click(move |_, window, cx| {
            set_selected_all(None);
            handle.focus(window, cx);
        })
        .on_key_down(move |ev, window, cx| {
            let k = &ev.keystroke;
            if k.key == "escape" {
                set_selected_all(None);
                window.blur(cx);
                return;
            }
            if k.modifiers.control && k.key == "a" {
                cx.stop_propagation();
                if !current.is_empty() {
                    set_selected_all(Some(&key_handle));
                    window.refresh();
                }
                return;
            }
            let was_selected_all = is_selected_all(&key_handle);
            let mut text = current.clone();
            if k.modifiers.control && k.key == "v" {
                if was_selected_all {
                    text.clear();
                }
                set_selected_all(None);
                if let Some(paste) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    text.extend(
                        paste.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()),
                    );
                }
            } else if k.key == "backspace" {
                set_selected_all(None);
                if k.modifiers.control || was_selected_all {
                    text.clear();
                } else {
                    text.pop();
                }
            } else if k.key == "delete" && was_selected_all {
                set_selected_all(None);
                text.clear();
            } else if let (false, Some(ch)) = (k.modifiers.control || k.modifiers.alt, &k.key_char)
                && !ch.chars().any(char::is_control)
            {
                // Enter, Tab and Escape carry control characters; they must not end up in the text.
                if was_selected_all {
                    text.clear();
                }
                set_selected_all(None);
                text.push_str(ch);
            } else {
                return;
            }
            // Handled here: no shortcut further up the page should fire for the same key.
            cx.stop_propagation();
            on_change(&text, window, cx);
        })
        .child(content)
}
