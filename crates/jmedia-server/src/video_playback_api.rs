//! `/api/video/playback/*` endpoints — port of `API/Rest/VideoPlaybackAPI.java`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::settings_repo;
use jmedia_db::video_repo;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::middleware::{AuthContext, ClientIp};

type Q = std::collections::HashMap<String, String>;

fn qstr(q: &Q, key: &str) -> Option<String> {
    q.get(key).cloned().filter(|v| !v.is_empty())
}

async fn resolve_profile(state: &AppState, ctx: &AuthContext, q: &Q) -> Result<i64, Response> {
    let pid = crate::http::query_long(q, "profileId")?;
    require_profile_access(state, ctx, pid).await
}

fn qbool(q: &Q, key: &str) -> bool {
    qstr(q, key)
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Jackson `JsonNode.asInt`: numeric nodes truncate, text parses, booleans map
/// to 1/0, and anything else yields the caller's default.
fn jackson_as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn body_json(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

/// `requireProfileAccess`: when a profileId is supplied it must belong to the caller.
async fn require_profile_access(
    state: &AppState,
    ctx: &AuthContext,
    profile_id: Option<i64>,
) -> Result<i64, Response> {
    match profile_id {
        Some(pid) => match jmedia_db::repo::find_profile_by_id(&state.settings, pid).await {
            Ok(Some(p)) if p.user_id == Some(ctx.user_id) => Ok(pid),
            Ok(_) => Err(body_json(
                StatusCode::FORBIDDEN,
                json!({ "error": "Profile access denied" }),
            )),
            Err(e) => {
                tracing::error!("VideoPlaybackAPI: profile lookup failed for {}: {}", pid, e);
                Err(body_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "Internal server error" }),
                ))
            }
        },
        None => match settings_repo::get_active_profile(&state.settings, ctx.user_id).await {
            Ok(Some(p)) => Ok(p.id),
            Ok(None) => Err(body_json(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Authentication required" }),
            )),
            Err(e) => {
                tracing::error!("VideoPlaybackAPI: active profile lookup failed: {}", e);
                Err(body_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "Internal server error" }),
                ))
            }
        },
    }
}

fn java_double(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 9.0e15 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// `POST /api/video/playback/failure?profileId=` — client-side player failure dump.
pub async fn report_player_failure(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Query(q): Query<Q>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Value::Object(body_obj) = body else {
        return crate::http::err(StatusCode::BAD_REQUEST, "Failure report body required");
    };
    let mut profile_id = match crate::http::query_long(&q, "profileId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if profile_id.is_none()
        && let Some(raw) = body_obj.get("profileId").filter(|v| !v.is_null())
    {
        let text = match raw {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        match text.trim().parse::<i64>() {
            Ok(v) => profile_id = Some(v),
            Err(_) => {
                tracing::debug!(
                    "Player failure report carried a non-numeric profileId: {}",
                    text
                );
            }
        }
    }
    if let Some(pid) = profile_id {
        match jmedia_db::repo::find_profile_by_id(&state.settings, pid).await {
            Ok(Some(p)) if p.user_id == Some(ctx.user_id) => {}
            Ok(_) => {
                return body_json(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Profile access denied" }),
                );
            }
            Err(e) => {
                tracing::error!("Player failure: profile lookup failed for {}: {}", pid, e);
                return body_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "Internal server error" }),
                );
            }
        }
    }
    if body_obj.is_empty() {
        return crate::http::err(StatusCode::BAD_REQUEST, "Failure report body required");
    }
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    let stored = state
        .player_failures
        .record(
            &state,
            Some(&ctx.username),
            profile_id,
            &body_obj,
            Some(&client_ip),
            user_agent,
        )
        .await;
    crate::http::ok(json!({
        "id": stored.get("id").cloned().unwrap_or(Value::Null),
        "receivedAt": stored.get("receivedAt").cloned().unwrap_or(Value::Null),
    }))
}

/// `POST /api/video/playback/toggle?profileId=`
pub async fn toggle_play(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.toggle_play(pid).await {
        Ok(()) => body_json(
            StatusCode::OK,
            json!({ "success": true, "message": "Playback toggled" }),
        ),
        Err(_) => body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        ),
    }
}

/// `POST /api/video/playback/play/{videoId}?startTime=&profileId=`
pub async fn play_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(video_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let start_time = match crate::http::query_double(&q, "startTime") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.video_ctrl.select(pid, video_id, start_time).await {
        Ok(()) => {
            // Java fires an on-demand IntroDB fetch when an episode without intro
            // markers starts playing; fire-and-forget, never blocks the response.
            let state_cl = state.clone();
            tokio::spawn(async move {
                match video_repo::find_video(&state_cl.video_db, video_id).await {
                    Ok(Some(mut video)) => {
                        let is_episode = video
                            .video_type
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case("episode"));
                        if is_episode && crate::video_metadata::video_needs_intro_data(&video) {
                            tracing::info!(
                                "Triggering on-demand IntroDB fetch for video: {}",
                                video.title.as_deref().unwrap_or("")
                            );
                            if let Err(e) = crate::video_metadata::enrich_video_with_intro_data(
                                &state_cl, &mut video,
                            )
                            .await
                            {
                                tracing::warn!(
                                    "On-demand IntroDB enrichment failed for video {}: {}",
                                    video_id,
                                    e
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(
                        "On-demand IntroDB lookup failed for video {}: {}",
                        video_id,
                        e
                    ),
                }
            });
            body_json(
                StatusCode::OK,
                json!({ "success": true, "message": "Video playing" }),
            )
        }
        Err(_) => body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        ),
    }
}

/// `POST /api/video/playback/play?profileId=`
pub async fn play(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.resume_play(pid).await {
        Ok(true) => body_json(
            StatusCode::OK,
            json!({ "success": true, "message": "Resumed playback" }),
        ),
        Ok(false) => body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "No video selected" }),
        ),
        Err(_) => body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        ),
    }
}

/// `POST /api/video/playback/pause?profileId=`
pub async fn pause_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.video_ctrl.pause(pid).await {
        Ok(()) => body_json(
            StatusCode::OK,
            json!({ "success": true, "message": "Video paused" }),
        ),
        Err(_) => body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        ),
    }
}

/// `POST /api/video/playback/next?profileId=`
pub async fn next_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    if let Err(e) = state.video_ctrl.next(pid).await {
        tracing::error!("video next failed: {}", e);
        return body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        );
    }
    state
        .video_ctrl
        .broadcast_command(pid, "next", json!({}))
        .await;
    body_json(
        StatusCode::OK,
        json!({ "success": true, "message": "Next video" }),
    )
}

/// `POST /api/video/playback/previous?profileId=`
pub async fn previous_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    if let Err(e) = state.video_ctrl.previous(pid).await {
        tracing::error!("video previous failed: {}", e);
        return body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        );
    }
    state
        .video_ctrl
        .broadcast_command(pid, "previous", json!({}))
        .await;
    body_json(
        StatusCode::OK,
        json!({ "success": true, "message": "Previous video" }),
    )
}

/// `POST /api/video/playback/seek/{seconds}?profileId=`
pub async fn seek_to(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(seconds): Path<f64>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    if let Err(e) = state.video_ctrl.seek(pid, seconds).await {
        tracing::error!("video seek failed: {}", e);
        return body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        );
    }
    body_json(
        StatusCode::OK,
        json!({
            "success": true,
            "message": format!("Seeked to {} seconds", java_double(seconds)),
            "position": seconds,
        }),
    )
}

async fn apply_volume(state: &AppState, pid: i64, level: f64) -> Response {
    if level.is_nan() || level < 0.0 || level > 1.0 {
        return body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "Volume level must be between 0.0 and 1.0" }),
        );
    }
    if let Err(e) = state.video_ctrl.volume(pid, level).await {
        tracing::error!("video volume failed: {}", e);
        return body_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "success": false, "error": "Internal server error" }),
        );
    }
    body_json(
        StatusCode::OK,
        json!({
            "success": true,
            "message": format!("Volume set to {}%", java_double(level * 100.0)),
            "volume": level,
        }),
    )
}

/// `POST /api/video/playback/volume/{level}?profileId=`
pub async fn set_volume(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(level): Path<f64>,
    Query(q): Query<Q>,
) -> Response {
    let level = f64::from(level as f32);
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    apply_volume(&state, pid, level).await
}

/// `POST /api/video/playback/volume?level=&profileId=`
pub async fn set_volume_from_query(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let level = match crate::http::query_float(&q, "level") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(level) = level else {
        return body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "Volume level parameter required" }),
        );
    };
    apply_volume(&state, pid, level).await
}

/// `POST /api/video/playback/progress?videoId=&time=&playing=&profileId=`
pub async fn report_progress(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let seconds = match crate::http::query_double(&q, "time") {
        Ok(value) => value.unwrap_or(0.0),
        Err(resp) => return resp,
    };
    let playing = qbool(&q, "playing");
    if let Some(video_id) = video_id {
        // Only records when the video exists (mirrors `Video.findById`).
        if let Ok(Some(_)) = video_repo::find_video(&state.video_db, video_id).await
            && let Err(e) = state
                .video_ctrl
                .report_progress(pid, video_id, seconds, playing)
                .await
        {
            tracing::error!("video report_progress failed: {}", e);
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    }
    body_json(StatusCode::OK, json!({ "success": true }))
}

/// `GET /api/video/playback/current?profileId=`
pub async fn get_current_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match resolve_profile(&state, &ctx, &q).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let st = match state.video_ctrl.get_state(pid).await {
        Ok(st) => st,
        Err(_) => {
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    let Some(video_id) = st.get("currentVideoId").and_then(Value::as_i64) else {
        return body_json(
            StatusCode::OK,
            json!({ "success": true, "video": null, "message": "No current video" }),
        );
    };
    let video = video_repo::find_video(&state.video_db, video_id)
        .await
        .unwrap_or(None);
    let title = video
        .as_ref()
        .and_then(|v| v.title.clone())
        .unwrap_or_else(|| "Unknown".to_string());
    let series_title = video
        .as_ref()
        .and_then(|v| v.series_title.clone())
        .unwrap_or_default();
    let episode_title = match &video {
        Some(v) if v.is_episode() => v.episode_title.clone().unwrap_or_default(),
        _ => title.clone(),
    };
    let season_number = video.as_ref().and_then(|v| v.season_number);
    let duration = video
        .as_ref()
        .map(|v| v.duration as f64 / 1000.0)
        .unwrap_or(0.0);
    let current_time = st.get("currentTime").and_then(Value::as_f64).unwrap_or(0.0);
    let playing = st.get("playing").and_then(Value::as_bool).unwrap_or(false);
    let volume = st.get("volume").and_then(Value::as_f64).unwrap_or(1.0);
    body_json(
        StatusCode::OK,
        json!({
            "success": true,
            "video": {
                "id": video_id,
                "title": title,
                "seriesTitle": series_title,
                "episodeTitle": episode_title,
                "seasonNumber": season_number,
                "currentTime": current_time,
                "duration": duration,
                "playing": playing,
                "volume": volume,
            },
            "message": "Current video state retrieved",
        }),
    )
}

/// `POST /api/video/playback/audio-preference?videoId=&trackId=&language=`
pub async fn update_audio_preference(
    State(state): State<AppState>,
    Query(q): Query<Q>,
) -> Response {
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(video_id) = video_id else {
        return body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "videoId required" }),
        );
    };
    let track_id = match crate::http::query_long(&q, "trackId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let language = qstr(&q, "language");
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => Some(v),
        Ok(None) => None,
        Err(e) => {
            tracing::error!(
                "Audio preference lookup failed for video {}: {}",
                video_id,
                e
            );
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    if let Some(video) = video {
        let mut tx = match state.video_db.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!(
                    "Audio preference transaction begin failed for video {}: {}",
                    video_id,
                    e
                );
                return body_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "success": false, "error": "Internal server error" }),
                );
            }
        };
        // Java assigns `video.defaultAudioTrackId = trackId` (including null to
        // clear a row override) and only touches preferredAudioLanguage when a
        // language was supplied.
        let update = sqlx::query(
            "UPDATE video SET default_audio_track_id = ?2, \
             preferred_audio_language = COALESCE(?3, preferred_audio_language) WHERE id = ?1",
        )
        .bind(video_id)
        .bind(track_id)
        .bind(&language)
        .execute(&mut *tx)
        .await;
        let outcome = match update {
            Ok(_) => {
                if let Some(lang) = language.as_deref() {
                    if video.is_episode()
                        && let Some(series_title) = video.series_title.as_deref()
                    {
                        sqlx::query(
                            "UPDATE video SET preferred_audio_language = ?1, default_audio_track_id = NULL \
                             WHERE series_title = ?2 AND LOWER(type) = 'episode' AND id <> ?3",
                        )
                        .bind(lang)
                        .bind(series_title)
                        .bind(video_id)
                        .execute(&mut *tx)
                        .await
                        .map(|r| tracing::debug!(
                            "Propagated preferred audio language {} to {} other episode(s) of {}",
                            lang,
                            r.rows_affected(),
                            series_title
                        ))
                    } else {
                        Ok(())
                    }
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(e),
        };
        if let Err(e) = outcome {
            tracing::error!(
                "audio preference update failed for video {}: {}",
                video_id,
                e
            );
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
        if let Err(e) = tx.commit().await {
            tracing::error!(
                "Audio preference commit failed for video {}: {}",
                video_id,
                e
            );
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    }
    body_json(
        StatusCode::OK,
        json!({ "success": true, "message": "Audio preference updated" }),
    )
}

/// `GET /api/video/playback/next/{videoId}`
pub async fn get_next_episode(
    State(state): State<AppState>,
    Path(video_id): Path<i64>,
) -> Response {
    let fallback = json!({ "nextVideoId": null });
    let Ok(Some(current)) = video_repo::find_video(&state.video_db, video_id).await else {
        return body_json(StatusCode::OK, fallback);
    };
    let (Some(series_title), Some(episode_number)) =
        (current.series_title.as_deref(), current.episode_number)
    else {
        return body_json(StatusCode::OK, fallback);
    };
    let mut next = video_repo::find_next_episode_same_season(
        &state.video_db,
        series_title,
        current.season_number,
        episode_number,
    )
    .await
    .ok()
    .flatten();
    if next.is_none()
        && let Some(season) = current.season_number
    {
        next = video_repo::find_next_episode_next_season(&state.video_db, series_title, season)
            .await
            .ok()
            .flatten();
    }
    body_json(StatusCode::OK, json!({ "nextVideoId": next.map(|v| v.id) }))
}

/// `GET /api/video/playback/previous/{videoId}`
pub async fn get_previous_episode(
    State(state): State<AppState>,
    Path(video_id): Path<i64>,
) -> Response {
    let fallback = json!({ "previousVideoId": null });
    let Ok(Some(current)) = video_repo::find_video(&state.video_db, video_id).await else {
        return body_json(StatusCode::OK, fallback);
    };
    let (Some(series_title), Some(episode_number)) =
        (current.series_title.as_deref(), current.episode_number)
    else {
        return body_json(StatusCode::OK, fallback);
    };
    let mut prev = video_repo::find_prev_episode_same_season(
        &state.video_db,
        series_title,
        current.season_number,
        episode_number,
    )
    .await
    .ok()
    .flatten();
    if prev.is_none()
        && let Some(season) = current.season_number
        && season > 1
    {
        prev = video_repo::find_prev_episode_prev_season(&state.video_db, series_title, season)
            .await
            .ok()
            .flatten();
    }
    body_json(
        StatusCode::OK,
        json!({ "previousVideoId": prev.map(|v| v.id) }),
    )
}

async fn command_profile(state: &AppState, ctx: &AuthContext) -> Option<i64> {
    settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.id)
}

/// `POST /api/video/playback/select-subtitle?videoId=` (body JSON: `{index, id?}`)
pub async fn select_subtitle(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
    body: Bytes,
) -> Response {
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(video_id) = video_id else {
        return body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "videoId required" }),
        );
    };
    match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return body_json(
                StatusCode::NOT_FOUND,
                json!({ "success": false, "error": "Video not found" }),
            );
        }
        Err(_) => {
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    }
    // Java uses `readTree(body)` directly: invalid/empty JSON throws and the
    // catch returns a 500 JSON error instead of accepting a default index.
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("select-subtitle invalid JSON body: {}", e);
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    let index = parsed.get("index").and_then(jackson_as_i64).unwrap_or(-1);
    let mut payload = Map::new();
    payload.insert("index".to_string(), json!(index));
    if let Some(id) = parsed.get("id").filter(|v| !v.is_null()) {
        let id_str = match id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        payload.insert("id".to_string(), json!(id_str));
    }
    if let Some(pid) = command_profile(&state, &ctx).await {
        state
            .video_ctrl
            .broadcast_command(pid, "select-subtitle", Value::Object(payload))
            .await;
    }
    body_json(StatusCode::OK, json!({ "success": true }))
}

/// `POST /api/video/playback/select-audio?videoId=` (body JSON: `{index}`)
pub async fn select_audio(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
    body: Bytes,
) -> Response {
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(video_id) = video_id else {
        return body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "videoId required" }),
        );
    };
    match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return body_json(
                StatusCode::NOT_FOUND,
                json!({ "success": false, "error": "Video not found" }),
            );
        }
        Err(_) => {
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("select-audio invalid JSON body: {}", e);
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    let index = parsed.get("index").and_then(jackson_as_i64).unwrap_or(0);
    if let Some(pid) = command_profile(&state, &ctx).await {
        state
            .video_ctrl
            .broadcast_command(pid, "select-audio", json!({ "index": index }))
            .await;
    }
    body_json(StatusCode::OK, json!({ "success": true }))
}

/// `POST /api/video/playback/set-subtitle-offset` (body JSON: `{offset}`)
pub async fn set_subtitle_offset(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if crate::http::require_content_type(&headers, "application/json").is_err() {
        tracing::warn!("set-subtitle-offset rejected: Content-Type must be application/json");
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("set-subtitle-offset invalid JSON body: {}", e);
            return body_json(
                StatusCode::BAD_REQUEST,
                json!({ "success": false, "error": "Invalid JSON body" }),
            );
        }
    };
    let raw_offset = match parsed.get("offset") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(offset) = raw_offset.filter(|v| v.is_finite()) else {
        tracing::warn!("set-subtitle-offset rejected: missing or non-finite offset");
        return body_json(
            StatusCode::BAD_REQUEST,
            json!({ "success": false, "error": "offset required" }),
        );
    };
    let offset = (offset.clamp(-5.0, 5.0) * 10.0).round() / 10.0;
    if let Some(pid) = command_profile(&state, &ctx).await {
        state
            .video_ctrl
            .broadcast_command(pid, "set-subtitle-offset", json!({ "offset": offset }))
            .await;
    }
    body_json(StatusCode::OK, json!({ "success": true, "offset": offset }))
}

/// `GET /api/video/playback/subtitle-tracks?videoId=`
pub async fn get_subtitle_tracks(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(video_id) = video_id else {
        return body_json(
            StatusCode::OK,
            json!({ "tracks": [], "activeTrackId": null }),
        );
    };
    let tracks = match video_repo::list_subtitle_tracks(&state.video_db, video_id).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("subtitle tracks lookup failed for {}: {}", video_id, e);
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    let mut active_track_id: Option<i64> = None;
    let mut out = Vec::new();
    for track in tracks.iter().filter(|t| t.is_active) {
        if track.is_default && active_track_id.is_none() {
            active_track_id = Some(track.id);
        }
        out.push(json!({
            "id": track.id,
            "languageCode": track.language_code.clone().unwrap_or_default(),
            "languageName": track.language_name.clone().unwrap_or_default(),
            "displayName": track.display_name.clone().unwrap_or_default(),
            "isForced": track.is_forced,
            "isSDH": track.is_sdh,
            "isDefault": track.is_default,
            "trackIndex": track.track_index,
        }));
    }
    body_json(
        StatusCode::OK,
        json!({ "tracks": out, "activeTrackId": active_track_id }),
    )
}

/// `GET /api/video/playback/audio-tracks?videoId=`
pub async fn get_audio_tracks(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(video_id) = video_id else {
        return body_json(
            StatusCode::OK,
            json!({ "activeTrackId": null, "tracks": [] }),
        );
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("audio tracks video lookup failed for {}: {}", video_id, e);
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    let tracks = match video_repo::list_audio_tracks(&state.video_db, video_id).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("audio tracks lookup failed for {}: {}", video_id, e);
            return body_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "success": false, "error": "Internal server error" }),
            );
        }
    };
    let active: Vec<_> = tracks.into_iter().filter(|t| t.is_active).collect();
    let mut out = Vec::new();
    for track in &active {
        out.push(json!({
            "id": track.id,
            "languageCode": track.language_code.clone().unwrap_or_default(),
            "languageName": track.language_name.clone().unwrap_or_default(),
            "displayName": track.display_name.clone().unwrap_or_default(),
            "isDefault": track.is_default,
            "trackIndex": track.track_index,
        }));
    }
    let mut active_track_id: Option<i64> = video
        .as_ref()
        .and_then(|v| v.default_audio_track_id)
        .filter(|id| active.iter().any(|t| t.id == *id));
    if active_track_id.is_none() {
        let pref = video
            .as_ref()
            .and_then(|v| v.preferred_audio_language.as_deref())
            .filter(|l| !l.trim().is_empty())
            .unwrap_or("eng");
        active_track_id = crate::audio_preferences::select_best_audio_track(&active, Some(pref))
            .map(|track| track.id);
    }
    body_json(
        StatusCode::OK,
        json!({ "activeTrackId": active_track_id, "tracks": out }),
    )
}
