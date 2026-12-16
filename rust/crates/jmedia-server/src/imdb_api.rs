//! Legacy IMDb API lookup (port of `Services/IMDbApiService.java`): searches
//! `api.imdbapi.dev/search/titles` for a show IMDb id.

use std::time::Duration;

use serde_json::Value;
use tracing::{debug, info, warn};

/// Base URL of the IMDb API; overridable for local verification with
/// `IMDB_API_BASE`.
pub fn api_base() -> String {
    std::env::var("IMDB_API_BASE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.imdbapi.dev".to_string())
}

fn text(node: &Value, field: &str) -> String {
    crate::tmdb_client::text_field(node, field).unwrap_or_default()
}

/// Picks the IMDb id from a search response (first `tvSeries`/`tvMiniSeries`
/// result, else the first result). Mirrors Java's `asText()` defaults.
pub fn pick_show_id(root: &Value) -> Option<String> {
    let results = root.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    for result in results {
        let kind = text(result, "type");
        if kind.eq_ignore_ascii_case("tvSeries") || kind.eq_ignore_ascii_case("tvMiniSeries") {
            return Some(text(result, "id"));
        }
    }
    Some(text(&results[0], "id"))
}

pub async fn find_show_imdb_id(series_title: &str) -> Option<String> {
    if series_title.trim().is_empty() {
        return None;
    }
    let query = crate::external_video_api::encode_query_component(series_title);
    let url = format!("{}/search/titles?query={query}", api_base());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| {
            debug!("Error searching IMDb for {}: {}", series_title, e);
            e
        })
        .ok()?;
    let response = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            debug!("Error searching IMDb for {}: {}", series_title, e);
            return None;
        }
    };
    let status = response.status();
    let body = match response.text().await {
        Ok(b) => b,
        Err(e) => {
            debug!("Error searching IMDb for {}: {}", series_title, e);
            return None;
        }
    };
    if status.as_u16() == 200 {
        let root: Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => {
                debug!("Error searching IMDb for {}: {}", series_title, e);
                return None;
            }
        };
        if let Some(id) = pick_show_id(&root) {
            info!("Found IMDb ID {} for series: {}", id, series_title);
            return Some(id);
        }
    } else {
        warn!(
            "IMDb API search returned status {}: {}",
            status.as_u16(),
            body
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefers_tv_series_then_falls_back_to_first() {
        let root = json!({"results": [
            {"id": "tt1", "type": "movie"},
            {"id": "tt2", "type": "tvMiniSeries"}
        ]});
        assert_eq!(pick_show_id(&root).as_deref(), Some("tt2"));

        let fallback = json!({"results": [{"id": "tt9", "type": "movie"}]});
        assert_eq!(pick_show_id(&fallback).as_deref(), Some("tt9"));

        let empty = json!({"results": []});
        assert_eq!(pick_show_id(&empty), None);
        assert_eq!(pick_show_id(&json!({})), None);
    }
}
