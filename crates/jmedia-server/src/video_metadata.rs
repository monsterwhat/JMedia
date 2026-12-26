//! Video metadata enrichment (port of the enrichment, text-metadata, genre-only,
//! release-date-only and persistence halves of `Services/VideoMetadataService.java`).
//!
//! Every public entry point loads a detached snapshot, performs all provider I/O
//! without holding a database lock, then flushes through short repository updates.
//! Provider failures degrade gracefully; only malformed TMDb JSON aborts a full
//! enrichment pass (marking the video `FAILED`, matching the Java exception path).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use jmedia_db::settings_repo::{self, SettingsRow};
use jmedia_db::video_repo::{self, SeriesFields, SeriesRow, VideoRow};
use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::enrichment_negative;
use crate::tmdb_client;

pub const ENRICHMENT_STATUS_NOT_ATTEMPTED: &str = "NOT_ATTEMPTED";
pub const ENRICHMENT_STATUS_ENRICHED: &str = "ENRICHED";
pub const ENRICHMENT_STATUS_NOT_FOUND: &str = "NOT_FOUND";
pub const ENRICHMENT_STATUS_FAILED: &str = "FAILED";

const INTRODB_NO_DATA_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const SERIES_RETRY_COOLDOWN_MINUTES: i64 = 30;

static INTRODB_NO_DATA_CACHE: LazyLock<Mutex<HashMap<i64, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ENRICHING_VIDEOS: LazyLock<Mutex<HashSet<i64>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static SERIES_IMDB_ID_CACHE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SERIES_ENRICHMENT_ATTEMPTS: LazyLock<Mutex<HashMap<i64, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesEnrichmentResult {
    Success,
    NoMatch,
    AlreadyComplete,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Copy)]
pub struct ProviderSettings {
    pub tmdb_enabled: bool,
    pub omdb_enabled: bool,
    pub imdb_dev_enabled: bool,
    pub tvmaze_enabled: bool,
    pub intro_db_enabled: bool,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            tmdb_enabled: true,
            omdb_enabled: true,
            imdb_dev_enabled: true,
            tvmaze_enabled: true,
            intro_db_enabled: true,
        }
    }
}

impl ProviderSettings {
    fn from_row(s: &SettingsRow) -> Self {
        Self {
            tmdb_enabled: s.tmdb_enabled.unwrap_or(true),
            omdb_enabled: s.omdb_enabled.unwrap_or(true),
            imdb_dev_enabled: s.imdb_dev_enabled.unwrap_or(true),
            tvmaze_enabled: s.tvmaze_enabled.unwrap_or(true),
            intro_db_enabled: s.intro_db_enabled.unwrap_or(true),
        }
    }
}

pub(crate) async fn provider_settings(state: &AppState) -> ProviderSettings {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(row) => ProviderSettings::from_row(&row),
        Err(e) => {
            warn!(
                "VideoMetadataService: could not load settings, using defaults: {}",
                e
            );
            ProviderSettings::default()
        }
    }
}

async fn omdb_api_key(state: &AppState) -> Option<String> {
    if let Ok(row) = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
        && let Some(key) = row.omdb_api_key.filter(|k| !k.trim().is_empty())
    {
        return Some(key);
    }
    std::env::var("OMDB_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
}

pub(crate) fn omdb_api_base() -> String {
    std::env::var("OMDB_API_BASE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://www.omdbapi.com".to_string())
}

pub(crate) fn tvmaze_api_base() -> String {
    std::env::var("TVMAZE_API_BASE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.tvmaze.com".to_string())
}

pub(crate) fn imdb_dev_api_base() -> String {
    std::env::var("IMDB_DEV_API_BASE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.imdbapi.dev".to_string())
}

// ---------------------------------------------------------------- value helpers (Jackson asText/asInt semantics)

pub(crate) fn jtext(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => Some("null".to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(_) | Value::Object(_) => Some(String::new()),
    }
}

/// Jackson `asText(null)`: null/missing -> None, everything else like `asText()`.
pub(crate) fn jtext_or_null(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        other => jtext(Some(other)),
    }
}

pub(crate) fn jint(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

pub(crate) fn jdouble(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub(crate) fn has_key(node: &Value, key: &str) -> bool {
    node.get(key).is_some()
}

pub(crate) fn has_non_null(node: &Value, key: &str) -> bool {
    node.get(key).map(|v| !v.is_null()).unwrap_or(false)
}

pub(crate) fn blank_str(value: Option<&str>) -> bool {
    value.map(|s| s.trim().is_empty()).unwrap_or(true)
}

pub(crate) fn blank_opt(value: &Option<String>) -> bool {
    blank_str(value.as_deref())
}

pub(crate) fn non_blank_opt(value: &Option<String>) -> bool {
    !blank_opt(value)
}

fn fmt_opt<T: std::fmt::Display>(value: &Option<T>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "null".to_string(),
    }
}

pub(crate) fn second_four(date: &str) -> Option<i64> {
    if date.chars().count() < 4 {
        return None;
    }
    date.chars().take(4).collect::<String>().parse::<i64>().ok()
}

// ---------------------------------------------------------------- JSON list columns

pub(crate) fn json_list(raw: &Option<String>) -> Vec<String> {
    let Some(text) = raw.as_deref().filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn set_json_list(field: &mut Option<String>, values: &[String]) {
    match serde_json::to_string(values) {
        Ok(s) => *field = Some(s),
        Err(e) => {
            warn!("VideoMetadataService: could not serialize list: {}", e);
            *field = Some("[]".to_string());
        }
    }
}

fn list_is_empty(field: &Option<String>) -> bool {
    json_list(field).is_empty()
}

fn ensure_list(field: &mut Option<String>) {
    if field.is_none() {
        *field = Some("[]".to_string());
    }
}

fn push_unique(field: &mut Option<String>, value: &str) {
    ensure_list(field);
    let mut list = json_list(field);
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_string());
        set_json_list(field, &list);
    }
}

fn list_contains(field: &Option<String>, value: &str) -> bool {
    json_list(field).iter().any(|existing| existing == value)
}

// ---------------------------------------------------------------- HTTP helpers

pub(crate) fn auth_headers(api_key: &str) -> Vec<(String, String)> {
    if tmdb_client::is_bearer_token(api_key) {
        vec![("Authorization".to_string(), format!("Bearer {api_key}"))]
    } else {
        Vec::new()
    }
}

pub(crate) fn tmdb_url_for(api_key: &str, bearer: bool, path: &str, query: Option<&str>) -> String {
    tmdb_client::tmdb_url(&tmdb_client::api_base(), path, query, api_key, bearer)
}

pub(crate) async fn fetch_meta(
    url: &str,
    headers: &[(String, String)],
) -> Result<Option<Value>, String> {
    tmdb_client::fetch_json(url, headers, 30).await
}

fn neg_key(url: &str) -> Option<String> {
    enrichment_negative::key_for_url(Some(url))
}

// ---------------------------------------------------------------- public pure predicates

pub fn is_video_enriched(video: &VideoRow) -> bool {
    if video.tmdb_id.is_none() {
        return false;
    }
    if video.poster_path.is_none()
        || video.backdrop_path.is_none()
        || video.logo_path.is_none()
        || video.hero_path.is_none()
    {
        return false;
    }
    if video.is_episode() && video.still_path.is_none() {
        return false;
    }
    true
}

pub fn is_fully_enriched(video: &VideoRow) -> bool {
    if blank_opt(&video.tmdb_id) {
        return false;
    }
    if video.poster_path.is_none()
        || video.backdrop_path.is_none()
        || video.logo_path.is_none()
        || video.hero_path.is_none()
    {
        return false;
    }
    if video.is_episode() && video.still_path.is_none() {
        return false;
    }
    if list_is_empty(&video.genres_json) {
        return false;
    }
    if blank_opt(&video.overview) {
        return false;
    }
    if video.release_year.is_none() {
        return false;
    }
    if video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("movie"))
        .unwrap_or(false)
    {
        if list_is_empty(&video.directors_json) {
            return false;
        }
        if list_is_empty(&video.cast_json) {
            return false;
        }
        if list_is_empty(&video.production_companies_json) {
            return false;
        }
        if blank_opt(&video.production_countries) {
            return false;
        }
    }
    if video.is_episode() && blank_opt(&video.original_language) {
        return false;
    }
    true
}

pub fn needs_enrichment(video: &VideoRow) -> bool {
    if !video.is_active || video.title_manually_edited {
        return false;
    }
    let status = video.enrichment_status.as_deref().unwrap_or("");
    if status == ENRICHMENT_STATUS_NOT_FOUND {
        return false;
    }
    if status == ENRICHMENT_STATUS_ENRICHED {
        if video.is_episode() && blank_opt(&video.show_imdb_id) {
            return true;
        }
        if video
            .video_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("movie"))
            .unwrap_or(false)
            && blank_opt(&video.imdb_id)
        {
            return true;
        }
        return false;
    }
    true
}

pub fn needs_category_enrichment(video: &VideoRow, series: Option<&SeriesRow>) -> bool {
    if !video.is_active {
        return false;
    }
    if list_is_empty(&video.genres_json) {
        return true;
    }
    if video.is_episode()
        && let Some(series) = series
        && list_is_empty(&series.genres_json)
    {
        return true;
    }
    false
}

pub fn needs_release_date_enrichment(video: &VideoRow) -> bool {
    if !video.is_active {
        return false;
    }
    if !video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("movie"))
        .unwrap_or(false)
    {
        return false;
    }
    if blank_opt(&video.tmdb_id) {
        return false;
    }
    blank_opt(&video.release_date)
}

// ---------------------------------------------------------------- intro no-data cache

pub fn is_intro_data_no_data_cached(video_id: Option<i64>) -> bool {
    let Some(video_id) = video_id else {
        return false;
    };
    let mut cache = match INTRODB_NO_DATA_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: intro no-data cache poisoned; recovering");
            poisoned.into_inner()
        }
    };
    let now = now_ms();
    match cache.get(&video_id).copied() {
        Some(expiry) if now < expiry => true,
        Some(_) => {
            cache.remove(&video_id);
            false
        }
        None => false,
    }
}

pub fn evict_no_data_cache(video_id: Option<i64>) {
    let Some(video_id) = video_id else {
        return;
    };
    let mut cache = match INTRODB_NO_DATA_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: intro no-data cache poisoned; recovering");
            poisoned.into_inner()
        }
    };
    cache.remove(&video_id);
}

fn intro_remember_no_data(video_id: i64) {
    let mut cache = match INTRODB_NO_DATA_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: intro no-data cache poisoned; recovering");
            poisoned.into_inner()
        }
    };
    cache.insert(video_id, now_ms() + INTRODB_NO_DATA_TTL_MS);
}

fn intro_clear_no_data(video_id: i64) {
    let mut cache = match INTRODB_NO_DATA_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: intro no-data cache poisoned; recovering");
            poisoned.into_inner()
        }
    };
    cache.remove(&video_id);
}

// ---------------------------------------------------------------- season episode counts

pub fn accumulate_season_episode_counts(episodes: Option<&Value>) -> BTreeMap<i64, i64> {
    let mut counts: BTreeMap<i64, i64> = BTreeMap::new();
    let Some(Value::Array(items)) = episodes else {
        return counts;
    };
    for ep in items {
        if !ep.is_object() {
            continue;
        }
        let season = match ep.get("season") {
            None => -1,
            Some(Value::Number(n)) => n.as_i64().unwrap_or(-1),
            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(-1),
            _ => -1,
        };
        let ep_num = match ep.get("episodeNumber") {
            None => -1,
            Some(Value::Number(n)) => n.as_i64().unwrap_or(-1),
            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(-1),
            _ => -1,
        };
        if season <= 0 || ep_num <= 0 {
            continue;
        }
        let entry = counts.entry(season).or_insert(ep_num);
        if ep_num > *entry {
            *entry = ep_num;
        }
    }
    counts
}

pub fn to_season_episode_counts_json(counts: &BTreeMap<i64, i64>) -> Option<String> {
    if counts.is_empty() {
        return None;
    }
    match serde_json::to_string(counts) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("[SeasonLengths] Failed to serialize season counts: {}", e);
            None
        }
    }
}

pub fn parse_season_episode_counts_json(json: Option<&str>) -> Option<BTreeMap<i64, i64>> {
    let json = json.filter(|s| !s.trim().is_empty())?;
    let root: Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            warn!("[SeasonLengths] Failed to parse season counts JSON: {}", e);
            return None;
        }
    };
    let obj = root.as_object()?;
    let mut counts: BTreeMap<i64, i64> = BTreeMap::new();
    for (key, value) in obj {
        let Ok(season) = key.trim().parse::<i64>() else {
            continue;
        };
        let count = match value {
            Value::Number(n) => n.as_i64().unwrap_or(-1),
            Value::String(s) => s.trim().parse::<i64>().unwrap_or(-1),
            _ => -1,
        };
        if season > 0 && count > 0 {
            counts.insert(season, count);
        }
    }
    if counts.is_empty() {
        None
    } else {
        Some(counts)
    }
}

// ---------------------------------------------------------------- snapshots + persistence

pub async fn load_video_for_enrichment(
    state: &AppState,
    video_id: i64,
) -> Option<(VideoRow, Option<SeriesRow>)> {
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(v) => v?,
        Err(e) => {
            warn!(
                "VideoMetadataService: could not load video {} for enrichment: {}",
                video_id, e
            );
            return None;
        }
    };
    let series = match video.series_id {
        Some(series_id) => match video_repo::find_series(&state.video_db, series_id).await {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "VideoMetadataService: could not load series {} for video {}: {}",
                    series_id, video_id, e
                );
                None
            }
        },
        None => None,
    };
    Some((video, series))
}

pub async fn load_series_for_enrichment(state: &AppState, series_id: i64) -> Option<SeriesRow> {
    match video_repo::find_series(&state.video_db, series_id).await {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "VideoMetadataService: could not load series {} for enrichment: {}",
                series_id, e
            );
            None
        }
    }
}

pub async fn persist_enriched_video(
    state: &AppState,
    video: &VideoRow,
    series: Option<&SeriesRow>,
) -> Result<(), String> {
    video_repo::update_video(&state.video_db, video)
        .await
        .map_err(|e| format!("video update failed: {e}"))?;
    if let Some(series) = series {
        let fields = SeriesFields::from_row(series);
        video_repo::update_series_fields(&state.video_db, series.id, &fields)
            .await
            .map_err(|e| format!("series update failed: {e}"))?;
        video_repo::update_series_season_episode_counts(
            &state.video_db,
            series.id,
            series.season_episode_counts.as_deref(),
        )
        .await
        .map_err(|e| format!("series season counts update failed: {e}"))?;
    }
    Ok(())
}

pub async fn persist_enriched_series(state: &AppState, series: &SeriesRow) -> Result<(), String> {
    let fields = SeriesFields::from_row(series);
    video_repo::update_series_fields(&state.video_db, series.id, &fields)
        .await
        .map_err(|e| format!("series update failed: {e}"))?;
    Ok(())
}

pub async fn persist_enrichment_status(state: &AppState, video_id: i64, status: &str) {
    if let Err(e) = sqlx::query("UPDATE video SET enrichment_status = ?2 WHERE id = ?1")
        .bind(video_id)
        .bind(status)
        .execute(&state.video_db)
        .await
    {
        warn!(
            "Failed to persist {} enrichment status for video {}: {}",
            status, video_id, e
        );
    }
}

fn is_id_changed_str(incoming: Option<&str>, stored: Option<&str>) -> bool {
    let Some(incoming) = incoming.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let incoming = incoming.trim();
    match stored.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(stored) => incoming != stored,
    }
}

fn is_id_changed_num(incoming: Option<i64>, stored: Option<&str>) -> bool {
    let Some(incoming) = incoming else {
        return false;
    };
    let incoming = incoming.to_string();
    match stored.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(stored) => incoming != stored,
    }
}

/// `VideoService.updateSeriesMetadata`: propagate poster/backdrop/external ids onto
/// every active episode of a series, clearing stale API-derived text and intro
/// markers when an id changes.
pub async fn update_series_metadata(
    state: &AppState,
    series_title: Option<&str>,
    poster_path: Option<&str>,
    backdrop_path: Option<&str>,
    show_imdb_id: Option<&str>,
    tvdb_id: Option<i64>,
    tmdb_id: Option<i64>,
) -> usize {
    let Some(series_title) = series_title else {
        return 0;
    };
    let videos = match video_repo::find_episodes_for_series(&state.video_db, series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Failed to load episodes for series '{}': {}",
                series_title, e
            );
            return 0;
        }
    };
    let videos_count = videos.len();
    let mut any_id_changed = false;
    for mut v in videos {
        let show_changed = is_id_changed_str(show_imdb_id, v.show_imdb_id.as_deref());
        let tvdb_changed = is_id_changed_num(tvdb_id, v.tvdb_id.as_deref());
        let tmdb_changed = is_id_changed_num(tmdb_id, v.tmdb_id.as_deref());
        if show_changed || tvdb_changed || tmdb_changed {
            any_id_changed = true;
            let old_show = v.show_imdb_id.clone();
            let old_tvdb = v.tvdb_id.clone();
            let old_tmdb = v.tmdb_id.clone();
            let new_show = if show_changed {
                show_imdb_id
                    .map(|s| s.trim().to_string())
                    .or(old_show.clone())
            } else {
                old_show.clone()
            };
            let new_tvdb = if tvdb_changed {
                tvdb_id.map(|v| v.to_string())
            } else {
                old_tvdb.clone()
            };
            let new_tmdb = if tmdb_changed {
                tmdb_id.map(|v| v.to_string())
            } else {
                old_tmdb.clone()
            };
            info!(
                "Clearing intro/outro/recap markers for video {} (series='{}' S{}E{}) due to ID change: showImdbId '{}'->'{}', tvdbId '{}'->'{}', tmdbId '{}'->'{}'",
                v.id,
                series_title,
                fmt_opt(&v.season_number),
                fmt_opt(&v.episode_number),
                fmt_opt(&old_show),
                fmt_opt(&new_show),
                fmt_opt(&old_tvdb),
                fmt_opt(&new_tvdb),
                fmt_opt(&old_tmdb),
                fmt_opt(&new_tmdb)
            );
            v.intro_start = None;
            v.intro_end = None;
            v.outro_start = None;
            v.outro_end = None;
            v.recap_start = None;
            v.recap_end = None;
            info!(
                "Clearing API-derived text for video {} (series='{}' S{}E{}) due to ID change: episodeTitle, overview{}",
                v.id,
                series_title,
                fmt_opt(&v.season_number),
                fmt_opt(&v.episode_number),
                if v.title_manually_edited {
                    ""
                } else {
                    ", title"
                }
            );
            v.episode_title = None;
            v.overview = None;
            if !v.title_manually_edited {
                v.title = None;
            }
            evict_no_data_cache(Some(v.id));
            enrichment_negative::evict_containing(old_tmdb.as_deref());
            enrichment_negative::evict_containing(new_tmdb.as_deref());
            enrichment_negative::evict_containing(old_show.as_deref());
            enrichment_negative::evict_containing(new_show.as_deref());
        }
        if let Some(poster) = poster_path.filter(|p| !p.trim().is_empty()) {
            v.poster_path = Some(poster.to_string());
        }
        if let Some(backdrop) = backdrop_path.filter(|p| !p.trim().is_empty()) {
            v.backdrop_path = Some(backdrop.to_string());
        }
        if let Some(show) = show_imdb_id.filter(|s| !s.trim().is_empty()) {
            v.show_imdb_id = Some(show.to_string());
        }
        if let Some(id) = tvdb_id {
            v.tvdb_id = Some(id.to_string());
        }
        if let Some(id) = tmdb_id {
            v.tmdb_id = Some(id.to_string());
        }
        v.date_modified = Some(jmedia_db::music_repo::now_local_iso());
        if let Err(e) = video_repo::update_video(&state.video_db, &v).await {
            error!(
                "Failed to update video {} for series metadata '{}': {}",
                v.id, series_title, e
            );
        }
    }
    if any_id_changed {
        match video_repo::find_series_by_title(&state.video_db, series_title).await {
            Ok(Some(mut series)) if series.overview.is_some() => {
                info!(
                    "Clearing API-derived series overview for '{}' due to ID change",
                    series_title
                );
                series.overview = None;
                let fields = SeriesFields::from_row(&series);
                if let Err(e) =
                    video_repo::update_series_fields(&state.video_db, series.id, &fields).await
                {
                    error!(
                        "Failed to clear series overview for '{}': {}",
                        series_title, e
                    );
                }
            }
            Ok(_) => {}
            Err(e) => {
                error!(
                    "Failed to clear series overview for '{}': {}",
                    series_title, e
                );
            }
        }
    }
    if let Some(id) = tvdb_id {
        match video_repo::find_series_by_title(&state.video_db, series_title).await {
            Ok(Some(mut series)) => {
                series.tvdb_id = Some(id);
                let fields = SeriesFields::from_row(&series);
                match video_repo::update_series_fields(&state.video_db, series.id, &fields).await {
                    Ok(_) => info!("Updated Series.tvdbId for '{}' to {}", series_title, id),
                    Err(e) => error!(
                        "Failed to update Series.tvdbId for '{}': {}",
                        series_title, e
                    ),
                }
            }
            Ok(None) => {}
            Err(e) => error!(
                "Failed to update Series.tvdbId for '{}': {}",
                series_title, e
            ),
        }
    }
    if let Some(id) = tmdb_id {
        match video_repo::find_series_by_title(&state.video_db, series_title).await {
            Ok(Some(mut series)) => {
                series.tmdb_id = Some(id);
                let fields = SeriesFields::from_row(&series);
                match video_repo::update_series_fields(&state.video_db, series.id, &fields).await {
                    Ok(_) => info!("Updated Series.tmdbId for '{}' to {}", series_title, id),
                    Err(e) => error!(
                        "Failed to update Series.tmdbId for '{}': {}",
                        series_title, e
                    ),
                }
            }
            Ok(None) => {}
            Err(e) => error!(
                "Failed to update Series.tmdbId for '{}': {}",
                series_title, e
            ),
        }
    }
    info!(
        "Updated series metadata for '{}' ({} videos)",
        series_title, videos_count
    );
    videos_count
}

// ---------------------------------------------------------------- find series IMDb id

async fn find_series_imdb_id(state: &AppState, video: &VideoRow) -> Option<String> {
    let search_title = if video.is_episode() {
        video.series_title.clone()
    } else {
        video.title.clone()
    };
    let search_title = search_title.filter(|s| !s.trim().is_empty())?;
    {
        let cache = match SERIES_IMDB_ID_CACHE.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("VideoMetadataService: series IMDb cache poisoned; recovering");
                poisoned.into_inner()
            }
        };
        if let Some(hit) = cache.get(&search_title) {
            return Some(hit.clone());
        }
    }
    let settings = provider_settings(state).await;
    if settings.imdb_dev_enabled {
        let outcome: Result<Option<String>, String> = async {
            let encoded = crate::external_video_api::encode_query_component(&search_title);
            let search_url = format!(
                "{}/search/titles?query={}",
                imdb_dev_api_base(),
                encoded
            );
            let search_root = fetch_meta(&search_url, &[]).await?;
            if let Some(root) = search_root
                && let Some(titles) = root.get("titles").and_then(Value::as_array)
            {
                for res in titles {
                    let kind = jtext(res.get("type")).unwrap_or_default();
                    if video.is_episode() && !kind.to_lowercase().contains("tv") {
                        continue;
                    }
                    let id = jtext(res.get("id")).unwrap_or_default();
                    if !id.trim().is_empty() {
                        info!("Matched series ID via IMDb Dev API: {} -> {}", search_title, id);
                        {
                            let mut cache = match SERIES_IMDB_ID_CACHE.lock() {
                                Ok(g) => g,
                                Err(poisoned) => {
                                    warn!("VideoMetadataService: series IMDb cache poisoned; recovering");
                                    poisoned.into_inner()
                                }
                            };
                            cache.insert(search_title.clone(), id.clone());
                        }
                        if video.is_episode() {
                            update_series_metadata(
                                state,
                                video.series_title.as_deref(),
                                None,
                                None,
                                Some(&id),
                                None,
                                None,
                            )
                            .await;
                        }
                        return Ok(Some(id));
                    }
                }
            }
            Ok(None)
        }
        .await;
        match outcome {
            Ok(Some(id)) => return Some(id),
            Ok(None) => {}
            Err(e) => warn!("Failed to find series IMDb ID: {}", e),
        }
    }
    // Final fallback: check the older API service if the new one failed.
    if let Some(fallback_id) = crate::imdb_api::find_show_imdb_id(&search_title).await {
        {
            let mut cache = match SERIES_IMDB_ID_CACHE.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("VideoMetadataService: series IMDb cache poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            cache.insert(search_title.clone(), fallback_id.clone());
        }
        return Some(fallback_id);
    }
    // Final fallback: resolve via TMDB external_ids.
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if !tmdb_key.trim().is_empty() {
        let outcome: Result<Option<String>, String> = async {
            let mut show_tmdb_id: Option<String> = None;
            match video_repo::find_series_by_title_case_insensitive(&state.video_db, &search_title)
                .await
            {
                Ok(Some(series)) => {
                    if let Some(id) = series.tmdb_id {
                        show_tmdb_id = Some(id.to_string());
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    debug!(
                        "TMDB external-ids fallback: series lookup failed for '{}': {}",
                        search_title, e
                    );
                }
            }
            let bearer = tmdb_client::is_bearer_token(&tmdb_key);
            let headers = auth_headers(&tmdb_key);
            if blank_str(show_tmdb_id.as_deref()) {
                let encoded = crate::external_video_api::encode_query_component(&search_title);
                let search_url = tmdb_url_for(
                    &tmdb_key,
                    bearer,
                    "/search/tv",
                    Some(&format!("query={encoded}")),
                );
                if let Some(root) = fetch_meta(&search_url, &headers).await?
                    && let Some(results) = root.get("results").and_then(Value::as_array)
                    && let Some(first) = results.first()
                {
                    show_tmdb_id = Some(jtext(first.get("id")).unwrap_or_default());
                }
            }
            if let Some(show_id) = show_tmdb_id.filter(|s| !s.trim().is_empty()) {
                let ext_url = tmdb_url_for(
                    &tmdb_key,
                    bearer,
                    &format!("/tv/{show_id}"),
                    Some("append_to_response=external_ids"),
                );
                let ext_root = fetch_meta(&ext_url, &headers).await?;
                let imdb_id = ext_root
                    .as_ref()
                    .and_then(|r| r.get("external_ids"))
                    .and_then(|e| jtext_or_null(e.get("imdb_id")));
                if let Some(imdb_id) =
                    imdb_id.filter(|id| !id.trim().is_empty() && !id.eq_ignore_ascii_case("null"))
                {
                    {
                        let mut cache = match SERIES_IMDB_ID_CACHE.lock() {
                            Ok(g) => g,
                            Err(poisoned) => {
                                warn!(
                                    "VideoMetadataService: series IMDb cache poisoned; recovering"
                                );
                                poisoned.into_inner()
                            }
                        };
                        cache.insert(search_title.clone(), imdb_id.clone());
                    }
                    if video.is_episode() {
                        update_series_metadata(
                            state,
                            video.series_title.as_deref(),
                            None,
                            None,
                            Some(&imdb_id),
                            None,
                            None,
                        )
                        .await;
                    }
                    return Ok(Some(imdb_id));
                }
            }
            Ok(None)
        }
        .await;
        match outcome {
            Ok(Some(id)) => return Some(id),
            Ok(None) => {}
            Err(e) => debug!(
                "TMDB external-ids fallback failed for '{}': {}",
                search_title, e
            ),
        }
    }
    None
}

// ---------------------------------------------------------------- IMDb Dev enrichment

fn populate_people(video: &mut VideoRow, root: &Value) {
    if list_is_empty(&video.directors_json) {
        let mut list = Vec::new();
        if let Some(Value::Array(items)) = root.get("directors") {
            for person in items {
                let name = jtext(person.get("displayName")).unwrap_or_default();
                if !name.is_empty() {
                    list.push(name);
                }
            }
        }
        set_json_list(&mut video.directors_json, &list);
    }
    if list_is_empty(&video.writers_json) {
        let mut list = Vec::new();
        if let Some(Value::Array(items)) = root.get("writers") {
            for person in items {
                let name = jtext(person.get("displayName")).unwrap_or_default();
                if !name.is_empty() {
                    list.push(name);
                }
            }
        }
        set_json_list(&mut video.writers_json, &list);
    }
    if list_is_empty(&video.cast_json) {
        let mut list = Vec::new();
        if let Some(Value::Array(items)) = root.get("stars") {
            for person in items {
                let name = jtext(person.get("displayName")).unwrap_or_default();
                if !name.is_empty() {
                    list.push(name);
                }
            }
        }
        set_json_list(&mut video.cast_json, &list);
    }
}

fn populate_imdb_dev_fields(video: &mut VideoRow, root: &Value) {
    // Rating
    if video.imdb_rating == 0.0 {
        let aggregate = root
            .get("rating")
            .map(|r| jdouble(r.get("aggregateRating")))
            .unwrap_or(0.0);
        if aggregate > 0.0 {
            video.imdb_rating = aggregate;
        }
    }
    if video.vote_count == 0 {
        video.vote_count = root
            .get("rating")
            .map(|r| jint(r.get("voteCount")))
            .unwrap_or(0);
    }
    // Metacritic
    if video.metacritic_rating.is_none() {
        let score = root
            .get("metacritic")
            .map(|m| jint(m.get("score")))
            .unwrap_or(0);
        if score > 0 {
            video.metacritic_rating = Some(score as f64);
        }
    }
    // Plot & runtime
    if let Some(plot) = jtext(root.get("plot")).filter(|_| has_key(root, "plot")) {
        let current_len = video
            .overview
            .as_deref()
            .map(|s| s.chars().count())
            .unwrap_or(0);
        if video.overview.is_none() || current_len < plot.chars().count() {
            video.overview = Some(plot);
        }
    }
    if video.runtime_mins.is_none() {
        let seconds = jint(root.get("runtimeSeconds"));
        if seconds > 0 {
            video.runtime_mins = Some(seconds / 60);
        }
    }
    // Identification
    if blank_opt(&video.mpaa_rating) {
        video.mpaa_rating = Some(jtext(root.get("contentRating")).unwrap_or_default());
    }
    // Genres
    if list_is_empty(&video.genres_json)
        && let Some(Value::Array(items)) = root.get("genres")
    {
        let list: Vec<String> = items
            .iter()
            .map(|g| jtext(Some(g)).unwrap_or_default())
            .collect();
        set_json_list(&mut video.genres_json, &list);
    }
    populate_people(video, root);
}

async fn fetch_imdb_akas(video: &mut VideoRow, imdb_id: &str) {
    let url = format!("{}/titles/{imdb_id}/akas", imdb_dev_api_base());
    match fetch_meta(&url, &[]).await {
        Ok(Some(root)) => {
            if let Some(Value::Array(items)) = root.get("akas") {
                ensure_list(&mut video.akas_json);
                for aka in items {
                    let text = jtext(aka.get("text")).unwrap_or_default();
                    if !text.is_empty() && !list_contains(&video.akas_json, &text) {
                        push_unique(&mut video.akas_json, &text);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(e) => warn!("IMDb Dev AKAs failed: {}", e),
    }
}

async fn fetch_imdb_credits(video: &mut VideoRow, imdb_id: &str) {
    let url = format!("{}/titles/{imdb_id}/credits", imdb_dev_api_base());
    match fetch_meta(&url, &[]).await {
        Ok(Some(root)) => {
            if let Some(Value::Array(items)) = root.get("cast") {
                ensure_list(&mut video.cast_json);
                for person in items {
                    let name = jtext(person.get("displayName")).unwrap_or_default();
                    if !name.is_empty() && !list_contains(&video.cast_json, &name) {
                        push_unique(&mut video.cast_json, &name);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(e) => warn!("IMDb Dev Credits failed: {}", e),
    }
}

async fn fetch_imdb_parents_guide(video: &mut VideoRow, imdb_id: &str) {
    let url = format!("{}/titles/{imdb_id}/parentsGuide", imdb_dev_api_base());
    match fetch_meta(&url, &[]).await {
        Ok(Some(root)) => {
            if let Some(Value::Array(items)) = root.get("parentsGuide") {
                let mut out = String::new();
                for item in items {
                    let category = jtext(item.get("category")).unwrap_or_default();
                    let severity = match item.get("severityBreakdowns") {
                        Some(Value::Array(breakdowns)) if !breakdowns.is_empty() => {
                            jtext(breakdowns[0].get("severityLevel")).unwrap_or_default()
                        }
                        _ => "Unknown".to_string(),
                    };
                    if !category.is_empty() {
                        if !out.is_empty() {
                            out.push_str(" | ");
                        }
                        out.push_str(&category.replace('_', " "));
                        out.push_str(": ");
                        out.push_str(&severity);
                    }
                }
                video.parents_guide = Some(out);
            }
        }
        Ok(None) => {}
        Err(e) => warn!("IMDb Dev Parents Guide failed: {}", e),
    }
}

async fn fetch_imdb_trailers(video: &mut VideoRow, imdb_id: &str) {
    let url = format!("{}/titles/{imdb_id}/videos", imdb_dev_api_base());
    match fetch_meta(&url, &[]).await {
        Ok(Some(root)) => {
            if let Some(Value::Array(items)) = root.get("videos") {
                for item in items {
                    if jtext(item.get("type"))
                        .map(|t| t.eq_ignore_ascii_case("TRAILER"))
                        .unwrap_or(false)
                    {
                        video.trailer_url = Some(jtext(item.get("url")).unwrap_or_default());
                        break;
                    }
                }
            }
        }
        Ok(None) => {}
        Err(e) => warn!("IMDb Dev Trailers failed: {}", e),
    }
}

async fn fetch_imdb_release_dates(video: &mut VideoRow, imdb_id: &str) {
    let url = format!("{}/titles/{imdb_id}/releaseDates", imdb_dev_api_base());
    match fetch_meta(&url, &[]).await {
        Ok(Some(root)) => {
            if let Some(Value::Array(items)) = root.get("releaseDates") {
                for rd in items {
                    let country = rd
                        .get("country")
                        .map(|c| jtext(c.get("code")).unwrap_or_default())
                        .unwrap_or_default();
                    let date_obj = rd.get("releaseDate");
                    let date_str = format!(
                        "{:04}-{:02}-{:02}",
                        date_obj.map(|d| jint(d.get("year"))).unwrap_or(0),
                        date_obj.map(|d| jint(d.get("month"))).unwrap_or(0),
                        date_obj.map(|d| jint(d.get("day"))).unwrap_or(0)
                    );
                    if country.eq_ignore_ascii_case("US") {
                        video.release_date = Some(date_str);
                        break;
                    }
                    if video.release_date.is_none() {
                        video.release_date = Some(date_str);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(e) => warn!("IMDb Dev Release Dates failed: {}", e),
    }
}

async fn fetch_imdb_company_credits(video: &mut VideoRow, imdb_id: &str) {
    let url = format!("{}/titles/{imdb_id}/companyCredits", imdb_dev_api_base());
    match fetch_meta(&url, &[]).await {
        Ok(Some(root)) => {
            if has_key(&root, "productionCompanies")
                && let Some(Value::Array(items)) = root.get("productionCompanies")
            {
                ensure_list(&mut video.production_companies_json);
                for comp in items {
                    let name = jtext(comp.get("name")).unwrap_or_default();
                    if !name.is_empty() && !list_contains(&video.production_companies_json, &name) {
                        push_unique(&mut video.production_companies_json, &name);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(e) => warn!("IMDb Dev Company Credits failed: {}", e),
    }
}

async fn enrich_with_imdb_dev_metadata(
    state: &AppState,
    video: &mut VideoRow,
    series: &mut Option<SeriesRow>,
    settings: &ProviderSettings,
) -> Result<(), String> {
    if !settings.imdb_dev_enabled {
        info!("IMDb Dev disabled in settings, skipping IMDb Dev enrichment");
        return Ok(());
    }
    let outcome: Result<(), String> = async {
        // 1. Ensure we have the show IMDb ID first. Any Series writes performed
        // by find_series_imdb_id/update_series_metadata live in the database; the
        // detached snapshot below is merged afterwards, matching the Java flow.
        if blank_opt(&video.show_imdb_id) {
            video.show_imdb_id = find_series_imdb_id(state, video).await;
        }
        let series_id = video.show_imdb_id.clone();
        let mut target_id = if video.is_episode() {
            series_id.clone()
        } else {
            video.imdb_id.clone()
        };
        if blank_opt(&target_id) {
            target_id = series_id.clone();
        }
        // 2. Episode: fetch the official episode title and specific ID.
        if video.is_episode()
            && non_blank_opt(&series_id)
            && video.season_number.is_some()
            && video.episode_number.is_some()
        {
            let series_id = series_id.clone().unwrap_or_default();
            let episodes_url = format!("{}/titles/{series_id}/episodes", imdb_dev_api_base());
            info!("Fetching episodes from IMDb: {}", episodes_url);
            let episodes_root = fetch_meta(&episodes_url, &[]).await?;
            if let Some(root) = &episodes_root
                && let Some(episodes) = root.get("episodes").and_then(Value::as_array)
            {
                for ep in episodes {
                    let ep_season = jtext(ep.get("season")).unwrap_or_default();
                    let ep_num = jint(ep.get("episodeNumber"));
                    let season_matches = video
                        .season_number
                        .map(|s| s.to_string() == ep_season)
                        .unwrap_or(false);
                    if season_matches && Some(ep_num) == video.episode_number {
                        let ep_title = jtext(ep.get("title")).unwrap_or_default();
                        if !ep_title.trim().is_empty() {
                            info!("IMDb MATCH FOUND: S{}E{} = {}", ep_season, ep_num, ep_title);
                            video.episode_title = Some(ep_title);
                        }
                        let ep_id = jtext(ep.get("id")).unwrap_or_default();
                        if !ep_id.trim().is_empty() {
                            video.imdb_id = Some(ep_id.clone());
                            target_id = Some(ep_id);
                        }
                        break;
                    }
                }
            }
            // Phase 2 absolute-numbering: derive per-season episode counts.
            let counts = episodes_root
                .as_ref()
                .and_then(|r| r.get("episodes"))
                .map(|e| accumulate_season_episode_counts(Some(e)))
                .unwrap_or_default();
            if counts.is_empty() && episodes_root.is_none() {
                debug!(
                    "[SeasonLengths] No episode list for '{}' (IMDb fetch failed)",
                    fmt_opt(&video.series_title)
                );
            }
            if !counts.is_empty() {
                if let Some(series) = series.as_mut() {
                    series.season_episode_counts = to_season_episode_counts_json(&counts);
                } else {
                    debug!(
                        "[SeasonLengths] No linked Series for '{}', skipping season-count persist",
                        fmt_opt(&video.series_title)
                    );
                }
            }
        }
        if let Some(target_id) = target_id.filter(|s| !s.trim().is_empty()) {
            let url = format!("{}/titles/{target_id}", imdb_dev_api_base());
            let root = fetch_meta(&url, &[]).await?;
            if let Some(root) = root.as_ref().filter(|r| !has_key(r, "errorMessage")) {
                populate_imdb_dev_fields(video, root);
            }
            fetch_imdb_akas(video, &target_id).await;
            fetch_imdb_credits(video, &target_id).await;
            fetch_imdb_parents_guide(video, &target_id).await;
            fetch_imdb_trailers(video, &target_id).await;
            fetch_imdb_release_dates(video, &target_id).await;
            fetch_imdb_company_credits(video, &target_id).await;
        }
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        error!("DEBUG: IMDb Dev enrichment failed: {}", e);
    }
    Ok(())
}

// ---------------------------------------------------------------- OMDb enrichment

async fn enrich_with_omdb_metadata(
    _state: &AppState,
    video: &mut VideoRow,
    api_key: &str,
    settings: &ProviderSettings,
) -> Result<(), String> {
    if !settings.omdb_enabled {
        info!("OMDb disabled in settings, skipping OMDb enrichment");
        return Ok(());
    }
    let base = omdb_api_base();
    let url = if non_blank_opt(&video.imdb_id) {
        format!(
            "{base}/?apikey={api_key}&i={}&plot=full",
            video.imdb_id.as_deref().unwrap_or_default()
        )
    } else {
        let title = crate::external_video_api::encode_query_component(
            video.title.as_deref().unwrap_or_default(),
        );
        let year = video
            .release_year
            .map(|y| y.to_string())
            .unwrap_or_default();
        format!("{base}/?apikey={api_key}&t={title}&y={year}&plot=full")
    };
    let outcome: Result<(), String> = async {
        let Some(root) = fetch_meta(&url, &[]).await? else {
            return Ok(());
        };
        if jtext(root.get("Response"))
            .map(|r| r.eq_ignore_ascii_case("False"))
            .unwrap_or(false)
        {
            return Ok(());
        }
        if has_key(&root, "imdbRating")
            && let Some(parsed) =
                jtext(root.get("imdbRating")).and_then(|s| s.trim().parse::<f64>().ok())
        {
            video.imdb_rating = parsed;
        }
        if blank_opt(&video.mpaa_rating) {
            video.mpaa_rating = Some(jtext(root.get("Rated")).unwrap_or_default());
        }
        if blank_opt(&video.awards) {
            video.awards = Some(jtext(root.get("Awards")).unwrap_or_default());
        }
        if let Some(plot) = jtext(root.get("Plot")).filter(|_| has_key(&root, "Plot")) {
            let current = video
                .overview
                .as_deref()
                .map(|s| s.chars().count())
                .unwrap_or(0);
            if video.overview.is_none() || current < plot.chars().count() {
                video.overview = Some(plot);
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        error!("OMDb enrichment failed: {}", e);
    }
    Ok(())
}

// ---------------------------------------------------------------- TMDb enrichment

fn parse_logo_path(images_root: &Value) -> Option<String> {
    let logos = images_root.get("logos")?.as_array()?;
    if logos.is_empty() {
        return None;
    }
    for logo in logos {
        if jtext(logo.get("iso_639_1")).unwrap_or_default() == "en" {
            return Some(jtext_or_null(logo.get("file_path")).unwrap_or_default());
        }
    }
    Some(jtext_or_null(logos[0].get("file_path")).unwrap_or_default())
}

fn genres_from_tmdb(root: &Value) -> Vec<String> {
    let mut genres = Vec::new();
    if let Some(Value::Array(items)) = root.get("genres") {
        for g in items {
            if has_key(g, "name") {
                genres.push(jtext(g.get("name")).unwrap_or_default());
            }
        }
    }
    genres
}

fn names_from_tmdb(root: &Value, field: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(Value::Array(items)) = root.get(field) {
        for item in items {
            if has_key(item, "name") {
                names.push(jtext(item.get("name")).unwrap_or_default());
            }
        }
    }
    names
}

fn production_countries_from_tmdb(root: &Value) -> Option<String> {
    let Some(Value::Array(items)) = root.get("production_countries") else {
        return None;
    };
    let mut parts: Vec<String> = Vec::new();
    for pc in items {
        if has_key(pc, "iso_3166_1") {
            parts.push(jtext(pc.get("iso_3166_1")).unwrap_or_default());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

async fn enrich_movie_metadata(
    state: &AppState,
    video: &mut VideoRow,
    api_key: &str,
    settings: &ProviderSettings,
) -> Result<(), String> {
    let _ = state;
    if !settings.tmdb_enabled {
        info!("TMDB disabled in settings, skipping movie metadata enrichment");
        return Ok(());
    }
    let bearer = tmdb_client::is_bearer_token(api_key);
    let headers = auth_headers(api_key);
    if video.tmdb_id.is_none() {
        let query = crate::external_video_api::encode_query_component(
            video.title.as_deref().unwrap_or_default(),
        );
        let year_suffix = video
            .release_year
            .map(|y| format!("&year={y}"))
            .unwrap_or_default();
        let url = tmdb_url_for(
            api_key,
            bearer,
            "/search/movie",
            Some(&format!("query={query}{year_suffix}")),
        );
        let root = fetch_meta(&url, &headers).await?;
        if let Some(root) = &root {
            let results = root.get("results").and_then(Value::as_array);
            if let Some(first) = results.and_then(|r| r.first()) {
                video.tmdb_id = Some(jtext(first.get("id")).unwrap_or_default());
                info!(
                    "[EnrichMovie] TMDb search found match for '{}': tmdbId={}",
                    fmt_opt(&video.title),
                    fmt_opt(&video.tmdb_id)
                );
            }
        } else {
            warn!(
                "[EnrichMovie] TMDb search request failed for: {}",
                fmt_opt(&video.title)
            );
        }
    }
    if let Some(tmdb_id) = video.tmdb_id.clone() {
        let url = if bearer {
            format!(
                "{}/movie/{tmdb_id}?append_to_response=credits,release_dates,images",
                tmdb_client::api_base()
            )
        } else {
            tmdb_url_for(
                api_key,
                bearer,
                &format!("/movie/{tmdb_id}"),
                Some("append_to_response=credits,release_dates,images"),
            )
        };
        let root = fetch_meta(&url, &headers).await?;
        if root.is_none() {
            warn!(
                "[EnrichMovie] Failed to fetch movie details for tmdbId={}",
                tmdb_id
            );
        }
        if let Some(root) = root {
            if let Some(v) = jtext(root.get("overview")).filter(|_| has_key(&root, "overview")) {
                video.overview = Some(v);
            }
            if has_key(&root, "vote_average") {
                video.tmdb_rating = jdouble(root.get("vote_average"));
            }
            if has_key(&root, "imdb_id") {
                video.imdb_id = jtext(root.get("imdb_id"));
            }
            if blank_opt(&video.release_date) && has_non_null(&root, "release_date") {
                let date = jtext(root.get("release_date")).unwrap_or_default();
                if !date.is_empty() {
                    video.release_date = Some(date);
                }
            }
            if video.release_year.is_none() && has_key(&root, "release_date") {
                let date = jtext(root.get("release_date")).unwrap_or_default();
                if let Some(year) = second_four(&date) {
                    video.release_year = Some(year);
                }
            }
            if has_non_null(&root, "poster_path") {
                let path = jtext(root.get("poster_path")).unwrap_or_default();
                video.poster_path = Some(format!("{}{path}", tmdb_client::TMDB_IMAGE_W500));
            }
            if has_non_null(&root, "backdrop_path") {
                let path = jtext(root.get("backdrop_path")).unwrap_or_default();
                video.backdrop_path = Some(format!("https://image.tmdb.org/t/p/w1280{path}"));
                video.fanart_path = video.backdrop_path.clone();
            }
            if let Some(images) = root.get("images")
                && has_key(images, "logos")
            {
                let logos_len = images
                    .get("logos")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                if logos_len > 0 {
                    let logo_path = parse_logo_path(images).unwrap_or_default();
                    if video.logo_path.is_none() {
                        video.logo_path =
                            Some(format!("{}{}", tmdb_client::TMDB_IMAGE_W500, logo_path));
                        info!("[EnrichMovie] Set logo path: {}", fmt_opt(&video.logo_path));
                    } else {
                        info!("[EnrichMovie] No usable logo found in images");
                    }
                }
            }
            if has_key(&root, "budget") {
                video.budget = Some(jint(root.get("budget")));
            }
            if has_key(&root, "revenue") {
                video.revenue = Some(jint(root.get("revenue")));
            }
            if has_key(&root, "status") {
                video.status = jtext(root.get("status"));
            }
            if has_key(&root, "tagline") {
                video.tagline = jtext(root.get("tagline"));
            }
            if has_key(&root, "vote_count") {
                video.vote_count = jint(root.get("vote_count"));
            }
            if has_key(&root, "popularity") {
                video.popularity_score = jdouble(root.get("popularity"));
            }
            if has_key(&root, "runtime") {
                video.runtime_mins = Some(jint(root.get("runtime")));
            }
            if has_key(&root, "original_language") {
                video.original_language = jtext(root.get("original_language"));
            }
            if list_is_empty(&video.genres_json) {
                let genres = genres_from_tmdb(&root);
                if !genres.is_empty() || root.get("genres").map(Value::is_array).unwrap_or(false) {
                    set_json_list(&mut video.genres_json, &genres);
                }
            }
            if list_is_empty(&video.production_companies_json) {
                let companies = names_from_tmdb(&root, "production_companies");
                if !companies.is_empty()
                    || root
                        .get("production_companies")
                        .map(Value::is_array)
                        .unwrap_or(false)
                {
                    set_json_list(&mut video.production_companies_json, &companies);
                }
            }
            if video.production_countries.is_none() {
                video.production_countries = production_countries_from_tmdb(&root);
            }
            if list_is_empty(&video.directors_json)
                && let Some(crew) = root
                    .get("credits")
                    .and_then(|c| c.get("crew"))
                    .and_then(Value::as_array)
            {
                let mut directors = Vec::new();
                for member in crew {
                    if jtext(member.get("job")).unwrap_or_default() == "Director" {
                        directors.push(jtext(member.get("name")).unwrap_or_default());
                    }
                }
                set_json_list(&mut video.directors_json, &directors);
            }
            if list_is_empty(&video.cast_json)
                && let Some(cast) = root
                    .get("credits")
                    .and_then(|c| c.get("cast"))
                    .and_then(Value::as_array)
            {
                let mut names = Vec::new();
                for actor in cast {
                    let name = jtext(actor.get("name")).unwrap_or_default();
                    if !name.trim().is_empty() {
                        names.push(name);
                        if names.len() >= 15 {
                            break;
                        }
                    }
                }
                set_json_list(&mut video.cast_json, &names);
            }
        }
    }
    Ok(())
}

fn enrich_series_from_show_root(series: &mut SeriesRow, show_root: &Value, show_tmdb_id: &str) {
    if series.tmdb_id.is_none() {
        match show_tmdb_id.parse::<i64>() {
            Ok(v) => series.tmdb_id = Some(v),
            Err(e) => warn!(
                "[EnrichSeriesFromShowRoot] Failed to parse showTmdbId '{}': {}",
                show_tmdb_id, e
            ),
        }
    } else {
        debug!(
            "[EnrichSeriesFromShowRoot] Skipping tmdbId overwrite for series '{}' - manual value {} retained",
            series.title,
            fmt_opt(&series.tmdb_id)
        );
    }
    if blank_opt(&series.overview)
        && let Some(v) =
            jtext(show_root.get("overview")).filter(|_| has_non_null(show_root, "overview"))
    {
        series.overview = Some(v);
    }
    if list_is_empty(&series.genres_json) {
        let genres = genres_from_tmdb(show_root);
        if !genres.is_empty() {
            set_json_list(&mut series.genres_json, &genres);
        }
    }
    if list_is_empty(&series.networks_json) {
        let networks = names_from_tmdb(show_root, "networks");
        if !networks.is_empty() {
            set_json_list(&mut series.networks_json, &networks);
        }
    }
    if series.tmdb_rating.is_none() && has_non_null(show_root, "vote_average") {
        series.tmdb_rating = Some(jdouble(show_root.get("vote_average")));
    }
    if series.vote_count.is_none() && has_key(show_root, "vote_count") {
        series.vote_count = Some(jint(show_root.get("vote_count")));
    }
    if series.popularity_score.is_none() && has_non_null(show_root, "popularity") {
        series.popularity_score = Some(jdouble(show_root.get("popularity")));
    }
    if blank_opt(&series.status) && has_non_null(show_root, "status") {
        series.status = jtext(show_root.get("status"));
    }
    if blank_opt(&series.tagline) && has_non_null(show_root, "tagline") {
        series.tagline = jtext(show_root.get("tagline"));
    }
    if blank_opt(&series.original_language) && has_non_null(show_root, "original_language") {
        series.original_language = jtext(show_root.get("original_language"));
    }
    if series.production_countries.is_none() {
        series.production_countries = production_countries_from_tmdb(show_root);
    }
    if series.release_year.is_none() && has_non_null(show_root, "first_air_date") {
        let date = jtext(show_root.get("first_air_date")).unwrap_or_default();
        if let Some(year) = second_four(&date) {
            series.release_year = Some(year);
        }
    }
}

async fn enrich_episode_metadata(
    state: &AppState,
    video: &mut VideoRow,
    series: &mut Option<SeriesRow>,
    api_key: &str,
    settings: &ProviderSettings,
) -> Result<(), String> {
    let _ = state;
    if !settings.tmdb_enabled {
        info!("TMDB disabled in settings, skipping episode metadata enrichment");
        return Ok(());
    }
    let bearer = tmdb_client::is_bearer_token(api_key);
    let headers = auth_headers(api_key);
    let mut show_tmdb_id: Option<String> = None;
    let has_manual_tmdb_id = non_blank_opt(&video.tmdb_id);
    if has_manual_tmdb_id {
        show_tmdb_id = video.tmdb_id.clone();
        info!(
            "[EnrichEpisode] Using manual tmdbId={} for '{}' S{}E{}, skipping TMDb search",
            fmt_opt(&show_tmdb_id),
            fmt_opt(&video.series_title),
            fmt_opt(&video.season_number),
            fmt_opt(&video.episode_number)
        );
    } else if let Some(series_title) = video.series_title.clone() {
        let query = crate::external_video_api::encode_query_component(&series_title);
        let year_suffix = video
            .release_year
            .map(|y| format!("&first_air_date_year={y}"))
            .unwrap_or_default();
        let search_url = tmdb_url_for(
            api_key,
            bearer,
            "/search/tv",
            Some(&format!("query={query}{year_suffix}")),
        );
        let search_root = fetch_meta(&search_url, &headers).await?;
        if let Some(root) = &search_root {
            if let Some(first) = root
                .get("results")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
            {
                show_tmdb_id = Some(jtext(first.get("id")).unwrap_or_default());
            }
        } else {
            warn!(
                "[EnrichEpisode] TMDb search request failed for: {}",
                series_title
            );
        }
    }
    if let Some(show_id) = show_tmdb_id {
        if blank_opt(&video.tmdb_id) {
            video.tmdb_id = Some(show_id.clone());
        } else {
            debug!(
                "[EnrichEpisode] Skipping tmdbId overwrite for '{}' - manual value {} retained, using it for detail fetch",
                fmt_opt(&video.series_title),
                fmt_opt(&video.tmdb_id)
            );
        }
        let season = video
            .season_number
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string());
        let episode = video
            .episode_number
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string());
        let episode_url = tmdb_url_for(
            api_key,
            bearer,
            &format!("/tv/{show_id}/season/{season}/episode/{episode}"),
            Some("append_to_response=credits,images"),
        );
        let root = fetch_meta(&episode_url, &headers).await?;
        if root.is_none() {
            debug!(
                "[EnrichEpisode] Failed to fetch episode details for showTmdbId={}, S{}E{}",
                show_id,
                fmt_opt(&video.season_number),
                fmt_opt(&video.episode_number)
            );
        }
        if let Some(root) = &root {
            if has_key(root, "name") {
                video.episode_title = jtext(root.get("name"));
            }
            if has_key(root, "overview") {
                video.overview = jtext(root.get("overview"));
            }
            if has_key(root, "vote_average") {
                video.tmdb_rating = jdouble(root.get("vote_average"));
            }
            if has_key(root, "vote_count") {
                video.vote_count = jint(root.get("vote_count"));
            }
            if has_non_null(root, "still_path") {
                let still = format!(
                    "{}{}",
                    tmdb_client::TMDB_IMAGE_W500,
                    jtext(root.get("still_path")).unwrap_or_default()
                );
                video.poster_path = Some(still.clone());
                video.still_path = Some(still);
            }
        }
        // Show-level backdrop/logo and series metadata.
        let show_url = tmdb_url_for(
            api_key,
            bearer,
            &format!("/tv/{show_id}"),
            Some("append_to_response=credits,external_ids"),
        );
        let show_root = fetch_meta(&show_url, &headers).await?;
        if show_root.is_none() && !enrichment_negative::is_blocked(neg_key(&show_url).as_deref()) {
            warn!(
                "[EnrichEpisode] Failed to fetch show details for showTmdbId={}",
                show_id
            );
        }
        if let Some(show_root) = &show_root {
            if has_non_null(show_root, "backdrop_path") {
                let path = jtext(show_root.get("backdrop_path")).unwrap_or_default();
                video.backdrop_path = Some(format!("https://image.tmdb.org/t/p/w1280{path}"));
                video.hero_path = Some(format!("https://image.tmdb.org/t/p/original{path}"));
                video.fanart_path = video.backdrop_path.clone();
            }
            if show_root
                .get("networks")
                .map(Value::is_array)
                .unwrap_or(false)
            {
                let networks = names_from_tmdb(show_root, "networks");
                if !networks.is_empty() {
                    set_json_list(&mut video.networks_json, &networks);
                }
            }
            if has_key(show_root, "vote_count") {
                video.vote_count = jint(show_root.get("vote_count"));
            }
            if has_key(show_root, "popularity") {
                video.popularity_score = jdouble(show_root.get("popularity"));
            }
            if has_key(show_root, "original_language") {
                video.original_language = jtext(show_root.get("original_language"));
            }
            if let Some(series) = series.as_mut() {
                enrich_series_from_show_root(series, show_root, &show_id);
            }
        }
        // Show logo via /images.
        let images_url = tmdb_url_for(api_key, bearer, &format!("/tv/{show_id}/images"), None);
        let images_root = fetch_meta(&images_url, &headers).await?;
        if images_root.is_none()
            && !enrichment_negative::is_blocked(neg_key(&images_url).as_deref())
        {
            warn!(
                "[EnrichEpisode] Failed to fetch show images for showTmdbId={}",
                show_id
            );
        }
        if let Some(images_root) = &images_root
            && has_key(images_root, "logos")
        {
            let logos_len = images_root
                .get("logos")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            if logos_len > 0 {
                let logo_path = parse_logo_path(images_root).unwrap_or_default();
                if !logo_path.is_empty() {
                    video.logo_path =
                        Some(format!("{}{}", tmdb_client::TMDB_IMAGE_W500, logo_path));
                } else {
                    info!("[EnrichEpisode] No usable logo found in show images");
                }
            } else {
                info!("[EnrichEpisode] No logos available in show images response");
            }
        }
        if let Some(root) = &root {
            if video.release_date.is_none() && has_non_null(root, "air_date") {
                video.release_date = jtext(root.get("air_date"));
            }
            if video.runtime_mins.is_none() && has_non_null(root, "runtime") {
                video.runtime_mins = Some(jint(root.get("runtime")));
            }
        }
        if let Some(show_root) = &show_root {
            if video.release_year.is_none() && has_non_null(show_root, "first_air_date") {
                let d = jtext(show_root.get("first_air_date")).unwrap_or_default();
                if let Some(year) = second_four(&d) {
                    video.release_year = Some(year);
                }
            }
            if list_is_empty(&video.genres_json)
                && show_root
                    .get("genres")
                    .map(Value::is_array)
                    .unwrap_or(false)
            {
                let genres = genres_from_tmdb(show_root);
                if !genres.is_empty() {
                    set_json_list(&mut video.genres_json, &genres);
                }
            }
            if video.original_language.is_none() && has_non_null(show_root, "original_language") {
                video.original_language = jtext(show_root.get("original_language"));
            }
        }
        if video.production_countries.is_none()
            && let Some(show_root) = &show_root
        {
            video.production_countries = production_countries_from_tmdb(show_root);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- IntroDB enrichment

/// True when an episode still needs an IntroDB pass because any intro/outro
/// boundary is missing. Used for playback on-demand enrichment and worker
/// eligibility so a previously fetched intro does not prevent fetching a
/// missing outro.
pub fn video_needs_intro_data(video: &VideoRow) -> bool {
    video.intro_start.is_none()
        || video.intro_end.is_none()
        || video.outro_start.is_none()
        || video.outro_end.is_none()
}

fn metadata_has_missing_bounds(meta: &crate::intro_db::MediaMetadata) -> bool {
    let segment_missing = |segment: Option<&crate::intro_db::Timestamps>| match segment {
        Some(ts) => ts.start.is_none() || ts.end.is_none(),
        None => true,
    };
    segment_missing(meta.intro.as_ref())
        || segment_missing(meta.recap.as_ref())
        || segment_missing(meta.outro.as_ref())
}

pub async fn enrich_video_with_intro_data(
    state: &AppState,
    video: &mut VideoRow,
) -> Result<(), String> {
    if !video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false)
    {
        return Ok(());
    }
    if is_intro_data_no_data_cached(Some(video.id)) {
        return Ok(());
    }
    if blank_opt(&video.show_imdb_id) {
        video.show_imdb_id = find_series_imdb_id(state, video).await;
    }
    if non_blank_opt(&video.show_imdb_id)
        && video.season_number.is_some()
        && video.episode_number.is_some()
    {
        let show_id = video.show_imdb_id.clone().unwrap_or_default();
        let season = video.season_number.unwrap_or(0);
        let episode = video.episode_number.unwrap_or(0);
        info!(
            "Refreshing IntroDB data for video {} (S{}E{}) using series ID: {}",
            video.id, season, episode, show_id
        );
        let result =
            crate::intro_db::fetch_all_metadata_result(state, &show_id, season, episode).await;
        match result.metadata {
            Some(meta) => {
                intro_clear_no_data(video.id);
                if let Some(ts) = &meta.intro {
                    video.intro_start = ts.start;
                    video.intro_end = ts.end;
                    info!(
                        "Updated intro for video {}: {}-{}",
                        video.id,
                        fmt_f64(ts.start),
                        fmt_f64(ts.end)
                    );
                }
                if let Some(ts) = &meta.outro {
                    video.outro_start = ts.start;
                    let mut end = ts.end;
                    if (end.is_none() || end.map(|v| v <= 0.0).unwrap_or(false))
                        && video.duration > 0
                    {
                        end = Some(video.duration as f64 / 1000.0);
                    }
                    video.outro_end = end;
                    info!(
                        "Updated outro for video {}: {}-{}",
                        video.id,
                        fmt_f64(ts.start),
                        fmt_f64(end)
                    );
                }
                if let Some(ts) = &meta.recap {
                    video.recap_start = ts.start;
                    video.recap_end = ts.end;
                    info!(
                        "Updated recap for video {}: {}-{}",
                        video.id,
                        fmt_f64(ts.start),
                        fmt_f64(ts.end)
                    );
                }
                if result.transient_error {
                    warn!(
                        "IntroDB partial fetch/transient error for video {}; will retry instead of caching no-data",
                        video.id
                    );
                } else if metadata_has_missing_bounds(&meta) {
                    intro_remember_no_data(video.id);
                    debug!(
                        "IntroDB has incomplete markers for video {}; suppressing re-query for {} ms",
                        video.id, INTRODB_NO_DATA_TTL_MS
                    );
                }
            }
            None => {
                if result.transient_error {
                    warn!(
                        "IntroDB transient failure for series {} S{}E{}; will retry",
                        show_id, season, episode
                    );
                } else {
                    warn!(
                        "IntroDB returned no data for series {} S{}E{}",
                        show_id, season, episode
                    );
                    intro_remember_no_data(video.id);
                }
            }
        }
        persist_enriched_video(state, video, None).await?;
    } else {
        intro_remember_no_data(video.id);
        warn!(
            "Cannot fetch IntroDB data for video {}: missing showImdbId ({}), season ({}), or episode ({}); suppressing retries for {} ms",
            video.id,
            fmt_opt(&video.show_imdb_id),
            fmt_opt(&video.season_number),
            fmt_opt(&video.episode_number),
            INTRODB_NO_DATA_TTL_MS
        );
    }
    Ok(())
}

fn fmt_f64(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{v:?}"),
        None => "null".to_string(),
    }
}

fn has_external_id(video: &VideoRow) -> bool {
    non_blank_opt(&video.imdb_id) || non_blank_opt(&video.tmdb_id) || non_blank_opt(&video.tvdb_id)
}

async fn resolve_media_full_path(state: &AppState, video: &VideoRow) -> Option<String> {
    let raw = video.path.clone().filter(|p| !p.trim().is_empty())?;
    let path = std::path::Path::new(&raw);
    if path.is_absolute() {
        return Some(raw);
    }
    let lib = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s.video_library_path,
        Err(e) => {
            warn!(
                "VideoMetadataService: could not load video library path: {}",
                e
            );
            None
        }
    };
    lib.filter(|p| !p.trim().is_empty()).map(|root| {
        std::path::Path::new(&root)
            .join(&raw)
            .to_string_lossy()
            .to_string()
    })
}

fn is_episode_type(video: &VideoRow) -> bool {
    video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false)
}

fn is_movie_type(video: &VideoRow) -> bool {
    video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("movie"))
        .unwrap_or(false)
}

/// `VideoMetadataService.fetchAndEnrichMetadata`: full TMDb + OMDb + IMDb Dev +
/// IntroDB + track refresh pass for one video. Matches Java's void service
/// method: enrichment errors are logged and marked FAILED, never propagated.
pub async fn fetch_and_enrich_metadata(state: &AppState, video_id: i64) {
    let _ = fetch_and_enrich_metadata_result(state, video_id).await;
}

/// Result-returning variant of `fetch_and_enrich_metadata` used by the
/// periodic `MetadataEnrichmentWorker` to populate its failure/backoff maps.
/// Performs the same work and logging as the void wrapper.
pub async fn fetch_and_enrich_metadata_result(
    state: &AppState,
    video_id: i64,
) -> Result<(), String> {
    let Some((mut video, mut series)) = load_video_for_enrichment(state, video_id).await else {
        return Ok(());
    };
    let settings = provider_settings(state).await;
    let outcome: Result<(), String> = async {
        // 1. TMDb
        let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
        if !tmdb_key.trim().is_empty() {
            if is_movie_type(&video) {
                enrich_movie_metadata(state, &mut video, &tmdb_key, &settings).await?;
            } else if is_episode_type(&video) {
                enrich_episode_metadata(state, &mut video, &mut series, &tmdb_key, &settings)
                    .await?;
            }
        }
        // 2. OMDb
        if let Some(omdb_key) = omdb_api_key(state).await.filter(|k| !k.trim().is_empty()) {
            enrich_with_omdb_metadata(state, &mut video, &omdb_key, &settings).await?;
        }
        // 3. Free IMDb Dev API
        enrich_with_imdb_dev_metadata(state, &mut video, &mut series, &settings).await?;
        // 4. IntroDB
        if is_episode_type(&video) {
            enrich_video_with_intro_data(state, &mut video).await?;
        }
        // 5. Audio track extraction
        if non_blank_opt(&video.path) {
            let title = fmt_opt(&video.title);
            let audio_outcome: Result<(), String> = async {
                let Some(full_path) = resolve_media_full_path(state, &video).await else {
                    return Ok(());
                };
                if tokio::fs::metadata(&full_path).await.is_err() {
                    debug!(
                        "Skipping audio track extraction, media file is missing: {}",
                        full_path
                    );
                    return Ok(());
                }
                let abs = std::path::PathBuf::from(&full_path);
                jmedia_video::scanner::refresh_audio_tracks_for_video(
                    &state.video_db,
                    &abs,
                    video.id,
                )
                .await;
                Ok(())
            }
            .await;
            if let Err(e) = audio_outcome {
                error!("Failed to extract audio tracks for {}: {}", title, e);
            }
        }
        // 5b. Subtitle discovery + PGS OCR pre-warm
        if non_blank_opt(&video.path) {
            let title = fmt_opt(&video.title);
            let sub_outcome: Result<(), String> = async {
                let Some(full_path) = resolve_media_full_path(state, &video).await else {
                    return Ok(());
                };
                let v_path = std::path::PathBuf::from(&full_path);
                if tokio::fs::metadata(&v_path).await.is_err() {
                    return Ok(());
                }
                let existing: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM subtitle_track WHERE video_id = ?1")
                        .bind(video.id)
                        .fetch_one(&state.video_db)
                        .await
                        .map_err(|e| e.to_string())?;
                if existing == 0 {
                    jmedia_video::scanner::refresh_tracks_for_video(
                        &state.video_db,
                        &v_path,
                        video.id,
                    )
                    .await;
                }
                crate::pgs_ocr::preload_for_video(state, video.id).await;
                Ok(())
            }
            .await;
            if let Err(e) = sub_outcome {
                warn!("Failed to discover/pre-warm subtitles for {}: {}", title, e);
            }
        }
        // Final safety check for title.
        if is_episode_type(&video) {
            if non_blank_opt(&video.episode_title) {
                video.title = video.episode_title.clone();
            } else {
                let title_lower = video.title.as_deref().unwrap_or("").to_lowercase();
                let is_technical = blank_opt(&video.title)
                    || video
                        .title
                        .as_deref()
                        .map(|t| t.starts_with('.'))
                        .unwrap_or(false)
                    || title_lower.contains("720p")
                    || title_lower.contains("1080p");
                if is_technical {
                    video.title = Some(format!(
                        "{} - S{}E{}",
                        fmt_opt(&video.series_title),
                        fmt_opt(&video.season_number),
                        fmt_opt(&video.episode_number)
                    ));
                }
            }
        }
        // Flush enriched fields.
        persist_enriched_video(state, &video, series.as_ref()).await?;
        // 7. Download TMDb image URLs to local files.
        let img_type = video
            .video_type
            .clone()
            .unwrap_or_else(|| "movie".to_string());
        let img_title: Option<String> =
            if img_type.eq_ignore_ascii_case("episode") && non_blank_opt(&video.series_title) {
                video.series_title.clone()
            } else {
                video.title.clone().or_else(|| video.series_title.clone())
            };
        if let Some(img_title) = img_title.filter(|t| !t.trim().is_empty())
            && (video.poster_path.is_some()
                || video.logo_path.is_some()
                || video.backdrop_path.is_some()
                || video.hero_path.is_some())
        {
            let images = crate::metadata_images::fetch_media_images(
                state,
                &img_type,
                &img_title,
                video.release_year,
                video.series_title.as_deref(),
                video.season_number,
                video.episode_number,
                video.tmdb_id.as_deref(),
            )
            .await;
            let paths = state
                .thumbs
                .download_media_images(
                    video.id,
                    images.poster_url.as_deref(),
                    images.logo_url.as_deref(),
                    images.backdrop_url.as_deref(),
                    images.hero_url.as_deref(),
                    images.still_url.as_deref(),
                )
                .await;
            let mut downloaded = false;
            if let Some(p) = paths.poster_path {
                video.poster_path = Some(p);
                downloaded = true;
            }
            if let Some(p) = paths.logo_path {
                video.logo_path = Some(p);
                downloaded = true;
            }
            if let Some(p) = paths.backdrop_path {
                video.backdrop_path = Some(p);
                downloaded = true;
            }
            if let Some(p) = paths.hero_path {
                video.hero_path = Some(p);
                downloaded = true;
            }
            if let Some(p) = paths.still_path {
                video.still_path = Some(p);
                downloaded = true;
            }
            if downloaded {
                persist_enriched_video(state, &video, series.as_ref()).await?;
            }
        }
        // 6. Rename thumbnail/storyboard assets once external ids are known.
        if has_external_id(&video) {
            let rename_outcome: Result<(), String> = async {
                state
                    .thumbs
                    .rename_for_external_ids(&state.video_db, video.id)
                    .await;
                state
                    .thumbs
                    .rename_storyboard_for_external_ids(&state.video_db, video.id)
                    .await;
                Ok(())
            }
            .await;
            if let Err(e) = rename_outcome {
                warn!(
                    "Failed to rename assets after enrichment for {}: {}",
                    video.id, e
                );
            }
        }
        if non_blank_opt(&video.tmdb_id) {
            video.enrichment_status = Some(ENRICHMENT_STATUS_ENRICHED.to_string());
        } else {
            video.enrichment_status = Some(ENRICHMENT_STATUS_NOT_FOUND.to_string());
        }
        persist_enriched_video(state, &video, series.as_ref()).await?;
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        error!(
            "DEBUG: Metadata enrichment FAILED for {}: {}",
            fmt_opt(&video.title),
            e
        );
        persist_enrichment_status(state, video.id, ENRICHMENT_STATUS_FAILED).await;
        return Err(e);
    }
    Ok(())
}

// ---------------------------------------------------------------- text metadata on demand

fn locking_enriching_insert(video_id: i64) -> bool {
    let mut set = match ENRICHING_VIDEOS.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: enriching set poisoned; recovering");
            poisoned.into_inner()
        }
    };
    set.insert(video_id)
}

fn locking_enriching_remove(video_id: i64) {
    let mut set = match ENRICHING_VIDEOS.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: enriching set poisoned; recovering");
            poisoned.into_inner()
        }
    };
    set.remove(&video_id);
}

pub async fn ensure_media_text_metadata(state: &AppState, video_id: i64) {
    let Some((mut video, _series)) = load_video_for_enrichment(state, video_id).await else {
        warn!("[EnsureTextMetadata] Video {} not found", video_id);
        return;
    };
    let settings = provider_settings(state).await;
    if !settings.tmdb_enabled {
        info!(
            "[EnsureTextMetadata] TMDB disabled in settings, skipping video {}",
            video_id
        );
        return;
    }
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if tmdb_key.trim().is_empty() {
        info!(
            "[EnsureTextMetadata] No TMDB API key available, skipping video {}",
            video_id
        );
        return;
    }
    let type_ = video
        .video_type
        .clone()
        .unwrap_or_else(|| "movie".to_string());
    let needs_overview = blank_opt(&video.overview);
    let needs_genres = list_is_empty(&video.genres_json);
    let needs_directors =
        !type_.eq_ignore_ascii_case("episode") && list_is_empty(&video.directors_json);
    let needs_networks =
        type_.eq_ignore_ascii_case("episode") && list_is_empty(&video.networks_json);
    let needs_episode_title =
        type_.eq_ignore_ascii_case("episode") && blank_opt(&video.episode_title);
    if !needs_overview
        && !needs_genres
        && !needs_directors
        && !needs_networks
        && !needs_episode_title
    {
        return;
    }
    if !locking_enriching_insert(video_id) {
        debug!(
            "[EnsureTextMetadata] Video {} already being enriched by another request, skipping",
            video_id
        );
        return;
    }
    let outcome: Result<(), String> = async {
        let bearer = tmdb_client::is_bearer_token(&tmdb_key);
        let headers = auth_headers(&tmdb_key);
        if type_.eq_ignore_ascii_case("movie") {
            let Some(title) = video.title.clone() else {
                warn!(
                    "[EnsureTextMetadata] Movie video {} has no title, skipping",
                    video_id
                );
                return Ok(());
            };
            let search_query = crate::external_video_api::encode_query_component(&title);
            let year_suffix = video
                .release_year
                .map(|y| format!("&year={y}"))
                .unwrap_or_default();
            let search_url = tmdb_url_for(
                &tmdb_key,
                bearer,
                "/search/movie",
                Some(&format!("query={search_query}{year_suffix}")),
            );
            let search_root = fetch_meta(&search_url, &headers).await?;
            let Some(search_root) = search_root else {
                info!(
                    "[EnsureTextMetadata] No TMDB movie results for '{}' (request failed)",
                    title
                );
                return Ok(());
            };
            let results_empty = search_root
                .get("results")
                .and_then(Value::as_array)
                .map(|a| a.is_empty())
                .unwrap_or(true);
            if results_empty {
                let miss_key = neg_key(&search_url);
                if enrichment_negative::remember_empty(miss_key.as_deref()) {
                    info!(
                        "[EnsureTextMetadata] No TMDB movie results for '{}' - pausing retries",
                        title
                    );
                } else {
                    debug!(
                        "[EnsureTextMetadata] Still no TMDB movie results for '{}' (blocked)",
                        title
                    );
                }
                return Ok(());
            }
            let tmdb_id = search_root
                .get("results")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|first| jtext_or_null(first.get("id")));
            let Some(tmdb_id) = tmdb_id else {
                info!(
                    "[EnsureTextMetadata] TMDB returned null id for video {}",
                    video_id
                );
                return Ok(());
            };
            let detail_url = if bearer {
                format!(
                    "{}/movie/{tmdb_id}?append_to_response=credits",
                    tmdb_client::api_base()
                )
            } else {
                tmdb_url_for(
                    &tmdb_key,
                    bearer,
                    &format!("/movie/{tmdb_id}"),
                    Some("append_to_response=credits,release_dates,images"),
                )
            };
            let root = fetch_meta(&detail_url, &headers).await?;
            if root.is_none()
                && !enrichment_negative::is_blocked(neg_key(&detail_url).as_deref())
            {
                warn!(
                    "[EnsureTextMetadata] Failed to fetch movie details for tmdbId={}",
                    tmdb_id
                );
                return Ok(());
            }
            let Some(root) = root else {
                return Ok(());
            };
            if needs_overview && has_non_null(&root, "overview") {
                video.overview = jtext(root.get("overview"));
            }
            if needs_genres && root.get("genres").map(Value::is_array).unwrap_or(false) {
                let genres = genres_from_tmdb(&root);
                if !genres.is_empty() {
                    set_json_list(&mut video.genres_json, &genres);
                }
            }
            if needs_directors
                && let Some(crew) = root
                    .get("credits")
                    .and_then(|c| c.get("crew"))
                    .and_then(Value::as_array)
            {
                let mut directors = Vec::new();
                for member in crew {
                    if jtext(member.get("job")).unwrap_or_default() == "Director" {
                        directors.push(jtext(member.get("name")).unwrap_or_default());
                    }
                }
                if !directors.is_empty() {
                    set_json_list(&mut video.directors_json, &directors);
                }
            }
            info!(
                "[EnsureTextMetadata] Movie '{}': overview={}, genres={}, directors={}",
                title,
                if video.overview.is_some() { "set" } else { "none" },
                if !list_is_empty(&video.genres_json) {
                    format!("{} genres", json_list(&video.genres_json).len())
                } else {
                    "none".to_string()
                },
                if !list_is_empty(&video.directors_json) {
                    format!("{} directors", json_list(&video.directors_json).len())
                } else {
                    "none".to_string()
                }
            );
        } else if type_.eq_ignore_ascii_case("episode") {
            let mut show_id = video
                .tmdb_id
                .clone()
                .filter(|s| !s.trim().is_empty() && s != "null");
            if show_id.is_none() {
                let Some(series_title) = video.series_title.clone() else {
                    warn!(
                        "[EnsureTextMetadata] Episode video {} has no seriesTitle, skipping",
                        video_id
                    );
                    return Ok(());
                };
                let series_query =
                    crate::external_video_api::encode_query_component(&series_title);
                let year_suffix = video
                    .release_year
                    .map(|y| format!("&first_air_date_year={y}"))
                    .unwrap_or_default();
                let search_url = tmdb_url_for(
                    &tmdb_key,
                    bearer,
                    "/search/tv",
                    Some(&format!("query={series_query}{year_suffix}")),
                );
                let search_root = fetch_meta(&search_url, &headers).await?;
                let Some(search_root) = search_root else {
                    info!("[EnsureTextMetadata] No TMDB TV results for '{}'", series_title);
                    return Ok(());
                };
                let results_empty = search_root
                    .get("results")
                    .and_then(Value::as_array)
                    .map(|a| a.is_empty())
                    .unwrap_or(true);
                if results_empty {
                    info!("[EnsureTextMetadata] No TMDB TV results for '{}'", series_title);
                    return Ok(());
                }
                let found = search_root
                    .get("results")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|first| jtext_or_null(first.get("id")));
                let Some(found) = found else {
                    info!(
                        "[EnsureTextMetadata] TMDB returned null showId for video {}",
                        video_id
                    );
                    return Ok(());
                };
                if blank_opt(&video.tmdb_id) {
                    video.tmdb_id = Some(found.clone());
                } else {
                    debug!(
                        "[EnsureTextMetadata] Skipping tmdbId overwrite for '{}' - manual value {} retained, using it for detail fetch",
                        series_title,
                        fmt_opt(&video.tmdb_id)
                    );
                }
                show_id = Some(found);
            } else {
                debug!(
                    "[EnsureTextMetadata] Episode '{}' using stored tmdbId={}",
                    fmt_opt(&video.series_title),
                    fmt_opt(&show_id)
                );
            }
            let show_id = show_id.unwrap_or_default();
            if (needs_overview || needs_episode_title)
                && video.season_number.is_some()
                && video.episode_number.is_some()
            {
                let season = video.season_number.unwrap_or(0);
                let episode = video.episode_number.unwrap_or(0);
                let episode_url = if bearer {
                    format!(
                        "{}/tv/{show_id}/season/{season}/episode/{episode}?append_to_response=credits",
                        tmdb_client::api_base()
                    )
                } else {
                    tmdb_url_for(
                        &tmdb_key,
                        bearer,
                        &format!("/tv/{show_id}/season/{season}/episode/{episode}"),
                        Some("append_to_response=credits,images"),
                    )
                };
                let episode_root = fetch_meta(&episode_url, &headers).await?;
                if let Some(ep_root) = &episode_root {
                    if has_non_null(ep_root, "overview") {
                        video.overview = jtext(ep_root.get("overview"));
                    }
                    if needs_episode_title && has_non_null(ep_root, "name") {
                        let ep_name = jtext(ep_root.get("name")).unwrap_or_default();
                        if !ep_name.trim().is_empty() {
                            video.episode_title = Some(ep_name);
                        }
                    }
                }
            }
            if needs_networks || needs_genres {
                let show_url = if bearer {
                    format!(
                        "{}/tv/{show_id}?append_to_response=credits",
                        tmdb_client::api_base()
                    )
                } else {
                    tmdb_url_for(
                        &tmdb_key,
                        bearer,
                        &format!("/tv/{show_id}"),
                        Some("append_to_response=credits,external_ids"),
                    )
                };
                let show_root = fetch_meta(&show_url, &headers).await?;
                if let Some(show_root) = show_root {
                    if needs_networks
                        && show_root.get("networks").map(Value::is_array).unwrap_or(false)
                    {
                        let networks = names_from_tmdb(&show_root, "networks");
                        if !networks.is_empty() {
                            set_json_list(&mut video.networks_json, &networks);
                        }
                    }
                    if needs_genres
                        && show_root.get("genres").map(Value::is_array).unwrap_or(false)
                    {
                        let genres = genres_from_tmdb(&show_root);
                        if !genres.is_empty() {
                            set_json_list(&mut video.genres_json, &genres);
                        }
                    }
                }
            }
        } else {
            debug!(
                "[EnsureTextMetadata] Unsupported type '{}' for video {}, skipping",
                type_, video_id
            );
            return Ok(());
        }
        persist_enriched_video(state, &video, None).await?;
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        warn!("[EnsureTextMetadata] Failed for video {}: {}", video_id, e);
    }
    locking_enriching_remove(video_id);
}

fn series_attempt_allowed(series_id: i64) -> bool {
    let now = now_ms();
    let mut attempts = match SERIES_ENRICHMENT_ATTEMPTS.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("VideoMetadataService: series attempts map poisoned; recovering");
            poisoned.into_inner()
        }
    };
    let last = attempts.get(&series_id).copied().unwrap_or(0);
    if now - last < SERIES_RETRY_COOLDOWN_MINUTES * 60 * 1000 {
        return false;
    }
    attempts.insert(series_id, now);
    true
}

pub async fn ensure_series_text_metadata(
    state: &AppState,
    series_id: i64,
) -> SeriesEnrichmentResult {
    let Some(mut series) = load_series_for_enrichment(state, series_id).await else {
        warn!("[EnsureSeriesTextMetadata] Series {} not found", series_id);
        return SeriesEnrichmentResult::Skipped;
    };
    let settings = provider_settings(state).await;
    if !settings.tmdb_enabled {
        info!(
            "[EnsureSeriesTextMetadata] TMDB disabled in settings, skipping series {}",
            series_id
        );
        return SeriesEnrichmentResult::Skipped;
    }
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if tmdb_key.trim().is_empty() {
        info!(
            "[EnsureSeriesTextMetadata] No TMDB API key available, skipping series {}",
            series_id
        );
        return SeriesEnrichmentResult::Skipped;
    }
    let needs_overview = blank_opt(&series.overview);
    let needs_genres = list_is_empty(&series.genres_json);
    let needs_networks = list_is_empty(&series.networks_json);
    let needs_directors = list_is_empty(&series.directors_json);
    let needs_writers = list_is_empty(&series.writers_json);
    let needs_cast = list_is_empty(&series.cast_json);
    let needs_rating = series.tmdb_rating.is_none();
    let needs_vote_count = series.vote_count.is_none();
    let needs_status = blank_opt(&series.status);
    let needs_tagline = blank_opt(&series.tagline);
    if !needs_overview
        && !needs_genres
        && !needs_networks
        && !needs_directors
        && !needs_writers
        && !needs_cast
        && !needs_rating
        && !needs_vote_count
        && !needs_status
        && !needs_tagline
    {
        info!(
            "[EnsureSeriesTextMetadata] Series {} already has all text metadata, skipping",
            series_id
        );
        return SeriesEnrichmentResult::AlreadyComplete;
    }
    let mut updated = false;
    let outcome: Result<SeriesEnrichmentResult, String> = async {
        let bearer = tmdb_client::is_bearer_token(&tmdb_key);
        let headers = auth_headers(&tmdb_key);
        let show_id: String;
        if let Some(id) = series.tmdb_id {
            show_id = id.to_string();
        } else {
            let Some(title) = (!series.title.trim().is_empty()).then(|| series.title.clone()) else {
                info!(
                    "[EnsureSeriesTextMetadata] Series {} has no title, skipping",
                    series_id
                );
                return Ok(SeriesEnrichmentResult::Skipped);
            };
            let search_query = crate::external_video_api::encode_query_component(&title);
            let year_suffix = series
                .release_year
                .map(|y| format!("&first_air_date_year={y}"))
                .unwrap_or_default();
            let search_url = tmdb_url_for(
                &tmdb_key,
                bearer,
                "/search/tv",
                Some(&format!("query={search_query}{year_suffix}")),
            );
            let search_root = fetch_meta(&search_url, &headers).await?;
            let Some(search_root) = search_root else {
                let miss_key = neg_key(&search_url);
                if enrichment_negative::is_blocked(miss_key.as_deref())
                    || !enrichment_negative::remember_transient(miss_key.as_deref())
                {
                    debug!(
                        "[EnsureSeriesTextMetadata] TMDB search cooling down for '{}'",
                        title
                    );
                } else {
                    warn!(
                        "[EnsureSeriesTextMetadata] TMDB search failed for '{}' - pausing retries for {}s",
                        title,
                        enrichment_negative::TRANSIENT_TTL_MS / 1000
                    );
                }
                return Ok(SeriesEnrichmentResult::Failed);
            };
            let results_empty = search_root
                .get("results")
                .and_then(Value::as_array)
                .map(|a| a.is_empty())
                .unwrap_or(true);
            if results_empty {
                let miss_key = neg_key(&search_url);
                if enrichment_negative::remember_empty(miss_key.as_deref()) {
                    info!(
                        "[EnsureSeriesTextMetadata] No TMDB results for series '{}' - pausing retries",
                        title
                    );
                } else {
                    debug!(
                        "[EnsureSeriesTextMetadata] Still no TMDB results for series '{}' (blocked)",
                        title
                    );
                }
                return Ok(SeriesEnrichmentResult::NoMatch);
            }
            let found = search_root
                .get("results")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .map(|first| jtext(first.get("id")).unwrap_or_default())
                .unwrap_or_default();
            match found.parse::<i64>() {
                Ok(v) => {
                    series.tmdb_id = Some(v);
                    updated = true;
                }
                Err(e) => warn!(
                    "[EnsureSeriesTextMetadata] Failed to parse showId '{}' for series '{}': {}",
                    found, title, e
                ),
            }
            show_id = found;
        }
        let detail_url = if bearer {
            format!(
                "{}/tv/{show_id}?append_to_response=credits",
                tmdb_client::api_base()
            )
        } else {
            tmdb_url_for(
                &tmdb_key,
                bearer,
                &format!("/tv/{show_id}"),
                Some("append_to_response=credits,external_ids"),
            )
        };
        let root = fetch_meta(&detail_url, &headers).await?;
        if root.is_none()
            && !enrichment_negative::is_blocked(neg_key(&detail_url).as_deref())
        {
            info!(
                "[EnsureSeriesTextMetadata] Failed to fetch TMDB details for series {}",
                series_id
            );
            return Ok(SeriesEnrichmentResult::Failed);
        }
        let Some(root) = root else {
            return Ok(SeriesEnrichmentResult::Failed);
        };
        if needs_overview && has_non_null(&root, "overview") {
            series.overview = jtext(root.get("overview"));
            updated = true;
        }
        if needs_tagline && has_non_null(&root, "tagline") {
            let tagline = jtext(root.get("tagline")).unwrap_or_default();
            if !tagline.trim().is_empty() {
                series.tagline = Some(tagline);
                updated = true;
            }
        }
        if needs_status && has_non_null(&root, "status") {
            series.status = jtext(root.get("status"));
            updated = true;
        }
        if needs_rating && has_key(&root, "vote_average") {
            let rating = jdouble(root.get("vote_average"));
            if rating > 0.0 {
                series.tmdb_rating = Some(rating);
                updated = true;
            }
        }
        if needs_vote_count && has_key(&root, "vote_count") {
            let vc = jint(root.get("vote_count"));
            if vc > 0 {
                series.vote_count = Some(vc);
                updated = true;
            }
        }
        if needs_genres && root.get("genres").map(Value::is_array).unwrap_or(false) {
            let genres = genres_from_tmdb(&root);
            if !genres.is_empty() {
                set_json_list(&mut series.genres_json, &genres);
                updated = true;
            }
        }
        if needs_networks
            && root.get("networks").map(Value::is_array).unwrap_or(false)
        {
            let networks = names_from_tmdb(&root, "networks");
            if !networks.is_empty() {
                set_json_list(&mut series.networks_json, &networks);
                updated = true;
            }
        }
        if let Some(credits) = root.get("credits") {
            if needs_directors
                && let Some(crew) = credits.get("crew").and_then(Value::as_array)
            {
                let mut showrunners: Vec<String> = Vec::new();
                for member in crew {
                    let job = jtext(member.get("job")).unwrap_or_default();
                    if job == "Executive Producer" || job == "Showrunner" || job == "Director" {
                        let name = jtext(member.get("name")).unwrap_or_default();
                        if !name.trim().is_empty() && !showrunners.contains(&name) {
                            showrunners.push(name);
                        }
                    }
                }
                if !showrunners.is_empty() {
                    set_json_list(&mut series.directors_json, &showrunners);
                    updated = true;
                }
            }
            if needs_writers
                && let Some(crew) = credits.get("crew").and_then(Value::as_array)
            {
                let mut writers: Vec<String> = Vec::new();
                for member in crew {
                    let job = jtext(member.get("job")).unwrap_or_default();
                    if job == "Writer" || job == "Screenplay" || job == "Story" {
                        let name = jtext(member.get("name")).unwrap_or_default();
                        if !name.trim().is_empty() && !writers.contains(&name) {
                            writers.push(name);
                        }
                    }
                }
                if !writers.is_empty() {
                    set_json_list(&mut series.writers_json, &writers);
                    updated = true;
                }
            }
            if needs_cast
                && let Some(cast) = credits.get("cast").and_then(Value::as_array)
            {
                let mut cast_list: Vec<String> = Vec::new();
                for actor in cast {
                    let name = jtext(actor.get("name")).unwrap_or_default();
                    if !name.trim().is_empty() {
                        cast_list.push(name);
                        if cast_list.len() >= 15 {
                            break;
                        }
                    }
                }
                if !cast_list.is_empty() {
                    set_json_list(&mut series.cast_json, &cast_list);
                    updated = true;
                }
            }
        }
        if series.release_date.is_none() && has_non_null(&root, "first_air_date") {
            series.release_date = jtext(root.get("first_air_date"));
            updated = true;
        }
        if series.release_year.is_none() && has_non_null(&root, "first_air_date") {
            let date = jtext(root.get("first_air_date")).unwrap_or_default();
            if let Some(year) = second_four(&date) {
                series.release_year = Some(year);
                updated = true;
            }
        }
        if series.original_language.is_none() && has_non_null(&root, "original_language") {
            series.original_language = jtext(root.get("original_language"));
            updated = true;
        }
        if updated {
            info!(
                "[EnsureSeriesTextMetadata] Updated metadata for '{}': overview={}, genres={}, networks={}, directors={}, writers={}, cast={}",
                series.title,
                if series.overview.is_some() { "set" } else { "none" },
                json_list(&series.genres_json).len(),
                json_list(&series.networks_json).len(),
                json_list(&series.directors_json).len(),
                json_list(&series.writers_json).len(),
                json_list(&series.cast_json).len()
            );
            persist_enriched_series(state, &series).await?;
        }
        Ok(SeriesEnrichmentResult::Success)
    }
    .await;
    match outcome {
        Ok(result) => result,
        Err(e) => {
            warn!(
                "[EnsureSeriesTextMetadata] Failed for series '{}': {}",
                series.title, e
            );
            SeriesEnrichmentResult::Failed
        }
    }
}

pub fn enrich_series_text_metadata_async(state: &AppState, series_id: i64) {
    // Cooldown + TMDB-enabled check are performed inside the spawned task so
    // this helper stays synchronous and callable from non-async contexts.
    let settings = state.settings.clone();
    let default_music = state.config.default_music_path.clone();
    let default_video = state.config.default_video_path.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        let enabled =
            match settings_repo::get_or_create_settings(&settings, &default_music, &default_video)
                .await
            {
                Ok(row) => ProviderSettings::from_row(&row).tmdb_enabled,
                Err(e) => {
                    warn!(
                        "[EnrichSeriesTextMetadataAsync] Could not load settings: {}",
                        e
                    );
                    false
                }
            };
        if !enabled {
            return;
        }
        let key = tmdb_client::api_key(&state_clone).await.unwrap_or_default();
        if key.trim().is_empty() {
            return;
        }
        if !series_attempt_allowed(series_id) {
            return;
        }
        let result = ensure_series_text_metadata(&state_clone, series_id).await;
        debug!(
            "[EnrichSeriesTextMetadataAsync] Series {} finished with {:?}",
            series_id, result
        );
    });
}

// ---------------------------------------------------------------- genre-only enrichment

pub async fn enrich_genres_only(state: &AppState, video_id: i64) {
    let Some((mut video, mut series)) = load_video_for_enrichment(state, video_id).await else {
        warn!("[EnrichGenresOnly] Video {} not found", video_id);
        return;
    };
    if !needs_category_enrichment(&video, series.as_ref()) {
        debug!(
            "[EnrichGenresOnly] Video {} ('{}') already has genres, skipping",
            video.id,
            fmt_opt(&video.title)
        );
        return;
    }
    info!(
        "[EnrichGenresOnly] Starting genre-only enrichment for video {} ('{}')",
        video.id,
        fmt_opt(&video.title)
    );
    let outcome: Result<(), String> = async {
        if is_episode_type(&video)
            && let Some(parent) = series.as_ref()
            && !list_is_empty(&parent.genres_json)
        {
            let genres = json_list(&parent.genres_json);
            set_json_list(&mut video.genres_json, &genres);
            info!(
                "[EnrichGenresOnly] Propagated {} genres from series '{}' to episode {}",
                genres.len(),
                parent.title,
                video.id
            );
            persist_enriched_video(state, &video, series.as_ref()).await?;
            return Ok(());
        }
        let settings = provider_settings(state).await;
        let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
        if settings.tmdb_enabled && !tmdb_key.trim().is_empty() {
            let genres = fetch_genres_from_tmdb(&mut video, &mut series, &tmdb_key).await?;
            if let Some(genres) = genres.filter(|g| !g.is_empty()) {
                set_json_list(&mut video.genres_json, &genres);
                info!(
                    "[EnrichGenresOnly] Fetched {} genres from TMDB for video {} ('{}')",
                    genres.len(),
                    video.id,
                    fmt_opt(&video.title)
                );
                persist_enriched_video(state, &video, series.as_ref()).await?;
                return Ok(());
            }
        }
        if settings.imdb_dev_enabled {
            let genres = fetch_genres_from_imdb_dev(state, &mut video, &mut series).await;
            if let Some(genres) = genres.filter(|g| !g.is_empty()) {
                set_json_list(&mut video.genres_json, &genres);
                info!(
                    "[EnrichGenresOnly] Fetched {} genres from IMDb Dev for video {} ('{}')",
                    genres.len(),
                    video.id,
                    fmt_opt(&video.title)
                );
                persist_enriched_video(state, &video, series.as_ref()).await?;
                return Ok(());
            }
        }
        warn!(
            "[EnrichGenresOnly] No genres found for video {} ('{}') from any provider",
            video.id,
            fmt_opt(&video.title)
        );
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        warn!(
            "[EnrichGenresOnly] Failed for video {} ('{}'): {}",
            video.id,
            fmt_opt(&video.title),
            e
        );
    }
}

fn parse_genres(root: Option<&Value>) -> Option<Vec<String>> {
    let root = root?;
    let items = root.get("genres")?.as_array()?;
    let mut genres = Vec::new();
    for g in items {
        if has_key(g, "name") {
            let name = jtext(g.get("name")).unwrap_or_default();
            if !name.trim().is_empty() {
                genres.push(name);
            }
        }
    }
    if genres.is_empty() {
        None
    } else {
        Some(genres)
    }
}

async fn fetch_genres_from_tmdb(
    video: &mut VideoRow,
    series: &mut Option<SeriesRow>,
    tmdb_key: &str,
) -> Result<Option<Vec<String>>, String> {
    let bearer = tmdb_client::is_bearer_token(tmdb_key);
    let headers = auth_headers(tmdb_key);
    if is_movie_type(video) {
        let mut tmdb_id: Option<String>;
        if non_blank_opt(&video.tmdb_id) {
            tmdb_id = video.tmdb_id.clone();
            debug!(
                "[EnrichGenresOnly] Using manual tmdbId={} for movie '{}', skipping TMDb search",
                fmt_opt(&tmdb_id),
                fmt_opt(&video.title)
            );
        } else {
            let Some(title) = video.title.clone() else {
                return Ok(None);
            };
            let query = crate::external_video_api::encode_query_component(&title);
            let year_suffix = video
                .release_year
                .map(|y| format!("&year={y}"))
                .unwrap_or_default();
            let search_url = tmdb_url_for(
                tmdb_key,
                bearer,
                "/search/movie",
                Some(&format!("query={query}{year_suffix}")),
            );
            let root = fetch_meta(&search_url, &headers).await?;
            let Some(root) = root else {
                return Ok(None);
            };
            let Some(first) = root
                .get("results")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
            else {
                return Ok(None);
            };
            let Some(found) = jtext_or_null(first.get("id")) else {
                return Ok(None);
            };
            if blank_opt(&video.tmdb_id) {
                video.tmdb_id = Some(found.clone());
            } else {
                debug!(
                    "[EnrichGenresOnly] Skipping tmdbId overwrite for movie '{}' - manual value {} retained",
                    fmt_opt(&video.title),
                    fmt_opt(&video.tmdb_id)
                );
            }
            tmdb_id = Some(found);
        }
        let id = tmdb_id.take().unwrap_or_default();
        let detail_url = if bearer {
            format!("{}/movie/{id}", tmdb_client::api_base())
        } else {
            format!("{}/movie/{id}?api_key={tmdb_key}", tmdb_client::api_base())
        };
        let root = fetch_meta(&detail_url, &headers).await?;
        return Ok(parse_genres(root.as_ref()));
    }
    if is_episode_type(video) {
        let mut show_id: Option<String>;
        if non_blank_opt(&video.tmdb_id) {
            show_id = video.tmdb_id.clone();
            debug!(
                "[EnrichGenresOnly] Using manual tmdbId={} for episode '{}', skipping TMDb search",
                fmt_opt(&show_id),
                fmt_opt(&video.series_title)
            );
        } else {
            let Some(series_title) = video.series_title.clone() else {
                return Ok(None);
            };
            let query = crate::external_video_api::encode_query_component(&series_title);
            let year_suffix = video
                .release_year
                .map(|y| format!("&first_air_date_year={y}"))
                .unwrap_or_default();
            let search_url = tmdb_url_for(
                tmdb_key,
                bearer,
                "/search/tv",
                Some(&format!("query={query}{year_suffix}")),
            );
            let root = fetch_meta(&search_url, &headers).await?;
            let Some(root) = root else {
                return Ok(None);
            };
            let Some(first) = root
                .get("results")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
            else {
                return Ok(None);
            };
            let Some(found) = jtext_or_null(first.get("id")) else {
                return Ok(None);
            };
            if blank_opt(&video.tmdb_id) {
                video.tmdb_id = Some(found.clone());
            } else {
                debug!(
                    "[EnrichGenresOnly] Skipping tmdbId overwrite for episode '{}' - manual value {} retained",
                    fmt_opt(&video.series_title),
                    fmt_opt(&video.tmdb_id)
                );
            }
            show_id = Some(found);
        }
        let id = show_id.take().unwrap_or_default();
        let show_url = if bearer {
            format!("{}/tv/{id}", tmdb_client::api_base())
        } else {
            tmdb_url_for(
                tmdb_key,
                bearer,
                &format!("/tv/{id}"),
                Some("append_to_response=credits,external_ids"),
            )
        };
        let root = fetch_meta(&show_url, &headers).await?;
        let genres = parse_genres(root.as_ref());
        if let Some(genres) = &genres
            && !genres.is_empty()
            && let Some(parent) = series.as_mut()
            && list_is_empty(&parent.genres_json)
        {
            set_json_list(&mut parent.genres_json, genres);
        }
        return Ok(genres);
    }
    Ok(None)
}

async fn fetch_genres_from_imdb_dev(
    state: &AppState,
    video: &mut VideoRow,
    series: &mut Option<SeriesRow>,
) -> Option<Vec<String>> {
    let outcome: Result<Option<Vec<String>>, String> = async {
        if blank_opt(&video.show_imdb_id) {
            video.show_imdb_id = find_series_imdb_id(state, video).await;
        }
        let series_id = video.show_imdb_id.clone();
        let mut target_id = if is_episode_type(video) {
            series_id.clone()
        } else {
            video.imdb_id.clone()
        };
        if blank_opt(&target_id) {
            target_id = series_id;
        }
        let Some(target_id) = target_id.filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        let url = format!("{}/titles/{target_id}", imdb_dev_api_base());
        let Some(root) = fetch_meta(&url, &[]).await? else {
            return Ok(None);
        };
        if has_key(&root, "errorMessage") {
            return Ok(None);
        }
        let Some(items) = root.get("genres").and_then(Value::as_array) else {
            return Ok(None);
        };
        let mut genres: Vec<String> = Vec::new();
        for g in items {
            let name = jtext(Some(g)).unwrap_or_default();
            if !name.trim().is_empty() {
                genres.push(name);
            }
        }
        if genres.is_empty() {
            return Ok(None);
        }
        if is_episode_type(video)
            && let Some(parent) = series.as_mut()
            && list_is_empty(&parent.genres_json)
        {
            set_json_list(&mut parent.genres_json, &genres);
        }
        Ok(Some(genres))
    }
    .await;
    match outcome {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "[EnrichGenresOnly] IMDb Dev genre fetch failed for video {}: {}",
                video.id, e
            );
            None
        }
    }
}

fn parse_json_list(raw: &str) -> Vec<String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

async fn propagate_series_genres_by_id(state: &AppState, series_id: i64) -> i64 {
    let series = match video_repo::find_series(&state.video_db, series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            warn!("[PropagateSeriesGenres] Series {} not found", series_id);
            return 0;
        }
        Err(e) => {
            warn!(
                "[PropagateSeriesGenres] Could not load series {}: {}",
                series_id, e
            );
            return 0;
        }
    };
    let genres = json_list(&series.genres_json);
    if genres.is_empty() {
        info!(
            "[PropagateSeriesGenres] Series {} ('{}') has no genres, nothing to propagate",
            series_id, series.title
        );
        return 0;
    }
    let episodes: Vec<(i64, Option<String>)> = match sqlx::query_as(
        "SELECT id, genres_json FROM video WHERE series_id = ?1 AND type = 'episode'",
    )
    .bind(series_id)
    .fetch_all(&state.video_db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!(
                "[PropagateSeriesGenres] Could not list episodes for series {}: {}",
                series_id, e
            );
            return 0;
        }
    };
    let mut updated: i64 = 0;
    let value = match serde_json::to_string(&genres) {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "[PropagateSeriesGenres] Could not serialize genres for series {}: {}",
                series_id, e
            );
            return 0;
        }
    };
    for (video_id, existing) in episodes {
        let existing_empty = match existing.as_deref() {
            None => true,
            Some(s) if s.trim().is_empty() => true,
            Some(s) => parse_json_list(s).is_empty(),
        };
        if !existing_empty {
            continue;
        }
        match sqlx::query("UPDATE video SET genres_json = ?2 WHERE id = ?1")
            .bind(video_id)
            .bind(&value)
            .execute(&state.video_db)
            .await
        {
            Ok(_) => updated += genres.len() as i64,
            Err(e) => warn!(
                "[PropagateSeriesGenres] Failed to update video {} genres: {}",
                video_id, e
            ),
        }
    }
    info!(
        "[PropagateSeriesGenres] Propagated {} genre rows from series {} ('{}') to episodes",
        updated, series_id, series.title
    );
    updated
}

pub async fn propagate_series_genres_to_episodes_by_title(
    state: &AppState,
    series_title: Option<&str>,
) -> i64 {
    let Some(title) = series_title.filter(|t| !t.trim().is_empty()) else {
        return 0;
    };
    match video_repo::find_series_by_title(&state.video_db, title).await {
        Ok(Some(series)) => propagate_series_genres_by_id(state, series.id).await,
        Ok(None) => {
            warn!(
                "[PropagateSeriesGenres] No series found for title '{}'",
                title
            );
            0
        }
        Err(e) => {
            warn!(
                "[PropagateSeriesGenres] Could not look up series '{}': {}",
                title, e
            );
            0
        }
    }
}

pub async fn propagate_series_genres_to_episodes(state: &AppState, series_id: i64) -> i64 {
    propagate_series_genres_by_id(state, series_id).await
}

// ---------------------------------------------------------------- release-date-only enrichment

pub async fn enrich_release_date_only(state: &AppState, video_id: i64) {
    let Some((mut video, _series)) = load_video_for_enrichment(state, video_id).await else {
        warn!("[EnrichReleaseDate] Video {} not found", video_id);
        return;
    };
    if !needs_release_date_enrichment(&video) {
        debug!(
            "[EnrichReleaseDate] Video {} ('{}') already has a release date, skipping",
            video.id,
            fmt_opt(&video.title)
        );
        return;
    }
    let settings = provider_settings(state).await;
    if !settings.tmdb_enabled {
        info!(
            "[EnrichReleaseDate] TMDB disabled in settings, skipping release-date enrichment for video {}",
            video.id
        );
        return;
    }
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if tmdb_key.trim().is_empty() {
        warn!(
            "[EnrichReleaseDate] No TMDB API key available, skipping video {}",
            video.id
        );
        return;
    }
    let outcome: Result<(), String> = async {
        let bearer = tmdb_client::is_bearer_token(&tmdb_key);
        let headers = auth_headers(&tmdb_key);
        let id = video.tmdb_id.clone().unwrap_or_default();
        let url = if bearer {
            format!("{}/movie/{id}", tmdb_client::api_base())
        } else {
            format!("{}/movie/{id}?api_key={tmdb_key}", tmdb_client::api_base())
        };
        let root = fetch_meta(&url, &headers).await?;
        let Some(root) = root else {
            warn!(
                "[EnrichReleaseDate] Failed to fetch movie details for tmdbId={}",
                id
            );
            return Ok(());
        };
        if has_non_null(&root, "release_date") {
            let date = jtext(root.get("release_date")).unwrap_or_default();
            if !date.trim().is_empty() {
                if video.release_year.is_none()
                    && let Some(year) = second_four(&date)
                {
                    video.release_year = Some(year);
                }
                video.release_date = Some(date.clone());
                info!(
                    "[EnrichReleaseDate] Set releaseDate={} for video {} ('{}')",
                    date,
                    video.id,
                    fmt_opt(&video.title)
                );
                persist_enriched_video(state, &video, None).await?;
                return Ok(());
            }
        }
        warn!(
            "[EnrichReleaseDate] No release_date in TMDB response for video {} ('{}')",
            video.id,
            fmt_opt(&video.title)
        );
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        warn!(
            "[EnrichReleaseDate] Failed for video {} ('{}'): {}",
            video.id,
            fmt_opt(&video.title),
            e
        );
    }
}

// ================================================================ VideoService override helpers (M35)

async fn find_series_ci_then_exact(
    state: &AppState,
    series_title: &str,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    if let Some(series) =
        video_repo::find_series_by_title_case_insensitive(&state.video_db, series_title).await?
    {
        return Ok(Some(series));
    }
    video_repo::find_series_by_title(&state.video_db, series_title).await
}

fn video_series_title(video: &VideoRow) -> Option<String> {
    video.series_title.clone().filter(|s| !s.trim().is_empty())
}

/// `VideoService.propagateShowImdbId`: copies the show IMDb id to the parent
/// Series (when blank) and every active episode with a blank `showImdbId`.
pub async fn propagate_show_imdb_id(state: &AppState, video: &VideoRow, show_imdb_id: &str) -> i64 {
    if show_imdb_id.trim().is_empty() {
        return 0;
    }
    let id = show_imdb_id.trim();
    let mut series_title = video_series_title(video);
    if series_title.is_none()
        && let Some(series_id) = video.series_id
    {
        match video_repo::find_series(&state.video_db, series_id).await {
            Ok(Some(series)) => series_title = Some(series.title),
            Ok(None) => {}
            Err(e) => warn!(
                "Could not resolve series for video {} while propagating show IMDb id: {}",
                video.id, e
            ),
        }
    }
    let Some(series_title) = series_title else {
        return 0;
    };
    match find_series_ci_then_exact(state, &series_title).await {
        Ok(Some(mut series)) => {
            if blank_opt(&series.imdb_id) {
                series.imdb_id = Some(id.to_string());
                let fields = SeriesFields::from_row(&series);
                match video_repo::update_series_fields(&state.video_db, series.id, &fields).await {
                    Ok(_) => info!(
                        "Set Series.imdbId for '{}' to {} (propagated from video {})",
                        series_title, id, video.id
                    ),
                    Err(e) => error!("Could not set Series.imdbId for '{}': {}", series_title, e),
                }
            }
        }
        Ok(None) => {}
        Err(e) => error!("Could not set Series.imdbId for '{}': {}", series_title, e),
    }
    let episodes = match video_repo::find_episodes_for_series(&state.video_db, &series_title).await
    {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Could not list episodes for '{}' while propagating show IMDb id: {}",
                series_title, e
            );
            return 0;
        }
    };
    let mut filled = 0i64;
    for mut ep in episodes {
        if blank_opt(&ep.show_imdb_id) {
            ep.show_imdb_id = Some(id.to_string());
            ep.date_modified = Some(jmedia_db::music_repo::now_local_iso());
            match video_repo::update_video(&state.video_db, &ep).await {
                Ok(()) => filled += 1,
                Err(e) => error!(
                    "Could not propagate show IMDb id to episode {}: {}",
                    ep.id, e
                ),
            }
        }
    }
    info!(
        "Propagated show IMDb id {} to {} episode(s) of '{}'",
        id, filled, series_title
    );
    filled
}

/// `VideoService.propagateSeriesTmdbId`: copies a show TMDb id to the Series
/// (when blank and numeric) and every active episode with a blank `tmdbId`.
pub async fn propagate_series_tmdb_id(state: &AppState, video: &VideoRow, tmdb_id: &str) -> i64 {
    if tmdb_id.trim().is_empty() {
        return 0;
    }
    let id = tmdb_id.trim();
    let mut series_title = video_series_title(video);
    if series_title.is_none()
        && let Some(series_id) = video.series_id
    {
        match video_repo::find_series(&state.video_db, series_id).await {
            Ok(Some(series)) => series_title = Some(series.title),
            Ok(None) => {}
            Err(e) => warn!(
                "Could not resolve series for video {} while propagating TMDb id: {}",
                video.id, e
            ),
        }
    }
    let Some(series_title) = series_title else {
        return 0;
    };
    match id.parse::<i64>() {
        Ok(numeric) => match find_series_ci_then_exact(state, &series_title).await {
            Ok(Some(mut series)) => {
                if series.tmdb_id.is_none() {
                    series.tmdb_id = Some(numeric);
                    let fields = SeriesFields::from_row(&series);
                    match video_repo::update_series_fields(&state.video_db, series.id, &fields)
                        .await
                    {
                        Ok(_) => info!(
                            "Set Series.tmdbId for '{}' to {} (propagated from video {})",
                            series_title, numeric, video.id
                        ),
                        Err(e) => {
                            error!("Could not set Series.tmdbId for '{}': {}", series_title, e)
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => error!("Could not set Series.tmdbId for '{}': {}", series_title, e),
        },
        Err(_) => warn!(
            "Series TMDb id '{}' for '{}' is not numeric; episodes updated, Series row left alone",
            id, series_title
        ),
    }
    let episodes = match video_repo::find_episodes_for_series(&state.video_db, &series_title).await
    {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Could not list episodes for '{}' while propagating TMDb id: {}",
                series_title, e
            );
            return 0;
        }
    };
    let mut filled = 0i64;
    for mut ep in episodes {
        if blank_opt(&ep.tmdb_id) {
            ep.tmdb_id = Some(id.to_string());
            ep.date_modified = Some(jmedia_db::music_repo::now_local_iso());
            match video_repo::update_video(&state.video_db, &ep).await {
                Ok(()) => filled += 1,
                Err(e) => error!(
                    "Could not propagate series TMDb id to episode {}: {}",
                    ep.id, e
                ),
            }
        }
    }
    info!(
        "Propagated series TMDb id {} to {} episode(s) of '{}'",
        id, filled, series_title
    );
    filled
}

/// `VideoService.propagateSeasonNumber`: corrects unseasoned episodes in the
/// same directory as the corrected file.
pub async fn propagate_season_number(
    state: &AppState,
    video: &VideoRow,
    season_number: i64,
) -> i64 {
    if season_number <= 0 {
        return 0;
    }
    let Some(path) = video.path.clone().filter(|p| !p.trim().is_empty()) else {
        return 0;
    };
    let Some(raw_slash) = path.rfind(['/', '\\']) else {
        return 0;
    };
    if raw_slash == 0 {
        return 0;
    }
    let raw_folder = path[..=raw_slash].to_string();
    let lower_folder = raw_folder.replace('\\', "/").to_lowercase();
    let filter_title = video.series_title.clone().filter(|s| !s.trim().is_empty());
    let candidates =
        match video_repo::list_episodes_missing_season(&state.video_db, filter_title.as_deref())
            .await
        {
            Ok(v) => v,
            Err(e) => {
                error!(
                    "Season propagation: could not list episodes of '{}': {}",
                    raw_folder, e
                );
                return 0;
            }
        };
    let mut filled = 0i64;
    for mut ep in candidates {
        let Some(ep_path) = ep.path.as_deref() else {
            continue;
        };
        let Some(sibling_slash) = ep_path.rfind(['/', '\\']) else {
            continue;
        };
        if sibling_slash == 0 {
            continue;
        }
        let sibling_folder = ep_path[..=sibling_slash].replace('\\', "/").to_lowercase();
        if sibling_folder != lower_folder {
            continue;
        }
        ep.season_number = Some(season_number);
        ep.season_manually_edited = true;
        ep.date_modified = Some(jmedia_db::music_repo::now_local_iso());
        match video_repo::update_video(&state.video_db, &ep).await {
            Ok(()) => filled += 1,
            Err(e) => error!(
                "Season propagation: could not update episode {}: {}",
                ep.id, e
            ),
        }
    }
    info!(
        "Propagated season {} to {} episode(s) in '{}'",
        season_number, filled, raw_folder
    );
    filled
}

// ---------------------------------------------------------------- verification preview

const PREVIEW_KEYS: [&str; 8] = [
    "title",
    "seriesTitle",
    "episodeTitle",
    "seasonNumber",
    "episodeNumber",
    "imdbId",
    "showImdbId",
    "tmdbId",
];

fn preview_current_fields(video: &VideoRow) -> HashMap<&'static str, Value> {
    let str_or_null = |v: &Option<String>| v.clone().map(Value::String).unwrap_or(Value::Null);
    let mut map: HashMap<&'static str, Value> = HashMap::new();
    map.insert("title", str_or_null(&video.title));
    map.insert("seriesTitle", str_or_null(&video.series_title));
    map.insert("episodeTitle", str_or_null(&video.episode_title));
    map.insert(
        "seasonNumber",
        video.season_number.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    map.insert(
        "episodeNumber",
        video
            .episode_number
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    map.insert("imdbId", str_or_null(&video.imdb_id));
    map.insert("showImdbId", str_or_null(&video.show_imdb_id));
    map.insert("tmdbId", str_or_null(&video.tmdb_id));
    map
}

fn preview_field_json(current: &Value, fetched: &Value) -> Value {
    let different = match (current.is_null(), fetched.is_null()) {
        (true, true) => false,
        (true, false) | (false, true) => true,
        (false, false) => current != fetched,
    };
    let empty = |v: &Value| match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    };
    json!({
        "current": current,
        "fetched": fetched,
        "different": different,
        "currentEmpty": empty(current),
        "fetchedEmpty": empty(fetched),
    })
}

async fn preview_episode_fields(
    state: &AppState,
    video: &VideoRow,
    fetched: &mut HashMap<&'static str, Value>,
    tmdb_key: &str,
    settings: &ProviderSettings,
) {
    let Some(series_name) = video.series_title.clone().filter(|s| !s.trim().is_empty()) else {
        return;
    };
    let (Some(season), Some(ep)) = (video.season_number, video.episode_number) else {
        return;
    };
    if settings.tmdb_enabled && !tmdb_key.trim().is_empty() {
        let bearer = tmdb_client::is_bearer_token(tmdb_key);
        let headers = auth_headers(tmdb_key);
        let encoded = crate::external_video_api::encode_query_component(&series_name);
        let year_suffix = video
            .release_year
            .map(|y| format!("&first_air_date_year={y}"))
            .unwrap_or_default();
        let search_url = tmdb_url_for(
            tmdb_key,
            bearer,
            "/search/tv",
            Some(&format!("query={encoded}{year_suffix}")),
        );
        match fetch_meta(&search_url, &headers).await {
            Err(e) => warn!(
                "TMDB preview failed for {} S{}E{}: {}",
                series_name, season, ep, e
            ),
            Ok(None) => {}
            Ok(Some(root)) => {
                let show_id = root
                    .get("results")
                    .and_then(Value::as_array)
                    .and_then(|r| r.first())
                    .map(|first| jtext(first.get("id")).unwrap_or_default())
                    .unwrap_or_default();
                if !show_id.trim().is_empty() {
                    fetched.insert("tmdbId", Value::String(show_id.clone()));
                    let ep_url = tmdb_url_for(
                        tmdb_key,
                        bearer,
                        &format!("/tv/{show_id}/season/{season}/episode/{ep}"),
                        Some("append_to_response=credits,images"),
                    );
                    match fetch_meta(&ep_url, &headers).await {
                        Err(e) => warn!(
                            "TMDB preview failed for {} S{}E{}: {}",
                            series_name, season, ep, e
                        ),
                        Ok(None) => {}
                        Ok(Some(ep_root)) => {
                            if has_key(&ep_root, "name") {
                                fetched.insert(
                                    "episodeTitle",
                                    Value::String(jtext(ep_root.get("name")).unwrap_or_default()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if settings.imdb_dev_enabled {
        let outcome: Result<(), String> = async {
            let show_imdb = find_series_imdb_id(state, video).await;
            if let Some(show_imdb) = show_imdb.filter(|s| !s.trim().is_empty()) {
                fetched.insert("showImdbId", Value::String(show_imdb.clone()));
                let ep_list_url = format!("{}/titles/{show_imdb}/episodes", imdb_dev_api_base());
                if let Some(root) = fetch_meta(&ep_list_url, &[]).await?
                    && let Some(episodes) = root.get("episodes").and_then(Value::as_array)
                {
                    for ep_node in episodes {
                        let ep_season = jtext(ep_node.get("season")).unwrap_or_default();
                        let ep_num = jint(ep_node.get("episodeNumber"));
                        if season.to_string() == ep_season && ep_num == ep {
                            let ep_title = jtext(ep_node.get("title")).unwrap_or_default();
                            if !ep_title.trim().is_empty() {
                                fetched.insert("episodeTitle", Value::String(ep_title));
                            }
                            let ep_id = jtext(ep_node.get("id")).unwrap_or_default();
                            if !ep_id.trim().is_empty() {
                                fetched.insert("imdbId", Value::String(ep_id));
                            }
                            break;
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            warn!("IMDb Dev preview failed for {}: {}", video.id, e);
        }
    }
}

async fn preview_movie_fields(
    state: &AppState,
    video: &VideoRow,
    fetched: &mut HashMap<&'static str, Value>,
    tmdb_key: &str,
    settings: &ProviderSettings,
) {
    let _ = state;
    if !settings.tmdb_enabled || tmdb_key.trim().is_empty() {
        return;
    }
    let bearer = tmdb_client::is_bearer_token(tmdb_key);
    let headers = auth_headers(tmdb_key);
    let title = video
        .title
        .clone()
        .unwrap_or_else(|| video.filename.clone().unwrap_or_default());
    let query = crate::external_video_api::encode_query_component(&title);
    let year_suffix = video
        .release_year
        .map(|y| format!("&year={y}"))
        .unwrap_or_default();
    let search_url = tmdb_url_for(
        tmdb_key,
        bearer,
        "/search/movie",
        Some(&format!("query={query}{year_suffix}")),
    );
    match fetch_meta(&search_url, &headers).await {
        Err(e) => warn!("TMDB movie preview failed for {}: {}", video.id, e),
        Ok(None) => {}
        Ok(Some(root)) => {
            let found_id = root
                .get("results")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
                .map(|first| jtext(first.get("id")).unwrap_or_default())
                .unwrap_or_default();
            if !found_id.trim().is_empty() {
                fetched.insert("tmdbId", Value::String(found_id.clone()));
                let detail_url = tmdb_url_for(
                    tmdb_key,
                    bearer,
                    &format!("/movie/{found_id}"),
                    Some("append_to_response=credits,release_dates,images"),
                );
                match fetch_meta(&detail_url, &headers).await {
                    Err(e) => warn!("TMDB movie preview failed for {}: {}", video.id, e),
                    Ok(None) => {}
                    Ok(Some(detail_root)) => {
                        if has_key(&detail_root, "imdb_id") {
                            fetched.insert(
                                "imdbId",
                                Value::String(
                                    jtext(detail_root.get("imdb_id")).unwrap_or_default(),
                                ),
                            );
                        }
                    }
                }
            }
        }
    }
}

/// `VideoMetadataService.previewEnrichment`: builds the verification preview
/// without persisting anything. `title_blind` is accepted for signature parity
/// (the Java implementation does not branch on it).
pub async fn preview_enrichment(state: &AppState, video: &VideoRow, _title_blind: bool) -> Value {
    let current = preview_current_fields(video);
    let mut fetched: HashMap<&'static str, Value> =
        PREVIEW_KEYS.iter().map(|k| (*k, Value::Null)).collect();
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if tmdb_key.trim().is_empty() {
        warn!("No TMDB API key available, preview will be limited");
    }
    let settings = provider_settings(state).await;
    if is_episode_type(video) {
        preview_episode_fields(state, video, &mut fetched, &tmdb_key, &settings).await;
    } else if is_movie_type(video) {
        preview_movie_fields(state, video, &mut fetched, &tmdb_key, &settings).await;
    }
    let mut fields: HashMap<&'static str, Value> = HashMap::new();
    let mut has_differences = false;
    for key in PREVIEW_KEYS {
        let cur = current.get(key).cloned().unwrap_or(Value::Null);
        let fet = fetched.get(key).cloned().unwrap_or(Value::Null);
        let field = preview_field_json(&cur, &fet);
        if field
            .get("different")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            has_differences = true;
        }
        fields.insert(key, field);
    }
    let mut obj = serde_json::Map::new();
    obj.insert("videoId".to_string(), json!(video.id));
    obj.insert("filename".to_string(), json!(video.filename));
    obj.insert("type".to_string(), json!(video.video_type));
    for key in PREVIEW_KEYS {
        if let Some(field) = fields.remove(key) {
            obj.insert(key.to_string(), field);
        }
    }
    obj.insert("hasDifferences".to_string(), json!(has_differences));
    Value::Object(obj)
}

// ---------------------------------------------------------------- search-and-enrich

#[derive(Debug, Clone)]
pub struct SearchEnrichResult {
    pub video: VideoRow,
    pub show_imdb_episodes: i64,
    pub tmdb_episodes: i64,
    pub season_episodes: i64,
}

/// `VideoService.applySearchEnrichOverrides`: persists explicit user overrides,
/// cascades ids/season to siblings, then runs a full enrichment pass.
#[allow(clippy::too_many_arguments)]
pub async fn apply_search_enrich_overrides(
    state: &AppState,
    id: i64,
    title: Option<&str>,
    series_title: Option<&str>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    imdb_id: Option<&str>,
    show_imdb_id: Option<&str>,
    tmdb_id: Option<&str>,
) -> Result<Option<SearchEnrichResult>, String> {
    let Some(mut video) = video_repo::find_video(&state.video_db, id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
        video.title = Some(t.to_string());
    }
    if let Some(st) = series_title.filter(|s| !s.trim().is_empty()) {
        video.series_title = Some(st.to_string());
    }
    let mut season_applied: Option<i64> = None;
    if let Some(season) = season_number.filter(|n| *n > 0) {
        video.season_number = Some(season);
        video.season_manually_edited = true;
        season_applied = Some(season);
    }
    if let Some(ep) = episode_number.filter(|n| *n > 0) {
        video.episode_number = Some(ep);
    }
    if let Some(id_str) = imdb_id.filter(|s| !s.trim().is_empty()) {
        video.imdb_id = Some(id_str.to_string());
    }
    let mut applied_tmdb: Option<String> = None;
    if let Some(id_str) = tmdb_id.filter(|s| !s.trim().is_empty()) {
        video.tmdb_id = Some(id_str.to_string());
        applied_tmdb = Some(id_str.to_string());
    }
    let mut applied_show: Option<String> = None;
    if let Some(id_str) = show_imdb_id.filter(|s| !s.trim().is_empty()) {
        video.show_imdb_id = Some(id_str.to_string());
        applied_show = Some(id_str.to_string());
    }
    video.date_modified = Some(jmedia_db::music_repo::now_local_iso());
    video_repo::update_video(&state.video_db, &video)
        .await
        .map_err(|e| format!("video update failed: {e}"))?;
    let mut show_imdb_filled = 0i64;
    let mut tmdb_filled = 0i64;
    let mut season_filled = 0i64;
    if is_episode_type(&video) {
        if let Some(season) = season_applied {
            season_filled = propagate_season_number(state, &video, season).await;
        }
        if let Some(tmdb) = applied_tmdb {
            tmdb_filled = propagate_series_tmdb_id(state, &video, &tmdb).await;
        }
        if let Some(show) = applied_show {
            show_imdb_filled = propagate_show_imdb_id(state, &video, &show).await;
        }
    }
    fetch_and_enrich_metadata(state, id).await;
    let reloaded = video_repo::find_video(&state.video_db, id)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or(video);
    Ok(Some(SearchEnrichResult {
        video: reloaded,
        show_imdb_episodes: show_imdb_filled,
        tmdb_episodes: tmdb_filled,
        season_episodes: season_filled,
    }))
}

// ---------------------------------------------------------------- verification apply

fn selection_string(value: &Value) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        other => Err(format!("Cannot cast {other} to String")),
    }
}

fn selection_number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

/// `VideoService.applyVerificationSelections`: applies the chosen field values
/// and cascades show ids / season numbers to sibling episodes.
pub async fn apply_verification_selections(
    state: &AppState,
    id: i64,
    selections: &Value,
) -> Result<Option<VideoRow>, String> {
    let Some(mut video) = video_repo::find_video(&state.video_db, id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let Some(obj) = selections.as_object() else {
        return Err("selections is not a JSON object".to_string());
    };
    if let Some(value) = obj.get("title") {
        video.title = selection_string(value)?;
        if let Some(flag) = obj.get("_titleManual") {
            video.title_manually_edited = flag.as_bool() == Some(true);
        }
    }
    if let Some(value) = obj.get("seriesTitle") {
        video.series_title = selection_string(value)?;
        if let Some(flag) = obj.get("_seriesTitleManual") {
            video.series_title_manually_edited = flag.as_bool() == Some(true);
        }
    }
    if let Some(value) = obj.get("episodeTitle") {
        video.episode_title = selection_string(value)?;
    }
    if let Some(value) = obj.get("seasonNumber") {
        video.season_number = selection_number(value);
    }
    if let Some(value) = obj.get("episodeNumber") {
        video.episode_number = selection_number(value);
    }
    if let Some(value) = obj.get("imdbId") {
        video.imdb_id = selection_string(value)?;
    }
    if let Some(value) = obj.get("showImdbId") {
        video.show_imdb_id = selection_string(value)?;
    }
    if let Some(value) = obj.get("tmdbId") {
        video.tmdb_id = selection_string(value)?;
    }
    video.date_modified = Some(jmedia_db::music_repo::now_local_iso());
    video_repo::update_video(&state.video_db, &video)
        .await
        .map_err(|e| format!("video update failed: {e}"))?;
    if is_episode_type(&video) {
        let show_id = obj.get("showImdbId").and_then(|v| v.as_str());
        if let Some(show_id) = show_id.filter(|s| !s.trim().is_empty()) {
            propagate_show_imdb_id(state, &video, show_id).await;
        }
        let tmdb = obj.get("tmdbId").and_then(|v| v.as_str());
        if let Some(tmdb) = tmdb.filter(|s| !s.trim().is_empty()) {
            propagate_series_tmdb_id(state, &video, tmdb).await;
        }
        if obj.contains_key("seasonNumber")
            && let Some(season) = video.season_number.filter(|n| *n > 0)
        {
            propagate_season_number(state, &video, season).await;
        }
    }
    let reloaded = video_repo::find_video(&state.video_db, id)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or(video);
    Ok(Some(reloaded))
}

// ---------------------------------------------------------------- series update + refetch + images

fn is_id_changed_i64(incoming: Option<i64>, stored: Option<&str>) -> bool {
    match (incoming, stored.map(str::trim).filter(|s| !s.is_empty())) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(value), Some(stored)) => value.to_string() != stored,
    }
}

/// `VideoService.updateSeriesAndRefetchMetadata`: clears API-derived text and
/// media images for every episode, applies the supplied ids, resets enrichment
/// status to NOT_ATTEMPTED and queues the episodes for background enrichment.
pub async fn update_series_and_refetch_metadata(
    state: &AppState,
    series_title: Option<&str>,
    poster_path: Option<&str>,
    backdrop_path: Option<&str>,
    show_imdb_id: Option<&str>,
    tvdb_id: Option<i64>,
    tmdb_id: Option<i64>,
) -> i64 {
    let Some(series_title) = series_title else {
        return 0;
    };
    let videos = match video_repo::find_episodes_for_series(&state.video_db, series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Failed to load episodes for series '{}': {}",
                series_title, e
            );
            return 0;
        }
    };
    let mut queued = 0i64;
    for mut v in videos {
        let show_changed = is_id_changed_str(show_imdb_id, v.show_imdb_id.as_deref());
        let tvdb_changed = is_id_changed_i64(tvdb_id, v.tvdb_id.as_deref());
        let tmdb_changed = is_id_changed_i64(tmdb_id, v.tmdb_id.as_deref());
        if show_changed || tvdb_changed || tmdb_changed {
            let old_show = v.show_imdb_id.clone();
            let old_tvdb = v.tvdb_id.clone();
            let old_tmdb = v.tmdb_id.clone();
            let new_show = if show_changed {
                show_imdb_id
                    .map(|s| s.trim().to_string())
                    .or(old_show.clone())
            } else {
                old_show.clone()
            };
            let new_tvdb = if tvdb_changed {
                tvdb_id.map(|v| v.to_string())
            } else {
                old_tvdb.clone()
            };
            let new_tmdb = if tmdb_changed {
                tmdb_id.map(|v| v.to_string())
            } else {
                old_tmdb.clone()
            };
            info!(
                "Clearing intro/outro/recap markers for video {} (series='{}' S{}E{}) due to ID change: showImdbId '{}'->'{}', tvdbId '{}'->'{}', tmdbId '{}'->'{}'",
                v.id,
                series_title,
                fmt_opt(&v.season_number),
                fmt_opt(&v.episode_number),
                fmt_opt(&old_show),
                fmt_opt(&new_show),
                fmt_opt(&old_tvdb),
                fmt_opt(&new_tvdb),
                fmt_opt(&old_tmdb),
                fmt_opt(&new_tmdb)
            );
            v.intro_start = None;
            v.intro_end = None;
            v.outro_start = None;
            v.outro_end = None;
            v.recap_start = None;
            v.recap_end = None;
            evict_no_data_cache(Some(v.id));
            enrichment_negative::evict_containing(old_tmdb.as_deref());
            enrichment_negative::evict_containing(new_tmdb.as_deref());
            enrichment_negative::evict_containing(old_show.as_deref());
            enrichment_negative::evict_containing(new_show.as_deref());
        }
        info!(
            "Clearing API-derived text for video {} (series='{}' S{}E{}) for full refresh: episodeTitle, overview{}",
            v.id,
            series_title,
            fmt_opt(&v.season_number),
            fmt_opt(&v.episode_number),
            if v.title_manually_edited {
                ""
            } else {
                ", title"
            }
        );
        v.episode_title = None;
        v.overview = None;
        if !v.title_manually_edited {
            v.title = None;
        }
        if let Some(p) = poster_path.filter(|p| !p.trim().is_empty()) {
            v.poster_path = Some(p.to_string());
        }
        if let Some(p) = backdrop_path.filter(|p| !p.trim().is_empty()) {
            v.backdrop_path = Some(p.to_string());
        }
        if let Some(p) = show_imdb_id.filter(|p| !p.trim().is_empty()) {
            v.show_imdb_id = Some(p.to_string());
        }
        if let Some(id) = tvdb_id {
            v.tvdb_id = Some(id.to_string());
        }
        if let Some(id) = tmdb_id {
            v.tmdb_id = Some(id.to_string());
        }
        v.date_modified = Some(jmedia_db::music_repo::now_local_iso());
        v.enrichment_status = Some(ENRICHMENT_STATUS_NOT_ATTEMPTED.to_string());
        if let Err(e) = video_repo::update_video(&state.video_db, &v).await {
            error!(
                "Failed to reset metadata for video {} of series '{}': {}",
                v.id, series_title, e
            );
            continue;
        }
        match delete_video_media_images(state, v.id).await {
            Ok(()) => {
                v.poster_path = None;
                v.backdrop_path = None;
                v.logo_path = None;
                v.hero_path = None;
                v.still_path = None;
                v.fanart_path = None;
                if let Err(e) = video_repo::update_video(&state.video_db, &v).await {
                    warn!(
                        "Failed to clear media image fields for video {}: {}",
                        v.id, e
                    );
                }
            }
            Err(e) => warn!("Failed to delete media images for video {}: {}", v.id, e),
        }
        state.video_enrichment.queue_video(v.id);
        queued += 1;
    }
    match video_repo::find_series_by_title(&state.video_db, series_title).await {
        Ok(Some(mut series)) => {
            let mut changed = false;
            if series.overview.is_some() {
                info!(
                    "Clearing API-derived series overview for '{}' for full refresh",
                    series_title
                );
                series.overview = None;
                changed = true;
            }
            if let Some(id) = tvdb_id {
                series.tvdb_id = Some(id);
                changed = true;
            }
            if let Some(id) = tmdb_id {
                series.tmdb_id = Some(id);
                changed = true;
            }
            if changed {
                let fields = SeriesFields::from_row(&series);
                if let Err(e) =
                    video_repo::update_series_fields(&state.video_db, series.id, &fields).await
                {
                    error!(
                        "Failed to clear series overview for '{}': {}",
                        series_title, e
                    );
                } else {
                    if let Some(id) = tvdb_id {
                        info!(
                            "Updated Series.tvdbId for '{}' to {} (refetch path)",
                            series_title, id
                        );
                    }
                    if let Some(id) = tmdb_id {
                        info!(
                            "Updated Series.tmdbId for '{}' to {} (refetch path)",
                            series_title, id
                        );
                    }
                }
            }
        }
        Ok(None) => {}
        Err(e) => error!(
            "Failed to clear series overview for '{}': {}",
            series_title, e
        ),
    }
    info!(
        "Updated series metadata and queued {} episodes for background enrichment for '{}'",
        queued, series_title
    );
    queued
}

async fn delete_video_media_images(state: &AppState, video_id: i64) -> Result<(), String> {
    let dir = state.thumbs.thumbnail_dir().await;
    for kind in ["poster", "backdrop", "logo", "hero", "still"] {
        for ext in [".webp", ".jpg", ".png", ".gif"] {
            let path = dir.join(format!("{video_id}_{kind}{ext}"));
            if tokio::fs::metadata(&path).await.is_ok() {
                tokio::fs::remove_file(&path)
                    .await
                    .map_err(|e| format!("{e}"))?;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefetchStatus {
    NotFound,
    BadRequest,
    Ok,
    Error,
}

#[derive(Debug, Clone)]
pub struct RefetchImagesResult {
    pub status: RefetchStatus,
    pub message: String,
}

/// `VideoService.refetchSeriesImages`: force-downloads fresh TMDb artwork for
/// the first episode of a series and applies the new local paths to every episode.
pub async fn refetch_series_images(state: &AppState, series_title: &str) -> RefetchImagesResult {
    let episodes = match video_repo::find_episodes_for_series(&state.video_db, series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Failed to refetch images for series '{}': {}",
                series_title, e
            );
            return RefetchImagesResult {
                status: RefetchStatus::Error,
                message: format!("Failed to refetch images: {e}"),
            };
        }
    };
    if episodes.is_empty() {
        return RefetchImagesResult {
            status: RefetchStatus::NotFound,
            message: "Series not found".to_string(),
        };
    }
    let representative = &episodes[0];
    let type_ = representative
        .video_type
        .clone()
        .unwrap_or_else(|| "episode".to_string());
    let title: Option<String> =
        if type_.eq_ignore_ascii_case("episode") && representative.series_title.is_some() {
            representative.series_title.clone()
        } else {
            representative
                .title
                .clone()
                .or_else(|| representative.series_title.clone())
        };
    let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
        return RefetchImagesResult {
            status: RefetchStatus::BadRequest,
            message: "No title available for image fetch".to_string(),
        };
    };
    let outcome: Result<i64, String> = async {
        let tmdb_images = crate::metadata_images::fetch_media_images(
            state,
            &type_,
            &title,
            representative.release_year,
            representative.series_title.as_deref(),
            representative.season_number,
            representative.episode_number,
            None,
        )
        .await;
        info!(
            "[RefetchImages] TMDB result for '{}': poster={}, backdrop={}, logo={}, hero={}, still={}",
            title,
            tmdb_images.poster_url.is_some(),
            tmdb_images.backdrop_url.is_some(),
            tmdb_images.logo_url.is_some(),
            tmdb_images.hero_url.is_some(),
            tmdb_images.still_url.is_some()
        );
        let dir = state.thumbs.thumbnail_dir().await;
        for suffix in ["poster", "logo", "backdrop", "hero", "still"] {
            for ext in [".webp", ".jpg", ".png", ".gif"] {
                let existing = dir.join(format!("{}_{}{}", representative.id, suffix, ext));
                let _ = tokio::fs::remove_file(existing).await;
            }
        }
        let paths = state
            .thumbs
            .download_media_images(
                representative.id,
                tmdb_images.poster_url.as_deref(),
                tmdb_images.logo_url.as_deref(),
                tmdb_images.backdrop_url.as_deref(),
                tmdb_images.hero_url.as_deref(),
                tmdb_images.still_url.as_deref(),
            )
            .await;
        info!(
            "[RefetchImages] Downloaded paths for video {}: poster={}, backdrop={}, logo={}, hero={}, still={}",
            representative.id,
            fmt_opt(&paths.poster_path),
            fmt_opt(&paths.backdrop_path),
            fmt_opt(&paths.logo_path),
            fmt_opt(&paths.hero_path),
            fmt_opt(&paths.still_path)
        );
        info!(
            "[RefetchImages] Updating {} episodes for series '{}'",
            episodes.len(),
            series_title
        );
        let mut updated = 0i64;
        for mut v in episodes.clone() {
            let mut changed = false;
            if let Some(p) = paths.poster_path.clone() {
                v.poster_path = Some(p);
                changed = true;
            }
            if let Some(p) = paths.backdrop_path.clone() {
                v.backdrop_path = Some(p);
                changed = true;
            }
            if let Some(p) = paths.logo_path.clone() {
                v.logo_path = Some(p);
                changed = true;
            }
            if let Some(p) = paths.hero_path.clone() {
                v.hero_path = Some(p);
                changed = true;
            }
            if let Some(p) = paths.still_path.clone() {
                v.still_path = Some(p);
                changed = true;
            }
            if changed {
                v.date_modified = Some(jmedia_db::music_repo::now_local_iso());
                video_repo::update_video(&state.video_db, &v)
                    .await
                    .map_err(|e| e.to_string())?;
                updated += 1;
            }
        }
        Ok(updated)
    }
    .await;
    match outcome {
        Ok(updated) => {
            let safe_title = series_title
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            info!(
                "Refetched images for series '{}': updated {} episodes",
                series_title, updated
            );
            RefetchImagesResult {
                status: RefetchStatus::Ok,
                message: format!(
                    "Refetched images for '{safe_title}'. Updated {updated} episodes."
                ),
            }
        }
        Err(e) => {
            error!(
                "Failed to refetch images for series '{}': {}",
                series_title, e
            );
            RefetchImagesResult {
                status: RefetchStatus::Error,
                message: format!("Failed to refetch images: {e}"),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default, clippy::bool_comparison)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn season_counts_round_trip() {
        let episodes = json!([
            {"season": "1", "episodeNumber": 3},
            {"season": 1, "episodeNumber": 5},
            {"season": 2, "episodeNumber": 2},
            {"season": 0, "episodeNumber": 1},
            {"season": -1, "episodeNumber": 1},
            {"season": 3, "episodeNumber": 0},
            {"season": 4},
            {"season": 5, "episodeNumber": "7"}
        ]);
        let counts = accumulate_season_episode_counts(Some(&episodes));
        assert_eq!(counts.get(&1), Some(&5));
        assert_eq!(counts.get(&2), Some(&2));
        assert_eq!(counts.get(&5), Some(&7));
        assert_eq!(counts.len(), 3);
        let json = to_season_episode_counts_json(&counts).unwrap();
        assert_eq!(json, r#"{"1":5,"2":2,"5":7}"#);
        let parsed = parse_season_episode_counts_json(Some(&json)).unwrap();
        assert_eq!(parsed, counts);
        assert_eq!(to_season_episode_counts_json(&BTreeMap::new()), None);
        assert_eq!(parse_season_episode_counts_json(None), None);
        assert_eq!(parse_season_episode_counts_json(Some("{}")), None);
        assert_eq!(
            parse_season_episode_counts_json(Some(r#"{"1":0,"x":2,"2":4}"#))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(parse_season_episode_counts_json(Some("bad")), None);
    }

    #[test]
    fn predicates_match_java() {
        let mut video = VideoRow::default();
        video.id = 1;
        video.video_type = Some("movie".to_string());
        video.is_active = true;
        video.enrichment_status = Some(ENRICHMENT_STATUS_NOT_ATTEMPTED.to_string());
        assert!(needs_enrichment(&video));

        video.enrichment_status = Some(ENRICHMENT_STATUS_NOT_FOUND.to_string());
        assert!(!needs_enrichment(&video));
        video.enrichment_status = Some(ENRICHMENT_STATUS_ENRICHED.to_string());
        assert!(
            needs_enrichment(&video),
            "movie ENRICHED without imdb gets retried"
        );
        video.imdb_id = Some("tt1".to_string());
        assert!(!needs_enrichment(&video));
        video.title_manually_edited = true;
        assert!(!needs_enrichment(&video));

        let mut ep = VideoRow::default();
        ep.id = 2;
        ep.video_type = Some("episode".to_string());
        ep.is_active = true;
        ep.enrichment_status = Some(ENRICHMENT_STATUS_ENRICHED.to_string());
        assert!(
            needs_enrichment(&ep),
            "episode ENRICHED without showImdbId gets retried"
        );
        ep.show_imdb_id = Some("ttshow".to_string());
        assert!(!needs_enrichment(&ep));

        video.title_manually_edited = false;
        video.imdb_id = None;
        video.tmdb_id = Some("5".to_string());
        video.poster_path = Some("p".to_string());
        video.backdrop_path = Some("b".to_string());
        video.logo_path = Some("l".to_string());
        video.hero_path = Some("h".to_string());
        assert!(is_video_enriched(&video));
        assert!(!is_fully_enriched(&video));
        video.genres_json = Some(r#"["Action"]"#.to_string());
        video.overview = Some("Overview".to_string());
        video.release_year = Some(2020);
        video.directors_json = Some(r#"["D"]"#.to_string());
        video.cast_json = Some(r#"["A"]"#.to_string());
        video.production_companies_json = Some(r#"["C"]"#.to_string());
        video.production_countries = Some("US".to_string());
        assert!(is_fully_enriched(&video));

        video.enrichment_status = None;
        video.video_type = Some("episode".to_string());
        video.tmdb_id = Some("12".to_string());
        video.poster_path = Some("p".to_string());
        video.backdrop_path = Some("b".to_string());
        video.logo_path = Some("l".to_string());
        video.hero_path = Some("h".to_string());
        video.release_date = None;
        assert!(needs_release_date_enrichment(&video) == false);
        assert!(is_fully_enriched(&video) == false);
        video.still_path = Some("s".to_string());
        video.original_language = Some("en".to_string());
        assert!(is_fully_enriched(&video));
    }

    #[test]
    fn genre_and_category_predicates() {
        let mut video = VideoRow::default();
        video.is_active = true;
        video.video_type = Some("movie".to_string());
        assert!(needs_category_enrichment(&video, None));
        video.genres_json = Some("[]".to_string());
        assert!(needs_category_enrichment(&video, None));
        video.genres_json = Some(r#"["Drama"]"#.to_string());
        assert!(!needs_category_enrichment(&video, None));

        video.video_type = Some("episode".to_string());
        video.genres_json = None;
        let mut series = SeriesRow::default();
        series.genres_json = Some(r#"["Drama"]"#.to_string());
        assert!(needs_category_enrichment(&video, Some(&series)));
        video.genres_json = Some(r#"["Comedy"]"#.to_string());
        assert!(!needs_category_enrichment(&video, Some(&series)));
        series.genres_json = Some("[]".to_string());
        assert!(needs_category_enrichment(&video, Some(&series)));

        assert_eq!(
            parse_genres(Some(
                &json!({"genres": [{"name": "Action"}, {"name": " "}]})
            )),
            Some(vec!["Action".to_string()])
        );
        assert_eq!(parse_genres(Some(&json!({"genres": []}))), None);
        assert_eq!(parse_genres(Some(&json!({}))), None);
        assert_eq!(parse_genres(None), None);
    }

    #[test]
    fn list_helpers_and_ids() {
        assert!(json_list(&None).is_empty());
        assert!(json_list(&Some("bad".to_string())).is_empty());
        assert_eq!(json_list(&Some(r#"["a","b"]"#.to_string())), vec!["a", "b"]);
        let mut field = None;
        push_unique(&mut field, "a");
        push_unique(&mut field, "a");
        push_unique(&mut field, "b");
        assert_eq!(field.as_deref(), Some(r#"["a","b"]"#));
        assert!(list_contains(&field, "b"));
        assert!(!list_contains(&field, "c"));

        assert!(is_id_changed_str(Some(" tt1 "), None));
        assert!(!is_id_changed_str(Some(" tt1 "), Some("tt1")));
        assert!(!is_id_changed_str(Some("  "), Some("tt1")));
        assert!(is_id_changed_str(Some("tt2"), Some(" ")));
        assert!(is_id_changed_num(Some(5), None));
        assert!(!is_id_changed_num(Some(5), Some("5")));
        assert!(!is_id_changed_num(None, Some("5")));
        assert!(is_id_changed_num(Some(5), Some("6")));
    }

    #[test]
    fn intro_cache_helpers() {
        evict_no_data_cache(Some(999_999));
        assert!(!is_intro_data_no_data_cached(Some(999_999)));
        assert!(!is_intro_data_no_data_cached(None));
        intro_remember_no_data(999_999);
        assert!(is_intro_data_no_data_cached(Some(999_999)));
        evict_no_data_cache(Some(999_999));
        assert!(!is_intro_data_no_data_cached(Some(999_999)));
    }

    #[test]
    fn missing_outro_still_requests_introdb_refresh() {
        let mut video = VideoRow {
            video_type: Some("episode".to_string()),
            intro_start: Some(17.05),
            intro_end: Some(118.101),
            outro_start: None,
            outro_end: None,
            ..VideoRow::default()
        };
        assert!(video_needs_intro_data(&video));
        video.outro_start = Some(1322.0);
        assert!(video_needs_intro_data(&video));
        video.outro_end = Some(1410.0);
        assert!(!video_needs_intro_data(&video));
    }

    #[test]
    fn introdb_missing_bounds_checks_segment_boundaries() {
        use crate::intro_db::{MediaMetadata, Timestamps};
        let complete = MediaMetadata {
            intro: Some(Timestamps {
                start: Some(0.0),
                end: Some(56.5),
            }),
            recap: Some(Timestamps {
                start: Some(6.5),
                end: Some(49.2),
            }),
            outro: Some(Timestamps {
                start: Some(1264.0),
                end: Some(1298.0),
            }),
        };
        assert!(!metadata_has_missing_bounds(&complete));

        let mut missing_intro_start = complete.clone();
        missing_intro_start.intro = Some(Timestamps {
            start: None,
            end: Some(56.5),
        });
        assert!(metadata_has_missing_bounds(&missing_intro_start));

        let mut missing_recap = complete;
        missing_recap.recap = None;
        assert!(metadata_has_missing_bounds(&missing_recap));
    }

    #[test]
    fn verification_field_and_selection_helpers() {
        let same = preview_field_json(&json!(null), &json!(null));
        assert_eq!(same.get("different").and_then(Value::as_bool), Some(false));
        assert_eq!(
            same.get("currentEmpty").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            same.get("fetchedEmpty").and_then(Value::as_bool),
            Some(true)
        );

        let changed = preview_field_json(&json!("Current"), &json!("Fetched"));
        assert_eq!(
            changed.get("different").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            changed.get("currentEmpty").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            changed.get("fetchedEmpty").and_then(Value::as_bool),
            Some(false)
        );

        let one_side = preview_field_json(&json!("Current"), &json!(null));
        assert_eq!(
            one_side.get("different").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            one_side.get("fetchedEmpty").and_then(Value::as_bool),
            Some(true)
        );

        let blank = preview_field_json(&json!("  "), &json!(""));
        assert_eq!(blank.get("different").and_then(Value::as_bool), Some(true));
        assert_eq!(
            blank.get("currentEmpty").and_then(Value::as_bool),
            Some(true)
        );

        let numbers = preview_field_json(&json!(1), &json!(1));
        assert_eq!(
            numbers.get("different").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            numbers.get("currentEmpty").and_then(Value::as_bool),
            Some(false)
        );

        assert_eq!(
            selection_string(&json!("abc")).unwrap(),
            Some("abc".to_string())
        );
        assert_eq!(selection_string(&json!(null)).unwrap(), None);
        assert!(selection_string(&json!(5)).is_err());
        assert_eq!(selection_number(&json!(7)), Some(7));
        assert_eq!(selection_number(&json!(7.9)), Some(7));
        assert_eq!(selection_number(&json!("7")), None);
        assert_eq!(selection_number(&json!(null)), None);

        assert!(!is_id_changed_i64(None, Some("5")));
        assert!(is_id_changed_i64(Some(5), None));
        assert!(!is_id_changed_i64(Some(5), Some(" 5 ")));
        assert!(is_id_changed_i64(Some(5), Some("6")));
    }
}
