-- Subtitle preference tables (port of `Models/Video/UserSubtitlePreferences`
-- and `Models/Video/UserPerVideoSubtitlePreference`).

CREATE TABLE IF NOT EXISTS user_subtitle_preferences (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id                 INTEGER,
    preferred_language      TEXT,
    enable_auto_selection   INTEGER NOT NULL DEFAULT 1,
    prefer_forced_subtitles INTEGER NOT NULL DEFAULT 0,
    prefer_sdh_subtitles    INTEGER NOT NULL DEFAULT 0,
    subtitle_style          TEXT DEFAULT 'default',
    subtitle_appearance     TEXT
);
CREATE INDEX IF NOT EXISTS idx_user_subtitle_prefs_user ON user_subtitle_preferences (user_id);

CREATE TABLE IF NOT EXISTS user_per_video_subtitle_preferences (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id  INTEGER,
    video_id INTEGER,
    track_id INTEGER
);
CREATE INDEX IF NOT EXISTS idx_user_per_video_sub_pref_user_video
    ON user_per_video_subtitle_preferences (user_id, video_id);
