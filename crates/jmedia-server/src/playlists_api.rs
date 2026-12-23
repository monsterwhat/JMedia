//! `/api/music/playlists/*` endpoints — port of `API/Rest/MusicPlaylistApi.java`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use jmedia_db::music_repo::{self, PlaylistRow};
use jmedia_db::repo::{self, ProfileRow};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CreatePlaylistRequest {
    pub name: Option<String>,
    #[serde(rename = "profileId")]
    pub profile_id: Option<i64>,
    pub description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct UpdatePlaylistRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct BulkAddRequest {
    #[serde(rename = "songIds", default)]
    pub song_ids: Option<Vec<Option<i64>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextPlaylistRequest {
    pub playlist_name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub text_lines: Option<Vec<Option<String>>>,
}

async fn active_profile(
    state: &AppState,
    ctx: &AuthContext,
) -> Result<Option<ProfileRow>, Response> {
    let profile =
        match jmedia_db::settings_repo::get_active_profile(&state.settings, ctx.user_id).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(
                    "Active profile lookup failed for user {}: {}",
                    ctx.user_id,
                    e
                );
                return Err(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to resolve active profile",
                ));
            }
        };
    Ok(profile)
}

async fn can_use_profile(state: &AppState, ctx: &AuthContext, profile_id: i64) -> bool {
    if ctx.is_admin {
        return true;
    }
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(p)) => p.user_id == Some(ctx.user_id),
        _ => false,
    }
}

/// Find a playlist visible to the active profile (hidden playlists answer None).
async fn find_visible_playlist(
    state: &AppState,
    profile: Option<&ProfileRow>,
    id: i64,
) -> Result<Option<PlaylistRow>, sqlx::Error> {
    if let Some(p) = profile
        && p.hidden_ids().contains(&id)
    {
        return Ok(None);
    }
    music_repo::find_playlist(&state.music_db, id).await
}

fn playlist_json(p: &PlaylistRow) -> Value {
    p.to_json(None)
}

/// `GET /api/music/playlists/{profileId}` — playlists for a profile (own + global, minus hidden).
pub async fn list_playlists(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
) -> Response {
    let profile = match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return ok(Vec::<Value>::new()),
        Err(e) => {
            tracing::error!(
                "Playlist list: profile lookup failed for {}: {}",
                profile_id,
                e
            );
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Error fetching playlists",
            );
        }
    };
    match music_repo::list_playlists_for_profile(&state.music_db, profile.id, &profile.hidden_ids())
        .await
    {
        Ok(rows) => ok(rows.iter().map(playlist_json).collect::<Vec<_>>()),
        Err(e) => {
            tracing::error!("Error fetching playlists: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error fetching playlists: {e}"),
            )
        }
    }
}

/// `POST /api/music/playlists/` (and `/api/music/playlists`)
pub async fn create_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let request: Option<CreatePlaylistRequest> =
        match crate::playback_api::parse_optional_json::<CreatePlaylistRequest>(&body) {
            Ok(value) => value,
            Err(resp) => return resp,
        };
    let Some(request) = request else {
        return err(StatusCode::BAD_REQUEST, "Name required");
    };
    let Some(name) = request
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        return err(StatusCode::BAD_REQUEST, "Name required");
    };
    if let Some(profile_id) = request.profile_id {
        if !can_use_profile(&state, &ctx, profile_id).await {
            tracing::warn!(
                "Refused playlist creation into profile {} for a different account",
                profile_id
            );
            return err(StatusCode::FORBIDDEN, "Profile access denied");
        }
        match repo::find_profile_by_id(&state.settings, profile_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return err(StatusCode::NOT_FOUND, "Profile not found"),
            Err(e) => {
                tracing::error!("create playlist: profile lookup failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Error creating playlist");
            }
        }
    }
    // PlaylistService.save (new playlist): profile = active profile, always global.
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let active_id = active.map(|p| p.id);
    match music_repo::create_playlist(
        &state.music_db,
        name,
        request.description.as_deref(),
        None,
        active_id,
        true,
    )
    .await
    {
        Ok(row) => (
            StatusCode::CREATED,
            Json(jmedia_core::api::ApiResponse::success(playlist_json(&row))),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("Error creating playlist: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error creating playlist: {e}"),
            )
        }
    }
}

/// `PUT /api/music/playlists/{id}`
pub async fn update_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let existing = match find_visible_playlist(&state, active.as_ref(), id).await {
        Ok(Some(p)) => p,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error updating playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error updating playlist: {e}"),
            );
        }
    };
    let request: Option<UpdatePlaylistRequest> =
        match crate::playback_api::parse_optional_json::<UpdatePlaylistRequest>(&body) {
            Ok(value) => value,
            Err(resp) => return resp,
        };
    let mut name = existing.name.clone();
    let mut description = existing.description.clone();
    if let Some(req) = request {
        if let Some(n) = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            name = Some(n.to_string());
        }
        if let Some(d) = req.description {
            description = Some(d);
        }
    }
    let is_main = active.as_ref().map(|p| p.is_main_profile).unwrap_or(false);
    let allowed = is_main
        || active
            .as_ref()
            .map(|p| existing.profile_id == Some(p.id))
            .unwrap_or(false)
        || existing.is_global;
    if allowed
        && let Err(e) = music_repo::update_playlist(
            &state.music_db,
            id,
            name.as_deref(),
            description.as_deref(),
            existing.is_global,
        )
        .await
    {
        tracing::error!("Error updating playlist: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Error updating playlist: {e}"),
        );
    }
    let mut updated = existing;
    updated.name = name;
    updated.description = description;
    ok(playlist_json(&updated))
}

/// `DELETE /api/music/playlists/{id}`
pub async fn delete_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let playlist = match find_visible_playlist(&state, active.as_ref(), id).await {
        Ok(Some(p)) => p,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error deleting playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error deleting playlist: {e}"),
            );
        }
    };
    // Remove the playlist from every profile's hidden list.
    if let Ok(all_profiles) = repo::list_all_profiles(&state.settings).await {
        for p in all_profiles {
            if p.hidden_ids().contains(&id)
                && let Err(e) = repo::set_playlist_hidden(&state.settings, p.id, id, false).await
            {
                tracing::warn!(
                    "Failed to unhide playlist {} for profile {}: {}",
                    id,
                    p.id,
                    e
                );
            }
        }
    }
    let is_main = active.as_ref().map(|p| p.is_main_profile).unwrap_or(false);
    let owned_non_global = active
        .as_ref()
        .map(|p| playlist.profile_id == Some(p.id) && !playlist.is_global)
        .unwrap_or(false);
    if is_main || owned_non_global {
        if let Err(e) = music_repo::delete_playlist_row(&state.music_db, id).await {
            tracing::error!("Error deleting playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error deleting playlist: {e}"),
            );
        }
    } else {
        tracing::warn!(
            "Playlist {} not deleted: profile {:?} is neither owner nor main profile (global={})",
            playlist.id,
            playlist.profile_id,
            playlist.is_global
        );
    }
    let mut resp = ok("deleted");
    if let Ok(v) = axum::http::HeaderValue::from_str("delete-playlist") {
        resp.headers_mut().insert("HX-Trigger", v);
    }
    resp
}

async fn add_song_impl(
    state: AppState,
    ctx: AuthContext,
    playlist_id: i64,
    song_id: i64,
) -> Response {
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let playlist = match find_visible_playlist(&state, active.as_ref(), playlist_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error adding song to playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error adding song to playlist: {e}"),
            );
        }
    };
    let song_exists = match music_repo::find_song(&state.music_db, song_id).await {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(e) => {
            tracing::error!("Error adding song to playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error adding song to playlist: {e}"),
            );
        }
    };
    if !song_exists {
        return err(StatusCode::NOT_FOUND, "Song not found");
    }
    if let Err(e) = music_repo::add_song_to_playlist(&state.music_db, playlist_id, song_id).await {
        tracing::error!("Error adding song to playlist: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Error adding song to playlist: {e}"),
        );
    }
    ok(playlist_json(&playlist))
}

/// `POST /api/music/playlists/add/{playlistId}/{songId}`
pub async fn add_song_to_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((playlist_id, song_id)): Path<(i64, i64)>,
) -> Response {
    add_song_impl(state, ctx, playlist_id, song_id).await
}

/// `POST /api/music/playlists/{playlistId}/songs/{songId}`
pub async fn add_song_to_playlist_by_path(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((playlist_id, song_id)): Path<(i64, i64)>,
) -> Response {
    add_song_impl(state, ctx, playlist_id, song_id).await
}

/// `GET /api/music/playlists/{playlistId}/song-ids` (bare JSON, not the envelope)
pub async fn get_playlist_song_ids(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(playlist_id): Path<i64>,
) -> Response {
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match find_visible_playlist(&state, active.as_ref(), playlist_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error loading playlist song ids: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error loading playlist songs: {e}"),
            );
        }
    }
    match music_repo::playlist_song_ids(&state.music_db, playlist_id).await {
        Ok(ids) => {
            let count = ids.len();
            crate::http::raw_json(json!({ "songIds": ids, "count": count }))
        }
        Err(e) => {
            tracing::error!("Error loading playlist song ids: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error loading playlist songs: {e}"),
            )
        }
    }
}

/// `POST /api/music/playlists/{playlistId}/songs/bulk`
pub async fn add_songs_bulk(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(playlist_id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let playlist = match find_visible_playlist(&state, active.as_ref(), playlist_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error adding songs to playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error adding songs to playlist: {e}"),
            );
        }
    };
    let _ = playlist;
    let request: Option<BulkAddRequest> =
        match crate::playback_api::parse_optional_json::<BulkAddRequest>(&body) {
            Ok(value) => value,
            Err(resp) => return resp,
        };
    let raw = request.and_then(|r| r.song_ids).unwrap_or_default();
    if raw.is_empty() {
        return err(StatusCode::BAD_REQUEST, "songIds is required");
    }
    let mut seen: Vec<i64> = Vec::new();
    let mut found: Vec<i64> = Vec::new();
    for id in raw.into_iter().flatten() {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if let Ok(Some(_)) = music_repo::find_song(&state.music_db, id).await {
            found.push(id);
        }
    }
    if found.is_empty() {
        return err(StatusCode::BAD_REQUEST, "songIds is required");
    }
    for id in &found {
        if let Err(e) = music_repo::add_song_to_playlist(&state.music_db, playlist_id, *id).await {
            tracing::error!("Error adding songs to playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error adding songs to playlist: {e}"),
            );
        }
    }
    ok(format!("Added {} songs to playlist", found.len()))
}

/// `DELETE /api/music/playlists/{playlistId}/songs/{songId}`
pub async fn remove_song_from_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((playlist_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match find_visible_playlist(&state, active.as_ref(), playlist_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error removing song from playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error removing song from playlist: {e}"),
            );
        }
    }
    match music_repo::remove_song_from_playlist(&state.music_db, playlist_id, song_id).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => {
            tracing::error!("Error removing song from playlist: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error removing song from playlist: {e}"),
            )
        }
    }
}

/// `POST /api/music/playlists/{playlistId}/songs/{songId}/toggle/{profileId}`
pub async fn toggle_song_in_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((playlist_id, song_id, _profile_id)): Path<(i64, i64, i64)>,
) -> Response {
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match find_visible_playlist(&state, active.as_ref(), playlist_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error toggling song in playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error toggling song in playlist: {e}"),
            );
        }
    }
    match music_repo::find_song(&state.music_db, song_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Song not found"),
        Err(e) => {
            tracing::error!("Error toggling song in playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error toggling song in playlist: {e}"),
            );
        }
    }
    let contains = music_repo::playlist_contains_song(&state.music_db, playlist_id, song_id)
        .await
        .unwrap_or(false);
    let result = if contains {
        music_repo::remove_song_from_playlist(&state.music_db, playlist_id, song_id).await
    } else {
        music_repo::add_song_to_playlist(&state.music_db, playlist_id, song_id)
            .await
            .map(|_| ())
    };
    match result {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => {
            tracing::error!("Error toggling song in playlist: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error toggling song in playlist: {e}"),
            )
        }
    }
}

/// `POST /api/music/playlists/{playlistId}/toggle-shared`
pub async fn toggle_playlist_shared(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(playlist_id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let request: Option<Value> = match crate::playback_api::parse_optional_json::<Value>(&body) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let playlist = match find_visible_playlist(&state, active.as_ref(), playlist_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => {
            tracing::error!("Error updating playlist: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error updating playlist: {e}"),
            );
        }
    };
    let Some(is_shared) = request
        .as_ref()
        .and_then(|r| r.get("isShared"))
        .and_then(Value::as_bool)
    else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Error updating playlist: isShared is required",
        );
    };
    let is_main = active.as_ref().map(|p| p.is_main_profile).unwrap_or(false);
    let allowed = is_main
        || active
            .as_ref()
            .map(|p| playlist.profile_id == Some(p.id))
            .unwrap_or(false)
        || playlist.is_global;
    if allowed
        && let Err(e) =
            music_repo::set_playlist_global(&state.music_db, playlist_id, is_shared).await
    {
        tracing::error!("Error updating playlist: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Error updating playlist: {e}"),
        );
    }
    let mut resp = ok("Playlist shared status updated");
    if let Ok(v) = axum::http::HeaderValue::from_str("playlist-list-refresh") {
        resp.headers_mut().insert("HX-Trigger", v);
    }
    resp
}

/// `POST /api/music/playlists/create-from-text/{profileId}`
pub async fn create_playlist_from_text(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let _ = ctx;
    let request: Option<TextPlaylistRequest> =
        match crate::playback_api::parse_optional_json::<TextPlaylistRequest>(&body) {
            Ok(value) => value,
            Err(resp) => return resp,
        };
    let Some(request) = request else {
        return err(StatusCode::BAD_REQUEST, "Playlist name is required");
    };
    let Some(name) = request
        .playlist_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        return err(StatusCode::BAD_REQUEST, "Playlist name is required");
    };
    let lines: Vec<String> = request
        .text_lines
        .clone()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect();
    if lines.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Text lines are required");
    }
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Profile not found"),
        Err(e) => {
            tracing::error!("Error creating playlist from text: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error creating playlist from text: {e}"),
            );
        }
    }
    // `PlaylistService.save` overrides the caller-supplied profile/isGlobal for
    // new playlists: owner = active profile, isGlobal = true.
    let active = match active_profile(&state, &ctx).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let active_id = active.map(|p| p.id);
    let playlist = match music_repo::create_playlist(
        &state.music_db,
        name,
        request.description.as_deref(),
        None,
        active_id,
        true,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("Error creating playlist from text: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error creating playlist from text: {e}"),
            );
        }
    };

    let mut matched_ids: Vec<i64> = Vec::new();
    let mut unmatched_lines: Vec<String> = Vec::new();
    for line in &lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let found = if trimmed.contains(',') {
            let parts: Vec<&str> = trimmed.split(',').collect();
            let song_name = parts.first().map(|s| s.trim()).unwrap_or("");
            let artist = parts.last().map(|s| s.trim()).unwrap_or("");
            music_repo::find_by_title_and_artist(&state.music_db, song_name, artist)
                .await
                .unwrap_or(None)
        } else if trimmed.contains(" - ") {
            let parts: Vec<&str> = trimmed.split(" - ").collect();
            if parts.len() == 2 {
                let p1 = parts[0].trim();
                let p2 = parts[1].trim();
                let mut found = music_repo::find_by_title_and_artist(&state.music_db, p1, p2)
                    .await
                    .unwrap_or(None);
                if found.is_none() {
                    found = music_repo::find_by_title_and_artist(&state.music_db, p2, p1)
                        .await
                        .unwrap_or(None);
                }
                found
            } else {
                None
            }
        } else {
            let mut found = music_repo::find_by_title_and_artist(&state.music_db, trimmed, "")
                .await
                .unwrap_or(None);
            if found.is_none() {
                found = music_repo::find_by_title_and_artist(&state.music_db, "", trimmed)
                    .await
                    .unwrap_or(None);
            }
            found
        };
        match found {
            Some(song) => {
                if !matched_ids.contains(&song.id) {
                    if let Err(e) =
                        music_repo::add_song_to_playlist(&state.music_db, playlist.id, song.id)
                            .await
                    {
                        tracing::error!("Error adding song to playlist from text: {}", e);
                    }
                    matched_ids.push(song.id);
                }
            }
            None => unmatched_lines.push(trimmed.to_string()),
        }
    }
    let matched = matched_ids.len();
    let total = lines.len();
    let message = if matched > 0 {
        format!("Playlist '{name}' created with {matched} songs out of {total} lines")
    } else {
        format!("No matching songs found for playlist '{name}'")
    };
    ok(json!({
        "playlist": playlist_json(&playlist),
        "totalLines": total,
        "matchedSongs": matched,
        "unmatchedLines": unmatched_lines,
        "message": message,
    }))
}
