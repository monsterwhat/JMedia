//! M3U playlist import + live channel APIs
//! (port of `API/Rest/M3uImportApi.java` + `Services/M3uService.java`).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::iptv_repo::{self, LiveChannelRow};
use jmedia_db::music_repo::now_local_iso;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::AppState;
use crate::live_groups;
use crate::m3u;
use crate::stream_check;

fn json_status(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn json_error_status(status: StatusCode, message: impl Into<String>) -> Response {
    json_status(status, json!({ "success": false, "error": message.into() }))
}

/// JAX-RS converts numeric `@PathParam`/`@QueryParam` values before invoking
/// the handler and answers 404 when the conversion fails.
fn parse_numeric_param(raw: &str) -> Result<i64, Response> {
    raw.parse::<i64>()
        .map_err(|_| StatusCode::NOT_FOUND.into_response())
}

fn query_long(params: &HashMap<String, String>, key: &str) -> Result<Option<i64>, Response> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => parse_numeric_param(raw).map(Some),
    }
}

fn query_int(params: &HashMap<String, String>, key: &str) -> Result<Option<i64>, Response> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i32>()
            .map(|value| Some(value as i64))
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

fn path_id(raw: &str) -> Result<i64, Response> {
    parse_numeric_param(raw)
}

fn body_text_opt(body: &Value, key: &str) -> Option<String> {
    match body.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

fn body_i64(body: &Value, key: &str, default: i64) -> i64 {
    match body.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        _ => default,
    }
}

/// M3uImportApi.extractNameFromUrl: last URL path segment without extension,
/// `-`/`_` replaced with spaces; falls back to "Imported Playlist".
fn extract_name_from_url_api(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        let path = parsed.path();
        let segment = path.rsplit('/').next().unwrap_or("");
        if !segment.is_empty() {
            let mut segment = segment;
            if let Some(dot) = segment.rfind('.')
                && dot > 0
            {
                segment = &segment[..dot];
            }
            return segment.replace(['-', '_'], " ");
        }
    }
    "Imported Playlist".to_string()
}

fn db_failure(context: &str, e: impl std::fmt::Display) -> Response {
    error!("{}: {}", context, e);
    json_error_status(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Database error: {e}"),
    )
}

/// `M3uService.importEntries`: create live channels for parsed M3U entries
/// inside the caller's transaction.
async fn import_entries_tx(
    conn: &mut sqlx::SqliteConnection,
    playlist_id: i64,
    profile_id: Option<i64>,
    playlist_name: Option<String>,
    entries: &[m3u::M3uEntry],
) -> Result<Value, sqlx::Error> {
    let mut channels_created = 0i64;
    let mut failed_entries = 0i64;
    let mut errors: Vec<String> = Vec::new();
    let mut channel_number = 1i64;
    for entry in entries {
        let Some(stream_url) = entry.stream_url.as_deref().filter(|u| !u.trim().is_empty()) else {
            failed_entries += 1;
            errors.push(format!(
                "Skipping entry with no URL: {}",
                entry.name.as_deref().unwrap_or("unknown")
            ));
            continue;
        };
        let catchup = entry.catchup_enabled != Some(false)
            && (entry
                .catchup_type
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || entry
                    .catchup_source
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                || entry.catchup_days.is_some_and(|d| d > 0));
        let (catchup_type, catchup_source, catchup_days, catchup_correction_hours) = if catchup {
            let days = match entry.catchup_days {
                Some(d) if d > 0 => d,
                _ => 7,
            };
            let ctype = match entry
                .catchup_type
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                Some(s) => s.to_string(),
                None => {
                    if entry
                        .catchup_source
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        "default".to_string()
                    } else {
                        "shift".to_string()
                    }
                }
            };
            (
                Some(ctype),
                entry.catchup_source.clone(),
                Some(days),
                entry.catchup_correction_hours,
            )
        } else {
            (None, None, None, None)
        };
        let this_number = channel_number;
        channel_number += 1;
        let channel = LiveChannelRow {
            id: 0,
            profile_id,
            playlist_id: Some(playlist_id),
            name: entry.name.clone(),
            stream_url: Some(stream_url.to_string()),
            logo_url: entry.logo_url.clone(),
            group_title: entry.group_title.clone(),
            group_titles: iptv_repo::encode_group_titles(&entry.group_titles),
            catchup_type,
            catchup_source,
            catchup_days,
            catchup_correction_hours,
            tvg_id: entry.tvg_id.clone(),
            tvg_name: entry.tvg_name.clone(),
            country: entry.country.clone(),
            channel_number: Some(this_number),
            is_favorite: Some(false),
            is_radio: Some(entry.is_radio),
            stream_status: None,
            last_checked: None,
            last_watched: None,
            created_at: Some(now_local_iso()),
        };
        match iptv_repo::insert_channel_tx(&mut *conn, &channel).await {
            Ok(_) => channels_created += 1,
            Err(e) => {
                let message = format!(
                    "Error importing '{}': {}",
                    entry.name.as_deref().unwrap_or(""),
                    e
                );
                warn!("{}", message);
                failed_entries += 1;
                errors.push(message);
            }
        }
    }
    iptv_repo::set_playlist_channel_count_tx(&mut *conn, playlist_id, channels_created).await?;
    let message = format!(
        "Import complete: {} channels created{}",
        channels_created,
        if failed_entries > 0 {
            format!(", {failed_entries} failed")
        } else {
            String::new()
        }
    );
    Ok(json!({
        "playlistId": playlist_id,
        "playlistName": playlist_name,
        "totalEntries": entries.len() as i64,
        "channelsCreated": channels_created,
        "failedEntries": failed_entries,
        "message": message,
        "errors": errors,
    }))
}

/// `POST /api/video/m3u/import`
pub async fn import_playlist(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let playlist_url = body_text_opt(&body, "url");
    let raw_text = body_text_opt(&body, "rawText");
    let mut playlist_name = body_text_opt(&body, "name");
    let profile_id = body_i64(&body, "profileId", 1);
    let import_type = match body.get("type") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "LIVE_TV".to_string(),
        Some(other) => other.to_string(),
    };

    let url_present = playlist_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let raw_present = raw_text.as_deref().is_some_and(|t| !t.trim().is_empty());
    if !url_present && !raw_present {
        return json_error_status(
            StatusCode::BAD_REQUEST,
            "Either playlistUrl or rawText is required",
        );
    }

    match jmedia_db::repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return json_error_status(
                StatusCode::BAD_REQUEST,
                format!("Profile not found: {profile_id}"),
            );
        }
        Err(e) => {
            error!(
                "M3U import: profile lookup failed for {}: {}",
                profile_id, e
            );
            return json_error_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Profile lookup failed: {e}"),
            );
        }
    }

    let m3u_content = if url_present {
        let url = playlist_url.as_deref().unwrap_or("");
        match m3u::fetch_m3u_content(url).await {
            Ok(content) => {
                if playlist_name.as_deref().is_none_or(|n| n.trim().is_empty()) {
                    playlist_name = Some(extract_name_from_url_api(url));
                }
                content
            }
            Err(e) => {
                return json_error_status(
                    StatusCode::BAD_REQUEST,
                    format!("Failed to fetch M3U content: {e}"),
                );
            }
        }
    } else {
        raw_text.unwrap_or_default()
    };

    let entries = m3u::parse(Some(&m3u_content));
    let playlist_name = playlist_name.unwrap_or_else(|| "Imported Playlist".to_string());
    let playlist_url = playlist_url.filter(|u| !u.trim().is_empty());
    let mut tx = match state.video_db.begin().await {
        Ok(tx) => tx,
        Err(e) => return db_failure("M3U import: could not begin transaction", e),
    };
    let playlist_id = match iptv_repo::insert_playlist_tx(
        &mut tx,
        profile_id,
        playlist_url.as_deref(),
        &playlist_name,
        &import_type,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            error!("M3U import: could not create playlist: {}", e);
            return db_failure("M3U import: could not create playlist", e);
        }
    };
    info!(
        "Imported M3U playlist '{}' (profile {}): {} entries",
        playlist_name,
        profile_id,
        entries.len()
    );
    let data = match import_entries_tx(
        &mut tx,
        playlist_id,
        Some(profile_id),
        Some(playlist_name),
        &entries,
    )
    .await
    {
        Ok(data) => data,
        Err(e) => {
            error!("M3U import: channel import failed: {}", e);
            return db_failure("M3U import: channel import failed", e);
        }
    };
    if let Err(e) = tx.commit().await {
        error!("M3U import: transaction commit failed: {}", e);
        return db_failure("M3U import: transaction commit failed", e);
    }
    live_groups::invalidate_categories();
    json_status(StatusCode::OK, json!({ "success": true, "data": data }))
}

/// `GET /api/video/m3u/playlists?profileId=`
pub async fn list_playlists(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    // JAX-RS rejects an unparsable numeric @QueryParam with 404.
    let profile_id = match query_long(&params, "profileId") {
        Ok(Some(v)) => v,
        Ok(None) => 1,
        Err(resp) => return resp,
    };
    match iptv_repo::list_playlists_by_profile(&state.video_db, profile_id).await {
        Ok(rows) => {
            let data: Vec<Value> = rows.iter().map(iptv_repo::playlist_to_list_json).collect();
            json_status(StatusCode::OK, json!({ "success": true, "data": data }))
        }
        Err(e) => db_failure("M3U list playlists failed", e),
    }
}

/// `DELETE /api/video/m3u/{id}`
pub async fn delete_playlist(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Response {
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match iptv_repo::find_playlist(&state.video_db, id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return json_error_status(StatusCode::NOT_FOUND, "Playlist not found");
        }
        Err(e) => return db_failure("M3U delete playlist lookup failed", e),
    }
    let mut tx = match state.video_db.begin().await {
        Ok(tx) => tx,
        Err(e) => return db_failure("M3U delete playlist: could not begin transaction", e),
    };
    if let Err(e) = iptv_repo::delete_channels_for_playlist_tx(&mut tx, id).await {
        error!("M3U delete playlist channels failed: {}", e);
        return db_failure("M3U delete playlist channels failed", e);
    }
    if let Err(e) = iptv_repo::delete_playlist_row_tx(&mut tx, id).await {
        error!("M3U delete playlist failed: {}", e);
        return db_failure("M3U delete playlist failed", e);
    }
    if let Err(e) = tx.commit().await {
        error!("M3U delete playlist commit failed: {}", e);
        return db_failure("M3U delete playlist commit failed", e);
    }
    live_groups::invalidate_categories();
    info!("Deleted M3U playlist {}", id);
    json_status(StatusCode::OK, json!({ "success": true }))
}

/// `PUT /api/video/m3u/{id}`
pub async fn update_playlist(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let name = body_text_opt(&body, "name");
    let url = body_text_opt(&body, "url");
    let playlist_type = body_text_opt(&body, "type");
    match iptv_repo::find_playlist(&state.video_db, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error_status(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => return db_failure("M3U update playlist lookup failed", e),
    }
    if let Err(e) = iptv_repo::update_playlist_fields(
        &state.video_db,
        id,
        name.as_deref(),
        url.as_deref(),
        playlist_type.as_deref(),
    )
    .await
    {
        return db_failure("M3U update playlist failed", e);
    }
    match iptv_repo::find_playlist(&state.video_db, id).await {
        Ok(Some(updated)) => json_status(
            StatusCode::OK,
            json!({ "success": true, "data": iptv_repo::playlist_to_json(&updated) }),
        ),
        Ok(None) => json_error_status(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => db_failure("M3U update playlist reload failed", e),
    }
}

/// `GET /api/video/m3u/channels`
pub async fn list_channels(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let profile_id = match query_long(&params, "profileId") {
        Ok(Some(v)) => v,
        Ok(None) => 1,
        Err(resp) => return resp,
    };
    let playlist_id = match query_long(&params, "playlistId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let page = match query_int(&params, "page") {
        Ok(v) => v.filter(|p| *p >= 1).unwrap_or(1),
        Err(resp) => return resp,
    };
    let limit = match query_int(&params, "limit") {
        Ok(v) => v.filter(|l| *l > 0).unwrap_or(100),
        Err(resp) => return resp,
    };
    let group = params.get("group").map(String::as_str);
    let search = params.get("search").map(String::as_str);
    let status = params.get("status").map(String::as_str);
    let favorites = params
        .get("favorites")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    match iptv_repo::list_channels_paginated(
        &state.video_db,
        profile_id,
        playlist_id,
        group,
        search,
        status,
        favorites,
        page,
        limit,
    )
    .await
    {
        Ok((total, rows)) => {
            let data: Vec<Value> = rows.iter().map(iptv_repo::channel_to_json).collect();
            let has_more = page.saturating_mul(limit) < total;
            json_status(
                StatusCode::OK,
                json!({
                    "success": true,
                    "totalCount": total,
                    "hasMore": has_more,
                    "nextPage": page + 1,
                    "data": data,
                }),
            )
        }
        Err(e) => db_failure("M3U list channels failed", e),
    }
}

/// `DELETE /api/video/m3u/channels/{id}`
pub async fn delete_channel(State(state): State<AppState>, Path(raw_id): Path<String>) -> Response {
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let channel = match iptv_repo::find_channel(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error_status(StatusCode::NOT_FOUND, "Channel not found"),
        Err(e) => return db_failure("M3U delete channel lookup failed", e),
    };
    let mut tx = match state.video_db.begin().await {
        Ok(tx) => tx,
        Err(e) => return db_failure("M3U delete channel: could not begin transaction", e),
    };
    if let Err(e) = iptv_repo::delete_channel_row_tx(&mut tx, id).await {
        error!("M3U delete channel failed: {}", e);
        return db_failure("M3U delete channel failed", e);
    }
    if let Some(playlist_id) = channel.playlist_id
        && let Err(e) = sqlx::query(
            "UPDATE m3u_playlist SET channel_count = \
             (SELECT COUNT(*) FROM live_channel WHERE playlist_id = ?1) WHERE id = ?1",
        )
        .bind(playlist_id)
        .execute(&mut *tx)
        .await
    {
        error!(
            "M3U delete channel: could not update playlist {} count: {}",
            playlist_id, e
        );
        return db_failure("M3U delete channel playlist count failed", e);
    }
    if let Err(e) = tx.commit().await {
        error!("M3U delete channel commit failed: {}", e);
        return db_failure("M3U delete channel commit failed", e);
    }
    live_groups::invalidate_categories();
    json_status(StatusCode::OK, json!({ "success": true }))
}

/// `POST /api/video/m3u/channels/{id}/status`
pub async fn update_channel_status(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let status = body_text_opt(&body, "status");
    let channel = match iptv_repo::find_channel(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error_status(StatusCode::NOT_FOUND, "Channel not found"),
        Err(e) => return db_failure("M3U update status lookup failed", e),
    };
    let Some(status) = status.filter(|s| s == "working" || s == "dead") else {
        return json_error_status(
            StatusCode::BAD_REQUEST,
            "Status must be 'working' or 'dead'",
        );
    };
    let was_visible = channel.stream_status.as_deref() != Some("dead");
    let now_visible = status != "dead";
    if let Err(e) = iptv_repo::update_channel_status_local_now(&state.video_db, id, &status).await {
        return db_failure("M3U update status failed", e);
    }
    if was_visible != now_visible {
        live_groups::invalidate_categories();
    }
    json_status(StatusCode::OK, json!({ "success": true }))
}

/// `POST /api/video/m3u/channels/{id}/favorite`
pub async fn toggle_favorite(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let channel = match iptv_repo::find_channel(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error_status(StatusCode::NOT_FOUND, "Channel not found"),
        Err(e) => return db_failure("M3U favorite lookup failed", e),
    };
    let new_value = !channel.is_favorite.unwrap_or(false);
    if let Err(e) = iptv_repo::set_channel_favorite(&state.video_db, id, new_value).await {
        return db_failure("M3U favorite update failed", e);
    }
    json_status(
        StatusCode::OK,
        json!({ "success": true, "isFavorite": new_value }),
    )
}

/// `POST /api/video/m3u/check-status`
pub async fn check_status(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    tokio::spawn(async move {
        stream_check::check_all_channels(state).await;
    });
    json_status(
        StatusCode::OK,
        json!({ "success": true, "message": "Stream check started in background" }),
    )
}

/// `GET /api/video/m3u/groups?profileId=`
pub async fn list_groups(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let profile_id = match query_long(&params, "profileId") {
        Ok(Some(v)) => v,
        Ok(None) => 1,
        Err(resp) => return resp,
    };
    let channels = match iptv_repo::find_channels_by_profile(&state.video_db, profile_id).await {
        Ok(c) => c,
        Err(e) => return db_failure("M3U list groups failed", e),
    };
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<(String, String, i64)> = Vec::new();
    for ch in &channels {
        for group in ch.all_group_titles() {
            let lower = group.to_lowercase();
            if let Some(&i) = index.get(&lower) {
                groups[i].2 += 1;
            } else {
                index.insert(lower.clone(), groups.len());
                groups.push((group, lower, 1));
            }
        }
    }
    groups.sort_by(|a, b| a.1.cmp(&b.1));
    let data: Vec<Value> = groups
        .into_iter()
        .map(|(name, _, count)| json!({ "name": name, "count": count }))
        .collect();
    json_status(StatusCode::OK, json!({ "success": true, "data": data }))
}

/// `GET /api/video/m3u/stream/{id}`
pub async fn stream_channel(State(state): State<AppState>, Path(raw_id): Path<String>) -> Response {
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let channel = match iptv_repo::find_channel(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error_status(StatusCode::NOT_FOUND, "Channel not found"),
        Err(e) => return db_failure("M3U stream lookup failed", e),
    };
    let Some(url) = channel
        .stream_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
    else {
        return json_error_status(StatusCode::NOT_FOUND, "Channel not found");
    };
    match HeaderValue::from_str(url) {
        Ok(value) => (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, value)]).into_response(),
        Err(e) => {
            warn!("M3U stream channel {} has an invalid URL header: {}", id, e);
            json_error_status(StatusCode::INTERNAL_SERVER_ERROR, "Invalid stream URL")
        }
    }
}

/// `POST /api/video/m3u/refresh/{id}`
pub async fn refresh_playlist(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let id = match path_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let playlist = match iptv_repo::find_playlist(&state.video_db, id).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_error_status(StatusCode::NOT_FOUND, "Playlist not found"),
        Err(e) => return db_failure("M3U refresh lookup failed", e),
    };
    let Some(url) = playlist.url.as_deref().filter(|u| !u.trim().is_empty()) else {
        return json_error_status(
            StatusCode::BAD_REQUEST,
            "Playlist has no URL to refresh from",
        );
    };
    let m3u_content = match m3u::fetch_m3u_content(url).await {
        Ok(content) => content,
        Err(e) => {
            return json_error_status(
                StatusCode::BAD_REQUEST,
                format!("Failed to fetch M3U content: {e}"),
            );
        }
    };
    let entries = m3u::parse(Some(&m3u_content));
    let profile_id = playlist.profile_id;
    let playlist_name = playlist.name.clone();
    let mut tx = match state.video_db.begin().await {
        Ok(tx) => tx,
        Err(e) => return db_failure("M3U refresh: could not begin transaction", e),
    };
    if let Err(e) = iptv_repo::delete_channels_for_playlist_tx(&mut tx, id).await {
        error!("M3U refresh delete channels failed: {}", e);
        return db_failure("M3U refresh delete channels failed", e);
    }
    if let Err(e) = iptv_repo::set_playlist_last_refreshed_tx(&mut tx, id).await {
        error!("M3U refresh update timestamp failed: {}", e);
        return db_failure("M3U refresh update timestamp failed", e);
    }
    info!("Refreshed M3U playlist '{}': {} entries", id, entries.len());
    let data = match import_entries_tx(&mut tx, id, profile_id, playlist_name, &entries).await {
        Ok(data) => data,
        Err(e) => {
            error!("M3U refresh import failed: {}", e);
            return db_failure("M3U refresh import failed", e);
        }
    };
    if let Err(e) = tx.commit().await {
        error!("M3U refresh commit failed: {}", e);
        return db_failure("M3U refresh commit failed", e);
    }
    live_groups::invalidate_categories();
    json_status(StatusCode::OK, json!({ "success": true, "data": data }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_name_extraction_matches_java() {
        assert_eq!(
            extract_name_from_url_api("https://host/lists/my-cool_list.m3u8?token=1"),
            "my cool list"
        );
        assert_eq!(
            extract_name_from_url_api("https://host/path/"),
            "Imported Playlist"
        );
        assert_eq!(extract_name_from_url_api("not a url"), "Imported Playlist");
    }
}
