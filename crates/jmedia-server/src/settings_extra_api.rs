//! Remaining `/api/settings` endpoints: HTTPS certificate, folder browsing,
//! media directories, import sources, video scan trigger, cookies upload/delete,
//! max concurrent transcodes and system performance
//! (port of the remaining handlers in `API/Rest/SettingsApi.java`).

use std::collections::HashMap;
use std::path::{Path as StdPath, PathBuf};
use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::media_directory_repo;
use jmedia_db::settings_repo;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;
use crate::native_dialogs::{self, PickerError};
use crate::settings_api::{
    forbidden_admin, is_admin, is_valid_tmdb_key, load_settings, save_settings, validate_path,
};

fn admin_or_empty_forbidden(ctx: &AuthContext) -> Option<Response> {
    if is_admin(ctx) {
        None
    } else {
        Some(StatusCode::FORBIDDEN.into_response())
    }
}

async fn settings_or_500(
    state: &AppState,
) -> Result<jmedia_db::settings_repo::SettingsRow, Response> {
    load_settings(state).await
}

// ---------------------------------------------------------------- HTTPS certificate

const KEYSTORE_NAME: &str = "keystore.p12";
const KEYSTORE_PASSWORD: &str = "jmedia_secure";

/// Java `CertificateService.applyConfigToProperties` search order, relative to
/// the process working directory.
const APPLICATION_PROPERTIES_CANDIDATES: [&str; 3] = [
    "src/main/resources/application.properties",
    "target/classes/application.properties",
    "application.properties",
];

/// Exact block Java appends when SSL properties are missing.
pub(crate) fn ssl_properties_block() -> &'static str {
    "\n# --- NATIVE HTTPS CONFIGURATION ---\n\
quarkus.http.ssl.certificate.key-store-file=keystore.p12\n\
quarkus.http.ssl.certificate.key-store-password=jmedia_secure\n\
quarkus.http.ssl-port=8443\n"
}

/// Java `applyConfigToProperties` patch logic.
///
/// Returns `None` when both the key-store-file and key-store-password
/// properties are already present (Java `line.contains(...)` — so commented
/// lines also count, matching the Quarkus reference `application.properties`
/// whose commented HTTPS block makes Java skip the append), otherwise returns
/// the existing content with the Java SSL block appended. Note Java checks the
/// two flags independently and only skips when BOTH are present, so a file
/// with only one of them still gets the full block appended again.
pub(crate) fn patched_application_properties(existing: &str) -> Option<String> {
    let has_ssl_file = existing.contains("quarkus.http.ssl.certificate.key-store-file");
    let has_ssl_pass = existing.contains("quarkus.http.ssl.certificate.key-store-password");
    if has_ssl_file && has_ssl_pass {
        return None;
    }
    let mut out = String::with_capacity(existing.len() + ssl_properties_block().len());
    out.push_str(existing);
    out.push_str(ssl_properties_block());
    Some(out)
}

/// Java `applyConfigToProperties`: locate the first existing
/// `application.properties`, skip when both SSL properties are already
/// present, otherwise append the HTTPS block.
async fn apply_config_to_properties() -> std::io::Result<()> {
    let mut props_path: Option<&'static str> = None;
    for candidate in APPLICATION_PROPERTIES_CANDIDATES {
        match tokio::fs::metadata(candidate).await {
            Ok(meta) if meta.is_file() => {
                props_path = Some(candidate);
                break;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                debug!(
                    "Could not inspect candidate application.properties {}: {}",
                    candidate, e
                );
            }
        }
    }
    let Some(props_path) = props_path else {
        warn!("Could not find application.properties to update");
        return Ok(());
    };
    let existing = tokio::fs::read_to_string(props_path).await?;
    if patched_application_properties(&existing).is_none() {
        info!(
            "SSL properties already exist in {}, skipping append.",
            props_path
        );
        return Ok(());
    }
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(props_path)
        .await?;
    file.write_all(ssl_properties_block().as_bytes()).await?;
    file.flush().await?;
    info!("SSL configuration appended to {}", props_path);
    Ok(())
}

async fn https_configured() -> bool {
    match tokio::fs::metadata("keystore.p12").await {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!("HTTPS status: could not inspect keystore.p12: {}", e);
            false
        }
    }
}

async fn find_keytool() -> String {
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        let bin = PathBuf::from(&java_home)
            .join("bin")
            .join(if cfg!(windows) {
                "keytool.exe"
            } else {
                "keytool"
            });
        if tokio::fs::metadata(&bin)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return bin.to_string_lossy().to_string();
        }
    }
    "keytool".to_string()
}

async fn generate_self_signed_certificate() -> bool {
    let keytool = find_keytool().await;
    info!("Using keytool: {}", keytool);
    match tokio::fs::remove_file(KEYSTORE_NAME).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            error!(
                "Error generating certificate: could not remove old {}: {}",
                KEYSTORE_NAME, e
            );
            return false;
        }
    }
    let mut cmd = Command::new(&keytool);
    cmd.args([
        "-genkeypair",
        "-storepass",
        KEYSTORE_PASSWORD,
        "-keypass",
        KEYSTORE_PASSWORD,
        "-keysize",
        "2048",
        "-keyalg",
        "RSA",
        "-keystore",
        KEYSTORE_NAME,
        "-storetype",
        "PKCS12",
        "-validity",
        "3650",
        "-alias",
        "jmedia",
        "-ext",
        "SAN=IP:127.0.0.1,DNS:localhost",
        "-dname",
        "CN=JMedia Self-Signed, OU=JMedia, O=JMedia, L=Local, ST=Local, C=US",
    ]);
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => {
            if out.status.success() {
                info!("Keystore generated successfully.");
                match apply_config_to_properties().await {
                    Ok(()) => true,
                    Err(e) => {
                        // Java wraps applyConfigToProperties inside the outer
                        // try/catch: an IOException logs "Error generating
                        // certificate" and makes generation report failure.
                        error!("Error generating certificate: {}", e);
                        false
                    }
                }
            } else {
                error!(
                    "Keytool failed with exit code: {:?} ({})",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                false
            }
        }
        Ok(Err(e)) => {
            error!("Error generating certificate: {}", e);
            false
        }
        Err(_) => {
            error!("Keytool timed out after 30s");
            false
        }
    }
}

/// `GET /api/settings/https/status`
pub async fn https_status(
    State(_state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    ok(https_configured().await)
}

/// `POST /api/settings/https/generate`
pub async fn https_generate(
    State(_state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if !is_admin(&ctx) {
        return forbidden_admin();
    }
    if generate_self_signed_certificate().await {
        ok(Value::from(
            "Certificate generated and applied. Restart required.",
        ))
    } else {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to generate certificate",
        )
    }
}

// ---------------------------------------------------------------- folder listing

fn absolute_path(path: &StdPath, cwd: &StdPath) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

async fn list_folders_for(path: &str, cwd: &StdPath) -> Result<Vec<Value>, String> {
    let mut folders: Vec<(String, String)> = Vec::new();
    if path.trim().is_empty() {
        if cfg!(windows) {
            for letter in b'A'..=b'Z' {
                let root = format!("{}:\\", letter as char);
                if let Ok(meta) = tokio::fs::metadata(&root).await
                    && meta.is_dir()
                {
                    folders.push((root.clone(), root));
                }
            }
        } else {
            folders.push(("/".to_string(), "/".to_string()));
        }
        return Ok(folders
            .into_iter()
            .map(|(name, p)| json!({ "name": name, "path": p }))
            .collect());
    }
    let current_dir = PathBuf::from(path);
    if let Ok(meta) = tokio::fs::metadata(&current_dir).await
        && meta.is_dir()
    {
        let abs_dir = absolute_path(&current_dir, cwd);
        let mut rd = tokio::fs::read_dir(&current_dir)
            .await
            .map_err(|e| e.to_string())?;
        loop {
            match rd.next_entry().await {
                Ok(Some(entry)) => {
                    let is_dir = match entry.file_type().await {
                        Ok(ft) => ft.is_dir(),
                        Err(e) => {
                            warn!("Error listing folders: could not stat entry: {}", e);
                            continue;
                        }
                    };
                    if !is_dir {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !cfg!(windows) && name.starts_with('.') {
                        continue;
                    }
                    let full = abs_dir.join(&name).to_string_lossy().to_string();
                    folders.push((name, full));
                }
                Ok(None) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        folders.sort_by_key(|(name, _)| name.to_lowercase());
    }
    Ok(folders
        .into_iter()
        .map(|(name, p)| json!({ "name": name, "path": p }))
        .collect())
}

/// `GET /api/settings/browse/list-folders?path=`
pub async fn list_folders(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let first_time = match settings_repo::first_time_setup(&state.settings).await {
        Ok(v) => v,
        Err(e) => {
            warn!("list-folders: first-time-setup lookup failed: {}", e);
            true
        }
    };
    if !first_time && !is_admin(&ctx) {
        return forbidden_admin();
    }
    let path = params.get("path").map(String::as_str).unwrap_or("");
    let cwd = std::env::current_dir().unwrap_or_else(|e| {
        warn!("list-folders: could not resolve current dir: {}", e);
        PathBuf::from(".")
    });
    let folders = match list_folders_for(path, &cwd).await {
        Ok(f) => f,
        Err(e) => {
            error!("Error listing folders: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    };
    let (current_path, parent_path) = if path.trim().is_empty() {
        (String::new(), Value::Null)
    } else {
        let current_dir = PathBuf::from(path);
        match tokio::fs::metadata(&current_dir).await {
            Ok(_) => {
                let abs = absolute_path(&current_dir, &cwd);
                let parent = match abs.parent() {
                    Some(p) => Value::from(p.to_string_lossy().to_string()),
                    None => Value::from(""),
                };
                (abs.to_string_lossy().to_string(), parent)
            }
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    debug!("list-folders: could not stat {}: {}", path, e);
                }
                (String::new(), Value::Null)
            }
        }
    };
    ok(json!({
        "folders": folders,
        "currentPath": current_path,
        "parentPath": parent_path,
    }))
}

fn is_video_browse_path(path: &str) -> bool {
    path.trim_end_matches('/').ends_with("/browse-video-folder")
}

fn browse_error_response(e: &PickerError) -> Response {
    match e {
        PickerError::Headless => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Folder browser is not available on this server configuration",
        ),
        other => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Error opening folder chooser: {}", other.java_message()),
        ),
    }
}

/// `GET /api/settings/{profileId}/browse-folder` (music) and
/// `GET /api/settings/{profileId}/browse-video-folder` (video).
///
/// Both routes share this handler (as wired in `lib.rs`); the request URI
/// distinguishes the Java `browseFolder` vs `browseVideoFolder` behavior
/// (dialog title, initial directory source, log wording).
pub async fn browse_folder(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    uri: axum::http::Uri,
) -> Response {
    if !is_admin(&ctx) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let is_video = is_video_browse_path(uri.path());
    if is_video {
        info!(
            "[SettingsApi] browseVideoFolder called for profile {}",
            profile_id
        );
    } else {
        info!(
            "[SettingsApi] browseFolder called for profile {}",
            profile_id
        );
    }
    if native_dialogs::is_headless() {
        error!("Cannot open folder browser: Environment is headless");
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Folder browser is not available on this server configuration",
        );
    }

    if is_video {
        info!("[SettingsApi] SwingUtilities.invokeLater executing for video folder");
    } else {
        info!("[SettingsApi] SwingUtilities.invokeLater executing for music folder");
    }

    let settings = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let current_path = if is_video {
        settings.video_library_path.clone()
    } else {
        settings.library_path.clone()
    };
    let initial_dir: Option<String> = match current_path {
        Some(p) if !p.trim().is_empty() => match tokio::fs::metadata(&p).await {
            Ok(meta) if meta.is_dir() => Some(p),
            Ok(_) => None,
            Err(e) => {
                debug!(
                    "browse_folder: initial directory {} is not usable: {}",
                    p, e
                );
                None
            }
        },
        _ => None,
    };

    let title = if is_video {
        "Select Video Folder"
    } else {
        "Select Music Folder"
    };
    info!("[SettingsApi] Showing JFileChooser dialog...");
    if is_video {
        info!("[SettingsApi] Waiting for video folder selection (timeout 5m)...");
    } else {
        info!("[SettingsApi] Waiting for folder selection (timeout 5m)...");
    }

    match native_dialogs::pick_folder(title, initial_dir.as_deref()).await {
        Ok(selected) => {
            let selection_code = if selected.is_empty() { 1 } else { 0 };
            info!(
                "[SettingsApi] JFileChooser dialog closed with selection: {}",
                selection_code
            );
            if is_video {
                info!(
                    "[SettingsApi] Video folder selection completed: {}",
                    selected
                );
            } else {
                info!("[SettingsApi] Folder selection completed: {}", selected);
            }
            ok(selected)
        }
        Err(PickerError::Headless) => {
            error!("Cannot open folder browser: Environment is headless");
            browse_error_response(&PickerError::Headless)
        }
        Err(e) => {
            let java_message = e.java_message();
            if is_video {
                error!("Swing Error in browse-video-folder: {}", java_message);
                error!("Error waiting for video folder selection: {}", java_message);
            } else {
                error!("Swing Error in browse-folder: {}", java_message);
                error!("Error waiting for folder selection: {}", java_message);
            }
            browse_error_response(&e)
        }
    }
}

/// `POST /api/settings/{profileId}/import-sources`
pub async fn update_import_sources(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let obj = match &body {
        Value::Object(map) => map,
        _ => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update import sources",
            );
        }
    };
    let text_field = |key: &str| -> Option<String> {
        match obj.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
        }
    };
    let num_field = |key: &str| -> i64 {
        match obj.get(key) {
            Some(Value::Number(n)) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
            Some(Value::Bool(b)) => i64::from(*b),
            _ => 0,
        }
    };
    let bool_field = |key: &str| -> bool { obj.get(key).and_then(Value::as_bool).unwrap_or(false) };
    let primary_input = text_field("primarySource");
    let secondary_input = text_field("secondarySource");
    let switch_strategy_input = text_field("switchStrategy");
    let ytdlp_channel_input = text_field("youtubeUpdateChannel");
    if let Some(v) = primary_input.as_deref()
        && !matches!(v, "NONE" | "YOUTUBE" | "SPOTDL")
    {
        return err(
            StatusCode::BAD_REQUEST,
            format!("Invalid primarySource: {v}"),
        );
    }
    if let Some(v) = secondary_input.as_deref()
        && !matches!(v, "NONE" | "YOUTUBE" | "SPOTDL")
    {
        return err(
            StatusCode::BAD_REQUEST,
            format!("Invalid secondarySource: {v}"),
        );
    }
    if let Some(v) = switch_strategy_input.as_deref()
        && !matches!(
            v,
            "IMMEDIATELY" | "AFTER_FAILURES" | "ONLY_ON_RATE_LIMIT" | "SMART_ADAPTIVE"
        )
    {
        return err(
            StatusCode::BAD_REQUEST,
            format!("Invalid switchStrategy: {v}"),
        );
    }
    let ytdlp_channel = match ytdlp_channel_input.as_deref() {
        None => None,
        Some(raw) => {
            let upper = raw.to_uppercase();
            if !matches!(upper.as_str(), "STABLE" | "NIGHTLY" | "MASTER") {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!("Invalid youtubeUpdateChannel: {raw}"),
                );
            }
            Some(upper)
        }
    };
    let mut settings = match settings_or_500(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Some(v) = primary_input.as_deref() {
        settings.primary_source = Some(v.to_string());
    }
    if let Some(v) = secondary_input.as_deref() {
        settings.secondary_source = Some(v.to_string());
    }
    settings.youtube_enabled = Some(bool_field("youtubeEnabled"));
    settings.spotdl_enabled = Some(bool_field("spotdlEnabled"));
    let max_retry = num_field("maxRetryAttempts");
    if max_retry > 0 {
        settings.max_retry_attempts = Some(max_retry);
    }
    let retry_wait = num_field("retryWaitTimeMs");
    if retry_wait > 0 {
        settings.retry_wait_time_ms = Some(retry_wait);
    }
    if let Some(v) = switch_strategy_input.as_deref() {
        settings.switch_strategy = Some(v.to_string());
    }
    let switch_threshold = num_field("switchThreshold");
    if switch_threshold > 0 {
        settings.switch_threshold = Some(switch_threshold);
    }
    settings.enable_smart_rate_limit_handling = Some(bool_field("enableSmartRateLimitHandling"));
    settings.fallback_on_long_wait = Some(bool_field("fallbackOnLongWait"));
    let max_wait = num_field("maxAcceptableWaitTimeMs");
    if max_wait > 0 {
        settings.max_acceptable_wait_time_ms = Some(max_wait);
    }
    settings.youtube_force_ipv4 = Some(bool_field("youtubeForceIpv4"));
    settings.youtube_force_ipv6 = Some(bool_field("youtubeForceIpv6"));
    if let Some(v) = text_field("youtubeUserAgent") {
        settings.youtube_user_agent = Some(v);
    }
    if let Some(v) = text_field("youtubeExtractorArgs") {
        settings.youtube_extractor_args = Some(v);
    }
    if let Some(v) = text_field("youtubeImpersonate") {
        settings.youtube_impersonate = Some(v);
    }
    if let Some(v) = ytdlp_channel {
        settings.youtube_update_channel = Some(v);
    }
    if let Some(v) = text_field("youtubePlayerClient") {
        settings.youtube_player_client = Some(v);
    }
    if let Some(key) = text_field("tmdbApiKey")
        && !key.trim().is_empty()
        && is_valid_tmdb_key(&key)
    {
        settings.tmdb_api_key = Some(key);
    }
    if let (Some(primary), Some(secondary)) = (primary_input.as_deref(), secondary_input.as_deref())
        && primary != "NONE"
        && secondary != "NONE"
        && primary == secondary
    {
        return err(
            StatusCode::BAD_REQUEST,
            "Primary and secondary sources must be different",
        );
    }
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    info!("Import source configuration updated");
    ok(settings)
}

// ---------------------------------------------------------------- video scan trigger

/// `POST /api/settings/{profileId}/scanVideo?directoryId=`
pub async fn scan_video(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(params): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let directory_id = match crate::http::query_long(&params, "directoryId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let mut dir_path: Option<String> = None;
    if let Some(id) = directory_id {
        match media_directory_repo::find_directory_by_id(&state.settings, id).await {
            Ok(Some(dir)) => {
                if dir.enabled == Some(true) && dir.media_type.eq_ignore_ascii_case("VIDEO") {
                    dir_path = Some(dir.path);
                }
            }
            Ok(None) => {}
            Err(e) => warn!("scanVideo: directory lookup failed for {}: {}", id, e),
        }
    }
    let msg = if directory_id.is_some() {
        "Video scan started for directory"
    } else {
        "Video scan started"
    };
    let task_state = state.clone();
    tokio::spawn(async move {
        if let Some(dir) = dir_path {
            let library = settings_repo::get_or_create_settings(
                &task_state.settings,
                &task_state.config.default_music_path,
                &task_state.config.default_video_path,
            )
            .await
            .ok()
            .and_then(|s| s.video_library_path)
            .filter(|p| !p.trim().is_empty());
            let root = library
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&dir));
            let dir_pb = PathBuf::from(&dir);
            let summary = jmedia_video::scanner::scan_directory(
                &task_state.video_db,
                &root,
                &dir_pb,
                &task_state.video_scan,
                false,
            )
            .await;
            info!(
                "Video scan completed: found={} created={} updated={} failed={}",
                summary.found, summary.created, summary.updated, summary.failed
            );
        } else {
            let library = settings_repo::get_or_create_settings(
                &task_state.settings,
                &task_state.config.default_music_path,
                &task_state.config.default_video_path,
            )
            .await
            .ok()
            .and_then(|s| s.video_library_path)
            .filter(|p| !p.trim().is_empty());
            match library {
                Some(path) => {
                    let summary = jmedia_video::scanner::scan_library(
                        &task_state.video_db,
                        &PathBuf::from(&path),
                        &task_state.video_scan,
                        false,
                    )
                    .await;
                    info!(
                        "Video scan completed: found={} created={} updated={} failed={}",
                        summary.found, summary.created, summary.updated, summary.failed
                    );
                }
                None => {
                    info!("Video scan completed (no video library path configured)");
                }
            }
        }
    });
    ok(Value::from(msg))
}

// ---------------------------------------------------------------- cookies

async fn validate_cookies_file(path: &StdPath) -> bool {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) if m.is_file() => m,
        Ok(_) => return false,
        Err(e) => {
            debug!("Error validating cookies file: {}", e);
            return false;
        }
    };
    let _ = meta;
    let content = match tokio::fs::read_to_string(path).await {
        Ok(c) => c,
        Err(e) => {
            debug!("Error validating cookies file: {}", e);
            return false;
        }
    };
    if content.trim().is_empty() {
        return false;
    }
    let mut valid_lines = 0usize;
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.split('\t').count() >= 7 {
            valid_lines += 1;
        }
    }
    valid_lines > 0
}

/// `POST /api/settings/{profileId}/upload-cookies`
pub async fn upload_cookies(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let cookies_content = body
        .get("cookiesContent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(cookies_content) = cookies_content.filter(|c| !c.trim().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "No cookies content provided");
    };
    let cookies_path = state.config.home_dir.join("cookies.txt");
    if let Some(parent) = cookies_path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        error!("Failed to upload cookies file: could not create dir: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to upload cookies file: {e}"),
        );
    }
    if let Err(e) = tokio::fs::write(&cookies_path, cookies_content.as_bytes()).await {
        error!("Failed to upload cookies file: write failed: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to upload cookies file: {e}"),
        );
    }
    if !validate_cookies_file(&cookies_path).await {
        match tokio::fs::remove_file(&cookies_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("upload-cookies: could not delete invalid file: {}", e),
        }
        return err(StatusCode::BAD_REQUEST, "Invalid cookies file format.");
    }
    let mut settings = match settings_or_500(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    settings.cookies_file_path = Some(cookies_path.to_string_lossy().to_string());
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    ok(Value::from("Cookies file uploaded successfully"))
}

/// `DELETE /api/settings/{profileId}/cookies`
pub async fn delete_cookies(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let mut settings = match settings_or_500(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Some(path) = settings
        .cookies_file_path
        .clone()
        .filter(|p| !p.trim().is_empty())
    {
        match tokio::fs::metadata(&path).await {
            Ok(_) => {
                if let Err(e) = tokio::fs::remove_file(&path).await {
                    error!("Failed to delete cookies file at {}: {}", path, e);
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to delete cookies file",
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                debug!("delete-cookies: could not inspect {}: {}", path, e);
            }
        }
    }
    settings.cookies_file_path = None;
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    ok(Value::from("Cookies file deleted successfully"))
}

// ---------------------------------------------------------------- media directories

/// `GET /api/settings/{profileId}/directories`
pub async fn list_directories(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    match media_directory_repo::list_all_directories(&state.settings).await {
        Ok(dirs) => ok(dirs),
        Err(e) => {
            error!("Failed to list media directories: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to list directories",
            )
        }
    }
}

/// `POST /api/settings/{profileId}/directories`
pub async fn add_directory(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let path = body.get("path").and_then(Value::as_str).unwrap_or("");
    if path.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "Path is required");
    }
    if !validate_path(path).await {
        return err(StatusCode::BAD_REQUEST, "Invalid directory path");
    }
    let media_type = match body.get("type").and_then(Value::as_str) {
        Some(t) if t.eq_ignore_ascii_case("MUSIC") => "MUSIC",
        _ => "VIDEO",
    };
    match media_directory_repo::add_directory(&state.settings, path, media_type).await {
        Ok(dir) => ok(dir),
        Err(e) => {
            error!("Error adding directory: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add directory")
        }
    }
}

/// `DELETE /api/settings/{profileId}/directories/{id}`
pub async fn delete_directory(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, id)): Path<(i64, i64)>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    match media_directory_repo::remove_directory(&state.settings, id).await {
        Ok(()) => ok(Value::from("Directory removed")),
        Err(e) => {
            error!("Failed to remove directory {}: {}", id, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to remove directory",
            )
        }
    }
}

/// `PUT /api/settings/{profileId}/directories/{id}/enable`
pub async fn toggle_directory(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, id)): Path<(i64, i64)>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match media_directory_repo::update_directory_enabled(&state.settings, id, enabled).await {
        Ok(Some(dir)) => ok(dir),
        Ok(None) => err(StatusCode::NOT_FOUND, "Directory not found"),
        Err(e) => {
            error!("Failed to update directory {}: {}", id, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update directory",
            )
        }
    }
}

// ---------------------------------------------------------------- transcodes / performance

#[cfg(test)]
fn auto_max_concurrent_transcodes() -> i64 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    (cores / 2).clamp(1, 12)
}

/// `POST /api/settings/{profileId}/max-concurrent-transcodes`
pub async fn set_max_concurrent_transcodes(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let value = body.get("maxConcurrentTranscodes");
    let max = match value {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    };
    let Some(max) = max else {
        return err(
            StatusCode::BAD_REQUEST,
            "'maxConcurrentTranscodes' must be an integer (-1 = off, 0 = auto)",
        );
    };
    if !(-1..=64).contains(&max) {
        return err(
            StatusCode::BAD_REQUEST,
            "'maxConcurrentTranscodes' must be -1 (off), 0 (auto), or 1-64",
        );
    }
    let display_label = if max < 0 {
        "off".to_string()
    } else if max == 0 {
        "auto".to_string()
    } else {
        max.to_string()
    };
    let mut settings = match settings_or_500(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    settings.max_concurrent_transcodes = Some(max);
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    state.transcoding.reconfigure(max);
    info!("Max concurrent transcodes set to {}", display_label);
    if max < 0 {
        return ok(Value::from(
            "Max concurrent transcodes set to off. Transcoding requests will fail fast until re-enabled.",
        ));
    }
    let effective = state.transcoding.current_max_concurrent_transcodes();
    ok(Value::from(format!(
        "Max concurrent transcodes set to {display_label}. Applied immediately (pool size {effective})."
    )))
}

fn system_perf_range(key: &str) -> Option<(i64, i64)> {
    match key {
        "audioAnalysisThreads" => Some((-1, 4)),
        "analysisWorkerBatchSize" => Some((1, 10)),
        "djEnrichmentAnalysisThreads" => Some((-1, 4)),
        "djEnrichmentMetadataThreads" => Some((-1, 8)),
        "musicScanThreads" => Some((-1, 16)),
        "videoScanThreads" => Some((-1, 16)),
        "streamCheckThreads" => Some((-1, 16)),
        "videoEnrichmentThreads" => Some((-1, 16)),
        _ => None,
    }
}

fn perf_snapshot(settings: &jmedia_db::settings_repo::SettingsRow) -> Value {
    let mut snapshot = Map::new();
    snapshot.insert(
        "audioAnalysisThreads".to_string(),
        json!(settings.audio_analysis_threads),
    );
    snapshot.insert(
        "analysisWorkerBatchSize".to_string(),
        json!(settings.analysis_worker_batch_size),
    );
    snapshot.insert(
        "djEnrichmentAnalysisThreads".to_string(),
        json!(settings.dj_enrichment_analysis_threads),
    );
    snapshot.insert(
        "djEnrichmentMetadataThreads".to_string(),
        json!(settings.dj_enrichment_metadata_threads),
    );
    snapshot.insert(
        "musicScanThreads".to_string(),
        json!(settings.music_scan_threads),
    );
    snapshot.insert(
        "videoScanThreads".to_string(),
        json!(settings.video_scan_threads),
    );
    snapshot.insert(
        "streamCheckThreads".to_string(),
        json!(settings.stream_check_threads),
    );
    snapshot.insert(
        "videoEnrichmentThreads".to_string(),
        json!(settings.video_enrichment_threads),
    );
    snapshot.insert(
        "maxConcurrentTranscodes".to_string(),
        json!(settings.max_concurrent_transcodes),
    );
    Value::Object(snapshot)
}

/// `POST /api/settings/{profileId}/system-performance`
pub async fn set_system_performance(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = admin_or_empty_forbidden(&ctx) {
        return resp;
    }
    let Value::Object(data) = &body else {
        return err(
            StatusCode::BAD_REQUEST,
            "No system performance fields provided",
        );
    };
    if data.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "No system performance fields provided",
        );
    }
    let mut parsed: Vec<(String, i64)> = Vec::new();
    for (key, value) in data {
        let range = system_perf_range(key);
        let is_transcode = key == "maxConcurrentTranscodes";
        if range.is_none() && !is_transcode {
            return err(
                StatusCode::BAD_REQUEST,
                format!("Unknown system performance field: {key}"),
            );
        }
        let v = match value {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            _ => None,
        };
        let Some(v) = v else {
            return err(
                StatusCode::BAD_REQUEST,
                format!("'{key}' must be an integer"),
            );
        };
        if let Some((min, max)) = range
            && (v < min || v > max)
        {
            return err(
                StatusCode::BAD_REQUEST,
                format!("'{key}' must be between {min} and {max}"),
            );
        }
        if is_transcode && !(-1..=64).contains(&v) {
            return err(
                StatusCode::BAD_REQUEST,
                "'maxConcurrentTranscodes' must be -1 (off), 0 (auto), or 1-64",
            );
        }
        parsed.push((key.clone(), v));
    }
    let mut settings = match settings_or_500(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    for (key, v) in &parsed {
        match key.as_str() {
            "audioAnalysisThreads" => settings.audio_analysis_threads = Some(*v),
            "analysisWorkerBatchSize" => settings.analysis_worker_batch_size = Some(*v),
            "djEnrichmentAnalysisThreads" => settings.dj_enrichment_analysis_threads = Some(*v),
            "djEnrichmentMetadataThreads" => settings.dj_enrichment_metadata_threads = Some(*v),
            "musicScanThreads" => settings.music_scan_threads = Some(*v),
            "videoScanThreads" => settings.video_scan_threads = Some(*v),
            "streamCheckThreads" => settings.stream_check_threads = Some(*v),
            "videoEnrichmentThreads" => settings.video_enrichment_threads = Some(*v),
            "maxConcurrentTranscodes" => settings.max_concurrent_transcodes = Some(*v),
            other => {
                error!("Unhandled system performance field: {}", other);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "Failed to update system performance settings: Unhandled field: {other}"
                    ),
                );
            }
        }
    }
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    // Live-apply pool changes where no restart is required.
    // analysisWorkerBatchSize needs nothing here: workers re-read it each tick.
    if parsed.iter().any(|(k, _)| k == "audioAnalysisThreads") {
        state.audio_analysis.reconfigure();
    }
    if parsed
        .iter()
        .any(|(k, _)| k == "djEnrichmentAnalysisThreads" || k == "djEnrichmentMetadataThreads")
    {
        state.dj_enrichment.reconfigure(&state).await;
    }
    if parsed.iter().any(|(k, _)| k == "videoEnrichmentThreads") {
        state.video_enrichment.reconfigure(&state).await;
    }
    if parsed.iter().any(|(k, _)| k == "videoScanThreads") {
        crate::video_scan_executor::reconfigure();
    }
    if let Some((_, v)) = parsed.iter().find(|(k, _)| k == "maxConcurrentTranscodes") {
        state.transcoding.reconfigure(*v);
    }
    let keys: Vec<String> = parsed.iter().map(|(k, _)| k.clone()).collect();
    info!("System performance updated: [{}]", keys.join(", "));
    ok(perf_snapshot(&settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_ranges_and_auto_pool() {
        assert_eq!(system_perf_range("audioAnalysisThreads"), Some((-1, 4)));
        assert_eq!(system_perf_range("analysisWorkerBatchSize"), Some((1, 10)));
        assert_eq!(system_perf_range("maxConcurrentTranscodes"), None);
        let auto = auto_max_concurrent_transcodes();
        assert!((1..=12).contains(&auto));
    }

    #[test]
    fn https_properties_patch_appends_exact_java_block() {
        let existing = "quarkus.http.port=8080\n";
        let patched = patched_application_properties(existing).expect("should append");
        assert_eq!(
            patched,
            "quarkus.http.port=8080\n\n# --- NATIVE HTTPS CONFIGURATION ---\n\
quarkus.http.ssl.certificate.key-store-file=keystore.p12\n\
quarkus.http.ssl.certificate.key-store-password=jmedia_secure\n\
quarkus.http.ssl-port=8443\n"
        );
        assert!(patched.starts_with(existing));
        assert!(patched.ends_with(ssl_properties_block()));
    }

    #[test]
    fn https_properties_patch_skips_when_both_present() {
        let existing = "quarkus.http.ssl.certificate.key-store-file=other.p12\n\
quarkus.http.ssl.certificate.key-store-password=secret\n";
        assert_eq!(patched_application_properties(existing), None);
    }

    #[test]
    fn https_properties_patch_matches_java_contains_quirk_on_commented_block() {
        // The Java reference application.properties ships the SSL properties
        // commented out; `line.contains(...)` still sees them and skips append.
        let existing = "# --- NATIVE HTTPS CONFIGURATION (DISABLED) ---\n\
# quarkus.http.ssl.certificate.key-store-file=keystore.p12\n\
# quarkus.http.ssl.certificate.key-store-password=jmedia_secure\n\
# quarkus.http.ssl-port=8443\n";
        assert_eq!(patched_application_properties(existing), None);
    }

    #[test]
    fn https_properties_patch_appends_when_only_one_present() {
        let existing = "quarkus.http.ssl.certificate.key-store-file=keystore.p12\n";
        let patched = patched_application_properties(existing).expect("should append full block");
        assert!(patched.contains("# --- NATIVE HTTPS CONFIGURATION ---"));
        assert_eq!(
            patched
                .matches("quarkus.http.ssl.certificate.key-store-file=")
                .count(),
            2
        );
        assert_eq!(
            patched
                .matches("quarkus.http.ssl.certificate.key-store-password=")
                .count(),
            1
        );
    }

    #[test]
    fn https_properties_candidate_order_matches_java() {
        assert_eq!(
            APPLICATION_PROPERTIES_CANDIDATES,
            [
                "src/main/resources/application.properties",
                "target/classes/application.properties",
                "application.properties"
            ]
        );
    }

    #[test]
    fn browse_path_classification() {
        assert!(is_video_browse_path("/api/settings/1/browse-video-folder"));
        assert!(is_video_browse_path("/api/settings/1/browse-video-folder/"));
        assert!(!is_video_browse_path("/api/settings/1/browse-folder"));
        assert!(!is_video_browse_path(
            "/api/settings/1/browse-video-folder-x"
        ));
    }

    #[test]
    fn browse_error_messages_match_java() {
        let timeout = browse_error_response(&PickerError::Timeout);
        assert_eq!(timeout.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let headless = browse_error_response(&PickerError::Headless);
        assert_eq!(headless.status(), StatusCode::INTERNAL_SERVER_ERROR);
        // Response bodies are checked in async-free form through the Java
        // message helper used by the handler.
        assert_eq!(PickerError::Timeout.java_message(), "null");
    }
}
