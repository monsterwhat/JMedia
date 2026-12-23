//! Server-rendered video UI fragments — port of the browse/history/watchlist/
//! details/story fragments of `API/Rest/VideoUiApi.java` (first batch):
//! hero, movies, shows, seasons, episodes, folder/extras episodes, history,
//! admin history, watchlist, details, subtitle selector/settings, suggestions,
//! requests, live-tv shell, now-playing (fragment + carousel) and the series
//! episode JSON list.
//!
//! `optimized-carousels`, `cinema-home-fragment`, `playback-fragment` and
//! `live-channel-playback-fragment` live in dedicated modules; TMDb external
//! search/details/season and catalogue "missing episodes" rows are included
//! below. External-video cross-library lists (movies/shows/seasons/episodes/
//! history) are merged in where Java includes them.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Extension;
use axum::Json;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_core::api::ApiResponse;
use jmedia_core::video::{SeasonEpisode, SeasonLayout, clean_show_name};
use jmedia_db::external_video_repo::{self, ExternalVideoRow};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SeriesRow, VideoRow, VideoStateRow};
use serde_json::{Map, Value, json};
use tracing::{debug, error, warn};

use crate::AppState;
use crate::middleware::AuthContext;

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

fn qstr(q: &Q, key: &str, default: &str) -> String {
    q.get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn qsearch(q: &Q) -> String {
    q.get("search").cloned().unwrap_or_default()
}

async fn active_profile_id(state: &AppState, ctx: &AuthContext) -> Option<i64> {
    settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.id)
}

async fn load_states(state: &AppState, profile_id: Option<i64>) -> HashMap<i64, VideoStateRow> {
    let Some(pid) = profile_id else {
        return HashMap::new();
    };
    match video_repo::list_states_for_profile(&state.video_db, pid).await {
        Ok(rows) => rows
            .into_iter()
            .map(|s| (s.video_id.unwrap_or(0), s))
            .collect(),
        Err(e) => {
            warn!("Could not load video states for profile {}: {}", pid, e);
            HashMap::new()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StateMode {
    /// Movies/episodes: always populate watchProgress / percent / watched.
    Full,
    /// History: only set progress fields when progress > 0.
    HistoryProgress,
}

fn with_state(video: &VideoRow, state: Option<&VideoStateRow>, mode: StateMode) -> Value {
    let mut val = video.to_json();
    if let Value::Object(map) = &mut val {
        match mode {
            StateMode::Full => {
                let progress = state.and_then(|s| s.watch_progress);
                map.insert(
                    "watchProgress".to_string(),
                    progress.map(|p| json!(p)).unwrap_or(Value::Null),
                );
                map.insert(
                    "watchProgressPercent".to_string(),
                    json!(progress.map(|p| (p * 100.0).round() as i64).unwrap_or(0)),
                );
                map.insert(
                    "watched".to_string(),
                    json!(state.and_then(|s| s.watched).unwrap_or(false)),
                );
            }
            StateMode::HistoryProgress => {
                if let Some(p) = state.and_then(|s| s.watch_progress).filter(|p| *p > 0.0) {
                    map.insert("watchProgress".to_string(), json!(p));
                    map.insert(
                        "watchProgressPercent".to_string(),
                        json!((p * 100.0).round() as i64),
                    );
                }
            }
        }
    }
    val
}

fn java_url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => {
                out.push(*b as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn java_string_hash(s: &str) -> i32 {
    let mut h: i32 = 0;
    for c in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(c as i32);
    }
    h
}

fn escape_html_str(t: &str) -> String {
    t.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn get_pagination_numbers(current: i64, total: i64) -> Vec<i64> {
    let mut out = Vec::new();
    if total <= 0 {
        return out;
    }
    for i in 1..=total {
        if i == 1 || i == total || (i - current).abs() <= 2 {
            out.push(i);
        }
    }
    out
}

fn render_or_500(state: &AppState, template: &str, data: &Value, context: &str) -> Response {
    match state.templates.render(template, data) {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!("{}: template {} failed: {}", context, template, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn render_or_html(state: &AppState, template: &str, data: &Value, error_html: &str) -> Response {
    match state.templates.render(template, data) {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!("Template {} failed: {}", template, e);
            html_ok(error_html.replace("{error}", &escape_html_str(&e)))
        }
    }
}

async fn profile_initials_map(state: &AppState, profile_ids: &[i64]) -> Value {
    let mut out = Map::new();
    let mut seen = HashSet::new();
    for pid in profile_ids {
        if !seen.insert(*pid) {
            continue;
        }
        let initials = match jmedia_db::repo::find_profile_by_id(&state.settings, *pid).await {
            Ok(Some(p)) => {
                let name = p.name.trim();
                if name.is_empty() {
                    "?".to_string()
                } else {
                    let parts: Vec<&str> = name.split_whitespace().collect();
                    if parts.len() == 1 {
                        parts[0].chars().take(2).collect::<String>().to_uppercase()
                    } else {
                        let first = parts[0].chars().next().unwrap_or('?');
                        let last = parts[parts.len() - 1].chars().next().unwrap_or('?');
                        format!("{first}{last}").to_uppercase()
                    }
                }
            }
            _ => "?".to_string(),
        };
        out.insert(pid.to_string(), Value::String(initials));
    }
    Value::Object(out)
}

fn series_metadata_map(series: Option<&SeriesRow>) -> BTreeMap<i32, i32> {
    let mut metadata = BTreeMap::new();
    if let Some(raw) = series.and_then(|s| s.season_episode_counts.as_deref())
        && let Ok(map) = serde_json::from_str::<BTreeMap<String, Value>>(raw)
    {
        for (k, v) in map {
            if let (Ok(season), Some(count)) = (k.trim().parse::<i32>(), v.as_i64()) {
                metadata.insert(season, count as i32);
            }
        }
    }
    metadata
}

fn to_season_episodes(episodes: &[VideoRow]) -> Vec<SeasonEpisode> {
    episodes
        .iter()
        .map(|v| SeasonEpisode {
            id: v.id,
            season_number: v.season_number.map(|s| s as i32),
            episode_number: v.episode_number.map(|e| e as i32),
            content_type: v.content_type.clone(),
            season_suffix: v.season_suffix.clone(),
        })
        .collect()
}

/// `VideoUiApi.isCompleteRun`: local unique episodes match the TMDb catalogue total.
fn is_complete_run(local_unique_episodes: i64, catalogue_episode_total: i64) -> bool {
    local_unique_episodes > 0 && local_unique_episodes == catalogue_episode_total
}

/// `VideoUiApi.absoluteEpisodeNumber`: 1-based absolute episode number across
/// seasons, or `None` when an earlier season has no known length.
fn absolute_episode_number(
    season: i32,
    episode: i32,
    season_lengths: &BTreeMap<i32, i32>,
) -> Option<i32> {
    if season <= 0 || episode <= 0 {
        return None;
    }
    let mut offset = 0i32;
    for s in 1..season {
        let length = *season_lengths.get(&s)?;
        if length <= 0 {
            return None;
        }
        offset += length;
    }
    Some(offset + episode)
}

/// `VideoUiApi.usesAbsoluteEpisodeNumbers`: first episode number is not 1.
fn uses_absolute_episode_numbers(episode_numbers: &[i32]) -> bool {
    episode_numbers.first().is_some_and(|first| *first != 1)
}

/// One `missingEpisodes` row from the episodes fragment catalogue.
fn missing_episode_item(
    number: i32,
    title: String,
    ep: &crate::tmdb_catalog::CatalogEpisode,
) -> Value {
    let future = is_future_iso_date(ep.air_date.as_deref());
    let state = if future {
        "UNRELEASED"
    } else if ep
        .air_date
        .as_deref()
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        "TBA"
    } else {
        "MISSING"
    };
    json!({
        "number": number,
        "title": title,
        "overview": ep.overview,
        "airDate": ep.air_date,
        "airDateDisplay": crate::tmdb_catalog::format_air_date(ep.air_date.as_deref()),
        "stillUrl": crate::tmdb_catalog::tmdb_image_url(ep.still_path.as_deref(), "w300"),
        "state": state,
    })
}

/// `VideoUiApi.buildFoldedMissingEpisodes`: when TMDb folds several folder
/// seasons into one metadata season, match by absolute position and rebase the
/// displayed number onto the requested folder season.
async fn build_folded_missing_episodes(
    state: &AppState,
    layout: &SeasonLayout,
    display_season: i32,
    local_episodes: &[VideoRow],
    tmdb_id: i32,
) -> Vec<Value> {
    let Some(range) = layout.absolute_ranges.get(&display_season).copied() else {
        return Vec::new();
    };
    let present: HashSet<i32> = local_episodes
        .iter()
        .filter_map(|ep| layout.absolute_index.get(&ep.id).copied())
        .collect();
    let Some(show) = state.tmdb.get_show(state, tmdb_id).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut offset = 0i32;
    for season in &show.seasons {
        if *season <= 0 {
            continue;
        }
        let count = show.counts.get(season).copied().unwrap_or(0);
        if count <= 0 {
            continue;
        }
        if let Some(catalog) = state.tmdb.get_season(state, tmdb_id, *season).await {
            for ep in &catalog.episodes {
                let abs = offset + ep.number;
                if abs < range.0 || abs > range.1 || present.contains(&abs) {
                    continue;
                }
                let number = abs - range.0 + 1;
                let title = match ep.name.as_deref() {
                    Some(name) if !name.trim().is_empty() => name.to_string(),
                    _ => format!("Episode {number}"),
                };
                out.push(missing_episode_item(number, title, ep));
            }
        }
        offset += count;
    }
    out
}

/// `VideoUiApi.isFutureDate`: ISO `yyyy-MM-dd` strictly after today.
fn is_future_iso_date(iso_date: Option<&str>) -> bool {
    let Some(raw) = iso_date.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    match chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        Ok(date) => date > chrono::Local::now().date_naive(),
        Err(e) => {
            debug!("isFutureDate: unparseable date '{}': {}", raw, e);
            false
        }
    }
}

/// `VideoUiApi.getHistoryFragment` externalHistory map shape.
fn external_history_entry_json(ev: &ExternalVideoRow) -> Value {
    json!({
        "id": ev.id,
        "title": ev.title,
        "seasonNumber": ev.season_number,
        "episodeNumber": ev.episode_number,
        "entryType": ev.entry_type.clone().unwrap_or_default(),
        "watchProgress": ev.watch_progress,
        "progressPercent": ev
            .watch_progress
            .map(|p| (p * 100.0).round() as i64)
            .unwrap_or(0),
    })
}

// ---------------------------------------------------------------- hero

/// `GET /api/video/ui/hero-fragment`
pub async fn hero_fragment(State(state): State<AppState>) -> Response {
    let result: Result<String, String> = async {
        let mut movies = video_repo::list_active_movies_by_date_added(&state.video_db, 100)
            .await
            .map_err(|e| e.to_string())?;
        // Stable sort: movies with a description first (matches Java's comparator).
        movies.sort_by_key(|v| v.description.is_none());
        movies.truncate(5);
        let featured: Vec<Value> = movies.iter().map(|v| v.to_json()).collect();
        state.templates.render(
            "optimizedHeroFragment.html",
            &json!({ "featured": featured }),
        )
    }
    .await;
    match result {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!("Error generating hero fragment: {}", e);
            html_ok(String::new())
        }
    }
}

// ---------------------------------------------------------------- movies

async fn movies_common(state: &AppState, ctx: &AuthContext, q: &Q, more: bool) -> Response {
    let page = match crate::http::query_int(q, "page") {
        Ok(value) => value.unwrap_or(1).max(1),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(q, "limit") {
        Ok(value) => value.unwrap_or(40).clamp(1, 500),
        Err(resp) => return resp,
    };
    let sort_by = qstr(q, "sortBy", "dateAdded");
    let sort_dir = qstr(q, "sortDirection", "desc");
    let search = qsearch(q);
    let (rows, total) = match video_repo::find_videos_page_by_type(
        &state.video_db,
        "movie",
        page,
        limit,
        &sort_by,
        &sort_dir,
        &search,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            error!("movies-fragment query failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let profile_id = active_profile_id(state, ctx).await;
    let states = load_states(state, profile_id).await;
    let movies: Vec<Value> = rows
        .iter()
        .map(|m| with_state(m, states.get(&m.id), StateMode::Full))
        .collect();
    let external_movies: Vec<Value> =
        match external_video_repo::find_external_movies_filtered(&state.video_db, &search).await {
            Ok(rows) => rows
                .iter()
                .map(external_video_repo::external_video_entity_json)
                .collect(),
            Err(e) => {
                warn!("movies-fragment external lookup failed: {}", e);
                Vec::new()
            }
        };
    let total_items = total + external_movies.len() as i64;
    let total_pages = ((total_items as f64) / (limit as f64)).ceil() as i64;
    let has_more = page < total_pages;
    let next_page = page + 1;
    let template = if more {
        "movieItemsFragment.html"
    } else {
        "movieListContent.html"
    };
    let mut data = json!({
        "movies": movies,
        "externalMovies": external_movies,
        "limit": limit,
        "nextPage": next_page,
        "hasMore": has_more,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "search": search,
    });
    if !more {
        data["currentPage"] = json!(page);
        data["totalItems"] = json!(total_items);
        data["totalPages"] = json!(total_pages);
        data["pageNumbers"] = json!(get_pagination_numbers(page, total_pages));
    }
    render_or_500(state, template, &data, "movies-fragment")
}

/// `GET /api/video/ui/movies-fragment`
pub async fn movies_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    movies_common(&state, &ctx, &q, false).await
}

/// `GET /api/video/ui/movies-fragment-more`
pub async fn movies_fragment_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    movies_common(&state, &ctx, &q, true).await
}

// ---------------------------------------------------------------- shows

struct SeriesGroup {
    title: String,
    date_added: Option<String>,
    last_watched: Option<String>,
}

struct SeriesPage {
    entries: Vec<Value>,
    progress: Value,
    total: i64,
    total_pages: i64,
}

async fn build_series_page(
    state: &AppState,
    ctx: &AuthContext,
    page: i64,
    limit: i64,
    sort_by: &str,
    sort_dir: &str,
    search: &str,
) -> Result<SeriesPage, String> {
    let search_opt = if search.trim().is_empty() {
        None
    } else {
        Some(search)
    };
    let rows = video_repo::list_episode_series_sort_rows(&state.video_db, search_opt)
        .await
        .map_err(|e| e.to_string())?;
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, SeriesGroup> = HashMap::new();
    for (series_title, date_added, last_watched) in rows {
        let cleaned = clean_show_name(&series_title);
        let mut key = cleaned.to_lowercase().trim().to_string();
        if key.is_empty() {
            key = series_title.to_lowercase().trim().to_string();
        }
        if let Some(group) = map.get_mut(&key) {
            if sort_by == "dateAdded" {
                if let Some(da) = &date_added
                    && group.date_added.as_ref().is_none_or(|cur| da > cur)
                {
                    group.date_added = Some(da.clone());
                    group.title = series_title.clone();
                }
            } else if sort_by == "lastWatched"
                && let Some(lw) = &last_watched
                && group.last_watched.as_ref().is_none_or(|cur| lw > cur)
            {
                group.last_watched = Some(lw.clone());
                group.title = series_title.clone();
            }
        } else {
            map.insert(
                key.clone(),
                SeriesGroup {
                    title: series_title,
                    date_added,
                    last_watched,
                },
            );
            order.push(key);
        }
    }
    let desc = sort_dir.eq_ignore_ascii_case("desc");
    order.sort_by(|a, b| {
        let ga = &map[a];
        let gb = &map[b];
        let ord = if sort_by == "dateAdded" {
            ga.date_added.cmp(&gb.date_added)
        } else if sort_by == "lastWatched" {
            ga.last_watched.cmp(&gb.last_watched)
        } else {
            ga.title.to_lowercase().cmp(&gb.title.to_lowercase())
        };
        if desc { ord.reverse() } else { ord }
    });
    let total = order.len() as i64;
    let total_pages = if limit > 0 {
        ((total as f64) / (limit as f64)).ceil() as i64
    } else {
        0
    };
    let start = ((page.max(1) - 1) * limit).max(0) as usize;
    let page_keys: Vec<&String> = order
        .iter()
        .skip(start)
        .take(limit.max(0) as usize)
        .collect();

    let mut all_episodes = video_repo::list_all_regular_episodes(&state.video_db)
        .await
        .map_err(|e| e.to_string())?;
    if all_episodes.is_empty() {
        all_episodes = video_repo::list_all_videos(&state.video_db)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|v| {
                v.video_type
                    .as_deref()
                    .map(|t| t.eq_ignore_ascii_case("episode"))
                    .unwrap_or(false)
                    && v.content_type
                        .as_deref()
                        .is_none_or(|c| c.eq_ignore_ascii_case("episode"))
            })
            .collect();
    }

    let mut entries: Vec<Value> = Vec::new();
    for key in &page_keys {
        let group = &map[*key];
        let sample = all_episodes.iter().find(|v| {
            v.series_title
                .as_deref()
                .map(|t| t.eq_ignore_ascii_case(&group.title))
                .unwrap_or(false)
        });
        if let Some(sample) = sample {
            entries.push(json!({
                "rawTitle": group.title,
                "encodedTitle": java_url_encode(&group.title),
                "cssId": format!("series-{}", java_string_hash(&group.title).wrapping_abs()),
                "sampleVideoId": sample.id,
            }));
        }
    }

    // Merge external series titles after the local page (Java skips merging
    // when the local page has no titles; the caller handles that empty state).
    if !page_keys.is_empty() {
        match external_video_repo::find_external_series_titles(&state.video_db).await {
            Ok(external_titles) => {
                let existing_titles: HashSet<String> = entries
                    .iter()
                    .filter_map(|e| e.get("rawTitle").and_then(Value::as_str))
                    .map(|t| t.to_lowercase())
                    .collect();
                let search_lower = search.to_lowercase();
                let has_search = !search.trim().is_empty();
                for ext_title in external_titles {
                    let lower = ext_title.to_lowercase();
                    if existing_titles.contains(&lower) {
                        continue;
                    }
                    if has_search && !lower.contains(&search_lower) {
                        continue;
                    }
                    entries.push(json!({
                        "rawTitle": ext_title,
                        "encodedTitle": java_url_encode(&ext_title),
                        "cssId": format!(
                            "series-ext-{}",
                            java_string_hash(&ext_title).wrapping_abs()
                        ),
                        "sampleVideoId": Value::Null,
                    }));
                }
            }
            Err(e) => warn!("shows-fragment external lookup failed: {}", e),
        }
    }

    // Per-show watch progress (external series have no local episodes → 0/0/0).
    let mut episodes_by_series: HashMap<String, Vec<&VideoRow>> = HashMap::new();
    for ep in &all_episodes {
        if let Some(title) = ep.series_title.as_deref() {
            episodes_by_series
                .entry(title.to_lowercase())
                .or_default()
                .push(ep);
        }
    }
    let profile_id = active_profile_id(state, ctx).await;
    let states = load_states(state, profile_id).await;
    let mut progress_map = Map::new();
    for entry in &entries {
        let title = entry.get("rawTitle").and_then(Value::as_str).unwrap_or("");
        let eps = episodes_by_series
            .get(&title.to_lowercase())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let total_eps = eps.len() as i64;
        let watched = eps
            .iter()
            .filter(|ep| states.get(&ep.id).and_then(|s| s.watched).unwrap_or(false))
            .count() as i64;
        let percent = if total_eps > 0 {
            watched * 100 / total_eps
        } else {
            0
        };
        progress_map.insert(
            title.to_string(),
            json!({ "watched": watched, "total": total_eps, "percent": percent }),
        );
    }
    Ok(SeriesPage {
        entries,
        progress: Value::Object(progress_map),
        total,
        total_pages,
    })
}

async fn shows_common(state: &AppState, ctx: &AuthContext, q: &Q, more: bool) -> Response {
    let page = match crate::http::query_int(q, "page") {
        Ok(value) => value.unwrap_or(1).max(1),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(q, "limit") {
        Ok(value) => value.unwrap_or(40).clamp(1, 500),
        Err(resp) => return resp,
    };
    let sort_by = qstr(q, "sortBy", "dateAdded");
    let sort_dir = qstr(q, "sortDirection", "desc");
    let search = qsearch(q);
    let series_page =
        match build_series_page(state, ctx, page, limit, &sort_by, &sort_dir, &search).await {
            Ok(p) => p,
            Err(e) => {
                error!("shows-fragment query failed: {}", e);
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
    if series_page.entries.is_empty() {
        if more {
            return html_ok(String::new());
        }
        let mut empty = String::from(
            "<div class='library-header'><h1 class='library-title'>TV Shows</h1></div>",
        );
        if !search.is_empty() {
            empty.push_str(&format!(
                "<div class='carousel-empty-state'><i class='pi pi-search'></i><h3>No results for \"{}\"</h3><p>Try a different search term.</p></div>",
                escape_html_str(&search)
            ));
        } else {
            empty.push_str(
                "<div class='carousel-empty-state'><i class='pi pi-desktop'></i><h3>No shows found</h3><p>Try scanning your library or check if your episodes have series titles.</p></div>",
            );
        }
        return html_ok(empty);
    }
    let has_more = page < series_page.total_pages;
    let next_page = page + 1;
    let template = if more {
        "seriesItemsFragment.html"
    } else {
        "seriesListContent.html"
    };
    let mut data = json!({
        "series": series_page.entries,
        "showProgress": series_page.progress,
        "limit": limit,
        "nextPage": next_page,
        "hasMore": has_more,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "search": search,
    });
    if !more {
        data["currentPage"] = json!(page);
        data["totalItems"] = json!(series_page.total);
        data["totalPages"] = json!(series_page.total_pages);
    }
    render_or_500(state, template, &data, "shows-fragment")
}

/// `GET /api/video/ui/shows-fragment`
pub async fn shows_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    shows_common(&state, &ctx, &q, false).await
}

/// `GET /api/video/ui/shows-fragment-more`
pub async fn shows_fragment_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    shows_common(&state, &ctx, &q, true).await
}

// ---------------------------------------------------------------- seasons

/// `GET /api/video/ui/shows/{seriesTitle}/seasons-fragment`
pub async fn seasons_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(series_title): AxPath<String>,
) -> Response {
    let err_html = "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading seasons</h3><p>{error}</p></div>";
    let result: Result<String, String> = async {
        let decoded_title = series_title.clone();
        // JAX-RS decodes @PathParam, so Java's `seriesTitle` (passed to templates
        // as `encodedSeriesTitle`) is the decoded title, e.g. spaces not `%20`.
        let encoded_title = decoded_title.clone();
        let mut episodes = video_repo::find_episodes_for_series(&state.video_db, &decoded_title)
            .await
            .map_err(|e| e.to_string())?;
        if episodes.is_empty() {
            episodes = video_repo::find_episodes_for_series_ci(&state.video_db, &decoded_title)
                .await
                .map_err(|e| e.to_string())?;
        }
        // Java getSeasonsFragment triggers fire-and-forget series text enrichment
        // (case-insensitive title lookup) before building the season cards.
        if !decoded_title.trim().is_empty() {
            match video_repo::find_series_by_title_case_insensitive(&state.video_db, &decoded_title)
                .await
            {
                Ok(Some(series)) => {
                    crate::video_metadata::enrich_series_text_metadata_async(&state, series.id);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!(
                        "Could not trigger async enrichment for series '{}': {}",
                        decoded_title,
                        e
                    );
                }
            }
        }
        let normal: Vec<VideoRow> = episodes
            .iter()
            .filter(|v| {
                v.season_number.is_some()
                    && v.content_type
                        .as_deref()
                        .is_none_or(|c| c.eq_ignore_ascii_case("episode"))
            })
            .cloned()
            .collect();
        let no_season: Vec<&VideoRow> = episodes
            .iter()
            .filter(|v| {
                v.season_number.is_none()
                    || v.content_type
                        .as_deref()
                        .is_some_and(|c| !c.eq_ignore_ascii_case("episode"))
            })
            .collect();

        // Suffix groups (OVA/OAD seasons stay their own cards).
        let mut suffix_groups: Vec<(String, Vec<VideoRow>)> = Vec::new();
        for ep in &normal {
            if let Some(suffix) = ep.season_suffix.as_deref().filter(|s| !s.trim().is_empty()) {
                let key = format!("{}|{}", ep.season_number.unwrap_or(0), suffix);
                if let Some(entry) = suffix_groups.iter_mut().find(|(k, _)| *k == key) {
                    entry.1.push(ep.clone());
                } else {
                    suffix_groups.push((key, vec![ep.clone()]));
                }
            }
        }

        let series =
            video_repo::find_series_by_title_case_insensitive(&state.video_db, &decoded_title)
                .await
                .ok()
                .flatten();
        let layout = SeasonLayout::resolve(
            &to_season_episodes(&normal),
            &series_metadata_map(series.as_ref()),
        );

        // Expected episode counts from TMDb (used for external season cards and
        // for the complete-run check that suppresses false-positive seasons).
        let mut expected_counts: BTreeMap<i32, i32> = BTreeMap::new();
        if let Some(tmdb_id) = series
            .as_ref()
            .and_then(|s| s.tmdb_id)
            .and_then(|id| i32::try_from(id).ok())
            && let Some(show) = state.tmdb.get_show(&state, tmdb_id).await
        {
            expected_counts.extend(show.counts.iter().map(|(k, v)| (*k, *v)));
        }
        let mut absolute_episodes: HashSet<i64> = HashSet::new();
        for ep in &normal {
            if let (Some(sn), Some(en)) = (ep.season_number, ep.episode_number)
                && sn > 0
                && en > 0
            {
                absolute_episodes.insert(sn * 1000 + en);
            }
        }
        let local_episode_total = absolute_episodes.len() as i64;
        let catalogue_episode_total: i64 = expected_counts
            .iter()
            .filter(|(season, _)| **season > 0)
            .map(|(_, count)| *count as i64)
            .sum();
        let complete_run = is_complete_run(local_episode_total, catalogue_episode_total);

        let profile_id = active_profile_id(&state, &ctx).await;
        let states = load_states(&state, profile_id).await;

        let mut by_id: HashMap<i64, &VideoRow> = HashMap::new();
        for ep in &normal {
            by_id.insert(ep.id, ep);
        }
        let mut seasons: Vec<Value> = Vec::new();
        for (sn, ids) in &layout.seasons {
            let group: Vec<&VideoRow> =
                ids.iter().filter_map(|id| by_id.get(id).copied()).collect();
            let sample = group.first().copied();
            let display_name = if *sn == 0 {
                sample
                    .and_then(|s| s.season_name.clone())
                    .unwrap_or_else(|| "Specials".to_string())
            } else if let Some(name) = sample.and_then(|s| s.season_name.clone()) {
                name
            } else {
                format!("Season {sn}")
            };
            let total = group.len() as i64;
            let watched = group
                .iter()
                .filter(|ep| states.get(&ep.id).and_then(|s| s.watched).unwrap_or(false))
                .count() as i64;
            let expected = layout.expected.get(sn).copied().unwrap_or(total as i32) as i64;
            seasons.push(json!({
                "seasonNumber": sn,
                "sampleVideoId": sample.map(|s| s.id),
                "seasonName": display_name,
                "seasonSuffix": Value::Null,
                "watched": watched,
                "total": total,
                "expected": expected,
                "percent": if total > 0 { watched * 100 / total } else { 0 },
                "availabilityPercent": if expected > 0 { total * 100 / expected } else { 0 },
            }));
        }
        for (key, group) in &suffix_groups {
            let (sn_str, suffix) = key.split_once('|').unwrap_or((key.as_str(), ""));
            let sn: i64 = sn_str.parse().unwrap_or(0);
            let sample = &group[0];
            let total = group.len() as i64;
            let watched = group
                .iter()
                .filter(|ep| states.get(&ep.id).and_then(|s| s.watched).unwrap_or(false))
                .count() as i64;
            let display_name = sample
                .season_name
                .clone()
                .unwrap_or_else(|| format!("Season {sn} {suffix}"));
            seasons.push(json!({
                "seasonNumber": sn,
                "sampleVideoId": sample.id,
                "seasonName": display_name,
                "seasonSuffix": suffix,
                "watched": watched,
                "total": total,
                "expected": total,
                "percent": if total > 0 { watched * 100 / total } else { 0 },
                "availabilityPercent": if total > 0 { total * 100 / total } else { 0 },
            }));
        }
        // Merge external season numbers as separate cards (skipped when the
        // library is a complete run, matching Java's false-positive guard).
        if !complete_run {
            match external_video_repo::find_external_season_numbers(&state.video_db, &decoded_title)
                .await
            {
                Ok(external_seasons) => {
                    let existing_season_nums: HashSet<i64> = seasons
                        .iter()
                        .filter_map(|s| s.get("seasonNumber").and_then(Value::as_i64))
                        .collect();
                    for ext_sn in external_seasons {
                        if existing_season_nums.contains(&ext_sn) {
                            continue;
                        }
                        let expected =
                            expected_counts.get(&(ext_sn as i32)).copied().unwrap_or(0) as i64;
                        seasons.push(json!({
                            "seasonNumber": ext_sn,
                            "sampleVideoId": Value::Null,
                            "seasonName": format!("Season {ext_sn}"),
                            "seasonSuffix": Value::Null,
                            "watched": 0,
                            "total": 0,
                            "expected": expected,
                            "percent": 0,
                            "availabilityPercent": 0,
                        }));
                    }
                }
                Err(e) => warn!(
                    "seasons-fragment external lookup failed for '{}': {}",
                    decoded_title, e
                ),
            }
        }
        seasons.sort_by_key(|s| {
            let sn = s.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0);
            if sn == 0 { i64::MAX } else { sn }
        });

        // Extras grouped by contentType (null → "other").
        let mut extras: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for ep in &no_season {
            let key = ep
                .content_type
                .clone()
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| "other".to_string());
            extras.entry(key).or_default().push(with_state(
                ep,
                states.get(&ep.id),
                StateMode::Full,
            ));
        }
        let extras_count = extras.len();
        let mut extras_map = Map::new();
        for (k, v) in extras {
            extras_map.insert(k, Value::Array(v));
        }

        let sample_video = episodes.first();
        let last_played = episodes
            .iter()
            .filter(|v| v.last_watched.is_some())
            .max_by(|a, b| a.last_watched.cmp(&b.last_watched))
            .or(sample_video);

        let mut series_info = Map::new();
        series_info.insert("overview".to_string(), json!(""));
        series_info.insert("releaseYear".to_string(), Value::Null);
        series_info.insert("runtimeMins".to_string(), Value::Null);
        series_info.insert("mpaaRating".to_string(), json!(""));
        series_info.insert("imdbRating".to_string(), Value::Null);
        series_info.insert("tmdbRating".to_string(), Value::Null);
        series_info.insert("metacriticRating".to_string(), Value::Null);
        series_info.insert("awards".to_string(), json!(""));
        if let Some(sample) = sample_video {
            let overview = sample
                .overview
                .clone()
                .or_else(|| sample.description.clone())
                .unwrap_or_default();
            series_info.insert("overview".to_string(), json!(overview));
            series_info.insert("releaseYear".to_string(), json!(sample.release_year));
            series_info.insert("runtimeMins".to_string(), json!(sample.runtime_mins));
            series_info.insert(
                "mpaaRating".to_string(),
                json!(sample.mpaa_rating.clone().unwrap_or_default()),
            );
            series_info.insert("imdbRating".to_string(), json!(sample.imdb_rating));
            series_info.insert("tmdbRating".to_string(), json!(sample.tmdb_rating));
            series_info.insert(
                "metacriticRating".to_string(),
                json!(sample.metacritic_rating),
            );
            series_info.insert(
                "awards".to_string(),
                json!(sample.awards.clone().unwrap_or_default()),
            );
        }
        series_info.insert("seriesTitle".to_string(), json!(decoded_title));
        series_info.insert(
            "totalSeasons".to_string(),
            json!(seasons.len() + extras_count),
        );

        let sample_json = sample_video.map(|v| v.to_json()).unwrap_or(Value::Null);
        let last_played_json = last_played.map(|v| v.to_json()).unwrap_or(Value::Null);
        state
            .templates
            .render(
                "seasonListContent.html",
                &json!({
                    "seriesTitle": decoded_title,
                    "encodedSeriesTitle": encoded_title,
                    "seasons": seasons,
                    "extrasContentTypes": Value::Object(extras_map),
                    "sampleVideo": sample_json,
                    "lastPlayedVideo": last_played_json,
                    "seriesInfo": Value::Object(series_info),
                }),
            )
            .map_err(|e| e.to_string())
    }
    .await;
    match result {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!(
                "Error rendering seasons fragment for show {}: {}",
                series_title, e
            );
            html_ok(err_html.replace("{error}", &escape_html_str(&e)))
        }
    }
}

// ---------------------------------------------------------------- episodes

/// `GET /api/video/ui/shows/{seriesTitle}/seasons/{seasonNumber}/episodes-fragment`
pub async fn episodes_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath((series_title, season_number)): AxPath<(String, i32)>,
) -> Response {
    let season_number = i64::from(season_number);
    let err_html = "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading episodes</h3><p>{error}</p></div>";
    let result: Result<String, String> = async {
        let decoded_title = series_title.clone();
        // JAX-RS decodes @PathParam, so Java's `seriesTitle` (passed to templates
        // as `encodedSeriesTitle`) is the decoded title, e.g. spaces not `%20`.
        let encoded_title = decoded_title.clone();
        debug!(
            "Loading episodes for series: {}, season: {}",
            decoded_title, season_number
        );
        // Resolve the display season through the metadata layout so a release split
        // across several folders still lists under one season.
        let mut layout: Option<SeasonLayout> = None;
        let mut episodes: Vec<VideoRow> = Vec::new();
        if season_number > 0 {
            let series =
                video_repo::find_series_by_title_case_insensitive(&state.video_db, &decoded_title)
                    .await
                    .ok()
                    .flatten();
            let mut all = video_repo::find_episodes_for_series(&state.video_db, &decoded_title)
                .await
                .map_err(|e| e.to_string())?;
            if all.is_empty() {
                all = video_repo::find_episodes_for_series_ci(&state.video_db, &decoded_title)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let resolved = SeasonLayout::resolve(
                &to_season_episodes(&all),
                &series_metadata_map(series.as_ref()),
            );
            let ids: Vec<i64> = resolved.episodes_for(season_number as i32).to_vec();
            if !ids.is_empty() {
                let wanted: HashSet<i64> = ids.iter().copied().collect();
                episodes = all.into_iter().filter(|v| wanted.contains(&v.id)).collect();
            }
            layout = Some(resolved);
        }
        if episodes.is_empty() {
            episodes = video_repo::find_episodes_for_season_ui(
                &state.video_db,
                &decoded_title,
                Some(season_number),
            )
            .await
            .map_err(|e| e.to_string())?;
        }
        let display_numbers: HashMap<i64, i64> = if let Some(layout) = &layout {
            let mut map = HashMap::new();
            if let Some(range) = layout.absolute_ranges.get(&(season_number as i32)) {
                for ep in &episodes {
                    if layout.metadata_folded {
                        if let Some(abs) = layout.absolute_index.get(&ep.id) {
                            map.insert(ep.id, (abs - range.0 + 1) as i64);
                        }
                    } else if let Some(display) = layout.display_episode_number.get(&ep.id) {
                        map.insert(ep.id, *display as i64);
                    } else if let Some(display) = layout.display_episode_number.get(&ep.id) {
                        map.insert(ep.id, *display as i64);
                    }
                }
            } else {
                for ep in &episodes {
                    if let Some(display) = layout.display_episode_number.get(&ep.id) {
                        map.insert(ep.id, *display as i64);
                    }
                }
            }
            map
        } else {
            HashMap::new()
        };
        let profile_id = active_profile_id(&state, &ctx).await;
        let states = load_states(&state, profile_id).await;
        let episodes_json: Vec<Value> = episodes
            .iter()
            .map(|ep| {
                let mut v = with_state(ep, states.get(&ep.id), StateMode::Full);
                if let Value::Object(map) = &mut v {
                    map.insert(
                        "displayEpisodeNumber".to_string(),
                        display_numbers
                            .get(&ep.id)
                            .map(|n| json!(n))
                            .unwrap_or(Value::Null),
                    );
                }
                v
            })
            .collect();

        let sub_folders = video_repo::find_sub_folders_for_season(
            &state.video_db,
            &decoded_title,
            Some(season_number),
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut folder_entries: Vec<Value> = Vec::new();
        for folder in sub_folders {
            let count = video_repo::count_episodes_in_folder(
                &state.video_db,
                &decoded_title,
                Some(season_number),
                &folder,
            )
            .await
            .unwrap_or(0);
            folder_entries.push(json!({ "name": folder, "count": count }));
        }

        let series =
            video_repo::find_series_by_title_case_insensitive(&state.video_db, &decoded_title)
                .await
                .ok()
                .flatten();
        let series_imdb = series
            .as_ref()
            .and_then(|s| s.imdb_id.clone())
            .filter(|v| !v.trim().is_empty());
        let series_tmdb = series.as_ref().and_then(|s| s.tmdb_id);
        let series_token = series_imdb
            .clone()
            .or_else(|| series_tmdb.map(|v| v.to_string()));
        let series_kind = if series_imdb.is_some() {
            Some("imdb")
        } else if series_tmdb.is_some() {
            Some("tmdb")
        } else {
            None
        };

        let external_episodes: Vec<Value> =
            match external_video_repo::find_external_videos_by_series_and_season(
                &state.video_db,
                &decoded_title,
                Some(season_number),
            )
            .await
            {
                Ok(rows) => rows
                    .iter()
                    .map(external_video_repo::external_video_entity_json)
                    .collect(),
                Err(e) => {
                    warn!(
                        "episodes-fragment external lookup failed for '{}' S{}: {}",
                        decoded_title, season_number, e
                    );
                    Vec::new()
                }
            };

        let mut missing_episodes: Vec<Value> = Vec::new();
        if let Some(tmdb_id) = series_tmdb.and_then(|id| i32::try_from(id).ok()) {
            let folded = layout.as_ref().filter(|l| {
                l.metadata_folded && l.absolute_ranges.contains_key(&(season_number as i32))
            });
            if let Some(layout_ref) = folded {
                missing_episodes = build_folded_missing_episodes(
                    &state,
                    layout_ref,
                    season_number as i32,
                    &episodes,
                    tmdb_id,
                )
                .await;
            } else if let Some(catalog) = state
                .tmdb
                .get_season(&state, tmdb_id, season_number as i32)
                .await
            {
                let present: HashSet<i64> = episodes
                    .iter()
                    .map(|ep| {
                        display_numbers
                            .get(&ep.id)
                            .copied()
                            .or(ep.episode_number)
                            .unwrap_or(-1)
                    })
                    .collect();
                for ep in &catalog.episodes {
                    if present.contains(&(ep.number as i64)) {
                        continue;
                    }
                    let title = match ep.name.as_deref() {
                        Some(name) if !name.trim().is_empty() => name.to_string(),
                        _ => format!("Episode {}", ep.number),
                    };
                    missing_episodes.push(missing_episode_item(ep.number, title, ep));
                }
            }
        }

        state
            .templates
            .render(
                "episodeListContent.html",
                &json!({
                    "seriesTitle": decoded_title,
                    "seasonNumber": season_number,
                    "episodes": episodes_json,
                    "subFolders": folder_entries,
                    "externalEpisodes": external_episodes,
                    "missingEpisodes": missing_episodes,
                    "seriesToken": series_token,
                    "seriesKind": series_kind,
                    "encodedSeriesTitle": encoded_title,
                }),
            )
            .map_err(|e| e.to_string())
    }
    .await;
    match result {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!(
                "Error rendering episodes fragment for show {} season {}: {}",
                series_title, season_number, e
            );
            html_ok(err_html.replace("{error}", &escape_html_str(&e)))
        }
    }
}

/// `GET /api/video/ui/shows/{seriesTitle}/seasons/{seasonNumber}/folders/{folderName}/episodes-fragment`
pub async fn folder_episodes_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath((series_title, season_number, folder_name)): AxPath<(String, i32, String)>,
) -> Response {
    let season_number = i64::from(season_number);
    let err_html = "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading folder</h3><p>{error}</p></div>";
    let result: Result<String, String> = async {
        let encoded_title = series_title.clone();
        debug!(
            "Loading episodes for series: {}, season: {}, folder: {}",
            series_title, season_number, folder_name
        );
        let episodes = video_repo::find_episodes_for_season_and_folder(
            &state.video_db,
            &series_title,
            Some(season_number),
            &folder_name,
        )
        .await
        .map_err(|e| e.to_string())?;
        let profile_id = active_profile_id(&state, &ctx).await;
        let states = load_states(&state, profile_id).await;
        let episodes_json: Vec<Value> = episodes
            .iter()
            .map(|ep| with_state(ep, states.get(&ep.id), StateMode::Full))
            .collect();
        state
            .templates
            .render(
                "folderEpisodesContent.html",
                &json!({
                    "seriesTitle": series_title,
                    "seasonNumber": season_number,
                    "folderName": folder_name,
                    "episodes": episodes_json,
                    "encodedSeriesTitle": encoded_title,
                }),
            )
            .map_err(|e| e.to_string())
    }
    .await;
    match result {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!(
                "Error rendering folder episodes for {} season {} folder {}: {}",
                series_title, season_number, folder_name, e
            );
            html_ok(err_html.replace("{error}", &escape_html_str(&e)))
        }
    }
}

/// `GET /api/video/ui/shows/{seriesTitle}/extras/{contentType}/episodes-fragment`
pub async fn extras_episodes_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath((series_title, content_type)): AxPath<(String, String)>,
) -> Response {
    let err_html = "<div class='carousel-empty-state'><i class='pi pi-exclamation-circle'></i><h3>Error loading content</h3></div>";
    let result: Result<String, String> = async {
        let encoded_title = series_title.clone();
        debug!(
            "Loading extras episodes for series: {}, contentType: {}",
            series_title, content_type
        );
        let episodes = video_repo::find_episodes_for_content_type(
            &state.video_db,
            &series_title,
            &content_type,
        )
        .await
        .map_err(|e| e.to_string())?;
        let profile_id = active_profile_id(&state, &ctx).await;
        let states = load_states(&state, profile_id).await;
        let episodes_json: Vec<Value> = episodes
            .iter()
            .map(|ep| with_state(ep, states.get(&ep.id), StateMode::Full))
            .collect();
        // Group by folder preserving first-seen order.
        let mut group_order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<Value>> = HashMap::new();
        for (ep, ep_json) in episodes.iter().zip(episodes_json.iter()) {
            let folder = ep
                .folder
                .clone()
                .filter(|f| !f.trim().is_empty())
                .unwrap_or_else(|| "Other".to_string());
            if !groups.contains_key(&folder) {
                group_order.push(folder.clone());
            }
            groups.entry(folder).or_default().push(ep_json.clone());
        }
        let mut folder_groups = Map::new();
        for key in group_order {
            if let Some(list) = groups.remove(&key) {
                folder_groups.insert(key, Value::Array(list));
            }
        }
        state
            .templates
            .render(
                "folderEpisodesContent.html",
                &json!({
                    "seriesTitle": series_title,
                    "seasonNumber": Value::Null,
                    "folderName": content_type,
                    "episodes": episodes_json,
                    "folderGroups": Value::Object(folder_groups),
                    "encodedSeriesTitle": encoded_title,
                }),
            )
            .map_err(|e| e.to_string())
    }
    .await;
    match result {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!(
                "Error loading extras episodes for {} contentType {}: {}",
                series_title, content_type, e
            );
            html_ok(err_html.to_string())
        }
    }
}

// ---------------------------------------------------------------- history

async fn history_common(state: &AppState, ctx: &AuthContext, q: &Q, more: bool) -> Response {
    let page = match crate::http::query_int(q, "page") {
        Ok(value) => value.unwrap_or(1).max(1),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(q, "limit") {
        Ok(value) => value.unwrap_or(40).clamp(1, 500),
        Err(resp) => return resp,
    };
    let search = qsearch(q);
    let profile_id = active_profile_id(state, ctx).await;
    let mut videos: Vec<Value> = Vec::new();
    let total_items: i64;
    if let Some(pid) = profile_id {
        let paths =
            match video_repo::list_history_paths_for_profile(&state.video_db, pid, &search).await {
                Ok(p) => p,
                Err(e) => {
                    error!("history-fragment query failed: {}", e);
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
        let mut all_rows: Vec<VideoRow> = Vec::new();
        for path in paths {
            if let Ok(Some(v)) = video_repo::find_video_by_path(&state.video_db, &path).await {
                all_rows.push(v);
            }
        }
        total_items = all_rows.len() as i64;
        let states = load_states(state, Some(pid)).await;
        let start = ((page - 1) * limit).max(0) as usize;
        let page_rows: Vec<&VideoRow> = all_rows.iter().skip(start).take(limit as usize).collect();
        for row in page_rows {
            videos.push(with_state(
                row,
                states.get(&row.id),
                StateMode::HistoryProgress,
            ));
        }
    } else {
        total_items = 0;
    }
    let external_history: Vec<Value> =
        match external_video_repo::find_external_history(&state.video_db, &search, limit).await {
            Ok(rows) => rows.iter().map(external_history_entry_json).collect(),
            Err(e) => {
                warn!("history-fragment external lookup failed: {}", e);
                Vec::new()
            }
        };
    let total_items = total_items + external_history.len() as i64;
    let total_pages = ((total_items as f64) / (limit as f64)).ceil() as i64;
    let has_more = page < total_pages;
    let next_page = page + 1;
    let template = if more {
        "historyItemsFragment.html"
    } else {
        "videoHistoryFragment.html"
    };
    let data = json!({
        "videos": videos,
        "externalHistory": external_history,
        "limit": limit,
        "nextPage": next_page,
        "hasMore": has_more,
        "search": search,
        "threshold": 0.95,
    });
    render_or_500(state, template, &data, "history-fragment")
}

/// `GET /api/video/ui/history-fragment`
pub async fn history_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    history_common(&state, &ctx, &q, false).await
}

/// `GET /api/video/ui/history-fragment-more`
pub async fn history_fragment_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    history_common(&state, &ctx, &q, true).await
}

async fn admin_history_common(state: &AppState, ctx: &AuthContext, q: &Q, more: bool) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    let page = match crate::http::query_int(q, "page") {
        Ok(value) => value.unwrap_or(1).max(1),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(q, "limit") {
        Ok(value) => value.unwrap_or(40).clamp(1, 500),
        Err(resp) => return resp,
    };
    let search = qsearch(q);
    let offset = (page - 1) * limit;
    let (rows, total) =
        match video_repo::list_all_history_page(&state.video_db, &search, limit, offset).await {
            Ok(v) => v,
            Err(e) => {
                error!("admin-history-fragment query failed: {}", e);
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
    let mut entries: Vec<Value> = Vec::new();
    let mut profile_ids: Vec<i64> = Vec::new();
    for (history_id, profile_id, played_at, video_id) in rows {
        let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
            continue;
        };
        if let Some(pid) = profile_id {
            profile_ids.push(pid);
        }
        entries.push(json!({
            "video": video.to_json(),
            "history": {
                "id": history_id,
                "profileId": profile_id,
                "playedAt": played_at,
            },
            "profileId": profile_id,
        }));
    }
    let initials = profile_initials_map(state, &profile_ids).await;
    let has_more = page * limit < total;
    let next_page = page + 1;
    let template = if more {
        "adminHistoryItemsFragment.html"
    } else {
        "adminVideoHistoryFragment.html"
    };
    let data = json!({
        "history": entries,
        "limit": limit,
        "nextPage": next_page,
        "hasMore": has_more,
        "search": search,
        "__profileInitials": initials,
    });
    render_or_500(state, template, &data, "admin-history-fragment")
}

/// `GET /api/video/ui/admin-history-fragment` (admin only)
pub async fn admin_history_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    admin_history_common(&state, &ctx, &q, false).await
}

/// `GET /api/video/ui/admin-history-fragment-more` (admin only)
pub async fn admin_history_fragment_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    admin_history_common(&state, &ctx, &q, true).await
}

// ---------------------------------------------------------------- watchlist

async fn watchlist_common(state: &AppState, ctx: &AuthContext, q: &Q, more: bool) -> Response {
    let page = match crate::http::query_int(q, "page") {
        Ok(value) => value.unwrap_or(1).max(1),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(q, "limit") {
        Ok(value) => value.unwrap_or(40).clamp(1, 500),
        Err(resp) => return resp,
    };
    let search = qsearch(q);
    let (rows, total_items) = match active_profile_id(state, ctx).await {
        Some(pid) => {
            match video_repo::find_watchlist_paginated(&state.video_db, pid, &search, page, limit)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    error!("watchlist-fragment query failed: {}", e);
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
        None => (Vec::new(), 0),
    };
    let videos: Vec<Value> = rows.iter().map(|v| v.to_json()).collect();
    let total_pages = ((total_items as f64) / (limit as f64)).ceil() as i64;
    let has_more = page < total_pages;
    let next_page = page + 1;
    let template = if more {
        "watchlistItemsFragment.html"
    } else {
        "videoWatchlistFragment.html"
    };
    let data = json!({
        "videos": videos,
        "limit": limit,
        "nextPage": next_page,
        "hasMore": has_more,
        "search": search,
    });
    render_or_500(state, template, &data, "watchlist-fragment")
}

/// `GET /api/video/ui/watchlist-fragment`
pub async fn watchlist_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    watchlist_common(&state, &ctx, &q, false).await
}

/// `GET /api/video/ui/watchlist-fragment-more`
pub async fn watchlist_fragment_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    watchlist_common(&state, &ctx, &q, true).await
}

// ---------------------------------------------------------------- details / static fragments

/// `GET /api/video/ui/details-fragment/{videoId}`
pub async fn details_fragment(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
) -> Response {
    let video = match video_repo::find_video(&state.video_db, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            return html_ok(
                "<div class='notification is-danger'>Video not found</div>".to_string(),
            );
        }
        Err(e) => {
            error!(
                "details-fragment lookup failed for video {}: {}",
                video_id, e
            );
            return html_ok(
                "<div class='notification is-danger'>Video not found</div>".to_string(),
            );
        }
    };
    let data = json!({ "item": video.to_json() });
    render_or_html(
        &state,
        "detailsFragment.html",
        &data,
        "<div class='notification is-danger'>Error loading details: {error}</div>",
    )
}

/// `GET /api/video/ui/subtitle-selector-fragment`
pub async fn subtitle_selector_fragment(State(state): State<AppState>) -> Response {
    render_or_500(
        &state,
        "subtitleTrackSelector.html",
        &json!({}),
        "subtitle-selector-fragment",
    )
}

/// `GET /api/video/ui/subtitle-settings-fragment`
pub async fn subtitle_settings_fragment(State(state): State<AppState>) -> Response {
    render_or_500(
        &state,
        "subtitleSettingsComponent.html",
        &json!({}),
        "subtitle-settings-fragment",
    )
}

/// `GET /api/video/ui/live-tv-fragment`
pub async fn live_tv_fragment(State(state): State<AppState>) -> Response {
    render_or_500(
        &state,
        "liveChannelFragment.html",
        &json!({}),
        "live-tv-fragment",
    )
}

// ---------------------------------------------------------------- suggestions / requests

fn decode_form_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// `GET /api/video/ui/suggestion-fragment`
pub async fn suggestion_fragment(State(state): State<AppState>) -> Response {
    render_or_500(
        &state,
        "suggestionFragment.html",
        &json!({}),
        "suggestion-fragment",
    )
}

/// `POST /api/video/ui/suggestion` (form-urlencoded `content`)
pub async fn submit_suggestion(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    // `VideoUiApi.submitSuggestion` declares @Consumes(form-urlencoded).
    if !crate::http::content_type_is(&headers, "application/x-www-form-urlencoded") {
        return axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let content = body
        .split('&')
        .filter_map(|part| part.split_once('='))
        .find(|(k, _)| *k == "content")
        .map(|(_, v)| decode_form_value(v))
        .unwrap_or_default();
    if content.trim().is_empty() {
        return Json(ApiResponse::<String>::error("Content is required")).into_response();
    }
    // `VideoSuggestionService.addSuggestion` silently drops suggestions when no
    // profile is active (never inserts a NULL-profile row).
    let Some(profile_id) = active_profile_id(&state, &ctx).await else {
        return Json(ApiResponse::success("Suggestion submitted")).into_response();
    };
    match video_repo::insert_video_suggestion(&state.video_db, Some(profile_id), content.trim())
        .await
    {
        Ok(_) => Json(ApiResponse::success("Suggestion submitted")).into_response(),
        Err(e) => {
            error!("Failed to store video suggestion: {}", e);
            Json(ApiResponse::<String>::error("Failed to save suggestion")).into_response()
        }
    }
}

/// `GET /api/video/ui/admin-suggestions-fragment`
pub async fn admin_suggestions_fragment(State(state): State<AppState>) -> Response {
    let suggestions = match video_repo::list_video_suggestions(&state.video_db).await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to load video suggestions: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let profile_ids: Vec<i64> = suggestions
        .iter()
        .filter_map(|s| s.get("profileId").and_then(Value::as_i64))
        .collect();
    let initials = profile_initials_map(&state, &profile_ids).await;
    render_or_500(
        &state,
        "adminSuggestionsFragment.html",
        &json!({ "suggestions": suggestions, "__profileInitials": initials }),
        "admin-suggestions-fragment",
    )
}

/// `DELETE /api/video/ui/suggestion/{id}`
pub async fn delete_suggestion(State(state): State<AppState>, AxPath(id): AxPath<i64>) -> Response {
    if let Err(e) = video_repo::delete_video_suggestion(&state.video_db, id).await {
        error!("Failed to delete video suggestion {}: {}", id, e);
        return Json(ApiResponse::<String>::error("Failed to delete suggestion")).into_response();
    }
    Json(ApiResponse::success("Suggestion deleted")).into_response()
}

/// `GET /api/video/ui/requests-fragment`
pub async fn requests_fragment(State(state): State<AppState>) -> Response {
    let requests = match video_repo::list_pending_media_requests(&state.video_db).await {
        Ok(v) => v,
        Err(e) => {
            warn!("Could not load media requests: {}", e);
            Vec::new()
        }
    };
    render_or_500(
        &state,
        "requestsFragment.html",
        &json!({ "requests": requests }),
        "requests-fragment",
    )
}

// ---------------------------------------------------------------- now playing

/// `GET /api/video/ui/now-playing-fragment`
pub async fn now_playing_fragment(State(state): State<AppState>) -> Response {
    render_or_500(
        &state,
        "now-playing.html",
        &json!({}),
        "now-playing-fragment",
    )
}

/// `GET /api/video/ui/now-playing-carousel?videoId=`
pub async fn now_playing_carousel(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(Some(id)) => id,
        Ok(None) => {
            // Java passes a null id to VideoService.find -> Hibernate throws
            // IllegalArgumentException ("Identifier may not be null") -> 500.
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(resp) => return resp,
    };
    let Ok(Some(item)) = video_repo::find_video(&state.video_db, video_id).await else {
        return html_ok(String::new());
    };
    let mut carousel_items: Vec<Value> = Vec::new();
    let mut carousel_title = String::new();
    let video_type = item.video_type.clone().unwrap_or_default().to_lowercase();
    if video_type.contains("episode")
        && let Some(series_title) = item.series_title.clone().filter(|s| !s.trim().is_empty())
    {
        carousel_title = format!("Episodes — {series_title}");
        let mut episodes = video_repo::find_episodes_for_series(&state.video_db, &series_title)
            .await
            .unwrap_or_default();
        if episodes.is_empty() {
            episodes = video_repo::find_episodes_for_series_ci(&state.video_db, &series_title)
                .await
                .unwrap_or_default();
        }
        for ep in episodes {
            carousel_items.push(json!({
                "id": ep.id,
                "title": ep.title.clone().unwrap_or_default(),
                "seriesTitle": ep.series_title.clone().unwrap_or_default(),
                "seasonNumber": ep.season_number.unwrap_or(0),
                "episodeNumber": ep.episode_number.unwrap_or(0),
                "type": ep.video_type.clone().unwrap_or_default(),
                "mediaType": "video",
                "thumbnailPath": ep.thumbnail_path,
                "isCurrent": ep.id == video_id,
                "entryId": Value::Null,
                "collectionId": Value::Null,
            }));
        }
    }
    let has_carousel = !carousel_items.is_empty();
    render_or_500(
        &state,
        "now-playing-carousel.html",
        &json!({
            "carouselItems": carousel_items,
            "carouselTitle": carousel_title,
            "hasCarousel": has_carousel,
        }),
        "now-playing-carousel",
    )
}

// ---------------------------------------------------------------- series episodes JSON

/// `GET /api/video/ui/series/{seriesTitle}/episodes` — raw JSON array.
pub async fn series_episodes_json(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxPath(series_title): AxPath<String>,
) -> Response {
    let result: Result<Value, String> = async {
        let decoded_title = series_title.clone();
        let mut episodes = video_repo::find_episodes_for_series(&state.video_db, &decoded_title)
            .await
            .map_err(|e| e.to_string())?;
        if episodes.is_empty() {
            episodes = video_repo::find_episodes_for_series_ci(&state.video_db, &decoded_title)
                .await
                .map_err(|e| e.to_string())?;
        }
        if !decoded_title.trim().is_empty()
            && let Ok(Some(series)) =
                video_repo::find_series_by_title_case_insensitive(&state.video_db, &decoded_title)
                    .await
        {
            crate::video_metadata::enrich_series_text_metadata_async(&state, series.id);
        }
        let profile_id = active_profile_id(&state, &ctx).await;
        let states = load_states(&state, profile_id).await;
        let series_synopsis =
            match video_repo::find_series_by_title(&state.video_db, &decoded_title).await {
                Ok(Some(series)) => series
                    .description
                    .clone()
                    .filter(|d| !d.trim().is_empty())
                    .or_else(|| series.overview.clone().filter(|o| !o.trim().is_empty()))
                    .unwrap_or_default(),
                _ => String::new(),
            };
        let mut items: Vec<Value> = Vec::new();
        for v in &episodes {
            let state = states.get(&v.id);
            let container = v.path.as_deref().and_then(|p| {
                p.rsplit_once('.')
                    .map(|(_, ext)| ext.to_lowercase())
                    .filter(|e| !e.is_empty())
            });
            let mut description = v
                .description
                .clone()
                .or_else(|| v.overview.clone())
                .unwrap_or_default();
            if description.trim().is_empty() {
                description = series_synopsis.clone();
            }
            let progress = state.and_then(|s| s.watch_progress);
            let mut item = json!({
                "id": v.id,
                "title": v.title,
                "episodeTitle": v.episode_title,
                "seriesTitle": v.series_title,
                "type": v.video_type,
                "seasonNumber": v.season_number,
                "episodeNumber": v.episode_number,
                "seasonName": v.season_name,
                "seasonSuffix": v.season_suffix,
                "contentType": v.content_type,
                "container": container,
                "releaseYear": v.release_year,
                "description": description,
                "overview": v.overview,
                "imdbRating": v.imdb_rating,
                "tmdbRating": v.tmdb_rating,
                "duration": v.duration,
                "runtimeMins": v.runtime_mins,
                "dateAdded": v.date_added,
                "favorite": state.and_then(|s| s.favorite).unwrap_or(false),
                "thumbnailPath": v.thumbnail_path,
                "backdropPath": v.backdrop_path,
                "posterPath": v.poster_path,
                "watchProgress": progress.map(|p| json!(p)).unwrap_or(Value::Null),
                "watchProgressPercent": state
                    .and_then(|s| s.watch_progress)
                    .map(|p| json!((p * 100.0).round() as i64))
                    .unwrap_or(Value::Null),
                "watched": state.and_then(|s| s.watched).unwrap_or(false),
            });
            if let Some(series_id) = v.series_id
                && let Value::Object(map) = &mut item
            {
                map.insert("series".to_string(), json!({ "id": series_id }));
            }
            items.push(item);
        }
        // TMDb catalogue: append episodes that are not in the library so the
        // info modal can render them (Missing / Unreleased / TBA).
        match video_repo::find_series_by_title_case_insensitive(&state.video_db, &decoded_title)
            .await
        {
            Ok(Some(series)) => {
                if let Some(tmdb_id) = series.tmdb_id.and_then(|id| i32::try_from(id).ok()) {
                    let has_imdb = series
                        .imdb_id
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    let request_token = if has_imdb {
                        series.imdb_id.clone().unwrap_or_default()
                    } else {
                        tmdb_id.to_string()
                    };
                    let request_kind = if has_imdb { "imdb" } else { "tmdb" };

                    let present: HashSet<i64> = episodes
                        .iter()
                        .filter_map(|e| match (e.season_number, e.episode_number) {
                            (Some(s), Some(ep)) => Some(s * 1000 + ep),
                            _ => None,
                        })
                        .collect();

                    let mut local_lengths: BTreeMap<i32, i32> = BTreeMap::new();
                    for v in &episodes {
                        if let (Some(sn), Some(en)) = (v.season_number, v.episode_number)
                            && sn > 0
                            && en > 0
                        {
                            let sn32 = sn as i32;
                            let en32 = en as i32;
                            local_lengths
                                .entry(sn32)
                                .and_modify(|cur| *cur = (*cur).max(en32))
                                .or_insert(en32);
                        }
                    }
                    let mut local_absolute: HashSet<i32> = HashSet::new();
                    for local in &episodes {
                        if let (Some(sn), Some(en)) = (local.season_number, local.episode_number)
                            && sn > 0
                            && en > 0
                            && let Some(abs) =
                                absolute_episode_number(sn as i32, en as i32, &local_lengths)
                        {
                            local_absolute.insert(abs);
                        }
                    }
                    let local_pairs: HashSet<i64> = episodes
                        .iter()
                        .filter_map(|e| match (e.season_number, e.episode_number) {
                            (Some(s), Some(ep)) if s > 0 && ep > 0 => Some(s * 1000 + ep),
                            _ => None,
                        })
                        .collect();
                    let local_episode_total = local_pairs.len() as i64;

                    let show = state.tmdb.get_show(&state, tmdb_id).await;
                    let season_numbers: Vec<i32> = show
                        .as_ref()
                        .map(|s| s.seasons.clone())
                        .unwrap_or_default();
                    let tmdb_counts: BTreeMap<i32, i32> = show
                        .as_ref()
                        .map(|s| s.counts.clone())
                        .unwrap_or_default();
                    let tmdb_episode_total: i64 = tmdb_counts
                        .iter()
                        .filter(|(sn, count)| **sn > 0 && **count > 0)
                        .map(|(_, count)| *count as i64)
                        .sum();
                    let compare_absolute =
                        is_complete_run(local_episode_total, tmdb_episode_total);
                    let mut suppressed = 0usize;

                    for sn in season_numbers {
                        let Some(season) = state.tmdb.get_season(&state, tmdb_id, sn).await
                        else {
                            continue;
                        };
                        let episode_numbers: Vec<i32> =
                            season.episodes.iter().map(|ep| ep.number).collect();
                        let catalogue_absolute = uses_absolute_episode_numbers(&episode_numbers);
                        for ep in &season.episodes {
                            let absolute = if compare_absolute && sn > 0 {
                                if catalogue_absolute {
                                    (ep.number > 0).then_some(ep.number)
                                } else {
                                    absolute_episode_number(sn, ep.number, &tmdb_counts)
                                }
                            } else {
                                None
                            };
                            if let Some(abs) = absolute {
                                if local_absolute.contains(&abs) {
                                    suppressed += 1;
                                    continue;
                                }
                            } else if present.contains(&(sn as i64 * 1000 + ep.number as i64)) {
                                continue;
                            }
                            let future = is_future_iso_date(ep.air_date.as_deref());
                            let ep_state = if future {
                                "UNRELEASED"
                            } else if ep
                                .air_date
                                .as_deref()
                                .map(|s| s.trim().is_empty())
                                .unwrap_or(true)
                            {
                                "TBA"
                            } else {
                                "MISSING"
                            };
                            items.push(json!({
                                "id": Value::Null,
                                "missing": true,
                                "title": ep.name,
                                "episodeTitle": ep.name,
                                "seriesTitle": decoded_title,
                                "type": "episode",
                                "seasonNumber": sn,
                                "episodeNumber": ep.number,
                                "contentType": "episode",
                                "airDate": ep.air_date,
                                "airDateDisplay": crate::tmdb_catalog::format_air_date(ep.air_date.as_deref()),
                                "stillUrl": crate::tmdb_catalog::tmdb_image_url(ep.still_path.as_deref(), "w300"),
                                "state": ep_state,
                                "description": ep.overview.clone().unwrap_or_default(),
                                "overview": ep.overview,
                                "requestToken": request_token.clone(),
                                "requestKind": request_kind,
                            }));
                        }
                    }
                    if suppressed > 0 {
                        debug!(
                            "Aligned {} catalogue episode(s) for '{}' by absolute number (library season split differs from TMDb)",
                            suppressed, decoded_title
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                debug!(
                    "TMDb episode catalogue failed for '{}': {}",
                    decoded_title, e
                );
            }
        }
        Ok(Value::Array(items))
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => {
            error!("Error fetching episodes for series {}: {}", series_title, e);
            Json(json!([])).into_response()
        }
    }
}

/// `GET /api/video/ui/live-channel-playback-fragment?channelId=`
pub async fn live_channel_playback_fragment(
    State(state): State<AppState>,
    Query(q): Query<Q>,
) -> Response {
    let channel_id = match crate::http::query_long(&q, "channelId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(channel_id) = channel_id else {
        return html_ok(
            "<div class='notification is-warning'>No channel specified</div>".to_string(),
        );
    };
    let channel = match jmedia_db::iptv_repo::find_channel(&state.video_db, channel_id).await {
        Ok(Some(channel)) => channel,
        Ok(None) => {
            return html_ok(
                "<div class='notification is-warning'>Channel not found</div>".to_string(),
            );
        }
        Err(e) => {
            error!(
                "live-channel-playback-fragment: channel lookup failed for {}: {}",
                channel_id, e
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(stream_url) = channel
        .stream_url
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    else {
        return html_ok(
            "<div class='notification is-danger'>Channel has no stream URL</div>".to_string(),
        );
    };
    let channel_name = channel
        .name
        .clone()
        .unwrap_or_else(|| "Live Channel".to_string());
    let proxy_url = format!(
        "/api/video/external/proxy/stream?url={}&channelId={}&title={}",
        crate::external_video_api::encode_query_component(stream_url),
        channel.id,
        crate::external_video_api::encode_query_component(&channel_name)
    );
    let group_titles = channel.all_group_titles().join(";");
    let data = json!({
        "channelId": channel.id,
        "channelName": channel_name,
        "streamUrl": proxy_url,
        "logoUrl": channel.logo_url.clone().unwrap_or_default(),
        "groupTitle": channel.group_title.clone().unwrap_or_default(),
        "groupTitles": group_titles,
        "country": channel.country.clone().unwrap_or_default(),
    });
    render_or_500(
        &state,
        "liveChannelPlayerFragment.html",
        &data,
        "live-channel-playback-fragment",
    )
}

// ---------------------------------------------------------------- TMDb external catalogue

fn catalog_episode_json(season_number: i32, ep: &crate::tmdb_catalog::CatalogEpisode) -> Value {
    let episode_title = match ep.name.as_deref() {
        Some(name) if !name.trim().is_empty() => name.to_string(),
        _ => format!("Episode {}", ep.number),
    };
    let state = if ep.released {
        "MISSING"
    } else if ep
        .air_date
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        "TBA"
    } else {
        "UNRELEASED"
    };
    json!({
        "seasonNumber": season_number,
        "episodeNumber": ep.number,
        "contentType": "episode",
        "episodeTitle": episode_title,
        "overview": ep.overview,
        "airDate": ep.air_date,
        "airDateDisplay": crate::tmdb_catalog::format_air_date(ep.air_date.as_deref()),
        "stillUrl": crate::tmdb_catalog::tmdb_image_url(ep.still_path.as_deref(), "w300"),
        "missing": true,
        "state": state,
    })
}

async fn external_show_card(state: &AppState, tmdb_id: i32) -> Option<Value> {
    let show = state.tmdb.get_show(state, tmdb_id).await?;
    if show.title.trim().is_empty() {
        return None;
    }
    let mut card = Map::new();
    card.insert("found".to_string(), json!(true));
    card.insert("inLibrary".to_string(), json!(false));
    card.insert("mediaType".to_string(), json!("tv"));
    card.insert("tmdbId".to_string(), json!(tmdb_id));
    card.insert("title".to_string(), json!(show.title));
    if let Some(year) = crate::tmdb_catalog::year_of(show.first_air_date.as_deref()) {
        card.insert("year".to_string(), json!(year));
    }
    card.insert("overview".to_string(), json!(show.overview));
    card.insert(
        "backdrop".to_string(),
        json!(crate::tmdb_catalog::tmdb_image_url(
            show.backdrop_path.as_deref(),
            "w1280"
        )),
    );
    card.insert(
        "poster".to_string(),
        json!(crate::tmdb_catalog::tmdb_image_url(
            show.poster_path.as_deref(),
            "w500"
        )),
    );
    card.insert(
        "logo".to_string(),
        json!(crate::tmdb_catalog::tmdb_image_url(
            show.logo_path.as_deref(),
            "w500"
        )),
    );
    card.insert(
        "voteAverage".to_string(),
        json!(crate::tmdb_catalog::round1(show.vote_average)),
    );
    card.insert("status".to_string(), json!(show.status));
    card.insert("nextAirDate".to_string(), json!(show.next_air_date));
    card.insert(
        "nextAirDateDisplay".to_string(),
        json!(crate::tmdb_catalog::format_air_date(
            show.next_air_date.as_deref()
        )),
    );
    card.insert("genres".to_string(), json!(show.genres));
    let creators = if show.created_by.is_empty() {
        &show.networks
    } else {
        &show.created_by
    };
    card.insert("creator".to_string(), json!(creators.join(", ")));
    let seasons: Vec<Value> = show
        .seasons
        .iter()
        .map(|number| {
            json!({
                "number": number,
                "episodeCount": show.counts.get(number).copied().unwrap_or(0),
            })
        })
        .collect();
    card.insert("seasonCount".to_string(), json!(show.seasons.len()));
    card.insert("seasons".to_string(), json!(seasons));
    let first_season = show
        .seasons
        .iter()
        .copied()
        .find(|n| *n > 0)
        .or_else(|| show.seasons.first().copied());
    card.insert(
        "episodesSeason".to_string(),
        json!(first_season.unwrap_or(-1)),
    );
    let mut episodes = Vec::new();
    if let Some(first) = first_season
        && let Some(season) = state.tmdb.get_season(state, tmdb_id, first).await
    {
        for ep in &season.episodes {
            episodes.push(catalog_episode_json(first, ep));
        }
    }
    card.insert("episodes".to_string(), json!(episodes));
    Some(Value::Object(card))
}

async fn external_movie_card(state: &AppState, tmdb_id: i32) -> Option<Value> {
    let movie = state.tmdb.get_movie(state, tmdb_id).await?;
    if movie.title.trim().is_empty() {
        return None;
    }
    let mut card = Map::new();
    card.insert("found".to_string(), json!(true));
    card.insert("inLibrary".to_string(), json!(false));
    card.insert("mediaType".to_string(), json!("movie"));
    card.insert("tmdbId".to_string(), json!(tmdb_id));
    card.insert("title".to_string(), json!(movie.title));
    if let Some(year) = crate::tmdb_catalog::year_of(movie.release_date.as_deref()) {
        card.insert("year".to_string(), json!(year));
    }
    card.insert("overview".to_string(), json!(movie.overview));
    card.insert(
        "backdrop".to_string(),
        json!(crate::tmdb_catalog::tmdb_image_url(
            movie.backdrop_path.as_deref(),
            "w1280"
        )),
    );
    card.insert(
        "poster".to_string(),
        json!(crate::tmdb_catalog::tmdb_image_url(
            movie.poster_path.as_deref(),
            "w500"
        )),
    );
    card.insert(
        "logo".to_string(),
        json!(crate::tmdb_catalog::tmdb_image_url(
            movie.logo_path.as_deref(),
            "w500"
        )),
    );
    card.insert(
        "voteAverage".to_string(),
        json!(crate::tmdb_catalog::round1(movie.vote_average)),
    );
    if movie.runtime > 0 {
        card.insert("runtime".to_string(), json!(movie.runtime));
    }
    card.insert("genres".to_string(), json!(movie.genres));
    card.insert(
        "creator".to_string(),
        json!(movie.director.unwrap_or_default()),
    );
    Some(Value::Object(card))
}

/// `GET /api/video/ui/search-external?q=`
pub async fn search_external(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let query = q.get("q").map(String::as_str);
    let results = state.tmdb.search(&state, query).await;
    match serde_json::to_value(&results) {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(e) => {
            warn!(
                "External search failed for '{}': {}",
                query.unwrap_or("null"),
                e
            );
            (StatusCode::OK, Json(json!([]))).into_response()
        }
    }
}

/// `GET /api/video/ui/external-details?tmdbId=&type=`
pub async fn external_details(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let tmdb_id = match crate::http::query_int(&q, "tmdbId") {
        Ok(value) => value.map(|v| v as i32),
        Err(resp) => return resp,
    };
    let Some(tmdb_id) = tmdb_id.filter(|id| *id > 0) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "found": false, "error": "tmdbId is required" })),
        )
            .into_response();
    };
    let media_type = q.get("type").cloned();
    let hint = media_type
        .as_deref()
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let payload = if hint.contains("movie") {
        external_movie_card(&state, tmdb_id).await
    } else {
        let show = external_show_card(&state, tmdb_id).await;
        if show.is_some() || hint.contains("tv") {
            show
        } else {
            external_movie_card(&state, tmdb_id).await
        }
    };
    match payload {
        Some(card) => (StatusCode::OK, Json(card)).into_response(),
        None => (
            StatusCode::OK,
            Json(json!({ "found": false, "tmdbId": tmdb_id })),
        )
            .into_response(),
    }
}

/// `GET /api/video/ui/external-season?tmdbId=&season=`
pub async fn external_season(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let tmdb_id = match crate::http::query_int(&q, "tmdbId") {
        Ok(value) => value.map(|v| v as i32),
        Err(resp) => return resp,
    };
    let season = match crate::http::query_int(&q, "season") {
        Ok(value) => value.map(|v| v as i32),
        Err(resp) => return resp,
    };
    let (Some(tmdb_id), Some(season)) = (tmdb_id.filter(|id| *id > 0), season) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "tmdbId and season are required" })),
        )
            .into_response();
    };
    let mut episodes = Vec::new();
    if let Some(catalog) = state.tmdb.get_season(&state, tmdb_id, season).await {
        for ep in &catalog.episodes {
            episodes.push(catalog_episode_json(season, ep));
        }
    }
    (StatusCode::OK, Json(Value::Array(episodes))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_run_requires_nonzero_match() {
        assert!(!is_complete_run(0, 0));
        assert!(!is_complete_run(0, 10));
        assert!(!is_complete_run(9, 10));
        assert!(is_complete_run(10, 10));
    }

    #[test]
    fn absolute_episode_number_sums_prior_seasons() {
        let mut lengths = BTreeMap::new();
        lengths.insert(1, 12);
        lengths.insert(2, 10);
        assert_eq!(absolute_episode_number(1, 1, &lengths), Some(1));
        assert_eq!(absolute_episode_number(2, 1, &lengths), Some(13));
        assert_eq!(absolute_episode_number(3, 1, &lengths), Some(23));
        assert_eq!(absolute_episode_number(0, 1, &lengths), None);
        assert_eq!(absolute_episode_number(1, 0, &lengths), None);
        let mut missing_s1 = BTreeMap::new();
        missing_s1.insert(2, 10);
        assert_eq!(absolute_episode_number(2, 1, &missing_s1), None);
        assert!(uses_absolute_episode_numbers(&[63, 64]));
        assert!(!uses_absolute_episode_numbers(&[1, 2]));
        assert!(!uses_absolute_episode_numbers(&[]));
    }

    #[test]
    fn external_history_entry_matches_java_map_shape() {
        let ev = ExternalVideoRow {
            id: 9,
            profile_id: Some(1),
            url: Some("https://e/a.m3u8".to_string()),
            alternative_urls: None,
            title: Some("Pilot".to_string()),
            source_type: Some("hls".to_string()),
            current_time: 5.0,
            watch_progress: Some(0.255),
            watched: Some(false),
            last_updated: Some("2026-01-01T00:00:00.000".to_string()),
            series_title: Some("Show".to_string()),
            season_number: Some(2),
            episode_number: Some(3),
            episode_title: Some("Ep".to_string()),
            entry_type: Some("EPISODE".to_string()),
        };
        let v = external_history_entry_json(&ev);
        assert_eq!(v["id"], 9);
        assert_eq!(v["title"], "Pilot");
        assert_eq!(v["seasonNumber"], 2);
        assert_eq!(v["episodeNumber"], 3);
        assert_eq!(v["entryType"], "EPISODE");
        assert_eq!(v["watchProgress"], 0.255);
        assert_eq!(v["progressPercent"], 26);

        let mut plain = ev;
        plain.entry_type = None;
        plain.watch_progress = None;
        plain.season_number = None;
        plain.episode_number = None;
        let v = external_history_entry_json(&plain);
        assert_eq!(v["entryType"], "");
        assert_eq!(v["watchProgress"], Value::Null);
        assert_eq!(v["progressPercent"], 0);
        assert_eq!(v["seasonNumber"], Value::Null);
    }

    #[test]
    fn decode_form_value_handles_multibyte_percent_input() {
        assert_eq!(decode_form_value("%E2%82%AC"), "€");
        assert_eq!(decode_form_value("%€ %é"), "%€ %é");
    }
}
