//! Waveform peaks for the editor timeline.
//!
//! A background task decodes the audio (ffmpeg → raw f32 PCM on stdout), computes
//! one RMS value per bucket, and hands the array to the UI to draw. Results are
//! cached by file hash in `zc-store`, so reopening a clip is instant.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// How much of each end of a file goes into its key.
const KEY_SPAN: u64 = 64 * 1024;

/// A cache key for a file: its length plus a hash of its first and last 64 KiB.
///
/// std's `DefaultHasher` isn't stable across Rust releases, so this uses FNV-1a, which is.
/// Reading 128 KiB beats hashing a 750 MB file.
/// ponytail: same size + head + tail collide; acceptable for a cache, a full hash if not.
///
/// # Errors
/// Any I/O error opening or reading `path`.
pub fn file_key(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut hash = fnv1a(FNV_OFFSET, &len.to_le_bytes());
    let cap = usize::try_from(len.min(KEY_SPAN)).unwrap_or(KEY_SPAN as usize);
    let mut span = Vec::with_capacity(cap);
    (&mut file).take(KEY_SPAN).read_to_end(&mut span)?;
    hash = fnv1a(hash, &span);
    if len <= KEY_SPAN {
        // Head and tail are the same bytes for small files; reuse `span` without a second read
        // while keeping the exact same hash output.
        hash = fnv1a(hash, &span);
    } else {
        file.seek(SeekFrom::Start(len - KEY_SPAN))?;
        span.clear();
        (&mut file).take(KEY_SPAN).read_to_end(&mut span)?;
        hash = fnv1a(hash, &span);
    }
    Ok(format!("{len:x}-{hash:016x}"))
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Bounded-memory online RMS accumulator for streaming raw PCM waveforms.
///
/// Stores power-of-two downsampled sum-of-squares blocks capped at `O(buckets)` entries
/// (~64 KiB for 1,000 buckets regardless of clip duration), instead of buffering the entire
/// decoded audio track in memory.
#[derive(Clone, Debug)]
pub struct RmsAccumulator {
    buckets: usize,
    max_blocks: usize,
    stride: u64,
    blocks: Vec<f64>,
    cur_sum_sq: f64,
    cur_count: u64,
    total_samples: u64,
    rem: [u8; 4],
    rem_len: usize,
}

impl RmsAccumulator {
    /// Creates an accumulator targeting `buckets` output RMS values.
    #[must_use]
    pub fn new(buckets: usize) -> Self {
        let max_blocks = if buckets == 0 {
            0
        } else {
            // Keep at least 8,192 sub-blocks (~64 KiB of f64 sums) and at least 8x `buckets`
            // (rounded to even for pairwise merging), keeping RAM tiny and boundaries sharp.
            let target = buckets.saturating_mul(8).max(8_192);
            let capped = target.min(16_384.max(buckets.saturating_mul(2)));
            capped & !1
        };
        Self {
            buckets,
            max_blocks,
            stride: 1,
            blocks: Vec::new(),
            cur_sum_sq: 0.0,
            cur_count: 0,
            total_samples: 0,
            rem: [0; 4],
            rem_len: 0,
        }
    }

    /// Number of decoded samples ingested so far.
    #[must_use]
    pub fn total_samples(&self) -> u64 {
        self.total_samples
    }

    /// Feeds one `f32` audio sample. Non-finite samples are treated as silence (`0.0`).
    #[inline]
    pub fn push_sample(&mut self, sample: f32) {
        if self.buckets == 0 {
            return;
        }
        let v = if sample.is_finite() { f64::from(sample) } else { 0.0 };
        self.cur_sum_sq += v * v;
        self.cur_count += 1;
        self.total_samples += 1;
        if self.cur_count == self.stride {
            self.blocks.push(self.cur_sum_sq);
            self.cur_sum_sq = 0.0;
            self.cur_count = 0;
            if self.blocks.len() == self.max_blocks {
                let half = self.blocks.len() / 2;
                for i in 0..half {
                    self.blocks[i] = self.blocks[2 * i] + self.blocks[2 * i + 1];
                }
                self.blocks.truncate(half);
                self.stride = self.stride.saturating_mul(2);
            }
        }
    }

    /// Feeds a slice of `f32` audio samples.
    pub fn push_samples(&mut self, samples: &[f32]) {
        if self.buckets == 0 {
            return;
        }
        for &s in samples {
            self.push_sample(s);
        }
    }

    /// Feeds a chunk of little-endian `f32` PCM bytes (`f32le`), preserving any trailing partial
    /// sample across chunk boundaries.
    pub fn push_f32le_bytes(&mut self, mut bytes: &[u8]) {
        if self.buckets == 0 || bytes.is_empty() {
            return;
        }
        if self.rem_len > 0 {
            let need = 4 - self.rem_len;
            let take = need.min(bytes.len());
            self.rem[self.rem_len..self.rem_len + take].copy_from_slice(&bytes[..take]);
            self.rem_len += take;
            bytes = &bytes[take..];
            if self.rem_len == 4 {
                self.push_sample(f32::from_le_bytes(self.rem));
                self.rem_len = 0;
            }
        }
        let (chunks, tail) = bytes.as_chunks::<4>();
        for &c in chunks {
            self.push_sample(f32::from_le_bytes(c));
        }
        if !tail.is_empty() {
            self.rem[..tail.len()].copy_from_slice(tail);
            self.rem_len = tail.len();
        }
    }

    /// Finalizes the accumulated blocks into `buckets` RMS peak values.
    /// Returns an empty vector when no samples were fed or `buckets == 0`.
    #[must_use]
    pub fn finish(self) -> Vec<f32> {
        if self.buckets == 0 || self.total_samples == 0 {
            return Vec::new();
        }
        let total = u128::from(self.total_samples);
        let buckets_u128 = self.buckets as u128;
        let full_blocks = self.blocks.len();
        (0..self.buckets)
            .map(|b| {
                let lo = ((b as u128) * total / buckets_u128) as u64;
                let hi = (((b + 1) as u128) * total / buckets_u128) as u64;
                if lo >= hi {
                    return 0.0;
                }
                let first_k = (lo / self.stride) as usize;
                let last_k = ((hi - 1) / self.stride) as usize;
                let mut sum_sq = 0.0_f64;
                for k in first_k..=last_k {
                    let block_lo = (k as u64) * self.stride;
                    let (block_sum_sq, block_len) = if k < full_blocks {
                        (self.blocks[k], self.stride)
                    } else {
                        (self.cur_sum_sq, self.cur_count)
                    };
                    if block_len == 0 {
                        continue;
                    }
                    let block_hi = block_lo + block_len;
                    let overlap = hi.min(block_hi).saturating_sub(lo.max(block_lo));
                    if overlap == block_len {
                        sum_sq += block_sum_sq;
                    } else if overlap > 0 {
                        sum_sq += block_sum_sq * (overlap as f64 / block_len as f64);
                    }
                }
                (sum_sq / (hi - lo) as f64).sqrt() as f32
            })
            .collect()
    }
}

/// Splits `samples` into `buckets` equal spans and returns the RMS of each.
/// Returns an empty vector when there are no samples or no buckets.
#[must_use]
pub fn rms_peaks(samples: &[f32], buckets: usize) -> Vec<f32> {
    if samples.is_empty() || buckets == 0 {
        return Vec::new();
    }
    let len = samples.len();
    (0..buckets)
        .map(|b| {
            // Bucket `b` covers `[b·len/buckets, (b+1)·len/buckets)`: spans differ by at most
            // one sample and cover everything. Only empty when there are more buckets than samples.
            let span = &samples[b * len / buckets..(b + 1) * len / buckets];
            if span.is_empty() {
                return 0.0;
            }
            // f64 accumulation, so long buckets don't lose precision.
            let sum: f64 = span.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
            (sum / span.len() as f64).sqrt() as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_rms_of_a_constant_is_its_magnitude() {
        let peaks = rms_peaks(&[-0.5; 1_000], 10);
        assert_eq!(peaks.len(), 10);
        assert!(peaks.iter().all(|&p| (p - 0.5).abs() < 1e-4));
    }

    #[test]
    fn waveform_separates_loud_from_quiet() {
        let mut samples = vec![0.0_f32; 500];
        samples.extend([0.8_f32; 500]);
        let peaks = rms_peaks(&samples, 2);
        assert!(peaks[0].abs() < 1e-4);
        assert!((peaks[1] - 0.8).abs() < 1e-4, "{peaks:?}");
    }

    #[test]
    fn waveform_handles_empty_input() {
        assert!(rms_peaks(&[], 10).is_empty());
        assert!(rms_peaks(&[0.1, 0.2], 0).is_empty());
    }

    #[test]
    fn streaming_accumulator_matches_offline_rms_peaks_exact_and_downsampled() {
        // Case 1: input within `max_blocks` (no compaction) matches offline `rms_peaks`
        // bit-for-bit, even when fed in misaligned byte chunks (1, 3, 5, 7 bytes).
        let small: Vec<f32> = (0..350).map(|i| ((i as f32) * 0.13).sin() * 0.7).collect();
        let expected_small = rms_peaks(&small, 50);
        let raw_small: Vec<u8> = small.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut acc = RmsAccumulator::new(50);
        let mut cursor = 0;
        for step in [1usize, 3, 5, 7, 13, 257].into_iter().cycle() {
            if cursor >= raw_small.len() {
                break;
            }
            let end = (cursor + step).min(raw_small.len());
            acc.push_f32le_bytes(&raw_small[cursor..end]);
            cursor = end;
        }
        assert_eq!(acc.total_samples(), small.len() as u64);
        assert_eq!(acc.stride, 1);
        let got_small = acc.finish();
        assert_eq!(got_small.len(), expected_small.len());
        for (a, b) in got_small.iter().zip(&expected_small) {
            assert!((a - b).abs() < 1e-6, "got {a}, expected {b}");
        }

        // Case 2: large input (forces multiple compaction rounds) stays accurate and bounded.
        let mut large = vec![0.0_f32; 25_000];
        large.extend(std::iter::repeat_n(0.6_f32, 25_000));
        large.extend((0..50_000).map(|i| ((i as f32) * 0.05).sin() * 0.9));
        let expected_large = rms_peaks(&large, 20);
        let mut acc_large = RmsAccumulator::new(20);
        let raw_large: Vec<u8> = large.iter().flat_map(|s| s.to_le_bytes()).collect();
        for chunk in raw_large.chunks(65_536) {
            acc_large.push_f32le_bytes(chunk);
        }
        assert!(acc_large.stride > 1);
        assert!(acc_large.blocks.len() <= acc_large.max_blocks);
        let got_large = acc_large.finish();
        assert_eq!(got_large.len(), expected_large.len());
        for (i, (a, b)) in got_large.iter().zip(&expected_large).enumerate() {
            // Even at a razor-sharp 0.0 -> 0.6 step discontinuity, downsampled error stays tiny.
            let tol = if i == 4 || i == 5 { 0.025 } else { 1e-3 };
            assert!((a - b).abs() < tol, "bucket {i}: got {a}, expected {b}");
        }
    }

    #[test]
    fn streaming_accumulator_handles_empty_zero_buckets_and_non_finite() {
        assert!(RmsAccumulator::new(10).finish().is_empty());
        let mut z = RmsAccumulator::new(0);
        z.push_samples(&[0.5, 0.5]);
        assert!(z.finish().is_empty());

        let mut acc = RmsAccumulator::new(2);
        acc.push_samples(&[f32::NAN, f32::INFINITY, 0.5, 0.5]);
        let peaks = acc.finish();
        assert_eq!(peaks.len(), 2);
        assert!(peaks[0].is_finite() && peaks[0].abs() < 1e-6);
        assert!((peaks[1] - 0.5).abs() < 1e-6);
    }

    /// Writes `bytes` to a uniquely named temp file and returns its path.
    fn temp_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("zc-waveform-{tag}-{}.bin", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn file_key_is_stable_for_equal_files_and_changes_with_the_tail() {
        // Bigger than both spans, so the head and tail reads are separate.
        let a: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut changed = a.clone();
        *changed.last_mut().unwrap() ^= 0xff;
        let p1 = temp_file("same-1", &a);
        let p2 = temp_file("same-2", &a);
        let p3 = temp_file("tail", &changed);
        let k1 = file_key(&p1).unwrap();
        assert_eq!(k1, file_key(&p2).unwrap());
        assert_ne!(k1, file_key(&p3).unwrap());
        assert!(k1.starts_with(&format!("{:x}-", a.len())));
        for p in [p1, p2, p3] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn file_key_small_file_matches_double_hash_without_double_read() {
        let bytes = b"short-clip-contents";
        let path = temp_file("small", bytes);
        let key = file_key(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        // Verify exact compatibility with the original head+tail FNV-1a formula.
        let mut h = fnv1a(FNV_OFFSET, &(bytes.len() as u64).to_le_bytes());
        h = fnv1a(h, bytes);
        h = fnv1a(h, bytes);
        assert_eq!(key, format!("{:x}-{h:016x}", bytes.len()));
    }
}
