//! Video preview viewport, transport controls, fullscreen view, volume/mute state, and keyboard
//! shortcuts.

use gpui::{
    Context, FontWeight, ImageSource, InteractiveElement as _, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement, Role, SharedString,
    StatefulInteractiveElement as _, Styled, StyledImage as _, Window, canvas, div, img, px, rgb,
    rgba, transparent_black,
};
use zc_core::Hns;
use zc_core::settings::PlayerSettings;

use super::model;
use super::player::{
    self, Item, clamp_volume, pause_on_focus_loss, step_volume, volume_gain, volume_icon,
};
use super::{
    EditorView, PERSIST_DEBOUNCE, STEP_COARSE, STEP_FINE, TICK, TINTS, VIDEO_MIN, VOLUME_STEP,
    build_piece_sounds, button_enabled, can_stop, clock, muted,
};
use crate::ui::components::{
    button::{button, button_ghost_icon, button_icon, button_primary_icon},
    card::kbd,
    slider::slider,
};
use crate::ui::icons::icon;
use crate::ui::{tabular_features, theme};

impl EditorView {
    /// Shows the picture over the whole window (and the window itself fullscreen) or puts it back.
    pub(super) fn set_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.fullscreen = on;
        if window.is_fullscreen() != on {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    /// Pauses and shows the frame at timeline time `t`.
    pub(super) fn seek(&mut self, t: Hns, cx: &mut Context<Self>) {
        let t = t.clamp(Hns::ZERO, self.timeline.total());
        let Some((i, _)) = self.timeline.locate(t) else { return };
        if self.ffmpeg.is_none() {
            return;
        }
        if self.scrubbing && self.player.busy() {
            // A still is still decoding: keep only the latest time, the tick shows it next.
            self.player.playhead = t;
            self.scrub_pending = Some(t);
        } else {
            self.show_still(t);
        }
        if self.selected != Some(i) {
            self.selected_point = None;
        }
        self.selected = Some(i);
        self.ensure_ticking(cx);
        cx.notify();
    }

    /// Pauses and starts decoding the frame at timeline time `t`.
    fn show_still(&mut self, t: Hns) {
        let Some((i, src)) = self.timeline.locate(t) else { return };
        let Some(ffmpeg) = self.ffmpeg.as_ref() else { return };
        let piece = &self.timeline.pieces[i];
        if piece.gap {
            self.player.show_black(t);
        } else {
            self.player.show_at(ffmpeg, &self.sources[piece.source].path, src, t);
        }
    }

    /// Starts a drag on the timeline that scrubs. Playback pauses so the drag shows stills, not a
    /// restart per move.
    pub(super) fn begin_scrub(&mut self) {
        self.scrubbing = true;
        self.scrub_resume = self.player.playing;
        if self.scrub_resume {
            self.player.pause();
        }
    }

    /// Ends a scrub: shows the last still, or resumes playing from it.
    pub(super) fn end_scrub(&mut self, cx: &mut Context<Self>) {
        if !self.scrubbing {
            return;
        }
        self.scrubbing = false;
        let pending = self.scrub_pending.take();
        if std::mem::take(&mut self.scrub_resume) {
            self.play_from(self.player.playhead, cx);
        } else if let Some(t) = pending {
            self.show_still(t);
            self.ensure_ticking(cx);
            cx.notify();
        }
    }

    /// Pauses when the OS window loses focus or is minimised, remembering that playback was
    /// running; never auto-resumes when focus returns.
    pub(super) fn handle_window_activation(&mut self, active: bool, cx: &mut Context<Self>) {
        self.window_active = active;
        if pause_on_focus_loss(self.player.playing, active, &mut self.paused_on_blur) {
            self.player.pause();
            cx.notify();
        }
    }

    /// Starts playback from timeline position `at`.
    pub(super) fn play_from(&mut self, at: Hns, cx: &mut Context<Self>) {
        let Some((first, src)) = self.timeline.locate(at) else { return };
        let Some(ffmpeg) = self.ffmpeg.as_ref() else { return };
        self.paused_on_blur = false;
        self.sync_live_mix();
        let items: Vec<Item> = self
            .timeline
            .pieces
            .iter()
            .enumerate()
            .skip(first)
            .map(|(n, piece)| {
                let from = if n == first { src } else { piece.a };
                if piece.gap {
                    return Item::gap(from, piece.b);
                }
                // Pass unmixed piece tracks + solo=None so `LiveMixState` applies Mute/Solo/Gain
                // atomically on the mixer thread without ever restarting ffmpeg or WASAPI.
                let (sounds, _) = build_piece_sounds(&piece.tracks, from - piece.a, None);
                Item {
                    path: self.sources[piece.source].path.clone(),
                    from,
                    to: piece.b,
                    sounds,
                    solo: None,
                }
            })
            .collect();
        self.player.play(ffmpeg, items, at);
        self.ensure_ticking(cx);
        cx.notify();
    }

    /// Restarts playback at the current playhead if currently playing, so audio edits take effect
    /// immediately.
    pub(super) fn restart_if_playing(&mut self, cx: &mut Context<Self>) {
        if self.player.playing {
            self.play_from(self.player.playhead, cx);
        }
    }

    /// Play from the playhead, or pause. At the very end it starts over.
    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.player.playing {
            self.player.pause();
            cx.notify();
            return;
        }
        let total = self.timeline.total();
        let mut at = self.player.playhead;
        if total - at < Hns::from_millis(200) {
            at = Hns::ZERO;
        }
        self.play_from(at, cx);
    }

    /// Stops playback, shuts down preview audio, and seeks the playhead to the start of the
    /// timeline.
    fn stop(&mut self, cx: &mut Context<Self>) {
        let ready = self.ffmpeg.is_some() && !self.timeline.pieces.is_empty();
        if !can_stop(ready, self.player.playing, self.player.playhead) {
            return;
        }
        self.paused_on_blur = false;
        self.scrubbing = false;
        self.scrub_resume = false;
        self.scrub_pending = None;
        self.player.pause();
        if self.timeline.locate(Hns::ZERO).is_some() {
            self.seek(Hns::ZERO, cx);
        } else {
            self.player.playhead = Hns::ZERO;
            cx.notify();
        }
    }

    /// Starts the task that refreshes the picture while the player has work, unless one runs.
    fn ensure_ticking(&mut self, cx: &mut Context<Self>) {
        if self.ticking || !self.player.busy() {
            return;
        }
        self.ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let keep = this
                    .update(cx, |this, cx| {
                        if !this.player.busy() {
                            this.ticking = false;
                            return false;
                        }
                        let mut busy = this.player.tick();
                        if !busy && let Some(t) = this.scrub_pending.take() {
                            this.show_still(t);
                            busy = this.player.busy();
                        }
                        if this.player.playing {
                            let next_sel = this.timeline.locate(this.player.playhead).map(|l| l.0);
                            if this.selected != next_sel {
                                this.selected_point = None;
                            }
                            this.selected = next_sel;
                            if this.zoom > 1.01 && this.scrollbar_drag.is_none() {
                                let vw = this.viewport_width();
                                this.pan_x = model::auto_scroll_pan(
                                    this.to_disp(this.player.playhead),
                                    this.disp_total(),
                                    vw,
                                    this.zoom,
                                    this.pan_x,
                                );
                            }
                        }
                        cx.notify();
                        if !busy {
                            this.ticking = false;
                        }
                        busy
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// Hydrates the saved preview volume once. Not from `open`, which runs while the app is
    /// borrowed; the first render is safe.
    pub(super) fn load_volume_prefs(&mut self, cx: &mut Context<Self>) {
        if self.prefs_loaded {
            return;
        }
        let Some(app) = self.app.upgrade() else { return };
        let prefs = app.read(cx).settings.editor_volume;
        self.prefs_loaded = true;
        self.volume = clamp_volume(prefs.volume);
        self.last_volume = self.volume.max(1);
        self.muted = prefs.muted;
        self.apply_gain();
    }

    /// Hands the preview its master gain and syncs all live mixer state atomically.
    fn apply_gain(&self) {
        self.player.set_gain(volume_gain(self.volume, self.muted));
    }

    /// Pushes current `solo`, per-track `mix`, and master preview volume to the lock-free
    /// [`LiveMixState`](player::LiveMixState) read directly by the PCM mixer thread (zero restarts, zero stutter).
    pub(super) fn sync_live_mix(&self) {
        let live = self.player.live_mix();
        live.set_preview_gain(volume_gain(self.volume, self.muted));
        live.set_solo(self.solo);
        for t in 0..self.mix.len().max(player::MAX_LIVE_TRACKS) {
            let m = self.mix.get(t).copied().unwrap_or_default();
            live.set_track(t, m.mute, m.gain_db);
        }
    }

    /// Copies the volume into the app's settings and draft (so a later Settings save keeps it)
    /// and, when `write_disk`, saves `settings.toml`.
    fn sync_volume_prefs(&mut self, write_disk: bool, cx: &mut Context<Self>) {
        let prefs = PlayerSettings { volume: self.volume, muted: self.muted };
        let dirty = self.prefs_dirty;
        let _ = self.app.update(cx, |app, _| {
            let changed = app.settings.editor_volume != prefs;
            app.settings.editor_volume = prefs;
            app.draft.settings.editor_volume = prefs;
            if write_disk
                && (changed || dirty)
                && let Err(e) = crate::settings_store::save(&app.paths.settings_file, &app.settings)
            {
                tracing::warn!(error = %e, "could not save the editor volume");
            }
        });
        self.prefs_dirty = !write_disk;
    }

    /// Saves the volume to disk shortly after the last change, so a slider drag or a held key
    /// writes once.
    fn schedule_volume_save(&mut self, cx: &mut Context<Self>) {
        self.sync_volume_prefs(false, cx);
        self.persist_gen = self.persist_gen.wrapping_add(1);
        let save_gen = self.persist_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PERSIST_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                if this.persist_gen == save_gen && this.prefs_dirty {
                    this.sync_volume_prefs(true, cx);
                }
            });
        })
        .detach();
    }

    /// Sets the volume from the slider. Raising it above 0 unmutes.
    fn set_volume(&mut self, percent: u8, cx: &mut Context<Self>) {
        let pct = clamp_volume(percent);
        if pct > 0 {
            self.muted = false;
            self.last_volume = pct;
        }
        self.volume = pct;
        self.apply_gain();
        self.schedule_volume_save(cx);
        cx.notify();
    }

    /// `M` and the speaker button. Unmuting from a volume dragged to 0 returns to the last
    /// audible level, so the button always makes sound.
    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.muted || self.volume == 0 {
            self.muted = false;
            if self.volume == 0 {
                self.volume = self.last_volume.clamp(1, 100);
            }
        } else {
            self.muted = true;
        }
        self.apply_gain();
        self.persist_gen = self.persist_gen.wrapping_add(1);
        self.sync_volume_prefs(true, cx);
        cx.notify();
    }

    /// Up and Down: steps the volume. Raising it unmutes.
    fn adjust_volume(&mut self, delta: i32, cx: &mut Context<Self>) {
        let next = step_volume(self.volume, delta);
        if delta > 0 {
            self.muted = false;
        }
        if next > 0 {
            self.last_volume = next;
        }
        self.volume = next;
        self.apply_gain();
        self.schedule_volume_save(cx);
        cx.notify();
    }

    /// Leaves the plain player for the full editor, on the same clip and place.
    fn start_editing(&mut self, cx: &mut Context<Self>) {
        self.editing = true;
        cx.notify();
    }

    pub(super) fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let no_mods =
            !(k.modifiers.control || k.modifiers.alt || k.modifiers.platform || k.modifiers.shift);
        let plain = !(k.modifiers.control || k.modifiers.alt || k.modifiers.platform);
        match k.key.as_str() {
            // Esc drops a piece being dragged back where it was.
            "escape" if self.moving.is_some() => {
                self.moving = None;
                cx.notify();
            }
            "f" if plain => self.set_fullscreen(!self.fullscreen, window, cx),
            "escape" if self.fullscreen => self.set_fullscreen(false, window, cx),
            "space" | "k" if plain => self.toggle_play(cx),
            "left" if no_mods => {
                let target = (self.player.playhead - STEP_FINE).max(Hns::ZERO);
                self.seek(target, cx);
            }
            "right" if no_mods => {
                let target = (self.player.playhead + STEP_FINE).min(self.timeline.total());
                self.seek(target, cx);
            }
            "left" if k.modifiers.shift && !k.modifiers.control && !k.modifiers.alt => {
                let target = (self.player.playhead - STEP_COARSE).max(Hns::ZERO);
                self.seek(target, cx);
            }
            "right" if k.modifiers.shift && !k.modifiers.control && !k.modifiers.alt => {
                let target = (self.player.playhead + STEP_COARSE).min(self.timeline.total());
                self.seek(target, cx);
            }
            "home" if plain => self.seek(Hns::ZERO, cx),
            "end" if plain => {
                let total = self.timeline.total();
                self.seek(total, cx);
            }
            // The preview volume. The editor has no text field, so these keys are always free.
            "m" if plain => self.toggle_mute(cx),
            "up" if plain => self.adjust_volume(VOLUME_STEP, cx),
            "down" if plain => self.adjust_volume(-VOLUME_STEP, cx),
            // Watching is only watching: the editing keys wait for the Edit button.
            _ if !self.editing => {}
            "escape" if plain && self.sel.is_some() => {
                self.sel = None;
                self.sel_anchor = None;
                cx.notify();
            }
            "escape" if plain && self.range.is_some() => {
                self.range = None;
                self.ranging = false;
                cx.notify();
            }
            "escape" if plain && self.selected_point.is_some() => {
                self.selected_point = None;
                cx.notify();
            }
            "g" if plain => self.gap_selection(cx),
            "delete" | "backspace" if plain && self.sel.is_some() => self.cut_selection(cx),
            "delete" | "backspace" if plain && self.range.is_some() => self.silence_range(cx),
            "delete" | "backspace" if plain => self.delete_selected(cx),
            "s" if plain => self.split(cx),
            "i" if plain => self.trim_selected_to_playhead(true, cx),
            "o" if plain => self.trim_selected_to_playhead(false, cx),
            "j" if plain => self.join_selected(cx),
            "=" | "+" if !k.modifiers.alt => self.zoom_around_playhead(1.5, cx),
            "-" if !k.modifiers.alt => self.zoom_around_playhead(1.0 / 1.5, cx),
            "0" if !k.modifiers.alt => self.zoom_fit(cx),
            "left" if k.modifiers.alt && !k.modifiers.control => self.shift_selected(-1, cx),
            "right" if k.modifiers.alt && !k.modifiers.control => self.shift_selected(1, cx),
            "z" if k.modifiers.control && !k.modifiers.alt => {
                self.step_history(k.modifiers.shift, cx);
            }
            "y" if k.modifiers.control => self.step_history(true, cx),
            "s" if k.modifiers.control && !k.modifiers.alt => self.done(cx),
            "v" if k.modifiers.control => self.paste(cx),
            _ => {}
        }
    }

    /// Transport Stop button matching the Play button's geometry, muted and non-interactive when
    /// already stopped at the start of the timeline.
    fn stop_button(&self, id: &'static str, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let ready = self.ffmpeg.is_some() && !self.timeline.pieces.is_empty();
        let enabled = can_stop(ready, self.player.playing, self.player.playhead);
        let base = div()
            .id(id)
            .tab_stop(enabled)
            .border_1()
            .focus_visible(|s| s.border_color(rgb(theme::RING)))
            .role(Role::Button)
            .aria_label("Stop")
            .w(px(40.))
            .h(px(theme::CONTROL_H))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS_MD));
        if enabled {
            base.bg(rgb(theme::SURFACE_RAISED))
                .border_color(rgb(theme::INPUT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::ACCENT)).border_color(rgb(theme::BORDER_STRONG)))
                .active(|s| {
                    s.bg(rgb(theme::SURFACE_ACTIVE)).border_color(rgb(theme::BORDER_STRONG))
                })
                .child(icon("square", theme::FG).size(px(14.)))
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            base.bg(rgb(theme::MUTED))
                .border_color(rgb(theme::BORDER_SUBTLE))
                .opacity(0.55)
                .cursor_default()
                .child(icon("square", theme::TEXT_DIM).size(px(14.)))
        }
    }

    /// The picture, with centered transport underneath and quick playhead tools.
    pub(super) fn player_view(&self, height: Option<f32>, cx: &mut Context<Self>) -> gpui::Div {
        let mut video = div()
            .w_full()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::VIDEO_BG))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center();
        video = match height {
            // In page-scroll mode, a flex column would squeeze the picture without a fixed height.
            Some(h) => video.h(px(h)).flex_none(),
            None => video.flex_1().min_h(px(VIDEO_MIN)),
        };
        let video = match &self.player.shown {
            Some(frame) => video.child(
                img(ImageSource::Render(frame.clone()))
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Contain),
            ),
            None => video.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(icon("film", theme::MUTED_FG).size(px(24.)))
                    .child(muted("Loading the picture.")),
            ),
        };
        let total = self.timeline.total();
        let play_label: SharedString = if self.player.playing { "Pause" } else { "Play" }.into();
        let play = div()
            .id("editor-play")
            .tab_stop(true)
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|s| s.border_color(rgb(theme::RING)))
            .role(Role::Button)
            .aria_label(play_label)
            .w(px(40.))
            .h(px(theme::CONTROL_H))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS_MD))
            .bg(rgb(theme::PRIMARY))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::PRIMARY_HOVER)))
            .active(|s| s.bg(rgb(theme::PRIMARY_ACTIVE)))
            .child(icon(if self.player.playing { "pause" } else { "play" }, theme::PRIMARY_FG))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)));

        let timecode = div()
            .h(px(theme::CONTROL_H))
            .px_3()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .rounded(px(theme::RADIUS_MD))
            .bg(rgb(theme::SURFACE_INSET))
            .border_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .text_size(px(theme::TEXT_CAPTION))
            .font_features(tabular_features())
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::FG))
                    .child(clock(self.player.playhead)),
            )
            .child(div().text_color(rgb(theme::TEXT_DIM)).child("/"))
            .child(div().text_color(rgb(theme::MUTED_FG)).child(clock(total)));

        let left_tools = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .children(self.editing.then(|| {
                let can_in_out = self.selected.is_some();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        button_enabled("editor-trim-in", "Trim In", can_in_out)
                            .aria_label("Trim selected piece start to playhead (I)")
                            .child(kbd("I"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trim_selected_to_playhead(true, cx);
                            })),
                    )
                    .child(
                        button_enabled("editor-trim-out", "Trim Out", can_in_out)
                            .aria_label("Trim selected piece end to playhead (O)")
                            .child(kbd("O"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trim_selected_to_playhead(false, cx);
                            })),
                    )
            }))
            .children((self.editing && self.sel.filter(|(a, b)| a != b).is_some()).then(|| {
                div().flex().flex_row().items_center().gap_1().child(
                    button("editor-make-gap", "Make gap")
                        .aria_label("Replace the picked range with a black gap (G)")
                        .child(icon("square", theme::FG_SOFT).size(px(14.)))
                        .on_click(cx.listener(|this, _, _, cx| this.gap_selection(cx))),
                )
            }));

        let center_transport = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap_2()
            .child(play)
            .child(self.stop_button("editor-stop", cx));

        let shown_volume = if self.muted { 0 } else { self.volume };
        let mute_aria: SharedString =
            if self.muted || self.volume == 0 { "Unmute (M)" } else { "Mute (M)" }.into();
        let speaker = div()
            .id("editor-mute")
            .tab_stop(true)
            .role(Role::Button)
            .aria_label(mute_aria)
            .w(px(theme::CONTROL_H))
            .h(px(theme::CONTROL_H))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS_MD))
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|s| s.border_color(rgb(theme::RING)))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::ACCENT)))
            .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)))
            .child(icon(
                volume_icon(self.volume, self.muted),
                if shown_volume == 0 { theme::MUTED_FG } else { theme::FG_SOFT },
            ))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx)));
        let view = cx.entity().downgrade();
        let volume_slider = slider(
            "editor-volume-slider",
            f32::from(shown_volume) / 100.0,
            &self.volume_slider,
            move |frac, _, cx| {
                let pct = (frac * 100.0).round() as u8;
                let _ = view.update(cx, |this, cx| this.set_volume(pct, cx));
            },
        )
        .w(px(108.))
        .min_w(px(88.))
        .flex_none()
        .role(Role::Slider)
        .aria_label(SharedString::from(format!("Preview volume, {shown_volume}%")));
        let volume_ctl = div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap_1()
            .child(speaker)
            .child(volume_slider)
            .child(
                div()
                    .w(px(34.))
                    .text_size(px(theme::TEXT_CAPTION))
                    .font_features(tabular_features())
                    .text_color(rgb(theme::MUTED_FG))
                    .child(format!("{shown_volume}%")),
            );

        let right_tools = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_2()
            .child(timecode)
            .child(volume_ctl)
            .child(
                button_ghost_icon("editor-fullscreen", "fullscreen", "")
                    .aria_label("Fullscreen (F)")
                    .child(kbd("F"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.set_fullscreen(true, window, cx)),
                    ),
            )
            .children((!self.editing).then(|| {
                button_primary_icon("editor-edit", "pen", "Edit")
                    .on_click(cx.listener(|this, _, _, cx| this.start_editing(cx)))
            }));

        let controls = div()
            .flex_none()
            .w_full()
            .px_3()
            .py_2()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::CARD))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(left_tools)
            .child(center_transport)
            .child(right_tools);

        let mut out = if height.is_none() {
            div().size_full().min_h_0().flex().flex_col().gap_2().child(video).child(controls)
        } else {
            div().flex().flex_col().gap_2().child(video).child(controls)
        };
        if !self.editing {
            out = out.child(
                muted(
                    "Space plays, F toggles fullscreen. Click Edit to cut, trim and adjust audio.",
                )
                .flex_none(),
            );
        }
        out
    }

    /// The picture over the whole editor: play, the time, and a bar of the pieces to seek by, so
    /// an edit can be watched at full size. Esc or F goes back.
    pub(super) fn full_view(&self, cx: &mut Context<Self>) -> gpui::Div {
        let total = self.timeline.total();
        let bar = self.full_bar.clone();
        let width = f32::from(bar.get().size.width).max(1.0);
        let mut strip = div()
            .id("editor-full-bar")
            .aria_label("Seek timeline")
            .relative()
            .w_full()
            .h(px(28.))
            .rounded(px(theme::RADIUS_SM))
            .bg(rgb(theme::SURFACE_INSET))
            .overflow_hidden()
            .cursor_pointer()
            .child(canvas(move |b, _, _| bar.set(b), |_, (), _, _| {}).absolute().size_full())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.begin_scrub();
                    let bounds = this.full_bar.get();
                    let x = f32::from(ev.position.x - bounds.origin.x);
                    let t =
                        model::x_to_time(x, this.timeline.total(), f32::from(bounds.size.width));
                    this.seek(t, cx);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                let bounds = this.full_bar.get();
                let w = f32::from(bounds.size.width).max(1.0);
                let x = f32::from(ev.position.x - bounds.origin.x);
                let frac = (x / w).clamp(0.0, 1.0);
                if this.full_hover_frac.is_none_or(|prev| (prev - frac).abs() > 0.002) {
                    this.full_hover_frac = Some(frac);
                    cx.notify();
                }
                if this.scrubbing && ev.dragging() {
                    let t = model::x_to_time(x, this.timeline.total(), w);
                    this.seek(t, cx);
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered && this.full_hover_frac.take().is_some() {
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)));
        for (i, piece) in self.timeline.pieces.iter().enumerate() {
            let x0 = model::time_to_x(self.timeline.start_of(i), total, width);
            let x1 = model::time_to_x(self.timeline.start_of(i) + piece.span(), total, width);
            strip =
                strip.child(
                    div().absolute().left(px(x0)).w(px((x1 - x0 - 1.0).max(1.0))).h_full().bg(rgb(
                        if self.selected == Some(i) { theme::BRAND } else { TINTS[i % 2] },
                    )),
                );
        }
        if let Some(frac) = self.full_hover_frac
            && total > Hns::ZERO
        {
            let hx = (frac * width).clamp(0.0, width);
            let hover_t = Hns::from_ticks((total.ticks() as f64 * f64::from(frac)).round() as i64);
            let pill_x = if hx + 64.0 > width { (hx - 58.0).max(2.0) } else { hx + 6.0 };
            strip = strip
                .child(
                    div()
                        .absolute()
                        .left(px(hx - 0.5))
                        .top_0()
                        .w(px(1.))
                        .h_full()
                        .bg(rgb(theme::MUTED_FG)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(pill_x))
                        .top(px(4.))
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(theme::RADIUS_SM))
                        .bg(rgba(theme::SCRIM))
                        .text_size(px(theme::TEXT_MICRO))
                        .font_features(tabular_features())
                        .text_color(rgb(theme::FG))
                        .child(clock(hover_t)),
                );
        }
        let ph_x = model::time_to_x(self.player.playhead, total, width);
        strip = strip
            .child(div().absolute().left(px(ph_x - 1.0)).w(px(2.)).h_full().bg(rgb(theme::FG)));
        let picture = match &self.player.shown {
            Some(frame) => div().flex_1().min_h_0().child(
                img(ImageSource::Render(frame.clone()))
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Contain),
            ),
            None => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(muted("Loading the picture.")),
        };
        let play_label: SharedString = if self.player.playing { "Pause" } else { "Play" }.into();
        let play = div()
            .id("editor-full-play")
            .tab_stop(true)
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|s| s.border_color(rgb(theme::RING)))
            .role(Role::Button)
            .aria_label(play_label)
            .w(px(40.))
            .h(px(theme::CONTROL_H))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS_MD))
            .bg(rgb(theme::PRIMARY))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::PRIMARY_HOVER)))
            .active(|s| s.bg(rgb(theme::PRIMARY_ACTIVE)))
            .child(icon(if self.player.playing { "pause" } else { "play" }, theme::PRIMARY_FG))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)));
        let piece_badge = self.selected.map(|i| {
            div()
                .px_2()
                .py(px(2.))
                .rounded(px(theme::RADIUS_SM))
                .bg(rgb(theme::BRAND_SOFT))
                .border_1()
                .border_color(rgb(theme::BRAND_BORDER))
                .text_size(px(theme::TEXT_CAPTION))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme::BRAND))
                .child(self.timeline.title(i))
        });
        let shown_volume = if self.muted { 0 } else { self.volume };
        let full_speaker = div()
            .id("editor-full-mute")
            .tab_stop(true)
            .role(Role::Button)
            .aria_label(if self.muted || self.volume == 0 { "Unmute (M)" } else { "Mute (M)" })
            .w(px(theme::CONTROL_H))
            .h(px(theme::CONTROL_H))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS_MD))
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|s| s.border_color(rgb(theme::RING)))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::ACCENT)))
            .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)))
            .child(icon(
                volume_icon(self.volume, self.muted),
                if shown_volume == 0 { theme::MUTED_FG } else { theme::FG_SOFT },
            ))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx)));
        let view = cx.entity().downgrade();
        let full_vol_slider = slider(
            "editor-full-volume-slider",
            f32::from(shown_volume) / 100.0,
            &self.full_volume_slider,
            move |frac, _, cx| {
                let pct = (frac * 100.0).round() as u8;
                let _ = view.update(cx, |this, cx| this.set_volume(pct, cx));
            },
        )
        .w(px(96.))
        .min_w(px(72.))
        .flex_none()
        .role(Role::Slider)
        .aria_label(SharedString::from(format!("Preview volume, {shown_volume}%")));
        let full_volume_ctl = div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap_1()
            .child(full_speaker)
            .child(full_vol_slider)
            .child(
                div()
                    .w(px(34.))
                    .text_size(px(theme::TEXT_CAPTION))
                    .font_features(tabular_features())
                    .text_color(rgb(theme::MUTED_FG))
                    .child(format!("{shown_volume}%")),
            );
        let bar_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_features(tabular_features())
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::FG))
                                    .child(clock(self.player.playhead)),
                            )
                            .child(div().text_color(rgb(theme::TEXT_DIM)).child("/"))
                            .child(div().text_color(rgb(theme::MUTED_FG)).child(clock(total))),
                    )
                    .children(piece_badge),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(play)
                    .child(self.stop_button("editor-full-stop", cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(full_volume_ctl)
                    .child(
                        button_icon("editor-full-exit", "exit-fullscreen", "Exit fullscreen")
                            .child(kbd("Esc"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_fullscreen(false, window, cx)
                            })),
                    ),
            );
        div()
            .size_full()
            .bg(rgb(theme::VIDEO_BG))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(picture)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(theme::RADIUS))
                    .bg(rgb(theme::CARD))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(strip)
                    .child(bar_row),
            )
    }
}
