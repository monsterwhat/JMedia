//! `/api/video/queue/*` endpoints — port of `API/Rest/VideoQueueAPI.java`.
//!
//! These operate on the caller's active profile (the Java `VideoController`
//! no-profile overloads resolve the active profile from the request context).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::AppState;
use crate::http::raw_json;
use crate::middleware::AuthContext;
use crate::playback_api::active_profile_id;
use axum::extract::Extension;

fn ok_msg(message: impl Into<String>) -> Response {
    raw_json(json!({ "success": true, "message": message.into() }))
}

fn fail(status: StatusCode, error: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "success": false, "error": error.into() })),
    )
        .into_response()
}

/// `POST /api/video/queue/add/{videoId}` (play next = true)
pub async fn add_to_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state
        .video_ctrl
        .add_to_queue(pid, vec![video_id], true)
        .await
    {
        Ok(()) => ok_msg("Video added to queue"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/video/queue/add` (JSON body: array of video ids; appended to the end)
pub async fn add_multiple_to_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    body: axum::body::Bytes,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let ids: Option<Vec<Option<i64>>> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let ids: Vec<i64> = ids.unwrap_or_default().into_iter().flatten().collect();
    if ids.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "No video IDs provided");
    }
    let count = ids.len();
    match state.video_ctrl.add_to_queue(pid, ids, false).await {
        Ok(()) => ok_msg(format!("{count} videos added to queue")),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/video/queue/remove/{videoId}`
pub async fn remove_from_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.remove_from_queue(pid, video_id).await {
        Ok(()) => ok_msg("Video removed from queue"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/video/queue/clear`
pub async fn clear_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.clear_queue(pid).await {
        Ok(()) => ok_msg("Queue cleared"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/video/queue/skip-to/{index}`
pub async fn skip_to_queue_index(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(index): Path<i32>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.skip_to_queue_index(pid, index).await {
        Ok(()) => ok_msg(format!("Skipped to queue position {index}")),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/video/queue/next`
pub async fn next_in_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.next(pid).await {
        Ok(()) => ok_msg("Next video in queue"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/video/queue/previous`
pub async fn previous_in_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.previous(pid).await {
        Ok(()) => ok_msg("Previous video in queue"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
