//! Persistence layer for the `song_enrichment` cache (port of
//! `Services/SongEnrichmentService.java` + the delayed startup backfill
//! `SongEnrichmentBackfill.java`). The cache is keyed by normalized
//! `"artist :: title"` and survives song deletion / library clears.

use std::collections::HashSet;

use chrono::Local;
use jmedia_db::music_repo::{self, SongRow};
use sqlx::{FromRow, SqlitePool};
use tracing::{error, info, warn};

const BACKFILL_BATCH_SIZE: i64 = 200;
const BACKFILL_MARKER_KEY: &str = "__jmedia_backfill_complete__";

fn now_local() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%.f").to_string()
}

#[derive(Debug, Clone, FromRow)]
struct SongEnrichmentRow {
    cache_key: String,
    musicbrainz_id: Option<String>,
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    release_date: Option<String>,
    bpm: i64,
    artwork_path: Option<String>,
    artwork_source: Option<String>,
    enriched_at: Option<String>,
    updated_at: Option<String>,
}

const SELECT_ENRICHMENT: &str = "SELECT cache_key, musicbrainz_id, artist, title, album, genre, release_date, bpm, \
    artwork_path, artwork_source, enriched_at, updated_at FROM song_enrichment";

fn is_sentinel(normalized: &str) -> bool {
    matches!(
        normalized,
        "unknown"
            | "unknown artist"
            | "unknown title"
            | "unknown album"
            | "unknown genre"
            | "various artists"
    )
}

fn normalize_part(value: Option<&str>) -> Option<String> {
    let value = value?;
    let normalized = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if normalized.is_empty() || is_sentinel(&normalized) {
        None
    } else {
        Some(normalized)
    }
}

/// `SongEnrichmentService.cacheKey`: normalized `"artist :: title"` or `None`
/// when either side is blank or an `"Unknown *"` sentinel.
pub fn cache_key(artist: Option<&str>, title: Option<&str>) -> Option<String> {
    let artist = normalize_part(artist)?;
    let title = normalize_part(title)?;
    Some(format!("{artist} :: {title}"))
}

fn is_missing(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(v) => {
            let trimmed = v.trim();
            trimmed.is_empty() || is_sentinel(&trimmed.to_lowercase())
        }
    }
}

fn has_enrichment_data(song: &SongRow) -> bool {
    song.musicbrainz_id.is_some()
        || song.has_artwork()
        || song
            .genre
            .as_deref()
            .map(|g| !g.trim().is_empty() && g != "Unknown Genre")
            .unwrap_or(false)
        || song.bpm > 0
        || song
            .release_date
            .as_deref()
            .map(|d| !d.trim().is_empty())
            .unwrap_or(false)
        || song
            .album
            .as_deref()
            .map(|a| !a.trim().is_empty() && a != "Unknown Album")
            .unwrap_or(false)
}

async fn find_by_key(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<SongEnrichmentRow>, sqlx::Error> {
    sqlx::query_as::<_, SongEnrichmentRow>(sqlx::AssertSqlSafe(format!(
        "{SELECT_ENRICHMENT} WHERE cache_key = ?1 LIMIT 1"
    )))
    .bind(key)
    .fetch_optional(pool)
    .await
}

/// Upsert the enrichment cache from the song's current state. Partial fields are
/// merged over an existing row and sentinel/blank values are never cached.
pub async fn save_song_enrichment(pool: &SqlitePool, song: &SongRow) -> Result<(), sqlx::Error> {
    let Some(key) = cache_key(song.artist.as_deref(), song.title.as_deref()) else {
        return Ok(());
    };
    let mut merged = match find_by_key(pool, &key).await? {
        Some(row) => row,
        None => SongEnrichmentRow {
            cache_key: key.clone(),
            musicbrainz_id: None,
            artist: None,
            title: None,
            album: None,
            genre: None,
            release_date: None,
            bpm: 0,
            artwork_path: None,
            artwork_source: None,
            enriched_at: None,
            updated_at: None,
        },
    };
    if let Some(value) = &song.musicbrainz_id {
        merged.musicbrainz_id = Some(value.clone());
    }
    if let Some(value) = &song.artist {
        merged.artist = Some(value.clone());
    }
    if let Some(value) = &song.title {
        merged.title = Some(value.clone());
    }
    if let Some(value) = &song.album
        && value != "Unknown Album"
    {
        merged.album = Some(value.clone());
    }
    if let Some(value) = &song.genre
        && value != "Unknown Genre"
    {
        merged.genre = Some(value.clone());
    }
    if let Some(value) = &song.release_date
        && !value.trim().is_empty()
    {
        merged.release_date = Some(value.clone());
    }
    if song.bpm > 0 {
        merged.bpm = song.bpm;
    }
    if song.has_artwork() {
        merged.artwork_path = song.artwork_path.clone();
        if merged.artwork_source.is_none() {
            merged.artwork_source = Some("enrichment".to_string());
        }
    }
    let now = now_local();
    if merged.enriched_at.is_none() {
        merged.enriched_at = Some(now.clone());
    }
    merged.updated_at = Some(now);

    sqlx::query(
        "INSERT INTO song_enrichment (cache_key, musicbrainz_id, artist, title, album, genre, release_date, bpm, \
         artwork_path, artwork_source, enriched_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
         ON CONFLICT (cache_key) DO UPDATE SET musicbrainz_id = excluded.musicbrainz_id, artist = excluded.artist, \
         title = excluded.title, album = excluded.album, genre = excluded.genre, release_date = excluded.release_date, \
         bpm = excluded.bpm, artwork_path = excluded.artwork_path, artwork_source = excluded.artwork_source, \
         enriched_at = excluded.enriched_at, updated_at = excluded.updated_at",
    )
    .bind(&merged.cache_key)
    .bind(&merged.musicbrainz_id)
    .bind(&merged.artist)
    .bind(&merged.title)
    .bind(&merged.album)
    .bind(&merged.genre)
    .bind(&merged.release_date)
    .bind(merged.bpm)
    .bind(&merged.artwork_path)
    .bind(&merged.artwork_source)
    .bind(&merged.enriched_at)
    .bind(&merged.updated_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fill missing song fields from the cache. Returns true when at least one field
/// was touched (file tags always win over cached data).
pub async fn apply_song_enrichment(
    pool: &SqlitePool,
    song: &mut SongRow,
) -> Result<bool, sqlx::Error> {
    let Some(key) = cache_key(song.artist.as_deref(), song.title.as_deref()) else {
        return Ok(false);
    };
    let mut entry = find_by_key(pool, &key).await?;
    if entry.is_none()
        && let Some(mbid) = song.musicbrainz_id.as_deref()
    {
        entry = sqlx::query_as::<_, SongEnrichmentRow>(sqlx::AssertSqlSafe(format!(
            "{SELECT_ENRICHMENT} WHERE musicbrainz_id = ?1 LIMIT 1"
        )))
        .bind(mbid)
        .fetch_optional(pool)
        .await?;
    }
    let Some(entry) = entry else {
        return Ok(false);
    };
    let mut applied = false;
    if is_missing(song.artist.as_deref()) {
        song.artist = entry.artist.clone();
        applied = true;
    }
    if is_missing(song.title.as_deref()) {
        song.title = entry.title.clone();
        applied = true;
    }
    if is_missing(song.album.as_deref()) {
        song.album = entry.album.clone();
        applied = true;
    }
    if is_missing(song.genre.as_deref()) {
        song.genre = entry.genre.clone();
        applied = true;
    }
    if is_missing(song.release_date.as_deref()) {
        song.release_date = entry.release_date.clone();
        applied = true;
    }
    if song.bpm <= 0 {
        song.bpm = entry.bpm;
        applied = true;
    }
    if is_missing(song.musicbrainz_id.as_deref()) {
        song.musicbrainz_id = entry.musicbrainz_id.clone();
        applied = true;
    }
    if !song.has_artwork() && entry.artwork_path.is_some() {
        song.artwork_path = entry.artwork_path.clone();
        applied = true;
    }
    Ok(applied)
}

pub async fn delete_orphan_enrichments(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    let rows: Vec<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT artist, title FROM song")
            .fetch_all(pool)
            .await?;
    let mut live_keys: HashSet<String> = HashSet::new();
    for (artist, title) in rows {
        if let Some(key) = cache_key(artist.as_deref(), title.as_deref()) {
            live_keys.insert(key);
        }
    }
    live_keys.insert(BACKFILL_MARKER_KEY.to_string());
    let all: Vec<(Option<String>, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT cache_key, artist, title FROM song_enrichment")
            .fetch_all(pool)
            .await?;
    let total = all.len();
    let mut removed = 0i64;
    for (key, artist, title) in all {
        let Some(key) = key else {
            continue;
        };
        if !live_keys.contains(&key) {
            info!(
                "[OrphanEnrichment] Removing enrichment for: {} / {}",
                artist.unwrap_or_default(),
                title.unwrap_or_default()
            );
            sqlx::query("DELETE FROM song_enrichment WHERE cache_key = ?1")
                .bind(&key)
                .execute(pool)
                .await?;
            removed += 1;
        }
    }
    if removed > 0 {
        info!(
            "[OrphanEnrichment] Removed {} orphan enrichment rows (out of {} total)",
            removed, total
        );
    } else {
        info!(
            "[OrphanEnrichment] All {} enrichment rows have matching songs - nothing to remove",
            total
        );
    }
    Ok(removed)
}

async fn is_backfill_complete(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM song_enrichment WHERE cache_key = ?1")
            .bind(BACKFILL_MARKER_KEY)
            .fetch_one(pool)
            .await?;
    Ok(count > 0)
}

pub async fn mark_backfill_complete(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    if is_backfill_complete(pool).await? {
        return Ok(());
    }
    let now = now_local();
    sqlx::query("INSERT OR IGNORE INTO song_enrichment (cache_key, updated_at) VALUES (?1, ?2)")
        .bind(BACKFILL_MARKER_KEY)
        .bind(&now)
        .execute(pool)
        .await?;
    Ok(())
}

/// Migrates existing enriched Song rows into the cache (idempotent, batched,
/// crash-resumable via the marker row).
pub async fn backfill_from_library(pool: &SqlitePool) {
    match backfill_inner(pool).await {
        Ok(()) => {}
        Err(e) => error!(
            "SongEnrichment backfill failed (non-fatal, app continues): {}",
            e
        ),
    }
}

async fn backfill_inner(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    if is_backfill_complete(pool).await? {
        info!("SongEnrichment backfill skipped - already completed");
        return Ok(());
    }
    info!("SongEnrichment backfill: scanning library for existing enrichment data...");
    let mut last_id = 0i64;
    let mut total_batches = 0i64;
    loop {
        let batch = music_repo::list_songs_after_id(pool, last_id, BACKFILL_BATCH_SIZE).await?;
        if batch.is_empty() {
            break;
        }
        let mut max_id = last_id;
        for song in &batch {
            max_id = max_id.max(song.id);
            if has_enrichment_data(song)
                && let Err(e) = save_song_enrichment(pool, song).await
            {
                warn!(
                    "SongEnrichment backfill: failed to cache song {}: {}",
                    song.id, e
                );
            }
        }
        if max_id <= last_id {
            break;
        }
        last_id = max_id;
        total_batches += 1;
    }
    mark_backfill_complete(pool).await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM song_enrichment")
        .fetch_one(pool)
        .await?;
    info!(
        "SongEnrichment backfill complete - processed {} batches, cache now has {} rows",
        total_batches, count
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_normalizes_and_rejects_sentinels() {
        assert_eq!(
            cache_key(Some("  Daft   Punk "), Some("Get   Lucky")).as_deref(),
            Some("daft punk :: get lucky")
        );
        assert_eq!(cache_key(Some("Unknown Artist"), Some("Song")), None);
        assert_eq!(cache_key(Some("Artist"), Some("Unknown Title")), None);
        assert_eq!(cache_key(Some("Various Artists"), Some("Song")), None);
        assert_eq!(cache_key(Some(""), Some("Song")), None);
        assert_eq!(cache_key(None, Some("Song")), None);
    }

    #[test]
    fn missing_field_rules() {
        assert!(is_missing(None));
        assert!(is_missing(Some("")));
        assert!(is_missing(Some("   ")));
        assert!(is_missing(Some("unknown album")));
        assert!(is_missing(Some("Various Artists")));
        assert!(!is_missing(Some("Real Album")));
    }
}
