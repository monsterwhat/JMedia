//! Extension-style artwork endpoints for IPTV clients (port of `API/Rest/ArtworkAPI.java`).
//!
//! Query-string Xtream credentials required (no session cookie). Serves direct
//! 200 JPEG bytes, or the bundled placeholder bytes with `Cache-Control: no-cache`.

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::video_repo;
use tracing::{debug, error, warn};

use crate::AppState;
use crate::iptv_auth;
use crate::xtream_catalog;

fn empty(status: StatusCode) -> Response {
    status.into_response()
}

async fn is_regular_file(path: &str) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.is_file(),
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                debug!("art: file not found at {}", path);
            } else {
                warn!("art: could not read file metadata at {}: {}", path, e);
            }
            false
        }
    }
}

async fn valid_art_credentials(state: &AppState, params: &HashMap<String, String>) -> bool {
    let username = params.get("username").map(|s| s.trim()).unwrap_or("");
    let password = params.get("password").map(|s| s.trim()).unwrap_or("");
    if username.is_empty() || password.is_empty() {
        warn!("art: rejected request with missing credentials");
        return false;
    }
    let ok = iptv_auth::authenticate(state, username, password)
        .await
        .is_some();
    if !ok {
        warn!("art: auth failed for username={}", username);
    }
    ok
}

async fn placeholder_bytes(state: &AppState) -> Option<Vec<u8>> {
    let path = state
        .config
        .assets_dir
        .join("META-INF-resources/images/placeholders/thumbnail.jpg");
    match tokio::fs::read(&path).await {
        Ok(bytes) if !bytes.is_empty() => Some(bytes),
        Ok(_) => {
            warn!("art: bundled placeholder image is empty");
            None
        }
        Err(e) => {
            error!(
                "art: bundled placeholder {} unreadable: {}",
                path.display(),
                e
            );
            None
        }
    }
}

async fn serve_jpeg(bytes: Vec<u8>, placeholder: bool, label: &str) -> Response {
    let (served_bytes, content_type) = crate::thumbnails::to_jpeg_for_serving(bytes).await;
    if served_bytes.is_empty() {
        warn!("art: empty JPEG payload for {}", label);
        return empty(StatusCode::NOT_FOUND);
    }
    let cache_control = if placeholder {
        "public, no-cache"
    } else {
        "public, max-age=3600"
    };
    match Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, served_bytes.len().to_string())
        .header(header::CACHE_CONTROL, cache_control)
        .body(Body::from(served_bytes))
    {
        Ok(resp) => resp,
        Err(e) => {
            error!("art: response build failed for {}: {}", label, e);
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// `GET /art/movie/{videoId}.jpg?username=&password=`
pub async fn movie_artwork(
    State(state): State<AppState>,
    Path(file): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !valid_art_credentials(&state, &params).await {
        return empty(StatusCode::UNAUTHORIZED);
    }
    let Some(video_id) = file
        .strip_suffix(".jpg")
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return empty(StatusCode::NOT_FOUND);
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return empty(StatusCode::NOT_FOUND),
        Err(e) => {
            error!("art/movie: lookup failed for {}: {}", video_id, e);
            return empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let Some((bytes, placeholder)) = crate::xtream_api::resolve_video_artwork(&state, &video).await
    else {
        return empty(StatusCode::NOT_FOUND);
    };
    serve_jpeg(bytes, placeholder, &format!("movie {video_id}")).await
}

/// `GET /art/series/{seriesId}.jpg` and `/art/seriesbackdrop/{seriesId}.jpg`
pub async fn series_artwork(
    State(state): State<AppState>,
    Path(file): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    serve_series_image(&state, &file, &params, true).await
}

pub async fn series_backdrop_artwork(
    State(state): State<AppState>,
    Path(file): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    serve_series_image(&state, &file, &params, false).await
}

async fn serve_series_image(
    state: &AppState,
    file: &str,
    params: &HashMap<String, String>,
    poster_first: bool,
) -> Response {
    if !valid_art_credentials(state, params).await {
        return empty(StatusCode::UNAUTHORIZED);
    }
    let Some(series_id) = file.strip_suffix(".jpg") else {
        return empty(StatusCode::NOT_FOUND);
    };
    let mut series = match xtream_catalog::resolve_series(state, series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            warn!("art/series: no series match for seriesId={}", series_id);
            return empty(StatusCode::NOT_FOUND);
        }
        Err(e) => {
            error!("art/series: lookup failed for {}: {}", series_id, e);
            return empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    // Refresh TMDB images first, then read the poster path from the DB row.
    let _ = state
        .thumbs
        .ensure_series_media_images(state, series.id)
        .await;
    if let Ok(Some(refreshed)) =
        jmedia_db::video_repo::find_series(&state.video_db, series.id).await
    {
        series = refreshed;
    }
    let order: [&str; 2] = if poster_first {
        ["poster", "backdrop"]
    } else {
        ["backdrop", "poster"]
    };
    let mut raw: Option<Vec<u8>> = None;
    'outer: for image_type in order {
        let db_path = match image_type {
            "poster" => series.poster_path.clone(),
            _ => series.backdrop_path.clone(),
        };
        if let Some(path) = db_path.as_deref().filter(|p| !p.trim().is_empty()) {
            if is_regular_file(path).await {
                match tokio::fs::read(path).await {
                    Ok(bytes) if !bytes.is_empty() => {
                        raw = Some(bytes);
                        break 'outer;
                    }
                    Ok(_) => {
                        warn!(
                            "art/series: {} file is empty for seriesId={} at {}",
                            image_type, series_id, path
                        );
                    }
                    Err(e) => {
                        error!(
                            "art/series: failure reading {} for seriesId={} at {}: {}",
                            image_type, series_id, path, e
                        );
                        break 'outer;
                    }
                }
            } else {
                warn!(
                    "art/series: {} file missing for seriesId={} at {}",
                    image_type, series_id, path
                );
            }
        }
        if let Some(file) = state
            .thumbs
            .find_series_image_file(series.id, image_type)
            .await
        {
            match tokio::fs::read(&file).await {
                Ok(bytes) if !bytes.is_empty() => {
                    raw = Some(bytes);
                    break 'outer;
                }
                Ok(_) => {}
                Err(e) => warn!(
                    "art/series: failure reading local {} file for seriesId={} at {}: {}",
                    image_type, series_id, file, e
                ),
            }
        }
    }
    if let Some(bytes) = raw {
        return serve_jpeg(bytes, false, &format!("series {series_id}")).await;
    }
    let label = format!("series {series_id}");
    match placeholder_bytes(state).await {
        Some(bytes) => serve_jpeg(bytes, true, &label).await,
        None => empty(StatusCode::NOT_FOUND),
    }
}
