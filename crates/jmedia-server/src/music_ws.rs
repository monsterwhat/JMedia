//! `/api/music/ws/{profileId}` — music playback WebSocket (port of
//! `API/WS/MusicSocket.java` + the music parts of `WebSocketManager.java`).
//!
//! Protocol kept identical:
//!  - server -> client `{"type":"state","payload":<PlaybackState>}`
//!  - server -> client `{"type":"history-update","profileId":N}`
//!  - client -> server `{"type":"seek","payload":{"value":seconds}}`
//!  - client -> server `{"type":"volume","payload":{"value":0..1}}`
//!  - client -> server `{"type":"next"}`
//!  - protocol-level Ping every 10 s (presence heartbeat; client pong or any
//!    text message marks the socket alive).
//!
//! A broadcast channel carries events from the playback actor to each socket;
//! profile isolation is enforced per connection.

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
use crate::music_controller::MusicEvent;

fn first_forwarded_ip(headers: &HeaderMap) -> Option<String> {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        let first = xff.split(',').next().unwrap_or("").trim();
        if !first.is_empty() {
            return Some(first.to_string());
        }
    }
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// WebSocket upgrade handler for `/api/music/ws/{profileId}`.
pub async fn music_ws(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Path(profile_id): Path<i64>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // WebSocketAuthService.isAuthorized: the requested profile must belong to the
    // authenticated user (session already validated by the auth middleware).
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(profile)) if profile.user_id == Some(ctx.user_id) => {}
        Ok(_) => {
            tracing::warn!(
                "MusicSocket: profile {} access denied for user {}",
                profile_id,
                ctx.username
            );
            return StatusCode::FORBIDDEN.into_response();
        }
        Err(e) => {
            tracing::error!(
                "MusicSocket: profile lookup failed for {}: {}",
                profile_id,
                e
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let ip = first_forwarded_ip(&headers).or(Some(client_ip));
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    tracing::info!(
        "MusicSocket: user {} connecting profile {} (ip={:?}, ua={:?})",
        ctx.username,
        profile_id,
        ip,
        user_agent
    );
    let ws_session_id = state
        .ws_sessions
        .register("music", Some(profile_id), ip, user_agent);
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
    handle_socket_inner(
        socket,
        state.clone(),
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
    let mut events = state.music.subscribe();

    // Initial state snapshot.
    if let Ok(st) = state.music.get_state(profile_id).await {
        let msg = serde_json::json!({ "type": "state", "payload": st }).to_string();
        if sender.send(Message::Text(msg.into())).await.is_err() {
            tracing::debug!(
                "MusicSocket: client disconnected before initial state for profile {}",
                profile_id
            );
            return;
        }
    }

    let mut ping_ticker = tokio::time::interval(Duration::from_secs(10));
    ping_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ping_ticker.tick().await; // consume immediate first tick

    loop {
        tokio::select! {
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        state.ws_sessions.mark_alive(&ws_session_id);
                        handle_client_message(&state, profile_id, text.as_str()).await;
                    }
                    Some(Ok(Message::Binary(_))) => {
                        state.ws_sessions.mark_alive(&ws_session_id);
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {
                        state.ws_sessions.mark_alive(&ws_session_id);
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        tracing::debug!("MusicSocket: profile {} closed by {}", profile_id, username);
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::debug!("MusicSocket: error for profile {}: {}", profile_id, e);
                        break;
                    }
                }
            }
            ev = events.recv() => {
                match ev {
                    Ok(MusicEvent::State { profile_id: pid, payload }) if pid == profile_id => {
                        let msg = serde_json::json!({ "type": "state", "payload": payload }).to_string();
                        if sender.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(MusicEvent::HistoryUpdate { profile_id: pid }) if pid == profile_id => {
                        let msg = serde_json::json!({ "type": "history-update", "profileId": profile_id }).to_string();
                        if sender.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(MusicEvent::LibraryUpdate) => {
                        // broadcastLibraryUpdate: send the (recomputed) state for this profile.
                        if let Ok(st) = state.music.get_state(profile_id).await {
                            let msg = serde_json::json!({ "type": "state", "payload": st }).to_string();
                            if sender.send(Message::Text(msg.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            "MusicSocket: profile {} lagged behind {} events; resending state",
                            profile_id,
                            skipped
                        );
                        if let Ok(st) = state.music.get_state(profile_id).await {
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
                // Presence heartbeat: browsers answer with a protocol Pong or the client
                // sends its own "ping" message.
                if sender.send(Message::Ping(vec![1u8].into())).await.is_err() {
                    tracing::debug!("MusicSocket: presence ping failed for profile {}", profile_id);
                    break;
                }
            }
        }
    }
    tracing::debug!(
        "MusicSocket: session ended for profile {} ({})",
        profile_id,
        username
    );
}

async fn handle_client_message(state: &AppState, profile_id: i64, text: &str) {
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "MusicSocket: invalid JSON message for profile {}: {}",
                profile_id,
                e
            );
            return;
        }
    };
    let Some(msg_type) = value.get("type").and_then(Value::as_str) else {
        tracing::warn!(
            "MusicSocket: message without type for profile {}",
            profile_id
        );
        return;
    };
    let payload = value.get("payload");
    match msg_type {
        "seek" => {
            if let Some(v) = payload.and_then(|p| p.get("value")).and_then(Value::as_f64)
                && let Err(e) = state.music.position(profile_id, v).await
            {
                tracing::error!("MusicSocket seek failed for profile {}: {}", profile_id, e);
            }
        }
        "volume" => {
            if let Some(v) = payload.and_then(|p| p.get("value")).and_then(Value::as_f64)
                && let Err(e) = state.music.volume(profile_id, v).await
            {
                tracing::error!(
                    "MusicSocket volume failed for profile {}: {}",
                    profile_id,
                    e
                );
            }
        }
        "next" => {
            if let Err(e) = state.music.next(profile_id, None).await {
                tracing::error!("MusicSocket next failed for profile {}: {}", profile_id, e);
            }
        }
        // "setProfile" stays disabled (Java SECURITY note); "ping" is presence only.
        _ => {}
    }
}
