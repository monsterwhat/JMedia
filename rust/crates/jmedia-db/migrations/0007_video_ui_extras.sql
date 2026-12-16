-- UI support tables used by the video suggestion and media request fragments
-- (port of `Models/Video/VideoSuggestion` and `Models/Video/MediaRequest`).

CREATE TABLE IF NOT EXISTS video_suggestion (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id INTEGER,
    content    TEXT,
    created_at TEXT
);

CREATE TABLE IF NOT EXISTS media_request (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    token        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    title        TEXT NOT NULL,
    release_year INTEGER,
    poster_url   TEXT,
    media_type   TEXT,
    tmdb_id      INTEGER,
    requested_by TEXT,
    created_at   TEXT NOT NULL,
    status       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_request_status ON media_request (status);
