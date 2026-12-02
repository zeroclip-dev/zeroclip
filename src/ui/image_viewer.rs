//! Full-size screenshot viewer: fits the selected screenshot to the window on a dark canvas,
//! with previous/next navigation across the active filtered list, metadata (file name, date,
//! size), Show in folder, Copy path, and keyboard shortcuts (`Esc`, `Left`, `Right`).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, ParentElement, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled, StyledImage as _, WeakEntity, Window,
    div, img, px, rgb,
};

use zc_core::display::{civil_from_days, format_size, month_abbr};

use super::clips::{ClipFile, age};
use super::components::button::{button, button_disabled, button_icon, button_icon_disabled};
use super::icons::icon;
use super::{shortcut_hint, tabular_features, theme};
use crate::app::{NoticeLevel, Tab, ZeroClipApp};

/// How long the Copy path button displays a "Copied" confirmation before resetting.
const COPIED_DURATION: Duration = Duration::from_millis(1_800);

/// Screen for inspecting screenshots from the Clips library.
pub struct ImageViewerView {
    app: WeakEntity<ZeroClipApp>,
    /// Screenshots in the current filtered Clips list, in display order.
    items: Vec<ClipFile>,
    /// Active screenshot index inside [`Self::items`].
    index: usize,
    /// Bumped on every [`Self::open`] so initial keyboard focus is claimed once per open.
    generation: u64,
    focus: Option<FocusHandle>,
    focused_generation: Option<u64>,
    /// Timestamp of the last "Copy path" click for transient confirmation feedback.
    copied_at: Option<Instant>,
    /// Cached result of `current.path.is_file()` populated off the UI thread so `render()` never
    /// hits the filesystem synchronously. `None` while the background check is in flight.
    current_exists: Option<bool>,
    /// Bumped whenever the active screenshot changes so stale existence checks are discarded.
    check_gen: u64,
}

impl ImageViewerView {
    /// Creates an empty screenshot viewer bound to `app`.
    pub fn new(app: WeakEntity<ZeroClipApp>) -> Self {
        Self {
            app,
            items: Vec::new(),
            index: 0,
            generation: 0,
            focus: None,
            focused_generation: None,
            copied_at: None,
            current_exists: None,
            check_gen: 0,
        }
    }

    /// Checks off the UI thread whether the currently selected screenshot exists on disk.
    fn check_current_exists(&mut self, cx: &mut Context<Self>) {
        self.check_gen = self.check_gen.wrapping_add(1);
        let check_gen = self.check_gen;
        self.current_exists = None;
        let Some(path) = self.current().map(|f| f.path.clone()) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let exists = cx.background_executor().spawn(async move { path.is_file() }).await;
            let _ = this.update(cx, |this, cx| {
                if this.check_gen == check_gen {
                    this.current_exists = Some(exists);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Opens the screenshot at `index` inside `items`.
    pub fn open(&mut self, items: Vec<ClipFile>, index: usize, cx: &mut Context<Self>) {
        self.generation += 1;
        self.items = items;
        self.index = if self.items.is_empty() { 0 } else { index.min(self.items.len() - 1) };
        self.copied_at = None;
        self.check_current_exists(cx);
        cx.notify();
    }

    fn current(&self) -> Option<&ClipFile> {
        self.items.get(self.index)
    }

    fn sync_selected_clip(&self, cx: &mut Context<Self>) {
        let Some(path) = self.current().map(|f| f.path.clone()) else { return };
        let _ = self.app.update(cx, |app, cx| {
            app.screens.clips().clone().update(cx, |clips, cx| clips.set_selected(path, cx));
        });
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.items.len() <= 1 {
            return;
        }
        if let Some(next) = step_index(self.index, self.items.len(), delta) {
            self.index = next;
            self.copied_at = None;
            self.check_current_exists(cx);
            self.sync_selected_clip(cx);
            cx.notify();
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.sync_selected_clip(cx);
        let _ = self.app.update(cx, |app, cx| {
            app.tab = Tab::Clips;
            cx.notify();
        });
    }

    fn reveal_current(&self, cx: &mut Context<Self>) {
        let Some(path) = self.current().map(|f| f.path.clone()) else { return };
        if let Err(error) = zc_win::shell::reveal(&path) {
            let _ = self.app.update(cx, |app, cx| {
                app.notify(NoticeLevel::Error, format!("Couldn't open Explorer: {error}"));
                cx.notify();
            });
        }
    }

    fn copy_current_path(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.current().map(|f| f.path.clone()) else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(path.display().to_string()));
        let now = Instant::now();
        self.copied_at = Some(now);
        let _ = self.app.update(cx, |app, cx| {
            app.notify(NoticeLevel::Info, "Copied screenshot path");
            cx.notify();
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_at == Some(now) {
                    this.copied_at = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
            return;
        }
        match k.key.as_str() {
            "escape" => self.close(cx),
            "left" => self.step(-1, cx),
            "right" => self.step(1, cx),
            _ => {}
        }
    }
}

/// Steps `current` by `delta` within `0..len`, wrapping around both ends. Returns `None` when
/// `len == 0`.
pub(crate) fn step_index(current: usize, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let clamped = current.min(len - 1) as isize;
    let span = len as isize;
    Some((clamped + delta).rem_euclid(span) as usize)
}

/// Formats a `SystemTime` as a short UTC calendar date such as `"Nov 25, 2026"`.
fn format_utc_date(when: SystemTime) -> Option<String> {
    let secs = when.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let days = (secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    let mon = month_abbr(month);
    Some(format!("{mon} {day}, {year}"))
}

/// Metadata subtitle for the viewer header: calendar date, relative age, and file size.
fn format_meta(modified: Option<SystemTime>, size_bytes: u64) -> String {
    let size = format_size(size_bytes);
    match modified {
        Some(when) => match format_utc_date(when) {
            Some(date) => format!("{date} \u{b7} {} \u{b7} {size}", age(when)),
            None => format!("{} \u{b7} {size}", age(when)),
        },
        None => format!("Unknown date \u{b7} {size}"),
    }
}

fn nav_button(
    id: &'static str,
    label: &'static str,
    icon_name: &'static str,
    icon_first: bool,
    aria: &'static str,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .tab_stop(true)
        .role(Role::Button)
        .aria_label(aria)
        .h(px(theme::CONTROL_H))
        .px_3()
        .flex()
        .flex_none()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_2()
        .whitespace_nowrap()
        .rounded(px(theme::RADIUS_MD))
        .bg(rgb(theme::SURFACE_RAISED))
        .border_1()
        .border_color(rgb(theme::INPUT))
        .focus_visible(|s| s.border_color(rgb(theme::RING)))
        .text_size(px(theme::TEXT_BODY))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(theme::FG))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::ACCENT)).border_color(rgb(theme::BORDER_STRONG)))
        .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)).border_color(rgb(theme::BORDER_STRONG)));
    let glyph = icon(icon_name, theme::FG_SOFT).size(px(14.));
    if icon_first { base.child(glyph).child(label) } else { base.child(label).child(glyph) }
}

fn disabled_nav_button(
    id: &'static str,
    label: &'static str,
    icon_name: &'static str,
    icon_first: bool,
    aria: &'static str,
) -> gpui::Stateful<gpui::Div> {
    if icon_first {
        button_icon_disabled(id, icon_name, label).aria_label(aria).flex_none().whitespace_nowrap()
    } else {
        button_disabled(id, label)
            .aria_label(aria)
            .flex_none()
            .whitespace_nowrap()
            .child(icon(icon_name, theme::TEXT_DIM).size(px(14.)))
    }
}

impl Render for ImageViewerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        if self.focused_generation != Some(self.generation) {
            self.focused_generation = Some(self.generation);
            window.focus(&focus, cx);
        }

        let current = self.current().cloned();
        let total = self.items.len();
        let can_step = total > 1;
        let copied = self.copied_at.is_some_and(|t| t.elapsed() < COPIED_DURATION);

        let title: SharedString =
            current.as_ref().map_or_else(|| "Screenshot viewer".into(), |f| f.name.clone().into());
        let subtitle: Option<SharedString> =
            current.as_ref().map(|f| format_meta(f.modified, f.size_bytes).into());

        let show_in_folder_btn = current.as_ref().map(|_| {
            button_icon("viewer-reveal", "folder-open", "Show in folder")
                .aria_label("Show screenshot in folder")
                .flex_none()
                .whitespace_nowrap()
                .on_click(cx.listener(|this, _, _, cx| this.reveal_current(cx)))
        });

        let copy_path_btn = current.as_ref().map(|_| {
            let label = if copied { "Copied" } else { "Copy path" };
            let glyph = if copied {
                icon("check", theme::BRAND).size(px(14.))
            } else {
                icon("copy", theme::FG_SOFT).size(px(14.))
            };
            button("viewer-copy", "")
                .aria_label("Copy screenshot file path")
                .flex_none()
                .whitespace_nowrap()
                .when(copied, |d| {
                    d.bg(rgb(theme::BRAND_SOFT))
                        .border_color(rgb(theme::BRAND_BORDER))
                        .text_color(rgb(theme::FG))
                })
                .child(glyph)
                .child(label)
                .on_click(cx.listener(|this, _, _, cx| this.copy_current_path(cx)))
        });

        let close_btn = button_icon("viewer-close", "x", "Close")
            .aria_label("Close screenshot viewer")
            .flex_none()
            .whitespace_nowrap()
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)));

        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .bg(rgb(theme::BG))
            .border_b_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(180.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icon("image", theme::MUTED_FG))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(theme::TEXT_HEADING))
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::FG))
                                    .child(title),
                            )
                            .children(subtitle.map(|sub| {
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(theme::TEXT_CAPTION))
                                    .line_height(px(16.))
                                    .text_color(rgb(theme::MUTED_FG))
                                    .child(sub)
                            })),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(show_in_folder_btn)
                    .children(copy_path_btn)
                    .child(close_btn),
            );

        let canvas = div()
            .id("viewer-canvas")
            .flex_1()
            .min_h(px(120.))
            .bg(rgb(theme::MEDIA_BG))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .relative()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    if let Some(focus) = &this.focus
                        && !focus.contains_focused(window, cx)
                    {
                        window.focus(focus, cx);
                    }
                }),
            );

        let canvas = match (&current, self.current_exists) {
            (Some(item), Some(true)) => canvas
                .child(img(item.path.clone()).w_full().h_full().object_fit(ObjectFit::Contain)),
            (Some(_), None) => canvas,
            (Some(item), Some(false)) => canvas.child(
                div()
                    .max_w(px(460.))
                    .mx_4()
                    .p_4()
                    .rounded(px(theme::RADIUS))
                    .bg(rgb(theme::DANGER_SOFT))
                    .border_1()
                    .border_color(rgb(theme::DANGER_BORDER))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(theme::TEXT_HEADING))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::FG))
                            .child("Screenshot not found"),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_BODY))
                            .line_height(px(18.))
                            .text_color(rgb(theme::FG_SOFT))
                            .child(format!(
                                "{} may have been moved or deleted.",
                                item.path.display()
                            )),
                    ),
            ),
            (None, _) => canvas.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .child(
                        div()
                            .size(px(40.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(rgb(theme::CARD))
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .child(icon("image", theme::MUTED_FG)),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_BODY))
                            .text_color(rgb(theme::FG_SOFT))
                            .child("Select a screenshot to view."),
                    ),
            ),
        };

        let prev_btn = if can_step {
            nav_button("viewer-prev", "Previous", "chevron-left", true, "Previous screenshot")
                .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx)))
        } else {
            disabled_nav_button(
                "viewer-prev",
                "Previous",
                "chevron-left",
                true,
                "Previous screenshot",
            )
        };

        let next_btn = if can_step {
            nav_button("viewer-next", "Next", "chevron-right", false, "Next screenshot")
                .on_click(cx.listener(|this, _, _, cx| this.step(1, cx)))
        } else {
            disabled_nav_button("viewer-next", "Next", "chevron-right", false, "Next screenshot")
        };

        let position_pill = (total > 0).then(|| {
            div()
                .px(px(10.))
                .py(px(4.))
                .rounded_full()
                .bg(rgb(theme::SURFACE_RAISED))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .text_size(px(theme::TEXT_CAPTION))
                .font_weight(FontWeight::MEDIUM)
                .font_features(tabular_features())
                .text_color(rgb(theme::FG_SOFT))
                .child(format!("{} of {total}", self.index + 1))
        });

        let control_bar = div()
            .flex_none()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py_3()
            .bg(rgb(theme::CARD))
            .border_t_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(prev_btn)
                    .child(next_btn)
                    .children(position_pill),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_x_4()
                    .gap_y_1()
                    .child(shortcut_hint(&["\u{2190}", "\u{2192}"], "Navigate"))
                    .child(shortcut_hint(&["Esc"], "Close")),
            );

        div()
            .id("image-viewer")
            .track_focus(&focus)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(theme::BG))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.key(ev, cx)))
            .child(header)
            .child(canvas)
            .child(control_bar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_index_wraps_in_both_directions_and_handles_edge_cases() {
        assert_eq!(step_index(0, 0, 1), None);
        assert_eq!(step_index(0, 0, -1), None);
        assert_eq!(step_index(0, 1, 1), Some(0));
        assert_eq!(step_index(0, 1, -1), Some(0));

        // Forward wrap and backward wrap across a 4-item list.
        assert_eq!(step_index(0, 4, 1), Some(1));
        assert_eq!(step_index(3, 4, 1), Some(0));
        assert_eq!(step_index(0, 4, -1), Some(3));
        assert_eq!(step_index(2, 4, -1), Some(1));

        // Out-of-range starting index clamps before stepping.
        assert_eq!(step_index(99, 3, 1), Some(0));
    }

    #[test]
    fn format_utc_date_handles_known_dates_and_leap_years() {
        assert_eq!(format_utc_date(UNIX_EPOCH).as_deref(), Some("Jan 1, 1970"));
        // 2024-02-29 00:00:00 UTC = 19782 days after epoch.
        let leap = UNIX_EPOCH + Duration::from_secs(19_782 * 86_400);
        assert_eq!(format_utc_date(leap).as_deref(), Some("Feb 29, 2024"));
        // 2026-11-25 00:00:00 UTC = 20782 days after epoch.
        let nov = UNIX_EPOCH + Duration::from_secs(20_782 * 86_400);
        assert_eq!(format_utc_date(nov).as_deref(), Some("Nov 25, 2026"));
    }
}
