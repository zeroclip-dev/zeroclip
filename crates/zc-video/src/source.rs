//! [`GpuVideoSource`]: the pipeline behind the engine's `VideoSource` port.
//!
//! Threads:
//! - **WGC frame pool** ([`FrameHandler::on_frame`]): pace to the target fps, convert
//!   BGRA → NV12 on the GPU, hand the ring slot to the encoder thread. Never blocks.
//! - **`zc-video` encoder thread** ([`run`]): owns everything that isn't `Send` (the
//!   COM apartment, Media Foundation, the encoder) plus the capture session. It
//!   feeds the encoder when it asks for input, pushes its output into the sink, and
//!   repeats the last frame when the screen is static.
//! - **Engine thread**: only calls `start`, `stop`, `request_keyframe`, `screenshot`.
//!
//! Windows choices: frames come from [Windows.Graphics.Capture](https://learn.microsoft.com/en-us/windows/uwp/audio-video-camera/screen-capture),
//! which hands out GPU textures for a [`GraphicsCaptureItem`](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscaptureitem),
//! so frames never pass through system memory. They live on one Direct3D 11 device with
//! [multithread protection](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nn-d3d11-id3d11multithread),
//! because the capture callback and the encoder thread both use it. The encoder thread
//! joins the multithreaded apartment ([`Apartment`]) and starts Media Foundation
//! ([`MediaFoundation`]) for the hardware encoder.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use zc_core::Hns;
use zc_core::backoff::Backoff;
use zc_core::media::{Codec, TrackId, TrackInfo, TrackKind};
use zc_core::ports::{Emit, RegionReader, SourceError, VideoSource, VideoStart};
use zc_core::sink::SharedSink;
use zc_core::time::FramePacer;
use zc_core::watchdog::HealthEvent;
use zc_win::clock;
use zc_win::com::Apartment;
use zc_win::error::WinResultExt;
use zc_win::mf::MediaFoundation;

use crate::capture::{CapturedFrame, WgcCapture, capture_item, hdr_sdr_white};
use crate::convert::NvConverter;
use crate::device::create_device;
use crate::encoder::{EncoderEvent, HwEncoder, probe};
use crate::screenshot::{
    ReusableCropStaging, crop_to_staging, read_staging_bgra, save_png, staging_copy,
};
use crate::tonemap::ToneMapper;

type CropJob = (ID3D11Texture2D, (u32, u32), [f32; 4], SyncSender<Crop>);
/// A staging copy of one frame, and its size.
type Shot = Result<(ID3D11Texture2D, (u32, u32)), SourceError>;

/// A GPU-staged crop handed off to the OCR caller thread for `Map` + CPU readback: staging
/// texture + dims/format, the device context to map it on, and the pipeline device generation.
type Crop = Result<(ReusableCropStaging, ID3D11DeviceContext, u64), SourceError>;

/// How long after an OCR crop request `keep_latest` stays warm so polling OCR sees frames even on
/// a static screen without paying a per-frame VRAM copy when OCR is idle.
const OCR_ACTIVE_WINDOW: Hns = Hns::from_secs(5);

/// A wait for a crop of the newest frame (for OCR): the region, where to send the staged texture,
/// and a single-slot staging texture cache returned after readback. Lives across restarts of the
/// pipeline, so a reader handed out once keeps working.
#[derive(Debug)]
struct CropSlot {
    wanted: AtomicBool,
    /// QPC ticks of the last OCR crop request (`i64::MIN` before any request).
    last_active_ticks: AtomicI64,
    /// Incremented whenever the pipeline creates a new D3D11 device so old staging textures are
    /// never reused across devices.
    device_gen: AtomicU64,
    reuse_staging: Mutex<Option<(u64, ReusableCropStaging)>>,
    request: Mutex<Option<([f32; 4], SyncSender<Crop>)>>,
}

impl Default for CropSlot {
    fn default() -> Self {
        Self {
            wanted: AtomicBool::new(false),
            last_active_ticks: AtomicI64::new(i64::MIN),
            device_gen: AtomicU64::new(0),
            reuse_staging: Mutex::new(None),
            request: Mutex::new(None),
        }
    }
}

impl CropSlot {
    fn is_active(&self, now: Hns) -> bool {
        if self.wanted.load(Ordering::Acquire) {
            return true;
        }
        let last = self.last_active_ticks.load(Ordering::Acquire);
        last != i64::MIN && now.ticks().saturating_sub(last) <= OCR_ACTIVE_WINDOW.ticks()
    }

    fn reset_device(&self) -> u64 {
        let generation = self.device_gen.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut reuse) = self.reuse_staging.lock() {
            *reuse = None;
        }
        generation
    }
}

/// A GPU copy of the newest accepted frame: the texture, its buffer size, and the
/// content size within it.
type Latest = (ID3D11Texture2D, (u32, u32), (u32, u32));

/// Flags the engine thread sets and the pipeline threads read.
#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    keyframe: AtomicBool,
    screenshot_wanted: AtomicBool,
    screenshot: Mutex<Option<SyncSender<Shot>>>,
    /// Waits for a crop of the newest frame, served by the encoder thread.
    crop: Arc<CropSlot>,
    /// Frames WGC delivered, before pacing. For the periodic health log.
    arrived: AtomicU64,
    /// Same, but never reset: the encoder thread watches it for stalls.
    seen: AtomicU64,
    /// Converted frames sitting in the hand-off channel, not yet submitted. The converter only
    /// reuses an NV12 slot after its frame left the channel, so a stalled encoder can't have
    /// queued slots overwritten under it.
    queued: AtomicUsize,
    /// Frames lost because the channel queue was full, per 5 s health log.
    dropped_queue: AtomicU64,
    /// Frames lost because all converter NV12 ring slots were held by the encoder, per 5 s log.
    dropped_slots: AtomicU64,
}

/// How many converted frames may wait for the encoder. Half the converter's 12-slot ring, the
/// other half covers the frames the encoder itself holds; the headroom rides out GPU contention
/// from a game without dropping.
const QUEUE_DEPTH: usize = 6;

/// Initial duration WGC may send nothing before capture is restarted (see `run`).
const STALL: Duration = Duration::from_secs(3);

/// Cap for exponential backoff on repeated static-screen WGC stall restarts.
const MAX_STALL: Duration = Duration::from_secs(60);

/// Exponential backoff for static-screen WGC stall restarts (`3s -> 6s -> 12s -> 24s -> 48s -> 60s`),
/// resetting immediately once any real frame arrives.
#[derive(Debug)]
struct StallBackoff {
    current: Duration,
}

impl StallBackoff {
    fn new() -> Self {
        Self { current: STALL }
    }

    fn delay(&self) -> Duration {
        self.current
    }

    fn on_stall(&mut self) {
        self.current = self.current.saturating_mul(2).min(MAX_STALL);
    }

    fn reset(&mut self) {
        self.current = STALL;
    }
}

/// Minimum gap between "dropping frames" warnings.
const DROP_WARN_EVERY: Duration = Duration::from_secs(5);

/// What the encoder thread reports once it's running.
struct Started {
    codec: Codec,
    /// Encoded size, pixels (even, as the encoder was opened).
    size: (u32, u32),
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

/// Capture → convert → encode, on the GPU.
///
/// `start` wires [`device`](crate::device), [`capture`](crate::capture),
/// [`convert`](crate::convert) and [`encoder`](crate::encoder) together; `stop`
/// tears them down (and is what the watchdog's re-init calls before starting again).
#[derive(Debug, Default)]
pub struct GpuVideoSource {
    shared: Arc<Shared>,
    /// Outlives `shared`, which is replaced on every start.
    crop: Arc<CropSlot>,
    thread: Option<JoinHandle<()>>,
    gpu: Option<(ID3D11Device, ID3D11DeviceContext)>,
    /// Set by `start` once the encoder exists, cleared by `stop`.
    format: Option<TrackInfo>,
}

impl GpuVideoSource {
    /// A stopped pipeline.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Drop for GpuVideoSource {
    fn drop(&mut self) {
        self.stop();
    }
}

impl VideoSource for GpuVideoSource {
    fn start(
        &mut self,
        config: &VideoStart,
        sink: SharedSink,
        health: Emit<HealthEvent>,
    ) -> Result<Codec, SourceError> {
        self.stop();
        self.shared = Arc::new(Shared { crop: Arc::clone(&self.crop), ..Shared::default() });
        let (report, started) = mpsc::sync_channel(1);
        let (config, shared) = (*config, Arc::clone(&self.shared));
        let thread = thread::Builder::new()
            .name("zc-video".into())
            .spawn(move || run(&config, &sink, &health, &shared, &report))
            .map_err(|e| SourceError::Other(format!("couldn't start the video thread: {e}")))?;
        self.thread = Some(thread);
        match started.recv() {
            Ok(Ok(Started { codec, size, device, context })) => {
                self.gpu = Some((device, context));
                self.format = Some(TrackInfo {
                    track: TrackId::Video,
                    label: "Video".into(),
                    kind: TrackKind::Video {
                        codec,
                        width: size.0,
                        height: size.1,
                        fps: config.fps,
                    },
                    // Empty: the muxer takes the parameter sets from the first IDR.
                    codec_private: Vec::new(),
                });
                Ok(codec)
            }
            Ok(Err(e)) => {
                self.stop();
                Err(e)
            }
            Err(_) => {
                self.stop();
                Err(SourceError::Other("the video thread exited during start-up".into()))
            }
        }
    }

    fn format(&self) -> Option<TrackInfo> {
        self.format.clone()
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.shared.stop.store(true, Ordering::Release);
            if thread.join().is_err() {
                tracing::error!("the video thread panicked");
            }
        }
        self.gpu = None;
        self.format = None;
    }

    fn request_keyframe(&mut self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }

    fn screenshot(&mut self, path: &Path) -> Result<(), SourceError> {
        let Some((_, context)) = &self.gpu else {
            return Err(SourceError::Other("capture isn't running".into()));
        };
        let (tx, rx) = mpsc::sync_channel(1);
        *self.shared.screenshot.lock().map_err(|_| SourceError::Other("poisoned lock".into()))? =
            Some(tx);
        self.shared.screenshot_wanted.store(true, Ordering::Release);
        let Ok(shot) = rx.recv_timeout(Duration::from_secs(2)) else {
            // Withdraw the request, or a late frame would take a screenshot nobody waits for.
            self.shared.screenshot_wanted.store(false, Ordering::Release);
            if let Ok(mut slot) = self.shared.screenshot.lock() {
                *slot = None;
            }
            return Err(SourceError::Other("no frame captured yet".into()));
        };
        let (staging, size) = shot?;
        save_png(context, &staging, size, path)
    }

    fn region_reader(&self) -> Option<RegionReader> {
        let slot = Arc::clone(&self.crop);
        Some(Arc::new(move |region: [f32; 4]| -> Option<String> {
            let (tx, rx) = mpsc::sync_channel(1);
            slot.last_active_ticks.store(clock::now().ticks(), Ordering::Release);
            *slot.request.lock().ok()? = Some((region, tx));
            slot.wanted.store(true, Ordering::Release);
            let Ok(crop) = rx.recv_timeout(Duration::from_millis(500)) else {
                // Withdraw the request, or a late frame would serve one nobody waits for.
                slot.wanted.store(false, Ordering::Release);
                if let Ok(mut request) = slot.request.lock() {
                    *request = None;
                }
                return None;
            };
            let (staged, context, generation) = crop.ok()?;
            let (width, height) = staged.size;
            let bgra = read_staging_bgra(&context, &staged.texture, width, height).ok();
            // Return the staging texture to the cache after `Unmap` if the D3D11 device is still
            // the same generation.
            if slot.device_gen.load(Ordering::Acquire) == generation
                && let Ok(mut reuse) = slot.reuse_staging.lock()
            {
                *reuse = Some((generation, staged));
            }
            crate::ocr::read_text(bgra?, width, height)
        }))
    }
}

/// Runs on the WGC frame pool's thread for every captured frame (up to the display
/// refresh rate), and on the encoder thread for repeats.
struct FrameHandler {
    pacer: FramePacer,
    converter: NvConverter,
    frames: SyncSender<(usize, Hns)>,
    health: Emit<HealthEvent>,
    shared: Arc<Shared>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    last: Option<Hns>,
    dropping: bool,
    /// When the last drop was counted; at most one per frame interval, so a 200 Hz
    /// refresh doesn't flood the health channel.
    last_drop: Option<Hns>,
    /// When the last drop warning was logged; one per [`DROP_WARN_EVERY`].
    warned: Option<Instant>,
    /// Kept so a screenshot never waits for the screen to change (WGC sends nothing
    /// while it's still).
    latest: Option<Latest>,
    /// Made on the first HDR frame; turns float scRGB into the BGRA8 the rest expects.
    tonemap: Option<ToneMapper>,
}

impl FrameHandler {
    fn on_frame(&mut self, frame: &CapturedFrame) {
        self.shared.arrived.fetch_add(1, Ordering::Relaxed);
        self.shared.seen.fetch_add(1, Ordering::Relaxed);
        if self.shared.queued.load(Ordering::Acquire) >= QUEUE_DEPTH {
            // Converting now would advance the ring onto a slot still waiting in the channel.
            // Checked before the pacer and any GPU work, so a dropped refresh costs nothing and
            // doesn't use up the frame slot: the next refresh can still fill it.
            self.drop_frame(frame.time);
            return;
        }
        if !self.pacer.accept(frame.time) {
            return;
        }
        let slot = match self.sdr_frame(frame) {
            Ok(texture) => {
                // Only pay the VRAM copy when a screenshot was requested or OCR is active.
                if self.shared.screenshot_wanted.load(Ordering::Acquire)
                    || self.shared.crop.is_active(frame.time)
                {
                    self.keep_latest(&texture, frame.size);
                }
                self.converter.convert(&texture, frame.size)
            }
            Err(e) => Err(e),
        };
        match slot {
            Ok(Some(slot)) => self.hand_off(Ok(slot), frame.time),
            Ok(None) => self.drop_slots(frame.time),
            Err(e) => self.hand_off(Err(e), frame.time),
        }
    }

    /// Drops cached input views/SRVs after a WGC capture restart so old pool textures aren't held.
    fn on_capture_restarted(&mut self) {
        self.converter.clear_input_cache();
        if let Some(tonemap) = &mut self.tonemap {
            tonemap.clear_input_cache();
        }
    }

    /// The frame as BGRA8: itself, or tone-mapped when it came from an HDR display.
    fn sdr_frame(&mut self, frame: &CapturedFrame) -> Result<ID3D11Texture2D, SourceError> {
        let Some(white) = frame.sdr_white else { return Ok(frame.texture.clone()) };
        if self.tonemap.is_none() {
            self.tonemap = Some(ToneMapper::new(&self.device, &self.context)?);
        }
        let mapper =
            self.tonemap.as_mut().ok_or_else(|| SourceError::Other("no tone mapper".into()))?;
        mapper.map(&frame.texture, white).cloned()
    }

    /// One GPU copy per encoded frame into a reused texture (~8 MB of VRAM at 1080p).
    /// Failures only cost screenshots, so they're logged and skipped.
    fn keep_latest(&mut self, texture: &ID3D11Texture2D, content: (u32, u32)) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` is a valid out-parameter.
        unsafe { texture.GetDesc(&mut desc) };
        let dims = (desc.Width, desc.Height);
        if self.latest.as_ref().is_none_or(|(_, d, _)| *d != dims) {
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;
            let mut kept = None;
            // SAFETY: a valid descriptor and out-parameter.
            if let Err(e) = unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut kept)) } {
                tracing::debug!(%e, "can't keep a frame for screenshots");
                return;
            }
            self.latest = kept.map(|t| (t, dims, content));
        }
        if let Some((kept, _, size)) = &mut self.latest {
            // SAFETY: same size and format; a GPU copy on a multithread-protected device.
            unsafe { self.context.CopyResource(&*kept, texture) };
            *size = content;
        }
    }

    /// Called by the encoder thread about every millisecond: takes any pending screenshot
    /// texture + sender so the D3D11 staging copy runs outside the handler lock, and on a static
    /// screen (WGC delivers nothing) repeats the last frame to keep GOPs on time.
    fn tick(&mut self, now: Hns) -> Option<(ID3D11Texture2D, (u32, u32), SyncSender<Shot>)> {
        let pending_shot = if let Some((texture, _, size)) = &self.latest
            && self.shared.screenshot_wanted.swap(false, Ordering::Acquire)
            && let Ok(mut slot) = self.shared.screenshot.try_lock()
            && let Some(tx) = slot.take()
        {
            Some((texture.clone(), *size, tx))
        } else {
            None
        };
        if self.shared.queued.load(Ordering::Acquire) < QUEUE_DEPTH
            && let Some(time) = self.pacer.repeat_due(now)
            && let Some(slot) = self.converter.repeat_last()
        {
            self.hand_off(Ok(slot), time);
        }
        pending_shot
    }

    /// A pending crop request, with the texture to crop. Taken here so the copy runs outside the
    /// handler lock, like a screenshot's.
    fn take_crop(&mut self) -> Option<CropJob> {
        let (texture, _, content) = self.latest.as_ref()?;
        if !self.shared.crop.wanted.swap(false, Ordering::Acquire) {
            return None;
        }
        let (region, tx) = self.shared.crop.request.try_lock().ok()?.take()?;
        Some((texture.clone(), *content, region, tx))
    }

    /// Counts a frame lost because the encoder's queue is full, at most once per frame interval.
    fn drop_frame(&mut self, time: Hns) {
        if self.last_drop.is_some_and(|last| time - last < self.pacer.interval()) {
            return;
        }
        self.last_drop = Some(time);
        if self.warn_due() {
            tracing::warn!("dropping frames: the encoder queue is full");
        }
        self.shared.dropped_queue.fetch_add(1, Ordering::Relaxed);
        self.note_drop();
    }

    /// Counts a frame lost because all NV12 ring slots are still held by the encoder.
    fn drop_slots(&mut self, time: Hns) {
        if self.last_drop.is_some_and(|last| time - last < self.pacer.interval()) {
            return;
        }
        self.last_drop = Some(time);
        if self.warn_due() {
            tracing::warn!("dropping frames: all NV12 encoder slots are in use");
        }
        self.shared.dropped_slots.fetch_add(1, Ordering::Relaxed);
        self.note_drop();
    }

    /// Whether a drop warning may be logged now (one per [`DROP_WARN_EVERY`]); the total is in
    /// the periodic health log anyway.
    fn warn_due(&mut self) -> bool {
        let due = self.warned.is_none_or(|at| at.elapsed() >= DROP_WARN_EVERY);
        if due {
            self.warned = Some(Instant::now());
        }
        due
    }

    /// Books one drop for the watchdog.
    fn note_drop(&mut self) {
        (self.health)(HealthEvent::FrameDropped);
        self.dropping = true;
    }

    fn hand_off(&mut self, slot: Result<usize, SourceError>, time: Hns) {
        let sent = slot.map(|slot| self.frames.try_send((slot, time)));
        match sent {
            Ok(Ok(())) => {
                self.shared.queued.fetch_add(1, Ordering::AcqRel);
                // ponytail: FrameDelivered only on leaving a drop run. The engine's
                // health channel allocates as it grows, and the Phase 4 watchdog only
                // needs it to reset its drop count. Always emit on recovery even when
                // `self.last` is `None` (drops during initial warmup before any delivery).
                if self.dropping {
                    let interval = self.last.map_or(Hns::ZERO, |last| time - last);
                    (self.health)(HealthEvent::FrameDelivered { interval });
                }
                self.dropping = false;
                self.last = Some(time);
            }
            Ok(Err(TrySendError::Disconnected((slot, _)))) => {
                self.converter.release_slot(slot);
            }
            Ok(Err(TrySendError::Full((slot, _)))) => {
                self.converter.release_slot(slot);
                if self.warn_due() {
                    tracing::warn!("dropping frames: the encoder queue is full");
                }
                self.shared.dropped_queue.fetch_add(1, Ordering::Relaxed);
                self.note_drop();
            }
            Err(e) => {
                if self.warn_due() {
                    tracing::warn!(%e, "dropping frames: conversion failed");
                }
                // SAFETY: plain COM call on a live device.
                if let Err(lost) = unsafe { self.device.GetDeviceRemovedReason() } {
                    (self.health)(HealthEvent::EncoderFault { hresult: lost.code().0 });
                }
                self.note_drop();
            }
        }
    }
}

/// The encoder thread. Reports start-up through `report`, then runs until `stop`.
fn run(
    config: &VideoStart,
    sink: &SharedSink,
    health: &Emit<HealthEvent>,
    shared: &Arc<Shared>,
    report: &SyncSender<Result<Started, SourceError>>,
) {
    // Guards first, so they drop last.
    let guards = Apartment::multithreaded().and_then(|a| Ok((a, MediaFoundation::start()?)));
    let _guards = match guards {
        Ok(guards) => guards,
        Err(e) => {
            let _ = report.send(Err(e));
            return;
        }
    };
    clock::boost_current_thread_priority();
    let timer = clock::HighResTimer::new();
    let sleep_1ms = || match &timer {
        Some(t) => t.sleep(Duration::from_millis(1)),
        None => thread::sleep(Duration::from_millis(1)),
    };
    let pipeline = match Pipeline::open(config, health, shared) {
        Ok(pipeline) => pipeline,
        Err(e) => {
            let _ = report.send(Err(e));
            return;
        }
    };
    let Pipeline { device, context, codec, size, mut encoder, handler, frames, item, device_gen } =
        pipeline;

    // Protected content (HDCP) can block starting capture; retry with backoff.
    let mut backoff = Backoff::hdcp();
    let try_capture = |item: &GraphicsCaptureItem| {
        let handler = Arc::clone(&handler);
        // Asked afresh on every (re)start, so switching Windows HDR on or off mid-session works.
        let hdr = hdr_sdr_white(config.target);
        if let Some(white) = hdr {
            tracing::info!(white, "HDR display: capturing scRGB and tone-mapping to SDR");
        }
        WgcCapture::start(&device, item, config.capture_cursor, hdr, config.fps, move |frame| {
            if let Ok(mut handler) = handler.lock() {
                handler.on_frame(&frame);
            }
        })
    };
    let mut retry_at = Instant::now();
    let mut capture = match try_capture(&item) {
        Ok(capture) => Some(capture),
        Err(SourceError::Protected) => {
            retry_at += backoff.next_delay().to_duration().unwrap_or_default();
            None
        }
        Err(e) => {
            let _ = report.send(Err(e));
            return;
        }
    };
    let _ =
        report.send(Ok(Started { codec, size, device: device.clone(), context: context.clone() }));

    let mut credits = 0u32;
    let mut next_report = Instant::now() + Duration::from_secs(5);
    let mut submitted = 0u64;
    let (mut seen, mut last_frame_at) = (0u64, Instant::now());
    let mut stall_backoff = StallBackoff::new();
    let result = (|| -> Result<(), SourceError> {
        while !shared.stop.load(Ordering::Acquire) {
            if Instant::now() >= next_report {
                next_report += Duration::from_secs(5);
                // SAFETY: plain COM call on a live device.
                let device_ok = unsafe { device.GetDeviceRemovedReason() };
                tracing::info!(
                    wgc_frames = shared.arrived.swap(0, Ordering::Relaxed),
                    submitted = std::mem::take(&mut submitted),
                    dropped_queue = shared.dropped_queue.swap(0, Ordering::Relaxed),
                    dropped_slots = shared.dropped_slots.swap(0, Ordering::Relaxed),
                    capture_open = capture.as_ref().is_some_and(|c| !c.is_closed()),
                    device = ?device_ok,
                    "video health (last 5 s)"
                );
                // A removed or reset GPU never recovers by itself: end the loop so the fault
                // below reaches the watchdog, which rebuilds the device and encoder.
                device_ok.context("D3D11 device removed")?;
            }
            let now_seen = shared.seen.load(Ordering::Relaxed);
            if now_seen != seen {
                (seen, last_frame_at) = (now_seen, Instant::now());
                stall_backoff.reset();
            }
            // Changing the main display can leave WGC open but silent. A still screen is silent
            // too, so check device health first and back off stall restarts exponentially until a
            // real frame arrives.
            if capture.is_some() && last_frame_at.elapsed() >= stall_backoff.delay() {
                // SAFETY: plain COM call on a live device.
                unsafe { device.GetDeviceRemovedReason() }.context("D3D11 device removed")?;
                let waited = stall_backoff.delay();
                stall_backoff.on_stall();
                tracing::debug!(
                    ?waited,
                    next_stall = ?stall_backoff.delay(),
                    "no frames from WGC; restarting capture"
                );
                capture = None;
                retry_at = Instant::now();
                last_frame_at = Instant::now();
            }
            if capture.as_ref().is_some_and(WgcCapture::is_closed) {
                // The monitor went away (display switch, Win+P). The last frame keeps
                // repeating until capture reopens, so the stream never stops.
                tracing::warn!("capture target closed; reopening");
                capture = None;
                retry_at = Instant::now();
            }
            if capture.is_none() && Instant::now() >= retry_at {
                // Resolve the target again: after a display change the old item is dead.
                match capture_item(config.target).and_then(|item| try_capture(&item)) {
                    Ok(c) => {
                        tracing::debug!("capture running");
                        if let Ok(mut h) = handler.lock() {
                            h.on_capture_restarted();
                        }
                        capture = Some(c);
                        backoff.reset();
                    }
                    // Protected content, or the display is still settling.
                    Err(e) => {
                        tracing::debug!(%e, "capture not available yet; retrying");
                        retry_at =
                            Instant::now() + backoff.next_delay().to_duration().unwrap_or_default();
                    }
                }
            }
            let mut did_work = false;
            while let Some(event) = encoder.next_event()? {
                did_work = true;
                match event {
                    EncoderEvent::NeedInput => credits += 1,
                    EncoderEvent::HaveOutput => {
                        if encoder.take_output(&**sink)? {
                            health(HealthEvent::KeyframeEmitted);
                        }
                    }
                    EncoderEvent::DrainComplete | EncoderEvent::Other => {}
                }
            }
            let (pending_shot, pending_crop) = handler
                .try_lock()
                .ok()
                .map_or((None, None), |mut h| (h.tick(clock::now()), h.take_crop()));
            if let Some((texture, shot_size, tx)) = pending_shot {
                did_work = true;
                let shot = staging_copy(&device, &context, &texture).map(|t| (t, shot_size));
                let _ = tx.try_send(shot);
            }
            if let Some((texture, content, region, tx)) = pending_crop {
                did_work = true;
                // Only enqueue the GPU `CopySubresourceRegion` on the encoder thread; the OCR
                // caller thread performs `Map` and CPU `Vec` readback off this thread.
                let reuse = shared
                    .crop
                    .reuse_staging
                    .try_lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .and_then(|(generation, cached)| (generation == device_gen).then_some(cached));
                let staged = crop_to_staging(&device, &context, &texture, content, region, reuse)
                    .map(|s| (s, context.clone(), device_gen));
                let _ = tx.try_send(staged);
            }
            while credits > 0 && !shared.stop.load(Ordering::Acquire) {
                match frames.try_recv() {
                    Ok((slot, pts)) => {
                        did_work = true;
                        shared.queued.fetch_sub(1, Ordering::AcqRel);
                        if shared.keyframe.swap(false, Ordering::Relaxed)
                            && let Err(e) = encoder.force_keyframe()
                        {
                            tracing::warn!(%e, "couldn't force a keyframe");
                        }
                        encoder.submit(slot, pts)?;
                        credits -= 1;
                        submitted += 1;
                        while let Some(event) = encoder.next_event()? {
                            match event {
                                EncoderEvent::NeedInput => credits += 1,
                                EncoderEvent::HaveOutput => {
                                    if encoder.take_output(&**sink)? {
                                        health(HealthEvent::KeyframeEmitted);
                                    }
                                }
                                EncoderEvent::DrainComplete | EncoderEvent::Other => {}
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            if !did_work {
                sleep_1ms();
            }
        }
        Ok(())
    })();
    let exited_ok = result.is_ok();
    if let Err(e) = result {
        tracing::error!(%e, "video encoder fault");
        let hresult = match e {
            SourceError::Platform { code, .. } => code,
            _ => 0x8000_4005_u32 as i32, // E_FAIL
        };
        health(HealthEvent::EncoderFault { hresult });
    }
    // Stop capture first so nothing new arrives, then flush what's in the encoder only if the
    // loop exited cleanly and the D3D11 device is still healthy (draining a faulted or removed
    // GPU encoder wastes up to 2 s or hangs).
    drop(capture);
    // SAFETY: plain COM call on a live device.
    let device_ok = unsafe { device.GetDeviceRemovedReason() }.is_ok();
    if exited_ok && device_ok {
        encoder.drain(&**sink);
    }
}

/// Everything the encoder thread builds before capture starts.
struct Pipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    codec: Codec,
    /// The encoder's input and output size, pixels.
    size: (u32, u32),
    encoder: HwEncoder,
    handler: Arc<Mutex<FrameHandler>>,
    frames: mpsc::Receiver<(usize, Hns)>,
    item: windows::Graphics::Capture::GraphicsCaptureItem,
    device_gen: u64,
}

impl Pipeline {
    fn open(
        config: &VideoStart,
        health: &Emit<HealthEvent>,
        shared: &Arc<Shared>,
    ) -> Result<Self, SourceError> {
        let (device, context) = create_device()?;
        let device_gen = shared.crop.reset_device();
        let item = capture_item(config.target)?;
        let size = item
            .Size()
            .map_err(|e| SourceError::Other(format!("GraphicsCaptureItem::Size: {e}")))?;
        let size_in =
            (u32::try_from(size.Width).unwrap_or(0), u32::try_from(size.Height).unwrap_or(0));
        // Even (NV12 and the encoders need it), and scaled down to the chosen resolution with
        // the same aspect ratio; the video processor does the scaling in the same blit.
        let size_out = config.resolution.output_size(size_in);
        if size_out.0 == 0 || size_out.1 == 0 {
            return Err(SourceError::Other(format!(
                "the capture target has no size ({}x{}); is the window minimised?",
                size_in.0, size_in.1
            )));
        }
        let converter = NvConverter::new(&device, size_in, size_out)?;

        // The codec ladder: the preference if the GPU has it, else the best it has;
        // if an encoder lists but won't open (e.g. too wide for H.264), step down.
        let supported = probe(&device);
        let mut codec = Codec::select(&supported, Some(config.codec))
            .ok_or_else(|| SourceError::Unsupported("no hardware video encoder".into()))?;
        let encoder = loop {
            match HwEncoder::new(
                &device,
                &VideoStart { codec, ..*config },
                size_out,
                converter.textures(),
                converter.slots(),
            ) {
                Ok(encoder) => break encoder,
                Err(e) => {
                    let next = std::iter::successors(codec.step_down(), |c| c.step_down())
                        .find(|c| supported.contains(c))
                        .ok_or(e)?;
                    tracing::warn!(
                        from = codec.name(),
                        to = next.name(),
                        "encoder failed; stepping down"
                    );
                    codec = next;
                }
            }
        };

        let (frames_tx, frames) = mpsc::sync_channel(QUEUE_DEPTH);
        let handler = Arc::new(Mutex::new(FrameHandler {
            pacer: FramePacer::new(config.fps),
            converter,
            frames: frames_tx,
            health: Arc::clone(health),
            shared: Arc::clone(shared),
            device: device.clone(),
            context: context.clone(),
            last: None,
            dropping: false,
            last_drop: None,
            warned: None,
            latest: None,
            tonemap: None,
        }));
        Ok(Self {
            device,
            context,
            codec,
            size: size_out,
            encoder,
            handler,
            frames,
            item,
            device_gen,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No device is created here, so this runs on CI's GPU-less runners.
    #[test]
    fn a_stopped_source_declares_no_format() {
        assert_eq!(GpuVideoSource::new().format(), None);
    }

    #[test]
    fn stall_backoff_doubles_to_cap_and_resets_on_frame() {
        let mut backoff = StallBackoff::new();
        assert_eq!(backoff.delay(), Duration::from_secs(3));
        backoff.on_stall();
        assert_eq!(backoff.delay(), Duration::from_secs(6));
        backoff.on_stall();
        assert_eq!(backoff.delay(), Duration::from_secs(12));
        backoff.on_stall();
        assert_eq!(backoff.delay(), Duration::from_secs(24));
        backoff.on_stall();
        assert_eq!(backoff.delay(), Duration::from_secs(48));
        backoff.on_stall();
        assert_eq!(backoff.delay(), Duration::from_secs(60));
        backoff.on_stall();
        assert_eq!(backoff.delay(), Duration::from_secs(60));
        backoff.reset();
        assert_eq!(backoff.delay(), Duration::from_secs(3));
    }

    #[test]
    fn crop_slot_is_active_only_when_requested_or_recently_polled() {
        let slot = CropSlot::default();
        assert!(!slot.is_active(Hns::from_secs(10)));
        slot.wanted.store(true, Ordering::Release);
        assert!(slot.is_active(Hns::from_secs(10)));
        slot.wanted.store(false, Ordering::Release);
        slot.last_active_ticks.store(Hns::from_secs(10).ticks(), Ordering::Release);
        assert!(slot.is_active(Hns::from_secs(14)));
        assert!(!slot.is_active(Hns::from_secs(16)));
    }
}
