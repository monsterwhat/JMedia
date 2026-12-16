//! TMDb client subset of `Services/VideoMetadataService.java`: generic TMDb
//! GET with the settings/env/built-in API key chain, bearer or `api_key`
//! authentication, negative caching, and external title lookup for link
//! resolution.

use std::time::Duration;

use jmedia_db::settings_repo;
use serde_json::Value;
use tracing::{debug, warn};

use crate::AppState;
use crate::enrichment_negative;

pub const TMDB_IMAGE_W500: &str = "https://image.tmdb.org/t/p/w500";

const BUILT_IN_TMDB_ACCESS_TOKEN: &str = "eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiI1NzlkZWYyZDY5ZWFlNDk4ZjJiOTI4MTgyNDdjM2ViMCIsInN1YiI6IjY2MjdmMGJlNjJmMzM1MDE0YmQ4NTFmMiIsInNjb3BlcyI6WyJhcGlfcmVhZCJdLCJ2ZXJzaW9uIjoxfQ.h3KpPvkiaz8uNz1bntAKqsPrxG_4UUWaY3kYME6N6m8";

pub fn is_valid_tmdb_key(key: &str) -> bool {
    key.starts_with("eyJ")
        || (key.len() >= 20 && key.len() <= 40 && key.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub fn is_bearer_token(key: &str) -> bool {
    key.starts_with("eyJ")
}

/// TMDb API base; defaults to the real API and can be overridden for local
/// verification with `TMDB_API_BASE`.
pub fn api_base() -> String {
    std::env::var("TMDB_API_BASE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.themoviedb.org/3".to_string())
}

pub fn text_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

pub fn text_field(node: &Value, field: &str) -> Option<String> {
    text_value(node.get(field))
}

pub(crate) async fn api_key(state: &AppState) -> Option<String> {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => {
            if let Some(key) = settings.tmdb_api_key.filter(|k| !k.trim().is_empty()) {
                if is_valid_tmdb_key(&key) {
                    return Some(key);
                }
                warn!(
                    "Invalid TMDB API key in settings (len={}), falling through to env/built-in",
                    key.chars().count()
                );
            }
        }
        Err(e) => {
            warn!("TMDb: could not load settings for API key: {}", e);
        }
    }
    if let Ok(env_key) = std::env::var("TMDB_API_KEY")
        && !env_key.trim().is_empty()
    {
        return Some(env_key);
    }
    Some(BUILT_IN_TMDB_ACCESS_TOKEN.to_string())
}

pub async fn is_tmdb_configured(state: &AppState) -> bool {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => {
            if !settings.tmdb_enabled.unwrap_or(true) {
                return false;
            }
        }
        Err(e) => {
            warn!("TMDb: could not load settings: {}", e);
            return false;
        }
    }
    matches!(api_key(state).await, Some(key) if !key.is_empty())
}

pub fn tmdb_url(
    base: &str,
    path: &str,
    query: Option<&str>,
    api_key: &str,
    bearer: bool,
) -> String {
    let mut url = format!("{base}{path}");
    let mut sep = '?';
    if !bearer {
        url.push(sep);
        url.push_str("api_key=");
        url.push_str(api_key);
        sep = '&';
    }
    if let Some(query) = query.filter(|q| !q.trim().is_empty()) {
        url.push(sep);
        url.push_str(query);
    }
    url
}

/// `fetchJson`: returns Ok(None) for blocked/network/HTTP failures and
/// Err(message) only for a 200 body that is not valid JSON.
pub(crate) async fn fetch_json(
    url: &str,
    headers: &[(String, String)],
    timeout_seconds: u64,
) -> Result<Option<Value>, String> {
    let cache_key = enrichment_negative::key_for_url(Some(url));
    if enrichment_negative::is_blocked(cache_key.as_deref()) {
        debug!(
            "Skipping recently-failed enrichment fetch (known miss): {}",
            cache_key.as_deref().unwrap_or(url)
        );
        return Ok(None);
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_seconds))
        .build()
        .map_err(|e| format!("HTTP client build failed: {e}"))?;
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            debug!(
                "Network error fetching {} ({})",
                cache_key.as_deref().unwrap_or(url),
                e
            );
            return Ok(None);
        }
    };
    let status = response.status();
    if status.as_u16() == 200 {
        let text = match response.text().await {
            Ok(t) => t,
            Err(e) => {
                debug!(
                    "Network error fetching {} ({})",
                    cache_key.as_deref().unwrap_or(url),
                    e
                );
                return Ok(None);
            }
        };
        return serde_json::from_str::<Value>(&text)
            .map(Some)
            .map_err(|e| e.to_string());
    }
    if status.as_u16() == 404 {
        let safe = cache_key.as_deref().unwrap_or(url);
        debug!("Resource not found (404): {}", safe);
        if enrichment_negative::remember_not_found(cache_key.as_deref()) {
            warn!("Enrichment URL 404s, pausing retries for 30d: {}", safe);
        }
        return Ok(None);
    }
    warn!(
        "Request failed: {} - {}",
        status.as_u16(),
        cache_key.as_deref().unwrap_or(url)
    );
    Ok(None)
}

/// Generic TMDb GET for catalog surfaces. Returns `None` when TMDb is
/// disabled or the call fails; callers degrade.
pub async fn tmdb_get(
    state: &AppState,
    path: &str,
    query: Option<&str>,
    timeout_seconds: u64,
) -> Option<Value> {
    if !is_tmdb_configured(state).await {
        return None;
    }
    let key = api_key(state).await?;
    if key.trim().is_empty() {
        return None;
    }
    let bearer = is_bearer_token(&key);
    let url = tmdb_url(&api_base(), path, query, &key, bearer);
    let headers = if bearer {
        vec![("Authorization".to_string(), format!("Bearer {key}"))]
    } else {
        Vec::new()
    };
    match fetch_json(&url, &headers, timeout_seconds).await {
        Ok(value) => value,
        Err(e) => {
            warn!("TMDb GET {} failed: {}", path, e);
            None
        }
    }
}

/// `fetchImdbIdFromTmdb`: resolves an IMDb id from a TMDb tv/movie details call.
pub async fn fetch_imdb_id_from_tmdb(
    state: &AppState,
    tmdb_id: i64,
    is_tv: bool,
) -> Option<String> {
    if tmdb_id <= 0 {
        return None;
    }
    let key = api_key(state).await?;
    if key.trim().is_empty() {
        debug!("TMDb imdb lookup skipped: no API key configured");
        return None;
    }
    let bearer = is_bearer_token(&key);
    let path = if is_tv {
        format!("/tv/{tmdb_id}")
    } else {
        format!("/movie/{tmdb_id}")
    };
    let query = if is_tv {
        Some("append_to_response=external_ids")
    } else {
        None
    };
    let url = tmdb_url(&api_base(), &path, query, &key, bearer);
    let headers = if bearer {
        vec![("Authorization".to_string(), format!("Bearer {key}"))]
    } else {
        Vec::new()
    };
    let root = match fetch_json(&url, &headers, 30).await {
        Ok(Some(root)) => root,
        Ok(None) => return None,
        Err(e) => {
            warn!(
                "TMDb imdb id lookup failed for {} {}: {}",
                if is_tv { "tv" } else { "movie" },
                tmdb_id,
                e
            );
            return None;
        }
    };
    let raw = if is_tv {
        root.get("external_ids").and_then(|e| e.get("imdb_id"))
    } else {
        root.get("imdb_id")
    };
    let text = text_value(raw);
    let Some(text) = text else {
        debug!(
            "TMDb has no imdb_id for {} {}",
            if is_tv { "tv" } else { "movie" },
            tmdb_id
        );
        return None;
    };
    if text.trim().is_empty() || text.eq_ignore_ascii_case("null") {
        debug!(
            "TMDb has no imdb_id for {} {}",
            if is_tv { "tv" } else { "movie" },
            tmdb_id
        );
        return None;
    }
    Some(text.trim().to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExternalTitleMeta {
    pub title: String,
    pub year: Option<i32>,
    pub poster_url: Option<String>,
    pub media_type: String,
    pub overview: String,
    pub tmdb_id: Option<i32>,
    pub imdb_id: Option<String>,
}

fn to_meta(node: &serde_json::Map<String, Value>, media_type: &str) -> ExternalTitleMeta {
    let movie = media_type == "movie";
    let mut title = text_field(
        &Value::Object(node.clone()),
        if movie { "title" } else { "name" },
    );
    if title.as_deref().map(str::trim).unwrap_or("").is_empty() {
        let original = text_field(
            &Value::Object(node.clone()),
            if movie {
                "original_title"
            } else {
                "original_name"
            },
        );
        title = Some(original.unwrap_or_default());
    }
    let date = text_field(
        &Value::Object(node.clone()),
        if movie {
            "release_date"
        } else {
            "first_air_date"
        },
    )
    .unwrap_or_default();
    let year = if date.chars().count() >= 4 {
        let first4: String = date.chars().take(4).collect();
        match first4.parse::<i32>() {
            Ok(v) => Some(v),
            Err(_) => {
                debug!("TMDb metadata has an unparseable date '{}'", date);
                None
            }
        }
    } else {
        None
    };
    let poster_path = text_field(&Value::Object(node.clone()), "poster_path").unwrap_or_default();
    let poster_url = if poster_path.is_empty() || poster_path == "null" {
        None
    } else {
        Some(format!("{TMDB_IMAGE_W500}{poster_path}"))
    };
    let overview = text_field(&Value::Object(node.clone()), "overview").unwrap_or_default();
    let overview: String = if overview.chars().count() > 800 {
        overview.chars().take(800).collect()
    } else {
        overview
    };
    let tmdb_id = node.get("id").and_then(|v| match v {
        Value::Number(n) => n.as_i64().map(|x| x as i32),
        _ => None,
    });
    let imdb_id =
        text_field(&Value::Object(node.clone()), "imdb_id").filter(|s| !s.trim().is_empty());
    ExternalTitleMeta {
        title: title.unwrap_or_default(),
        year,
        poster_url,
        media_type: media_type.to_string(),
        overview,
        tmdb_id,
        imdb_id,
    }
}

fn find_result(root: Option<Value>, media_type_hint: &str) -> Option<ExternalTitleMeta> {
    let root = root?;
    let _ = media_type_hint;
    if let Some(Value::Object(movie)) = root
        .get("movie_results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        return Some(to_meta(movie, "movie"));
    }
    if let Some(Value::Object(tv)) = root
        .get("tv_results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        return Some(to_meta(tv, "tv"));
    }
    None
}

fn details_meta(root: Option<Value>, media_type: &str) -> Option<ExternalTitleMeta> {
    let root = root?;
    let Value::Object(node) = &root else {
        return None;
    };
    let title = text_field(
        &root,
        if media_type == "movie" {
            "title"
        } else {
            "name"
        },
    );
    if title.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return None;
    }
    Some(to_meta(node, media_type))
}

/// `lookupExternalTitle`: best-effort TMDb metadata for an external id that is
/// not in the library. Never fails the caller.
pub async fn lookup_external_title(
    state: &AppState,
    kind: &str,
    token: &str,
    media_type: Option<&str>,
) -> Option<ExternalTitleMeta> {
    if kind.trim().is_empty() || token.trim().is_empty() {
        return None;
    }
    let key = api_key(state).await?;
    if key.trim().is_empty() {
        return None;
    }
    let bearer = is_bearer_token(&key);
    let base = api_base();
    let headers: Vec<(String, String)> = if bearer {
        vec![("Authorization".to_string(), format!("Bearer {key}"))]
    } else {
        Vec::new()
    };
    let result: Result<Option<ExternalTitleMeta>, String> = async {
        match kind.to_lowercase().as_str() {
            "imdb" => {
                let url = tmdb_url(
                    &base,
                    &format!("/find/{token}"),
                    Some("external_source=imdb_id"),
                    &key,
                    bearer,
                );
                Ok(find_result(fetch_json(&url, &headers, 5).await?, ""))
            }
            "tvdb" => {
                let url = tmdb_url(
                    &base,
                    &format!("/find/{token}"),
                    Some("external_source=tvdb_id"),
                    &key,
                    bearer,
                );
                Ok(find_result(fetch_json(&url, &headers, 5).await?, ""))
            }
            "tmdb" => {
                let Ok(id) = token.trim().parse::<i32>() else {
                    debug!("TMDb lookup skipped: '{}' is not a numeric id", token);
                    return Ok(None);
                };
                let hint = media_type.unwrap_or("").to_lowercase();
                if hint.contains("tv") {
                    let url = tmdb_url(&base, &format!("/tv/{id}"), None, &key, bearer);
                    return Ok(details_meta(fetch_json(&url, &headers, 5).await?, "tv"));
                }
                let movie_url = tmdb_url(&base, &format!("/movie/{id}"), None, &key, bearer);
                let movie = details_meta(fetch_json(&movie_url, &headers, 5).await?, "movie");
                if hint.contains("movie") {
                    return Ok(movie);
                }
                if movie.is_some() {
                    return Ok(movie);
                }
                let tv_url = tmdb_url(&base, &format!("/tv/{id}"), None, &key, bearer);
                Ok(details_meta(fetch_json(&tv_url, &headers, 5).await?, "tv"))
            }
            _ => {
                debug!("TMDb lookup skipped: unsupported id kind '{}'", kind);
                Ok(None)
            }
        }
    }
    .await;
    match result {
        Ok(meta) => meta,
        Err(e) => {
            warn!(
                "TMDb external title lookup failed for {}/{}: {}",
                kind, token, e
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_key_helpers_match_java() {
        assert_eq!(
            tmdb_url(
                "https://api.themoviedb.org/3",
                "/tv/1",
                Some("append_to_response=images"),
                "v3key",
                false
            ),
            "https://api.themoviedb.org/3/tv/1?api_key=v3key&append_to_response=images"
        );
        assert_eq!(
            tmdb_url(
                "https://api.themoviedb.org/3",
                "/tv/1",
                None,
                "eyJtoken",
                true
            ),
            "https://api.themoviedb.org/3/tv/1"
        );
        assert_eq!(
            tmdb_url(
                "https://api.themoviedb.org/3",
                "/search/multi",
                Some(""),
                "k",
                false
            ),
            "https://api.themoviedb.org/3/search/multi?api_key=k"
        );
        assert!(is_bearer_token("eyJabc"));
        assert!(!is_bearer_token("v3key"));
        assert!(is_valid_tmdb_key("eyJabc"));
        assert!(is_valid_tmdb_key("1234567890abcdefghij"));
        assert!(!is_valid_tmdb_key("short"));
        assert!(!is_valid_tmdb_key("has-dash-but-long-enough-key"));
    }

    #[test]
    fn to_meta_and_find_result_parse_tmdb_nodes() {
        let movie = serde_json::json!({
            "id": 456,
            "title": "Mock Movie",
            "release_date": "2019-03-04",
            "poster_path": "/mp.jpg",
            "overview": "Movie overview"
        });
        let meta = to_meta(movie.as_object().unwrap(), "movie");
        assert_eq!(meta.title, "Mock Movie");
        assert_eq!(meta.year, Some(2019));
        assert_eq!(
            meta.poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/mp.jpg")
        );
        assert_eq!(meta.tmdb_id, Some(456));
        assert_eq!(meta.imdb_id, None);

        let tv = serde_json::json!({
            "id": 123,
            "name": "",
            "original_name": "Orig Show",
            "first_air_date": "bad-date",
            "poster_path": "null",
            "overview": "x".repeat(900)
        });
        let meta = to_meta(tv.as_object().unwrap(), "tv");
        assert_eq!(meta.title, "Orig Show");
        assert_eq!(meta.year, None);
        assert_eq!(meta.poster_url, None);
        assert_eq!(meta.overview.chars().count(), 800);

        let root =
            serde_json::json!({"movie_results": [], "tv_results": [{"id": 7, "name": "TV"}]});
        let found = find_result(Some(root), "").unwrap();
        assert_eq!(found.media_type, "tv");
        assert_eq!(found.title, "TV");
        let none = find_result(
            Some(serde_json::json!({"movie_results": [], "tv_results": []})),
            "",
        );
        assert!(none.is_none());
    }
}
