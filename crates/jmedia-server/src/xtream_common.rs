//! Shared helpers for the Xtream Codes API port
//! (`API/Rest/XtreamCodesAPI.java`, `XtreamStreamAPI.java`, `ArtworkAPI.java`).

use std::collections::HashMap;

use base64::Engine as _;
use jmedia_db::iptv_repo::LiveChannelRow;
use jmedia_db::video_repo::VideoRow;
use md5::{Digest, Md5};
use tracing::{debug, warn};

pub const UNCATEGORISED_CATEGORY_ID: &str = "19000000";
pub const UNCATEGORISED_CATEGORY_NAME: &str = "Uncategorised";
pub const ALL_CATEGORY_ID: &str = "999999";
pub const ALL_CATEGORY_NAME: &str = "All";
pub const COLLECTION_CATEGORY_BASE: i64 = 20_000_000;
pub const ARTWORK_CACHE_BUST: &str = "3";

#[derive(Clone, Debug)]
pub struct XtreamCtx {
    pub base_uri: String,
    pub username: String,
    pub password: String,
}

impl XtreamCtx {
    pub fn new(base_uri: String, username: String, password: String) -> Self {
        Self {
            base_uri,
            username,
            password,
        }
    }

    pub fn art_cache_bust(&self) -> &'static str {
        "&v=3"
    }

    pub fn xtream_stream_url(&self, kind: &str, id: i64, ext: &str) -> String {
        format!(
            "{}{}/{}/{}/{}.{}",
            self.base_uri, kind, self.username, self.password, id, ext
        )
    }

    /// `XtreamCodesAPI.getImageUrl(Video)`.
    pub fn image_url(&self, v: &VideoRow) -> String {
        if let Some(poster) = v.poster_path.as_deref().filter(|p| !p.trim().is_empty()) {
            if poster.starts_with("http") {
                return poster.to_string();
            }
            if v.tmdb_id.as_deref().is_some_and(|t| !t.is_empty())
                && is_single_tmdb_poster_path(poster)
            {
                let url = format!("https://image.tmdb.org/t/p/w500{poster}");
                debug!("getImageUrl: video={}, using TMDB poster: {}", v.id, url);
                return url;
            }
        }
        format!(
            "{}art/movie/{}.jpg?username={}&password={}{}",
            self.base_uri,
            v.id,
            self.username,
            self.password,
            self.art_cache_bust()
        )
    }

    pub fn live_channel_logo(&self, ch: &LiveChannelRow) -> String {
        if let Some(logo) = ch.logo_url.as_deref().filter(|l| !l.trim().is_empty()) {
            if logo.starts_with("http") {
                return logo.to_string();
            }
            return format!("{}api/video/thumbnail/live/{}", self.base_uri, ch.id);
        }
        String::new()
    }

    /// `XtreamCodesAPI.seriesCover(posterPath, size)`.
    pub fn series_cover(poster_path: Option<&str>, size: &str) -> Option<String> {
        let poster_path = poster_path.filter(|p| !p.trim().is_empty())?;
        if poster_path.starts_with("http") {
            return Some(poster_path.to_string());
        }
        if is_single_tmdb_poster_path(poster_path) {
            return Some(format!("https://image.tmdb.org/t/p/{size}{poster_path}"));
        }
        None
    }
}

pub fn is_single_tmdb_poster_path(path: &str) -> bool {
    path.starts_with('/') && path.len() > 1 && !path[1..].contains('/')
}

/// Parse a JSON array column (`genres_json`, `cast_json`, ...) as strings.
pub fn json_string_list(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(list) => list,
        Err(e) => {
            debug!("Xtream: could not parse JSON string list: {}", e);
            Vec::new()
        }
    }
}

pub fn join_comma(list: &[String]) -> String {
    list.join(", ")
}

/// Java `Double.toString()`-style formatting (keeps the trailing `.0`).
pub fn java_double_string(value: f64) -> String {
    format!("{value:?}")
}

pub fn format_duration(total_seconds: i64) -> String {
    if total_seconds <= 0 {
        return "0".to_string();
    }
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub fn parse_width(resolution: Option<&str>) -> i64 {
    parse_resolution_part(resolution, 0, "parseWidth")
}

pub fn parse_height(resolution: Option<&str>) -> i64 {
    parse_resolution_part(resolution, 1, "parseHeight")
}

fn parse_resolution_part(resolution: Option<&str>, index: usize, label: &str) -> i64 {
    let Some(resolution) = resolution.filter(|r| !r.is_empty()) else {
        return 0;
    };
    let parts: Vec<&str> = resolution.split('x').collect();
    if parts.len() != 2 {
        return 0;
    }
    match parts[index].trim().parse::<i64>() {
        Ok(v) => v,
        Err(e) => {
            warn!("{}: malformed resolution '{}': {}", label, resolution, e);
            0
        }
    }
}

/// Local-time ISO timestamp -> epoch seconds (mirrors `LocalDateTime.atZone(SERVER_ZONE).toEpochSecond()`).
pub fn epoch_from_local(value: Option<&str>) -> i64 {
    let Some(value) = value else {
        return 0;
    };
    let Some(naive) = crate::epg::parse_stored_time(value) else {
        debug!("Xtream: could not parse local timestamp '{}'", value);
        return 0;
    };
    use chrono::TimeZone;
    match chrono::Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.timestamp(),
        chrono::LocalResult::Ambiguous(dt, _) => dt.timestamp(),
        chrono::LocalResult::None => 0,
    }
}

/// `XtreamCodesAPI.hashId`: UUID.nameUUIDFromBytes(value UTF-8).toString().
pub fn hash_id(value: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(value.as_bytes());
    let mut b: [u8; 16] = hasher.finalize().into();
    b[6] = (b[6] & 0x0f) | 0x30;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

pub fn base64_encode(value: Option<&str>) -> String {
    match value {
        Some(v) if !v.is_empty() => base64::engine::general_purpose::STANDARD.encode(v.as_bytes()),
        _ => String::new(),
    }
}

pub fn normalize_group_name(group: &str) -> String {
    group.trim().to_lowercase()
}

pub fn parse_collection_category_id(cat_id: Option<&str>) -> Option<i64> {
    let parsed = cat_id?.trim().parse::<i64>().ok()?;
    if parsed < COLLECTION_CATEGORY_BASE {
        None
    } else {
        Some(parsed - COLLECTION_CATEGORY_BASE)
    }
}

pub fn numeric_category_ids(id: Option<&str>) -> Vec<i64> {
    let Some(id) = id.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    match id.trim().parse::<i64>() {
        Ok(v) => vec![v],
        Err(e) => {
            warn!("Non-numeric Xtream category id '{}': {}", id, e);
            Vec::new()
        }
    }
}

pub fn numeric_category_id_vec(ids: &[String]) -> Vec<i64> {
    ids.iter()
        .filter(|id| !id.trim().is_empty())
        .filter_map(|id| match id.trim().parse::<i64>() {
            Ok(v) => Some(v),
            Err(e) => {
                warn!("Dropping non-numeric Xtream category id '{}': {}", id, e);
                None
            }
        })
        .collect()
}

pub fn to_display_genre(lower: &str) -> String {
    if lower.trim().is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for part in lower.split_whitespace() {
        if part.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

pub fn genre_id_list(genres: &[String], ids: &HashMap<String, String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for g in genres {
        let gid = ids
            .get(&g.to_lowercase())
            .cloned()
            .unwrap_or_else(|| "0".to_string());
        if gid != "0" && !out.contains(&gid) {
            out.push(gid);
        }
    }
    if out.is_empty() {
        out.push(UNCATEGORISED_CATEGORY_ID.to_string());
    }
    out
}

/// Java `URLEncoder.encode(value, UTF_8)`.
pub fn encode_query_component(value: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_name_from_bytes_matches_java() {
        assert_eq!(hash_id("test"), "098f6bcd-4621-3373-8ade-4e832627b4f6");
        assert_eq!(hash_id(""), "d41d8cd9-8f00-3204-a980-0998ecf8427e");
    }

    #[test]
    fn display_genre_and_duration_and_double() {
        assert_eq!(to_display_genre("science fiction"), "Science Fiction");
        assert_eq!(format_duration(0), "0");
        assert_eq!(format_duration(125), "2:05");
        assert_eq!(format_duration(3725), "1:02:05");
        assert_eq!(java_double_string(8.0), "8.0");
        assert_eq!(java_double_string(7.5), "7.5");
    }

    #[test]
    fn genre_id_list_fallback_and_dedupe() {
        let mut ids = HashMap::new();
        ids.insert("action".to_string(), "1".to_string());
        let g = vec![
            "Action".to_string(),
            "ACTION".to_string(),
            "Mystery".to_string(),
        ];
        assert_eq!(genre_id_list(&g, &ids), vec!["1".to_string()]);
        assert_eq!(
            genre_id_list(&["Unknown".to_string()], &ids),
            vec![UNCATEGORISED_CATEGORY_ID.to_string()]
        );
    }
}
