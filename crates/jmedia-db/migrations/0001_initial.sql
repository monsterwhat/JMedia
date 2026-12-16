-- 0001_initial.sql — skeleton schema.
-- Replaced/expanded by the H2 -> SQLite schema translation (plan §5/§14.6):
-- 42 entities across jmedia-settings, jmedia-music, jmedia-video.

CREATE TABLE IF NOT EXISTS app_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT OR IGNORE INTO app_meta (key, value) VALUES ('schema_origin', 'jmedia-rust');
