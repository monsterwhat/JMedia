-- 0019_weekly_import.sql — keyless weekly auto-import scheduler state.
-- One config row, one run per ISO week, and per-candidate outcome rows.

CREATE TABLE IF NOT EXISTS weekly_import_config (
    id              INTEGER PRIMARY KEY CHECK (id = 1),
    enabled         INTEGER NOT NULL DEFAULT 1,
    weekly_count    INTEGER NOT NULL DEFAULT 10,
    randomize_count INTEGER NOT NULL DEFAULT 0,
    schedule_day    INTEGER NOT NULL DEFAULT 1, -- ISO weekday: 1 = Monday .. 7 = Sunday
    schedule_hour   INTEGER NOT NULL DEFAULT 3,
    schedule_minute INTEGER NOT NULL DEFAULT 0,
    catch_up        INTEGER NOT NULL DEFAULT 1,
    updated_at      TEXT
);

INSERT OR IGNORE INTO weekly_import_config (id) VALUES (1);

CREATE TABLE IF NOT EXISTS weekly_import_run (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    week_key       TEXT NOT NULL UNIQUE,
    status         TEXT NOT NULL DEFAULT 'deferred',
    trigger_source TEXT NOT NULL DEFAULT 'scheduled',
    target_count   INTEGER NOT NULL,
    imported_count INTEGER NOT NULL DEFAULT 0,
    failed_count   INTEGER NOT NULL DEFAULT 0,
    attempts       INTEGER NOT NULL DEFAULT 0,
    message        TEXT,
    created_at     TEXT NOT NULL,
    started_at     TEXT,
    finished_at    TEXT,
    next_retry_at  TEXT,
    updated_at     TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_weekly_import_run_status ON weekly_import_run (status);

CREATE TABLE IF NOT EXISTS weekly_import_item (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id           INTEGER NOT NULL REFERENCES weekly_import_run (id) ON DELETE CASCADE,
    position         INTEGER NOT NULL,
    artist           TEXT NOT NULL,
    title            TEXT NOT NULL,
    query            TEXT NOT NULL,
    deezer_track_id  TEXT,
    status           TEXT NOT NULL,
    song_id          INTEGER,
    error            TEXT,
    created_at       TEXT NOT NULL,
    finished_at      TEXT
);

CREATE INDEX IF NOT EXISTS idx_weekly_import_item_run ON weekly_import_item (run_id);
