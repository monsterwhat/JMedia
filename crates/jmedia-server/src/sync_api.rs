//! `/api/sync/*` endpoints (port of `API/Rest/SyncAPI.java` and
//! `API/Rest/SyncExchangeAPI.java`).

use std::fmt::Write as _;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use jmedia_db::settings_repo::{self, SettingsRow};
use jmedia_db::sync_repo;
use rand::RngCore;
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::AppState;
use crate::http::{err, ok, raw_json};
use crate::middleware::AuthContext;
use crate::sync_exchange::{self, SyncExchangeRequest};

type Q = std::collections::HashMap<String, String>;

pub fn normalize_url(url: Option<&str>) -> Option<String> {
    let url = url?;
    let mut value = url.trim().to_string();
    if !value.contains("://") {
        value = format!("https://{value}");
    }
    Some(value.trim_end_matches('/').to_string())
}

fn java_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn validate_uri_syntax(url: &str) -> Result<(), String> {
    if url.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ' ' | '"' | '<' | '>' | '{' | '}' | '|' | '\\' | '^' | '`'
            )
    }) {
        return Err("Illegal character in URL".to_string());
    }
    let Some(colon) = url.find(':') else {
        return Err("Expected scheme name".to_string());
    };
    let scheme = &url[..colon];
    let mut chars = scheme.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return Err("Malformed scheme".to_string()),
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return Err("Malformed scheme".to_string());
    }
    Ok(())
}

fn forbidden() -> Response {
    err(StatusCode::FORBIDDEN, "Admin access required")
}

fn sync_settings_json(settings: &SettingsRow) -> Value {
    json!({
        "syncEnabled": settings.sync_enabled.unwrap_or(false),
        "syncSchedule": settings.sync_schedule,
        "syncMusicEnabled": settings.sync_music_enabled.unwrap_or(true),
        "syncVideoEnabled": settings.sync_video_enabled.unwrap_or(false),
        "syncTimelinesEnabled": settings.sync_timelines_enabled.unwrap_or(false),
        "syncPlaylistsEnabled": settings.sync_playlists_enabled.unwrap_or(false),
        "syncSubtitlesEnabled": settings.sync_subtitles_enabled.unwrap_or(false),
        "syncApiKey": settings.sync_api_key,
        "syncItemLimit": settings.sync_item_limit.unwrap_or(0),
    })
}

async fn load_settings(state: &AppState) -> Result<SettingsRow, Response> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .map_err(|e| {
        error!("Failed to load sync settings: {}", e);
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to load sync settings",
        )
    })
}

async fn save_settings(state: &AppState, settings: &SettingsRow) -> Result<(), Response> {
    settings_repo::save_settings(&state.settings, settings)
        .await
        .map_err(|e| {
            error!("Failed to save sync settings: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save sync settings",
            )
        })
}

fn trigger_response(state: &AppState, data: &Value) -> Response {
    if state.sync.is_sync_in_progress() {
        return ok(json!({ "message": "Sync already in progress" }));
    }
    let mut sync_type = "ALL".to_string();
    let mut limit = 0i64;
    if let Value::Object(map) = data {
        if map.contains_key("type") {
            match map.get("type") {
                Some(Value::String(s)) => sync_type = s.to_uppercase(),
                _ => {
                    error!("Sync trigger: 'type' must be a string");
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
                }
            }
        }
        if map.contains_key("limit") {
            limit = match map.get("limit") {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .unwrap_or(0),
                _ => {
                    error!("Sync trigger: 'limit' must be a number");
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
                }
            };
        }
    }
    let state_clone = state.clone();
    let sync = state.sync.clone();
    let sync_type_clone = sync_type.clone();
    tokio::spawn(async move {
        sync.sync_all_servers(&state_clone, &sync_type_clone, limit)
            .await;
    });
    ok(json!({
        "message": "Sync started",
        "type": sync_type,
        "limit": limit,
    }))
}

/// `POST /api/sync/trigger`
pub async fn trigger_sync(State(state): State<AppState>, Json(data): Json<Value>) -> Response {
    trigger_response(&state, &data)
}

/// `POST /api/sync/trigger/{type}`
pub async fn trigger_sync_by_type(
    State(state): State<AppState>,
    Path(sync_type): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    trigger_response(&state, &json!({ "type": sync_type }))
}

/// `GET /api/sync/status`
pub async fn get_sync_status(State(state): State<AppState>) -> Response {
    ok(state.sync.status_snapshot(&state).await)
}

/// `GET /api/sync/settings`
pub async fn get_sync_settings(State(state): State<AppState>) -> Response {
    match load_settings(&state).await {
        Ok(settings) => ok(sync_settings_json(&settings)),
        Err(resp) => resp,
    }
}

/// `PUT /api/sync/settings`
pub async fn update_sync_settings(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(data): Json<Value>,
) -> Response {
    if !ctx.is_admin {
        return forbidden();
    }
    let Value::Object(map) = data else {
        error!("Sync settings update: request body must be a JSON object");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    let mut settings = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let bad_value = |key: &str| -> Response {
        error!("Sync settings update: invalid value for '{}'", key);
        err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    };
    for key in [
        "syncEnabled",
        "syncMusicEnabled",
        "syncVideoEnabled",
        "syncTimelinesEnabled",
        "syncPlaylistsEnabled",
        "syncSubtitlesEnabled",
    ] {
        if let Some(value) = map.get(key) {
            let parsed = match value {
                Value::Bool(b) => Some(*b),
                Value::Null => None,
                _ => return bad_value(key),
            };
            match key {
                "syncEnabled" => settings.sync_enabled = parsed,
                "syncMusicEnabled" => settings.sync_music_enabled = parsed,
                "syncVideoEnabled" => settings.sync_video_enabled = parsed,
                "syncTimelinesEnabled" => settings.sync_timelines_enabled = parsed,
                "syncPlaylistsEnabled" => settings.sync_playlists_enabled = parsed,
                "syncSubtitlesEnabled" => settings.sync_subtitles_enabled = parsed,
                _ => {}
            }
        }
    }
    if let Some(value) = map.get("syncSchedule") {
        match value {
            Value::String(s) => settings.sync_schedule = Some(s.clone()),
            Value::Null => settings.sync_schedule = None,
            _ => return bad_value("syncSchedule"),
        }
    }
    if let Some(value) = map.get("syncApiKey") {
        match value {
            Value::String(s) => settings.sync_api_key = Some(s.clone()),
            Value::Null => settings.sync_api_key = None,
            _ => return bad_value("syncApiKey"),
        }
    }
    if let Some(value) = map.get("syncItemLimit") {
        match value {
            Value::Number(n) => {
                settings.sync_item_limit = Some(
                    n.as_i64()
                        .or_else(|| n.as_f64().map(|f| f as i64))
                        .unwrap_or(0),
                );
            }
            _ => return bad_value("syncItemLimit"),
        }
    }
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    ok(sync_settings_json(&settings))
}

/// `POST /api/sync/settings/generate-api-key`
pub async fn generate_api_key(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if !ctx.is_admin {
        return forbidden();
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut new_key = String::with_capacity(3 + 64);
    new_key.push_str("jm_");
    for b in bytes {
        let _ = write!(&mut new_key, "{b:02x}");
    }
    let mut settings = match load_settings(&state).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    settings.sync_api_key = Some(new_key.clone());
    if let Err(resp) = save_settings(&state, &settings).await {
        return resp;
    }
    ok(json!({ "apiKey": new_key }))
}

/// `GET /api/sync/logs?limit=20`
pub async fn get_sync_logs(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let limit = match crate::http::query_int(&q, "limit") {
        Ok(value) => value.unwrap_or(20),
        Err(resp) => return resp,
    };
    match sync_repo::list_sync_logs(&state.settings, limit).await {
        Ok(logs) => ok(logs),
        Err(e) => {
            error!("Failed to load sync logs: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load sync logs",
            )
        }
    }
}

fn body_string(map: &Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

/// `GET /api/sync/servers`
pub async fn list_servers(State(state): State<AppState>) -> Response {
    match sync_repo::list_servers(&state.settings).await {
        Ok(servers) => ok(servers.iter().map(|s| s.to_json()).collect::<Vec<_>>()),
        Err(e) => {
            error!("Failed to list sync servers: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to list sync servers",
            )
        }
    }
}

/// `POST /api/sync/servers`
pub async fn add_server(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let Value::Object(map) = body else {
        return err(StatusCode::BAD_REQUEST, "Invalid request body");
    };
    let name = body_string(&map, "name");
    let url = body_string(&map, "url");
    let api_key = body_string(&map, "apiKey");

    if name.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true) {
        return err(StatusCode::BAD_REQUEST, "Server name is required");
    }
    let name = name.unwrap_or_default();
    let Some(url_raw) = url.filter(|s| !s.trim().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "Server URL is required");
    };
    let normalized = normalize_url(Some(&url_raw)).unwrap_or_default();
    if java_len(&normalized) > 500 {
        return err(
            StatusCode::BAD_REQUEST,
            "Server URL must not exceed 500 characters",
        );
    }
    if let Err(msg) = validate_uri_syntax(&normalized) {
        return err(
            StatusCode::BAD_REQUEST,
            format!("Invalid server URL format: {msg}"),
        );
    }
    let Some(api_key) = api_key.filter(|s| !s.trim().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "API key is required");
    };
    if java_len(&api_key) > 255 {
        return err(
            StatusCode::BAD_REQUEST,
            "API key must not exceed 255 characters",
        );
    }
    if java_len(&name) > 255 {
        return err(
            StatusCode::BAD_REQUEST,
            "Server name must not exceed 255 characters",
        );
    }
    match sync_repo::insert_server(&state.settings, &name, &normalized, &api_key, true).await {
        Ok(server) => ok(server.to_json()),
        Err(e) => {
            error!("Failed to add sync server: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to add sync server",
            )
        }
    }
}

/// `PUT /api/sync/servers/{id}`
pub async fn update_server(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    let map = body.as_object().cloned().unwrap_or_default();
    let name = body_string(&map, "name");
    let url = body_string(&map, "url");
    let api_key = body_string(&map, "apiKey");
    let enabled = map.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    if let Some(api_key) = api_key.as_deref()
        && java_len(api_key) > 255
    {
        return err(
            StatusCode::BAD_REQUEST,
            "API key must not exceed 255 characters",
        );
    }
    if let Some(name) = name.as_deref()
        && java_len(name) > 255
    {
        return err(
            StatusCode::BAD_REQUEST,
            "Server name must not exceed 255 characters",
        );
    }
    let normalized_url = match url {
        Some(ref raw) => {
            let normalized = normalize_url(Some(raw)).unwrap_or_default();
            if java_len(&normalized) > 500 {
                return err(
                    StatusCode::BAD_REQUEST,
                    "Server URL must not exceed 500 characters",
                );
            }
            Some(normalized)
        }
        None => None,
    };
    match sync_repo::update_server(
        &state.settings,
        id,
        name.as_deref(),
        normalized_url.as_deref(),
        api_key.as_deref(),
        enabled,
    )
    .await
    {
        Ok(Some(server)) => ok(server.to_json()),
        Ok(None) => err(StatusCode::NOT_FOUND, "Server not found"),
        Err(e) => {
            error!("Failed to update sync server {}: {}", id, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update sync server",
            )
        }
    }
}

/// `POST /api/sync/servers/test-connection`
pub async fn test_connection(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let map = body.as_object().cloned().unwrap_or_default();
    let Some(raw_url) = body_string(&map, "url").filter(|s| !s.trim().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "Server URL is required");
    };
    let url = normalize_url(Some(&raw_url)).unwrap_or_default();
    let Some(api_key) = body_string(&map, "apiKey").filter(|s| !s.trim().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "API key is required");
    };
    info!("Testing connection to sync server: {}", url);
    let reachable = state.sync.remote.check_connection(&url, &api_key).await;
    if reachable {
        info!("Connection test succeeded for {}", url);
        ok(json!({
            "reachable": true,
            "message": "Connection successful",
        }))
    } else {
        error!("Connection test failed for {}", url);
        ok(json!({
            "reachable": false,
            "message": "Server is unreachable — check URL, API key, and that the remote server is running",
        }))
    }
}

/// `DELETE /api/sync/servers/{id}`
pub async fn delete_server(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match sync_repo::delete_server(&state.settings, id).await {
        Ok(true) => ok("Server deleted"),
        Ok(false) => err(StatusCode::NOT_FOUND, "Server not found"),
        Err(e) => {
            error!("Failed to delete sync server {}: {}", id, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to delete sync server",
            )
        }
    }
}

// ---------------------------------------------------------------- peer endpoints

async fn validate_api_key(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let settings = load_settings(state).await?;
    let local_key = settings
        .sync_api_key
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let Some(local_key) = local_key else {
        return Err(err(StatusCode::UNAUTHORIZED, "Invalid API key"));
    };
    let request_key = headers
        .get("x-jmedia-sync-key")
        .and_then(|v| v.to_str().ok());
    if request_key == Some(local_key) {
        Ok(())
    } else {
        Err(err(StatusCode::UNAUTHORIZED, "Invalid API key"))
    }
}

/// `GET /api/sync/ping`
pub async fn ping(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = validate_api_key(&state, &headers).await {
        return resp;
    }
    ok("pong")
}

/// `POST /api/sync/exchange`
pub async fn exchange(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if let Err(resp) = validate_api_key(&state, &headers).await {
        return resp;
    }
    let parsed = match sync_exchange::parse_request(&body) {
        Ok(v) => v,
        Err(e) => {
            warn!("[SyncExchange] Invalid request body: {}", e);
            return err(
                StatusCode::BAD_REQUEST,
                format!("Invalid sync request: {e}"),
            );
        }
    };
    let Some(request): Option<SyncExchangeRequest> = parsed else {
        sync_exchange::log_exchange_entered(None);
        return ok(sync_exchange::empty_response());
    };
    match sync_exchange::exchange(&state, &request).await {
        Ok(response) => raw_json(response),
        Err(e) => {
            error!("[SyncExchange] exchange() failed — {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Sync processing error: {e}"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_url_adds_scheme_and_strips_trailing_slashes() {
        assert_eq!(
            normalize_url(Some(" example.com/ ")).as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            normalize_url(Some("http://host:8080///")).as_deref(),
            Some("http://host:8080")
        );
        assert_eq!(
            normalize_url(Some("https://host/path/")).as_deref(),
            Some("https://host/path")
        );
        assert_eq!(normalize_url(None), None);
        assert_eq!(normalize_url(Some("")).as_deref(), Some("https:"));
    }

    #[test]
    fn uri_syntax_validation_rejects_spaces_and_bad_schemes() {
        assert!(validate_uri_syntax("https://example.com").is_ok());
        assert!(validate_uri_syntax("http://example.com:8080/path").is_ok());
        assert!(validate_uri_syntax("https://exa mple.com").is_err());
        assert!(validate_uri_syntax("1https://example.com").is_err());
    }
}
