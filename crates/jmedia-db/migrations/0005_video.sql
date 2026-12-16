-- 0005_video.sql — video library entities (Models/Video/*).
-- Element collections (genres, cast, ...) are stored as JSON TEXT columns.

CREATE TABLE IF NOT EXISTS series (
    id                        INTEGER PRIMARY KEY AUTOINCREMENT,
    logo_path                 TEXT,
    poster_path               TEXT,
    backdrop_path             TEXT,
    hero_path                 TEXT,
    fanart_path               TEXT,
    still_path                TEXT,
    title                     TEXT NOT NULL,
    description               TEXT,
    tagline                   TEXT,
    overview                  TEXT,
    genres_json               TEXT,
    directors_json            TEXT,
    writers_json              TEXT,
    cast_json                 TEXT,
    production_companies_json TEXT,
    networks_json             TEXT,
    imdb_rating               REAL,
    tmdb_rating               REAL,
    metacritic_rating         REAL,
    vote_count                INTEGER,
    popularity_score          REAL,
    release_year              INTEGER,
    runtime_mins              INTEGER,
    mpaa_rating               TEXT,
    status                    TEXT,
    original_language         TEXT,
    production_countries      TEXT,
    release_date              TEXT,
    trailer_url               TEXT,
    parents_guide             TEXT,
    season_episode_counts     TEXT,
    absolute_season_lengths   TEXT,
    force_absolute_numbering  INTEGER,
    imdb_id                   TEXT,
    tmdb_id                   INTEGER,
    tvdb_id                   INTEGER,
    budget                    INTEGER,
    revenue                   INTEGER,
    collection_name           TEXT,
    franchise_name            TEXT,
    akas_json                 TEXT,
    keywords_json             TEXT
);
CREATE INDEX IF NOT EXISTS idx_series_title ON series (title);
CREATE INDEX IF NOT EXISTS idx_series_imdb_id ON series (imdb_id);
CREATE INDEX IF NOT EXISTS idx_series_tmdb_id ON series (tmdb_id);

CREATE TABLE IF NOT EXISTS video (
    id                              INTEGER PRIMARY KEY AUTOINCREMENT,
    path                            TEXT,
    filename                        TEXT,
    type                            TEXT,
    series_id                       INTEGER,
    content_type                    TEXT,
    season_suffix                   TEXT,
    title                           TEXT,
    series_title                    TEXT,
    episode_title                   TEXT,
    season_number                   INTEGER,
    season_name                     TEXT,
    episode_number                  INTEGER,
    folder                          TEXT,
    release_year                    INTEGER,
    description                     TEXT,
    tagline                         TEXT,
    overview                        TEXT,
    imdb_rating                     REAL DEFAULT 0.0,
    tmdb_rating                     REAL DEFAULT 0.0,
    metacritic_rating               REAL,
    awards                          TEXT,
    user_rating                     REAL DEFAULT 0.0,
    mpaa_rating                     TEXT,
    vote_count                      INTEGER DEFAULT 0,
    popularity_score                REAL DEFAULT 0.0,
    genres_json                     TEXT,
    directors_json                  TEXT,
    writers_json                    TEXT,
    cast_json                       TEXT,
    production_companies_json       TEXT,
    networks_json                   TEXT,
    runtime_mins                    INTEGER,
    budget                          INTEGER,
    revenue                         INTEGER,
    status                          TEXT,
    original_language               TEXT,
    production_countries            TEXT,
    release_date                    TEXT,
    trailer_url                     TEXT,
    parents_guide                   TEXT,
    akas_json                       TEXT,
    keywords_json                   TEXT,
    imdb_id                         TEXT,
    tmdb_id                         TEXT,
    tvdb_id                         TEXT,
    collection_name                 TEXT,
    franchise_name                  TEXT,
    collection_order                INTEGER,
    resolution                      TEXT,
    display_resolution              TEXT,
    video_codec                     TEXT,
    video_profile                   TEXT,
    bitrate                         INTEGER DEFAULT 0,
    frame_rate                      INTEGER DEFAULT 0,
    aspect_ratio                    REAL DEFAULT 0.0,
    release_group                   TEXT,
    source                          TEXT,
    confidence_score                REAL DEFAULT 0.0,
    audio_codec                     TEXT,
    audio_profile                   TEXT,
    audio_channels                  INTEGER DEFAULT 0,
    primary_audio_language          TEXT,
    audio_bitrate                   INTEGER DEFAULT 0,
    container                       TEXT,
    format                          TEXT,
    duration                        INTEGER DEFAULT 0,
    size                            INTEGER DEFAULT 0,
    file_size                       INTEGER DEFAULT 0,
    media_hash                      TEXT,
    quality                         TEXT,
    last_modified                   INTEGER DEFAULT 0,
    thumbnail_path                  TEXT,
    poster_path                     TEXT,
    backdrop_path                   TEXT,
    fanart_path                     TEXT,
    logo_path                       TEXT,
    hero_path                       TEXT,
    still_path                      TEXT,
    default_subtitle_track_id       INTEGER,
    preferred_subtitle_language     TEXT,
    has_subtitles                   INTEGER DEFAULT 0,
    auto_select_subtitles           INTEGER DEFAULT 0,
    default_audio_track_id          INTEGER,
    preferred_audio_language        TEXT,
    has_multiple_audio_track        INTEGER DEFAULT 0,
    date_added                      TEXT,
    last_watched                    TEXT,
    date_modified                   TEXT,
    favorite                        INTEGER DEFAULT 0,
    favorited_at                    TEXT,
    user_rating_stars               INTEGER DEFAULT 0,
    user_rating_date                TEXT,
    user_notes                      TEXT,
    play_count                      INTEGER DEFAULT 0,
    average_playback_speed          REAL DEFAULT 1.0,
    skip_intro_enabled              INTEGER DEFAULT 0,
    autoplay_next                   INTEGER DEFAULT 0,
    intro_start                     REAL,
    intro_end                       REAL,
    outro_start                     REAL,
    outro_end                       REAL,
    recap_start                     REAL,
    recap_end                       REAL,
    show_imdb_id                    TEXT,
    is_active                       INTEGER DEFAULT 1,
    series_title_manually_edited    INTEGER DEFAULT 0,
    title_manually_edited           INTEGER DEFAULT 0,
    season_manually_edited          INTEGER DEFAULT 0,
    episode_manually_edited         INTEGER DEFAULT 0,
    metadata_ignored                INTEGER DEFAULT 0,
    enrichment_status               TEXT DEFAULT 'NOT_ATTEMPTED'
);
CREATE INDEX IF NOT EXISTS idx_video_type ON video (type);
CREATE INDEX IF NOT EXISTS idx_video_title ON video (title);
CREATE INDEX IF NOT EXISTS idx_video_series_title ON video (series_title);
CREATE INDEX IF NOT EXISTS idx_video_series_id ON video (series_id);
CREATE INDEX IF NOT EXISTS idx_video_content_type ON video (content_type);
CREATE INDEX IF NOT EXISTS idx_video_path ON video (path);

CREATE TABLE IF NOT EXISTS media_file (
    id                        INTEGER PRIMARY KEY AUTOINCREMENT,
    path                      TEXT,
    size                      INTEGER NOT NULL DEFAULT 0,
    last_modified             INTEGER NOT NULL DEFAULT 0,
    media_hash                TEXT,
    type                      TEXT,
    duration_seconds          INTEGER NOT NULL DEFAULT 0,
    width                     INTEGER NOT NULL DEFAULT 0,
    height                    INTEGER NOT NULL DEFAULT 0,
    video_codec               TEXT,
    audio_codec               TEXT,
    container_format          TEXT,
    bitrate                   INTEGER NOT NULL DEFAULT 0,
    frame_rate                REAL NOT NULL DEFAULT 0,
    pixel_format              TEXT,
    audio_channels            INTEGER NOT NULL DEFAULT 0,
    audio_language            TEXT,
    subtitle_languages        TEXT,
    aspect_ratio              TEXT,
    has_multiple_audio_tracks INTEGER NOT NULL DEFAULT 0,
    has_embedded_subtitles    INTEGER NOT NULL DEFAULT 0,
    release_group             TEXT,
    source                    TEXT
);
CREATE INDEX IF NOT EXISTS idx_media_file_path ON media_file (path);
CREATE INDEX IF NOT EXISTS idx_media_file_hash ON media_file (media_hash);

CREATE TABLE IF NOT EXISTS video_history (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    media_file_id INTEGER REFERENCES media_file (id) ON DELETE CASCADE,
    profile_id    INTEGER,
    played_at     TEXT
);
CREATE INDEX IF NOT EXISTS idx_video_history_profile ON video_history (profile_id, played_at);
CREATE INDEX IF NOT EXISTS idx_video_history_mf ON video_history (media_file_id);

CREATE TABLE IF NOT EXISTS video_progress (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id     INTEGER NOT NULL,
    video_id       INTEGER NOT NULL REFERENCES video (id) ON DELETE CASCADE,
    current_time   REAL NOT NULL DEFAULT 0,
    watch_progress REAL DEFAULT 0.0,
    watched        INTEGER NOT NULL DEFAULT 0,
    last_updated   TEXT,
    favorite       INTEGER NOT NULL DEFAULT 0,
    favorited_at   TEXT,
    UNIQUE (profile_id, video_id)
);
CREATE INDEX IF NOT EXISTS idx_video_progress_video ON video_progress (video_id);

CREATE TABLE IF NOT EXISTS profile_session_state (
    id                       INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id               INTEGER UNIQUE,
    current_video_id         INTEGER,
    playing                  INTEGER NOT NULL DEFAULT 0,
    volume                   REAL NOT NULL DEFAULT 1.0,
    cue_json                 TEXT NOT NULL DEFAULT '[]',
    cue_index                INTEGER NOT NULL DEFAULT 0,
    current_time             REAL NOT NULL DEFAULT 0,
    last_videos_json         TEXT NOT NULL DEFAULT '[]',
    original_cue_json        TEXT NOT NULL DEFAULT '[]',
    repeat_mode              TEXT NOT NULL DEFAULT 'OFF',
    collection_id            INTEGER,
    preferred_audio_language TEXT,
    default_audio_track_id   INTEGER,
    desktop_player_open      INTEGER NOT NULL DEFAULT 0,
    last_update_time         INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS subtitle_track (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    video_id              INTEGER REFERENCES video (id) ON DELETE CASCADE,
    filename              TEXT,
    full_path             TEXT,
    format                TEXT,
    encoding              TEXT,
    file_size             INTEGER,
    language_code         TEXT,
    language_name         TEXT,
    display_name          TEXT,
    is_forced             INTEGER NOT NULL DEFAULT 0,
    is_sdh                INTEGER NOT NULL DEFAULT 0,
    is_default            INTEGER NOT NULL DEFAULT 0,
    is_embedded           INTEGER NOT NULL DEFAULT 0,
    is_manual             INTEGER DEFAULT 0,
    styling_data          TEXT,
    track_index           INTEGER,
    codec                 TEXT,
    user_preference_order INTEGER,
    is_ai_generated       INTEGER DEFAULT 0,
    is_active             INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_subtitle_track_video ON subtitle_track (video_id);

CREATE TABLE IF NOT EXISTS audio_track (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    video_id      INTEGER REFERENCES video (id) ON DELETE CASCADE,
    filename      TEXT,
    full_path     TEXT,
    format        TEXT,
    language_code TEXT,
    language_name TEXT,
    display_name  TEXT,
    is_default    INTEGER NOT NULL DEFAULT 0,
    is_embedded   INTEGER NOT NULL DEFAULT 0,
    track_index   INTEGER,
    codec         TEXT,
    channels      INTEGER,
    bitrate       INTEGER,
    sample_rate   INTEGER,
    title         TEXT,
    is_active     INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_audio_track_video ON audio_track (video_id);

CREATE TABLE IF NOT EXISTS genre (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    name            TEXT,
    slug            TEXT,
    description     TEXT,
    color           TEXT,
    icon            TEXT,
    sort_order      INTEGER,
    is_active       INTEGER NOT NULL DEFAULT 1,
    parent_genre_id INTEGER
);
CREATE TABLE IF NOT EXISTS video_genres (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    video_id    INTEGER,
    genre_id    INTEGER,
    relevance   REAL DEFAULT 1.0,
    order_index INTEGER DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_video_genres_video ON video_genres (video_id);
CREATE INDEX IF NOT EXISTS idx_video_genres_genre ON video_genres (genre_id);

CREATE TABLE IF NOT EXISTS media_collection (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id     INTEGER,
    is_public      INTEGER DEFAULT 0,
    name           TEXT,
    description    TEXT,
    sort_order     INTEGER NOT NULL DEFAULT 0,
    created_date   TEXT,
    cover_video_id INTEGER
);
CREATE TABLE IF NOT EXISTS collection_entry (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    collection_id     INTEGER REFERENCES media_collection (id) ON DELETE CASCADE,
    video_id          INTEGER,
    external_video_id INTEGER,
    series_id         INTEGER,
    order_index       INTEGER NOT NULL DEFAULT 0,
    notes             TEXT
);
CREATE TABLE IF NOT EXISTS collection_watch_progress (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id       INTEGER,
    collection_id    INTEGER,
    last_video_id    INTEGER,
    last_entry_index INTEGER NOT NULL DEFAULT 0,
    total_entries    INTEGER NOT NULL DEFAULT 0,
    completed_entries INTEGER NOT NULL DEFAULT 0,
    progress         REAL NOT NULL DEFAULT 0,
    last_updated     TEXT
);
