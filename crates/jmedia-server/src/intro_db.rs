//! IntroDB client (port of `Services/IntroDbService.java`): fetch intro / recap /
//! outro timestamp segments for a show episode from the two public IntroDB
//! sources, with negative caching shared with the other enrichment clients.

use std::time::Duration;

use jmedia_db::settings_repo;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::AppState;
use crate::enrichment_negative;

const DEFAULT_SEGMENTS_URL: &str = "https://api.introdb.app/segments";
const DEFAULT_MEDIA_URL: &str = "https://api.theintrodb.org/v2/media";

fn segments_url() -> String {
    std::env::var("INTRODB_SEGMENTS_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_SEGMENTS_URL.to_string())
}

fn media_url() -> String {
    std::env::var("INTRODB_MEDIA_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_MEDIA_URL.to_string())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timestamps {
    pub start: Option<f64>,
    pub end: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaMetadata {
    pub intro: Option<Timestamps>,
    pub recap: Option<Timestamps>,
    pub outro: Option<Timestamps>,
}

fn number_value(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn present(node: &Value, field: &str) -> bool {
    match node.get(field) {
        None => false,
        Some(Value::Null) => false,
        Some(_) => true,
    }
}

/// Parses a single intro/recap/outro segment. Accepts both an object node
/// (`/segments`) and an array node (`/media`, first element).
pub fn parse_segment(node: Option<&Value>) -> Option<Timestamps> {
    let node = node?;
    if node.is_null() {
        return None;
    }
    let segment = if let Value::Array(items) = node {
        items.first()?
    } else {
        node
    };
    let mut ts = Timestamps::default();
    if present(segment, "start_ms") {
        ts.start = number_value(segment.get("start_ms")).map(|v| v / 1000.0);
    } else if present(segment, "start_sec") {
        ts.start = number_value(segment.get("start_sec"));
    }
    if present(segment, "end_ms") {
        ts.end = number_value(segment.get("end_ms")).map(|v| v / 1000.0);
    } else if present(segment, "end_sec") {
        ts.end = number_value(segment.get("end_sec"));
    }
    if ts.start.is_some() || ts.end.is_some() {
        Some(ts)
    } else {
        None
    }
}

/// Parses a full IntroDB response body into `MediaMetadata`. Outro falls back
/// to the `credits` key when `outro` is empty/absent.
pub fn parse_body(json: &str) -> Option<MediaMetadata> {
    let root: Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            warn!("IntroDB: Failed to parse response body: {}", e);
            return None;
        }
    };
    if root.is_null() {
        return None;
    }
    let intro = parse_segment(root.get("intro"));
    let recap = parse_segment(root.get("recap"));
    let outro = parse_segment(root.get("outro")).or_else(|| parse_segment(root.get("credits")));
    if intro.is_some() || recap.is_some() || outro.is_some() {
        Some(MediaMetadata {
            intro,
            recap,
            outro,
        })
    } else {
        None
    }
}

#[derive(Debug, Default)]
pub struct FetchMetadataResult {
    pub metadata: Option<MediaMetadata>,
    /// True when a request failed for a transient reason (network/5xx/timeout)
    /// rather than the source legitimately having no data. Callers should not
    /// negative-cache partial results in that case.
    pub transient_error: bool,
}

async fn execute_fetch(
    base_url: &str,
    imdb_id: &str,
    season: i64,
    episode: i64,
) -> (Option<MediaMetadata>, bool) {
    let url = format!("{base_url}?imdb_id={imdb_id}&season={season}&episode={episode}");
    let cache_key = enrichment_negative::key_for_url(Some(&url));
    if enrichment_negative::is_blocked(cache_key.as_deref()) {
        debug!("IntroDB: skipping recently-failed fetch {}", url);
        return (None, false);
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("IntroDB: Request to {} failed: {}", base_url, e);
            return (None, true);
        }
    };
    let response = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!("IntroDB: Request to {} failed: {}", base_url, e);
            return (None, true);
        }
    };
    let status = response.status().as_u16();
    if status == 404 {
        if enrichment_negative::remember_not_found(cache_key.as_deref()) {
            warn!("IntroDB: {} 404s, pausing retries for 30d", base_url);
        }
        return (None, false);
    }
    if status != 200 {
        warn!("IntroDB: Request to {} returned HTTP {}", base_url, status);
        return (None, true);
    }
    let body = match response.text().await {
        Ok(b) => b,
        Err(e) => {
            warn!("IntroDB: Request to {} failed: {}", base_url, e);
            return (None, true);
        }
    };
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "IntroDB: Request to {} returned invalid JSON: {}",
                base_url, e
            );
            return (None, true);
        }
    };
    let intro = parse_segment(root.get("intro"));
    let recap = parse_segment(root.get("recap"));
    let outro = parse_segment(root.get("outro")).or_else(|| parse_segment(root.get("credits")));
    if intro.is_some() || recap.is_some() || outro.is_some() {
        info!("IntroDB: Successfully retrieved data from {}", base_url);
        return (
            Some(MediaMetadata {
                intro,
                recap,
                outro,
            }),
            false,
        );
    }
    if enrichment_negative::remember_empty(cache_key.as_deref()) {
        debug!(
            "IntroDB: no data at {} for {} S{}E{}, pausing retries",
            base_url, imdb_id, season, episode
        );
    }
    (None, false)
}

fn merge_metadata(
    primary: Option<MediaMetadata>,
    fallback: Option<MediaMetadata>,
) -> Option<MediaMetadata> {
    match (primary, fallback) {
        (None, None) => None,
        (Some(meta), None) | (None, Some(meta)) => Some(meta),
        (Some(mut primary), Some(fallback)) => {
            if primary.intro.is_none() {
                primary.intro = fallback.intro;
            }
            if primary.recap.is_none() {
                primary.recap = fallback.recap;
            }
            if primary.outro.is_none() {
                primary.outro = fallback.outro;
            }
            Some(primary)
        }
    }
}

/// Attempts both IntroDB sources: `/segments` first, then `/media`, and merges
/// whichever segments are missing from the first response. `/segments` can
/// return only an outro (with `intro: null`) while `/media` still has the intro;
/// stopping at the first non-empty source lost those intros.
pub async fn fetch_all_metadata_result(
    state: &AppState,
    imdb_id: &str,
    season: i64,
    episode: i64,
) -> FetchMetadataResult {
    if imdb_id.trim().is_empty() {
        return FetchMetadataResult::default();
    }
    let enabled = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => settings.intro_db_enabled.unwrap_or(true),
        Err(e) => {
            warn!("IntroDB: could not load settings, using defaults: {}", e);
            true
        }
    };
    if !enabled {
        info!("IntroDB disabled in settings, skipping IntroDB fetch");
        return FetchMetadataResult::default();
    }
    let segments = segments_url();
    debug!(
        "IntroDB: Attempting fetch from /segments for {} S{}E{}",
        imdb_id, season, episode
    );
    let (segments_meta, segments_failed) = execute_fetch(&segments, imdb_id, season, episode).await;
    let needs_media = segments_meta
        .as_ref()
        .is_none_or(|meta| meta.intro.is_none() || meta.recap.is_none() || meta.outro.is_none());
    let (media_meta, media_failed) = if needs_media {
        debug!(
            "IntroDB: merging /media segments for {} S{}E{}",
            imdb_id, season, episode
        );
        let media = media_url();
        execute_fetch(&media, imdb_id, season, episode).await
    } else {
        (None, false)
    };
    FetchMetadataResult {
        metadata: merge_metadata(segments_meta, media_meta),
        transient_error: segments_failed || (needs_media && media_failed),
    }
}

pub async fn fetch_all_metadata(
    state: &AppState,
    imdb_id: &str,
    season: i64,
    episode: i64,
) -> Option<MediaMetadata> {
    fetch_all_metadata_result(state, imdb_id, season, episode)
        .await
        .metadata
}

pub async fn fetch_intro(
    state: &AppState,
    show_imdb_id: &str,
    season: i64,
    episode: i64,
) -> Option<Timestamps> {
    fetch_all_metadata(state, show_imdb_id, season, episode)
        .await
        .and_then(|m| m.intro)
}

pub async fn fetch_outro(
    state: &AppState,
    show_imdb_id: &str,
    season: i64,
    episode: i64,
) -> Option<Timestamps> {
    fetch_all_metadata(state, show_imdb_id, season, episode)
        .await
        .and_then(|m| m.outro)
}

pub async fn fetch_recap(
    state: &AppState,
    show_imdb_id: &str,
    season: i64,
    episode: i64,
) -> Option<Timestamps> {
    fetch_all_metadata(state, show_imdb_id, season, episode)
        .await
        .and_then(|m| m.recap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_object_and_array_segments() {
        let object = json!({"intro": {"start_ms": 1000, "end_ms": 2500}});
        let ts = parse_segment(object.get("intro")).unwrap();
        assert_eq!(ts.start, Some(1.0));
        assert_eq!(ts.end, Some(2.5));

        let array = json!([{"start_sec": 3.0, "end_sec": 4.5}]);
        let ts = parse_segment(Some(&array)).unwrap();
        assert_eq!(ts.start, Some(3.0));
        assert_eq!(ts.end, Some(4.5));

        let ms_priority = json!([{"start_ms": 2000, "start_sec": 9.0}]);
        assert_eq!(parse_segment(Some(&ms_priority)).unwrap().start, Some(2.0));
        assert!(parse_segment(Some(&json!([]))).is_none());
        assert!(parse_segment(Some(&json!({"start_sec": null}))).is_none());
        assert!(parse_segment(None).is_none());
        assert!(parse_segment(Some(&json!(null))).is_none());
    }

    #[test]
    fn parse_body_falls_back_to_credits() {
        let body = r#"{"intro":{"start_sec":10,"end_sec":20},"credits":[{"start_sec":1500,"end_sec":1800}]}"#;
        let meta = parse_body(body).unwrap();
        assert_eq!(meta.intro.as_ref().unwrap().start, Some(10.0));
        assert!(meta.recap.is_none());
        let outro = meta.outro.unwrap();
        assert_eq!(outro.start, Some(1500.0));
        assert_eq!(outro.end, Some(1800.0));

        assert!(parse_body(r#"{"intro":{}}"#).is_none());
        assert!(parse_body("not json").is_none());
        assert!(parse_body("null").is_none());
    }

    #[test]
    fn merge_fills_missing_intro_from_media_source() {
        let segments = MediaMetadata {
            intro: None,
            recap: None,
            outro: Some(Timestamps {
                start: Some(1322.0),
                end: Some(1410.0),
            }),
        };
        let media = MediaMetadata {
            intro: Some(Timestamps {
                start: Some(17.05),
                end: Some(118.101),
            }),
            recap: None,
            outro: Some(Timestamps {
                start: Some(1310.017),
                end: Some(1399.997),
            }),
        };
        let merged = merge_metadata(Some(segments), Some(media)).expect("merged metadata");
        assert_eq!(merged.intro.as_ref().unwrap().start, Some(17.05));
        assert_eq!(merged.outro.as_ref().unwrap().start, Some(1322.0));
        assert_eq!(merged.outro.as_ref().unwrap().end, Some(1410.0));
        assert!(merge_metadata(None, None).is_none());
    }
}
