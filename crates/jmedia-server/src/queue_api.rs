//! `/api/music` queue/history/cover endpoints and `/api/music/stream/*` —
//! port of `API/Rest/QueueAPI.java` and `API/Rest/StreamAPI.java`.

use std::collections::HashMap;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use jmedia_core::genre;
use jmedia_db::music_repo;
use jmedia_db::settings_repo;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;
use crate::playback_api::{active_profile_id, controller_error};
use axum::extract::Extension;

#[derive(Debug, Deserialize)]
pub(crate) struct AddManyRequest {
    #[serde(rename = "songIds", default)]
    pub song_ids: Option<Vec<Option<i64>>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReplaceQueueRequest {
    #[serde(rename = "songIds", default)]
    pub song_ids: Option<Vec<Option<i64>>>,
    #[serde(rename = "startSongId")]
    pub start_song_id: Option<i64>,
}

fn dedupe_ids(raw: Option<Vec<Option<i64>>>) -> Vec<i64> {
    let mut out = Vec::new();
    for id in raw.unwrap_or_default().into_iter().flatten() {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// Songs of a playlist visible to the active profile (`PlaylistService.findWithSongs`).
async fn visible_playlist_songs(
    state: &AppState,
    ctx: &AuthContext,
    playlist_id: i64,
) -> Result<Option<Vec<music_repo::SongRow>>, Response> {
    let playlist = music_repo::find_playlist(&state.music_db, playlist_id)
        .await
        .map_err(|e| {
            tracing::error!("playlist lookup failed for {}: {}", playlist_id, e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load playlist")
        })?;
    let Some(playlist) = playlist else {
        return Ok(None);
    };
    let profile = settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .map_err(|e| {
            tracing::error!("active profile lookup failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve active profile",
            )
        })?;
    let Some(profile) = profile else {
        return Ok(None);
    };
    let allowed =
        profile.is_main_profile || playlist.profile_id == Some(profile.id) || playlist.is_global;
    if !allowed {
        return Ok(None);
    }
    let songs = music_repo::playlist_songs(&state.music_db, playlist_id)
        .await
        .map_err(|e| {
            tracing::error!("playlist songs lookup failed for {}: {}", playlist_id, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load playlist songs",
            )
        })?;
    Ok(Some(songs))
}

async fn queue_all_songs_impl(state: AppState, ctx: AuthContext, id: i64) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let songs = if id == 0 {
        music_repo::find_all_songs(&state.music_db)
            .await
            .unwrap_or_default()
    } else {
        match visible_playlist_songs(&state, &ctx, id).await {
            Ok(Some(songs)) => songs,
            Ok(None) => return err(StatusCode::NOT_FOUND, "Playlist not found"),
            Err(resp) => return resp,
        }
    };
    if songs.is_empty() {
        return ok("No songs to queue");
    }
    let song_ids: Vec<i64> = songs.iter().map(|s| s.id).collect();
    match state.music.queue_replace(pid, song_ids, None).await {
        Ok(()) => ok("All songs queued and playback started"),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/queue/{profileId}`
pub async fn get_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.queue_get(pid).await {
        Ok(v) => ok(v),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue-playlist/{profileId}/{playlistId}`
pub async fn queue_playlist(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, playlist_id)): Path<(i64, i64)>,
) -> Response {
    queue_all_songs_impl(state, ctx, playlist_id).await
}

/// `POST /api/music/queue-genre-family/{profileId}/{groupKey}?mode=play|queue`
pub async fn queue_genre_family(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, group_key)): Path<(i64, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let mode = query
        .get("mode")
        .cloned()
        .unwrap_or_else(|| "play".to_string());
    let Some(family) = genre::find_family(&group_key) else {
        return err(StatusCode::NOT_FOUND, "No songs in this genre group");
    };
    let counts = music_repo::get_genre_counts(&state.music_db)
        .await
        .unwrap_or_default();
    let keys: Vec<String> = counts
        .into_iter()
        .filter(|c| {
            genre::match_families(&c.genre_key, &c.genre_name)
                .iter()
                .any(|f| f.key == family.key)
        })
        .map(|c| c.genre_key)
        .collect();
    let song_ids = music_repo::find_song_ids_by_genre_keys(&state.music_db, &keys)
        .await
        .unwrap_or_default();
    if song_ids.is_empty() {
        return err(StatusCode::NOT_FOUND, "No songs in this genre group");
    }
    tracing::info!(
        "Queueing genre family {} ({} songs) for profile {} (mode={})",
        group_key,
        song_ids.len(),
        pid,
        mode
    );
    if mode.eq_ignore_ascii_case("queue") {
        if let Err(e) = state.music.queue_add(pid, song_ids.clone(), false).await {
            return controller_error(e);
        }
        match state.music.get_state(pid).await {
            Ok(st) if st.get("currentSongId").map(|v| v.is_null()).unwrap_or(true) => {
                if let Some(first) = song_ids.first()
                    && let Err(e) = state.music.select(pid, *first).await
                {
                    return controller_error(e);
                }
            }
            Ok(_) => {}
            Err(e) => return controller_error(e),
        }
        return ok("Genre group added to queue");
    }
    match state.music.queue_replace(pid, song_ids, None).await {
        Ok(()) => ok("Genre group queued and playback started"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/playback/queue-all/{profileId}/{id}`
pub async fn playback_queue_all(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, id)): Path<(i64, i64)>,
) -> Response {
    queue_all_songs_impl(state, ctx, id).await
}

async fn artwork_file_response(
    state: &AppState,
    song: &music_repo::SongRow,
    cache_header: Option<&str>,
) -> Response {
    let logo_path = state
        .config
        .assets_dir
        .join("META-INF-resources")
        .join("logo.png");
    let fallback = || async {
        match tokio::fs::read(&logo_path).await {
            Ok(bytes) => {
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "image/png");
                if let Some(cc) = cache_header {
                    builder = builder.header(header::CACHE_CONTROL, cc);
                }
                builder
                    .body(Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            Err(e) => {
                tracing::warn!("Fallback logo unreadable ({}): {}", logo_path.display(), e);
                StatusCode::NOT_FOUND.into_response()
            }
        }
    };
    if !song.has_artwork() {
        return fallback().await;
    }
    let rel = song.artwork_path.clone().unwrap_or_default();
    let artwork_dir = state.config.home_dir.join("artwork");
    let file = jmedia_music::artwork::resolve_file(&artwork_dir, &rel);
    let bytes = match tokio::fs::read(&file).await {
        Ok(b) => b,
        Err(_) => return fallback().await,
    };
    let content_type = jmedia_music::artwork::content_type(&rel);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type);
    if let Some(cc) = cache_header {
        builder = builder.header(header::CACHE_CONTROL, cc);
    }
    builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `GET /api/music/cover/{id}`
pub async fn get_song_cover(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if let Err(resp) = active_profile_id(&state, &ctx).await {
        return resp;
    }
    let song = music_repo::find_song(&state.music_db, id)
        .await
        .unwrap_or(None);
    let Some(song) = song.filter(|s| s.has_artwork()) else {
        return Redirect::temporary("/logo.png").into_response();
    };
    let artwork_dir = state.config.home_dir.join("artwork");
    let file = jmedia_music::artwork::resolve_file(
        &artwork_dir,
        song.artwork_path.as_deref().unwrap_or(""),
    );
    if tokio::fs::metadata(&file).await.is_err() {
        return Redirect::temporary("/logo.png").into_response();
    }
    match tokio::fs::read(&file).await {
        Ok(bytes) => {
            let content_type =
                jmedia_music::artwork::content_type(song.artwork_path.as_deref().unwrap_or(""));
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => {
            tracing::warn!("Failed to read cover file {}: {}", file.display(), e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET /api/music/stream/artwork/{songId}`
pub async fn get_stream_artwork(
    State(state): State<AppState>,
    Path(song_id): Path<i64>,
) -> Response {
    let song = music_repo::find_song(&state.music_db, song_id)
        .await
        .unwrap_or(None);
    match song {
        Some(song) if song.has_artwork() => {
            let artwork_dir = state.config.home_dir.join("artwork");
            let file = jmedia_music::artwork::resolve_file(
                &artwork_dir,
                song.artwork_path.as_deref().unwrap_or(""),
            );
            if tokio::fs::metadata(&file).await.is_ok() {
                return artwork_file_response(&state, &song, Some("public, no-cache")).await;
            }
            artwork_file_response(&state, &song, Some("public, max-age=86400")).await
        }
        _ => {
            artwork_file_response(
                &state,
                &music_repo::SongRow::default(),
                Some("public, max-age=86400"),
            )
            .await
        }
    }
}

/// `POST /api/music/queue/add/{profileId}/{songId}`
pub async fn add_song_to_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.queue_add(pid, vec![song_id], false).await {
        Ok(()) => ok("Song added to queue"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/add-many/{profileId}`
pub async fn add_many_to_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let request: Option<AddManyRequest> = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("queue/add-many invalid body: {}", e);
                None
            }
        }
    };
    let ids = dedupe_ids(request.and_then(|r| r.song_ids));
    if ids.is_empty() {
        return err(StatusCode::BAD_REQUEST, "songIds is required");
    }
    let count = ids.len();
    match state.music.queue_add(pid, ids, false).await {
        Ok(()) => ok(format!("Added {count} songs to queue")),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/replace/{profileId}`
pub async fn replace_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let request: Option<ReplaceQueueRequest> = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("queue/replace invalid body: {}", e);
                None
            }
        }
    };
    let request = request.unwrap_or(ReplaceQueueRequest {
        song_ids: None,
        start_song_id: None,
    });
    let start_song_id = request.start_song_id;
    let ids = dedupe_ids(request.song_ids);
    if ids.is_empty() {
        return err(StatusCode::BAD_REQUEST, "songIds is required");
    }
    match state.music.queue_replace(pid, ids, start_song_id).await {
        Ok(()) => ok("Queue replaced"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/add-next/{profileId}/{songId}`
pub async fn add_next_to_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.queue_add(pid, vec![song_id], true).await {
        Ok(()) => ok("Song will play next"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/skip-to/{profileId}/{index}`
pub async fn skip_to_queue_index(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, index)): Path<(i64, i32)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.queue_skip_to(pid, index).await {
        Ok(()) => ok("Skipped to song in queue"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/remove/{profileId}/{index}`
pub async fn remove_from_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, index)): Path<(i64, i32)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.queue_remove_index(pid, index).await {
        Ok(()) => ok("Removed song from queue"),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/clear/{profileId}`
pub async fn clear_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.queue_clear(pid).await {
        Ok(()) => ok("Queue cleared"),
        Err(e) => controller_error(e),
    }
}

/// `GET /api/music/history/{profileId}?page=1&limit=50`
pub async fn get_history(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match crate::http::query_int(&query, "page") {
        Ok(value) => value.unwrap_or(1),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(&query, "limit") {
        Ok(value) => value.unwrap_or(50),
        Err(resp) => return resp,
    };
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match state.music.history(pid, page, limit).await {
        Ok(v) => ok(v),
        Err(e) => controller_error(e),
    }
}

/// `POST /api/music/queue/similar/{profileId}/{songId}`
pub async fn queue_similar(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let Some(source) = music_repo::find_song(&state.music_db, song_id)
        .await
        .unwrap_or(None)
    else {
        return err(StatusCode::NOT_FOUND, "Song not found");
    };
    let source_genre = source.genre.as_deref().unwrap_or("");
    if source_genre.trim().is_empty() {
        return ok("Source song has no genre, cannot find similar songs");
    }
    let bpm_tolerance = 10i64;
    let bpm = source.bpm;
    // Java checks isBlank() above but then runs `sourceGenre.toLowerCase().split("\\s+")`
    // on the untrimmed string: a leading space yields an empty token which matches
    // every non-empty target genre.
    let genre_tokens = crate::http::java_split_whitespace(&source_genre.to_lowercase());
    let all = music_repo::find_all_songs_excluding(&state.music_db, song_id)
        .await
        .unwrap_or_default();
    let similar: Vec<i64> = all
        .into_iter()
        .filter(|song| {
            let target = song.genre.as_deref().unwrap_or("").to_lowercase();
            if target.is_empty() {
                return false;
            }
            genre_tokens.iter().any(|t| target.contains(t.as_str()))
        })
        .filter(|song| {
            if bpm == 0 {
                return true;
            }
            song.bpm > 0 && (song.bpm - bpm).abs() <= bpm_tolerance
        })
        .take(30)
        .map(|s| s.id)
        .collect();
    if similar.is_empty() {
        return ok("No similar songs found");
    }
    let count = similar.len();
    match state.music.queue_add(pid, similar, false).await {
        Ok(()) => ok(format!("{count} similar songs added to queue")),
        Err(e) => controller_error(e),
    }
}

// ---------------------------------------------------------------- streaming

fn content_type_for(file_name: &str) -> &'static str {
    let lower = file_name.to_lowercase();
    if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".ogg") {
        "audio/ogg"
    } else if lower.ends_with(".m4a") {
        "audio/mp4"
    } else if lower.ends_with(".aac") {
        "audio/aac"
    } else if lower.ends_with(".opus") {
        "audio/ogg"
    } else if lower.ends_with(".wma") {
        "audio/x-ms-wma"
    } else {
        "audio/mpeg"
    }
}

/// Parse a `Range: bytes=...` header the same way `StreamAPI.streamMusicById` does.
/// Returns `(start, end)` or None for a full-file request.
fn parse_range(range_header: Option<&str>, len: i64) -> Result<Option<(i64, i64)>, ()> {
    let Some(header_value) = range_header else {
        return Ok(None);
    };
    if len <= 0 {
        return Ok(Some((0, -1)));
    }
    if !header_value.starts_with("bytes=") {
        return Ok(Some((0, len - 1)));
    }
    let mut start: i64 = 0;
    let mut end: i64 = len - 1;
    let value = header_value[6..].trim();
    let parsed = if let Some(suffix) = value.strip_prefix('-') {
        match suffix.trim().parse::<i64>() {
            Ok(s) => {
                start = (len - s).max(0);
                end = len - 1;
                Ok(())
            }
            Err(_) => Err(()),
        }
    } else {
        let mut parts = value.splitn(2, '-');
        let first = parts.next().unwrap_or("").trim().to_string();
        let second = parts
            .next()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        match first.parse::<i64>() {
            Ok(s) => {
                start = s;
                if !second.is_empty() {
                    match second.parse::<i64>() {
                        Ok(e) => end = e,
                        Err(_) => return Err(()),
                    }
                } else {
                    end = len - 1;
                }
                Ok(())
            }
            Err(_) => Err(()),
        }
    };
    if parsed.is_err() {
        tracing::warn!("Invalid Range header: {}", header_value);
        start = 0;
        end = len - 1;
    }
    if end >= len {
        end = len - 1;
    }
    if start > end {
        start = 0;
        end = len - 1;
    }
    Ok(Some((start, end)))
}

/// `GET /api/music/stream/{profileId}/{id}?format=`
pub async fn stream_music(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((profile_id, id)): Path<(i64, i64)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    // Validate the profile id matches the authenticated user's active profile.
    let Ok(Some(active)) = settings_repo::get_active_profile(&state.settings, ctx.user_id).await
    else {
        tracing::warn!("Unauthorized stream attempt for profile {}", profile_id);
        return StatusCode::FORBIDDEN.into_response();
    };
    if active.id != profile_id {
        tracing::warn!("Unauthorized stream attempt for profile {}", profile_id);
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(song) = music_repo::find_song(&state.music_db, id)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("Stream requested for missing song ID {}", id);
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(song_path) = song.path.clone().filter(|p| !p.trim().is_empty()) else {
        tracing::warn!("Invalid song path: null or empty");
        return StatusCode::BAD_REQUEST.into_response();
    };

    // Sanitise the path (strip traversal segments, leading slashes).
    let normalized = song_path.replace("..", "").replace("//", "/");
    let normalized = normalized.trim_start_matches(['/', '\\']).to_string();

    let settings = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Stream: settings load failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let music_folder =
        std::path::PathBuf::from(settings.library_path.unwrap_or_else(|| "./".to_string()));
    let requested = music_folder.join(&normalized);

    let Ok(meta) = tokio::fs::metadata(&requested).await else {
        tracing::warn!("File not found: {}", requested.display());
        return StatusCode::NOT_FOUND.into_response();
    };
    if meta.is_dir() {
        tracing::warn!("File is directory: {}", requested.display());
        return StatusCode::NOT_FOUND.into_response();
    }
    let (Ok(canonical_folder), Ok(canonical_file)) = (
        tokio::fs::canonicalize(&music_folder).await,
        tokio::fs::canonicalize(&requested).await,
    ) else {
        tracing::warn!("Error resolving canonical paths for security check");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !canonical_file.starts_with(&canonical_folder) {
        tracing::warn!(
            "Path traversal attempt detected: {} resolves to {}",
            song_path,
            canonical_file.display()
        );
        return StatusCode::FORBIDDEN.into_response();
    }

    // iOS cannot reliably decode FLAC. Transcode it once to a cached AAC/M4A.
    // The explicit `format=aac|ios` signal is preferred; the UA gate stays as the
    // fallback for browsers (`StreamAPI.streamMusicById`).
    let format = query.get("format").cloned().unwrap_or_default();
    let force_ios_playable =
        format.eq_ignore_ascii_case("aac") || format.eq_ignore_ascii_case("ios");
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut served_path = canonical_file.clone();
    let mut content_type = content_type_for(
        &canonical_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    if crate::music_transcode::is_flac_file(&canonical_file)
        && (force_ios_playable || crate::music_transcode::is_ios_client(user_agent.as_deref()))
    {
        let ffmpeg = match crate::pgs_ocr::env_override("JMEDIA_FFMPEG_PATH") {
            Some(path) => Some(path),
            None => state.ffmpeg.find_ffmpeg_executable().await,
        };
        let transcoded = crate::music_transcode::global()
            .ensure_ios_playable(song.id, &canonical_file, ffmpeg.as_deref())
            .await;
        if transcoded != canonical_file {
            tracing::info!(
                "Serving iOS FLAC transcode for song {}{}",
                song.id,
                if force_ios_playable {
                    format!(
                        " (explicit format={})",
                        query.get("format").map(String::as_str).unwrap_or("")
                    )
                } else {
                    " (user-agent)".to_string()
                }
            );
            served_path = transcoded;
            content_type = "audio/mp4";
        }
    }
    let meta = match tokio::fs::metadata(&served_path).await {
        Ok(meta) => meta,
        Err(e) => {
            tracing::error!(
                "Error reading music file metadata {}: {}",
                served_path.display(),
                e
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let len = meta.len() as i64;

    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let parsed = match parse_range(range_header, len) {
        Ok(v) => v,
        Err(()) => Some((0, len - 1)),
    };
    let (start, end) = match parsed {
        Some((s, e)) => (s, e),
        None => (0, len - 1),
    };
    if start >= len && len > 0 {
        tracing::warn!(
            "Requested range start beyond file length: start={}, len={}",
            start,
            len
        );
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
    }
    let content_length = (end - start + 1).max(0);

    let mut file = match tokio::fs::File::open(&served_path).await {
        Ok(f) => f,
        Err(e) => {
            tracing::error!("Error opening music file {}: {}", served_path.display(), e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if start > 0 && file.seek(SeekFrom::Start(start as u64)).await.is_err() {
        tracing::error!("Error seeking music file {}", served_path.display());
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let stream = ReaderStream::with_capacity(file.take(content_length as u64), 256 * 1024);
    let body = Body::from_stream(stream);
    let status = if range_header.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header("Accept-Ranges", "bytes")
        .header(header::CONTENT_LENGTH, content_length.to_string())
        .header(header::CACHE_CONTROL, "public,max-age=3600")
        .header(header::CONTENT_TYPE, content_type);
    if let Some(range_value) = range_header {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
        tracing::debug!("Streaming response prepared: {} ({})", range_value, song.id);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
