//! Xtream playback sessions (`Models.Settings.XtreamSession`) stored in the
//! video database.

use sqlx::{FromRow, SqlitePool};

#[derive(Debug, Clone, Default, FromRow)]
pub struct XtreamSessionRow {
    pub id: i64,
    pub session_id: Option<String>,
    pub user_id: Option<String>,
    pub username: Option<String>,
    #[sqlx(rename = "type")]
    pub session_type: Option<String>,
    pub stream_id: Option<i64>,
    pub ext: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub title: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub duration_seconds: i64,
    pub end_reason: Option<String>,
    pub active: bool,
    pub last_activity: Option<String>,
    pub reached_end: Option<bool>,
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_xtream_session(
    pool: &SqlitePool,
    row: &XtreamSessionRow,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO xtream_session (session_id, user_id, username, type, stream_id, ext, \
         ip_address, user_agent, title, started_at, ended_at, duration_seconds, end_reason, \
         active, last_activity, reached_end) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
    )
    .bind(&row.session_id)
    .bind(&row.user_id)
    .bind(&row.username)
    .bind(&row.session_type)
    .bind(row.stream_id)
    .bind(&row.ext)
    .bind(&row.ip_address)
    .bind(&row.user_agent)
    .bind(&row.title)
    .bind(&row.started_at)
    .bind(&row.ended_at)
    .bind(row.duration_seconds)
    .bind(&row.end_reason)
    .bind(row.active)
    .bind(&row.last_activity)
    .bind(row.reached_end)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn save_xtream_session(
    pool: &SqlitePool,
    row: &XtreamSessionRow,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE xtream_session SET session_id = ?2, user_id = ?3, username = ?4, type = ?5, \
         stream_id = ?6, ext = ?7, ip_address = ?8, user_agent = ?9, title = ?10, \
         started_at = ?11, ended_at = ?12, duration_seconds = ?13, end_reason = ?14, \
         active = ?15, last_activity = ?16, reached_end = ?17 WHERE id = ?1",
    )
    .bind(row.id)
    .bind(&row.session_id)
    .bind(&row.user_id)
    .bind(&row.username)
    .bind(&row.session_type)
    .bind(row.stream_id)
    .bind(&row.ext)
    .bind(&row.ip_address)
    .bind(&row.user_agent)
    .bind(&row.title)
    .bind(&row.started_at)
    .bind(&row.ended_at)
    .bind(row.duration_seconds)
    .bind(&row.end_reason)
    .bind(row.active)
    .bind(&row.last_activity)
    .bind(row.reached_end)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn find_xtream_session_by_id(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<XtreamSessionRow>, sqlx::Error> {
    sqlx::query_as::<_, XtreamSessionRow>("SELECT * FROM xtream_session WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn find_xtream_session_by_session_id(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<XtreamSessionRow>, sqlx::Error> {
    sqlx::query_as::<_, XtreamSessionRow>(
        "SELECT * FROM xtream_session WHERE session_id = ?1 LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

pub async fn find_active_xtream_session(
    pool: &SqlitePool,
    username: &str,
    session_type: &str,
    stream_id: Option<i64>,
) -> Result<Option<XtreamSessionRow>, sqlx::Error> {
    sqlx::query_as::<_, XtreamSessionRow>(
        "SELECT * FROM xtream_session WHERE username = ?1 AND type = ?2 AND stream_id = ?3 \
         AND active = 1 ORDER BY started_at DESC LIMIT 1",
    )
    .bind(username)
    .bind(session_type)
    .bind(stream_id)
    .fetch_optional(pool)
    .await
}

pub async fn find_latest_active_live_session(
    pool: &SqlitePool,
    username: &str,
) -> Result<Option<XtreamSessionRow>, sqlx::Error> {
    sqlx::query_as::<_, XtreamSessionRow>(
        "SELECT * FROM xtream_session WHERE username = ?1 AND type = 'live' AND active = 1 \
         ORDER BY started_at DESC LIMIT 1",
    )
    .bind(username)
    .fetch_optional(pool)
    .await
}

pub async fn list_active_xtream_sessions(
    pool: &SqlitePool,
) -> Result<Vec<XtreamSessionRow>, sqlx::Error> {
    sqlx::query_as::<_, XtreamSessionRow>(
        "SELECT * FROM xtream_session WHERE active = 1 ORDER BY id",
    )
    .fetch_all(pool)
    .await
}

pub async fn list_recent_xtream_sessions(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<XtreamSessionRow>, sqlx::Error> {
    sqlx::query_as::<_, XtreamSessionRow>(
        "SELECT * FROM xtream_session ORDER BY started_at DESC LIMIT ?1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn clear_xtream_sessions(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM xtream_session")
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn prune_xtream_sessions(
    pool: &SqlitePool,
    cutoff: &str,
) -> Result<(u64, u64), sqlx::Error> {
    let ended =
        sqlx::query("DELETE FROM xtream_session WHERE ended_at IS NOT NULL AND ended_at < ?1")
            .bind(cutoff)
            .execute(pool)
            .await?
            .rows_affected();
    let zombies =
        sqlx::query("DELETE FROM xtream_session WHERE ended_at IS NULL AND started_at < ?1")
            .bind(cutoff)
            .execute(pool)
            .await?
            .rows_affected();
    Ok((ended, zombies))
}
