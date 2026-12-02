//! Streaming waveform loading and multi-track SQLite LRU caching.
//!
//! Decodes run sequentially on a single dedicated background worker thread so GPUI's background
//! executor pool is never starved when opening multi-track clips, and each track streams through
//! [`Ffmpeg::track_waveform`] (~64 KiB chunks) instead of buffering the entire PCM track in RAM.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use gpui::Context;
use zc_editor::ffmpeg::Ffmpeg;
use zc_editor::waveform::file_key;
use zc_store::Store;

use super::EditorView;

/// Peaks stored per waveform, and the sample rate they are computed from.
pub(super) const BUCKETS: usize = 1_000;
const SAMPLE_RATE: u32 = 8_000;

/// Maximum waveform cache rows kept in SQLite before least-recently-used eviction runs.
const WAVEFORM_CACHE_MAX_ENTRIES: usize = 512;
/// Prune SQLite every N cache writes so maintenance cost stays negligible while size stays bounded.
const PRUNE_EVERY_WRITES: usize = 16;

/// [`EditorView::generation`], readable off the UI thread so queued or in-flight waveform jobs
/// belonging to an older project abort immediately without starving the new project.
static PROJECT: AtomicU64 = AtomicU64::new(0);

/// Records the active project generation for off-thread waveform cancellation.
pub(super) fn set_project_generation(generation: u64) {
    PROJECT.store(generation, Ordering::Release);
}

struct WaveformJob {
    ffmpeg: Ffmpeg,
    store: Option<Arc<Mutex<Store>>>,
    path: PathBuf,
    track: usize,
    generation: u64,
    reply: async_channel::Sender<Option<Vec<f32>>>,
}

/// Returns the channel to the single dedicated waveform worker thread, spawning it lazily once.
fn worker_tx() -> Option<&'static Sender<WaveformJob>> {
    static WORKER: OnceLock<Option<Sender<WaveformJob>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<WaveformJob>();
            match std::thread::Builder::new().name("zc-waveform".into()).spawn(move || {
                while let Ok(job) = rx.recv() {
                    let peaks = compute_waveform(
                        &job.ffmpeg,
                        job.store.as_deref(),
                        &job.path,
                        job.track,
                        job.generation,
                    );
                    let _ = job.reply.send_blocking(peaks);
                }
            }) {
                Ok(_) => Some(tx),
                Err(error) => {
                    tracing::warn!(%error, "could not spawn waveform worker thread");
                    None
                }
            }
        })
        .as_ref()
}

/// Reads cached waveform peaks for `(key, track, buckets)` from SQLite, holding the store lock
/// only for the query.
fn read_cached(
    store: Option<&Mutex<Store>>,
    key: &str,
    track: usize,
    buckets: usize,
) -> Option<Vec<f32>> {
    let store = store?;
    let guard = store.lock().ok()?;
    match guard.waveform_for_track(key, track, buckets) {
        Ok(peaks) => peaks,
        Err(error) => {
            tracing::debug!(%error, track, "waveform: cache lookup failed");
            None
        }
    }
}

/// Writes `peaks` for `(key, track)` to SQLite and periodically prunes least-recently-used rows.
fn write_cached(
    store: Option<&Mutex<Store>>,
    key: &str,
    track: usize,
    peaks: &[f32],
    max_entries: usize,
    prune_now: bool,
) {
    let Some(store) = store else { return };
    let Ok(guard) = store.lock() else { return };
    if let Err(error) = guard.put_waveform_for_track(key, track, peaks) {
        tracing::debug!(%error, track, "waveform: couldn't cache");
        return;
    }
    if prune_now && let Err(error) = guard.prune_waveforms(max_entries) {
        tracing::debug!(%error, "waveform: couldn't prune cache");
    }
}

/// Loads track `track`'s waveform from SQLite cache or streams it via [`Ffmpeg::track_waveform`].
/// The store lock is never held while ffmpeg runs.
fn compute_waveform(
    ffmpeg: &Ffmpeg,
    store: Option<&Mutex<Store>>,
    path: &Path,
    track: usize,
    generation: u64,
) -> Option<Vec<f32>> {
    if PROJECT.load(Ordering::Acquire) != generation {
        return None;
    }
    let key = match file_key(path) {
        Ok(key) => key,
        Err(error) => {
            tracing::debug!(%error, "waveform: couldn't key the file");
            return None;
        }
    };
    if let Some(peaks) = read_cached(store, &key, track, BUCKETS) {
        tracing::debug!(track, "waveform cache hit");
        return Some(peaks);
    }
    if PROJECT.load(Ordering::Acquire) != generation {
        return None;
    }
    // Killed mid-decode once the project is emptied, so the next clip's waveforms don't wait.
    let stale = || PROJECT.load(Ordering::Acquire) != generation;
    let peaks = match ffmpeg.track_waveform(path, track, SAMPLE_RATE, BUCKETS, &stale) {
        Ok(peaks) => peaks,
        Err(error) => {
            tracing::debug!(%error, track, "waveform: no usable audio");
            return None;
        }
    };
    if PROJECT.load(Ordering::Acquire) != generation {
        return None;
    }
    static CACHE_WRITES: AtomicUsize = AtomicUsize::new(0);
    let write_num = CACHE_WRITES.fetch_add(1, Ordering::Relaxed);
    let prune_now = write_num.is_multiple_of(PRUNE_EVERY_WRITES);
    write_cached(store, &key, track, &peaks, WAVEFORM_CACHE_MAX_ENTRIES, prune_now);
    Some(peaks)
}

impl EditorView {
    /// Queues a streaming waveform load for `source`'s audio `track` on the dedicated worker
    /// thread without blocking GPUI's background executor pool.
    pub(super) fn spawn_waveform(
        &mut self,
        generation: u64,
        ffmpeg: &Ffmpeg,
        source: usize,
        track: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.sources.get(source).map(|s| s.path.clone()) else { return };
        let Some(tx) = worker_tx() else { return };
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        if tx
            .send(WaveformJob {
                ffmpeg: ffmpeg.clone(),
                store: self.store.clone(),
                path,
                track,
                generation,
                reply: reply_tx,
            })
            .is_err()
        {
            tracing::warn!("waveform worker channel closed");
            return;
        }
        cx.spawn(async move |this, cx| {
            let peaks = reply_rx.recv().await.ok().flatten();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_store(name: &str) -> (PathBuf, Mutex<Store>) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("zc-editor-waveforms-{name}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("meta.db")).unwrap();
        (dir, Mutex::new(store))
    }

    #[test]
    fn multitrack_cache_roundtrips_and_prunes_oldest_entries() {
        let (dir, store) = scratch_store("multitrack");
        let peaks_0 = vec![0.1_f32; 8];
        let peaks_1 = vec![0.4_f32; 8];
        let peaks_2 = vec![0.8_f32; 8];

        write_cached(Some(&store), "clip-a", 0, &peaks_0, 2, false);
        write_cached(Some(&store), "clip-a", 1, &peaks_1, 2, false);
        // Track 1 is cached independently of Track 0.
        assert_eq!(read_cached(Some(&store), "clip-a", 0, 8), Some(peaks_0.clone()));
        assert_eq!(read_cached(Some(&store), "clip-a", 1, 8), Some(peaks_1.clone()));
        assert_eq!(read_cached(Some(&store), "clip-a", 2, 8), None);

        // Accessing track 0 bumps its LRU timestamp ahead of track 1, then writing track 2 with
        // max_entries=2 + prune_now=true evicts track 1 (Wait: track 1 was read AFTER track 0 above,
        // so track 0 is oldest and evicted!).
        write_cached(Some(&store), "clip-a", 2, &peaks_2, 2, true);
        assert_eq!(read_cached(Some(&store), "clip-a", 0, 8), None);
        assert_eq!(read_cached(Some(&store), "clip-a", 1, 8), Some(peaks_1));
        assert_eq!(read_cached(Some(&store), "clip-a", 2, 8), Some(peaks_2));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
