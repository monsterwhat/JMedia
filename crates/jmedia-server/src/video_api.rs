//! `/api/video/*` browse, progress/watchlist and scan endpoints — port of
//! `API/Rest/VideoAPI.java` (library-scanning and library-browsing subset).
//!
//! Thumbnail/storyboard image serving, metadata enrichment providers, subtitle
//! extraction and the streaming engine are ported in later milestones; those routes
//! are not registered yet.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::external_video_repo;
use jmedia_db::music_repo::now_local_iso;
use jmedia_db::scan_state_repo;
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SeriesRow, VideoRow};
use jmedia_video::scanner::{self, ScanProgress};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::http::{err, ok, ok_empty, raw_json};
use crate::middleware::AuthContext;

type Q = HashMap<String, String>;

fn qstr(q: &Q, key: &str, default: &str) -> String {
    q.get(key).cloned().unwrap_or_else(|| default.to_string())
}

macro_rules! qi64 {
    ($q:expr, $key:expr, $default:expr) => {{
        match crate::http::query_int($q, $key) {
            Ok(value) => value.unwrap_or($default),
            Err(resp) => return resp,
        }
    }};
}

macro_rules! qopt_i64 {
    ($q:expr, $key:expr) => {{
        match crate::http::query_long($q, $key) {
            Ok(value) => value,
            Err(resp) => return resp,
        }
    }};
}

async fn active_profile(state: &AppState, ctx: &AuthContext) -> Option<i64> {
    settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.id)
}

/// Spawn a library scan in the background (`VideoImportService.scanAndCreate`).
pub(crate) fn spawn_video_scan(state: &AppState, force_full: bool, queue_enrichment: bool) {
    crate::video_scan_executor::register_scan_gate(state);
    let video_db = state.video_db.clone();
    let settings = state.settings.clone();
    let default_music = state.config.default_music_path.clone();
    let default_video = state.config.default_video_path.clone();
    let progress: Arc<ScanProgress> = state.video_scan.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        let root =
            match settings_repo::get_or_create_settings(&settings, &default_music, &default_video)
                .await
            {
                Ok(s) => s.video_library_path.filter(|p| !p.trim().is_empty()),
                Err(e) => {
                    tracing::error!("Video scan: settings load failed: {}", e);
                    None
                }
            };
        let Some(root) = root else {
            tracing::warn!("Video scan skipped: no video library path configured");
            return;
        };
        tracing::info!(
            "Starting per-video library scan ({}): {}",
            if force_full { "full" } else { "incremental" },
            root
        );
        let summary =
            scanner::scan_library(&video_db, &PathBuf::from(root), &progress, force_full).await;
        tracing::info!(
            "Scan and create completed. Created {} videos.",
            summary.created
        );
        tracing::info!(
            "Video scan finished: created={} updated={} skipped={} failed={}",
            summary.created,
            summary.updated,
            summary.skipped,
            summary.failed
        );
        if queue_enrichment {
            state_clone
                .video_enrichment
                .queue_all_unenriched(&state_clone)
                .await;
            state_clone
                .video_enrichment
                .queue_all_missing_genres(&state_clone)
                .await;
        }
        spawn_thumbnail_regeneration(&state_clone);
        crate::video_optimizer::kick(state_clone.clone());
    });
}

/// Trigger the Java `queueAllVideosForRegeneration` sweep off the scan path.
fn spawn_thumbnail_regeneration(state: &AppState) {
    let thumbs_state = state.clone();
    tokio::spawn(async move {
        thumbs_state
            .thumbs
            .clone()
            .regenerate_all(&thumbs_state)
            .await;
    });
}

fn json_list(videos: &[VideoRow]) -> Vec<Value> {
    videos.iter().map(|v| v.to_json()).collect()
}

/// Java's `getAllMovies` uses a standalone `new ObjectMapper()
/// .registerModule(new JavaTimeModule())`, which leaves
/// `WRITE_DATES_AS_TIMESTAMPS` enabled. LocalDateTime fields therefore
/// serialize as `[year, month, day, hour, minute, second, nano]` on this
/// endpoint only, unlike the CDI ObjectMapper's ISO strings elsewhere.
fn jackson_local_datetime_array(raw: &str) -> Option<Value> {
    use chrono::{Datelike, NaiveDateTime, Timelike};
    let trimmed = raw.trim();
    let dt = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    Some(json!([
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.nanosecond()
    ]))
}

fn with_movies_mapper_dates(mut value: Value, keys: &[&str]) -> Value {
    if let Some(obj) = value.as_object_mut() {
        for key in keys {
            if let Some(raw) = obj.get(*key).and_then(Value::as_str)
                && let Some(arr) = jackson_local_datetime_array(raw)
            {
                obj.insert((*key).to_string(), arr);
            }
        }
    }
    value
}

fn movie_json(v: &VideoRow) -> Value {
    with_movies_mapper_dates(
        v.to_json(),
        &[
            "dateAdded",
            "lastWatched",
            "dateModified",
            "favoritedAt",
            "userRatingDate",
        ],
    )
}

fn external_movie_json(ev: &external_video_repo::ExternalVideoRow) -> Value {
    with_movies_mapper_dates(
        external_video_repo::external_video_entity_json(ev),
        &["lastUpdated"],
    )
}

/// `VideoMetadataDTO` JSON (constructor field mapping from `VideoMetadataDTO.java`).
fn build_metadata_dto(
    video: &VideoRow,
    series: Option<&SeriesRow>,
    resume_time: f64,
    favorite: bool,
) -> Value {
    let mut dto = Map::new();
    dto.insert("id".to_string(), json!(video.id));
    dto.insert("title".to_string(), json!(video.title));
    dto.insert("type".to_string(), json!(video.video_type));
    dto.insert("introStart".to_string(), json!(video.intro_start));
    dto.insert("introEnd".to_string(), json!(video.intro_end));
    dto.insert("outroStart".to_string(), json!(video.outro_start));
    dto.insert("outroEnd".to_string(), json!(video.outro_end));
    dto.insert("recapStart".to_string(), json!(video.recap_start));
    dto.insert("recapEnd".to_string(), json!(video.recap_end));
    dto.insert("duration".to_string(), json!(video.duration));
    let file_size = if video.size > 0 {
        video.size
    } else {
        video.file_size
    };
    dto.insert("fileSize".to_string(), json!(file_size));
    dto.insert("resumeTime".to_string(), json!(resume_time));

    let list_of = |raw: &Option<String>| -> Value {
        raw.as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null)
    };
    let non_empty = |raw: &Option<String>| -> bool {
        raw.as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_array().map(|a| !a.is_empty()))
            .unwrap_or(false)
    };

    match series {
        Some(s) => {
            dto.insert("logoPath".to_string(), json!(s.logo_path));
            dto.insert("heroPath".to_string(), json!(s.hero_path));
            dto.insert("backdropPath".to_string(), json!(s.backdrop_path));
            dto.insert("posterPath".to_string(), json!(s.poster_path));
            dto.insert("originalLanguage".to_string(), json!(s.original_language));
            dto.insert("runtimeMins".to_string(), json!(s.runtime_mins));
            dto.insert("imdbRating".to_string(), json!(s.imdb_rating));
            dto.insert("tmdbRating".to_string(), json!(s.tmdb_rating));
            dto.insert("releaseYear".to_string(), json!(s.release_year));
            dto.insert(
                "description".to_string(),
                json!(s.description.clone().or_else(|| video.description.clone())),
            );
            dto.insert(
                "tagline".to_string(),
                json!(s.tagline.clone().or_else(|| video.tagline.clone())),
            );
            let overview = match s.overview.as_deref() {
                Some(o) if !o.trim().is_empty() => s.overview.clone(),
                _ => video.overview.clone(),
            };
            dto.insert("overview".to_string(), json!(overview));
            let genres = if non_empty(&s.genres_json) {
                list_of(&s.genres_json)
            } else if video.genres_json.is_some() {
                list_of(&video.genres_json)
            } else {
                Value::Null
            };
            dto.insert("genres".to_string(), genres);
            let networks = if non_empty(&s.networks_json) {
                list_of(&s.networks_json)
            } else if video.networks_json.is_some() {
                list_of(&video.networks_json)
            } else {
                Value::Null
            };
            dto.insert("networks".to_string(), networks);
            let directors = if non_empty(&s.directors_json) {
                list_of(&s.directors_json)
            } else if video.directors_json.is_some() {
                list_of(&video.directors_json)
            } else {
                Value::Null
            };
            dto.insert("directors".to_string(), directors);
        }
        None => {
            dto.insert("logoPath".to_string(), json!(video.logo_path));
            dto.insert("heroPath".to_string(), json!(video.hero_path));
            dto.insert("description".to_string(), json!(video.description));
            dto.insert("tagline".to_string(), json!(video.tagline));
            dto.insert("overview".to_string(), json!(video.overview));
            dto.insert("genres".to_string(), list_of(&video.genres_json));
            dto.insert("backdropPath".to_string(), json!(video.backdrop_path));
            dto.insert("posterPath".to_string(), json!(video.poster_path));
            dto.insert("networks".to_string(), list_of(&video.networks_json));
            dto.insert("directors".to_string(), list_of(&video.directors_json));
            dto.insert(
                "originalLanguage".to_string(),
                json!(video.original_language),
            );
            dto.insert("runtimeMins".to_string(), json!(video.runtime_mins));
            dto.insert("imdbRating".to_string(), json!(video.imdb_rating));
            dto.insert("tmdbRating".to_string(), json!(video.tmdb_rating));
            dto.insert("releaseYear".to_string(), json!(video.release_year));
        }
    }
    dto.insert("seriesTitle".to_string(), json!(video.series_title));
    dto.insert("seasonNumber".to_string(), json!(video.season_number));
    dto.insert("episodeNumber".to_string(), json!(video.episode_number));
    dto.insert("episodeTitle".to_string(), json!(video.episode_title));
    dto.insert("thumbnailPath".to_string(), json!(video.thumbnail_path));
    dto.insert("favorite".to_string(), json!(favorite));
    dto.insert("watched".to_string(), Value::Null);
    dto.insert(
        "series".to_string(),
        series
            .map(|s| serde_json::to_value(s).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    );
    dto.insert("contentType".to_string(), json!(video.content_type));
    Value::Object(dto)
}

/// `GET /api/video/{videoId}?textOnly=&profileId=`
pub async fn get_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let profile_id = qopt_i64!(&q, "profileId");
    if let Some(pid) = profile_id {
        match jmedia_db::repo::find_profile_by_id(&state.settings, pid).await {
            Ok(Some(p)) if p.user_id == Some(ctx.user_id) => {}
            Ok(_) => {
                tracing::warn!(
                    "Rejected video metadata for profile {} requested by user {}",
                    pid,
                    ctx.username
                );
                return StatusCode::FORBIDDEN.into_response();
            }
            Err(e) => {
                tracing::error!("getVideo: profile lookup failed: {}", e);
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }
    let text_only = q
        .get("textOnly")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if !text_only && state.thumbs.ensure_media_images(&state, video_id).await {
        tracing::debug!(
            "getVideo {}: ensureMediaImages downloaded new artwork",
            video_id
        );
    }
    crate::video_metadata::ensure_media_text_metadata(&state, video_id).await;
    let mut video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("getVideo lookup failed for {}: {}", video_id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load video");
        }
    };
    let mut series = match video.series_id {
        Some(sid) => video_repo::find_series(&state.video_db, sid)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    if let Some(series_row) = &series {
        let series_id = series_row.id;
        crate::video_metadata::ensure_series_text_metadata(&state, series_id).await;
        match video_repo::find_video(&state.video_db, video_id).await {
            Ok(Some(v)) => video = v,
            Ok(None) => {}
            Err(e) => tracing::debug!(
                "Could not reload video {} after series enrichment: {}",
                video_id,
                e
            ),
        }
        series = video_repo::find_series(&state.video_db, series_id)
            .await
            .ok()
            .flatten();
    }
    let active_pid = active_profile(&state, &ctx).await;
    let resume_profile = profile_id.or(active_pid);
    let resume_time = match resume_profile {
        Some(pid) => {
            video_repo::get_resume_time(&state.video_db, pid, video.id, video.duration_seconds())
                .await
                .unwrap_or(0.0)
        }
        None => 0.0,
    };
    let favorite = match active_pid {
        Some(pid) => video_repo::find_video_state(&state.video_db, pid, video.id)
            .await
            .ok()
            .flatten()
            .and_then(|s| s.favorite)
            .unwrap_or(false),
        None => false,
    };
    let dto = build_metadata_dto(&video, series.as_ref(), resume_time, favorite);
    ok(dto)
}

/// `GET /api/video/videos?mediaType=&seriesId=`
pub async fn get_all_videos(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let videos = match qopt_i64!(&q, "seriesId") {
        Some(series_id) => match video_repo::find_series(&state.video_db, series_id).await {
            Ok(Some(series)) => {
                video_repo::list_episodes_by_series_id(&state.video_db, series.id, None, 0)
                    .await
                    .unwrap_or_default()
            }
            Ok(None) => return err(StatusCode::NOT_FOUND, "Series not found"),
            Err(e) => {
                tracing::error!("get_all_videos series lookup failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load videos");
            }
        },
        None => video_repo::list_all_videos(&state.video_db)
            .await
            .unwrap_or_default(),
    };
    raw_json(json!(json_list(&videos)))
}

/// `GET /api/video/series/{seriesId}?page=0&size=50`
pub async fn get_videos_by_series(
    State(state): State<AppState>,
    Path(series_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let series = match video_repo::find_series(&state.video_db, series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            tracing::error!("get_videos_by_series lookup failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    let page = qi64!(&q, "page", 0).max(0);
    let size = qi64!(&q, "size", 50).max(1);
    let episodes =
        video_repo::list_episodes_by_series_id(&state.video_db, series.id, Some(size), page * size)
            .await
            .unwrap_or_default();
    ok(json!({
        "seriesId": series.id,
        "seriesTitle": series.title,
        "episodes": json_list(&episodes),
        "page": page,
        "size": size,
    }))
}

/// `GET /api/video/content-type/{contentType}?page=0&size=50`
pub async fn get_videos_by_content_type(
    State(state): State<AppState>,
    Path(content_type): Path<String>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 0).max(0);
    let size = qi64!(&q, "size", 50).max(1);
    let videos =
        video_repo::list_videos_by_content_type(&state.video_db, &content_type, size, page * size)
            .await
            .unwrap_or_default();
    let total = video_repo::count_videos_by_content_type(&state.video_db, &content_type)
        .await
        .unwrap_or(0);
    let total_pages = ((total as f64) / (size as f64)).ceil() as i64;
    ok(json!({
        "contentType": content_type,
        "videos": json_list(&videos),
        "page": page,
        "size": size,
        "totalItems": total,
        "totalPages": total_pages,
    }))
}

/// `GET /api/video/continue-watching` (bare JSON array, NON_NULL DTO fields)
pub async fn get_continue_watching(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let Some(pid) = active_profile(&state, &ctx).await else {
        return raw_json(json!([]));
    };
    let in_progress = video_repo::list_in_progress_video_states(&state.video_db, pid)
        .await
        .unwrap_or_default();
    let mut seen_series: HashSet<String> = HashSet::new();
    let mut enriched_series: HashSet<i64> = HashSet::new();
    let mut dtos: Vec<Value> = Vec::new();
    for vs in in_progress {
        let Some(video_id) = vs.video_id else {
            continue;
        };
        let Some(mut video) = video_repo::find_video(&state.video_db, video_id)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        if video.is_episode()
            && let Some(st) = video
                .series_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        {
            let key = st.trim().to_lowercase();
            if !seen_series.insert(key) {
                continue;
            }
        }
        if state.thumbs.ensure_media_images(&state, video_id).await {
            tracing::debug!(
                "getContinueWatching {}: ensureMediaImages downloaded new artwork",
                video_id
            );
        }
        crate::video_metadata::ensure_media_text_metadata(&state, video_id).await;
        if let Some(sid) = video.series_id
            && enriched_series.insert(sid)
        {
            crate::video_metadata::enrich_series_text_metadata_async(&state, sid);
        }
        if let Ok(Some(enriched)) = video_repo::find_video(&state.video_db, video_id).await {
            video = enriched;
        }
        let mut dto = Map::new();
        let mut put = |key: &str, value: Value| {
            if !value.is_null() {
                dto.insert(key.to_string(), value);
            }
        };
        put("id", json!(video.id));
        put("title", json!(video.title));
        put("type", json!(video.video_type));
        put("seriesTitle", json!(video.series_title));
        put("episodeTitle", json!(video.episode_title));
        put("seasonNumber", json!(video.season_number));
        put("episodeNumber", json!(video.episode_number));
        put("description", json!(video.description));
        put("overview", json!(video.overview));
        put("releaseYear", json!(video.release_year));
        put("imdbRating", json!(video.imdb_rating));
        put("duration", json!(video.duration));
        put("thumbnailPath", json!(video.thumbnail_path));
        put("backdropPath", json!(video.backdrop_path));
        put("posterPath", json!(video.poster_path));
        put("logoPath", json!(video.logo_path));
        put(
            "genres",
            video
                .genres_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null),
        );
        let wp = vs.watch_progress.unwrap_or(0.0);
        put("watchProgress", json!(wp));
        put("watchProgressPercent", json!((wp * 100.0) as i64));
        put("watched", json!(vs.watched.unwrap_or(false)));
        dtos.push(Value::Object(dto));
    }
    raw_json(Value::Array(dtos))
}

/// `GET /api/video/shows` (bare JSON array of distinct series titles)
pub async fn get_all_series_titles(State(state): State<AppState>) -> Response {
    let mut titles = match video_repo::distinct_episode_series_titles(&state.video_db).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("get_all_series_titles lookup failed: {}", e);
            Vec::new()
        }
    };
    // Merge external series titles (not already present, case-sensitive contains).
    match external_video_repo::find_external_series_titles(&state.video_db).await {
        Ok(external_titles) => {
            for ext in external_titles {
                if !titles.contains(&ext) {
                    titles.push(ext);
                }
            }
        }
        Err(e) => tracing::warn!("get_all_series_titles external lookup failed: {}", e),
    }
    // Java uses List.sort(String.CASE_INSENSITIVE_ORDER): stable, case-insensitive.
    titles.sort_by_key(|a| a.to_lowercase());
    raw_json(json!(titles))
}

/// `GET /api/video/shows/{seriesTitle}/seasons`
pub async fn get_seasons_for_series(
    State(state): State<AppState>,
    Path(series_title): Path<String>,
) -> Response {
    let mut seasons: Vec<Option<i64>> =
        match video_repo::distinct_seasons_for_series(&state.video_db, &series_title).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(
                    "get_seasons_for_series lookup failed for '{}': {}",
                    series_title,
                    e
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        };
    // Java does `distinct().sorted()` on a `Stream<Integer>` and later calls
    // `Comparator.naturalOrder()`: comparing a null season number throws.
    if seasons.len() > 1 && seasons.iter().any(Option::is_none) {
        tracing::error!(
            "get_seasons_for_series failed for '{}': null season number cannot be sorted",
            series_title
        );
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    seasons.sort_unstable();
    // Merge external season numbers not already present.
    match external_video_repo::find_external_season_numbers(&state.video_db, &series_title).await {
        Ok(external_seasons) => {
            for sn in external_seasons {
                if !seasons.contains(&Some(sn)) {
                    seasons.push(Some(sn));
                }
            }
        }
        Err(e) => {
            tracing::error!(
                "get_seasons_for_series external lookup failed for '{}': {}",
                series_title,
                e
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    }
    if seasons.len() > 1 && seasons.iter().any(Option::is_none) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    seasons.sort_unstable();
    raw_json(json!(seasons))
}

/// `GET /api/video/shows/{seriesTitle}/seasons/{seasonNumber}/episodes`
pub async fn get_episodes_for_season(
    State(state): State<AppState>,
    Path((series_title, raw_season)): Path<(String, String)>,
) -> Response {
    let season_number = match raw_season.parse::<i32>() {
        Ok(n) => n as i64,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let episodes =
        match video_repo::episodes_for_series_season(&state.video_db, &series_title, season_number)
            .await
        {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(
                    "get_episodes_for_season lookup failed for '{}' S{}: {}",
                    series_title,
                    season_number,
                    e
                );
                Vec::new()
            }
        };
    let external_episodes = match external_video_repo::find_external_videos_by_series_and_season(
        &state.video_db,
        &series_title,
        Some(season_number),
    )
    .await
    {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                "get_episodes_for_season external lookup failed for '{}' S{}: {}",
                series_title,
                season_number,
                e
            );
            Vec::new()
        }
    };
    let arr: Vec<Value> = episodes
        .iter()
        .map(|v| {
            let title = v.title.clone().unwrap_or_default();
            let episode_title = v.episode_title.clone().unwrap_or_else(|| title.clone());
            json!({
                "id": v.id,
                "episodeNumber": v.episode_number.unwrap_or(0),
                "seasonNumber": v.season_number.unwrap_or(0),
                "episodeTitle": episode_title,
                "title": title,
            })
        })
        .collect();
    let ext_arr: Vec<Value> = external_episodes
        .iter()
        .map(|ev| {
            let title = ev.title.clone().unwrap_or_default();
            let episode_title = ev.episode_title.clone().unwrap_or_else(|| title.clone());
            json!({
                "id": ev.id,
                "episodeNumber": ev.episode_number.unwrap_or(0),
                "seasonNumber": ev.season_number.unwrap_or(0),
                "episodeTitle": episode_title,
                "title": title,
            })
        })
        .collect();
    raw_json(json!({ "episodes": arr, "externalEpisodes": ext_arr }))
}

/// `GET /api/video/movies?page=1&limit=50`
pub async fn get_all_movies(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let mut page = qi64!(&q, "page", 1);
    let mut limit = qi64!(&q, "limit", 50);
    if page < 1 {
        page = 1;
    }
    if limit < 1 {
        limit = 50;
    }
    if limit > 500 {
        limit = 500;
    }
    let movie_total = match video_repo::count_videos_by_type(&state.video_db, "movie").await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("get_all_movies count failed: {}", e);
            0
        }
    };
    let movies =
        match video_repo::list_movies_paginated(&state.video_db, limit, (page - 1) * limit).await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("get_all_movies list failed: {}", e);
                Vec::new()
            }
        };
    let external_movies = match external_video_repo::find_external_movies(&state.video_db).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("get_all_movies external lookup failed: {}", e);
            Vec::new()
        }
    };
    // totalItems counts external movies regardless of page; externalMovies are
    // attached to the first page only so later pages never repeat them.
    let total_items = movie_total + external_movies.len() as i64;
    let total_pages = ((total_items as f64) / (limit as f64)).ceil() as i64;
    let external_json: Vec<Value> = if page == 1 {
        external_movies.iter().map(external_movie_json).collect()
    } else {
        Vec::new()
    };
    let movie_json_list: Vec<Value> = movies.iter().map(movie_json).collect();
    raw_json(json!({
        "videos": movie_json_list,
        "page": page,
        "limit": limit,
        "totalItems": total_items,
        "totalPages": total_pages,
        "externalMovies": external_json,
    }))
}

/// `GET /api/video/genres`
pub async fn get_all_genres(State(state): State<AppState>) -> Response {
    match video_repo::list_active_genres(&state.video_db).await {
        Ok(genres) => ok(Value::Array(genres)),
        Err(e) => {
            tracing::error!("Error getting genres: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to get genres")
        }
    }
}

fn genre_series_key(episode: &VideoRow) -> String {
    // Java: seriesTitle.toLowerCase().replaceAll("[^a-z0-9]", "")
    match episode.series_title.as_deref() {
        Some(title) => title
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .collect(),
        None => episode.id.to_string(),
    }
}

/// Deduplicated episode half of `VideoService.findByGenre`: one active episode
/// per matching series whose `Series.genres` contains the genre name.
async fn load_genre_episodes(
    state: &AppState,
    genre_name: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    if genre_name.trim().is_empty() {
        return Ok(Vec::new());
    }
    let titles = video_repo::list_series_titles_matching_genre(&state.video_db, genre_name).await?;
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let episodes =
        video_repo::list_active_episodes_for_series_titles(&state.video_db, &titles).await?;
    let mut seen_series: HashSet<String> = HashSet::new();
    Ok(episodes
        .into_iter()
        .filter(|episode| seen_series.insert(genre_series_key(episode)))
        .collect())
}

/// Merge/paginate exactly like `VideoService.findByGenre` (including the Java
/// quirk that the movie query is paginated first and the merged list is then
/// paginated again with the same offset). Also returns the count Java computes
/// via `findByGenre(slug, 1, Integer.MAX_VALUE).size()`.
fn merge_genre_page(
    all_movies: Vec<VideoRow>,
    episodes: &[VideoRow],
    page: i64,
    limit: i64,
) -> (Vec<VideoRow>, i64) {
    let limit = limit.max(0);
    let mut total_ids: HashSet<i64> = HashSet::new();
    for movie in &all_movies {
        total_ids.insert(movie.id);
    }
    for episode in episodes {
        total_ids.insert(episode.id);
    }
    let total = total_ids.len() as i64;
    if limit == 0 {
        return (Vec::new(), total);
    }
    let offset = ((page.max(1) - 1).saturating_mul(limit)) as usize;
    let movie_page: Vec<VideoRow> = all_movies
        .into_iter()
        .skip(offset)
        .take(limit as usize)
        .collect();
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut merged: Vec<VideoRow> = Vec::new();
    for movie in movie_page {
        if seen_ids.insert(movie.id) {
            merged.push(movie);
        }
    }
    for episode in episodes {
        if seen_ids.insert(episode.id) {
            merged.push(episode.clone());
        }
    }
    let page_rows = merged
        .into_iter()
        .skip(offset)
        .take(limit as usize)
        .collect();
    (page_rows, total)
}

/// Full `VideoService.findByGenre(slug, page, limit)` (movie join table +
/// series-genre episodes, deduped and paginated with the Java quirks).
async fn find_videos_for_genre_slug(
    state: &AppState,
    slug: &str,
    page: i64,
    limit: i64,
) -> Result<(Vec<VideoRow>, i64), sqlx::Error> {
    let Some(genre) = video_repo::find_genre_by_slug(&state.video_db, slug).await? else {
        return Ok((Vec::new(), 0));
    };
    let movies = video_repo::list_genre_movies_all(&state.video_db, genre.id).await?;
    let genre_name = genre.name.as_deref().unwrap_or("");
    let episodes = load_genre_episodes(state, genre_name).await?;
    Ok(merge_genre_page(movies, &episodes, page, limit))
}

/// `GET /api/video/genre/{genreSlug}?page=1&limit=20`
pub async fn get_videos_by_genre(
    State(state): State<AppState>,
    Path(genre_slug): Path<String>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 20).max(1);
    match find_videos_for_genre_slug(&state, &genre_slug, page, limit).await {
        Ok((videos, total)) => {
            let total_pages = ((total as f64) / (limit as f64)).ceil() as i64;
            ok(json!({
                "videos": json_list(&videos),
                "page": page,
                "limit": limit,
                "totalItems": total,
                "totalPages": total_pages,
            }))
        }
        Err(e) => {
            tracing::error!("Error getting videos by genre: {}: {}", genre_slug, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to get videos by genre",
            )
        }
    }
}

/// `GET /api/video/genres/multiple?genres=a&genres=b`
pub async fn get_videos_by_multiple_genres(
    State(state): State<AppState>,
    Query(q): Query<Q>,
    uri: axum::http::Uri,
) -> Response {
    let mut slugs: Vec<String> = Vec::new();
    {
        let raw = uri.query().unwrap_or("").to_string();
        for pair in raw.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k == "genres" {
                let decoded = url_decode(v);
                if !decoded.trim().is_empty() && !slugs.contains(&decoded) {
                    slugs.push(decoded);
                }
            }
        }
    }
    if slugs.is_empty()
        && let Some(v) = q.get("genres").filter(|v| !v.trim().is_empty())
    {
        slugs.push(v.clone());
    }
    if slugs.is_empty() {
        return err(StatusCode::BAD_REQUEST, "At least one genre required");
    }
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let offset = (page.max(1) - 1).saturating_mul(limit);
    let videos =
        match video_repo::list_videos_for_genre_slugs_page(&state.video_db, &slugs, limit, offset)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("Error getting videos by genres: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to get videos by genres",
                );
            }
        };
    let total = match video_repo::count_videos_for_genre_slugs(&state.video_db, &slugs).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("Error counting videos by genres: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to get videos by genres",
            );
        }
    };
    let total_pages = ((total as f64) / (limit as f64)).ceil() as i64;
    ok(json!({
        "videos": json_list(&videos),
        "page": page,
        "limit": limit,
        "totalItems": total,
        "totalPages": total_pages,
    }))
}

fn url_decode(v: &str) -> String {
    let bytes = v.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(h) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(h);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// `GET /api/video/genre/{genreSlug}/recommendations?userId=&limit=10`
pub async fn get_recommended_by_genre(
    State(state): State<AppState>,
    Path(genre_slug): Path<String>,
    Query(q): Query<Q>,
) -> Response {
    if qopt_i64!(&q, "userId").is_none() {
        return err(StatusCode::BAD_REQUEST, "userId required");
    }
    let limit = qi64!(&q, "limit", 10);
    if limit < 0 {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to get recommendations",
        );
    }
    // Java `findRecommendedByGenre`: findByGenre(slug, 1, 20), then the
    // service limits to 10, and the endpoint slices only if `limit` is smaller.
    match find_videos_for_genre_slug(&state, &genre_slug, 1, 20).await {
        Ok((mut videos, _)) => {
            videos.truncate(10usize.min(limit as usize));
            ok(json_list(&videos))
        }
        Err(e) => {
            tracing::error!(
                "Error getting genre recommendations for {}: {}",
                genre_slug,
                e
            );
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to get recommendations",
            )
        }
    }
}

/// `GET /api/video/carousels/genre?userId=&itemsPerGenre=8`
pub async fn get_all_genre_carousels(
    State(state): State<AppState>,
    Query(q): Query<Q>,
) -> Response {
    let items_per_genre = qi64!(&q, "itemsPerGenre", 8).max(1);
    let genres = match video_repo::list_active_genres(&state.video_db).await {
        Ok(g) => g,
        Err(e) => {
            tracing::error!("Error loading genres for genre carousels: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to get genre carousels",
            );
        }
    };
    let mut carousels = Map::new();
    for g in genres {
        let name = g
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let slug = g
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() || slug.is_empty() {
            continue;
        }
        match find_videos_for_genre_slug(&state, &slug, 1, items_per_genre).await {
            Ok((videos, _)) => {
                // Java skips genres with no movie/episode matches entirely.
                if !videos.is_empty() {
                    carousels.insert(name, json!(json_list(&videos)));
                }
            }
            Err(e) => {
                tracing::error!("Error getting genre carousel for '{}': {}", name, e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to get genre carousels",
                );
            }
        }
    }
    ok(Value::Object(carousels))
}

// ---------------------------------------------------------------- watchlist / progress

/// `GET /api/video/watchlist?search=&page=1&limit=50`
pub async fn get_watchlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let search = qstr(&q, "search", "");
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 50);
    let Some(pid) = active_profile(&state, &ctx).await else {
        return ok(
            json!({ "videos": [], "page": page, "limit": limit, "totalItems": 0, "totalPages": 0 }),
        );
    };
    match video_repo::find_watchlist_paginated(&state.video_db, pid, &search, page, limit).await {
        Ok((videos, total)) => {
            let total_pages = ((total as f64) / (limit.max(1) as f64)).ceil() as i64;
            ok(json!({
                "videos": json_list(&videos),
                "page": page,
                "limit": limit,
                "totalItems": total,
                "totalPages": total_pages,
            }))
        }
        Err(e) => {
            tracing::error!("Error getting watchlist: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to get watchlist")
        }
    }
}

async fn set_video_favorite(
    pool: &sqlx::SqlitePool,
    profile_id: i64,
    video_id: i64,
    favorite: bool,
) -> Result<(), sqlx::Error> {
    video_repo::get_or_create_video_state(pool, profile_id, video_id).await?;
    let now = now_local_iso();
    if favorite {
        // Existing favoritedAt is preserved when a profile re-favorites an item
        // (UserInteractionService.markAsFavorite only fills a null timestamp).
        sqlx::query(
            "UPDATE video_progress SET favorite = 1, favorited_at = COALESCE(favorited_at, ?3) \
             WHERE profile_id = ?1 AND video_id = ?2",
        )
        .bind(profile_id)
        .bind(video_id)
        .bind(&now)
        .execute(pool)
        .await?;
    } else {
        sqlx::query("UPDATE video_progress SET favorite = 0, favorited_at = NULL WHERE profile_id = ?1 AND video_id = ?2")
            .bind(profile_id)
            .bind(video_id)
            .execute(pool)
            .await?;
    }
    // Maintain the denormalized Video.favorite OR-aggregate, carry the newest
    // favoritedAt across, and stamp dateModified (refreshAggregateFavorite).
    sqlx::query(
        "UPDATE video SET \
         favorite = EXISTS(SELECT 1 FROM video_progress WHERE video_id = ?1 AND favorite = 1), \
         favorited_at = CASE \
             WHEN EXISTS(SELECT 1 FROM video_progress WHERE video_id = ?1 AND favorite = 1) \
             THEN COALESCE((SELECT MAX(favorited_at) FROM video_progress WHERE video_id = ?1 AND favorite = 1), \
                           COALESCE(favorited_at, ?2)) \
             ELSE NULL END, \
         date_modified = ?2 WHERE id = ?1",
    )
    .bind(video_id)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// `POST /api/video/watchlist/toggle/{videoId}`
pub async fn toggle_watchlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("toggle_watchlist lookup failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to toggle watchlist",
            );
        }
    }
    let Some(pid) = active_profile(&state, &ctx).await else {
        return err(StatusCode::UNAUTHORIZED, "Authentication required");
    };
    let is_fav = video_repo::find_video_state(&state.video_db, pid, video_id)
        .await
        .ok()
        .flatten()
        .and_then(|s| s.favorite)
        .unwrap_or(false);
    let new_state = !is_fav;
    if let Err(e) = set_video_favorite(&state.video_db, pid, video_id, new_state).await {
        tracing::error!("toggle watchlist failed for video {}: {}", video_id, e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to toggle watchlist",
        );
    }
    ok(new_state)
}

/// `POST /api/video/progress/{videoId}/toggle-watched`
pub async fn toggle_watched(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    let Some(pid) = active_profile(&state, &ctx).await else {
        return err(StatusCode::UNAUTHORIZED, "No active profile");
    };
    let exists = matches!(
        video_repo::find_video(&state.video_db, video_id).await,
        Ok(Some(_))
    );
    if !exists {
        return err(StatusCode::NOT_FOUND, "Video not found");
    }
    let mut state_row =
        match video_repo::get_or_create_video_state(&state.video_db, pid, video_id).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("toggle watched state failed for video {}: {}", video_id, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        };
    let watched = !state_row.watched.unwrap_or(false);
    state_row.watched = Some(watched);
    let (watch_progress, current_time) = if watched {
        (1.0, state_row.current_time)
    } else {
        (0.0, 0.0)
    };
    state_row.watch_progress = Some(watch_progress);
    state_row.current_time = current_time;
    // Java's VideoStateService.toggleWatched does not touch lastUpdated;
    // Continue Watching ordering is driven by progress reports only.
    if let Err(e) = sqlx::query(
        "UPDATE video_progress SET watched = ?3, watch_progress = ?4, \"current_time\" = ?5 WHERE profile_id = ?1 AND video_id = ?2",
    )
    .bind(pid)
    .bind(video_id)
    .bind(watched)
    .bind(watch_progress)
    .bind(current_time)
    .execute(&state.video_db)
    .await
    {
        tracing::error!("toggle watched update failed for video {}: {}", video_id, e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    }
    ok(json!({ "watched": watched, "watchProgress": watch_progress }))
}

/// `POST /api/video/progress/{videoId}/remove-from-continue-watching`
pub async fn remove_from_continue_watching(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    let Some(pid) = active_profile(&state, &ctx).await else {
        return err(StatusCode::UNAUTHORIZED, "No active profile");
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("remove-from-continue-watching lookup failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    let mut targets: Vec<i64> = Vec::new();
    if video.is_episode() {
        if let Some(series_id) = video.series_id
            && let Ok(eps) =
                video_repo::list_episodes_by_series_id(&state.video_db, series_id, None, 0).await
        {
            targets = eps
                .into_iter()
                .filter(|v| v.is_active)
                .map(|v| v.id)
                .collect();
        }
        if targets.is_empty()
            && let Some(st) = video
                .series_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            && let Ok(all) = video_repo::list_all_videos(&state.video_db).await
        {
            let lower = st.trim().to_lowercase();
            targets = all
                .into_iter()
                .filter(|v| {
                    v.is_active
                        && v.series_title
                            .as_deref()
                            .map(|t| t.trim().to_lowercase() == lower)
                            .unwrap_or(false)
                })
                .map(|v| v.id)
                .collect();
        }
    }
    if targets.is_empty() {
        targets = vec![video_id];
    }
    for target in targets {
        if let Ok(Some(vs)) = video_repo::find_video_state(&state.video_db, pid, target).await {
            let has_progress = vs.watch_progress.unwrap_or(0.0) > 0.0
                || vs.current_time > 0.0
                || vs.watched.unwrap_or(false);
            if has_progress
                && let Err(e) = sqlx::query(
                    "UPDATE video_progress SET watch_progress = 0, \"current_time\" = 0, watched = 0 WHERE profile_id = ?1 AND video_id = ?2",
                )
                .bind(pid)
                .bind(target)
                .execute(&state.video_db)
                .await
                {
                    tracing::warn!("remove-from-continue-watching reset failed for {}: {}", target, e);
                }
        }
    }
    ok(true)
}

/// `POST /api/video/progress/{videoId}?time=`
pub async fn report_progress(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let time = match crate::http::query_double(&q, "time") {
        Ok(value) => value.unwrap_or(0.0),
        Err(resp) => return resp,
    };
    // Java's VideoStateService.reportProgress silently skips storage when no
    // profile is active and still returns success.
    if let Some(pid) = active_profile(&state, &ctx).await {
        if let Err(e) =
            video_repo::update_video_progress(&state.video_db, pid, video_id, time).await
        {
            tracing::error!("reportProgress failed for video {}: {}", video_id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        // Sync ProfileSessionState for real-time UI synchronization.
        match video_repo::load_profile_session_state(&state.video_db, pid).await {
            Ok(Some(mut ps)) if ps.current_video_id == Some(video_id) => {
                ps.current_time = time;
                if let Err(e) =
                    video_repo::save_profile_session_state(&state.video_db, &mut ps).await
                {
                    tracing::warn!(
                        "Could not sync ProfileSessionState for video {}: {}",
                        video_id,
                        e
                    );
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    "Could not load ProfileSessionState for profile {}: {}",
                    pid,
                    e
                );
            }
        }
    }
    ok_empty()
}

// ---------------------------------------------------------------- scan / maintenance

/// `POST /api/video/scan?mode=full|update`
pub async fn scan_video_library(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let force_full = qstr(&q, "mode", "").eq_ignore_ascii_case("full");
    let scan_mode_desc = if force_full { "full" } else { "incremental" };
    spawn_video_scan(&state, force_full, true);
    ok(format!(
        "Video library scan started ({scan_mode_desc} mode)."
    ))
}

/// `POST /api/video/scan/movies`
pub async fn scan_movies(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let lib_path = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty());
    let Some(lib_path) = lib_path else {
        return ok("Video library path not configured, skipping movies scan.");
    };
    crate::video_scan_executor::register_scan_gate(&state);
    let state_clone = state.clone();
    tokio::spawn(async move {
        tracing::info!("Starting movies scan (prune + find new): {}", lib_path);
        let pruned = scanner::prune_missing_by_type(
            &state_clone.video_db,
            "movie",
            Some(&PathBuf::from(&lib_path)),
        )
        .await;
        tracing::info!("Pruned {} missing movies", pruned);
        let summary = scanner::scan_library(
            &state_clone.video_db,
            &PathBuf::from(&lib_path),
            &state_clone.video_scan,
            false,
        )
        .await;
        tracing::info!("Movies scan completed. Created {} videos.", summary.created);
        spawn_thumbnail_regeneration(&state_clone);
        crate::video_optimizer::kick(state_clone.clone());
    });
    ok("Movies scan started (prune missing, find new).")
}

/// `POST /api/video/scan/tvshows`
pub async fn scan_tv_shows(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let lib_path = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty());
    let Some(lib_path) = lib_path else {
        return ok("Video library path not configured, skipping TV shows scan.");
    };
    crate::video_scan_executor::register_scan_gate(&state);
    let state_clone = state.clone();
    tokio::spawn(async move {
        tracing::info!("Starting TV shows scan (prune + find new): {}", lib_path);
        let pruned = scanner::prune_missing_by_type(
            &state_clone.video_db,
            "episode",
            Some(&PathBuf::from(&lib_path)),
        )
        .await;
        tracing::info!("Pruned {} missing episodes", pruned);
        let summary = scanner::scan_library(
            &state_clone.video_db,
            &PathBuf::from(&lib_path),
            &state_clone.video_scan,
            false,
        )
        .await;
        tracing::info!(
            "TV shows scan completed. Created {} videos.",
            summary.created
        );
        spawn_thumbnail_regeneration(&state_clone);
        crate::video_optimizer::kick(state_clone.clone());
    });
    ok("TV shows scan started (prune missing, find new).")
}

/// `POST /api/video/reload-metadata`
pub async fn reload_video_metadata(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    spawn_video_scan(&state, true, false);
    ok("Video metadata reload started.")
}

/// `POST /api/video/reset-database`
pub async fn reset_video_database(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    match video_repo::reset_video_database(&state.video_db).await {
        Ok(()) => {
            if let Err(e) = scan_state_repo::delete_all_scan_states(&state.video_db).await {
                tracing::error!("Video database reset: failed to clear scan state: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to reset video database",
                );
            }
            state.thumbs.clear_generated_media().await;
            ok("Video database and history have been reset.")
        }
        Err(e) => {
            tracing::error!("Video database reset failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to reset video database",
            )
        }
    }
}

/// `POST /api/video/clear-history`
pub async fn clear_video_history(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let pid = active_profile(&state, &ctx).await;
    // `VideoHistoryService.clearHistory`: the main profile clears history for
    // every profile; a non-main profile clears only its own rows.
    let mut profile_filter: Option<i64> = None;
    if let Some(pid) = pid {
        match jmedia_db::repo::find_profile_by_id(&state.settings, pid).await {
            Ok(Some(profile)) if !profile.is_main_profile => profile_filter = Some(pid),
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::warn!(
                    "clear video history: active profile {} not found; skipping",
                    pid
                );
                return ok("Video playback history cleared");
            }
            Err(e) => {
                tracing::error!("clear video history: profile lookup failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to clear video history",
                );
            }
        }
    } else {
        tracing::info!("clear video history: no active profile; nothing to delete");
        return ok("Video playback history cleared");
    }
    match video_repo::clear_video_history(&state.video_db, profile_filter).await {
        Ok(()) => ok("Video playback history cleared"),
        Err(e) => {
            tracing::error!("clear video history failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to clear video history",
            )
        }
    }
}

/// `POST /api/video/clear-all`
pub async fn clear_all_videos(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    match video_repo::reset_video_database(&state.video_db).await {
        Ok(()) => {
            if let Err(e) = scan_state_repo::delete_all_scan_states(&state.video_db).await {
                tracing::error!("clear all videos: failed to clear scan state: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to clear videos");
            }
            state.thumbs.clear_generated_media().await;
            ok("All video records cleared from database")
        }
        Err(e) => {
            tracing::error!("clear all videos failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to clear videos")
        }
    }
}

/// `GET /api/video/scan-status`
pub async fn get_scan_status(State(state): State<AppState>) -> Response {
    ok(state.video_scan.snapshot())
}

/// `POST /api/video/reload-metadata/{videoId}`
pub async fn reload_single_video_metadata(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let lib_root = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
    .map(PathBuf::from);
    match scanner::reload_video_metadata(&state.video_db, video_id, lib_root.as_deref()).await {
        Ok(()) => ok("Video metadata reloaded"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn video_library_root(state: &AppState) -> Option<PathBuf> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
    .map(PathBuf::from)
}

async fn scan_and_enrich_folder(
    state: &AppState,
    library_root: &std::path::Path,
    folder: &std::path::Path,
    existing: Vec<VideoRow>,
) {
    crate::video_scan_executor::register_scan_gate(state);
    let summary = scanner::scan_directory(
        &state.video_db,
        library_root,
        folder,
        &state.video_scan,
        true,
    )
    .await;
    let discovered: HashSet<String> = summary.discovered_paths.iter().cloned().collect();
    for episode in existing {
        let Some(path) = episode.path.as_deref() else {
            continue;
        };
        if !discovered.contains(path)
            && let Err(e) = video_repo::delete_video_cascade(&state.video_db, &episode).await
        {
            tracing::warn!(
                "Metadata reload: could not delete removed video {} ({}): {}",
                episode.id,
                path,
                e
            );
        }
    }
    for path in &summary.discovered_paths {
        let row = match video_repo::find_video_by_path(&state.video_db, path).await {
            Ok(Some(v)) => v,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!("Metadata reload: lookup failed for {}: {}", path, e);
                continue;
            }
        };
        let display_name = row.filename.clone().unwrap_or_else(|| path.clone());
        crate::video_metadata::fetch_and_enrich_metadata(state, row.id).await;
        tracing::debug!(
            "Metadata reload: enrichment pass finished for {} (video {})",
            display_name,
            row.id
        );
    }
}

/// `POST /api/video/metadata/{videoId}/reload`
pub async fn reload_metadata_for_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("Error reloading metadata for video {}: {}", video_id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    let video_path = video.path.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        let Some(video_path) = video_path.filter(|p| !p.trim().is_empty()) else {
            tracing::warn!(
                "Background metadata reload for video {}: video has no path",
                video_id
            );
            return;
        };
        let lib_root = video_library_root(&state_clone).await;
        let v_path = PathBuf::from(&video_path);
        let full_path = if v_path.is_absolute() {
            v_path
        } else {
            match &lib_root {
                Some(root) => root.join(&v_path),
                None => v_path,
            }
        };
        let scan_root = lib_root.clone().unwrap_or_else(|| {
            full_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default()
        });
        let scan = scanner::scan_single_file(&state_clone.video_db, &scan_root, &full_path).await;
        let Some(summary) = scan else {
            tracing::warn!(
                "Background metadata reload for video {}: scanSingleFile returned null for {}",
                video_id,
                full_path.display()
            );
            return;
        };
        let target_path = summary
            .discovered_paths
            .first()
            .cloned()
            .unwrap_or_else(|| video_path.clone());
        let row = match video_repo::find_video_by_path(&state_clone.video_db, &target_path).await {
            Ok(Some(v)) => v,
            Ok(None) => match video_repo::find_video(&state_clone.video_db, video_id).await {
                Ok(Some(v)) => v,
                Ok(None) => {
                    tracing::warn!(
                        "Background metadata reload for video {}: video row missing after scan",
                        video_id
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!("Error in background reload for video {}: {}", video_id, e);
                    return;
                }
            },
            Err(e) => {
                tracing::error!("Error in background reload for video {}: {}", video_id, e);
                return;
            }
        };
        crate::video_metadata::fetch_and_enrich_metadata(&state_clone, row.id).await;
    });
    ok("Metadata reload started.")
}

/// `POST /api/video/metadata/series/{seriesTitle}/reload`
pub async fn reload_metadata_for_series(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(series_title): Path<String>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let existing = match video_repo::find_episodes_for_series(&state.video_db, &series_title).await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("Error reloading series metadata: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    if existing.is_empty() {
        return err(StatusCode::NOT_FOUND, "Series not found");
    }
    let lib_root = video_library_root(&state).await;
    let folder =
        match video_repo::find_first_active_video_by_series_title(&state.video_db, &series_title)
            .await
        {
            Ok(Some(first)) => first
                .path
                .as_deref()
                .map(std::path::Path::new)
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf()),
            Ok(None) => None,
            Err(e) => {
                tracing::error!(
                    "Error reloading series metadata for '{}': {}",
                    series_title,
                    e
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        };
    let Some(folder) = folder else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not determine series folder path",
        );
    };
    let full_folder = if folder.is_absolute() {
        folder
    } else {
        match &lib_root {
            Some(root) => root.join(&folder),
            None => {
                tracing::error!(
                    "Error reloading series metadata for '{}': no video library path configured",
                    series_title
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        }
    };
    let scan_root = lib_root.unwrap_or_else(|| full_folder.clone());
    let state_clone = state.clone();
    tokio::spawn(async move {
        scan_and_enrich_folder(&state_clone, &scan_root, &full_folder, existing).await;
    });
    ok("Metadata reload started for series.")
}

/// `POST /api/video/metadata/series/{seriesTitle}/season/{seasonNumber}/reload`
pub async fn reload_metadata_for_season(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((series_title, raw_season)): Path<(String, String)>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let season_number = match raw_season.parse::<i32>() {
        Ok(n) => n as i64,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let existing = match video_repo::find_episodes_for_season_reload(
        &state.video_db,
        &series_title,
        Some(season_number),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("Error reloading season metadata: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    let lib_root = video_library_root(&state).await;
    let folder = match video_repo::find_first_active_video_by_series_and_season(
        &state.video_db,
        &series_title,
        season_number,
    )
    .await
    {
        Ok(Some(first)) => first
            .path
            .as_deref()
            .map(std::path::Path::new)
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf()),
        Ok(None) => match video_repo::find_first_active_video_by_series_title(
            &state.video_db,
            &series_title,
        )
        .await
        {
            Ok(Some(first)) => first
                .path
                .as_deref()
                .map(std::path::Path::new)
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .map(|series_folder| series_folder.join(format!("Season {season_number}"))),
            Ok(None) => None,
            Err(e) => {
                tracing::error!(
                    "Error reloading season metadata for '{}': {}",
                    series_title,
                    e
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        },
        Err(e) => {
            tracing::error!(
                "Error reloading season metadata for '{}': {}",
                series_title,
                e
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    let Some(folder) = folder else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not determine season folder path",
        );
    };
    let full_folder = if folder.is_absolute() {
        folder
    } else {
        match &lib_root {
            Some(root) => root.join(&folder),
            None => {
                tracing::error!(
                    "Error reloading season metadata for '{}' S{}: no video library path configured",
                    series_title,
                    season_number
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        }
    };
    let scan_root = lib_root.unwrap_or_else(|| full_folder.clone());
    let state_clone = state.clone();
    tokio::spawn(async move {
        scan_and_enrich_folder(&state_clone, &scan_root, &full_folder, existing).await;
    });
    ok("Metadata reload started for season.")
}

/// Negative cache for lazy audio-track probes (`VideoService.audioTrackProbeFailures`).
static AUDIO_TRACK_PROBE_FAILURES: OnceLock<Mutex<HashMap<i64, i64>>> = OnceLock::new();
const AUDIO_TRACK_PROBE_FAILURE_TTL_MS: i64 = 10 * 60_000;

fn audio_probe_failures() -> &'static Mutex<HashMap<i64, i64>> {
    AUDIO_TRACK_PROBE_FAILURES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Java `AudioTrack` entity JSON: Lombok's `isXxx()` getters add the alias keys
/// `default`, `embedded` and `active` alongside the public `isXxx` fields.
fn audio_track_entity_json(track: &jmedia_db::video_repo::AudioTrackRow) -> Value {
    let mut value = serde_json::to_value(track).unwrap_or(Value::Null);
    if let Some(map) = value.as_object_mut() {
        map.insert("default".to_string(), json!(track.is_default));
        map.insert("embedded".to_string(), json!(track.is_embedded));
        map.insert("active".to_string(), json!(track.is_active));
    }
    value
}

fn mark_audio_probe_failure(video_id: i64) {
    let mut guard = audio_probe_failures()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.insert(video_id, now_epoch_ms() + AUDIO_TRACK_PROBE_FAILURE_TTL_MS);
}

fn audio_probe_recently_failed(video_id: i64) -> bool {
    let guard = audio_probe_failures()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .get(&video_id)
        .is_some_and(|skip_until| now_epoch_ms() < *skip_until)
}

fn clear_audio_probe_failure(video_id: i64) {
    let mut guard = audio_probe_failures()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.remove(&video_id);
}

/// `GET /api/video/{videoId}/audio-tracks` (AudioTrack entity list, with
/// `VideoService.getAudioTracks` lazy on-demand ffprobe extraction for old
/// library rows that have no persisted tracks yet).
pub async fn get_video_audio_tracks(
    State(state): State<AppState>,
    Path(video_id): Path<i64>,
) -> Response {
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("audio tracks video lookup failed for {}: {}", video_id, e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load audio tracks",
            );
        }
    };
    let tracks: Vec<jmedia_db::video_repo::AudioTrackRow> =
        match video_repo::list_audio_tracks(&state.video_db, video_id).await {
            Ok(tracks) if !tracks.is_empty() => {
                return ok(tracks
                    .iter()
                    .map(audio_track_entity_json)
                    .collect::<Vec<_>>());
            }
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::error!("audio tracks lookup failed for video {}: {}", video_id, e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to load audio tracks",
                );
            }
        };
    if audio_probe_recently_failed(video_id) {
        return ok(tracks);
    }
    let Some(abs) = crate::thumbnails::video_full_path(&state, &video).await else {
        mark_audio_probe_failure(video_id);
        return ok(tracks);
    };
    let readable = tokio::fs::metadata(&abs)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false);
    if !readable {
        tracing::warn!(
            "Could not extract audio tracks for {}: file not found or unreadable",
            abs.display()
        );
        mark_audio_probe_failure(video_id);
        return ok(tracks);
    }
    let extracted =
        jmedia_video::scanner::refresh_audio_tracks_for_video(&state.video_db, &abs, video_id)
            .await;
    if extracted == 0 {
        mark_audio_probe_failure(video_id);
        return ok(tracks);
    }
    let tracks = match video_repo::list_audio_tracks(&state.video_db, video_id).await {
        Ok(tracks) => tracks,
        Err(e) => {
            tracing::error!(
                "audio tracks reload after extraction failed for video {}: {}",
                video_id,
                e
            );
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load audio tracks",
            );
        }
    };
    clear_audio_probe_failure(video_id);
    ok(tracks
        .iter()
        .map(audio_track_entity_json)
        .collect::<Vec<_>>())
}

// ---------------------------------------------------------------- series layout (API-friendly)

/// Season-layout helper for the UI/Episode endpoints: resolves the display grouping
/// of a series' episodes using the series' stored `seasonEpisodeCounts` metadata JSON
/// (TMDb catalog provider arrives in a later milestone).
pub async fn series_season_layout(
    state: &AppState,
    series: &SeriesRow,
) -> jmedia_core::video::SeasonLayout {
    let episodes = video_repo::list_episodes_by_series_id(&state.video_db, series.id, None, 0)
        .await
        .unwrap_or_default();
    let eps: Vec<jmedia_core::video::SeasonEpisode> = episodes
        .iter()
        .map(|v| jmedia_core::video::SeasonEpisode {
            id: v.id,
            season_number: v.season_number.map(|s| s as i32),
            episode_number: v.episode_number.map(|e| e as i32),
            content_type: v.content_type.clone(),
            season_suffix: v.season_suffix.clone(),
        })
        .collect();
    let mut metadata = BTreeMap::new();
    if let Some(raw) = series.season_episode_counts.as_deref()
        && let Ok(map) = serde_json::from_str::<BTreeMap<String, Value>>(raw)
    {
        for (k, v) in map {
            if let (Ok(season), Some(count)) = (k.trim().parse::<i32>(), v.as_i64()) {
                metadata.insert(season, count as i32);
            }
        }
    }
    jmedia_core::video::SeasonLayout::resolve(&eps, &metadata)
}
