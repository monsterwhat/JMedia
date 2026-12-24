//! Thumbnail / artwork / storyboard endpoints — port of the image endpoints in
//! `API/Rest/VideoAPI.java`, the series artwork endpoints in `API/Rest/SeriesAPI.java`,
//! and `VideoStoryboardService` (`/api/video/storyboard/*`).
//!
//! Includes on-demand TMDb media-image fetching (poster/backdrop/hero/logo/still),
//! episode still fetching, series `ensureSeriesMediaImages`, and Xtream JPEG
//! conversion for artwork responses.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use axum::Extension;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_core::api::ApiResponse;
use jmedia_core::media_paths;
use jmedia_db::video_repo::{self, VideoRow};
use tracing::{error, warn};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;
use crate::thumbnails::{StoryboardLookup, to_jpeg_for_serving};

type Q = HashMap<String, String>;

async fn file_is(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn split_name_ext(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() => (stem.to_string(), ext.to_lowercase()),
        _ => (name.to_string(), String::new()),
    }
}

fn http_date(time: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Utc> = time.into();
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn ms_of(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn query_w(q: &Q) -> Result<i64, Response> {
    crate::http::query_int(q, "w").map(|value| value.unwrap_or(0))
}

async fn serve_image_file(path: &Path, w: i64) -> Response {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !meta.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(e) => {
            warn!("Failed to read image {}: {}", path.display(), e);
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    if bytes.is_empty() {
        warn!("Refusing to serve empty image file {}", path.display());
        return StatusCode::NOT_FOUND.into_response();
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let content_type = media_paths::image_content_type_for_path(&name);
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .header(header::ETAG, format!("\"{}-w{}\"", ms_of(modified), w))
        .header(header::LAST_MODIFIED, http_date(modified))
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Serve a thumbnail-dir source at the requested width variant.
async fn serve_variant(
    state: &AppState,
    source: &Path,
    cache_base: Option<&str>,
    w: i64,
    ext: &str,
) -> Response {
    let served = state
        .thumbs
        .ensure_width_variant(source, cache_base, w, ext)
        .await;
    serve_image_file(&served, w).await
}

async fn ensure_width_variant_file(
    state: &AppState,
    source: &Path,
    cache_base: Option<&str>,
    w: i64,
    ext: &str,
) -> PathBuf {
    state
        .thumbs
        .ensure_width_variant(source, cache_base, w, ext)
        .await
}

async fn lookup_video(state: &AppState, video_id: i64) -> Result<VideoRow, Response> {
    match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(StatusCode::NOT_FOUND.into_response()),
        Err(e) => {
            error!(
                "Video lookup failed for artwork request {}: {}",
                video_id, e
            );
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// `GET /api/video/thumbnail/{videoId}?w=`
pub async fn get_thumbnail(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if video_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let video = match lookup_video(&state, video_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Custom thumbnailPath from the DB.
    if let Some(tp) = video
        .thumbnail_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        let custom = PathBuf::from(tp);
        if file_is(&custom).await {
            let name = custom
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let (cb, ext) = split_name_ext(&name);
            let base = if cb.is_empty() {
                None
            } else {
                Some(cb.as_str())
            };
            let served = state
                .thumbs
                .ensure_width_variant(&custom, base, w, &ext)
                .await;
            return serve_image_file(&served, w).await;
        }
    }

    // Tier 1.5: on-demand episode frame (Java getOrFetchEpisodeThumbnail).
    if video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false)
        && video
            .series_title
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        && let Some(full_path) = crate::thumbnails::video_full_path(&state, &video).await
        && let Some(generated) = state
            .thumbs
            .generate_thumbnail_with_context(&state, &video, &full_path, false)
            .await
        && file_is(&generated).await
    {
        let name = generated
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let (cb, ext) = split_name_ext(&name);
        if !ext.is_empty() {
            let served = state
                .thumbs
                .ensure_width_variant(
                    &generated,
                    if cb.is_empty() {
                        None
                    } else {
                        Some(cb.as_str())
                    },
                    w,
                    &ext,
                )
                .await;
            return serve_image_file(&served, w).await;
        }
    }

    // Tier 2: generated poster in the thumbnail directory (TMDb poster).
    // On-demand ensureMediaImages when the local poster is missing.
    let dir = state.thumbs.thumbnail_dir().await;
    let poster_webp = dir.join(format!("{video_id}_poster.webp"));
    let poster_png = dir.join(format!("{video_id}_poster.png"));
    let poster_jpg = dir.join(format!("{video_id}_poster.jpg"));
    if !file_is(&poster_webp).await
        && !file_is(&poster_png).await
        && !file_is(&poster_jpg).await
        && state.thumbs.ensure_media_images(&state, video_id).await
    {
        tracing::debug!(
            "On-demand media image fetch produced poster for video {}",
            video_id
        );
    }
    if file_is(&poster_webp).await {
        return serve_variant(
            &state,
            &poster_webp,
            Some(&format!("{video_id}_poster")),
            w,
            "webp",
        )
        .await;
    }
    if file_is(&poster_png).await {
        return serve_variant(
            &state,
            &poster_png,
            Some(&format!("{video_id}_poster")),
            w,
            "png",
        )
        .await;
    }
    if file_is(&poster_jpg).await {
        return serve_variant(
            &state,
            &poster_jpg,
            Some(&format!("{video_id}_poster")),
            w,
            "jpg",
        )
        .await;
    }

    let Some(_library) = crate::thumbnails::library_path(&state).await else {
        error!("Video library path is not configured.");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if video
        .path
        .as_deref()
        .map(|p| p.trim().is_empty())
        .unwrap_or(true)
    {
        error!("Invalid video path for video ID: {}", video_id);
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(full_path) = crate::thumbnails::video_full_path(&state, &video).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Some(thumb) = state
        .thumbs
        .get_thumbnail_path_with_fallback(&state, &full_path, &video)
        .await
        && file_is(&thumb).await
    {
        let name = thumb
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let (cb, ext) = split_name_ext(&name);
        let base = if cb.is_empty() {
            None
        } else {
            Some(cb.as_str())
        };
        let served = state
            .thumbs
            .ensure_width_variant(&thumb, base, w, &ext)
            .await;
        return serve_image_file(&served, w).await;
    }
    // Fallback to the app logo (temporary redirect, matching Java 307).
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, "/logo.png")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::TEMPORARY_REDIRECT.into_response())
}

/// Shared implementation of the poster/backdrop/hero endpoints.
async fn serve_image_from_thumbnails(
    state: &AppState,
    video_id: i64,
    image_type: &str,
    fallback_type: Option<&str>,
    w: i64,
) -> Response {
    let video = match lookup_video(state, video_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dir = state.thumbs.thumbnail_dir().await;
    let mut types: Vec<&str> = vec![image_type];
    if let Some(fb) = fallback_type {
        types.push(fb);
    }
    for kind in &types {
        for ext in ["webp", "png", "jpg"] {
            let candidate = dir.join(format!("{video_id}_{kind}.{ext}"));
            if file_is(&candidate).await {
                return serve_variant(
                    state,
                    &candidate,
                    Some(&format!("{video_id}_{kind}")),
                    w,
                    ext,
                )
                .await;
            }
        }
    }
    if let Some(tp) = video
        .thumbnail_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        let custom = PathBuf::from(tp);
        if file_is(&custom).await {
            let name = custom
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let (cb, ext) = split_name_ext(&name);
            let base = if cb.is_empty() {
                None
            } else {
                Some(cb.as_str())
            };
            let ext = if ext.is_empty() {
                "jpg".to_string()
            } else {
                ext
            };
            let served = state
                .thumbs
                .ensure_width_variant(&custom, base, w, &ext)
                .await;
            return serve_image_file(&served, w).await;
        }
    }
    // Generate on-demand: fetch all TMDB media images for this video, then
    // retry the requested image type (`VideoAPI.serveImageFromThumbnails`).
    if state.thumbs.ensure_media_images(state, video_id).await {
        for ext in ["webp", "png", "jpg"] {
            let regenerated = dir.join(format!("{video_id}_{image_type}.{ext}"));
            if file_is(&regenerated).await {
                return serve_variant(
                    state,
                    &regenerated,
                    Some(&format!("{video_id}_{image_type}")),
                    w,
                    ext,
                )
                .await;
            }
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

/// `GET /api/video/poster/{videoId}?w=`
pub async fn get_poster(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if video_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    serve_image_from_thumbnails(&state, video_id, "poster", None, w).await
}

/// `GET /api/video/backdrop/{videoId}?w=`
pub async fn get_backdrop(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if video_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    serve_image_from_thumbnails(&state, video_id, "backdrop", None, w).await
}

/// `GET /api/video/hero/{videoId}?w=` (backdrop fallback)
pub async fn get_hero(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if video_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    serve_image_from_thumbnails(&state, video_id, "hero", Some("backdrop"), w).await
}

/// `GET /api/video/logo/{videoId}`
pub async fn get_logo(State(state): State<AppState>, AxPath(video_id): AxPath<i64>) -> Response {
    if video_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let video = match lookup_video(&state, video_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(logo_path) = video.logo_path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let logo_file = PathBuf::from(logo_path);
    let Ok(meta) = tokio::fs::metadata(&logo_file).await else {
        warn!(
            "Logo file not found on disk for video {}: {}",
            video_id, logo_path
        );
        return StatusCode::NOT_FOUND.into_response();
    };
    if !meta.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let bytes = match tokio::fs::read(&logo_file).await {
        Ok(b) => b,
        Err(e) => {
            error!("Error reading logo for video {}: {}", video_id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let content_type = media_paths::image_content_type(logo_path);
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .header(header::ETAG, format!("\"{}\"", ms_of(modified)))
        .header(header::LAST_MODIFIED, http_date(modified))
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `GET /api/video/thumbnail/batch?ids=1,2,3`
pub async fn get_batch_thumbnails(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let ids = q.get("ids").map(String::as_str).unwrap_or("");
    if ids.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "Video IDs are required");
    }
    let library = crate::thumbnails::library_path(&state).await;
    let mut urls: Vec<String> = Vec::new();
    for token in ids.split(',') {
        let Ok(video_id) = token.trim().parse::<i64>() else {
            urls.push("/logo.png".to_string());
            continue;
        };
        let video = match video_repo::find_video(&state.video_db, video_id).await {
            Ok(Some(v)) => v,
            _ => {
                urls.push("/logo.png".to_string());
                continue;
            }
        };
        if library.is_none() {
            urls.push("/logo.png".to_string());
            continue;
        }
        let Some(full_path) = crate::thumbnails::video_full_path(&state, &video).await else {
            urls.push("/logo.png".to_string());
            continue;
        };
        match state
            .thumbs
            .get_thumbnail_path_with_fallback(&state, &full_path, &video)
            .await
        {
            Some(path) => urls.push(path.to_string_lossy().to_string()),
            None => urls.push("/logo.png".to_string()),
        }
    }
    ok(urls)
}

/// `GET /api/video/thumbnail-status`
pub async fn get_thumbnail_status(State(state): State<AppState>) -> Response {
    ok(state.thumbs.status().to_json())
}

/// `POST /api/video/thumbnail/{videoId}/fetch` (admin)
pub async fn fetch_thumbnail(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(video_id): AxPath<i64>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    if video_id <= 0 {
        return err(StatusCode::BAD_REQUEST, "Invalid video ID");
    }
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!(
                "Thumbnail fetch lookup failed for video {}: {}",
                video_id, e
            );
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to fetch thumbnail",
            );
        }
    };
    let state_cl = state.clone();
    tokio::spawn(async move {
        if let Some(abs) = crate::thumbnails::video_full_path(&state_cl, &video).await {
            let _ = state_cl
                .thumbs
                .get_thumbnail_path_with_fallback(&state_cl, &abs, &video)
                .await;
        }
    });
    ok("Thumbnail fetch started.")
}

/// `POST /api/video/thumbnail/{videoId}/extract` (admin) — 202 Accepted.
pub async fn extract_thumbnail(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(video_id): AxPath<i64>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let state_cl = state.clone();
    tokio::spawn(async move {
        let Ok(Some(video)) = video_repo::find_video(&state_cl.video_db, video_id).await else {
            return;
        };
        let Some(abs) = crate::thumbnails::video_full_path(&state_cl, &video).await else {
            return;
        };
        state_cl
            .thumbs
            .delete_thumbnail(&state_cl.video_db, video_id)
            .await;
        let mut fresh = video.clone();
        fresh.thumbnail_path = None;
        let _ = state_cl
            .thumbs
            .get_thumbnail_path_with_fallback(&state_cl, &abs, &fresh)
            .await;
    });
    (
        StatusCode::ACCEPTED,
        Json(ApiResponse::success("Thumbnail extraction started")),
    )
        .into_response()
}

/// `POST /api/video/regenerate-thumbnails` (admin)
pub async fn regenerate_thumbnails(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let state_cl = state.clone();
    tokio::spawn(async move {
        state_cl.thumbs.regenerate_all(&state_cl).await;
    });
    ok("Thumbnail regeneration started.")
}

/// `POST /api/video/backfill-images` (admin)
pub async fn backfill_images(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let state_cl = state.clone();
    tokio::spawn(async move {
        let thumbs = state_cl.thumbs.clone();
        thumbs.backfill_media_images(&state_cl).await;
    });
    ok("Media image backfill started.")
}

// ---------------------------------------------------------------- storyboards

async fn serve_storyboard(State(state): State<AppState>, video_id: i64) -> Response {
    match state.thumbs.storyboard_lookup(&state, video_id).await {
        StoryboardLookup::Ready(path) => {
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let bytes = match tokio::fs::read(&path).await {
                Ok(b) => b,
                Err(e) => {
                    warn!("Failed to read storyboard {}: {}", path.display(), e);
                    return StatusCode::NOT_FOUND.into_response();
                }
            };
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/webp")
                .header(header::CONTENT_LENGTH, bytes.len().to_string())
                .header(header::CACHE_CONTROL, "public, max-age=3600")
                .header(header::LAST_MODIFIED, http_date(modified))
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        StoryboardLookup::Generating => {
            (StatusCode::ACCEPTED, "Storyboard generating").into_response()
        }
        StoryboardLookup::NotFound => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `GET /api/video/storyboard/{videoId}`
pub async fn get_storyboard(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
) -> Response {
    serve_storyboard(State(state), video_id).await
}

/// `GET /api/video/storyboard/{videoId}/tiles`
pub async fn get_storyboard_tiles(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
) -> Response {
    serve_storyboard(State(state), video_id).await
}

/// `GET /api/video/storyboard/{videoId}/metadata`
pub async fn get_storyboard_metadata(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
) -> Response {
    match state.thumbs.storyboard_metadata(&state, video_id).await {
        Some(metadata) => ok(metadata),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------- series artwork

async fn serve_series_image(
    state: &AppState,
    series_id: i64,
    image_type: &'static str,
    w: i64,
) -> Response {
    let mut series = match video_repo::find_series(&state.video_db, series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!(
                "Series lookup failed for artwork request {}: {}",
                series_id, e
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // Java SeriesAPI.serveSeriesImage looks the series up through
    // SeriesService.find (which ensures text metadata) and always refreshes
    // TMDB images before reading the poster path, so newly created series get
    // metadata and artwork on first request.
    crate::video_metadata::ensure_series_text_metadata(state, series_id).await;
    let _ = state
        .thumbs
        .ensure_series_media_images(state, series_id)
        .await;
    if let Ok(Some(refreshed)) = video_repo::find_series(&state.video_db, series_id).await {
        series = refreshed;
    }
    let Some(image_path) =
        crate::thumbnails::series_image_field(&series, image_type).filter(|p| !p.trim().is_empty())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let source = PathBuf::from(&image_path);
    if !file_is(&source).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    let cache_base = format!("series_{series_id}_{image_type}");
    let variant = ensure_width_variant_file(state, &source, Some(&cache_base), w, &ext).await;
    let Ok(meta) = tokio::fs::metadata(&variant).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bytes = match tokio::fs::read(&variant).await {
        Ok(b) => b,
        Err(e) => {
            error!("Failed to read series artwork {}: {}", variant.display(), e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let (served_bytes, content_type) = to_jpeg_for_serving(bytes).await;
    if served_bytes.is_empty() {
        warn!(
            "Refusing to serve empty series artwork for series {} ({})",
            series_id, image_type
        );
        return StatusCode::NOT_FOUND.into_response();
    }
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, served_bytes.len().to_string())
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .header(header::ETAG, format!("\"{}-w{}\"", ms_of(modified), w))
        .header(header::LAST_MODIFIED, http_date(modified))
        .body(Body::from(served_bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `GET /api/series/{id}/poster?w=`
pub async fn get_series_poster(
    State(state): State<AppState>,
    AxPath(series_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    serve_series_image(&state, series_id, "poster", w).await
}

/// `GET /api/series/{id}/backdrop?w=`
pub async fn get_series_backdrop(
    State(state): State<AppState>,
    AxPath(series_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    serve_series_image(&state, series_id, "backdrop", w).await
}

/// `GET /api/series/{id}/logo?w=`
pub async fn get_series_logo(
    State(state): State<AppState>,
    AxPath(series_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    serve_series_image(&state, series_id, "logo", w).await
}

/// `GET /api/series/{id}/hero?w=`
pub async fn get_series_hero(
    State(state): State<AppState>,
    AxPath(series_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let w = match query_w(&q) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    serve_series_image(&state, series_id, "hero", w).await
}
