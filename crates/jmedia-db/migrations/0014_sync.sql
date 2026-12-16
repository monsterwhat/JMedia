-- 0014_sync.sql — peer sync servers and sync logs (Models/Settings/SyncServer,
-- Models/Settings/SyncLog). Runs in every database file; the sync repositories
-- use the settings pool.

CREATE TABLE IF NOT EXISTS sync_server (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    name             TEXT NOT NULL,
    url              TEXT NOT NULL,
    api_key          TEXT NOT NULL,
    enabled          INTEGER NOT NULL DEFAULT 1,
    last_sync_at     TEXT,
    last_sync_status TEXT,
    last_sync_error  TEXT
);

CREATE TABLE IF NOT EXISTS sync_log (
    id                   INTEGER PRIMARY KEY AUTOINCREMENT,
    server_id            INTEGER REFERENCES sync_server (id) ON DELETE SET NULL,
    started_at           TEXT,
    completed_at         TEXT,
    status               TEXT,
    sync_type            TEXT DEFAULT 'ALL',
    limit_count          INTEGER NOT NULL DEFAULT 0,
    total_items          INTEGER NOT NULL DEFAULT 0,
    items_processed      INTEGER NOT NULL DEFAULT 0,
    songs_sent           INTEGER NOT NULL DEFAULT 0,
    songs_received       INTEGER NOT NULL DEFAULT 0,
    songs_updated        INTEGER NOT NULL DEFAULT 0,
    songs_created        INTEGER NOT NULL DEFAULT 0,
    videos_sent          INTEGER NOT NULL DEFAULT 0,
    videos_received      INTEGER NOT NULL DEFAULT 0,
    videos_updated       INTEGER NOT NULL DEFAULT 0,
    videos_created       INTEGER NOT NULL DEFAULT 0,
    collections_sent     INTEGER NOT NULL DEFAULT 0,
    collections_received INTEGER NOT NULL DEFAULT 0,
    playlists_sent       INTEGER NOT NULL DEFAULT 0,
    playlists_received   INTEGER NOT NULL DEFAULT 0,
    subtitles_sent       INTEGER NOT NULL DEFAULT 0,
    subtitles_received   INTEGER NOT NULL DEFAULT 0,
    synced_item_ids      TEXT,
    error_message        TEXT
);

CREATE INDEX IF NOT EXISTS idx_sync_log_server ON sync_log (server_id);
CREATE INDEX IF NOT EXISTS idx_sync_log_started ON sync_log (started_at);
