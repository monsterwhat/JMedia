-- IPTV / live TV tables (Models: M3uPlaylist, LiveChannel, LiveGroupCategory, EpgEntry).
CREATE TABLE IF NOT EXISTS m3u_playlist (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id     INTEGER,
    url            TEXT,
    name           TEXT,
    type           TEXT,
    channel_count  INTEGER DEFAULT 0,
    last_refreshed TEXT,
    is_active      INTEGER DEFAULT 1,
    created_at     TEXT
);
CREATE INDEX IF NOT EXISTS idx_m3u_profile ON m3u_playlist (profile_id);

CREATE TABLE IF NOT EXISTS live_channel (
    id                       INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id               INTEGER,
    playlist_id              INTEGER,
    name                     TEXT,
    stream_url               TEXT,
    logo_url                 TEXT,
    group_title              TEXT,
    group_titles             TEXT,
    catchup_type             TEXT,
    catchup_source           TEXT,
    catchup_days             INTEGER,
    catchup_correction_hours REAL,
    tvg_id                   TEXT,
    tvg_name                 TEXT,
    country                  TEXT,
    channel_number           INTEGER,
    is_favorite              INTEGER DEFAULT 0,
    is_radio                 INTEGER DEFAULT 0,
    stream_status            TEXT,
    last_checked             TEXT,
    last_watched             TEXT,
    created_at               TEXT
);
CREATE INDEX IF NOT EXISTS idx_livechannel_profile ON live_channel (profile_id);
CREATE INDEX IF NOT EXISTS idx_livechannel_group ON live_channel (group_title);
CREATE INDEX IF NOT EXISTS idx_livechannel_playlist ON live_channel (playlist_id);

CREATE TABLE IF NOT EXISTS live_group_category (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    group_key   TEXT NOT NULL UNIQUE,
    category_id INTEGER NOT NULL UNIQUE,
    created_at  TEXT
);
CREATE INDEX IF NOT EXISTS idx_livegroup_key ON live_group_category (group_key);
CREATE INDEX IF NOT EXISTS idx_livegroup_category ON live_group_category (category_id);

CREATE TABLE IF NOT EXISTS epg_entry (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    epg_channel_id TEXT,
    title          TEXT,
    description    TEXT,
    icon           TEXT,
    start_time     TEXT,
    end_time       TEXT,
    language       TEXT,
    episode        TEXT,
    category       TEXT,
    catchup_id     TEXT,
    imported_at    TEXT
);
CREATE INDEX IF NOT EXISTS idx_epg_channel ON epg_entry (epg_channel_id);
CREATE INDEX IF NOT EXISTS idx_epg_start ON epg_entry (start_time);
CREATE INDEX IF NOT EXISTS idx_epg_end ON epg_entry (end_time);
CREATE INDEX IF NOT EXISTS idx_epg_channel_start ON epg_entry (epg_channel_id, start_time);
