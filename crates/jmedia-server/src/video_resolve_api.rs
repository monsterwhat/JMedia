//! Shareable video link resolution (port of `API/Rest/VideoLinkResolver.java`).
//!
//! Links look like `/video/info/tt1234567` and `/video/watch/2609/s01e02`; the
//! id is an external id (IMDb `tt…`, TMDb digits, TVDb with explicit kind) or an
//! internal row id (`db123`). Series ids resolve to a canonical row when several
//! sibling rows share one TMDb id (the one with the most episodes wins).
//!
//! Not-found external ids carry a cached best-effort TMDb `meta` object
//! (`attachMeta`); provider failures leave the body unchanged.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::video_repo::{self, SeriesRow, VideoRow};
use serde_json::{Map, Value, json};
use tracing::{debug, error, warn};

use crate::AppState;
use crate::http::raw_json;

type Q = HashMap<String, String>;

fn raw_error(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "found": false, "error": message.into() })),
    )
        .into_response()
}

fn is_imdb(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() < 7 {
        return false;
    }
    let tt_prefix = bytes[0].eq_ignore_ascii_case(&b't') && bytes[1].eq_ignore_ascii_case(&b't');
    tt_prefix && bytes[2..].iter().all(|b| b.is_ascii_digit())
}

fn is_digits(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit())
}

fn internal_digits(token: &str) -> Option<&str> {
    let rest = token.get(2..)?;
    if token.len() > 2
        && token
            .get(..2)
            .map(|p| p.eq_ignore_ascii_case("db"))
            .unwrap_or(false)
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        Some(rest)
    } else {
        None
    }
}

fn detect_kind(token: &str) -> &'static str {
    if is_imdb(token) {
        "imdb"
    } else if internal_digits(token).is_some() {
        "db"
    } else if is_digits(token) {
        "tmdb"
    } else {
        "unknown"
    }
}

fn parse_i32_or_null(value: &str) -> Option<i64> {
    match value.trim().parse::<i32>() {
        Ok(v) => Some(v as i64),
        Err(_) => {
            warn!("Resolve: '{}' is not a number", value);
            None
        }
    }
}

fn parse_long_or_null(value: &str) -> Option<i64> {
    match value.trim().parse::<i64>() {
        Ok(v) => Some(v),
        Err(_) => {
            warn!("Resolve: '{}' is not a number", value);
            None
        }
    }
}

fn canonical_token(
    imdb_id: Option<&str>,
    tmdb_id: Option<&str>,
    tvdb_id: Option<i64>,
    internal_id: i64,
) -> String {
    if let Some(imdb) = imdb_id.filter(|s| !s.trim().is_empty()) {
        return imdb.to_lowercase();
    }
    if let Some(tmdb) = tmdb_id.filter(|s| !s.trim().is_empty()) {
        return tmdb.to_string();
    }
    if let Some(tvdb) = tvdb_id {
        return format!("tvdb/{tvdb}");
    }
    format!("db/{internal_id}")
}

fn base_node(
    node_type: &str,
    title: Option<&str>,
    imdb_id: Option<&str>,
    tmdb_id: Option<&str>,
    tvdb_id: Option<i64>,
    internal_id: i64,
) -> Map<String, Value> {
    let token = canonical_token(imdb_id, tmdb_id, tvdb_id, internal_id);
    let mut node = Map::new();
    node.insert("found".to_string(), json!(true));
    node.insert("type".to_string(), json!(node_type));
    node.insert("id".to_string(), json!(internal_id));
    node.insert("title".to_string(), json!(title));
    node.insert("token".to_string(), json!(token));
    if let Some(imdb) = imdb_id.filter(|s| !s.trim().is_empty()) {
        node.insert("imdbId".to_string(), json!(imdb));
    }
    if let Some(tmdb) = tmdb_id.filter(|s| !s.trim().is_empty()) {
        node.insert("tmdbId".to_string(), json!(tmdb));
    }
    if let Some(tvdb) = tvdb_id {
        node.insert("tvdbId".to_string(), json!(tvdb));
    }
    node.insert("info".to_string(), json!(format!("/video/info/{token}")));
    node
}

fn watch_url(token: Option<&str>) -> Value {
    match token {
        Some(token) => json!(format!("/video/watch/{token}")),
        None => Value::Null,
    }
}

fn for_series(series: &SeriesRow) -> Map<String, Value> {
    let tmdb = series.tmdb_id.map(|v| v.to_string());
    let mut node = base_node(
        "series",
        Some(&series.title),
        series.imdb_id.as_deref(),
        tmdb.as_deref(),
        series.tvdb_id,
        series.id,
    );
    node.insert("playable".to_string(), json!(false));
    node.insert("watch".to_string(), Value::Null);
    node
}

fn for_movie(movie: &VideoRow) -> Map<String, Value> {
    let title: Option<String> = match movie.title.as_deref() {
        Some(t) if !t.trim().is_empty() => Some(t.to_string()),
        _ => match movie.series_title.as_deref() {
            Some(s) => Some(s.to_string()),
            None => movie.path.clone(),
        },
    };
    let mut node = base_node(
        "movie",
        title.as_deref(),
        movie.imdb_id.as_deref(),
        movie.tmdb_id.as_deref(),
        None,
        movie.id,
    );
    let token = node
        .get("token")
        .and_then(Value::as_str)
        .map(str::to_string);
    node.insert("playable".to_string(), json!(true));
    node.insert("watch".to_string(), watch_url(token.as_deref()));
    node
}

async fn attach_episode(
    state: &AppState,
    node: &mut Map<String, Value>,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<(), sqlx::Error> {
    let title = node
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (Some(title), Some(season), Some(episode)) = (title, season, episode) else {
        return Ok(());
    };
    let ep =
        video_repo::find_episode_by_series_season_episode(&state.video_db, &title, season, episode)
            .await?;
    let mut ep_node = Map::new();
    let Some(ep) = ep else {
        ep_node.insert("found".to_string(), json!(false));
        node.insert("episode".to_string(), Value::Object(ep_node));
        node.insert("playable".to_string(), json!(false));
        return Ok(());
    };
    ep_node.insert("found".to_string(), json!(true));
    ep_node.insert("videoId".to_string(), json!(ep.id));
    if let Some(season_number) = ep.season_number {
        ep_node.insert("season".to_string(), json!(season_number));
    }
    if let Some(episode_number) = ep.episode_number {
        ep_node.insert("episode".to_string(), json!(episode_number));
    }
    let ep_title = match ep.episode_title.as_deref() {
        Some(t) if !t.trim().is_empty() => t.to_string(),
        _ => ep.title.clone().unwrap_or_default(),
    };
    ep_node.insert("title".to_string(), json!(ep_title));
    node.insert("episode".to_string(), Value::Object(ep_node));
    node.insert("playable".to_string(), json!(true));
    if let Some(token) = node
        .get("token")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        node.insert(
            "watch".to_string(),
            json!(format!("/video/watch/{token}/s{season:02}e{episode:02}")),
        );
    }
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Adds a `meta` object for external ids TMDb knows but the library does not.
/// Cached in memory (positive 10 min, negative 30 min, max 500 entries); a TMDb
/// outage or unknown id leaves the body unchanged.
async fn attach_meta(
    state: &AppState,
    kind: &str,
    token: &str,
    media_type: Option<&str>,
) -> Option<Value> {
    let hint = media_type
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let cache_key = format!(
        "{kind}:{}{}",
        token.to_lowercase(),
        if hint.is_empty() {
            String::new()
        } else {
            format!(":{hint}")
        }
    );
    let cache =
        crate::tmdb_catalog::LINK_META_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let now = now_ms();
    {
        let guard = match cache.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Resolve: meta cache mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        };
        if let Some((meta, expires_at)) = guard.get(&cache_key)
            && now < *expires_at
        {
            return meta.clone();
        }
    }
    let lookup_hint = if hint.is_empty() {
        None
    } else {
        Some(hint.as_str())
    };
    let meta = crate::tmdb_client::lookup_external_title(state, kind, token, lookup_hint)
        .await
        .map(|meta| {
            let mut map = Map::new();
            map.insert("title".to_string(), json!(meta.title));
            if let Some(year) = meta.year {
                map.insert("year".to_string(), json!(year));
            }
            map.insert("posterUrl".to_string(), json!(meta.poster_url));
            map.insert("mediaType".to_string(), json!(meta.media_type));
            map.insert("overview".to_string(), json!(meta.overview));
            if let Some(tmdb_id) = meta.tmdb_id {
                map.insert("tmdbId".to_string(), json!(tmdb_id));
            }
            if let Some(imdb_id) = meta.imdb_id {
                map.insert("imdbId".to_string(), json!(imdb_id));
            }
            Value::Object(map)
        });
    let ttl = if meta.is_some() {
        10 * 60 * 1000
    } else {
        30 * 60 * 1000
    };
    let mut guard = match cache.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("Resolve: meta cache mutex was poisoned; recovering inner state");
            poisoned.into_inner()
        }
    };
    guard.insert(cache_key, (meta.clone(), now + ttl));
    if guard.len() > 500 {
        guard.retain(|_, (_, expires_at)| now < *expires_at);
    }
    meta
}

async fn by_imdb(
    state: &AppState,
    imdb_id: &str,
) -> Result<Option<Map<String, Value>>, sqlx::Error> {
    if let Some(series) = video_repo::find_series_by_imdb_id(&state.video_db, imdb_id).await? {
        return Ok(Some(for_series(&series)));
    }
    if let Some(movie) = video_repo::find_movie_by_imdb_id(&state.video_db, imdb_id).await? {
        return Ok(Some(for_movie(&movie)));
    }
    Ok(None)
}

async fn by_tmdb(
    state: &AppState,
    tmdb_id: Option<i64>,
    media_type: Option<&str>,
) -> Result<Option<Map<String, Value>>, sqlx::Error> {
    let Some(tmdb_id) = tmdb_id else {
        return Ok(None);
    };
    let hint = media_type.unwrap_or("").to_lowercase();
    if !hint.contains("movie") {
        let candidates = video_repo::list_series_by_tmdb_id(&state.video_db, tmdb_id).await?;
        if !candidates.is_empty() {
            let mut best_index = 0usize;
            let mut best_count = -1i64;
            let mut best_id = i64::MAX;
            for (index, candidate) in candidates.iter().enumerate() {
                let count =
                    video_repo::count_episodes_by_series_title(&state.video_db, &candidate.title)
                        .await?;
                if count > best_count
                    || (count == best_count && index > 0 && candidate.id < best_id)
                {
                    best_index = index;
                    best_count = count;
                    best_id = candidate.id;
                }
            }
            let best = &candidates[best_index];
            if candidates.len() > 1 {
                debug!(
                    "TMDb id {} resolves to {} Series rows; picked '{}' ({} episodes)",
                    tmdb_id,
                    candidates.len(),
                    best.title,
                    best_count
                );
            }
            return Ok(Some(for_series(best)));
        }
    }
    if !hint.contains("tv")
        && let Some(movie) =
            video_repo::find_movie_by_tmdb_id(&state.video_db, &tmdb_id.to_string()).await?
    {
        return Ok(Some(for_movie(&movie)));
    }
    Ok(None)
}

async fn by_tvdb(
    state: &AppState,
    tvdb_id: Option<i64>,
) -> Result<Option<Map<String, Value>>, sqlx::Error> {
    let Some(tvdb_id) = tvdb_id else {
        return Ok(None);
    };
    Ok(video_repo::find_series_by_tvdb_id(&state.video_db, tvdb_id)
        .await?
        .map(|series| for_series(&series)))
}

async fn by_internal(
    state: &AppState,
    id: Option<i64>,
) -> Result<Option<Map<String, Value>>, sqlx::Error> {
    let Some(id) = id else {
        return Ok(None);
    };
    if let Some(series) = video_repo::find_series(&state.video_db, id).await? {
        return Ok(Some(for_series(&series)));
    }
    let Some(video) = video_repo::find_video(&state.video_db, id).await? else {
        return Ok(None);
    };
    if let Some(series_title) = video
        .series_title
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        && let Some(owning) =
            video_repo::find_series_by_title(&state.video_db, series_title).await?
    {
        let mut node = for_series(&owning);
        attach_episode(state, &mut node, video.season_number, video.episode_number).await?;
        return Ok(Some(node));
    }
    Ok(Some(for_movie(&video)))
}

async fn resolve(
    state: &AppState,
    kind: Option<&str>,
    token: &str,
    season: Option<i64>,
    episode: Option<i64>,
    media_type: Option<&str>,
) -> Result<Response, sqlx::Error> {
    if token.trim().is_empty() {
        return Ok(raw_error("Missing id"));
    }
    let kind_norm = kind.map(|k| k.trim().to_lowercase());
    let result: Option<Map<String, Value>> = match kind_norm.as_deref() {
        None => {
            if is_imdb(token) {
                by_imdb(state, token).await?
            } else if let Some(digits) = internal_digits(token) {
                let id = digits.parse::<i64>().ok();
                by_internal(state, id).await?
            } else if is_digits(token) {
                let tmdb = token.parse::<i32>().ok().map(|v| v as i64);
                let mut found = by_tmdb(state, tmdb, media_type).await?;
                if found.is_none() {
                    found = by_internal(state, token.parse::<i64>().ok()).await?;
                }
                found
            } else {
                return Ok(raw_error(format!("Unrecognised id: {token}")));
            }
        }
        Some("imdb") => by_imdb(state, token).await?,
        Some("tmdb") => {
            let id = parse_i32_or_null(token);
            by_tmdb(state, id, media_type).await?
        }
        Some("tvdb") => {
            let id = parse_i32_or_null(token);
            by_tvdb(state, id).await?
        }
        Some("db") => {
            let id = parse_long_or_null(token);
            by_internal(state, id).await?
        }
        Some(_) => {
            return Ok(raw_error(format!(
                "Unknown id kind: {}",
                kind.unwrap_or("")
            )));
        }
    };

    let Some(mut node) = result else {
        let detected = kind_norm
            .clone()
            .unwrap_or_else(|| detect_kind(token).to_string());
        let mut missing = Map::new();
        missing.insert("found".to_string(), json!(false));
        missing.insert("token".to_string(), json!(token));
        missing.insert("kind".to_string(), json!(detected));
        if matches!(detected.as_str(), "imdb" | "tmdb" | "tvdb")
            && let Some(meta) = attach_meta(state, &detected, token, media_type).await
        {
            missing.insert("meta".to_string(), meta);
        }
        return Ok(raw_json(Value::Object(missing)));
    };

    if season.is_some()
        && episode.is_some()
        && node.get("type").and_then(Value::as_str) == Some("series")
    {
        attach_episode(state, &mut node, season, episode).await?;
    }
    Ok(raw_json(Value::Object(node)))
}

/// JAX-RS converts `@QueryParam Integer` before the handler runs and answers
/// 404 when the value is not a valid 32-bit integer.
fn query_int(q: &Q, name: &str) -> Result<Option<i64>, Response> {
    match q.get(name) {
        None => Ok(None),
        Some(raw) => match raw.parse::<i32>() {
            Ok(value) => Ok(Some(value as i64)),
            Err(_) => Err(StatusCode::NOT_FOUND.into_response()),
        },
    }
}

/// `GET /api/video/resolve/{token}?season=&episode=&type=`
pub async fn resolve_auto(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(q): Query<Q>,
) -> Response {
    let season = match query_int(&q, "season") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let episode = match query_int(&q, "episode") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let media_type = q.get("type").map(String::as_str);
    match resolve(&state, None, &token, season, episode, media_type).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("Resolve: lookup failed for '{}': {}", token, e);
            crate::http::err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to resolve id")
        }
    }
}

/// `GET /api/video/resolve/{kind}/{token}?season=&episode=&type=`
pub async fn resolve_typed(
    State(state): State<AppState>,
    Path((kind, token)): Path<(String, String)>,
    Query(q): Query<Q>,
) -> Response {
    let season = match query_int(&q, "season") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let episode = match query_int(&q, "episode") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let media_type = q.get("type").map(String::as_str);
    match resolve(&state, Some(&kind), &token, season, episode, media_type).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("Resolve: lookup failed for '{}': {}", token, e);
            crate::http::err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to resolve id")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_patterns_match_java_regexes() {
        assert!(is_imdb("tt12345"));
        assert!(is_imdb("TT1234567"));
        assert!(!is_imdb("tt1234"));
        assert!(!is_imdb("tt12345abc"));
        assert!(!is_imdb("xt12345"));
        assert!(is_digits("2609"));
        assert!(!is_digits(""));
        assert!(!is_digits("12a"));
        assert_eq!(internal_digits("db123"), Some("123"));
        assert_eq!(internal_digits("DB99"), Some("99"));
        assert_eq!(internal_digits("db"), None);
        assert_eq!(internal_digits("db12x"), None);
        assert_eq!(detect_kind("tt123456"), "imdb");
        assert_eq!(detect_kind("db42"), "db");
        assert_eq!(detect_kind("2609"), "tmdb");
        assert_eq!(detect_kind("hello"), "unknown");
        assert!(!is_imdb("tté1234"));
    }

    #[test]
    fn canonical_token_prefers_imdb_then_tmdb_then_tvdb_then_db() {
        assert_eq!(
            canonical_token(Some("tt12345"), Some("9"), Some(7), 1),
            "tt12345"
        );
        assert_eq!(canonical_token(Some("  "), Some("9"), Some(7), 1), "9");
        assert_eq!(canonical_token(None, None, Some(7), 1), "tvdb/7");
        assert_eq!(canonical_token(None, None, None, 1), "db/1");
    }
}
