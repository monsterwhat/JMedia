//! Video metadata management API (first batch) — port of `API/Rest/VideoManagementApi.java`
//! and the corresponding `VideoService` methods.
//!
//! Routes:
//!  - `POST /api/video/manage/update/{id}`          (`updateVideoFields`)
//!  - `POST /api/video/manage/series/update`       (`updateSeriesTitle` + `updateSeriesMetadata` + absolute override)
//!  - `GET  /api/video/manage/edit/{id}`            (`editVideoFragment.html`)
//!  - `GET  /api/video/manage/edit-series/{title}` (inline series form HTML)
//!  - `POST /api/video/manage/titles/clean-brackets` (admin)
//!  - `POST /api/video/manage/prune-missing`
//!  - `POST /api/video/manage/ignore` / `ignore-series`
//!  - `POST /api/video/manage/unlock-title/{id}` / `unlock-series`
//!  - `POST /api/video/manage/rename-series`
//!  - `POST /api/video/manage/mass-rename-episodes`
//!
//! Also includes metadata enrichment/verification endpoints, conversion, episode
//! splitting, duration repair, rescan/force-refresh and the manage-panel/
//! seriesEpisodes/needsAttention fragments.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path as StdPath, PathBuf};
use std::sync::OnceLock;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SeriesFields, VideoRow};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::http::{ok, parse_form_body, text};
use crate::middleware::AuthContext;
use crate::now_rfc3339;

type Form = HashMap<String, String>;
type Q = HashMap<String, String>;

// ---------------------------------------------------------------- helpers

fn html_ok(html: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

fn opt_or_null(v: Option<&str>) -> &str {
    v.unwrap_or("null")
}

fn java_bool_opt(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    }
}

fn leading_brackets_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^[\[\(].*?[\]\)]\s*").expect("valid leading brackets regex"))
}

/// `SmartNamingService.stripLeadingBracketTags`: repeatedly strip a leading
/// `[...]` / `(...)` tag and surrounding whitespace, then trim.
fn strip_leading_bracket_tags(raw: &str) -> String {
    let mut cleaned = raw.to_string();
    while let Some(end) = leading_brackets_re().find(&cleaned).map(|m| m.end()) {
        cleaned = cleaned[end..].to_string();
    }
    cleaned.trim().to_string()
}

/// `VideoService.cleanBracketPrefix`: strip leading release tags; an all-bracket
/// title maps to `None`.
fn clean_bracket_prefix(title: Option<&str>) -> Option<String> {
    let title = title?;
    let cleaned = strip_leading_bracket_tags(title);
    if cleaned == title {
        return Some(title.to_string());
    }
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn form_ignored_flag(v: Option<&str>) -> bool {
    let Some(raw) = v else {
        return true;
    };
    if raw.trim().is_empty() {
        return true;
    }
    raw == "1" || raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("on")
}

fn query_bool(q: &Q, key: &str) -> bool {
    q.get(key)
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn parse_opt_i64(form: &Form, key: &str) -> Result<Option<i64>, ()> {
    match form.get(key) {
        None => Ok(None),
        Some(raw) => raw.parse::<i64>().map(Some).map_err(|_| ()),
    }
}

fn parse_opt_i32(form: &Form, key: &str) -> Result<Option<i64>, ()> {
    match form.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i32>()
            .map(|v| Some(i64::from(v)))
            .map_err(|_| ()),
    }
}

fn parse_opt_f64(form: &Form, key: &str) -> Result<Option<f64>, ()> {
    match form.get(key) {
        None => Ok(None),
        Some(raw) => raw.parse::<f64>().map(Some).map_err(|_| ()),
    }
}

/// `VideoMetadataService.parseSeasonEpisodeCountsJson`: JSON object of positive
/// season keys/positive counts (non-numeric keys / non-positive entries dropped).
fn parse_season_counts(json: &str) -> Option<BTreeMap<i64, i64>> {
    if json.trim().is_empty() {
        return None;
    }
    let root: Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            warn!("[SeasonLengths] Failed to parse season counts JSON: {}", e);
            return None;
        }
    };
    let obj = root.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let mut counts = BTreeMap::new();
    for (key, value) in obj {
        let Ok(season) = key.trim().parse::<i64>() else {
            continue;
        };
        let count = value
            .as_i64()
            .or_else(|| value.as_f64().map(|f| f as i64))
            .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            .unwrap_or(-1);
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

/// `MetadataSeasonLengthProvider.parseAndValidateOverride`: seasons must be
/// contiguous from 1 with positive counts.
fn parse_and_validate_override(json: &str) -> Option<BTreeMap<i64, i64>> {
    let counts = parse_season_counts(json)?;
    let n = counts.len() as i64;
    for season in 1..=n {
        if counts.get(&season).copied().unwrap_or(0) <= 0 {
            warn!(
                "[SeasonLengths] Override lengths not contiguous from 1: {}",
                json
            );
            return None;
        }
    }
    Some(counts)
}

/// `parseTvdbId` / `parseTmdbId`: digits only, fits in an Integer; warnings otherwise.
fn parse_digits_id(raw: Option<&str>, label: &str, series_title: &str) -> Option<i64> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.chars().all(|c| c.is_ascii_digit()) {
        warn!(
            "Invalid {} '{}' for series '{}': expected digits",
            label, trimmed, series_title
        );
        return None;
    }
    match trimmed.parse::<i32>() {
        Ok(v) => Some(v as i64),
        Err(e) => {
            warn!(
                "Failed to parse {} '{}' for series '{}': {}",
                label, trimmed, series_title, e
            );
            None
        }
    }
}

fn is_id_changed_str(incoming: Option<&str>, stored: Option<&str>) -> bool {
    let Some(incoming) = incoming else {
        return false;
    };
    if incoming.trim().is_empty() {
        return false;
    }
    let n_incoming = incoming.trim();
    let n_stored = stored.map(str::trim).filter(|s| !s.is_empty());
    match n_stored {
        None => true,
        Some(s) => s != n_incoming,
    }
}

fn is_id_changed_int(incoming: Option<i64>, stored: Option<&str>) -> bool {
    let Some(incoming) = incoming else {
        return false;
    };
    is_id_changed_str(Some(&incoming.to_string()), stored)
}

/// `(raw folder incl. trailing separator, normalized lowercase folder)`; mirrors
/// Java's `rawSlash <= 0 -> no propagation`.
fn folder_prefix(path: &str) -> Option<(String, String)> {
    let slash = path.rfind(['/', '\\'])?;
    if slash == 0 {
        return None;
    }
    let raw = path[..=slash].to_string();
    let lower = raw.replace('\\', "/").to_lowercase();
    Some((raw, lower))
}

// ---------------------------------------------------------------- service helpers

async fn update_series_title_videos(
    pool: &sqlx::SqlitePool,
    old_title: Option<&str>,
    new_title: &str,
) -> Result<(), sqlx::Error> {
    let Some(old_title) = old_title else {
        return Ok(());
    };
    let videos = video_repo::list_videos_by_series_title(pool, old_title).await?;
    let count = videos.len();
    for mut v in videos {
        v.series_title = Some(new_title.to_string());
        v.series_title_manually_edited = true;
        video_repo::update_video(pool, &v).await?;
    }
    info!(
        "Updated series title from '{}' to '{}' for {} videos",
        old_title, new_title, count
    );
    Ok(())
}

async fn propagate_show_imdb_id(
    pool: &sqlx::SqlitePool,
    video: &VideoRow,
    show_imdb_id: &str,
) -> Result<(), sqlx::Error> {
    if show_imdb_id.trim().is_empty() {
        return Ok(());
    }
    let id = show_imdb_id.trim();
    let mut series_title = video.series_title.clone().filter(|s| !s.trim().is_empty());
    if series_title.is_none()
        && let Some(sid) = video.series_id
        && let Some(series) = video_repo::find_series(pool, sid).await?
        && !series.title.trim().is_empty()
    {
        series_title = Some(series.title);
    }
    let Some(series_title) = series_title else {
        return Ok(());
    };

    // Series.imdbId (first blank only) — Java catches and logs errors here.
    let series_result: Result<(), sqlx::Error> = async {
        let series =
            match video_repo::find_series_by_title_case_insensitive(pool, &series_title).await? {
                Some(s) => Some(s),
                None => video_repo::find_series_by_title(pool, &series_title).await?,
            };
        if let Some(series) = series {
            let blank = series
                .imdb_id
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true);
            if blank {
                let mut fields = SeriesFields::from_row(&series);
                fields.imdb_id = Some(id.to_string());
                video_repo::update_series_fields(pool, series.id, &fields).await?;
                info!(
                    "Set Series.imdbId for '{}' to {} (propagated from video {})",
                    series_title, id, video.id
                );
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = series_result {
        error!("Could not set Series.imdbId for '{}': {}", series_title, e);
    }

    let episodes = video_repo::find_episodes_for_series(pool, &series_title).await?;
    let now = now_rfc3339();
    let mut filled = 0i64;
    for mut ep in episodes {
        let blank = ep
            .show_imdb_id
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        if blank {
            ep.show_imdb_id = Some(id.to_string());
            ep.date_modified = Some(now.clone());
            video_repo::update_video(pool, &ep).await?;
            filled += 1;
        }
    }
    info!(
        "Propagated show IMDb id {} to {} episode(s) of '{}'",
        id, filled, series_title
    );
    Ok(())
}

async fn propagate_season_number(
    pool: &sqlx::SqlitePool,
    video: &VideoRow,
    season_number: i64,
) -> Result<(), sqlx::Error> {
    if season_number <= 0 {
        return Ok(());
    }
    let Some(path) = video.path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return Ok(());
    };
    let Some((raw_folder, lower_folder)) = folder_prefix(path) else {
        return Ok(());
    };
    let series_filter = video.series_title.clone().filter(|s| !s.trim().is_empty());
    let candidates =
        video_repo::list_episodes_missing_season(pool, series_filter.as_deref()).await?;
    let now = now_rfc3339();
    let mut filled = 0i64;
    for mut ep in candidates {
        let Some(ep_path) = ep.path.as_deref() else {
            continue;
        };
        let Some((_, sibling_lower)) = folder_prefix(ep_path) else {
            continue;
        };
        if sibling_lower != lower_folder {
            continue;
        }
        ep.season_number = Some(season_number);
        ep.season_manually_edited = true;
        ep.date_modified = Some(now.clone());
        video_repo::update_video(pool, &ep).await?;
        filled += 1;
    }
    info!(
        "Propagated season {} to {} episode(s) in '{}'",
        season_number, filled, raw_folder
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn update_series_metadata_service(
    pool: &sqlx::SqlitePool,
    series_title: &str,
    poster_path: Option<&str>,
    backdrop_path: Option<&str>,
    show_imdb_id: Option<&str>,
    tvdb_id: Option<i64>,
    tmdb_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    let videos = video_repo::find_episodes_for_series(pool, series_title).await?;
    let video_count = videos.len();
    let mut any_id_changed = false;
    let now = now_rfc3339();

    for mut v in videos {
        let show_changed = is_id_changed_str(show_imdb_id, v.show_imdb_id.as_deref());
        let tvdb_changed = is_id_changed_int(tvdb_id, v.tvdb_id.as_deref());
        let tmdb_changed = is_id_changed_int(tmdb_id, v.tmdb_id.as_deref());
        if show_changed || tvdb_changed || tmdb_changed {
            any_id_changed = true;
            let old_show = v.show_imdb_id.clone();
            let old_tvdb = v.tvdb_id.clone();
            let old_tmdb = v.tmdb_id.clone();
            let new_show = if show_changed {
                show_imdb_id.map(str::trim)
            } else {
                old_show.as_deref()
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
                v.season_number
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "null".into()),
                v.episode_number
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "null".into()),
                opt_or_null(old_show.as_deref()),
                opt_or_null(new_show),
                opt_or_null(old_tvdb.as_deref()),
                opt_or_null(new_tvdb.as_deref()),
                opt_or_null(old_tmdb.as_deref()),
                opt_or_null(new_tmdb.as_deref()),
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
                v.season_number
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "null".into()),
                v.episode_number
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "null".into()),
                if v.title_manually_edited {
                    ""
                } else {
                    ", title"
                },
            );
            v.episode_title = None;
            v.overview = None;
            if !v.title_manually_edited {
                v.title = None;
            }
        }
        if let Some(p) = poster_path.filter(|p| !p.trim().is_empty()) {
            v.poster_path = Some(p.to_string());
        }
        if let Some(b) = backdrop_path.filter(|b| !b.trim().is_empty()) {
            v.backdrop_path = Some(b.to_string());
        }
        if let Some(s) = show_imdb_id.filter(|s| !s.trim().is_empty()) {
            v.show_imdb_id = Some(s.to_string());
        }
        if let Some(tv) = tvdb_id {
            v.tvdb_id = Some(tv.to_string());
        }
        if let Some(tm) = tmdb_id {
            v.tmdb_id = Some(tm.to_string());
        }
        v.date_modified = Some(now.clone());
        video_repo::update_video(pool, &v).await?;
    }

    if any_id_changed {
        match video_repo::find_series_by_title(pool, series_title).await {
            Ok(Some(series)) if series.overview.is_some() => {
                info!(
                    "Clearing API-derived series overview for '{}' due to ID change",
                    series_title
                );
                let mut fields = SeriesFields::from_row(&series);
                fields.overview = None;
                if let Err(e) = video_repo::update_series_fields(pool, series.id, &fields).await {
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
    if let Some(tv) = tvdb_id {
        match video_repo::find_series_by_title(pool, series_title).await {
            Ok(Some(series)) => {
                let mut fields = SeriesFields::from_row(&series);
                fields.tvdb_id = Some(tv);
                match video_repo::update_series_fields(pool, series.id, &fields).await {
                    Ok(_) => info!("Updated Series.tvdbId for '{}' to {}", series_title, tv),
                    Err(e) => {
                        error!(
                            "Failed to update Series.tvdbId for '{}': {}",
                            series_title, e
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                error!(
                    "Failed to update Series.tvdbId for '{}': {}",
                    series_title, e
                );
            }
        }
    }
    if let Some(tm) = tmdb_id {
        match video_repo::find_series_by_title(pool, series_title).await {
            Ok(Some(series)) => {
                let mut fields = SeriesFields::from_row(&series);
                fields.tmdb_id = Some(tm);
                match video_repo::update_series_fields(pool, series.id, &fields).await {
                    Ok(_) => info!("Updated Series.tmdbId for '{}' to {}", series_title, tm),
                    Err(e) => {
                        error!(
                            "Failed to update Series.tmdbId for '{}': {}",
                            series_title, e
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                error!(
                    "Failed to update Series.tmdbId for '{}': {}",
                    series_title, e
                );
            }
        }
    }
    info!(
        "Updated series metadata for '{}' ({} videos)",
        series_title, video_count
    );
    Ok(())
}

/// Returns `Err(message)` for Java `IllegalArgumentException` (HTTP 400 plain text).
async fn update_series_absolute_override(
    pool: &sqlx::SqlitePool,
    series_title: Option<&str>,
    absolute_season_lengths: Option<&str>,
    force_absolute_numbering: Option<bool>,
) -> Result<Result<(), String>, sqlx::Error> {
    let Some(title) = series_title.filter(|s| !s.trim().is_empty()) else {
        return Ok(Err("Series title is required".to_string()));
    };
    let normalized = absolute_season_lengths
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(norm) = normalized.as_deref()
        && parse_and_validate_override(norm).is_none()
    {
        return Ok(Err(
            "Invalid absoluteSeasonLengths: expected JSON like {\"1\":25,\"2\":25} \
             with seasons contiguous from 1 and positive episode counts"
                .to_string(),
        ));
    }
    let series = video_repo::find_series_by_title(pool, title).await?;
    let Some(series) = series else {
        if normalized.is_none() && force_absolute_numbering.is_none() {
            return Ok(Ok(()));
        }
        return Ok(Err(format!("Series not found: {title}")));
    };
    let mut fields = SeriesFields::from_row(&series);
    fields.absolute_season_lengths = normalized;
    fields.force_absolute_numbering = force_absolute_numbering;
    video_repo::update_series_fields(pool, series.id, &fields).await?;
    info!(
        "Updated absolute-numbering override for series '{}': force={}",
        title,
        java_bool_opt(force_absolute_numbering)
    );
    Ok(Ok(()))
}

// ---------------------------------------------------------------- handlers

/// `POST /api/video/manage/series/update` (form-urlencoded)
pub async fn update_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let pool = &state.video_db;
    let mut current_title = form.get("seriesTitle").cloned();

    if let Some(new_title) = form.get("newTitle").cloned()
        && !new_title.trim().is_empty()
        && current_title.as_deref() != Some(new_title.as_str())
    {
        if let Err(e) = update_series_title_videos(pool, current_title.as_deref(), &new_title).await
        {
            error!(
                "Failed to rename series '{}' -> '{}': {}",
                opt_or_null(current_title.as_deref()),
                new_title,
                e
            );
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update series");
        }
        current_title = Some(new_title);
    }

    let series_for_parse = current_title.clone().unwrap_or_default();
    let tvdb_id = parse_digits_id(
        form.get("tvdbId").map(String::as_str),
        "tvdbId",
        &series_for_parse,
    );
    let tmdb_id = parse_digits_id(
        form.get("tmdbId").map(String::as_str),
        "tmdbId",
        &series_for_parse,
    );
    let poster_path = form.get("posterPath").cloned();
    let backdrop_path = form.get("backdropPath").cloned();
    let show_imdb_id = form.get("showImdbId").cloned();

    if let Some(title) = current_title.as_deref()
        && let Err(e) = update_series_metadata_service(
            pool,
            title,
            poster_path.as_deref(),
            backdrop_path.as_deref(),
            show_imdb_id.as_deref(),
            tvdb_id,
            tmdb_id,
        )
        .await
    {
        error!("Failed to update series metadata for '{}': {}", title, e);
        return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update series");
    }

    if let Some(lengths) = form.get("absoluteSeasonLengths") {
        let force = match form.get("forceAbsoluteNumbering") {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim().to_lowercase();
                if trimmed.is_empty() || trimmed == "false" || trimmed == "0" || trimmed == "off" {
                    Some(false)
                } else {
                    Some(true)
                }
            }
        };
        match update_series_absolute_override(
            pool,
            current_title.as_deref(),
            Some(lengths.as_str()),
            force,
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return text(StatusCode::BAD_REQUEST, message),
            Err(e) => {
                error!("Failed to update absolute override: {}", e);
                return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update series");
            }
        }
    }
    text(StatusCode::OK, "Series updated successfully")
}

/// `GET /api/video/manage/edit-series/{seriesTitle}`
pub async fn get_edit_series_fragment(
    State(state): State<AppState>,
    Path(series_title): Path<String>,
) -> Response {
    let pool = &state.video_db;
    let episodes = match video_repo::find_episodes_for_series(pool, &series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Error loading series episodes for '{}': {}",
                series_title, e
            );
            return html_ok(format!(
                "<div class='notification is-danger'><strong>Error loading series:</strong> {}</div>",
                series_title
            ));
        }
    };
    if episodes.is_empty() {
        return html_ok("<div class='notification is-danger'>Series not found</div>".to_string());
    }
    let representative = episodes[0].clone();

    let series_row = match video_repo::find_series_by_title(pool, &series_title).await {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "Failed to load series prefill for '{}': {}",
                series_title, e
            );
            None
        }
    };
    let fallback_nonblank = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let tvdb_prefill = series_row
        .as_ref()
        .and_then(|s| s.tvdb_id)
        .map(|v| v.to_string())
        .or_else(|| fallback_nonblank(&representative.tvdb_id))
        .unwrap_or_default();
    let tmdb_prefill = series_row
        .as_ref()
        .and_then(|s| s.tmdb_id)
        .map(|v| v.to_string())
        .or_else(|| fallback_nonblank(&representative.tmdb_id))
        .unwrap_or_default();
    let absolute_lengths_prefill = series_row
        .as_ref()
        .and_then(|s| s.absolute_season_lengths.clone())
        .unwrap_or_default();
    let force_absolute_prefill = series_row
        .as_ref()
        .and_then(|s| s.force_absolute_numbering)
        .unwrap_or(false);
    let absolute_lengths_escaped = absolute_lengths_prefill
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('\'', "&#39;");
    let force_checked = if force_absolute_prefill {
        " checked"
    } else {
        ""
    };

    let mut html = String::new();
    html.push_str(" <form hx-post='/api/video/manage/series/update' hx-swap='none' class='p-2'>");
    html.push_str(&format!(
        " <input type='hidden' name='seriesTitle' value='{}'>",
        series_title
    ));
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>Series Name (Rename All)</label>");
    html.push_str(
        " <div class='control'><input class='input is-dark' type='text' name='newTitle' ",
    );
    html.push_str(&format!("value='{}' ", series_title));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;'></div>");
    html.push_str(&format!(
        " <p class='help has-text-grey'>Renaming here will update all {} episodes.</p></div>",
        episodes.len()
    ));
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>Poster Path</label>");
    html.push_str(&format!(
        " <div class='control'><input class='input is-dark' type='text' name='posterPath' value='{}' ",
        representative.poster_path.as_deref().unwrap_or("")
    ));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;'></div></div>");
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>Backdrop Path</label>");
    html.push_str(&format!(
        " <div class='control'><input class='input is-dark' type='text' name='backdropPath' value='{}' ",
        representative.backdrop_path.as_deref().unwrap_or("")
    ));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;'></div></div>");
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>Series IMDb ID</label>");
    html.push_str(&format!(
        " <div class='control'><input class='input is-dark' type='text' name='showImdbId' value='{}' ",
        representative.show_imdb_id.as_deref().unwrap_or("")
    ));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;' placeholder='e.g. tt0096697'></div>");
    html.push_str(" <p class='help has-text-grey'>The IMDb ID of this TV series (e.g. tt0096697 for The Simpsons)</p></div>");
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>TVDB ID</label>");
    html.push_str(&format!(
        " <div class='control'><input class='input is-dark' type='text' name='tvdbId' value='{}' ",
        tvdb_prefill
    ));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;' placeholder='e.g. 76773'></div>");
    html.push_str(" <p class='help has-text-grey'>The TVDB ID of this TV series (e.g. 76773 for The Simpsons)</p></div>");
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>TMDB ID</label>");
    html.push_str(&format!(
        " <div class='control'><input class='input is-dark' type='text' name='tmdbId' value='{}' ",
        tmdb_prefill
    ));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;' placeholder='e.g. 456'></div>");
    html.push_str(" <p class='help has-text-grey'>The TMDB ID of this TV series (e.g. 456 for The Simpsons)</p></div>");
    html.push_str(" <div class='field'><label class='label' style='color: rgba(255,255,255,0.7);'>Absolute Season Lengths (JSON override)</label>");
    html.push_str(&format!(
        " <div class='control'><input class='input is-dark' type='text' name='absoluteSeasonLengths' value='{}' ",
        absolute_lengths_escaped
    ));
    html.push_str(" style='background: rgba(255,255,255,0.05); border-color: rgba(255,255,255,0.1); color: white;' placeholder='e.g. {\"1\":25,\"2\":25}'></div>");
    html.push_str(" <p class='help has-text-grey'>Optional raw JSON mapping season to episode count. Highest precedence when Force is checked. Blank clears the override; invalid JSON is rejected.</p></div>");
    html.push_str(" <div class='field'><div class='control'><label class='checkbox' style='color: rgba(255,255,255,0.7);'>");
    html.push_str(&format!(
        " <input type='checkbox' name='forceAbsoluteNumbering' value='true'{}> Force absolute numbering</label></div>",
        force_checked
    ));
    html.push_str(" <p class='help has-text-grey'>When checked, the JSON above overrides metadata-derived season lengths for bare-numbered files.</p></div>");
    html.push_str(" <div class='field mt-5'><div class='control'><button class='button is-info is-fullwidth' type='submit'>");
    html.push_str(" <i class='pi pi-save mr-2'></i> Save Series Changes</button></div></div>");
    html.push_str(" </form>");
    html_ok(html)
}

/// `POST /api/video/manage/update/{id}` (form-urlencoded)
pub async fn update_video(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let pool = &state.video_db;
    let title = form.get("title").cloned();
    let series_title = form.get("seriesTitle").cloned();
    let episode_title = form.get("episodeTitle").cloned();
    let season_number = match parse_opt_i32(&form, "seasonNumber") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let episode_number = match parse_opt_i32(&form, "episodeNumber") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let video_type = form.get("type").cloned();
    let show_imdb_id = form.get("showImdbId").cloned();
    let imdb_id = form.get("imdbId").cloned();
    let tmdb_id = form.get("tmdbId").cloned();
    let intro_start = match parse_opt_f64(&form, "introStart") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let intro_end = match parse_opt_f64(&form, "introEnd") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let outro_start = match parse_opt_f64(&form, "outroStart") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let outro_end = match parse_opt_f64(&form, "outroEnd") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let recap_start = match parse_opt_f64(&form, "recapStart") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let recap_end = match parse_opt_f64(&form, "recapEnd") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };

    // updateMetadata
    let result: Result<(), sqlx::Error> = async {
        if let Some(mut video) = video_repo::find_video(pool, id).await? {
            if let Some(t) = &title {
                video.title = Some(t.clone());
                video.title_manually_edited = true;
            }
            if let Some(s) = &series_title {
                video.series_title = Some(s.clone());
                video.series_title_manually_edited = true;
            }
            video.episode_title = episode_title.clone();
            video.season_number = season_number;
            if season_number.is_some() {
                video.season_manually_edited = true;
            }
            video.episode_number = episode_number;
            if episode_number.is_some() {
                video.episode_manually_edited = true;
            }
            video.video_type = video_type.clone();
            if let Some(sid) = &show_imdb_id
                && !sid.trim().is_empty()
            {
                video.show_imdb_id = Some(sid.clone());
            }
            if let Some(iid) = &imdb_id
                && !iid.trim().is_empty()
            {
                video.imdb_id = Some(iid.clone());
            }
            video.date_modified = Some(now_rfc3339());
            video_repo::update_video(pool, &video).await?;

            let is_episode = video
                .video_type
                .as_deref()
                .map(|t| t.eq_ignore_ascii_case("episode"))
                .unwrap_or(false);
            if let Some(sid) = &show_imdb_id
                && !sid.trim().is_empty()
                && is_episode
            {
                propagate_show_imdb_id(pool, &video, sid).await?;
            }
            if let Some(sn) = season_number
                && sn > 0
                && is_episode
            {
                propagate_season_number(pool, &video, sn).await?;
            }
            info!(
                "Updated metadata for video ID {}: title='{}', series='{}', imdbId='{}', showImdbId='{}', type='{}'",
                id,
                opt_or_null(title.as_deref()),
                opt_or_null(series_title.as_deref()),
                opt_or_null(imdb_id.as_deref()),
                opt_or_null(show_imdb_id.as_deref()),
                opt_or_null(video_type.as_deref()),
            );
        }

        // Optional TMDb ID and intro/outro/recap timestamps block.
        if (tmdb_id.is_some()
            || intro_start.is_some()
            || intro_end.is_some()
            || outro_start.is_some()
            || outro_end.is_some()
            || recap_start.is_some()
            || recap_end.is_some())
            && let Some(mut video) = video_repo::find_video(pool, id).await?
        {
            if let Some(tm) = &tmdb_id
                && !tm.trim().is_empty()
            {
                video.tmdb_id = Some(tm.clone());
            }
            if let Some(v) = intro_start {
                video.intro_start = Some(v);
            }
            if let Some(v) = intro_end {
                video.intro_end = Some(v);
            }
            if let Some(v) = outro_start {
                video.outro_start = Some(v);
            }
            if let Some(v) = outro_end {
                video.outro_end = Some(v);
            }
            if let Some(v) = recap_start {
                video.recap_start = Some(v);
            }
            if let Some(v) = recap_end {
                video.recap_end = Some(v);
            }
            video.date_modified = Some(now_rfc3339());
            video_repo::update_video(pool, &video).await?;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => text(StatusCode::OK, "Metadata updated successfully"),
        Err(e) => {
            error!("Failed to update video metadata for {}: {}", id, e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update metadata",
            )
        }
    }
}

/// `GET /api/video/manage/edit/{id}`
pub async fn get_edit_fragment(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let pool = &state.video_db;
    let video = match video_repo::find_video(pool, id).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            return html_ok(
                "<div class='notification is-danger'>Video not found</div>".to_string(),
            );
        }
        Err(e) => {
            error!("Error loading video {} for edit fragment: {}", id, e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let all_series = match video_repo::distinct_episode_series_titles(pool).await {
        Ok(v) => v,
        Err(e) => {
            error!("Error loading series titles for edit fragment: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let data = json!({ "video": video.to_json(), "allSeries": all_series });
    match state.templates.render("editVideoFragment.html", &data) {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!("editVideoFragment template failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `POST /api/video/manage/titles/clean-brackets?dryRun=&limit=` (admin)
pub async fn clean_bracketed_titles(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    if !ctx.is_admin {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Admin access required" })),
        )
            .into_response();
    }
    let dry_run = query_bool(&q, "dryRun");
    let limit = match crate::http::query_int(&q, "limit") {
        Ok(value) => value.unwrap_or(5000),
        Err(resp) => return resp,
    };
    let page_size = limit.clamp(1, 5000);
    let pool = &state.video_db;
    let candidates = match video_repo::list_bracket_title_candidates(pool, page_size).await {
        Ok(v) => v,
        Err(e) => {
            error!("Bracket title cleanup failed to load candidates: {}", e);
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to clean bracket titles",
            );
        }
    };
    let scanned = candidates.len();
    let mut changed = 0i64;
    let mut samples: Vec<Value> = Vec::new();
    let now = now_rfc3339();
    for mut video in candidates {
        let new_title = clean_bracket_prefix(video.title.as_deref());
        let new_episode_title = clean_bracket_prefix(video.episode_title.as_deref());
        let title_changed = new_title != video.title;
        let episode_changed = new_episode_title != video.episode_title;
        if !title_changed && !episode_changed {
            continue;
        }
        changed += 1;
        if samples.len() < 10 {
            samples.push(json!({
                "id": video.id.to_string(),
                "before": video.title.clone().unwrap_or_else(|| "null".to_string()),
                "after": new_title.clone().unwrap_or_else(|| "null".to_string()),
            }));
        }
        if !dry_run {
            if title_changed {
                video.title = new_title;
            }
            if episode_changed {
                video.episode_title = new_episode_title;
            }
            video.date_modified = Some(now.clone());
            if let Err(e) = video_repo::update_video(pool, &video).await {
                error!("Bracket title cleanup failed for video {}: {}", video.id, e);
                return text(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to clean bracket titles",
                );
            }
        }
    }
    info!(
        "Bracket title cleanup: scanned={}, changed={}, dryRun={}",
        scanned, changed, dry_run
    );
    ok(json!({
        "scanned": scanned,
        "changed": changed,
        "dryRun": dry_run,
        "samples": samples,
    }))
}

/// `POST /api/video/manage/prune-missing` (form-urlencoded `type`)
pub async fn prune_missing(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let media_type = match form.get("type").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(t) => t.to_lowercase(),
        None => "episode".to_string(),
    };
    if media_type != "episode" && media_type != "movie" {
        return text(StatusCode::BAD_REQUEST, "type must be 'episode' or 'movie'");
    }
    let library_path = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
    .map(PathBuf::from);
    info!(
        "Prune-missing requested for type '{}' (library path {})",
        media_type,
        library_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "null".to_string())
    );
    let pruned = jmedia_video::scanner::prune_missing_by_type(
        &state.video_db,
        &media_type,
        library_path.as_deref(),
    )
    .await;
    info!(
        "Prune-missing removed {} missing '{}' entries",
        pruned, media_type
    );
    text(
        StatusCode::OK,
        format!("Pruned {pruned} missing {media_type} entries."),
    )
}

/// `POST /api/video/manage/ignore` (form-urlencoded `ids`, `ignored`)
pub async fn set_metadata_ignored(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let Some(ids_raw) = form.get("ids").filter(|s| !s.trim().is_empty()) else {
        return text(StatusCode::BAD_REQUEST, "No video ids given");
    };
    let mark_ignored = form_ignored_flag(form.get("ignored").map(String::as_str));
    let mut parsed: Vec<i64> = Vec::new();
    for part in ids_raw.split(',') {
        match part.trim().parse::<i64>() {
            Ok(id) => parsed.push(id),
            Err(_) => warn!("Ignoring malformed video id in ignore request: {}", part),
        }
    }
    let pool = &state.video_db;
    let now = now_rfc3339();
    let mut updated = 0i64;
    for id in parsed {
        match video_repo::find_video(pool, id).await {
            Ok(Some(mut video)) => {
                video.metadata_ignored = Some(mark_ignored);
                video.date_modified = Some(now.clone());
                if let Err(e) = video_repo::update_video(pool, &video).await {
                    error!("Failed to update ignored flag for video {}: {}", id, e);
                    continue;
                }
                updated += 1;
            }
            Ok(None) => {}
            Err(e) => error!("Failed to load video {} for ignore: {}", id, e),
        }
    }
    info!(
        "Metadata ignore: set {} video(s) to ignored={}",
        updated, mark_ignored
    );
    text(StatusCode::OK, format!("Updated {updated} video(s)"))
}

/// `POST /api/video/manage/ignore-series` (form-urlencoded `seriesTitle`, `ignored`)
pub async fn set_series_metadata_ignored(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let Some(series_title) = form.get("seriesTitle").filter(|s| !s.trim().is_empty()) else {
        return text(StatusCode::BAD_REQUEST, "No series title given");
    };
    let mark_ignored = form_ignored_flag(form.get("ignored").map(String::as_str));
    match video_repo::set_series_metadata_ignored(
        &state.video_db,
        series_title.trim(),
        mark_ignored,
    )
    .await
    {
        Ok(updated) => {
            info!(
                "Metadata ignore: set {} episode(s) of '{}' to ignored={}",
                updated, series_title, mark_ignored
            );
            text(StatusCode::OK, format!("Updated {updated} episode(s)"))
        }
        Err(e) => {
            error!(
                "Failed to update ignored flag for series '{}': {}",
                series_title, e
            );
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update series ignore flag",
            )
        }
    }
}

/// `POST /api/video/manage/rename-series` (form-urlencoded `oldTitle`, `newTitle`)
pub async fn rename_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let old_title = form.get("oldTitle").cloned();
    let new_title = form.get("newTitle").cloned();
    if let (Some(old), Some(new)) = (old_title.as_deref(), new_title.as_deref())
        && let Err(e) = update_series_title_videos(&state.video_db, Some(old), new).await
    {
        error!("Failed to rename series '{}' -> '{}': {}", old, new, e);
        return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to rename series");
    }
    text(StatusCode::OK, "Series renamed successfully")
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpisodeRenameDto {
    id: Option<i64>,
    new_title: Option<String>,
}

async fn update_video_title(
    pool: &sqlx::SqlitePool,
    id: i64,
    title: &str,
) -> Result<(), sqlx::Error> {
    if let Some(mut video) = video_repo::find_video(pool, id).await? {
        video.title = Some(title.to_string());
        video.title_manually_edited = true;
        video.date_modified = Some(now_rfc3339());
        video_repo::update_video(pool, &video).await?;
        info!("Updated title for video ID {}: '{}'", id, title);
    }
    Ok(())
}

/// `POST /api/video/manage/mass-rename-episodes` (JSON `[{id, newTitle}]`)
pub async fn mass_rename_episodes(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let requests: Vec<EpisodeRenameDto> = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            warn!("Invalid mass-rename-episodes JSON body: {}", e);
            return text(StatusCode::BAD_REQUEST, "Invalid request body");
        }
    };
    let pool = &state.video_db;
    let result: Result<(), sqlx::Error> = async {
        for req in &requests {
            if let Some(id) = req.id
                && let Some(new_title) = req.new_title.as_deref()
                && !new_title.trim().is_empty()
            {
                update_video_title(pool, id, new_title).await?;
            }
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => text(StatusCode::OK, "Episodes renamed successfully"),
        Err(e) => {
            error!("Error batch renaming episodes: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to rename episodes",
            )
        }
    }
}

/// `POST /api/video/manage/unlock-title/{id}?unlockSeriesTitle=&unlockTitle=`
pub async fn unlock_title(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let clear_series_title = query_bool(&q, "unlockSeriesTitle");
    let clear_title = query_bool(&q, "unlockTitle");
    let pool = &state.video_db;
    let result: Result<(), sqlx::Error> = async {
        if let Some(mut video) = video_repo::find_video(pool, id).await? {
            if clear_series_title {
                video.series_title_manually_edited = false;
            }
            if clear_title {
                video.title_manually_edited = false;
            }
            video_repo::update_video(pool, &video).await?;
            info!(
                "Cleared override flags for video {}: seriesTitle={}, title={}",
                id, clear_series_title, clear_title
            );
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => text(StatusCode::OK, "Override flags cleared successfully"),
        Err(e) => {
            error!("Error clearing override flags: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to clear override flags",
            )
        }
    }
}

/// `POST /api/video/manage/unlock-series?unlockSeriesTitle=&unlockTitle=` (form `seriesTitle`)
pub async fn unlock_series(
    State(state): State<AppState>,
    Query(q): Query<Q>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let series_title = form.get("seriesTitle").cloned();
    let clear_series_title = query_bool(&q, "unlockSeriesTitle");
    let clear_title = query_bool(&q, "unlockTitle");
    let pool = &state.video_db;
    let result: Result<(), sqlx::Error> = async {
        let title_param = series_title.clone().unwrap_or_default();
        let videos = video_repo::list_videos_by_series_title(pool, &title_param).await?;
        let count = videos.len();
        for mut video in videos {
            if clear_series_title {
                video.series_title_manually_edited = false;
            }
            if clear_title {
                video.title_manually_edited = false;
            }
            video_repo::update_video(pool, &video).await?;
        }
        info!(
            "Cleared override flags for series '{}' ({} videos)",
            opt_or_null(series_title.as_deref()),
            count
        );
        Ok(())
    }
    .await;
    match result {
        Ok(()) => text(StatusCode::OK, "Override flags cleared for series"),
        Err(e) => {
            error!("Error clearing series override flags: {}", e);
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to clear override flags",
            )
        }
    }
}

fn render_panel(state: &AppState, template: &str, data: &Value, context: &str) -> Response {
    match state.templates.render(template, data) {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!("{}: template {} failed: {}", context, template, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET /api/video/manage?search=&type=` (manageFragment.html)
pub async fn get_manage_panel(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let pool = &state.video_db;
    let search = q.get("search").cloned();
    let type_param = q.get("type").cloned();
    let lower_search = search
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());

    if type_param
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false)
    {
        let episodes = match video_repo::list_episodes_for_manage(pool).await {
            Ok(v) => v,
            Err(e) => {
                error!("Error loading TV shows for manage panel: {}", e);
                return html_ok(
                    "<div class='notification is-danger'>Failed to load TV shows</div>".to_string(),
                );
            }
        };
        let filtered: Vec<&VideoRow> = episodes
            .iter()
            .filter(|v| match &lower_search {
                None => true,
                Some(ls) => {
                    v.title
                        .as_deref()
                        .map(|t| t.to_lowercase().contains(ls))
                        .unwrap_or(false)
                        || v.series_title
                            .as_deref()
                            .map(|t| t.to_lowercase().contains(ls))
                            .unwrap_or(false)
                        || v.filename
                            .as_deref()
                            .map(|t| t.to_lowercase().contains(ls))
                            .unwrap_or(false)
                }
            })
            .collect();
        let mut keys: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<&VideoRow>> = HashMap::new();
        for v in filtered {
            let key = v.series_title.clone().unwrap_or_default();
            if !groups.contains_key(&key) {
                keys.push(key.clone());
            }
            groups.entry(key).or_default().push(v);
        }
        let mut show_cards: Vec<Value> = Vec::new();
        for key in keys {
            let Some(eps) = groups.get(&key) else {
                continue;
            };
            let Some(first) = eps.first() else {
                continue;
            };
            let mut seasons: Vec<i64> = eps.iter().filter_map(|v| v.season_number).collect();
            seasons.sort_unstable();
            seasons.dedup();
            let series = match first.series_id {
                Some(sid) => match video_repo::find_series(pool, sid).await {
                    Ok(s) => s,
                    Err(e) => {
                        warn!("Error loading series {} for manage panel: {}", sid, e);
                        None
                    }
                },
                None => None,
            };
            let poster_path = series
                .as_ref()
                .and_then(|s| s.poster_path.clone())
                .or_else(|| first.poster_path.clone());
            show_cards.push(json!({
                "seriesTitle": key,
                "seriesId": series.as_ref().map(|s| s.id),
                "episodeCount": eps.len(),
                "seasonCount": seasons.len(),
                "posterPath": poster_path,
                "representativeId": first.id,
            }));
        }
        show_cards.sort_by_key(|s| {
            s.get("seriesTitle")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
        });
        let total = show_cards.len();
        let data = json!({
            "videos": Value::Null,
            "shows": show_cards,
            "totalCount": total,
            "search": search,
            "type": type_param,
        });
        return render_panel(&state, "manageFragment.html", &data, "manage-panel");
    }

    let all_videos = match video_repo::list_all_videos(pool).await {
        Ok(v) => v,
        Err(e) => {
            error!("Error loading videos for manage panel: {}", e);
            return html_ok(
                "<div class='notification is-danger'>Failed to load videos</div>".to_string(),
            );
        }
    };
    let type_filter = type_param
        .as_deref()
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("all"));
    let filtered: Vec<&VideoRow> = all_videos
        .iter()
        .filter(|v| {
            let search_ok = match &lower_search {
                None => true,
                Some(ls) => {
                    v.title
                        .as_deref()
                        .map(|t| t.to_lowercase().contains(ls))
                        .unwrap_or(false)
                        || v.series_title
                            .as_deref()
                            .map(|t| t.to_lowercase().contains(ls))
                            .unwrap_or(false)
                        || v.filename
                            .as_deref()
                            .map(|t| t.to_lowercase().contains(ls))
                            .unwrap_or(false)
                }
            };
            let type_ok = match type_filter {
                None => true,
                Some(t) => v
                    .video_type
                    .as_deref()
                    .map(|vt| vt.eq_ignore_ascii_case(t))
                    .unwrap_or(false),
            };
            search_ok && type_ok
        })
        .collect();
    let total = filtered.len();
    let displayed: Vec<Value> = filtered.iter().take(100).map(|v| v.to_json()).collect();
    let data = json!({
        "videos": displayed,
        "shows": Value::Null,
        "totalCount": total,
        "search": search,
        "type": type_param,
    });
    render_panel(&state, "manageFragment.html", &data, "manage-panel")
}

fn fallback_trimmed_id(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `GET /api/video/manage/series/{seriesTitle}` (seriesEpisodesFragment.html)
pub async fn get_series_episodes_panel(
    State(state): State<AppState>,
    Path(series_title): Path<String>,
) -> Response {
    let pool = &state.video_db;
    let episodes = match video_repo::find_episodes_for_series(pool, &series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Error loading series episodes for '{}' (manage panel): {}",
                series_title, e
            );
            return html_ok(format!(
                "<div class='notification is-danger'><strong>Error loading series:</strong> {}</div>",
                e
            ));
        }
    };
    if episodes.is_empty() {
        return html_ok("<div class='notification is-danger'>Series not found</div>".to_string());
    }
    let representative = &episodes[0];
    let simple_episodes: Vec<Value> = episodes
        .iter()
        .map(|v| {
            json!({
                "id": v.id,
                "filename": v.filename,
                "title": v.title,
                "episodeTitle": v.episode_title,
                "introStart": v.intro_start,
                "introEnd": v.intro_end,
                "outroStart": v.outro_start,
                "outroEnd": v.outro_end,
                "recapStart": v.recap_start,
                "recapEnd": v.recap_end,
            })
        })
        .collect();
    let json_episodes = match serde_json::to_string(&simple_episodes) {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to serialize episodes: {}", e);
            "[]".to_string()
        }
    };

    let series = match video_repo::find_series_by_title(pool, &series_title).await {
        Ok(s) => s,
        Err(e) => {
            warn!("Failed to load series ids for '{}': {}", series_title, e);
            None
        }
    };
    let tvdb_id = series
        .as_ref()
        .and_then(|s| s.tvdb_id)
        .map(|v| v.to_string())
        .or_else(|| fallback_trimmed_id(&representative.tvdb_id));
    let tmdb_id = series
        .as_ref()
        .and_then(|s| s.tmdb_id)
        .map(|v| v.to_string())
        .or_else(|| fallback_trimmed_id(&representative.tmdb_id));

    let episode_json: Vec<Value> = episodes.iter().map(|v| v.to_json()).collect();
    let data = json!({
        "seriesTitle": series_title,
        "episodes": episode_json,
        "jsonEpisodes": json_episodes,
        "posterPath": representative.poster_path,
        "backdropPath": representative.backdrop_path,
        "showImdbId": representative.show_imdb_id,
        "tvdbId": tvdb_id,
        "tmdbId": tmdb_id,
    });
    render_panel(
        &state,
        "seriesEpisodesFragment.html",
        &data,
        "manage-series-episodes",
    )
}

/// `GET /api/video/manage/needs-attention?showIgnored=`
pub async fn get_needs_attention_panel(
    State(state): State<AppState>,
    Query(q): Query<Q>,
) -> Response {
    let include_ignored = q
        .get("showIgnored")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on"))
        .unwrap_or(false);
    let problematic = match video_repo::list_videos_needing_attention(
        &state.video_db,
        100,
        include_ignored,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            error!("Error loading videos needing attention: {}", e);
            return html_ok(
                "<div class='notification is-danger'>Failed to load videos needing attention</div>"
                    .to_string(),
            );
        }
    };
    let videos: Vec<Value> = problematic.iter().map(|v| v.to_json()).collect();
    let total = videos.len();
    let data = json!({
        "videos": videos,
        "workerRunning": state.metadata_enrichment.is_running(),
        "pendingFailures": state.metadata_enrichment.pending_failure_count(),
        "totalCount": total,
        "showIgnored": include_ignored,
    });
    render_panel(
        &state,
        "needsAttentionFragment.html",
        &data,
        "needs-attention",
    )
}

// ---------------------------------------------------------------- rescan / force refresh

async fn video_library_path(state: &AppState) -> Option<PathBuf> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
    .map(PathBuf::from)
}

/// Parent directories of every episode/resolved video path (relative paths are
/// joined onto the configured library root).
fn resolve_parent_dirs(
    episodes: &[VideoRow],
    library_path: &StdPath,
) -> std::collections::HashSet<PathBuf> {
    let mut dirs = std::collections::HashSet::new();
    for video in episodes {
        let Some(path) = video.path.as_deref().filter(|p| !p.trim().is_empty()) else {
            continue;
        };
        let full = if StdPath::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            library_path.join(path)
        };
        if let Some(parent) = full.parent() {
            dirs.insert(parent.to_path_buf());
        }
    }
    dirs
}

fn lexical_absolute(path: &StdPath, cwd: &StdPath) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn common_ancestor_dirs(parent_dirs: &std::collections::HashSet<PathBuf>) -> Option<PathBuf> {
    let mut common: Option<PathBuf> = None;
    for dir in parent_dirs {
        match &common {
            None => common = Some(dir.clone()),
            Some(current) => {
                let mut cur = current.clone();
                while !dir.starts_with(&cur) {
                    cur = cur.parent()?.to_path_buf();
                }
                common = Some(cur);
            }
        }
    }
    common
}

/// `VideoManagementApi.commonShowFolder`: the common folder of all episodes, when
/// it is inside the library root and named after the series.
fn common_show_folder(
    parent_dirs: &std::collections::HashSet<PathBuf>,
    library_path: &StdPath,
    series_title: &str,
    cwd: &StdPath,
) -> Option<PathBuf> {
    if series_title.trim().is_empty() || parent_dirs.is_empty() {
        return None;
    }
    let common = common_ancestor_dirs(parent_dirs)?;
    let file_name = common.file_name()?.to_string_lossy().to_string();
    let root = lexical_absolute(library_path, cwd);
    let normalized = lexical_absolute(&common, cwd);
    if normalized == root || !normalized.starts_with(&root) {
        return None;
    }
    if !file_name.eq_ignore_ascii_case(series_title.trim()) {
        debug!(
            "Not widening the rescan of '{}' to {}: the folder is not named after the series",
            series_title,
            common.display()
        );
        return None;
    }
    Some(common)
}

/// `POST /api/video/manage/series/rescan` (form-urlencoded `seriesTitle`)
pub async fn rescan_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let series_title = form.get("seriesTitle").cloned().unwrap_or_default();
    let pool = &state.video_db;
    let episodes = match video_repo::find_episodes_for_series(pool, &series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!("Error loading series '{}' for rescan: {}", series_title, e);
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    if episodes.is_empty() {
        return text(StatusCode::NOT_FOUND, "Series not found");
    }
    let Some(library_path) = video_library_path(&state).await else {
        return text(StatusCode::BAD_REQUEST, "Video library path not configured");
    };
    let parent_dirs = resolve_parent_dirs(&episodes, &library_path);
    info!(
        "Forcing rescan for series '{}' in {} directories",
        series_title,
        parent_dirs.len()
    );
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let progress = std::sync::Arc::new(jmedia_video::scanner::ScanProgress::new());
    let mut total = 0usize;
    if let Some(show_folder) = common_show_folder(&parent_dirs, &library_path, &series_title, &cwd)
        && !parent_dirs.contains(&show_folder)
    {
        info!(
            "Also rescanning show folder {} for '{}' so seasons missing from the database are found",
            show_folder.display(),
            series_title
        );
        let summary = jmedia_video::scanner::scan_directory(
            pool,
            &library_path,
            &show_folder,
            &progress,
            false,
        )
        .await;
        total += summary.created + summary.updated;
    }
    for dir in &parent_dirs {
        let summary =
            jmedia_video::scanner::scan_directory(pool, &library_path, dir, &progress, true).await;
        total += summary.created + summary.updated;
    }
    text(
        StatusCode::OK,
        format!("Rescan completed. Created/updated {total} videos."),
    )
}

/// `POST /api/video/manage/movie/force-refresh` (form-urlencoded `videoId`)
pub async fn force_refresh_movie(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let video_id = match parse_opt_i64(&form, "videoId") {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(video_id) = video_id else {
        return text(StatusCode::BAD_REQUEST, "videoId is required");
    };
    let pool = &state.video_db;
    let movie = match video_repo::find_video(pool, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return text(StatusCode::NOT_FOUND, "Movie not found"),
        Err(e) => {
            error!("Error loading movie {} for force refresh: {}", video_id, e);
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load movie");
        }
    };
    let Some(library_path) = video_library_path(&state).await else {
        return text(StatusCode::BAD_REQUEST, "Video library path not configured");
    };
    let Some(path) = movie.path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return text(StatusCode::BAD_REQUEST, "Could not resolve movie path");
    };
    let full_path = if StdPath::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        library_path.join(path)
    };
    let Some(parent_dir) = full_path.parent().map(|p| p.to_path_buf()) else {
        return text(
            StatusCode::BAD_REQUEST,
            "Could not determine movie directory",
        );
    };

    if let Err(e) = video_repo::delete_video_cascade(pool, &movie).await {
        error!("Force reload failed for movie {}: {}", video_id, e);
        return text(StatusCode::INTERNAL_SERVER_ERROR, "Force refresh failed");
    }
    info!(
        "Force reloaded video {} and its media file: {}",
        video_id, path
    );
    let progress = std::sync::Arc::new(jmedia_video::scanner::ScanProgress::new());
    let summary =
        jmedia_video::scanner::scan_directory(pool, &library_path, &parent_dir, &progress, true)
            .await;
    let total = summary.created + summary.updated;
    text(
        StatusCode::OK,
        format!("Force refresh completed. Re-imported {total} videos."),
    )
}

/// `POST /api/video/manage/series/force-refresh` (form-urlencoded `seriesTitle`)
pub async fn force_refresh_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let series_title = form.get("seriesTitle").cloned().unwrap_or_default();
    let pool = &state.video_db;
    let episodes = match video_repo::find_episodes_for_series(pool, &series_title).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "Error loading series '{}' for force refresh: {}",
                series_title, e
            );
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    if episodes.is_empty() {
        return text(StatusCode::NOT_FOUND, "Series not found");
    }
    let Some(library_path) = video_library_path(&state).await else {
        return text(StatusCode::BAD_REQUEST, "Video library path not configured");
    };
    let parent_dirs = resolve_parent_dirs(&episodes, &library_path);

    for episode in &episodes {
        if let Err(e) = video_repo::delete_video_cascade(pool, episode).await {
            error!(
                "Force reload failed for series '{}' episode {}: {}",
                series_title, episode.id, e
            );
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Force refresh failed");
        }
    }
    info!(
        "Force reloaded all episodes and media files for series: {}",
        series_title
    );
    let progress = std::sync::Arc::new(jmedia_video::scanner::ScanProgress::new());
    let mut total = 0usize;
    for dir in &parent_dirs {
        let summary =
            jmedia_video::scanner::scan_directory(pool, &library_path, dir, &progress, true).await;
        total += summary.created + summary.updated;
    }
    text(
        StatusCode::OK,
        format!("Force refresh completed. Re-imported {total} videos."),
    )
}

// ---------------------------------------------------------------- multi-episode split

async fn resolve_split_file(raw: Option<&str>) -> Option<PathBuf> {
    let path = raw?;
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('\0') {
        warn!("Split: invalid path '{}': NUL byte in path", path);
        return None;
    }
    let file = StdPath::new(trimmed);
    match tokio::fs::metadata(file).await {
        Ok(meta) if meta.is_file() => Some(file.to_path_buf()),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            debug!("Split: could not inspect path '{}': {}", path, e);
            None
        }
    }
}

/// `POST /api/video/manage/split/analyze` (form-urlencoded `path`)
pub async fn split_analyze(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    if !ctx.is_admin {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Admin access required" })),
        )
            .into_response();
    }
    let form = parse_form_body(&body);
    let Some(file) = resolve_split_file(form.get("path").map(String::as_str)).await else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "path must point at an existing file" })),
        )
            .into_response();
    };
    let plan = crate::episode_split::analyze(&state, &file).await;
    let mut map = serde_json::Map::new();
    map.insert(
        "file".to_string(),
        json!(file.to_string_lossy().to_string()),
    );
    map.insert("splittable".to_string(), json!(plan.is_splittable()));
    map.insert(
        "episodeRange".to_string(),
        json!(format!("{}-{}", plan.first_episode, plan.last_episode)),
    );
    map.insert(
        "durationSeconds".to_string(),
        json!(crate::episode_split::round2_public(plan.duration_seconds)),
    );
    map.insert(
        "cutSeconds".to_string(),
        json!(crate::episode_split::round2_public(plan.cut_seconds)),
    );
    map.insert("threeWay".to_string(), json!(plan.is_three_way()));
    if plan.is_three_way() {
        map.insert(
            "secondCutSeconds".to_string(),
            json!(crate::episode_split::round2_public(plan.second_cut_seconds)),
        );
        map.insert(
            "previewSeconds".to_string(),
            json!(crate::episode_split::round2_public(
                plan.second_cut_seconds - plan.cut_seconds
            )),
        );
    }
    map.insert("reason".to_string(), json!(plan.reason));
    if let Some(primary) = plan.primary {
        map.insert(
            "blackSeconds".to_string(),
            json!(crate::episode_split::round2_public(primary.black_seconds)),
        );
        map.insert(
            "silenceSeconds".to_string(),
            json!(crate::episode_split::round2_public(primary.silence_seconds)),
        );
        map.insert(
            "midpointDistanceSeconds".to_string(),
            json!(crate::episode_split::round2_public(
                primary.midpoint_distance_seconds
            )),
        );
    }
    (StatusCode::OK, Json(Value::Object(map))).into_response()
}

/// `POST /api/video/manage/split/apply` (form-urlencoded `path`, `archive`)
pub async fn split_apply(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    if !ctx.is_admin {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Admin access required" })),
        )
            .into_response();
    }
    let form = parse_form_body(&body);
    let Some(file) = resolve_split_file(form.get("path").map(String::as_str)).await else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "path must point at an existing file" })),
        )
            .into_response();
    };
    let keep_original = match form.get("archive") {
        None => true,
        Some(value) => !value.eq_ignore_ascii_case("false"),
    };
    let plan = crate::episode_split::analyze(&state, &file).await;
    let outcome = crate::episode_split::apply(&state, &plan, keep_original).await;
    let mut map = serde_json::Map::new();
    map.insert("ok".to_string(), json!(outcome.ok));
    map.insert("message".to_string(), json!(outcome.message));
    map.insert(
        "file".to_string(),
        json!(file.to_string_lossy().to_string()),
    );
    map.insert(
        "cutSeconds".to_string(),
        json!(crate::episode_split::round2_public(plan.cut_seconds)),
    );
    if let Some(path) = outcome.part_one.as_ref() {
        map.insert(
            "partOne".to_string(),
            json!(path.to_string_lossy().to_string()),
        );
    }
    if let Some(path) = outcome.part_two.as_ref() {
        map.insert(
            "partTwo".to_string(),
            json!(path.to_string_lossy().to_string()),
        );
    }
    if let Some(path) = outcome.archived_original.as_ref() {
        map.insert(
            "archivedOriginal".to_string(),
            json!(path.to_string_lossy().to_string()),
        );
    }
    if let Some(path) = outcome.promo.as_ref() {
        map.insert(
            "preview".to_string(),
            json!(path.to_string_lossy().to_string()),
        );
        map.insert(
            "previewSeconds".to_string(),
            json!(crate::episode_split::round2_public(outcome.promo_sec)),
        );
    }
    if outcome.part_one_seconds > 0.0 {
        map.insert(
            "partOneSeconds".to_string(),
            json!(crate::episode_split::round2_public(
                outcome.part_one_seconds
            )),
        );
    }
    if outcome.part_two_seconds > 0.0 {
        map.insert(
            "partTwoSeconds".to_string(),
            json!(crate::episode_split::round2_public(
                outcome.part_two_seconds
            )),
        );
    }
    let status = if outcome.ok {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    (status, Json(Value::Object(map))).into_response()
}

// ---------------------------------------------------------------- enrichment & verification endpoints (M35)

fn form_nonblank(form: &Form, key: &str) -> Option<String> {
    form.get(key).filter(|v| !v.trim().is_empty()).cloned()
}

fn parse_force_absolute(form: &Form) -> Option<bool> {
    form.get("forceAbsoluteNumbering").map(|raw| {
        let trimmed = raw.trim().to_lowercase();
        !(trimmed.is_empty() || trimmed == "false" || trimmed == "0" || trimmed == "off")
    })
}

/// `POST /api/video/manage/series/update-and-refetch`
pub async fn update_series_and_refetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let pool = &state.video_db;
    let mut series_title = form.get("seriesTitle").cloned();

    if let Some(new_title) = form_nonblank(&form, "newTitle")
        && series_title.as_deref() != Some(new_title.as_str())
    {
        if let Err(e) = update_series_title_videos(pool, series_title.as_deref(), &new_title).await
        {
            error!(
                "Failed to rename series '{}' -> '{}': {}",
                opt_or_null(series_title.as_deref()),
                new_title,
                e
            );
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update series");
        }
        series_title = Some(new_title);
    }

    let series_for_parse = series_title.clone().unwrap_or_default();
    let tvdb_id = parse_digits_id(
        form.get("tvdbId").map(String::as_str),
        "tvdbId",
        &series_for_parse,
    );
    let tmdb_id = parse_digits_id(
        form.get("tmdbId").map(String::as_str),
        "tmdbId",
        &series_for_parse,
    );

    if let Some(lengths) = form.get("absoluteSeasonLengths") {
        let force = parse_force_absolute(&form);
        match update_series_absolute_override(
            pool,
            series_title.as_deref(),
            Some(lengths.as_str()),
            force,
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return text(StatusCode::BAD_REQUEST, message),
            Err(e) => {
                error!("Failed to update absolute override: {}", e);
                return text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update series");
            }
        }
    }

    let queued = crate::video_metadata::update_series_and_refetch_metadata(
        &state,
        series_title.as_deref(),
        form_nonblank(&form, "posterPath").as_deref(),
        form_nonblank(&form, "backdropPath").as_deref(),
        form_nonblank(&form, "showImdbId").as_deref(),
        tvdb_id,
        tmdb_id,
    )
    .await;
    text(
        StatusCode::OK,
        format!("Queued {queued} episodes for background enrichment"),
    )
}

/// `POST /api/video/manage/series/refetch-images`
pub async fn refetch_series_images(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let series_title = form.get("seriesTitle").map(String::as_str).unwrap_or("");
    let result = crate::video_metadata::refetch_series_images(&state, series_title).await;
    use crate::video_metadata::RefetchStatus;
    let status = match result.status {
        RefetchStatus::NotFound => StatusCode::NOT_FOUND,
        RefetchStatus::BadRequest => StatusCode::BAD_REQUEST,
        RefetchStatus::Error => StatusCode::INTERNAL_SERVER_ERROR,
        RefetchStatus::Ok => StatusCode::OK,
    };
    text(status, result.message)
}

/// `POST /api/video/manage/re-enrich/{id}`
pub async fn re_enrich_video(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let video = match video_repo::find_video(&state.video_db, id).await {
        Ok(Some(v)) => v,
        Ok(None) => return text(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!("Manual re-enrichment failed for video {}: {}", id, e);
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Enrichment failed: {e}"),
            );
        }
    };
    crate::video_metadata::fetch_and_enrich_metadata(&state, id).await;
    let title = video.title.unwrap_or_default();
    text(
        StatusCode::OK,
        format!("Enrichment completed for '{title}'"),
    )
}

/// `POST /api/video/manage/search-enrich/{id}` (form body)
pub async fn search_enrich_video(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let season_number = match parse_opt_i32(&form, "seasonNumber") {
        Ok(value) => value,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let episode_number = match parse_opt_i32(&form, "episodeNumber") {
        Ok(value) => value,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let result = crate::video_metadata::apply_search_enrich_overrides(
        &state,
        id,
        form_nonblank(&form, "title").as_deref(),
        form_nonblank(&form, "seriesTitle").as_deref(),
        season_number,
        episode_number,
        form_nonblank(&form, "imdbId").as_deref(),
        form_nonblank(&form, "showImdbId").as_deref(),
        form_nonblank(&form, "tmdbId").as_deref(),
    )
    .await;
    let result = match result {
        Ok(Some(r)) => r,
        Ok(None) => return text(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!("Search-and-enrich failed for video {}: {}", id, e);
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Search failed: {e}"),
            );
        }
    };
    let video = result.video;
    let title = video.title.clone().unwrap_or_default();
    let mut cascaded: Vec<String> = Vec::new();
    if result.season_episodes > 0 {
        cascaded.push(format!(
            "{} episode(s) got the same season",
            result.season_episodes
        ));
    }
    if result.show_imdb_episodes > 0 {
        cascaded.push(format!(
            "{} got the series IMDb id",
            result.show_imdb_episodes
        ));
    }
    if result.tmdb_episodes > 0 {
        cascaded.push(format!("{} got the series TMDb id", result.tmdb_episodes));
    }
    let message = format!(
        "Enriched '{title}'{}",
        if cascaded.is_empty() {
            String::new()
        } else {
            format!(". Also fixed {}", cascaded.join(", "))
        }
    );
    info!(
        "Search-and-enrich completed for video {} ('{}'): {}",
        id, title, message
    );
    let body_json = json!({
        "success": true,
        "videoId": id,
        "title": video.title,
        "seasonFixes": result.season_episodes,
        "showImdbFixes": result.show_imdb_episodes,
        "tmdbFixes": result.tmdb_episodes,
        "message": message,
    });
    (StatusCode::OK, Json(body_json)).into_response()
}

/// `GET /api/video/manage/verification`
pub async fn get_verification_panel(State(state): State<AppState>) -> Response {
    let candidates = match video_repo::list_videos_for_verification(&state.video_db, 100).await {
        Ok(v) => v,
        Err(e) => {
            error!("Error loading verification candidates: {}", e);
            Vec::new()
        }
    };
    let videos: Vec<Value> = candidates.iter().map(|v| v.to_json()).collect();
    let total_count = videos.len();
    let data = json!({ "videos": videos, "totalCount": total_count });
    render_panel(
        &state,
        "verificationFragment.html",
        &data,
        "Metadata verification panel",
    )
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// `GET /api/video/manage/verification/preview/{id}?titleBlind=`
pub async fn get_verification_preview(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let video = match video_repo::find_video(&state.video_db, id).await {
        Ok(Some(v)) => v,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!("Failed to generate preview for video {}: {}", id, e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to generate preview",
            );
        }
    };
    let title_blind = q
        .get("titleBlind")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let preview = crate::video_metadata::preview_enrichment(&state, &video, title_blind).await;
    (StatusCode::OK, Json(preview)).into_response()
}

/// `POST /api/video/manage/verification/apply/{id}` (JSON object body)
pub async fn apply_verification(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let selections: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            warn!("Failed to apply verification for {}: {}", id, e);
            return json_error(StatusCode::BAD_REQUEST, "Invalid JSON");
        }
    };
    match crate::video_metadata::apply_verification_selections(&state, id, &selections).await {
        Ok(Some(video)) => {
            info!(
                "Applied verification selections for video {} ({})",
                id,
                video.title.unwrap_or_default()
            );
            (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response()
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!("Failed to apply verification for {}: {}", id, e);
            json_error(StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

/// `POST /api/video/manage/verification/re-enrich-blind/{id}`
pub async fn re_enrich_blind(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let video = match video_repo::find_video(&state.video_db, id).await {
        Ok(Some(v)) => v,
        Ok(None) => return text(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!("Blind re-enrichment failed for video {}: {}", id, e);
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Enrichment failed: {e}"),
            );
        }
    };
    crate::video_metadata::fetch_and_enrich_metadata(&state, id).await;
    let title = video.title.unwrap_or_default();
    text(
        StatusCode::OK,
        format!("Blind enrichment completed for '{title}'"),
    )
}

// ---------------------------------------------------------------- permanent conversion endpoints (M37)

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversionOptionsRequest {
    target_codec: Option<String>,
    target_container: Option<String>,
    target_audio_codec: Option<String>,
    crf: Option<i64>,
    preset: Option<String>,
    max_height: Option<i64>,
    keep_original: Option<bool>,
    verify_output: Option<bool>,
    min_savings_percent: Option<i64>,
    min_savings_bytes: Option<i64>,
}

impl ConversionOptionsRequest {
    fn into_options(self) -> crate::video_conversion::ConversionOptions {
        let defaults = crate::video_conversion::ConversionOptions::defaults();
        crate::video_conversion::ConversionOptions {
            target_codec: self.target_codec.unwrap_or(defaults.target_codec),
            target_container: self.target_container.unwrap_or(defaults.target_container),
            target_audio_codec: self
                .target_audio_codec
                .unwrap_or(defaults.target_audio_codec),
            crf: self.crf.unwrap_or(defaults.crf),
            preset: self.preset,
            max_height: self.max_height.unwrap_or(0),
            keep_original: self.keep_original.unwrap_or(true),
            verify_output: self.verify_output.unwrap_or(defaults.verify_output),
            min_savings_percent: self
                .min_savings_percent
                .unwrap_or(defaults.min_savings_percent),
            min_savings_bytes: self.min_savings_bytes.unwrap_or(defaults.min_savings_bytes),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchConversionRequest {
    video_ids: Option<Vec<i64>>,
    options: Option<ConversionOptionsRequest>,
}

/// `POST /api/video/manage/convert/batch`
pub async fn start_batch_conversion(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let request: BatchConversionRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            warn!("Invalid batch conversion request: {}", e);
            return json_error(StatusCode::BAD_REQUEST, "Invalid JSON");
        }
    };
    let Some(video_ids) = request.video_ids.filter(|ids| !ids.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "No video IDs provided");
    };
    let requested_total = video_ids.len() as i64;
    let options = request.options.map(|o| o.into_options());
    let Some(batch_id) =
        state
            .video_conversion
            .start_batch_conversion(&state, Some(video_ids), options)
    else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start batch conversion",
        );
    };
    let total = state
        .video_conversion
        .get_batch_info(&batch_id)
        .map(|b| b.total())
        .unwrap_or(requested_total);
    (
        StatusCode::OK,
        Json(json!({ "batchId": batch_id, "total": total })),
    )
        .into_response()
}

/// `GET /api/video/manage/convert/batch/status/{batchId}`
pub async fn get_batch_status(
    State(state): State<AppState>,
    Path(batch_id): Path<String>,
) -> Response {
    let Some(batch) = state.video_conversion.get_batch_info(&batch_id) else {
        return json_error(StatusCode::NOT_FOUND, "Batch not found");
    };
    let snap = batch.snapshot();
    let body = format!(
        "{{\"batchId\":\"{}\",\"total\":{},\"completed\":{},\"failed\":{},\"remaining\":{},\"active\":{},\"cancelled\":{}}}",
        snap.batch_id,
        snap.total,
        snap.completed,
        snap.failed,
        snap.remaining,
        snap.active,
        snap.cancelled
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

/// `POST /api/video/manage/convert/{id}`
pub async fn start_conversion(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let options = if body.trim().is_empty() {
        crate::video_conversion::ConversionOptions::defaults()
    } else {
        match serde_json::from_str::<ConversionOptionsRequest>(&body) {
            Ok(req) => req.into_options(),
            Err(e) => {
                warn!("Invalid conversion options for video {}: {}", id, e);
                return json_error(StatusCode::BAD_REQUEST, "Invalid JSON");
            }
        }
    };
    match video_repo::find_video(&state.video_db, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Video not found"),
        Err(e) => {
            error!("start_conversion lookup failed for {}: {}", id, e);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    let Some(job) = state
        .video_conversion
        .start_conversion(&state, id, options)
        .await
    else {
        return json_error(StatusCode::NOT_FOUND, "Could not start conversion");
    };
    let snap = job.snapshot();
    (
        StatusCode::OK,
        Json(json!({
            "jobId": snap.job_id,
            "videoId": id,
            "status": snap.status.name(),
        })),
    )
        .into_response()
}

/// `GET /api/video/manage/convert/status/{jobId}`
pub async fn get_conversion_status(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    let Some(job) = state.video_conversion.get_job_status(&job_id) else {
        return json_error(StatusCode::NOT_FOUND, "Job not found");
    };
    let snap = job.snapshot();
    (
        StatusCode::OK,
        Json(json!({
            "jobId": snap.job_id,
            "videoId": snap.video_id,
            "status": snap.status.name(),
            "progressPercent": snap.progress_percent,
            "message": snap.message,
            "errorMessage": snap.error_message.unwrap_or_default(),
        })),
    )
        .into_response()
}

/// `POST /api/video/manage/convert/cancel/{jobId}`
pub async fn cancel_conversion_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return json_error(StatusCode::FORBIDDEN, "Admin access required");
    }
    if state.video_conversion.cancel_job(&job_id) {
        info!("Cancellation requested for conversion job {}", job_id);
        (
            StatusCode::OK,
            Json(json!({ "jobId": job_id, "cancellationRequested": true })),
        )
            .into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "Job not found")
    }
}

/// `POST /api/video/manage/convert/batch/{batchId}/cancel`
pub async fn cancel_conversion_batch(
    State(state): State<AppState>,
    Path(batch_id): Path<String>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return json_error(StatusCode::FORBIDDEN, "Admin access required");
    }
    if state.video_conversion.cancel_batch(&batch_id) {
        info!("Cancellation requested for conversion batch {}", batch_id);
        (
            StatusCode::OK,
            Json(json!({ "batchId": batch_id, "cancellationRequested": true })),
        )
            .into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "Batch not found")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracket_prefix_cleaning_matches_java() {
        assert_eq!(
            clean_bracket_prefix(Some("[Judas] Bleach - 257")).as_deref(),
            Some("Bleach - 257")
        );
        assert_eq!(
            clean_bracket_prefix(Some("[A] [B] Show")).as_deref(),
            Some("Show")
        );
        assert_eq!(clean_bracket_prefix(Some("[Only]")), None);
        assert_eq!(clean_bracket_prefix(None), None);
        assert_eq!(
            clean_bracket_prefix(Some("Plain Title")).as_deref(),
            Some("Plain Title")
        );
        // Trailing whitespace is trimmed when there is a leading tag difference.
        assert_eq!(
            clean_bracket_prefix(Some("No Brackets ")).as_deref(),
            Some("No Brackets")
        );
        assert_eq!(
            clean_bracket_prefix(Some("(Round) Tag Title")).as_deref(),
            Some("Tag Title")
        );
    }

    #[test]
    fn override_json_requires_contiguous_positive_seasons() {
        assert!(parse_and_validate_override("{\"1\":25,\"2\":25}").is_some());
        assert!(parse_and_validate_override("{\"1\":10}").is_some());
        assert!(parse_and_validate_override("{\"1\":25,\"3\":10}").is_none());
        assert!(parse_and_validate_override("{\"2\":5}").is_none());
        assert!(parse_and_validate_override("{\"1\":0,\"2\":5}").is_none());
        assert!(parse_and_validate_override("{\"1\":-1}").is_none());
        assert!(parse_and_validate_override("{}").is_none());
        assert!(parse_and_validate_override("[]").is_none());
        assert!(parse_and_validate_override("not json").is_none());
        let parsed = parse_season_counts("{\"1\":\"10\",\"2\":25.7,\"x\":5,\"3\":0}").unwrap();
        assert_eq!(parsed.get(&1), Some(&10));
        assert_eq!(parsed.get(&2), Some(&25));
        assert!(!parsed.contains_key(&3));
    }

    #[test]
    fn id_change_and_digits_parsing() {
        assert!(!is_id_changed_str(None, Some("tt1")));
        assert!(!is_id_changed_str(Some("  "), Some("tt1")));
        assert!(!is_id_changed_str(Some(" tt1 "), Some("tt1")));
        assert!(is_id_changed_str(Some("tt2"), Some("tt1")));
        assert!(is_id_changed_str(Some("tt1"), None));
        assert!(!is_id_changed_int(None, Some("5")));
        assert!(is_id_changed_int(Some(5), Some("4")));
        assert!(!is_id_changed_int(Some(5), Some("5")));
        assert_eq!(parse_digits_id(Some(" 76773 "), "tvdbId", "S"), Some(76773));
        assert_eq!(parse_digits_id(Some("abc"), "tvdbId", "S"), None);
        assert_eq!(parse_digits_id(Some(""), "tvdbId", "S"), None);
        assert_eq!(parse_digits_id(Some("-5"), "tvdbId", "S"), None);
        assert_eq!(parse_digits_id(Some("99999999999"), "tvdbId", "S"), None);
        assert_eq!(parse_digits_id(None, "tvdbId", "S"), None);
    }

    #[test]
    fn ignore_flags_and_folder_prefix() {
        assert!(form_ignored_flag(None));
        assert!(form_ignored_flag(Some("")));
        assert!(form_ignored_flag(Some("1")));
        assert!(form_ignored_flag(Some("true")));
        assert!(form_ignored_flag(Some("TRUE")));
        assert!(form_ignored_flag(Some("on")));
        assert!(!form_ignored_flag(Some("0")));
        assert!(!form_ignored_flag(Some("false")));
        assert!(!form_ignored_flag(Some("off")));
        assert_eq!(
            folder_prefix(r"C:\Media\Show\S01\E01.mkv").map(|(_, l)| l),
            Some("c:/media/show/s01/".to_string())
        );
        assert_eq!(folder_prefix("/rootfile.mkv"), None);
        assert_eq!(folder_prefix("file.mkv"), None);
    }
}
