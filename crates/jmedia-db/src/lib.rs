//! Persistence layer for JMedia (Rust port).
//!
//! Port target: the 42 JPA entities + Hibernate/Panache repositories of the Java
//! backend. Three SQLite databases mirror the Java layout in `~/.jmedia/`:
//! `jmedia-settings`, `jmedia-music`, `jmedia-video`.

use std::path::Path;
use std::time::Duration;

// Migration 0017 adds the duration index used by music-scan duplicate lookup.
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

/// Settings-database repositories (users, sessions, profiles).
pub mod repo;

pub mod season_cache_repo;
/// Singleton `Settings` row repository.
pub mod settings_repo;
pub mod sync_repo;

/// Music library repositories (songs, albums, artists, genres, playlists).
pub mod music_repo;

/// QR pairing claims for TV clients (settings database).
pub mod pairing_repo;

/// External streaming video links (`external_video` table).
pub mod external_video_repo;

/// IPTV repositories: M3U playlists, live channels, group categories, EPG.
pub mod iptv_repo;

/// Xtream playback session repository (`xtream_session` table).
pub mod xtream_session_repo;

/// Media directory management repository (`media_directory` table).
pub mod media_directory_repo;

/// Playback state + playback history repositories.
pub mod playback_repo;

/// Weekly automatic music import config/runs/items (`weekly_import_*` tables).
pub mod weekly_import_repo;

/// Persisted video scan lifecycle + processed paths (`scan_state` table).
pub mod scan_state_repo;

/// Video library repositories (videos, series, media files, progress, session state).
pub mod video_repo;

/// Video optimization config/queue/history and storage inventory queries.
pub mod video_optimization_repo;

/// Which database a pool refers to (mirrors the three Quarkus datasources).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbKind {
    Settings,
    Music,
    Video,
}

impl DbKind {
    pub fn file_name(self) -> &'static str {
        match self {
            DbKind::Settings => "jmedia-settings.db",
            DbKind::Music => "jmedia-music.db",
            DbKind::Video => "jmedia-video.db",
        }
    }
}

/// Open (creating if needed) a SQLite database in WAL mode with sane async defaults.
pub async fn connect(path: &Path, max_connections: u32) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));

    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options)
        .await
}

/// Run embedded migrations for a pool.
pub async fn migrate(pool: &SqlitePool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("./migrations").run(pool).await
}
