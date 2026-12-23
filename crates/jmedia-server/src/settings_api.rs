//! `/api/settings` endpoints (first slice) — port of `API/Rest/SettingsApi.java`.
//!
//! Implemented: settings GET, sidebar position, HLS streaming toggle, metadata toggles,
//! Xtream toggle, TMDb key, library paths, BPM tolerance, default player, auto-skip,
//! hardware acceleration, complete-cache limit, run-as-service toggle, validate-paths.
//! Pending (need later slices): scan/clear/maintenance actions, directories, import
//! sources, HTTPS, install status/requirements, transcodes/system-performance messages.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use jmedia_db::repo;
use jmedia_db::settings_repo::{self, SettingsRow};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

/// `POST /api/settings/tmdb-api-key` form body.
#[derive(Debug, Deserialize)]
pub struct TmdbKeyForm {
    #[serde(rename = "tmdbApiKey")]
    pub tmdb_api_key: Option<String>,
}

/// `POST /api/settings/{profileId}/video-library-path` form body.
#[derive(Debug, Deserialize)]
pub struct VideoLibraryPathForm {
    #[serde(rename = "videoLibraryPathInput")]
    pub video_library_path_input: Option<String>,
    #[serde(rename = "tmdbApiKey")]
    pub tmdb_api_key: Option<String>,
}

/// `POST /api/settings/{profileId}/music-library-path` form body.
#[derive(Debug, Deserialize)]
pub struct MusicLibraryPathForm {
    #[serde(rename = "musicLibraryPathInput")]
    pub music_library_path_input: Option<String>,
}

pub(crate) async fn load_settings(state: &AppState) -> Result<SettingsRow, Response> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .map_err(|e| {
        tracing::error!("settings load failed: {}", e);
        err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load settings")
    })
}

pub(crate) async fn save_settings(state: &AppState, row: &SettingsRow) -> Result<(), Response> {
    settings_repo::save_settings(&state.settings, row)
        .await
        .map_err(|e| {
            tracing::error!("settings save failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to save settings")
        })
}

pub(crate) fn is_admin(ctx: &AuthContext) -> bool {
    ctx.is_admin
}

pub(crate) fn forbidden_admin() -> Response {
    err(StatusCode::FORBIDDEN, "Admin access required")
}

/// `checkProfileOwnerOrAdmin`: admins always pass; otherwise the profile must belong to the user.
async fn check_profile_owner_or_admin(
    state: &AppState,
    ctx: &AuthContext,
    profile_id: i64,
) -> bool {
    if ctx.is_admin {
        return true;
    }
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(p)) => p.user_id == Some(ctx.user_id),
        _ => false,
    }
}

pub(crate) fn is_valid_tmdb_key(key: &str) -> bool {
    if key.trim().is_empty() {
        return false;
    }
    if key.starts_with("eyJ") {
        return true;
    }
    (20..=40).contains(&key.len()) && key.chars().all(|c| c.is_ascii_alphanumeric())
}

/// True when `path` exists and is a directory (async metadata lookup).
pub(crate) async fn validate_path(path: &str) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.is_dir(),
        Err(_) => false,
    }
}

/// `GET /api/settings/{profileId}` — admin only.
pub async fn get_settings(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    match load_settings(&state).await {
        Ok(s) => ok(s),
        Err(resp) => resp,
    }
}

/// `POST /api/settings/{profileId}/sidebar-position`
pub async fn update_sidebar_position(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !check_profile_owner_or_admin(&state, &ctx, profile_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    let position = data.get("position").and_then(Value::as_str).unwrap_or("");
    if position != "left" && position != "right" {
        return err(StatusCode::BAD_REQUEST, "Invalid position");
    }
    let _ = sqlx::query("UPDATE profile SET sidebar_position = ?2 WHERE id = ?1")
        .bind(profile_id)
        .bind(position)
        .execute(&state.settings)
        .await;
    ok("Sidebar position updated")
}

/// `GET /api/settings/{profileId}/sidebar-position`
pub async fn get_sidebar_position(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
) -> Response {
    if !check_profile_owner_or_admin(&state, &ctx, profile_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(p)) => ok(p.sidebar_position),
        Ok(None) => err(StatusCode::NOT_FOUND, "Profile not found"),
        Err(e) => {
            tracing::error!("sidebar position lookup failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load sidebar position",
            )
        }
    }
}

/// `POST /api/settings/{profileId}/hls-streaming`
pub async fn update_hls_streaming(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !check_profile_owner_or_admin(&state, &ctx, profile_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(enabled) = data.get("enabled").and_then(Value::as_bool) else {
        return err(StatusCode::BAD_REQUEST, "'enabled' field must be a boolean");
    };
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(None) => return err(StatusCode::NOT_FOUND, "Profile not found"),
        Err(e) => {
            tracing::error!("hls streaming lookup failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update HLS streaming",
            );
        }
        Ok(Some(_)) => {}
    }
    let _ = sqlx::query("UPDATE profile SET hls_streaming = ?2 WHERE id = ?1")
        .bind(profile_id)
        .bind(enabled)
        .execute(&state.settings)
        .await;
    tracing::info!(
        "HLS streaming {} for profile {}",
        if enabled { "enabled" } else { "disabled" },
        profile_id
    );
    ok("HLS streaming updated")
}

/// `GET /api/settings/{profileId}/hls-streaming`
pub async fn get_hls_streaming(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
) -> Response {
    if !check_profile_owner_or_admin(&state, &ctx, profile_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    match repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(p)) => ok(p.hls_streaming),
        Ok(None) => err(StatusCode::NOT_FOUND, "Profile not found"),
        Err(e) => {
            tracing::error!("hls streaming lookup failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load HLS streaming",
            )
        }
    }
}

/// `GET /api/settings/metadata-toggles`
pub async fn get_metadata_toggles(State(state): State<AppState>) -> Response {
    let s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    ok(json!({
        "tmdbEnabled": s.tmdb_enabled.unwrap_or(true),
        "omdbEnabled": s.omdb_enabled.unwrap_or(true),
        "tvmazeEnabled": s.tvmaze_enabled.unwrap_or(true),
        "imdbDevEnabled": s.imdb_dev_enabled.unwrap_or(true),
        "introDbEnabled": s.intro_db_enabled.unwrap_or(true),
    }))
}

/// `POST /api/settings/metadata-toggles`
pub async fn save_metadata_toggles(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(toggles): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let set_bool = |key: &str, field: &mut Option<bool>| {
        if let Some(v) = toggles.get(key) {
            *field = Some(v.as_bool().unwrap_or(false));
        }
    };
    set_bool("tmdbEnabled", &mut s.tmdb_enabled);
    set_bool("omdbEnabled", &mut s.omdb_enabled);
    set_bool("tvmazeEnabled", &mut s.tvmaze_enabled);
    set_bool("imdbDevEnabled", &mut s.imdb_dev_enabled);
    set_bool("introDbEnabled", &mut s.intro_db_enabled);
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!("Metadata source toggles updated");
    ok("Metadata toggles saved")
}

/// `POST /api/settings/xtream-toggles`
pub async fn save_xtream_toggles(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(toggles): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Some(v) = toggles.get("xtreamAllowPrivateStreamSources") {
        s.xtream_allow_private_stream_sources = Some(v.as_bool().unwrap_or(false));
    }
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!("Xtream toggles updated");
    ok("Xtream toggles saved")
}

/// `POST /api/settings/tmdb-api-key` (form: `tmdbApiKey`)
pub async fn save_tmdb_api_key(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Form(form): Form<TmdbKeyForm>,
) -> Response {
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match form
        .tmdb_api_key
        .as_deref()
        .filter(|k| !k.trim().is_empty())
    {
        Some(key) => {
            if !is_valid_tmdb_key(key) {
                return err(StatusCode::BAD_REQUEST, "Invalid TMDB API key format");
            }
            s.tmdb_api_key = Some(key.to_string());
        }
        None => s.tmdb_api_key = None,
    }
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!("TMDB API key updated");
    ok("TMDB API key saved")
}

/// `POST /api/settings/{profileId}/video-library-path` (form)
pub async fn set_video_library_path(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Form(form): Form<VideoLibraryPathForm>,
) -> Response {
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    let Some(path) = form
        .video_library_path_input
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "Video library path cannot be empty",
        );
    };
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    s.video_library_path = Some(path.to_string());
    if let Some(key) = form
        .tmdb_api_key
        .as_deref()
        .filter(|k| !k.trim().is_empty())
    {
        if is_valid_tmdb_key(key) {
            s.tmdb_api_key = Some(key.to_string());
        } else {
            let preview: String = key.chars().take(10).collect();
            tracing::warn!(
                "Invalid TMDB API key format in video library form, ignoring: {}",
                preview
            );
        }
    } else {
        s.tmdb_api_key = None;
    }
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!("Video library settings updated. Path: {}", path);
    ok("Video library settings updated.")
}

/// `POST /api/settings/{profileId}/music-library-path` (form: `musicLibraryPathInput`)
pub async fn set_music_library_path(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Form(form): Form<MusicLibraryPathForm>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(path) = form
        .music_library_path_input
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "Music library path cannot be empty",
        );
    };
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    s.library_path = Some(path.to_string());
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    // `setMusicLibraryPath` in SettingsApi: clear history + existing songs, then scan.
    if let Err(e) = jmedia_db::playback_repo::clear_history_for_all_profiles(&state.music_db).await
    {
        tracing::error!(
            "music-library-path: failed to clear playback history: {}",
            e
        );
    }
    let artwork_dir = state.config.home_dir.join("artwork");
    if let Err(e) = jmedia_music::scanner::clear_songs(&state.music_db, &artwork_dir, None).await {
        tracing::error!("music-library-path: failed to clear songs: {}", e);
    }
    tracing::info!(
        "Music library path updated to {}; cleared songs and history, starting scan",
        path
    );
    crate::settings_music_api::spawn_full_scan(&state, None);
    ok("Music library path updated and scan started.")
}

/// `GET /api/settings/{profileId}/bpm-tolerance`
pub async fn get_bpm_tolerance(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    let s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    ok(json!({
        "default": s.bpm_tolerance.unwrap_or(10),
        "overrides": s.bpm_tolerance_overrides.clone().unwrap_or_else(|| "{}".to_string()),
    }))
}

/// `POST /api/settings/{profileId}/bpm-tolerance`
pub async fn set_bpm_tolerance(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Some(v) = data.get("default").and_then(Value::as_i64) {
        s.bpm_tolerance = Some(v);
    }
    if let Some(v) = data.get("overrides").and_then(Value::as_str) {
        s.bpm_tolerance_overrides = Some(v.to_string());
    }
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    ok("BPM tolerance settings updated")
}

/// `GET /api/settings/{profileId}/default-player`
pub async fn get_default_player(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    let s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    // Legacy stored values normalize to "simple" (Java getDefaultPlayer()).
    if let Some(player) = s.default_player.as_deref()
        && !player.is_empty()
        && player != "simple"
    {
        tracing::warn!(
            "Unsupported defaultPlayer '{}' found in settings; normalizing to 'simple'",
            player
        );
    }
    ok("simple")
}

/// `POST /api/settings/{profileId}/default-player`
pub async fn set_default_player(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(player) = data.get("defaultPlayer").and_then(Value::as_str) else {
        return err(
            StatusCode::BAD_REQUEST,
            "'defaultPlayer' must be a string: 'simple'",
        );
    };
    if player != "simple" {
        return err(
            StatusCode::BAD_REQUEST,
            "Invalid player. Only 'simple' is supported; legacy players are no longer available",
        );
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    s.default_player = Some(player.to_string());
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!("Default player set to: {}", player);
    ok(format!("Default player updated to {player}"))
}

/// `POST /api/settings/{profileId}/auto-skip`
pub async fn update_auto_skip(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if data.contains_key("autoSkipIntro") {
        s.auto_skip_intro = Some(
            data.get("autoSkipIntro")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
    }
    if data.contains_key("autoSkipRecap") {
        s.auto_skip_recap = Some(
            data.get("autoSkipRecap")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
    }
    if data.contains_key("autoSkipOutro") {
        s.auto_skip_outro = Some(
            data.get("autoSkipOutro")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
    }
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!("Auto-skip settings updated");
    ok("Auto-skip settings updated")
}

/// `POST /api/settings/{profileId}/hardware-acceleration`
pub async fn set_hardware_acceleration(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(enabled) = data.get("enabled").and_then(Value::as_bool) else {
        return err(StatusCode::BAD_REQUEST, "'enabled' field must be a boolean");
    };
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    s.hardware_acceleration_enabled = Some(enabled);
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!(
        "Hardware acceleration set to: {}",
        s.hardware_acceleration_enabled.unwrap_or(true)
    );
    ok(format!(
        "Hardware acceleration {}",
        if enabled { "enabled" } else { "disabled" }
    ))
}

/// `POST /api/settings/{profileId}/max-complete-cache-files`
pub async fn set_max_complete_cache_files(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(max) = data.get("maxCompleteCacheFiles").and_then(Value::as_i64) else {
        return err(
            StatusCode::BAD_REQUEST,
            "'maxCompleteCacheFiles' must be an integer",
        );
    };
    if max < 1 {
        return err(
            StatusCode::BAD_REQUEST,
            "'maxCompleteCacheFiles' must be >= 1",
        );
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    s.max_complete_cache_files = Some(max);
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    tracing::info!(
        "Max complete cache files set to {} (applies at next cache cleanup)",
        max
    );
    ok(format!(
        "Max complete cache files set to {max}. Applies at the next hourly cache cleanup."
    ))
}

/// `POST /api/settings/{profileId}/toggle-run-as-service`
pub async fn toggle_run_as_service(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut s = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let new_value = !s.run_as_service.unwrap_or(false);
    s.run_as_service = Some(new_value);
    if let Err(resp) = save_settings(&state, &s).await {
        return resp;
    }
    // Java SettingsController.toggleAsService logs this after saving.
    tracing::info!("Run-as-service toggled");
    ok(s)
}

/// `POST /api/settings/{profileId}/validate-paths`
pub async fn validate_paths(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(data): Json<Map<String, Value>>,
) -> Response {
    let first_time = settings_repo::first_time_setup(&state.settings)
        .await
        .unwrap_or(true);
    if !first_time && !is_admin(&ctx) {
        return forbidden_admin();
    }
    let mut validation = Map::new();
    if let Some(music) = data
        .get("musicLibraryPath")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        validation.insert(
            "musicLibraryValid".into(),
            Value::Bool(validate_path(music).await),
        );
    }
    if let Some(video) = data
        .get("videoLibraryPath")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        validation.insert(
            "videoLibraryValid".into(),
            Value::Bool(validate_path(video).await),
        );
    }
    ok(Value::Object(validation))
}
