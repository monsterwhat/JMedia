//! `/api/profiles` endpoints — port of `API/Rest/ProfileAPI.java`.
//!
//! Unlike most of the API these endpoints return bare JSON (no `{success,data,error}`
//! envelope) and plain-text error bodies, matching the Java resource.

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_core::dto::{ProfileRequest, ProfileUpdateRequest};
use jmedia_db::repo::{self, ProfileRow};
use jmedia_db::settings_repo;

use crate::AppState;
use crate::http::{ok, raw_json, text};
use crate::middleware::AuthContext;

fn unauthorized() -> Response {
    text(StatusCode::UNAUTHORIZED, "Authentication required.")
}

/// `GET /api/profiles`
pub async fn get_all_profiles(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    match repo::list_profiles_by_user(&state.settings, ctx.user_id).await {
        Ok(rows) => raw_json(rows.iter().map(ProfileRow::to_json).collect::<Vec<_>>()),
        Err(e) => {
            tracing::error!("list profiles failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load profiles.",
            )
        }
    }
}

/// `GET /api/profiles/current`
pub async fn get_current_profile(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    match settings_repo::get_active_profile(&state.settings, ctx.user_id).await {
        Ok(Some(p)) => raw_json(p.to_json()),
        Ok(None) => text(StatusCode::NOT_FOUND, "Profile not found."),
        Err(e) => {
            tracing::error!("current profile failed: {}", e);
            text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load profile.")
        }
    }
}

/// `GET /api/profiles/{id}`
pub async fn get_profile(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    match load_owned_profile(&state, &ctx, id).await {
        Ok(p) => raw_json(p.to_json()),
        Err(resp) => resp,
    }
}

async fn load_owned_profile(
    state: &AppState,
    ctx: &AuthContext,
    id: i64,
) -> Result<ProfileRow, Response> {
    let profile = match repo::find_profile_by_id(&state.settings, id).await {
        Ok(Some(p)) => p,
        Ok(None) => return Err(text(StatusCode::NOT_FOUND, "Profile not found.")),
        Err(e) => {
            tracing::error!("profile lookup failed: {}", e);
            return Err(text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load profile.",
            ));
        }
    };
    if profile.user_id.is_some_and(|uid| uid != ctx.user_id) {
        return Err(text(
            StatusCode::FORBIDDEN,
            "Profile does not belong to current user.",
        ));
    }
    Ok(profile)
}

/// `POST /api/profiles`
pub async fn create_profile(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(request): Json<ProfileRequest>,
) -> Response {
    let name = request.name.unwrap_or_default();
    let name = name.trim();
    if name.is_empty() {
        return text(StatusCode::BAD_REQUEST, "Profile name cannot be empty.");
    }
    match repo::find_profile_by_name_and_user(&state.settings, name, ctx.user_id).await {
        Ok(Some(_)) => {
            return text(
                StatusCode::CONFLICT,
                format!("Profile with name {name} already exists."),
            );
        }
        Err(e) => {
            tracing::error!("create profile lookup failed: {}", e);
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create profile.",
            );
        }
        Ok(None) => {}
    }
    match repo::create_profile(&state.settings, name, ctx.user_id, false).await {
        Ok(id) => match repo::find_profile_by_id(&state.settings, id).await {
            Ok(Some(p)) => raw_json(p.to_json()),
            _ => text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create profile.",
            ),
        },
        Err(e) => {
            tracing::error!("create profile failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create profile.",
            )
        }
    }
}

/// `POST /api/profiles/switch/{id}`
pub async fn switch_profile(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let profile = match load_owned_profile(&state, &ctx, id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(e) = settings_repo::set_active_profile(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
        ctx.user_id,
        profile.id,
    )
    .await
    {
        tracing::error!("set active profile failed: {}", e);
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to switch profile.",
        );
    }
    raw_json(profile.to_json())
}

/// `PUT /api/profiles/{id}` — only the profile name can be updated.
pub async fn update_profile(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
    Json(updated): Json<ProfileUpdateRequest>,
) -> Response {
    let profile = match load_owned_profile(&state, &ctx, id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if profile.is_main_profile {
        return text(
            StatusCode::FORBIDDEN,
            "Cannot update the main profile name.",
        );
    }
    let new_name = match updated
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => {
            match repo::find_profile_by_name_and_user(&state.settings, name, ctx.user_id).await {
                Ok(Some(existing)) if existing.id != id => {
                    return text(StatusCode::CONFLICT, "Profile with name already exists.");
                }
                Err(e) => {
                    tracing::error!("rename profile lookup failed: {}", e);
                    return text(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to update profile.",
                    );
                }
                _ => {}
            }
            name.to_string()
        }
        None => profile.name.clone(),
    };
    if new_name != profile.name
        && let Err(e) = repo::rename_profile(&state.settings, profile.id, &new_name).await
    {
        tracing::error!("rename profile failed: {}", e);
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update profile.",
        );
    }
    match repo::find_profile_by_id(&state.settings, id).await {
        Ok(Some(saved)) => raw_json(saved.to_json()),
        Ok(None) => text(StatusCode::NOT_FOUND, "Profile not found."),
        Err(e) => {
            tracing::error!("reload profile failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update profile.",
            )
        }
    }
}

/// `DELETE /api/profiles/{id}`
pub async fn delete_profile(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    let profile = match load_owned_profile(&state, &ctx, id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if profile.is_main_profile {
        return text(StatusCode::FORBIDDEN, "Cannot delete the main profile.");
    }
    // ProfileMusicDataService.reassignProfileData: move playlists/history to another
    // profile of the same user (normally the main profile), drop the old state.
    if let Ok(profiles) = repo::list_profiles_by_user(&state.settings, ctx.user_id).await
        && let Some(other) = profiles.into_iter().find(|p| p.id != profile.id)
        && let Err(e) =
            jmedia_db::playback_repo::reassign_profile_data(&state.music_db, profile.id, other.id)
                .await
    {
        tracing::error!(
            "delete profile {}: music data reassignment failed: {}",
            profile.id,
            e
        );
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete profile.",
        );
    }
    match repo::delete_profile(&state.settings, profile.id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => text(StatusCode::NOT_FOUND, "Profile not found."),
        Err(e) => {
            tracing::error!("delete profile failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to delete profile.",
            )
        }
    }
}

/// `POST /api/profiles/hidden-playlists/{playlistId}`
pub async fn hide_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(playlist_id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let Ok(Some(profile)) = settings_repo::get_active_profile(&state.settings, ctx.user_id).await
    else {
        return text(StatusCode::NOT_FOUND, "Profile not found.");
    };
    match jmedia_db::music_repo::find_playlist(&state.music_db, playlist_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return text(StatusCode::NOT_FOUND, "Playlist not found."),
        Err(e) => {
            tracing::error!("hide playlist lookup failed for {}: {}", playlist_id, e);
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to hide playlist.",
            );
        }
    }
    match repo::set_playlist_hidden(&state.settings, profile.id, playlist_id, true).await {
        Ok(true) => ok("Playlist hidden"),
        Ok(false) => text(StatusCode::NOT_FOUND, "Profile not found."),
        Err(e) => {
            tracing::error!("hide playlist failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to hide playlist.",
            )
        }
    }
}

/// `DELETE /api/profiles/hidden-playlists/{playlistId}`
pub async fn unhide_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(playlist_id): Path<i64>,
) -> Response {
    let Ok(Some(profile)) = settings_repo::get_active_profile(&state.settings, ctx.user_id).await
    else {
        return text(StatusCode::NOT_FOUND, "Profile not found.");
    };
    match repo::set_playlist_hidden(&state.settings, profile.id, playlist_id, false).await {
        Ok(true) => ok("Playlist unhidden"),
        Ok(false) => text(StatusCode::NOT_FOUND, "Profile not found."),
        Err(e) => {
            tracing::error!("unhide playlist failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to unhide playlist.",
            )
        }
    }
}

/// `GET /api/profiles/hidden-playlists`
pub async fn get_hidden_playlists(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    match settings_repo::get_active_profile(&state.settings, ctx.user_id).await {
        Ok(Some(profile)) => raw_json(profile.hidden_ids()),
        Ok(None) => text(StatusCode::NOT_FOUND, "Profile not found."),
        Err(e) => {
            tracing::error!("hidden playlists failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load hidden playlists.",
            )
        }
    }
}

#[allow(dead_code)]
fn _unused_unauthorized() -> Response {
    unauthorized()
}
