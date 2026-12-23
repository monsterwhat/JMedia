//! Public IPTV/Xtream-compatible endpoints: EPG import/status, `get.php` M3U
//! playlist export and `xmltv.php` EPG export
//! (ports of `EpgApi.java`, `GetPhpApi.java`, `XmlTvApi.java`).

use std::collections::HashMap;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::iptv_repo::{self, EpgEntryRow, LiveChannelRow};
use jmedia_db::video_repo::{self, VideoRow};
use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::epg;
use crate::iptv_auth;

const ARTWORK_CACHE_BUST: &str = "2";

fn json_status(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn body_text_opt(body: &Value, key: &str) -> Option<String> {
    match body.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

fn sanitize_json_message(message: &str) -> String {
    message.replace('"', "'")
}

// ---------------------------------------------------------------- EPG API

/// `POST /api/epg/import`
pub async fn epg_import(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let mut xmltv_content = body_text_opt(&body, "xmltv");
    let xmltv_url = body_text_opt(&body, "url");
    let content_present = xmltv_content
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let url_present = xmltv_url.as_deref().is_some_and(|s| !s.trim().is_empty());
    if !content_present && !url_present {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Either 'xmltv' content or 'url' is required" }),
        );
    }
    if url_present {
        let url = xmltv_url.as_deref().unwrap_or("");
        let client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                error!("EPG import: could not build HTTP client: {}", e);
                return json_status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Failed to fetch XMLTV from URL: {}", sanitize_json_message(&e.to_string())) }),
                );
            }
        };
        match client.get(url).send().await {
            Ok(resp) => match resp.text().await {
                Ok(text) => xmltv_content = Some(text),
                Err(e) => {
                    warn!("EPG import: could not read XMLTV response body: {}", e);
                    return json_status(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": format!("Failed to fetch XMLTV from URL: {}", sanitize_json_message(&e.to_string())) }),
                    );
                }
            },
            Err(e) => {
                warn!("EPG import: could not fetch XMLTV from URL: {}", e);
                return json_status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Failed to fetch XMLTV from URL: {}", sanitize_json_message(&e.to_string())) }),
                );
            }
        }
    }
    let content = xmltv_content.unwrap_or_default();
    match epg::import_xmltv_replacing_all(&state.video_db, &content).await {
        Ok(count) => json_status(StatusCode::OK, json!({ "success": true, "count": count })),
        Err(message) => {
            let full = format!("XMLTV import failed: {message}");
            json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": sanitize_json_message(&full) }),
            )
        }
    }
}

/// `GET /api/epg/status`
pub async fn epg_status(State(state): State<AppState>) -> Response {
    match epg::count(&state.video_db).await {
        Ok(count) => json_status(StatusCode::OK, json!({ "epg_count": count })),
        Err(e) => {
            error!("EPG status count failed: {}", e);
            json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": sanitize_json_message(&e.to_string()) }),
            )
        }
    }
}

// ---------------------------------------------------------------- shared helpers

fn first_query_param<'a>(params: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    params.get(key).map(String::as_str)
}

/// Reconstruct the externally reachable base URI (including trailing slash),
/// matching `GetPhpApi.getExternalBaseUri`.
pub(crate) fn external_base_uri(headers: &HeaderMap, default_port: u16) -> String {
    let first_header = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if let Some(forwarded_host) = first_header("x-forwarded-host") {
        let scheme = first_header("x-forwarded-proto").unwrap_or_else(|| "http".to_string());
        let mut base = format!("{scheme}://{forwarded_host}");
        if let Some(port) = first_header("x-forwarded-port")
            && !((scheme == "http" && port == "80") || (scheme == "https" && port == "443"))
        {
            base.push(':');
            base.push_str(&port);
        }
        base.push('/');
        return base;
    }
    let host_header = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let (host, port) = split_host_port(host_header, default_port);
    if host == "localhost" || host == "127.0.0.1" {
        let external_host =
            std::env::var("EXTERNAL_HOST").unwrap_or_else(|_| "localhost".to_string());
        return format!("http://{external_host}:{port}/");
    }
    if host.is_empty() {
        return format!("http://localhost:{default_port}/");
    }
    format!("http://{host_header}/")
}

pub(crate) fn split_host_port(host_header: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = host_header.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        let host = format!("[{}]", &rest[..end]);
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return (host, port);
    }
    if let Some((host, port)) = host_header.rsplit_once(':')
        && let Ok(port_num) = port.parse::<u16>()
    {
        return (host.to_string(), port_num);
    }
    (host_header.to_string(), default_port)
}

fn esc_m3u(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

fn is_single_tmdb_poster_path(path: &str) -> bool {
    path.starts_with('/') && path.len() > 1 && !path[1..].contains('/')
}

fn video_image_url(v: &VideoRow, base: &str, username: &str, password: &str) -> String {
    let Some(poster) = v.poster_path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return String::new();
    };
    if poster.starts_with("http") {
        return poster.to_string();
    }
    if v.tmdb_id.as_deref().is_some_and(|t| !t.is_empty()) && is_single_tmdb_poster_path(poster) {
        return format!("https://image.tmdb.org/t/p/w500{poster}");
    }
    format!(
        "{base}player_api.php?action=get_thumbnail&vod_id={}&username={username}&password={password}&art={ARTWORK_CACHE_BUST}",
        v.id
    )
}

fn live_channel_logo(ch: &LiveChannelRow, base: &str) -> String {
    match ch.logo_url.as_deref().filter(|l| !l.trim().is_empty()) {
        Some(logo) if logo.starts_with("http") => logo.to_string(),
        Some(_) => format!("{base}api/video/thumbnail/live/{}", ch.id),
        None => String::new(),
    }
}

/// `CatchupService.archiveDays`.
fn archive_days(ch: &LiveChannelRow) -> i64 {
    let available = ch
        .catchup_type
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || ch
            .catchup_source
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || ch.catchup_days.is_some_and(|d| d > 0);
    if !available {
        return 0;
    }
    match ch.catchup_days {
        Some(d) if d > 0 => d,
        _ => 7,
    }
}

fn first_genre(v: &VideoRow) -> String {
    let Some(raw) = v.genres_json.as_deref().filter(|s| !s.trim().is_empty()) else {
        return String::new();
    };
    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(list) => list.into_iter().next().unwrap_or_default(),
        Err(e) => {
            debug!(
                "get.php: could not parse genres_json for video {}: {}",
                v.id, e
            );
            String::new()
        }
    }
}

// ---------------------------------------------------------------- get.php

/// `GET /get.php?username=&password=&type=&output=`
pub async fn get_php(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let (Some(username), Some(password)) = (
        first_query_param(&params, "username"),
        first_query_param(&params, "password"),
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if iptv_auth::authenticate(&state, username, password)
        .await
        .is_none()
    {
        warn!("get.php authentication failed for user '{}'", username);
        return StatusCode::FORBIDDEN.into_response();
    }
    let req_type = first_query_param(&params, "type");
    let req_output = first_query_param(&params, "output");
    let is_m3u_plus = req_type.is_some_and(|t| t.eq_ignore_ascii_case("m3u_plus"));
    let ext = if req_output.is_some_and(|o| o.eq_ignore_ascii_case("m3u8")) {
        "m3u8"
    } else {
        "ts"
    };
    let server_url = external_base_uri(&headers, state.config.bind.port());

    let channels = match iptv_repo::find_all_channels(&state.video_db).await {
        Ok(c) => c,
        Err(e) => {
            error!("get.php: could not load live channels: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let playlist_names: HashMap<i64, Option<String>> =
        match iptv_repo::find_playlist_names(&state.video_db).await {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                warn!("get.php: could not load playlist names: {}", e);
                HashMap::new()
            }
        };

    let mut m3u = String::from("#EXTM3U\n");
    for ch in channels.iter().filter(|c| c.is_visible()) {
        if ch.stream_url.as_deref().is_none_or(|u| u.trim().is_empty()) {
            continue;
        }
        let radio_tag = if ch.is_radio == Some(true) {
            " radio=\"true\""
        } else {
            ""
        };
        let days = archive_days(ch);
        let catchup_tag = if days > 0 {
            format!(" catchup=\"xc\" catchup-days=\"{days}\"")
        } else {
            String::new()
        };
        let groups = ch.all_group_titles();
        let live_group_title = if groups.is_empty() {
            match ch.playlist_id.and_then(|pid| playlist_names.get(&pid)) {
                Some(name) => name.clone().unwrap_or_default(),
                None => "Live".to_string(),
            }
        } else {
            groups.join(";")
        };
        let name = ch.name.as_deref().unwrap_or("");
        if is_m3u_plus {
            let tvg_name = match ch.tvg_name.as_deref() {
                Some(v) => v.to_string(),
                None => name.to_string(),
            };
            m3u.push_str(&format!(
                "#EXTINF:-1{radio_tag}{catchup_tag} tvg-id=\"{}\" tvg-name=\"{}\" tvg-logo=\"{}\" group-title=\"{}\",{}\n",
                esc_m3u(ch.tvg_id.as_deref()),
                esc_m3u(Some(&tvg_name)),
                esc_m3u(Some(&live_channel_logo(ch, &server_url))),
                esc_m3u(Some(&live_group_title)),
                esc_m3u(Some(name)),
            ));
        } else {
            m3u.push_str(&format!(
                "#EXTINF:-1{radio_tag},{}\n",
                esc_m3u(Some(name)).replace(['\r', '\n'], " ")
            ));
        }
        m3u.push_str(&format!(
            "{server_url}live/{username}/{password}/{}.{ext}\n",
            ch.id
        ));
    }

    let movies = match video_repo::list_videos_by_type(&state.video_db, "movie").await {
        Ok(v) => v,
        Err(e) => {
            error!("get.php: could not load movies: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    for v in &movies {
        let genre = first_genre(v);
        let container = v.container.clone().unwrap_or_else(|| "mp4".to_string());
        let title = v.title.clone().unwrap_or_default();
        let tmdb = v.tmdb_id.clone().unwrap_or_default();
        if is_m3u_plus {
            let image = video_image_url(v, &server_url, username, password);
            m3u.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-logo=\"{}\" group-title=\"{}\",{}\n",
                esc_m3u(Some(&tmdb)),
                esc_m3u(Some(&title)),
                esc_m3u(Some(&image)),
                esc_m3u(Some(&genre)),
                esc_m3u(Some(&title)),
            ));
        } else {
            m3u.push_str(&format!(
                "#EXTINF:-1,{}\n",
                esc_m3u(Some(&title)).replace(['\r', '\n'], " ")
            ));
        }
        m3u.push_str(&format!(
            "{server_url}movie/{username}/{password}/{}.{container}\n",
            v.id
        ));
    }

    let episodes = match video_repo::list_videos_by_type(&state.video_db, "episode").await {
        Ok(v) => v,
        Err(e) => {
            error!("get.php: could not load episodes: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    for ep in &episodes {
        let container = ep.container.clone().unwrap_or_else(|| "mp4".to_string());
        let group_title = ep
            .series_title
            .clone()
            .unwrap_or_else(|| "Series".to_string());
        let title = ep.title.clone().unwrap_or_default();
        let tmdb = ep.tmdb_id.clone().unwrap_or_default();
        if is_m3u_plus {
            let image = video_image_url(ep, &server_url, username, password);
            m3u.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-logo=\"{}\" group-title=\"{}\",{}\n",
                esc_m3u(Some(&tmdb)),
                esc_m3u(Some(&title)),
                esc_m3u(Some(&image)),
                esc_m3u(Some(&group_title)),
                esc_m3u(Some(&title)),
            ));
        } else {
            m3u.push_str(&format!(
                "#EXTINF:-1,{}\n",
                esc_m3u(Some(&title)).replace(['\r', '\n'], " ")
            ));
        }
        m3u.push_str(&format!(
            "{server_url}series/{username}/{password}/{}.{container}\n",
            ep.id
        ));
    }

    info!(
        "Generated M3U playlist for user={}, type={:?}, output={:?}",
        username, req_type, req_output
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "audio/x-mpegurl".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"playlist.m3u\"".to_string(),
            ),
        ],
        m3u,
    )
        .into_response()
}

// ---------------------------------------------------------------- xmltv.php

fn xml_escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_escape_attr(value: &str) -> String {
    xml_escape_text(value)
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn find_channel_name(channels: &[LiveChannelRow], tvg_id: &str) -> String {
    for ch in channels {
        if ch.tvg_id.as_deref() == Some(tvg_id) {
            return ch.name.clone().unwrap_or_else(|| tvg_id.to_string());
        }
    }
    tvg_id.to_string()
}

fn find_channel_logo(channels: &[LiveChannelRow], tvg_id: &str) -> Option<String> {
    for ch in channels {
        if ch.tvg_id.as_deref() == Some(tvg_id) {
            return ch.logo_url.clone();
        }
    }
    None
}

/// Java `String.hashCode()` (UTF-16 code units, signed 32-bit overflow).
fn java_string_hash(value: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in value.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(unit as i32);
    }
    hash
}

/// Iteration order of `java.util.HashSet<String>` (default capacity 16, load
/// factor 0.75, JDK 8+ HashMap bucket layout). Used by `XmlTvApi` so the
/// generated XML adds `<channel>` entries in the same order as Java.
fn java_hash_set_order(values: Vec<String>) -> Vec<String> {
    let spread = |value: &str| {
        let h = java_string_hash(value) as u32;
        h ^ (h >> 16)
    };
    let mut buckets: Vec<Vec<String>> = vec![Vec::new(); 16];
    let mut capacity = 16usize;
    let mut threshold = 12usize;
    let mut size = 0usize;
    let mut seen: Vec<String> = Vec::new();
    for value in values {
        if seen.iter().any(|existing| existing == &value) {
            continue;
        }
        seen.push(value.clone());
        let index = (spread(&value) as usize) & (capacity - 1);
        buckets[index].push(value);
        size += 1;
        if size > threshold {
            let old = std::mem::take(&mut buckets);
            capacity *= 2;
            threshold *= 2;
            buckets = vec![Vec::new(); capacity];
            for bucket in old {
                for item in bucket {
                    let index = (spread(&item) as usize) & (capacity - 1);
                    buckets[index].push(item);
                }
            }
        }
    }
    buckets.into_iter().flatten().collect()
}

fn build_xmltv(
    channels: &[LiveChannelRow],
    epg_entries: &[EpgEntryRow],
    channel_ids: &[String],
) -> String {
    let mut xml = String::new();
    xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"JMedia\">\n",
    );
    for channel_id in channel_ids {
        let display_name = find_channel_name(channels, channel_id);
        let logo_url = find_channel_logo(channels, channel_id);
        xml.push_str("  <channel id=\"");
        xml.push_str(&xml_escape_attr(channel_id));
        xml.push_str("\">\n");
        xml.push_str("    <display-name>");
        xml.push_str(&xml_escape_text(&display_name));
        xml.push_str("</display-name>\n");
        if let Some(logo) = logo_url.filter(|l| !l.trim().is_empty()) {
            xml.push_str("    <icon src=\"");
            xml.push_str(&xml_escape_attr(&logo));
            xml.push_str("\"/>\n");
        }
        xml.push_str("  </channel>\n");
    }
    for entry in epg_entries {
        let Some(channel_id) = entry
            .epg_channel_id
            .as_deref()
            .filter(|c| !c.trim().is_empty())
        else {
            continue;
        };
        let (Some(start), Some(stop)) = (
            entry.start_time.as_deref().and_then(epg::format_xmltv_utc),
            entry.end_time.as_deref().and_then(epg::format_xmltv_utc),
        ) else {
            continue;
        };
        xml.push_str("  <programme start=\"");
        xml.push_str(&start);
        xml.push_str(" +0000\" stop=\"");
        xml.push_str(&stop);
        xml.push_str(" +0000\" channel=\"");
        xml.push_str(&xml_escape_attr(channel_id));
        xml.push('"');
        if let Some(catchup_id) = entry.catchup_id.as_deref().filter(|c| !c.trim().is_empty()) {
            xml.push_str(" catchup-id=\"");
            xml.push_str(&xml_escape_attr(catchup_id));
            xml.push('"');
        }
        xml.push_str(">\n");
        if let Some(title) = entry.title.as_deref().filter(|s| !s.trim().is_empty()) {
            xml.push_str("    <title>");
            xml.push_str(&xml_escape_text(title));
            xml.push_str("</title>\n");
        }
        if let Some(desc) = entry
            .description
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            xml.push_str("    <desc>");
            xml.push_str(&xml_escape_text(desc));
            xml.push_str("</desc>\n");
        }
        if let Some(icon) = entry.icon.as_deref().filter(|s| !s.trim().is_empty()) {
            xml.push_str("    <icon src=\"");
            xml.push_str(&xml_escape_attr(icon));
            xml.push_str("\"/>\n");
        }
        if let Some(language) = entry.language.as_deref().filter(|s| !s.trim().is_empty()) {
            xml.push_str("    <language>");
            xml.push_str(&xml_escape_text(language));
            xml.push_str("</language>\n");
        }
        if let Some(category) = entry.category.as_deref().filter(|s| !s.trim().is_empty()) {
            xml.push_str("    <category>");
            xml.push_str(&xml_escape_text(category));
            xml.push_str("</category>\n");
        }
        if let Some(episode) = entry.episode.as_deref().filter(|s| !s.trim().is_empty()) {
            xml.push_str("    <episode-num system=\"onscreen\">");
            xml.push_str(&xml_escape_text(episode));
            xml.push_str("</episode-num>\n");
        }
        xml.push_str("  </programme>\n");
    }
    xml.push_str("</tv>\n");
    xml
}

/// `GET /xmltv.php?username=&password=`
pub async fn xmltv_php(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (Some(username), Some(password)) = (
        first_query_param(&params, "username"),
        first_query_param(&params, "password"),
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if iptv_auth::authenticate(&state, username, password)
        .await
        .is_none()
    {
        warn!("xmltv.php authentication failed for user '{}'", username);
        return StatusCode::FORBIDDEN.into_response();
    }
    let channels = match iptv_repo::find_all_channels(&state.video_db).await {
        Ok(c) => c,
        Err(e) => {
            error!("xmltv.php: could not load live channels: {}", e);
            return json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("Failed to generate XMLTV: {e}") }),
            );
        }
    };
    let epg_entries = match iptv_repo::list_all_epg(&state.video_db).await {
        Ok(e) => e,
        Err(e) => {
            error!("xmltv.php: could not load EPG entries: {}", e);
            return json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("Failed to generate XMLTV: {e}") }),
            );
        }
    };
    let mut channel_ids: Vec<String> = Vec::new();
    for entry in &epg_entries {
        if let Some(id) = entry
            .epg_channel_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            channel_ids.push(id.to_string());
        }
    }
    for ch in &channels {
        if let Some(id) = ch.tvg_id.as_deref().filter(|s| !s.trim().is_empty()) {
            channel_ids.push(id.to_string());
        }
    }
    let channel_ids = java_hash_set_order(channel_ids);
    let xml = build_xmltv(&channels, &epg_entries, &channel_ids);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml")],
        xml,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3u_escape_replaces_slashes_quotes_and_newlines() {
        assert_eq!(esc_m3u(Some("A \"B\"\\C\nD")), "A \\\"B\\\"\\\\C D");
        assert_eq!(esc_m3u(None), "");
    }

    #[test]
    fn external_base_uri_forwarded_and_localhost() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-host", "example.com".parse().unwrap());
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        h.insert("x-forwarded-port", "443".parse().unwrap());
        assert_eq!(external_base_uri(&h, 8080), "https://example.com/");

        let mut h = HeaderMap::new();
        h.insert("x-forwarded-host", "example.com".parse().unwrap());
        h.insert("x-forwarded-proto", "http".parse().unwrap());
        h.insert("x-forwarded-port", "8080".parse().unwrap());
        assert_eq!(external_base_uri(&h, 8080), "http://example.com:8080/");

        let mut h = HeaderMap::new();
        h.insert(header::HOST, "192.168.1.5:9000".parse().unwrap());
        assert_eq!(external_base_uri(&h, 8080), "http://192.168.1.5:9000/");
    }

    #[test]
    fn xmltv_output_escapes_and_formats() {
        let channels = vec![LiveChannelRow {
            id: 1,
            name: Some("CNN <HD>".to_string()),
            tvg_id: Some("cnn".to_string()),
            logo_url: Some("http://img/a?x=1&y=2".to_string()),
            ..Default::default()
        }];
        let entries = vec![EpgEntryRow {
            id: 1,
            epg_channel_id: Some("cnn".to_string()),
            title: Some("News & More".to_string()),
            description: Some("desc".to_string()),
            icon: Some("http://i/p.png".to_string()),
            start_time: Some("2024-01-01T12:00:00".to_string()),
            end_time: Some("2024-01-01T13:00:00".to_string()),
            language: Some("en".to_string()),
            episode: Some("S1E2".to_string()),
            category: Some("News".to_string()),
            catchup_id: Some("cu-1".to_string()),
            imported_at: None,
        }];
        let ids = vec!["cnn".to_string()];
        let xml = build_xmltv(&channels, &entries, &ids);
        assert!(xml.starts_with(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"JMedia\">\n"
        ));
        assert!(xml.contains("<channel id=\"cnn\">"));
        assert!(xml.contains("<display-name>CNN &lt;HD&gt;</display-name>"));
        assert!(xml.contains("<icon src=\"http://img/a?x=1&amp;y=2\"/>"));
        assert!(xml.contains("start=\"20240101120000 +0000\" stop=\"20240101130000 +0000\" channel=\"cnn\" catchup-id=\"cu-1\""));
        assert!(xml.contains("<title>News &amp; More</title>"));
        assert!(xml.contains("<episode-num system=\"onscreen\">S1E2</episode-num>"));
    }
}
