//! `/api/video/ws/{profileId}` — video playback WebSocket (port of
//! `API/WS/VideoSocket.java`).
//!
//! Protocol:
//!  - server -> client `{"type":"state","payload":<ProfileSessionState>}` (sent on
//!    connect only when a video is selected, and on every state change for the profile)
//!  - server -> client `{"type":"command","payload":{"commandType":"...","commandPayload":{...}}}`
//!    (`seek`, `set-playing`, `next`, `previous`, `select-subtitle`, `select-audio`)
//!  - client -> server `{"type":"seek","payload":{"value":seconds}}`
//!  - client -> server `{"type":"volume","payload":{"value":0..1}}`
//!  - client -> server `{"type":"next"}` / `{"type":"previous"}` / `{"type":"toggle-play"}`
//!  - client -> server `{"type":"state","payload":{"currentVideoId":N,"playing":bool,"currentTime":sec}}`
//!    (or `currentVideo.id`) — records the player's real position/play state.

use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use jmedia_db::repo;
use serde_json::Value;
use tokio::time::MissedTickBehavior;

use crate::AppState;
use crate::middleware::{AuthContext, ClientIp};
use crate::video_controller::VideoEvent;

/// WebSocket upgrade handler for `/api/video/ws/{profileId}`.
pub async fn video_ws(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Path(profile_id): Path<i64>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // WebSocketAuthService.isAuthorized: the requested profile must belong to the caller.
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(profile)) if profile.user_id == Some(ctx.user_id) => {}
        Ok(_) => {
            tracing::warn!(
                "VideoSocket: profile {} access denied for user {}",
                profile_id,
                ctx.username
            );
            return StatusCode::FORBIDDEN.into_response();
        }
        Err(e) => {
            tracing::error!(
                "VideoSocket: profile lookup failed for {}: {}",
                profile_id,
                e
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    tracing::info!(
        "VideoSocket: user {} connecting profile {}",
        ctx.username,
        profile_id
    );
    let ws_session_id =
        state
            .ws_sessions
            .register("video", Some(profile_id), Some(client_ip), user_agent);
    ws.on_upgrade(move |socket| {
        handle_socket(socket, state, profile_id, ctx.username, ws_session_id)
    })
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    profile_id: i64,
    username: String,
    ws_session_id: String,
) {
    let inner_state = state.clone();
    handle_socket_inner(
        socket,
        inner_state,
        profile_id,
        username,
        ws_session_id.clone(),
    )
    .await;
    state.ws_sessions.unregister(&ws_session_id);
}

async fn handle_socket_inner(
    socket: WebSocket,
    state: AppState,
    profile_id: i64,
    username: String,
    ws_session_id: String,
) {
    let (mut sender, mut receiver) = socket.split();
    let mut events = state.video_ctrl.subscribe();
    state.video_ctrl.ws_connected(profile_id);

    // Initial state snapshot: only when a video is selected (`sendCurrentState`).
    if let Ok(st) = state.video_ctrl.get_state(profile_id).await
        && st
            .get("currentVideoId")
            .map(|v| !v.is_null())
            .unwrap_or(false)
    {
        let msg = serde_json::json!({ "type": "state", "payload": st }).to_string();
        if sender.send(Message::Text(msg.into())).await.is_err() {
            state.video_ctrl.ws_disconnected(profile_id);
            return;
        }
    }

    let mut ping_ticker = tokio::time::interval(Duration::from_secs(10));
    ping_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ping_ticker.tick().await;

    loop {
        tokio::select! {
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        state.ws_sessions.mark_alive(&ws_session_id);
                        handle_client_message(&state, profile_id, text.as_str()).await;
                    }
                    Some(Ok(Message::Binary(_))) | Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {
                        state.ws_sessions.mark_alive(&ws_session_id);
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        tracing::debug!("VideoSocket: profile {} closed by {}", profile_id, username);
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::debug!("VideoSocket: error for profile {}: {}", profile_id, e);
                        break;
                    }
                }
            }
            ev = events.recv() => {
                match ev {
                    Ok(VideoEvent::State { profile_id: Some(pid), payload }) if pid == profile_id => {
                        let msg = serde_json::json!({ "type": "state", "payload": payload }).to_string();
                        if sender.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(VideoEvent::Command { profile_id: Some(pid), command_type, command_payload }) if pid == profile_id => {
                        let msg = serde_json::json!({
                            "type": "command",
                            "payload": { "commandType": command_type, "commandPayload": command_payload }
                        })
                        .to_string();
                        if sender.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(VideoEvent::LibraryUpdate) => {
                        if let Ok(st) = state.video_ctrl.get_state(profile_id).await
                            && st.get("currentVideoId").map(|v| !v.is_null()).unwrap_or(false) {
                                let msg = serde_json::json!({ "type": "state", "payload": st }).to_string();
                                if sender.send(Message::Text(msg.into())).await.is_err() {
                                    break;
                                }
                            }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!("VideoSocket: profile {} lagged behind {} events; resending state", profile_id, skipped);
                        if let Ok(st) = state.video_ctrl.get_state(profile_id).await
                            && st.get("currentVideoId").map(|v| !v.is_null()).unwrap_or(false) {
                                let msg = serde_json::json!({ "type": "state", "payload": st }).to_string();
                                if sender.send(Message::Text(msg.into())).await.is_err() {
                                    break;
                                }
                            }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_ticker.tick() => {
                if sender.send(Message::Ping(vec![1u8].into())).await.is_err() {
                    tracing::debug!("VideoSocket: presence ping failed for profile {}", profile_id);
                    break;
                }
            }
        }
    }
    state.video_ctrl.ws_disconnected(profile_id);
    tracing::debug!(
        "VideoSocket: session ended for profile {} ({})",
        profile_id,
        username
    );
}

async fn handle_client_message(state: &AppState, profile_id: i64, text: &str) {
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "VideoSocket: invalid JSON message for profile {}: {}",
                profile_id,
                e
            );
            return;
        }
    };
    let Some(msg_type) = value.get("type").and_then(Value::as_str) else {
        tracing::warn!(
            "VideoSocket: message without type for profile {}",
            profile_id
        );
        return;
    };
    let payload = value.get("payload");
    match msg_type {
        "seek" => {
            if let Some(v) = payload.and_then(|p| p.get("value")).and_then(Value::as_f64)
                && let Err(e) = state.video_ctrl.seek(profile_id, v).await
            {
                tracing::error!("VideoSocket seek failed for profile {}: {}", profile_id, e);
            }
        }
        "volume" => {
            if let Some(v) = payload.and_then(|p| p.get("value")).and_then(Value::as_f64)
                && let Err(e) = state.video_ctrl.volume(profile_id, v).await
            {
                tracing::error!(
                    "VideoSocket volume failed for profile {}: {}",
                    profile_id,
                    e
                );
            }
        }
        "next" => {
            if let Err(e) = state.video_ctrl.next(profile_id).await {
                tracing::error!("VideoSocket next failed for profile {}: {}", profile_id, e);
            }
        }
        "previous" => {
            if let Err(e) = state.video_ctrl.previous(profile_id).await {
                tracing::error!(
                    "VideoSocket previous failed for profile {}: {}",
                    profile_id,
                    e
                );
            }
        }
        "toggle-play" => {
            if let Err(e) = state.video_ctrl.toggle_play(profile_id).await {
                tracing::error!(
                    "VideoSocket toggle-play failed for profile {}: {}",
                    profile_id,
                    e
                );
            }
        }
        "state" => {
            let Some(p) = payload else { return };
            let video_id = p.get("currentVideoId").and_then(Value::as_i64).or_else(|| {
                p.get("currentVideo")
                    .and_then(|v| v.get("id"))
                    .and_then(Value::as_i64)
            });
            let Some(video_id) = video_id else { return };
            let playing = p.get("playing").and_then(Value::as_bool).unwrap_or(false);
            let current_time = p.get("currentTime").and_then(Value::as_f64).unwrap_or(0.0);
            if let Err(e) = state
                .video_ctrl
                .report_client_state(profile_id, video_id, playing, current_time)
                .await
            {
                tracing::error!(
                    "VideoSocket state report failed for profile {}: {}",
                    profile_id,
                    e
                );
            }
        }
        _ => {}
    }
}
