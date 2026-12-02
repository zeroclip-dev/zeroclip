//! # zc-store — the metadata store
//!
//! An embedded SQLite database (via `rusqlite` with the `bundled` feature, added
//! in Phase 4) holding everything that isn't a video file:
//!
//! - clips and their keyframe positions (snap points for the editor);
//! - game profiles, once they outgrow the settings file;
//! - the encoder capability probe, re-run only on GPU or driver change;
//! - waveform peaks keyed by file hash, so reopening a clip is instant;
//! - uploads and their verification state.
//!
//! The schema is in `migrations/`. Never edit a migration that has shipped; add
//! the next numbered file instead.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use zc_core::Hns;
use zc_core::media::Codec;

/// Schema migrations, in order: `(name, SQL)`.
pub const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../migrations/0001_init.sql")),
    (
        "0002_waveform_lru_and_indexes",
        include_str!("../migrations/0002_waveform_lru_and_indexes.sql"),
    ),
];

/// How a clip came to exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClipKind {
    /// Saved from the DVR buffer.
    Dvr,
    /// Manual start/stop recording.
    Manual,
    /// Automatic session recording.
    Session,
    /// Produced by the editor (trim, stitch, remux).
    Export,
}

/// A row of the `clips` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipRecord {
    /// Row id.
    pub id: i64,
    /// File on disk.
    pub path: PathBuf,
    /// Origin.
    pub kind: ClipKind,
    /// Creation time, Unix seconds.
    pub created_at: i64,
    /// Length.
    pub duration: Hns,
    /// File size.
    pub size_bytes: u64,
    /// Video codec.
    pub codec: Codec,
    /// Frame size, pixels.
    pub size: (u32, u32),
    /// Frame rate.
    pub fps: u32,
    /// Game that had focus when it was recorded.
    pub game_exe: Option<String>,
}

/// Store failures.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// SQLite refused an operation (I/O, a corrupt file, a bad statement).
    #[error("metadata store: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The file was written by a newer ZeroClip. This build does not know its schema.
    #[error(
        "the metadata database is from a newer ZeroClip (schema v{found}; this build knows v{known})"
    )]
    TooNew {
        /// Version stored in the file.
        found: u32,
        /// Newest version this build knows.
        known: u32,
    },
    /// The database failed a post-open integrity or configuration check.
    #[error("metadata store integrity check failed: {0}")]
    Corrupt(String),
}

/// Monotonic access tick (microseconds since Unix epoch, bumped by at least 1 per call) so
/// LRU ordering in `waveform_cache` is deterministic even within the same millisecond.
fn next_access_tick() -> i64 {
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_micros()).ok())
        .unwrap_or(1)
        .max(1);
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev.saturating_add(1));
        match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(observed) => prev = observed,
        }
    }
}

/// The metadata database.
///
/// `rusqlite::Connection` is `Send` but not `Sync`. Share one store between threads as
/// `Arc<Mutex<Store>>`. The store is never on the capture or audio hot path, so a lock is fine.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (or creates) the database at `path` and applies pending migrations.
    ///
    /// The connection uses WAL mode with `synchronous = NORMAL`, waits up to 5 s on a busy
    /// database, runs pending migrations before enabling foreign keys (so table-rebuilding
    /// migrations never trigger unintended cascades), verifies `PRAGMA foreign_key_check`,
    /// and then enforces `PRAGMA foreign_keys = ON`.
    ///
    /// # Errors
    /// SQLite errors, a database from a newer ZeroClip, or failed integrity/WAL checks.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        // Switching a brand-new database to WAL mode concurrently across connections can return
        // an immediate `SQLITE_BUSY` without waiting on `busy_timeout`; retry briefly on busy.
        let journal_mode = retry_on_busy(Duration::from_secs(5), || {
            let mut mode = String::new();
            // journal_mode returns a row, so plain pragma_update fails with "Execute returned results".
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| {
                mode = r.get::<_, String>(0)?;
                Ok(())
            })?;
            Ok(mode)
        })?;
        if !journal_mode.eq_ignore_ascii_case("wal") && !journal_mode.eq_ignore_ascii_case("memory")
        {
            return Err(StoreError::Corrupt(format!(
                "expected WAL journal mode, got {journal_mode}"
            )));
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Keep foreign keys off while migrations run (SQLite requires this for table rebuilds),
        // then verify referential integrity and enable enforcement for normal operations.
        conn.pragma_update(None, "foreign_keys", false)?;
        migrate(&mut conn)?;
        check_foreign_keys(&conn)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok(Self { conn })
    }

    /// The schema version stored in the file (`PRAGMA user_version`).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn schema_version(&self) -> Result<u32, StoreError> {
        Ok(self.conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// The cached waveform peaks for track 0 of the file keyed `key`
    /// (`zc_editor::waveform::file_key`), if they were stored with exactly `buckets` buckets.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn waveform(&self, key: &str, buckets: usize) -> Result<Option<Vec<f32>>, StoreError> {
        self.waveform_for_track(key, 0, buckets)
    }

    /// The cached waveform peaks for audio `track` (0-based) of the file keyed `key`, if stored
    /// with exactly `buckets` valid finite floats. Updates the row's LRU timestamp on a hit.
    ///
    /// Returns `Ok(None)` on a miss or if the stored blob length or float values are corrupted.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn waveform_for_track(
        &self,
        key: &str,
        track: usize,
        buckets: usize,
    ) -> Result<Option<Vec<f32>>, StoreError> {
        let Some(expected_len) = buckets.checked_mul(4) else {
            return Ok(None);
        };
        let (Ok(track_i64), Ok(buckets_i64)) = (i64::try_from(track), i64::try_from(buckets))
        else {
            return Ok(None);
        };
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT peaks FROM waveform_cache WHERE file_hash = ?1 AND track = ?2 AND buckets = ?3",
                (key, track_i64, buckets_i64),
                |r| r.get(0),
            )
            .optional()?;
        let Some(b) = blob else {
            return Ok(None);
        };
        if b.len() != expected_len {
            return Ok(None);
        }
        let mut peaks = Vec::with_capacity(buckets);
        for chunk in b.chunks_exact(4) {
            let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if !value.is_finite() {
                return Ok(None);
            }
            peaks.push(value);
        }
        let now = next_access_tick();
        self.conn.execute(
            "UPDATE waveform_cache SET last_accessed_at = ?1 WHERE file_hash = ?2 AND track = ?3 AND buckets = ?4",
            (now, key, track_i64, buckets_i64),
        )?;
        Ok(Some(peaks))
    }

    /// Stores (or replaces) the track-0 waveform peaks of the file keyed `key`, replacing any
    /// previous track-0 bucket count for that file.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn put_waveform(&self, key: &str, peaks: &[f32]) -> Result<(), StoreError> {
        let buckets = i64::try_from(peaks.len()).unwrap_or(i64::MAX);
        self.conn.execute(
            "DELETE FROM waveform_cache WHERE file_hash = ?1 AND track = 0 AND buckets != ?2",
            (key, buckets),
        )?;
        self.put_waveform_for_track(key, 0, peaks)
    }

    /// Stores (or replaces) the waveform peaks for audio `track` (0-based) of the file keyed
    /// `key` at resolution `peaks.len()`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn put_waveform_for_track(
        &self,
        key: &str,
        track: usize,
        peaks: &[f32],
    ) -> Result<(), StoreError> {
        let mut blob = Vec::with_capacity(peaks.len().saturating_mul(4));
        for &p in peaks {
            blob.extend_from_slice(&p.to_le_bytes());
        }
        let track_i64 = i64::try_from(track).unwrap_or(i64::MAX);
        let buckets = i64::try_from(peaks.len()).unwrap_or(i64::MAX);
        let now = next_access_tick();
        self.conn.execute(
            "INSERT OR REPLACE INTO waveform_cache (file_hash, track, buckets, peaks, last_accessed_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            (key, track_i64, buckets, blob, now),
        )?;
        Ok(())
    }

    /// Evicts the least-recently-accessed cached waveforms so at most `max_entries` remain.
    /// Returns the number of rows deleted.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn prune_waveforms(&self, max_entries: usize) -> Result<usize, StoreError> {
        let keep = i64::try_from(max_entries).unwrap_or(i64::MAX);
        let deleted = self.conn.execute(
            "DELETE FROM waveform_cache
             WHERE rowid NOT IN (
                 SELECT rowid FROM waveform_cache
                 ORDER BY last_accessed_at DESC, rowid DESC
                 LIMIT ?1
             )",
            (keep,),
        )?;
        Ok(deleted)
    }
}

/// Retries `op` on `SQLITE_BUSY` / `SQLITE_LOCKED` up to `limit` for operations (such as
/// concurrent WAL mode initialization) where SQLite returns busy immediately instead of waiting.
fn retry_on_busy<T>(
    limit: Duration,
    mut op: impl FnMut() -> Result<T, rusqlite::Error>,
) -> Result<T, rusqlite::Error> {
    let started = std::time::Instant::now();
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err)
                if matches!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) && started.elapsed() < limit =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Runs `PRAGMA foreign_key_check` and fails if any row violates a foreign key constraint.
fn check_foreign_keys(conn: &Connection) -> Result<(), StoreError> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        let table: String = row.get(0)?;
        let rowid: Option<i64> = row.get(1)?;
        let parent: String = row.get(2)?;
        return Err(StoreError::Corrupt(format!(
            "foreign key violation in table '{table}' (rowid {rowid:?}) referencing '{parent}'"
        )));
    }
    Ok(())
}

/// Applies every migration past the file's `user_version`, one `IMMEDIATE` transaction per
/// migration.
///
/// Re-reading `user_version` inside an `IMMEDIATE` write transaction serializes concurrent
/// `Store::open` calls so two processes or threads never race on the same DDL. A migration and
/// its version bump commit together, so a crash never leaves a half-applied schema.
fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let known = u32::try_from(MIGRATIONS.len()).unwrap_or(u32::MAX);
    let initial: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if initial > known {
        return Err(StoreError::TooNew { found: initial, known });
    }
    if initial == known {
        return Ok(());
    }
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if found > known {
            return Err(StoreError::TooNew { found, known });
        }
        let Some((_name, sql)) = MIGRATIONS.get(found as usize) else {
            return Ok(());
        };
        tx.execute_batch(sql)?;
        let version = found.saturating_add(1);
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Deref;
    use std::sync::atomic::AtomicU64;

    use super::*;

    /// Temporary test database directory that cleans itself up on drop.
    struct ScratchDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl Deref for ScratchDb {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.path
        }
    }

    impl Drop for ScratchDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn migrations_are_numbered_and_non_empty() {
        for (i, (name, sql)) in MIGRATIONS.iter().enumerate() {
            assert!(name.starts_with(&format!("{:04}_", i + 1)), "{name}");
            assert!(sql.contains("CREATE TABLE"), "{name} is empty");
        }
    }

    /// A fresh database path for one test (the directory is removed automatically on drop).
    fn scratch_db(name: &str) -> ScratchDb {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("zeroclip-store-{name}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metadata.db");
        ScratchDb { dir, path }
    }

    #[test]
    fn store_open_applies_every_migration() {
        let path = scratch_db("every-migration");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), u32::try_from(MIGRATIONS.len()).unwrap());
        let tables: i64 = store
            .conn
            .query_row("SELECT count(*) FROM sqlite_master WHERE name = 'clips'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tables, 1);
        for index in [
            "idx_waveform_cache_lru",
            "idx_clips_source_clip",
            "idx_clips_game_exe",
            "idx_uploads_status",
        ] {
            let found: i64 = store
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "missing index {index}");
        }
    }

    #[test]
    fn store_reopen_is_idempotent() {
        let path = scratch_db("reopen");
        let first = Store::open(&path).unwrap().schema_version().unwrap();
        let second = Store::open(&path).unwrap().schema_version().unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn store_refuses_a_newer_schema() {
        let path = scratch_db("newer");
        drop(Store::open(&path).unwrap());
        let raw = Connection::open(&*path).unwrap();
        raw.pragma_update(None, "user_version", 99).unwrap();
        drop(raw);
        let err = Store::open(&path).unwrap_err();
        assert!(matches!(err, StoreError::TooNew { found: 99, .. }), "{err}");
    }

    #[test]
    fn store_enables_foreign_keys_and_synchronous_normal() {
        let path = scratch_db("foreign-keys");
        let store = Store::open(&path).unwrap();
        let on: i64 = store.conn.pragma_query_value(None, "foreign_keys", |r| r.get(0)).unwrap();
        assert_eq!(on, 1);
        // PRAGMA synchronous = NORMAL is represented as 1 in SQLite.
        let sync: i64 = store.conn.pragma_query_value(None, "synchronous", |r| r.get(0)).unwrap();
        assert_eq!(sync, 1);
    }

    #[test]
    fn store_rejects_database_with_foreign_key_violation() {
        let path = scratch_db("fk-violation");
        drop(Store::open(&path).unwrap());
        // Insert a dangling upload row with foreign keys disabled to simulate corruption.
        let raw = Connection::open(&*path).unwrap();
        raw.pragma_update(None, "foreign_keys", false).unwrap();
        raw.execute(
            "INSERT INTO uploads (clip_id, destination, status, created_at) VALUES (9999, 'discord', 'queued', 0)",
            [],
        )
        .unwrap();
        drop(raw);
        let err = Store::open(&path).unwrap_err();
        assert!(matches!(err, StoreError::Corrupt(_)), "{err:?}");
    }

    #[test]
    fn migration_v1_to_v2_preserves_existing_waveforms() {
        let path = scratch_db("v1-to-v2");
        let raw = Connection::open(&*path).unwrap();
        raw.execute_batch(MIGRATIONS[0].1).unwrap();
        raw.pragma_update(None, "user_version", 1).unwrap();
        let blob: Vec<u8> = [0.1_f32, 0.5, 0.9].iter().flat_map(|v| v.to_le_bytes()).collect();
        raw.execute(
            "INSERT INTO waveform_cache (file_hash, buckets, peaks) VALUES ('legacy', 3, ?1)",
            [blob],
        )
        .unwrap();
        drop(raw);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), u32::try_from(MIGRATIONS.len()).unwrap());
        assert_eq!(store.waveform("legacy", 3).unwrap(), Some(vec![0.1, 0.5, 0.9]));
    }

    #[test]
    fn concurrent_store_open_serializes_migrations() {
        let path = scratch_db("concurrent-migrate");
        let db_path = path.to_path_buf();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let p = db_path.clone();
                let b = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    let store = Store::open(&p)?;
                    store.schema_version()
                })
            })
            .collect();
        for h in handles {
            let version = h.join().unwrap().unwrap();
            assert_eq!(version, u32::try_from(MIGRATIONS.len()).unwrap());
        }
    }

    #[test]
    fn waveform_round_trips_and_misses_cleanly() {
        let path = scratch_db("waveform");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.waveform("k", 3).unwrap(), None);
        store.put_waveform("k", &[0.0, 0.5, 1.0]).unwrap();
        assert_eq!(store.waveform("k", 3).unwrap(), Some(vec![0.0, 0.5, 1.0]));
        // A different bucket count is a different waveform.
        assert_eq!(store.waveform("k", 4).unwrap(), None);
        assert_eq!(store.waveform("other", 3).unwrap(), None);
        // Replacing keeps one row per file.
        store.put_waveform("k", &[0.25; 4]).unwrap();
        assert_eq!(store.waveform("k", 4).unwrap(), Some(vec![0.25; 4]));
        assert_eq!(store.waveform("k", 3).unwrap(), None);
    }

    #[test]
    fn waveform_for_track_stores_multiple_tracks_independently() {
        let path = scratch_db("waveform-tracks");
        let store = Store::open(&path).unwrap();
        store.put_waveform_for_track("clip-1", 0, &[0.1, 0.2]).unwrap();
        store.put_waveform_for_track("clip-1", 1, &[0.8, 0.9]).unwrap();
        store.put_waveform_for_track("clip-1", 2, &[0.3, 0.4, 0.5]).unwrap();

        assert_eq!(store.waveform("clip-1", 2).unwrap(), Some(vec![0.1, 0.2]));
        assert_eq!(store.waveform_for_track("clip-1", 1, 2).unwrap(), Some(vec![0.8, 0.9]));
        assert_eq!(store.waveform_for_track("clip-1", 2, 3).unwrap(), Some(vec![0.3, 0.4, 0.5]));
        assert_eq!(store.waveform_for_track("clip-1", 3, 2).unwrap(), None);
    }

    #[test]
    fn prune_waveforms_evicts_least_recently_used_entries() {
        let path = scratch_db("waveform-lru");
        let store = Store::open(&path).unwrap();
        store.put_waveform_for_track("a", 0, &[0.1]).unwrap();
        store.put_waveform_for_track("b", 0, &[0.2]).unwrap();
        store.put_waveform_for_track("c", 0, &[0.3]).unwrap();
        // Touch "a" so "b" becomes the least recently accessed entry.
        assert_eq!(store.waveform_for_track("a", 0, 1).unwrap(), Some(vec![0.1]));

        let deleted = store.prune_waveforms(2).unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(store.waveform_for_track("b", 0, 1).unwrap(), None);
        assert_eq!(store.waveform_for_track("a", 0, 1).unwrap(), Some(vec![0.1]));
        assert_eq!(store.waveform_for_track("c", 0, 1).unwrap(), Some(vec![0.3]));

        let deleted_all = store.prune_waveforms(0).unwrap();
        assert_eq!(deleted_all, 2);
        assert_eq!(store.waveform_for_track("a", 0, 1).unwrap(), None);
    }

    #[test]
    fn waveform_rejects_corrupted_length_and_non_finite_floats() {
        let path = scratch_db("waveform-corrupt");
        let store = Store::open(&path).unwrap();
        // Wrong byte length (5 bytes instead of 2 * 4 = 8).
        store
            .conn
            .execute(
                "INSERT INTO waveform_cache (file_hash, track, buckets, peaks, last_accessed_at) VALUES ('badlen', 0, 2, ?1, 1)",
                [vec![0u8; 5]],
            )
            .unwrap();
        assert_eq!(store.waveform("badlen", 2).unwrap(), None);

        // NaN and Infinity inside valid-length blobs must be rejected.
        let nan_blob: Vec<u8> = [0.5_f32, f32::NAN].iter().flat_map(|v| v.to_le_bytes()).collect();
        store
            .conn
            .execute(
                "INSERT INTO waveform_cache (file_hash, track, buckets, peaks, last_accessed_at) VALUES ('nan', 0, 2, ?1, 1)",
                [nan_blob],
            )
            .unwrap();
        assert_eq!(store.waveform("nan", 2).unwrap(), None);

        let inf_blob: Vec<u8> =
            [0.5_f32, f32::INFINITY].iter().flat_map(|v| v.to_le_bytes()).collect();
        store
            .conn
            .execute(
                "INSERT INTO waveform_cache (file_hash, track, buckets, peaks, last_accessed_at) VALUES ('inf', 0, 2, ?1, 1)",
                [inf_blob],
            )
            .unwrap();
        assert_eq!(store.waveform("inf", 2).unwrap(), None);
    }
}
