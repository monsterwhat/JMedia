-- 0002_settings_auth.sql — settings database: users, sessions, profiles, settings.
-- Ports Java entities: Models/Settings/{User,Session,Profile,Settings}.java

CREATE TABLE IF NOT EXISTS app_user (
    id                     INTEGER PRIMARY KEY AUTOINCREMENT,
    username               TEXT NOT NULL UNIQUE,
    password_hash          TEXT,
    group_name             TEXT,
    last_login_at          TEXT,
    announced_at           TEXT,
    must_change_password   INTEGER
);

CREATE TABLE IF NOT EXISTS session (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id     TEXT NOT NULL UNIQUE,
    user_id        TEXT,
    username       TEXT,
    ip_address     TEXT,
    user_agent     TEXT,
    created_at     TEXT,
    last_activity  TEXT,
    active         INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_session_last_activity ON session (last_activity);

CREATE TABLE IF NOT EXISTS profile (
    id                          INTEGER PRIMARY KEY AUTOINCREMENT,
    name                        TEXT NOT NULL UNIQUE,
    is_main_profile             INTEGER NOT NULL DEFAULT 0,
    sidebar_position            TEXT DEFAULT 'left',
    hls_streaming               INTEGER NOT NULL DEFAULT 0,
    user_id                     INTEGER,
    hidden_playlist_ids_json    TEXT
);
CREATE INDEX IF NOT EXISTS idx_profile_user_id ON profile (user_id);

CREATE TABLE IF NOT EXISTS settings (
    id                         INTEGER PRIMARY KEY AUTOINCREMENT,
    active_profile_ids_json    TEXT,
    first_time_setup           INTEGER
);
