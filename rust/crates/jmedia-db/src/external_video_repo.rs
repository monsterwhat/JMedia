//! External streaming video links (`Models.Video.ExternalVideo` /
//! `Services.ExternalVideoService`). Stored in the video database.

use serde_json::{Map, Value};
use sqlx::{FromRow, SqlitePool};

use crate::music_repo::now_local_iso;

#[derive(Debug, Clone, Default, FromRow)]
pub struct ExternalVideoRow {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub url: Option<String>,
    pub alternative_urls: Option<String>,
    pub title: Option<String>,
    pub source_type: Option<String>,
    pub current_time: f64,
    pub watch_progress: Option<f64>,
    pub watched: Option<bool>,
    pub last_updated: Option<String>,
    pub series_title: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub episode_title: Option<String>,
    pub entry_type: Option<String>,
}

/// `ExternalVideoService.detectSourceType`.
pub fn detect_source_type(url: Option<&str>) -> String {
    let Some(url) = url else {
        return "unknown".to_string();
    };
    let lower = url.to_ascii_lowercase();
    if lower.contains(".m3u8") {
        return "hls".to_string();
    }
    if lower.contains(".mpd") {
        return "dash".to_string();
    }
    if lower.ends_with(".mp4") {
        return "mp4".to_string();
    }
    if lower.ends_with(".webm") {
        return "webm".to_string();
    }
    if lower.ends_with(".ogg") || lower.ends_with(".ogv") {
        return "ogg".to_string();
    }
    if lower.ends_with(".avi") {
        return "avi".to_string();
    }
    if lower.ends_with(".mkv") {
        return "mkv".to_string();
    }
    if lower.contains("youtube.com") || lower.contains("youtu.be") {
        return "youtube".to_string();
    }
    if lower.contains("streamtape.com") {
        return "streamtape".to_string();
    }
    "direct".to_string()
}

/// JSON shape of `VideoExternalAPI.toJson(ExternalVideo)`.
pub fn external_video_to_json(ev: &ExternalVideoRow) -> Value {
    let mut node = Map::new();
    node.insert("id".to_string(), Value::from(ev.id));
    node.insert(
        "url".to_string(),
        Value::from(ev.url.clone().unwrap_or_default()),
    );
    node.insert(
        "title".to_string(),
        Value::from(ev.title.clone().unwrap_or_default()),
    );
    node.insert(
        "sourceType".to_string(),
        Value::from(
            ev.source_type
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        ),
    );
    node.insert("currentTime".to_string(), Value::from(ev.current_time));
    node.insert(
        "watchProgress".to_string(),
        Value::from(ev.watch_progress.unwrap_or(0.0)),
    );
    node.insert(
        "watched".to_string(),
        Value::from(ev.watched.unwrap_or(false)),
    );
    node.insert(
        "lastUpdated".to_string(),
        Value::from(ev.last_updated.clone().unwrap_or_default()),
    );
    node.insert(
        "seriesTitle".to_string(),
        Value::from(ev.series_title.clone().unwrap_or_default()),
    );
    node.insert(
        "seasonNumber".to_string(),
        match ev.season_number {
            Some(v) => Value::from(v),
            None => Value::Null,
        },
    );
    node.insert(
        "episodeNumber".to_string(),
        match ev.episode_number {
            Some(v) => Value::from(v),
            None => Value::Null,
        },
    );
    node.insert(
        "episodeTitle".to_string(),
        Value::from(ev.episode_title.clone().unwrap_or_default()),
    );
    node.insert(
        "entryType".to_string(),
        Value::from(ev.entry_type.clone().unwrap_or_default()),
    );
    if let Some(raw) = ev
        .alternative_urls
        .as_deref()
        .filter(|s| !s.trim().is_empty() && *s != "[]")
    {
        match serde_json::from_str::<Value>(raw) {
            Ok(parsed) => {
                node.insert("alternativeUrls".to_string(), parsed);
            }
            Err(e) => {
                tracing::debug!(
                    "External video {} has non-JSON alternativeUrls, returning raw string: {}",
                    ev.id,
                    e
                );
                node.insert("alternativeUrls".to_string(), Value::from(raw.to_string()));
            }
        }
    }
    Value::Object(node)
}

pub async fn find_external_videos_by_profile(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    sqlx::query_as::<_, ExternalVideoRow>(
        "SELECT * FROM external_video WHERE profile_id = ?1 ORDER BY last_updated DESC",
    )
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

pub async fn find_external_video_by_id(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<ExternalVideoRow>, sqlx::Error> {
    sqlx::query_as::<_, ExternalVideoRow>("SELECT * FROM external_video WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn insert_external_video(
    pool: &SqlitePool,
    ev: &ExternalVideoRow,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO external_video (profile_id, url, alternative_urls, title, source_type, \
         current_time, watch_progress, watched, last_updated, series_title, season_number, \
         episode_number, episode_title, entry_type) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )
    .bind(ev.profile_id)
    .bind(&ev.url)
    .bind(&ev.alternative_urls)
    .bind(&ev.title)
    .bind(&ev.source_type)
    .bind(ev.current_time)
    .bind(ev.watch_progress)
    .bind(ev.watched.unwrap_or(false))
    .bind(&ev.last_updated)
    .bind(&ev.series_title)
    .bind(ev.season_number)
    .bind(ev.episode_number)
    .bind(&ev.episode_title)
    .bind(&ev.entry_type)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn save_external_video(
    pool: &SqlitePool,
    ev: &ExternalVideoRow,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE external_video SET profile_id = ?1, url = ?2, alternative_urls = ?3, title = ?4, \
         source_type = ?5, current_time = ?6, watch_progress = ?7, watched = ?8, \
         last_updated = ?9, series_title = ?10, season_number = ?11, episode_number = ?12, \
         episode_title = ?13, entry_type = ?14 WHERE id = ?15",
    )
    .bind(ev.profile_id)
    .bind(&ev.url)
    .bind(&ev.alternative_urls)
    .bind(&ev.title)
    .bind(&ev.source_type)
    .bind(ev.current_time)
    .bind(ev.watch_progress)
    .bind(ev.watched.unwrap_or(false))
    .bind(&ev.last_updated)
    .bind(&ev.series_title)
    .bind(ev.season_number)
    .bind(ev.episode_number)
    .bind(&ev.episode_title)
    .bind(&ev.entry_type)
    .bind(ev.id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_external_video(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM external_video WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// `ExternalVideoService.findAllSeriesTitles`: distinct non-blank episode series
/// titles, sorted.
pub async fn find_external_series_titles(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT series_title FROM external_video \
         WHERE entry_type = 'EPISODE' AND series_title IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut titles: Vec<String> = rows
        .into_iter()
        .filter_map(|(t,)| t)
        .filter(|t| !t.trim().is_empty())
        .collect();
    titles.sort();
    titles.dedup();
    Ok(titles)
}

pub async fn find_external_videos_by_series(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    sqlx::query_as::<_, ExternalVideoRow>(
        "SELECT * FROM external_video WHERE entry_type = 'EPISODE' AND series_title = ?1",
    )
    .bind(series_title)
    .fetch_all(pool)
    .await
}

pub async fn find_external_season_numbers(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Vec<i64>, sqlx::Error> {
    let episodes = find_external_videos_by_series(pool, series_title).await?;
    let mut seasons: Vec<i64> = episodes
        .into_iter()
        .map(|ev| ev.season_number.unwrap_or(1))
        .collect();
    seasons.sort();
    seasons.dedup();
    Ok(seasons)
}

pub async fn find_external_videos_by_series_and_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    if season_number.is_none() || season_number == Some(1) {
        sqlx::query_as::<_, ExternalVideoRow>(
            "SELECT * FROM external_video WHERE entry_type = 'EPISODE' AND series_title = ?1 \
             AND (season_number = 1 OR season_number IS NULL)",
        )
        .bind(series_title)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as::<_, ExternalVideoRow>(
            "SELECT * FROM external_video WHERE entry_type = 'EPISODE' AND series_title = ?1 \
             AND season_number = ?2",
        )
        .bind(series_title)
        .bind(season_number)
        .fetch_all(pool)
        .await
    }
}

pub async fn find_external_movies(pool: &SqlitePool) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    sqlx::query_as::<_, ExternalVideoRow>("SELECT * FROM external_video WHERE entry_type = 'MOVIE'")
        .fetch_all(pool)
        .await
}

/// Jackson-style entity JSON (`ExternalVideo` public fields). Used where Java
/// returns/serializes the raw entity (browse API `externalMovies`, UI templates)
/// rather than `VideoExternalAPI.toJson` (`external_video_to_json`).
pub fn external_video_entity_json(ev: &ExternalVideoRow) -> Value {
    serde_json::json!({
        "id": ev.id,
        "profileId": ev.profile_id,
        "url": ev.url,
        "alternativeUrls": ev.alternative_urls,
        "title": ev.title,
        "sourceType": ev.source_type,
        "currentTime": ev.current_time,
        "watchProgress": ev.watch_progress,
        "watched": ev.watched,
        "lastUpdated": ev.last_updated,
        "seriesTitle": ev.series_title,
        "seasonNumber": ev.season_number,
        "episodeNumber": ev.episode_number,
        "episodeTitle": ev.episode_title,
        "entryType": ev.entry_type,
    })
}

/// `VideoUiApi.getMoviesFragment`: external movies filtered with
/// `LOWER(title) like "%" + search.toLowerCase() + "%"` when `search` is non-blank.
pub async fn find_external_movies_filtered(
    pool: &SqlitePool,
    search: &str,
) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    if search.trim().is_empty() {
        return find_external_movies(pool).await;
    }
    let pattern = format!("%{}%", search.to_lowercase());
    sqlx::query_as::<_, ExternalVideoRow>(
        "SELECT * FROM external_video WHERE entry_type = 'MOVIE' AND LOWER(title) LIKE ?1",
    )
    .bind(pattern)
    .fetch_all(pool)
    .await
}

/// `VideoUiApi.getHistoryFragment` external history rows:
/// - search: `watchProgress > 0` and title/seriesTitle/episodeTitle LIKE
///   `%search.toLowerCase()%`, limited to `limit` rows (Java applies
///   `.stream().limit(limit)` after the query);
/// - otherwise: `watchProgress > 0 order by lastUpdated desc` (no limit).
///
/// Java's JPQL also references a non-existent `description` property on
/// `ExternalVideo`; only the columns that exist are matched here.
pub async fn find_external_history(
    pool: &SqlitePool,
    search: &str,
    limit: i64,
) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    if search.trim().is_empty() {
        return sqlx::query_as::<_, ExternalVideoRow>(
            "SELECT * FROM external_video WHERE watch_progress > 0 \
             ORDER BY last_updated DESC",
        )
        .fetch_all(pool)
        .await;
    }
    let pattern = format!("%{}%", search.to_lowercase());
    sqlx::query_as::<_, ExternalVideoRow>(
        "SELECT * FROM external_video WHERE watch_progress > 0 AND \
         (LOWER(title) LIKE ?1 OR LOWER(series_title) LIKE ?1 OR LOWER(episode_title) LIKE ?1) \
         LIMIT ?2",
    )
    .bind(pattern)
    .bind(limit.max(0))
    .fetch_all(pool)
    .await
}

/// `VideoUiApi.getOptimizedCarousels`: all external videos newest-updated first.
pub async fn find_all_external_videos_by_last_updated(
    pool: &SqlitePool,
) -> Result<Vec<ExternalVideoRow>, sqlx::Error> {
    sqlx::query_as::<_, ExternalVideoRow>("SELECT * FROM external_video ORDER BY last_updated DESC")
        .fetch_all(pool)
        .await
}

/// `VideoUiApi.createExternalCardHTML`: first active local episode whose
/// `seriesTitle` matches the external episode's series title.
pub async fn find_sample_episode_video_id(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM video WHERE type = 'episode' AND series_title = ?1 \
         AND is_active = 1 LIMIT 1",
    )
    .bind(series_title)
    .fetch_optional(pool)
    .await
}

/// `CollectionService.addEntryWithExternalVideo`: validates the collection and
/// the external video, then inserts the entry. Returns the new entry id.
pub async fn add_collection_entry_with_external_video(
    pool: &SqlitePool,
    collection_id: i64,
    external_video_id: i64,
    order_index: i64,
    notes: Option<&str>,
) -> Result<Option<i64>, sqlx::Error> {
    let collection_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM media_collection WHERE id = ?1")
            .bind(collection_id)
            .fetch_optional(pool)
            .await?;
    if collection_exists.is_none() {
        return Ok(None);
    }
    let external_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM external_video WHERE id = ?1")
            .bind(external_video_id)
            .fetch_optional(pool)
            .await?;
    if external_exists.is_none() {
        return Ok(None);
    }
    let res = sqlx::query(
        "INSERT INTO collection_entry \
         (collection_id, video_id, external_video_id, series_id, order_index, notes) \
         VALUES (?1, NULL, ?2, NULL, ?3, ?4)",
    )
    .bind(collection_id)
    .bind(external_video_id)
    .bind(order_index)
    .bind(notes)
    .execute(pool)
    .await?;
    Ok(Some(res.last_insert_rowid()))
}

/// Build a new row the way `ExternalVideoService.create` initializes one.
#[allow(clippy::too_many_arguments)]
pub fn new_external_video(
    profile_id: i64,
    url: &str,
    title: Option<&str>,
    alternative_urls: Option<String>,
    series_title: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    episode_title: Option<String>,
    entry_type: Option<String>,
) -> ExternalVideoRow {
    let display_title = title
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| url.to_string());
    ExternalVideoRow {
        id: 0,
        profile_id: Some(profile_id),
        url: Some(url.to_string()),
        alternative_urls,
        title: Some(display_title),
        source_type: Some(detect_source_type(Some(url))),
        current_time: 0.0,
        watch_progress: Some(0.0),
        watched: Some(false),
        last_updated: Some(now_local_iso()),
        series_title,
        season_number,
        episode_number,
        episode_title,
        entry_type,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_type_detection_matches_java() {
        assert_eq!(detect_source_type(None), "unknown");
        assert_eq!(detect_source_type(Some("https://x/a.M3U8?t=1")), "hls");
        assert_eq!(detect_source_type(Some("https://x/manifest.mpd")), "dash");
        assert_eq!(detect_source_type(Some("https://x/a.mp4")), "mp4");
        assert_eq!(detect_source_type(Some("https://x/a.webm")), "webm");
        assert_eq!(detect_source_type(Some("https://x/a.ogv")), "ogg");
        assert_eq!(detect_source_type(Some("https://x/a.avi")), "avi");
        assert_eq!(detect_source_type(Some("https://x/a.mkv")), "mkv");
        assert_eq!(
            detect_source_type(Some("https://www.youtube.com/watch?v=1")),
            "youtube"
        );
        assert_eq!(detect_source_type(Some("https://youtu.be/abc")), "youtube");
        assert_eq!(
            detect_source_type(Some("https://streamtape.com/e/x")),
            "streamtape"
        );
        assert_eq!(detect_source_type(Some("https://x/stream")), "direct");
    }

    #[test]
    fn external_video_json_alternative_urls_and_defaults() {
        let row = ExternalVideoRow {
            id: 7,
            profile_id: Some(1),
            url: Some("https://e/a.m3u8".to_string()),
            alternative_urls: Some("[{\"url\":\"https://e/b\",\"label\":\"720p\"}]".to_string()),
            title: Some("T".to_string()),
            source_type: Some("hls".to_string()),
            current_time: 12.5,
            watch_progress: Some(0.25),
            watched: Some(false),
            last_updated: Some("2026-01-02T03:04:05.000".to_string()),
            series_title: None,
            season_number: None,
            episode_number: Some(2),
            episode_title: None,
            entry_type: Some("EPISODE".to_string()),
        };
        let v = external_video_to_json(&row);
        assert_eq!(v["url"], "https://e/a.m3u8");
        assert_eq!(v["seriesTitle"], "");
        assert_eq!(v["seasonNumber"], Value::Null);
        assert_eq!(v["episodeNumber"], 2);
        assert_eq!(v["alternativeUrls"][0]["label"], "720p");

        let mut plain = row.clone();
        plain.alternative_urls = Some("[]".to_string());
        assert!(
            external_video_to_json(&plain)
                .get("alternativeUrls")
                .is_none()
        );
        plain.alternative_urls = Some("not json".to_string());
        assert_eq!(
            external_video_to_json(&plain)["alternativeUrls"],
            Value::from("not json")
        );
    }

    #[test]
    fn entity_json_keeps_raw_jackson_fields() {
        let row = ExternalVideoRow {
            id: 4,
            profile_id: Some(2),
            url: Some("https://e/x.mp4".to_string()),
            alternative_urls: Some("[]".to_string()),
            title: Some("Clip".to_string()),
            source_type: Some("mp4".to_string()),
            current_time: 3.0,
            watch_progress: Some(0.1),
            watched: Some(false),
            last_updated: Some("2026-01-02T03:04:05.000".to_string()),
            series_title: None,
            season_number: None,
            episode_number: None,
            episode_title: None,
            entry_type: Some("MOVIE".to_string()),
        };
        let v = external_video_entity_json(&row);
        assert_eq!(v["profileId"], 2);
        assert_eq!(v["alternativeUrls"], "[]");
        assert_eq!(v["title"], "Clip");
        assert_eq!(v["seriesTitle"], Value::Null);
        assert_eq!(v["seasonNumber"], Value::Null);
        assert_eq!(v["entryType"], "MOVIE");
        assert!(v.get("sourceType").is_some());
    }
}
