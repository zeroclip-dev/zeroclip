//! A single-line text box. Stateless from the caller's perspective: the caller owns the string and
//! a `FocusHandle` (made with `cx.focus_handle()`), and `on_change` gets the whole new text.
//! Supports caret positioning (`Left`, `Right`, `Home`, `End`), inserting/backspacing/deleting at
//! the cursor, `Ctrl+Backspace` to clear, `Ctrl+A` to select all, `Ctrl+C` to copy, `Ctrl+X` to
//! cut, `Ctrl+V` to paste at the cursor, and `Escape` to blur.

use std::cell::RefCell;

use gpui::{
    App, ClipboardItem, ElementId, FocusHandle, InteractiveElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, WeakFocusHandle, Window, div, px, rgb,
};

use crate::ui::theme;

#[derive(Clone)]
struct FocusCursor {
    focus: WeakFocusHandle,
    cursor: usize,
    selected_all: bool,
}

thread_local! {
    static ACTIVE_CURSOR: RefCell<Option<FocusCursor>> = const { RefCell::new(None) };
}

fn active_state_for(focus: &FocusHandle, text: &str) -> (usize, bool) {
    ACTIVE_CURSOR.with(|cell| {
        if let Some(state) = cell.borrow().as_ref()
            && state.focus.upgrade().is_some_and(|handle| &handle == focus)
        {
            return (clamp_cursor(text, state.cursor), state.selected_all && !text.is_empty());
        }
        (text.len(), false)
    })
}

fn set_active_state(focus: &FocusHandle, cursor: usize, selected_all: bool) {
    ACTIVE_CURSOR.with(|cell| {
        *cell.borrow_mut() = Some(FocusCursor { focus: focus.downgrade(), cursor, selected_all });
    });
}

fn clear_active_if(focus: &FocusHandle) {
    ACTIVE_CURSOR.with(|cell| {
        let matches = cell
            .borrow()
            .as_ref()
            .and_then(|s| s.focus.upgrade())
            .is_some_and(|handle| &handle == focus);
        if matches {
            *cell.borrow_mut() = None;
        }
    });
}

/// Pure single-line text + caret state, separated from GPUI so cursor edits are unit-testable.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EditState {
    text: String,
    cursor: usize,
    selected_all: bool,
}

impl EditState {
    fn new(text: String, cursor: usize, selected_all: bool) -> Self {
        let cursor = clamp_cursor(&text, cursor);
        let selected_all = selected_all && !text.is_empty();
        Self { text, cursor, selected_all }
    }

    fn move_left(&mut self) {
        if self.selected_all {
            self.selected_all = false;
            self.cursor = 0;
        } else {
            self.cursor = prev_char_boundary(&self.text, self.cursor);
        }
    }

    fn move_right(&mut self) {
        if self.selected_all {
            self.selected_all = false;
            self.cursor = self.text.len();
        } else {
            self.cursor = next_char_boundary(&self.text, self.cursor);
        }
    }

    fn move_home(&mut self) {
        self.selected_all = false;
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.selected_all = false;
        self.cursor = self.text.len();
    }

    fn select_all(&mut self) {
        if !self.text.is_empty() {
            self.selected_all = true;
            self.cursor = self.text.len();
        }
    }

    fn insert_sanitized(&mut self, raw: &str) {
        let clean: String =
            raw.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
        if self.selected_all {
            self.text.clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        if clean.is_empty() {
            return;
        }
        let pos = clamp_cursor(&self.text, self.cursor);
        self.text.insert_str(pos, &clean);
        self.cursor = pos + clean.len();
    }

    fn backspace(&mut self, clear_all: bool) {
        if clear_all || self.selected_all {
            self.text.clear();
            self.cursor = 0;
            self.selected_all = false;
            return;
        }
        let pos = clamp_cursor(&self.text, self.cursor);
        if pos > 0 {
            let prev = prev_char_boundary(&self.text, pos);
            self.text.drain(prev..pos);
            self.cursor = prev;
        }
    }

    fn delete(&mut self) {
        if self.selected_all {
            self.text.clear();
            self.cursor = 0;
            self.selected_all = false;
            return;
        }
        let pos = clamp_cursor(&self.text, self.cursor);
        if pos < self.text.len() {
            let next = next_char_boundary(&self.text, pos);
            self.text.drain(pos..next);
            self.cursor = pos;
        }
    }

    /// Returns the text to place on the clipboard for `Ctrl+C` (the whole field when non-empty).
    fn copy(&self) -> Option<String> {
        (!self.text.is_empty()).then(|| self.text.clone())
    }

    /// Cuts the field for `Ctrl+X`, returning the removed text when non-empty.
    fn cut(&mut self) -> Option<String> {
        if self.text.is_empty() {
            return None;
        }
        let cut = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.selected_all = false;
        Some(cut)
    }
}

/// Clamps `byte_idx` to `0..=text.len()` on a valid UTF-8 character boundary.
fn clamp_cursor(text: &str, byte_idx: usize) -> usize {
    let mut i = byte_idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn prev_char_boundary(text: &str, cursor: usize) -> usize {
    let pos = clamp_cursor(text, cursor);
    text[..pos].char_indices().next_back().map_or(0, |(idx, _)| idx)
}

fn next_char_boundary(text: &str, cursor: usize) -> usize {
    let pos = clamp_cursor(text, cursor);
    if pos >= text.len() {
        return text.len();
    }
    text[pos..].chars().next().map_or(text.len(), |ch| pos + ch.len_utf8())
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
    if !focused {
        clear_active_if(focus);
    }
    let (cursor, selected_all) =
        if focused { active_state_for(focus, value) } else { (value.len(), false) };
    let shown: SharedString = if value.is_empty() { placeholder } else { value }.to_owned().into();
    let current = value.to_owned();
    let click_len = current.len();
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
            let before = &value[..cursor];
            let after = &value[cursor..];
            let mut row = div().flex().flex_row().items_center().min_w_0().overflow_hidden();
            if !before.is_empty() {
                row = row.child(div().flex_none().child(before.to_owned()));
            }
            row = row.child(caret_bar());
            if !after.is_empty() {
                row = row.child(div().min_w_0().truncate().child(after.to_owned()));
            }
            row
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
            set_active_state(&handle, click_len, false);
            handle.focus(window, cx);
        })
        .on_key_down(move |ev, window, cx| {
            let k = &ev.keystroke;
            if k.key == "escape" {
                clear_active_if(&key_handle);
                window.blur(cx);
                return;
            }
            let (cur, sel) = active_state_for(&key_handle, &current);
            let mut state = EditState::new(current.clone(), cur, sel);
            let plain = !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform;

            if k.modifiers.control && !k.modifiers.alt && k.key == "a" {
                cx.stop_propagation();
                state.select_all();
                set_active_state(&key_handle, state.cursor, state.selected_all);
                window.refresh();
                return;
            }
            if k.modifiers.control && !k.modifiers.alt && k.key == "c" {
                cx.stop_propagation();
                if let Some(copied) = state.copy() {
                    cx.write_to_clipboard(ClipboardItem::new_string(copied));
                }
                return;
            }
            if k.modifiers.control && !k.modifiers.alt && k.key == "x" {
                cx.stop_propagation();
                if let Some(cut) = state.cut() {
                    cx.write_to_clipboard(ClipboardItem::new_string(cut));
                    set_active_state(&key_handle, state.cursor, state.selected_all);
                    on_change(&state.text, window, cx);
                }
                return;
            }
            if plain && matches!(k.key.as_str(), "left" | "right" | "home" | "end") {
                cx.stop_propagation();
                match k.key.as_str() {
                    "left" => state.move_left(),
                    "right" => state.move_right(),
                    "home" => state.move_home(),
                    "end" => state.move_end(),
                    _ => {}
                }
                set_active_state(&key_handle, state.cursor, state.selected_all);
                window.refresh();
                return;
            }

            if k.modifiers.control && !k.modifiers.alt && k.key == "v" {
                if let Some(paste) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    state.insert_sanitized(&paste);
                } else if state.selected_all {
                    state.selected_all = false;
                }
            } else if k.key == "backspace" {
                state.backspace(k.modifiers.control);
            } else if k.key == "delete" {
                state.delete();
            } else if let (false, Some(ch)) = (k.modifiers.control || k.modifiers.alt, &k.key_char)
                && !ch.chars().any(char::is_control)
            {
                // Enter, Tab and Escape carry control characters; they must not end up in the text.
                state.insert_sanitized(ch);
            } else {
                return;
            }
            // Handled here: no shortcut further up the page should fire for the same key.
            cx.stop_propagation();
            set_active_state(&key_handle, state.cursor, state.selected_all);
            on_change(&state.text, window, cx);
        })
        .child(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_navigation_handles_ascii_utf8_and_bounds() {
        let mut s = EditState::new("café".into(), 99, false);
        assert_eq!(s.cursor, "café".len());

        // Right at end stays at end.
        s.move_right();
        assert_eq!(s.cursor, "café".len());

        // Left crosses multi-byte 'é' cleanly.
        s.move_left();
        assert_eq!(s.cursor, 3);
        s.move_home();
        assert_eq!(s.cursor, 0);

        // Left at 0 stays at 0.
        s.move_left();
        assert_eq!(s.cursor, 0);

        s.move_right();
        assert_eq!(s.cursor, 1);
        s.move_end();
        assert_eq!(s.cursor, "café".len());
    }

    #[test]
    fn insert_backspace_and_delete_operate_at_cursor() {
        let mut s = EditState::new("helo".into(), 2, false);
        s.insert_sanitized("l");
        assert_eq!(s.text, "hello");
        assert_eq!(s.cursor, 3);

        // Delete removes character after cursor ('l').
        s.delete();
        assert_eq!(s.text, "helo");
        assert_eq!(s.cursor, 3);

        // Backspace removes character before cursor ('l').
        s.backspace(false);
        assert_eq!(s.text, "heo");
        assert_eq!(s.cursor, 2);

        // Backspace at start is a no-op; delete at end is a no-op.
        s.move_home();
        s.backspace(false);
        assert_eq!(s.text, "heo");
        s.move_end();
        s.delete();
        assert_eq!(s.text, "heo");
    }

    #[test]
    fn paste_strips_newlines_and_control_chars_and_replaces_select_all() {
        let mut s = EditState::new("ab".into(), 1, false);
        s.insert_sanitized("X\x07Y\nsecond line");
        assert_eq!(s.text, "aXYb");
        assert_eq!(s.cursor, 3);

        s.select_all();
        assert!(s.selected_all);
        s.insert_sanitized("fresh");
        assert_eq!(s.text, "fresh");
        assert_eq!(s.cursor, 5);
        assert!(!s.selected_all);
    }

    #[test]
    fn select_all_navigation_and_copy_cut_behave_consistently() {
        let mut s = EditState::new("clip.mp4".into(), 8, false);
        s.select_all();
        s.move_left();
        assert!(!s.selected_all);
        assert_eq!(s.cursor, 0);

        s.select_all();
        s.move_right();
        assert!(!s.selected_all);
        assert_eq!(s.cursor, 8);

        assert_eq!(s.copy().as_deref(), Some("clip.mp4"));
        assert_eq!(s.cut().as_deref(), Some("clip.mp4"));
        assert!(s.text.is_empty());
        assert_eq!(s.cursor, 0);
        assert_eq!(s.copy(), None);
        assert_eq!(s.cut(), None);
    }
}
