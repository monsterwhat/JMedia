-- 0015_season_metadata_cache.sql — per-season TMDb episode snapshots
-- (Models/Video/SeasonMetadataCache). Runs in every database file; the video
-- pool is used.

CREATE TABLE IF NOT EXISTS season_metadata_cache (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    tmdb_id         INTEGER,
    season_number   INTEGER,
    payload_json    TEXT,
    episode_count   INTEGER,
    last_air_date   TEXT,
    next_air_date   TEXT,
    show_status     TEXT,
    fetched_at      TEXT,
    next_check_at   TEXT,
    complete        INTEGER NOT NULL DEFAULT 0,
    manual_complete INTEGER NOT NULL DEFAULT 0
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_season_cache_key
    ON season_metadata_cache (tmdb_id, season_number);
CREATE INDEX IF NOT EXISTS idx_season_cache_next_check
    ON season_metadata_cache (next_check_at);
