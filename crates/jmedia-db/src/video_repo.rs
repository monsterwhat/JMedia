//! Video-database repositories: videos, series, media files, video progress/history,
//! per-profile playback session state, tracks and genres.
//!
//! Port of the Panache queries in `VideoService`, `VideoImportService`,
//! `VideoStateService`, `VideoHistoryService`, `ProfileSessionStateService` and
//! `VideoQueryService`.

use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use sqlx::{FromRow, SqlitePool};

use crate::music_repo::now_local_iso;

// ---------------------------------------------------------------- Video entity

fn ser_json_list<S: Serializer>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        None => serializer.serialize_none(),
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) => v.serialize(serializer),
            Err(_) => serializer.serialize_none(),
        },
    }
}

/// Full `Models.Video.Video` row. Field order matches the SQL column order.
#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoRow {
    pub id: i64,
    pub path: Option<String>,
    pub filename: Option<String>,
    #[serde(rename = "type")]
    #[sqlx(rename = "type")]
    pub video_type: Option<String>,
    #[serde(skip)]
    pub series_id: Option<i64>,
    pub content_type: Option<String>,
    pub season_suffix: Option<String>,
    pub title: Option<String>,
    pub series_title: Option<String>,
    pub episode_title: Option<String>,
    pub season_number: Option<i64>,
    pub season_name: Option<String>,
    pub episode_number: Option<i64>,
    pub folder: Option<String>,
    pub release_year: Option<i64>,
    pub description: Option<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub imdb_rating: f64,
    pub tmdb_rating: f64,
    pub metacritic_rating: Option<f64>,
    pub awards: Option<String>,
    pub user_rating: f64,
    pub mpaa_rating: Option<String>,
    pub vote_count: i64,
    pub popularity_score: f64,
    #[serde(rename = "genres", serialize_with = "ser_json_list")]
    pub genres_json: Option<String>,
    #[serde(rename = "directors", serialize_with = "ser_json_list")]
    pub directors_json: Option<String>,
    #[serde(rename = "writers", serialize_with = "ser_json_list")]
    pub writers_json: Option<String>,
    #[serde(rename = "cast", serialize_with = "ser_json_list")]
    pub cast_json: Option<String>,
    #[serde(rename = "productionCompanies", serialize_with = "ser_json_list")]
    pub production_companies_json: Option<String>,
    #[serde(rename = "networks", serialize_with = "ser_json_list")]
    pub networks_json: Option<String>,
    pub runtime_mins: Option<i64>,
    pub budget: Option<i64>,
    pub revenue: Option<i64>,
    pub status: Option<String>,
    pub original_language: Option<String>,
    pub production_countries: Option<String>,
    pub release_date: Option<String>,
    pub trailer_url: Option<String>,
    pub parents_guide: Option<String>,
    #[serde(rename = "akas", serialize_with = "ser_json_list")]
    pub akas_json: Option<String>,
    #[serde(rename = "keywords", serialize_with = "ser_json_list")]
    pub keywords_json: Option<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<String>,
    pub tvdb_id: Option<String>,
    pub collection_name: Option<String>,
    pub franchise_name: Option<String>,
    pub collection_order: Option<i64>,
    pub resolution: Option<String>,
    pub display_resolution: Option<String>,
    pub video_codec: Option<String>,
    pub video_profile: Option<String>,
    pub bitrate: i64,
    pub frame_rate: i64,
    pub aspect_ratio: f64,
    pub release_group: Option<String>,
    pub source: Option<String>,
    pub confidence_score: f64,
    pub audio_codec: Option<String>,
    pub audio_profile: Option<String>,
    pub audio_channels: i64,
    pub primary_audio_language: Option<String>,
    pub audio_bitrate: i64,
    pub container: Option<String>,
    pub format: Option<String>,
    pub duration: i64,
    pub size: i64,
    pub file_size: i64,
    pub media_hash: Option<String>,
    pub quality: Option<String>,
    pub last_modified: i64,
    pub thumbnail_path: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub fanart_path: Option<String>,
    pub logo_path: Option<String>,
    pub hero_path: Option<String>,
    pub still_path: Option<String>,
    pub default_subtitle_track_id: Option<i64>,
    pub preferred_subtitle_language: Option<String>,
    pub has_subtitles: bool,
    pub auto_select_subtitles: bool,
    pub default_audio_track_id: Option<i64>,
    pub preferred_audio_language: Option<String>,
    pub has_multiple_audio_track: bool,
    pub date_added: Option<String>,
    pub last_watched: Option<String>,
    pub date_modified: Option<String>,
    pub favorite: bool,
    pub favorited_at: Option<String>,
    pub user_rating_stars: i64,
    pub user_rating_date: Option<String>,
    pub user_notes: Option<String>,
    pub play_count: i64,
    pub average_playback_speed: f64,
    pub skip_intro_enabled: bool,
    pub autoplay_next: bool,
    pub intro_start: Option<f64>,
    pub intro_end: Option<f64>,
    pub outro_start: Option<f64>,
    pub outro_end: Option<f64>,
    pub recap_start: Option<f64>,
    pub recap_end: Option<f64>,
    pub show_imdb_id: Option<String>,
    pub is_active: bool,
    pub series_title_manually_edited: bool,
    pub title_manually_edited: bool,
    pub season_manually_edited: bool,
    pub episode_manually_edited: bool,
    pub metadata_ignored: Option<bool>,
    pub enrichment_status: Option<String>,
}

impl Default for VideoRow {
    fn default() -> Self {
        Self {
            id: 0,
            path: None,
            filename: None,
            video_type: None,
            series_id: None,
            content_type: None,
            season_suffix: None,
            title: None,
            series_title: None,
            episode_title: None,
            season_number: None,
            season_name: None,
            episode_number: None,
            folder: None,
            release_year: None,
            description: None,
            tagline: None,
            overview: None,
            imdb_rating: 0.0,
            tmdb_rating: 0.0,
            metacritic_rating: None,
            awards: None,
            user_rating: 0.0,
            mpaa_rating: None,
            vote_count: 0,
            popularity_score: 0.0,
            genres_json: None,
            directors_json: None,
            writers_json: None,
            cast_json: None,
            production_companies_json: None,
            networks_json: None,
            runtime_mins: None,
            budget: None,
            revenue: None,
            status: None,
            original_language: None,
            production_countries: None,
            release_date: None,
            trailer_url: None,
            parents_guide: None,
            akas_json: None,
            keywords_json: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            collection_name: None,
            franchise_name: None,
            collection_order: None,
            resolution: None,
            display_resolution: None,
            video_codec: None,
            video_profile: None,
            bitrate: 0,
            frame_rate: 0,
            aspect_ratio: 0.0,
            release_group: None,
            source: None,
            confidence_score: 0.0,
            audio_codec: None,
            audio_profile: None,
            audio_channels: 0,
            primary_audio_language: None,
            audio_bitrate: 0,
            container: None,
            format: None,
            duration: 0,
            size: 0,
            file_size: 0,
            media_hash: None,
            quality: None,
            last_modified: 0,
            thumbnail_path: None,
            poster_path: None,
            backdrop_path: None,
            fanart_path: None,
            logo_path: None,
            hero_path: None,
            still_path: None,
            default_subtitle_track_id: None,
            preferred_subtitle_language: None,
            has_subtitles: false,
            auto_select_subtitles: false,
            default_audio_track_id: None,
            preferred_audio_language: None,
            has_multiple_audio_track: false,
            date_added: None,
            last_watched: None,
            date_modified: None,
            favorite: false,
            favorited_at: None,
            user_rating_stars: 0,
            user_rating_date: None,
            user_notes: None,
            play_count: 0,
            average_playback_speed: 1.0,
            skip_intro_enabled: false,
            autoplay_next: false,
            intro_start: None,
            intro_end: None,
            outro_start: None,
            outro_end: None,
            recap_start: None,
            recap_end: None,
            show_imdb_id: None,
            is_active: true,
            series_title_manually_edited: false,
            title_manually_edited: false,
            season_manually_edited: false,
            episode_manually_edited: false,
            metadata_ignored: Some(false),
            enrichment_status: Some("NOT_ATTEMPTED".to_string()),
        }
    }
}

impl VideoRow {
    pub fn is_episode(&self) -> bool {
        self.video_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("episode"))
            .unwrap_or(false)
    }

    pub fn duration_seconds(&self) -> i64 {
        self.duration / 1000
    }

    /// Java entity JSON plus computed getters (`durationSeconds`) and the
    /// Lombok/Jackson `isActive` â†’ `active` alias, with transient fields present.
    pub fn to_json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "durationSeconds".to_string(),
                json!(self.duration_seconds()),
            );
            obj.insert("active".to_string(), json!(self.is_active));
            obj.insert("watchProgress".to_string(), Value::Null);
            obj.insert("watchProgressPercent".to_string(), Value::Null);
            obj.insert("watched".to_string(), Value::Null);
            obj.insert("displayEpisodeNumber".to_string(), Value::Null);
        }
        v
    }
}

const VIDEO_COLUMNS: &[(&str, &str)] = &[
    ("path", "path"),
    ("filename", "filename"),
    ("video_type", "type"),
    ("series_id", "series_id"),
    ("content_type", "content_type"),
    ("season_suffix", "season_suffix"),
    ("title", "title"),
    ("series_title", "series_title"),
    ("episode_title", "episode_title"),
    ("season_number", "season_number"),
    ("season_name", "season_name"),
    ("episode_number", "episode_number"),
    ("folder", "folder"),
    ("release_year", "release_year"),
    ("description", "description"),
    ("tagline", "tagline"),
    ("overview", "overview"),
    ("imdb_rating", "imdb_rating"),
    ("tmdb_rating", "tmdb_rating"),
    ("metacritic_rating", "metacritic_rating"),
    ("awards", "awards"),
    ("user_rating", "user_rating"),
    ("mpaa_rating", "mpaa_rating"),
    ("vote_count", "vote_count"),
    ("popularity_score", "popularity_score"),
    ("genres_json", "genres_json"),
    ("directors_json", "directors_json"),
    ("writers_json", "writers_json"),
    ("cast_json", "cast_json"),
    ("production_companies_json", "production_companies_json"),
    ("networks_json", "networks_json"),
    ("runtime_mins", "runtime_mins"),
    ("budget", "budget"),
    ("revenue", "revenue"),
    ("status", "status"),
    ("original_language", "original_language"),
    ("production_countries", "production_countries"),
    ("release_date", "release_date"),
    ("trailer_url", "trailer_url"),
    ("parents_guide", "parents_guide"),
    ("akas_json", "akas_json"),
    ("keywords_json", "keywords_json"),
    ("imdb_id", "imdb_id"),
    ("tmdb_id", "tmdb_id"),
    ("tvdb_id", "tvdb_id"),
    ("collection_name", "collection_name"),
    ("franchise_name", "franchise_name"),
    ("collection_order", "collection_order"),
    ("resolution", "resolution"),
    ("display_resolution", "display_resolution"),
    ("video_codec", "video_codec"),
    ("video_profile", "video_profile"),
    ("bitrate", "bitrate"),
    ("frame_rate", "frame_rate"),
    ("aspect_ratio", "aspect_ratio"),
    ("release_group", "release_group"),
    ("source", "source"),
    ("confidence_score", "confidence_score"),
    ("audio_codec", "audio_codec"),
    ("audio_profile", "audio_profile"),
    ("audio_channels", "audio_channels"),
    ("primary_audio_language", "primary_audio_language"),
    ("audio_bitrate", "audio_bitrate"),
    ("container", "container"),
    ("format", "format"),
    ("duration", "duration"),
    ("size", "size"),
    ("file_size", "file_size"),
    ("media_hash", "media_hash"),
    ("quality", "quality"),
    ("last_modified", "last_modified"),
    ("thumbnail_path", "thumbnail_path"),
    ("poster_path", "poster_path"),
    ("backdrop_path", "backdrop_path"),
    ("fanart_path", "fanart_path"),
    ("logo_path", "logo_path"),
    ("hero_path", "hero_path"),
    ("still_path", "still_path"),
    ("default_subtitle_track_id", "default_subtitle_track_id"),
    ("preferred_subtitle_language", "preferred_subtitle_language"),
    ("has_subtitles", "has_subtitles"),
    ("auto_select_subtitles", "auto_select_subtitles"),
    ("default_audio_track_id", "default_audio_track_id"),
    ("preferred_audio_language", "preferred_audio_language"),
    ("has_multiple_audio_track", "has_multiple_audio_track"),
    ("date_added", "date_added"),
    ("last_watched", "last_watched"),
    ("date_modified", "date_modified"),
    ("favorite", "favorite"),
    ("favorited_at", "favorited_at"),
    ("user_rating_stars", "user_rating_stars"),
    ("user_rating_date", "user_rating_date"),
    ("user_notes", "user_notes"),
    ("play_count", "play_count"),
    ("average_playback_speed", "average_playback_speed"),
    ("skip_intro_enabled", "skip_intro_enabled"),
    ("autoplay_next", "autoplay_next"),
    ("intro_start", "intro_start"),
    ("intro_end", "intro_end"),
    ("outro_start", "outro_start"),
    ("outro_end", "outro_end"),
    ("recap_start", "recap_start"),
    ("recap_end", "recap_end"),
    ("show_imdb_id", "show_imdb_id"),
    ("is_active", "is_active"),
    (
        "series_title_manually_edited",
        "series_title_manually_edited",
    ),
    ("title_manually_edited", "title_manually_edited"),
    ("season_manually_edited", "season_manually_edited"),
    ("episode_manually_edited", "episode_manually_edited"),
    ("metadata_ignored", "metadata_ignored"),
    ("enrichment_status", "enrichment_status"),
];

fn format_columns(prefix: &str) -> String {
    // "{prefix} table column list": commas for column names
    let names: Vec<String> = VIDEO_COLUMNS
        .iter()
        .map(|(_, col)| format!("{prefix}{col}"))
        .collect();
    names.join(", ")
}

fn select_video_sql(tail: &str) -> String {
    format!("SELECT id, {} FROM video {tail}", format_columns(""))
}

fn bind_video<'q>(
    q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    row: &VideoRow,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    let mut q = q;
    macro_rules! b {
        ($($f:ident),* $(,)?) => { $( q = q.bind(row.$f.clone()); )* };
    }
    b!(
        path,
        filename,
        video_type,
        series_id,
        content_type,
        season_suffix,
        title,
        series_title,
        episode_title,
        season_number,
        season_name,
        episode_number,
        folder,
        release_year,
        description,
        tagline,
        overview,
        imdb_rating,
        tmdb_rating,
        metacritic_rating,
        awards,
        user_rating,
        mpaa_rating,
        vote_count,
        popularity_score,
        genres_json,
        directors_json,
        writers_json,
        cast_json,
        production_companies_json,
        networks_json,
        runtime_mins,
        budget,
        revenue,
        status,
        original_language,
        production_countries,
        release_date,
        trailer_url,
        parents_guide,
        akas_json,
        keywords_json,
        imdb_id,
        tmdb_id,
        tvdb_id,
        collection_name,
        franchise_name,
        collection_order,
        resolution,
        display_resolution,
        video_codec,
        video_profile,
        bitrate,
        frame_rate,
        aspect_ratio,
        release_group,
        source,
        confidence_score,
        audio_codec,
        audio_profile,
        audio_channels,
        primary_audio_language,
        audio_bitrate,
        container,
        format,
        duration,
        size,
        file_size,
        media_hash,
        quality,
        last_modified,
        thumbnail_path,
        poster_path,
        backdrop_path,
        fanart_path,
        logo_path,
        hero_path,
        still_path,
        default_subtitle_track_id,
        preferred_subtitle_language,
        has_subtitles,
        auto_select_subtitles,
        default_audio_track_id,
        preferred_audio_language,
        has_multiple_audio_track,
        date_added,
        last_watched,
        date_modified,
        favorite,
        favorited_at,
        user_rating_stars,
        user_rating_date,
        user_notes,
        play_count,
        average_playback_speed,
        skip_intro_enabled,
        autoplay_next,
        intro_start,
        intro_end,
        outro_start,
        outro_end,
        recap_start,
        recap_end,
        show_imdb_id,
        is_active,
        series_title_manually_edited,
        title_manually_edited,
        season_manually_edited,
        episode_manually_edited,
        metadata_ignored,
        enrichment_status,
    );
    q
}

pub async fn insert_video(pool: &SqlitePool, row: &VideoRow) -> Result<i64, sqlx::Error> {
    let placeholders: Vec<String> = (1..=VIDEO_COLUMNS.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO video ({}) VALUES ({})",
        format_columns(""),
        placeholders.join(", ")
    );
    let q = sqlx::query(sqlx::AssertSqlSafe(sql));
    let q = bind_video(q, row);
    let res = q.execute(pool).await?;
    Ok(res.last_insert_rowid())
}

pub async fn update_video(pool: &SqlitePool, row: &VideoRow) -> Result<(), sqlx::Error> {
    let sets: Vec<String> = VIDEO_COLUMNS
        .iter()
        .enumerate()
        .map(|(i, (_, col))| format!("{col} = ?{}", i + 2))
        .collect();
    let sql = format!("UPDATE video SET {} WHERE id = ?1", sets.join(", "));
    let q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(row.id);
    let q = bind_video(q, row);
    q.execute(pool).await?;
    Ok(())
}

pub async fn save_video(pool: &SqlitePool, row: &mut VideoRow) -> Result<i64, sqlx::Error> {
    if row.id == 0 {
        row.id = insert_video(pool, row).await?;
    } else {
        update_video(pool, row).await?;
    }
    Ok(row.id)
}

/// Outbound sync builder query: active videos, optionally modified after a sync
/// timestamp, with optional limit (ORDER BY id).
pub async fn list_videos_for_sync(
    pool: &SqlitePool,
    limit: i64,
    last_sync: Option<&str>,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let mut tail = String::from("WHERE is_active = 1");
    if last_sync.is_some() {
        tail.push_str(" AND date_modified > ?1");
    }
    tail.push_str(" ORDER BY id");
    if limit > 0 {
        tail.push_str(if last_sync.is_some() {
            " LIMIT ?2"
        } else {
            " LIMIT ?1"
        });
    }
    let mut q = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(&tail)));
    if let Some(last) = last_sync {
        q = q.bind(last);
    }
    if limit > 0 {
        q = q.bind(limit);
    }
    q.fetch_all(pool).await
}

pub async fn find_video(pool: &SqlitePool, id: i64) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql("WHERE id = ?1")))
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn find_video_by_path(
    pool: &SqlitePool,
    path: &str,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE path = ?1 LIMIT 1",
    )))
    .bind(path)
    .fetch_optional(pool)
    .await
}

pub async fn find_videos_by_ids(
    pool: &SqlitePool,
    ids: &[i64],
) -> Result<Vec<VideoRow>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let payload = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string());
    let rows = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE id IN (SELECT value FROM json_each(?1))",
    )))
    .bind(payload)
    .fetch_all(pool)
    .await?;
    let mut map: std::collections::HashMap<i64, VideoRow> =
        rows.into_iter().map(|v| (v.id, v)).collect();
    Ok(ids.iter().filter_map(|id| map.remove(id)).collect())
}

pub async fn list_all_videos(pool: &SqlitePool) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql("ORDER BY id")))
        .fetch_all(pool)
        .await
}

pub async fn list_videos_by_type(
    pool: &SqlitePool,
    video_type: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE type = ?1 ORDER BY id",
    )))
    .bind(video_type)
    .fetch_all(pool)
    .await
}

pub async fn list_videos_paginated(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let offset = ((page - 1).max(0)) * limit.max(1);
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "ORDER BY id LIMIT ?1 OFFSET ?2",
    )))
    .bind(limit.max(1))
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// Episodes of a series row (`series = ?1 AND (contentType IS NULL OR contentType = 'episode')`).
pub async fn list_episodes_by_series_id(
    pool: &SqlitePool,
    series_id: i64,
    limit: Option<i64>,
    offset: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let base = "WHERE series_id = ?1 AND (content_type IS NULL OR content_type = 'episode') ORDER BY season_number ASC, episode_number ASC";
    match limit {
        Some(lim) => {
            let sql = format!("{} LIMIT ?2 OFFSET ?3", select_video_sql(base));
            sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
                .bind(series_id)
                .bind(lim)
                .bind(offset)
                .fetch_all(pool)
                .await
        }
        None => {
            sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(base)))
                .bind(series_id)
                .fetch_all(pool)
                .await
        }
    }
}

/// Newest active videos added after `since` (`VideoService.findAddedSince`).
pub async fn list_videos_added_since(
    pool: &SqlitePool,
    since: &str,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE date_added > ?1 AND is_active = 1 ORDER BY date_added DESC LIMIT ?2",
    )))
    .bind(since)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Xtream episode query for one series FK with the regular-episode content filter,
/// ordered season/episode NULLS LAST.
pub async fn list_episodes_by_series_id_xtream(
    pool: &SqlitePool,
    series_id: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_id = ?1 AND type = 'episode' AND (content_type IS NULL OR content_type = 'episode') \
         ORDER BY (season_number IS NULL) ASC, season_number ASC, (episode_number IS NULL) ASC, episode_number ASC",
    )))
    .bind(series_id)
    .fetch_all(pool)
    .await
}

/// Xtream episode query by series title, optionally with the content_type filter.
pub async fn list_episodes_by_series_title_xtream(
    pool: &SqlitePool,
    title: &str,
    content_filtered: bool,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let filter = if content_filtered {
        " AND (content_type IS NULL OR content_type = 'episode')"
    } else {
        ""
    };
    let tail = format!(
        "WHERE series_title = ?1 AND type = 'episode'{filter} ORDER BY (season_number IS NULL) ASC, \
         season_number ASC, (episode_number IS NULL) ASC, episode_number ASC"
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(&tail)))
        .bind(title)
        .fetch_all(pool)
        .await
}

/// Xtream episode fallback query for one series FK without the content_type filter.
pub async fn list_episodes_by_series_id_unfiltered(
    pool: &SqlitePool,
    series_id: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_id = ?1 AND type = 'episode' ORDER BY (season_number IS NULL) ASC, \
         season_number ASC, (episode_number IS NULL) ASC, episode_number ASC",
    )))
    .bind(series_id)
    .fetch_all(pool)
    .await
}

/// Movies joined to a VideoGenre row by genre id, ordered by popularity desc.
pub async fn list_movies_by_genre_id_join(
    pool: &SqlitePool,
    genre_id: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE type = 'movie' AND id IN (SELECT video_id FROM video_genres WHERE genre_id = ?1) \
         ORDER BY popularity_score DESC",
    )))
    .bind(genre_id)
    .fetch_all(pool)
    .await
}

/// `VideoService.findByGenre` movie half: active videos joined to `video_genres`
/// for `genre_id`, ordered by relevance DESC then popularity DESC.
pub async fn list_genre_movies_all(
    pool: &SqlitePool,
    genre_id: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE is_active = 1 AND id IN (SELECT video_id FROM video_genres WHERE genre_id = ?1) \
         ORDER BY COALESCE((SELECT MAX(vg.relevance) FROM video_genres vg \
                            WHERE vg.video_id = video.id AND vg.genre_id = ?1), 0) DESC, \
                  COALESCE(popularity_score, 0) DESC, id ASC",
    )))
    .bind(genre_id)
    .fetch_all(pool)
    .await
}

/// Series titles whose `genres` element collection contains `genre_name`
/// (case-sensitive membership, matching JPQL `:genreName MEMBER OF s.genres`).
pub async fn list_series_titles_matching_genre(
    pool: &SqlitePool,
    genre_name: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT title, genres_json FROM series ORDER BY id")
            .fetch_all(pool)
            .await?;
    let mut titles = Vec::new();
    for (title, genres_json) in rows {
        let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        let Some(raw) = genres_json.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if items
            .iter()
            .any(|item| item.as_str().is_some_and(|name| name == genre_name))
        {
            titles.push(title);
        }
    }
    Ok(titles)
}

/// Active episode rows for the given series titles (Java `IN :seriesTitles`
/// query). H2 returns the rows ordered by `seriesTitle` via its index, so sort
/// the same way (then by id within a series) to keep episode/carousel ordering
/// and the per-series representative identical.
pub async fn list_active_episodes_for_series_titles(
    pool: &SqlitePool,
    titles: &[String],
) -> Result<Vec<VideoRow>, sqlx::Error> {
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders: Vec<String> = (1..=titles.len()).map(|i| format!("?{i}")).collect();
    let tail = format!(
        "WHERE is_active = 1 AND type = 'episode' AND series_title IN ({}) \
         ORDER BY series_title ASC, id ASC",
        placeholders.join(", ")
    );
    let mut query = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(&tail)));
    for title in titles {
        query = query.bind(title);
    }
    query.fetch_all(pool).await
}

/// `VideoService.findByMultipleGenres`: active videos that have at least one
/// `video_genres` row whose genre slug is in `slugs`, ordered by popularity
/// DESC then release year DESC.
pub async fn list_videos_for_genre_slugs_page(
    pool: &SqlitePool,
    slugs: &[String],
    limit: i64,
    offset: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    if slugs.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let placeholders: Vec<String> = (1..=slugs.len()).map(|i| format!("?{i}")).collect();
    let limit_idx = slugs.len() + 1;
    let offset_idx = slugs.len() + 2;
    let tail = format!(
        "WHERE is_active = 1 AND id IN (SELECT vg.video_id FROM video_genres vg \
         JOIN genre g ON vg.genre_id = g.id WHERE g.slug IN ({})) \
         ORDER BY COALESCE(popularity_score, 0) DESC, release_year DESC, id ASC \
         LIMIT ?{limit_idx} OFFSET ?{offset_idx}",
        placeholders.join(", ")
    );
    let mut query = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(&tail)));
    for slug in slugs {
        query = query.bind(slug);
    }
    query.bind(limit).bind(offset.max(0)).fetch_all(pool).await
}

/// Count counterpart of [`list_videos_for_genre_slugs_page`].
pub async fn count_videos_for_genre_slugs(
    pool: &SqlitePool,
    slugs: &[String],
) -> Result<i64, sqlx::Error> {
    if slugs.is_empty() {
        return Ok(0);
    }
    let placeholders: Vec<String> = (1..=slugs.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "SELECT COUNT(DISTINCT vg.video_id) FROM video_genres vg \
         JOIN genre g ON vg.genre_id = g.id \
         WHERE g.slug IN ({}) AND vg.video_id IN (SELECT id FROM video WHERE is_active = 1)",
        placeholders.join(", ")
    );
    let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
    for slug in slugs {
        query = query.bind(slug);
    }
    query.fetch_one(pool).await
}

/// `Video.find("seriesTitle = ?1 and isActive = true").firstResult()`.
pub async fn find_first_active_video_by_series_title(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND is_active = 1 ORDER BY id LIMIT 1",
    )))
    .bind(series_title)
    .fetch_optional(pool)
    .await
}

/// `Video.find("seriesTitle = ?1 and seasonNumber = ?2 and isActive = true").firstResult()`.
pub async fn find_first_active_video_by_series_and_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: i64,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND season_number = ?2 AND is_active = 1 ORDER BY id LIMIT 1",
    )))
    .bind(series_title)
    .bind(season_number)
    .fetch_optional(pool)
    .await
}

/// `Series.find("imdbId", imdbId)` first result (VideoLinkResolver).
pub async fn find_series_by_imdb_id(
    pool: &SqlitePool,
    imdb_id: &str,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE imdb_id = ?1 ORDER BY id LIMIT 1"
    )))
    .bind(imdb_id)
    .fetch_optional(pool)
    .await
}

/// `Series.find("tvdbId", tvdbId)` first result (VideoLinkResolver).
pub async fn find_series_by_tvdb_id(
    pool: &SqlitePool,
    tvdb_id: i64,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE tvdb_id = ?1 ORDER BY id LIMIT 1"
    )))
    .bind(tvdb_id)
    .fetch_optional(pool)
    .await
}

/// `Video.count("seriesTitle = ?1 and type = 'episode'")` (VideoLinkResolver).
pub async fn count_episodes_by_series_title(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM video WHERE series_title = ?1 AND type = 'episode'")
        .bind(series_title)
        .fetch_one(pool)
        .await
}

/// `Video.find("type = 'movie' and imdbId = ?1").firstResult()`.
pub async fn find_movie_by_imdb_id(
    pool: &SqlitePool,
    imdb_id: &str,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE type = 'movie' AND imdb_id = ?1 ORDER BY id LIMIT 1",
    )))
    .bind(imdb_id)
    .fetch_optional(pool)
    .await
}

pub async fn exists_movie_with_tmdb_id(
    pool: &SqlitePool,
    tmdb_id: &str,
) -> Result<bool, sqlx::Error> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM video WHERE type = 'movie' AND tmdb_id = ?1")
            .bind(tmdb_id)
            .fetch_one(pool)
            .await?;
    Ok(count > 0)
}

pub async fn exists_series_with_tmdb_id(
    pool: &SqlitePool,
    tmdb_id: i64,
) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE tmdb_id = ?1")
        .bind(tmdb_id)
        .fetch_one(pool)
        .await?;
    Ok(count > 0)
}

/// `Video.find("type = 'movie' and tmdbId = ?1").firstResult()`.
pub async fn find_movie_by_tmdb_id(
    pool: &SqlitePool,
    tmdb_id: &str,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE type = 'movie' AND tmdb_id = ?1 ORDER BY id LIMIT 1",
    )))
    .bind(tmdb_id)
    .fetch_optional(pool)
    .await
}

/// `Video.find("seriesTitle = ?1 and type = 'episode' and seasonNumber = ?2 and episodeNumber = ?3 order by id")`.
pub async fn find_episode_by_series_season_episode(
    pool: &SqlitePool,
    series_title: &str,
    season: i64,
    episode: i64,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND type = 'episode' AND season_number = ?2 \
         AND episode_number = ?3 ORDER BY id LIMIT 1",
    )))
    .bind(series_title)
    .bind(season)
    .bind(episode)
    .fetch_optional(pool)
    .await
}

pub async fn list_series_by_tmdb_id(
    pool: &SqlitePool,
    tmdb_id: i64,
) -> Result<Vec<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE tmdb_id = ?1 ORDER BY id"
    )))
    .bind(tmdb_id)
    .fetch_all(pool)
    .await
}

pub async fn list_series_by_title_all(
    pool: &SqlitePool,
    title: &str,
) -> Result<Vec<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE title = ?1 ORDER BY id"
    )))
    .bind(title)
    .fetch_all(pool)
    .await
}

pub async fn list_videos_by_content_type(
    pool: &SqlitePool,
    content_type: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = format!(
        "{} LIMIT ?2 OFFSET ?3",
        select_video_sql("WHERE content_type = ?1 ORDER BY title ASC")
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(content_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
}

pub async fn count_videos_by_content_type(
    pool: &SqlitePool,
    content_type: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM video WHERE content_type = ?1")
        .bind(content_type)
        .fetch_one(pool)
        .await
}

pub async fn count_videos_by_type(pool: &SqlitePool, video_type: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM video WHERE type = ?1")
        .bind(video_type)
        .fetch_one(pool)
        .await
}

/// Movies newest-first (`find("type = ?1 ORDER BY id DESC").page(...)`).
pub async fn list_movies_paginated(
    pool: &SqlitePool,
    limit: i64,
    offset: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = format!(
        "{} LIMIT ?1 OFFSET ?2",
        select_video_sql("WHERE type = 'movie' ORDER BY id DESC")
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
}

pub async fn delete_video_cascade(pool: &SqlitePool, video: &VideoRow) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM video_progress WHERE video_id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM video_genres WHERE video_id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM collection_entry WHERE video_id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM subtitle_track WHERE video_id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM audio_track WHERE video_id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    if let Some(path) = video.path.as_deref()
        && let Some(mf) = find_media_file_by_path(pool, path).await?
    {
        sqlx::query("DELETE FROM video_history WHERE media_file_id = ?1")
            .bind(mf.id)
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM media_file WHERE id = ?1")
            .bind(mf.id)
            .execute(pool)
            .await?;
    }
    sqlx::query("DELETE FROM video WHERE id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Next/previous episode lookups (`getNextEpisode` / `getPreviousEpisode`).
pub async fn find_next_episode_same_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
    episode_number: i64,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND season_number = ?2 AND episode_number > ?3 AND type = 'episode' \
         ORDER BY episode_number ASC LIMIT 1",
    )))
    .bind(series_title)
    .bind(season_number)
    .bind(episode_number)
    .fetch_optional(pool)
    .await
}

pub async fn find_next_episode_next_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: i64,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND season_number > ?2 AND type = 'episode' \
         ORDER BY season_number ASC, episode_number ASC LIMIT 1",
    )))
    .bind(series_title)
    .bind(season_number)
    .fetch_optional(pool)
    .await
}

pub async fn find_prev_episode_same_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
    episode_number: i64,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND season_number = ?2 AND episode_number < ?3 AND type = 'episode' \
         ORDER BY episode_number DESC LIMIT 1",
    )))
    .bind(series_title)
    .bind(season_number)
    .bind(episode_number)
    .fetch_optional(pool)
    .await
}

pub async fn find_prev_episode_prev_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: i64,
) -> Result<Option<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 AND season_number < ?2 AND type = 'episode' \
         ORDER BY season_number DESC, episode_number DESC LIMIT 1",
    )))
    .bind(series_title)
    .bind(season_number)
    .fetch_optional(pool)
    .await
}

/// Distinct series titles of episodes (sorted case-insensitively).
pub async fn distinct_episode_series_titles(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let mut titles: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT series_title FROM video WHERE type = 'episode' AND series_title IS NOT NULL AND TRIM(series_title) <> ''",
    )
    .fetch_all(pool)
    .await?;
    titles.sort_by_key(|t| t.to_lowercase());
    Ok(titles)
}

pub async fn distinct_seasons_for_series(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Vec<Option<i64>>, sqlx::Error> {
    // Java maps `v.seasonNumber` without filtering; nulls stay in the list.
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT DISTINCT season_number FROM video WHERE type = 'episode' AND series_title = ?1",
    )
    .bind(series_title)
    .fetch_all(pool)
    .await
}

pub async fn episodes_for_series_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE type = 'episode' AND series_title = ?1 AND season_number = ?2 ORDER BY episode_number ASC",
    )))
    .bind(series_title)
    .bind(season_number)
    .fetch_all(pool)
    .await
}

/// `VideoService.findEpisodesForSeason`: active episodes of a series season in the
/// series root folder (folder null/blank), ordered by episode number.
pub async fn find_episodes_for_season_reload(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let tail = if season_number.is_some() {
        "WHERE type = 'episode' AND series_title = ?1 AND season_number = ?2 \
         AND (folder IS NULL OR folder = '') AND is_active = 1 \
         AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
         ORDER BY episode_number ASC"
    } else {
        "WHERE type = 'episode' AND series_title = ?1 AND season_number IS NULL \
         AND (folder IS NULL OR folder = '') AND is_active = 1 \
         AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
         ORDER BY episode_number ASC"
    };
    let mut q = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(tail)));
    q = q.bind(series_title);
    if let Some(season) = season_number {
        q = q.bind(season);
    }
    q.fetch_all(pool).await
}

/// Persist `Series.seasonEpisodeCounts` (excluded from `SeriesFields` so the
/// generic series update API never touches it).
pub async fn update_series_season_episode_counts(
    pool: &SqlitePool,
    id: i64,
    json: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET season_episode_counts = ?2 WHERE id = ?1")
        .bind(id)
        .bind(json)
        .execute(pool)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- Series

fn ser_json_set<S: Serializer>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error> {
    ser_json_list(value, serializer)
}

#[derive(Debug, Clone, Default, FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesRow {
    pub id: i64,
    pub logo_path: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub hero_path: Option<String>,
    pub fanart_path: Option<String>,
    pub still_path: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    #[serde(rename = "genres", serialize_with = "ser_json_set")]
    pub genres_json: Option<String>,
    #[serde(rename = "directors", serialize_with = "ser_json_set")]
    pub directors_json: Option<String>,
    #[serde(rename = "writers", serialize_with = "ser_json_set")]
    pub writers_json: Option<String>,
    #[serde(rename = "cast", serialize_with = "ser_json_set")]
    pub cast_json: Option<String>,
    #[serde(rename = "productionCompanies", serialize_with = "ser_json_set")]
    pub production_companies_json: Option<String>,
    #[serde(rename = "networks", serialize_with = "ser_json_set")]
    pub networks_json: Option<String>,
    pub imdb_rating: Option<f64>,
    pub tmdb_rating: Option<f64>,
    pub metacritic_rating: Option<f64>,
    pub vote_count: Option<i64>,
    pub popularity_score: Option<f64>,
    pub release_year: Option<i64>,
    pub runtime_mins: Option<i64>,
    pub mpaa_rating: Option<String>,
    pub status: Option<String>,
    pub original_language: Option<String>,
    pub production_countries: Option<String>,
    pub release_date: Option<String>,
    pub trailer_url: Option<String>,
    pub parents_guide: Option<String>,
    pub season_episode_counts: Option<String>,
    pub absolute_season_lengths: Option<String>,
    pub force_absolute_numbering: Option<bool>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub budget: Option<i64>,
    pub revenue: Option<i64>,
    pub collection_name: Option<String>,
    pub franchise_name: Option<String>,
    #[serde(rename = "akas", serialize_with = "ser_json_set")]
    pub akas_json: Option<String>,
    #[serde(rename = "keywords", serialize_with = "ser_json_set")]
    pub keywords_json: Option<String>,
}

const SERIES_COLS: &str = "id, logo_path, poster_path, backdrop_path, hero_path, fanart_path, still_path, title, \
    description, tagline, overview, genres_json, directors_json, writers_json, cast_json, \
    production_companies_json, networks_json, imdb_rating, tmdb_rating, metacritic_rating, vote_count, \
    popularity_score, release_year, runtime_mins, mpaa_rating, status, original_language, \
    production_countries, release_date, trailer_url, parents_guide, season_episode_counts, \
    absolute_season_lengths, force_absolute_numbering, imdb_id, tmdb_id, tvdb_id, budget, revenue, \
    collection_name, franchise_name, akas_json, keywords_json";

pub async fn find_series(pool: &SqlitePool, id: i64) -> Result<Option<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn find_series_by_title(
    pool: &SqlitePool,
    title: &str,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE title = ?1 LIMIT 1"
    )))
    .bind(title)
    .fetch_optional(pool)
    .await
}

pub async fn find_series_by_title_case_insensitive(
    pool: &SqlitePool,
    title: &str,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series WHERE LOWER(title) = LOWER(?1) LIMIT 1"
    )))
    .bind(title)
    .fetch_optional(pool)
    .await
}

/// Find or create a series by display title (sets `release_year` when new/missing).
pub async fn ensure_series(
    pool: &SqlitePool,
    title: &str,
    release_year: Option<i64>,
) -> Result<SeriesRow, sqlx::Error> {
    if let Some(existing) = find_series_by_title(pool, title).await? {
        if existing.release_year.is_none() && release_year.is_some() {
            sqlx::query("UPDATE series SET release_year = ?2 WHERE id = ?1")
                .bind(existing.id)
                .bind(release_year)
                .execute(pool)
                .await?;
            if let Some(updated) = find_series(pool, existing.id).await? {
                return Ok(updated);
            }
        }
        return Ok(existing);
    }
    let res = sqlx::query("INSERT INTO series (title, release_year) VALUES (?1, ?2)")
        .bind(title)
        .bind(release_year)
        .execute(pool)
        .await?;
    let id = res.last_insert_rowid();
    find_series(pool, id).await?.ok_or(sqlx::Error::RowNotFound)
}

/// Apply folder-name provider hints to an existing series
/// (`UnifiedVideoEntityCreationService.applyProviderHint`).
pub async fn update_series_provider_hints(
    pool: &SqlitePool,
    id: i64,
    tmdb_id: Option<i64>,
    imdb_id: Option<&str>,
    tvdb_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET tmdb_id = ?2, imdb_id = ?3, tvdb_id = ?4 WHERE id = ?1")
        .bind(id)
        .bind(tmdb_id)
        .bind(imdb_id)
        .bind(tvdb_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn list_all_series(pool: &SqlitePool) -> Result<Vec<SeriesRow>, sqlx::Error> {
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series ORDER BY id"
    )))
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------- MediaFile

#[derive(Debug, Clone, FromRow, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFileRow {
    pub id: i64,
    pub path: Option<String>,
    pub size: i64,
    pub last_modified: i64,
    pub media_hash: Option<String>,
    #[serde(rename = "type")]
    #[sqlx(rename = "type")]
    pub file_type: Option<String>,
    pub duration_seconds: i64,
    pub width: i64,
    pub height: i64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container_format: Option<String>,
    pub bitrate: i64,
    pub frame_rate: f64,
    pub pixel_format: Option<String>,
    pub audio_channels: i64,
    pub audio_language: Option<String>,
    pub subtitle_languages: Option<String>,
    pub aspect_ratio: Option<String>,
    pub has_multiple_audio_tracks: bool,
    pub has_embedded_subtitles: bool,
    pub release_group: Option<String>,
    pub source: Option<String>,
}

impl Default for MediaFileRow {
    fn default() -> Self {
        Self {
            id: 0,
            path: None,
            size: 0,
            last_modified: 0,
            media_hash: None,
            file_type: Some("video".to_string()),
            duration_seconds: 0,
            width: 0,
            height: 0,
            video_codec: None,
            audio_codec: None,
            container_format: None,
            bitrate: 0,
            frame_rate: 0.0,
            pixel_format: None,
            audio_channels: 0,
            audio_language: None,
            subtitle_languages: None,
            aspect_ratio: None,
            has_multiple_audio_tracks: false,
            has_embedded_subtitles: false,
            release_group: None,
            source: None,
        }
    }
}

impl MediaFileRow {
    pub fn resolution_string(&self) -> String {
        format!("{}x{}", self.width, self.height)
    }

    pub fn quality_indicator(&self) -> &'static str {
        if self.width >= 3840 {
            "4K"
        } else if self.width >= 2560 {
            "2K"
        } else if self.width >= 1920 {
            "1080p"
        } else if self.width >= 1280 {
            "720p"
        } else {
            "SD"
        }
    }
}

const MEDIA_FILE_COLS: &str = "id, path, size, last_modified, media_hash, type, duration_seconds, width, height, \
    video_codec, audio_codec, container_format, bitrate, frame_rate, pixel_format, audio_channels, \
    audio_language, subtitle_languages, aspect_ratio, has_multiple_audio_tracks, has_embedded_subtitles, \
    release_group, source";

pub async fn find_media_file_by_path(
    pool: &SqlitePool,
    path: &str,
) -> Result<Option<MediaFileRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaFileRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_FILE_COLS} FROM media_file WHERE path = ?1 LIMIT 1"
    )))
    .bind(path)
    .fetch_optional(pool)
    .await
}

pub async fn find_media_file_by_id(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<MediaFileRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaFileRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_FILE_COLS} FROM media_file WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

fn bind_media_file<'q>(
    q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    mf: &MediaFileRow,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    q.bind(mf.path.clone())
        .bind(mf.size)
        .bind(mf.last_modified)
        .bind(mf.media_hash.clone())
        .bind(mf.file_type.clone())
        .bind(mf.duration_seconds)
        .bind(mf.width)
        .bind(mf.height)
        .bind(mf.video_codec.clone())
        .bind(mf.audio_codec.clone())
        .bind(mf.container_format.clone())
        .bind(mf.bitrate)
        .bind(mf.frame_rate)
        .bind(mf.pixel_format.clone())
        .bind(mf.audio_channels)
        .bind(mf.audio_language.clone())
        .bind(mf.subtitle_languages.clone())
        .bind(mf.aspect_ratio.clone())
        .bind(mf.has_multiple_audio_tracks)
        .bind(mf.has_embedded_subtitles)
        .bind(mf.release_group.clone())
        .bind(mf.source.clone())
}

pub async fn insert_media_file(pool: &SqlitePool, mf: &MediaFileRow) -> Result<i64, sqlx::Error> {
    let sql = "INSERT INTO media_file (path, size, last_modified, media_hash, type, duration_seconds, width, height, \
         video_codec, audio_codec, container_format, bitrate, frame_rate, pixel_format, audio_channels, \
         audio_language, subtitle_languages, aspect_ratio, has_multiple_audio_tracks, has_embedded_subtitles, \
         release_group, source) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
         ?18, ?19, ?20, ?21, ?22)";
    let res = bind_media_file(sqlx::query(sql), mf).execute(pool).await?;
    Ok(res.last_insert_rowid())
}

pub async fn update_media_file(pool: &SqlitePool, mf: &MediaFileRow) -> Result<(), sqlx::Error> {
    let sql = "UPDATE media_file SET path = ?2, size = ?3, last_modified = ?4, media_hash = ?5, type = ?6, \
         duration_seconds = ?7, width = ?8, height = ?9, video_codec = ?10, audio_codec = ?11, \
         container_format = ?12, bitrate = ?13, frame_rate = ?14, pixel_format = ?15, audio_channels = ?16, \
         audio_language = ?17, subtitle_languages = ?18, aspect_ratio = ?19, has_multiple_audio_tracks = ?20, \
         has_embedded_subtitles = ?21, release_group = ?22, source = ?23 WHERE id = ?1";
    bind_media_file(sqlx::query(sql).bind(mf.id), mf)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn save_media_file(pool: &SqlitePool, mf: &mut MediaFileRow) -> Result<i64, sqlx::Error> {
    if mf.id == 0 {
        mf.id = insert_media_file(pool, mf).await?;
    } else {
        update_media_file(pool, mf).await?;
    }
    Ok(mf.id)
}

pub async fn list_all_media_files(pool: &SqlitePool) -> Result<Vec<MediaFileRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaFileRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_FILE_COLS} FROM media_file ORDER BY id"
    )))
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------- Video progress / history

#[derive(Debug, Clone, FromRow)]
pub struct VideoStateRow {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub video_id: Option<i64>,
    pub current_time: f64,
    pub watch_progress: Option<f64>,
    pub watched: Option<bool>,
    pub last_updated: Option<String>,
    pub favorite: Option<bool>,
    pub favorited_at: Option<String>,
}

const VIDEO_STATE_COLS: &str = "id, profile_id, video_id, \"current_time\", watch_progress, watched, last_updated, favorite, favorited_at";

pub async fn find_video_state(
    pool: &SqlitePool,
    profile_id: i64,
    video_id: i64,
) -> Result<Option<VideoStateRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoStateRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {VIDEO_STATE_COLS} FROM video_progress WHERE profile_id = ?1 AND video_id = ?2"
    )))
    .bind(profile_id)
    .bind(video_id)
    .fetch_optional(pool)
    .await
}

pub async fn get_or_create_video_state(
    pool: &SqlitePool,
    profile_id: i64,
    video_id: i64,
) -> Result<VideoStateRow, sqlx::Error> {
    if let Some(row) = find_video_state(pool, profile_id, video_id).await? {
        return Ok(row);
    }
    sqlx::query("INSERT OR IGNORE INTO video_progress (profile_id, video_id) VALUES (?1, ?2)")
        .bind(profile_id)
        .bind(video_id)
        .execute(pool)
        .await?;
    find_video_state(pool, profile_id, video_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

/// `VideoStateService.applyProgress` rules (pure): reports under 1s never replace real
/// progress; watched is sticky once >= 95%.
pub fn apply_progress_rules(
    state: &mut VideoStateRow,
    current_time_seconds: f64,
    duration_seconds: f64,
) -> bool {
    if current_time_seconds < 1.0 && state.current_time >= 1.0 {
        return false;
    }
    state.current_time = current_time_seconds;
    if duration_seconds > 0.0 {
        state.watch_progress = Some((current_time_seconds / duration_seconds).min(1.0));
        if state.watch_progress.unwrap_or(0.0) >= 0.95 {
            state.watched = Some(true);
        }
    }
    true
}

pub async fn update_video_progress(
    pool: &SqlitePool,
    profile_id: i64,
    video_id: i64,
    current_time_seconds: f64,
) -> Result<(), sqlx::Error> {
    let Some(video) = find_video(pool, video_id).await? else {
        return Ok(());
    };
    let mut state = get_or_create_video_state(pool, profile_id, video_id).await?;
    let duration_seconds = video.duration as f64 / 1000.0;
    if !apply_progress_rules(&mut state, current_time_seconds, duration_seconds) {
        return Ok(());
    }
    let now = now_local_iso();
    sqlx::query(
        "UPDATE video_progress SET \"current_time\" = ?3, watch_progress = ?4, watched = ?5, last_updated = ?6 WHERE profile_id = ?1 AND video_id = ?2",
    )
    .bind(profile_id)
    .bind(video_id)
    .bind(state.current_time)
    .bind(state.watch_progress)
    .bind(state.watched.unwrap_or(false))
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Resume time in seconds for a video (`VideoService.getResumeTime`).
/// Java reads through `videoStateService.getOrCreate`, so the lookup
/// materializes default `video_progress` row when missing; a lookup failure
/// logs a warning and resumes at 0.
pub async fn get_resume_time(
    pool: &SqlitePool,
    profile_id: i64,
    video_id: i64,
    duration_seconds: i64,
) -> Result<f64, sqlx::Error> {
    let state = match get_or_create_video_state(pool, profile_id, video_id).await {
        Ok(state) => state,
        Err(e) => {
            tracing::warn!("Could not load resumeTime for video {}: {}", video_id, e);
            return Ok(0.0);
        }
    };
    let mut resume = 0.0;
    if state.current_time > 0.0 {
        resume = state.current_time;
    } else if let Some(wp) = state.watch_progress
        && wp > 0.0
        && wp < 0.95
    {
        resume = wp * duration_seconds as f64;
    }
    if resume > 0.0 && duration_seconds > 0 && (resume / duration_seconds as f64) >= 0.95 {
        resume = 0.0;
    }
    Ok(resume)
}

/// In-progress videos for a profile, newest first (watchProgress in (0, 0.95)).
pub async fn list_in_progress_video_states(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<VideoStateRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoStateRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {VIDEO_STATE_COLS} FROM video_progress WHERE profile_id = ?1 AND watch_progress > 0 AND watch_progress < 0.95 \
         ORDER BY last_updated DESC"
    )))
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

pub async fn clear_video_states_for_profile(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM video_progress WHERE profile_id = ?1")
        .bind(profile_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Per-profile watchlist as video rows + total (`VideoQueryService.findWatchlistPaginated`).
pub async fn find_watchlist_paginated(
    pool: &SqlitePool,
    profile_id: i64,
    search: &str,
    page: i64,
    limit: i64,
) -> Result<(Vec<VideoRow>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.clamp(1, 500);
    let offset = (page - 1) * limit;
    let search = search.to_lowercase();
    let search = search.as_str();
    let like = if search.trim().is_empty() {
        String::new()
    } else {
        format!("%{search}%")
    };
    let search_active = if search.trim().is_empty() { 0i64 } else { 1i64 };
    let cols = format_columns("v.");
    let search_clause = "AND (?4 = 0 OR LOWER(COALESCE(v.title,'')) LIKE ?3 \
         OR LOWER(COALESCE(v.series_title,'')) LIKE ?3 \
         OR LOWER(COALESCE(v.episode_title,'')) LIKE ?3 \
         OR LOWER(COALESCE(v.description,'')) LIKE ?3 \
         OR LOWER(COALESCE(v.overview,'')) LIKE ?3 \
         OR LOWER(COALESCE(v.filename,'')) LIKE ?3)";
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM video_progress vp JOIN video v ON v.id = vp.video_id \
         WHERE vp.profile_id = ?1 AND vp.favorite = 1 AND v.is_active = 1 {search_clause}"
    )))
    .bind(profile_id)
    .bind(profile_id)
    .bind(&like)
    .bind(search_active)
    .fetch_one(pool)
    .await?;
    let sql = format!(
        "SELECT v.id, {cols} FROM video_progress vp JOIN video v ON v.id = vp.video_id \
         WHERE vp.profile_id = ?1 AND vp.favorite = 1 AND v.is_active = 1 {search_clause} \
         ORDER BY vp.favorited_at DESC, v.id DESC LIMIT ?5 OFFSET ?6"
    );
    let rows = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(profile_id)
        .bind(&like)
        .bind(search_active)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

// video history

pub async fn add_video_history(
    pool: &SqlitePool,
    media_file_id: i64,
    profile_id: i64,
) -> Result<(), sqlx::Error> {
    let now = now_local_iso();
    let five_minutes_ago = (chrono::Local::now() - chrono::Duration::minutes(5))
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM video_history WHERE media_file_id = ?1 AND profile_id = ?2 AND played_at >= ?3 ORDER BY played_at DESC LIMIT 1",
    )
    .bind(media_file_id)
    .bind(profile_id)
    .bind(&five_minutes_ago)
    .fetch_optional(pool)
    .await?;
    if let Some(id) = existing {
        sqlx::query("UPDATE video_history SET played_at = ?2 WHERE id = ?1")
            .bind(id)
            .bind(&now)
            .execute(pool)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO video_history (media_file_id, profile_id, played_at) VALUES (?1, ?2, ?3)",
    )
    .bind(media_file_id)
    .bind(profile_id)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn add_history_for_video(
    pool: &SqlitePool,
    video_id: i64,
    profile_id: i64,
) -> Result<(), sqlx::Error> {
    let Some(video) = find_video(pool, video_id).await? else {
        return Ok(());
    };
    let Some(path) = video.path.as_deref() else {
        return Ok(());
    };
    if let Some(mf) = find_media_file_by_path(pool, path).await? {
        add_video_history(pool, mf.id, profile_id).await?;
    }
    Ok(())
}

pub async fn clear_video_history(
    pool: &SqlitePool,
    profile_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    match profile_id {
        Some(pid) => {
            sqlx::query("DELETE FROM video_history WHERE profile_id = ?1")
                .bind(pid)
                .execute(pool)
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM video_history")
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

/// Video history entries as `{id, mediaFile, profileId, playedAt}` newest-first.
#[allow(clippy::type_complexity)]
pub async fn get_video_history(
    pool: &SqlitePool,
    profile_id: i64,
    page: i64,
    page_size: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    let offset = (page.max(1) - 1) * page_size.max(1);
    let rows: Vec<(i64, Option<i64>, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT id, media_file_id, profile_id, played_at FROM video_history WHERE profile_id = ?1 \
         ORDER BY played_at DESC LIMIT ?2 OFFSET ?3",
    )
    .bind(profile_id)
    .bind(page_size.max(1))
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for (id, mf_id, pid, played_at) in rows {
        let media_file = match mf_id {
            Some(mf_id) => find_media_file_by_id(pool, mf_id)
                .await?
                .map(|mf| serde_json::to_value(&mf).unwrap_or(Value::Null)),
            None => None,
        };
        out.push(
            json!({ "id": id, "mediaFile": media_file, "profileId": pid, "playedAt": played_at }),
        );
    }
    Ok(out)
}

// ---------------------------------------------------------------- ProfileSessionState

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSessionState {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub current_video_id: Option<i64>,
    pub playing: bool,
    pub volume: f64,
    pub cue: Vec<i64>,
    pub cue_index: i32,
    pub current_time: f64,
    pub last_videos: Vec<i64>,
    pub original_cue: Vec<i64>,
    pub repeat_mode: String,
    pub collection_id: Option<i64>,
    pub preferred_audio_language: Option<String>,
    pub default_audio_track_id: Option<i64>,
    pub desktop_player_open: bool,
    pub last_update_time: i64,
}

impl Default for ProfileSessionState {
    fn default() -> Self {
        Self {
            id: 0,
            profile_id: None,
            current_video_id: None,
            playing: false,
            volume: 1.0,
            cue: Vec::new(),
            cue_index: 0,
            current_time: 0.0,
            last_videos: Vec::new(),
            original_cue: Vec::new(),
            repeat_mode: "OFF".to_string(),
            collection_id: None,
            preferred_audio_language: None,
            default_audio_track_id: None,
            desktop_player_open: false,
            last_update_time: 0,
        }
    }
}

#[derive(FromRow)]
struct SessionStateDbRow {
    id: i64,
    profile_id: Option<i64>,
    current_video_id: Option<i64>,
    playing: Option<bool>,
    volume: Option<f64>,
    cue_json: Option<String>,
    cue_index: Option<i64>,
    current_time: Option<f64>,
    last_videos_json: Option<String>,
    original_cue_json: Option<String>,
    repeat_mode: Option<String>,
    collection_id: Option<i64>,
    preferred_audio_language: Option<String>,
    default_audio_track_id: Option<i64>,
    desktop_player_open: Option<bool>,
    last_update_time: Option<i64>,
}

fn parse_id_list(raw: Option<&str>) -> Vec<i64> {
    raw.and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
        .unwrap_or_default()
}

fn session_state_from_row(r: SessionStateDbRow) -> ProfileSessionState {
    ProfileSessionState {
        id: r.id,
        profile_id: r.profile_id,
        current_video_id: r.current_video_id,
        playing: r.playing.unwrap_or(false),
        volume: r.volume.unwrap_or(1.0),
        cue: parse_id_list(r.cue_json.as_deref()),
        cue_index: r.cue_index.unwrap_or(0) as i32,
        current_time: r.current_time.unwrap_or(0.0),
        last_videos: parse_id_list(r.last_videos_json.as_deref()),
        original_cue: parse_id_list(r.original_cue_json.as_deref()),
        repeat_mode: r.repeat_mode.unwrap_or_else(|| "OFF".to_string()),
        collection_id: r.collection_id,
        preferred_audio_language: r.preferred_audio_language,
        default_audio_track_id: r.default_audio_track_id,
        desktop_player_open: r.desktop_player_open.unwrap_or(false),
        last_update_time: r.last_update_time.unwrap_or(0),
    }
}

pub async fn load_profile_session_state(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Option<ProfileSessionState>, sqlx::Error> {
    let row = sqlx::query_as::<_, SessionStateDbRow>(
        "SELECT id, profile_id, current_video_id, playing, volume, cue_json, cue_index, \"current_time\", \
         last_videos_json, original_cue_json, repeat_mode, collection_id, preferred_audio_language, \
         default_audio_track_id, desktop_player_open, last_update_time \
         FROM profile_session_state WHERE profile_id = ?1",
    )
    .bind(profile_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(session_state_from_row))
}

/// `ProfileSessionStateService.snapshotStates`: every persisted row in id order.
pub async fn list_profile_session_states(
    pool: &SqlitePool,
) -> Result<Vec<ProfileSessionState>, sqlx::Error> {
    let rows = sqlx::query_as::<_, SessionStateDbRow>(
        "SELECT id, profile_id, current_video_id, playing, volume, cue_json, cue_index, \"current_time\", \
         last_videos_json, original_cue_json, repeat_mode, collection_id, preferred_audio_language, \
         default_audio_track_id, desktop_player_open, last_update_time \
         FROM profile_session_state ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(session_state_from_row).collect())
}

/// History rows across all profiles for the activity board feed (newest first),
/// joined with the media file path/duration.
#[derive(Debug, Clone, FromRow)]
pub struct ActivityVideoHistoryRow {
    pub profile_id: Option<i64>,
    pub played_at: Option<String>,
    pub media_path: Option<String>,
    pub duration_seconds: i64,
}

pub async fn recent_video_history_all_profiles(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<ActivityVideoHistoryRow>, sqlx::Error> {
    let cap = limit.clamp(1, 200);
    sqlx::query_as::<_, ActivityVideoHistoryRow>(
        "SELECT vh.profile_id AS profile_id, vh.played_at AS played_at, \
         mf.path AS media_path, COALESCE(mf.duration_seconds, 0) AS duration_seconds \
         FROM video_history vh LEFT JOIN media_file mf ON mf.id = vh.media_file_id \
         ORDER BY vh.played_at DESC LIMIT ?1",
    )
    .bind(cap)
    .fetch_all(pool)
    .await
}

pub async fn save_profile_session_state(
    pool: &SqlitePool,
    state: &mut ProfileSessionState,
) -> Result<(), sqlx::Error> {
    let Some(profile_id) = state.profile_id else {
        return Ok(());
    };
    let cue = serde_json::to_string(&state.cue).unwrap_or_else(|_| "[]".to_string());
    let last_videos =
        serde_json::to_string(&state.last_videos).unwrap_or_else(|_| "[]".to_string());
    let original_cue =
        serde_json::to_string(&state.original_cue).unwrap_or_else(|_| "[]".to_string());
    sqlx::query(
        "INSERT INTO profile_session_state (profile_id, current_video_id, playing, volume, cue_json, cue_index, \
         \"current_time\", last_videos_json, original_cue_json, repeat_mode, collection_id, \
         preferred_audio_language, default_audio_track_id, desktop_player_open, last_update_time) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
         ON CONFLICT (profile_id) DO UPDATE SET current_video_id = excluded.current_video_id, \
         playing = excluded.playing, volume = excluded.volume, cue_json = excluded.cue_json, \
         cue_index = excluded.cue_index, \"current_time\" = excluded.\"current_time\", \
         last_videos_json = excluded.last_videos_json, original_cue_json = excluded.original_cue_json, \
         repeat_mode = excluded.repeat_mode, collection_id = excluded.collection_id, \
         preferred_audio_language = excluded.preferred_audio_language, \
         default_audio_track_id = excluded.default_audio_track_id, \
         desktop_player_open = excluded.desktop_player_open, last_update_time = excluded.last_update_time",
    )
    .bind(profile_id)
    .bind(state.current_video_id)
    .bind(state.playing)
    .bind(state.volume)
    .bind(&cue)
    .bind(state.cue_index as i64)
    .bind(state.current_time)
    .bind(&last_videos)
    .bind(&original_cue)
    .bind(&state.repeat_mode)
    .bind(state.collection_id)
    .bind(&state.preferred_audio_language)
    .bind(state.default_audio_track_id)
    .bind(state.desktop_player_open)
    .bind(state.last_update_time)
    .execute(pool)
    .await?;
    if state.id == 0
        && let Ok(Some(id)) = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM profile_session_state WHERE profile_id = ?1",
        )
        .bind(profile_id)
        .fetch_optional(pool)
        .await
    {
        state.id = id;
    }
    Ok(())
}

/// Startup reconciliation: clear persisted playing/desktop flags.
pub async fn reset_runtime_flags(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE profile_session_state SET playing = 0, desktop_player_open = 0 WHERE playing = 1 OR desktop_player_open = 1",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// One-time idempotent backfill from the legacy global `video.favorite` column
/// into per-profile `video_progress` rows (port of `Migrations/VideoFavoriteBackfill`
/// / `VideoStateService.backfillFavoritesFromLegacyColumn`).
///
/// Rows that are already favorited are skipped; existing unfavorited rows are
/// marked favorite (keeping any existing `favorited_at`), missing rows are
/// inserted for every supplied profile with the legacy timestamp or `now`.
pub async fn backfill_favorites_from_legacy(
    pool: &SqlitePool,
    profile_ids: &[i64],
) -> Result<u64, sqlx::Error> {
    if profile_ids.is_empty() {
        return Ok(0);
    }
    let now = now_local_iso();
    let mut filled = 0u64;
    for profile_id in profile_ids {
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO video_progress (profile_id, video_id, favorite, favorited_at) \
             SELECT ?1, v.id, 1, COALESCE(v.favorited_at, ?2) FROM video v WHERE v.favorite = 1",
        )
        .bind(profile_id)
        .bind(&now)
        .execute(pool)
        .await?
        .rows_affected();
        let updated = sqlx::query(
            "UPDATE video_progress SET favorite = 1, \
             favorited_at = COALESCE(favorited_at, \
                 (SELECT COALESCE(v.favorited_at, ?2) FROM video v WHERE v.id = video_progress.video_id)) \
             WHERE profile_id = ?1 AND favorite = 0 \
               AND video_id IN (SELECT id FROM video WHERE favorite = 1)",
        )
        .bind(profile_id)
        .bind(&now)
        .execute(pool)
        .await?
        .rows_affected();
        filled += inserted + updated;
    }
    Ok(filled)
}

// ---------------------------------------------------------------- tracks / genres

#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleTrackRow {
    pub id: i64,
    #[serde(skip)]
    pub video_id: Option<i64>,
    pub filename: Option<String>,
    pub full_path: Option<String>,
    pub format: Option<String>,
    pub encoding: Option<String>,
    pub file_size: Option<i64>,
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub display_name: Option<String>,
    pub is_forced: bool,
    pub is_sdh: bool,
    pub is_default: bool,
    pub is_embedded: bool,
    pub is_manual: Option<bool>,
    #[serde(skip)]
    pub styling_data: Option<String>,
    pub track_index: Option<i64>,
    pub codec: Option<String>,
    pub user_preference_order: Option<i64>,
    pub is_ai_generated: Option<bool>,
    pub is_active: bool,
}

pub async fn list_subtitle_tracks(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<Vec<SubtitleTrackRow>, sqlx::Error> {
    sqlx::query_as::<_, SubtitleTrackRow>(
        "SELECT id, video_id, filename, full_path, format, encoding, file_size, language_code, language_name, \
         display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, styling_data, track_index, codec, \
         user_preference_order, is_ai_generated, is_active FROM subtitle_track WHERE video_id = ?1 ORDER BY id",
    )
    .bind(video_id)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackRow {
    pub id: i64,
    #[serde(skip)]
    pub video_id: Option<i64>,
    pub filename: Option<String>,
    pub full_path: Option<String>,
    pub format: Option<String>,
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub display_name: Option<String>,
    pub is_default: bool,
    pub is_embedded: bool,
    pub track_index: Option<i64>,
    pub codec: Option<String>,
    pub channels: Option<i64>,
    pub bitrate: Option<i64>,
    pub sample_rate: Option<i64>,
    pub title: Option<String>,
    pub is_active: bool,
}

pub async fn list_audio_tracks(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<Vec<AudioTrackRow>, sqlx::Error> {
    sqlx::query_as::<_, AudioTrackRow>(
        "SELECT id, video_id, filename, full_path, format, language_code, language_name, display_name, \
         is_default, is_embedded, track_index, codec, channels, bitrate, sample_rate, title, is_active \
         FROM audio_track WHERE video_id = ?1 ORDER BY id",
    )
    .bind(video_id)
    .fetch_all(pool)
    .await
}

#[allow(clippy::type_complexity)]
pub async fn list_active_genres(pool: &SqlitePool) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<(
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        bool,
    )> = sqlx::query_as(
        "SELECT id, name, slug, description, color, icon, sort_order, is_active FROM genre \
             WHERE is_active = 1 ORDER BY sort_order, name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, slug, description, color, icon, sort_order, is_active)| {
            json!({
                "id": id, "name": name, "slug": slug, "description": description, "color": color, "icon": icon,
                "sortOrder": sort_order, "isActive": is_active, "active": is_active, "parentGenre": null,
                "subGenres": null,
            })
        })
        .collect())
}

/// Admin reset (`VideoImportService.resetVideoDatabase`): drops all video rows/tables.
pub async fn reset_video_database(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    for table in [
        "video_progress",
        "profile_session_state",
        "video_history",
        "video_genres",
        "collection_entry",
        "collection_watch_progress",
        "subtitle_track",
        "audio_track",
        "video",
        "media_file",
        "series",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------- track sync (audio / subtitles)

/// Input for one audio track row (embedded or external).
#[derive(Debug, Clone, Default)]
pub struct AudioTrackInput {
    pub filename: Option<String>,
    pub full_path: Option<String>,
    pub format: Option<String>,
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub display_name: Option<String>,
    pub is_default: bool,
    pub is_embedded: bool,
    pub track_index: Option<i64>,
    pub codec: Option<String>,
    pub channels: Option<i64>,
    pub bitrate: Option<i64>,
    pub sample_rate: Option<i64>,
    pub title: Option<String>,
}

/// Input for one subtitle track row (embedded or sidecar file).
#[derive(Debug, Clone, Default)]
pub struct SubtitleTrackInput {
    pub filename: Option<String>,
    pub full_path: Option<String>,
    pub format: Option<String>,
    pub encoding: Option<String>,
    pub file_size: Option<i64>,
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub display_name: Option<String>,
    pub is_forced: bool,
    pub is_sdh: bool,
    pub is_default: bool,
    pub is_embedded: bool,
    pub track_index: Option<i64>,
    pub codec: Option<String>,
    pub is_ai_generated: bool,
}

/// Replace all audio + subtitle tracks of a video and refresh the denormalized
/// flags/default ids on the video row.
pub async fn replace_tracks_for_video(
    pool: &SqlitePool,
    video_id: i64,
    audio: &[AudioTrackInput],
    subtitles: &[SubtitleTrackInput],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM audio_track WHERE video_id = ?1")
        .bind(video_id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM subtitle_track WHERE video_id = ?1")
        .bind(video_id)
        .execute(pool)
        .await?;

    let mut default_audio: Option<i64> = None;
    for track in audio {
        let is_default = track.is_default;
        let res = sqlx::query(
            "INSERT INTO audio_track (video_id, filename, full_path, format, language_code, language_name, \
             display_name, is_default, is_embedded, track_index, codec, channels, bitrate, sample_rate, title, is_active) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 1)",
        )
        .bind(video_id)
        .bind(&track.filename)
        .bind(&track.full_path)
        .bind(&track.format)
        .bind(&track.language_code)
        .bind(&track.language_name)
        .bind(&track.display_name)
        .bind(is_default)
        .bind(track.is_embedded)
        .bind(track.track_index)
        .bind(&track.codec)
        .bind(track.channels)
        .bind(track.bitrate)
        .bind(track.sample_rate)
        .bind(&track.title)
        .execute(pool)
        .await?;
        if is_default && default_audio.is_none() {
            default_audio = Some(res.last_insert_rowid());
        }
    }

    let mut default_subtitle: Option<i64> = None;
    for track in subtitles {
        let res = sqlx::query(
            "INSERT INTO subtitle_track (video_id, filename, full_path, format, encoding, file_size, language_code, \
             language_name, display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, styling_data, \
             track_index, codec, user_preference_order, is_ai_generated, is_active) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, NULL, ?14, ?15, NULL, ?16, 1)",
        )
        .bind(video_id)
        .bind(&track.filename)
        .bind(&track.full_path)
        .bind(&track.format)
        .bind(&track.encoding)
        .bind(track.file_size)
        .bind(&track.language_code)
        .bind(&track.language_name)
        .bind(&track.display_name)
        .bind(track.is_forced)
        .bind(track.is_sdh)
        .bind(track.is_default)
        .bind(track.is_embedded)
        .bind(track.track_index)
        .bind(&track.codec)
        .bind(track.is_ai_generated)
        .execute(pool)
        .await?;
        if track.is_default && track.is_embedded && default_subtitle.is_none() {
            default_subtitle = Some(res.last_insert_rowid());
        }
    }

    sqlx::query(
        "UPDATE video SET has_subtitles = ?2, has_multiple_audio_track = ?3, default_audio_track_id = ?4, \
         default_subtitle_track_id = COALESCE(?5, default_subtitle_track_id) WHERE id = ?1",
    )
    .bind(video_id)
    .bind(!subtitles.is_empty())
    .bind(audio.len() > 1)
    .bind(default_audio)
    .bind(default_subtitle)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- subtitle tracks / preferences

pub async fn find_subtitle_track(
    pool: &SqlitePool,
    track_id: i64,
) -> Result<Option<SubtitleTrackRow>, sqlx::Error> {
    sqlx::query_as::<_, SubtitleTrackRow>("SELECT id, video_id, filename, full_path, format, encoding, file_size, language_code, language_name, display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, styling_data, track_index, codec, user_preference_order, is_ai_generated, is_active FROM subtitle_track WHERE id = ?1")
    .bind(track_id)
    .fetch_optional(pool)
    .await
}

pub async fn list_active_subtitle_tracks(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<Vec<SubtitleTrackRow>, sqlx::Error> {
    sqlx::query_as::<_, SubtitleTrackRow>("SELECT id, video_id, filename, full_path, format, encoding, file_size, language_code, language_name, display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, styling_data, track_index, codec, user_preference_order, is_ai_generated, is_active FROM subtitle_track WHERE video_id = ?1 AND is_active = 1 ORDER BY id")
    .bind(video_id)
    .fetch_all(pool)
    .await
}

pub async fn insert_subtitle_track(
    pool: &SqlitePool,
    video_id: i64,
    track: &SubtitleTrackInput,
    is_manual: bool,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO subtitle_track (video_id, filename, full_path, format, encoding, file_size, language_code, \
         language_name, display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, styling_data, \
         track_index, codec, user_preference_order, is_ai_generated, is_active) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16, NULL, ?17, 1)",
    )
    .bind(video_id)
    .bind(&track.filename)
    .bind(&track.full_path)
    .bind(&track.format)
    .bind(&track.encoding)
    .bind(track.file_size)
    .bind(&track.language_code)
    .bind(&track.language_name)
    .bind(&track.display_name)
    .bind(track.is_forced)
    .bind(track.is_sdh)
    .bind(track.is_default)
    .bind(track.is_embedded)
    .bind(is_manual)
    .bind(track.track_index)
    .bind(&track.codec)
    .bind(track.is_ai_generated)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE video SET has_subtitles = 1 WHERE id = ?1")
        .bind(video_id)
        .execute(pool)
        .await?;
    Ok(res.last_insert_rowid())
}

/// Merge-safe subtitle track refresh (`VideoService.mergeSubtitleTracks`):
/// adds newly discovered tracks while preserving existing rows (id, isDefault,
/// isManual, isAiGenerated, userPreferenceOrder). Existing tracks are matched
/// by fullPath (external) or trackIndex+codec (embedded); only missing fields
/// are back-filled. Never deletes or clears the video's track collection.
/// Returns the number of inserted tracks.
pub async fn merge_discovered_subtitle_tracks(
    pool: &SqlitePool,
    video_id: i64,
    tracks: &[SubtitleTrackInput],
) -> Result<usize, sqlx::Error> {
    let mut existing = list_subtitle_tracks(pool, video_id).await?;
    if tracks.is_empty() && existing.is_empty() {
        return Ok(0);
    }
    let mut inserted = 0usize;
    for track in tracks {
        if let Some(index) = existing.iter().position(|candidate| {
            if let Some(path) = track.full_path.as_ref()
                && candidate.full_path.as_deref() == Some(path.as_str())
            {
                return true;
            }
            track.is_embedded
                && candidate.is_embedded
                && track.track_index.is_some()
                && candidate.track_index == track.track_index
                && candidate.codec == track.codec
        }) {
            // Back-fill only null/missing fields on the existing row.
            let cur = &existing[index];
            let filename = cur.filename.clone().or_else(|| track.filename.clone());
            let format = cur.format.clone().or_else(|| track.format.clone());
            let encoding = cur.encoding.clone().or_else(|| track.encoding.clone());
            let file_size = cur.file_size.or(track.file_size);
            let language_code = cur
                .language_code
                .clone()
                .or_else(|| track.language_code.clone());
            let language_name = cur
                .language_name
                .clone()
                .or_else(|| track.language_name.clone());
            let display_name = cur
                .display_name
                .clone()
                .or_else(|| track.display_name.clone());
            let codec = cur.codec.clone().or_else(|| track.codec.clone());
            let track_index = cur.track_index.or(track.track_index);
            let is_ai_generated = cur.is_ai_generated.or(Some(track.is_ai_generated));
            sqlx::query(
                "UPDATE subtitle_track SET filename = ?2, format = ?3, encoding = ?4, file_size = ?5, \
                 language_code = ?6, language_name = ?7, display_name = ?8, codec = ?9, \
                 track_index = ?10, is_ai_generated = ?11 WHERE id = ?1",
            )
            .bind(cur.id)
            .bind(&filename)
            .bind(&format)
            .bind(&encoding)
            .bind(file_size)
            .bind(&language_code)
            .bind(&language_name)
            .bind(&display_name)
            .bind(&codec)
            .bind(track_index)
            .bind(is_ai_generated)
            .execute(pool)
            .await?;
            let row = &mut existing[index];
            row.filename = filename;
            row.format = format;
            row.encoding = encoding;
            row.file_size = file_size;
            row.language_code = language_code;
            row.language_name = language_name;
            row.display_name = display_name;
            row.codec = codec;
            row.track_index = track_index;
            row.is_ai_generated = is_ai_generated;
            continue;
        }
        insert_subtitle_track(pool, video_id, track, false).await?;
        existing.push(SubtitleTrackRow {
            id: 0,
            video_id: Some(video_id),
            filename: track.filename.clone(),
            full_path: track.full_path.clone(),
            format: track.format.clone(),
            encoding: track.encoding.clone(),
            file_size: track.file_size,
            language_code: track.language_code.clone(),
            language_name: track.language_name.clone(),
            display_name: track.display_name.clone(),
            is_forced: track.is_forced,
            is_sdh: track.is_sdh,
            is_default: track.is_default,
            is_embedded: track.is_embedded,
            is_manual: Some(false),
            styling_data: None,
            track_index: track.track_index,
            codec: track.codec.clone(),
            user_preference_order: None,
            is_ai_generated: Some(track.is_ai_generated),
            is_active: true,
        });
        inserted += 1;
    }
    sqlx::query("UPDATE video SET has_subtitles = 1, date_modified = ?2 WHERE id = ?1")
        .bind(video_id)
        .bind(crate::music_repo::now_local_iso())
        .execute(pool)
        .await?;
    Ok(inserted)
}

pub async fn delete_subtitle_track(pool: &SqlitePool, track_id: i64) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM subtitle_track WHERE id = ?1")
        .bind(track_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// AI subtitle endpoints (port of `SubtitleTrackService` AI helpers +
/// `VideoService` AI listing queries).
pub async fn find_ai_tracks_for_video(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<Vec<SubtitleTrackRow>, sqlx::Error> {
    sqlx::query_as::<_, SubtitleTrackRow>(
        "SELECT id, video_id, filename, full_path, format, encoding, file_size, language_code, language_name, \
         display_name, is_forced, is_sdh, is_default, is_embedded, is_manual, styling_data, track_index, codec, \
         user_preference_order, is_ai_generated, is_active FROM subtitle_track \
         WHERE video_id = ?1 AND is_ai_generated = 1 ORDER BY id",
    )
    .bind(video_id)
    .fetch_all(pool)
    .await
}

pub async fn has_ai_subtitles(pool: &SqlitePool, video_id: i64) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM subtitle_track WHERE video_id = ?1 AND is_ai_generated = 1",
    )
    .bind(video_id)
    .fetch_one(pool)
    .await?;
    Ok(count > 0)
}

pub async fn set_subtitle_track_ai_generated(
    pool: &SqlitePool,
    track_id: i64,
    is_ai_generated: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE subtitle_track SET is_ai_generated = ?2 WHERE id = ?1")
        .bind(track_id)
        .bind(is_ai_generated)
        .execute(pool)
        .await?;
    Ok(())
}

fn ai_filter_code(filter: &str) -> i64 {
    match filter {
        "no-ai" => 1,
        "no-subs" => 2,
        _ => 0,
    }
}

fn ai_search_params(search: Option<&str>) -> (i64, String) {
    match search.filter(|s| !s.trim().is_empty()) {
        Some(s) => (1, format!("%{}%", s.to_lowercase())),
        None => (0, String::new()),
    }
}

pub async fn list_videos_for_ai_subtitles(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
    search: Option<&str>,
    filter: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let (search_enabled, pattern) = ai_search_params(search);
    let filter_code = ai_filter_code(filter);
    let limit = limit.max(0);
    let offset = page.saturating_mul(limit).max(0);
    let sql = select_video_sql(
        "WHERE (?1 = 0 OR LOWER(title) LIKE ?2 OR LOWER(filename) LIKE ?2) \
         AND (?3 NOT IN (1, 2) \
              OR (?3 = 1 AND id NOT IN (SELECT DISTINCT video_id FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL)) \
              OR (?3 = 2 AND (has_subtitles = 0 OR has_subtitles IS NULL))) \
         ORDER BY date_added DESC LIMIT ?4 OFFSET ?5",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(search_enabled)
        .bind(pattern)
        .bind(filter_code)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
}

pub async fn count_videos_for_ai_subtitles(
    pool: &SqlitePool,
    search: Option<&str>,
    filter: &str,
) -> Result<i64, sqlx::Error> {
    let (search_enabled, pattern) = ai_search_params(search);
    let filter_code = ai_filter_code(filter);
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM video \
         WHERE (?1 = 0 OR LOWER(title) LIKE ?2 OR LOWER(filename) LIKE ?2) \
         AND (?3 NOT IN (1, 2) \
              OR (?3 = 1 AND id NOT IN (SELECT DISTINCT video_id FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL)) \
              OR (?3 = 2 AND (has_subtitles = 0 OR has_subtitles IS NULL)))",
    )
    .bind(search_enabled)
    .bind(pattern)
    .bind(filter_code)
    .fetch_one(pool)
    .await
}

#[derive(Debug, Clone, FromRow)]
pub struct ShowAiStatsRow {
    pub series_title: String,
    pub total_episodes: i64,
    pub ai_episodes: i64,
    pub has_subtitles: i64,
}

pub async fn list_shows_with_ai_stats(
    pool: &SqlitePool,
    search: Option<&str>,
    filter: &str,
) -> Result<Vec<ShowAiStatsRow>, sqlx::Error> {
    let (search_enabled, pattern) = ai_search_params(search);
    let filter_code = ai_filter_code(filter);
    sqlx::query_as::<_, ShowAiStatsRow>(
        "SELECT v.series_title AS series_title, COUNT(v.id) AS total_episodes, \
         (SELECT COUNT(DISTINCT st2.video_id) FROM subtitle_track st2 JOIN video v2 ON v2.id = st2.video_id \
          WHERE v2.series_title = v.series_title AND st2.is_ai_generated = 1) AS ai_episodes, \
         COALESCE(SUM(CASE WHEN v.has_subtitles = 1 THEN 1 ELSE 0 END), 0) AS has_subtitles \
         FROM video v WHERE v.type = 'episode' AND v.series_title IS NOT NULL \
         AND (?1 = 0 OR LOWER(v.series_title) LIKE ?2) \
         AND (?3 NOT IN (1, 2) \
              OR (?3 = 1 AND v.id NOT IN (SELECT DISTINCT video_id FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL)) \
              OR (?3 = 2 AND (v.has_subtitles = 0 OR v.has_subtitles IS NULL))) \
         GROUP BY v.series_title ORDER BY v.series_title",
    )
    .bind(search_enabled)
    .bind(pattern)
    .bind(filter_code)
    .fetch_all(pool)
    .await
}

pub async fn list_episodes_for_show_ai(
    pool: &SqlitePool,
    series_title: &str,
    page: i64,
    limit: i64,
    search: Option<&str>,
    filter: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let (search_enabled, pattern) = ai_search_params(search);
    let filter_code = ai_filter_code(filter);
    let limit = limit.max(0);
    let offset = page.saturating_mul(limit).max(0);
    let sql = select_video_sql(
        "WHERE type = 'episode' AND series_title = ?1 AND (content_type IS NULL OR content_type = 'episode') \
         AND (?2 = 0 OR LOWER(title) LIKE ?3 OR LOWER(episode_title) LIKE ?3 OR LOWER(filename) LIKE ?3) \
         AND (?4 NOT IN (1, 2) \
              OR (?4 = 1 AND id NOT IN (SELECT DISTINCT video_id FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL)) \
              OR (?4 = 2 AND (has_subtitles = 0 OR has_subtitles IS NULL))) \
         ORDER BY season_number, episode_number LIMIT ?5 OFFSET ?6",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(series_title)
        .bind(search_enabled)
        .bind(pattern)
        .bind(filter_code)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
}

pub async fn count_episodes_for_show_ai(
    pool: &SqlitePool,
    series_title: &str,
    search: Option<&str>,
    filter: &str,
) -> Result<i64, sqlx::Error> {
    let (search_enabled, pattern) = ai_search_params(search);
    let filter_code = ai_filter_code(filter);
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM video \
         WHERE type = 'episode' AND series_title = ?1 AND (content_type IS NULL OR content_type = 'episode') \
         AND (?2 = 0 OR LOWER(title) LIKE ?3 OR LOWER(episode_title) LIKE ?3 OR LOWER(filename) LIKE ?3) \
         AND (?4 NOT IN (1, 2) \
              OR (?4 = 1 AND id NOT IN (SELECT DISTINCT video_id FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL)) \
              OR (?4 = 2 AND (has_subtitles = 0 OR has_subtitles IS NULL)))",
    )
    .bind(series_title)
    .bind(search_enabled)
    .bind(pattern)
    .bind(filter_code)
    .fetch_one(pool)
    .await
}

pub async fn list_videos_with_ai_subtitles(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let limit = limit.max(0);
    let offset = page.saturating_mul(limit).max(0);
    let sql = select_video_sql(
        "WHERE id IN (SELECT DISTINCT video_id FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL) \
         ORDER BY date_added DESC LIMIT ?1 OFFSET ?2",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
}

pub async fn count_videos_with_ai_subtitles(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(DISTINCT video_id) FROM subtitle_track WHERE is_ai_generated = 1 AND video_id IS NOT NULL",
    )
    .fetch_one(pool)
    .await
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserSubtitlePrefsRow {
    pub id: i64,
    pub user_id: Option<i64>,
    pub preferred_language: Option<String>,
    pub enable_auto_selection: bool,
    pub prefer_forced_subtitles: bool,
    pub prefer_sdh_subtitles: bool,
    pub subtitle_style: Option<String>,
    pub subtitle_appearance: Option<String>,
}

pub async fn get_user_subtitle_prefs(
    pool: &SqlitePool,
    user_id: Option<i64>,
) -> Result<Option<UserSubtitlePrefsRow>, sqlx::Error> {
    let Some(user_id) = user_id else {
        return Ok(None);
    };
    sqlx::query_as::<_, UserSubtitlePrefsRow>(
        "SELECT id, user_id, preferred_language, enable_auto_selection, prefer_forced_subtitles, \
         prefer_sdh_subtitles, subtitle_style, subtitle_appearance \
         FROM user_subtitle_preferences WHERE user_id = ?1 ORDER BY id LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

/// Update the user's single preferences row, inserting it when absent.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_user_subtitle_prefs(
    pool: &SqlitePool,
    user_id: Option<i64>,
    preferred_language: Option<&str>,
    enable_auto_selection: bool,
    prefer_forced_subtitles: bool,
    prefer_sdh_subtitles: bool,
    subtitle_style: &str,
    subtitle_appearance: Option<&str>,
) -> Result<(), sqlx::Error> {
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM user_subtitle_preferences WHERE user_id IS ?1 ORDER BY id LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if let Some((id,)) = existing {
        sqlx::query(
            "UPDATE user_subtitle_preferences SET preferred_language = ?2, enable_auto_selection = ?3, \
             prefer_forced_subtitles = ?4, prefer_sdh_subtitles = ?5, subtitle_style = ?6, \
             subtitle_appearance = ?7 WHERE id = ?1",
        )
        .bind(id)
        .bind(preferred_language)
        .bind(enable_auto_selection)
        .bind(prefer_forced_subtitles)
        .bind(prefer_sdh_subtitles)
        .bind(subtitle_style)
        .bind(subtitle_appearance)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO user_subtitle_preferences (user_id, preferred_language, enable_auto_selection, \
             prefer_forced_subtitles, prefer_sdh_subtitles, subtitle_style, subtitle_appearance) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(user_id)
        .bind(preferred_language)
        .bind(enable_auto_selection)
        .bind(prefer_forced_subtitles)
        .bind(prefer_sdh_subtitles)
        .bind(subtitle_style)
        .bind(subtitle_appearance)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Track id explicitly chosen for this (user, video), if any.
pub async fn get_per_video_subtitle_pref(
    pool: &SqlitePool,
    user_id: Option<i64>,
    video_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    let Some(user_id) = user_id else {
        return Ok(None);
    };
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT track_id FROM user_per_video_subtitle_preferences \
         WHERE user_id = ?1 AND video_id = ?2 ORDER BY id LIMIT 1",
    )
    .bind(user_id)
    .bind(video_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(t,)| t))
}

pub async fn set_per_video_subtitle_pref(
    pool: &SqlitePool,
    user_id: i64,
    video_id: i64,
    track_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM user_per_video_subtitle_preferences \
         WHERE user_id = ?1 AND video_id = ?2 ORDER BY id LIMIT 1",
    )
    .bind(user_id)
    .bind(video_id)
    .fetch_optional(pool)
    .await?;
    if let Some((id,)) = existing {
        sqlx::query("UPDATE user_per_video_subtitle_preferences SET track_id = ?2 WHERE id = ?1")
            .bind(id)
            .bind(track_id)
            .execute(pool)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO user_per_video_subtitle_preferences (user_id, video_id, track_id) VALUES (?1, ?2, ?3)",
        )
        .bind(user_id)
        .bind(video_id)
        .bind(track_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Replace only the audio tracks of a video (embedded streams are always
/// re-discovered); refreshes the denormalized audio flags on the video row.
pub async fn replace_audio_tracks_for_video(
    pool: &SqlitePool,
    video_id: i64,
    audio: &[AudioTrackInput],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM audio_track WHERE video_id = ?1")
        .bind(video_id)
        .execute(pool)
        .await?;
    let mut default_audio: Option<i64> = None;
    for track in audio {
        let is_default = track.is_default;
        let res = sqlx::query(
            "INSERT INTO audio_track (video_id, filename, full_path, format, language_code, language_name, \
             display_name, is_default, is_embedded, track_index, codec, channels, bitrate, sample_rate, title, is_active) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 1)",
        )
        .bind(video_id)
        .bind(&track.filename)
        .bind(&track.full_path)
        .bind(&track.format)
        .bind(&track.language_code)
        .bind(&track.language_name)
        .bind(&track.display_name)
        .bind(is_default)
        .bind(track.is_embedded)
        .bind(track.track_index)
        .bind(&track.codec)
        .bind(track.channels)
        .bind(track.bitrate)
        .bind(track.sample_rate)
        .bind(&track.title)
        .execute(pool)
        .await?;
        if is_default && default_audio.is_none() {
            default_audio = Some(res.last_insert_rowid());
        }
    }
    sqlx::query(
        "UPDATE video SET has_multiple_audio_track = ?2, default_audio_track_id = ?3 WHERE id = ?1",
    )
    .bind(video_id)
    .bind(audio.len() > 1)
    .bind(default_audio)
    .execute(pool)
    .await?;
    Ok(())
}

/// Restore/preserve a saved default audio track id after a track replacement.
pub async fn set_video_default_audio_track(
    pool: &SqlitePool,
    video_id: i64,
    default_track_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE video SET default_audio_track_id = ?2 WHERE id = ?1")
        .bind(video_id)
        .bind(default_track_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Set the auto-selected default audio track and its language on a video.
pub async fn set_video_default_audio_track_and_language(
    pool: &SqlitePool,
    video_id: i64,
    default_track_id: i64,
    preferred_language: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE video SET default_audio_track_id = ?2, preferred_audio_language = ?3 WHERE id = ?1",
    )
    .bind(video_id)
    .bind(default_track_id)
    .bind(preferred_language)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- thumbnails / artwork helpers

/// Set `thumbnail_path` only when the video has no custom path yet (or the current
/// path is inside the generated `thumbnails` directory) â€” mirrors
/// `ThumbnailService.finalizeThumbnail`.
/// Unconditional thumbnail-path update used by the asset standardization rename
/// (`ThumbnailService.renameForExternalIds` sets the canonical path directly).
pub async fn set_video_thumbnail_path(
    pool: &SqlitePool,
    video_id: i64,
    path: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE video SET thumbnail_path = ?2 WHERE id = ?1")
        .bind(video_id)
        .bind(path)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_video_thumbnail_path(
    pool: &SqlitePool,
    video_id: i64,
    path: &str,
) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE video SET thumbnail_path = ?2 WHERE id = ?1 AND (thumbnail_path IS NULL OR thumbnail_path = '' \
         OR thumbnail_path LIKE '%/thumbnails/%' OR thumbnail_path LIKE '%\\thumbnails\\%')",
    )
    .bind(video_id)
    .bind(path)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Thumbnail paths of sibling episodes for the episode fallback chain: same
/// season first (when `season_number` is set), then any episode of the series.
pub async fn list_episode_thumbnail_paths(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
    exclude_video_id: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT thumbnail_path FROM video WHERE series_title = ?1 AND type = 'episode' AND id != ?2 \
         AND thumbnail_path IS NOT NULL AND thumbnail_path != '' \
         ORDER BY CASE WHEN season_number = ?3 THEN 0 ELSE 1 END, id",
    )
    .bind(series_title)
    .bind(exclude_video_id)
    .bind(season_number)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(p,)| p).collect())
}

// ---------------------------------------------------------------- video UI fragments

/// All progress rows for one profile, keyed by video id for batch enrichment.
pub async fn list_states_for_profile(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<VideoStateRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoStateRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {VIDEO_STATE_COLS} FROM video_progress WHERE profile_id = ?1"
    )))
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

const VIDEO_SEARCH_COLUMNS: &[&str] = &[
    "title",
    "series_title",
    "episode_title",
    "description",
    "overview",
    "filename",
    "cast_json",
    "directors_json",
    "writers_json",
];

fn video_search_predicate(alias: &str, param: &str) -> String {
    VIDEO_SEARCH_COLUMNS
        .iter()
        .map(|col| format!("LOWER(COALESCE({alias}{col},'')) LIKE '%' || {param} || '%'"))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn sort_column(sort_by: &str) -> &'static str {
    match sort_by {
        "title" => "title",
        "lastWatched" => "last_watched",
        "type" => "type",
        "duration" => "duration",
        "seriesTitle" => "series_title",
        "episodeTitle" => "episode_title",
        "seasonNumber" => "season_number",
        "episodeNumber" => "episode_number",
        "filename" => "filename",
        _ => "date_added",
    }
}

/// `VideoQueryService.findPaginatedByMediaType` (search uses lowercased LIKE).
pub async fn find_videos_page_by_type(
    pool: &SqlitePool,
    media_type: &str,
    page: i64,
    limit: i64,
    sort_by: &str,
    sort_direction: &str,
    search: &str,
) -> Result<(Vec<VideoRow>, i64), sqlx::Error> {
    let page = page.max(1);
    let limit = limit.clamp(1, 500);
    let offset = (page - 1) * limit;
    let col = sort_column(sort_by);
    let dir = if sort_direction.eq_ignore_ascii_case("desc") {
        "DESC"
    } else {
        "ASC"
    };
    let search_lower = search.trim().to_lowercase();
    let clause = video_search_predicate("", "?2");
    let count_sql = format!(
        "SELECT COUNT(*) FROM video WHERE type = ?1 AND is_active = 1 AND (?2 = '' OR ({clause}))"
    );
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
        .bind(media_type)
        .bind(&search_lower)
        .fetch_one(pool)
        .await?;
    let cols = format_columns("");
    let sql = format!(
        "SELECT id, {cols} FROM video WHERE type = ?1 AND is_active = 1 AND (?2 = '' OR ({clause})) \
         ORDER BY {col} {dir} LIMIT ?3 OFFSET ?4"
    );
    let rows = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(media_type)
        .bind(&search_lower)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

/// Rows used to group shows for `findPaginatedSeriesTitles`: (seriesTitle, dateAdded, lastWatched).
pub async fn list_episode_series_sort_rows(
    pool: &SqlitePool,
    search: Option<&str>,
) -> Result<Vec<(String, Option<String>, Option<String>)>, sqlx::Error> {
    let base = "SELECT series_title, date_added, last_watched FROM video \
                WHERE type = 'episode' AND series_title IS NOT NULL AND is_active = 1";
    match search
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
    {
        None => sqlx::query_as(base).fetch_all(pool).await,
        Some(s) => {
            let sql = format!(
                "{base} AND (LOWER(series_title) LIKE '%' || ?1 || '%' \
                 OR LOWER(COALESCE(episode_title,'')) LIKE '%' || ?1 || '%' \
                 OR LOWER(COALESCE(description,'')) LIKE '%' || ?1 || '%' \
                 OR LOWER(COALESCE(cast_json,'')) LIKE '%' || ?1 || '%' \
                 OR LOWER(COALESCE(directors_json,'')) LIKE '%' || ?1 || '%' \
                 OR LOWER(COALESCE(writers_json,'')) LIKE '%' || ?1 || '%')"
            );
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&s)
                .fetch_all(pool)
                .await
        }
    }
}

/// History media-file paths for a profile, newest first, deduped by path.
pub async fn list_history_paths_for_profile(
    pool: &SqlitePool,
    profile_id: i64,
    search: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let search_lower = search.trim().to_lowercase();
    let sql = "SELECT mf.path FROM video_history h \
               JOIN media_file mf ON mf.id = h.media_file_id \
               JOIN video v ON v.path = mf.path \
               WHERE h.profile_id = ?1 AND v.is_active = 1 AND mf.path IS NOT NULL \
               AND (?2 = '' OR LOWER(COALESCE(v.title,'')) LIKE '%' || ?2 || '%' \
                 OR LOWER(COALESCE(v.series_title,'')) LIKE '%' || ?2 || '%' \
                 OR LOWER(COALESCE(v.episode_title,'')) LIKE '%' || ?2 || '%' \
                 OR LOWER(COALESCE(v.description,'')) LIKE '%' || ?2 || '%') \
               GROUP BY mf.path ORDER BY MAX(h.played_at) DESC";
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(&search_lower)
        .fetch_all(pool)
        .await
}

/// Admin history page: (historyId, profileId, playedAt, videoId) + total count.
#[allow(clippy::type_complexity)]
pub async fn list_all_history_page(
    pool: &SqlitePool,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<(i64, Option<i64>, Option<String>, i64)>, i64), sqlx::Error> {
    let search_lower = search.trim().to_lowercase();
    let base = "FROM video_history h \
                JOIN media_file mf ON mf.id = h.media_file_id \
                JOIN video v ON v.path = mf.path \
                WHERE v.is_active = 1 \
                AND (?1 = '' OR LOWER(COALESCE(v.title,'')) LIKE '%' || ?1 || '%' \
                  OR LOWER(COALESCE(v.series_title,'')) LIKE '%' || ?1 || '%' \
                  OR LOWER(COALESCE(v.episode_title,'')) LIKE '%' || ?1 || '%' \
                  OR LOWER(COALESCE(v.description,'')) LIKE '%' || ?1 || '%')";
    let count_sql = format!("SELECT COUNT(*) {base}");
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
        .bind(&search_lower)
        .fetch_one(pool)
        .await?;
    let page_sql = format!(
        "SELECT h.id, h.profile_id, h.played_at, v.id {base} ORDER BY h.played_at DESC LIMIT ?2 OFFSET ?3"
    );
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(page_sql))
        .bind(&search_lower)
        .bind(limit.clamp(1, 500))
        .bind(offset.max(0))
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

/// Active movies newest-first by date_added (hero fragment).
pub async fn list_active_movies_by_date_added(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = format!(
        "{} LIMIT ?1",
        select_video_sql("WHERE is_active = 1 AND type = 'movie' ORDER BY date_added DESC")
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(limit.clamp(1, 1000))
        .fetch_all(pool)
        .await
}

/// `VideoService.findEpisodesForSeries` (case-sensitive; callers fall back to CI).
pub async fn find_episodes_for_series(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = select_video_sql(
        "WHERE type = 'episode' AND series_title = ?1 AND is_active = 1 \
         AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
         ORDER BY season_number ASC, episode_number ASC",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(series_title)
        .fetch_all(pool)
        .await
}

/// Case-insensitive fallback used by the fragment handlers.
pub async fn find_episodes_for_series_ci(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = select_video_sql(
        "WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) AND is_active = 1 \
         AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
         ORDER BY season_number ASC, episode_number ASC",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(series_title)
        .fetch_all(pool)
        .await
}

/// All regular episodes (for series/show fragment grouping).
pub async fn list_all_regular_episodes(pool: &SqlitePool) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = select_video_sql(
        "WHERE type = 'episode' AND is_active = 1 \
         AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
         ORDER BY release_year DESC, id ASC",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

/// `VideoService.findEpisodesForSeason` (top-level episodes, no folder).
pub async fn find_episodes_for_season_ui(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = match season_number {
        None => select_video_sql(
            "WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) AND season_number IS NULL \
             AND (folder IS NULL OR folder = '') AND is_active = 1 \
             AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
             ORDER BY episode_number ASC",
        ),
        Some(_) => select_video_sql(
            "WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) AND season_number = ?2 \
             AND (folder IS NULL OR folder = '') AND is_active = 1 \
             AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
             ORDER BY episode_number ASC",
        ),
    };
    let q = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql)).bind(series_title);
    let q = if let Some(season) = season_number {
        q.bind(season)
    } else {
        q
    };
    q.fetch_all(pool).await
}

pub async fn find_sub_folders_for_season(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
) -> Result<Vec<String>, sqlx::Error> {
    let sql = match season_number {
        None => {
            "SELECT DISTINCT folder FROM video WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) \
                 AND season_number IS NULL AND folder IS NOT NULL AND folder <> '' AND is_active = 1 \
                 AND (content_type IS NULL OR LOWER(content_type) = 'episode') ORDER BY folder"
        }
        Some(_) => {
            "SELECT DISTINCT folder FROM video WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) \
                    AND season_number = ?2 AND folder IS NOT NULL AND folder <> '' AND is_active = 1 \
                    AND (content_type IS NULL OR LOWER(content_type) = 'episode') ORDER BY folder"
        }
    };
    let q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(series_title);
    let q = if let Some(season) = season_number {
        q.bind(season)
    } else {
        q
    };
    q.fetch_all(pool).await
}

pub async fn count_episodes_in_folder(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
    folder: &str,
) -> Result<i64, sqlx::Error> {
    let sql = match season_number {
        None => {
            "SELECT COUNT(*) FROM video WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) \
                 AND season_number IS NULL AND folder = ?2 AND is_active = 1 \
                 AND (content_type IS NULL OR LOWER(content_type) = 'episode')"
        }
        Some(_) => {
            "SELECT COUNT(*) FROM video WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) \
                    AND season_number = ?3 AND folder = ?2 AND is_active = 1 \
                    AND (content_type IS NULL OR LOWER(content_type) = 'episode')"
        }
    };
    let q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(series_title)
        .bind(folder);
    let q = if let Some(season) = season_number {
        q.bind(season)
    } else {
        q
    };
    q.fetch_one(pool).await
}

pub async fn find_episodes_for_season_and_folder(
    pool: &SqlitePool,
    series_title: &str,
    season_number: Option<i64>,
    folder: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = match season_number {
        None => select_video_sql(
            "WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) AND season_number IS NULL \
             AND folder = ?2 AND is_active = 1 AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
             ORDER BY episode_number ASC",
        ),
        Some(_) => select_video_sql(
            "WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) AND season_number = ?3 \
             AND folder = ?2 AND is_active = 1 AND (content_type IS NULL OR LOWER(content_type) = 'episode') \
             ORDER BY episode_number ASC",
        ),
    };
    let q = sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(series_title)
        .bind(folder);
    let q = if let Some(season) = season_number {
        q.bind(season)
    } else {
        q
    };
    q.fetch_all(pool).await
}

/// `VideoService.findEpisodesForContentType` (specials / extras).
pub async fn find_episodes_for_content_type(
    pool: &SqlitePool,
    series_title: &str,
    content_type: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = select_video_sql(
        "WHERE type = 'episode' AND LOWER(series_title) = LOWER(?1) AND LOWER(content_type) = LOWER(?2) \
         AND is_active = 1 AND (season_number IS NULL OR LOWER(content_type) <> 'episode') \
         ORDER BY season_number ASC, episode_number ASC",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(series_title)
        .bind(content_type)
        .fetch_all(pool)
        .await
}

// suggestions / media requests (VideoUiApi fragments)

pub async fn insert_video_suggestion(
    pool: &SqlitePool,
    profile_id: Option<i64>,
    content: &str,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO video_suggestion (profile_id, content, created_at) VALUES (?1, ?2, ?3)",
    )
    .bind(profile_id)
    .bind(content)
    .bind(now_local_iso())
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

#[allow(clippy::type_complexity)]
pub async fn list_video_suggestions(pool: &SqlitePool) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<(i64, Option<i64>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, profile_id, content, created_at FROM video_suggestion ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, profile_id, content, created_at)| {
            json!({
                "id": id,
                "profileId": profile_id,
                "content": content,
                "createdAt": created_at,
            })
        })
        .collect())
}

pub async fn delete_video_suggestion(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM video_suggestion WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[allow(clippy::type_complexity)]
pub async fn list_pending_media_requests(pool: &SqlitePool) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<(
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, token, kind, title, release_year, poster_url, media_type, tmdb_id, requested_by, \
         created_at, status FROM media_request WHERE status = 'PENDING' ORDER BY id LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                token,
                kind,
                title,
                year,
                poster_url,
                media_type,
                tmdb_id,
                requested_by,
                created_at,
                status,
            )| {
                json!({
                    "id": id,
                    "token": token,
                    "kind": kind,
                    "title": title,
                    "year": year,
                    "posterUrl": poster_url,
                    "mediaType": media_type,
                    "tmdbId": tmdb_id,
                    "requestedBy": requested_by,
                    "createdAt": created_at,
                    "status": status,
                })
            },
        )
        .collect())
}

// ---------------------------------------------------------------- playback fragment / carousels

/// Active regular episodes newest-first (carousel data).
pub async fn list_active_episodes_for_carousels(
    pool: &SqlitePool,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = select_video_sql(
        "WHERE is_active = 1 AND type = 'episode' AND series_title IS NOT NULL \
         AND (content_type IS NULL OR content_type = 'episode') ORDER BY date_added DESC",
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

/// Active videos ordered by popularity (playback "Recommended" carousel).
pub async fn list_trending_videos(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let sql = format!(
        "{} LIMIT ?1",
        select_video_sql("WHERE is_active = 1 ORDER BY popularity_score DESC")
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(sql))
        .bind(limit.clamp(1, 500))
        .fetch_all(pool)
        .await
}

pub async fn find_collection_name(
    pool: &SqlitePool,
    collection_id: i64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM media_collection WHERE id = ?1")
        .bind(collection_id)
        .fetch_optional(pool)
        .await
}

/// (entryId, videoId, externalVideoId) ordered for a collection.
pub async fn list_collection_entry_ids(
    pool: &SqlitePool,
    collection_id: i64,
) -> Result<Vec<(i64, Option<i64>, Option<i64>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, video_id, external_video_id FROM collection_entry \
         WHERE collection_id = ?1 ORDER BY order_index ASC, id ASC",
    )
    .bind(collection_id)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CollectionProgressRow {
    pub collection_id: Option<i64>,
    pub collection_name: Option<String>,
    pub cover_video_id: Option<i64>,
    pub last_video_id: Option<i64>,
    pub last_entry_index: i64,
    pub total_entries: i64,
    pub completed_entries: i64,
    pub progress: f64,
}

/// In-progress collection watch progress for a profile (`getInProgress`).
pub async fn list_in_progress_collections(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<CollectionProgressRow>, sqlx::Error> {
    sqlx::query_as::<_, CollectionProgressRow>(
        "SELECT p.collection_id, c.name AS collection_name, c.cover_video_id, p.last_video_id, \
         p.last_entry_index, p.total_entries, p.completed_entries, p.progress \
         FROM collection_watch_progress p JOIN media_collection c ON c.id = p.collection_id \
         WHERE p.profile_id = ?1 AND p.progress > 0 AND p.progress < 1.0 \
         ORDER BY p.last_updated DESC",
    )
    .bind(profile_id)
    .fetch_all(pool)
    .await
}
// ---------------------------------------------------------------- collections

#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaCollectionRow {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub is_public: bool,
    pub name: Option<String>,
    pub description: Option<String>,
    pub sort_order: i64,
    pub created_date: Option<String>,
    pub cover_video_id: Option<i64>,
}

const COLLECTION_COLS: &str = "id, profile_id, COALESCE(is_public, 0) AS is_public, name, description, \
     sort_order, created_date, cover_video_id";

pub async fn list_collections(
    pool: &SqlitePool,
    active_profile: Option<i64>,
    is_admin: bool,
) -> Result<Vec<MediaCollectionRow>, sqlx::Error> {
    if is_admin {
        return sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLLECTION_COLS} FROM media_collection ORDER BY id"
        )))
        .fetch_all(pool)
        .await;
    }
    if let Some(profile_id) = active_profile {
        return sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLLECTION_COLS} FROM media_collection \
             WHERE profile_id IS NULL OR is_public = 1 OR profile_id = ?1 ORDER BY id"
        )))
        .bind(profile_id)
        .fetch_all(pool)
        .await;
    }
    sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLLECTION_COLS} FROM media_collection WHERE profile_id IS NULL ORDER BY id"
    )))
    .fetch_all(pool)
    .await
}

pub async fn list_collections_for_profile(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<MediaCollectionRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLLECTION_COLS} FROM media_collection WHERE profile_id = ?1 ORDER BY id"
    )))
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

pub async fn count_collections(
    pool: &SqlitePool,
    active_profile: Option<i64>,
    is_admin: bool,
) -> Result<i64, sqlx::Error> {
    if is_admin {
        return sqlx::query_scalar("SELECT COUNT(*) FROM media_collection")
            .fetch_one(pool)
            .await;
    }
    if let Some(profile_id) = active_profile {
        return sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_collection \
             WHERE profile_id IS NULL OR is_public = 1 OR profile_id = ?1",
        )
        .bind(profile_id)
        .fetch_one(pool)
        .await;
    }
    sqlx::query_scalar("SELECT COUNT(*) FROM media_collection WHERE profile_id IS NULL")
        .fetch_one(pool)
        .await
}

pub async fn list_collections_paginated(
    pool: &SqlitePool,
    page: i64,
    limit: i64,
    active_profile: Option<i64>,
    is_admin: bool,
) -> Result<Vec<MediaCollectionRow>, sqlx::Error> {
    let offset = (page.max(1) - 1) * limit.max(1);
    let limit = limit.max(1);
    if is_admin {
        return sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLLECTION_COLS} FROM media_collection ORDER BY id LIMIT ?1 OFFSET ?2"
        )))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await;
    }
    if let Some(profile_id) = active_profile {
        return sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLLECTION_COLS} FROM media_collection \
             WHERE profile_id IS NULL OR is_public = 1 OR profile_id = ?1 \
             ORDER BY id LIMIT ?2 OFFSET ?3"
        )))
        .bind(profile_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await;
    }
    sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLLECTION_COLS} FROM media_collection WHERE profile_id IS NULL \
         ORDER BY id LIMIT ?1 OFFSET ?2"
    )))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

pub async fn find_collection(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<MediaCollectionRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaCollectionRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLLECTION_COLS} FROM media_collection WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn create_collection(
    pool: &SqlitePool,
    name: &str,
    description: Option<&str>,
    profile_id: Option<i64>,
    is_public: bool,
) -> Result<MediaCollectionRow, sqlx::Error> {
    let now = now_local_iso();
    let res = sqlx::query(
        "INSERT INTO media_collection \
         (profile_id, is_public, name, description, sort_order, created_date, cover_video_id) \
         VALUES (?1, ?2, ?3, ?4, 0, ?5, NULL)",
    )
    .bind(profile_id)
    .bind(is_public)
    .bind(name)
    .bind(description)
    .bind(&now)
    .execute(pool)
    .await?;
    find_collection(pool, res.last_insert_rowid())
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn update_collection(
    pool: &SqlitePool,
    id: i64,
    name: Option<&str>,
    description: Option<&str>,
    cover_video_id: Option<i64>,
) -> Result<Option<MediaCollectionRow>, sqlx::Error> {
    let Some(existing) = find_collection(pool, id).await? else {
        return Ok(None);
    };
    let new_name = name.map(str::to_string).or(existing.name);
    let new_description = description.map(str::to_string).or(existing.description);
    let new_cover = cover_video_id.or(existing.cover_video_id);
    sqlx::query("UPDATE media_collection SET name = ?1, description = ?2, cover_video_id = ?3 WHERE id = ?4")
        .bind(new_name)
        .bind(new_description)
        .bind(new_cover)
        .bind(id)
        .execute(pool)
        .await?;
    find_collection(pool, id).await
}

pub async fn delete_collection(pool: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    if find_collection(pool, id).await?.is_none() {
        return Ok(false);
    }
    sqlx::query("DELETE FROM collection_entry WHERE collection_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    let res = sqlx::query("DELETE FROM media_collection WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

#[derive(Debug, Clone, FromRow)]
pub struct CollectionEntryRow {
    pub id: i64,
    pub collection_id: Option<i64>,
    pub video_id: Option<i64>,
    pub external_video_id: Option<i64>,
    pub series_id: Option<i64>,
    pub order_index: i64,
    pub notes: Option<String>,
}

const ENTRY_COLS: &str =
    "id, collection_id, video_id, external_video_id, series_id, order_index, notes";

pub async fn list_collection_entries(
    pool: &SqlitePool,
    collection_id: i64,
) -> Result<Vec<CollectionEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, CollectionEntryRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLS} FROM collection_entry WHERE collection_id = ?1 \
         ORDER BY order_index ASC, id ASC"
    )))
    .bind(collection_id)
    .fetch_all(pool)
    .await
}

pub async fn find_collection_entry(
    pool: &SqlitePool,
    entry_id: i64,
) -> Result<Option<CollectionEntryRow>, sqlx::Error> {
    sqlx::query_as::<_, CollectionEntryRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLS} FROM collection_entry WHERE id = ?1"
    )))
    .bind(entry_id)
    .fetch_optional(pool)
    .await
}

pub async fn add_collection_entry(
    pool: &SqlitePool,
    collection_id: i64,
    video_id: Option<i64>,
    external_video_id: Option<i64>,
    series_id: Option<i64>,
    order_index: i64,
    notes: Option<&str>,
) -> Result<Option<CollectionEntryRow>, sqlx::Error> {
    if find_collection(pool, collection_id).await?.is_none() {
        return Ok(None);
    }
    if let Some(vid) = video_id
        && find_video(pool, vid).await?.is_none()
    {
        return Ok(None);
    }
    if let Some(sid) = series_id
        && find_series(pool, sid).await?.is_none()
    {
        return Ok(None);
    }
    if let Some(evid) = external_video_id
        && crate::external_video_repo::find_external_video_by_id(pool, evid)
            .await?
            .is_none()
    {
        return Ok(None);
    }
    let res = sqlx::query(
        "INSERT INTO collection_entry \
         (collection_id, video_id, external_video_id, series_id, order_index, notes) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(collection_id)
    .bind(video_id)
    .bind(external_video_id)
    .bind(series_id)
    .bind(order_index)
    .bind(notes)
    .execute(pool)
    .await?;
    find_collection_entry(pool, res.last_insert_rowid()).await
}

pub async fn update_collection_entry(
    pool: &SqlitePool,
    entry_id: i64,
    order_index: Option<i64>,
    notes: Option<&str>,
) -> Result<Option<CollectionEntryRow>, sqlx::Error> {
    let Some(existing) = find_collection_entry(pool, entry_id).await? else {
        return Ok(None);
    };
    let new_order = order_index.unwrap_or(existing.order_index);
    let new_notes = notes.map(str::to_string).or(existing.notes);
    sqlx::query("UPDATE collection_entry SET order_index = ?1, notes = ?2 WHERE id = ?3")
        .bind(new_order)
        .bind(new_notes)
        .bind(entry_id)
        .execute(pool)
        .await?;
    find_collection_entry(pool, entry_id).await
}

pub async fn remove_collection_entry(
    pool: &SqlitePool,
    entry_id: i64,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM collection_entry WHERE id = ?1")
        .bind(entry_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn reorder_collection_entries(
    pool: &SqlitePool,
    collection_id: i64,
    orders: &[(i64, i64)],
) -> Result<bool, sqlx::Error> {
    if find_collection(pool, collection_id).await?.is_none() {
        return Ok(false);
    }
    for (entry_id, order_index) in orders {
        sqlx::query(
            "UPDATE collection_entry SET order_index = ?1 WHERE id = ?2 AND collection_id = ?3",
        )
        .bind(order_index)
        .bind(entry_id)
        .bind(collection_id)
        .execute(pool)
        .await?;
    }
    update_collection_cover_video(pool, collection_id).await?;
    Ok(true)
}

/// `CollectionService.updateCoverVideo`: only fills a missing cover, and only
/// from the first entry when that entry is a local video.
pub async fn update_collection_cover_video(
    pool: &SqlitePool,
    collection_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE media_collection
         SET cover_video_id = (
             SELECT video_id FROM collection_entry
             WHERE collection_id = ?1 ORDER BY order_index ASC, id ASC LIMIT 1
         )
         WHERE id = ?1
           AND cover_video_id IS NULL
           AND (
             SELECT video_id FROM collection_entry
             WHERE collection_id = ?1 ORDER BY order_index ASC, id ASC LIMIT 1
           ) IS NOT NULL",
    )
    .bind(collection_id)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, FromRow)]
pub struct CollectionWatchProgressRow {
    pub id: i64,
    pub profile_id: Option<i64>,
    pub collection_id: Option<i64>,
    pub last_video_id: Option<i64>,
    pub last_entry_index: i64,
    pub total_entries: i64,
    pub completed_entries: i64,
    pub progress: f64,
    pub last_updated: Option<String>,
}

const PROGRESS_COLS: &str = "id, profile_id, collection_id, last_video_id, last_entry_index, \
     total_entries, completed_entries, progress, last_updated";

pub async fn find_collection_progress(
    pool: &SqlitePool,
    profile_id: i64,
    collection_id: i64,
) -> Result<Option<CollectionWatchProgressRow>, sqlx::Error> {
    sqlx::query_as::<_, CollectionWatchProgressRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {PROGRESS_COLS} FROM collection_watch_progress \
         WHERE profile_id = ?1 AND collection_id = ?2 ORDER BY id LIMIT 1"
    )))
    .bind(profile_id)
    .bind(collection_id)
    .fetch_optional(pool)
    .await
}

pub async fn update_collection_progress(
    pool: &SqlitePool,
    profile_id: i64,
    collection_id: i64,
    last_video_id: Option<i64>,
    entry_index: i64,
    total_entries: i64,
    completed_entries: i64,
) -> Result<Option<CollectionWatchProgressRow>, sqlx::Error> {
    if find_collection(pool, collection_id).await?.is_none() {
        return Ok(None);
    }
    let progress = if total_entries > 0 {
        ((completed_entries as f64) / (total_entries as f64)).min(1.0)
    } else {
        0.0
    };
    let now = now_local_iso();
    if let Some(existing) = find_collection_progress(pool, profile_id, collection_id).await? {
        sqlx::query(
            "UPDATE collection_watch_progress SET last_video_id = ?1, last_entry_index = ?2, \
             total_entries = ?3, completed_entries = ?4, progress = ?5, last_updated = ?6 \
             WHERE id = ?7",
        )
        .bind(last_video_id)
        .bind(entry_index)
        .bind(total_entries)
        .bind(completed_entries)
        .bind(progress)
        .bind(&now)
        .bind(existing.id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO collection_watch_progress \
             (profile_id, collection_id, last_video_id, last_entry_index, total_entries, \
              completed_entries, progress, last_updated) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(profile_id)
        .bind(collection_id)
        .bind(last_video_id)
        .bind(entry_index)
        .bind(total_entries)
        .bind(completed_entries)
        .bind(progress)
        .bind(&now)
        .execute(pool)
        .await?;
    }
    find_collection_progress(pool, profile_id, collection_id).await
}

/// `CollectionWatchProgressService.markCompleted`: mark an existing progress row
/// complete (completedEntries = totalEntries, progress = 1.0). Missing
/// collection or progress row is a no-op.
pub async fn mark_collection_completed(
    pool: &SqlitePool,
    profile_id: i64,
    collection_id: i64,
) -> Result<(), sqlx::Error> {
    if find_collection(pool, collection_id).await?.is_none() {
        return Ok(());
    }
    let Some(existing) = find_collection_progress(pool, profile_id, collection_id).await? else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE collection_watch_progress SET completed_entries = total_entries, \
         progress = 1.0, last_updated = ?2 WHERE id = ?1",
    )
    .bind(existing.id)
    .bind(now_local_iso())
    .execute(pool)
    .await?;
    Ok(())
}

/// `CollectionWatchProgressService.getInProgress`: rows with 0 < progress < 1.
pub async fn list_in_progress_watch_progress(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Vec<CollectionWatchProgressRow>, sqlx::Error> {
    sqlx::query_as::<_, CollectionWatchProgressRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {PROGRESS_COLS} FROM collection_watch_progress \
         WHERE profile_id = ?1 AND progress > 0 AND progress < 1.0 \
         ORDER BY last_updated DESC"
    )))
    .bind(profile_id)
    .fetch_all(pool)
    .await
}

/// Active videos (`Video.list("isActive", true)`) used by the collection
/// "Add Videos" picker.
pub async fn list_active_videos(pool: &SqlitePool) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE is_active = 1 ORDER BY id",
    )))
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------- Series write API (SeriesAPI / SeriesService)

/// Writable `Series` columns (`SeriesService.create` / `SeriesService.update`).
/// Element-collection fields are stored as JSON text arrays; `seasonEpisodeCounts`
/// is derived by enrichment and is not writable through the REST API.
#[derive(Debug, Clone, Default)]
pub struct SeriesFields {
    pub logo_path: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub hero_path: Option<String>,
    pub fanart_path: Option<String>,
    pub still_path: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub genres_json: Option<String>,
    pub directors_json: Option<String>,
    pub writers_json: Option<String>,
    pub cast_json: Option<String>,
    pub production_companies_json: Option<String>,
    pub networks_json: Option<String>,
    pub imdb_rating: Option<f64>,
    pub tmdb_rating: Option<f64>,
    pub metacritic_rating: Option<f64>,
    pub vote_count: Option<i64>,
    pub popularity_score: Option<f64>,
    pub release_year: Option<i64>,
    pub runtime_mins: Option<i64>,
    pub mpaa_rating: Option<String>,
    pub status: Option<String>,
    pub original_language: Option<String>,
    pub production_countries: Option<String>,
    pub release_date: Option<String>,
    pub trailer_url: Option<String>,
    pub parents_guide: Option<String>,
    pub absolute_season_lengths: Option<String>,
    pub force_absolute_numbering: Option<bool>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub budget: Option<i64>,
    pub revenue: Option<i64>,
    pub collection_name: Option<String>,
    pub franchise_name: Option<String>,
    pub akas_json: Option<String>,
    pub keywords_json: Option<String>,
}

impl SeriesFields {
    pub fn from_row(row: &SeriesRow) -> Self {
        Self {
            logo_path: row.logo_path.clone(),
            poster_path: row.poster_path.clone(),
            backdrop_path: row.backdrop_path.clone(),
            hero_path: row.hero_path.clone(),
            fanart_path: row.fanart_path.clone(),
            still_path: row.still_path.clone(),
            title: row.title.clone(),
            description: row.description.clone(),
            tagline: row.tagline.clone(),
            overview: row.overview.clone(),
            genres_json: row.genres_json.clone(),
            directors_json: row.directors_json.clone(),
            writers_json: row.writers_json.clone(),
            cast_json: row.cast_json.clone(),
            production_companies_json: row.production_companies_json.clone(),
            networks_json: row.networks_json.clone(),
            imdb_rating: row.imdb_rating,
            tmdb_rating: row.tmdb_rating,
            metacritic_rating: row.metacritic_rating,
            vote_count: row.vote_count,
            popularity_score: row.popularity_score,
            release_year: row.release_year,
            runtime_mins: row.runtime_mins,
            mpaa_rating: row.mpaa_rating.clone(),
            status: row.status.clone(),
            original_language: row.original_language.clone(),
            production_countries: row.production_countries.clone(),
            release_date: row.release_date.clone(),
            trailer_url: row.trailer_url.clone(),
            parents_guide: row.parents_guide.clone(),
            absolute_season_lengths: row.absolute_season_lengths.clone(),
            force_absolute_numbering: row.force_absolute_numbering,
            imdb_id: row.imdb_id.clone(),
            tmdb_id: row.tmdb_id,
            tvdb_id: row.tvdb_id,
            budget: row.budget,
            revenue: row.revenue,
            collection_name: row.collection_name.clone(),
            franchise_name: row.franchise_name.clone(),
            akas_json: row.akas_json.clone(),
            keywords_json: row.keywords_json.clone(),
        }
    }
}

pub async fn count_series(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(pool)
        .await
}

pub async fn list_series_paginated(
    pool: &SqlitePool,
    page: i64,
    size: i64,
) -> Result<Vec<SeriesRow>, sqlx::Error> {
    let offset = page.max(0) * size.max(1);
    let limit = size.max(1);
    sqlx::query_as::<_, SeriesRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SERIES_COLS} FROM series ORDER BY id LIMIT ?1 OFFSET ?2"
    )))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

pub async fn insert_series(pool: &SqlitePool, f: &SeriesFields) -> Result<SeriesRow, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO series (logo_path, poster_path, backdrop_path, hero_path, fanart_path, \
         still_path, title, description, tagline, overview, genres_json, directors_json, \
         writers_json, cast_json, production_companies_json, networks_json, imdb_rating, \
         tmdb_rating, metacritic_rating, vote_count, popularity_score, release_year, runtime_mins, \
         mpaa_rating, status, original_language, production_countries, release_date, trailer_url, \
         parents_guide, absolute_season_lengths, force_absolute_numbering, imdb_id, tmdb_id, \
         tvdb_id, budget, revenue, collection_name, franchise_name, akas_json, keywords_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
         ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, \
         ?35, ?36, ?37, ?38, ?39, ?40, ?41)",
    )
    .bind(&f.logo_path)
    .bind(&f.poster_path)
    .bind(&f.backdrop_path)
    .bind(&f.hero_path)
    .bind(&f.fanart_path)
    .bind(&f.still_path)
    .bind(&f.title)
    .bind(&f.description)
    .bind(&f.tagline)
    .bind(&f.overview)
    .bind(&f.genres_json)
    .bind(&f.directors_json)
    .bind(&f.writers_json)
    .bind(&f.cast_json)
    .bind(&f.production_companies_json)
    .bind(&f.networks_json)
    .bind(f.imdb_rating)
    .bind(f.tmdb_rating)
    .bind(f.metacritic_rating)
    .bind(f.vote_count)
    .bind(f.popularity_score)
    .bind(f.release_year)
    .bind(f.runtime_mins)
    .bind(&f.mpaa_rating)
    .bind(&f.status)
    .bind(&f.original_language)
    .bind(&f.production_countries)
    .bind(&f.release_date)
    .bind(&f.trailer_url)
    .bind(&f.parents_guide)
    .bind(&f.absolute_season_lengths)
    .bind(f.force_absolute_numbering)
    .bind(&f.imdb_id)
    .bind(f.tmdb_id)
    .bind(f.tvdb_id)
    .bind(f.budget)
    .bind(f.revenue)
    .bind(&f.collection_name)
    .bind(&f.franchise_name)
    .bind(&f.akas_json)
    .bind(&f.keywords_json)
    .execute(pool)
    .await?;
    find_series(pool, res.last_insert_rowid())
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn update_series_fields(
    pool: &SqlitePool,
    id: i64,
    f: &SeriesFields,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    if find_series(pool, id).await?.is_none() {
        return Ok(None);
    }
    sqlx::query(
        "UPDATE series SET logo_path = ?1, poster_path = ?2, backdrop_path = ?3, hero_path = ?4, \
         fanart_path = ?5, still_path = ?6, title = ?7, description = ?8, tagline = ?9, \
         overview = ?10, genres_json = ?11, directors_json = ?12, writers_json = ?13, \
         cast_json = ?14, production_companies_json = ?15, networks_json = ?16, \
         imdb_rating = ?17, tmdb_rating = ?18, metacritic_rating = ?19, vote_count = ?20, \
         popularity_score = ?21, release_year = ?22, runtime_mins = ?23, mpaa_rating = ?24, \
         status = ?25, original_language = ?26, production_countries = ?27, release_date = ?28, \
         trailer_url = ?29, parents_guide = ?30, absolute_season_lengths = ?31, \
         force_absolute_numbering = ?32, imdb_id = ?33, tmdb_id = ?34, tvdb_id = ?35, \
         budget = ?36, revenue = ?37, collection_name = ?38, franchise_name = ?39, \
         akas_json = ?40, keywords_json = ?41 WHERE id = ?42",
    )
    .bind(&f.logo_path)
    .bind(&f.poster_path)
    .bind(&f.backdrop_path)
    .bind(&f.hero_path)
    .bind(&f.fanart_path)
    .bind(&f.still_path)
    .bind(&f.title)
    .bind(&f.description)
    .bind(&f.tagline)
    .bind(&f.overview)
    .bind(&f.genres_json)
    .bind(&f.directors_json)
    .bind(&f.writers_json)
    .bind(&f.cast_json)
    .bind(&f.production_companies_json)
    .bind(&f.networks_json)
    .bind(f.imdb_rating)
    .bind(f.tmdb_rating)
    .bind(f.metacritic_rating)
    .bind(f.vote_count)
    .bind(f.popularity_score)
    .bind(f.release_year)
    .bind(f.runtime_mins)
    .bind(&f.mpaa_rating)
    .bind(&f.status)
    .bind(&f.original_language)
    .bind(&f.production_countries)
    .bind(&f.release_date)
    .bind(&f.trailer_url)
    .bind(&f.parents_guide)
    .bind(&f.absolute_season_lengths)
    .bind(f.force_absolute_numbering)
    .bind(&f.imdb_id)
    .bind(f.tmdb_id)
    .bind(f.tvdb_id)
    .bind(f.budget)
    .bind(f.revenue)
    .bind(&f.collection_name)
    .bind(&f.franchise_name)
    .bind(&f.akas_json)
    .bind(&f.keywords_json)
    .bind(id)
    .execute(pool)
    .await?;
    find_series(pool, id).await
}

/// `SeriesService.delete`: unlink episodes (`series_id = NULL`), keep the videos,
/// then delete the series row.
pub async fn delete_series_unlink(pool: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    if find_series(pool, id).await?.is_none() {
        return Ok(false);
    }
    sqlx::query("UPDATE video SET series_id = NULL WHERE series_id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    let res = sqlx::query("DELETE FROM series WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

// ---------------------------------------------------------------- media requests (MediaRequestResource)

#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaRequestRow {
    pub id: i64,
    pub token: String,
    pub kind: String,
    pub title: String,
    #[sqlx(rename = "release_year")]
    #[serde(rename = "year")]
    pub year: Option<i64>,
    pub poster_url: Option<String>,
    pub media_type: Option<String>,
    pub tmdb_id: Option<i64>,
    pub requested_by: Option<String>,
    pub created_at: String,
    pub status: String,
}

const MEDIA_REQUEST_COLS: &str = "id, token, kind, title, release_year, poster_url, media_type, \
     tmdb_id, requested_by, created_at, status";

pub async fn count_pending_media_requests_for_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM media_request WHERE token = ?1 AND status = 'PENDING'")
        .bind(token)
        .fetch_one(pool)
        .await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_media_request(
    pool: &SqlitePool,
    token: &str,
    kind: &str,
    title: &str,
    year: Option<i64>,
    poster_url: Option<&str>,
    media_type: Option<&str>,
    tmdb_id: Option<i64>,
    requested_by: Option<&str>,
    created_at: &str,
    status: &str,
) -> Result<MediaRequestRow, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO media_request (token, kind, title, release_year, poster_url, media_type, \
         tmdb_id, requested_by, created_at, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )
    .bind(token)
    .bind(kind)
    .bind(title)
    .bind(year)
    .bind(poster_url)
    .bind(media_type)
    .bind(tmdb_id)
    .bind(requested_by)
    .bind(created_at)
    .bind(status)
    .execute(pool)
    .await?;
    find_media_request(pool, res.last_insert_rowid())
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn find_media_request(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<MediaRequestRow>, sqlx::Error> {
    sqlx::query_as::<_, MediaRequestRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_REQUEST_COLS} FROM media_request WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn list_media_requests(
    pool: &SqlitePool,
    status: Option<&str>,
) -> Result<Vec<MediaRequestRow>, sqlx::Error> {
    match status {
        Some(status) => {
            sqlx::query_as::<_, MediaRequestRow>(sqlx::AssertSqlSafe(format!(
                "SELECT {MEDIA_REQUEST_COLS} FROM media_request WHERE status = ?1 \
                 ORDER BY created_at DESC, id DESC LIMIT 200"
            )))
            .bind(status)
            .fetch_all(pool)
            .await
        }
        None => {
            sqlx::query_as::<_, MediaRequestRow>(sqlx::AssertSqlSafe(format!(
                "SELECT {MEDIA_REQUEST_COLS} FROM media_request ORDER BY created_at DESC, id DESC LIMIT 200"
            )))
            .fetch_all(pool)
            .await
        }
    }
}

pub async fn update_media_request_status(
    pool: &SqlitePool,
    id: i64,
    status: &str,
) -> Result<Option<MediaRequestRow>, sqlx::Error> {
    if find_media_request(pool, id).await?.is_none() {
        return Ok(None);
    }
    sqlx::query("UPDATE media_request SET status = ?1 WHERE id = ?2")
        .bind(status)
        .bind(id)
        .execute(pool)
        .await?;
    find_media_request(pool, id).await
}

// ---------------------------------------------------------------- cinema home (VideoService.getCinemaHomeData)

/// `Video.find("isActive = ?1 and type = ?2 order by dateAdded desc", true, "movie").range(0, 99)`.
pub async fn list_cinema_movies(pool: &SqlitePool) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE is_active = 1 AND type = 'movie' ORDER BY date_added DESC, id DESC LIMIT 100",
    )))
    .fetch_all(pool)
    .await
}

/// Active episode videos of a series, newest first (`getCinemaHomeData` episodes query).
pub async fn list_cinema_episodes(pool: &SqlitePool) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE is_active = 1 AND type = 'episode' AND series_title IS NOT NULL \
         AND (content_type IS NULL OR content_type = 'episode') \
         ORDER BY date_added DESC, id DESC",
    )))
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------- video genre seeding (GenreAPI / GenreSeedingService)

#[derive(Debug, Clone, FromRow)]
pub struct GenreRow {
    pub id: i64,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    pub icon: Option<String>,
    pub sort_order: Option<i64>,
    pub is_active: bool,
    pub parent_genre_id: Option<i64>,
}

const GENRE_COLS: &str =
    "id, name, slug, description, color, icon, sort_order, is_active, parent_genre_id";

pub async fn find_genre_by_slug(
    pool: &SqlitePool,
    slug: &str,
) -> Result<Option<GenreRow>, sqlx::Error> {
    sqlx::query_as::<_, GenreRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {GENRE_COLS} FROM genre WHERE slug = ?1 LIMIT 1"
    )))
    .bind(slug)
    .fetch_optional(pool)
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_seeded_genre(
    pool: &SqlitePool,
    name: &str,
    slug: &str,
    description: &str,
    color: &str,
    icon: &str,
    sort_order: i64,
    parent_genre_id: Option<i64>,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO genre (name, slug, description, color, icon, sort_order, is_active, parent_genre_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
    )
    .bind(name)
    .bind(slug)
    .bind(description)
    .bind(color)
    .bind(icon)
    .bind(sort_order)
    .bind(parent_genre_id)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

/// Updates the seeded fields of an existing genre. `parent_update` mirrors Java:
/// `Some(parent_id)` when the definition has a parent slug (even if the parent row
/// was missing, which clears the parent), `None` when the definition has no parent
/// slug (the previous parent is left untouched).
#[allow(clippy::too_many_arguments)]
pub async fn update_seeded_genre(
    pool: &SqlitePool,
    id: i64,
    name: &str,
    description: &str,
    color: &str,
    icon: &str,
    sort_order: i64,
    parent_update: Option<Option<i64>>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE genre SET name = ?1, description = ?2, color = ?3, icon = ?4, \
         sort_order = ?5, is_active = 1 WHERE id = ?6",
    )
    .bind(name)
    .bind(description)
    .bind(color)
    .bind(icon)
    .bind(sort_order)
    .bind(id)
    .execute(pool)
    .await?;
    if let Some(parent_id) = parent_update {
        sqlx::query("UPDATE genre SET parent_genre_id = ?1 WHERE id = ?2")
            .bind(parent_id)
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GenreSeedingCounts {
    pub total_genres: i64,
    pub parent_genres: i64,
    pub child_genres: i64,
    pub videos_with_genres: i64,
    pub total_assignments: i64,
}

pub async fn genre_seeding_counts(pool: &SqlitePool) -> Result<GenreSeedingCounts, sqlx::Error> {
    let total_genres = sqlx::query_scalar("SELECT COUNT(*) FROM genre WHERE is_active = 1")
        .fetch_one(pool)
        .await?;
    let parent_genres = sqlx::query_scalar(
        "SELECT COUNT(*) FROM genre WHERE parent_genre_id IS NULL AND is_active = 1",
    )
    .fetch_one(pool)
    .await?;
    let child_genres = sqlx::query_scalar(
        "SELECT COUNT(*) FROM genre WHERE parent_genre_id IS NOT NULL AND is_active = 1",
    )
    .fetch_one(pool)
    .await?;
    let videos_with_genres = sqlx::query_scalar(
        "SELECT COUNT(*) FROM video WHERE is_active = 1 AND id IN \
         (SELECT DISTINCT video_id FROM video_genres)",
    )
    .fetch_one(pool)
    .await?;
    let total_assignments = sqlx::query_scalar("SELECT COUNT(*) FROM video_genres")
        .fetch_one(pool)
        .await?;
    Ok(GenreSeedingCounts {
        total_genres,
        parent_genres,
        child_genres,
        videos_with_genres,
        total_assignments,
    })
}

/// `Video.list("isActive = true and (type = 'movie' or type = 'episode')")`.
pub async fn list_videos_for_genre_seeding(
    pool: &SqlitePool,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE is_active = 1 AND (type = 'movie' OR type = 'episode') ORDER BY id",
    )))
    .fetch_all(pool)
    .await
}

pub async fn delete_video_genres_for_video(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM video_genres WHERE video_id = ?1")
        .bind(video_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn insert_video_genre(
    pool: &SqlitePool,
    video_id: i64,
    genre_id: i64,
    relevance: f64,
    order_index: i64,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO video_genres (video_id, genre_id, relevance, order_index) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(video_id)
    .bind(genre_id)
    .bind(relevance)
    .bind(order_index)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn delete_all_video_genres(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM video_genres")
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_all_genres(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM genre").execute(pool).await?;
    Ok(())
}

// ---------------------------------------------------------------- video metadata management (VideoManagementApi)

/// All videos whose stored `series_title` matches exactly (rename / unlock-series / etc.).
pub async fn list_videos_by_series_title(
    pool: &SqlitePool,
    series_title: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE series_title = ?1 ORDER BY id",
    )))
    .bind(series_title)
    .fetch_all(pool)
    .await
}

/// Rows with a leading `[` in title/episode title whose title was not manually edited
/// (`cleanLeadingBracketTitles` candidate query).
pub async fn list_bracket_title_candidates(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE (title LIKE '[%' OR episode_title LIKE '[%') \
         AND (title_manually_edited IS NULL OR title_manually_edited = 0) \
         ORDER BY id LIMIT ?1",
    )))
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Episodes with no season number, optionally filtered by series title (case-insensitive)
/// for season propagation (`propagateSeasonNumber`).
pub async fn list_episodes_missing_season(
    pool: &SqlitePool,
    series_title: Option<&str>,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    match series_title {
        Some(title) => {
            sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
                "WHERE type = 'episode' AND season_number IS NULL \
                 AND LOWER(series_title) = LOWER(?1) ORDER BY id",
            )))
            .bind(title)
            .fetch_all(pool)
            .await
        }
        None => {
            sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
                "WHERE type = 'episode' AND season_number IS NULL ORDER BY id",
            )))
            .fetch_all(pool)
            .await
        }
    }
}

/// Bulk ignore/restore of every episode of a series (`setSeriesMetadataIgnored`).
pub async fn set_series_metadata_ignored(
    pool: &SqlitePool,
    series_title: &str,
    ignored: bool,
) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE video SET metadata_ignored = ?1 \
         WHERE type = 'episode' AND LOWER(series_title) = LOWER(?2)",
    )
    .bind(ignored)
    .bind(series_title)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Episodes used to build the manage-panel TV show cards
/// (`findTvShowsForManage` base query).
pub async fn list_episodes_for_manage(pool: &SqlitePool) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE type = 'episode' AND series_title IS NOT NULL \
         AND (content_type IS NULL OR content_type = 'episode') ORDER BY id",
    )))
    .fetch_all(pool)
    .await
}

/// `VideoQueryService.findVideosForVerification`: active, non manually titled videos
/// with complete external ids (movies: imdb+tmdb; episodes: imdb+tmdb+showImdb+season+episode).
pub async fn list_videos_for_verification(
    pool: &SqlitePool,
    max_results: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(
        "WHERE is_active = 1 AND title_manually_edited = 0 AND ( \
         (type = 'movie' AND imdb_id IS NOT NULL AND imdb_id != '' AND tmdb_id IS NOT NULL AND tmdb_id != '') \
         OR \
         (type = 'episode' AND imdb_id IS NOT NULL AND imdb_id != '' AND \
          tmdb_id IS NOT NULL AND tmdb_id != '' AND \
          show_imdb_id IS NOT NULL AND show_imdb_id != '' AND \
          season_number IS NOT NULL AND episode_number IS NOT NULL) \
         ) ORDER BY date_modified DESC LIMIT ?1",
    )))
    .bind(max_results)
    .fetch_all(pool)
    .await
}

/// `VideoQueryService.findVideosNeedingAttention`.
pub async fn list_videos_needing_attention(
    pool: &SqlitePool,
    max_results: i64,
    include_ignored: bool,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let ignored_clause = if include_ignored {
        ""
    } else {
        "AND (metadata_ignored IS NULL OR metadata_ignored = 0) "
    };
    let tail = format!(
        "WHERE is_active = 1 AND title_manually_edited = 0 {ignored_clause}AND ( \
         (type = 'movie' AND (imdb_id IS NULL OR imdb_id = '' OR tmdb_id IS NULL OR tmdb_id = '')) \
         OR (type = 'episode' AND ( \
             ((show_imdb_id IS NULL OR show_imdb_id = '') AND NOT EXISTS \
               (SELECT 1 FROM series s WHERE s.id = video.series_id \
                AND s.imdb_id IS NOT NULL AND s.imdb_id <> '')) \
             OR tmdb_id IS NULL OR tmdb_id = '' OR season_number IS NULL OR episode_number IS NULL \
         )) \
         ) ORDER BY date_added DESC LIMIT ?1"
    );
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(&tail)))
        .bind(max_results)
        .fetch_all(pool)
        .await
}

/// IDs checked by the duration repair pass (`duration > 0 and path is not null`,
/// optional exact series-title filter).
pub async fn list_duration_repair_video_ids(
    pool: &SqlitePool,
    series_title: Option<&str>,
) -> Result<Vec<i64>, sqlx::Error> {
    match series_title {
        Some(title) => {
            sqlx::query_scalar(
                "SELECT id FROM video WHERE duration > 0 AND path IS NOT NULL \
                 AND series_title = ?1 ORDER BY id",
            )
            .bind(title)
            .fetch_all(pool)
            .await
        }
        None => {
            sqlx::query_scalar(
                "SELECT id FROM video WHERE duration > 0 AND path IS NOT NULL ORDER BY id",
            )
            .fetch_all(pool)
            .await
        }
    }
}

// ---------------------------------------------------------------- MetadataEnrichmentWorker candidates

/// `MetadataEnrichmentWorker.processMissingExternalIds` query: active videos
/// whose title was not manually edited and that are not metadata-ignored, where
/// a movie is missing imdbId/tmdbId or has IDs but no rating, or an episode is
/// missing its show IMDb id (including the series fallback), tmdbId, season or
/// episode number. Ordered by id for deterministic batching (Java `page(0,n)`).
pub async fn list_videos_missing_external_ids(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let tail = "WHERE is_active = 1 AND title_manually_edited = 0 \
         AND (metadata_ignored IS NULL OR metadata_ignored = 0) AND ( \
           (type = 'movie' AND (imdb_id IS NULL OR imdb_id = '' OR tmdb_id IS NULL OR tmdb_id = '')) \
           OR (type = 'episode' AND ( \
             ((show_imdb_id IS NULL OR show_imdb_id = '') AND NOT EXISTS \
               (SELECT 1 FROM series s WHERE s.id = video.series_id \
                AND s.imdb_id IS NOT NULL AND s.imdb_id <> '')) \
             OR tmdb_id IS NULL OR tmdb_id = '' \
             OR season_number IS NULL OR episode_number IS NULL)) \
           OR (type = 'movie' AND (imdb_id IS NOT NULL OR tmdb_id IS NOT NULL) \
             AND (imdb_rating IS NULL OR imdb_rating = 0) \
             AND (tmdb_rating IS NULL OR tmdb_rating = 0)) \
         ) ORDER BY id LIMIT ?1";
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(tail)))
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// `MetadataEnrichmentWorker.processMissingIntroOutro` query: active episodes
/// missing an intro or outro start/end timestamp. Recap-only gaps do not block
/// the batch forever (recaps are filled alongside intro/outro when available).
/// Java intentionally does not filter by showImdbId here; IntroDB no-data
/// caching handles the rest.
pub async fn list_episodes_missing_intro_outro(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let tail = "WHERE is_active = 1 AND type = 'episode' \
         AND (intro_start IS NULL OR intro_end IS NULL OR outro_start IS NULL OR outro_end IS NULL) \
         ORDER BY CASE WHEN intro_start IS NULL OR intro_end IS NULL THEN 0 ELSE 1 END, id LIMIT ?1";
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(tail)))
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// Slow recap backfill query: active episodes that already have complete
/// intro/outro markers but no recap markers yet. Processed at a low rate by
/// the metadata enrichment worker so recap-less shows do not starve the main
/// intro/outro backfill.
pub async fn list_episodes_missing_recap(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let tail = "WHERE is_active = 1 AND type = 'episode' \
         AND intro_start IS NOT NULL AND intro_end IS NOT NULL \
         AND outro_start IS NOT NULL AND outro_end IS NOT NULL \
         AND (recap_start IS NULL OR recap_end IS NULL) \
         ORDER BY id LIMIT ?1";
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(tail)))
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// `MetadataEnrichmentWorker.processMissingImages` query: active videos that
/// have a tmdbId but are still missing poster/backdrop/logo/hero (or still for
/// episodes).
pub async fn list_videos_missing_images(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let tail = "WHERE is_active = 1 AND tmdb_id IS NOT NULL AND tmdb_id <> '' \
         AND (poster_path IS NULL OR backdrop_path IS NULL OR logo_path IS NULL \
           OR hero_path IS NULL OR (type = 'episode' AND still_path IS NULL)) \
         ORDER BY id LIMIT ?1";
    sqlx::query_as::<_, VideoRow>(sqlx::AssertSqlSafe(select_video_sql(tail)))
        .bind(limit)
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn memory_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open in-memory sqlite");
        crate::migrate(&pool).await.expect("run migrations");
        pool
    }

    async fn insert_episode(
        pool: &SqlitePool,
        id: i64,
        series: &str,
        season: i64,
        episode: i64,
        folder: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO video (id, path, filename, type, title, series_title, \
             season_number, episode_number, folder, content_type, is_active) \
             VALUES (?1, ?2, ?3, 'episode', ?4, ?5, ?6, ?7, ?8, 'episode', 1)",
        )
        .bind(id)
        .bind(format!("/media/{series}/S{season:02}E{episode:02}.mkv"))
        .bind(format!("S{season:02}E{episode:02}.mkv"))
        .bind(format!("Episode {episode}"))
        .bind(series)
        .bind(season)
        .bind(episode)
        .bind(folder)
        .execute(pool)
        .await
        .expect("insert episode");
    }

    #[tokio::test]
    async fn next_and_previous_episodes_include_folder_grouped_episodes() {
        let pool = memory_pool().await;
        insert_episode(&pool, 1, "Bleach", 1, 311, Some("Bleach 309-337")).await;
        insert_episode(&pool, 2, "Bleach", 1, 312, Some("Bleach 309-337")).await;
        insert_episode(&pool, 3, "Bleach", 1, 313, Some("Bleach 309-337")).await;
        insert_episode(&pool, 4, "Bleach", 1, 314, Some("Bleach 338-366")).await;
        insert_episode(&pool, 5, "Bleach", 2, 1, None).await;

        let next = find_next_episode_same_season(&pool, "Bleach", Some(1), 312)
            .await
            .expect("next same season")
            .expect("folder-grouped next episode");
        assert_eq!(next.id, 3);

        let next_folder = find_next_episode_same_season(&pool, "Bleach", Some(1), 313)
            .await
            .expect("next across folders")
            .expect("next across folder groups");
        assert_eq!(next_folder.id, 4);

        let prev = find_prev_episode_same_season(&pool, "Bleach", Some(1), 312)
            .await
            .expect("prev same season")
            .expect("folder-grouped previous episode");
        assert_eq!(prev.id, 1);

        let next_season = find_next_episode_next_season(&pool, "Bleach", 1)
            .await
            .expect("next season")
            .expect("season 2 episode");
        assert_eq!(next_season.id, 5);

        let prev_season = find_prev_episode_prev_season(&pool, "Bleach", 2)
            .await
            .expect("prev season")
            .expect("last episode of prior season");
        assert_eq!(prev_season.id, 4);
    }

    #[tokio::test]
    async fn missing_intro_outro_query_ignores_recap_only_gaps() {
        let pool = memory_pool().await;
        insert_episode(&pool, 10, "Show", 1, 1, None).await;
        insert_episode(&pool, 11, "Show", 1, 2, None).await;
        insert_episode(&pool, 12, "Show", 1, 3, None).await;
        sqlx::query(
            "UPDATE video SET intro_start = 10, intro_end = 40, outro_start = 1300, \
             outro_end = 1400 WHERE id IN (10, 11, 12)",
        )
        .execute(&pool)
        .await
        .expect("seed markers");
        // Episodes 10 and 11 are complete except for recap (not in this query);
        // episode 12 is missing intro.
        sqlx::query("UPDATE video SET recap_start = 120, recap_end = 200 WHERE id = 10")
            .execute(&pool)
            .await
            .expect("seed recap");
        sqlx::query("UPDATE video SET intro_start = NULL, intro_end = NULL WHERE id = 12")
            .execute(&pool)
            .await
            .expect("break intro");

        let rows = list_episodes_missing_intro_outro(&pool, 10)
            .await
            .expect("candidates");
        assert_eq!(rows.iter().map(|v| v.id).collect::<Vec<_>>(), vec![12]);
    }

    #[tokio::test]
    async fn missing_recap_query_only_returns_complete_intro_outro_episodes() {
        let pool = memory_pool().await;
        insert_episode(&pool, 10, "Show", 1, 1, None).await;
        insert_episode(&pool, 11, "Show", 1, 2, None).await;
        insert_episode(&pool, 12, "Show", 1, 3, None).await;
        sqlx::query(
            "UPDATE video SET intro_start = 10, intro_end = 40, outro_start = 1300, \
             outro_end = 1400 WHERE id IN (10, 11, 12)",
        )
        .execute(&pool)
        .await
        .expect("seed markers");
        // 10 has a complete recap; 11 has intro/outro but no recap; 12 is
        // missing outro and belongs to the main backfill instead.
        sqlx::query("UPDATE video SET recap_start = 0, recap_end = 55 WHERE id = 10")
            .execute(&pool)
            .await
            .expect("seed recap");
        sqlx::query("UPDATE video SET outro_start = NULL, outro_end = NULL WHERE id = 12")
            .execute(&pool)
            .await
            .expect("break outro");

        let rows = list_episodes_missing_recap(&pool, 10)
            .await
            .expect("candidates");
        assert_eq!(rows.iter().map(|v| v.id).collect::<Vec<_>>(), vec![11]);
    }
}
