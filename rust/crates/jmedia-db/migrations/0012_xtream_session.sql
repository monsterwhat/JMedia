-- Xtream playback sessions (Models/Settings/XtreamSession.java).
CREATE TABLE IF NOT EXISTS xtream_session (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id       TEXT,
    user_id          TEXT,
    username         TEXT,
    type             TEXT,
    stream_id        INTEGER,
    ext              TEXT,
    ip_address       TEXT,
    user_agent       TEXT,
    title            TEXT,
    started_at       TEXT,
    ended_at         TEXT,
    duration_seconds INTEGER NOT NULL DEFAULT 0,
    end_reason       TEXT,
    active           INTEGER NOT NULL DEFAULT 1,
    last_activity    TEXT,
    reached_end      INTEGER
);
CREATE INDEX IF NOT EXISTS idx_xtream_session_session ON xtream_session (session_id);
CREATE INDEX IF NOT EXISTS idx_xtream_session_active ON xtream_session (active, username, type);
CREATE INDEX IF NOT EXISTS idx_xtream_session_started ON xtream_session (started_at);
