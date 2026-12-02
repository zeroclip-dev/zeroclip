//! Right-hand piece inspector panel: selected piece metadata, ordering controls, and per-track
//! gain/mute controls.

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, div, px, rgb,
};
use zc_core::settings::EditorSettings;

use super::model;
use super::{EditorView, track_label};
use crate::ui::clips::display_name;
use crate::ui::components::{
    button::{button, button_icon},
    labeled_toggle::labeled_toggle,
    number_stepper::{Stepper, number_stepper},
};
use crate::ui::{tabular_features, theme};

impl EditorView {
    /// Saves an editor preference now, without touching the Settings screen's unsaved edits.
    pub(super) fn remember_prefs(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut EditorSettings) + 'static,
    ) {
        let _ = self.app.update(cx, |app, _| app.remember_editor(f));
    }

    /// The selected piece: where it comes from, order, and each audio track's volume and mute.
    pub(super) fn inspector(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let i = self.selected?;
        let piece = self.timeline.pieces.get(i)?;
        let source = &self.sources[piece.source];
        let mut list = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::CARD))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded(px(theme::RADIUS_SM))
                                    .bg(rgb(theme::BRAND_SOFT))
                                    .border_1()
                                    .border_color(rgb(theme::BRAND_BORDER))
                                    .text_size(px(theme::TEXT_CAPTION))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::BRAND))
                                    .child(self.timeline.title(i)),
                            )
                            .child(
                                div()
                                    .ml_auto()
                                    .text_size(px(theme::TEXT_CAPTION))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_features(tabular_features())
                                    .text_color(rgb(theme::FG_SOFT))
                                    .child(model::secs_label(piece.span())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(theme::FG_SOFT))
                                    .child(if piece.gap {
                                        "Black and silent".to_owned()
                                    } else {
                                        display_name(&source.name)
                                    }),
                            )
                            .children((!piece.gap).then(|| {
                                div()
                                    .flex_none()
                                    .font_features(tabular_features())
                                    .text_color(rgb(theme::MUTED_FG))
                                    .child(format!(
                                        "{} \u{2013} {}",
                                        model::secs_label(piece.a),
                                        model::secs_label(piece.b)
                                    ))
                            })),
                    ),
            )
            .child({
                let can_earlier = i > 0;
                let can_later = i + 1 < self.timeline.pieces.len();
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(
                        button_icon("piece-left", "chevron-left", "Move left")
                            .aria_label("Move piece left")
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .gap_1()
                            .text_size(px(theme::TEXT_CAPTION))
                            .opacity(if can_earlier { 1.0 } else { 0.45 })
                            .on_click(cx.listener(|this, _, _, cx| this.shift_selected(-1, cx))),
                    )
                    .child(
                        button_icon("piece-right", "chevron-right", "Move right")
                            .aria_label("Move piece right")
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .gap_1()
                            .text_size(px(theme::TEXT_CAPTION))
                            .opacity(if can_later { 1.0 } else { 0.45 })
                            .on_click(cx.listener(|this, _, _, cx| this.shift_selected(1, cx))),
                    )
                    .child(
                        button("piece-join", "Join next")
                            .aria_label("Join with next piece")
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .opacity(if can_later { 1.0 } else { 0.45 })
                            .on_click(cx.listener(|this, _, _, cx| this.join_selected(cx))),
                    )
            })
            .child(div().h(px(1.)).w_full().bg(rgb(theme::BORDER_SUBTLE)));

        let shown = if piece.gap { 0 } else { piece.tracks.len() };
        if shown > 0 {
            list = list.child(
                div()
                    .text_size(px(theme::TEXT_CAPTION))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::FG_SOFT))
                    .child("Audio"),
            );
        }
        // Master is rebuilt from the other tracks, so a multi-track clip edits those.
        let first = usize::from(piece.tracks.len() > 1);
        for (t, edit) in piece.tracks.iter().enumerate().take(shown).skip(first) {
            let in_mix = !edit.mute
                && !self.mix.get(t).is_some_and(|m| m.mute)
                && self.solo.is_none_or(|s| s == t);
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::SURFACE_INSET))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .child(
                        div().flex().flex_row().items_center().gap_2().child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if in_mix { theme::FG } else { theme::MUTED_FG }))
                                .child(track_label(source, t)),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(number_stepper(
                                format!("gain-{t}"),
                                edit.level(),
                                Stepper {
                                    min: -30.0,
                                    max: 12.0,
                                    step: 1.0,
                                    suffix: " dB",
                                    enabled: !edit.mute,
                                },
                                cx.listener(move |this, v: &f64, _, cx| {
                                    let v = *v;
                                    this.edit_track(i, t, cx, |e| e.set_piece_level(v));
                                }),
                            ))
                            .child(labeled_toggle(
                                ("mute", t),
                                "Mute",
                                edit.mute,
                                true,
                                cx.listener(move |this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.edit_track(i, t, cx, |e| e.mute = on);
                                }),
                            )),
                    ),
            );
        }
        Some(
            list.children(piece.gap.then(|| {
                div()
                    .text_size(px(theme::TEXT_CAPTION))
                    .line_height(px(17.))
                    .text_color(rgb(theme::MUTED_FG))
                    .child("Drag the gap's edges on the timeline to change its length")
            }))
            .into_any_element(),
        )
    }
}
