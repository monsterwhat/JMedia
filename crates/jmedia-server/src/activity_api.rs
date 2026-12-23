//! Admin activity board + transcoding stats endpoints
//! (port of `API/Rest/ActivityAPI.java` and `API/Rest/StatsController.java`).

use std::collections::HashMap;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::activity::playback_history_feed;
use crate::activity_snapshot::{snapshot, transcoding_stats_value};
use crate::http::{err, ok};
use crate::middleware::{AuthContext, ClientIp};
use crate::xtream_session;

type Q = HashMap<String, String>;

fn forbidden_envelope() -> Response {
    err(StatusCode::FORBIDDEN, "Admin access required")
}

/// `GET /api/admin/activity` (Java returns a bare 403 without the envelope).
pub async fn get_activity(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    ok(snapshot(&state).await)
}

/// `GET /api/admin/activity/history?limit=50`
pub async fn activity_history(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let limit = match crate::http::query_int(&q, "limit") {
        Ok(value) => value.unwrap_or(50),
        Err(resp) => return resp,
    };
    if !ctx.is_admin {
        return forbidden_envelope();
    }
    ok(playback_history_feed(&state, limit).await)
}

/// `GET /api/admin/activity/player-failures?limit=50`
pub async fn player_failures(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let limit = match crate::http::query_int(&q, "limit") {
        Ok(value) => value.unwrap_or(50),
        Err(resp) => return resp,
    };
    if !ctx.is_admin {
        return forbidden_envelope();
    }
    let safe_limit = limit.clamp(1, 200);
    ok(state.player_failures.recent(safe_limit))
}

/// `POST /api/admin/activity/hls/{sessionId}/stop`
pub async fn stop_hls(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Path(session_id): Path<String>,
) -> Response {
    if !ctx.is_admin {
        return forbidden_envelope();
    }
    let Some(session) = state.hls.get_session(&session_id).await else {
        return err(StatusCode::NOT_FOUND, "HLS session not found");
    };
    state.hls.destroy_session(&session_id).await;
    let profile = session
        .profile_id
        .map(|p| p.to_string())
        .unwrap_or_else(|| "null".to_string());
    state.audit.record(
        &ctx.username,
        Some(&ip),
        "stop-hls",
        &format!("hls:{session_id} profile={profile}"),
    );
    ok(json!({ "message": "HLS playback stopped" }))
}

/// `POST /api/admin/activity/xtream/{sessionId}/stop`
pub async fn stop_xtream(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Path(session_id): Path<String>,
) -> Response {
    if !ctx.is_admin {
        return forbidden_envelope();
    }
    let Some(session) = xtream_session::find_by_session_id(&state.video_db, &session_id).await
    else {
        return err(StatusCode::NOT_FOUND, "Xtream session not found");
    };
    for hls in state.hls.snapshot_sessions().await {
        if hls.get("xtreamSessionId").and_then(Value::as_str) == Some(session_id.as_str())
            && let Some(bound) = hls.get("sessionId").and_then(Value::as_str)
        {
            state.hls.destroy_session(bound).await;
        }
    }
    xtream_session::end_session(&state.video_db, &session, "admin-stop", false).await;
    let username = session.username.as_deref().unwrap_or("null");
    let xtype = session.session_type.as_deref().unwrap_or("null");
    let stream = session
        .stream_id
        .map(|s| s.to_string())
        .unwrap_or_else(|| "null".to_string());
    state.audit.record(
        &ctx.username,
        Some(&ip),
        "stop-xtream",
        &format!("xtream:{session_id} user={username} type={xtype} stream={stream}"),
    );
    ok(json!({ "message": "Xtream playback stopped" }))
}

/// `POST /api/admin/activity/login/{sessionId}/stop`
pub async fn stop_login(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Path(session_id): Path<String>,
) -> Response {
    if !ctx.is_admin {
        return forbidden_envelope();
    }
    if session_id == ctx.session_id {
        return err(StatusCode::BAD_REQUEST, "Cannot revoke your own session");
    }
    let session = match jmedia_db::repo::find_session(&state.settings, &session_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Session not found"),
        Err(e) => {
            tracing::error!("Activity: session lookup failed for {}: {}", session_id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    if let Err(e) = jmedia_db::repo::revoke_session(&state.settings, &session_id).await {
        tracing::error!("Activity: could not revoke session {}: {}", session_id, e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    }
    let username = session.username.as_deref().unwrap_or("null");
    state.audit.record(
        &ctx.username,
        Some(&ip),
        "revoke-login",
        &format!("login:{session_id} user={username}"),
    );
    ok(json!({ "message": "Session revoked" }))
}

/// `GET /api/admin/stats/transcoding` (`StatsController`): bare 403 for non-admins.
pub async fn transcoding_stats(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = match transcoding_stats_value(&state.transcoding) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    response.insert(
        "invalidatedEncoders".to_string(),
        json!(state.ffmpeg.invalidated_encoders()),
    );
    ok(Value::Object(response))
}
