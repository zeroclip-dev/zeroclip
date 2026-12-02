//! Shared volume, mute, scroll-wheel, and live PCM scaling helpers used by the video player and
//! editor preview.

use gpui::ScrollDelta;

/// Volume keyboard and scroll-wheel step in percentage points (`Up` / `Down` / wheel).
pub(crate) const VOLUME_STEP: i32 = 5;

/// Clamps a volume percentage into `0..=100`.
#[must_use]
pub(crate) fn clamp_volume(percent: u8) -> u8 {
    percent.min(100)
}

/// Effective audible volume percentage (`0` when muted, else clamped `0..=100`).
#[must_use]
pub(crate) fn effective_volume_percent(percent: u8, muted: bool) -> u8 {
    if muted { 0 } else { clamp_volume(percent) }
}

/// Converts a `0..=100` volume percentage and mute flag into a linear PCM gain in `0.0..=1.0`.
///
/// Uses a quadratic perceptual taper (`(p / 100)^2`) so 50% sounds roughly half as loud (-12 dB)
/// rather than barely quieter (-6 dB), while keeping 0% exact silence and 100% exact unity gain.
#[must_use]
pub(crate) fn volume_gain(percent: u8, muted: bool) -> f32 {
    if muted {
        return 0.0;
    }
    let normalized = f32::from(clamp_volume(percent)) / 100.0;
    normalized * normalized
}

/// Steps `percent` by `delta` percentage points, clamped to `0..=100`.
#[must_use]
pub(crate) fn step_volume(percent: u8, delta: i32) -> u8 {
    (i32::from(clamp_volume(percent)) + delta).clamp(0, 100) as u8
}

/// Slider position (`0.0..=1.0`) for the current volume and mute state.
#[must_use]
pub(crate) fn volume_to_fraction(percent: u8, muted: bool) -> f32 {
    f32::from(effective_volume_percent(percent, muted)) / 100.0
}

/// Converts a slider drag fraction (`0.0..=1.0`) into a whole percentage (`0..=100`).
#[must_use]
pub(crate) fn fraction_to_volume(frac: f32) -> u8 {
    if !frac.is_finite() {
        return 0;
    }
    (frac.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Picks the Reicon speaker icon name for the current volume and mute state.
#[must_use]
pub(crate) fn volume_icon(percent: u8, muted: bool) -> &'static str {
    let eff = effective_volume_percent(percent, muted);
    if eff == 0 {
        "volume-x"
    } else if eff <= 50 {
        "volume-1"
    } else {
        "volume-2"
    }
}

/// Scales interleaved `f32` PCM samples in place, linearly ramping gain from `start_gain` to
/// `end_gain` across the chunk's frames so volume and mute transitions never click.
pub(crate) fn scale_pcm_chunk(
    samples: &mut [f32],
    start_gain: f32,
    end_gain: f32,
    channels: usize,
) {
    if channels == 0 || samples.is_empty() {
        return;
    }
    let start = if start_gain.is_finite() { start_gain.clamp(0.0, 1.0) } else { 0.0 };
    let end = if end_gain.is_finite() { end_gain.clamp(0.0, 1.0) } else { 0.0 };
    if start == 0.0 && end == 0.0 {
        samples.fill(0.0);
        return;
    }
    let frames = samples.len() / channels;
    let denom = frames.saturating_sub(1).max(1) as f32;
    for f in 0..frames {
        let gain = if (end - start).abs() <= f32::EPSILON {
            end
        } else {
            start + (end - start) * (f as f32 / denom)
        };
        let base = f * channels;
        for ch in 0..channels {
            let s = samples[base + ch];
            samples[base + ch] = if s.is_finite() { (s * gain).clamp(-1.0, 1.0) } else { 0.0 };
        }
    }
}

/// Maps vertical scroll wheel delta to a volume step (`+VOLUME_STEP` up, `-VOLUME_STEP` down).
#[must_use]
pub(crate) fn scroll_volume_delta(delta: ScrollDelta) -> i32 {
    let y = match delta {
        ScrollDelta::Lines(p) => p.y,
        ScrollDelta::Pixels(p) => f32::from(p.y),
    };
    if y > 0.0 {
        VOLUME_STEP
    } else if y < 0.0 {
        -VOLUME_STEP
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use gpui::{point, px};

    use super::*;

    #[test]
    fn volume_math_clamps_and_respects_mute() {
        assert_eq!(clamp_volume(0), 0);
        assert_eq!(clamp_volume(42), 42);
        assert_eq!(clamp_volume(100), 100);
        assert_eq!(clamp_volume(180), 100);

        assert_eq!(effective_volume_percent(75, true), 0);
        assert_eq!(effective_volume_percent(75, false), 75);
        assert_eq!(volume_gain(100, true), 0.0);
        assert_eq!(volume_gain(0, false), 0.0);
        assert!((volume_gain(50, false) - 0.25).abs() < 1e-6);
        assert_eq!(volume_gain(100, false), 1.0);

        assert_eq!(step_volume(0, -VOLUME_STEP), 0);
        assert_eq!(step_volume(50, VOLUME_STEP), 55);
        assert_eq!(step_volume(99, VOLUME_STEP), 100);

        assert_eq!(volume_to_fraction(80, true), 0.0);
        assert_eq!(volume_to_fraction(50, false), 0.5);
        assert_eq!(fraction_to_volume(f32::NAN), 0);
        assert_eq!(fraction_to_volume(0.75), 75);
        assert_eq!(fraction_to_volume(1.5), 100);
    }

    #[test]
    fn volume_icon_tracks_mute_and_level() {
        assert_eq!(volume_icon(100, true), "volume-x");
        assert_eq!(volume_icon(0, false), "volume-x");
        assert_eq!(volume_icon(1, false), "volume-1");
        assert_eq!(volume_icon(50, false), "volume-1");
        assert_eq!(volume_icon(51, false), "volume-2");
        assert_eq!(volume_icon(100, false), "volume-2");
    }

    #[test]
    fn scale_pcm_chunk_ramps_and_sanitizes_non_finite() {
        let mut muted = [0.5_f32, -0.5, 0.25, -0.25];
        scale_pcm_chunk(&mut muted, 0.0, 0.0, 2);
        assert_eq!(muted, [0.0, 0.0, 0.0, 0.0]);

        let mut ramp = [1.0_f32, -1.0, 1.0, -1.0, 1.0, -1.0];
        scale_pcm_chunk(&mut ramp, 0.0, 1.0, 2);
        assert_eq!(ramp[0], 0.0);
        assert_eq!(ramp[1], 0.0);
        assert!((ramp[2] - 0.5).abs() < 1e-6);
        assert!((ramp[3] + 0.5).abs() < 1e-6);
        assert_eq!(ramp[4], 1.0);
        assert_eq!(ramp[5], -1.0);

        let mut bad = [f32::NAN, f32::NEG_INFINITY, 2.0, -2.0];
        scale_pcm_chunk(&mut bad, 1.0, 1.0, 2);
        assert_eq!(bad, [0.0, 0.0, 1.0, -1.0]);

        let mut untouched = [0.5_f32, -0.5];
        scale_pcm_chunk(&mut untouched, 0.5, 0.5, 0);
        assert_eq!(untouched, [0.5, -0.5]);
    }

    #[test]
    fn scroll_volume_delta_maps_vertical_axis() {
        assert_eq!(scroll_volume_delta(ScrollDelta::Lines(point(0.0, 1.0))), VOLUME_STEP);
        assert_eq!(scroll_volume_delta(ScrollDelta::Lines(point(0.0, -1.0))), -VOLUME_STEP);
        assert_eq!(scroll_volume_delta(ScrollDelta::Pixels(point(px(0.0), px(8.0)))), VOLUME_STEP);
        assert_eq!(
            scroll_volume_delta(ScrollDelta::Pixels(point(px(0.0), px(-8.0)))),
            -VOLUME_STEP
        );
        assert_eq!(scroll_volume_delta(ScrollDelta::Lines(point(3.0, 0.0))), 0);
    }
}
