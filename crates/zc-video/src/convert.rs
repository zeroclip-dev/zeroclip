//! BGRA → NV12 colour conversion, on the GPU.
//!
//! WGC hands out BGRA; hardware encoders want NV12. The D3D11 video processor
//! ([ID3D11VideoContext::VideoProcessorBlt](https://learn.microsoft.com/windows/win32/api/d3d11/nf-d3d11-id3d11videocontext-videoprocessorblt))
//! converts between them without the frame ever touching system memory.
//!
//! The encode size is fixed when capture starts. When the capture size changes
//! (a resolution change, alt-tab out of exclusive fullscreen) the converter scales
//! and letterboxes into the same NV12 size, so the encoder and the stream never
//! restart.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;
use zc_core::ports::SourceError;
use zc_win::error::WinResultExt;

/// NV12 output textures in flight between the converter and the encoder.
const RING: usize = 12;

/// Maximum cached video-processor input views (WGC uses a 3-buffer pool plus an optional
/// tone-map target).
const INPUT_VIEW_CACHE_CAP: usize = 6;

/// Lock-free free-slot bitmask shared between [`NvConverter`] and [`crate::encoder::HwEncoder`].
///
/// Bit `i` is `1` while slot `i` is free to write into, and `0` while it is queued or still held
/// by the hardware encoder MFT (released by `IMFTrackedSample`'s allocator callback).
#[derive(Debug)]
pub struct SlotTracker {
    free_mask: AtomicU32,
    count: usize,
}

impl SlotTracker {
    /// Creates a tracker with all `count` slots (up to 32) initially free.
    #[must_use]
    pub fn new(count: usize) -> Self {
        let count = count.min(32);
        let mask = if count == 32 { u32::MAX } else { (1_u32 << count) - 1 };
        Self { free_mask: AtomicU32::new(mask), count }
    }

    /// Claims the first free slot at or after `start` (wrapping round-robin), returning `None` if
    /// every slot is currently in flight.
    #[must_use]
    pub fn acquire(&self, start: usize) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        let mut mask = self.free_mask.load(Ordering::Acquire);
        loop {
            if mask == 0 {
                return None;
            }
            let mut chosen = None;
            for offset in 0..self.count {
                let idx = (start + offset) % self.count;
                if (mask & (1_u32 << idx)) != 0 {
                    chosen = Some(idx);
                    break;
                }
            }
            let idx = chosen?;
            let next_mask = mask & !(1_u32 << idx);
            match self.free_mask.compare_exchange_weak(
                mask,
                next_mask,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(idx),
                Err(actual) => mask = actual,
            }
        }
    }

    /// Marks `slot` free again so the converter may write a new frame into it.
    pub fn release(&self, slot: usize) {
        if slot < self.count {
            self.free_mask.fetch_or(1_u32 << slot, Ordering::Release);
        }
    }

    /// Number of currently free slots.
    #[must_use]
    pub fn available(&self) -> u32 {
        self.free_mask.load(Ordering::Acquire).count_ones()
    }
}

/// Converts captured BGRA textures into NV12 textures for the encoder.
#[derive(Debug)]
pub struct NvConverter {
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    textures: Vec<ID3D11Texture2D>,
    outputs: Vec<ID3D11VideoProcessorOutputView>,
    /// Cached input views keyed by BGRA texture COM identity; cleared whenever `enumerator`
    /// changes or capture restarts.
    input_views: Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    slots: Arc<SlotTracker>,
    next: usize,
    last: Option<usize>,
    input: (u32, u32),
    output: (u32, u32),
}

impl NvConverter {
    /// Sets up a converter from `input` to `output` size (pixels). `output` must be
    /// even in both dimensions (NV12 chroma is subsampled 2×2).
    ///
    /// # Errors
    /// The GPU has no video processor for this format pair.
    pub fn new(
        device: &ID3D11Device,
        input: (u32, u32),
        output: (u32, u32),
    ) -> Result<Self, SourceError> {
        let video_device = device.cast::<ID3D11VideoDevice>().context("ID3D11VideoDevice")?;
        // SAFETY: plain COM call on a live device.
        let context = unsafe { device.GetImmediateContext() }.context("GetImmediateContext")?;
        let video_context = context.cast::<ID3D11VideoContext1>().context("ID3D11VideoContext1")?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: output.0,
            Height: output.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let textures = (0..RING)
            .map(|_| {
                let mut texture = None;
                // SAFETY: `desc` is valid and `texture` is a valid out-parameter.
                unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                    .context("CreateTexture2D (NV12)")?;
                texture.ok_or_else(|| SourceError::Other("CreateTexture2D returned nothing".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (enumerator, processor, outputs) =
            Self::processor(&video_device, &video_context, &textures, input, output)?;
        Ok(Self {
            context,
            video_device,
            video_context,
            enumerator,
            processor,
            textures,
            outputs,
            input_views: Vec::with_capacity(INPUT_VIEW_CACHE_CAP),
            slots: Arc::new(SlotTracker::new(RING)),
            next: 0,
            last: None,
            input,
            output,
        })
    }

    /// Builds the video processor for one input size, plus the output views (which
    /// are tied to the enumerator), and sets the stream state.
    fn processor(
        video_device: &ID3D11VideoDevice,
        context: &ID3D11VideoContext1,
        textures: &[ID3D11Texture2D],
        input: (u32, u32),
        output: (u32, u32),
    ) -> Result<
        (ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor, Vec<ID3D11VideoProcessorOutputView>),
        SourceError,
    > {
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: plain COM calls with valid descriptors; every out-parameter is a
        // valid `Option` that outlives its call.
        unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content)
                .context("CreateVideoProcessorEnumerator")?;
            let support = enumerator
                .CheckVideoProcessorFormat(DXGI_FORMAT_NV12)
                .context("CheckVideoProcessorFormat")?;
            if support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
                return Err(SourceError::Unsupported(
                    "the GPU's video processor can't output NV12".into(),
                ));
            }
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor")?;
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let outputs = textures
                .iter()
                .map(|texture| {
                    let mut view = None;
                    video_device
                        .CreateVideoProcessorOutputView(
                            texture,
                            &enumerator,
                            &view_desc,
                            Some(&mut view),
                        )
                        .context("CreateVideoProcessorOutputView")?;
                    view.ok_or_else(|| SourceError::Other("no output view".into()))
                })
                .collect::<Result<Vec<_>, _>>()?;

            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // sRGB in, BT.709 limited range out; the encoder's colour tags must match.
            context.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            context.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            let source = RECT { left: 0, top: 0, right: input.0 as i32, bottom: input.1 as i32 };
            let target = RECT { left: 0, top: 0, right: output.0 as i32, bottom: output.1 as i32 };
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&fit_rect(input, output)),
            );
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
                },
            };
            context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            Ok((enumerator, processor, outputs))
        }
    }

    /// Converts one frame of `size` pixels into a free NV12 texture of the ring; returns its slot
    /// (see [`textures`](Self::textures)), or `Ok(None)` if every slot is still held by the
    /// encoder.
    ///
    /// # Errors
    /// Device lost or removed.
    pub fn convert(
        &mut self,
        bgra: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<Option<usize>, SourceError> {
        let Some(slot) = self.slots.acquire(self.next) else {
            return Ok(None);
        };
        let converted = (|| -> Result<(), SourceError> {
            if size != self.input {
                tracing::info!(from = ?self.input, to = ?size, "capture size changed; letterboxing");
                self.input_views.clear();
                (self.enumerator, self.processor, self.outputs) = Self::processor(
                    &self.video_device,
                    &self.video_context,
                    &self.textures,
                    size,
                    self.output,
                )?;
                self.input = size;
            }
            let view = self.input_view_for(bgra)?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(view)),
                ..Default::default()
            };
            // SAFETY: the processor, output view and stream are valid for the call.
            let result = unsafe {
                self.video_context.VideoProcessorBlt(
                    &self.processor,
                    &self.outputs[slot],
                    0,
                    std::slice::from_ref(&stream),
                )
            };
            // Drop the `Option<ID3D11VideoProcessorInputView>` inside `ManuallyDrop` exactly once
            // so the reference is never leaked.
            let _ = stream.pInputSurface.take();
            result.context("VideoProcessorBlt")?;
            // Submit the blit now rather than whenever the driver batches it, so it isn't left
            // behind a game's queue.
            // <https://learn.microsoft.com/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-flush>
            // SAFETY: plain COM call on a live context.
            unsafe { self.context.Flush() };
            Ok(())
        })();
        if let Err(e) = converted {
            self.slots.release(slot);
            return Err(e);
        }
        self.last = Some(slot);
        self.next = (slot + 1) % self.textures.len();
        Ok(Some(slot))
    }

    fn input_view_for(
        &mut self,
        bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, SourceError> {
        if let Some((_, cached)) = self.input_views.iter().find(|(t, _)| t == bgra) {
            return Ok(cached.clone());
        }
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: plain COM call; `view` is a valid out-parameter.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                bgra,
                &self.enumerator,
                &view_desc,
                Some(&mut view),
            )
        }
        .context("CreateVideoProcessorInputView")?;
        let view = view.ok_or_else(|| SourceError::Other("no input view".into()))?;
        if self.input_views.len() >= INPUT_VIEW_CACHE_CAP {
            self.input_views.remove(0);
        }
        self.input_views.push((bgra.clone(), view.clone()));
        Ok(view)
    }

    /// Drops cached BGRA input views (for example, when WGC restarts its capture session).
    pub fn clear_input_cache(&mut self) {
        self.input_views.clear();
    }

    /// Copies the last converted frame into a free ring slot and returns that slot, for repeating
    /// a frame while the screen is static. Returns `None` before the first frame or if every slot
    /// is currently held by the encoder.
    pub fn repeat_last(&mut self) -> Option<usize> {
        let last = self.last?;
        let slot = self.slots.acquire(self.next)?;
        if slot != last {
            // SAFETY: a GPU copy between two NV12 textures of the same size, on a
            // multithread-protected device. Reading `last` concurrently with the encoder is safe,
            // and `slot` was just acquired as free.
            unsafe {
                self.context.CopyResource(&self.textures[slot], &self.textures[last]);
                self.context.Flush();
            };
        }
        self.last = Some(slot);
        self.next = (slot + 1) % self.textures.len();
        Some(slot)
    }

    /// Returns a slot to the free pool if it could not be handed off to the encoder.
    pub fn release_slot(&self, slot: usize) {
        self.slots.release(slot);
    }

    /// Shared slot tracker used by [`crate::encoder::HwEncoder`] to release slots once the MFT
    /// finishes with each tracked sample.
    #[must_use]
    pub fn slots(&self) -> Arc<SlotTracker> {
        Arc::clone(&self.slots)
    }

    /// The NV12 ring. The encoder pre-creates one tracked sample per texture.
    #[must_use]
    pub fn textures(&self) -> &[ID3D11Texture2D] {
        &self.textures
    }

    /// The fixed encode size.
    #[must_use]
    pub fn output_size(&self) -> (u32, u32) {
        self.output
    }
}

/// Where `src` lands inside `dst` when scaled to fit with its aspect ratio kept:
/// centred, with black bars. Sizes and offsets are even, as NV12 needs.
fn fit_rect(src: (u32, u32), dst: (u32, u32)) -> RECT {
    let (sw, sh) = (u64::from(src.0.max(1)), u64::from(src.1.max(1)));
    let (dw, dh) = (u64::from(dst.0), u64::from(dst.1));
    let (w, h) = if sw * dh >= dw * sh { (dw, sh * dw / sw) } else { (sw * dh / sh, dh) };
    let (w, h) = (w & !1, h & !1);
    let (x, y) = (((dw - w) / 2) & !1, ((dh - h) / 2) & !1);
    // Sizes come from u32 pixel counts well under i32::MAX.
    let i = |v: u64| i32::try_from(v).unwrap_or(i32::MAX);
    RECT { left: i(x), top: i(y), right: i(x + w), bottom: i(y + h) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(rect: RECT) -> (i32, i32, i32, i32) {
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    #[test]
    fn fit_rect_letterboxes_and_pillarboxes() {
        assert_eq!(r(fit_rect((2560, 1440), (2560, 1440))), (0, 0, 2560, 1440));
        assert_eq!(r(fit_rect((1280, 1024), (1920, 1080))), (284, 0, 1634, 1080));
        assert_eq!(r(fit_rect((2560, 1080), (1920, 1080))), (0, 134, 1920, 944));
    }

    #[test]
    fn slot_tracker_acquires_round_robin_blocks_when_full_and_reclaims_on_release() {
        let tracker = SlotTracker::new(4);
        assert_eq!(tracker.available(), 4);
        assert_eq!(tracker.acquire(0), Some(0));
        assert_eq!(tracker.acquire(1), Some(1));
        assert_eq!(tracker.acquire(2), Some(2));
        assert_eq!(tracker.acquire(3), Some(3));
        assert_eq!(tracker.available(), 0);
        assert_eq!(tracker.acquire(0), None, "exhausted pool must not reuse an in-flight slot");

        tracker.release(2);
        assert_eq!(tracker.available(), 1);
        assert_eq!(tracker.acquire(0), Some(2), "wraps round-robin to the only free slot");
        assert_eq!(tracker.acquire(0), None);
    }
}
