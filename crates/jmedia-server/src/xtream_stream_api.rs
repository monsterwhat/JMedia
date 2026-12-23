//! Root-level Xtream Codes streaming endpoints (`API/Rest/XtreamStreamAPI.java`):
//! `/movie/...`, `/series/...`, `/live/...`, `/timeshift/...`, `/streaming/timeshift.php`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::stream::{self, Stream, StreamExt};
use jmedia_db::iptv_repo::{self, LiveChannelRow};
use jmedia_db::repo::UserRow;
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, VideoRow};
use jmedia_db::xtream_session_repo::XtreamSessionRow;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::catchup;
use crate::iptv_auth;
use crate::iptv_public_api::external_base_uri;
use crate::middleware::ClientIp;
use crate::xtream_api;
use crate::xtream_common::XtreamCtx;
use crate::xtream_session;

fn unauthorized_stream_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "user_info": { "auth": 0 } })),
    )
        .into_response()
}

fn proxy_error_json() -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": "Failed to connect to stream" })),
    )
        .into_response()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn url_host_for_log(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "<invalid-url>".to_string())
}

fn header_user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn header_range(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Parse `{id}.{ext}` (or `{id}` when `require_ext` is false, defaulting to `ts`).
/// JAX-RS template `{videoId}.{ext}` uses greedy segment parameters, so the id
/// is everything before the LAST dot; an id containing dots then fails its Long
/// conversion (404). A trailing dot (empty extension) does not match at all.
fn parse_id_ext(file: &str, require_ext: bool) -> Option<(i64, String)> {
    if let Some((id_part, ext)) = file.rsplit_once('.') {
        if id_part.is_empty() || ext.is_empty() {
            return None;
        }
        let id = id_part.parse::<i64>().ok()?;
        return Some((id, ext.to_string()));
    }
    if !require_ext {
        return file.parse::<i64>().ok().map(|id| (id, "ts".to_string()));
    }
    None
}

async fn authenticate_or_401(
    state: &AppState,
    username: &str,
    password: &str,
) -> Result<UserRow, Response> {
    match iptv_auth::authenticate(state, username, password).await {
        Some(user) => Ok(user),
        None => {
            debug!("Stream auth failed for username={}", username);
            Err(unauthorized_stream_response())
        }
    }
}

fn parse_duration_minutes(value: Option<&str>, path_minutes: bool) -> Option<i64> {
    let raw = match value {
        None => "",
        Some(v) => v.trim(),
    };
    if raw.is_empty() {
        return if path_minutes { None } else { Some(60) };
    }
    let parsed = match raw.parse::<i64>() {
        Ok(v) => v,
        Err(e) => {
            warn!("Invalid timeshift duration '{}': {}", raw, e);
            return None;
        }
    };
    if parsed <= 0 {
        return None;
    }
    let minutes = if path_minutes || parsed <= 1440 {
        parsed
    } else {
        (parsed + 59) / 60
    };
    if (1..=1440).contains(&minutes) {
        Some(minutes)
    } else {
        None
    }
}

fn is_native_media_container(ext: &str) -> bool {
    let e = ext.to_lowercase();
    matches!(e.as_str(), "mp4" | "m4v" | "mkv" | "avi")
}

fn parse_range_value(value: &str, len: i64) -> Option<(i64, i64)> {
    let v = value.trim();
    let (mut start, mut end): (i64, i64) = if let Some(suffix_raw) = v.strip_prefix('-') {
        let suffix = suffix_raw.trim().parse::<i64>().ok()?;
        ((len - suffix).max(0), len - 1)
    } else {
        let parts: Vec<&str> = v.split('-').collect();
        let start = parts.first()?.trim().parse::<i64>().ok()?;
        let end = if parts.len() > 1 && !parts[1].trim().is_empty() {
            parts[1].trim().parse::<i64>().ok()?
        } else {
            len - 1
        };
        (start, end)
    };
    if end >= len {
        end = len - 1;
    }
    if start > end {
        start = 0;
        end = len - 1;
    }
    Some((start, end))
}

// ---------------------------------------------------------------- progressive local file

struct ProgressiveState {
    file: tokio::fs::File,
    remaining: i64,
    written: i64,
    content_length: i64,
    served_to_end: bool,
    session: XtreamSessionRow,
    pool: sqlx::SqlitePool,
    video_id: i64,
    ended: bool,
}

async fn proxy_local_video(
    state: &AppState,
    video: &VideoRow,
    ext: &str,
    range_header: Option<&str>,
    rec: &XtreamSessionRow,
) -> Response {
    let library_path = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty());
    let Some(stored_path) = video.path.as_deref().filter(|p| !p.trim().is_empty()) else {
        warn!("Movie file missing: videoId={}, stored path=null", video.id);
        return StatusCode::NOT_FOUND.into_response();
    };
    let base_path = PathBuf::from(stored_path);
    let file_path = if base_path.is_absolute() {
        base_path
    } else if let Some(lib) = library_path.as_deref() {
        PathBuf::from(lib).join(&base_path)
    } else {
        base_path
    };
    let metadata = match tokio::fs::metadata(&file_path).await {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            warn!(
                "Movie file missing: videoId={}, stored path={}, resolved={}",
                video.id,
                stored_path,
                file_path.display()
            );
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            warn!(
                "Movie file missing: videoId={}, stored path={}, resolved={} ({})",
                video.id,
                stored_path,
                file_path.display(),
                e
            );
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let file_length = metadata.len() as i64;
    let mut start = 0i64;
    let mut end = file_length - 1;
    if let Some(rh) = range_header
        && let Some(rest) = rh.strip_prefix("bytes=")
    {
        match parse_range_value(rest, file_length) {
            Some((s, e)) => {
                start = s;
                end = e;
            }
            None => {
                debug!(
                    "Xtream range header '{}' invalid for videoId={}, serving full file",
                    rh, video.id
                );
                start = 0;
                end = file_length - 1;
            }
        }
    }
    if start >= file_length {
        return (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{file_length}"))],
        )
            .into_response();
    }
    let content_length = end - start + 1;
    let served_to_end = end >= file_length - 1;
    let content_type = if ext.eq_ignore_ascii_case("mkv") {
        "video/x-matroska"
    } else if ext.eq_ignore_ascii_case("avi") {
        "video/x-msvideo"
    } else {
        "video/mp4"
    };
    xtream_session::bump_activity(&state.video_db, rec.id, None).await;

    let mut file = match tokio::fs::File::open(&file_path).await {
        Ok(f) => f,
        Err(e) => {
            warn!(
                "Xtream progressive stream for videoId={} aborted after 0 bytes: {}",
                video.id, e
            );
            xtream_session::end_session(&state.video_db, rec, "disconnected", false).await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if let Err(e) = file.seek(std::io::SeekFrom::Start(start as u64)).await {
        warn!(
            "Xtream progressive stream for videoId={} aborted after 0 bytes: {}",
            video.id, e
        );
        xtream_session::end_session(&state.video_db, rec, "disconnected", false).await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let st = ProgressiveState {
        file,
        remaining: content_length,
        written: 0,
        content_length,
        served_to_end,
        session: rec.clone(),
        pool: state.video_db.clone(),
        video_id: video.id,
        ended: false,
    };
    let stream = stream::unfold(st, |mut st| async move {
        if st.remaining <= 0 {
            if !st.ended {
                if st.served_to_end && st.written >= st.content_length {
                    xtream_session::end_session(&st.pool, &st.session, "completed", true).await;
                } else {
                    xtream_session::bump_activity(&st.pool, st.session.id, None).await;
                }
            }
            return None;
        }
        let to_read = st.remaining.min(65536) as usize;
        let mut buf = vec![0u8; to_read];
        match st.file.read(&mut buf).await {
            Ok(0) => {
                if !st.ended {
                    xtream_session::bump_activity(&st.pool, st.session.id, None).await;
                }
                None
            }
            Ok(n) => {
                st.remaining -= n as i64;
                st.written += n as i64;
                buf.truncate(n);
                if st.remaining <= 0 && !st.ended {
                    if st.served_to_end && st.written >= st.content_length {
                        xtream_session::end_session(&st.pool, &st.session, "completed", true).await;
                    } else {
                        xtream_session::bump_activity(&st.pool, st.session.id, None).await;
                    }
                    st.ended = true;
                }
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), st))
            }
            Err(e) => {
                warn!(
                    "Xtream progressive stream for videoId={} aborted after {} bytes: {}",
                    st.video_id, st.written, e
                );
                if !st.ended {
                    xtream_session::end_session(&st.pool, &st.session, "disconnected", false).await;
                    st.ended = true;
                }
                Some((Err(e), st))
            }
        }
    });
    let status = if range_header.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, content_length.to_string());
    if range_header.is_some() {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{file_length}"),
        );
    }
    match builder.body(Body::from_stream(stream)) {
        Ok(resp) => resp,
        Err(e) => {
            error!(
                "Xtream progressive response build failed for videoId={}: {}",
                video.id, e
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_video_with_hls(
    state: &AppState,
    video: &VideoRow,
    video_type: &str,
    ext: &str,
    range_header: Option<&str>,
    user: &UserRow,
    ip: &str,
    headers: &HeaderMap,
) -> Response {
    let user_agent = header_user_agent(headers);
    let title = video.title.clone();
    if ext.eq_ignore_ascii_case("m3u8") {
        let rec = match xtream_session::start_or_reuse(
            &state.video_db,
            video_type,
            &user.username,
            &user.id.to_string(),
            Some(video.id),
            Some("m3u8"),
            Some(ip),
            user_agent.as_deref(),
            title.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                error!(
                    "Xtream session start failed for videoId={}: {}",
                    video.id, e
                );
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        match state
            .hls
            .create_xtream_session(state, video.id, rec.session_id.clone().unwrap_or_default())
            .await
        {
            Ok(session) => {
                let base = external_base_uri(headers, state.config.bind.port());
                let location = format!("{base}api/hls/master/{}.m3u8", session.session_id);
                match HeaderValue::from_str(&location) {
                    Ok(value) => (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, value)])
                        .into_response(),
                    Err(e) => {
                        warn!(
                            "HLS redirect Location invalid for videoId={}: {}",
                            video.id, e
                        );
                        StatusCode::INTERNAL_SERVER_ERROR.into_response()
                    }
                }
            }
            Err(e) => {
                warn!(
                    "HLS session failed for videoId={}, falling back to progressive stream: {}",
                    video.id, e
                );
                proxy_local_video(state, video, ext, range_header, &rec).await
            }
        }
    } else {
        let rec = match xtream_session::start_or_reuse(
            &state.video_db,
            video_type,
            &user.username,
            &user.id.to_string(),
            Some(video.id),
            Some(ext),
            Some(ip),
            user_agent.as_deref(),
            title.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                error!(
                    "Xtream session start failed for videoId={}: {}",
                    video.id, e
                );
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        // Native-container plays stream the file itself: mux any missing sidecar
        // subtitles in first (1-3s, once per file) so the player offers subtitle
        // tracks with instant seeking. Never blocks playback on failure.
        if is_native_media_container(ext) {
            crate::subtitle_mux::ensure_embedded_subtitles(state, video).await;
        }
        proxy_local_video(state, video, ext, range_header, &rec).await
    }
}

// ---------------------------------------------------------------- handlers

pub async fn stream_movie(
    State(state): State<AppState>,
    Path((username, password, file)): Path<(String, String, String)>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    let Some((video_id, ext)) = parse_id_ext(&file, true) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let user = match authenticate_or_401(&state, &username, &password).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let range_header = header_range(&headers);
    info!(
        "Stream movie request: videoId={}, ext={}, range={:?}",
        video_id, ext, range_header
    );
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            warn!("Movie not found: videoId={}", video_id);
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            error!("Stream movie lookup failed for {}: {}", video_id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    stream_video_with_hls(
        &state,
        &video,
        "movie",
        &ext,
        range_header.as_deref(),
        &user,
        &ip,
        &headers,
    )
    .await
}

pub async fn stream_series(
    State(state): State<AppState>,
    Path((username, password, file)): Path<(String, String, String)>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    let Some((video_id, ext)) = parse_id_ext(&file, true) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let user = match authenticate_or_401(&state, &username, &password).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let range_header = header_range(&headers);
    info!(
        "Stream series request: videoId={}, ext={}, range={:?}",
        video_id, ext, range_header
    );
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            warn!("Series episode not found: videoId={}", video_id);
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            error!("Stream series lookup failed for {}: {}", video_id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    stream_video_with_hls(
        &state,
        &video,
        "series",
        &ext,
        range_header.as_deref(),
        &user,
        &ip,
        &headers,
    )
    .await
}

pub async fn stream_live(
    State(state): State<AppState>,
    Path((username, password, file)): Path<(String, String, String)>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    let Some((channel_id, ext)) = parse_id_ext(&file, true) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let user = match authenticate_or_401(&state, &username, &password).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    info!("Stream live request: channelId={}, ext={}", channel_id, ext);
    let channel = match iptv_repo::find_channel(&state.video_db, channel_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            warn!("Live channel not found or no URL: channelId={}", channel_id);
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            error!("Stream live lookup failed for {}: {}", channel_id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(url) = channel
        .stream_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .map(str::to_string)
    else {
        warn!("Live channel not found or no URL: channelId={}", channel_id);
        return StatusCode::NOT_FOUND.into_response();
    };
    let user_agent = header_user_agent(&headers);
    let rec = match xtream_session::start_session(
        &state.video_db,
        "live",
        &user.username,
        &user.id.to_string(),
        Some(channel_id),
        Some(&ext),
        Some(&ip),
        user_agent.as_deref(),
        channel.name.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            error!("Xtream live session start failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    info!(
        "Proxying live stream: channelId={}, host={}",
        channel_id,
        url_host_for_log(&url)
    );
    let ctx = XtreamCtx::new(
        external_base_uri(&headers, state.config.bind.port()),
        username,
        password,
    );
    proxy_external_stream_with_session(&state, &ctx, &url, &rec).await
}

pub async fn stream_timeshift(
    State(state): State<AppState>,
    Path((username, password, duration, start, channel_file)): Path<(
        String,
        String,
        String,
        String,
        String,
    )>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    let Some(minutes) = parse_duration_minutes(Some(&duration), true) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid timeshift duration");
    };
    let Some((channel_id, ext)) = parse_id_ext(&channel_file, false) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    serve_timeshift(
        &state,
        &username,
        &password,
        Some(channel_id),
        Some(&start),
        minutes,
        &ext,
        &ip,
        &headers,
    )
    .await
}

pub async fn stream_timeshift_query(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    let channel_id = match crate::http::query_long(&params, "stream") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(minutes) = parse_duration_minutes(params.get("duration").map(String::as_str), false)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid timeshift duration");
    };
    let username = params.get("username").cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    let start = params.get("start").cloned();
    serve_timeshift(
        &state,
        &username,
        &password,
        channel_id,
        start.as_deref(),
        minutes,
        "ts",
        &ip,
        &headers,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_timeshift(
    state: &AppState,
    path_username: &str,
    path_password: &str,
    channel_id: Option<i64>,
    start: Option<&str>,
    minutes: i64,
    ext: &str,
    ip: &str,
    headers: &HeaderMap,
) -> Response {
    let user = match authenticate_or_401(state, path_username, path_password).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let Some(channel_id) = channel_id else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let channel = match iptv_repo::find_channel(&state.video_db, channel_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            warn!("Timeshift channel not found: {}", channel_id);
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            error!("Timeshift channel lookup failed for {}: {}", channel_id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(start_epoch) = catchup::parse_start(start) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid timeshift start");
    };
    let now = chrono::Utc::now().timestamp();
    if !catchup::is_available(&channel) {
        warn!(
            "Timeshift requested for channel {} without catch-up metadata",
            channel_id
        );
        return StatusCode::NOT_FOUND.into_response();
    }
    if !catchup::is_within_archive(&channel, start_epoch, now) {
        warn!(
            "Timeshift outside archive for channel {}: start={} days={}",
            channel_id,
            start_epoch,
            catchup::archive_days(&channel)
        );
        return StatusCode::NOT_FOUND.into_response();
    }
    let catchup_id = find_catchup_id(state, &channel, start_epoch).await;
    let Some(url) =
        catchup::resolve_url(&channel, start_epoch, minutes, now, catchup_id.as_deref())
    else {
        warn!("Could not build catch-up URL for channel {}", channel_id);
        return json_error(StatusCode::BAD_GATEWAY, "Archive is not available");
    };
    let user_agent = header_user_agent(headers);
    let rec = match xtream_session::start_session(
        &state.video_db,
        "timeshift",
        &user.username,
        &user.id.to_string(),
        Some(channel_id),
        Some(ext),
        Some(ip),
        user_agent.as_deref(),
        channel.name.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            error!("Xtream timeshift session start failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    info!(
        "Proxying timeshift: channelId={} start={} duration={}m",
        channel_id, start_epoch, minutes
    );
    let ctx = XtreamCtx::new(
        external_base_uri(headers, state.config.bind.port()),
        path_username.to_string(),
        path_password.to_string(),
    );
    proxy_external_stream_with_session(state, &ctx, &url, &rec).await
}

async fn find_catchup_id(
    state: &AppState,
    channel: &LiveChannelRow,
    start_epoch: i64,
) -> Option<String> {
    let tvg_id = channel.tvg_id.as_deref().filter(|v| !v.trim().is_empty())?;
    let start_utc = chrono::DateTime::<chrono::Utc>::from_timestamp(start_epoch, 0)?.naive_utc();
    let before = (start_utc - chrono::Duration::minutes(3))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let after = (start_utc + chrono::Duration::minutes(3))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    match iptv_repo::find_epg_for_start(&state.video_db, tvg_id, &before, &after).await {
        Ok(Some(programme)) => programme.catchup_id.filter(|c| !c.trim().is_empty()),
        Ok(None) => None,
        Err(e) => {
            warn!(
                "Timeshift EPG lookup failed for channel {}: {}",
                channel.id, e
            );
            None
        }
    }
}

// ---------------------------------------------------------------- external proxy with session lifecycle

type UpstreamStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

async fn proxy_external_stream_with_session(
    state: &AppState,
    ctx: &XtreamCtx,
    url: &str,
    rec: &XtreamSessionRow,
) -> Response {
    let allow_private = xtream_api::allow_private_sources(state).await;
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Proxy stream error: client build failed: {}", e);
            xtream_session::end_session(&state.video_db, rec, "error", false).await;
            return proxy_error_json();
        }
    };
    let upstream = match xtream_api::open_validated_connection(&client, url, allow_private).await {
        Ok(resp) => resp,
        Err(e) => {
            warn!("Proxy stream error: {} (host={})", e, url_host_for_log(url));
            xtream_session::end_session(&state.video_db, rec, "error", false).await;
            return proxy_error_json();
        }
    };
    if upstream.status().as_u16() >= 400 {
        xtream_session::end_session(&state.video_db, rec, "error", false).await;
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    let content_length = upstream.content_length();
    let is_hls = content_type
        .as_deref()
        .is_some_and(|ct| ct.contains("mpegurl"))
        || url.contains(".m3u8")
        || url.contains(".m3u");
    if is_hls {
        let bytes = match upstream.bytes().await {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!("Proxy stream error: HLS body read failed: {}", e);
                xtream_session::end_session(&state.video_db, rec, "error", false).await;
                return proxy_error_json();
            }
        };
        let body = String::from_utf8_lossy(&bytes);
        let rewritten = xtream_api::rewrite_xtream_hls(&body, url, ctx);
        // Record stays open; HLS live segments bump lastActivity via the proxy endpoint.
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            rewritten,
        )
            .into_response();
    }
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Some(ct) = content_type.as_deref() {
        match HeaderValue::from_str(ct) {
            Ok(v) => builder = builder.header(header::CONTENT_TYPE, v),
            Err(e) => warn!("Proxy stream: invalid upstream Content-Type skipped: {}", e),
        }
    }
    if let Some(len) = content_length.filter(|l| *l > 0) {
        builder = builder.header(header::CONTENT_LENGTH, len);
    }
    let boxed: UpstreamStream = Box::pin(upstream.bytes_stream());
    let initial_remaining = content_length.filter(|l| *l > 0).map(|l| l as i64);
    let pool = state.video_db.clone();
    let session = rec.clone();
    let stream = stream::unfold(
        (boxed, initial_remaining, false),
        move |(mut inner, mut remaining, ended)| {
            let pool = pool.clone();
            let session = session.clone();
            async move {
                match inner.next().await {
                    Some(Ok(bytes)) => {
                        if let Some(rem) = remaining.as_mut() {
                            *rem -= bytes.len() as i64;
                        }
                        let mut ended_now = ended;
                        if !ended_now && remaining.is_some_and(|r| r <= 0) {
                            xtream_session::end_session(&pool, &session, "completed", false).await;
                            ended_now = true;
                        }
                        Some((
                            Ok::<Bytes, reqwest::Error>(bytes),
                            (inner, remaining, ended_now),
                        ))
                    }
                    Some(Err(e)) => {
                        let mut ended_now = ended;
                        if !ended_now {
                            warn!("Proxy stream body error: {}", e);
                            xtream_session::end_session(&pool, &session, "disconnected", false)
                                .await;
                            ended_now = true;
                        }
                        Some((Err(e), (inner, remaining, ended_now)))
                    }
                    None => {
                        if !ended {
                            xtream_session::end_session(&pool, &session, "completed", false).await;
                        }
                        None
                    }
                }
            }
        },
    );
    match builder.body(Body::from_stream(stream)) {
        Ok(resp) => resp,
        Err(e) => {
            warn!("Proxy stream response build failed: {}", e);
            xtream_session::end_session(&state.video_db, rec, "error", false).await;
            proxy_error_json()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_id_ext_and_requires_extension() {
        assert_eq!(
            parse_id_ext("123.mp4", true),
            Some((123, "mp4".to_string()))
        );
        assert_eq!(
            parse_id_ext("123.m3u8", true),
            Some((123, "m3u8".to_string()))
        );
        assert_eq!(parse_id_ext("123", true), None);
        assert_eq!(parse_id_ext("123", false), Some((123, "ts".to_string())));
        assert_eq!(parse_id_ext("123.ts", false), Some((123, "ts".to_string())));
        assert_eq!(parse_id_ext("abc.mp4", true), None);
        // Greedy JAX-RS `{id}.{ext}` puts everything before the last dot in
        // the id, so an extra dot fails Long conversion; a trailing dot 404s.
        assert_eq!(parse_id_ext("123.foo.mp4", true), None);
        assert_eq!(parse_id_ext("123.", true), None);
    }

    #[test]
    fn duration_minutes_match_java_rules() {
        assert_eq!(parse_duration_minutes(Some("60"), true), Some(60));
        assert_eq!(parse_duration_minutes(Some("0"), true), None);
        assert_eq!(parse_duration_minutes(Some("1441"), true), None);
        assert_eq!(parse_duration_minutes(Some("abc"), true), None);
        assert_eq!(parse_duration_minutes(None, true), None);
        assert_eq!(parse_duration_minutes(None, false), Some(60));
        assert_eq!(parse_duration_minutes(Some("  "), false), Some(60));
        assert_eq!(parse_duration_minutes(Some("3600"), false), Some(60));
        assert_eq!(parse_duration_minutes(Some("1440"), false), Some(1440));
        assert_eq!(parse_duration_minutes(Some("86400"), false), Some(1440));
        assert_eq!(parse_duration_minutes(Some("86401"), false), None);
    }

    #[test]
    fn range_parsing_matches_java_fallback() {
        assert_eq!(parse_range_value("0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range_value("100-", 1000), Some((100, 999)));
        assert_eq!(parse_range_value("-50", 1000), Some((950, 999)));
        assert_eq!(parse_range_value("-5000", 1000), Some((0, 999)));
        assert_eq!(parse_range_value("900-5000", 1000), Some((900, 999)));
        assert_eq!(parse_range_value("500-100", 1000), Some((0, 999)));
        assert_eq!(parse_range_value("abc", 1000), None);
        assert_eq!(parse_range_value("", 1000), None);
    }
}
