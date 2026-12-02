-- ZeroClip metadata, schema v2.
-- Multi-track waveform cache with LRU timestamp and missing query indexes.

CREATE TABLE waveform_cache_v2 (
    file_hash        TEXT    NOT NULL,
    track            INTEGER NOT NULL DEFAULT 0,
    buckets          INTEGER NOT NULL,
    peaks            BLOB    NOT NULL,  -- little-endian f32 per bucket
    last_accessed_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (file_hash, track, buckets)
);

INSERT INTO waveform_cache_v2 (file_hash, track, buckets, peaks, last_accessed_at)
SELECT file_hash, 0, buckets, peaks, 0
FROM waveform_cache;

DROP TABLE waveform_cache;
ALTER TABLE waveform_cache_v2 RENAME TO waveform_cache;

CREATE INDEX idx_waveform_cache_lru ON waveform_cache (last_accessed_at ASC);
CREATE INDEX idx_clips_source_clip ON clips (source_clip);
CREATE INDEX idx_clips_game_exe ON clips (game_exe COLLATE NOCASE);
CREATE INDEX idx_uploads_status ON uploads (status);
