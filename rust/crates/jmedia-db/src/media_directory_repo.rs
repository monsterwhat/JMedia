//! Media directories (`Models.Settings.MediaDirectory`, settings database).

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

#[derive(Debug, Clone, Default, FromRow, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaDirectoryRow {
    pub id: i64,
    pub path: String,
    pub media_type: String,
    pub enabled: Option<bool>,
    pub date_added: Option<String>,
    pub file_count: Option<i64>,
    pub last_scan: Option<String>,
    pub scan_duration_seconds: Option<i64>,
    pub scan_in_progress: Option<bool>,
    pub last_scan_start: Option<String>,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub async fn list_all_directories(
    pool: &SqlitePool,
) -> Result<Vec<MediaDirectoryRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaDirectoryRow>("SELECT * FROM media_directory ORDER BY id")
        .fetch_all(pool)
        .await
}

pub async fn find_directory_by_id(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<MediaDirectoryRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaDirectoryRow>("SELECT * FROM media_directory WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn find_directory_by_path(
    pool: &SqlitePool,
    path: &str,
) -> Result<Option<MediaDirectoryRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaDirectoryRow>("SELECT * FROM media_directory WHERE path = ?1 LIMIT 1")
        .bind(path)
        .fetch_optional(pool)
        .await
}

/// `MediaDirectoryService.addDirectory`: return the existing row when the path
/// already exists, otherwise insert a new enabled row.
pub async fn add_directory(
    pool: &SqlitePool,
    path: &str,
    media_type: &str,
) -> Result<MediaDirectoryRow, sqlx::Error> {
    if let Some(existing) = find_directory_by_path(pool, path).await? {
        return Ok(existing);
    }
    sqlx::query(
        "INSERT INTO media_directory (path, media_type, enabled, date_added, file_count, \
         scan_in_progress) VALUES (?1, ?2, 1, ?3, 0, 0)",
    )
    .bind(path)
    .bind(media_type)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    find_directory_by_path(pool, path)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn remove_directory(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM media_directory WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_directory_enabled(
    pool: &SqlitePool,
    id: i64,
    enabled: bool,
) -> Result<Option<MediaDirectoryRow>, sqlx::Error> {
    sqlx::query("UPDATE media_directory SET enabled = ?2 WHERE id = ?1")
        .bind(id)
        .bind(enabled)
        .execute(pool)
        .await?;
    find_directory_by_id(pool, id).await
}
