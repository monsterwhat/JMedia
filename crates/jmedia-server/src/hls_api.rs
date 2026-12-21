//! HLS HTTP endpoints — port of `API/Rest/HlsResource.java`:
//!  - `POST   /api/hls/session/{videoId}` — create a session (returns `SessionInfo`)
//!  - `DELETE /api/hls/session/{sessionId}` — destroy a session
//!  - `POST   /api/hls/session/{sessionId}/keepalive` — touch an active session
//!  - `GET    /api/hls/master/{sessionId}.m3u8` — master playlist
//!  - `GET    /api/hls/playlist/{sessionId}/{variant}.m3u8` — media playlist
//!  - `GET    /api/hls/media/{sessionId}/{variant}/init.mp4` — fMP4 init segment
//!  - `GET    /api/hls/media/{sessionId}/{variant}/{segment}` — media segment / VTT
//!
//! Playlist and media reads are exempt from the cookie middleware (Xtream/IPTV
//! clients have no session cookie); web sessions therefore enforce profile
//! ownership inside `can_access` using the session cookie.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::{repo, settings_repo};
use serde_json::json;

use crate::AppState;
use crate::hls::HlsSession;
use crate::http::session_cookie;
use crate::middleware::{AuthContext, ClientIp, validate_session};

type Q = HashMap<String, String>;

fn plain(status: StatusCode, body: impl Into<String>) -> Response {
    (status, body.into()).into_response()
}

async fn can_access(
    state: &AppState,
    session: Option<&Arc<HlsSession>>,
    headers: &HeaderMap,
    ip: &str,
) -> bool {
    let Some(session) = session else {
        return true; // the handler below returns 404
    };
    if session.xtream_session_id.is_some() {
        return true;
    }
    let Some(profile_id) = session.profile_id else {
        return false;
    };
    let Some(session_id) = session_cookie(headers) else {
        return false;
    };
    let Some((_sess, user)) = validate_session(state, &session_id, ip).await else {
        return false;
    };
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(profile)) => profile.user_id == Some(user.id),
        Ok(None) => false,
        Err(e) => {
            tracing::warn!("HLS access check profile lookup failed: {}", e);
            false
        }
    }
}

/// `POST /api/hls/session/{videoId}?start=&profileId=&audioTrack=&quality=&device=&codecs=&audioCodecs=`
pub async fn create_session(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(video_id_raw): AxPath<String>,
    headers: HeaderMap,
    Query(q): Query<Q>,
) -> Response {
    let Ok(video_id) = video_id_raw.parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let profile_id_param = q
        .get("profileId")
        .and_then(|v| v.trim().parse::<i64>().ok());
    let effective_profile_id = match profile_id_param {
        Some(pid) => Some(pid),
        None => settings_repo::get_active_profile(&state.settings, ctx.user_id)
            .await
            .ok()
            .flatten()
            .map(|p| p.id),
    };
    let profile = match effective_profile_id {
        Some(pid) => repo::find_profile_by_id(&state.settings, pid)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    match profile {
        Some(p) if p.user_id == Some(ctx.user_id) => {}
        _ => return StatusCode::FORBIDDEN.into_response(),
    }
    let start = q
        .get("start")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    let audio_track = q
        .get("audioTrack")
        .and_then(|v| v.trim().parse::<i64>().ok());
    let quality = q.get("quality").and_then(|v| v.trim().parse::<i64>().ok());
    let device = q.get("device").cloned();
    let codecs = q.get("codecs").cloned();
    let audio_codecs = q.get("audioCodecs").cloned();
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match state
        .hls
        .create_session(
            &state,
            video_id,
            start,
            effective_profile_id,
            audio_track,
            quality,
            device,
            codecs,
            user_agent,
            audio_codecs,
            None,
        )
        .await
    {
        Ok(session) => {
            let playlist_url = format!("/api/hls/master/{}.m3u8", session.session_id);
            (
                StatusCode::OK,
                axum::Json(json!({
                    "sessionId": session.session_id,
                    "playlistUrl": playlist_url,
                    "startTime": session.effective_start_seconds,
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("Failed to create HLS session for video {}: {}", video_id, e);
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to create HLS session: {e}"),
            )
        }
    }
}

/// `DELETE /api/hls/session/{sessionId}`
pub async fn destroy_session(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    AxPath(session_id): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let session = state.hls.get_session(&session_id).await;
    if !can_access(&state, session.as_ref(), &headers, &ip).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    state.hls.destroy_session(&session_id).await;
    StatusCode::OK.into_response()
}

/// `POST /api/hls/session/{sessionId}/keepalive`
/// Lightweight touch used by a paused/hidden browser tab so an otherwise idle
/// completed session stays alive until the viewer resumes or tears it down.
pub async fn keepalive_session(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    AxPath(session_id): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let session = state.hls.get_session(&session_id).await;
    if !can_access(&state, session.as_ref(), &headers, &ip).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(session) = session else {
        tracing::debug!("HLS keepalive for missing session {}", session_id);
        return StatusCode::NOT_FOUND.into_response();
    };
    session.mark_accessed();
    tracing::debug!("HLS session {} keepalive", session_id);
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/hls/master/{sessionId}.m3u8`
pub async fn get_master_playlist(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    AxPath(file): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(session_id) = file.strip_suffix(".m3u8") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let session = state.hls.get_session(session_id).await;
    if !can_access(&state, session.as_ref(), &headers, &ip).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    match state.hls.get_master_playlist(session_id).await {
        Some(playlist) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            playlist,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `GET /api/hls/playlist/{sessionId}/{variant}.m3u8`
pub async fn get_variant_playlist(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    AxPath((session_id, file)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(variant) = file.strip_suffix(".m3u8") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let session = state.hls.get_session(&session_id).await;
    if !can_access(&state, session.as_ref(), &headers, &ip).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    match state.hls.get_media_playlist(&session_id, variant).await {
        Some(playlist) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            playlist,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_file(path: &Path, content_type: &str) -> Response {
    match tokio::fs::read(path).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, bytes.len().to_string())
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(e) => {
            tracing::warn!("Failed to read HLS file {}: {}", path.display(), e);
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// `GET /api/hls/media/{sessionId}/{variant}/{segment}`
pub async fn get_segment(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    AxPath((session_id, variant, segment)): AxPath<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let session = state.hls.get_session(&session_id).await;
    if !can_access(&state, session.as_ref(), &headers, &ip).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(filename) = Path::new(&segment)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if session.is_none() {
        tracing::debug!(
            "HLS segment request for missing session {} ({}/{})",
            session_id,
            variant,
            filename
        );
        return StatusCode::NOT_FOUND.into_response();
    }
    let is_vtt = filename.ends_with(".vtt");
    let content_type = if is_vtt {
        "text/vtt"
    } else {
        "video/iso.segment"
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut last_len: i64 = -1;
    let mut last_len_change = tokio::time::Instant::now();

    while tokio::time::Instant::now() < deadline {
        let Some(path) = state.hls.get_segment_path(&session_id, &filename).await else {
            tracing::debug!(
                "HLS session {} disappeared while serving segment {}",
                session_id,
                filename
            );
            return StatusCode::NOT_FOUND.into_response();
        };
        if let Ok(meta) = tokio::fs::metadata(&path).await
            && meta.is_file()
        {
            if is_vtt {
                if let Some(vtt) = state.hls.get_vtt_segment_file(&session_id, &filename).await {
                    return serve_file(&vtt, content_type).await;
                }
            } else {
                let len = meta.len() as i64;
                let now = tokio::time::Instant::now();
                if len > 0
                    && len == last_len
                    && now.duration_since(last_len_change) >= Duration::from_millis(150)
                {
                    return serve_file(&path, content_type).await;
                }
                if len != last_len {
                    last_len = len;
                    last_len_change = now;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tracing::debug!(
        "Segment not ready after 2s: {}/{}/{}",
        session_id,
        variant,
        filename
    );
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

/// `GET /api/hls/media/{sessionId}/{variant}/init.mp4`
pub async fn get_init_segment(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    AxPath((session_id, variant)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let session = state.hls.get_session(&session_id).await;
    if !can_access(&state, session.as_ref(), &headers, &ip).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    if session.is_none() {
        tracing::debug!(
            "HLS init request for missing session {} ({})",
            session_id,
            variant
        );
        return StatusCode::NOT_FOUND.into_response();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut last_len: i64 = -1;
    let mut last_len_change = tokio::time::Instant::now();
    while tokio::time::Instant::now() < deadline {
        let Some(path) = state.hls.get_init_segment_path(&session_id, &variant).await else {
            tracing::debug!(
                "HLS session {} disappeared while serving init segment ({})",
                session_id,
                variant
            );
            return StatusCode::NOT_FOUND.into_response();
        };
        if let Ok(meta) = tokio::fs::metadata(&path).await
            && meta.is_file()
        {
            let len = meta.len() as i64;
            let now = tokio::time::Instant::now();
            if len > 0
                && len == last_len
                && now.duration_since(last_len_change) >= Duration::from_millis(150)
            {
                return serve_file(&path, "video/mp4").await;
            }
            if len != last_len {
                last_len = len;
                last_len_change = now;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tracing::debug!(
        "Init segment not ready after 5s: {}/{}",
        session_id,
        variant
    );
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}
