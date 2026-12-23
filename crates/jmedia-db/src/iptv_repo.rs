//! IPTV repositories: M3U playlists, live channels, live group category ids
//! and EPG entries (video database).

use serde_json::{Map, Value};
use sqlx::{FromRow, SqliteConnection, SqlitePool};

use crate::music_repo::now_local_iso;

// ---------------------------------------------------------------- playlists

#[derive(Debug, Clone, Default, FromRow)]
pub struct M3uPlaylistRow {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub url: Option<String>,
    pub name: Option<String>,
    #[sqlx(rename = "type")]
    pub playlist_type: Option<String>,
    pub channel_count: Option<i64>,
    pub last_refreshed: Option<String>,
    pub is_active: Option<bool>,
    pub created_at: Option<String>,
}

pub fn playlist_to_json(p: &M3uPlaylistRow) -> Value {
    let mut node = Map::new();
    node.insert("id".to_string(), Value::from(p.id));
    node.insert(
        "name".to_string(),
        Value::from(p.name.clone().unwrap_or_default()),
    );
    node.insert(
        "url".to_string(),
        Value::from(p.url.clone().unwrap_or_default()),
    );
    node.insert(
        "type".to_string(),
        Value::from(p.playlist_type.clone().unwrap_or_default()),
    );
    node.insert(
        "channelCount".to_string(),
        match p.channel_count {
            Some(v) => Value::from(v),
            None => Value::Null,
        },
    );
    node.insert(
        "isActive".to_string(),
        match p.is_active {
            Some(v) => Value::from(v),
            None => Value::Null,
        },
    );
    node.insert(
        "lastRefreshed".to_string(),
        match &p.last_refreshed {
            Some(v) => Value::from(v.clone()),
            None => Value::Null,
        },
    );
    node.insert(
        "createdAt".to_string(),
        match &p.created_at {
            Some(v) => Value::from(v.clone()),
            None => Value::Null,
        },
    );
    Value::Object(node)
}

/// `GET /api/video/m3u/playlists` serializes the entity fields raw (null stays
/// null), unlike the update helper which falls back to empty strings.
pub fn playlist_to_list_json(p: &M3uPlaylistRow) -> Value {
    let mut node = Map::new();
    node.insert("id".to_string(), Value::from(p.id));
    node.insert(
        "name".to_string(),
        p.name.clone().map(Value::from).unwrap_or(Value::Null),
    );
    node.insert(
        "url".to_string(),
        p.url.clone().map(Value::from).unwrap_or(Value::Null),
    );
    node.insert(
        "type".to_string(),
        p.playlist_type
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    node.insert(
        "channelCount".to_string(),
        p.channel_count.map(Value::from).unwrap_or(Value::Null),
    );
    node.insert(
        "isActive".to_string(),
        p.is_active.map(Value::from).unwrap_or(Value::Null),
    );
    node.insert(
        "lastRefreshed".to_string(),
        match &p.last_refreshed {
            Some(v) => Value::from(v.clone()),
            None => Value::Null,
        },
    );
    node.insert(
        "createdAt".to_string(),
        match &p.created_at {
            Some(v) => Value::from(v.clone()),
            None => Value::Null,
        },
    );
    Value::Object(node)
}

pub async fn list_playlists_by_profile(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<M3uPlaylistRow>, sqlx::Error> {
    sqlx::query_as::<_, M3uPlaylistRow>(
        "SELECT * FROM m3u_playlist WHERE profile_id = ?1 ORDER BY created_at DESC",
    )
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

pub async fn list_active_playlists(pool: &SqlitePool) -> Result<Vec<M3uPlaylistRow>, sqlx::Error> {
    sqlx::query_as::<_, M3uPlaylistRow>(
        "SELECT * FROM m3u_playlist WHERE is_active = 1 ORDER BY id",
    )
    .fetch_all(pool)
    .await
}

pub async fn find_playlist(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<M3uPlaylistRow>, sqlx::Error> {
    sqlx::query_as::<_, M3uPlaylistRow>("SELECT * FROM m3u_playlist WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn insert_playlist(
    pool: &SqlitePool,
    profile_id: i64,
    url: Option<&str>,
    name: &str,
    playlist_type: &str,
) -> Result<i64, sqlx::Error> {
    let now = now_local_iso();
    let res = sqlx::query(
        "INSERT INTO m3u_playlist (profile_id, url, name, type, channel_count, last_refreshed, \
         is_active, created_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, 1, ?5)",
    )
    .bind(profile_id)
    .bind(url)
    .bind(name)
    .bind(playlist_type)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

/// Transactional variant used by the multi-step import/refresh/delete flows
/// (`M3uService` methods are `@Transactional`).
pub async fn insert_playlist_tx(
    conn: &mut SqliteConnection,
    profile_id: i64,
    url: Option<&str>,
    name: &str,
    playlist_type: &str,
) -> Result<i64, sqlx::Error> {
    let now = now_local_iso();
    let res = sqlx::query(
        "INSERT INTO m3u_playlist (profile_id, url, name, type, channel_count, last_refreshed, \
         is_active, created_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, 1, ?5)",
    )
    .bind(profile_id)
    .bind(url)
    .bind(name)
    .bind(playlist_type)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn update_playlist_fields(
    pool: &SqlitePool,
    id: i64,
    name: Option<&str>,
    url: Option<&str>,
    playlist_type: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE m3u_playlist SET \
           name = COALESCE(?2, name), \
           url = COALESCE(?3, url), \
           type = COALESCE(?4, type) \
         WHERE id = ?1",
    )
    .bind(id)
    .bind(name)
    .bind(url)
    .bind(playlist_type)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_playlist_channel_count_tx(
    conn: &mut SqliteConnection,
    id: i64,
    count: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE m3u_playlist SET channel_count = ?2 WHERE id = ?1")
        .bind(id)
        .bind(count)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn set_playlist_last_refreshed_tx(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE m3u_playlist SET last_refreshed = ?2 WHERE id = ?1")
        .bind(id)
        .bind(now_local_iso())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn delete_playlist_row_tx(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM m3u_playlist WHERE id = ?1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn delete_channels_for_playlist_tx(
    conn: &mut SqliteConnection,
    playlist_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM live_channel WHERE playlist_id = ?1")
        .bind(playlist_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn set_playlist_channel_count(
    pool: &SqlitePool,
    id: i64,
    count: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE m3u_playlist SET channel_count = ?2 WHERE id = ?1")
        .bind(id)
        .bind(count)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_playlist_last_refreshed(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE m3u_playlist SET last_refreshed = ?2 WHERE id = ?1")
        .bind(id)
        .bind(now_local_iso())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_playlist_row(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM m3u_playlist WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_channels_for_playlist(
    pool: &SqlitePool,
    playlist_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM live_channel WHERE playlist_id = ?1")
        .bind(playlist_id)
        .execute(pool)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- channels

#[derive(Debug, Clone, Default, FromRow)]
pub struct LiveChannelRow {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub playlist_id: Option<i64>,
    pub name: Option<String>,
    pub stream_url: Option<String>,
    pub logo_url: Option<String>,
    pub group_title: Option<String>,
    pub group_titles: Option<String>,
    pub catchup_type: Option<String>,
    pub catchup_source: Option<String>,
    pub catchup_days: Option<i64>,
    pub catchup_correction_hours: Option<f64>,
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
    pub country: Option<String>,
    pub channel_number: Option<i64>,
    pub is_favorite: Option<bool>,
    pub is_radio: Option<bool>,
    pub stream_status: Option<String>,
    pub last_checked: Option<String>,
    pub last_watched: Option<String>,
    pub created_at: Option<String>,
}

/// `LiveChannel.parseGroupTitles`.
pub fn parse_group_titles(primary: Option<&str>, stored: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(stored) = stored.filter(|s| !s.trim().is_empty()) {
        for part in stored.split(';') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
                out.push(trimmed.to_string());
            }
        }
    }
    if out.is_empty()
        && let Some(primary) = primary.filter(|s| !s.trim().is_empty())
    {
        out.push(primary.to_string());
    }
    out
}

/// `LiveChannel.encodeGroupTitles`.
pub fn encode_group_titles(groups: &[String]) -> Option<String> {
    if groups.len() <= 1 {
        return None;
    }
    let mut sb = String::from(";");
    for group in groups {
        if group.trim().is_empty() {
            continue;
        }
        if sb.len() + group.len() + 1 > 2000 {
            break;
        }
        sb.push_str(group);
        sb.push(';');
    }
    if sb.len() <= 1 { None } else { Some(sb) }
}

impl LiveChannelRow {
    pub fn all_group_titles(&self) -> Vec<String> {
        parse_group_titles(self.group_title.as_deref(), self.group_titles.as_deref())
    }

    pub fn is_visible(&self) -> bool {
        self.stream_status.as_deref() != Some("dead")
    }
}

pub fn channel_to_json(ch: &LiveChannelRow) -> Value {
    let mut node = Map::new();
    node.insert("id".to_string(), Value::from(ch.id));
    node.insert(
        "name".to_string(),
        Value::from(ch.name.clone().unwrap_or_default()),
    );
    node.insert(
        "streamUrl".to_string(),
        Value::from(ch.stream_url.clone().unwrap_or_default()),
    );
    node.insert(
        "logoUrl".to_string(),
        Value::from(ch.logo_url.clone().unwrap_or_default()),
    );
    node.insert(
        "groupTitle".to_string(),
        Value::from(ch.group_title.clone().unwrap_or_default()),
    );
    node.insert(
        "groupTitles".to_string(),
        Value::from(ch.all_group_titles().join(";")),
    );
    node.insert(
        "isRadio".to_string(),
        Value::from(ch.is_radio.unwrap_or(false)),
    );
    node.insert(
        "tvgId".to_string(),
        Value::from(ch.tvg_id.clone().unwrap_or_default()),
    );
    node.insert(
        "tvgName".to_string(),
        Value::from(ch.tvg_name.clone().unwrap_or_default()),
    );
    node.insert(
        "country".to_string(),
        Value::from(ch.country.clone().unwrap_or_default()),
    );
    node.insert(
        "channelNumber".to_string(),
        match ch.channel_number {
            Some(v) => Value::from(v),
            None => Value::Null,
        },
    );
    node.insert(
        "isFavorite".to_string(),
        Value::from(ch.is_favorite.unwrap_or(false)),
    );
    node.insert(
        "playlistId".to_string(),
        match ch.playlist_id {
            Some(v) => Value::from(v),
            None => Value::Null,
        },
    );
    node.insert(
        "streamStatus".to_string(),
        Value::from(
            ch.stream_status
                .clone()
                .unwrap_or_else(|| "unchecked".to_string()),
        ),
    );
    insert_option_string(&mut node, "lastChecked", &ch.last_checked);
    insert_option_string(&mut node, "lastWatched", &ch.last_watched);
    insert_option_string(&mut node, "createdAt", &ch.created_at);
    Value::Object(node)
}

fn insert_option_string(node: &mut Map<String, Value>, key: &str, value: &Option<String>) {
    node.insert(
        key.to_string(),
        match value {
            Some(v) => Value::from(v.clone()),
            None => Value::Null,
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_channel(pool: &SqlitePool, ch: &LiveChannelRow) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO live_channel (profile_id, playlist_id, name, stream_url, logo_url, \
         group_title, group_titles, catchup_type, catchup_source, catchup_days, \
         catchup_correction_hours, tvg_id, tvg_name, country, channel_number, is_favorite, \
         is_radio, stream_status, last_checked, last_watched, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
         ?18, ?19, ?20, ?21)",
    )
    .bind(ch.profile_id)
    .bind(ch.playlist_id)
    .bind(&ch.name)
    .bind(&ch.stream_url)
    .bind(&ch.logo_url)
    .bind(&ch.group_title)
    .bind(&ch.group_titles)
    .bind(&ch.catchup_type)
    .bind(&ch.catchup_source)
    .bind(ch.catchup_days)
    .bind(ch.catchup_correction_hours)
    .bind(&ch.tvg_id)
    .bind(&ch.tvg_name)
    .bind(&ch.country)
    .bind(ch.channel_number)
    .bind(ch.is_favorite.unwrap_or(false))
    .bind(ch.is_radio.unwrap_or(false))
    .bind(&ch.stream_status)
    .bind(&ch.last_checked)
    .bind(&ch.last_watched)
    .bind(&ch.created_at)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn insert_channel_tx(
    conn: &mut SqliteConnection,
    ch: &LiveChannelRow,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO live_channel (profile_id, playlist_id, name, stream_url, logo_url, \
         group_title, group_titles, catchup_type, catchup_source, catchup_days, \
         catchup_correction_hours, tvg_id, tvg_name, country, channel_number, is_favorite, \
         is_radio, stream_status, last_checked, last_watched, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
         ?18, ?19, ?20, ?21)",
    )
    .bind(ch.profile_id)
    .bind(ch.playlist_id)
    .bind(&ch.name)
    .bind(&ch.stream_url)
    .bind(&ch.logo_url)
    .bind(&ch.group_title)
    .bind(&ch.group_titles)
    .bind(&ch.catchup_type)
    .bind(&ch.catchup_source)
    .bind(ch.catchup_days)
    .bind(ch.catchup_correction_hours)
    .bind(&ch.tvg_id)
    .bind(&ch.tvg_name)
    .bind(&ch.country)
    .bind(ch.channel_number)
    .bind(ch.is_favorite.unwrap_or(false))
    .bind(ch.is_radio.unwrap_or(false))
    .bind(&ch.stream_status)
    .bind(&ch.last_checked)
    .bind(&ch.last_watched)
    .bind(&ch.created_at)
    .execute(&mut *conn)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn find_channel(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<LiveChannelRow>, sqlx::Error> {
    sqlx::query_as::<_, LiveChannelRow>("SELECT * FROM live_channel WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn find_all_channels(pool: &SqlitePool) -> Result<Vec<LiveChannelRow>, sqlx::Error> {
    sqlx::query_as::<_, LiveChannelRow>("SELECT * FROM live_channel ORDER BY id")
        .fetch_all(pool)
        .await
}

pub async fn find_channels_by_profile(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<LiveChannelRow>, sqlx::Error> {
    sqlx::query_as::<_, LiveChannelRow>(
        "SELECT * FROM live_channel WHERE profile_id = ?1 ORDER BY id",
    )
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

pub async fn count_channels_for_playlist(
    pool: &SqlitePool,
    playlist_id: i64,
) -> Result<i64, sqlx::Error> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM live_channel WHERE playlist_id = ?1")
            .bind(playlist_id)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

pub async fn delete_channel_row_tx(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM live_channel WHERE id = ?1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn delete_channel_row(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM live_channel WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_channel_status_local_now(
    pool: &SqlitePool,
    id: i64,
    status: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE live_channel SET stream_status = ?2, last_checked = ?3 WHERE id = ?1")
        .bind(id)
        .bind(status)
        .bind(now_local_iso())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_channel_status(
    pool: &SqlitePool,
    id: i64,
    status: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE live_channel SET stream_status = ?2, last_checked = CURRENT_TIMESTAMP WHERE id = ?1",
    )
    .bind(id)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn touch_channel_last_checked(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE live_channel SET last_checked = CURRENT_TIMESTAMP WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_channel_favorite(
    pool: &SqlitePool,
    id: i64,
    is_favorite: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE live_channel SET is_favorite = ?2 WHERE id = ?1")
        .bind(id)
        .bind(is_favorite)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn find_channels_for_playlist(
    pool: &SqlitePool,
    playlist_id: i64,
) -> Result<Vec<LiveChannelRow>, sqlx::Error> {
    sqlx::query_as::<_, LiveChannelRow>(
        "SELECT * FROM live_channel WHERE playlist_id = ?1 ORDER BY id",
    )
    .bind(playlist_id)
    .fetch_all(pool)
    .await
}

pub async fn find_playlist_names(
    pool: &SqlitePool,
) -> Result<Vec<(i64, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT id, name FROM m3u_playlist")
        .fetch_all(pool)
        .await
}

/// Paginated channel list for `GET /api/video/m3u/channels`.
#[allow(clippy::too_many_arguments)]
pub async fn list_channels_paginated(
    pool: &SqlitePool,
    profile_id: i64,
    playlist_id: Option<i64>,
    group: Option<&str>,
    search: Option<&str>,
    status: Option<&str>,
    favorites: bool,
    page: i64,
    limit: i64,
) -> Result<(i64, Vec<LiveChannelRow>), sqlx::Error> {
    let group = group.filter(|g| !g.trim().is_empty());
    let group_needle = group.map(|g| format!(";{};", g.to_lowercase()));
    let search_pattern = search
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("%{}%", s.to_lowercase()));
    let status_filter = status
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| match s {
            "unchecked" | "working" | "dead" => Some(s.to_string()),
            _ => None,
        });
    let where_clause = "WHERE profile_id = ?1 \
        AND (?2 IS NULL OR playlist_id = ?2) \
        AND (?3 IS NULL OR lower(COALESCE(group_title, '')) = lower(?3) \
             OR instr(lower(COALESCE(group_titles, '')), ?4) > 0) \
        AND (?5 IS NULL OR lower(name) LIKE ?5 \
             OR lower(tvg_name) LIKE ?5) \
        AND (?6 IS NULL OR (?6 = 'unchecked' AND stream_status IS NULL) \
             OR (?6 <> 'unchecked' AND stream_status = ?6)) \
        AND (?7 = 0 OR is_favorite = 1)";

    let count_sql = format!("SELECT COUNT(*) FROM live_channel {where_clause}");
    let count_row: (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(count_sql))
        .bind(profile_id)
        .bind(playlist_id)
        .bind(group)
        .bind(&group_needle)
        .bind(&search_pattern)
        .bind(&status_filter)
        .bind(if favorites { 1i64 } else { 0i64 })
        .fetch_one(pool)
        .await?;

    let offset = ((page - 1).max(0)) * limit.max(1);
    let page_sql = format!(
        "SELECT * FROM live_channel {where_clause} \
         ORDER BY (channel_number IS NULL) ASC, channel_number ASC, name ASC \
         LIMIT ?8 OFFSET ?9"
    );
    let rows = sqlx::query_as::<_, LiveChannelRow>(sqlx::AssertSqlSafe(page_sql))
        .bind(profile_id)
        .bind(playlist_id)
        .bind(group)
        .bind(&group_needle)
        .bind(&search_pattern)
        .bind(&status_filter)
        .bind(if favorites { 1i64 } else { 0i64 })
        .bind(limit.max(1))
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok((count_row.0, rows))
}

// ---------------------------------------------------------------- live group categories

pub async fn load_group_categories(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as("SELECT group_key, category_id FROM live_group_category ORDER BY id")
        .fetch_all(pool)
        .await
}

pub async fn insert_group_category(
    pool: &SqlitePool,
    group_key: &str,
    category_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO live_group_category (group_key, category_id, created_at) \
         VALUES (?1, ?2, ?3)",
    )
    .bind(group_key)
    .bind(category_id)
    .bind(now_local_iso())
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- EPG

#[derive(Debug, Clone, Default, FromRow)]
pub struct EpgEntryRow {
    pub id: i64,
    pub epg_channel_id: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub language: Option<String>,
    pub episode: Option<String>,
    pub category: Option<String>,
    pub catchup_id: Option<String>,
    pub imported_at: Option<String>,
}

pub async fn delete_all_epg(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM epg_entry").execute(pool).await?;
    Ok(())
}

pub async fn count_epg(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM epg_entry")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

pub async fn list_all_epg(pool: &SqlitePool) -> Result<Vec<EpgEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, EpgEntryRow>("SELECT * FROM epg_entry ORDER BY id")
        .fetch_all(pool)
        .await
}

/// `EpgService.findCurrentAndUpcoming`: endTime > now ordered by startTime, first `limit`.
pub async fn list_epg_current_and_upcoming(
    pool: &SqlitePool,
    epg_channel_id: &str,
    now: &str,
    limit: i64,
) -> Result<Vec<EpgEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, EpgEntryRow>(
        "SELECT * FROM epg_entry WHERE epg_channel_id = ?1 AND end_time > ?2 \
         ORDER BY start_time ASC LIMIT ?3",
    )
    .bind(epg_channel_id)
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// `EpgService.findForStart`: programme whose start is within the tolerance window.
pub async fn find_epg_for_start(
    pool: &SqlitePool,
    epg_channel_id: &str,
    window_start: &str,
    window_end: &str,
) -> Result<Option<EpgEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, EpgEntryRow>(
        "SELECT * FROM epg_entry WHERE epg_channel_id = ?1 AND start_time >= ?2 \
         AND start_time <= ?3 ORDER BY start_time LIMIT 1",
    )
    .bind(epg_channel_id)
    .bind(window_start)
    .bind(window_end)
    .fetch_optional(pool)
    .await
}

pub async fn list_epg_by_channel(
    pool: &SqlitePool,
    epg_channel_id: &str,
) -> Result<Vec<EpgEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, EpgEntryRow>(
        "SELECT * FROM epg_entry WHERE epg_channel_id = ?1 ORDER BY start_time",
    )
    .bind(epg_channel_id)
    .fetch_all(pool)
    .await
}

/// Replace all EPG entries atomically with a parsed batch.
pub async fn replace_all_epg(
    pool: &SqlitePool,
    entries: &[EpgEntryRow],
) -> Result<i64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM epg_entry")
        .execute(&mut *tx)
        .await?;
    for entry in entries {
        sqlx::query(
            "INSERT INTO epg_entry (epg_channel_id, title, description, icon, start_time, \
             end_time, language, episode, category, catchup_id, imported_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .bind(&entry.epg_channel_id)
        .bind(&entry.title)
        .bind(&entry.description)
        .bind(&entry.icon)
        .bind(&entry.start_time)
        .bind(&entry.end_time)
        .bind(&entry.language)
        .bind(&entry.episode)
        .bind(&entry.category)
        .bind(&entry.catchup_id)
        .bind(&entry.imported_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(entries.len() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_titles_parse_and_encode() {
        assert_eq!(
            parse_group_titles(Some("News"), Some(";News;Sports;News;")),
            vec!["News".to_string(), "Sports".to_string()]
        );
        assert_eq!(
            parse_group_titles(Some("News"), None),
            vec!["News".to_string()]
        );
        assert_eq!(
            parse_group_titles(Some("News"), Some(" ; ; ")),
            vec!["News".to_string()]
        );
        assert_eq!(
            encode_group_titles(&["A".to_string(), "B".to_string()]),
            Some(";A;B;".to_string())
        );
        assert_eq!(encode_group_titles(&["A".to_string()]), None);
        assert_eq!(encode_group_titles(&[]), None);
    }

    #[test]
    fn channel_json_matches_api_shape() {
        let ch = LiveChannelRow {
            id: 3,
            profile_id: Some(1),
            playlist_id: Some(2),
            name: Some("News HD".to_string()),
            stream_url: Some("http://h/live.ts".to_string()),
            logo_url: None,
            group_title: Some("News".to_string()),
            group_titles: Some(";News;Info;".to_string()),
            channel_number: Some(4),
            is_favorite: Some(true),
            is_radio: Some(false),
            stream_status: None,
            created_at: Some("2026-01-01T00:00:00.000".to_string()),
            ..Default::default()
        };
        let v = channel_to_json(&ch);
        assert_eq!(v["groupTitles"], "News;Info");
        assert_eq!(v["streamStatus"], "unchecked");
        assert_eq!(v["lastChecked"], Value::Null);
        assert_eq!(v["isFavorite"], true);
        assert_eq!(v["playlistId"], 2);
    }
}
