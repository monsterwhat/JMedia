//! Peer sync persistence: servers, logs, counts and the database mutations
//! behind the sync exchange endpoint (`SyncServerService`, `SyncLog`,
//! `SyncExchangeService`, `SyncService` counters).

use serde_json::{Value, json};
use sqlx::{FromRow, SqlitePool};

use crate::music_repo::SongRow;
use crate::video_repo::{MediaCollectionRow, SubtitleTrackRow};

pub fn now_local_iso() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string()
}

// ---------------------------------------------------------------- sync servers

#[derive(Debug, Clone, FromRow)]
pub struct SyncServerRow {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub api_key: String,
    pub enabled: bool,
    pub last_sync_at: Option<String>,
    pub last_sync_status: Option<String>,
    pub last_sync_error: Option<String>,
}

impl SyncServerRow {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "url": self.url,
            "apiKey": self.api_key,
            "enabled": self.enabled,
            "lastSyncAt": self.last_sync_at,
            "lastSyncStatus": self.last_sync_status,
            "lastSyncError": self.last_sync_error,
        })
    }

    /// Nested `server` object on a sync log omits the API key
    /// (`@JsonIgnoreProperties("apiKey")` on `SyncLog.server`).
    pub fn to_json_without_key(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "url": self.url,
            "enabled": self.enabled,
            "lastSyncAt": self.last_sync_at,
            "lastSyncStatus": self.last_sync_status,
            "lastSyncError": self.last_sync_error,
        })
    }
}

const SERVER_COLS: &str =
    "id, name, url, api_key, enabled, last_sync_at, last_sync_status, last_sync_error";

pub async fn list_servers(pool: &SqlitePool) -> Result<Vec<SyncServerRow>, sqlx::Error> {
    sqlx::query_as::<_, SyncServerRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERVER_COLS} FROM sync_server ORDER BY id"
    )))
    .fetch_all(pool)
    .await
}

pub async fn list_enabled_servers(pool: &SqlitePool) -> Result<Vec<SyncServerRow>, sqlx::Error> {
    sqlx::query_as::<_, SyncServerRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERVER_COLS} FROM sync_server WHERE enabled = 1 ORDER BY id"
    )))
    .fetch_all(pool)
    .await
}

pub async fn find_server(pool: &SqlitePool, id: i64) -> Result<Option<SyncServerRow>, sqlx::Error> {
    sqlx::query_as::<_, SyncServerRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERVER_COLS} FROM sync_server WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn insert_server(
    pool: &SqlitePool,
    name: &str,
    url: &str,
    api_key: &str,
    enabled: bool,
) -> Result<SyncServerRow, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO sync_server (name, url, api_key, enabled) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(name)
    .bind(url)
    .bind(api_key)
    .bind(enabled)
    .execute(pool)
    .await?;
    let id = res.last_insert_rowid();
    find_server(pool, id).await?.ok_or(sqlx::Error::RowNotFound)
}

/// `SyncServerService.updateServer`: null inputs keep the stored value,
/// `enabled` always takes the incoming value (Java primitive default true).
pub async fn update_server(
    pool: &SqlitePool,
    id: i64,
    name: Option<&str>,
    url: Option<&str>,
    api_key: Option<&str>,
    enabled: bool,
) -> Result<Option<SyncServerRow>, sqlx::Error> {
    let Some(mut row) = find_server(pool, id).await? else {
        return Ok(None);
    };
    if let Some(name) = name {
        row.name = name.to_string();
    }
    if let Some(url) = url {
        row.url = url.to_string();
    }
    if let Some(api_key) = api_key {
        row.api_key = api_key.to_string();
    }
    row.enabled = enabled;
    sqlx::query(
        "UPDATE sync_server SET name = ?2, url = ?3, api_key = ?4, enabled = ?5 WHERE id = ?1",
    )
    .bind(row.id)
    .bind(&row.name)
    .bind(&row.url)
    .bind(&row.api_key)
    .bind(row.enabled)
    .execute(pool)
    .await?;
    Ok(Some(row))
}

pub async fn delete_server(pool: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM sync_server WHERE id = ?1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query("DELETE FROM sync_log WHERE server_id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sync_server WHERE id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

// ---------------------------------------------------------------- sync logs

#[derive(Debug, Clone, FromRow)]
pub struct SyncLogRow {
    pub id: i64,
    pub server_id: Option<i64>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub status: Option<String>,
    pub sync_type: Option<String>,
    pub limit_count: i64,
    pub total_items: i64,
    pub items_processed: i64,
    pub songs_sent: i64,
    pub songs_received: i64,
    pub songs_updated: i64,
    pub songs_created: i64,
    pub videos_sent: i64,
    pub videos_received: i64,
    pub videos_updated: i64,
    pub videos_created: i64,
    pub collections_sent: i64,
    pub collections_received: i64,
    pub playlists_sent: i64,
    pub playlists_received: i64,
    pub subtitles_sent: i64,
    pub subtitles_received: i64,
    pub synced_item_ids: Option<String>,
    pub error_message: Option<String>,
}

impl SyncLogRow {
    pub fn to_json(&self, server: Option<&SyncServerRow>) -> Value {
        json!({
            "id": self.id,
            "server": server.map(SyncServerRow::to_json_without_key).unwrap_or(Value::Null),
            "startedAt": self.started_at,
            "completedAt": self.completed_at,
            "status": self.status,
            "syncType": self.sync_type,
            "limitCount": self.limit_count,
            "totalItems": self.total_items,
            "itemsProcessed": self.items_processed,
            "songsSent": self.songs_sent,
            "songsReceived": self.songs_received,
            "songsUpdated": self.songs_updated,
            "songsCreated": self.songs_created,
            "videosSent": self.videos_sent,
            "videosReceived": self.videos_received,
            "videosUpdated": self.videos_updated,
            "videosCreated": self.videos_created,
            "collectionsSent": self.collections_sent,
            "collectionsReceived": self.collections_received,
            "playlistsSent": self.playlists_sent,
            "playlistsReceived": self.playlists_received,
            "subtitlesSent": self.subtitles_sent,
            "subtitlesReceived": self.subtitles_received,
            "syncedItemIds": self.synced_item_ids,
            "errorMessage": self.error_message,
        })
    }
}

const LOG_COLS: &str = "id, server_id, started_at, completed_at, status, sync_type, limit_count, \
    total_items, items_processed, songs_sent, songs_received, songs_updated, songs_created, \
    videos_sent, videos_received, videos_updated, videos_created, collections_sent, \
    collections_received, playlists_sent, playlists_received, subtitles_sent, subtitles_received, \
    synced_item_ids, error_message";

pub async fn last_sync_log(pool: &SqlitePool) -> Result<Option<SyncLogRow>, sqlx::Error> {
    sqlx::query_as::<_, SyncLogRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {LOG_COLS} FROM sync_log ORDER BY started_at DESC LIMIT 1"
    )))
    .fetch_optional(pool)
    .await
}

/// Latest log rows (newest `started_at` first) with their server JSON.
pub async fn list_sync_logs(pool: &SqlitePool, limit: i64) -> Result<Vec<Value>, sqlx::Error> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, SyncLogRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {LOG_COLS} FROM sync_log ORDER BY started_at DESC LIMIT ?1"
    )))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let server = match row.server_id {
            Some(id) => find_server(pool, id).await?,
            None => None,
        };
        out.push(row.to_json(server.as_ref()));
    }
    Ok(out)
}

// ---------------------------------------------------------------- outbound sync helpers

pub async fn insert_sync_log(
    pool: &SqlitePool,
    server_id: i64,
    started_at: &str,
    status: &str,
    sync_type: &str,
    limit_count: i64,
) -> Result<SyncLogRow, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO sync_log (server_id, started_at, status, sync_type, limit_count) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(server_id)
    .bind(started_at)
    .bind(status)
    .bind(sync_type)
    .bind(limit_count)
    .execute(pool)
    .await?;
    let id = res.last_insert_rowid();
    let row = sqlx::query_as::<_, SyncLogRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {LOG_COLS} FROM sync_log WHERE id = ?1"
    )))
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn update_sync_log(pool: &SqlitePool, row: &SyncLogRow) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE sync_log SET completed_at = ?2, status = ?3, sync_type = ?4, limit_count = ?5, \
         total_items = ?6, items_processed = ?7, songs_sent = ?8, songs_received = ?9, \
         songs_updated = ?10, songs_created = ?11, videos_sent = ?12, videos_received = ?13, \
         videos_updated = ?14, videos_created = ?15, collections_sent = ?16, \
         collections_received = ?17, playlists_sent = ?18, playlists_received = ?19, \
         subtitles_sent = ?20, subtitles_received = ?21, synced_item_ids = ?22, \
         error_message = ?23 WHERE id = ?1",
    )
    .bind(row.id)
    .bind(&row.completed_at)
    .bind(&row.status)
    .bind(&row.sync_type)
    .bind(row.limit_count)
    .bind(row.total_items)
    .bind(row.items_processed)
    .bind(row.songs_sent)
    .bind(row.songs_received)
    .bind(row.songs_updated)
    .bind(row.songs_created)
    .bind(row.videos_sent)
    .bind(row.videos_received)
    .bind(row.videos_updated)
    .bind(row.videos_created)
    .bind(row.collections_sent)
    .bind(row.collections_received)
    .bind(row.playlists_sent)
    .bind(row.playlists_received)
    .bind(row.subtitles_sent)
    .bind(row.subtitles_received)
    .bind(&row.synced_item_ids)
    .bind(&row.error_message)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_server_sync_status(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    error: Option<&str>,
    at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE sync_server SET last_sync_status = ?2, last_sync_error = ?3, last_sync_at = ?4 \
         WHERE id = ?1",
    )
    .bind(id)
    .bind(status)
    .bind(error)
    .bind(at)
    .execute(pool)
    .await?;
    Ok(())
}

/// `SyncService.getLastSyncTime`: latest successful log timestamp for this server
/// and type (types other than ALL also accept ALL logs).
pub async fn last_success_sync_time(
    pool: &SqlitePool,
    server_id: i64,
    sync_type: &str,
) -> Result<Option<String>, sqlx::Error> {
    if sync_type == "ALL" {
        sqlx::query_scalar(
            "SELECT completed_at FROM sync_log WHERE server_id = ?1 AND status = 'SUCCESS' \
             AND sync_type = 'ALL' AND completed_at IS NOT NULL \
             ORDER BY completed_at DESC LIMIT 1",
        )
        .bind(server_id)
        .fetch_optional(pool)
        .await
    } else {
        sqlx::query_scalar(
            "SELECT completed_at FROM sync_log WHERE server_id = ?1 AND status = 'SUCCESS' \
             AND sync_type IN (?2, 'ALL') AND completed_at IS NOT NULL \
             ORDER BY completed_at DESC LIMIT 1",
        )
        .bind(server_id)
        .bind(sync_type)
        .fetch_optional(pool)
        .await
    }
}

pub async fn collections_for_sync(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<MediaCollectionRow>, sqlx::Error> {
    let mut sql = String::from(
        "SELECT id, profile_id, COALESCE(is_public, 0) AS is_public, name, description, sort_order, \
         created_date, cover_video_id FROM media_collection ORDER BY id",
    );
    if limit > 0 {
        sql.push_str(" LIMIT ?1");
    }
    let mut q = sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(sql));
    if limit > 0 {
        q = q.bind(limit);
    }
    q.fetch_all(pool).await
}

pub async fn collection_entries_for_sync(
    pool: &SqlitePool,
    collection_id: i64,
) -> Result<Vec<(Option<i64>, Option<i64>, i64, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT video_id, external_video_id, order_index, notes FROM collection_entry \
         WHERE collection_id = ?1 ORDER BY id",
    )
    .bind(collection_id)
    .fetch_all(pool)
    .await
}

pub async fn subtitles_for_sync(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<SubtitleTrackRow>, sqlx::Error> {
    let mut sql = String::from(
        "SELECT id, video_id, filename, full_path, format, encoding, file_size, language_code, \
         language_name, display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, \
         styling_data, track_index, codec, user_preference_order, is_ai_generated, is_active \
         FROM subtitle_track WHERE is_active = 1 ORDER BY id",
    );
    if limit > 0 {
        sql.push_str(" LIMIT ?1");
    }
    let mut q = sqlx::query_as::<_, SubtitleTrackRow>(sqlx::AssertSqlSafe(sql));
    if limit > 0 {
        q = q.bind(limit);
    }
    q.fetch_all(pool).await
}

// list_songs_for_sync_marker
// ---------------------------------------------------------------- counters

pub async fn count_music_for_sync(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM song WHERE musicbrainz_id IS NOT NULL")
        .fetch_one(pool)
        .await
}

pub async fn count_active_videos(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM video WHERE is_active = 1")
        .fetch_one(pool)
        .await
}

pub async fn count_collections(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM media_collection")
        .fetch_one(pool)
        .await
}

pub async fn count_active_subtitles(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM subtitle_track WHERE is_active = 1")
        .fetch_one(pool)
        .await
}

// ---------------------------------------------------------------- song analysis (exchange)

#[derive(Debug, Clone, FromRow)]
pub struct SongAnalysisRow {
    pub id: i64,
    pub song_id: Option<i64>,
    pub beat_times_json: Option<Vec<u8>>,
    pub segment_features_json: Option<Vec<u8>>,
    pub similar_beats_json: Option<Vec<u8>>,
    pub beat_metadata_json: Option<Vec<u8>>,
    pub beat_count: Option<i64>,
    pub average_bpm: Option<f64>,
    pub analysis_timestamp: Option<i64>,
    pub status: Option<String>,
    pub error_message: Option<String>,
}

pub async fn get_song_analysis(
    pool: &SqlitePool,
    song_id: i64,
) -> Result<Option<SongAnalysisRow>, sqlx::Error> {
    sqlx::query_as::<_, SongAnalysisRow>(
        "SELECT id, song_id, beat_times_json, segment_features_json, similar_beats_json, \
         beat_metadata_json, beat_count, average_bpm, analysis_timestamp, status, error_message \
         FROM song_analysis WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(pool)
    .await
}

#[derive(Debug, Clone, Default)]
pub struct SongAnalysisSyncUpdate {
    pub beat_times_json: Option<Vec<u8>>,
    pub segment_features_json: Option<Vec<u8>>,
    pub similar_beats_json: Option<Vec<u8>>,
    pub beat_metadata_json: Option<Vec<u8>>,
    pub beat_count: Option<i64>,
    pub average_bpm: Option<f64>,
    pub analysis_timestamp: Option<i64>,
    pub status: Option<String>,
    pub error_message: Option<String>,
}

/// Applies a sync analysis payload: only non-null fields overwrite stored
/// values; a new row defaults `status` to PENDING (matches `SyncSongData.applyTo`).
pub async fn apply_song_analysis_sync(
    pool: &SqlitePool,
    song_id: i64,
    update: &SongAnalysisSyncUpdate,
) -> Result<(), sqlx::Error> {
    if let Some(row) = get_song_analysis(pool, song_id).await? {
        let beat_times = update.beat_times_json.clone().or(row.beat_times_json);
        let segment = update
            .segment_features_json
            .clone()
            .or(row.segment_features_json);
        let similar = update.similar_beats_json.clone().or(row.similar_beats_json);
        let metadata = update.beat_metadata_json.clone().or(row.beat_metadata_json);
        let beat_count = update.beat_count.or(row.beat_count);
        let average_bpm = update.average_bpm.or(row.average_bpm);
        let timestamp = update.analysis_timestamp.or(row.analysis_timestamp);
        let status = update.status.clone().or(row.status);
        let error_message = update.error_message.clone().or(row.error_message);
        sqlx::query(
            "UPDATE song_analysis SET beat_times_json = ?2, segment_features_json = ?3, \
             similar_beats_json = ?4, beat_metadata_json = ?5, beat_count = ?6, average_bpm = ?7, \
             analysis_timestamp = ?8, status = COALESCE(?9, 'PENDING'), error_message = ?10 \
             WHERE id = ?1",
        )
        .bind(row.id)
        .bind(beat_times)
        .bind(segment)
        .bind(similar)
        .bind(metadata)
        .bind(beat_count)
        .bind(average_bpm)
        .bind(timestamp)
        .bind(status)
        .bind(error_message)
        .execute(pool)
        .await?;
    } else {
        let status = update
            .status
            .clone()
            .unwrap_or_else(|| "PENDING".to_string());
        sqlx::query(
            "INSERT INTO song_analysis (song_id, beat_times_json, segment_features_json, \
             similar_beats_json, beat_metadata_json, beat_count, average_bpm, analysis_timestamp, \
             status, error_message) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(song_id)
        .bind(update.beat_times_json.clone())
        .bind(update.segment_features_json.clone())
        .bind(update.similar_beats_json.clone())
        .bind(update.beat_metadata_json.clone())
        .bind(update.beat_count)
        .bind(update.average_bpm)
        .bind(update.analysis_timestamp)
        .bind(status)
        .bind(update.error_message.clone())
        .execute(pool)
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------- enrichment cache (exchange)

fn normalize_enrichment_part(value: Option<&str>) -> Option<String> {
    let value = value?;
    let normalized = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if normalized.is_empty()
        || matches!(
            normalized.as_str(),
            "unknown"
                | "unknown artist"
                | "unknown title"
                | "unknown album"
                | "unknown genre"
                | "various artists"
        )
    {
        return None;
    }
    Some(normalized)
}

/// `SongEnrichmentService.cacheKey`: `artist :: title`, null for blank/sentinel parts.
pub fn enrichment_cache_key_strict(artist: Option<&str>, title: Option<&str>) -> Option<String> {
    let artist = normalize_enrichment_part(artist)?;
    let title = normalize_enrichment_part(title)?;
    Some(format!("{artist} :: {title}"))
}

/// `SongEnrichmentService.save(song)` after a synced song update.
pub async fn save_song_enrichment_sync(
    pool: &SqlitePool,
    song: &SongRow,
) -> Result<(), sqlx::Error> {
    let Some(key) = enrichment_cache_key_strict(song.artist.as_deref(), song.title.as_deref())
    else {
        return Ok(());
    };
    let now = now_local_iso();
    let album = song.album.clone().filter(|v| v != "Unknown Album");
    let genre = song.genre.clone().filter(|v| v != "Unknown Genre");
    let release_date = song.release_date.clone().filter(|v| !v.trim().is_empty());
    let bpm = if song.bpm > 0 { song.bpm } else { 0 };
    let has_artwork = song.has_artwork();
    let artwork_path = if has_artwork {
        song.artwork_path.clone()
    } else {
        None
    };
    let artwork_source = if has_artwork {
        Some("enrichment".to_string())
    } else {
        None
    };
    sqlx::query(
        "INSERT INTO song_enrichment (cache_key, musicbrainz_id, artist, title, album, genre, \
         release_date, bpm, artwork_path, artwork_source, enriched_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
         ON CONFLICT(cache_key) DO UPDATE SET \
         musicbrainz_id = COALESCE(excluded.musicbrainz_id, song_enrichment.musicbrainz_id), \
         artist = COALESCE(excluded.artist, song_enrichment.artist), \
         title = COALESCE(excluded.title, song_enrichment.title), \
         album = COALESCE(excluded.album, song_enrichment.album), \
         genre = COALESCE(excluded.genre, song_enrichment.genre), \
         release_date = COALESCE(excluded.release_date, song_enrichment.release_date), \
         bpm = CASE WHEN excluded.bpm > 0 THEN excluded.bpm ELSE song_enrichment.bpm END, \
         artwork_path = COALESCE(excluded.artwork_path, song_enrichment.artwork_path), \
         artwork_source = COALESCE(song_enrichment.artwork_source, excluded.artwork_source), \
         enriched_at = COALESCE(song_enrichment.enriched_at, excluded.enriched_at), \
         updated_at = excluded.updated_at",
    )
    .bind(&key)
    .bind(&song.musicbrainz_id)
    .bind(&song.artist)
    .bind(&song.title)
    .bind(&album)
    .bind(&genre)
    .bind(&release_date)
    .bind(bpm)
    .bind(&artwork_path)
    .bind(&artwork_source)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- subtitle sync (exchange)

pub async fn find_subtitle_track_by_full_path(
    pool: &SqlitePool,
    full_path: &str,
) -> Result<Option<SubtitleTrackRow>, sqlx::Error> {
    sqlx::query_as::<_, SubtitleTrackRow>(
        "SELECT id, video_id, filename, full_path, format, encoding, file_size, language_code, \
         language_name, display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, \
         styling_data, track_index, codec, user_preference_order, is_ai_generated, is_active \
         FROM subtitle_track WHERE full_path = ?1 LIMIT 1",
    )
    .bind(full_path)
    .fetch_optional(pool)
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_subtitle_track_sync(
    pool: &SqlitePool,
    video_id: Option<i64>,
    filename: Option<&str>,
    full_path: Option<&str>,
    format: Option<&str>,
    file_size: Option<i64>,
    language_code: Option<&str>,
    language_name: Option<&str>,
    display_name: Option<&str>,
    is_forced: bool,
    is_sdh: bool,
    is_default: bool,
    is_manual: bool,
    is_active: bool,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO subtitle_track (video_id, filename, full_path, format, file_size, \
         language_code, language_name, display_name, is_forced, is_sdh, is_default, is_embedded, \
         is_manual, is_active) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12, ?13)",
    )
    .bind(video_id)
    .bind(filename)
    .bind(full_path)
    .bind(format)
    .bind(file_size)
    .bind(language_code)
    .bind(language_name)
    .bind(display_name)
    .bind(is_forced)
    .bind(is_sdh)
    .bind(is_default)
    .bind(is_manual)
    .bind(is_active)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

#[allow(clippy::too_many_arguments)]
pub async fn update_subtitle_track_sync(
    pool: &SqlitePool,
    id: i64,
    language_code: Option<&str>,
    language_name: Option<&str>,
    display_name: Option<&str>,
    format: Option<&str>,
    is_forced: bool,
    is_sdh: bool,
    is_default: bool,
    is_manual: bool,
    is_active: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE subtitle_track SET language_code = ?2, language_name = ?3, display_name = ?4, \
         format = ?5, is_forced = ?6, is_sdh = ?7, is_default = ?8, is_manual = ?9, is_active = ?10 \
         WHERE id = ?1",
    )
    .bind(id)
    .bind(language_code)
    .bind(language_name)
    .bind(display_name)
    .bind(format)
    .bind(is_forced)
    .bind(is_sdh)
    .bind(is_default)
    .bind(is_manual)
    .bind(is_active)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- collection sync (exchange)

pub async fn find_collection_for_sync(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<MediaCollectionRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaCollectionRow>(
        "SELECT id, profile_id, COALESCE(is_public, 0) AS is_public, name, description, sort_order, \
         created_date, cover_video_id FROM media_collection WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn update_collection_for_sync(
    pool: &SqlitePool,
    row: &MediaCollectionRow,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE media_collection SET name = ?2, description = ?3, is_public = ?4, sort_order = ?5, \
         cover_video_id = ?6 WHERE id = ?1",
    )
    .bind(row.id)
    .bind(&row.name)
    .bind(&row.description)
    .bind(row.is_public)
    .bind(row.sort_order)
    .bind(row.cover_video_id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrichment_cache_key_skips_sentinels_and_normalizes() {
        assert_eq!(
            enrichment_cache_key_strict(Some("  Artist   Name "), Some(" Song  Title ")),
            Some("artist name :: song title".to_string())
        );
        assert_eq!(
            enrichment_cache_key_strict(Some("Unknown Artist"), Some("Song")),
            None
        );
        assert_eq!(
            enrichment_cache_key_strict(Some("Artist"), Some("unknown title")),
            None
        );
        assert_eq!(enrichment_cache_key_strict(None, Some("Song")), None);
        assert_eq!(enrichment_cache_key_strict(Some("  "), Some("Song")), None);
        assert_eq!(
            enrichment_cache_key_strict(Some("Various Artists"), Some("Track")),
            None
        );
    }
}
