//! External streaming video links + proxy stream
//! (port of `API/Rest/VideoExternalAPI.java` + `Services/ExternalVideoService.java`).
//!
//! All routes require a session cookie. The proxy endpoint refuses non-http(s)
//! schemes and private/internal target addresses (including redirect hops).

use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::StreamExt;
use jmedia_db::external_video_repo;
use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::http::text;
use crate::live_playback::LivePlaybackRegistry;
use crate::middleware::{AuthContext, ClientIp};

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn proxy_http_client() -> Result<reqwest::Client, reqwest::Error> {
    if let Some(client) = HTTP_CLIENT.get() {
        return Ok(client.clone());
    }
    let built = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    let _ = HTTP_CLIENT.set(built.clone());
    Ok(built)
}

fn json_success(data: Value) -> Response {
    (
        StatusCode::OK,
        Json(json!({ "success": true, "data": data })),
    )
        .into_response()
}

fn json_ok_only() -> Response {
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "success": false, "error": message.into() })),
    )
        .into_response()
}

/// `proxyStream` declares `@Produces(APPLICATION_OCTET_STREAM)`, so even its
/// plain error entities carry `application/octet-stream`.
fn proxy_text(status: StatusCode, body: impl Into<String>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        body.into(),
    )
        .into_response()
}

/// Jackson `JsonNode.asText()`-like conversion for string/other nodes.
fn node_as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn node_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn node_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn parse_entry_type(raw: &str) -> Option<String> {
    match raw {
        "MOVIE" | "EPISODE" => Some(raw.to_string()),
        _ => None,
    }
}

/// `GET /api/video/external/fragment`
pub async fn get_fragment(State(state): State<AppState>) -> Response {
    match state
        .templates
        .render("externalVideoFragment.html", &json!({}))
    {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            error!("External video fragment template failed: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to render external video fragment",
            )
        }
    }
}

/// `GET /api/video/external/list?profileId=`
pub async fn list(
    State(state): State<AppState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // JAX-RS rejects an unparsable numeric @QueryParam with 404.
    let profile_id = match params.get("profileId") {
        None => 1,
        Some(raw) => match raw.parse::<i64>() {
            Ok(v) => v,
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    match external_video_repo::find_external_videos_by_profile(&state.video_db, profile_id).await {
        Ok(rows) => json_success(Value::Array(
            rows.iter()
                .map(external_video_repo::external_video_to_json)
                .collect(),
        )),
        Err(e) => {
            error!(
                "External video list failed for profile {}: {}",
                profile_id, e
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list external videos: {e}"),
            )
        }
    }
}

/// `POST /api/video/external/create`
pub async fn create(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let url = body
        .get("url")
        .filter(|_| body.get("url").is_some())
        .map(node_as_text)
        .unwrap_or_default();
    if url.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "URL is required");
    }
    let title = body.get("title").map(node_as_text);
    // Jackson `JsonNode.asLong()` coerces null/non-numeric to 0; the field is
    // only defaulted to profile 1 when absent.
    let profile_id = if body.get("profileId").is_some() {
        body.get("profileId").and_then(node_as_i64).unwrap_or(0)
    } else {
        1
    };
    let alternative_urls = body.get("alternativeUrls").map(|v| v.to_string());
    let series_title = body.get("seriesTitle").map(node_as_text);
    let season_number = body
        .get("seasonNumber")
        .filter(|v| !v.is_null())
        .map(|v| node_as_i64(v).unwrap_or(0));
    let episode_number = body
        .get("episodeNumber")
        .filter(|v| !v.is_null())
        .map(|v| node_as_i64(v).unwrap_or(0));
    let episode_title = body.get("episodeTitle").map(node_as_text);
    let entry_type = body
        .get("entryType")
        .map(node_as_text)
        .and_then(|raw| parse_entry_type(&raw));

    match jmedia_db::repo::find_profile_by_id(&state.settings, profile_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::BAD_REQUEST, "Profile not found"),
        Err(e) => {
            error!(
                "External video create: profile lookup failed for {}: {}",
                profile_id, e
            );
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Profile lookup failed: {e}"),
            );
        }
    }

    let mut row = external_video_repo::new_external_video(
        profile_id,
        &url,
        title.as_deref(),
        alternative_urls,
        series_title,
        season_number,
        episode_number,
        episode_title,
        entry_type,
    );
    match external_video_repo::insert_external_video(&state.video_db, &row).await {
        Ok(id) => {
            row.id = id;
            info!(
                "Created external video {} ({} -> {})",
                id,
                row.title.as_deref().unwrap_or(""),
                row.source_type.as_deref().unwrap_or("unknown")
            );
            json_success(external_video_repo::external_video_to_json(&row))
        }
        Err(e) => {
            error!("External video create failed: {}", e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Create failed: {e}"),
            )
        }
    }
}

/// `PUT /api/video/external/{id}`
pub async fn update(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    // JAX-RS fails an unparsable numeric @PathParam with 404.
    let id = match raw_id.parse::<i64>() {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut ev = match external_video_repo::find_external_video_by_id(&state.video_db, id).await {
        Ok(Some(ev)) => ev,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Not found"),
        Err(e) => {
            error!("External video update lookup failed for {}: {}", id, e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Lookup failed: {e}"),
            );
        }
    };

    if let Some(v) = body.get("url") {
        ev.url = Some(node_as_text(v));
    }
    if let Some(v) = body.get("title") {
        ev.title = Some(node_as_text(v));
    }
    if let Some(v) = body.get("alternativeUrls") {
        ev.alternative_urls = Some(v.to_string());
    }
    if let Some(v) = body.get("seriesTitle") {
        ev.series_title = Some(node_as_text(v));
    }
    if let Some(v) = body.get("seasonNumber").filter(|v| !v.is_null()) {
        ev.season_number = node_as_i64(v);
    }
    if let Some(v) = body.get("episodeNumber").filter(|v| !v.is_null()) {
        ev.episode_number = node_as_i64(v);
    }
    if let Some(v) = body.get("episodeTitle") {
        ev.episode_title = Some(node_as_text(v));
    }
    if let Some(v) = body.get("entryType") {
        let raw = node_as_text(v);
        match parse_entry_type(&raw) {
            Some(parsed) => ev.entry_type = Some(parsed),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Invalid entryType value: {raw}"),
                );
            }
        }
    }
    ev.source_type = Some(external_video_repo::detect_source_type(ev.url.as_deref()));
    if let Err(e) = external_video_repo::save_external_video(&state.video_db, &ev).await {
        error!("External video update failed for {}: {}", id, e);
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Update failed: {e}"),
        );
    }
    json_success(external_video_repo::external_video_to_json(&ev))
}

/// `DELETE /api/video/external/{id}`
pub async fn delete(State(state): State<AppState>, Path(raw_id): Path<String>) -> Response {
    let id = match raw_id.parse::<i64>() {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    match external_video_repo::delete_external_video(&state.video_db, id).await {
        Ok(()) => {
            info!("Deleted external video {}", id);
            json_ok_only()
        }
        Err(e) => {
            error!("External video delete failed for {}: {}", id, e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Delete failed: {e}"),
            )
        }
    }
}

/// `POST /api/video/external/{id}/progress`
pub async fn update_progress(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let id = match raw_id.parse::<i64>() {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let current_time = body.get("currentTime").and_then(node_as_f64).unwrap_or(0.0);
    let duration = body.get("duration").and_then(node_as_f64).unwrap_or(0.0);
    let ev = match external_video_repo::find_external_video_by_id(&state.video_db, id).await {
        Ok(Some(ev)) => ev,
        Ok(None) => return json_ok_only(),
        Err(e) => {
            error!("External video progress lookup failed for {}: {}", id, e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Progress update failed: {e}"),
            );
        }
    };
    let mut ev = ev;
    ev.current_time = current_time;
    if duration > 0.0 {
        let progress = (current_time / duration).min(1.0);
        ev.watch_progress = Some(progress);
        if progress >= 0.95 {
            ev.watched = Some(true);
        }
    }
    ev.last_updated = Some(jmedia_db::music_repo::now_local_iso());
    if let Err(e) = external_video_repo::save_external_video(&state.video_db, &ev).await {
        error!("External video progress save failed for {}: {}", id, e);
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Progress update failed: {e}"),
        );
    }
    json_ok_only()
}

/// `GET /api/video/external/{id}`
pub async fn get(State(state): State<AppState>, Path(raw_id): Path<String>) -> Response {
    let id = match raw_id.parse::<i64>() {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    match external_video_repo::find_external_video_by_id(&state.video_db, id).await {
        Ok(Some(ev)) => json_success(external_video_repo::external_video_to_json(&ev)),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "Not found"),
        Err(e) => {
            error!("External video get failed for {}: {}", id, e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Lookup failed: {e}"),
            )
        }
    }
}

/// `GET /api/video/external/series-titles`
pub async fn series_titles(State(state): State<AppState>) -> Response {
    match external_video_repo::find_external_series_titles(&state.video_db).await {
        Ok(titles) => json_success(json!(titles)),
        Err(e) => {
            error!("External video series titles failed: {}", e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list series titles: {e}"),
            )
        }
    }
}

/// `GET /api/video/external/series/{seriesTitle}/seasons`
pub async fn series_seasons(
    State(state): State<AppState>,
    Path(series_title): Path<String>,
) -> Response {
    match external_video_repo::find_external_season_numbers(&state.video_db, &series_title).await {
        Ok(seasons) => json_success(json!(seasons)),
        Err(e) => {
            error!(
                "External video seasons failed for '{}': {}",
                series_title, e
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list seasons: {e}"),
            )
        }
    }
}

/// `GET /api/video/external/series/{seriesTitle}/seasons/{seasonNumber}/episodes`
pub async fn series_episodes(
    State(state): State<AppState>,
    Path((series_title, raw_season)): Path<(String, String)>,
) -> Response {
    let season_number = match raw_season.parse::<i32>() {
        Ok(n) => i64::from(n),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    match external_video_repo::find_external_videos_by_series_and_season(
        &state.video_db,
        &series_title,
        Some(season_number),
    )
    .await
    {
        Ok(rows) => json_success(Value::Array(
            rows.iter()
                .map(external_video_repo::external_video_to_json)
                .collect(),
        )),
        Err(e) => {
            error!(
                "External video episodes failed for '{}' S{}: {}",
                series_title, season_number, e
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list episodes: {e}"),
            )
        }
    }
}

/// `GET /api/video/external/movies`
pub async fn movies(State(state): State<AppState>) -> Response {
    match external_video_repo::find_external_movies(&state.video_db).await {
        Ok(rows) => json_success(Value::Array(
            rows.iter()
                .map(external_video_repo::external_video_to_json)
                .collect(),
        )),
        Err(e) => {
            error!("External video movies failed: {}", e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list movies: {e}"),
            )
        }
    }
}

// ---------------------------------------------------------------- proxy stream

fn sanitize_title(title: Option<&str>) -> Option<String> {
    let trimmed = title?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(200).collect())
}

/// Java `URLEncoder.encode(value, UTF_8)`: alphanumerics and `-_.*` are kept,
/// space becomes `+`, everything else `%XX` (uppercase hex).
pub(crate) fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

/// Rewrite an HLS playlist so every segment/variant URL goes through the proxy.
fn rewrite_hls_playlist(body: &str, original_url: &str, track_query: &str) -> String {
    let base_url = match original_url.rfind('/') {
        Some(idx) => &original_url[..=idx],
        None => "",
    };
    if body.is_empty() {
        return "\n".to_string();
    }
    let mut lines: Vec<&str> = body.split('\n').collect();
    while lines.last() == Some(&"") {
        lines.pop();
    }
    let mut out = String::with_capacity(body.len() * 2);
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push_str(line);
            out.push('\n');
        } else {
            let absolute = if trimmed.starts_with("http") {
                trimmed.to_string()
            } else {
                format!("{base_url}{trimmed}")
            };
            out.push_str("/api/video/external/proxy/stream?url=");
            out.push_str(&encode_query_component(&absolute));
            out.push_str(track_query);
            out.push('\n');
        }
    }
    out
}

fn is_unsafe_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_private()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_unsafe_ip(IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xffc0) == 0xfec0
                || (seg[0] & 0xfe00) == 0xfc00
        }
    }
}

/// True when the host is (or resolves to) any non-public address. DNS failure
/// counts as unsafe, matching Java `isUnsafeAddress`.
async fn host_is_unsafe(url: &reqwest::Url) -> bool {
    let Some(raw_host) = url.host_str() else {
        return true;
    };
    let host = raw_host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_unsafe_ip(ip);
    }
    let port = url.port_or_known_default().unwrap_or(80);
    match tokio::net::lookup_host((host, port)).await {
        Ok(addrs) => {
            let mut any = false;
            for addr in addrs {
                any = true;
                if is_unsafe_ip(addr.ip()) {
                    return true;
                }
            }
            !any
        }
        Err(e) => {
            debug!("External proxy DNS lookup failed for '{}': {}", host, e);
            true
        }
    }
}

fn scheme_allowed(url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn tracking_query(kind: Option<&str>, item: Option<i64>, title: Option<&str>) -> String {
    let mut query = String::new();
    if let Some(title) = title.filter(|t| !t.trim().is_empty()) {
        query.push_str("&title=");
        query.push_str(&encode_query_component(title));
    }
    match (kind, item) {
        (Some("live"), Some(id)) => {
            query.push_str("&channelId=");
            query.push_str(&id.to_string());
        }
        (Some(_), Some(id)) => {
            query.push_str("&videoId=");
            query.push_str(&id.to_string());
        }
        _ => {}
    }
    query
}

/// Registers the proxy request in the live playback registry (diagnostics only).
fn begin_tracking(
    registry: &LivePlaybackRegistry,
    kind: Option<&str>,
    item_id: Option<i64>,
    title: Option<&str>,
    user_agent: Option<&str>,
    ctx: &AuthContext,
    ip: &ClientIp,
) -> Option<String> {
    registry.begin(
        Some(ctx.user_id),
        kind,
        item_id,
        title,
        Some(ip.0.as_str()),
        user_agent,
    )
}

/// `GET /api/video/external/proxy/stream?url=&channelId=&videoId=&title=`
pub async fn proxy_stream(
    State(state): State<AppState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(ctx): Extension<AuthContext>,
    Extension(ip): Extension<ClientIp>,
) -> Response {
    // JAX-RS converts @QueryParam Long before invoking the handler and
    // answers 404 when the value is not numeric.
    let parse_query_long = |name: &str| -> Result<Option<i64>, ()> {
        match params.get(name) {
            None => Ok(None),
            Some(raw) => raw.parse::<i64>().map(Some).map_err(|_| ()),
        }
    };
    let channel_id = match parse_query_long("channelId") {
        Ok(value) => value,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let video_id = match parse_query_long("videoId") {
        Ok(value) => value,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let title = params.get("title").cloned();
    let url = params.get("url").cloned();
    let Some(url) = url.filter(|u| !u.trim().is_empty()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let safe_title = sanitize_title(title.as_deref());
    let (track_kind, track_item) = if let Some(channel_id) = channel_id {
        (Some("live"), Some(channel_id))
    } else if let Some(video_id) = video_id {
        (Some("external"), Some(video_id))
    } else {
        (None, None)
    };
    let track_key = begin_tracking(
        &state.live_playback,
        track_kind,
        track_item,
        safe_title.as_deref(),
        user_agent.as_deref(),
        &ctx,
        &ip,
    );
    let track_query = tracking_query(track_kind, track_item, safe_title.as_deref());

    let initial_url = match reqwest::Url::parse(&url) {
        Ok(u) => u,
        Err(e) => {
            warn!("External proxy invalid URL: {}", e);
            return proxy_text(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"));
        }
    };
    if !scheme_allowed(&initial_url) {
        return proxy_text(StatusCode::BAD_REQUEST, "Only http/https URLs are allowed");
    }
    if host_is_unsafe(&initial_url).await {
        debug!(
            "External proxy blocked unsafe target host for {}",
            initial_url.host_str().unwrap_or("")
        );
        return proxy_text(StatusCode::FORBIDDEN, "Target address is not allowed");
    }

    let client = match proxy_http_client() {
        Ok(c) => c,
        Err(e) => {
            error!("External proxy could not build HTTP client: {}", e);
            return proxy_text(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"));
        }
    };
    let upstream_ua = user_agent
        .clone()
        .unwrap_or_else(|| "Mozilla/5.0".to_string());

    let mut current_url = initial_url.clone();
    let mut redirects = 0usize;
    let upstream = loop {
        let referer = format!(
            "{}://{}",
            current_url.scheme(),
            current_url.host_str().unwrap_or("")
        );
        let mut req = client
            .get(current_url.clone())
            .header(header::USER_AGENT, &upstream_ua)
            .header(header::REFERER, referer);
        if let Some(r) = &range {
            req = req.header(header::RANGE, r);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                if e.is_timeout() {
                    warn!(
                        "External proxy upstream timeout for host {}: {}",
                        current_url.host_str().unwrap_or(""),
                        e
                    );
                    return proxy_text(
                        StatusCode::GATEWAY_TIMEOUT,
                        format!("Upstream timeout: {e}"),
                    );
                }
                warn!(
                    "External proxy upstream error for host {}: {}",
                    current_url.host_str().unwrap_or(""),
                    e
                );
                return proxy_text(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"));
            }
        };
        let status = resp.status();
        if status.is_redirection() && redirects < 3 {
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if location.trim().is_empty() {
                break resp;
            }
            let next_url = match current_url.join(&location) {
                Ok(u) => u,
                Err(e) => {
                    warn!("External proxy invalid redirect location: {}", e);
                    return proxy_text(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"));
                }
            };
            if !scheme_allowed(&next_url) {
                return proxy_text(
                    StatusCode::BAD_REQUEST,
                    "Redirect to non-http(s) URL not allowed",
                );
            }
            if host_is_unsafe(&next_url).await {
                debug!(
                    "External proxy blocked unsafe redirect target host for {}",
                    next_url.host_str().unwrap_or("")
                );
                return proxy_text(
                    StatusCode::FORBIDDEN,
                    "Redirect to internal/private address not allowed",
                );
            }
            current_url = next_url;
            redirects += 1;
            continue;
        }
        break resp;
    };

    let upstream_status = upstream.status();
    let upstream_ct = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap_or("").to_string())
        .filter(|s| !s.is_empty());
    let upstream_content_length = upstream.content_length();
    let upstream_content_range = upstream
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let is_hls_content_type = upstream_ct
        .as_deref()
        .is_some_and(|ct| ct.contains("mpegurl") || ct.contains("m3u8") || ct.contains("m3u"));
    let is_hls_url = url.contains(".m3u8") || url.contains(".m3u");
    if is_hls_content_type || is_hls_url {
        let bytes = match upstream.bytes().await {
            Ok(b) => b,
            Err(e) => {
                warn!("External proxy HLS body read failed: {}", e);
                return proxy_text(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"));
            }
        };
        let body = String::from_utf8_lossy(&bytes);
        let rewritten = rewrite_hls_playlist(&body, &url, &track_query);
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            rewritten,
        )
            .into_response();
    }

    let is_partial = upstream_status == StatusCode::PARTIAL_CONTENT && range.is_some();
    let status = if is_partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
        .header("Access-Control-Allow-Headers", "Range")
        .header(header::CACHE_CONTROL, "public, max-age=86400");
    if let Some(ct) = upstream_ct.as_deref() {
        match HeaderValue::from_str(ct) {
            Ok(v) => builder = builder.header(header::CONTENT_TYPE, v),
            Err(e) => warn!(
                "External proxy: invalid upstream Content-Type skipped: {}",
                e
            ),
        }
    }
    if let Some(len) = upstream_content_length.filter(|l| *l > 0) {
        builder = builder.header(header::CONTENT_LENGTH, len);
    }
    if is_partial && let Some(cr) = upstream_content_range.as_deref() {
        match HeaderValue::from_str(cr) {
            Ok(v) => builder = builder.header(header::CONTENT_RANGE, v),
            Err(e) => warn!("External proxy: invalid Content-Range skipped: {}", e),
        }
    }

    let stream = upstream.bytes_stream();
    let body = if let Some(key) = track_key {
        let registry = state.live_playback.clone();
        let mapped = stream.map(move |item| match item {
            Ok(bytes) => {
                registry.record_bytes(&key, bytes.len() as u64);
                Ok(bytes)
            }
            Err(e) => {
                warn!("External proxy stream error for {}: {}", key, e);
                Err(e)
            }
        });
        Body::from_stream(mapped)
    } else {
        Body::from_stream(stream)
    };
    match builder.body(body) {
        Ok(resp) => resp,
        Err(e) => {
            error!("External proxy could not build response: {}", e);
            proxy_text(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_matches_java_urlencoder() {
        assert_eq!(
            encode_query_component("https://e/x y.m3u8?a=1&b=~*"),
            "https%3A%2F%2Fe%2Fx+y.m3u8%3Fa%3D1%26b%3D%7E*"
        );
    }

    #[test]
    fn hls_rewrite_preserves_tags_and_prefixes_urls() {
        let body = "#EXTM3U\n#EXT-X-VERSION:3\nseg1.ts\nhttps://cdn/abs/seg2.ts?x=1\n\n";
        let out = rewrite_hls_playlist(body, "https://host/live/index.m3u8?tok=1", "&videoId=9");
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[0], "#EXTM3U");
        assert_eq!(lines[1], "#EXT-X-VERSION:3");
        assert_eq!(
            lines[2],
            "/api/video/external/proxy/stream?url=https%3A%2F%2Fhost%2Flive%2Fseg1.ts&videoId=9"
        );
        assert_eq!(
            lines[3],
            "/api/video/external/proxy/stream?url=https%3A%2F%2Fcdn%2Fabs%2Fseg2.ts%3Fx%3D1&videoId=9"
        );
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn unsafe_addresses_match_java_rules() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_unsafe_ip(ip.parse().unwrap()), "{ip} should be unsafe");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(!is_unsafe_ip(ip.parse().unwrap()), "{ip} should be public");
        }
    }

    #[test]
    fn tracking_query_is_appended_in_java_order() {
        assert_eq!(
            tracking_query(Some("live"), Some(4), Some("My Ch")),
            "&title=My+Ch&channelId=4"
        );
        assert_eq!(
            tracking_query(Some("external"), Some(7), None),
            "&videoId=7"
        );
        assert_eq!(tracking_query(None, None, None), "");
    }
}
