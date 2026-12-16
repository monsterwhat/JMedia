//! TMDb catalogue access for the info view and search: show seasons, per-season
//! episode lists (including unreleased episodes) and external title search
//! (port of `Services/TmdbCatalogService.java`).
//!
//! Season snapshots are persisted in `season_metadata_cache`; show details and
//! search results are kept in short-lived in-memory caches. Every method
//! degrades to null/empty when TMDb is disabled or unreachable.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Datelike, Duration, NaiveDate, TimeZone};
use jmedia_db::season_cache_repo::{self, SeasonMetadataRow};
use jmedia_db::video_repo;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tracing::{debug, warn};

use crate::AppState;
use crate::external_video_api::encode_query_component;
use crate::tmdb_client::{self, text_field};

const SHOW_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const SEARCH_TTL_MS: i64 = 10 * 60 * 1000;
const SEARCH_CACHE_MAX: usize = 200;
const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn int_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEpisode {
    pub number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub air_date: Option<String>,
    pub still_path: Option<String>,
    pub released: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSeason {
    pub tmdb_id: i32,
    pub season_number: i32,
    pub episodes: Vec<CatalogEpisode>,
    pub episode_count: i32,
    pub status: Option<String>,
    pub next_air_date: Option<String>,
    pub last_air_date: Option<String>,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogShow {
    pub tmdb_id: i32,
    pub title: String,
    pub status: String,
    pub next_air_date: Option<String>,
    pub seasons: Vec<i32>,
    pub counts: BTreeMap<i32, i32>,
    pub overview: Option<String>,
    pub backdrop_path: Option<String>,
    pub poster_path: Option<String>,
    pub vote_average: f64,
    pub first_air_date: Option<String>,
    pub genres: Vec<String>,
    pub created_by: Vec<String>,
    pub networks: Vec<String>,
    pub logo_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogMovie {
    pub tmdb_id: i32,
    pub title: String,
    pub overview: Option<String>,
    pub backdrop_path: Option<String>,
    pub poster_path: Option<String>,
    pub vote_average: f64,
    pub release_date: Option<String>,
    pub runtime: i32,
    pub genres: Vec<String>,
    pub director: Option<String>,
    pub logo_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub tmdb_id: i32,
    pub title: String,
    pub year: Option<i32>,
    pub media_type: String,
    pub poster_url: Option<String>,
    pub overview: Option<String>,
    pub in_library: bool,
    pub token: String,
}

struct CachedShow {
    show: CatalogShow,
    expires_at: i64,
}

struct CachedSearch {
    results: Vec<SearchResult>,
    expires_at: i64,
}

pub struct TmdbCatalogService {
    show_cache: Mutex<HashMap<i32, CachedShow>>,
    search_cache: Mutex<HashMap<String, CachedSearch>>,
    refresh_running: AtomicBool,
}

impl Default for TmdbCatalogService {
    fn default() -> Self {
        Self::new()
    }
}

fn best_logo_path(images: Option<&Value>) -> Option<String> {
    let logos = images?.get("logos")?.as_array()?;
    let mut best: Option<String> = None;
    let mut best_score = -1.0;
    for logo in logos {
        let lang = text_field(logo, "iso_639_1");
        if let Some(lang) = lang.as_deref()
            && !lang.trim().is_empty()
            && !lang.eq_ignore_ascii_case("en")
        {
            continue;
        }
        let Some(path) = text_field(logo, "file_path") else {
            continue;
        };
        if !path.starts_with('/') {
            continue;
        }
        let vote = logo
            .get("vote_average")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let en_bonus = if lang
            .as_deref()
            .map(|l| l.eq_ignore_ascii_case("en"))
            .unwrap_or(false)
        {
            1.0
        } else {
            0.0
        };
        let score = vote + en_bonus;
        if score > best_score {
            best_score = score;
            best = Some(path);
        }
    }
    best
}

fn names(array: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Array(items)) = array {
        for node in items {
            if let Some(name) = text_field(node, "name")
                && !name.trim().is_empty()
            {
                out.push(name);
            }
        }
    }
    out
}

fn compute_next_check(
    complete: bool,
    all_aired: bool,
    next_air_date: Option<&str>,
    status: Option<&str>,
    _today: NaiveDate,
) -> i64 {
    let now = now_ms();
    if complete {
        return now + 90 * DAY_MS;
    }
    if let Some(next) = next_air_date
        && let Ok(date) = NaiveDate::parse_from_str(next, "%Y-%m-%d")
    {
        let next_day = date + Duration::days(1);
        if let Some(dt) = next_day.and_hms_opt(0, 0, 0) {
            return chrono::Utc.from_utc_datetime(&dt).timestamp_millis();
        }
    }
    if !all_aired {
        return now + 12 * HOUR_MS;
    }
    if status
        .map(|s| s.to_lowercase().contains("returning"))
        .unwrap_or(false)
    {
        return now + 7 * DAY_MS;
    }
    now + 3 * DAY_MS
}

impl TmdbCatalogService {
    pub fn new() -> Self {
        Self {
            show_cache: Mutex::new(HashMap::new()),
            search_cache: Mutex::new(HashMap::new()),
            refresh_running: AtomicBool::new(false),
        }
    }

    fn show_lock(&self) -> std::sync::MutexGuard<'_, HashMap<i32, CachedShow>> {
        match self.show_cache.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TmdbCatalogService: show cache mutex was poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn search_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CachedSearch>> {
        match self.search_cache.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TmdbCatalogService: search cache mutex was poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    pub async fn get_show(&self, state: &AppState, tmdb_id: i32) -> Option<CatalogShow> {
        let now = now_ms();
        let cached = {
            let cache = self.show_lock();
            cache.get(&tmdb_id).map(|c| (c.show.clone(), c.expires_at))
        };
        if let Some((show, expires_at)) = &cached
            && now < *expires_at
        {
            return Some(show.clone());
        }
        let root = tmdb_client::tmdb_get(
            state,
            &format!("/tv/{tmdb_id}"),
            Some("append_to_response=images&include_image_language=en,null"),
            30,
        )
        .await;
        let Some(root) = root else {
            return cached.map(|(show, _)| show);
        };
        let mut seasons: Vec<i32> = Vec::new();
        let mut counts: BTreeMap<i32, i32> = BTreeMap::new();
        if let Some(Value::Array(items)) = root.get("seasons") {
            for season in items {
                let number = int_value(season.get("season_number")).unwrap_or(-1) as i32;
                if number < 0 {
                    continue;
                }
                seasons.push(number);
                counts.insert(
                    number,
                    int_value(season.get("episode_count")).unwrap_or(0) as i32,
                );
            }
        }
        seasons.sort_unstable();
        let next_air_date = root
            .get("next_episode_to_air")
            .and_then(|v| v.get("air_date"))
            .filter(|v| !v.is_null())
            .and_then(|v| tmdb_client::text_value(Some(v)));
        let show = CatalogShow {
            tmdb_id,
            title: text_field(&root, "name").unwrap_or_default(),
            status: text_field(&root, "status").unwrap_or_default(),
            next_air_date,
            seasons,
            counts,
            overview: text_field(&root, "overview"),
            backdrop_path: text_field(&root, "backdrop_path"),
            poster_path: text_field(&root, "poster_path"),
            vote_average: root
                .get("vote_average")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            first_air_date: text_field(&root, "first_air_date"),
            genres: names(root.get("genres")),
            created_by: names(root.get("created_by")),
            networks: names(root.get("networks")),
            logo_path: best_logo_path(root.get("images")),
        };
        self.show_lock().insert(
            tmdb_id,
            CachedShow {
                show: show.clone(),
                expires_at: now + SHOW_TTL_MS,
            },
        );
        Some(show)
    }

    pub async fn get_movie(&self, state: &AppState, tmdb_id: i32) -> Option<CatalogMovie> {
        let root = tmdb_client::tmdb_get(
            state,
            &format!("/movie/{tmdb_id}"),
            Some("append_to_response=credits,images&include_image_language=en,null"),
            30,
        )
        .await?;
        let mut director = None;
        if let Some(Value::Array(crew)) = root.get("credits").and_then(|c| c.get("crew")) {
            for member in crew {
                if text_field(member, "job")
                    .map(|j| j.eq_ignore_ascii_case("Director"))
                    .unwrap_or(false)
                {
                    director = text_field(member, "name");
                    break;
                }
            }
        }
        Some(CatalogMovie {
            tmdb_id,
            title: text_field(&root, "title").unwrap_or_default(),
            overview: text_field(&root, "overview"),
            backdrop_path: text_field(&root, "backdrop_path"),
            poster_path: text_field(&root, "poster_path"),
            vote_average: root
                .get("vote_average")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            release_date: text_field(&root, "release_date"),
            runtime: int_value(root.get("runtime")).unwrap_or(0) as i32,
            genres: names(root.get("genres")),
            director,
            logo_path: best_logo_path(root.get("images")),
        })
    }

    pub async fn get_season(
        &self,
        state: &AppState,
        tmdb_id: i32,
        season_number: i32,
    ) -> Option<CatalogSeason> {
        let now = now_ms();
        let row = match season_cache_repo::find_row(
            &state.video_db,
            tmdb_id as i64,
            season_number as i64,
        )
        .await
        {
            Ok(row) => row,
            Err(e) => {
                warn!(
                    "[SeasonCache] lookup failed for tmdb {} S{}: {}",
                    tmdb_id, season_number, e
                );
                None
            }
        };
        let cached_valid = row
            .as_ref()
            .map(|r| {
                let has_payload = r
                    .payload_json
                    .as_deref()
                    .map(|p| !p.trim().is_empty())
                    .unwrap_or(false);
                let next_ok = r.manual_complete
                    || r.next_check_at
                        .as_deref()
                        .and_then(parse_rfc3339_ms)
                        .map(|t| t > now)
                        .unwrap_or(false);
                has_payload && next_ok
            })
            .unwrap_or(false);
        if cached_valid {
            return row.as_ref().map(Self::from_row);
        }
        let root = tmdb_client::tmdb_get(
            state,
            &format!("/tv/{tmdb_id}/season/{season_number}"),
            None,
            30,
        )
        .await;
        let Some(root) = root else {
            return row.as_ref().map(Self::from_row);
        };

        let today = chrono::Local::now().date_naive();
        let mut episodes: Vec<CatalogEpisode> = Vec::new();
        let mut last_air_date: Option<String> = None;
        let mut next_air_date: Option<String> = None;
        let mut all_aired = true;
        if let Some(Value::Array(items)) = root.get("episodes") {
            for ep in items {
                let number = int_value(ep.get("episode_number")).unwrap_or(-1) as i32;
                if number < 0 {
                    continue;
                }
                let air_date = text_field(ep, "air_date");
                let still = text_field(ep, "still_path");
                let mut released = true;
                if let Some(air_str) = air_date.as_deref() {
                    if let Ok(air) = NaiveDate::parse_from_str(air_str, "%Y-%m-%d") {
                        released = air <= today;
                        if !released {
                            all_aired = false;
                            if next_air_date
                                .as_deref()
                                .map(|current| air_str < current)
                                .unwrap_or(true)
                            {
                                next_air_date = Some(air_str.to_string());
                            }
                        }
                        if last_air_date
                            .as_deref()
                            .map(|current| air_str > current)
                            .unwrap_or(true)
                        {
                            last_air_date = Some(air_str.to_string());
                        }
                    }
                } else {
                    all_aired = false;
                }
                episodes.push(CatalogEpisode {
                    number,
                    name: text_field(ep, "name"),
                    overview: text_field(ep, "overview"),
                    air_date,
                    still_path: still,
                    released,
                });
            }
        }
        episodes.sort_by_key(|ep| ep.number);
        let show = self.get_show(state, tmdb_id).await;
        let status = show.as_ref().map(|s| s.status.clone());
        if next_air_date.is_none()
            && let Some(show_next) = show.as_ref().and_then(|s| s.next_air_date.clone())
        {
            next_air_date = Some(show_next);
        }
        let show_finished = status
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("ended") || s.eq_ignore_ascii_case("canceled"))
            .unwrap_or(false);
        let complete = all_aired && show_finished;
        let payload = Self::to_payload(&episodes);
        let next_check_ms = compute_next_check(
            complete,
            all_aired,
            next_air_date.as_deref(),
            status.as_deref(),
            today,
        );
        let next_check_iso = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(next_check_ms)
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_else(crate::now_rfc3339);
        let fetched_at = crate::now_rfc3339();
        let record = SeasonMetadataRow {
            tmdb_id: Some(tmdb_id as i64),
            season_number: Some(season_number as i64),
            payload_json: Some(payload),
            episode_count: Some(episodes.len() as i64),
            last_air_date: last_air_date.clone(),
            next_air_date: next_air_date.clone(),
            show_status: status.clone(),
            fetched_at: Some(fetched_at),
            next_check_at: Some(next_check_iso),
            complete,
            manual_complete: false,
            ..SeasonMetadataRow::default()
        };
        if let Err(e) = season_cache_repo::upsert_row(&state.video_db, &record).await {
            warn!(
                "[SeasonCache] persist failed for tmdb {} S{}: {}",
                tmdb_id, season_number, e
            );
        }
        Some(CatalogSeason {
            tmdb_id,
            season_number,
            episode_count: episodes.len() as i32,
            episodes,
            status,
            next_air_date,
            last_air_date,
            complete,
        })
    }

    pub async fn search(&self, state: &AppState, query: Option<&str>) -> Vec<SearchResult> {
        let q = query.unwrap_or("").trim();
        if q.chars().count() < 2 {
            return Vec::new();
        }
        let key = q.to_lowercase();
        let now = now_ms();
        {
            let cache = self.search_lock();
            if let Some(cached) = cache.get(&key)
                && now < cached.expires_at
            {
                return cached.results.clone();
            }
        }
        let query_param = format!(
            "query={}&include_adult=false&page=1",
            encode_query_component(q)
        );
        let root = tmdb_client::tmdb_get(state, "/search/multi", Some(&query_param), 30).await;
        let mut results: Vec<SearchResult> = Vec::new();
        if let Some(root) = root
            && let Some(Value::Array(items)) = root.get("results")
        {
            for node in items {
                let media_type = text_field(node, "media_type").unwrap_or_default();
                if media_type != "movie" && media_type != "tv" {
                    continue;
                }
                let id = int_value(node.get("id")).unwrap_or(-1) as i32;
                if id <= 0 {
                    continue;
                }
                let movie = media_type == "movie";
                let title = text_field(node, if movie { "title" } else { "name" });
                let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                let date = text_field(
                    node,
                    if movie {
                        "release_date"
                    } else {
                        "first_air_date"
                    },
                );
                let year = date.and_then(|d| {
                    if d.chars().count() >= 4 {
                        d.chars().take(4).collect::<String>().parse::<i32>().ok()
                    } else {
                        None
                    }
                });
                let poster_path = text_field(node, "poster_path");
                let poster_url = poster_path
                    .filter(|p| p.starts_with('/'))
                    .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"));
                let in_library = if movie {
                    match video_repo::exists_movie_with_tmdb_id(&state.video_db, &id.to_string())
                        .await
                    {
                        Ok(v) => v,
                        Err(e) => {
                            debug!("Search: library lookup failed for movie {}: {}", id, e);
                            false
                        }
                    }
                } else {
                    match video_repo::exists_series_with_tmdb_id(&state.video_db, id as i64).await {
                        Ok(v) => v,
                        Err(e) => {
                            debug!("Search: library lookup failed for series {}: {}", id, e);
                            false
                        }
                    }
                };
                results.push(SearchResult {
                    tmdb_id: id,
                    title,
                    year,
                    media_type,
                    poster_url,
                    overview: text_field(node, "overview"),
                    in_library,
                    token: id.to_string(),
                });
            }
        }
        {
            let mut cache = self.search_lock();
            cache.insert(
                key,
                CachedSearch {
                    results: results.clone(),
                    expires_at: now + SEARCH_TTL_MS,
                },
            );
            if cache.len() > SEARCH_CACHE_MAX {
                cache.retain(|_, entry| now < entry.expires_at);
            }
        }
        results
    }

    /// Re-fetch a bounded number of seasons whose nextCheckAt has passed.
    pub async fn refresh_due(&self, state: &AppState, limit: i64) -> i32 {
        if self.refresh_running.swap(true, Ordering::SeqCst) {
            return 0;
        }
        let result = async {
            let now_iso = crate::now_rfc3339();
            let due = season_cache_repo::due_rows(&state.video_db, &now_iso, limit.max(1)).await?;
            let mut refreshed = 0i32;
            for row in due {
                let tmdb_id = row.tmdb_id.unwrap_or(0) as i32;
                let season = row.season_number.unwrap_or(0) as i32;
                let _ = self.get_season(state, tmdb_id, season).await;
                refreshed += 1;
            }
            Ok::<i32, sqlx::Error>(refreshed)
        }
        .await;
        self.refresh_running.store(false, Ordering::SeqCst);
        match result {
            Ok(n) => n,
            Err(e) => {
                warn!("[SeasonCache] refresh failed: {}", e);
                0
            }
        }
    }

    /// Drop a season (or a whole show's seasons) so the next view re-fetches.
    pub async fn invalidate(&self, state: &AppState, tmdb_id: i32, season_number: Option<i32>) {
        self.show_lock().remove(&tmdb_id);
        if let Err(e) = season_cache_repo::delete_rows(
            &state.video_db,
            tmdb_id as i64,
            season_number.map(i64::from),
        )
        .await
        {
            warn!(
                "[SeasonCache] invalidate failed for tmdb {}: {}",
                tmdb_id, e
            );
        }
    }

    fn from_row(row: &SeasonMetadataRow) -> CatalogSeason {
        let mut episodes: Vec<CatalogEpisode> = Vec::new();
        if let Some(payload) = row.payload_json.as_deref().filter(|p| !p.trim().is_empty()) {
            match serde_json::from_str::<Value>(payload) {
                Ok(Value::Array(items)) => {
                    for node in items {
                        let number = int_value(node.get("number")).unwrap_or(0) as i32;
                        episodes.push(CatalogEpisode {
                            number,
                            name: text_field(&node, "name"),
                            overview: text_field(&node, "overview"),
                            air_date: text_field(&node, "airDate"),
                            still_path: text_field(&node, "stillPath"),
                            released: node
                                .get("released")
                                .and_then(Value::as_bool)
                                .unwrap_or(true),
                        });
                    }
                }
                Ok(_) => {
                    warn!(
                        "[SeasonCache] could not parse payload for tmdb {} S{}: expected an array",
                        row.tmdb_id.unwrap_or(0),
                        row.season_number.unwrap_or(0)
                    );
                }
                Err(e) => {
                    warn!(
                        "[SeasonCache] could not parse payload for tmdb {} S{}: {}",
                        row.tmdb_id.unwrap_or(0),
                        row.season_number.unwrap_or(0),
                        e
                    );
                }
            }
        }
        CatalogSeason {
            tmdb_id: row.tmdb_id.unwrap_or(0) as i32,
            season_number: row.season_number.unwrap_or(0) as i32,
            episode_count: row
                .episode_count
                .map(|v| v as i32)
                .unwrap_or(episodes.len() as i32),
            episodes,
            status: row.show_status.clone(),
            next_air_date: row.next_air_date.clone(),
            last_air_date: row.last_air_date.clone(),
            complete: row.complete,
        }
    }

    fn to_payload(episodes: &[CatalogEpisode]) -> String {
        let list: Vec<Value> = episodes
            .iter()
            .map(|ep| {
                let mut map = Map::new();
                map.insert("number".to_string(), json!(ep.number));
                map.insert("name".to_string(), json!(ep.name));
                map.insert("overview".to_string(), json!(ep.overview));
                map.insert("airDate".to_string(), json!(ep.air_date));
                map.insert("stillPath".to_string(), json!(ep.still_path));
                map.insert("released".to_string(), json!(ep.released));
                Value::Object(map)
            })
            .collect();
        match serde_json::to_string(&list) {
            Ok(s) => s,
            Err(e) => {
                warn!("[SeasonCache] could not serialize season payload: {}", e);
                "[]".to_string()
            }
        }
    }
}

/// Helper used by external season UI: parse the first 4 digits of an ISO date.
pub fn year_of(iso_date: Option<&str>) -> Option<i32> {
    let date = iso_date?;
    if date.chars().count() < 4 {
        return None;
    }
    date.chars().take(4).collect::<String>().parse::<i32>().ok()
}

/// `dd/MM/yyyy` from an ISO date; invalid dates are returned unchanged.
pub fn format_air_date(iso_date: Option<&str>) -> Option<String> {
    let iso = iso_date?;
    if iso.trim().is_empty() {
        return None;
    }
    match NaiveDate::parse_from_str(iso, "%Y-%m-%d") {
        Ok(date) => Some(format!(
            "{:02}/{:02}/{:04}",
            date.day(),
            date.month(),
            date.year()
        )),
        Err(_) => Some(iso.to_string()),
    }
}

/// Only ever expose a TMDb image URL, never an arbitrary path from the payload.
pub fn tmdb_image_url(path: Option<&str>, size: &str) -> Option<String> {
    let path = path?;
    if !path.starts_with('/') {
        return None;
    }
    Some(format!("https://image.tmdb.org/t/p/{size}{path}"))
}

pub fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Process-wide cache accessor used by link metadata lookups.
pub type LinkMetaCache = HashMap<String, (Option<Value>, i64)>;

pub static LINK_META_CACHE: OnceLock<Mutex<LinkMetaCache>> = OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_selection_prefers_english_then_neutral() {
        let images = json!({
            "logos": [
                {"iso_639_1": "fr", "file_path": "/fr.png", "vote_average": 9.0},
                {"iso_639_1": null, "file_path": "/neutral.png", "vote_average": 5.0},
                {"iso_639_1": "en", "file_path": "/en.png", "vote_average": 5.5},
                {"iso_639_1": "en", "file_path": "bad.png", "vote_average": 9.0}
            ]
        });
        assert_eq!(best_logo_path(Some(&images)).as_deref(), Some("/en.png"));
        let no_logos = json!({"logos": []});
        assert_eq!(best_logo_path(Some(&no_logos)), None);
        assert_eq!(best_logo_path(None), None);
    }

    #[test]
    fn date_helpers_match_java_formatting() {
        assert_eq!(
            format_air_date(Some("2020-05-01")).as_deref(),
            Some("01/05/2020")
        );
        assert_eq!(
            format_air_date(Some("bad-date")).as_deref(),
            Some("bad-date")
        );
        assert_eq!(format_air_date(Some("  ")), None);
        assert_eq!(format_air_date(None), None);
        assert_eq!(year_of(Some("2019-03-04")), Some(2019));
        assert_eq!(year_of(Some("bad-date")), None);
        assert_eq!(year_of(Some("20")), None);
        assert_eq!(year_of(None), None);
        assert_eq!(
            tmdb_image_url(Some("/a.jpg"), "w500").as_deref(),
            Some("https://image.tmdb.org/t/p/w500/a.jpg")
        );
        assert_eq!(tmdb_image_url(Some("not/slash"), "w500"), None);
        assert_eq!(round1(8.26), 8.3);
        assert_eq!(round1(7.25), 7.3);
    }

    #[test]
    fn next_check_rules() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let now = now_ms();
        let complete = compute_next_check(true, true, Some("2030-01-01"), Some("Ended"), today);
        assert!(complete >= now + 89 * DAY_MS && complete <= now + 91 * DAY_MS);
        let next_day =
            compute_next_check(false, false, Some("2030-02-02"), Some("Returning"), today);
        assert_eq!(
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(next_day)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "2030-02-03T00:00:00.000Z"
        );
        let airing = compute_next_check(false, false, None, Some("Returning"), today);
        assert!(airing >= now + 11 * HOUR_MS && airing <= now + 13 * HOUR_MS);
        let returning = compute_next_check(false, true, None, Some("Returning Series"), today);
        assert!(returning >= now + 6 * DAY_MS && returning <= now + 8 * DAY_MS);
        let other = compute_next_check(false, true, None, Some("Planned"), today);
        assert!(other >= now + 2 * DAY_MS && other <= now + 4 * DAY_MS);
    }
}
