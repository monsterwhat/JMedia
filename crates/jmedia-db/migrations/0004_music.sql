-- 0004_music.sql — music library entities (Models/Music/*).
-- Runs in every database file (migrations are shared); the music repositories only
-- read/write these tables through the music pool.

CREATE TABLE IF NOT EXISTS album (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    name          TEXT NOT NULL,
    artist        TEXT NOT NULL DEFAULT '',
    name_key      TEXT NOT NULL,
    artist_key    TEXT NOT NULL DEFAULT '',
    artwork_path  TEXT,
    release_date  TEXT,
    UNIQUE (name_key, artist_key)
);
CREATE INDEX IF NOT EXISTS idx_album_name_key ON album (name_key);
CREATE INDEX IF NOT EXISTS idx_album_artist_key ON album (artist_key);

CREATE TABLE IF NOT EXISTS artist (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    name      TEXT NOT NULL,
    name_key  TEXT NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS idx_artist_name_key ON artist (name_key);

CREATE TABLE IF NOT EXISTS song (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    title             TEXT,
    artist            TEXT,
    album             TEXT,
    album_artist      TEXT,
    track_number      INTEGER NOT NULL DEFAULT 0,
    disc_number       INTEGER NOT NULL DEFAULT 0,
    date              TEXT,
    release_date      TEXT,
    genre             TEXT,
    lyrics            TEXT,
    explicit          INTEGER NOT NULL DEFAULT 0,
    bpm               INTEGER NOT NULL DEFAULT 0,
    duration_seconds  INTEGER NOT NULL DEFAULT 0,
    musical_key       TEXT,
    key_scale         TEXT,
    gain_db           REAL,
    energy            REAL,
    path              TEXT,
    date_added        TEXT,
    updated_at        TEXT,
    size              INTEGER,
    last_modified     INTEGER,
    musicbrainz_id    TEXT,
    artwork_path      TEXT,
    album_id          INTEGER,
    artist_id         INTEGER
);
CREATE INDEX IF NOT EXISTS idx_song_path ON song (path);
CREATE INDEX IF NOT EXISTS idx_song_album_id ON song (album_id);
CREATE INDEX IF NOT EXISTS idx_song_artist_id ON song (artist_id);

CREATE TABLE IF NOT EXISTS song_genres (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    song_id     INTEGER NOT NULL REFERENCES song (id) ON DELETE CASCADE,
    genre_key   TEXT NOT NULL,
    genre_name  TEXT NOT NULL,
    sort_order  INTEGER NOT NULL DEFAULT 0,
    UNIQUE (song_id, genre_key)
);
CREATE INDEX IF NOT EXISTS idx_song_genres_key ON song_genres (genre_key);
CREATE INDEX IF NOT EXISTS idx_song_genres_name ON song_genres (genre_name);

CREATE TABLE IF NOT EXISTS song_analysis (
    id                     INTEGER PRIMARY KEY AUTOINCREMENT,
    song_id                INTEGER UNIQUE REFERENCES song (id) ON DELETE CASCADE,
    beat_times_json        BLOB,
    segment_features_json  BLOB,
    similar_beats_json     BLOB,
    beat_metadata_json     BLOB,
    beat_count             INTEGER,
    average_bpm            REAL,
    analysis_timestamp     INTEGER,
    status                 TEXT NOT NULL DEFAULT 'PENDING',
    error_message          TEXT
);

CREATE TABLE IF NOT EXISTS song_enrichment (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    cache_key        TEXT NOT NULL UNIQUE,
    musicbrainz_id   TEXT,
    artist           TEXT,
    title            TEXT,
    album            TEXT,
    genre            TEXT,
    release_date     TEXT,
    bpm              INTEGER NOT NULL DEFAULT 0,
    artwork_path     TEXT,
    artwork_source   TEXT,
    enriched_at      TEXT,
    updated_at       TEXT
);

CREATE TABLE IF NOT EXISTS playlist (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    name           TEXT,
    description    TEXT,
    original_link  TEXT,
    profile_id     INTEGER,
    is_global      INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS playlist_song (
    playlist_id  INTEGER NOT NULL REFERENCES playlist (id) ON DELETE CASCADE,
    song_id      INTEGER NOT NULL REFERENCES song (id) ON DELETE CASCADE,
    PRIMARY KEY (playlist_id, song_id)
);
CREATE INDEX IF NOT EXISTS idx_playlist_song_song ON playlist_song (song_id);

CREATE TABLE IF NOT EXISTS playback_state (
    id                              INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id                      INTEGER UNIQUE,
    playing                         INTEGER NOT NULL DEFAULT 0,
    current_song_id                 INTEGER,
    current_playlist_id             INTEGER,
    song_name                       TEXT,
    artist_name                     TEXT,
    current_time                    REAL NOT NULL DEFAULT 0,
    server_time                     INTEGER NOT NULL DEFAULT 0,
    duration                        REAL NOT NULL DEFAULT 0,
    volume                          REAL NOT NULL DEFAULT 0.8,
    shuffle_mode                    TEXT NOT NULL DEFAULT 'OFF',
    last_update_time                INTEGER NOT NULL DEFAULT 0,
    cue_json                        TEXT NOT NULL DEFAULT '[]',
    cue_index                       INTEGER NOT NULL DEFAULT -1,
    last_songs_json                 TEXT NOT NULL DEFAULT '[]',
    original_cue_json               TEXT NOT NULL DEFAULT '[]',
    repeat_mode                     TEXT NOT NULL DEFAULT 'OFF',
    crossfade_duration              INTEGER NOT NULL DEFAULT 0,
    dj_mode_active                  INTEGER NOT NULL DEFAULT 0,
    original_crossfade_duration     INTEGER NOT NULL DEFAULT 0,
    dj_genre_pool_json              TEXT NOT NULL DEFAULT '[]',
    dj_songs_per_genre              INTEGER NOT NULL DEFAULT 0,
    dj_crossfade_override           INTEGER NOT NULL DEFAULT -1,
    dj_strictness                   TEXT NOT NULL DEFAULT 'MEDIUM',
    dj_bpm_min                      INTEGER NOT NULL DEFAULT 0,
    dj_bpm_max                      INTEGER NOT NULL DEFAULT 0,
    dj_max_consecutive_by_artist    INTEGER NOT NULL DEFAULT 0,
    dj_skips_before_genre_change    INTEGER NOT NULL DEFAULT 1,
    dj_year_min                     INTEGER NOT NULL DEFAULT 0,
    dj_year_max                     INTEGER NOT NULL DEFAULT 0,
    dj_next_song_id                 INTEGER,
    dj_entry_time                   REAL,
    dj_exit_time                    REAL,
    dj_transition_planned           INTEGER,
    dj_transition_confidence        REAL,
    dj_transition_crossfade         INTEGER,
    dj_transition_rate              REAL,
    dj_transition_reason            TEXT
);

CREATE TABLE IF NOT EXISTS playback_history (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    song_id     INTEGER REFERENCES song (id) ON DELETE CASCADE,
    profile_id  INTEGER,
    played_at   TEXT
);
CREATE INDEX IF NOT EXISTS idx_playback_history_profile ON playback_history (profile_id, played_at);
CREATE INDEX IF NOT EXISTS idx_playback_history_song ON playback_history (song_id);
