//! Music maintenance actions of `/api/settings/*` — port of the song-management
//! endpoints in `API/Rest/SettingsApi.java` (`scanLibrary`, `resetLibrary`,
//! `clearSongs`, `reloadMetadata`, `deleteDuplicates`, `cleanOrphans`,
//! `rescan-song`, `songs/{id}` delete, `fixAlbums`, `clearPlaybackHistory`).

use std::collections::HashMap;
use std::path::PathBuf;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::music_repo;
use jmedia_db::settings_repo;
use jmedia_db::{media_directory_repo, playback_repo};
use jmedia_music::scanner;

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

async fn library_root(state: &AppState) -> Option<PathBuf> {
    let s = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()?;
    s.library_path
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
}

fn artwork_dir(state: &AppState) -> PathBuf {
    state.config.home_dir.join("artwork")
}

/// Resolve `?directoryId=` to a configured media directory path.
/// `require_enabled_music` mirrors the per-endpoint Java checks:
/// `scanLibrary` only honors enabled MUSIC directories, while
/// `clearSongs`/`deleteDuplicates` use any matching directory row.
async fn directory_path_from_query(
    state: &AppState,
    query: &HashMap<String, String>,
    require_enabled_music: bool,
) -> Result<Option<String>, Response> {
    let id = match crate::http::query_long(query, "directoryId") {
        Ok(value) => value,
        Err(resp) => return Err(resp),
    };
    let Some(id) = id else {
        return Ok(None);
    };
    match media_directory_repo::find_directory_by_id(&state.settings, id).await {
        Ok(Some(dir)) => {
            if require_enabled_music {
                let enabled = dir.enabled.unwrap_or(false);
                if !enabled || !dir.media_type.eq_ignore_ascii_case("MUSIC") {
                    return Ok(None);
                }
            }
            Ok(Some(dir.path))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            tracing::warn!(
                "Media directory lookup failed for directoryId {}: {}",
                id,
                e
            );
            Ok(None)
        }
    }
}

/// Spawn a background library scan and notify WebSocket clients afterwards.
/// `dir_override` scans just that directory (`SettingsController.scanLibrary(dirPath)`).
pub(crate) fn spawn_full_scan(state: &AppState, dir_override: Option<PathBuf>) {
    let music = state.music_db.clone();
    let settings = state.settings.clone();
    let default_music = state.config.default_music_path.clone();
    let default_video = state.config.default_video_path.clone();
    let artwork = artwork_dir(state);
    let handle = state.music.clone();
    let dj_state = state.clone();
    tokio::spawn(async move {
        let root = match settings_repo::get_or_create_settings(
            &settings,
            &default_music,
            &default_video,
        )
        .await
        {
            Ok(s) => {
                if s.music_scan_threads.is_some_and(|threads| threads < 0) {
                    tracing::info!(
                        "Music scanning is disabled in system settings (musicScanThreads). Scan aborted."
                    );
                    return;
                }
                s.library_path.filter(|p| !p.trim().is_empty())
            }
            Err(e) => {
                tracing::error!("Library scan: settings load failed: {}", e);
                None
            }
        };
        let Some(root) = root else {
            tracing::warn!("Library scan skipped: no music library path configured");
            return;
        };
        let root_path = PathBuf::from(root);
        let summary =
            scanner::scan_library(&music, &root_path, &artwork, dir_override.as_deref()).await;
        tracing::info!("Library scan finished: {:?}", summary);
        handle.library_updated();
        // Java SettingsController queues freshly scanned songs for background
        // metadata/analysis (`queueSongIfNeeded`); the library-wide sweep has
        // the same effect for every unenriched song.
        dj_state.dj_enrichment.queue_all_unenriched(&dj_state).await;
    });
}

fn is_admin_or_forbidden(ctx: &AuthContext) -> Option<Response> {
    if ctx.is_admin {
        None
    } else {
        Some(StatusCode::FORBIDDEN.into_response())
    }
}

/// `POST /api/settings/{profileId}/scanLibrary`
pub async fn scan_library(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let has_directory = query
        .get("directoryId")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let dir_path = match directory_path_from_query(&state, &query, true).await {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    spawn_full_scan(&state, dir_path.map(PathBuf::from));
    let msg = if has_directory {
        "Scan started for directory"
    } else {
        "Full scan started"
    };
    ok(msg)
}

/// `POST /api/settings/{profileId}/resetLibrary`
pub async fn reset_library(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let mut s = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("resetLibrary: settings load failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to reset music library: settings unavailable",
            );
        }
    };
    s.library_path = Some(state.config.default_music_path.clone());
    if let Err(e) = settings_repo::save_settings(&state.settings, &s).await {
        tracing::error!("resetLibrary: settings save failed: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to reset music library: settings unavailable",
        );
    }
    tracing::info!(
        "Music library reset to default: {}",
        state.config.default_music_path
    );
    ok(s)
}

/// `POST /api/settings/clearPlaybackHistory/{profileId}`
pub async fn clear_playback_history(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
) -> Response {
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    match playback_repo::clear_history(&state.music_db, profile_id).await {
        Ok(()) => ok("Playback history cleared"),
        Err(e) => {
            tracing::error!(
                "clearPlaybackHistory failed for profile {}: {}",
                profile_id,
                e
            );
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to clear playback history",
            )
        }
    }
}

/// `POST /api/settings/{profileId}/clearSongs`
pub async fn clear_songs(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let has_directory = query
        .get("directoryId")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let dir_path = match directory_path_from_query(&state, &query, false).await {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match scanner::clear_songs(&state.music_db, &artwork_dir(&state), dir_path.as_deref()).await {
        Ok(()) => {
            let msg = if has_directory {
                "Songs cleared for directory"
            } else {
                "All songs cleared"
            };
            tracing::info!("{} from database.", msg);
            state.music.library_updated();
            ok(msg)
        }
        Err(e) => {
            tracing::error!("Failed to clear songs DB: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to clear songs")
        }
    }
}

/// `POST /api/settings/{profileId}/reloadMetadata`
pub async fn reload_metadata(
    State(_state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let has_directory = match crate::http::query_long(&query, "directoryId") {
        Ok(value) => value.is_some(),
        Err(resp) => return resp,
    };
    // Matches Java `reloadAllSongsMetadata` (logs only; per-song rescan exists via rescan-song).
    let msg = if has_directory {
        "Metadata reload started for directory"
    } else {
        "Metadata reload started"
    };
    tracing::info!("{}", msg);
    ok(msg)
}

/// Delete songs whose files no longer exist on disk; returns how many were removed.
async fn remove_orphans(state: &AppState, root: Option<&PathBuf>) -> usize {
    let Some(root) = root else {
        tracing::warn!("[OrphanCleanup] No library path configured — skipping orphan removal.");
        return 0;
    };
    scanner::clean_orphan_songs(&state.music_db, root, &artwork_dir(state)).await
}

/// `POST /api/settings/{profileId}/cleanOrphans`
pub async fn clean_orphans(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let root = library_root(&state).await;
        let removed = remove_orphans(&state, root.as_ref()).await;
        tracing::info!("Orphan cleanup removed {} song row(s)", removed);
        state.music.library_updated();
    });
    ok("Orphan cleanup started")
}

/// `POST /api/settings/{profileId}/deleteDuplicates`
pub async fn delete_duplicates(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let dry_run = query
        .get("dryRun")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let has_directory = query
        .get("directoryId")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let dir_path = match directory_path_from_query(&state, &query, false).await {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let target = if has_directory {
        "for directory"
    } else {
        "for all music"
    };
    let msg = format!(
        "{} {target}",
        if dry_run {
            "Duplicate scan started"
        } else {
            "Duplicate cleanup started"
        }
    );

    let state_clone = state.clone();
    tokio::spawn(async move {
        let settings = match settings_repo::get_or_create_settings(
            &state_clone.settings,
            &state_clone.config.default_music_path,
            &state_clone.config.default_video_path,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("[DuplicateCheck] settings load failed: {}", e);
                return;
            }
        };
        if settings
            .music_scan_threads
            .is_some_and(|threads| threads < 0)
        {
            tracing::info!(
                "Music scanning is disabled in system settings (musicScanThreads). Duplicate cleanup aborted."
            );
            return;
        }
        let Some(root) = settings
            .library_path
            .filter(|p| !p.trim().is_empty())
            .map(PathBuf::from)
        else {
            tracing::warn!("[DuplicateCheck] No music library path configured");
            return;
        };
        let artwork = artwork_dir(&state_clone);
        match scanner::delete_duplicate_songs(
            &state_clone.music_db,
            &root,
            &artwork,
            dir_path.as_deref(),
            dry_run,
        )
        .await
        {
            Ok(summary) => {
                tracing::info!(
                    "Duplicate cleanup finished (dryRun={}): scanned={} duplicates={} deleted={} orphansRemoved={}",
                    dry_run,
                    summary.scanned_files,
                    summary.duplicate_files,
                    summary.files_deleted,
                    summary.orphans_removed
                );
                if !dry_run {
                    state_clone.music.library_updated();
                }
            }
            Err(e) => tracing::error!("Duplicate cleanup failed: {}", e),
        }
    });
    ok(msg)
}

/// `POST /api/settings/{profileId}/rescan-song/{id}`
pub async fn rescan_song(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, id)): Path<(i64, i64)>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let Some(root) = library_root(&state).await else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to rescan song: Music library path is not configured.",
        );
    };
    match scanner::rescan_song(&state.music_db, &root, &artwork_dir(&state), id).await {
        Ok(()) => {
            tracing::info!("Rescan finished for song ID: {}", id);
            match music_repo::find_song(&state.music_db, id).await {
                Ok(Some(song)) => {
                    match state
                        .dj_enrichment
                        .queue_song_if_needed(&state, &song)
                        .await
                    {
                        Ok(true) => tracing::info!(
                            "Queued song {} for background metadata/analysis after rescan",
                            id
                        ),
                        Ok(false) => tracing::debug!(
                            "Song {} is already metadata/analysis complete after rescan",
                            id
                        ),
                        Err(e) => tracing::warn!(
                            "Could not evaluate DJ enrichment need for song {}: {}",
                            id,
                            e
                        ),
                    }
                }
                Ok(None) => tracing::warn!(
                    "Rescanned song {} disappeared before enrichment queue check",
                    id
                ),
                Err(e) => tracing::warn!(
                    "Could not load rescanned song {} for enrichment queue check: {}",
                    id,
                    e
                ),
            }
            ok("Rescan started")
        }
        Err(e) => {
            tracing::error!("Failed to rescan song {}: {}", id, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to rescan song: {e}"),
            )
        }
    }
}

/// `DELETE /api/settings/{profileId}/songs/{id}` (`SongService.deleteSong`).
pub async fn delete_song(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, id)): Path<(i64, i64)>,
) -> Response {
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let Some(song) = music_repo::find_song(&state.music_db, id)
        .await
        .unwrap_or(None)
    else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to delete song: Song with ID {id} not found."),
        );
    };
    let Some(root) = library_root(&state).await else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete song: Music library path is not configured.",
        );
    };
    let Some(rel) = song.path.clone().filter(|p| !p.trim().is_empty()) else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete song: missing path",
        );
    };
    let artwork_rel = song.artwork_path.clone();
    // delete(song): remove history for all profiles + playlist links, then the row.
    if let Err(e) =
        playback_repo::delete_history_by_song_for_all_profiles(&state.music_db, id).await
    {
        tracing::error!("Failed to remove history for song {}: {}", id, e);
    }
    if let Err(e) = music_repo::remove_song_from_all_playlists(&state.music_db, id).await {
        tracing::error!("Failed to remove song {} from playlists: {}", id, e);
    }
    if let Err(e) = music_repo::delete_song_row(&state.music_db, id).await {
        tracing::error!("Failed to delete song {}: {}", id, e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to delete song: {e}"),
        );
    }
    let abs = root.join(&rel);
    match tokio::fs::remove_file(&abs).await {
        Ok(()) => tracing::info!("Successfully deleted physical file: {}", abs.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!("Physical file not found for deletion: {}", abs.display());
        }
        Err(e) => {
            tracing::error!("Error deleting physical file {}: {}", abs.display(), e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to delete physical file: {e}"),
            );
        }
    }
    if let Some(ap) = artwork_rel {
        jmedia_music::artwork::delete_if_unreferenced(&state.music_db, &artwork_dir(&state), &ap)
            .await;
    }
    tracing::info!("Song deleted with ID: {}", id);
    ok("Song deleted")
}

/// `POST /api/settings/{profileId}/fixAlbums`
pub async fn fix_albums(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Some(resp) = is_admin_or_forbidden(&ctx) {
        return resp;
    }
    let state_clone = state.clone();
    tokio::spawn(async move {
        fix_albums_task(&state_clone).await;
    });
    ok("Album fix started")
}

async fn fix_albums_task(state: &AppState) {
    let Some(root) = library_root(state).await else {
        tracing::warn!("[FixAlbums] No music library path configured");
        return;
    };
    let songs = music_repo::find_all_songs(&state.music_db)
        .await
        .unwrap_or_default();
    let broken: Vec<music_repo::SongRow> = songs
        .into_iter()
        .filter(|s| {
            let album = s.album.as_deref().unwrap_or("");
            album.trim().is_empty() || album == "Unknown Album"
        })
        .collect();
    tracing::info!(
        "[FixAlbums] Found {} songs with missing album.",
        broken.len()
    );
    let mut fixed_from_tag = 0i64;
    let mut fixed_from_dir = 0i64;
    let mut marked_na = 0i64;
    let mut changed_ids: Vec<i64> = Vec::new();
    for mut song in broken {
        let rel = song.path.clone().unwrap_or_default();
        let file = root.join(&rel);
        let meta = tokio::fs::metadata(&file)
            .await
            .ok()
            .filter(|m| m.is_file());
        if meta.is_none() {
            song.album = Some("N/A".to_string());
            if music_repo::save_song(&state.music_db, &mut song)
                .await
                .is_ok()
            {
                changed_ids.push(song.id);
            }
            marked_na += 1;
            continue;
        }
        let path_for_task = file.clone();
        let file_name = file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent_dir = file
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent_for_task = parent_dir.clone();
        let album_from_tag = tokio::task::spawn_blocking(move || {
            jmedia_music::tags::read_metadata(&path_for_task, &file_name, &parent_for_task)
                .map(|m| m.album)
        })
        .await
        .ok()
        .flatten()
        .filter(|a| !a.trim().is_empty() && a != "Unknown Album");
        if let Some(album) = album_from_tag {
            song.album = Some(album);
            if music_repo::save_song(&state.music_db, &mut song)
                .await
                .is_ok()
            {
                changed_ids.push(song.id);
            }
            fixed_from_tag += 1;
            continue;
        }
        let lower = parent_dir.trim().to_ascii_lowercase();
        let is_disc_dir = ["cd", "disc", "disk"].iter().any(|p| {
            lower
                .strip_prefix(p)
                .map(|r| !r.trim().is_empty() && r.trim().chars().all(|c| c.is_ascii_digit()))
                .unwrap_or(false)
        });
        if !parent_dir.trim().is_empty() && !is_disc_dir {
            song.album = Some(parent_dir.trim().to_string());
            if music_repo::save_song(&state.music_db, &mut song)
                .await
                .is_ok()
            {
                changed_ids.push(song.id);
            }
            fixed_from_dir += 1;
        } else {
            song.album = Some("N/A".to_string());
            if music_repo::save_song(&state.music_db, &mut song)
                .await
                .is_ok()
            {
                changed_ids.push(song.id);
            }
            marked_na += 1;
        }
    }
    // Refresh the enrichment cache with corrected albums.
    for id in changed_ids {
        if let Ok(Some(song)) = music_repo::find_song(&state.music_db, id).await {
            let key =
                music_repo::enrichment_cache_key(song.artist.as_deref(), song.title.as_deref());
            if let Err(e) = music_repo::save_enrichment(
                &state.music_db,
                &key,
                song.artist.as_deref(),
                song.title.as_deref(),
                song.album.as_deref(),
                song.genre.as_deref(),
                song.release_date.as_deref(),
                song.bpm,
                song.artwork_path.as_deref(),
            )
            .await
            {
                tracing::warn!("[FixAlbums] Failed to cache album fix for {}: {}", key, e);
            }
        }
    }
    tracing::info!(
        "[FixAlbums] Done. Fixed via tag: {}, via directory: {}, marked N/A: {}",
        fixed_from_tag,
        fixed_from_dir,
        marked_na
    );
    state.music.library_updated();
}
