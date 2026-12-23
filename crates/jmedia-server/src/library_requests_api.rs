//! Media library requests REST API — port of `API/Rest/MediaRequestResource.java`.
//!
//! Routes (note: responses here are plain JSON maps/arrays, not the
//! `{success,data,error}` envelope, matching the Java resource):
//!  - `POST  /api/library/requests`          (authenticated; create request, 201 `{created:true}`)
//!  - `GET   /api/library/requests?status=`  (admin; raw array, up to 200 newest first)
//!  - `PATCH /api/library/requests/{id}`     (admin; `{status:"HANDLED"}` only)
//!
//! Java logs the rejected/saved operations with structured context; kept here.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use jmedia_db::video_repo;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::AppState;
use crate::middleware::AuthContext;

type Q = HashMap<String, String>;

const STATUS_PENDING: &str = "PENDING";
const STATUS_HANDLED: &str = "HANDLED";
const POSTER_PREFIX: &str = "https://image.tmdb.org/t/p/";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RequestPayload {
    token: Option<String>,
    kind: Option<String>,
    title: Option<String>,
    year: Option<i64>,
    poster_url: Option<String>,
    media_type: Option<String>,
    tmdb_id: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StatusPayload {
    status: Option<String>,
}

fn raw_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn raw_json_status(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn java_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `MediaRequestResource.validate`: returns the first validation error message.
fn validate(payload: &RequestPayload) -> Option<&'static str> {
    let token = payload.token.as_deref().map(str::trim).unwrap_or("");
    if token.is_empty() {
        return Some("token is required");
    }
    if java_len(token) > 64 {
        return Some("token must be 64 characters or fewer");
    }
    let kind = payload.kind.as_deref().map(str::trim).unwrap_or("");
    if !matches!(kind, "imdb" | "tmdb" | "tvdb" | "db") {
        return Some("kind must be one of imdb, tmdb, tvdb, db");
    }
    let title = payload.title.as_deref().map(str::trim).unwrap_or("");
    if title.is_empty() {
        return Some("title is required");
    }
    if java_len(title) > 300 {
        return Some("title must be 300 characters or fewer");
    }
    if let Some(poster) = payload.poster_url.as_deref()
        && !poster.is_empty()
        && !poster.starts_with(POSTER_PREFIX)
    {
        return Some("posterUrl must start with https://image.tmdb.org/t/p/");
    }
    None
}

/// `POST /api/library/requests`
pub async fn create_request(
    State(state): State<AppState>,
    axum::Extension(ctx): axum::Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !crate::http::content_type_is(&headers, "application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let payload: Option<RequestPayload> = if body.trim().is_empty() {
        None
    } else {
        match serde_json::from_str::<Option<RequestPayload>>(&body) {
            Ok(p) => p,
            Err(e) => {
                warn!(
                    "Media request rejected for user '{}': invalid JSON body ({})",
                    ctx.username, e
                );
                return raw_error(StatusCode::BAD_REQUEST, "Request body is required");
            }
        }
    };
    let Some(payload) = payload else {
        warn!(
            "Media request rejected for user '{}': Request body is required",
            ctx.username
        );
        return raw_error(StatusCode::BAD_REQUEST, "Request body is required");
    };
    if let Some(validation_error) = validate(&payload) {
        warn!(
            "Media request rejected for user '{}': {}",
            ctx.username, validation_error
        );
        return raw_error(StatusCode::BAD_REQUEST, validation_error);
    }
    let token = payload.token.as_deref().unwrap_or("").trim().to_string();
    let kind = payload.kind.as_deref().unwrap_or("").trim().to_string();
    let title = payload.title.as_deref().unwrap_or("").trim().to_string();
    let media_type = payload.media_type.as_deref().map(|m| m.trim().to_string());
    let poster_url = payload.poster_url.clone();

    match video_repo::count_pending_media_requests_for_token(&state.video_db, &token).await {
        Ok(pending) if pending > 0 => {
            info!(
                "Media request already pending for token '{}' (user '{}')",
                token, ctx.username
            );
            return raw_json_status(
                StatusCode::OK,
                json!({ "created": false, "existing": true }),
            );
        }
        Ok(_) => {}
        Err(e) => {
            error!(
                "Failed to persist media request for token '{}' by '{}': {}",
                token, ctx.username, e
            );
            return raw_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save request");
        }
    }

    let created_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let requested_by = ctx.username.clone();
    match video_repo::insert_media_request(
        &state.video_db,
        &token,
        &kind,
        &title,
        payload.year,
        poster_url.as_deref(),
        media_type.as_deref(),
        payload.tmdb_id,
        Some(requested_by.as_str()),
        &created_at,
        STATUS_PENDING,
    )
    .await
    {
        Ok(req) => {
            info!(
                "Media request created id={} token='{}' kind='{}' title='{}' by='{}'",
                req.id, req.token, req.kind, req.title, requested_by
            );
            raw_json_status(StatusCode::CREATED, json!({ "created": true }))
        }
        Err(e) => {
            error!(
                "Failed to persist media request for token '{}' by '{}': {}",
                token, requested_by, e
            );
            raw_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save request")
        }
    }
}

/// `GET /api/library/requests?status=` (admin)
pub async fn list_requests(
    State(state): State<AppState>,
    axum::Extension(ctx): axum::Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    if !ctx.is_admin {
        warn!("Media request list rejected: admin access required");
        return raw_error(StatusCode::FORBIDDEN, "Admin access required");
    }
    let status = q
        .get("status")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match video_repo::list_media_requests(&state.video_db, status.as_deref()).await {
        Ok(items) => raw_json_status(StatusCode::OK, json!(items)),
        Err(e) => {
            error!("Failed to list media requests: {}", e);
            raw_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not load requests")
        }
    }
}

/// `PATCH /api/library/requests/{id}` (admin, JSON `{status:"HANDLED"}`)
pub async fn update_request_status(
    State(state): State<AppState>,
    axum::Extension(ctx): axum::Extension<AuthContext>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !crate::http::content_type_is(&headers, "application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    // JAX-RS rejects an unparsable numeric @PathParam with 404.
    let id = match raw_id.parse::<i64>() {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    if !ctx.is_admin {
        warn!(
            "Media request status update rejected for id={}: admin access required",
            id
        );
        return raw_error(StatusCode::FORBIDDEN, "Admin access required");
    }
    let payload: Option<StatusPayload> = if body.trim().is_empty() {
        None
    } else {
        match serde_json::from_str::<Option<StatusPayload>>(&body) {
            Ok(p) => p,
            Err(e) => {
                warn!(
                    "Media request status update rejected for id={}: invalid JSON body ({})",
                    id, e
                );
                return raw_error(StatusCode::BAD_REQUEST, "status must be HANDLED");
            }
        }
    };
    let new_status = payload
        .and_then(|p| p.status)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if new_status != STATUS_HANDLED {
        warn!(
            "Media request status update rejected for id={}: invalid status '{}'",
            id, new_status
        );
        return raw_error(StatusCode::BAD_REQUEST, "status must be HANDLED");
    }
    match video_repo::update_media_request_status(&state.video_db, id, STATUS_HANDLED).await {
        Ok(Some(req)) => {
            info!("Media request id={} marked HANDLED", id);
            raw_json_status(
                StatusCode::OK,
                json!({ "id": req.id, "status": req.status }),
            )
        }
        Ok(None) => {
            warn!("Media request status update failed: id={} not found", id);
            raw_error(StatusCode::NOT_FOUND, "Request not found")
        }
        Err(e) => {
            error!("Failed to update media request id={}: {}", id, e);
            raw_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update request",
            )
        }
    }
}
