//! Per-season TMDb metadata snapshots (`season_metadata_cache` table,
//! `Models/Video/SeasonMetadataCache`).

use sqlx::{FromRow, SqlitePool};

#[derive(Debug, Clone, Default, FromRow)]
pub struct SeasonMetadataRow {
    pub id: i64,
    pub tmdb_id: Option<i64>,
    pub season_number: Option<i64>,
    pub payload_json: Option<String>,
    pub episode_count: Option<i64>,
    pub last_air_date: Option<String>,
    pub next_air_date: Option<String>,
    pub show_status: Option<String>,
    pub fetched_at: Option<String>,
    pub next_check_at: Option<String>,
    pub complete: bool,
    pub manual_complete: bool,
}

const COLS: &str = "id, tmdb_id, season_number, payload_json, episode_count, last_air_date, \
    next_air_date, show_status, fetched_at, next_check_at, complete, manual_complete";

pub async fn find_row(
    pool: &SqlitePool,
    tmdb_id: i64,
    season_number: i64,
) -> Result<Option<SeasonMetadataRow>, sqlx::Error> {
    sqlx::query_as::<_, SeasonMetadataRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM season_metadata_cache WHERE tmdb_id = ?1 AND season_number = ?2 LIMIT 1"
    )))
    .bind(tmdb_id)
    .bind(season_number)
    .fetch_optional(pool)
    .await
}

/// Upsert by (tmdb_id, season_number); `manual_complete` is preserved on an
/// existing row (Java `persistRow` does not touch it).
pub async fn upsert_row(pool: &SqlitePool, row: &SeasonMetadataRow) -> Result<(), sqlx::Error> {
    let tmdb_id = row.tmdb_id.unwrap_or_default();
    let season_number = row.season_number.unwrap_or_default();
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM season_metadata_cache WHERE tmdb_id = ?1 AND season_number = ?2 LIMIT 1",
    )
    .bind(tmdb_id)
    .bind(season_number)
    .fetch_optional(pool)
    .await?;
    if let Some(id) = existing {
        sqlx::query(
            "UPDATE season_metadata_cache SET payload_json = ?2, episode_count = ?3, \
             last_air_date = ?4, next_air_date = ?5, show_status = ?6, fetched_at = ?7, \
             next_check_at = ?8, complete = ?9 WHERE id = ?1",
        )
        .bind(id)
        .bind(&row.payload_json)
        .bind(row.episode_count)
        .bind(&row.last_air_date)
        .bind(&row.next_air_date)
        .bind(&row.show_status)
        .bind(&row.fetched_at)
        .bind(&row.next_check_at)
        .bind(row.complete)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO season_metadata_cache (tmdb_id, season_number, payload_json, \
             episode_count, last_air_date, next_air_date, show_status, fetched_at, next_check_at, \
             complete) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(tmdb_id)
        .bind(season_number)
        .bind(&row.payload_json)
        .bind(row.episode_count)
        .bind(&row.last_air_date)
        .bind(&row.next_air_date)
        .bind(&row.show_status)
        .bind(&row.fetched_at)
        .bind(&row.next_check_at)
        .bind(row.complete)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Rows needing a refresh: not manually completed and next_check_at due.
pub async fn due_rows(
    pool: &SqlitePool,
    now_iso: &str,
    limit: i64,
) -> Result<Vec<SeasonMetadataRow>, sqlx::Error> {
    sqlx::query_as::<_, SeasonMetadataRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM season_metadata_cache WHERE manual_complete = 0 \
         AND (next_check_at IS NULL OR next_check_at <= ?1) ORDER BY id LIMIT ?2"
    )))
    .bind(now_iso)
    .bind(limit.max(1))
    .fetch_all(pool)
    .await
}

pub async fn delete_rows(
    pool: &SqlitePool,
    tmdb_id: i64,
    season_number: Option<i64>,
) -> Result<u64, sqlx::Error> {
    let res = match season_number {
        Some(season) => {
            sqlx::query(
                "DELETE FROM season_metadata_cache WHERE tmdb_id = ?1 AND season_number = ?2",
            )
            .bind(tmdb_id)
            .bind(season)
            .execute(pool)
            .await?
        }
        None => {
            sqlx::query("DELETE FROM season_metadata_cache WHERE tmdb_id = ?1")
                .bind(tmdb_id)
                .execute(pool)
                .await?
        }
    };
    Ok(res.rows_affected())
}
