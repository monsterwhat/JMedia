//! AI subtitle endpoints (port of `API/Rest/AiSubtitleApi.java` +
//! `Services/AiSubtitleJobService.java`): video/show/episode listings, batch
//! transcription jobs, job status, completed AI tracks, track deletion, cancel
//! and supported languages.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::video_repo::{self, VideoRow};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::{error, warn};

use crate::AppState;
use crate::parakeet::{LANGUAGES, ParakeetService, ProgressCallback};

type Q = HashMap<String, String>;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

macro_rules! q_i64 {
    ($q:expr, $key:expr, $default:expr) => {{
        match crate::http::query_int($q, $key) {
            Ok(value) => value.unwrap_or($default),
            Err(resp) => return resp,
        }
    }};
}

fn error_json(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn display_title(video: &VideoRow) -> Option<String> {
    video.title.clone().or_else(|| video.filename.clone())
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct VideoProgress {
    video_id: i64,
    video_title: String,
    progress: f64,
    status: String,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct JobData {
    id: i32,
    video_ids: Vec<i64>,
    progress_list: Vec<VideoProgress>,
    video_cache: HashMap<i64, VideoRow>,
    status: String,
    completed_count: i32,
    failed_count: i32,
    current_video_index: i32,
    current_video_title: String,
    current_video_series: String,
    current_video_season: Option<i64>,
    current_video_id: i64,
    overall_progress: f64,
    language_code: String,
    errors: Vec<String>,
    #[allow(dead_code)]
    error_message: Option<String>,
    start_time: i64,
}

fn calculate_overall_progress(job: &JobData) -> f64 {
    if job.video_ids.is_empty() {
        return 100.0;
    }
    let total: f64 = job.progress_list.iter().map(|vp| vp.progress).sum();
    total / job.video_ids.len() as f64
}

struct InnerState {
    counter: i32,
    jobs: HashMap<i32, JobData>,
    current_job_id: Option<i32>,
}

pub struct AiSubtitleJobService {
    parakeet: Arc<ParakeetService>,
    video_db: SqlitePool,
    inner: Mutex<InnerState>,
}

impl AiSubtitleJobService {
    pub fn new(parakeet: Arc<ParakeetService>, video_db: SqlitePool) -> Self {
        Self {
            parakeet,
            video_db,
            inner: Mutex::new(InnerState {
                counter: 0,
                jobs: HashMap::new(),
                current_job_id: None,
            }),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, InnerState> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("AI subtitle job state lock was poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    pub async fn start_batch(self: &Arc<Self>, video_ids: Vec<i64>, language: String) -> i32 {
        let running = {
            let state = self.lock_inner();
            state
                .current_job_id
                .and_then(|id| state.jobs.get(&id))
                .map(|job| job.status == "running")
                .unwrap_or(false)
        };
        if running {
            self.parakeet.cancel_generation();
        }

        let mut progress_list = Vec::with_capacity(video_ids.len());
        let mut video_cache = HashMap::new();
        let mut loaded_videos: Vec<Option<VideoRow>> = Vec::with_capacity(video_ids.len());
        for video_id in &video_ids {
            let video = match video_repo::find_video(&self.video_db, *video_id).await {
                Ok(v) => v,
                Err(e) => {
                    error!(
                        "Failed to load video {} for AI subtitle job: {}",
                        video_id, e
                    );
                    None
                }
            };
            let title = match &video {
                Some(v) => v
                    .title
                    .clone()
                    .or_else(|| v.filename.clone())
                    .unwrap_or_default(),
                None => "Unknown".to_string(),
            };
            progress_list.push(VideoProgress {
                video_id: *video_id,
                video_title: title,
                progress: 0.0,
                status: "pending".to_string(),
                error: None,
            });
            if let Some(v) = &video {
                video_cache.insert(*video_id, v.clone());
            }
            loaded_videos.push(video);
        }

        let job_id = {
            let mut state = self.lock_inner();
            state.counter += 1;
            let id = state.counter;
            let mut job = JobData {
                id,
                video_ids: video_ids.clone(),
                progress_list,
                video_cache,
                status: "pending".to_string(),
                completed_count: 0,
                failed_count: 0,
                current_video_index: -1,
                current_video_title: String::new(),
                current_video_series: String::new(),
                current_video_season: None,
                current_video_id: -1,
                overall_progress: 0.0,
                language_code: language,
                errors: Vec::new(),
                error_message: None,
                start_time: 0,
            };
            if let Some(first_id) = video_ids.first() {
                if let Some(first_progress) = job.progress_list.first() {
                    job.current_video_title = first_progress.video_title.clone();
                }
                job.current_video_id = *first_id;
                if let Some(Some(first)) = loaded_videos.first() {
                    job.current_video_series = first.series_title.clone().unwrap_or_default();
                    job.current_video_season = first.season_number;
                }
            }
            state.jobs.insert(id, job);
            state.current_job_id = Some(id);
            id
        };

        let service = Arc::clone(self);
        tokio::spawn(async move {
            service.process_job(job_id).await;
        });
        job_id
    }

    async fn process_job(self: &Arc<Self>, job_id: i32) {
        let (video_ids, language) = {
            let mut state = self.lock_inner();
            let Some(job) = state.jobs.get_mut(&job_id) else {
                return;
            };
            job.status = "running".to_string();
            job.start_time = now_ms();
            (job.video_ids.clone(), job.language_code.clone())
        };

        for (i, video_id) in video_ids.iter().enumerate() {
            let should_run = {
                let mut state = self.lock_inner();
                let Some(job) = state.jobs.get_mut(&job_id) else {
                    return;
                };
                if job.status != "running" {
                    false
                } else {
                    job.current_video_index = i as i32;
                    job.current_video_id = *video_id;
                    true
                }
            };
            if !should_run {
                break;
            }

            let video_opt = {
                let state = self.lock_inner();
                state
                    .jobs
                    .get(&job_id)
                    .and_then(|job| job.video_cache.get(video_id).cloned())
            };
            let Some(video) = video_opt else {
                let mut state = self.lock_inner();
                if let Some(job) = state.jobs.get_mut(&job_id) {
                    let title = job
                        .progress_list
                        .get(i)
                        .map(|vp| vp.video_title.clone())
                        .unwrap_or_default();
                    job.current_video_title = title.clone();
                    job.current_video_series = String::new();
                    job.current_video_season = None;
                    if let Some(vp) = job.progress_list.get_mut(i) {
                        vp.status = "failed".to_string();
                        vp.error = Some("Video not found in cache".to_string());
                    }
                    job.failed_count += 1;
                    job.errors.push(format!("{title}: Video not found"));
                    job.overall_progress = calculate_overall_progress(job);
                }
                continue;
            };

            let title = video
                .title
                .clone()
                .or_else(|| video.episode_title.clone())
                .or_else(|| video.filename.clone())
                .unwrap_or_default();
            {
                let mut state = self.lock_inner();
                if let Some(job) = state.jobs.get_mut(&job_id) {
                    job.current_video_title = title;
                    job.current_video_series = video.series_title.clone().unwrap_or_default();
                    job.current_video_season = video.season_number;
                    job.current_video_id = video.id;
                    if let Some(vp) = job.progress_list.get_mut(i) {
                        vp.status = "running".to_string();
                    }
                }
            }

            let service = Arc::clone(self);
            let cb: ProgressCallback = Arc::new(move |progress: f64| {
                let mut state = service.lock_inner();
                if let Some(job) = state.jobs.get_mut(&job_id) {
                    if let Some(vp) = job.progress_list.get_mut(i) {
                        vp.progress = progress;
                    }
                    job.overall_progress = calculate_overall_progress(job);
                }
            });
            let result = self
                .parakeet
                .generate_for_batch(&video, &language, cb)
                .await;
            match result {
                Ok(_) => {
                    let mut state = self.lock_inner();
                    if let Some(job) = state.jobs.get_mut(&job_id) {
                        if let Some(vp) = job.progress_list.get_mut(i) {
                            vp.status = "completed".to_string();
                            vp.progress = 100.0;
                        }
                        job.completed_count += 1;
                        job.overall_progress = calculate_overall_progress(job);
                    }
                }
                Err(message) => {
                    if message.contains("cancelled") {
                        let mut state = self.lock_inner();
                        if let Some(job) = state.jobs.get_mut(&job_id) {
                            if let Some(vp) = job.progress_list.get_mut(i) {
                                vp.status = "cancelled".to_string();
                            }
                            job.status = "cancelled".to_string();
                            job.overall_progress = calculate_overall_progress(job);
                        }
                        return;
                    }
                    let mut state = self.lock_inner();
                    if let Some(job) = state.jobs.get_mut(&job_id) {
                        let vp_title = job
                            .progress_list
                            .get(i)
                            .map(|vp| vp.video_title.clone())
                            .unwrap_or_default();
                        if let Some(vp) = job.progress_list.get_mut(i) {
                            vp.status = "failed".to_string();
                            vp.error = Some(message.clone());
                        }
                        job.failed_count += 1;
                        job.errors.push(format!("{vp_title}: {message}"));
                        job.overall_progress = calculate_overall_progress(job);
                    }
                }
            }
        }

        let mut state = self.lock_inner();
        if let Some(job) = state.jobs.get_mut(&job_id)
            && job.status == "running"
        {
            job.status = "completed".to_string();
            job.overall_progress = 100.0;
        }
    }

    pub fn cancel_current_job(&self) {
        let should_cancel = {
            let mut state = self.lock_inner();
            match state.current_job_id.and_then(|id| state.jobs.get_mut(&id)) {
                Some(job) if job.status == "running" => {
                    job.status = "cancelled".to_string();
                    true
                }
                _ => false,
            }
        };
        if should_cancel {
            self.parakeet.cancel_generation();
        }
    }

    pub fn status_json(&self) -> Value {
        let state = self.lock_inner();
        let Some(job) = state.current_job_id.and_then(|id| state.jobs.get(&id)) else {
            return json!({ "running": false, "status": "idle" });
        };
        let overall_progress = (job.overall_progress * 10.0).round() / 10.0;
        json!({
            "running": job.status == "running",
            "jobId": job.id,
            "status": job.status,
            "total": job.video_ids.len(),
            "completed": job.completed_count,
            "failed": job.failed_count,
            "currentVideoIndex": job.current_video_index,
            "currentVideoId": job.current_video_id,
            "currentVideoTitle": job.current_video_title,
            "currentVideoSeries": job.current_video_series,
            "currentVideoSeason": job.current_video_season,
            "overallProgress": overall_progress,
            "errors": job.errors,
            "elapsed": now_ms() - job.start_time,
        })
    }
}

// ------------------------------------------------------------------ handlers

/// `GET /api/ai-subtitles/videos`
pub async fn list_videos(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let page = q_i64!(&q, "page", 0);
    let limit = q_i64!(&q, "limit", 50);
    let search = q.get("search").map(String::as_str);
    let filter = q.get("filter").map(String::as_str).unwrap_or("all");
    let videos = match video_repo::list_videos_for_ai_subtitles(
        &state.video_db,
        page,
        limit,
        search,
        filter,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            error!("Error listing videos for AI subtitles: {}", e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let total =
        match video_repo::count_videos_for_ai_subtitles(&state.video_db, search, filter).await {
            Ok(t) => t,
            Err(e) => {
                error!("Error counting videos for AI subtitles: {}", e);
                return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
        };
    let mut list = Vec::with_capacity(videos.len());
    for video in &videos {
        let has_ai = match video_repo::has_ai_subtitles(&state.video_db, video.id).await {
            Ok(b) => b,
            Err(e) => {
                error!("Error checking AI subtitles for video {}: {}", video.id, e);
                return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
        };
        list.push(json!({
            "id": video.id,
            "title": display_title(video),
            "filename": video.filename,
            "type": video.video_type,
            "hasAiSubtitles": has_ai,
            "hasSubtitles": video.has_subtitles,
            "thumbnailPath": video.thumbnail_path,
        }));
    }
    let available = state.parakeet.is_parakeet_available().await;
    Json(json!({
        "videos": list,
        "total": total,
        "page": page,
        "limit": limit,
        "parakeetAvailable": available,
    }))
    .into_response()
}

/// `GET /api/ai-subtitles/shows`
pub async fn list_shows(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let search = q.get("search").map(String::as_str);
    let filter = q.get("filter").map(String::as_str).unwrap_or("all");
    let rows = match video_repo::list_shows_with_ai_stats(&state.video_db, search, filter).await {
        Ok(rows) => rows,
        Err(e) => {
            error!("Error listing shows for AI subtitles: {}", e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let shows: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "seriesTitle": row.series_title,
                "totalEpisodes": row.total_episodes,
                "aiEpisodes": row.ai_episodes,
                "hasSubtitles": row.has_subtitles,
                "allHaveAi": row.ai_episodes >= row.total_episodes,
            })
        })
        .collect();
    let total = shows.len();
    let available = state.parakeet.is_parakeet_available().await;
    Json(json!({
        "shows": shows,
        "total": total,
        "parakeetAvailable": available,
    }))
    .into_response()
}

/// `GET /api/ai-subtitles/shows/{seriesTitle}/episodes`
pub async fn list_show_episodes(
    State(state): State<AppState>,
    Path(series_title): Path<String>,
    Query(q): Query<Q>,
) -> Response {
    let page = q_i64!(&q, "page", 0);
    let limit = q_i64!(&q, "limit", 100);
    let search = q.get("search").map(String::as_str);
    let filter = q.get("filter").map(String::as_str).unwrap_or("all");
    let episodes = match video_repo::list_episodes_for_show_ai(
        &state.video_db,
        &series_title,
        page,
        limit,
        search,
        filter,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            error!("Error listing episodes for show '{}': {}", series_title, e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let total = match video_repo::count_episodes_for_show_ai(
        &state.video_db,
        &series_title,
        search,
        filter,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            error!("Error counting episodes for show '{}': {}", series_title, e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let mut list = Vec::with_capacity(episodes.len());
    for video in &episodes {
        let has_ai = match video_repo::has_ai_subtitles(&state.video_db, video.id).await {
            Ok(b) => b,
            Err(e) => {
                error!("Error checking AI subtitles for video {}: {}", video.id, e);
                return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
        };
        list.push(json!({
            "id": video.id,
            "title": display_title(video),
            "episodeTitle": video.episode_title,
            "filename": video.filename,
            "seasonNumber": video.season_number,
            "episodeNumber": video.episode_number,
            "hasAiSubtitles": has_ai,
            "hasSubtitles": video.has_subtitles,
            "thumbnailPath": video.thumbnail_path,
        }));
    }
    Json(json!({
        "episodes": list,
        "total": total,
        "page": page,
        "limit": limit,
        "seriesTitle": series_title,
    }))
    .into_response()
}

/// `POST /api/ai-subtitles/generate`
pub async fn generate(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    if !state.parakeet.is_parakeet_available().await {
        return error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "Parakeet is not available on this server",
        );
    }
    let video_ids = match body.get("videoIds") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                match item.as_i64() {
                    Some(id) => ids.push(id),
                    None => {
                        error!("AI subtitle generate: videoIds must contain integers");
                        return error_json(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "videoIds must contain integers",
                        );
                    }
                }
            }
            ids
        }
        Some(_) => {
            error!("AI subtitle generate: videoIds must be an array");
            return error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "videoIds must be an array",
            );
        }
    };
    if video_ids.is_empty() {
        return error_json(StatusCode::BAD_REQUEST, "No video IDs provided");
    }
    let language = body
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("en")
        .to_string();
    let total = video_ids.len();
    let job_id = state.ai_subtitles.start_batch(video_ids, language).await;
    Json(json!({
        "jobId": job_id,
        "message": format!("Batch generation started for {total} videos"),
        "total": total,
    }))
    .into_response()
}

/// `GET /api/ai-subtitles/status`
pub async fn status(State(state): State<AppState>) -> Response {
    Json(state.ai_subtitles.status_json()).into_response()
}

/// `GET /api/ai-subtitles/completed`
pub async fn completed(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let page = q_i64!(&q, "page", 0);
    let limit = q_i64!(&q, "limit", 50);
    let videos = match video_repo::list_videos_with_ai_subtitles(&state.video_db, page, limit).await
    {
        Ok(v) => v,
        Err(e) => {
            error!("Error listing completed AI subtitles: {}", e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let total = match video_repo::count_videos_with_ai_subtitles(&state.video_db).await {
        Ok(t) => t,
        Err(e) => {
            error!("Error counting completed AI subtitles: {}", e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let mut list = Vec::with_capacity(videos.len());
    for video in &videos {
        let tracks = match video_repo::find_ai_tracks_for_video(&state.video_db, video.id).await {
            Ok(t) => t,
            Err(e) => {
                error!("Error loading AI tracks for video {}: {}", video.id, e);
                return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
        };
        let track_list: Vec<Value> = tracks
            .iter()
            .map(|track| {
                json!({
                    "id": track.id,
                    "languageCode": track.language_code,
                    "languageName": track.language_name,
                    "filename": track.filename,
                    "format": track.format,
                })
            })
            .collect();
        list.push(json!({
            "id": video.id,
            "title": display_title(video),
            "filename": video.filename,
            "thumbnailPath": video.thumbnail_path,
            "aiTracks": track_list,
        }));
    }
    Json(json!({
        "videos": list,
        "total": total,
        "page": page,
        "limit": limit,
    }))
    .into_response()
}

/// `DELETE /api/ai-subtitles/track/{trackId}`
pub async fn delete_track(State(state): State<AppState>, Path(track_id): Path<i64>) -> Response {
    let track = match video_repo::find_subtitle_track(&state.video_db, track_id).await {
        Ok(Some(track)) => track,
        Ok(None) => return error_json(StatusCode::NOT_FOUND, "Subtitle track not found"),
        Err(e) => {
            error!("Error deleting AI subtitle track: {}", e);
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    if let Some(full_path) = track.full_path.as_deref() {
        match tokio::fs::remove_file(full_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("Could not delete subtitle file: {}: {}", full_path, e),
        }
    }
    match video_repo::delete_subtitle_track(&state.video_db, track_id).await {
        Ok(true) => Json(json!({
            "success": true,
            "message": "Subtitle track deleted",
        }))
        .into_response(),
        Ok(false) => error_json(StatusCode::NOT_FOUND, "Subtitle track not found"),
        Err(e) => {
            error!("Error deleting AI subtitle track: {}", e);
            error_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// `POST /api/ai-subtitles/cancel`
pub async fn cancel(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    state.ai_subtitles.cancel_current_job();
    Json(json!({
        "success": true,
        "message": "Generation cancelled",
    }))
    .into_response()
}

/// `GET /api/ai-subtitles/languages`
pub async fn languages() -> Response {
    let items: Vec<Value> = LANGUAGES
        .iter()
        .map(|(code, name)| json!({ "code": code, "name": name }))
        .collect();
    Json(items).into_response()
}
