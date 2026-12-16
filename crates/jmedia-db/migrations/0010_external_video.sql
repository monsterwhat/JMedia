-- External streaming links (Models/Video/ExternalVideo.java): direct URLs
-- (HLS, DASH, mp4, ...) played through the external proxy.
CREATE TABLE IF NOT EXISTS external_video (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id       INTEGER,
    url              TEXT,
    alternative_urls TEXT,
    title            TEXT,
    source_type      TEXT,
    current_time     REAL NOT NULL DEFAULT 0,
    watch_progress   REAL DEFAULT 0.0,
    watched          INTEGER NOT NULL DEFAULT 0,
    last_updated     TEXT,
    series_title     TEXT,
    season_number    INTEGER,
    episode_number   INTEGER,
    episode_title    TEXT,
    entry_type       TEXT
);

CREATE INDEX IF NOT EXISTS idx_external_profile ON external_video (profile_id);
CREATE INDEX IF NOT EXISTS idx_external_updated ON external_video (profile_id, last_updated);
CREATE INDEX IF NOT EXISTS idx_external_series ON external_video (series_title);
CREATE INDEX IF NOT EXISTS idx_external_entrytype ON external_video (entry_type);
