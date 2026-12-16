//! `/api/music/playback/*` endpoints — port of `API/Rest/PlaybackAPI.java`.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_core::playback::{DjSettings, RepeatMode, ShuffleMode};
use jmedia_db::settings_repo;
use serde::de::DeserializeOwned;

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

/// Resolve the caller's active profile (`SettingsService.getActiveProfileFromHeaders`).
/// Missing profile answers a bare 401 like the Java resource.
pub(crate) async fn active_profile_id(
    state: &AppState,
    ctx: &AuthContext,
) -> Result<i64, Response> {
    match settings_repo::get_active_profile(&state.settings, ctx.user_id).await {
        Ok(Some(p)) => {
            crate::listening_presence::mark_http_activity(p.id);
            Ok(p.id)
        }
        Ok(None) => Err(StatusCode::UNAUTHORIZED.into_response()),
        Err(e) => {
            tracing::error!(
                "Active profile lookup failed for user {}: {}",
                ctx.user_id,
                e
            );
            Err(err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve active profile",
            ))
        }
    }
}

/// Map a controller error to a JSON error response (404 for not-found messages).
pub(crate) fn controller_error(message: String) -> Response {
    if message.contains("not found") || message.contains("Not found") {
        err(StatusCode::NOT_FOUND, message)
    } else {
        err(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

/// Parse an optional JSON request body regardless of the request Content-Type.
pub(crate) fn parse_optional_json<T: DeserializeOwned>(body: &Bytes) -> Option<T> {
    if body.is_empty() {
        return None;
    }
    match serde_json::from_slice::<T>(body) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::debug!("Optional JSON body ignored (parse error): {}", e);
            None
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct PlaybackNextRequest {
    #[serde(rename = "endedSongId")]
    pub ended_song_id: Option<i64>,
}

/// `GET /api/music/playback/current/{profileId}`
pub async fn get_current_song(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.get_current_song(pid).await {
        Ok(v) => ok(v),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/playback/previousSong/{profileId}`
pub async fn get_previous_song(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.get_previous_song(pid).await {
        Ok(v) => ok(v),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/playback/nextSong/{profileId}`
pub async fn get_next_song(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.get_next_song(pid).await {
        Ok(v) => ok(v),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/playback/state/{profileId}`
pub async fn get_state(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.get_state(pid).await {
        Ok(v) => ok(v),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/toggle/{profileId}`
pub async fn toggle_play(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.toggle(pid).await {
        Ok(()) => ok("Playback toggled"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/play/{profileId}`
pub async fn play(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.play(pid).await {
        Ok(()) => ok("Playback started"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/pause/{profileId}`
pub async fn pause(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.pause(pid).await {
        Ok(()) => ok("Playback paused"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/next/{profileId}`
pub async fn next(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    body: Bytes,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let ended_song_id =
        parse_optional_json::<PlaybackNextRequest>(&body).and_then(|r| r.ended_song_id);
    match state.music.next(pid, ended_song_id).await {
        Ok(()) => ok("Skipped to next song"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/previous/{profileId}`
pub async fn previous(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.previous(pid).await {
        Ok(()) => ok("Skipped to previous song"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/transition-started/{profileId}`
pub async fn transition_started(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.transition_started(pid).await {
        Ok(()) => ok("Transition started acknowledged"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/select/{profileId}/{id}`
pub async fn select(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.select(pid, song_id).await {
        Ok(()) => ok("Song selected"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/shuffle/{profileId}`
pub async fn toggle_shuffle(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.shuffle(pid).await {
        Ok(()) => ok("Shuffle toggled"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/shuffle-set/{profileId}/{mode}`
pub async fn set_shuffle(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, mode)): Path<(i64, String)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let Some(shuffle_mode) = ShuffleMode::parse(&mode) else {
        return err(
            StatusCode::BAD_REQUEST,
            format!("Invalid shuffle mode: {mode}"),
        );
    };
    match state.music.shuffle_set(pid, shuffle_mode).await {
        Ok(()) => ok(format!("Shuffle mode set to {}", shuffle_mode.as_str())),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/repeat-set/{profileId}/{mode}`
pub async fn set_repeat(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, mode)): Path<(i64, String)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let Some(repeat_mode) = RepeatMode::parse(&mode) else {
        return err(
            StatusCode::BAD_REQUEST,
            format!("Invalid repeat mode: {mode}"),
        );
    };
    match state.music.repeat_set(pid, repeat_mode).await {
        Ok(()) => ok(format!("Repeat mode set to {}", repeat_mode.as_str())),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/dj-mode/{profileId}`
pub async fn toggle_dj_mode(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.dj_toggle(pid).await {
        Ok(()) => ok("DJ Mode toggled"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/dj-mode-set/{profileId}/{active}`
pub async fn set_dj_mode(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, active)): Path<(i64, bool)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.dj_set(pid, active).await {
        Ok(()) => ok(format!("DJ Mode set to {active}")),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/playback/dj-settings/{profileId}`
pub async fn get_dj_settings(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.dj_settings_get(pid).await {
        Ok(dto) => ok(dto),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/dj-settings/{profileId}`
pub async fn save_dj_settings(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    body: Bytes,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let Some(dto) = parse_optional_json::<DjSettings>(&body) else {
        return ok("DJ Mode settings updated");
    };
    match state.music.dj_settings_save(pid, dto).await {
        Ok(()) => ok("DJ Mode settings updated"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/repeat/{profileId}`
pub async fn toggle_repeat(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.repeat(pid).await {
        Ok(()) => ok("Repeat toggled"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/volume/{profileId}/{level}`
pub async fn set_volume(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, level)): Path<(i64, f64)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.volume(pid, level).await {
        Ok(()) => ok("Volume changed"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/position/{profileId}/{seconds}`
pub async fn set_position(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, seconds)): Path<(i64, f64)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.position(pid, seconds).await {
        Ok(()) => ok("Position changed"),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/playback/crossfade/{profileId}`
pub async fn get_crossfade(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.crossfade_get(pid).await {
        Ok(seconds) => ok(seconds),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/crossfade/{profileId}/{seconds}`
pub async fn set_crossfade(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, seconds)): Path<(i64, i32)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.crossfade_set(pid, seconds).await {
        Ok(()) => ok(format!("Crossfade set to {seconds} seconds")),
        Err(e) => controller_error(e),
    }
}
