//! Xtream Codes API (`player_api.php` + its proxy stream)
//! port of `API/Rest/XtreamCodesAPI.java`.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use jmedia_db::music_repo::now_local_iso;
use jmedia_db::repo::{self, UserRow};
use jmedia_db::settings_repo;
use jmedia_db::video_repo;
use regex::Regex;
use serde_json::{Map, Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::epg;
use crate::iptv_auth;
use crate::iptv_public_api::{external_base_uri, split_host_port};
use crate::xtream_catalog;
use crate::xtream_common::{
    XtreamCtx, encode_query_component, epoch_from_local, format_duration, genre_id_list,
    java_double_string, join_comma, json_string_list, numeric_category_id_vec, parse_height,
    parse_width,
};
use crate::xtream_session;

static HLS_URI_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"URI="([^"]+)""#).expect("valid URI attribute regex"));

fn json_ok(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

fn empty_status(status: StatusCode) -> Response {
    status.into_response()
}

fn auth_fail_body() -> Value {
    json!({ "user_info": { "auth": 0 } })
}

fn redact_query(raw_query: Option<&str>) -> Option<String> {
    raw_query.map(|raw| {
        raw.split('&')
            .map(|part| {
                let part_bytes = part.as_bytes();
                if part_bytes.len() >= 9 && part_bytes[..9].eq_ignore_ascii_case(b"password=") {
                    format!("{}***", &part[..9])
                } else {
                    part.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    })
}

/// Host / port / scheme as seen in the request base URI (`uriInfo.getBaseUri()`).
fn request_base_parts(headers: &HeaderMap, default_port: u16) -> (String, u16, String) {
    let host_header = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let (host, port) = split_host_port(host_header, default_port);
    let host = if host.is_empty() {
        "localhost".to_string()
    } else {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_string()
    };
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http".to_string());
    (host, port, scheme)
}

fn parse_user_last_login(value: Option<&str>) -> Option<chrono::NaiveDateTime> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&chrono::Local).naive_local());
    }
    epg::parse_stored_time(raw)
}

fn label_for(video: &jmedia_db::video_repo::VideoRow) -> Option<String> {
    let is_episode = video
        .video_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("episode"))
        || video
            .content_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("episode"));
    if is_episode {
        let show = video
            .series_title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(|t| t.trim().to_string())
            .or_else(|| {
                video
                    .title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| t.trim().to_string())
            })?;
        if let (Some(season), Some(episode)) = (video.season_number, video.episode_number) {
            return Some(format!("{show} S{season:02}E{episode:02}"));
        }
        if let Some(episode_title) = video
            .episode_title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
        {
            return Some(format!("{show} - {}", episode_title.trim()));
        }
        return Some(show);
    }
    video
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| t.trim().to_string())
}

/// `AnnouncementService.loginAnnouncement`: new uploads since the previous login.
async fn login_announcement(state: &AppState, user: &UserRow) -> String {
    const MAX_ITEMS: usize = 6;
    const MAX_MESSAGE_CHARS: usize = 220;
    const FIRST_LOGIN_CATCHUP_DAYS: i64 = 14;
    let now = chrono::Local::now().naive_local();
    let since = parse_user_last_login(user.last_login_at.as_deref());
    let now_str = now_local_iso();
    if let Err(e) = repo::set_last_login(&state.settings, user.id, &now_str).await {
        warn!(
            "Announcement: could not update lastLoginAt for user {}: {}",
            user.username, e
        );
    }
    let effective_since =
        since.unwrap_or_else(|| now - chrono::Duration::days(FIRST_LOGIN_CATCHUP_DAYS));
    let since_text = effective_since.format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
    let fresh = match video_repo::list_videos_added_since(
        &state.video_db,
        &since_text,
        (MAX_ITEMS + 1) as i64,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!("New-uploads query failed for user {}: {}", user.username, e);
            return String::new();
        }
    };
    if fresh.is_empty() {
        return String::new();
    }
    let mut labels: Vec<String> = Vec::new();
    for v in &fresh {
        if labels.len() >= MAX_ITEMS {
            break;
        }
        if let Some(label) = label_for(v)
            && !label.trim().is_empty()
        {
            labels.push(label);
        }
    }
    if labels.is_empty() {
        return String::new();
    }
    let mut message = String::from("New: ");
    let mut extra = fresh.len() - labels.len();
    for (i, label) in labels.iter().enumerate() {
        let part = format!("{}{}", if i == 0 { "" } else { ", " }, label);
        if message.chars().count() + part.chars().count() > MAX_MESSAGE_CHARS {
            extra = fresh.len() - i;
            break;
        }
        message.push_str(&part);
    }
    if extra > 0 || fresh.len() > labels.len() {
        let remaining = extra.max(fresh.len() - labels.len());
        message.push_str(&format!(" (+{remaining} more)"));
    }
    message
}

async fn login_response(
    state: &AppState,
    headers: &HeaderMap,
    user: &UserRow,
    password: &str,
) -> Response {
    let message = login_announcement(state, user).await;
    let epoch = chrono::Utc::now().timestamp();
    let time_now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let timezone = match iana_time_zone::get_timezone() {
        Ok(tz) => tz,
        Err(e) => {
            warn!("Could not detect system timezone; advertising UTC: {}", e);
            "UTC".to_string()
        }
    };
    let (host, port, scheme) = request_base_parts(headers, state.config.bind.port());
    info!("Login response for user={}", user.username);
    json_ok(json!({
        "user_info": {
            "username": user.username,
            "password": password,
            "message": message,
            "auth": 1,
            "status": "Active",
            "exp_date": "4102444800",
            "is_trial": "0",
            "active_cons": "0",
            "created_at": epoch.to_string(),
            "max_connections": "5",
            "allowed_output_formats": ["ts", "m3u8"],
        },
        "server_info": {
            "url": host,
            "port": port.to_string(),
            "https_port": "443",
            "server_protocol": scheme,
            "rtmp_port": "",
            "timezone": timezone,
            "timestamp_now": epoch,
            "time_now": time_now,
            "process": true,
        }
    }))
}

fn effective_movie_rating(v: &jmedia_db::video_repo::VideoRow) -> f64 {
    if v.imdb_rating != 0.0 {
        v.imdb_rating
    } else {
        v.tmdb_rating
    }
}

async fn is_regular_file(path: &str) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.is_file(),
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                debug!("Xtream: file not found at {}", path);
            } else {
                warn!("Xtream: could not read file metadata at {}: {}", path, e);
            }
            false
        }
    }
}

async fn vod_info(
    state: &AppState,
    ctx: &XtreamCtx,
    vod_id: Option<i64>,
    username: &str,
    password: &str,
) -> Response {
    let Some(vod_id) = vod_id else {
        return empty_status(StatusCode::BAD_REQUEST);
    };
    let video = match video_repo::find_video(&state.video_db, vod_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return empty_status(StatusCode::NOT_FOUND),
        Err(e) => {
            error!("getVodInfo: lookup failed for {}: {}", vod_id, e);
            return empty_status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    info!(
        "getVodInfo: vodId={}, title={:?}, tmdbId={:?}, posterPath={:?}, container={:?}",
        vod_id, video.title, video.tmdb_id, video.poster_path, video.container
    );
    let genres = json_string_list(video.genres_json.as_deref());
    let directors = json_string_list(video.directors_json.as_deref());
    let cast = json_string_list(video.cast_json.as_deref());
    let rating = effective_movie_rating(&video);
    let rating_str = java_double_string(rating);
    let rating_5based = (rating / 2.0).ceil();
    let duration_secs = video.duration / 1000;
    let image = ctx.image_url(&video);
    let movie_backdrop = match video
        .backdrop_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        Some(b) => Some(b.to_string()),
        None => video.fanart_path.clone().filter(|p| !p.trim().is_empty()),
    };
    let backdrop_path: Vec<String> = match movie_backdrop {
        Some(path) => {
            if is_regular_file(&path).await {
                vec![format!(
                    "{}art/movie/{}.jpg?username={}&password={}{}",
                    ctx.base_uri,
                    video.id,
                    username,
                    password,
                    ctx.art_cache_bust()
                )]
            } else {
                Vec::new()
            }
        }
        None => Vec::new(),
    };
    let info = json!({
        "name": video.title,
        "o_name": video.title,
        "movie_image": image,
        "cover_big": image,
        "releasedate": video.release_date.clone().unwrap_or_default(),
        "plot": video.overview.clone().unwrap_or_default(),
        "description": video.overview.clone().unwrap_or_default(),
        "rating": rating_str,
        "rating_5based": rating_5based,
        "director": join_comma(&directors),
        "actors": join_comma(&cast),
        "cast": join_comma(&cast),
        "genre": join_comma(&genres),
        "duration_secs": duration_secs,
        "duration": format_duration(duration_secs),
        "bitrate": video.bitrate,
        "youtube_trailer": video.trailer_url.clone().unwrap_or_default(),
        "backdrop_path": backdrop_path,
        "tmdb_id": video.tmdb_id.clone().unwrap_or_default(),
        "video": {
            "codec_name": video.video_codec.clone().unwrap_or_default(),
            "width": parse_width(video.resolution.as_deref()),
            "height": parse_height(video.resolution.as_deref()),
        },
        "audio": {
            "codec_name": video.audio_codec.clone().unwrap_or_default(),
            "channels": video.audio_channels,
        }
    });

    let genre_ids = xtream_catalog::genre_id_by_name(state).await;
    let mut vod_category_ids = genre_id_list(&genres, &genre_ids);
    let collection_ids = match xtream_catalog::vod_collection_ids_by_video(state).await {
        Ok(map) => map.get(&video.id).cloned().unwrap_or_default(),
        Err(e) => {
            warn!(
                "getVodInfo: collection lookup failed for {}: {}",
                video.id, e
            );
            Vec::new()
        }
    };
    if !collection_ids.is_empty() {
        let mut merged = collection_ids;
        for gid in &vod_category_ids {
            if !merged.contains(gid) {
                merged.push(gid.clone());
            }
        }
        vod_category_ids = merged;
    }
    if vod_category_ids.is_empty() {
        vod_category_ids.push(crate::xtream_common::UNCATEGORISED_CATEGORY_ID.to_string());
    }
    let category_id = vod_category_ids.first().cloned().unwrap_or_default();
    let movie_data = json!({
        "stream_id": video.id,
        "name": video.title,
        "added": match video.date_added.as_deref() {
            Some(_) => epoch_from_local(video.date_added.as_deref()).to_string(),
            None => "0".to_string(),
        },
        "category_id": category_id,
        "category_ids": numeric_category_id_vec(&vod_category_ids),
        "stream_icon": image,
        "year": video.release_year.map(|y| y.to_string()).unwrap_or_default(),
        "container_extension": "m3u8",
        "custom_sid": "",
        "direct_source": ctx.xtream_stream_url("movie", video.id, "m3u8"),
    });
    json_ok(json!({ "info": info, "movie_data": movie_data }))
}

async fn series_info(
    state: &AppState,
    ctx: &XtreamCtx,
    series_id: Option<String>,
    username: &str,
    password: &str,
) -> Response {
    let Some(series_id) = series_id else {
        return empty_status(StatusCode::BAD_REQUEST);
    };
    info!(
        "getSeriesInfo: seriesId={}, username={}",
        series_id, username
    );
    let matched = match xtream_catalog::resolve_series(state, &series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            warn!("getSeriesInfo: no series match for seriesId={}", series_id);
            return empty_status(StatusCode::NOT_FOUND);
        }
        Err(e) => {
            error!("getSeriesInfo: lookup failed for {}: {}", series_id, e);
            return empty_status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let episodes = match xtream_catalog::find_episodes_for_series(state, &matched).await {
        Ok(e) => e,
        Err(e) => {
            error!(
                "getSeriesInfo: episode query failed for {}: {}",
                series_id, e
            );
            return empty_status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    info!(
        "getSeriesInfo: matched {} episodes for seriesId={}",
        episodes.len(),
        series_id
    );
    if episodes.is_empty() {
        warn!(
            "getSeriesInfo: seriesId={} has no episodes, treating as not found",
            series_id
        );
        return empty_status(StatusCode::NOT_FOUND);
    }

    let s = &matched;
    let mut info_map = Map::new();
    info_map.insert("name".to_string(), json!(s.title));
    let series_cover = XtreamCtx::series_cover(s.poster_path.as_deref(), "w500");
    let series_cover_big = XtreamCtx::series_cover(s.poster_path.as_deref(), "w1280");
    if series_cover.is_some() {
        info_map.insert("cover".to_string(), json!(series_cover));
        info_map.insert("cover_big".to_string(), json!(series_cover_big));
    } else if s.id != 0 {
        let poster_url = format!(
            "{}art/series/{}.jpg?username={}&password={}{}",
            ctx.base_uri,
            s.id,
            username,
            password,
            ctx.art_cache_bust()
        );
        info_map.insert("cover".to_string(), json!(poster_url));
        info_map.insert("cover_big".to_string(), json!(poster_url));
    } else if let Some(first) = episodes.first() {
        let image = ctx.image_url(first);
        info_map.insert("cover".to_string(), json!(image));
        info_map.insert("cover_big".to_string(), json!(image));
    }
    let plot_text = s
        .overview
        .as_deref()
        .filter(|o| !o.trim().is_empty())
        .unwrap_or("");
    info_map.insert("plot".to_string(), json!(plot_text));
    info_map.insert("description".to_string(), json!(plot_text));
    info_map.insert(
        "cast".to_string(),
        json!(join_comma(&json_string_list(s.cast_json.as_deref()))),
    );
    info_map.insert(
        "director".to_string(),
        json!(join_comma(&json_string_list(s.directors_json.as_deref()))),
    );
    let series_genres = json_string_list(s.genres_json.as_deref());
    info_map.insert("genre".to_string(), json!(join_comma(&series_genres)));
    info_map.insert("releaseDate".to_string(), json!(s.release_date));
    info_map.insert(
        "rating".to_string(),
        json!(match s.tmdb_rating {
            Some(r) => java_double_string(r),
            None => "0".to_string(),
        }),
    );
    info_map.insert(
        "rating_5based".to_string(),
        json!(s.tmdb_rating.map(|r| (r / 2.0).ceil()).unwrap_or(0.0)),
    );
    info_map.insert(
        "youtube_trailer".to_string(),
        json!(s.trailer_url.clone().unwrap_or_default()),
    );
    info_map.insert(
        "episode_run_time".to_string(),
        json!(s.runtime_mins.map(|m| m.to_string()).unwrap_or_default()),
    );
    let mut backdrop_path: Vec<String> = Vec::new();
    if let Some(backdrop) = s.backdrop_path.as_deref().filter(|p| !p.trim().is_empty()) {
        if let Some(bd) = XtreamCtx::series_cover(Some(backdrop), "w1280") {
            backdrop_path.push(bd);
        } else if s.id != 0 {
            backdrop_path.push(format!(
                "{}art/seriesbackdrop/{}.jpg?username={}&password={}{}",
                ctx.base_uri,
                s.id,
                username,
                password,
                ctx.art_cache_bust()
            ));
        }
    }
    info_map.insert("backdrop_path".to_string(), json!(backdrop_path));

    let mut season_numbers: BTreeSet<i64> = BTreeSet::new();
    let mut counts: HashMap<i64, i64> = HashMap::new();
    for e in &episodes {
        let sn = e.season_number.unwrap_or(1);
        season_numbers.insert(sn);
        *counts.entry(sn).or_insert(0) += 1;
    }
    let mut seasons: Vec<Value> = Vec::new();
    for sn in &season_numbers {
        let first_ep = episodes
            .iter()
            .find(|e| e.season_number.unwrap_or(1) == *sn);
        let (cover, cover_big, air_date, overview) = match first_ep {
            Some(ep) => {
                let image = ctx.image_url(ep);
                (
                    image.clone(),
                    image,
                    ep.release_date.clone().unwrap_or_default(),
                    ep.overview.clone().unwrap_or_default(),
                )
            }
            None => (String::new(), String::new(), String::new(), String::new()),
        };
        seasons.push(json!({
            "season_number": sn,
            "name": format!("Season {sn:02}"),
            "episode_count": counts.get(sn).copied().unwrap_or(0),
            "cover": cover,
            "cover_big": cover_big,
            "air_date": air_date,
            "overview": overview,
        }));
    }

    let mut episodes_by_season: Map<String, Value> = Map::new();
    for e in &episodes {
        let sn = e.season_number.unwrap_or(1);
        let season_num = sn.to_string();
        let fallback_title = format!(
            "Episode {}",
            e.episode_number
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".to_string())
        );
        let title_or = e.title.clone().unwrap_or(fallback_title);
        let ep_ext = e
            .container
            .as_deref()
            .map(|c| c.trim().to_lowercase())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "m3u8".to_string());
        let image = ctx.image_url(e);
        let duration_secs = e.duration / 1000;
        let ep_info = json!({
            "name": title_or,
            "movie_image": image,
            "plot": e.overview.clone().unwrap_or_default(),
            "rating": java_double_string(e.imdb_rating),
            "rating_5based": (e.imdb_rating / 2.0).ceil(),
            "releasedate": e.release_date.clone().unwrap_or_default(),
            "duration_secs": duration_secs,
            "duration": format_duration(duration_secs),
        });
        let ep = json!({
            "id": e.id,
            "episode_num": e.episode_number,
            "title": title_or,
            "container_extension": ep_ext,
            "season": sn,
            "custom_sid": "",
            "added": match e.date_added.as_deref() {
                Some(_) => epoch_from_local(e.date_added.as_deref()).to_string(),
                None => "0".to_string(),
            },
            "direct_source": ctx.xtream_stream_url("series", e.id, &ep_ext),
            "info": ep_info,
        });
        match episodes_by_season.get_mut(&season_num) {
            Some(Value::Array(list)) => list.push(ep),
            _ => {
                episodes_by_season.insert(season_num, Value::Array(vec![ep]));
            }
        }
    }

    json_ok(json!({
        "info": Value::Object(info_map),
        "seasons": seasons,
        "episodes": Value::Object(episodes_by_season),
    }))
}

// ---------------------------------------------------------------- thumbnails / artwork

async fn get_thumbnail(state: &AppState, video_id: Option<i64>) -> Response {
    let Some(video_id) = video_id else {
        return empty_status(StatusCode::BAD_REQUEST);
    };
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return empty_status(StatusCode::NOT_FOUND),
        Err(e) => {
            error!("getThumbnail: lookup failed for {}: {}", video_id, e);
            return empty_status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let Some((bytes, _placeholder)) = resolve_video_artwork(state, &video).await else {
        return empty_status(StatusCode::NOT_FOUND);
    };
    serve_jpeg_bytes(bytes, video_id, true).await
}

/// Resolve the best artwork bytes for a video: custom thumbnail path, canonical
/// thumbnail, generated poster webp/png, then the bundled placeholder JPEG.
/// Returns `(bytes, is_placeholder)`.
pub(crate) async fn resolve_video_artwork(
    state: &AppState,
    video: &jmedia_db::video_repo::VideoRow,
) -> Option<(Vec<u8>, bool)> {
    let dir = state.thumbs.thumbnail_dir().await;
    let canonical_name = crate::thumbnails::build_naming(video).thumbnail_name();
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(custom) = video
        .thumbnail_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        candidates.push(std::path::PathBuf::from(custom));
    }
    candidates.push(dir.join(canonical_name));
    candidates.push(dir.join(format!("{}_poster.webp", video.id)));
    candidates.push(dir.join(format!("{}_poster.png", video.id)));
    for path in candidates {
        if !is_regular_file(&path.to_string_lossy()).await {
            continue;
        }
        match tokio::fs::read(&path).await {
            Ok(bytes) if !bytes.is_empty() => return Some((bytes, false)),
            Ok(_) => warn!(
                "getThumbnail: candidate {} was empty for videoId={}",
                path.display(),
                video.id
            ),
            Err(e) => warn!(
                "getThumbnail: candidate {} unreadable for videoId={}: {}",
                path.display(),
                video.id,
                e
            ),
        }
    }
    let placeholder_path = state
        .config
        .assets_dir
        .join("META-INF-resources/images/placeholders/thumbnail.jpg");
    match tokio::fs::read(&placeholder_path).await {
        Ok(bytes) if !bytes.is_empty() => Some((bytes, true)),
        Ok(_) => {
            warn!("getThumbnail: bundled placeholder image is empty");
            None
        }
        Err(e) => {
            error!(
                "getThumbnail: bundled placeholder {} unreadable for videoId={}: {}",
                placeholder_path.display(),
                video.id,
                e
            );
            None
        }
    }
}

async fn serve_jpeg_bytes(bytes: Vec<u8>, video_id: i64, xtream_cache: bool) -> Response {
    let (served_bytes, content_type) = crate::thumbnails::to_jpeg_for_serving(bytes).await;
    if served_bytes.is_empty() {
        warn!(
            "serveThumbnailImage: empty image payload for videoId={}",
            video_id
        );
        return empty_status(StatusCode::NOT_FOUND);
    }
    let cache = if xtream_cache {
        "public, max-age=86400"
    } else {
        "public, max-age=3600"
    };
    match Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, served_bytes.len().to_string())
        .header(header::CACHE_CONTROL, cache)
        .body(Body::from(served_bytes))
    {
        Ok(resp) => resp,
        Err(e) => {
            error!("serveThumbnailImage: response build failed: {}", e);
            empty_status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn get_series_backdrop(state: &AppState, series_id: Option<String>) -> Response {
    let Some(series_id) = series_id else {
        return empty_status(StatusCode::BAD_REQUEST);
    };
    let matched = match xtream_catalog::resolve_series(state, &series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            warn!(
                "getSeriesBackdrop: no series match for seriesId={}",
                series_id
            );
            return empty_status(StatusCode::NOT_FOUND);
        }
        Err(e) => {
            error!("getSeriesBackdrop: lookup failed for {}: {}", series_id, e);
            return empty_status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let Some(backdrop_path) = matched
        .backdrop_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    else {
        warn!(
            "getSeriesBackdrop: seriesId={} has no backdrop path",
            series_id
        );
        return empty_status(StatusCode::NOT_FOUND);
    };
    if !is_regular_file(backdrop_path).await {
        warn!(
            "getSeriesBackdrop: backdrop file missing for seriesId={} at {}",
            series_id, backdrop_path
        );
        return empty_status(StatusCode::NOT_FOUND);
    }
    let bytes = match tokio::fs::read(backdrop_path).await {
        Ok(b) => b,
        Err(e) => {
            error!(
                "getSeriesBackdrop: failure for seriesId={} at {}: {}",
                series_id, backdrop_path, e
            );
            return empty_status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    if bytes.is_empty() {
        warn!(
            "getSeriesBackdrop: empty backdrop file for seriesId={}",
            series_id
        );
        return empty_status(StatusCode::NOT_FOUND);
    }
    let (served_bytes, content_type) = crate::thumbnails::to_jpeg_for_serving(bytes).await;
    if served_bytes.is_empty() {
        warn!(
            "getSeriesBackdrop: empty converted payload for seriesId={}",
            series_id
        );
        return empty_status(StatusCode::NOT_FOUND);
    }
    match Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, served_bytes.len().to_string())
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(served_bytes))
    {
        Ok(resp) => resp,
        Err(e) => {
            error!("getSeriesBackdrop: response build failed: {}", e);
            empty_status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

// ---------------------------------------------------------------- proxy stream

fn proxy_error_json() -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": "Failed to connect to stream" })),
    )
        .into_response()
}

fn ip_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_unspecified() || v4.is_loopback() || v4.is_link_local() || v4.is_private()
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_forbidden(IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_loopback()
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xffc0) == 0xfec0
                || (seg[0] & 0xfe00) == 0xfc00
        }
    }
}

fn url_host_for_log(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "<invalid-url>".to_string())
}

pub(crate) async fn allow_private_sources(state: &AppState) -> bool {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s.xtream_allow_private_stream_sources == Some(true),
        Err(e) => {
            debug!("SSRF guard: could not read settings, using default: {}", e);
            false
        }
    }
}

async fn is_blocked_ssrf_url(url: &str, allow_private: bool) -> bool {
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(e) => {
            warn!(
                "SSRF guard: couldn't resolve host, blocking url host={}: {}",
                url_host_for_log(url),
                e
            );
            return true;
        }
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        warn!(
            "SSRF guard: blocked non-http(s) URL host={}",
            url_host_for_log(url)
        );
        return true;
    }
    let Some(raw_host) = parsed.host_str() else {
        warn!("SSRF guard: blocked URL without host");
        return true;
    };
    let host = raw_host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !allow_private && ip_forbidden(ip) {
            warn!(
                "SSRF guard: blocked local/reserved address {} for host {}",
                ip, host
            );
            return true;
        }
        return false;
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    match tokio::net::lookup_host((host, port)).await {
        Ok(addrs) => {
            for addr in addrs {
                if !allow_private && ip_forbidden(addr.ip()) {
                    warn!(
                        "SSRF guard: blocked local/reserved address {} for host {}",
                        addr.ip(),
                        host
                    );
                    return true;
                }
            }
            false
        }
        Err(e) => {
            warn!(
                "SSRF guard: couldn't resolve host, blocking host {}: {}",
                host, e
            );
            true
        }
    }
}

pub(crate) async fn open_validated_connection(
    client: &reqwest::Client,
    url_str: &str,
    allow_private: bool,
) -> Result<reqwest::Response, String> {
    let mut current = reqwest::Url::parse(url_str).map_err(|e| e.to_string())?;
    for _hop in 0..5 {
        let current_str = current.to_string();
        if is_blocked_ssrf_url(&current_str, allow_private).await {
            return Err(format!("Blocked by SSRF guard: {current_str}"));
        }
        let resp = client
            .get(current.clone())
            .header(header::USER_AGENT, "JMedia/1.0")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().is_redirection() {
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let Some(location) = location else {
                return Ok(resp);
            };
            let next = current.join(&location).map_err(|e| e.to_string())?;
            current = next;
            continue;
        }
        return Ok(resp);
    }
    Err(format!("Too many redirects: {}", url_str))
}

fn rewrite_hls_asset_line(line: &str, base_url: &str, proxy_base: &str, ctx: &XtreamCtx) -> String {
    let enc_user = encode_query_component(&ctx.username);
    let enc_pass = encode_query_component(&ctx.password);
    let mut out = String::new();
    let mut last = 0usize;
    for caps in HLS_URI_PATTERN.captures_iter(line) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let Some(uri_match) = caps.get(1) else {
            continue;
        };
        let uri = uri_match.as_str();
        let resolved = if uri.starts_with("http") {
            uri.to_string()
        } else {
            match reqwest::Url::parse(base_url).and_then(|base| base.join(uri)) {
                Ok(joined) => joined.to_string(),
                Err(e) => {
                    debug!(
                        "Xtream proxy: could not resolve HLS asset URI '{}': {}",
                        uri, e
                    );
                    uri.to_string()
                }
            }
        };
        out.push_str(&line[last..full.start()]);
        out.push_str("URI=\"");
        out.push_str(proxy_base);
        out.push_str(&encode_query_component(&resolved));
        out.push_str("&username=");
        out.push_str(&enc_user);
        out.push_str("&password=");
        out.push_str(&enc_pass);
        out.push('"');
        last = full.end();
    }
    out.push_str(&line[last..]);
    out
}

pub(crate) fn rewrite_xtream_hls(body: &str, original_url: &str, ctx: &XtreamCtx) -> String {
    let base_url = match original_url.rfind('/') {
        Some(idx) => &original_url[..=idx],
        None => "",
    };
    let proxy_base = format!("{}player_api.php/proxy/stream?url=", ctx.base_uri);
    let enc_user = encode_query_component(&ctx.username);
    let enc_pass = encode_query_component(&ctx.password);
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
        if trimmed.is_empty() {
            out.push_str(line);
            out.push('\n');
        } else if trimmed.starts_with("#EXT-X-KEY") || trimmed.starts_with("#EXT-X-MAP") {
            out.push_str(&rewrite_hls_asset_line(line, base_url, &proxy_base, ctx));
            out.push('\n');
        } else if trimmed.starts_with('#') {
            out.push_str(line);
            out.push('\n');
        } else {
            let absolute = if trimmed.starts_with("http") {
                trimmed.to_string()
            } else {
                format!("{base_url}{trimmed}")
            };
            out.push_str(&proxy_base);
            out.push_str(&encode_query_component(&absolute));
            out.push_str("&username=");
            out.push_str(&enc_user);
            out.push_str("&password=");
            out.push_str(&enc_pass);
            out.push('\n');
        }
    }
    out
}

async fn proxy_external_stream(state: &AppState, ctx: &XtreamCtx, url: &str) -> Response {
    let allow_private = allow_private_sources(state).await;
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Proxy stream error: client build failed: {}", e);
            return proxy_error_json();
        }
    };
    let upstream = match open_validated_connection(&client, url, allow_private).await {
        Ok(resp) => resp,
        Err(e) => {
            warn!("Proxy stream error: {} (host={})", e, url_host_for_log(url));
            return proxy_error_json();
        }
    };
    if upstream.status().as_u16() >= 400 {
        return empty_status(StatusCode::BAD_GATEWAY);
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
                return proxy_error_json();
            }
        };
        let body = String::from_utf8_lossy(&bytes);
        let rewritten = rewrite_xtream_hls(&body, url, ctx);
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
    let stream = upstream.bytes_stream().map(|item| match item {
        Ok(bytes) => Ok(bytes),
        Err(e) => {
            warn!("Proxy stream body error: {}", e);
            Err(e)
        }
    });
    match builder.body(Body::from_stream(stream)) {
        Ok(resp) => resp,
        Err(e) => {
            warn!("Proxy stream response build failed: {}", e);
            proxy_error_json()
        }
    }
}

/// `GET /player_api.php/proxy/stream?url=&username=&password=`
pub async fn proxy_stream_handler(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(url) = params.get("url").filter(|u| !u.trim().is_empty()).cloned() else {
        return empty_status(StatusCode::BAD_REQUEST);
    };
    let username = params.get("username").cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    if username.trim().is_empty()
        || password.trim().is_empty()
        || iptv_auth::authenticate(&state, &username, &password)
            .await
            .is_none()
    {
        if username.trim().is_empty() || password.trim().is_empty() {
            warn!("Stream auth failed: missing credentials");
        } else {
            warn!("Stream auth failed for username={}", username);
        }
        return (StatusCode::UNAUTHORIZED, Json(auth_fail_body())).into_response();
    }
    let _ = xtream_session::bump_live_activity(&state.video_db, &username).await;
    let base_uri = external_base_uri(&headers, state.config.bind.port());
    let ctx = XtreamCtx::new(base_uri, username, password);
    proxy_external_stream(&state, &ctx, &url).await
}

// ---------------------------------------------------------------- main handler

/// `GET /player_api.php?username=&password=&action=...`
pub async fn handle_request(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let username = params.get("username").cloned();
    let password = params.get("password").cloned();
    let action = params.get("action").cloned();
    let category_id = params.get("category_id").cloned();
    let series_id = params.get("series_id").cloned();
    let vod_id = match crate::http::query_long(&params, "vod_id") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let stream_id = match crate::http::query_long(&params, "stream_id") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let epg_limit = match crate::http::query_int(&params, "limit") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let redacted = redact_query(raw_query.as_deref());
    info!(
        "Xtream request: username={:?}, password=***, action={:?}, category_id={:?}, series_id={:?}, vod_id={:?}, stream_id={:?}, limit={:?}, rawQuery={:?}",
        username, action, category_id, series_id, vod_id, stream_id, epg_limit, redacted
    );

    let authenticated = match (username.as_deref(), password.as_deref()) {
        (Some(u), Some(p)) => iptv_auth::authenticate(&state, u, p).await,
        _ => None,
    };
    let Some(user) = authenticated else {
        warn!("Auth failed for username={:?}", username);
        return json_ok(auth_fail_body());
    };
    let username = username.unwrap_or_default();
    let password = password.unwrap_or_default();
    let Some(action) = action else {
        info!("Login response for user={}", user.username);
        return login_response(&state, &headers, &user, &password).await;
    };
    let base_uri = external_base_uri(&headers, state.config.bind.port());
    let ctx = XtreamCtx::new(base_uri, username, password);

    let result: Result<Response, sqlx::Error> = match action.as_str() {
        "get_vod_categories" => xtream_catalog::get_vod_categories(&state)
            .await
            .map(json_ok),
        "get_vod_streams" | "get_vod_streams_by_category" => {
            xtream_catalog::get_vod_streams(&state, &ctx, category_id.as_deref())
                .await
                .map(json_ok)
        }
        "get_series_categories" => xtream_catalog::get_series_categories(&state)
            .await
            .map(json_ok),
        "get_series" | "get_series_by_category" => {
            xtream_catalog::get_series(&state, &ctx, category_id.as_deref())
                .await
                .map(json_ok)
        }
        "get_series_info" => {
            Ok(series_info(&state, &ctx, series_id, &ctx.username, &ctx.password).await)
        }
        "get_vod_info" => Ok(vod_info(&state, &ctx, vod_id, &ctx.username, &ctx.password).await),
        "get_live_categories" => xtream_catalog::get_live_categories(&state)
            .await
            .map(json_ok),
        "get_live_streams" | "get_live_streams_by_category" => {
            xtream_catalog::get_live_streams(&state, &ctx, category_id.as_deref())
                .await
                .map(json_ok)
        }
        "get_live_stream_info" => match stream_id {
            None => Ok(empty_status(StatusCode::BAD_REQUEST)),
            Some(id) => xtream_catalog::get_live_stream_info(&state, &ctx, id)
                .await
                .map(|opt| match opt {
                    Some(v) => json_ok(v),
                    None => empty_status(StatusCode::NOT_FOUND),
                }),
        },
        "get_short_epg" => match stream_id {
            None => Ok(empty_status(StatusCode::BAD_REQUEST)),
            Some(id) => xtream_catalog::get_short_epg(&state, id, epg_limit)
                .await
                .map(|opt| match opt {
                    Some(v) => json_ok(v),
                    None => empty_status(StatusCode::NOT_FOUND),
                }),
        },
        "get_epg" | "get_simple_data_table" => match stream_id {
            None => Ok(empty_status(StatusCode::BAD_REQUEST)),
            Some(id) => xtream_catalog::get_full_epg(&state, id)
                .await
                .map(|opt| match opt {
                    Some(v) => json_ok(v),
                    None => empty_status(StatusCode::NOT_FOUND),
                }),
        },
        "get_thumbnail" => Ok(get_thumbnail(&state, vod_id).await),
        "get_series_backdrop" => Ok(get_series_backdrop(&state, series_id).await),
        "changePassword" => Ok(json_ok(json!({ "user_info": { "auth": 1 } }))),
        _ => Ok(json_ok(Value::Array(Vec::new()))),
    };
    match result {
        Ok(resp) => resp,
        Err(e) => {
            error!("Xtream action '{}' failed: {}", action, e);
            empty_status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_password_parameter() {
        let redacted = redact_query(Some("username=bob&password=secret&action=x")).unwrap();
        assert_eq!(redacted, "username=bob&password=***&action=x");
        assert_eq!(redact_query(Some("Password=abc")).unwrap(), "Password=***");
    }

    #[test]
    fn request_base_parts_from_host_header() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:18104".parse().unwrap());
        assert_eq!(
            request_base_parts(&headers, 8080),
            ("127.0.0.1".to_string(), 18104, "http".to_string())
        );
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "example.com".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(
            request_base_parts(&headers, 8080),
            ("example.com".to_string(), 8080, "https".to_string())
        );
    }

    #[test]
    fn hls_rewrite_handles_asset_tags_and_credentials() {
        let ctx = XtreamCtx::new(
            "http://localhost:18104/".to_string(),
            "admin".to_string(),
            "p@ss".to_string(),
        );
        let body = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/k.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\nseg1.ts\nhttps://cdn/seg2.ts\n";
        let out = rewrite_xtream_hls(body, "http://host/live/index.m3u8", &ctx);
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(
            lines[1],
            "#EXT-X-KEY:METHOD=AES-128,URI=\"http://localhost:18104/player_api.php/proxy/stream?url=http%3A%2F%2Fhost%2Flive%2Fkeys%2Fk.bin&username=admin&password=p%40ss\""
        );
        assert_eq!(
            lines[2],
            "#EXT-X-MAP:URI=\"http://localhost:18104/player_api.php/proxy/stream?url=http%3A%2F%2Fhost%2Flive%2Finit.mp4&username=admin&password=p%40ss\""
        );
        assert_eq!(
            lines[3],
            "http://localhost:18104/player_api.php/proxy/stream?url=http%3A%2F%2Fhost%2Flive%2Fseg1.ts&username=admin&password=p%40ss"
        );
        assert_eq!(
            lines[4],
            "http://localhost:18104/player_api.php/proxy/stream?url=https%3A%2F%2Fcdn%2Fseg2.ts&username=admin&password=p%40ss"
        );
    }

    #[test]
    fn forbidden_addresses_cover_private_and_special_ranges() {
        assert!(ip_forbidden("127.0.0.1".parse().unwrap()));
        assert!(ip_forbidden("10.1.2.3".parse().unwrap()));
        assert!(ip_forbidden("169.254.1.1".parse().unwrap()));
        assert!(ip_forbidden("::1".parse().unwrap()));
        assert!(ip_forbidden("::ffff:192.168.0.1".parse().unwrap()));
        assert!(!ip_forbidden("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn redact_query_handles_multibyte_values() {
        let redacted = redact_query(Some("username=éééééé&password=secret&note=ñññññ"));
        let text = redacted.unwrap_or_default();
        assert!(text.contains("password=***"));
        assert!(!text.contains("secret"));
        assert!(text.contains("note=ñññññ"));
    }
}
