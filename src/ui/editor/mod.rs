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
pub(crate) mod model;
pub mod player;
mod thumb_cache;

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, BorderStyle, Bounds, Context, Corners, Edges, ExternalPaths, FocusHandle,
    FontWeight, ImageSource, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement, PathBuilder, PathPromptOptions,
    Pixels, Render, RenderImage, Role, ScrollDelta, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement as _, Styled, StyledImage as _, WeakEntity, Window, canvas, div,
    fill, img, point, px, quad, relative, rgb, rgba, size, transparent_black,
};
use zc_core::Hns;
use zc_core::display::format_size;
use zc_core::settings::{EditorSettings, FinishChoice, PlayerSettings};
use zc_editor::concat::StreamInfo;
use zc_editor::ffmpeg::{AudioEdit, Ffmpeg, FfmpegError, ProbeInfo};
use zc_editor::waveform::{file_key, rms_peaks};
use zc_store::Store;

use self::export::ExportProgress;
use self::model::{Piece, PiecePlan, Timeline, TrackEdit, TrackMix, mixed_tracks};
use self::player::{
    Item, Player, Sound, clamp_volume, pause_on_focus_loss, step_volume, volume_gain, volume_icon,
};
use self::thumb_cache::{ThumbCache, ThumbKey};
use super::clips::{
    ClipFile, GRID_GAP, Thumbs, age, card_picture, clip_card, display_name, grid_card_width,
};
use super::components::{
    button::{
        button, button_danger, button_ghost, button_ghost_icon, button_icon, button_primary_icon,
        button_primary_if,
    },
    card::kbd,
    labeled_toggle::labeled_toggle,
    number_stepper::{Stepper, number_stepper},
    slider::{SliderState, slider},
    status_dot::status_dot,
};
use super::icons::icon;
use super::theme;
use crate::app::{NoticeLevel, ZeroClipApp};

/// Peaks stored per waveform, and the sample rate they are computed from.
const BUCKETS: usize = 1_000;
const SAMPLE_RATE: u32 = 8_000;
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
    Running { label: String, progress: Arc<ExportProgress> },
    Done { files: Vec<PathBuf>, took: Duration },
    Failed(String),
}

/// An export waiting for the running one. Owns a snapshot of the sources, so timeline edits made
/// after queueing it do not change what it writes.
struct QueuedJob {
    label: String,
    jobs: Vec<(Vec<PiecePlan>, PathBuf)>,
    sources: Vec<PathBuf>,
    infos: Vec<StreamInfo>,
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
    /// Whether the thumbnail worker runs: one ffmpeg at a time, however often the view asks.
    thumb_worker: bool,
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

/// Most clips the empty editor offers.
const PICKER_CLIPS: usize = 24;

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

    /// Shows the picture over the whole window (and the window itself fullscreen) or puts it back.
    fn set_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.fullscreen = on;
        if window.is_fullscreen() != on {
            window.toggle_fullscreen();
        }
        cx.notify();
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
        self.editing = !watch;
        // The app hands its saved choices in: reading it from here would panic when it is the one
        // calling (it is being updated).
        if let Some(finish) = prefs {
            self.finish = finish;
        }
        self.add_clip(path, cx);
    }

    /// Empties the project: no clips, no history, no picture. Keeps the LRU thumbnail cache warm
    /// so reopening a clip reuses previously decoded frames.
    fn reset(&mut self) {
        self.generation += 1;
        PROJECT.store(self.generation, Ordering::Relaxed);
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
        self.sync_live_mix();
        self.finishing = false;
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
        self.thumb_worker = false;
        self.thumb_failed.clear();
        self.last_thumb_scan = None;
        self.last_thumb_layout = (0, 0, 0, 0, 0);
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
                        "The clips' audio tracks don't all match, so the joined video keeps only the                          ones they share ({}) and drops {}.",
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
                self.spawn_thumbs(generation, &ffmpeg, index, cx);
                self.ffmpeg = Some(ffmpeg);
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

    /// Track 0 comes from the store when it is there (the cache holds one waveform per file);
    /// the others are computed each time. The store lock is never held while ffmpeg runs.
    fn spawn_waveform(
        &mut self,
        generation: u64,
        ffmpeg: &Ffmpeg,
        source: usize,
        track: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.sources.get(source).map(|s| s.path.clone()) else { return };
        let (ffmpeg, store) = (ffmpeg.clone(), self.store.clone());
        cx.spawn(async move |this, cx| {
            let peaks = cx
                .background_executor()
                .spawn(async move { waveform(&ffmpeg, store.as_deref(), &path, track, generation) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if generation == this.generation
                    && let Some(slot) =
                        this.sources.get_mut(source).and_then(|s| s.waves.get_mut(track))
                {
                    *slot = peaks;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Seeds the LRU thumbnail cache along a newly added clip, skipping timestamps already cached
    /// or decoding.
    fn spawn_thumbs(
        &mut self,
        generation: u64,
        ffmpeg: &Ffmpeg,
        source: usize,
        cx: &mut Context<Self>,
    ) {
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
        self.queue_thumb_keys(generation, ffmpeg.clone(), keys, cx);
    }

    /// Decodes any uncached `keys` one at a time in the background and inserts them into the
    /// bounded LRU [`Self::thumb_cache`]. Evicted textures are pushed to [`Player::spent`] for GPU
    /// cleanup on the next render.
    fn queue_thumb_keys(
        &mut self,
        generation: u64,
        ffmpeg: Ffmpeg,
        keys: Vec<ThumbKey>,
        cx: &mut Context<Self>,
    ) {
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
        // Zooming or panning rescans every frame; one worker keeps that to one ffmpeg at a time.
        if self.thumb_queue.is_empty() || self.thumb_worker {
            return;
        }
        self.thumb_worker = true;
        cx.spawn(async move |this, cx| {
            loop {
                let job = this.update(cx, |this, _| {
                    // A new project reset the queue and the flag; this worker is done.
                    if generation != this.generation {
                        return None;
                    }
                    let job = this.thumb_queue.pop_front();
                    if job.is_none() {
                        this.thumb_worker = false;
                    }
                    job
                });
                let Some((at, key)) = job.ok().flatten() else { break };
                let (ffmpeg_c, path) = (ffmpeg.clone(), key.path.clone());
                let image = cx
                    .background_executor()
                    .spawn(async move {
                        player::still(&ffmpeg_c, &path, at, THUMB_W as u32, THUMB_H as u32)
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    // A new project cleared the bookkeeping; this answer is for the old one.
                    if generation != this.generation {
                        return false;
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
        {
            return;
        }
        let Some(ffmpeg) = self.ffmpeg.clone() else { return };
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
            self.queue_thumb_keys(self.generation, ffmpeg, missing, cx);
        }
    }

    /// Forgets queued (not yet decoding) thumbnails; the worker stops when the queue is empty.
    fn drop_thumb_queue(&mut self) {
        for (_, key) in self.thumb_queue.drain(..) {
            self.thumb_in_flight.remove(&key);
        }
    }

    /// Empties the project when it holds `path`, a file that was just deleted.
    pub fn forget(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.sources.iter().any(|s| s.path == path) {
            self.reset();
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
    fn paste(&mut self, cx: &mut Context<Self>) {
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

    fn viewport_width(&self) -> f32 {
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
    fn set_zoom_at(&mut self, new_zoom: f32, anchor_x: f32, cx: &mut Context<Self>) {
        let vw = self.viewport_width();
        let next = new_zoom.clamp(model::MIN_ZOOM, model::MAX_ZOOM);
        self.pan_x = model::pan_for_anchored_zoom(self.zoom, next, self.pan_x, anchor_x, vw);
        self.zoom = next;
        cx.notify();
    }

    /// Zooms around the playhead (if visible) or center of the viewport.
    fn zoom_around_playhead(&mut self, factor: f32, cx: &mut Context<Self>) {
        let vw = self.viewport_width();
        let ph_disp = self.to_disp(self.player.playhead);
        let ph_x = model::disp_to_viewport_x(ph_disp, self.disp_total(), vw, self.zoom, self.pan_x);
        let anchor = if ph_x >= 0.0 && ph_x <= vw { ph_x } else { vw * 0.5 };
        self.set_zoom_at(model::zoom_step(self.zoom, factor), anchor, cx);
    }

    /// Fits the entire timeline in the viewport (`zoom = 1.0`).
    fn zoom_fit(&mut self, cx: &mut Context<Self>) {
        self.zoom = model::MIN_ZOOM;
        self.pan_x = 0.0;
        cx.notify();
    }

    /// Pans the zoomed timeline horizontally by `delta_px`.
    fn pan_by(&mut self, delta_px: f32, cx: &mut Context<Self>) {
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
    fn to_disp(&self, t: Hns) -> Hns {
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
    fn disp_total(&self) -> Hns {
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

    fn time_at(&self, x: Pixels) -> Hns {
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

    /// Pauses and shows the frame at timeline time `t`.
    fn seek(&mut self, t: Hns, cx: &mut Context<Self>) {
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
    fn begin_scrub(&mut self) {
        self.scrubbing = true;
        self.scrub_resume = self.player.playing;
        if self.scrub_resume {
            self.player.pause();
        }
    }

    /// Ends a scrub: shows the last still, or resumes playing from it.
    fn end_scrub(&mut self, cx: &mut Context<Self>) {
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

    /// Stops playback, picture and sound. Called when the user leaves the Editor tab.
    pub fn pause(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        // Leaving the editor: no thumbnails for a timeline nobody sees.
        self.drop_thumb_queue();
        if self.player.playing {
            self.player.pause();
            cx.notify();
        }
    }

    /// Pauses when the OS window loses focus or is minimised, remembering that playback was
    /// running; never auto-resumes when focus returns.
    fn handle_window_activation(&mut self, active: bool, cx: &mut Context<Self>) {
        self.window_active = active;
        if pause_on_focus_loss(self.player.playing, active, &mut self.paused_on_blur) {
            self.player.pause();
            cx.notify();
        }
    }

    /// Starts playback from timeline position `at`.
    fn play_from(&mut self, at: Hns, cx: &mut Context<Self>) {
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
    fn restart_if_playing(&mut self, cx: &mut Context<Self>) {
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

    /// Returns whether any interactive drag/scrub was active on entry.
    fn release(&mut self, cx: &mut Context<Self>) {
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
    fn silence_range(&mut self, cx: &mut Context<Self>) {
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
    fn piece_time(&self, i: usize, x: Pixels) -> Hns {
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
    fn drag_move(&mut self, ev: &MouseMoveEvent) {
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
    fn drag_range(&mut self, x: Pixels) {
        if let Some(anchor) = self.sel_anchor {
            self.sel = Some((anchor, self.snapped_time_at(x)));
        }
    }

    /// Cuts the picked range out and closes the timeline up. One undo step.
    fn cut_selection(&mut self, cx: &mut Context<Self>) {
        self.edit_selection(cx, false);
    }

    /// Replaces the picked range with a black gap of the same length. One undo step.
    fn gap_selection(&mut self, cx: &mut Context<Self>) {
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

    /// Hydrates the saved preview volume once. Not from `open`, which runs while the app is
    /// borrowed; the first render is safe.
    fn load_volume_prefs(&mut self, cx: &mut Context<Self>) {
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
    fn sync_live_mix(&self) {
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

    /// Drags the grabbed piece edge to the mouse, from the piece as it was when grabbed.
    /// Defers pushing the undo snapshot until the piece actually changes.
    fn drag_edge(&mut self, ev: &MouseMoveEvent) {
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
    fn drag_point(&mut self, ev: &MouseMoveEvent) {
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
    fn checkpoint(&mut self) {
        let snap = self.snapshot();
        self.push_snapshot(snap);
    }

    /// Steps back (`forward` false) or forward through the history.
    fn step_history(&mut self, forward: bool, cx: &mut Context<Self>) {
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
    fn join_selected(&mut self, cx: &mut Context<Self>) {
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
    fn split(&mut self, cx: &mut Context<Self>) {
        self.split_at(self.player.playhead, cx);
    }

    /// Trims the selected piece's In (`trim_in = true`) or Out (`trim_in = false`) edge to the
    /// playhead (`I` / `O`).
    fn trim_selected_to_playhead(&mut self, trim_in: bool, cx: &mut Context<Self>) {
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
    fn delete_selected(&mut self, cx: &mut Context<Self>) {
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

    fn shift_selected(&mut self, by: isize, cx: &mut Context<Self>) {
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

    fn edit_track(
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

    /// Changes track `t`'s mixer settings immediately via lock-free [`LiveMixState`](player::LiveMixState).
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

    /// Saves an editor preference now, without touching the Settings screen's unsaved edits.
    fn remember_prefs(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut EditorSettings) + 'static,
    ) {
        let _ = self.app.update(cx, |app, _| app.remember_editor(f));
    }

    /// Whether export should rebuild track 0 (Master) from the individually edited tracks `1..`.
    fn should_rebuild_master(&self) -> bool {
        self.timeline.pieces.first().is_some_and(|p| p.tracks.len() > 1)
            && self.timeline.pieces.iter().any(|p| {
                mixed_tracks(&p.tracks, &self.mix)
                    .iter()
                    .skip(1)
                    .any(|t| t.audio_edit() != AudioEdit::Keep)
            })
    }

    /// The plans for pieces `which`, or a message for the first that can't be made.
    fn plans(&self, which: &[usize]) -> Result<Vec<PiecePlan>, String> {
        let rebuild_master = self.should_rebuild_master();
        which
            .iter()
            .map(|&i| {
                let piece = self.timeline.pieces.get(i).ok_or("That piece is gone.")?;
                let info = &self.sources[piece.source].info;
                let mixed =
                    Piece { tracks: mixed_tracks(&piece.tracks, &self.mix), ..piece.clone() };
                model::plan_piece(
                    &mixed,
                    info.duration,
                    &info.keyframes,
                    self.bitrate_bps,
                    rebuild_master,
                )
            })
            .collect()
    }

    /// Done: asks what to do unless a choice was remembered.
    fn done(&mut self, cx: &mut Context<Self>) {
        if self.timeline.pieces.is_empty() {
            return;
        }
        match self.finish {
            FinishChoice::Ask => self.finishing = true,
            choice => self.run_choice(choice, cx),
        }
        cx.notify();
    }

    fn choose(&mut self, choice: FinishChoice, cx: &mut Context<Self>) {
        self.finishing = false;
        if self.remember {
            self.finish = choice;
            self.remember_prefs(cx, move |e| e.finish = choice);
        }
        self.run_choice(choice, cx);
    }

    fn run_choice(&mut self, choice: FinishChoice, cx: &mut Context<Self>) {
        match choice {
            FinishChoice::SaveAs => self.save_all(cx),
            FinishChoice::Extract => {
                let all: Vec<usize> = (0..self.timeline.pieces.len()).collect();
                self.extract(&all, cx);
            }
            FinishChoice::Ask => {}
        }
    }

    /// Joins every piece into one new file next to the first clip.
    fn save_all(&mut self, cx: &mut Context<Self>) {
        let all: Vec<usize> = (0..self.timeline.pieces.len()).collect();
        let Some(first) = self.timeline.pieces.first().map(|p| &self.sources[p.source].path) else {
            return;
        };
        let output = model::numbered_name(
            first.parent().unwrap_or_else(|| Path::new("")),
            &model::stem_of(first),
            "edited",
            |p| p.exists() || self.is_claimed(p),
        );
        match self.plans(&all) {
            Ok(plans) => self.run_jobs("Saving.", vec![(plans, output)], cx),
            Err(message) => self.fail(message, cx),
        }
    }

    /// Saves each non-gap piece in `which` as its own file next to its clip. The timeline is
    /// untouched, so editing carries on.
    fn extract(&mut self, which: &[usize], cx: &mut Context<Self>) {
        let non_gap: Vec<usize> = which
            .iter()
            .copied()
            .filter(|&i| self.timeline.pieces.get(i).is_some_and(|p| !p.gap))
            .collect();
        if non_gap.is_empty() {
            return self.fail(
                "Only black gaps are on the timeline \u{2014} nothing to extract.".into(),
                cx,
            );
        }
        let plans = match self.plans(&non_gap) {
            Ok(plans) => plans,
            Err(message) => return self.fail(message, cx),
        };
        let mut taken: Vec<PathBuf> = Vec::new();
        let mut jobs = Vec::new();
        for (&i, plan) in non_gap.iter().zip(plans) {
            let source = &self.sources[self.timeline.pieces[i].source].path;
            let tag = format!("clip {}", self.timeline.label(i));
            let output = model::numbered_name(
                source.parent().unwrap_or_else(|| Path::new("")),
                &model::stem_of(source),
                &tag,
                |p| p.exists() || self.is_claimed(p) || taken.iter().any(|t| t == p),
            );
            taken.push(output.clone());
            jobs.push((vec![plan], output));
        }
        self.run_jobs("Extracting", jobs, cx);
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.export = Export::Failed(message);
        cx.notify();
    }

    /// Cancels the active export, killing its ffmpeg child process and deleting partial outputs.
    /// Exports still waiting in the queue are dropped too.
    fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Export::Running { progress, .. } = &self.export {
            progress.cancel();
            let dropped = std::mem::take(&mut self.queued).len();
            if dropped > 0 {
                let _ = self.app.update(cx, |app, cx| {
                    app.notify(NoticeLevel::Info, format!("Cancelled {dropped} queued export(s)."));
                    cx.notify();
                });
            }
            cx.notify();
        }
    }

    /// Whether `path` is an output of the running or a queued export that may not exist yet.
    fn is_claimed(&self, path: &Path) -> bool {
        self.running_outputs.iter().any(|p| p == path)
            || self.queued.iter().flat_map(|q| &q.jobs).any(|(_, out)| out == path)
    }

    /// Snapshots the sources, then starts the jobs now or queues them behind a running export.
    fn run_jobs(
        &mut self,
        label: &str,
        jobs: Vec<(Vec<PiecePlan>, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        let sources: Vec<PathBuf> = self.sources.iter().map(|s| s.path.clone()).collect();
        let infos: Vec<StreamInfo> = self.sources.iter().map(|s| s.info.stream).collect();
        if matches!(self.export, Export::Running { .. }) {
            let _ = self.app.update(cx, |app, cx| {
                app.notify(NoticeLevel::Info, format!("Queued: {}", label.trim_end_matches('.')));
                cx.notify();
            });
            self.queued.push(QueuedJob { label: label.to_owned(), jobs, sources, infos });
            cx.notify();
        } else {
            self.start_job(label.to_owned(), jobs, sources, infos, cx);
        }
    }

    /// Runs each job (its plans joined into its output file) one after another in the background,
    /// streaming live progress and supporting cancellation. When it ends, the next queued export
    /// (if any) starts.
    fn start_job(
        &mut self,
        label: String,
        jobs: Vec<(Vec<PiecePlan>, PathBuf)>,
        sources: Vec<PathBuf>,
        infos: Vec<StreamInfo>,
        cx: &mut Context<Self>,
    ) {
        let Some(ffmpeg) = self.ffmpeg.clone() else { return };
        let progress = Arc::new(ExportProgress::new());
        self.export = Export::Running { label, progress: Arc::clone(&progress) };
        self.running_outputs = jobs.iter().map(|(_, out)| out.clone()).collect();
        let generation = self.generation;
        cx.notify();

        // Refresh UI progress smoothly at ~10 Hz while the background export runs.
        let poll_progress = Arc::clone(&progress);
        cx.spawn(async move |this, cx| {
            let mut last_pct = -1i32;
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let pct = (poll_progress.fraction() * 100.0).round() as i32;
                let keep = this
                    .update(cx, |this, cx| {
                        // Stops once this job is over, even if a queued one took its place.
                        if this.generation != generation
                            || !matches!(&this.export, Export::Running { progress, .. }
                                if Arc::ptr_eq(progress, &poll_progress))
                        {
                            return false;
                        }
                        if pct != last_pct || poll_progress.is_cancelled() {
                            last_pct = pct;
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();

        let job_progress = Arc::clone(&progress);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let count = jobs.len().max(1) as f32;
                    let mut files = Vec::new();
                    let mut took = Duration::ZERO;
                    for (idx, (plans, output)) in jobs.into_iter().enumerate() {
                        let base = idx as f32 / count;
                        let span = 1.0 / count;
                        took += export::run(
                            &ffmpeg,
                            &plans,
                            &sources,
                            &infos,
                            &output,
                            base,
                            span,
                            &job_progress,
                        )?;
                        files.push(output);
                    }
                    Ok::<_, anyhow::Error>((files, took))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if progress.is_cancelled()
                    || matches!(
                        result.as_ref().err().and_then(|e| e.downcast_ref::<FfmpegError>()),
                        Some(FfmpegError::Cancelled)
                    )
                {
                    if generation == this.generation {
                        this.export = Export::Idle;
                        this.running_outputs.clear();
                    }
                    let _ = this.app.update(cx, |app, cx| {
                        app.notify(NoticeLevel::Info, "Export cancelled.");
                        cx.notify();
                    });
                    cx.notify();
                    return;
                }
                let export = match result {
                    Ok((files, took)) => Export::Done { files, took },
                    Err(error) => Export::Failed(format!("{error:#}")),
                };
                // The result of a project that was closed since: still announced and the Clips
                // list refreshed, but the new project's export state is not its to set.
                this.report_export(&export, cx);
                if generation == this.generation {
                    this.export = export;
                    this.running_outputs.clear();
                    if !this.queued.is_empty() {
                        let next = this.queued.remove(0);
                        this.start_job(next.label, next.jobs, next.sources, next.infos, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Mirrors the export result into the activity feed and refreshes the Clips list.
    fn report_export(&self, export: &Export, cx: &mut Context<Self>) {
        let (level, text) = match export {
            Export::Done { files, took } => (
                NoticeLevel::Info,
                format!(
                    "Saved {} in {:.1} s.",
                    if files.len() == 1 {
                        files[0]
                            .file_name()
                            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                    } else {
                        format!("{} clips", files.len())
                    },
                    took.as_secs_f64()
                ),
            ),
            Export::Failed(error) => (NoticeLevel::Error, format!("Export failed: {error}")),
            _ => return,
        };
        let _ = self.app.update(cx, |app, cx| {
            app.clips.invalidate();
            app.notify(level, text);
            cx.notify();
        });
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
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
}

/// Converts a piece's track edits into preview [`Sound`] entries and optional solo track id.
///
/// `tracks` already have the mixer applied ([`mixed_tracks`]).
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

/// Track `track`'s waveform: from the store (track 0 only), else decoded and, for track 0, stored.
/// [`EditorView::generation`], readable off the UI thread: queued waveform jobs of a project
/// that was since emptied skip their ffmpeg instead of running it for nothing.
/// ponytail: one global, fine while there is one editor.
static PROJECT: AtomicU64 = AtomicU64::new(0);

fn waveform(
    ffmpeg: &Ffmpeg,
    store: Option<&Mutex<Store>>,
    path: &Path,
    track: usize,
    generation: u64,
) -> Option<Vec<f32>> {
    let key = match file_key(path) {
        Ok(key) => key,
        Err(error) => {
            tracing::debug!(%error, "waveform: couldn't key the file");
            return None;
        }
    };
    if track == 0
        && let Some(peaks) =
            store.and_then(|s| s.lock().ok()?.waveform(&key, BUCKETS).ok().flatten())
    {
        tracing::debug!("waveform cache hit");
        return Some(peaks);
    }
    // One waveform decode at a time: adding several multi-track clips would otherwise start an
    // ffmpeg (and a whole track of samples in memory) per track at once.
    // ponytail: blocks a background thread while waiting; a task queue if that ever matters.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if PROJECT.load(Ordering::Relaxed) != generation {
        return None;
    }
    // Killed mid-decode once the project is emptied, so the next clip's waveforms don't wait.
    let stale = || PROJECT.load(Ordering::Relaxed) != generation;
    let samples = match ffmpeg.track_samples(path, track, SAMPLE_RATE, &stale) {
        Ok(samples) => samples,
        Err(error) => {
            tracing::debug!(%error, track, "waveform: no usable audio");
            return None;
        }
    };
    let peaks = rms_peaks(&samples, BUCKETS);
    if track == 0
        && let Some(store) = store
        && let Ok(store) = store.lock()
        && let Err(error) = store.put_waveform(&key, &peaks)
    {
        tracing::debug!(%error, "waveform: couldn't cache");
    }
    Some(peaks)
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

fn tabular_features() -> gpui::FontFeatures {
    gpui::FontFeatures(std::sync::Arc::new(vec![("tnum".to_owned(), 1)]))
}

fn muted(text: impl Into<SharedString>) -> gpui::Div {
    theme::caption(text)
}

/// Whether the preview Stop button is active: a timeline is loaded and playback is either running
/// or parked past the start of the timeline.
#[must_use]
fn can_stop(ready: bool, playing: bool, playhead: Hns) -> bool {
    ready && (playing || playhead > Hns::ZERO)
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

impl EditorView {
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
        let (clips, thumb_dir, ffmpeg_path) = app.update(cx, |app, _| {
            app.clips.ensure_scanned(&dir);
            (
                app.clips.recent_videos(PICKER_CLIPS).cloned().collect::<Vec<ClipFile>>(),
                app.paths.db_file.parent().map(|data| data.join("thumbs")),
                app.settings.editor.ffmpeg_path.clone(),
            )
        });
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
                            this.reset();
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
    fn player_view(&self, height: Option<f32>, cx: &mut Context<Self>) -> gpui::Div {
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

    /// Leaves the plain player for the full editor, on the same clip and place.
    fn start_editing(&mut self, cx: &mut Context<Self>) {
        self.editing = true;
        cx.notify();
    }

    /// The picture over the whole editor: play, the time, and a bar of the pieces to seek by, so
    /// an edit can be watched at full size. Esc or F goes back.
    fn full_view(&self, cx: &mut Context<Self>) -> gpui::Div {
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

    /// Single-row timeline toolbar, piece ruler & time ruler, video track, canvas audio lanes,
    /// and horizontal zoom scrollbar.
    fn timeline_view(&self, cx: &mut Context<Self>) -> gpui::Div {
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
                for (idx, pt) in line.iter().enumerate() {
                    let lx = model::time_to_x(pt.at, piece.span(), w);
                    let ly = model::db_to_frac(pt.db) * LANE_HEIGHT;
                    let is_sel_pt = has_dots
                        && self
                            .selected_point
                            .is_some_and(|(sp, st, sk)| sp == i && st == t && sk + 1 == idx);
                    //Note: edit.line() prepends/appends edge anchors; map selected index consistently:
                    let _ = is_sel_pt;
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

    /// The selected piece: where it comes from, order, and each audio track's volume and mute.
    fn inspector(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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

    /// Output choice, live progress bar with cancel, and success/failure states. The Export button
    /// itself lives in the header; the card only appears when it has something to say.
    fn finish_card(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.finish == FinishChoice::Ask
            && !self.finishing
            && matches!(self.export, Export::Idle)
        {
            return None;
        }
        let mut out = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::CARD))
            .border_1()
            .border_color(rgb(theme::BORDER));
        if self.finish != FinishChoice::Ask {
            out = out.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(muted(if self.finish == FinishChoice::SaveAs {
                        "Saves one new file."
                    } else {
                        "Saves each piece separately."
                    }))
                    .child(
                        button_ghost("editor-ask", "Ask each time")
                            .px_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.finish = FinishChoice::Ask;
                                this.remember_prefs(cx, |e| e.finish = FinishChoice::Ask);
                                cx.notify();
                            })),
                    ),
            );
        }
        if self.finishing {
            out = out.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::SURFACE_INSET))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::FG_SOFT))
                            .child("How should this export?"),
                    )
                    .child(
                        button_primary_icon("choose-save", "save", "Save as a new file").w_full().on_click(
                            cx.listener(|this, _, _, cx| this.choose(FinishChoice::SaveAs, cx)),
                        ),
                    )
                    .child(
                        button_icon("choose-extract", "scissors", "Extract pieces, keep editing")
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choose(FinishChoice::Extract, cx)
                            })),
                    )
                    .child(
                        button_ghost("choose-cancel", "Cancel")
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.finishing = false;
                                cx.notify();
                            })),
                    )
                    .child(muted(
                        "Save joins pieces in order. Extract writes one file per piece and keeps your timeline.",
                    ))
                    .child(labeled_toggle(
                        "remember-choice",
                        "Remember my choice",
                        self.remember,
                        true,
                        cx.listener(|this, on: &bool, _, cx| {
                            this.remember = *on;
                            cx.notify();
                        }),
                    )),
            );
        }
        let status: Option<AnyElement> = match &self.export {
            Export::Idle => None,
            Export::Running { label, progress } => {
                let frac = progress.fraction().clamp(0.0, 1.0);
                let pct = (frac * 100.0).round() as u32;
                Some(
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
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .text_size(px(theme::TEXT_CAPTION))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::FG))
                                        .child(status_dot(rgb(theme::BRAND)))
                                        .child(div().min_w_0().truncate().child(label.clone())),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(theme::TEXT_CAPTION))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .font_features(tabular_features())
                                        .text_color(rgb(theme::FG_SOFT))
                                        .child(format!("{pct}%")),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded_full()
                                .bg(rgb(theme::MUTED))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(frac.max(0.02)))
                                        .rounded_full()
                                        .bg(rgb(theme::BRAND)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(muted("Working via ffmpeg\u{2026}"))
                                .child(
                                    button_danger("export-cancel", "Cancel")
                                        .h(px(24.))
                                        .px_2()
                                        .text_size(px(theme::TEXT_CAPTION))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_export(cx);
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            }
            Export::Done { files, took } => Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::BRAND_SOFT))
                    .border_1()
                    .border_color(rgb(theme::BRAND_BORDER))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::FG))
                            .child(icon("check", theme::BRAND).size(px(14.)))
                            .child(div().flex_1().min_w_0().child(format!(
                                "Saved {} in {:.1} s.",
                                if files.len() == 1 {
                                    files[0].file_name().map_or_else(String::new, |n| {
                                        n.to_string_lossy().into_owned()
                                    })
                                } else {
                                    format!("{} clips", files.len())
                                },
                                took.as_secs_f64()
                            ))),
                    )
                    .child(
                        button_icon("editor-show", "folder-open", "Show in folder")
                            .w_full()
                            .text_size(px(theme::TEXT_CAPTION))
                            .on_click({
                                let file = files.first().cloned();
                                cx.listener(move |_, _, _, _| {
                                    if let Some(file) = &file
                                        && let Err(error) = zc_win::shell::reveal(file)
                                    {
                                        tracing::warn!(%error, "could not show the file");
                                    }
                                })
                            }),
                    )
                    .into_any_element(),
            ),
            Export::Failed(error) => Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::DANGER_SOFT))
                    .border_1()
                    .border_color(rgb(theme::DANGER_BORDER))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::DANGER))
                            .child(icon("x", theme::DANGER).size(px(14.)))
                            .child("Export failed"),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(theme::FG_SOFT))
                            .child(error.clone()),
                    )
                    .into_any_element(),
            ),
        };
        Some(out.children(status))
    }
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
