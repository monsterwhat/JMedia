//! `/api/metadata/*` endpoints (port of `API/Rest/MetadataEnrichmentApi.java`).

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use jmedia_db::music_repo::{self, SongRow};
use jmedia_db::settings_repo;
use serde_json::{Map, Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::music_enrichment::{EnhancedMetadataResult, FreeMetadataResult};
use crate::song_enrichment;

type Q = HashMap<String, String>;

fn raw_json(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn needs_enrichment(song: &SongRow) -> bool {
    !song.has_artwork()
        || song.genre.is_none()
        || song.release_date.is_none()
        || song.album.is_none()
}

fn genre_missing_or_unknown(song: &SongRow) -> bool {
    match song.genre.as_deref() {
        None => true,
        Some(genre) => genre.trim().is_empty() || genre == "Unknown Genre",
    }
}

async fn load_settings_or_raw_error(
    state: &AppState,
) -> Result<settings_repo::SettingsRow, Response> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .map_err(|e| {
        error!("Failed to load settings for metadata enrichment: {}", e);
        raw_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        )
    })
}

async fn apply_enhanced_metadata(
    state: &AppState,
    song: &mut SongRow,
    enriched: &EnhancedMetadataResult,
) -> Result<(), String> {
    if let Some(artist) = &enriched.artist {
        song.artist = Some(artist.clone());
    }
    if let Some(title) = &enriched.title {
        song.title = Some(title.clone());
    }
    if let Some(album) = &enriched.album {
        song.album = Some(album.clone());
    }
    if let Some(genre) = &enriched.genre
        && !genre.trim().is_empty()
        && genre_missing_or_unknown(song)
    {
        song.genre = Some(genre.clone());
    }
    let mut pending_embed_artwork: Option<Vec<u8>> = None;
    if let Some(artwork_url) = &enriched.artwork_url
        && !artwork_url.trim().is_empty()
    {
        info!(
            "Processing album art for song ID {}: {}",
            song.id, artwork_url
        );
        let artwork_dir = state.config.home_dir.join("artwork");
        match state.music_enrichment.download_artwork(artwork_url).await {
            Some(bytes) => {
                match jmedia_music::artwork::save_artwork_async(&artwork_dir, &bytes).await {
                    Some(saved) => {
                        song.artwork_path = Some(saved);
                        info!(
                            "Successfully updated album art in database for song ID: {}",
                            song.id
                        );
                        pending_embed_artwork = Some(bytes);
                    }
                    None => warn!(
                        "Failed to convert album art URL to base64 for song ID: {}",
                        song.id
                    ),
                }
            }
            None => warn!(
                "Failed to convert album art URL to base64 for song ID: {}",
                song.id
            ),
        }
    }
    music_repo::save_song(&state.music_db, song)
        .await
        .map_err(|e| e.to_string())?;
    if let Err(e) = song_enrichment::save_song_enrichment(&state.music_db, song).await {
        warn!("Failed to cache enrichment for song ID {}: {}", song.id, e);
    }
    if let Some(embedded_bytes) = pending_embed_artwork {
        embed_song_artwork_in_file(state, song, embedded_bytes).await;
    }
    Ok(())
}

/// Java `MetadataEnrichmentApi.shouldEmbedArtworkInFile` +
/// `AudioArtworkService.embedArtworkInFile`: blocking tag I/O runs on the
/// blocking pool via `spawn_blocking`.
async fn embed_song_artwork_in_file(state: &AppState, song: &SongRow, image_bytes: Vec<u8>) {
    let Some(relative_path) = song
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        debug!(
            "Song {} has no audio file path; skipping artwork embedding",
            song.id
        );
        return;
    };
    let rel_path = FsPath::new(relative_path);
    let audio_path: PathBuf = if rel_path.is_absolute() {
        rel_path.to_path_buf()
    } else {
        match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => match settings.library_path.filter(|p| !p.trim().is_empty()) {
                Some(library_path) => PathBuf::from(library_path).join(rel_path),
                None => rel_path.to_path_buf(),
            },
            Err(e) => {
                debug!(
                    "Could not resolve library path for artwork embedding (song {}): {}",
                    song.id, e
                );
                rel_path.to_path_buf()
            }
        }
    };
    if !crate::audio_artwork::should_embed_artwork_in_file(&audio_path).await {
        return;
    }
    if crate::audio_artwork::embed_artwork_in_file(&audio_path, image_bytes).await {
        info!(
            "Successfully embedded artwork in file for song ID: {}",
            song.id
        );
    } else {
        warn!("Failed to embed artwork in file for song ID: {}", song.id);
    }
}

async fn apply_free_metadata(
    state: &AppState,
    song: &mut SongRow,
    enriched: &FreeMetadataResult,
) -> Result<(), String> {
    if let Some(artist) = &enriched.artist {
        song.artist = Some(artist.clone());
    }
    if let Some(title) = &enriched.title {
        song.title = Some(title.clone());
    }
    if let Some(album) = &enriched.album {
        song.album = Some(album.clone());
    }
    if let Some(release_date) = &enriched.release_date {
        song.release_date = Some(release_date.clone());
    }
    if !enriched.genres.is_empty() && genre_missing_or_unknown(song) {
        song.genre = Some(enriched.genres[0].clone());
    }
    music_repo::save_song(&state.music_db, song)
        .await
        .map_err(|e| e.to_string())?;
    if let Err(e) = song_enrichment::save_song_enrichment(&state.music_db, song).await {
        warn!("Failed to cache enrichment for song ID {}: {}", song.id, e);
    }
    Ok(())
}

fn enhanced_response(result: &EnhancedMetadataResult) -> Value {
    let mut response = Map::new();
    response.insert("success".into(), json!(true));
    response.insert("message".into(), json!("Metadata enrichment successful"));
    response.insert("enriched".into(), json!(result.is_enriched));
    response.insert("sources".into(), json!(result.sources));
    response.insert(
        "hasAlbumArt".into(),
        json!(
            result
                .artwork_url
                .as_deref()
                .map(|u| !u.trim().is_empty())
                .unwrap_or(false)
        ),
    );
    response.insert(
        "hasGenres".into(),
        json!(
            result
                .genre
                .as_deref()
                .map(|g| !g.trim().is_empty())
                .unwrap_or(false)
        ),
    );
    response.insert("genre".into(), json!(result.genre));
    response.insert("album".into(), json!(result.album));
    response.insert("artist".into(), json!(result.artist));
    response.insert("title".into(), json!(result.title));
    response.insert("bpm".into(), json!(result.bpm));
    if let Some(url) = &result.artwork_url {
        response.insert("albumArtUrl".into(), json!(url));
    }
    Value::Object(response)
}

fn failure_response() -> Value {
    json!({
        "success": false,
        "message": "Could not enrich metadata",
        "enriched": false,
        "needsEnrichment": true,
    })
}

/// `POST /api/metadata/enrich/{songId}`
pub async fn enrich_single_song(
    State(state): State<AppState>,
    Path(song_id): Path<i64>,
    Query(q): Query<Q>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if crate::http::query_long(&q, "profileId").is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let profile_desc = q
        .get("profileId")
        .cloned()
        .unwrap_or_else(|| "null".to_string());
    info!(
        "METADATA ENRICHMENT REQUEST - Song ID: {}, Profile ID: {}",
        song_id, profile_desc
    );
    let mut song = match music_repo::find_song(&state.music_db, song_id).await {
        Ok(Some(song)) => song,
        Ok(None) => {
            warn!("Song not found for enrichment - Song ID: {}", song_id);
            return raw_json(StatusCode::NOT_FOUND, json!({ "error": "Song not found" }));
        }
        Err(e) => {
            error!("Error enriching metadata for song ID {}: {}", song_id, e);
            return raw_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    };
    info!(
        "Song found for enrichment - ID: {}, Title: '{}', Artist: '{}', Album: '{}', Genre: '{}', ReleaseDate: '{}'",
        song.id,
        song.title.clone().unwrap_or_default(),
        song.artist.clone().unwrap_or_default(),
        song.album.clone().unwrap_or_default(),
        song.genre.clone().unwrap_or_default(),
        song.release_date.clone().unwrap_or_default(),
    );
    let needs = needs_enrichment(&song);
    info!(
        "Enrichment needed check - NeedsEnrichment: {}, Current metadata completeness: Artist={}, Title={}, Album={}, Genre={}, ReleaseDate={}",
        needs,
        song.artist.is_some(),
        song.title.is_some(),
        song.album.is_some(),
        song.genre.is_some(),
        song.release_date.is_some()
    );
    if !needs {
        info!(
            "Song already has complete metadata - Skipping enrichment for Song ID: {}",
            song_id
        );
        return raw_json(
            StatusCode::OK,
            json!({ "message": "Song already has complete metadata", "needsEnrichment": false }),
        );
    }
    let artist = song.artist.clone();
    let title = song.title.clone();
    info!(
        "Starting enhanced metadata enrichment process for song ID {} - Artist: '{}', Title: '{}'",
        song_id,
        artist.clone().unwrap_or_default(),
        title.clone().unwrap_or_default()
    );
    let settings = match load_settings_or_raw_error(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let artwork_dir = state.config.home_dir.join("artwork");
    state
        .music_enrichment
        .enrich_song(&state.music_db, &artwork_dir, &settings, song_id, true)
        .await;
    info!(
        "Successfully enriched and updated metadata for song ID {}: {} - {}",
        song_id,
        artist.clone().unwrap_or_default(),
        title.clone().unwrap_or_default()
    );
    song = match music_repo::find_song(&state.music_db, song_id).await {
        Ok(Some(updated)) => updated,
        Ok(None) => song,
        Err(e) => {
            error!("Failed to reload song {} after enrichment: {}", song_id, e);
            return raw_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    };
    let enriched = state
        .music_enrichment
        .enrich_metadata(&settings, artist.as_deref(), title.as_deref())
        .await;
    if enriched.is_enriched {
        info!(
            "MusicEnrichmentService returned successful enrichment for song ID {} - Sources: {:?}, BPM: {}",
            song_id, enriched.sources, enriched.bpm
        );
        if let Err(e) = apply_enhanced_metadata(&state, &mut song, &enriched).await {
            error!("Error enriching metadata for song ID {}: {}", song_id, e);
            return raw_json(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e }));
        }
        info!(
            "Successfully enriched and updated metadata for song ID {}: {} - {}",
            song_id,
            artist.unwrap_or_default(),
            title.unwrap_or_default()
        );
        raw_json(StatusCode::OK, enhanced_response(&enriched))
    } else {
        warn!(
            "MusicEnrichmentService could not enrich metadata for song ID {}: {} - {}",
            song_id,
            artist.unwrap_or_default(),
            title.unwrap_or_default()
        );
        raw_json(StatusCode::NOT_FOUND, failure_response())
    }
}

/// `POST /api/metadata/batch-enrich`
pub async fn enrich_batch_songs(
    State(state): State<AppState>,
    Query(q): Query<Q>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if crate::http::query_long(&q, "profileId").is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let text = String::from_utf8_lossy(&body);
    let request: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(e) => {
            error!("Error in batch enrichment: {}", e);
            return raw_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    };
    let Some(song_ids_value) = request.get("songIds") else {
        return raw_json(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing songIds array" }),
        );
    };
    let Some(song_ids_array) = song_ids_value.as_array() else {
        error!("Error in batch enrichment: songIds is not an array");
        return raw_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "songIds must be an array" }),
        );
    };
    let song_ids: Vec<i64> = song_ids_array
        .iter()
        .map(|value| value.as_i64().unwrap_or(0))
        .collect();
    let mut results: Vec<Value> = Vec::new();
    for song_id in song_ids {
        match music_repo::find_song(&state.music_db, song_id).await {
            Ok(Some(mut song)) if needs_enrichment(&song) => {
                let artist = song.artist.clone();
                let title = song.title.clone();
                let enriched = state
                    .music_enrichment
                    .free_enrich_metadata(artist.as_deref(), title.as_deref())
                    .await;
                if enriched.is_enriched() {
                    match apply_free_metadata(&state, &mut song, &enriched).await {
                        Ok(()) => {
                            results.push(json!({
                                "songId": song_id,
                                "success": true,
                                "message": "Successfully enriched",
                            }));
                            info!(
                                "Enriched metadata for song ID {}: {} - {}",
                                song_id,
                                artist.clone().unwrap_or_default(),
                                title.clone().unwrap_or_default()
                            );
                        }
                        Err(e) => {
                            error!("Error enriching song ID {}: {}", song_id, e);
                            results.push(json!({
                                "songId": song_id,
                                "success": false,
                                "message": e,
                            }));
                        }
                    }
                } else {
                    results.push(json!({
                        "songId": song_id,
                        "success": false,
                        "message": "No enrichment found",
                    }));
                }
            }
            Ok(_) => results.push(json!({
                "songId": song_id,
                "success": false,
                "message": "Song not found or no enrichment needed",
            })),
            Err(e) => {
                error!("Error enriching song ID {}: {}", song_id, e);
                results.push(json!({
                    "songId": song_id,
                    "success": false,
                    "message": e.to_string(),
                }));
            }
        }
    }
    raw_json(StatusCode::OK, Value::Array(results))
}

/// `POST /api/metadata/enrich-all-missing`
pub async fn enrich_all_missing_songs(
    State(state): State<AppState>,
    Query(q): Query<Q>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if crate::http::query_long(&q, "profileId").is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let songs = match music_repo::find_all_songs(&state.music_db).await {
        Ok(songs) => songs,
        Err(e) => {
            error!("Error in library-wide enrichment: {}", e);
            return raw_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    };
    let needing: Vec<SongRow> = songs.into_iter().filter(needs_enrichment).collect();
    if needing.is_empty() {
        return raw_json(
            StatusCode::OK,
            json!({ "message": "No songs need metadata enrichment" }),
        );
    }
    info!("Found {} songs needing metadata enrichment", needing.len());
    let mut results: Vec<Value> = Vec::new();
    for mut song in needing {
        let song_id = song.id;
        let artist = song.artist.clone();
        let title = song.title.clone();
        let enriched = state
            .music_enrichment
            .free_enrich_metadata(artist.as_deref(), title.as_deref())
            .await;
        if enriched.is_enriched() {
            match apply_free_metadata(&state, &mut song, &enriched).await {
                Ok(()) => {
                    results.push(json!({
                        "songId": song_id,
                        "success": true,
                        "message": "Successfully enriched",
                    }));
                    info!(
                        "Enriched metadata for song ID {}: {} - {}",
                        song_id,
                        artist.clone().unwrap_or_default(),
                        title.clone().unwrap_or_default()
                    );
                }
                Err(e) => {
                    error!("Error enriching song ID {}: {}", song_id, e);
                    results.push(json!({
                        "songId": song_id,
                        "success": false,
                        "message": e,
                    }));
                }
            }
        } else {
            results.push(json!({
                "songId": song_id,
                "success": false,
                "message": "No enrichment found",
            }));
        }
    }
    raw_json(StatusCode::OK, Value::Array(results))
}

/// `GET /api/metadata/enrichment-status/{profileId}`
pub async fn get_enrichment_status(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    let songs = match music_repo::find_all_songs(&state.music_db).await {
        Ok(songs) => songs,
        Err(e) => {
            error!("Error getting enrichment status: {}", e);
            return raw_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    };
    let total_songs = songs.len() as i64;
    let enriched_songs = songs
        .iter()
        .filter(|song| song.has_artwork() || song.genre.is_some())
        .count() as i64;
    let songs_needing_enrichment =
        songs.iter().filter(|song| needs_enrichment(song)).count() as i64;
    let enrichment_percentage = if total_songs > 0 {
        enriched_songs as f64 / total_songs as f64 * 100.0
    } else {
        0.0
    };
    raw_json(
        StatusCode::OK,
        json!({
            "totalSongs": total_songs,
            "enrichedSongs": enriched_songs,
            "songsNeedingEnrichment": songs_needing_enrichment,
            "enrichmentPercentage": enrichment_percentage,
        }),
    )
}

/// `GET /api/metadata/dj-enrichment-progress`
pub async fn get_dj_enrichment_progress(State(state): State<AppState>) -> Response {
    raw_json(StatusCode::OK, state.dj_enrichment.progress().to_json())
}

/// `GET /api/metadata/library-status`
pub async fn get_library_status(State(state): State<AppState>) -> Response {
    let songs = match music_repo::find_all_songs(&state.music_db).await {
        Ok(songs) => songs,
        Err(e) => {
            error!("Error getting library status: {}", e);
            return raw_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e.to_string() }),
            );
        }
    };
    let total = songs.len() as i64;
    let mut missing_artwork = 0i64;
    let mut missing_genre = 0i64;
    let mut missing_bpm = 0i64;
    let mut no_analysis = 0i64;
    let mut fully_enriched = 0i64;
    for song in &songs {
        let has_artwork = song.has_artwork();
        let has_genre = song
            .genre
            .as_deref()
            .map(|g| !g.trim().is_empty())
            .unwrap_or(false);
        let has_bpm = song.bpm > 0;
        let has_completed_analysis = match sqlx::query_scalar::<_, String>(
            "SELECT status FROM song_analysis WHERE song_id = ?1 LIMIT 1",
        )
        .bind(song.id)
        .fetch_optional(&state.music_db)
        .await
        {
            Ok(Some(status)) => status == "COMPLETED",
            Ok(None) => false,
            Err(e) => {
                error!("Error getting library status: {}", e);
                return raw_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                );
            }
        };
        if !has_artwork {
            missing_artwork += 1;
        }
        if !has_genre {
            missing_genre += 1;
        }
        if !has_bpm {
            missing_bpm += 1;
        }
        if !has_completed_analysis {
            no_analysis += 1;
        }
        if has_artwork && has_genre && has_bpm && has_completed_analysis {
            fully_enriched += 1;
        }
    }
    raw_json(
        StatusCode::OK,
        json!({
            "totalSongs": total,
            "fullyEnriched": fully_enriched,
            "missingArtwork": missing_artwork,
            "missingGenre": missing_genre,
            "missingBpm": missing_bpm,
            "noAnalysis": no_analysis,
        }),
    )
}

/// `POST /api/metadata/dj-enrichment/queue-all`
pub async fn queue_all_dj_enrichment(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    state.dj_enrichment.queue_all_unenriched(&state).await;
    raw_json(
        StatusCode::OK,
        json!({ "message": "Queued all unenriched songs for DJ enrichment" }),
    )
}
