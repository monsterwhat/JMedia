//! `/api/song/*`, `/api/music/albums/*` and `/api/music/admin/*` —
//! port of `API/Rest/SongAPI.java`, `AlbumAPI.java` and `MusicAdminApi.java`.

use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::music_repo::{self, SongRow};
use jmedia_db::settings_repo;
use jmedia_music::tags::{self, TagWrite};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::http::{err, ok, raw_json};
use crate::middleware::AuthContext;

async fn load_settings(state: &AppState) -> Option<settings_repo::SettingsRow> {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::error!("Settings load failed: {}", e);
            None
        }
    }
}

fn tag_write_from_song(song: &SongRow) -> TagWrite {
    TagWrite {
        title: song.title.clone(),
        artist: song.artist.clone(),
        album: song.album.clone(),
        album_artist: song.album_artist.clone(),
        genre: song.genre.clone(),
        track_number: Some(song.track_number),
        disc_number: Some(song.disc_number),
        year: song.release_date.clone().or_else(|| song.date.clone()),
        lyrics: song.lyrics.clone(),
        bpm: Some(song.bpm),
    }
}

// ---------------------------------------------------------------- SongAPI

fn plain(status: StatusCode, body: impl Into<String>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain;charset=UTF-8")],
        body.into(),
    )
        .into_response()
}

/// `GET /api/song/{id}/lyrics`
pub async fn get_song_lyrics(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let song = match music_repo::find_song(&state.music_db, id).await {
        Ok(Some(s)) => s,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "Song not found"),
        Err(e) => {
            tracing::error!("Lyrics lookup failed for song {}: {}", id, e);
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load song");
        }
    };
    match song.lyrics.as_deref() {
        Some(lyrics) if !lyrics.trim().is_empty() => plain(StatusCode::OK, lyrics),
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

/// `POST /api/song/{id}/generate-lyrics?model=tiny` — wraps the external Whisper CLI.
pub async fn generate_lyrics(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(song) = music_repo::find_song(&state.music_db, id)
        .await
        .unwrap_or(None)
    else {
        return plain(StatusCode::NOT_FOUND, "Song not found");
    };
    let model = query
        .get("model")
        .filter(|m| !m.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "tiny".to_string());
    let Some(settings) = load_settings(&state).await else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Music folder not configured.",
        );
    };
    let Some(music_folder) = settings
        .library_path
        .clone()
        .filter(|p| !p.trim().is_empty())
    else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Music folder not configured.",
        );
    };
    let song_path = PathBuf::from(&music_folder).join(song.path.as_deref().unwrap_or(""));
    if !model
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return plain(StatusCode::BAD_REQUEST, "Invalid model parameter");
    }
    if tokio::fs::metadata(&song_path).await.is_err() {
        return plain(StatusCode::NOT_FOUND, "Song file not found");
    }
    tracing::info!(
        "Starting Whisper lyrics generation for song {} with model {}",
        id,
        model
    );

    let output = tokio::process::Command::new("powershell.exe")
        .arg("-Command")
        .arg("py")
        .arg("-3.13")
        .arg("-m")
        .arg("whisper")
        .arg(&song_path)
        .arg("--model")
        .arg(&model)
        .arg("--output_format")
        .arg("txt")
        .arg("--output_dir")
        .arg("-")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .output();
    let output = match tokio::time::timeout(Duration::from_secs(60 * 60), output).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::error!("Failed to execute Whisper process for song {}: {}", id, e);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to execute Whisper process: {e}"),
            );
        }
        Err(_) => {
            tracing::error!("Whisper process timed out after 60 minutes for song {}", id);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to execute Whisper process: timed out after 60 minutes",
            );
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.status.success() {
        tracing::error!(
            "Whisper process failed for song {} ({}): {}",
            id,
            output.status,
            stdout
        );
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Whisper process failed. See server logs for details.",
        );
    }
    // Keep only lines beginning with a "[mm:ss.mmm --> mm:ss.mmm]" timestamp.
    let mut parsed = String::new();
    for line in stdout.lines() {
        if let Some(rest) = strip_whisper_timestamp(line) {
            let text = rest.trim();
            if !text.is_empty() {
                parsed.push_str(text);
                parsed.push('\n');
            }
        }
    }
    let lyrics = parsed.trim().to_string();
    if lyrics.is_empty() {
        tracing::warn!("Parsed lyrics are empty for song {}", id);
        return (
            StatusCode::NO_CONTENT,
            "No lyrics could be extracted from Whisper output.",
        )
            .into_response();
    }
    let mut updated = song;
    updated.lyrics = Some(lyrics.clone());
    if let Err(e) = music_repo::save_song(&state.music_db, &mut updated).await {
        tracing::error!("Failed to save generated lyrics for song {}: {}", id, e);
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "Failed to save lyrics");
    }
    plain(StatusCode::OK, lyrics)
}

/// Matches `^\[\d{2}:\d{2}\.\d{3} --> \d{2}:\d{2}\.\d{3}\]` and returns the remainder.
fn strip_whisper_timestamp(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    if bytes.len() < 30 || bytes[0] != b'[' {
        return None;
    }
    let is_digit = |b: u8| b.is_ascii_digit();
    let pattern_ok = bytes[1..3].iter().all(|b| is_digit(*b))
        && bytes[3] == b':'
        && bytes[4..6].iter().all(|b| is_digit(*b))
        && bytes[6] == b'.'
        && bytes[7..10].iter().all(|b| is_digit(*b))
        && &bytes[10..15] == b" --> "
        && bytes[15..17].iter().all(|b| is_digit(*b))
        && bytes[17] == b':'
        && bytes[18..20].iter().all(|b| is_digit(*b))
        && bytes[20] == b'.'
        && bytes[21..24].iter().all(|b| is_digit(*b))
        && bytes[24] == b']';
    if !pattern_ok {
        return None;
    }
    Some(&line[25..])
}

/// `POST /api/song/{id}/write-metadata` (bare JSON map, not the envelope).
pub async fn write_metadata(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let Some(song) = music_repo::find_song(&state.music_db, id)
        .await
        .unwrap_or(None)
    else {
        return plain(StatusCode::NOT_FOUND, "Song not found");
    };
    let Some(settings) = load_settings(&state).await else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Music folder not configured.",
        );
    };
    let Some(music_folder) = settings
        .library_path
        .clone()
        .filter(|p| !p.trim().is_empty())
    else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Music folder not configured.",
        );
    };
    let song_path = FsPath::new(&music_folder).join(song.path.as_deref().unwrap_or(""));
    if tokio::fs::metadata(&song_path).await.is_err() {
        return plain(StatusCode::NOT_FOUND, "Song file not found");
    }
    let fields = tag_write_from_song(&song);
    let path_for_task = song_path.clone();
    let result =
        tokio::task::spawn_blocking(move || tags::write_tags(&path_for_task, &fields)).await;
    match result {
        Ok(Ok(())) => raw_json(json!({ "success": true, "path": song_path.to_string_lossy() })),
        Ok(Err(e)) => {
            tracing::error!("Failed to write metadata to {}: {}", song_path.display(), e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": "Write failed" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("Metadata write task failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": e.to_string() })),
            )
                .into_response()
        }
    }
}

/// `POST /api/song/write-all-metadata`
pub async fn write_all_metadata(State(state): State<AppState>) -> Response {
    let Some(settings) = load_settings(&state).await else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Music folder not configured.",
        );
    };
    let Some(music_folder) = settings
        .library_path
        .clone()
        .filter(|p| !p.trim().is_empty())
    else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Music folder not configured.",
        );
    };
    let songs = music_repo::find_all_songs(&state.music_db)
        .await
        .unwrap_or_default();
    if songs.is_empty() {
        return raw_json(json!({ "success": true, "message": "No songs to write" }));
    }
    let mut success_count = 0i64;
    let mut fail_count = 0i64;
    for song in songs {
        let song_path = FsPath::new(&music_folder).join(song.path.as_deref().unwrap_or(""));
        if tokio::fs::metadata(&song_path).await.is_err() {
            fail_count += 1;
            continue;
        }
        let fields = tag_write_from_song(&song);
        let path_for_task = song_path.clone();
        match tokio::task::spawn_blocking(move || tags::write_tags(&path_for_task, &fields)).await {
            Ok(Ok(())) => success_count += 1,
            Ok(Err(e)) => {
                tracing::warn!("Failed to write metadata to {}: {}", song_path.display(), e);
                fail_count += 1;
            }
            Err(e) => {
                tracing::error!("Metadata write task failed for song {}: {}", song.id, e);
                fail_count += 1;
            }
        }
    }
    let message = format!("Written metadata to {success_count} songs. {fail_count} failed.");
    tracing::info!("{}", message);
    raw_json(json!({
        "success": true,
        "message": message,
        "successCount": success_count,
        "failCount": fail_count,
    }))
}

/// `POST /api/song/{id}/analyze-audio`
pub async fn analyze_audio(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let Some(_song) = music_repo::find_song(&state.music_db, id)
        .await
        .unwrap_or(None)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "Song not found" })),
        )
            .into_response();
    };
    match state.audio_analysis.is_analyzed(&state.music_db, id).await {
        Ok(true) => return raw_json(json!({ "success": true, "alreadyAnalyzed": true })),
        Ok(false) => {}
        Err(e) => {
            tracing::error!("Audio analysis status lookup failed for song {}: {}", id, e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": e.to_string() })),
            )
                .into_response();
        }
    }
    let analysis = state.audio_analysis.clone();
    let task_state = state.clone();
    tokio::spawn(async move {
        analysis.analyze_song_async(&task_state, id).await;
    });
    tracing::info!("Audio analysis requested for song {}", id);
    (
        StatusCode::ACCEPTED,
        Json(json!({ "success": true, "queued": true })),
    )
        .into_response()
}

// ---------------------------------------------------------------- AlbumAPI

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AssignAlbumRequest {
    #[serde(rename = "songIds", default)]
    pub song_ids: Option<Vec<Option<i64>>>,
    #[serde(rename = "albumId")]
    pub album_id: Option<i64>,
    pub album: Option<String>,
    #[serde(rename = "albumArtist")]
    pub album_artist: Option<String>,
    #[serde(rename = "writeTags", default)]
    pub write_tags: bool,
}

async fn active_profile_id_for(state: &AppState, ctx: &AuthContext) -> Result<i64, Response> {
    crate::playback_api::active_profile_id(state, ctx).await
}

/// `GET /api/music/albums?offset=0&limit=200&search=`
pub async fn list_albums(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(resp) = active_profile_id_for(&state, &ctx).await {
        return resp;
    }
    let offset = query
        .get("offset")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(200);
    let search = query.get("search").cloned().unwrap_or_default();
    let safe_limit = limit.clamp(1, 500);
    let safe_offset = offset.max(0);
    let page = (safe_offset / safe_limit) + 1;
    match music_repo::paginated_albums(&state.music_db, page, safe_limit, &search, "album", "asc")
        .await
    {
        Ok((cards, total)) => {
            let items: Vec<Value> = cards.iter().map(|c| c.to_option_json()).collect();
            ok(json!({ "items": items, "total": total, "offset": safe_offset }))
        }
        Err(e) => {
            tracing::error!("Album list failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load albums")
        }
    }
}

/// `POST /api/music/albums/assign`
pub async fn assign_album(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    body: Bytes,
) -> Response {
    if let Err(resp) = active_profile_id_for(&state, &ctx).await {
        return resp;
    }
    let request: Option<AssignAlbumRequest> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let Some(request) = request else {
        return err(StatusCode::BAD_REQUEST, "songIds is required");
    };
    let song_ids: Vec<i64> = request
        .song_ids
        .clone()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect();
    if song_ids.is_empty() {
        return err(StatusCode::BAD_REQUEST, "songIds is required");
    }
    let (album, album_artist): (String, Option<String>) = if let Some(album_id) = request.album_id {
        match music_repo::find_album(&state.music_db, album_id).await {
            Ok(Some(target)) => {
                let artist = if target.artist.trim().is_empty() {
                    None
                } else {
                    Some(target.artist.clone())
                };
                (target.name.clone(), artist)
            }
            Ok(None) => return err(StatusCode::NOT_FOUND, "Album not found"),
            Err(e) => {
                tracing::error!("Album lookup failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load album");
            }
        }
    } else {
        let Some(album_name) = request
            .album
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        else {
            return err(StatusCode::BAD_REQUEST, "albumId or album is required");
        };
        let artist = request
            .album_artist
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string);
        (album_name.to_string(), artist)
    };

    let mut updated = 0i64;
    for song_id in &song_ids {
        let Some(mut song) = music_repo::find_song(&state.music_db, *song_id)
            .await
            .unwrap_or(None)
        else {
            continue;
        };
        song.album = Some(album.clone());
        song.album_artist = album_artist.clone();
        match music_repo::save_song(&state.music_db, &mut song).await {
            Ok(_) => updated += 1,
            Err(e) => {
                tracing::error!("Failed to assign album to song {}: {}", song_id, e);
            }
        }
    }
    tracing::info!(
        "Assigned {} songs to album '{}' (artist={:?})",
        updated,
        album,
        album_artist
    );

    let mut tags_written = 0i64;
    let mut tag_failures = 0i64;
    let mut tag_skipped = 0i64;
    if request.write_tags {
        const TAG_WRITE_LIMIT: usize = 200;
        let limit = song_ids.len().min(TAG_WRITE_LIMIT);
        tag_skipped = (song_ids.len() - limit) as i64;
        if tag_skipped > 0 {
            tracing::warn!(
                "Only writing tags for {} of {} songs (limit {})",
                limit,
                song_ids.len(),
                TAG_WRITE_LIMIT
            );
        }
        let music_folder = load_settings(&state)
            .await
            .and_then(|s| s.library_path)
            .filter(|p| !p.trim().is_empty());
        match music_folder {
            None => {
                tracing::warn!("Cannot write tags: music folder is not configured");
                tag_failures = limit as i64;
            }
            Some(folder) => {
                let root = FsPath::new(&folder).to_path_buf();
                for song_id in song_ids.iter().take(limit) {
                    let Some(song) = music_repo::find_song(&state.music_db, *song_id)
                        .await
                        .unwrap_or(None)
                    else {
                        tag_failures += 1;
                        tracing::warn!("Skipping tag write for missing song {}", song_id);
                        continue;
                    };
                    let Some(rel) = song.path.as_deref().filter(|p| !p.trim().is_empty()) else {
                        tag_failures += 1;
                        tracing::warn!("Skipping tag write for song {} (no path)", song_id);
                        continue;
                    };
                    let file = root.join(rel);
                    if tokio::fs::metadata(&file).await.is_err() {
                        tag_failures += 1;
                        tracing::warn!(
                            "Skipping tag write for song {} (file not found: {})",
                            song_id,
                            file.display()
                        );
                        continue;
                    }
                    let fields = TagWrite {
                        album: Some(album.clone()),
                        album_artist: album_artist.clone(),
                        ..TagWrite::default()
                    };
                    let path_for_task = file.clone();
                    match tokio::time::timeout(
                        Duration::from_secs(30),
                        tokio::task::spawn_blocking(move || {
                            tags::write_tags(&path_for_task, &fields)
                        }),
                    )
                    .await
                    {
                        Ok(Ok(Ok(()))) => tags_written += 1,
                        Ok(Ok(Err(e))) => {
                            tag_failures += 1;
                            tracing::warn!("Tag write returned error for song {}: {}", song_id, e);
                        }
                        Ok(Err(e)) => {
                            tag_failures += 1;
                            tracing::error!("Tag write task failed for song {}: {}", song_id, e);
                        }
                        Err(_) => {
                            tag_failures += 1;
                            tracing::warn!("Tag write timed out for song {}", song_id);
                        }
                    }
                }
            }
        }
    }

    ok(json!({
        "updated": updated,
        "tagsWritten": tags_written,
        "tagFailures": tag_failures,
        "tagSkipped": tag_skipped,
    }))
}

// ---------------------------------------------------------------- MusicAdminApi

/// `POST /api/music/admin/backfill-albums`
pub async fn backfill_albums(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    match music_repo::backfill_album_links(&state.music_db, 500).await {
        Ok(result) => ok(result),
        Err(e) => {
            tracing::error!("backfill-albums failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Backfill failed")
        }
    }
}

/// `POST /api/music/admin/cleanup-albums`
pub async fn cleanup_albums(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    match music_repo::cleanup_empty_albums(&state.music_db).await {
        Ok(result) => ok(result),
        Err(e) => {
            tracing::error!("cleanup-albums failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Cleanup failed")
        }
    }
}
