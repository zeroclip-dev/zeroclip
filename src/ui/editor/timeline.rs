//! Timeline coordinate mapping, zoom/pan, editing mutations, undo/redo history, mouse
//! interactions, audio track mixer controls, and timeline canvas rendering.

use gpui::{
    BorderStyle, Bounds, Context, Corners, Edges, FontWeight, ImageSource, InteractiveElement as _,
    MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement, PathBuilder, Pixels,
    Role, ScrollDelta, ScrollWheelEvent, SharedString, StatefulInteractiveElement as _, Styled,
    StyledImage as _, canvas, div, fill, img, point, px, quad, rgb, rgba, size, transparent_black,
};
use zc_core::Hns;

use super::model::{self, Piece, TrackEdit, TrackMix};
use super::{
    BAR_STEP, EditorView, FALLBACK_WIDTH, HANDLE_W, HEAD_HEIGHT, HistorySnapshot, HoverEnvelope,
    LANE_HEIGHT, MIX_MAX_DB, MIX_MIN_DB, MOVE_THRESHOLD, MoveDrag, PointDrag, RULER_HEIGHT,
    SNAP_PX, THUMB_W, TINTS, TrimDrag, VIDEO_LANE_HEIGHT, button_enabled, clock, muted,
    thumb_tiles, track_label, track_name, with_alpha,
};
use crate::ui::components::{
    button::{button, button_icon},
    card::kbd,
    slider::{SliderState, slider},
};
use crate::ui::icons::icon;
use crate::ui::{tabular_features, theme};

impl EditorView {
    pub(super) fn viewport_width(&self) -> f32 {
        let measured = f32::from(self.strip.get().size.width);
        if measured > 0.0 {
            measured
        } else if self.drawn_width > 0.0 {
            self.drawn_width
        } else {
            FALLBACK_WIDTH
        }
    }

    /// Sets zoom centered on viewport-local `anchor_x` (px from strip left).
    pub(super) fn set_zoom_at(&mut self, new_zoom: f32, anchor_x: f32, cx: &mut Context<Self>) {
        let vw = self.viewport_width();
        let next = new_zoom.clamp(model::MIN_ZOOM, model::MAX_ZOOM);
        self.pan_x = model::pan_for_anchored_zoom(self.zoom, next, self.pan_x, anchor_x, vw);
        self.zoom = next;
        cx.notify();
    }

    /// Zooms around the playhead (if visible) or center of the viewport.
    pub(super) fn zoom_around_playhead(&mut self, factor: f32, cx: &mut Context<Self>) {
        let vw = self.viewport_width();
        let ph_disp = self.to_disp(self.player.playhead);
        let ph_x = model::disp_to_viewport_x(ph_disp, self.disp_total(), vw, self.zoom, self.pan_x);
        let anchor = if ph_x >= 0.0 && ph_x <= vw { ph_x } else { vw * 0.5 };
        self.set_zoom_at(model::zoom_step(self.zoom, factor), anchor, cx);
    }

    /// Fits the entire timeline in the viewport (`zoom = 1.0`).
    pub(super) fn zoom_fit(&mut self, cx: &mut Context<Self>) {
        self.zoom = model::MIN_ZOOM;
        self.pan_x = 0.0;
        cx.notify();
    }

    /// Pans the zoomed timeline horizontally by `delta_px`.
    pub(super) fn pan_by(&mut self, delta_px: f32, cx: &mut Context<Self>) {
        let vw = self.viewport_width();
        self.pan_x = model::clamp_pan(self.pan_x + delta_px, vw, self.zoom);
        cx.notify();
    }

    /// How much room the selected piece's trimmed-off parts get on the timeline (left, right):
    /// they show as gray around it, so trimming doesn't zoom the picture in. Capped, so a short
    /// piece of a long recording isn't a sliver. None while an edge is being dragged.
    fn ghost(&self) -> (Hns, Hns) {
        let Some(i) = self.selected.filter(|_| self.trim.is_none()) else {
            return (Hns::ZERO, Hns::ZERO);
        };
        let Some(piece) = self.timeline.pieces.get(i).filter(|p| !p.gap) else {
            return (Hns::ZERO, Hns::ZERO);
        };
        let Some(source) = self.sources.get(piece.source) else { return (Hns::ZERO, Hns::ZERO) };
        let cap = Hns::from_secs_f64((piece.span().as_secs_f64() * 4.0).max(10.0));
        let held = self
            .ghost_hold
            // ponytail: matched by range, not index, so a reorder keeps the held room; two
            // pieces with the identical range would share it.
            .filter(|h| h.1 == piece.a && h.2 == piece.b)
            .map(|h| (h.3, h.4));
        let side = |cut: Hns, hold: Option<Hns>| {
            if let Some(h) = hold {
                h.min(cut)
            } else if cut < Hns::from_millis(200) {
                Hns::ZERO
            } else {
                cut.min(cap)
            }
        };
        // A side cut straight from its neighbour (a split) gets no gray room: it would look like a
        // gap between the two halves.
        let (seam_l, seam_r) = self.timeline.seams(i);
        (
            if seam_l { Hns::ZERO } else { side(piece.a, held.map(|h| h.0)) },
            if seam_r {
                Hns::ZERO
            } else {
                side((source.info.duration - piece.b).max(Hns::ZERO), held.map(|h| h.1))
            },
        )
    }

    /// Timeline time to the time on the drawn scale, which has the gray room added.
    pub(super) fn to_disp(&self, t: Hns) -> Hns {
        let (gl, gr) = self.ghost();
        let Some(i) = self.selected.filter(|i| *i < self.timeline.pieces.len()) else { return t };
        let s = self.timeline.start_of(i);
        let e = s + self.timeline.pieces[i].span();
        if t < s {
            t
        } else if t < e {
            t + gl
        } else {
            t + gl + gr
        }
    }

    /// The drawn scale's length.
    pub(super) fn disp_total(&self) -> Hns {
        let (gl, gr) = self.ghost();
        self.timeline.total() + gl + gr
    }

    /// The reverse of `to_disp`; a spot in the gray room is the piece's nearest edge.
    fn undisp(&self, d: Hns) -> Hns {
        let (gl, gr) = self.ghost();
        let Some(i) = self.selected.filter(|i| *i < self.timeline.pieces.len()) else { return d };
        let s = self.timeline.start_of(i);
        let e = s + self.timeline.pieces[i].span();
        if d < s {
            d
        } else if d < s + gl {
            s
        } else if d < e + gl {
            d - gl
        } else if d < e + gl + gr {
            e
        } else {
            d - gl - gr
        }
    }

    pub(super) fn time_at(&self, x: Pixels) -> Hns {
        let bounds = self.strip.get();
        let vw = f32::from(bounds.size.width).max(1.0);
        let disp = model::viewport_x_to_disp(
            f32::from(x - bounds.origin.x),
            self.disp_total(),
            vw,
            self.zoom,
            self.pan_x,
        );
        self.undisp(disp)
    }

    /// Returns whether any interactive drag/scrub was active on entry.
    pub(super) fn release(&mut self, cx: &mut Context<Self>) {
        let was_active = self.sel_anchor.is_some()
            || self.moving.is_some()
            || self.drag.is_some()
            || self.trim.is_some()
            || self.ranging
            || self.scrubbing
            || self.scrollbar_drag.is_some();

        self.scrollbar_drag = None;
        if self.sel_anchor.take().is_some() {
            let total = self.timeline.total();
            self.sel = self.sel.and_then(|(a, b)| model::clamp_range(a, b, total));
        }
        let mut click_seek = None;
        if let Some(m) = self.moving.take() {
            if m.active && m.target != m.from {
                self.commit_move(m.from, m.target, cx);
            } else if !m.active {
                click_seek = Some((m.from, m.click_t));
            }
        }
        let edited_audio = self.drag.as_ref().is_some_and(|d| d.before.is_none());
        let trim = self.trim.take();
        let trimmed = trim.as_ref().is_some_and(|t| t.before.is_none());
        if let Some(t) = trim.filter(|t| t.before.is_none())
            && let Some(p) = self.timeline.pieces.get(t.index)
        {
            let (gl, gr) = model::ghost_after_trim(t.gl, t.gr, t.orig.a, t.orig.b, p.a, p.b);
            self.ghost_hold = Some((t.index, p.a, p.b, gl, gr));
        }
        if trimmed {
            // The trim may have shortened the timeline under the playhead.
            self.player.playhead = self.player.playhead.min(self.timeline.total());
            self.restart_if_playing(cx);
        }
        self.end_scrub(cx);
        self.drag = None;
        self.ranging = false;
        // A click, not a drag: no range.
        if self.range.is_some_and(|(_, _, a, b)| b.max(a) - b.min(a) < Hns::from_millis(100)) {
            self.range = None;
        }
        if edited_audio {
            self.restart_if_playing(cx);
        }
        if let Some((piece_idx, t)) = click_seek {
            self.selected_point = None;
            self.seek(t, cx);
            if piece_idx < self.timeline.pieces.len() {
                self.selected = Some(piece_idx);
            }
        }
        if was_active {
            cx.notify();
        }
    }

    /// Silences the picked stretch of its track.
    pub(super) fn silence_range(&mut self, cx: &mut Context<Self>) {
        let Some((t, i, a, b)) = self.range.take() else { return };
        let Some(piece) = self.timeline.pieces.get(i) else { return };
        let span = piece.span();
        if t >= piece.tracks.len() {
            return;
        }
        self.checkpoint();
        if let Some(edit) = self.timeline.pieces.get_mut(i).and_then(|p| p.tracks.get_mut(t)) {
            edit.silence(a.min(b), a.max(b), span);
        }
        // Playback restarts at the playhead so the new edit is heard.
        let at = self.player.playhead;
        if self.player.playing {
            self.play_from(at, cx);
        } else {
            self.seek(at, cx);
        }
    }

    /// Where, in piece `i`, timeline x `x` falls, as time from the piece's start.
    pub(super) fn piece_time(&self, i: usize, x: Pixels) -> Hns {
        let Some(piece) = self.timeline.pieces.get(i) else { return Hns::ZERO };
        let t = self.time_at(x) - self.timeline.start_of(i);
        t.clamp(Hns::ZERO, piece.span())
    }

    /// Hit-tests audio lane `t` at window `(x, y)` for existing volume points and the envelope line.
    fn hit_test_lane_envelope(&self, t: usize, x: Pixels, y: Pixels) -> Option<HoverEnvelope> {
        const GRAB: f32 = 9.0;
        let here = self.time_at(x);
        let lane = self.lanes.borrow().get(t).copied()?;
        let (i, _) = self.timeline.locate(here)?;
        let piece = self.timeline.pieces.get(i)?;
        if piece.gap {
            return None;
        }
        let edit = piece.tracks.get(t)?;
        let span = piece.span();
        let bounds = self.strip.get();
        let vw = f32::from(bounds.size.width).max(1.0);
        let total = self.disp_total();
        let start = self.to_disp(self.timeline.start_of(i));
        let to_x =
            |at: Hns| model::disp_to_viewport_x(start + at, total, vw, self.zoom, self.pan_x);
        let (mx, my) = (f32::from(x - bounds.origin.x), f32::from(y - lane.origin.y));
        let y_of = |db: f64| model::db_to_frac(db) * LANE_HEIGHT;
        let line = edit.line(span);
        let near = |pt: &model::EnvPoint| {
            (to_x(pt.at) - mx).abs() <= GRAB && (y_of(pt.db) - my).abs() <= GRAB
        };
        let point = if edit.has_line() { line.iter().position(near) } else { None };
        let at = self.piece_time(i, x);
        let on_line = (y_of(edit.db_at(at)) - my).abs() <= GRAB && at > Hns::ZERO && at < span;
        if point.is_some() || on_line {
            let db = model::frac_to_db(my / LANE_HEIGHT);
            Some(HoverEnvelope { piece: i, track: t, at, db, point })
        } else {
            None
        }
    }

    /// Updates envelope hover highlight while moving over audio lanes.
    fn update_lane_hover(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let mut next = None;
        let lanes = self.lanes.borrow();
        for (t, lane) in lanes.iter().enumerate() {
            if lane.size.height > px(0.)
                && ev.position.y >= lane.origin.y
                && ev.position.y <= lane.origin.y + lane.size.height
            {
                drop(lanes);
                next = self.hit_test_lane_envelope(t, ev.position.x, ev.position.y);
                break;
            }
        }
        let changed = match (self.hover_env, next) {
            (None, None) => false,
            (Some(a), Some(b)) => {
                a.piece != b.piece
                    || a.track != b.track
                    || a.point != b.point
                    || (a.at - b.at).ticks().abs() > 200_000
            }
            _ => true,
        };
        if changed {
            self.hover_env = next;
            cx.notify();
        }
    }

    /// A press on audio lane `t`:
    /// - Double-click or Alt+Click on the envelope line inserts a volume keyframe.
    /// - Single-click on an existing point selects & drags it (Shift+Click removes interior point).
    /// - Shift+drag selects a track silence range (`self.range`).
    /// - Plain single-click / drag scrubs the playhead and selects the piece.
    fn press_lane(&mut self, t: usize, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        let here = self.time_at(ev.position.x);
        self.sel = None;
        let hit = self.hit_test_lane_envelope(t, ev.position.x, ev.position.y);
        if let Some(h) = hit
            && let Some(k) = h.point
        {
            self.selected = Some(h.piece);
            if ev.modifiers.shift {
                let len = self
                    .timeline
                    .pieces
                    .get(h.piece)
                    .and_then(|p| p.tracks.get(t))
                    .map_or(0, |e| e.points.len());
                if k != 0 && k + 1 != len {
                    self.checkpoint();
                    if let Some(edit) =
                        self.timeline.pieces.get_mut(h.piece).and_then(|p| p.tracks.get_mut(t))
                    {
                        edit.remove_point(k);
                    }
                    self.selected_point = None;
                    self.restart_if_playing(cx);
                }
            } else {
                self.selected_point = Some((h.piece, t, k));
                self.drag = Some(PointDrag {
                    piece: h.piece,
                    track: t,
                    point: k,
                    before: Some(self.snapshot()),
                });
            }
            cx.notify();
            return;
        }
        // Double-click or Alt+Click inserts a volume envelope keyframe on/near the line.
        if (ev.click_count >= 2 || ev.modifiers.alt)
            && let Some(h) = hit
        {
            let Some(span) = self.timeline.pieces.get(h.piece).map(Piece::span) else { return };
            self.checkpoint();
            self.selected = Some(h.piece);
            if let Some(edit) =
                self.timeline.pieces.get_mut(h.piece).and_then(|p| p.tracks.get_mut(t))
            {
                let k = edit.add_point(h.at, h.db, span);
                self.selected_point = Some((h.piece, t, k));
                self.drag = Some(PointDrag { piece: h.piece, track: t, point: k, before: None });
            }
            cx.notify();
            return;
        }
        if ev.modifiers.alt {
            let at = self.snapped_time_at(ev.position.x);
            self.begin_range(at);
            cx.notify();
            return;
        }
        if ev.modifiers.shift
            && let Some((i, _)) = self.timeline.locate(here)
            && !self.timeline.pieces[i].gap
        {
            let at = self.piece_time(i, ev.position.x);
            self.selected = Some(i);
            self.selected_point = None;
            self.range = Some((t, i, at, at));
            self.ranging = true;
            cx.notify();
            return;
        }
        // Plain click / drag scrubs the playhead and selects the piece cleanly.
        self.selected_point = None;
        self.range = None;
        self.begin_scrub();
        self.seek(here, cx);
    }

    /// Where piece `i` is drawn in viewport coordinates `(x0, x1)` when no edge is being dragged.
    fn piece_span_x(&self, i: usize) -> (f32, f32) {
        let vw = self.viewport_width();
        let total = self.disp_total();
        let start = self.to_disp(self.timeline.start_of(i));
        let end = start + self.timeline.pieces[i].span();
        (
            model::disp_to_viewport_x(start, total, vw, self.zoom, self.pan_x),
            model::disp_to_viewport_x(end, total, vw, self.zoom, self.pan_x),
        )
    }

    /// Follows the mouse while a pressed piece is dragged: once past the 8 px hysteresis threshold,
    /// works out where it would land.
    pub(super) fn drag_move(&mut self, ev: &MouseMoveEvent) {
        let Some(m) = self.moving.as_ref() else { return };
        let dx = f32::from(ev.position.x) - m.x0;
        if !m.active && dx.abs() < MOVE_THRESHOLD {
            return;
        }
        let from = m.from;
        if from >= self.timeline.pieces.len() {
            self.moving = None;
            return;
        }
        let mids: Vec<f32> = (0..self.timeline.pieces.len())
            .map(|i| {
                let (x0, x1) = self.piece_span_x(i);
                (x0 + x1) / 2.0
            })
            .collect();
        let target = model::move_target(&mids, from, mids[from] + dx);
        if let Some(m) = self.moving.as_mut() {
            m.active = true;
            m.dx = dx;
            m.target = target;
        }
    }

    /// Drops piece `from` at index `to`. One undo step.
    fn commit_move(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        self.checkpoint();
        let Some(j) = self.timeline.move_piece(from, to) else {
            self.undo.pop();
            return;
        };
        self.problem = None;
        self.range = None;
        let at = self.timeline.start_of(j);
        self.seek(at, cx);
        cx.notify();
    }

    /// Puts a black, silent gap after the selected piece, or at the boundary nearest the
    /// playhead when nothing is selected.
    fn add_gap(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self
            .selected
            .and_then(|i| self.timeline.pieces.get(i))
            .or_else(|| self.timeline.pieces.first())
            .map(|p| p.source)
        else {
            return;
        };
        let tracks = self.timeline.pieces.first().map_or(0, |p| p.tracks.len());
        let at = match self.selected.filter(|&i| i < self.timeline.pieces.len()) {
            Some(i) => i + 1,
            None => self.timeline.boundary_near(self.player.playhead),
        };
        self.checkpoint();
        let j = self.timeline.insert_gap(at, model::DEFAULT_GAP, source, tracks);
        self.problem = None;
        let start = self.timeline.start_of(j);
        self.seek(start, cx);
        cx.notify();
    }

    /// How much time [`SNAP_PX`] px of the timeline stand for.
    fn snap_tol(&self) -> Hns {
        let width = f64::from(f32::from(self.strip.get().size.width).max(1.0));
        Hns::from_ticks((self.disp_total().ticks() as f64 / width * f64::from(SNAP_PX)) as i64)
    }

    /// Timeline time under window x `x`, pulled onto a piece boundary when close to one.
    fn snapped_time_at(&self, x: Pixels) -> Hns {
        self.timeline.snap_time(self.time_at(x), self.snap_tol())
    }

    /// Starts picking a range at window x `x` (Alt+drag, or an edge of the range: `anchor` is then
    /// the fixed other edge).
    fn begin_range(&mut self, anchor: Hns) {
        self.sel = Some((anchor, anchor));
        self.sel_anchor = Some(anchor);
    }

    /// Moves the free edge of the range being picked to the mouse.
    pub(super) fn drag_range(&mut self, x: Pixels) {
        if let Some(anchor) = self.sel_anchor {
            self.sel = Some((anchor, self.snapped_time_at(x)));
        }
    }

    /// Cuts the picked range out and closes the timeline up. One undo step.
    pub(super) fn cut_selection(&mut self, cx: &mut Context<Self>) {
        self.edit_selection(cx, false);
    }

    /// Replaces the picked range with a black gap of the same length. One undo step.
    pub(super) fn gap_selection(&mut self, cx: &mut Context<Self>) {
        self.edit_selection(cx, true);
    }

    fn edit_selection(&mut self, cx: &mut Context<Self>, make_gap: bool) {
        self.sel_anchor = None;
        let Some((a, b)) = self.sel.take() else { return };
        self.checkpoint();
        let done =
            if make_gap { self.timeline.gap_range(a, b) } else { self.timeline.cut_range(a, b) };
        let Some((start, _)) = done else {
            self.undo.pop();
            return;
        };
        self.problem = None;
        self.range = None;
        self.selected_point = None;
        if self.timeline.pieces.is_empty() {
            self.selected = None;
            self.player.reset();
        } else {
            self.selected = self.timeline.locate(start).map(|l| l.0);
            self.seek(start, cx);
        }
        cx.notify();
    }

    /// Drags the grabbed piece edge to the mouse, from the piece as it was when grabbed.
    /// Defers pushing the undo snapshot until the piece actually changes.
    pub(super) fn drag_edge(&mut self, ev: &MouseMoveEvent) {
        let Some(t) = self.trim.as_mut() else { return };
        let Some(source) = self.sources.get(t.orig.source) else { return };
        let by = Hns::from_ticks((f64::from(f32::from(ev.position.x) - t.x0) * t.per_px) as i64);
        // Extending is limited to the visible ghost room, so the piece never overlaps a neighbour.
        let (a, b) = if t.left {
            ((t.orig.a + by).max(t.orig.a - t.gl), t.orig.b)
        } else {
            (t.orig.a, (t.orig.b + by).min(t.orig.b + t.gr))
        };
        let trimmed = t.orig.trimmed(a, b, source.info.duration);
        let changed = trimmed != t.orig;
        let idx = t.index;
        let before = if changed { t.before.take() } else { None };
        if let Some(snap) = before {
            self.push_snapshot(snap);
        }
        if let Some(piece) = self.timeline.pieces.get_mut(idx) {
            *piece = trimmed;
        }
    }

    /// Moves the grabbed volume envelope point, deferring undo checkpoint until first move.
    pub(super) fn drag_point(&mut self, ev: &MouseMoveEvent) {
        let Some(d) = self.drag.as_ref() else { return };
        let (i, t, k) = (d.piece, d.track, d.point);
        let Some(lane) = self.lanes.borrow().get(t).copied() else { return };
        let Some(piece) = self.timeline.pieces.get(i) else { return };
        let span = piece.span();
        let at = self.piece_time(i, ev.position.x);
        let frac = f32::from(ev.position.y - lane.origin.y) / LANE_HEIGHT;
        let db = model::frac_to_db(frac);
        if let Some(snap) = self.drag.as_mut().and_then(|d| d.before.take()) {
            self.push_snapshot(snap);
        }
        if let Some(edit) = self.timeline.pieces.get_mut(i).and_then(|p| p.tracks.get_mut(t)) {
            edit.move_point(k, at, db, span);
        }
    }

    fn snapshot(&self) -> HistorySnapshot {
        HistorySnapshot {
            pieces: self.timeline.pieces.clone(),
            mix: self.mix.clone(),
            solo: self.solo,
        }
    }

    fn push_snapshot(&mut self, snap: HistorySnapshot) {
        self.undo.push(snap);
        if self.undo.len() > 100 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Remembers the pieces and mixer configuration as they are, before a change.
    pub(super) fn checkpoint(&mut self) {
        let snap = self.snapshot();
        self.push_snapshot(snap);
    }

    /// Steps back (`forward` false) or forward through the history.
    pub(super) fn step_history(&mut self, forward: bool, cx: &mut Context<Self>) {
        let (from, to) = if forward {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some(state) = from.pop() else { return };
        let current = HistorySnapshot {
            pieces: std::mem::replace(&mut self.timeline.pieces, state.pieces),
            mix: std::mem::replace(&mut self.mix, state.mix),
            solo: std::mem::replace(&mut self.solo, state.solo),
        };
        to.push(current);
        let tracks = self.timeline.pieces.first().map_or(0, |p| p.tracks.len());
        if self.mix_sliders.len() < tracks {
            self.mix_sliders.resize_with(tracks, SliderState::default);
        }
        if self.solo.is_some_and(|s| s >= tracks) {
            self.solo = None;
        }
        self.sync_live_mix();
        self.problem = None;
        self.drag = None;
        self.trim = None;
        self.moving = None;
        self.hover_env = None;
        self.selected_point = None;
        self.range = None;
        self.sel = None;
        if self.timeline.pieces.is_empty() {
            self.selected = None;
            self.player.reset();
        } else {
            let at = self.player.playhead.min(self.timeline.total());
            self.selected = self.timeline.locate(at).map(|l| l.0);
            self.seek(at, cx);
        }
        cx.notify();
    }

    /// Maximum gap currently accepted when joining pieces at the current timeline zoom.
    fn current_join_limit(&self) -> Hns {
        let width = if self.drawn_width > 0.0 { self.drawn_width } else { FALLBACK_WIDTH };
        model::join_gap_limit(self.disp_total(), width)
    }

    /// After a split or join: a picked range or selection no longer matches the pieces (Delete
    /// would silence a stretch past a piece's end), and playback has to pick up the new pieces.
    fn structure_changed(&mut self, cx: &mut Context<Self>) {
        self.range = None;
        self.sel = None;
        self.restart_if_playing(cx);
    }

    /// Joins piece `i` and `i + 1`. Shared by the `J` shortcut and the seam join button.
    fn join_at(&mut self, i: usize, cx: &mut Context<Self>) {
        let max_gap = self.current_join_limit();
        self.checkpoint();
        match self.timeline.join_within(i, max_gap) {
            Ok(j) => {
                self.problem = None;
                self.selected = Some(j);
                self.structure_changed(cx);
            }
            Err(message) => {
                self.undo.pop();
                self.problem = Some(message);
            }
        }
        cx.notify();
    }

    /// Joins the selected piece to the one after it.
    pub(super) fn join_selected(&mut self, cx: &mut Context<Self>) {
        let Some(i) = self.selected else { return };
        self.join_at(i, cx);
    }

    /// Cuts the piece at timeline time `at` in two.
    fn split_at(&mut self, at: Hns, cx: &mut Context<Self>) {
        let Some((i, _)) = self.timeline.locate(at) else { return };
        let Some(piece) = self.timeline.pieces.get(i) else { return };
        let keyframes = &self.sources[piece.source].info.keyframes;
        let before = self.snapshot();
        match self.timeline.split(at, keyframes) {
            Ok(new) => {
                self.push_snapshot(before);
                self.problem = None;
                self.selected_point = None;
                self.selected = Some(new);
                self.structure_changed(cx);
            }
            Err(message) => self.problem = Some(message),
        }
        cx.notify();
    }

    /// Cuts the piece under the playhead in two.
    pub(super) fn split(&mut self, cx: &mut Context<Self>) {
        self.split_at(self.player.playhead, cx);
    }

    /// Trims the selected piece's In (`trim_in = true`) or Out (`trim_in = false`) edge to the
    /// playhead (`I` / `O`).
    pub(super) fn trim_selected_to_playhead(&mut self, trim_in: bool, cx: &mut Context<Self>) {
        let Some(i) = self.selected else { return };
        let Some(piece) = self.timeline.pieces.get(i) else { return };
        let duration = self.sources.get(piece.source).map_or(piece.b, |s| s.info.duration);
        let piece_start = self.timeline.start_of(i);
        let Some(next) = model::trim_edge_to_playhead(
            piece,
            piece_start,
            self.player.playhead,
            duration,
            trim_in,
        ) else {
            return;
        };
        self.checkpoint();
        self.timeline.pieces[i] = next;
        self.selected_point = None;
        self.problem = None;
        let target = if trim_in {
            self.timeline.start_of(i)
        } else {
            (self.timeline.start_of(i) + self.timeline.pieces[i].span()).min(self.timeline.total())
        };
        self.seek(target, cx);
        self.restart_if_playing(cx);
        cx.notify();
    }

    /// Deletes the currently selected volume point (if any), else the selected piece.
    pub(super) fn delete_selected(&mut self, cx: &mut Context<Self>) {
        if let Some((pi, t, k)) = self.selected_point.take()
            && let Some(piece) = self.timeline.pieces.get(pi)
            && let Some(edit) = piece.tracks.get(t)
        {
            let len = edit.points.len();
            if k > 0 && k + 1 < len {
                self.checkpoint();
                if let Some(edit) =
                    self.timeline.pieces.get_mut(pi).and_then(|p| p.tracks.get_mut(t))
                {
                    edit.remove_point(k);
                }
                self.restart_if_playing(cx);
                cx.notify();
                return;
            }
        }
        let Some(i) = self.selected else { return };
        let at = self.timeline.start_of(i);
        self.checkpoint();
        self.timeline.delete(i);
        self.range = None;
        self.sel = None;
        self.selected_point = None;
        self.problem = None;
        if self.timeline.pieces.is_empty() {
            self.selected = None;
            // Nothing left on the timeline: clear shown frame, pause playback, and reset playhead.
            self.player.reset();
        } else {
            self.seek(at.min(self.timeline.total()), cx);
        }
        cx.notify();
    }

    pub(super) fn shift_selected(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(i) = self.selected
            && i.checked_add_signed(by).is_some_and(|j| j < self.timeline.pieces.len())
            && let Some(j) = {
                self.checkpoint();
                self.timeline.shift(i, by)
            }
        {
            let at = self.timeline.start_of(j);
            self.seek(at, cx);
        }
    }

    pub(super) fn edit_track(
        &mut self,
        piece: usize,
        track: usize,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut TrackEdit),
    ) {
        self.checkpoint();
        if let Some(edit) =
            self.timeline.pieces.get_mut(piece).and_then(|p| p.tracks.get_mut(track))
        {
            f(edit);
            self.restart_if_playing(cx);
            cx.notify();
        } else {
            self.undo.pop();
        }
    }

    /// Solos `track` in preview (`None` returns to the full mix of individual tracks). Applied
    /// immediately without restarting ffmpeg or WASAPI.
    fn set_solo(&mut self, track: Option<usize>, cx: &mut Context<Self>) {
        self.solo = track;
        self.sync_live_mix();
        cx.notify();
    }

    /// Changes track `t`'s mixer settings immediately via lock-free [`LiveMixState`](super::player::LiveMixState).
    fn edit_mix(&mut self, t: usize, cx: &mut Context<Self>, f: impl FnOnce(&mut TrackMix)) {
        if self.mix.len() <= t {
            self.mix.resize(t + 1, TrackMix::default());
        }
        f(&mut self.mix[t]);
        self.sync_live_mix();
        cx.notify();
    }

    /// A lane header's mixer: Mute and Solo for the whole track, and its gain (click the dB
    /// readout to reset it).
    fn track_controls(&self, t: usize, name: String, cx: &mut Context<Self>) -> gpui::Div {
        let m = self.mix.get(t).copied().unwrap_or_default();
        let soloed = self.solo == Some(t);
        let pill = |id: &'static str, label: &'static str, glyph: &'static str, on: bool| {
            div()
                .id((id, t))
                .tab_stop(true)
                .role(Role::Button)
                .h(px(24.))
                .px(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .rounded(px(theme::RADIUS_MD))
                .border_1()
                .bg(rgb(if on { theme::BRAND_SOFT } else { theme::SURFACE_INSET }))
                .border_color(rgb(if on { theme::BRAND_BORDER } else { theme::BORDER_SUBTLE }))
                .focus_visible(|s| s.border_color(rgb(theme::RING)))
                .text_size(px(theme::TEXT_CAPTION))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(if on { theme::BRAND } else { theme::FG_SOFT }))
                .cursor_pointer()
                .hover(|s| s.border_color(rgb(theme::BORDER_STRONG)))
                .active(|s| s.opacity(0.85))
                .child(icon(glyph, if on { theme::BRAND } else { theme::FG_SOFT }).size(px(12.)))
                .child(label)
        };
        let mute = pill("track-mute", "Mute", "volume-x", m.mute)
            .aria_label(SharedString::from(format!("Mute {name} for the whole clip")))
            .on_click(
                cx.listener(move |this, _, _, cx| this.edit_mix(t, cx, |m| m.mute = !m.mute)),
            );
        let solo = pill("track-solo", "Solo", "headphones", soloed)
            .aria_label(SharedString::from(format!("Hear only {name} in the preview")))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_solo(if this.solo == Some(t) { None } else { Some(t) }, cx);
            }));
        let readout =
            if m.gain_db == 0.0 { "0 dB".to_owned() } else { format!("{:+.1} dB", m.gain_db) };
        let view = cx.entity().downgrade();
        let gain = self.mix_sliders.get(t).map(|state| {
            slider(
                format!("track-gain-{t}"),
                ((m.gain_db - MIX_MIN_DB) / (MIX_MAX_DB - MIX_MIN_DB)) as f32,
                state,
                move |f, _, cx| {
                    let db = MIX_MIN_DB + f64::from(f) * (MIX_MAX_DB - MIX_MIN_DB);
                    // Half-dB steps, and a catch at 0 dB so the original level is easy to find.
                    let db = if db.abs() < 0.75 { 0.0 } else { (db * 2.0).round() / 2.0 };
                    let _ = view.update(cx, |this, cx| this.edit_mix(t, cx, |m| m.gain_db = db));
                },
            )
            .w(px(120.))
            .min_w(px(80.))
            .flex_none()
            .role(Role::Slider)
            .aria_label(SharedString::from(format!("{name} volume, {readout}")))
        });
        div()
            .ml_auto()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(mute)
            .child(solo)
            .children(gain)
            .child(
                div()
                    .id(("track-gain-reset", t))
                    .w(px(56.))
                    .text_size(px(theme::TEXT_CAPTION))
                    .font_features(tabular_features())
                    .text_color(rgb(if m.gain_db == 0.0 { theme::MUTED_FG } else { theme::FG }))
                    .cursor_pointer()
                    .on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.edit_mix(t, cx, |m| m.gain_db = 0.0)
                        }),
                    )
                    .child(readout),
            )
    }

    /// Single-row timeline toolbar, piece ruler & time ruler, video track, canvas audio lanes,
    /// and horizontal zoom scrollbar.
    pub(super) fn timeline_view(&self, cx: &mut Context<Self>) -> gpui::Div {
        let vw = self.viewport_width();
        let cw = model::content_width(vw, self.zoom);
        // While an edge is dragged the scale and the other pieces stay put, so the edge follows
        // the mouse and trimmed parts show in a fixed ghost slot without jumping.
        let total = self.trim.as_ref().map_or_else(|| self.disp_total(), |t| t.total);
        let xd = |d: Hns| model::disp_to_viewport_x(d, total, vw, self.zoom, self.pan_x);
        let x_of = |t: Hns| xd(self.to_disp(t));
        let (gl, gr) = self.ghost();
        let place = |i: usize| -> (f32, f32) {
            let piece = &self.timeline.pieces[i];
            if let Some(t) = self.trim.as_ref().filter(|t| t.index == i && i < t.starts.len()) {
                let slot = model::trim_slot_times(
                    t.starts[i],
                    t.orig.a,
                    t.orig.b,
                    t.gl,
                    t.gr,
                    piece.a,
                    piece.b,
                );
                (xd(slot.kept_start), xd(slot.kept_end))
            } else if let Some(t) = self.trim.as_ref().filter(|t| i < t.starts.len()) {
                let start = t.starts[i];
                (xd(start), xd(start + piece.span()))
            } else {
                let start = self.to_disp(self.timeline.start_of(i));
                (xd(start), xd(start + piece.span()))
            }
        };
        let tracks = self.timeline.pieces.first().map_or(0, |p| p.tracks.len());
        let ghosts = |i: usize, x0: f32, x1: f32| -> Vec<(f32, f32, Hns, Hns)> {
            let piece = &self.timeline.pieces[i];
            if let Some(t) = self.trim.as_ref().filter(|t| t.index == i && i < t.starts.len()) {
                let slot = model::trim_slot_times(
                    t.starts[i],
                    t.orig.a,
                    t.orig.b,
                    t.gl,
                    t.gr,
                    piece.a,
                    piece.b,
                );
                let gx0 = xd(slot.slot_start);
                let gx1 = xd(slot.slot_end);
                [(gx0, x0, t.orig.a - t.gl, piece.a), (x1, gx1, piece.b, t.orig.b + t.gr)]
                    .into_iter()
                    .filter(|(g0, g1, a, b)| g1 - g0 >= 2.0 && b > a)
                    .collect()
            } else {
                let room = model::time_to_x(gl, total, cw);
                let room_r = model::time_to_x(gr, total, cw);
                [(x0 - room, x0, piece.a - gl, piece.a), (x1, x1 + room_r, piece.b, piece.b + gr)]
                    .into_iter()
                    .filter(|(g0, g1, a, b)| g1 - g0 >= 2.0 && b > a)
                    .collect()
            }
        };

        let joinable_seams: Vec<bool> = self
            .timeline
            .pieces
            .windows(2)
            .map(|pair| self.trim.is_none() && model::seam_joinable(&pair[0], &pair[1], total, cw))
            .collect();

        // Single-row timeline toolbar: [Split (S)] [Delete (Del)] [+ Add clip] | [+ Gap] | Zoom [- 100% + Fit]
        let can_split = self.timeline.locate(self.player.playhead).is_some_and(|(i, _)| {
            let piece = &self.timeline.pieces[i];
            self.timeline
                .can_split_at(self.player.playhead, &self.sources[piece.source].info.keyframes)
        });
        let can_delete = self.selected_point.is_some()
            || self.selected.is_some()
            || self.sel.filter(|(a, b)| a != b).is_some()
            || self.range.filter(|r| r.2 != r.3).is_some();
        let joinable_sel =
            self.selected.is_some_and(|i| joinable_seams.get(i).copied().unwrap_or(false));
        let keyframe_badge_text = self
            .selected
            .and_then(|i| self.timeline.pieces.get(i))
            .filter(|p| !p.gap)
            .or_else(|| self.timeline.pieces.iter().find(|p| !p.gap))
            .and_then(|p| self.sources.get(p.source))
            .and_then(|s| model::keyframe_interval_label(&s.info.keyframes));

        let mut split_btn = button_enabled("tl-split", "", can_split)
            .aria_label("Split at playhead (S)")
            .child(
                icon("scissors", if can_split { theme::FG_SOFT } else { theme::TEXT_DIM })
                    .size(px(14.)),
            )
            .child("Split")
            .child(kbd("S"))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.hover_split != *hovered {
                    this.hover_split = *hovered;
                    cx.notify();
                }
            }));
        if can_split {
            split_btn = split_btn.on_click(cx.listener(|this, _, _, cx| this.split(cx)));
        }

        let mut del_btn = button_enabled("tl-delete", "", can_delete)
            .aria_label("Delete selected piece, point, or range (Del)")
            .child(
                icon("trash-2", if can_delete { theme::FG_SOFT } else { theme::TEXT_DIM })
                    .size(px(14.)),
            )
            .child("Delete")
            .child(kbd("Del"));
        if can_delete {
            del_btn = del_btn
                .hover(|s| {
                    s.bg(rgb(theme::DANGER_SOFT))
                        .border_color(rgb(theme::DANGER_BORDER))
                        .text_color(rgb(theme::DANGER))
                })
                .active(|s| s.bg(rgb(theme::DANGER_SOFT)).opacity(0.85))
                .on_click(cx.listener(|this, _, _, cx| this.delete_selected(cx)));
        }

        let zoom_pct = format!("{:.0}%", self.zoom * 100.0);
        let can_zoom_out = self.zoom > model::MIN_ZOOM + 0.01;
        let can_zoom_in = self.zoom < model::MAX_ZOOM - 0.01;
        let mut zoom_out_btn = button_enabled("tl-zoom-out", "", can_zoom_out)
            .w(px(28.))
            .px_0()
            .aria_label("Zoom out (-)")
            .child(
                icon("minus", if can_zoom_out { theme::FG_SOFT } else { theme::TEXT_DIM })
                    .size(px(13.)),
            );
        if can_zoom_out {
            zoom_out_btn = zoom_out_btn
                .on_click(cx.listener(|this, _, _, cx| this.zoom_around_playhead(1.0 / 1.4, cx)));
        }
        let mut zoom_in_btn = button_enabled("tl-zoom-in", "", can_zoom_in)
            .w(px(28.))
            .px_0()
            .aria_label("Zoom in (+)")
            .child(
                icon("plus", if can_zoom_in { theme::FG_SOFT } else { theme::TEXT_DIM })
                    .size(px(13.)),
            );
        if can_zoom_in {
            zoom_in_btn = zoom_in_btn
                .on_click(cx.listener(|this, _, _, cx| this.zoom_around_playhead(1.4, cx)));
        }
        let mut zoom_fit_btn = button_enabled("tl-zoom-fit", "Fit", can_zoom_out)
            .px_2()
            .aria_label("Fit whole timeline (0)");
        if can_zoom_out {
            zoom_fit_btn = zoom_fit_btn.on_click(cx.listener(|this, _, _, cx| this.zoom_fit(cx)));
        }

        let toolbar = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(split_btn)
            .child(del_btn)
            .child(div().w(px(1.)).h(px(18.)).bg(rgb(theme::BORDER_SUBTLE)))
            .child(
                button_icon("tl-add-gap", "plus", "Gap")
                    .aria_label("Add a 2 second black gap")
                    .on_click(cx.listener(|this, _, _, cx| this.add_gap(cx))),
            )
            .children(joinable_sel.then(|| {
                button("tl-join", "Join")
                    .aria_label("Join selected piece with next (J)")
                    .child(kbd("J"))
                    .on_click(cx.listener(|this, _, _, cx| this.join_selected(cx)))
            }))
            .child(div().flex_1())
            .children(keyframe_badge_text.map(|msg| {
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .font_features(tabular_features())
                    .text_color(rgb(theme::MUTED_FG))
                    .child(msg)
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(zoom_out_btn)
                    .child(
                        div()
                            .w(px(46.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_features(tabular_features())
                            .text_color(rgb(theme::FG_SOFT))
                            .child(zoom_pct),
                    )
                    .child(zoom_in_btn)
                    .child(zoom_fit_btn),
            );

        // Piece labels, duration, extract button, and seam join pills above the ruler.
        let mut head = div().relative().w_full().h(px(HEAD_HEIGHT)).overflow_hidden();
        for (i, piece) in self.timeline.pieces.iter().enumerate() {
            let (x0, x1) = place(i);
            if x1 < 0.0 || x0 > vw {
                continue;
            }
            let cx0 = x0.max(0.0);
            let cx1 = x1.min(vw);
            let w = (cx1 - cx0).max(1.0);
            let join_left = i > 0 && joinable_seams.get(i - 1).copied().unwrap_or(false);
            let join_right = joinable_seams.get(i).copied().unwrap_or(false);
            let pad_l = if join_left && w >= 64.0 { 16.0 } else { 4.0 };
            let pad_r = if join_right && w >= 64.0 { 16.0 } else { 4.0 };
            let inner_w = (w - pad_l - pad_r).max(0.0);
            let piece_name = self.timeline.label(i);
            let label = if piece.gap {
                if inner_w >= 60.0 {
                    format!("Gap  {}", model::secs_label(piece.span()))
                } else {
                    String::new()
                }
            } else if inner_w >= 150.0 {
                let src = &self.sources[piece.source].info.duration;
                let (cut_l, cut_r) = (piece.a, (*src - piece.b).max(Hns::ZERO));
                let trimmed = if self.selected == Some(i)
                    && (cut_l >= Hns::from_millis(200) || cut_r >= Hns::from_millis(200))
                {
                    format!(
                        "  (trimmed {} / {})",
                        model::secs_label(cut_l),
                        model::secs_label(cut_r)
                    )
                } else {
                    String::new()
                };
                format!("{piece_name}  {}{trimmed}", model::secs_label(piece.span()))
            } else if inner_w >= 60.0 {
                piece_name.clone()
            } else {
                String::new()
            };
            let extract_aria: SharedString = format!("Extract piece {piece_name}").into();
            let extract = (inner_w >= 24.0 && !piece.gap).then(|| {
                div()
                    .id(("extract", i))
                    .tab_stop(true)
                    .flex_none()
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible(|s| s.border_color(rgb(theme::RING)))
                    .role(Role::Button)
                    .aria_label(extract_aria)
                    .w(px(if inner_w >= 36.0 { theme::CONTROL_H } else { 24.0 }))
                    .h(px(theme::CONTROL_H))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme::RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::ACCENT)).border_color(rgb(theme::BORDER)))
                    .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)))
                    .child(icon("download", theme::FG_SOFT).size(px(14.)))
                    .on_click(cx.listener(move |this, _, _, cx| this.extract(&[i], cx)))
            });
            let is_sel = self.selected == Some(i);
            let mut slot = div()
                .absolute()
                .left(px(cx0))
                .w(px(w))
                .h_full()
                .pl(px(pad_l))
                .pr(px(pad_r))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .overflow_hidden()
                .text_size(px(theme::TEXT_CAPTION))
                .font_weight(if is_sel { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .font_features(tabular_features())
                .text_color(rgb(if is_sel { theme::BRAND } else { theme::MUTED_FG }));
            if label.is_empty() {
                slot = slot.justify_center().children(extract);
            } else {
                slot = slot
                    .justify_between()
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .children(extract);
            }
            head = head.child(slot);
        }
        for (i, &joinable) in joinable_seams.iter().enumerate() {
            if !joinable {
                continue;
            }
            let (l0, l1) = place(i);
            let (r0, r1) = place(i + 1);
            let seam_x = (l1 + r0) / 2.0;
            if seam_x < -16.0 || seam_x > vw + 16.0 {
                continue;
            }
            let min_side = (l1 - l0).min(r1 - r0);
            let hit_w = if min_side >= 40.0 { 32.0 } else { 24.0 };
            let left = (seam_x - hit_w / 2.0).clamp(0.0, (vw - hit_w).max(0.0));
            let aria: SharedString = format!(
                "Join pieces {} and {} (J)",
                self.timeline.label(i),
                self.timeline.label(i + 1)
            )
            .into();
            let join_pill = div()
                .w(px(24.))
                .h(px(24.))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .rounded(px(theme::RADIUS_SM))
                .bg(rgb(theme::SURFACE_RAISED))
                .border_1()
                .border_color(rgb(theme::BORDER_STRONG))
                .child(icon("chevron-right", theme::FG_SOFT).size(px(11.)))
                .child(div().ml(px(-4.)).child(icon("chevron-left", theme::FG_SOFT).size(px(11.))));
            head = head.child(
                div()
                    .id(("seam-join", i))
                    .tab_stop(true)
                    .role(Role::Button)
                    .aria_label(aria)
                    .absolute()
                    .top_0()
                    .left(px(left))
                    .w(px(hit_w))
                    .h(px(HEAD_HEIGHT))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme::RADIUS_SM))
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible(|s| s.border_color(rgb(theme::RING)))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BRAND_SOFT)))
                    .active(|s| s.bg(rgb(theme::SURFACE_ACTIVE)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| this.join_at(i, cx)))
                    .child(join_pill),
            );
        }

        // Time ruler with canvas-painted ticks, tabular timestamps, and immediate click-scrub.
        let ticks = model::ruler_ticks(total, vw, self.zoom, self.pan_x);
        let ruler_ticks_draw = ticks.clone();
        let mut ruler = div()
            .id("editor-ruler")
            .relative()
            .w_full()
            .h(px(RULER_HEIGHT))
            .border_b_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .bg(rgb(theme::SURFACE_INSET))
            .rounded_t(px(theme::RADIUS_SM))
            .overflow_hidden()
            .cursor_col_resize()
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        let ox = bounds.origin.x;
                        let bottom = bounds.origin.y + bounds.size.height;
                        let major_col = rgb(theme::MUTED_FG);
                        let minor_col = rgb(theme::BORDER);
                        for tk in &ruler_ticks_draw {
                            if tk.x < 0.0 || tk.x > f32::from(bounds.size.width) {
                                continue;
                            }
                            let h = if tk.major { 10.0 } else { 5.0 };
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(ox + px(tk.x), bottom - px(h)),
                                    size(px(1.), px(h)),
                                ),
                                if tk.major { major_col } else { minor_col },
                            ));
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.moving = None;
                    this.begin_scrub();
                    this.seek(this.time_at(ev.position.x), cx);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.scrubbing && ev.dragging() {
                    this.seek(this.time_at(ev.position.x), cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)));
        for tk in &ticks {
            if let Some(label) = &tk.label
                && tk.x >= 0.0
                && tk.x < vw - 28.0
            {
                ruler = ruler.child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .left(px(tk.x + 4.0))
                        .text_size(px(theme::TEXT_MICRO))
                        .font_features(tabular_features())
                        .text_color(rgb(theme::MUTED_FG))
                        .child(label.clone()),
                );
            }
        }

        let bounds = self.strip.clone();
        let mut video_lane = div()
            .id("editor-video-lane")
            .relative()
            .w_full()
            .h(px(VIDEO_LANE_HEIGHT))
            .bg(rgb(theme::SURFACE_INSET))
            .overflow_hidden()
            .child(canvas(move |b, _, _| bounds.set(b), |_, (), _, _| {}).absolute().size_full())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    let t = this.time_at(ev.position.x);
                    if ev.modifiers.alt {
                        let at = this.snapped_time_at(ev.position.x);
                        this.begin_range(at);
                        cx.notify();
                        cx.stop_propagation();
                        return;
                    }
                    this.sel = None;
                    if ev.modifiers.shift {
                        this.begin_scrub();
                        this.seek(t, cx);
                    } else if let Some((from, _)) = this.timeline.locate(t) {
                        this.selected = Some(from);
                        this.selected_point = None;
                        this.moving = Some(MoveDrag {
                            from,
                            click_t: t,
                            x0: f32::from(ev.position.x),
                            active: false,
                            dx: 0.0,
                            target: from,
                        });
                        cx.notify();
                    }
                    cx.stop_propagation();
                }),
            );

        let reorderable = self.timeline.pieces.len() >= 2;
        video_lane = if self.moving.as_ref().is_some_and(|m| m.active) {
            video_lane.cursor_grabbing()
        } else if reorderable {
            video_lane.cursor_grab()
        } else {
            video_lane.cursor_pointer()
        };

        let mut lifted = None;
        let mut bookmark_xs: Vec<(f32, u32, bool)> = Vec::new();
        for (i, piece) in self.timeline.pieces.iter().enumerate() {
            let (raw_x0, raw_x1) = place(i);
            let selected = self.selected == Some(i);
            let drag_dx = self.moving.as_ref().filter(|m| m.active && m.from == i).map(|m| m.dx);
            let (x0, x1) = match drag_dx {
                Some(dx) => {
                    let w = raw_x1 - raw_x0;
                    let left = (raw_x0 + dx).clamp(0.0, (vw - w).max(0.0));
                    (left, left + w)
                }
                None => (raw_x0, raw_x1),
            };
            if x1 < -64.0 || x0 > vw + 64.0 {
                continue;
            }
            if !piece.gap
                && let Some(src) = self.sources.get(piece.source)
            {
                let span = piece.span().as_secs_f64().max(0.001);
                for mark in &src.bookmarks {
                    if mark.at >= piece.a && mark.at <= piece.b {
                        let bx = x0 + ((mark.at - piece.a).as_secs_f64() / span) as f32 * (x1 - x0);
                        if bx >= -4.0 && bx <= vw + 4.0 {
                            let kind = mark.kind.as_deref();
                            bookmark_xs.push((bx, theme::marker_color(kind), kind.is_some()));
                        }
                    }
                }
            }

            let show_handles = selected && drag_dx.is_none();
            let handles: Vec<gpui::Stateful<gpui::Div>> = if show_handles {
                [true, false]
                    .into_iter()
                    .map(|left| {
                        let piece = piece.clone();
                        let starts: Vec<Hns> = (0..self.timeline.pieces.len())
                            .map(|k| self.to_disp(self.timeline.start_of(k)))
                            .collect();
                        let (g_l, g_r) = self.ghost();
                        let total_now = self.disp_total();
                        let per_px = f64::from(total_now.ticks() as f32) / f64::from(cw.max(1.0));
                        let dragging =
                            self.trim.as_ref().is_some_and(|t| t.index == i && t.left == left);
                        let side = div()
                            .id(("trim", i * 2 + usize::from(left)))
                            .role(Role::Button)
                            .aria_label(if left { "Trim start" } else { "Trim end" })
                            .absolute()
                            .top_0();
                        let side = if left {
                            side.left_0().border_r_1().border_color(rgba(theme::SCRIM))
                        } else {
                            side.right_0().border_l_1().border_color(rgba(theme::SCRIM))
                        };
                        let grip = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.))
                            .child(
                                div()
                                    .w(px(2.))
                                    .h(px(20.))
                                    .rounded_full()
                                    .bg(rgb(theme::PRIMARY_FG)),
                            )
                            .child(
                                div()
                                    .w(px(2.))
                                    .h(px(20.))
                                    .rounded_full()
                                    .bg(rgb(theme::PRIMARY_FG)),
                            );
                        side.w(px(HANDLE_W))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(rgb(if dragging { theme::PRIMARY } else { theme::BRAND }))
                            .hover(|s| s.bg(rgb(theme::BRAND_HOVER)))
                            .active(|s| s.bg(rgb(theme::PRIMARY)))
                            .cursor_col_resize()
                            .child(grip)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    this.trim = Some(TrimDrag {
                                        index: i,
                                        left,
                                        x0: f32::from(ev.position.x),
                                        per_px,
                                        orig: piece.clone(),
                                        gl: g_l,
                                        gr: g_r,
                                        starts: starts.clone(),
                                        total: total_now,
                                        before: Some(this.snapshot()),
                                    });
                                    cx.stop_propagation();
                                }),
                            )
                    })
                    .collect()
            } else {
                Vec::new()
            };

            if selected && !piece.gap {
                let src_path = &self.sources[piece.source].path;
                for (g0, g1, a, b) in ghosts(i, x0, x1) {
                    let tiles = thumb_tiles(&self.thumb_cache, src_path, a, b - a, g1 - g0);
                    video_lane = video_lane.child(
                        div()
                            .absolute()
                            .left(px(g0))
                            .w(px((g1 - g0).max(1.0)))
                            .h_full()
                            .overflow_hidden()
                            .bg(rgb(theme::GHOST_BG))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .children(tiles.into_iter().map(|(x, image)| {
                                img(ImageSource::Render(image))
                                    .absolute()
                                    .left(px(x))
                                    .top_0()
                                    .w(px(THUMB_W))
                                    .h_full()
                                    .object_fit(ObjectFit::Cover)
                                    .opacity(0.22)
                            })),
                    );
                }
            }

            let piece_w = (x1 - x0 - 1.0).max(1.0);
            let tiles = if piece.gap {
                Vec::new()
            } else {
                thumb_tiles(
                    &self.thumb_cache,
                    &self.sources[piece.source].path,
                    piece.a,
                    piece.span(),
                    piece_w,
                )
            };
            let gap_fill = piece.gap.then(|| {
                let span_label = format!("Gap {:.1}s", piece.span().as_secs_f64());
                let stripes_canvas = canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        let ox = bounds.origin.x;
                        let oy = bounds.origin.y;
                        let w = f32::from(bounds.size.width);
                        let col = rgb(theme::BORDER_SUBTLE);
                        let mut x = 0.0_f32;
                        while x < w {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(ox + px(x), oy),
                                    size(px(2.), bounds.size.height),
                                ),
                                col,
                            ));
                            x += 8.0;
                        }
                    },
                )
                .absolute()
                .size_full();
                let name = (piece_w >= 56.0).then(|| {
                    div().absolute().size_full().flex().items_center().justify_center().child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(theme::RADIUS_SM))
                            .bg(rgb(theme::VIDEO_BG))
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_weight(FontWeight::MEDIUM)
                            .font_features(tabular_features())
                            .text_color(rgb(theme::MUTED_FG))
                            .child(span_label),
                    )
                });
                div().absolute().size_full().child(stripes_canvas).children(name)
            });
            let piece_badge = (piece_w >= 44.0 && !piece.gap).then(|| {
                div()
                    .ml(px(if show_handles { HANDLE_W + 4.0 } else { 6.0 }))
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(theme::RADIUS_SM))
                    .bg(rgba(theme::SCRIM))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_size(px(theme::TEXT_MICRO))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::FG_SOFT))
                    .child(self.timeline.label(i))
            });
            let kept = div()
                .absolute()
                .left(px(x0))
                .w(px(piece_w))
                .h_full()
                .overflow_hidden()
                .bg(rgb(if piece.gap { theme::VIDEO_BG } else { TINTS[i % 2] }))
                .flex()
                .items_center()
                .children(gap_fill)
                .children(tiles.into_iter().map(|(x, image)| {
                    img(ImageSource::Render(image))
                        .absolute()
                        .left(px(x))
                        .top_0()
                        .w(px(THUMB_W))
                        .h_full()
                        .object_fit(ObjectFit::Cover)
                        .opacity(0.62)
                }))
                .children(piece_badge)
                .children(handles);
            // Selection is an outline and the trim handles; the body stays neutral.
            let kept = kept.border_1().border_color(rgb(if selected {
                theme::BRAND
            } else {
                theme::BORDER
            }));
            if drag_dx.is_some() {
                lifted = Some(kept.opacity(0.7).shadow_md());
            } else {
                video_lane = video_lane.child(kept);
            }
        }
        video_lane = video_lane.children(lifted);
        if let Some(m) = self
            .moving
            .as_ref()
            .filter(|m| m.active && m.target != m.from && m.from < self.timeline.pieces.len())
        {
            let others: Vec<usize> =
                (0..self.timeline.pieces.len()).filter(|&k| k != m.from).collect();
            let x = match others.get(m.target) {
                Some(&k) => place(k).0,
                None => others.last().map_or(0.0, |&k| place(k).1),
            };
            video_lane = video_lane.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px((x - 1.5).max(0.0)))
                    .w(px(3.))
                    .h_full()
                    .rounded_full()
                    .bg(rgb(theme::BRAND)),
            );
        }
        if !bookmark_xs.is_empty() {
            video_lane = video_lane.child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        let ox = bounds.origin.x;
                        let oy = bounds.origin.y;
                        for &(bx, color, event) in &bookmark_xs {
                            let col = rgb(color);
                            // Events get a bigger square head than a plain bookmark's flag.
                            let head = if event { 8.0 } else { 6.0 };
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(ox + px(bx - 1.0), oy),
                                    size(px(2.), bounds.size.height),
                                ),
                                col,
                            ));
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(ox + px(bx - head / 2.0), oy),
                                    size(px(head), px(if event { 8. } else { 4. })),
                                ),
                                col,
                            ));
                        }
                    },
                )
                .absolute()
                .size_full(),
            );
        }

        // Single-canvas audio lanes (zero per-bar divs, zero per-piece speaker mute overlays).
        struct AudioPiecePaint {
            x0: f32,
            w: f32,
            gap: bool,
            selected: bool,
            muted: bool,
            ghosts: Vec<(f32, f32, Vec<f32>)>,
            bars: Vec<f32>,
            env_pts: Vec<(f32, f32, bool, bool)>,
            hover_insert: Option<(f32, f32)>,
        }
        let mut lanes = Vec::new();
        let first_lane = usize::from(tracks > 1);
        let track_audible = |t: usize| -> bool {
            if tracks <= 1 {
                t == 0
            } else if let Some(s) = self.solo {
                t == s
            } else {
                !self.mix.get(t).is_some_and(|m| m.mute)
            }
        };
        let lane_source = self.timeline.pieces.first().and_then(|p| self.sources.get(p.source));
        for t in first_lane..tracks {
            let lane_name = lane_source.map_or_else(|| track_name(t), |s| track_label(s, t));
            let audible = track_audible(t);
            let mut pieces_paint = Vec::new();
            for (i, piece) in self.timeline.pieces.iter().enumerate() {
                let (x0, x1) = place(i);
                if x1 < -32.0 || x0 > vw + 32.0 {
                    continue;
                }
                let w = (x1 - x0 - 1.0).max(1.0);
                let is_sel = self.selected == Some(i);
                if piece.gap {
                    pieces_paint.push(AudioPiecePaint {
                        x0,
                        w,
                        gap: true,
                        selected: is_sel,
                        muted: true,
                        ghosts: Vec::new(),
                        bars: Vec::new(),
                        env_pts: Vec::new(),
                        hover_insert: None,
                    });
                    continue;
                }
                let Some(edit) = piece.tracks.get(t) else { continue };
                let source = &self.sources[piece.source];
                let mut ghost_draws = Vec::new();
                if is_sel {
                    for (g0, g1, a, b) in ghosts(i, x0, x1) {
                        let gw = g1 - g0;
                        let cols = match source.waves.get(t) {
                            Some(Some(peaks)) => {
                                let span = source
                                    .info
                                    .audio_spans
                                    .get(t)
                                    .copied()
                                    .unwrap_or((Hns::ZERO, source.info.duration));
                                model::column_peaks(peaks, span, a, b, (gw / BAR_STEP) as usize)
                            }
                            _ => Vec::new(),
                        };
                        ghost_draws.push((g0, gw, cols));
                    }
                }
                let bars = match source.waves.get(t) {
                    Some(Some(peaks)) => {
                        let span = source
                            .info
                            .audio_spans
                            .get(t)
                            .copied()
                            .unwrap_or((Hns::ZERO, source.info.duration));
                        model::column_peaks(peaks, span, piece.a, piece.b, (w / BAR_STEP) as usize)
                    }
                    _ => Vec::new(),
                };
                let line = edit.line(piece.span());
                let has_dots = edit.has_line();
                let mut env_pts = Vec::with_capacity(line.len());
                for pt in &line {
                    let lx = model::time_to_x(pt.at, piece.span(), w);
                    let ly = model::db_to_frac(pt.db) * LANE_HEIGHT;
                    let selected_k = edit.points.iter().position(|ep| ep.at == pt.at);
                    let sel_pt = selected_k.is_some_and(|k| {
                        self.selected_point == Some((i, t, k))
                            || self
                                .hover_env
                                .is_some_and(|h| h.piece == i && h.track == t && h.point == Some(k))
                    });
                    env_pts.push((lx, ly, has_dots || sel_pt, sel_pt));
                }
                let hover_insert = self
                    .hover_env
                    .filter(|h| h.piece == i && h.track == t && h.point.is_none())
                    .map(|h| {
                        (
                            model::time_to_x(h.at, piece.span(), w),
                            model::db_to_frac(h.db) * LANE_HEIGHT,
                        )
                    });
                pieces_paint.push(AudioPiecePaint {
                    x0,
                    w,
                    gap: false,
                    selected: is_sel,
                    muted: edit.mute,
                    ghosts: ghost_draws,
                    bars,
                    env_pts,
                    hover_insert,
                });
            }
            let range_rect = self
                .range
                .filter(|r| r.0 == t && r.2 != r.3 && r.1 < self.timeline.pieces.len())
                .map(|(_, i, a, b)| {
                    let start = self.to_disp(self.timeline.start_of(i));
                    let rx0 = xd(start + a.min(b));
                    let rx1 = xd(start + a.max(b));
                    (rx0, (rx1 - rx0).max(1.0))
                });
            let lanes_cell = self.lanes.clone();
            let lane = div()
                .id(("editor-audio-lane", t))
                .relative()
                .w_full()
                .h(px(LANE_HEIGHT))
                .rounded(px(theme::RADIUS_SM))
                .bg(rgb(theme::SURFACE_INSET))
                .overflow_hidden()
                .cursor_pointer()
                .child(
                    canvas(
                        move |b, _, _| {
                            let mut all = lanes_cell.borrow_mut();
                            if all.len() <= t {
                                all.resize(t + 1, Bounds::default());
                            }
                            all[t] = b;
                        },
                        move |bounds, (), window, _| {
                            let ox = bounds.origin.x;
                            let oy = bounds.origin.y;
                            let lane_w = f32::from(bounds.size.width);
                            let h_full = bounds.size.height;
                            for p in &pieces_paint {
                                if p.gap {
                                    window.paint_quad(quad(
                                        Bounds::new(
                                            point(ox + px(p.x0), oy),
                                            size(px(p.w), h_full),
                                        ),
                                        Corners::default(),
                                        rgb(theme::VIDEO_BG),
                                        Edges::all(px(1.)),
                                        rgb(if p.selected {
                                            theme::BRAND_BORDER
                                        } else {
                                            theme::BORDER_SUBTLE
                                        }),
                                        BorderStyle::Solid,
                                    ));
                                    continue;
                                }
                                for (gx, gw, gcols) in &p.ghosts {
                                    window.paint_quad(quad(
                                        Bounds::new(point(ox + px(*gx), oy), size(px(*gw), h_full)),
                                        Corners::default(),
                                        with_alpha(theme::GHOST_BG, 0.45),
                                        Edges::all(px(1.)),
                                        with_alpha(theme::BORDER_SUBTLE, 0.45),
                                        BorderStyle::Solid,
                                    ));
                                    let n = gcols.len().max(1);
                                    let bar_col = with_alpha(theme::TEXT_DIM, 0.45);
                                    for (c, &peak) in gcols.iter().enumerate() {
                                        let bx = *gx + (c as f32 + 0.5) / n as f32 * *gw;
                                        if bx < -2.0 || bx > lane_w + 2.0 {
                                            continue;
                                        }
                                        let bh = (peak.min(1.0).sqrt() * LANE_HEIGHT).max(1.0);
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(
                                                    ox + px(bx),
                                                    oy + px((LANE_HEIGHT - bh) / 2.0),
                                                ),
                                                size(px(2.), px(bh)),
                                            ),
                                            bar_col,
                                        ));
                                    }
                                }
                                let alpha = if p.muted { 0.35 } else { 1.0 };
                                window.paint_quad(quad(
                                    Bounds::new(point(ox + px(p.x0), oy), size(px(p.w), h_full)),
                                    Corners::default(),
                                    with_alpha(theme::CARD, alpha),
                                    Edges::all(px(1.)),
                                    with_alpha(
                                        if p.selected {
                                            theme::BRAND_BORDER
                                        } else {
                                            theme::BORDER_SUBTLE
                                        },
                                        alpha,
                                    ),
                                    BorderStyle::Solid,
                                ));
                                let n = p.bars.len().max(1);
                                let wave_col = with_alpha(
                                    if audible { theme::BRAND } else { theme::MUTED_FG },
                                    alpha,
                                );
                                for (c, &peak) in p.bars.iter().enumerate() {
                                    let bx = p.x0 + (c as f32 + 0.5) / n as f32 * p.w;
                                    if bx < -2.0 || bx > lane_w + 2.0 {
                                        continue;
                                    }
                                    let bh = (peak.min(1.0).sqrt() * LANE_HEIGHT).max(1.0);
                                    window.paint_quad(fill(
                                        Bounds::new(
                                            point(ox + px(bx), oy + px((LANE_HEIGHT - bh) / 2.0)),
                                            size(px(2.), px(bh)),
                                        ),
                                        wave_col,
                                    ));
                                }
                                if p.env_pts.len() >= 2 {
                                    let mut pb = PathBuilder::stroke(px(2.0));
                                    for (idx, &(lx, ly, _, _)) in p.env_pts.iter().enumerate() {
                                        let pt = point(ox + px(p.x0 + lx), oy + px(ly));
                                        if idx == 0 {
                                            pb.move_to(pt);
                                        } else {
                                            pb.line_to(pt);
                                        }
                                    }
                                    if let Ok(path) = pb.build() {
                                        window.paint_path(path, with_alpha(theme::FG, alpha));
                                    }
                                }
                                for &(lx, ly, show_dot, highlight) in &p.env_pts {
                                    if !show_dot {
                                        continue;
                                    }
                                    let dx = p.x0 + lx;
                                    if dx < -6.0 || dx > lane_w + 6.0 {
                                        continue;
                                    }
                                    let r = if highlight { 5.0 } else { 4.0 };
                                    window.paint_quad(quad(
                                        Bounds::new(
                                            point(ox + px(dx - r), oy + px(ly - r)),
                                            size(px(r * 2.0), px(r * 2.0)),
                                        ),
                                        Corners::all(px(r)),
                                        rgb(if highlight {
                                            theme::PRIMARY_FG
                                        } else {
                                            theme::BRAND
                                        }),
                                        Edges::all(px(if highlight { 2.0 } else { 1.0 })),
                                        rgb(if highlight { theme::BRAND } else { theme::BG }),
                                        BorderStyle::Solid,
                                    ));
                                }
                                if let Some((hx, hy)) = p.hover_insert {
                                    let dx = p.x0 + hx;
                                    window.paint_quad(quad(
                                        Bounds::new(
                                            point(ox + px(dx - 4.0), oy + px(hy - 4.0)),
                                            size(px(8.), px(8.)),
                                        ),
                                        Corners::all(px(4.)),
                                        rgb(theme::BG),
                                        Edges::all(px(1.5)),
                                        rgb(theme::BRAND),
                                        BorderStyle::Solid,
                                    ));
                                }
                            }
                            if let Some((rx0, rw)) = range_rect {
                                window.paint_quad(quad(
                                    Bounds::new(point(ox + px(rx0), oy), size(px(rw), h_full)),
                                    Corners::default(),
                                    with_alpha(theme::BRAND, 0.28),
                                    Edges::all(px(1.)),
                                    rgb(theme::BRAND),
                                    BorderStyle::Solid,
                                ));
                            }
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.press_lane(t, ev, cx);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                    if !this.scrubbing
                        && this.drag.is_none()
                        && this.trim.is_none()
                        && this.moving.is_none()
                        && !this.ranging
                        && this.sel_anchor.is_none()
                    {
                        this.update_lane_hover(ev, cx);
                    }
                }))
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if !*hovered && this.hover_env.is_some_and(|h| h.track == t) {
                        this.hover_env = None;
                        cx.notify();
                    }
                }));
            lanes.push(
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
                            .text_size(px(theme::TEXT_CAPTION))
                            .child(
                                icon(
                                    "volume-2",
                                    if audible { theme::BRAND } else { theme::MUTED_FG },
                                )
                                .size(px(14.)),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if audible {
                                        theme::FG
                                    } else {
                                        theme::FG_SOFT
                                    }))
                                    .child(lane_name.clone()),
                            )
                            .children(
                                (tracks > 1).then(|| self.track_controls(t, lane_name.clone(), cx)),
                            ),
                    )
                    .child(lane),
            );
        }

        // Keyframe snap preview vertical indicator (while hovering Split or dragging a trim edge).
        let snap_marker = if let Some(t) = self.trim.as_ref() {
            self.timeline.pieces.get(t.index).and_then(|piece| {
                if piece.gap {
                    return None;
                }
                let (x0, x1) = place(t.index);
                let edge_x = if t.left { x0 } else { x1 };
                let src = self.sources.get(piece.source)?;
                let edge_t = if t.left { piece.a } else { piece.b };
                let kf_t = src
                    .info
                    .keyframes
                    .iter()
                    .copied()
                    .min_by_key(|&k| (k.ticks() - edge_t.ticks()).abs())?;
                ((kf_t - edge_t).ticks().abs() <= Hns::from_millis(250).ticks())
                    .then_some((edge_x, kf_t))
            })
        } else if self.hover_split {
            self.timeline.locate(self.player.playhead).and_then(|(i, src_t)| {
                let piece = &self.timeline.pieces[i];
                if piece.gap {
                    return None;
                }
                let kf_t = model::nearest_split_keyframe(
                    piece,
                    src_t,
                    &self.sources.get(piece.source)?.info.keyframes,
                )?;
                let timeline_t = self.timeline.start_of(i) + (kf_t - piece.a);
                Some((x_of(timeline_t), kf_t))
            })
        } else {
            None
        }
        .filter(|(kx, _)| *kx >= 0.0 && *kx <= vw)
        .map(|(kx, kf_t)| {
            let pill_x = if kx + 100.0 > vw { (kx - 96.0).max(2.0) } else { kx + 6.0 };
            div()
                .absolute()
                .top_0()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .h_full()
                        .left(px(kx - 0.5))
                        .w(px(1.5))
                        .bg(rgb(theme::WARN)),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(RULER_HEIGHT + 4.0))
                        .left(px(pill_x))
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(theme::RADIUS_SM))
                        .bg(rgba(theme::SCRIM))
                        .border_1()
                        .border_color(rgb(theme::WARN))
                        .text_size(px(theme::TEXT_MICRO))
                        .font_features(tabular_features())
                        .text_color(rgb(theme::WARN))
                        .child(format!("KF {}", clock(kf_t))),
                )
        });

        let ph_x = x_of(self.player.playhead);
        let ph_visible = ph_x >= -5.0 && ph_x <= vw + 5.0;
        let playhead_line = ph_visible.then(|| {
            div()
                .absolute()
                .top(px(RULER_HEIGHT))
                .bottom_0()
                .left(px(ph_x - 5.0))
                .w(px(10.))
                .flex()
                .justify_center()
                .cursor_col_resize()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        this.moving = None;
                        this.begin_scrub();
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(div().w(px(2.)).h_full().bg(rgb(theme::FG)))
        });
        let playhead_cap = ph_visible.then(|| {
            div()
                .id("editor-playhead-cap")
                .absolute()
                .top(px(RULER_HEIGHT - 8.0))
                .left(px(ph_x - 5.0))
                .w(px(10.))
                .h(px(10.))
                .rounded(px(2.))
                .bg(rgb(theme::FG))
                .cursor_col_resize()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        this.moving = None;
                        this.begin_scrub();
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
        });

        let sel_overlay = self.sel.filter(|(a, b)| a != b).and_then(|(a, b)| {
            let (a, b) = (a.min(b), a.max(b));
            let (x0, x1) = (x_of(a), x_of(b));
            if x1 < 0.0 || x0 > vw {
                return None;
            }
            let cx0 = x0.max(0.0);
            let w = (x1.min(vw) - cx0).max(1.0);
            let edge = |left: bool| {
                let fixed = if left { b } else { a };
                div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .w(px(8.))
                    .left(px(if left { -4.0 } else { w - 4.0 }))
                    .flex()
                    .justify_center()
                    .cursor_col_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            this.begin_range(fixed);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child(div().w(px(2.)).h_full().bg(rgb(theme::BRAND)))
            };
            Some(
                div()
                    .absolute()
                    .top(px(RULER_HEIGHT))
                    .bottom_0()
                    .left(px(cx0))
                    .w(px(w))
                    .child(div().size_full().bg(rgb(theme::BRAND)).opacity(0.22))
                    .child(edge(true))
                    .child(edge(false))
                    .child(
                        div()
                            .absolute()
                            .top(px(3.))
                            .left(px(6.))
                            .px(px(6.))
                            .py(px(1.))
                            .whitespace_nowrap()
                            .rounded(px(theme::RADIUS_SM))
                            .bg(rgba(theme::SCRIM))
                            .border_1()
                            .border_color(rgb(theme::BRAND_BORDER))
                            .text_size(px(theme::TEXT_MICRO))
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_features(tabular_features())
                            .text_color(rgb(theme::FG))
                            .child(format!(
                                "{} \u{2013} {}  \u{00b7}  {}",
                                clock(a),
                                clock(b),
                                model::secs_label(b - a)
                            )),
                    ),
            )
        });

        let strip = div()
            .id("editor-strip")
            .aria_label("Timeline")
            .relative()
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .child(ruler)
            .child(video_lane)
            .children(lanes)
            .children(sel_overlay)
            .children(snap_marker)
            .children(playhead_line)
            .children(playhead_cap)
            .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
                let bounds = this.strip.get();
                let anchor_x = f32::from(ev.position.x - bounds.origin.x);
                let (dx, dy) = match ev.delta {
                    ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
                    ScrollDelta::Lines(p) => (p.x * 40.0, p.y * 40.0),
                };
                if ev.modifiers.control {
                    let factor = 1.12_f32.powf((dy / 40.0).clamp(-3.0, 3.0));
                    this.set_zoom_at(model::zoom_step(this.zoom, factor), anchor_x, cx);
                    cx.stop_propagation();
                } else if this.zoom > model::MIN_ZOOM + 0.01 {
                    let pan_delta = if dx.abs() > 0.1 {
                        -dx
                    } else if ev.modifiers.shift {
                        -dy
                    } else {
                        0.0
                    };
                    if pan_delta.abs() > 0.1 {
                        this.pan_by(pan_delta, cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.sel_anchor.is_some() && ev.dragging() {
                    this.drag_range(ev.position.x);
                    cx.notify();
                } else if this.drag.is_some() && ev.dragging() {
                    this.drag_point(ev);
                    cx.notify();
                } else if this.trim.is_some() && ev.dragging() {
                    this.drag_edge(ev);
                    cx.notify();
                } else if this.moving.is_some() && ev.dragging() {
                    this.drag_move(ev);
                    cx.notify();
                } else if this.ranging && ev.dragging() {
                    if let Some(i) = this.range.map(|r| r.1) {
                        let at = this.piece_time(i, ev.position.x);
                        if let Some(r) = this.range.as_mut() {
                            r.3 = at;
                        }
                    }
                    cx.notify();
                } else if this.scrubbing && ev.dragging() {
                    this.seek(this.time_at(ev.position.x), cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)));

        let drag_hint = reorderable.then(|| {
            let dot = || div().size(px(2.)).rounded_full().bg(rgb(theme::MUTED_FG));
            let col = || div().flex().flex_col().gap(px(2.)).child(dot()).child(dot()).child(dot());
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .child(div().flex().flex_row().gap(px(2.)).child(col()).child(col()))
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(rgb(theme::MUTED_FG))
                        .child("Drag a clip to reorder"),
                )
        });

        let scrollbar = (self.zoom > model::MIN_ZOOM + 0.01 && cw > vw).then(|| {
            let max_pan = (cw - vw).max(1.0);
            let thumb_w = (vw * (vw / cw)).clamp(28.0, vw);
            let travel = (vw - thumb_w).max(1.0);
            let thumb_x = (self.pan_x / max_pan) * travel;
            let sb_cell = self.scrollbar_bounds.clone();
            div()
                .id("editor-timeline-scrollbar")
                .relative()
                .w_full()
                .h(px(10.))
                .rounded_full()
                .bg(rgb(theme::SURFACE_INSET))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .cursor_pointer()
                .child(
                    canvas(move |b, _, _| sb_cell.set(b), |_, (), _, _| {}).absolute().size_full(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        let bounds = this.scrollbar_bounds.get();
                        let vw = f32::from(bounds.size.width).max(1.0);
                        let cw = model::content_width(vw, this.zoom);
                        let thumb_w = (vw * (vw / cw)).clamp(28.0, vw);
                        let travel = (vw - thumb_w).max(1.0);
                        let local_x = f32::from(ev.position.x - bounds.origin.x);
                        this.pan_x = model::clamp_pan(
                            ((local_x - thumb_w * 0.5) / travel) * (cw - vw).max(0.0),
                            vw,
                            this.zoom,
                        );
                        this.scrollbar_drag = Some((f32::from(ev.position.x), this.pan_x));
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("editor-timeline-scrollbar-thumb")
                        .absolute()
                        .top(px(1.))
                        .left(px(thumb_x))
                        .w(px(thumb_w))
                        .h(px(6.))
                        .rounded_full()
                        .bg(rgb(theme::BORDER_STRONG))
                        .hover(|s| s.bg(rgb(theme::BRAND)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                                this.scrollbar_drag = Some((f32::from(ev.position.x), this.pan_x));
                                cx.stop_propagation();
                            }),
                        ),
                )
        });

        div()
            .group("editor-timeline")
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::CARD))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .child(toolbar)
            .child(head)
            // Inset on both sides so the pieces sit centred in the card; the lane measures itself,
            // so hit-testing, trim, drag and the playhead follow the inset without any offset.
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_2()
                    .child(strip)
                    .children(drag_hint)
                    .children(scrollbar),
            )
            // The shortcut hints only show while the pointer is over the timeline.
            .child(
                muted(
                    "Ruler/lanes scrub \u{00b7} Double-click or Alt+Click envelope to add point \u{00b7} Shift+drag silences stretch \u{00b7} Ctrl+Wheel zooms",
                )
                .id("editor-timeline-help")
                .opacity(0.)
                .group_hover("editor-timeline", |s| s.opacity(1.)),
            )
    }
}
