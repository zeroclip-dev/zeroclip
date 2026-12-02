//! The Editor tab: put one or more clips on a timeline, split them into pieces (A, B, C...), delete
//! or reorder pieces, set the volume or mute of each audio track per piece, and save the result
//! as a new file or as one file per piece. Video is always stream-copied; only an edited audio
//! track is re-encoded, so every cut lands on a keyframe.
//!
//! The picture and sound come from the in-app player (`player.rs`).
//!
//! Every ffmpeg call runs on a background thread. The view polls nothing: the task that started
//! the job updates the view when the job returns.

mod export;
mod export_ui;
mod inspector;
pub(crate) mod model;
pub mod player;
mod thumb_cache;
mod timeline;
mod transport;
mod waveforms;

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Bounds, Context, ExternalPaths, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent, ParentElement, PathPromptOptions,
    Pixels, Render, RenderImage, SharedString, StatefulInteractiveElement as _, Styled, WeakEntity,
    Window, div, px, rgb,
};
use zc_core::Hns;
use zc_core::display::format_size;
use zc_core::settings::{FinishChoice, PlayerSettings};
use zc_editor::concat::StreamInfo;
use zc_editor::ffmpeg::{Ffmpeg, FfmpegError, ProbeInfo};
use zc_store::Store;

use self::export::ExportProgress;
use self::model::{Piece, PiecePlan, Timeline, TrackEdit, TrackMix};
use self::player::{Player, Sound};
use self::thumb_cache::{ThumbCache, ThumbKey};
use super::clips::{
    ClipFile, GRID_GAP, Thumbs, age, card_picture, clip_card, display_name, ensure_scanned_async,
    grid_card_width,
};
use super::components::{
    button::{button, button_danger, button_icon, button_primary_icon, button_primary_if},
    card::kbd,
    slider::SliderState,
    status_dot::status_dot,
};
use super::icons::icon;
use super::{tabular_features, theme};
use crate::app::ZeroClipApp;

/// Bar width before the first paint has measured the real one.
const FALLBACK_WIDTH: f32 = 720.0;
const HEAD_HEIGHT: f32 = 28.0;
const RULER_HEIGHT: f32 = 24.0;
const VIDEO_LANE_HEIGHT: f32 = 48.0;
const LANE_HEIGHT: f32 = 40.0;
/// Width of each trim-edge grab handle on the selected piece.
const HANDLE_W: f32 = 12.0;
/// Size of one thumbnail in the video lane (16:9 at the lane's inner height).
const THUMB_H: f32 = 40.0;
const THUMB_W: f32 = 72.0;
/// One waveform bar is at least this far from the previous one.
const BAR_STEP: f32 = 3.0;
/// The picture's height is this share of the window's, within these limits.
const VIDEO_SHARE: f32 = 0.46;
const VIDEO_MIN: f32 = 180.0;
const VIDEO_MAX: f32 = 760.0;
/// The slim inspector beside the picture, and the window width from which it sits beside it.
const SIDE_WIDTH: f32 = 320.0;
const WIDE: f32 = 1_020.0;
/// How often the picture is refreshed while playing.
const TICK: Duration = Duration::from_millis(16);
/// Minimum interval between background thumbnail visibility scans while playing/scrolling.
const THUMB_SCAN_THROTTLE: Duration = Duration::from_millis(150);
/// Pieces are tinted in turn so neighbours read as separate.
const TINTS: [u32; 2] = [theme::SURFACE_RAISED, theme::PIECE_ALT];

/// How far (px) a press on a piece must move before it becomes a reorder drag, so a click still
/// just selects without surprise jumps.
const MOVE_THRESHOLD: f32 = 8.0;
/// A picked range's ends snap to a piece boundary within this many px.
const SNAP_PX: f32 = 6.0;
/// What Up and Down change the preview volume by, in percentage points.
const VOLUME_STEP: i32 = 5;
/// How long after the last volume change the setting is written to disk.
const PERSIST_DEBOUNCE: Duration = Duration::from_millis(200);
/// The range of a track's gain slider in the lane header.
const MIX_MIN_DB: f64 = -30.0;
const MIX_MAX_DB: f64 = 12.0;
/// Fine step size (0.1 s) for Left/Right arrow keys, and coarse jump (5 s) for Shift+Left/Right.
const STEP_FINE: Hns = Hns::from_millis(100);
const STEP_COARSE: Hns = Hns::from_secs(5);
/// Most clips the empty editor offers.
const PICKER_CLIPS: usize = 24;

/// A clip on the timeline's list of sources.
struct Source {
    path: PathBuf,
    name: String,
    info: ProbeInfo,
    /// One per audio track; `None` until computed, or if the track has no usable audio.
    waves: Vec<Option<Vec<f32>>>,
    /// Moments marked while the clip was recorded.
    bookmarks: Vec<zc_core::bookmarks::Marker>,
}

enum Export {
    Idle,
    Running {
        label: String,
        progress: Arc<ExportProgress>,
    },
    Done {
        files: Vec<PathBuf>,
        took: Duration,
        /// Unique source clips that contributed to this export.
        used_sources: Vec<PathBuf>,
        /// Whether the source clip(s) have already been moved to the Recycle Bin.
        originals_trashed: bool,
        /// Whether a Recycle Bin operation is currently in flight for this export.
        trashing_originals: bool,
    },
    Failed(String),
}

/// An export waiting for the running one. Owns a snapshot of the sources, so timeline edits made
/// after queueing it do not change what it writes.
struct QueuedJob {
    label: String,
    jobs: Vec<(Vec<PiecePlan>, PathBuf)>,
    sources: Vec<PathBuf>,
    infos: Vec<StreamInfo>,
    /// Unique non-gap source paths referenced by `jobs`.
    used_sources: Vec<PathBuf>,
    /// Whether the user requested moving the original source clip(s) to Recycle Bin on success.
    delete_original: bool,
}

/// Undo/Redo snapshot keeping pieces together with their mixer and solo configuration.
#[derive(Clone)]
struct HistorySnapshot {
    pieces: Vec<Piece>,
    mix: Vec<TrackMix>,
    solo: Option<usize>,
}

/// A volume envelope point being dragged; defers pushing undo until it actually moves.
struct PointDrag {
    piece: usize,
    track: usize,
    point: usize,
    before: Option<HistorySnapshot>,
}

/// Hovered audio-lane envelope target: `(piece, track, piece_time, db, existing_point)`.
#[derive(Clone, Copy)]
struct HoverEnvelope {
    piece: usize,
    track: usize,
    at: Hns,
    db: f64,
    point: Option<usize>,
}

/// A piece pressed on the video strip. It turns into a reorder drag once the mouse has moved
/// [`MOVE_THRESHOLD`] px; until then a release is a clean click.
struct MoveDrag {
    from: usize,
    /// Timeline time under the initial press, used to seek on a plain click.
    click_t: Hns,
    /// Where the mouse went down, window x.
    x0: f32,
    active: bool,
    /// How far the mouse has moved since, px.
    dx: f32,
    /// The index the piece takes if dropped now.
    target: usize,
}

/// A piece edge being dragged: which piece and side, where the mouse went down, how much time a
/// pixel is, the piece as it was, and the frozen display coordinate frame so ghosts don't jump.
struct TrimDrag {
    index: usize,
    left: bool,
    x0: f32,
    per_px: f64,
    orig: Piece,
    /// Ghost room (`gl`, `gr`) of the dragged piece at the moment the handle was grabbed.
    gl: Hns,
    gr: Hns,
    /// Display start of every piece (with `gl`/`gr` baked in) and total display length at grab time.
    starts: Vec<Hns>,
    total: Hns,
    /// Pre-trim snapshot pushed to `undo` only once the pointer actually mutates the piece.
    before: Option<HistorySnapshot>,
}

pub struct EditorView {
    app: WeakEntity<ZeroClipApp>,
    ffmpeg_path: Option<PathBuf>,
    ffmpeg: Option<Ffmpeg>,
    store: Option<Arc<Mutex<Store>>>,
    /// The recording's AAC bitrate, reused when an edited track is re-encoded.
    bitrate_bps: u32,
    sources: Vec<Source>,
    timeline: Timeline,
    /// The selected piece (always kept in sync with the inspector and Delete).
    selected: Option<usize>,
    /// Selected interior volume envelope point `(piece, track, point)`, highlighted & deletable.
    selected_point: Option<(usize, usize, usize)>,
    /// Names of clips still being read, and the last problem adding one.
    loading: Vec<String>,
    problem: Option<String>,
    /// Bumped when the project is replaced, so a slow job for the old one is ignored.
    generation: u64,
    /// The timeline's viewport bounds from the last paint, to turn mouse positions into times.
    strip: Rc<Cell<Bounds<Pixels>>>,
    /// The width the timeline viewport was last drawn at.
    drawn_width: f32,
    /// Horizontal timeline zoom (`1.0` = fit all) and pan offset in content px.
    zoom: f32,
    pan_x: f32,
    /// Horizontal scrollbar drag `(pointer_x0, orig_pan_x)`.
    scrollbar_drag: Option<(f32, f32)>,
    /// Scrollbar track bounds from the last paint.
    scrollbar_bounds: Rc<Cell<Bounds<Pixels>>>,
    scrubbing: bool,
    /// Playback was running when the scrub started; resumes from the final position on release.
    scrub_resume: bool,
    /// Latest scrub time waiting for the in-flight still decode to finish (older ones are dropped).
    scrub_pending: Option<Hns>,
    player: Player,
    /// Whether a task is already ticking the player.
    ticking: bool,
    /// Thumbnails for the clip picker of the empty editor.
    clip_thumbs: Thumbs,
    export: Export,
    /// Output files of the running export, so later names do not collide with them.
    running_outputs: Vec<PathBuf>,
    /// Exports requested while one is running; each starts when the one before it finishes.
    queued: Vec<QueuedJob>,
    /// The "what now?" choice is showing.
    finishing: bool,
    /// Whether to move the original source clip(s) to Recycle Bin automatically after export.
    delete_original_after_save: bool,
    /// A piece edge being dragged.
    trim: Option<TrimDrag>,
    /// Ghost room kept after a trim so the scale doesn't jump on release: `(piece index, a, b,
    /// gl, gr)`, valid only while that piece still has exactly `a..b`.
    ghost_hold: Option<(usize, Hns, Hns, Hns, Hns)>,
    /// "Close the editor?" is showing.
    confirm_close: bool,
    /// Whether the choice is kept for next time.
    remember: bool,
    /// The remembered choice for Done.
    finish: FinishChoice,
    /// Soloed audio track (`None` = play the mix of tracks `1..`, or Master on a one-track clip).
    solo: Option<usize>,
    /// The mixer: each audio track's mute and gain, applied on top of every piece's own edits.
    mix: Vec<TrackMix>,
    /// One per track's gain slider in the lane headers.
    mix_sliders: Vec<SliderState>,
    /// Bounded LRU cache of timeline thumbnails keyed by `(source path, quantized timestamp)`.
    thumb_cache: ThumbCache<Arc<RenderImage>>,
    /// Keys currently being decoded on a background thread so we never spawn duplicates.
    thumb_in_flight: HashSet<ThumbKey>,
    /// Thumbnails waiting for the one decode worker, newest request first.
    thumb_queue: VecDeque<(Hns, ThumbKey)>,
    /// Whether the single thumbnail decode worker loop is currently running.
    /// Cleared only by the worker itself on exit so rapid resets never spawn duplicate workers.
    thumb_worker: bool,
    /// Monotonic generation token shared with the thumbnail worker to cancel stale decodes.
    thumb_gen: Arc<AtomicU64>,
    /// Thumbnails ffmpeg gave nothing for: not asked again (cleared with the project).
    thumb_failed: HashSet<ThumbKey>,
    /// Last time `ensure_visible_thumbs` scanned and the layout signature of that scan.
    last_thumb_scan: Option<Instant>,
    last_thumb_layout: (u64, usize, i32, i32, i64),
    focus: Option<FocusHandle>,
    /// Subscription pausing playback when the OS window loses focus or is minimised.
    window_activation_sub: Option<gpui::Subscription>,
    /// Last observed OS window activation state.
    window_active: bool,
    /// Remembers whether playback was active when the window lost focus (never auto-resumes).
    paused_on_blur: bool,
    /// The page should take keyboard focus on its next draw (it was just shown). Otherwise it only
    /// does when nothing at all has focus, so it never pulls it from something else on every draw.
    focus_pending: bool,
    /// Whether the timeline and editing tools show. Off, the clip plays like in a normal player.
    editing: bool,
    /// The picture is showing over the whole window, with a bar to seek by.
    fullscreen: bool,
    full_bar: Rc<Cell<Bounds<Pixels>>>,
    full_volume_slider: SliderState,
    /// Hover fraction (`0..=1`) over the fullscreen seek bar for preview tooltip.
    full_hover_frac: Option<f32>,
    /// Each audio lane's bounds from the last paint, to turn a mouse position into a level.
    lanes: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    /// The volume point being dragged.
    drag: Option<PointDrag>,
    /// Hovered envelope target in an audio lane.
    hover_env: Option<HoverEnvelope>,
    /// Whether the user is hovering the Split button (to preview the snap keyframe line).
    hover_split: bool,
    /// A stretch of one track picked with Shift+drag (track, piece, from, to, in piece time).
    /// Delete silences it.
    range: Option<(usize, usize, Hns, Hns)>,
    ranging: bool,
    /// A range of the whole timeline picked with Alt+drag (timeline time, ends in either order
    /// while dragging), and the fixed edge while one of its ends is being dragged.
    sel: Option<(Hns, Hns)>,
    sel_anchor: Option<Hns>,
    /// Earlier and undone timeline + mixer states.
    undo: Vec<HistorySnapshot>,
    redo: Vec<HistorySnapshot>,
    /// A piece being pressed or dragged to a new place in the order.
    moving: Option<MoveDrag>,
    /// The preview's volume (`0..=100`), mute, and the level Unmute returns to. Preview only:
    /// the export never sees them.
    volume: u8,
    muted: bool,
    last_volume: u8,
    volume_slider: SliderState,
    /// Whether the saved volume was read from the app yet, and whether a change still has to be
    /// written to disk (writes are debounced while the slider moves).
    prefs_loaded: bool,
    prefs_dirty: bool,
    persist_gen: u64,
}

impl Drop for EditorView {
    fn drop(&mut self) {
        if let Export::Running { progress, .. } = &self.export {
            progress.cancel();
        }
        self.queued.clear();
        self.generation = self.generation.wrapping_add(1);
        waveforms::set_project_generation(self.generation);
        self.thumb_gen.fetch_add(1, Ordering::AcqRel);
        self.player.pause();
    }
}

impl EditorView {
    pub fn new(app: WeakEntity<ZeroClipApp>) -> Self {
        let player = Player::default();
        player.enable_live_mix();
        Self {
            app,
            ffmpeg_path: None,
            ffmpeg: None,
            store: None,
            bitrate_bps: 160_000,
            sources: Vec::new(),
            timeline: Timeline::default(),
            selected: None,
            selected_point: None,
            loading: Vec::new(),
            problem: None,
            generation: 0,
            strip: Rc::new(Cell::new(Bounds::default())),
            drawn_width: 0.0,
            zoom: model::MIN_ZOOM,
            pan_x: 0.0,
            scrollbar_drag: None,
            scrollbar_bounds: Rc::new(Cell::new(Bounds::default())),
            scrubbing: false,
            scrub_resume: false,
            scrub_pending: None,
            lanes: Rc::default(),
            drag: None,
            hover_env: None,
            hover_split: false,
            range: None,
            ranging: false,
            sel: None,
            sel_anchor: None,
            undo: Vec::new(),
            redo: Vec::new(),
            moving: None,
            volume: PlayerSettings::default().volume,
            muted: false,
            last_volume: 100,
            volume_slider: SliderState::default(),
            prefs_loaded: false,
            prefs_dirty: false,
            persist_gen: 0,
            player,
            ticking: false,
            clip_thumbs: Thumbs::default(),
            export: Export::Idle,
            running_outputs: Vec::new(),
            queued: Vec::new(),
            finishing: false,
            delete_original_after_save: false,
            confirm_close: false,
            trim: None,
            ghost_hold: None,
            remember: false,
            finish: FinishChoice::Ask,
            solo: None,
            mix: Vec::new(),
            mix_sliders: Vec::new(),
            thumb_cache: ThumbCache::default(),
            thumb_in_flight: HashSet::new(),
            thumb_queue: VecDeque::new(),
            thumb_worker: false,
            thumb_gen: Arc::new(AtomicU64::new(0)),
            thumb_failed: HashSet::new(),
            last_thumb_scan: None,
            last_thumb_layout: (0, 0, 0, 0, 0),
            focus: None,
            window_activation_sub: None,
            window_active: true,
            paused_on_blur: false,
            focus_pending: true,
            editing: true,
            fullscreen: false,
            full_bar: Rc::new(Cell::new(Bounds::default())),
            full_volume_slider: SliderState::default(),
            full_hover_frac: None,
        }
    }

    /// Starts a new project with `path` on the timeline.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &mut self,
        path: PathBuf,
        watch: bool,
        prefs: Option<FinishChoice>,
        ffmpeg_path: Option<PathBuf>,
        store: Option<Arc<Mutex<Store>>>,
        bitrate_bps: u32,
        cx: &mut Context<Self>,
    ) {
        self.ffmpeg_path = ffmpeg_path;
        self.store = store;
        self.bitrate_bps = bitrate_bps;
        self.reset();
        self.flush_spent_textures(cx);
        self.editing = !watch;
        // The app hands its saved choices in: reading it from here would panic when it is the one
        // calling (it is being updated).
        if let Some(finish) = prefs {
            self.finish = finish;
        }
        self.add_clip(path, cx);
    }

    /// Cancels any active export, clears queued exports, and stops player/audio/thumbnail/waveform
    /// workers cleanly when the application is quitting.
    ///
    /// Safe to call while `ZeroClipApp` is mutably borrowed (e.g. from `on_app_quit`).
    pub fn cancel_for_quit(&mut self, cx: &mut Context<Self>) {
        self.reset();
        self.flush_spent_textures(cx);
        cx.notify();
    }

    /// Empties the project: no clips, no history, no picture. Evicts cached timeline thumbnail
    /// textures into [`Player::spent`] for GPU cleanup.
    pub(super) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        waveforms::set_project_generation(self.generation);
        self.thumb_gen.fetch_add(1, Ordering::AcqRel);
        if let Export::Running { progress, .. } = &self.export {
            progress.cancel();
        }
        self.player.pause();
        self.ffmpeg = None;
        self.sources.clear();
        self.timeline = Timeline::default();
        self.mix.clear();
        self.solo = None;
        self.undo.clear();
        self.redo.clear();
        self.drag = None;
        self.hover_env = None;
        self.hover_split = false;
        self.moving = None;
        self.trim = None;
        self.ghost_hold = None;
        self.selected = None;
        self.selected_point = None;
        self.loading.clear();
        self.problem = None;
        self.zoom = model::MIN_ZOOM;
        self.pan_x = 0.0;
        self.scrollbar_drag = None;
        self.scrubbing = false;
        self.scrub_resume = false;
        self.scrub_pending = None;
        self.player.reset();
        // Move all cached timeline thumbnails into `spent` so their GPU textures are released.
        self.player.spent.extend(self.thumb_cache.take_all());
        self.sync_live_mix();
        self.finishing = false;
        self.delete_original_after_save = false;
        self.confirm_close = false;
        self.range = None;
        self.ranging = false;
        self.sel = None;
        self.sel_anchor = None;
        self.export = Export::Idle;
        self.queued.clear();
        self.running_outputs.clear();
        self.paused_on_blur = false;
        self.thumb_in_flight.clear();
        self.thumb_queue.clear();
        // NOTE: Do NOT clear `self.thumb_worker` here — the single running worker loop clears it
        // itself when `thumb_queue` is empty so rapid resets never spawn duplicate concurrent
        // `player::still` workers.
        self.thumb_failed.clear();
        self.last_thumb_scan = None;
        self.last_thumb_layout = (0, 0, 0, 0, 0);
    }

    /// Asynchronously drops every texture queued in [`Player::spent`] across open windows so GPU
    /// memory is released even when the Editor tab is no longer rendering.
    pub(super) fn flush_spent_textures(&mut self, cx: &mut Context<Self>) {
        if self.player.spent.is_empty() {
            return;
        }
        let spent = std::mem::take(&mut self.player.spent);
        cx.spawn(async move |_, cx| {
            cx.update(|cx| {
                for handle in cx.windows() {
                    let _ = handle.update(cx, |_, window, _| {
                        for img in &spent {
                            let _ = window.drop_image(Arc::clone(img));
                        }
                    });
                }
            });
        })
        .detach();
    }

    /// Reads `path` in the background, then puts it at the end of the timeline.
    fn add_clip(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let generation = self.generation;
        let ffmpeg_path = self.ffmpeg_path.clone();
        let known = self.ffmpeg.clone();
        let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        self.loading.push(name);
        self.problem = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move {
                        let ffmpeg = match known {
                            Some(ffmpeg) => ffmpeg,
                            None => Ffmpeg::locate(ffmpeg_path.as_deref())?,
                        };
                        let info = ffmpeg.probe(&path)?;
                        Ok::<_, FfmpegError>((ffmpeg, info))
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| this.probed(generation, path, result, cx));
        })
        .detach();
    }

    fn probed(
        &mut self,
        generation: u64,
        path: PathBuf,
        result: Result<(Ffmpeg, ProbeInfo), FfmpegError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        // The entry of this clip, not just the last one: reads finish in any order.
        let read_name =
            path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        if let Some(at) = self.loading.iter().position(|n| *n == read_name) {
            self.loading.remove(at);
        }
        match result {
            Ok((ffmpeg, info)) => {
                // Clips differ in how many audio tracks they have (an app that was closed has no
                // track), so those are not compared; every piece keeps the tracks all share.
                let same_audio = |s: StreamInfo| StreamInfo { audio_tracks: 0, ..s };
                // Compare with a clip still on the timeline: a deleted clip stays in `sources`
                // for undo, but must not block a clip that only has to match what is left.
                // A gap only borrows a clip's layout and may name a deleted one: skip it.
                let first_piece = self.timeline.pieces.iter().find(|p| !p.gap);
                if let Some(first) = first_piece.and_then(|p| self.sources.get(p.source))
                    && let Err(error) = zc_editor::concat::check_compatible(&[
                        same_audio(first.info.stream),
                        same_audio(info.stream),
                    ])
                {
                    self.problem = Some(format!(
                        "This clip can't join the others without re-encoding: {error}."
                    ));
                    cx.notify();
                    return;
                }
                let own = usize::from(info.stream.audio_tracks);
                // Tracks are joined by position, so keep only the leading run whose names match:
                // a clip recorded without Mic must not put its Discord track in the Mic lane.
                let new_names: Vec<String> = (0..own)
                    .map(|t| match info.audio_names.get(t) {
                        Some(n) if !n.is_empty() => n.clone(),
                        _ => track_name(t),
                    })
                    .collect();
                let old_names: Option<Vec<String>> = first_piece.map(|p| {
                    (0..p.tracks.len()).map(|t| track_label(&self.sources[p.source], t)).collect()
                });
                let tracks = old_names.as_ref().map_or(own, |old| {
                    old.iter().zip(&new_names).take_while(|(a, b)| a == b).count()
                });
                if let Some(old) = old_names.as_ref().filter(|o| o.len() > tracks || own > tracks) {
                    let mut dropped: Vec<&str> = old[tracks..]
                        .iter()
                        .chain(&new_names[tracks..])
                        .map(String::as_str)
                        .collect();
                    dropped.sort_unstable();
                    dropped.dedup();
                    self.problem = Some(format!(
                        "The clips' audio tracks don't all match, so the joined video keeps only the ones they share ({}) and drops {}.",
                        old[..tracks].join(", "),
                        dropped.join(", ")
                    ));
                }
                if self.mix_sliders.len() < own {
                    self.mix_sliders.resize_with(own, SliderState::default);
                }
                let index = self.sources.len();
                let name =
                    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                // The first clip opens the project; undo starts after it.
                if !self.timeline.pieces.is_empty() {
                    self.checkpoint();
                }
                for piece in &mut self.timeline.pieces {
                    piece.tracks.truncate(tracks);
                }
                // Anything that still points at a track that was just dropped would index past it.
                if self.range.is_some_and(|r| r.0 >= tracks)
                    || self.drag.as_ref().is_some_and(|d| d.track >= tracks)
                    || self.selected_point.is_some_and(|p| p.1 >= tracks)
                {
                    self.range = None;
                    self.drag = None;
                    self.selected_point = None;
                    self.ranging = false;
                }
                if self.solo.is_some_and(|s| s >= tracks) {
                    self.solo = None;
                }
                self.sync_live_mix();
                let first = self.timeline.pieces.is_empty();
                self.timeline.pieces.push(Piece {
                    source: index,
                    a: Hns::ZERO,
                    b: info.duration,
                    tracks: vec![TrackEdit::default(); tracks],
                    gap: false,
                });
                self.player.set_source_size(&path, info.stream.size);
                self.sources.push(Source {
                    bookmarks: zc_core::bookmarks::load_markers(&path),
                    path,
                    name,
                    info,
                    waves: vec![None; own],
                });
                // Only the lanes that are drawn: with several tracks, track 0 (Master) is hidden.
                for track in usize::from(tracks > 1)..tracks {
                    self.spawn_waveform(generation, &ffmpeg, index, track, cx);
                }
                self.ffmpeg = Some(ffmpeg);
                self.spawn_thumbs(index, cx);
                if first {
                    self.seek(Hns::ZERO, cx);
                }
            }
            Err(error) => {
                let hint = if matches!(error, FfmpegError::NotFound) {
                    " Set its path in Settings, Advanced, Editor."
                } else {
                    ""
                };
                self.problem = Some(format!("{error}.{hint}"));
            }
        }
        cx.notify();
    }

    /// Seeds the LRU thumbnail cache along a newly added clip, skipping timestamps already cached
    /// or decoding.
    fn spawn_thumbs(&mut self, source: usize, cx: &mut Context<Self>) {
        let Some(s) = self.sources.get(source) else { return };
        let (path, duration) = (s.path.clone(), s.info.duration);
        let count = ((duration.as_secs_f64() / 2.0) as usize).clamp(8, 40);
        let keys: Vec<ThumbKey> = (0..count)
            .map(|k| {
                // Mid-slot, so the first and last pictures sit inside the clip.
                let at =
                    Hns::from_secs_f64(duration.as_secs_f64() * (k as f64 + 0.5) / count as f64);
                ThumbKey::new(path.clone(), at)
            })
            .collect();
        self.queue_thumb_keys(keys, cx);
    }

    /// Decodes any uncached `keys` one at a time in the background and inserts them into the
    /// bounded LRU [`Self::thumb_cache`]. Evicted textures are pushed to [`Player::spent`] for GPU
    /// cleanup on the next render.
    ///
    /// At most one thumbnail worker task runs at any time, even across rapid project resets.
    fn queue_thumb_keys(&mut self, keys: Vec<ThumbKey>, cx: &mut Context<Self>) {
        let mut pending = Vec::new();
        for key in keys {
            if self.thumb_cache.get(&key).is_some() || self.thumb_failed.contains(&key) {
                continue;
            }
            if self.thumb_in_flight.insert(key.clone()) {
                // Rounding to a bucket can land past the end of the clip, where ffmpeg has no frame.
                let last = self
                    .sources
                    .iter()
                    .find(|s| s.path == key.path)
                    .map_or(Hns::from_ticks(i64::MAX), |s| {
                        (s.info.duration - Hns::from_millis(100)).max(Hns::ZERO)
                    });
                pending.push((key.timestamp().min(last), key));
            }
        }
        // Newest first: what the view asks for now beats an older, maybe scrolled-away request.
        for job in pending.into_iter().rev() {
            self.thumb_queue.push_front(job);
        }
        // Zooming, panning, or switching clips keeps this strictly to one ffmpeg at a time.
        if self.thumb_queue.is_empty() || self.thumb_worker {
            return;
        }
        self.thumb_worker = true;
        let thumb_gen = Arc::clone(&self.thumb_gen);
        cx.spawn(async move |this, cx| {
            loop {
                let next = this.update(cx, |this, _| {
                    let Some(ffmpeg) = this.ffmpeg.clone() else {
                        this.thumb_queue.clear();
                        this.thumb_in_flight.clear();
                        this.thumb_worker = false;
                        return None;
                    };
                    let Some((at, key)) = this.thumb_queue.pop_front() else {
                        this.thumb_worker = false;
                        return None;
                    };
                    let expected_thumb_gen = this.thumb_gen.load(Ordering::Acquire);
                    Some((this.generation, expected_thumb_gen, ffmpeg, at, key))
                });
                let Some((job_gen, expected_thumb_gen, ffmpeg_c, at, key)) = next.ok().flatten()
                else {
                    break;
                };
                let path = key.path.clone();
                let gen_check = Arc::clone(&thumb_gen);
                let image = cx
                    .background_executor()
                    .spawn(async move {
                        if gen_check.load(Ordering::Acquire) != expected_thumb_gen {
                            return None;
                        }
                        player::still(&ffmpeg_c, &path, at, THUMB_W as u32, THUMB_H as u32)
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    // If the project changed or paused mid-decode, drop the stale texture instead
                    // of inserting it, and loop to either pick up the new queue or exit cleanly.
                    if job_gen != this.generation
                        || this.thumb_gen.load(Ordering::Acquire) != expected_thumb_gen
                    {
                        if let Some(stale) = image {
                            this.player.spent.push(stale);
                        }
                        return true;
                    }
                    this.thumb_in_flight.remove(&key);
                    if let Some(image) = image {
                        if let Some(evicted) = this.thumb_cache.insert(key, image) {
                            this.player.spent.push(evicted);
                        }
                        cx.notify();
                    } else {
                        this.thumb_failed.insert(key);
                    }
                    true
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Touches visible cached thumbnails so they stay hot in the LRU, and queues background
    /// decodes for any missing quantized slots (throttled so playback repaints never spin).
    fn ensure_visible_thumbs(&mut self, cx: &mut Context<Self>) {
        if self.trim.is_some()
            || self.scrubbing
            || self.moving.is_some()
            || self.timeline.pieces.is_empty()
            || self.ffmpeg.is_none()
        {
            return;
        }
        let width = self.viewport_width();
        let total = self.disp_total();
        let layout_key = (
            self.generation,
            self.timeline.pieces.len(),
            (width * 10.0) as i32,
            (self.zoom * 100.0) as i32,
            total.ticks(),
        );
        let layout_changed = layout_key != self.last_thumb_layout;
        if !layout_changed
            && self.last_thumb_scan.is_some_and(|t| t.elapsed() < THUMB_SCAN_THROTTLE)
        {
            return;
        }
        self.last_thumb_scan = Some(Instant::now());
        self.last_thumb_layout = layout_key;

        let cw = model::content_width(width, self.zoom);
        let xd = |d: Hns| model::time_to_x(d, total, cw);
        let mut missing = Vec::new();
        for (i, piece) in self.timeline.pieces.iter().enumerate() {
            if piece.gap {
                continue;
            }
            let Some(source) = self.sources.get(piece.source) else { continue };
            let start = self.to_disp(self.timeline.start_of(i));
            let piece_w = (xd(start + piece.span()) - xd(start)).max(0.0);
            let vx0 = model::disp_to_viewport_x(start, total, width, self.zoom, self.pan_x);
            for (x, target) in desired_thumb_times(piece.a, piece.span(), piece_w) {
                // Only slots on screen: zoomed in, the rest of the timeline is thousands of px.
                let vx = vx0 + x;
                if vx + THUMB_W < 0.0 || vx > width {
                    continue;
                }
                let key = ThumbKey::new(source.path.clone(), target);
                if self.thumb_cache.get(&key).is_none()
                    && !self.thumb_in_flight.contains(&key)
                    && !self.thumb_failed.contains(&key)
                    && missing.len() < 24
                {
                    missing.push(key);
                }
            }
        }
        // What was queued for an earlier view is stale now; what is on screen replaces it.
        self.drop_thumb_queue();
        if !missing.is_empty() {
            self.queue_thumb_keys(missing, cx);
        }
    }

    /// Forgets queued (not yet decoding) thumbnails; the worker stops when the queue is empty.
    pub(super) fn drop_thumb_queue(&mut self) {
        for (_, key) in self.thumb_queue.drain(..) {
            self.thumb_in_flight.remove(&key);
        }
    }

    /// Stops playback, picture, sound, and releases timeline thumbnail GPU textures. Called when
    /// the user leaves the Editor tab.
    pub fn pause(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        // Leaving the editor: cancel queued thumbnails and free GPU VRAM until the user returns.
        self.thumb_gen.fetch_add(1, Ordering::AcqRel);
        self.drop_thumb_queue();
        self.player.spent.extend(self.thumb_cache.take_all());
        self.last_thumb_scan = None;
        self.last_thumb_layout = (0, 0, 0, 0, 0);
        if self.player.playing {
            self.player.pause();
            cx.notify();
        }
        self.flush_spent_textures(cx);
    }

    /// Empties the project when it holds `path`, a file that was just deleted.
    pub fn forget(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.sources.iter().any(|s| s.path == path) {
            self.reset();
            self.flush_spent_textures(cx);
            self.problem = Some("A clip on the timeline was deleted.".to_owned());
            cx.notify();
        }
    }

    /// Points the project at `to` when it holds `from`, a file that was just renamed.
    pub fn rename(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        let name = to.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let mut found = false;
        for source in self.sources.iter_mut().filter(|s| s.path == from) {
            source.path = to.to_path_buf();
            source.name.clone_from(&name);
            found = true;
        }
        if found {
            cx.notify();
        }
    }

    /// Adds every clip in `paths` to the end of the timeline. Anything that isn't a file is
    /// reported, not silently skipped.
    fn add_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let mut skipped = 0;
        for path in paths {
            if path.is_file() {
                // A relative path would resolve against whatever the working directory is later.
                self.add_clip(std::path::absolute(path).unwrap_or_else(|_| path.clone()), cx);
            } else {
                skipped += 1;
            }
        }
        if skipped > 0 {
            self.problem = Some(format!("{skipped} of those aren't files."));
            cx.notify();
        }
    }

    /// Ctrl+V: file paths on the clipboard, copied in Explorer or as text, join the timeline.
    pub(super) fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in item.entries() {
            if let gpui::ClipboardEntry::ExternalPaths(p) = entry {
                paths.extend(p.paths().iter().cloned());
            }
        }
        if paths.is_empty()
            && let Some(text) = item.text()
        {
            paths.extend(
                text.lines()
                    .map(|l| PathBuf::from(l.trim().trim_matches('"')))
                    .filter(|p| !p.as_os_str().is_empty()),
            );
        }
        if paths.is_empty() {
            self.problem = Some("Nothing to paste. Copy a clip's file or its path first.".into());
            cx.notify();
        } else {
            self.add_paths(&paths, cx);
        }
    }

    /// Opens the system file picker and adds the chosen videos. GPUI runs the dialog off the
    /// event handler; a blocking dialog inside a click handler aborts the app (see
    /// `app::pick_folder`).
    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add clip".into()),
        });
        cx.spawn(async move |this, cx| match chosen.await {
            Ok(Ok(Some(paths))) => {
                let _ = this.update(cx, |this, cx| this.add_paths(&paths, cx));
            }
            Ok(Err(error)) => tracing::warn!(%error, "file picker failed"),
            _ => {}
        })
        .detach();
    }

    /// A clip picked from the empty editor: opens a project on it with the app's saved choices.
    fn open_clip(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (finish, ffmpeg, store, bitrate) = self
            .app
            .upgrade()
            .map(|a| {
                let a = a.read(cx);
                (
                    Some(a.settings.editor.finish),
                    a.settings.editor.ffmpeg_path.clone(),
                    a.store.clone(),
                    a.settings.audio.bitrate_kbps * 1_000,
                )
            })
            .unwrap_or((None, None, None, self.bitrate_bps));
        self.open(path, false, finish, ffmpeg, store, bitrate, cx);
    }

    fn header(&self, cx: &mut Context<Self>) -> gpui::Div {
        let has_pieces = !self.timeline.pieces.is_empty();
        let running = matches!(self.export, Export::Running { .. });
        let length = has_pieces.then(|| {
            format!(
                "{} {} \u{00b7} {}",
                self.timeline.pieces.len(),
                if self.timeline.pieces.len() == 1 { "piece" } else { "pieces" },
                model::secs_label(self.timeline.total())
            )
        });
        let mut actions = div().flex().flex_row().items_center().gap_2();
        if has_pieces && self.editing {
            let can_undo = !self.undo.is_empty();
            let can_redo = !self.redo.is_empty();
            let mut undo_btn = button_enabled("editor-undo", "Undo", can_undo);
            if can_undo {
                undo_btn =
                    undo_btn.on_click(cx.listener(|this, _, _, cx| this.step_history(false, cx)));
            }
            let mut redo_btn = button_enabled("editor-redo", "Redo", can_redo);
            if can_redo {
                redo_btn =
                    redo_btn.on_click(cx.listener(|this, _, _, cx| this.step_history(true, cx)));
            }
            actions = actions.child(undo_btn).child(redo_btn);
        }
        actions = actions.child(
            button_icon("editor-pick", "plus", "Add clip")
                .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
        );
        if has_pieces {
            actions = actions.child(button_icon("editor-close", "x", "Close").on_click(
                cx.listener(|this, _, _, cx| {
                    this.confirm_close = true;
                    cx.notify();
                }),
            ));
            let export_label = match &self.export {
                Export::Running { progress, .. } => {
                    let queued = match self.queued.len() {
                        0 => String::new(),
                        n => format!(" +{n}"),
                    };
                    format!(
                        "Exporting {:.0}%{queued}",
                        (progress.fraction() * 100.0).clamp(0.0, 100.0)
                    )
                }
                _ => "Export".to_owned(),
            };
            // Stays clickable while exporting: another export is queued behind the running one.
            let mut export_btn = button_primary_if("header-export", "", true)
                .aria_label(export_label.clone())
                .font_features(tabular_features())
                .child(icon("download", theme::PRIMARY_FG).size(px(14.)))
                .child(export_label)
                .on_click(cx.listener(|this, _, _, cx| this.done(cx)));
            if !running {
                export_btn = export_btn.child(kbd("Ctrl+S"));
            }
            actions = actions.child(export_btn);
        }
        div()
            .flex_none()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(theme::page_title("Editor"))
            .children(length.map(|meta| {
                div()
                    .text_size(px(theme::TEXT_CAPTION))
                    .font_features(tabular_features())
                    .text_color(rgb(theme::MUTED_FG))
                    .child(meta)
            }))
            .child(div().flex_1())
            .child(actions)
    }

    /// The empty editor and its clip picker in one screen: recent clips as cards, a click loads
    /// one. The whole page is the drop target (see `render`).
    fn empty_view(&mut self, vp_w: f32, cx: &mut Context<Self>) -> gpui::Div {
        let Some(app) = self.app.upgrade() else { return div() };
        let dir = app.read(cx).output_dir();
        ensure_scanned_async(&app, dir, cx);
        let (clips, thumb_dir, ffmpeg_path) = {
            let app_ref = app.read(cx);
            (
                app_ref.clips.recent_videos(PICKER_CLIPS).cloned().collect::<Vec<ClipFile>>(),
                app_ref.paths.db_file.parent().map(|data| data.join("thumbs")),
                app_ref.settings.editor.ffmpeg_path.clone(),
            )
        };
        if let Some(thumb_dir) = &thumb_dir {
            let mut thumbs = std::mem::take(&mut self.clip_thumbs);
            thumbs.ensure(
                clips.iter(),
                thumb_dir,
                ffmpeg_path,
                |this: &mut Self| &mut this.clip_thumbs,
                cx,
            );
            self.clip_thumbs = thumbs;
        }
        if clips.is_empty() {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(icon("film", theme::MUTED_FG).size(px(28.)))
                .child(theme::section_heading("No clips yet"))
                .child(muted("Saved clips will show up here"))
                .child(
                    div().pt_2().child(
                        button_primary_icon("editor-empty-add", "plus", "Add clip")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                    ),
                );
        }
        // The page pads 16 px a side and keeps a 1 px border.
        let card_w = grid_card_width(vp_w - 2.0 * 16.0 - 2.0);
        let cards = clips.iter().enumerate().map(|(i, file)| {
            let thumb = thumb_dir.as_ref().and_then(|d| self.clip_thumbs.get(d, file));
            let meta = format!(
                "{} \u{b7} {}",
                format_size(file.size_bytes),
                file.modified.map_or_else(|| "Unknown date".to_owned(), age)
            );
            let path = file.path.clone();
            clip_card(
                ("editor-clip", i),
                card_w,
                false,
                display_name(&file.name),
                meta,
                card_picture(thumb, card_w),
                None::<gpui::Div>,
            )
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.open_clip(path.clone(), cx)))
        });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(theme::section_heading("Pick a clip to edit"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(theme::MUTED_FG))
                            .child("Or drop a video here, or paste a path with")
                            .child(kbd("Ctrl+V")),
                    ),
            )
            .child(
                div().id("editor-clips").flex_1().min_h_0().overflow_y_scroll().child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .content_start()
                        .gap(px(GRID_GAP))
                        .children(cards),
                ),
            )
    }

    /// Asks before closing the project, since closing drops every edit.
    fn close_prompt(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::CARD))
            .border_1()
            .border_color(rgb(theme::DANGER_BORDER))
            .child(theme::section_heading("Close the editor?"))
            .child(muted(
                "The pieces and every edit you made are dropped. Clips on disk are not touched.",
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(button_danger("close-yes", "Yes, close it").on_click(cx.listener(
                        |this, _, _, cx| {
                            let was_exporting = matches!(this.export, Export::Running { .. });
                            this.reset();
                            this.flush_spent_textures(cx);
                            if was_exporting {
                                this.set_app_exporting(false, cx);
                            }
                            cx.notify();
                        },
                    )))
                    .child(button("close-no", "Keep editing").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.confirm_close = false;
                            cx.notify();
                        },
                    ))),
            )
    }
}

impl Render for EditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.window_activation_sub.is_none() {
            self.window_activation_sub =
                Some(cx.observe_window_activation(window, |this, window, cx| {
                    this.handle_window_activation(window.is_window_active(), cx);
                }));
        }
        if self.window_active && !window.is_window_active() {
            self.handle_window_activation(false, cx);
        }
        // Frames that left the screen are removed from the GPU cache, or playback fills it.
        for old in self.player.spent.drain(..) {
            let _ = window.drop_image(old);
        }
        // The timeline's real width is only known after a paint; draw again once it is.
        let measured = f32::from(self.strip.get().size.width);
        if measured > 0.0 && (measured - self.drawn_width).abs() > 0.5 {
            self.drawn_width = measured;
            self.pan_x = model::clamp_pan(self.pan_x, measured, self.zoom);
            cx.notify();
        }
        self.load_volume_prefs(cx);
        // Keep visible thumbnails warm in the LRU and backfill any missing quantized slots.
        self.ensure_visible_thumbs(cx);
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        // Keys only reach the page while it has focus, which coming back from another tab loses.
        if (self.focus_pending || window.focused(cx).is_none())
            && !focus.contains_focused(window, cx)
        {
            window.focus(&focus, cx);
        }
        self.focus_pending = false;

        if self.fullscreen && !self.timeline.pieces.is_empty() {
            return div()
                .id("editor-fullscreen-root")
                .track_focus(&focus)
                .size_full()
                .on_key_down(
                    cx.listener(|this, ev: &KeyDownEvent, window, cx| this.key(ev, window, cx)),
                )
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                    if this.scrubbing && ev.dragging() {
                        let bounds = this.full_bar.get();
                        let x = f32::from(ev.position.x - bounds.origin.x);
                        let t = model::x_to_time(
                            x,
                            this.timeline.total(),
                            f32::from(bounds.size.width),
                        );
                        this.seek(t, cx);
                    }
                }))
                .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)))
                .child(self.full_view(cx))
                .into_any_element();
        }

        let viewport = window.viewport_size();
        let vp_h = f32::from(viewport.height);
        let vp_w = f32::from(viewport.width);
        let share = if self.editing { VIDEO_SHARE } else { 0.68 };
        let video_height = (vp_h * share).clamp(VIDEO_MIN, VIDEO_MAX * 1.5);
        let wide = vp_w >= WIDE;

        let empty = self.timeline.pieces.is_empty() && self.loading.is_empty();
        let tracks = self.timeline.pieces.first().map_or(0, |p| p.tracks.len());
        // A multi-track clip shows its own tracks, not Master (which export rebuilds from them).
        let shown_tracks = if tracks > 1 { tracks - 1 } else { tracks };
        // Shell chrome: 48 px top bar + 28 px status bar.
        let available_h = (vp_h - 76.0).max(0.0);
        let extra_h = (if self.problem.is_some() { 48.0 } else { 0.0 })
            + (if self.loading.is_empty() { 0.0 } else { 48.0 })
            + (if self.confirm_close { 148.0 } else { 0.0 });
        // Flex-fill when the viewport comfortably holds the full stage + timeline; fall back to
        // page scrolling on compact windows (such as 760x500) or when many tracks are expanded.
        let est_timeline_h = 168.0 + shown_tracks as f32 * 72.0;
        let flex_watch = !self.timeline.pieces.is_empty()
            && !self.editing
            && available_h >= VIDEO_MIN + 150.0 + extra_h;
        let flex_edit = !self.timeline.pieces.is_empty()
            && self.editing
            && wide
            && available_h >= 84.0 + est_timeline_h + extra_h + VIDEO_MIN + 64.0;
        let flex_fill = empty || flex_watch || flex_edit;

        let mut page = div()
            .id("editor-page")
            .track_focus(&focus)
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .px_4()
            .py_3()
            .border_1()
            .border_color(rgb(theme::BG))
            .drag_over::<ExternalPaths>(|s, _, _, _| s.border_color(rgb(theme::BRAND_BORDER)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_paths(paths.paths(), cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if let Some(focus) = &this.focus {
                        window.focus(focus, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.moving.is_some() {
                    this.drag_move(ev);
                    cx.notify();
                } else if this.trim.is_some() {
                    this.drag_edge(ev);
                    cx.notify();
                } else if this.drag.is_some() {
                    this.drag_point(ev);
                    cx.notify();
                } else if let Some((x0, pan0)) = this.scrollbar_drag {
                    let vw = this.viewport_width();
                    let cw = model::content_width(vw, this.zoom);
                    let dx = f32::from(ev.position.x) - x0;
                    if vw > 0.0 && cw > vw {
                        let track_range = (cw - vw).max(1.0);
                        let thumb_w = (vw * (vw / cw)).clamp(28.0, vw);
                        let thumb_travel = (vw - thumb_w).max(1.0);
                        this.pan_x =
                            model::clamp_pan(pan0 + dx * track_range / thumb_travel, vw, this.zoom);
                        cx.notify();
                    }
                } else if this.scrubbing {
                    this.seek(this.time_at(ev.position.x), cx);
                } else if this.sel_anchor.is_some() && ev.dragging() {
                    this.drag_range(ev.position.x);
                    cx.notify();
                } else if this.ranging
                    && ev.dragging()
                    && let Some(i) = this.range.map(|r| r.1)
                {
                    let at = this.piece_time(i, ev.position.x);
                    if let Some(r) = this.range.as_mut() {
                        r.3 = at;
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.release(cx)))
            .on_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| this.key(ev, window, cx)),
            )
            .child(self.header(cx));
        page = if flex_fill { page.overflow_hidden() } else { page.overflow_y_scroll() };
        if let Some(problem) = &self.problem {
            page = page.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::DANGER_SOFT))
                    .border_1()
                    .border_color(rgb(theme::DANGER_BORDER))
                    .text_size(px(theme::TEXT_CAPTION))
                    .text_color(rgb(theme::DANGER))
                    .child(icon("x", theme::DANGER).size(px(14.)))
                    .child(div().flex_1().min_w_0().child(problem.clone())),
            );
        }
        if !self.loading.is_empty() {
            page = page.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::SURFACE_RAISED))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .text_size(px(theme::TEXT_CAPTION))
                    .text_color(rgb(theme::FG_SOFT))
                    .child(status_dot(rgb(theme::BRAND)))
                    .child(format!("Reading {}.", self.loading.join(", "))),
            );
        }
        if empty {
            page = page.child(self.empty_view(vp_w, cx));
        }
        if self.confirm_close {
            page = page.child(self.close_prompt(cx));
        }
        if !self.timeline.pieces.is_empty() && !self.editing {
            if flex_watch {
                page =
                    page.child(div().flex_1().min_h_0().w_full().child(self.player_view(None, cx)));
            } else {
                page = page.child(self.player_view(Some(video_height), cx));
            }
        }
        if !self.timeline.pieces.is_empty() && self.editing {
            let export_priority = self.finishing || !matches!(self.export, Export::Idle);
            // Wide windows pair the hero video with a slim right inspector and full-width timeline
            // below; narrow windows (such as 760x500) keep video + timeline together at top and
            // fold inspector + export underneath so nothing clips.
            if flex_edit {
                let mut side = div()
                    .id("editor-side")
                    .w(px(SIDE_WIDTH))
                    .flex_none()
                    .min_h_0()
                    .h_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3();
                if export_priority {
                    side = side.children(self.finish_card(cx)).children(self.inspector(cx));
                } else {
                    side = side.children(self.inspector(cx)).children(self.finish_card(cx));
                }
                let top = div()
                    .w_full()
                    .flex_1()
                    .min_h(px(VIDEO_MIN + 60.))
                    .flex()
                    .flex_row()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .child(self.player_view(None, cx)),
                    )
                    .child(side);
                page = page.child(top).child(self.timeline_view(cx).flex_none());
            } else if wide {
                let mut side = div().w(px(SIDE_WIDTH)).flex_none().flex().flex_col().gap_3();
                if export_priority {
                    side = side.children(self.finish_card(cx)).children(self.inspector(cx));
                } else {
                    side = side.children(self.inspector(cx)).children(self.finish_card(cx));
                }
                let top = div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_3()
                    .child(div().flex_1().min_w_0().child(self.player_view(Some(video_height), cx)))
                    .child(side);
                page = page.child(top).child(self.timeline_view(cx));
            } else {
                let inspector = self.inspector(cx).map(|i| i.into_any_element());
                let finish = self.finish_card(cx).map(|f| f.into_any_element());
                let below: Vec<AnyElement> = if export_priority {
                    finish.into_iter().chain(inspector).collect()
                } else {
                    inspector.into_iter().chain(finish).collect()
                };
                let below = div().w_full().flex().flex_col().gap_3().children(below);
                if export_priority {
                    page = page
                        .child(below)
                        .child(self.player_view(Some(video_height), cx))
                        .child(self.timeline_view(cx));
                } else {
                    page = page
                        .child(self.player_view(Some(video_height), cx))
                        .child(self.timeline_view(cx))
                        .child(below);
                }
            }
        }
        page.into_any_element()
    }
}

/// Converts a piece's track edits into preview [`Sound`] entries and optional solo track id.
///
/// `tracks` already have the mixer applied ([`model::mixed_tracks`]).
///
/// - A one-track clip plays track 0 (Master).
/// - Otherwise, with `solo = Some(t)`, only track `t`; with `None`, the individual tracks `1..`
///   mixed (not Master), so every edit to them is heard, as the export rebuilds Master from them.
fn build_piece_sounds(
    tracks: &[TrackEdit],
    from_offset: Hns,
    solo: Option<usize>,
) -> (Vec<Sound>, Option<usize>) {
    if tracks.is_empty() {
        return (Vec::new(), None);
    }
    let to_sound = |track: usize, edit: &TrackEdit| Sound {
        track,
        mute: edit.mute,
        // The level at this point, so a line too short to send still plays at its own level.
        gain_db: edit.db_at(from_offset),
        line: edit.line_from(from_offset),
        silence_ranges: Vec::new(),
    };
    if tracks.len() <= 1 {
        return (vec![to_sound(0, &tracks[0])], None);
    }
    if let Some(solo_idx) = solo.filter(|&i| i < tracks.len()) {
        return (vec![to_sound(solo_idx, &tracks[solo_idx])], Some(solo_idx));
    }
    let mixed = tracks.iter().enumerate().skip(1).map(|(t, e)| to_sound(t, e)).collect();
    (mixed, None)
}

/// Computes `(x, source_timestamp)` for every `THUMB_W` tile slot across a piece `width` px wide.
fn desired_thumb_times(a: Hns, span: Hns, width: f32) -> Vec<(f32, Hns)> {
    if width < 1.0 || span <= Hns::ZERO {
        return Vec::new();
    }
    (0..(width / THUMB_W).ceil() as usize)
        .map(|k| {
            let x = k as f32 * THUMB_W;
            let mid = ((x + THUMB_W / 2.0).min(width) / width).clamp(0.0, 1.0);
            let t = Hns::from_ticks(a.ticks() + (span.ticks() as f64 * f64::from(mid)) as i64);
            (x, t)
        })
        .collect()
}

/// The thumbnails that tile a piece `width` px wide: one `THUMB_W` slot at a time, taking the
/// quantized cached frame or nearest already-cached frame for `path` (never flashing to blank
/// while new thumbnails load). Returns each slot's x within the piece.
fn thumb_tiles(
    cache: &ThumbCache<Arc<RenderImage>>,
    path: &Path,
    a: Hns,
    span: Hns,
    width: f32,
) -> Vec<(f32, Arc<RenderImage>)> {
    desired_thumb_times(a, span, width)
        .into_iter()
        .filter_map(|(x, t)| Some((x, cache.nearest_for_path(path, t)?.clone())))
        .collect()
}

fn track_label(source: &Source, i: usize) -> String {
    match source.info.audio_names.get(i) {
        Some(name) if !name.is_empty() => name.clone(),
        _ => track_name(i),
    }
}

/// The name for track `i` when the file doesn't carry one: Master first, then Game and Mic.
fn track_name(i: usize) -> String {
    match i {
        0 => "Master".to_owned(),
        1 => "Game".to_owned(),
        2 => "Mic".to_owned(),
        n => format!("Track {}", n + 1),
    }
}

/// `m:ss.t`, for the player's clock.
fn clock(t: Hns) -> String {
    model::secs_label(t)
}

fn with_alpha(hex: u32, a: f32) -> gpui::Rgba {
    let mut c = rgb(hex);
    c.a = a;
    c
}

fn button_enabled(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    if enabled {
        button(id, label)
    } else {
        let label = label.into();
        div()
            .id(id)
            .border_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .bg(rgb(theme::MUTED))
            .text_color(rgb(theme::TEXT_DIM))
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
            .cursor_default()
            .child(label)
    }
}

fn muted(text: impl Into<SharedString>) -> gpui::Div {
    theme::caption(text)
}

/// Whether the preview Stop button is active: a timeline is loaded and playback is either running
/// or parked past the start of the timeline.
#[must_use]
fn can_stop(ready: bool, playing: bool, playhead: Hns) -> bool {
    crate::ui::can_stop(ready, playing, playhead <= Hns::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_mixes_individual_tracks_not_master() {
        let mut tracks = vec![TrackEdit::default(); 3];
        tracks[1].gain_db = -3.0;
        tracks[2].mute = true;

        // A one-track clip plays Master (track 0).
        let (simple, solo) = build_piece_sounds(&tracks[..1], Hns::ZERO, None);
        assert_eq!(solo, None);
        assert_eq!(simple.len(), 1);
        assert_eq!(simple[0].track, 0);

        // A multi-track clip mixes tracks 1.., never Master.
        let (mixed, solo) = build_piece_sounds(&tracks, Hns::ZERO, None);
        assert_eq!(solo, None);
        assert_eq!(mixed.len(), 2);
        assert_eq!(mixed[0].track, 1);
        assert_eq!(mixed[0].gain_db, -3.0);
        assert!(!mixed[0].mute);
        assert_eq!(mixed[1].track, 2);
        assert!(mixed[1].mute);

        // Solo plays only the soloed track.
        let (solo_sounds, solo) = build_piece_sounds(&tracks, Hns::ZERO, Some(1));
        assert_eq!(solo, Some(1));
        assert_eq!(solo_sounds.len(), 1);
        assert_eq!(solo_sounds[0].track, 1);
    }

    #[test]
    fn preview_keeps_the_envelope_level_near_a_piece_end() {
        let mut edit = TrackEdit::default();
        edit.add_point(Hns::from_secs(5), -12.0, Hns::from_secs(10));
        // 20 ms before the end the line is too short to send, but the level is still the line's.
        let at = Hns::from_secs(10) - Hns::from_millis(20);
        let (sounds, _) = build_piece_sounds(&[edit.clone()], at, None);
        assert!(sounds[0].line.is_none());
        assert_eq!(sounds[0].gain_db, edit.db_at(at));
    }

    #[test]
    fn stop_button_is_disabled_when_empty_or_stopped_at_zero() {
        assert!(!can_stop(false, false, Hns::ZERO));
        assert!(!can_stop(false, true, Hns::from_secs(3)));
        assert!(!can_stop(true, false, Hns::ZERO));
        assert!(!can_stop(true, false, Hns::from_secs(-1)));
        assert!(can_stop(true, true, Hns::ZERO));
        assert!(can_stop(true, true, Hns::from_secs(3)));
        assert!(can_stop(true, false, Hns::from_millis(1)));
    }
}
