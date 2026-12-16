//! `/api/users` endpoints — port of `API/Rest/UserManagementAPI.java`.

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use jmedia_core::auth::hash_password;
use jmedia_core::dto::{SessionInfo, UserRequest, UserSummary};
use jmedia_db::repo;

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

fn require_admin(ctx: &AuthContext) -> Option<Response> {
    if ctx.is_admin {
        None
    } else {
        Some(err(StatusCode::FORBIDDEN, "Admin access required"))
    }
}

fn user_summary(user: &repo::UserRow) -> UserSummary {
    UserSummary {
        id: user.id,
        username: Some(user.username.clone()),
        group_name: user
            .group_name
            .clone()
            .unwrap_or_else(|| "user".to_string()),
    }
}

fn session_info(s: repo::SessionRow) -> SessionInfo {
    SessionInfo {
        id: s.id,
        session_id: s.session_id,
        user_id: s.user_id,
        username: s.username,
        ip_address: s.ip_address,
        user_agent: s.user_agent,
        created_at: s.created_at,
        last_activity: s.last_activity,
        active: s.active,
    }
}

/// `GET /api/users`
pub async fn list_users(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    match repo::list_users(&state.settings).await {
        Ok(users) => ok(users.iter().map(user_summary).collect::<Vec<_>>()),
        Err(e) => {
            tracing::error!("list users failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list users")
        }
    }
}

/// `POST /api/users`
pub async fn create_user(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(request): Json<UserRequest>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    let username = request.username.unwrap_or_default();
    if username.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Username is required");
    }
    let password = request.password.unwrap_or_default();
    if password.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Password is required");
    }
    let group_name = request
        .group_name
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| "user".to_string());

    match repo::find_user_by_username(&state.settings, &username).await {
        Ok(Some(_)) => return err(StatusCode::BAD_REQUEST, "Username already exists"),
        Err(e) => {
            tracing::error!("create user lookup failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create user");
        }
        Ok(None) => {}
    }

    let pw = password.clone();
    let hash = match tokio::task::spawn_blocking(move || hash_password(&pw)).await {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            tracing::error!("password hashing failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create user");
        }
        Err(e) => {
            tracing::error!("password hashing task failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create user");
        }
    };

    match repo::create_user(&state.settings, &username, &hash, &group_name).await {
        Ok(user_id) => {
            // Java: every user gets a main profile named after the account.
            if let Err(e) = repo::create_profile(&state.settings, &username, user_id, true).await {
                tracing::error!("create main profile failed for '{}': {}", username, e);
            }
            ok(UserSummary {
                id: user_id,
                username: Some(username),
                group_name,
            })
        }
        Err(e) => {
            tracing::error!("create user failed: {}", e);
            err(StatusCode::BAD_REQUEST, "Username already exists")
        }
    }
}

/// `PUT /api/users/{id}`
pub async fn update_user(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
    Json(request): Json<UserRequest>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    let Ok(Some(existing)) = repo::find_user_by_id(&state.settings, id).await else {
        return err(StatusCode::BAD_REQUEST, "User not found");
    };

    let new_username = request.username.filter(|s| !s.is_empty());
    if let Some(name) = &new_username {
        match repo::find_user_by_username(&state.settings, name).await {
            Ok(Some(other)) if other.id != id => {
                return err(StatusCode::BAD_REQUEST, "Username already exists");
            }
            Err(e) => {
                tracing::error!("update user lookup failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update user");
            }
            _ => {}
        }
    }

    let new_password = request.password.filter(|s| !s.is_empty());
    let new_hash = if let Some(pw) = new_password.clone() {
        match tokio::task::spawn_blocking(move || hash_password(&pw)).await {
            Ok(Ok(h)) => Some(h),
            _ => {
                tracing::error!("password hashing failed for user {}", id);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update user");
            }
        }
    } else {
        None
    };

    let new_group = request.group_name.filter(|s| !s.is_empty());
    if let Err(e) = repo::update_user(
        &state.settings,
        id,
        new_username.as_deref(),
        new_hash.as_deref(),
        new_group.as_deref(),
    )
    .await
    {
        tracing::error!("update user failed: {}", e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update user");
    }

    // Password change invalidates all sessions of that user (Java behaviour).
    if new_hash.is_some()
        && let Err(e) = repo::delete_sessions_by_user(&state.settings, &id.to_string()).await
    {
        tracing::warn!(
            "password change: could not revoke sessions for user {}: {}",
            id,
            e
        );
    }

    ok(UserSummary {
        id,
        username: Some(new_username.unwrap_or(existing.username)),
        group_name: new_group
            .or(existing.group_name)
            .unwrap_or_else(|| "user".to_string()),
    })
}

/// `DELETE /api/users/{id}`
pub async fn delete_user(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    let Ok(Some(user)) = repo::find_user_by_id(&state.settings, id).await else {
        return err(StatusCode::BAD_REQUEST, "User not found");
    };
    if user.is_admin() {
        return err(StatusCode::BAD_REQUEST, "Cannot delete admin users");
    }
    if let Err(e) = repo::delete_profiles_by_user(&state.settings, id).await {
        tracing::warn!("delete user {}: could not delete profiles: {}", id, e);
    }
    if let Err(e) = repo::delete_sessions_by_user(&state.settings, &id.to_string()).await {
        tracing::warn!("delete user {}: could not delete sessions: {}", id, e);
    }
    if let Err(e) = repo::delete_user(&state.settings, id).await {
        tracing::error!("delete user failed: {}", e);
        return err(StatusCode::BAD_REQUEST, "Failed to delete user");
    }
    ok(serde_json::json!({ "message": "User deleted" }))
}

/// `GET /api/users/sessions`
pub async fn list_sessions(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    match repo::list_active_sessions(&state.settings).await {
        Ok(list) => ok(list.into_iter().map(session_info).collect::<Vec<_>>()),
        Err(e) => {
            tracing::error!("list sessions failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list sessions")
        }
    }
}

/// `GET /api/users/sessions/{userId}`
pub async fn list_sessions_by_user(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(user_id): Path<String>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    match repo::list_sessions_by_user(&state.settings, &user_id).await {
        Ok(list) => ok(list.into_iter().map(session_info).collect::<Vec<_>>()),
        Err(e) => {
            tracing::error!("list sessions failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list sessions")
        }
    }
}

/// `DELETE /api/users/sessions/cleanup`
pub async fn cleanup_sessions(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    let cutoff = (chrono::Utc::now()
        - chrono::Duration::seconds(state.config.session_timeout_secs))
    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match repo::cleanup_expired_sessions(&state.settings, &cutoff).await {
        Ok(n) => {
            if n > 0 {
                tracing::info!("Cleaned up {} expired sessions", n);
            }
            ok(serde_json::json!({ "message": "Old sessions cleaned up" }))
        }
        Err(e) => {
            tracing::error!("cleanup sessions failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to clean up sessions",
            )
        }
    }
}

/// `DELETE /api/users/sessions/{sessionId}`
pub async fn revoke_session(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(session_id): Path<String>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    if ctx.session_id == session_id {
        return err(StatusCode::BAD_REQUEST, "Cannot revoke your own session");
    }
    match repo::find_session(&state.settings, &session_id).await {
        Ok(Some(_)) => match repo::revoke_session(&state.settings, &session_id).await {
            Ok(()) => ok(serde_json::json!({ "message": "Session revoked" })),
            Err(e) => {
                tracing::error!("revoke session update failed for {}: {}", session_id, e);
                err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to revoke session",
                )
            }
        },
        Ok(None) => err(StatusCode::NOT_FOUND, "Session not found"),
        Err(e) => {
            tracing::error!("revoke session failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to revoke session",
            )
        }
    }
}

fn xtream_session_info(s: &jmedia_db::xtream_session_repo::XtreamSessionRow) -> serde_json::Value {
    serde_json::json!({
        "id": s.id,
        "sessionId": s.session_id,
        "userId": s.user_id,
        "username": s.username,
        "type": s.session_type,
        "streamId": s.stream_id,
        "ext": s.ext,
        "ipAddress": s.ip_address,
        "userAgent": s.user_agent,
        "title": s.title,
        "startedAt": s.started_at,
        "endedAt": s.ended_at,
        "durationSeconds": s.duration_seconds,
        "endReason": s.end_reason,
        "active": s.active,
        "reachedEnd": s.reached_end.unwrap_or(false),
        "lastActivity": s.last_activity,
    })
}

/// `GET /api/users/sessions/xtream`
pub async fn list_xtream_sessions(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    let sessions = crate::xtream_session::list_recent(&state.video_db, 200).await;
    ok(sessions.iter().map(xtream_session_info).collect::<Vec<_>>())
}

/// `DELETE /api/users/sessions/xtream`
pub async fn clear_xtream_sessions(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Some(resp) = require_admin(&ctx) {
        return resp;
    }
    crate::xtream_session::clear_history(&state.video_db).await;
    ok(serde_json::json!({ "message": "Xtream playback history cleared" }))
}
