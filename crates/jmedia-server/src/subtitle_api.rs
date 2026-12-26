//! Subtitle endpoints — port of `API/Rest/SubtitleAPI.java`:
//!  - `GET  /api/video/subtitles/{videoId}` — tracks with preference sorting + on-demand discovery
//!  - `GET  /api/video/subtitles/track/{trackId}` — WebVTT stream (external conversion or ffmpeg extraction)
//!  - `GET  /api/video/subtitles/track/{trackId}/raw` — raw ASS/SSA stream
//!  - `GET  /api/video/subtitles/{videoId}/local-files` — subtitle files in the video's folder
//!  - `POST /api/video/subtitles/{videoId}/add-local` — attach an existing local subtitle file
//!  - `POST /api/video/subtitles/{videoId}/upload` — base64 upload saved next to the video
//!  - `POST /api/video/subtitles/preference` — user subtitle preferences
//!  - `POST /api/video/subtitles/per-video-preference` — per-video track choice
//!  - AI generation/translation endpoints are wired to return the Java "sidecar
//!    unavailable" responses until the Parakeet/NLLB sidecar lands (Phase 6).
//!
//! Deferrals: keyframe-aligned seek snapping for copy-mode streams (cues are shifted
//! by the requested offset). Embedded PGS tracks are OCR'd via Tesseract (cached);
//! non-PGS bitmap rows (DVD/DVB) keep the Java fallback NOTE VTT.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine as _;
use jmedia_core::subtitle::{
    SubtitlePrefs, TrackView, apply_ass_offset, apply_vtt_offset, convert_ass_to_vtt,
    convert_srt_to_vtt, decode_subtitle_bytes, extract_language_and_tags, is_close_language_match,
    map_to_three_letter_language, track_score,
};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SubtitleTrackInput, SubtitleTrackRow, VideoRow};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::AppState;
use crate::middleware::AuthContext;

type Q = HashMap<String, String>;

const MAX_SUBTITLE_BASE64_LENGTH: usize = 40_000_000;
const SUPPORTED_SUBTITLE_FORMATS: &[&str] = &["srt", "vtt", "ass", "ssa", "sub", "idx"];

fn plain(status: StatusCode, body: impl Into<String>) -> Response {
    (status, body.into()).into_response()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn truthy(value: Option<&str>) -> bool {
    // JAX-RS Boolean conversion is case-insensitive `true` only.
    value.is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

async fn library_path(state: &AppState) -> Option<String> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
}

/// Resolve `video.path` (absolute or relative to the configured library root).
async fn resolve_video_path(state: &AppState, video_path: &str) -> Option<PathBuf> {
    if video_path.trim().is_empty() {
        return None;
    }
    let raw = PathBuf::from(video_path);
    if raw.is_absolute() {
        return Some(raw);
    }
    let lib = library_path(state).await?;
    Some(PathBuf::from(lib).join(raw))
}

/// `SubtitleAPI.effectiveStreamStart`: the copy-mode stream snaps a seek to the
/// previous keyframe, so cues must shift by that same position.
async fn effective_stream_start(
    state: &AppState,
    track: &SubtitleTrackRow,
    requested_start: f64,
) -> f64 {
    if requested_start <= 0.0 {
        return requested_start;
    }
    let Some(video_id) = track.video_id else {
        return requested_start;
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(video)) => video,
        Ok(None) => return requested_start,
        Err(e) => {
            tracing::warn!(
                "Could not resolve keyframe-aligned start for subtitle track {} at {}s: {}",
                track.id,
                requested_start,
                e
            );
            return requested_start;
        }
    };
    let Some(video_path) = video.path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return requested_start;
    };
    match resolve_video_path(state, video_path).await {
        Some(source) => {
            state
                .keyframe_index
                .snap_to_keyframe(&source, requested_start)
                .await
        }
        None => {
            tracing::warn!(
                "Could not resolve keyframe-aligned start for subtitle track {} at {}s: no video library path configured",
                track.id,
                requested_start
            );
            requested_start
        }
    }
}

fn track_dto(track: &SubtitleTrackRow, preferred_id: Option<i64>) -> Value {
    let is_default = match preferred_id {
        Some(pid) => track.id == pid,
        None => track.is_default,
    };
    json!({
        "id": track.id,
        "filename": track.filename,
        "languageCode": track.language_code,
        "language": track.language_code,
        "languageName": track.language_name,
        "displayName": track.display_name,
        "format": track.format,
        "isForced": track.is_forced,
        "isSDH": track.is_sdh,
        "isDefault": is_default,
        "isEmbedded": track.is_embedded,
        "isManual": track.is_manual.unwrap_or(false),
    })
}

fn track_view(track: &SubtitleTrackRow) -> TrackView<'_> {
    TrackView {
        language_code: track.language_code.as_deref(),
        format: track.format.as_deref(),
        is_embedded: track.is_embedded,
        is_forced: track.is_forced,
        is_sdh: track.is_sdh,
        is_default: track.is_default,
    }
}

fn score_track(track: &SubtitleTrackRow, prefs: &SubtitlePrefs) -> i32 {
    track_score(&track_view(track), prefs)
}

async fn load_prefs(state: &AppState, user_id: Option<i64>) -> SubtitlePrefs {
    match video_repo::get_user_subtitle_prefs(&state.video_db, user_id).await {
        Ok(Some(row)) => SubtitlePrefs {
            preferred_language: row.preferred_language,
            enable_auto_selection: row.enable_auto_selection,
            prefer_forced_subtitles: row.prefer_forced_subtitles,
            prefer_sdh_subtitles: row.prefer_sdh_subtitles,
            subtitle_style: row
                .subtitle_style
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "default".to_string()),
            subtitle_appearance: row.subtitle_appearance,
        },
        Ok(None) => SubtitlePrefs::default(),
        Err(e) => {
            tracing::warn!("Subtitle preferences load failed: {}", e);
            SubtitlePrefs::default()
        }
    }
}

fn language_codes_match(left: &str, right: &str) -> bool {
    let left = left.trim();
    let right = right.trim();
    if left.is_empty() || right.is_empty() {
        return false;
    }
    left.eq_ignore_ascii_case(right) || is_close_language_match(left, right)
}

fn is_unknown_language(code: &str) -> bool {
    let code = code.trim();
    code.is_empty() || code.eq_ignore_ascii_case("und") || code.eq_ignore_ascii_case("unknown")
}

/// Returns the subtitle track id that should be selected automatically.
///
/// The optimizer preference model is:
/// 1. an explicit per-video choice (0 means explicitly Off),
/// 2. the user's preferred subtitle language when the video's audio language is
///    known and differs from that language (e.g. Japanese audio -> English
///    subtitles), falling back to the best non-audio-language track,
/// 3. otherwise no automatic subtitle selection (the player shows Off unless
///    the video has a locally saved choice).
fn select_best_track(
    video: Option<&VideoRow>,
    tracks: &[SubtitleTrackRow],
    per_video_track_id: Option<i64>,
    prefs: &SubtitlePrefs,
) -> Option<i64> {
    if tracks.is_empty() {
        return None;
    }
    // Priority 1: explicit per-video choice.
    if let Some(pid) = per_video_track_id {
        if pid == 0 {
            return None;
        }
        if let Some(t) = tracks.iter().find(|t| t.id == pid) {
            return Some(t.id);
        }
    }
    let audio_lang = video
        .and_then(|v| v.primary_audio_language.as_deref())
        .map(str::trim)
        .filter(|code| !is_unknown_language(code));
    let preferred_lang = prefs
        .preferred_language
        .as_deref()
        .map(str::trim)
        .filter(|code| !is_unknown_language(code));

    // Priority 2: audio-language mismatch auto-selection.
    if prefs.enable_auto_selection
        && let (Some(audio_lang), Some(preferred_lang)) = (audio_lang, preferred_lang)
        && !language_codes_match(audio_lang, preferred_lang)
    {
        let mut preferred_matches: Vec<&SubtitleTrackRow> = tracks
            .iter()
            .filter(|t| {
                t.language_code
                    .as_deref()
                    .is_some_and(|code| language_codes_match(code, preferred_lang))
            })
            .collect();
        if !preferred_matches.is_empty() {
            preferred_matches.sort_by_key(|t| std::cmp::Reverse(score_track(t, prefs)));
            return preferred_matches.first().map(|t| t.id);
        }
        let mut other_language: Vec<&SubtitleTrackRow> = tracks
            .iter()
            .filter(|t| {
                t.language_code.as_deref().is_some_and(|code| {
                    !is_unknown_language(code) && !language_codes_match(code, audio_lang)
                })
            })
            .collect();
        if !other_language.is_empty() {
            other_language.sort_by_key(|t| std::cmp::Reverse(score_track(t, prefs)));
            return other_language.first().map(|t| t.id);
        }
    }
    None
}

/// Fetch tracks, apply preference sorting and pick the preferred track; returns
/// `(sorted_tracks, preferred_id)`.
async fn sorted_tracks_with_preference(
    state: &AppState,
    video: Option<&VideoRow>,
    video_id: i64,
    user_id: Option<i64>,
) -> Result<(Vec<SubtitleTrackRow>, Option<i64>), sqlx::Error> {
    let mut tracks = video_repo::list_active_subtitle_tracks(&state.video_db, video_id).await?;
    let prefs = load_prefs(state, user_id).await;
    let per_video = video_repo::get_per_video_subtitle_pref(&state.video_db, user_id, video_id)
        .await
        .unwrap_or(None);
    tracks.sort_by_key(|t| std::cmp::Reverse(score_track(t, &prefs)));
    let preferred = select_best_track(video, &tracks, per_video, &prefs);
    Ok((tracks, preferred))
}

fn tracks_response(
    message: Option<&str>,
    tracks: &[SubtitleTrackRow],
    preferred_id: Option<i64>,
) -> Value {
    let dtos: Vec<Value> = tracks.iter().map(|t| track_dto(t, preferred_id)).collect();
    match message {
        Some(msg) => json!({
            "message": msg,
            "tracks": dtos,
            "preferredTrackId": preferred_id,
        }),
        None => json!({
            "tracks": dtos,
            "preferredTrackId": preferred_id,
        }),
    }
}

// ---------------------------------------------------------------- track listing

/// `GET /api/video/subtitles/{videoId}?refresh=`
pub async fn get_subtitle_tracks(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let user_id = Some(ctx.user_id);
    let refresh = truthy(q.get("refresh").map(String::as_str));
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("Subtitle tracks: video lookup failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load subtitle tracks",
            );
        }
    };
    let mut tracks = match video_repo::list_active_subtitle_tracks(&state.video_db, video_id).await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("Subtitle tracks load failed for video {}: {}", video_id, e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load subtitle tracks",
            );
        }
    };
    if (tracks.is_empty() || refresh)
        && let Some(video) = video.as_ref()
        && let Some(video_path) = video.path.as_deref()
    {
        tracing::info!(
            "{} subtitle tracks for video {}, attempting on-demand discovery for embedded/external tracks...",
            if refresh { "Refreshing" } else { "No" },
            video_id
        );
        if let Some(abs) = resolve_video_path(&state, video_path).await
            && tokio::fs::metadata(&abs)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
        {
            let discovered =
                jmedia_video::scanner::refresh_tracks_for_video(&state.video_db, &abs, video_id)
                    .await;
            tracing::info!(
                "On-demand discovery found {} new tracks for video {}",
                discovered,
                video_id
            );
            tracks = match video_repo::list_active_subtitle_tracks(&state.video_db, video_id).await
            {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(
                        "Subtitle tracks reload failed for video {}: {}",
                        video_id,
                        e
                    );
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load subtitle tracks",
                    );
                }
            };
        }
    }

    let prefs = load_prefs(&state, user_id).await;
    let per_video = video_repo::get_per_video_subtitle_pref(&state.video_db, user_id, video_id)
        .await
        .unwrap_or(None);
    tracks.sort_by_key(|t| std::cmp::Reverse(score_track(t, &prefs)));
    let preferred = select_best_track(video.as_ref(), &tracks, per_video, &prefs);
    let dtos: Vec<Value> = tracks.iter().map(|t| track_dto(t, preferred)).collect();
    let mut body = tracks_response(None, &tracks, preferred);
    body["tracks"] = Value::Array(dtos);
    body["videoId"] = json!(video_id);
    body["preferredTrackOff"] = json!(per_video == Some(0));
    body["perVideoTrackId"] = match per_video {
        Some(id) if id > 0 => json!(id),
        _ => Value::Null,
    };
    (StatusCode::OK, Json(body)).into_response()
}

/// `GET /api/video/subtitles/{videoId}/local-files`
pub async fn local_files(State(state): State<AppState>, AxPath(video_id): AxPath<i64>) -> Response {
    let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
        return plain(StatusCode::NOT_FOUND, "Video not found");
    };
    let Some(video_path) = video.path.as_deref() else {
        tracing::warn!(
            "Video path is null for video {}; returning no local subtitle files",
            video_id
        );
        return Json(Vec::<Value>::new()).into_response();
    };
    let Some(abs) = resolve_video_path(&state, video_path).await else {
        tracing::warn!(
            "Video path is empty for video {}; returning no local subtitle files",
            video_id
        );
        return Json(Vec::<Value>::new()).into_response();
    };
    let Some(dir) = abs.parent() else {
        return Json(Vec::<Value>::new()).into_response();
    };
    let mut entries: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) => {
            tracing::warn!("Failed to scan subtitle files in {}: {}", dir.display(), e);
            return Json(Vec::<Value>::new()).into_response();
        }
    };
    loop {
        let entry = match rd.next_entry().await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(
                    "Failed to read subtitle directory entry in {}: {}",
                    dir.display(),
                    e
                );
                break;
            }
        };
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Java `EnhancedSubtitleMatcher.scanAllSubtitleFiles` uses its
        // SUPPORTED_FORMATS list (srt/vtt/ass/ssa), not the upload allow-list.
        if !jmedia_core::video::is_discoverable_subtitle_filename(&name) {
            continue;
        }
        let size = tokio::fs::metadata(entry.path())
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        entries.push((name, entry.path(), size));
    }
    entries.sort_by_key(|a| a.0.to_lowercase());
    let files: Vec<Value> = entries
        .into_iter()
        .map(|(filename, full_path, size)| {
            let tags = extract_language_and_tags(&filename);
            let format = jmedia_core::video::subtitle_file_extension(&filename);
            json!({
                "filename": filename,
                "fullPath": full_path.to_string_lossy().to_string(),
                "languageName": tags.language_name,
                "format": format,
                "fileSize": size,
            })
        })
        .collect();
    (StatusCode::OK, Json(files)).into_response()
}

/// `POST /api/video/subtitles/{videoId}/add-local`
pub async fn add_local(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(video_id): AxPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    let user_id = Some(ctx.user_id);
    let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
        return plain(StatusCode::NOT_FOUND, "Video not found");
    };
    let Some(file_path) = body
        .get("filePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return plain(StatusCode::BAD_REQUEST, "filePath is required");
    };
    match add_local_inner(&state, &video, file_path).await {
        Ok(()) => {
            let (tracks, preferred) = match sorted_tracks_with_preference(
                &state,
                Some(&video),
                video_id,
                user_id,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!("Failed to load subtitle tracks after add-local: {}", e);
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to add local subtitle",
                    );
                }
            };
            let msg = format!(
                "Manually added subtitle track: {} to video: {}",
                file_path,
                video.title.clone().unwrap_or_default()
            );
            tracing::info!("{}", msg);
            (
                StatusCode::OK,
                Json(tracks_response(
                    Some("Subtitle added successfully"),
                    &tracks,
                    preferred,
                )),
            )
                .into_response()
        }
        Err(message) => {
            tracing::error!(
                "Failed to add local subtitle for video {}: {}",
                video_id,
                message
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to add local subtitle",
            )
        }
    }
}

async fn add_local_inner(
    state: &AppState,
    video: &VideoRow,
    file_path: &str,
) -> Result<(), String> {
    let Some(video_path) = video.path.as_deref() else {
        return Err("Video path is missing".to_string());
    };
    let Some(resolved_video) = resolve_video_path(state, video_path).await else {
        return Err("Cannot determine video directory".to_string());
    };
    let Some(video_dir) = resolved_video.parent().map(Path::to_path_buf) else {
        return Err("Cannot determine video directory".to_string());
    };
    let candidate = PathBuf::from(file_path);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        video_dir.join(candidate)
    };
    let path = tokio::fs::canonicalize(&candidate)
        .await
        .map_err(|e| format!("File does not exist: {file_path}: {e}"))?;
    let canonical_dir = match tokio::fs::canonicalize(&video_dir).await {
        Ok(d) => d,
        Err(_) => video_dir.clone(),
    };
    if !path.starts_with(&canonical_dir) {
        return Err("Subtitle file must be located in the video directory".to_string());
    }
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    if !SUPPORTED_SUBTITLE_FORMATS.contains(&ext.as_str()) {
        return Err(format!(
            "Unsupported subtitle format: {ext}. Supported: srt, vtt, ass, ssa, sub, idx"
        ));
    }
    let canonical_str = path.to_string_lossy().to_string();
    let existing = video_repo::list_subtitle_tracks(&state.video_db, video.id)
        .await
        .map_err(|e| e.to_string())?;
    let is_dup = existing.iter().any(|t| {
        let Some(fp) = t.full_path.as_deref() else {
            return false;
        };
        fp == file_path || fp == canonical_str || fp.eq_ignore_ascii_case(&canonical_str)
    });
    if is_dup {
        return Ok(());
    }
    let tags = extract_language_and_tags(&filename);
    let display_name = if tags.display_name.is_empty() || tags.display_name == "Unknown" {
        format!("{filename} (Manual)")
    } else {
        tags.display_name.clone()
    };
    let input = SubtitleTrackInput {
        filename: Some(filename),
        full_path: Some(canonical_str),
        format: Some(ext),
        language_code: tags.language_code.clone(),
        language_name: tags.language_name.clone(),
        display_name: Some(display_name),
        is_forced: tags.forced,
        is_sdh: tags.sdh,
        is_default: false,
        is_embedded: false,
        track_index: None,
        codec: None,
        ..Default::default()
    };
    video_repo::insert_subtitle_track(&state.video_db, video.id, &input, true)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// `POST /api/video/subtitles/{videoId}/upload` — JSON body carries base64 content.
pub async fn upload_subtitle(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(video_id): AxPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    let user_id = Some(ctx.user_id);
    let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
        return plain(StatusCode::NOT_FOUND, "Video not found");
    };
    let content = body.get("content").and_then(Value::as_str).unwrap_or("");
    let filename = body.get("filename").and_then(Value::as_str).unwrap_or("");
    let language = body.get("language").and_then(Value::as_str).unwrap_or("");
    let language_name = body
        .get("languageName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if content.trim().is_empty() {
        return plain(StatusCode::BAD_REQUEST, "File content is required");
    }
    if filename.trim().is_empty() {
        return plain(StatusCode::BAD_REQUEST, "Filename is required");
    }
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    if !SUPPORTED_SUBTITLE_FORMATS.contains(&ext.as_str()) {
        return plain(
            StatusCode::BAD_REQUEST,
            format!("Unsupported subtitle format: {ext}. Supported: srt, vtt, ass, ssa, sub, idx"),
        );
    }
    let payload = content.split_once(',').map(|(_, p)| p).unwrap_or(content);
    if payload.len() > MAX_SUBTITLE_BASE64_LENGTH {
        return plain(StatusCode::BAD_REQUEST, "Subtitle file too large");
    }
    let file_bytes = match base64::engine::general_purpose::STANDARD.decode(payload) {
        Ok(bytes) => bytes,
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Invalid subtitle file content"),
    };
    let lang_code = if language.trim().is_empty() {
        "und".to_string()
    } else {
        map_to_three_letter_language(language)
    };
    let Some(video_path) = video.path.as_deref() else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot determine video directory",
        );
    };
    let Some(resolved_video) = resolve_video_path(&state, video_path).await else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot determine video directory",
        );
    };
    let Some(video_dir) = resolved_video.parent().map(Path::to_path_buf) else {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot determine video directory",
        );
    };
    let file_name_only = resolved_video
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let video_basename = file_name_only
        .rsplit_once('.')
        .map(|(stem, _)| stem.to_string())
        .unwrap_or(file_name_only);
    let mut save_filename = format!("{video_basename}.upload.{lang_code}.{ext}");
    let mut target_path = video_dir.join(&save_filename);
    let mut counter = 1;
    while tokio::fs::try_exists(&target_path).await.unwrap_or(false) && counter < 10_000 {
        save_filename = format!("{video_basename}.upload.{lang_code}_{counter}.{ext}");
        target_path = video_dir.join(&save_filename);
        counter += 1;
    }
    if let Err(e) = tokio::fs::create_dir_all(&video_dir).await {
        tracing::error!(
            "Subtitle upload: cannot create {}: {}",
            video_dir.display(),
            e
        );
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Subtitle upload failed");
    }
    if let Err(e) = tokio::fs::write(&target_path, &file_bytes).await {
        tracing::error!(
            "Subtitle upload: cannot write {}: {}",
            target_path.display(),
            e
        );
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Subtitle upload failed");
    }
    let display_name = if language_name.trim().is_empty() {
        save_filename.clone()
    } else {
        language_name.to_string()
    };
    let input = SubtitleTrackInput {
        filename: Some(save_filename.clone()),
        full_path: Some(target_path.to_string_lossy().to_string()),
        format: Some(ext.clone()),
        file_size: Some(file_bytes.len() as i64),
        language_code: Some(lang_code),
        language_name: Some(language_name.to_string()),
        display_name: Some(display_name),
        is_default: false,
        is_embedded: false,
        ..Default::default()
    };
    if let Err(e) = video_repo::insert_subtitle_track(&state.video_db, video_id, &input, true).await
    {
        tracing::error!(
            "Subtitle upload: track insert failed for video {}: {}",
            video_id,
            e
        );
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Subtitle upload failed");
    }
    tracing::info!(
        "Subtitle uploaded for video {}: {}",
        video_id,
        save_filename
    );
    let (tracks, preferred) =
        match sorted_tracks_with_preference(&state, Some(&video), video_id, user_id).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("Subtitle upload: tracks reload failed: {}", e);
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Subtitle upload failed");
            }
        };
    (
        StatusCode::OK,
        Json(tracks_response(
            Some("Subtitle uploaded successfully"),
            &tracks,
            preferred,
        )),
    )
        .into_response()
}

// ---------------------------------------------------------------- subtitle streaming

fn is_pgs(track: &SubtitleTrackRow) -> bool {
    let codec = track.codec.as_deref().unwrap_or("").to_lowercase();
    let format = track.format.as_deref().unwrap_or("").to_lowercase();
    matches!(
        codec.as_str(),
        "pgs" | "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvdsub" | "dvb_subtitle" | "xsub"
    ) || format == "pgs"
}

/// `PgsOcrService.isPgsCodec(track.codec) || "pgs".equals(track.format)`.
fn is_pgs_ocr_track(track: &SubtitleTrackRow) -> bool {
    crate::pgs_ocr::is_pgs_track_codec_or_format(track.codec.as_deref(), track.format.as_deref())
}

/// Read a subtitle file, transparently decompressing gzip / zip-wrapped content
/// (`SubtitleFormatConverter.readSubtitleFile`).
pub(crate) async fn read_subtitle_bytes(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    let raw = tokio::fs::read(path).await?;
    decompress_subtitle_bytes(raw).await
}

async fn decompress_subtitle_bytes(raw: Vec<u8>) -> Result<Vec<u8>, std::io::Error> {
    if raw.len() >= 4 && raw[0] == 0x50 && raw[1] == 0x4B && raw[2] == 0x03 && raw[3] == 0x04 {
        return tokio::task::spawn_blocking(move || {
            extract_zip_subtitle(&raw)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })
        .await
        .map_err(|e| std::io::Error::other(format!("zip extraction task failed: {e}")))?;
    }
    if raw.len() >= 2 && raw[0] == 0x1F && raw[1] == 0x8B {
        return tokio::task::spawn_blocking(move || {
            let mut decoder = flate2::read::GzDecoder::new(&raw[..]);
            let mut out = Vec::new();
            decoder
                .read_to_end(&mut out)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            Ok(out)
        })
        .await
        .map_err(|e| std::io::Error::other(format!("gzip extraction task failed: {e}")))?;
    }
    Ok(raw)
}

fn extract_zip_subtitle(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|e| format!("invalid zip archive: {e}"))?;
    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("zip entry read failed: {e}"))?;
        if file.is_dir() {
            continue;
        }
        let name = file
            .name()
            .map_err(|e| format!("zip entry name invalid: {e}"))?
            .to_lowercase();
        if name.ends_with(".srt")
            || name.ends_with(".ass")
            || name.ends_with(".ssa")
            || name.ends_with(".vtt")
        {
            let mut out = Vec::new();
            file.read_to_end(&mut out)
                .map_err(|e| format!("zip entry decompress failed: {e}"))?;
            return Ok(out);
        }
    }
    Err("zip archive contains no subtitle files".to_string())
}

async fn extract_embedded_to_vtt(file: &Path, track_index: i64) -> Result<String, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-v")
        .arg("quiet")
        .arg("-i")
        .arg(file)
        .arg("-map")
        .arg(format!("0:{track_index}"))
        .arg("-f")
        .arg("webvtt")
        .arg("-")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("FFmpeg spawn failed: {e}")),
        Err(_) => return Err("FFmpeg subtitle extraction timed out".to_string()),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "FFmpeg failed to extract subtitle track {track_index} (exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

async fn extract_raw_embedded(file: &Path, track_index: i64) -> Result<String, String> {
    let temp_file = std::env::temp_dir().join(format!("subs_{}.ass", uuid::Uuid::new_v4()));
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-v")
        .arg("quiet")
        .arg("-y")
        .arg("-i")
        .arg(file)
        .arg("-map")
        .arg(format!("0:{track_index}"))
        .arg("-c:s")
        .arg("copy")
        .arg(&temp_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("FFmpeg spawn failed: {e}")),
        Err(_) => return Err("FFmpeg subtitle extraction timed out".to_string()),
    };
    let result = if !output.status.success() {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Err(format!(
            "FFmpeg failed to extract raw subtitle track {track_index} (exit {:?}): {}",
            output.status.code(),
            combined.trim()
        ))
    } else {
        match tokio::fs::read(&temp_file).await {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).to_string()),
            Err(e) => Err(format!("failed to read extracted subtitle: {e}")),
        }
    };
    if let Err(e) = tokio::fs::remove_file(&temp_file).await {
        tracing::warn!(
            "Failed to delete temp subtitle file {}: {}",
            temp_file.display(),
            e
        );
    }
    result
}

/// `GET /api/video/subtitles/track/{trackId}?start=&correction=&exact=`
pub async fn stream_subtitle(
    State(state): State<AppState>,
    AxPath(track_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let track = match video_repo::find_subtitle_track(&state.video_db, track_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "Subtitle track not found"),
        Err(e) => {
            tracing::error!("Subtitle track {} lookup failed: {}", track_id, e);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream subtitle",
            );
        }
    };
    let requested_offset = match crate::http::query_double(&q, "start") {
        Ok(value) => value.unwrap_or(0.0).max(0.0),
        Err(resp) => return resp,
    };
    let correction = match crate::http::query_double(&q, "correction") {
        Ok(value) => value.unwrap_or(0.0),
        Err(resp) => return resp,
    };
    let exact_param = q.get("exact").map(String::as_str).unwrap_or("");
    let exact_offset = exact_param.eq_ignore_ascii_case("true") || exact_param == "1";
    let offset = if exact_offset {
        requested_offset
    } else {
        effective_stream_start(&state, &track, requested_offset).await
    };
    tracing::info!(
        "Subtitle offset for track {}: requested={} exact={} used={}",
        track_id,
        requested_offset,
        exact_offset,
        offset
    );
    let external_shift = -offset + correction;

    let content_result: Result<String, String> = if track.is_embedded {
        let pgs_ocr = is_pgs_ocr_track(&track);
        let bitmap_fallback = !pgs_ocr && is_pgs(&track);
        let mut vtt = if pgs_ocr {
            // PGS bitmap track: OCR via Tesseract (cached per track). OCR can be
            // unavailable (no Tesseract, missing stream index, unreadable source);
            // return the fallback NOTE VTT so the player keeps playback intact.
            let video_path = match track.video_id {
                Some(video_id) => match video_repo::find_video(&state.video_db, video_id).await {
                    Ok(video) => video.and_then(|v| v.path),
                    Err(e) => {
                        tracing::warn!(
                            "PGS OCR: video lookup failed for track {} (video {}): {}",
                            track_id,
                            video_id,
                            e
                        );
                        None
                    }
                },
                None => None,
            };
            let pgs_input = crate::pgs_ocr::PgsTrackInput {
                id: Some(track.id),
                track_index: track.track_index,
                full_path: track.full_path.clone(),
                video_path,
                video_library_path: library_path(&state).await,
            };
            let ffmpeg = match crate::pgs_ocr::env_override("JMEDIA_FFMPEG_PATH") {
                Some(path) => Some(path),
                None => state.ffmpeg.find_ffmpeg_executable().await,
            };
            match crate::pgs_ocr::get_or_create_web_vtt(&pgs_input, ffmpeg.as_deref()).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        "PGS OCR unavailable for track {} ({}): {}",
                        track_id,
                        track.format.clone().unwrap_or_default(),
                        e
                    );
                    "WEBVTT\n\nNOTE OCR unavailable for this PGS track\n".to_string()
                }
            }
        } else if bitmap_fallback {
            // Non-PGS bitmap subtitles (DVD/DVB) are skipped at import; older rows
            // still return the fallback NOTE VTT.
            tracing::warn!(
                "PGS OCR unavailable for track {} ({}); returning fallback NOTE VTT",
                track_id,
                track.format.clone().unwrap_or_default()
            );
            "WEBVTT\n\nNOTE OCR unavailable for this PGS track\n".to_string()
        } else {
            let Some(track_index) = track.track_index else {
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream subtitle",
                );
            };
            let Some(video) = video_repo::find_video(&state.video_db, track.video_id.unwrap_or(0))
                .await
                .ok()
                .flatten()
            else {
                tracing::error!("Subtitle track {}: owning video not found", track_id);
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream subtitle",
                );
            };
            let Some(video_path) = video.path.as_deref().map(|p| p.to_string()) else {
                tracing::error!("Subtitle track {}: video has no path", track_id);
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream subtitle",
                );
            };
            let Some(abs) = resolve_video_path(&state, &video_path).await else {
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream subtitle",
                );
            };
            if !tokio::fs::metadata(&abs)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                tracing::error!(
                    "Subtitle extraction: video file not found: {}",
                    abs.display()
                );
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream subtitle",
                );
            }
            match extract_embedded_to_vtt(&abs, track_index).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!("Error streaming subtitle track {}: {}", track_id, e);
                    return plain(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to stream subtitle",
                    );
                }
            }
        };
        let effective_shift = -offset + correction;
        if effective_shift != 0.0 {
            vtt = apply_vtt_offset(&vtt, effective_shift);
        }
        Ok(vtt)
    } else {
        let Some(full_path) = track.full_path.as_deref() else {
            return plain(StatusCode::NOT_FOUND, "Subtitle file not found");
        };
        let path = PathBuf::from(full_path);
        if !tokio::fs::metadata(&path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return plain(StatusCode::NOT_FOUND, "Subtitle file not found");
        }
        match read_subtitle_bytes(&path).await {
            Err(e) => {
                tracing::error!("Error reading subtitle file {}: {}", path.display(), e);
                Err(e.to_string())
            }
            Ok(bytes) => {
                let format = track.format.clone().unwrap_or_default().to_lowercase();
                let content = decode_subtitle_bytes(&bytes);
                let converted = match format.as_str() {
                    "srt" => Ok(convert_srt_to_vtt(&content)),
                    "ass" | "ssa" => Ok(convert_ass_to_vtt(&content)),
                    "vtt" => {
                        if content.starts_with("WEBVTT") {
                            Ok(content)
                        } else {
                            Ok(convert_srt_to_vtt(&content))
                        }
                    }
                    _ => Err(format!("Unsupported subtitle format: {format}")),
                };
                match converted {
                    Ok(mut vtt) => {
                        if external_shift != 0.0 {
                            vtt = apply_vtt_offset(&vtt, external_shift);
                        }
                        Ok(vtt)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    };

    let mut webvtt = match content_result {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Error streaming subtitle track {}: {}", track_id, e);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream subtitle",
            );
        }
    };
    if webvtt.trim().is_empty() {
        webvtt =
            format!("WEBVTT\n\nNOTE Empty or invalid subtitle conversion for track {track_id}\n");
        tracing::warn!(
            "Subtitle track {} (format: {}) returned empty content. Fallback header provided.",
            track_id,
            track.format.clone().unwrap_or_default()
        );
    } else if webvtt.trim() == "WEBVTT" {
        webvtt = format!("WEBVTT\n\nNOTE Header-only content for track {track_id}\n");
        tracing::warn!(
            "Subtitle track {} (format: {}) returned header-only VTT content.",
            track_id,
            track.format.clone().unwrap_or_default()
        );
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(webvtt))
        .unwrap_or_else(|_| {
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream subtitle",
            )
        })
}

/// `GET /api/video/subtitles/track/{trackId}/raw?correction=` — raw ASS/SSA.
pub async fn stream_raw_subtitle(
    State(state): State<AppState>,
    AxPath(track_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let track = match video_repo::find_subtitle_track(&state.video_db, track_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "Subtitle track not found"),
        Err(e) => {
            tracing::error!("Raw subtitle track {} lookup failed: {}", track_id, e);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            );
        }
    };
    let correction = match crate::http::query_double(&q, "correction") {
        Ok(value) => value.unwrap_or(0.0),
        Err(resp) => return resp,
    };
    let format = track.format.clone().unwrap_or_default().to_lowercase();
    if format != "ass" && format != "ssa" {
        return plain(
            StatusCode::BAD_REQUEST,
            format!(
                "Raw subtitle endpoint only supports ASS/SSA format, got: {}",
                track.format.clone().unwrap_or_default().to_lowercase()
            ),
        );
    }
    let mut content = if track.is_embedded {
        let Some(track_index) = track.track_index else {
            tracing::error!(
                "Raw subtitle track {}: embedded track without track index",
                track_id
            );
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            );
        };
        let codec = track
            .codec
            .clone()
            .unwrap_or_else(|| format.clone())
            .to_lowercase();
        if codec != "ass" && codec != "ssa" {
            tracing::error!(
                "Raw subtitle track {}: codec is not ASS/SSA: {}",
                track_id,
                codec
            );
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            );
        }
        let video = match video_repo::find_video(&state.video_db, track.video_id.unwrap_or(0)).await
        {
            Ok(Some(v)) => v,
            _ => {
                tracing::error!("Raw subtitle track {}: owning video not found", track_id);
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream raw subtitle",
                );
            }
        };
        let Some(video_path) = video.path.as_deref() else {
            tracing::error!("Raw subtitle track {}: video has no path", track_id);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            );
        };
        let Some(abs) = resolve_video_path(&state, video_path).await else {
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            );
        };
        if !tokio::fs::metadata(&abs)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            tracing::error!(
                "Raw subtitle extraction: video file not found: {}",
                abs.display()
            );
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            );
        }
        match extract_raw_embedded(&abs, track_index).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("Error streaming raw subtitle track {}: {}", track_id, e);
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream raw subtitle",
                );
            }
        }
    } else {
        let Some(full_path) = track.full_path.as_deref() else {
            return plain(StatusCode::NOT_FOUND, "Subtitle file not found");
        };
        let path = PathBuf::from(full_path);
        if !tokio::fs::metadata(&path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return plain(StatusCode::NOT_FOUND, "Subtitle file not found");
        }
        match tokio::fs::read(&path).await {
            Ok(bytes) => decode_subtitle_bytes(&bytes),
            Err(e) => {
                tracing::error!("Error streaming raw subtitle track {}: {}", track_id, e);
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to stream raw subtitle",
                );
            }
        }
    };
    if content.trim().is_empty() {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "Empty subtitle content");
    }
    if correction != 0.0 {
        content = apply_ass_offset(&content, correction);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(content))
        .unwrap_or_else(|_| {
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream raw subtitle",
            )
        })
}

// ---------------------------------------------------------------- preferences

fn json_number(body: &Value, key: &str) -> Result<Option<i64>, ()> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_i64().map(Some).ok_or(()),
    }
}

/// `POST /api/video/subtitles/preference`
pub async fn set_subtitle_preference(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(body): Json<Value>,
) -> Response {
    let user_id = ctx.user_id;
    let current = load_prefs(&state, Some(user_id)).await;
    let preferred_language = match body.get("preferredLanguage") {
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(Value::Null) | None => current.preferred_language.clone(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "preferredLanguage must be a string or null",
            );
        }
    };
    let enable_auto_selection = match body.get("enableAutoSelection") {
        Some(value) => match value.as_bool() {
            Some(value) => value,
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "enableAutoSelection must be a boolean",
                );
            }
        },
        None => current.enable_auto_selection,
    };
    let prefer_forced = match body.get("preferForcedSubtitles") {
        Some(value) => match value.as_bool() {
            Some(value) => value,
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "preferForcedSubtitles must be a boolean",
                );
            }
        },
        None => current.prefer_forced_subtitles,
    };
    let prefer_sdh = match body.get("preferSDHSubtitles") {
        Some(value) => match value.as_bool() {
            Some(value) => value,
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "preferSDHSubtitles must be a boolean",
                );
            }
        },
        None => current.prefer_sdh_subtitles,
    };
    let style = match body.get("subtitleStyle") {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Null) | None => current.subtitle_style.clone(),
        Some(_) => {
            return json_error(StatusCode::BAD_REQUEST, "subtitleStyle must be a string");
        }
    };
    let appearance = match body.get("subtitleAppearance") {
        Some(Value::String(value)) => Some(value.clone()),
        Some(Value::Null) | None => current.subtitle_appearance.clone(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "subtitleAppearance must be a string or null",
            );
        }
    };
    match video_repo::upsert_user_subtitle_prefs(
        &state.video_db,
        Some(user_id),
        preferred_language.as_deref(),
        enable_auto_selection,
        prefer_forced,
        prefer_sdh,
        &style,
        appearance.as_deref(),
    )
    .await
    {
        Ok(()) => {
            tracing::info!(
                "Updated subtitle preferences for user {}: preferredLanguage={:?} autoSelection={}",
                user_id,
                preferred_language,
                enable_auto_selection
            );
            (
                StatusCode::OK,
                Json(json!({ "success": true, "message": "Subtitle preferences updated" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("Error updating subtitle preferences: {}", e);
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Error updating subtitle preferences",
            )
        }
    }
}

/// `POST /api/video/subtitles/per-video-preference`
pub async fn set_per_video_preference(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(body): Json<Value>,
) -> Response {
    let user_id = ctx.user_id;
    let video_id = match json_number(&body, "videoId") {
        Ok(Some(id)) => id,
        Ok(None) => return plain(StatusCode::BAD_REQUEST, "videoId is required"),
        Err(()) => return plain(StatusCode::BAD_REQUEST, "videoId must be a number"),
    };
    let track_id: Option<i64> = match body.get("trackId") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.eq_ignore_ascii_case("off") => Some(0),
        Some(Value::String(value)) => match value.trim().parse::<i64>() {
            Ok(id) if id >= 0 => Some(id),
            _ => {
                return plain(
                    StatusCode::BAD_REQUEST,
                    "trackId must be a non-negative number, 'off', or null",
                );
            }
        },
        Some(value) => match value.as_i64() {
            Some(id) if id >= 0 => Some(id),
            _ => {
                return plain(
                    StatusCode::BAD_REQUEST,
                    "trackId must be a non-negative number, 'off', or null",
                );
            }
        },
    };
    if let Some(tid) = track_id.filter(|id| *id > 0) {
        match video_repo::find_subtitle_track(&state.video_db, tid).await {
            Ok(Some(track)) if track.video_id == Some(video_id) => {}
            Ok(_) => {
                return plain(
                    StatusCode::BAD_REQUEST,
                    "trackId does not belong to the given video",
                );
            }
            Err(e) => {
                tracing::error!("Error validating per-video preference track: {}", e);
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Error storing per-video preference",
                );
            }
        }
    }
    match video_repo::set_per_video_subtitle_pref(&state.video_db, user_id, video_id, track_id)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "Stored per-video subtitle preference for user {} video {}: trackId={:?}",
                user_id,
                video_id,
                track_id
            );
            (
                StatusCode::OK,
                Json(json!({ "success": true, "message": "Per-video preference stored" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("Error storing per-video preference: {}", e);
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Error storing per-video preference",
            )
        }
    }
}

// ---------------------------------------------------------- AI subtitle operations

/// `POST /api/video/subtitles/{videoId}/generate?language=en&audioTrack=-1`
pub async fn generate_subtitle(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let audio_track_index = match crate::http::query_int(&q, "audioTrack") {
        Ok(value) => value.unwrap_or(-1) as i32,
        Err(resp) => return resp,
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(video)) => video,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("Subtitle generate: video lookup failed: {}", e);
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to start subtitle generation",
            );
        }
    };
    if !state.parakeet.is_parakeet_available().await {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "Parakeet is not available on this server",
        );
    }
    let language = q
        .get("language")
        .cloned()
        .unwrap_or_else(|| "en".to_string());
    state
        .parakeet
        .spawn_generate(video, language, audio_track_index);
    (
        StatusCode::OK,
        Json(json!({
            "success": true,
            "message": "Subtitle generation started in background",
        })),
    )
        .into_response()
}

/// `GET /api/video/subtitles/{videoId}/generate/status`
pub async fn generation_status(
    State(state): State<AppState>,
    AxPath(_video_id): AxPath<i64>,
) -> Response {
    (StatusCode::OK, Json(state.parakeet.get_generation_status())).into_response()
}

/// `POST /api/video/subtitles/{videoId}/generate/cancel`
pub async fn cancel_generation(
    State(state): State<AppState>,
    AxPath(_video_id): AxPath<i64>,
) -> Response {
    state.parakeet.cancel_generation();
    (
        StatusCode::OK,
        Json(json!({ "success": true, "message": "Generation cancelled" })),
    )
        .into_response()
}

/// `POST /api/video/subtitles/{videoId}/translate?trackId=&language=`
pub async fn translate_subtitle(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    Query(q): Query<Q>,
) -> Response {
    let track_id = match crate::http::query_long(&q, "trackId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(video)) => video,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            tracing::error!("Subtitle translate: video lookup failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to start subtitle translation",
            );
        }
    };
    let language = q.get("language").cloned().unwrap_or_default();
    if track_id.is_none() || language.trim().is_empty() {
        return plain(StatusCode::BAD_REQUEST, "trackId and language are required");
    }
    let Some(track_id) = track_id else {
        return plain(StatusCode::BAD_REQUEST, "trackId and language are required");
    };
    let track = match video_repo::find_subtitle_track(&state.video_db, track_id).await {
        Ok(Some(track)) => track,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "Subtitle track not found"),
        Err(e) => {
            tracing::error!("Subtitle translate: track lookup failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to start subtitle translation",
            );
        }
    };
    if track.video_id != Some(video_id) {
        return plain(
            StatusCode::BAD_REQUEST,
            "trackId does not belong to the given video",
        );
    }
    if !state.parakeet.is_parakeet_available().await {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "Parakeet is not available on this server",
        );
    }
    match state.parakeet.spawn_translate(video, track, language) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "message": "Subtitle translation started in background",
            })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("Failed to start subtitle translation: {}", e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to start subtitle translation",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64, language: &str) -> SubtitleTrackRow {
        SubtitleTrackRow {
            id,
            video_id: Some(1),
            filename: Some(format!("sub-{id}.srt")),
            full_path: None,
            format: Some("srt".to_string()),
            encoding: None,
            file_size: None,
            language_code: Some(language.to_string()),
            language_name: None,
            display_name: None,
            is_forced: false,
            is_sdh: false,
            is_default: false,
            is_embedded: false,
            is_manual: None,
            styling_data: None,
            track_index: None,
            codec: None,
            user_preference_order: None,
            is_ai_generated: None,
            is_active: true,
        }
    }

    fn video_with_audio(primary_audio_language: Option<&str>) -> VideoRow {
        VideoRow {
            id: 1,
            primary_audio_language: primary_audio_language.map(str::to_string),
            auto_select_subtitles: true,
            ..Default::default()
        }
    }

    fn prefs_for(language: &str) -> SubtitlePrefs {
        SubtitlePrefs {
            preferred_language: Some(language.to_string()),
            enable_auto_selection: true,
            ..SubtitlePrefs::default()
        }
    }

    #[test]
    fn auto_selects_preferred_subtitle_for_foreign_audio() {
        let tracks = vec![track(1, "jpn"), track(2, "eng"), track(3, "spa")];
        let video = video_with_audio(Some("jpn"));
        assert_eq!(
            select_best_track(Some(&video), &tracks, None, &prefs_for("eng")),
            Some(2)
        );
        assert_eq!(
            select_best_track(Some(&video), &tracks, None, &prefs_for("es")),
            Some(3)
        );
        assert_eq!(
            select_best_track(Some(&video), &tracks, None, &prefs_for("en")),
            Some(2)
        );
    }

    #[test]
    fn explicit_per_video_choice_and_off_win() {
        let tracks = vec![track(1, "jpn"), track(2, "eng"), track(3, "spa")];
        let video = video_with_audio(Some("jpn"));
        assert_eq!(
            select_best_track(Some(&video), &tracks, Some(3), &prefs_for("eng")),
            Some(3)
        );
        assert_eq!(
            select_best_track(Some(&video), &tracks, Some(0), &prefs_for("eng")),
            None
        );
    }

    #[test]
    fn no_auto_selection_when_audio_matches_preferred_or_disabled() {
        let tracks = vec![track(1, "eng"), track(2, "spa")];
        let english_video = video_with_audio(Some("eng"));
        assert_eq!(
            select_best_track(Some(&english_video), &tracks, None, &prefs_for("eng")),
            None
        );

        let mut disabled = prefs_for("eng");
        disabled.enable_auto_selection = false;
        assert_eq!(
            select_best_track(
                Some(&video_with_audio(Some("jpn"))),
                &tracks,
                None,
                &disabled
            ),
            None
        );
    }

    #[test]
    fn falls_back_to_best_non_audio_language_track() {
        let tracks = vec![track(1, "jpn"), track(2, "fre")];
        let video = video_with_audio(Some("jpn"));
        assert_eq!(
            select_best_track(Some(&video), &tracks, None, &prefs_for("eng")),
            Some(2)
        );
        let audio_only = vec![track(1, "jpn")];
        assert_eq!(
            select_best_track(Some(&video), &audio_only, None, &prefs_for("eng")),
            None
        );
    }
}
