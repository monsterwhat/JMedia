//! Server-rendered cinema home fragment.
//!
//! Port of `VideoUiApi.getCinemaHomeFragment` + `VideoService.getCinemaHomeData`
//! (`GET /api/video/ui/cinema-home-fragment`): embedded hero JSON plus
//! Recently Updated, Trending Now, Movies, TV Shows, Recently Added Movies,
//! movie-genre rows, Recently Added TV Shows and TV-genre rows.
//!
//! Notes:
//!  - Java caches the method result with `@CacheResult(cacheName = "cinema-home-cache")`;
//!    the Rust handler always recomputes so library/progress changes are visible at once.
//!  - `videoMetadataService.enrichSeriesTextMetadataAsync` (series text enrichment)
//!    is triggered asynchronously for resolved TV shows.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use axum::Extension;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SeriesRow, VideoRow};
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::AppState;
use crate::middleware::AuthContext;

const FALLBACK_HTML: &str = "<script id=\"cinema-home-data\" type=\"application/json\">[]</script><div class='cinema-error' style='text-align:center;padding:3rem;color:rgba(255,255,255,0.5);'>Failed to load content</div>";

fn html_ok(html: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

async fn active_profile_id(state: &AppState, ctx: &AuthContext) -> Option<i64> {
    settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.id)
}

// ---------------------------------------------------------------- formatting helpers

fn escape_html(t: &str) -> String {
    t.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Java `URLEncoder.encode(s, UTF_8).replace("+", "%20")`.
fn url_encode(s: &str) -> String {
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

/// Java `s.toLowerCase().replaceAll("[^a-z0-9]", "")`.
fn strip_key(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// Java `genre.toLowerCase().replaceAll("[^a-z0-9]+", "-")`.
fn genre_slug(genre: &str) -> String {
    let lower = genre.to_lowercase();
    let mut out = String::new();
    let mut in_separator = false;
    for c in lower.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            in_separator = false;
        } else if !in_separator {
            out.push('-');
            in_separator = true;
        }
    }
    out
}

fn rating_color(rating: f64) -> &'static str {
    if rating < 5.0 {
        "#ff4d4f"
    } else if rating < 7.0 {
        "#ff8c00"
    } else if rating < 8.0 {
        "#46d369"
    } else if rating < 9.0 {
        "#4fc3f7"
    } else {
        "#ffd700"
    }
}

fn srcset_for(url: &str) -> String {
    format!("{url}?w=144 144w, {url}?w=288 288w, {url}?w=400 400w")
}

/// Java comparator: dateAdded descending, null values last.
fn cmp_date_added_desc(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => y.cmp(x),
    }
}

/// Parses a JSON-text element collection (`genres_json`, ...). Null entries are
/// skipped like Java's `if (g != null)`. Malformed JSON is logged and treated as empty.
fn parse_list(raw: &Option<String>) -> Vec<String> {
    let Some(text) = raw.as_deref() else {
        return Vec::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<Option<String>>>(trimmed) {
        Ok(items) => items.into_iter().flatten().collect(),
        Err(e) => {
            warn!(
                "Ignoring malformed JSON string list in video database ({}): {}",
                e,
                trimmed.chars().take(80).collect::<String>()
            );
            Vec::new()
        }
    }
}

fn is_episode(v: &VideoRow) -> bool {
    v.video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false)
}

fn series_by_id(all_series: &[SeriesRow], id: i64) -> Option<&SeriesRow> {
    all_series.iter().find(|s| s.id == id)
}

fn series_by_exact_title<'a>(all_series: &'a [SeriesRow], title: &str) -> Option<&'a SeriesRow> {
    all_series.iter().find(|s| s.title == title)
}

/// `VideoService.resolveCinemaSeries`: only episodes with a non-blank series title;
/// the video's relationship first, then exact title lookup.
fn resolve_cinema_series<'a>(v: &VideoRow, all_series: &'a [SeriesRow]) -> Option<&'a SeriesRow> {
    if !is_episode(v) {
        return None;
    }
    let series_title = v.series_title.as_deref()?;
    if series_title.trim().is_empty() {
        return None;
    }
    if let Some(sid) = v.series_id
        && let Some(series) = series_by_id(all_series, sid)
    {
        return Some(series);
    }
    series_by_exact_title(all_series, series_title)
}

/// LinkedHashMap-like grouping used by the genre maps.
struct OrderedGroups {
    keys: Vec<String>,
    groups: HashMap<String, Vec<VideoRow>>,
}

impl OrderedGroups {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            groups: HashMap::new(),
        }
    }

    fn push(&mut self, key: String, v: &VideoRow) {
        if !self.groups.contains_key(&key) {
            self.keys.push(key.clone());
        }
        self.groups.entry(key).or_default().push(v.clone());
    }

    fn into_entries(self) -> Vec<(String, Vec<VideoRow>)> {
        let mut groups = self.groups;
        self.keys
            .into_iter()
            .filter_map(|k| groups.remove(&k).map(|v| (k, v)))
            .collect()
    }
}

// ---------------------------------------------------------------- HTML builders

fn create_cinema_card_html(
    item: &VideoRow,
    series_by_title: &HashMap<String, SeriesRow>,
) -> String {
    let episode = is_episode(item) && item.series_title.is_some();
    let title: String = if episode {
        item.series_title.clone().unwrap_or_default()
    } else {
        item.title
            .clone()
            .or_else(|| item.series_title.clone())
            .unwrap_or_else(|| "Untitled".to_string())
    };
    let click_action = if episode {
        "openSeriesDetailFromCard"
    } else {
        "openDetailsFromCard"
    };

    // Episode cards fall back to the series rating/year/art.
    let series: Option<&SeriesRow> = if episode {
        item.series_title
            .as_deref()
            .and_then(|st| series_by_title.get(&strip_key(st)))
    } else {
        None
    };

    let mut rating_value = 0.0_f64;
    let mut rating = String::new();
    if item.imdb_rating > 0.0 {
        rating_value = item.imdb_rating;
        rating = format!("{rating_value:.1}");
    } else if item.tmdb_rating > 0.0 {
        rating_value = item.tmdb_rating;
        rating = format!("{rating_value:.1}");
    }
    let mut year = item.release_year.map(|y| y.to_string()).unwrap_or_default();
    if let Some(s) = series {
        if rating.is_empty()
            && let Some(imdb) = s.imdb_rating
            && imdb > 0.0
        {
            rating_value = imdb;
            rating = format!("{rating_value:.1}");
        }
        if rating.is_empty()
            && let Some(tmdb) = s.tmdb_rating
            && tmdb > 0.0
        {
            rating_value = tmdb;
            rating = format!("{rating_value:.1}");
        }
        if year.is_empty()
            && let Some(sy) = s.release_year
        {
            year = sy.to_string();
        }
    }
    let star_color = if rating.is_empty() {
        String::new()
    } else {
        rating_color(rating_value).to_string()
    };
    let series_title_attr = if episode {
        format!(
            " data-series-title=\"{}\"",
            url_encode(item.series_title.as_deref().unwrap_or(""))
        )
    } else {
        String::new()
    };

    let img_src = if episode {
        match series.map(|s| s.id) {
            Some(series_id) => format!("/api/series/{series_id}/poster"),
            None => format!("/api/video/thumbnail/{}", item.id),
        }
    } else {
        format!("/api/video/thumbnail/{}", item.id)
    };

    let type_attr = item
        .video_type
        .as_deref()
        .map(escape_html)
        .unwrap_or_else(|| "movie".to_string());
    let title_esc = escape_html(&title);
    let star_color_style = if star_color.is_empty() {
        String::new()
    } else {
        format!(" color: {star_color};")
    };
    let star_color_inherit = if star_color.is_empty() {
        "inherit".to_string()
    } else {
        star_color.clone()
    };
    let rating_esc = escape_html(&rating);
    let year_esc = escape_html(&year);
    let srcset = srcset_for(&img_src);

    format!(
        concat!(
            "<div class=\"cinema-card\" data-video-id=\"{id}\" data-type=\"{type_attr}\" \
             data-title=\"{title_esc}\" data-click=\"{click_action}\"{series_title_attr}>",
            "<div class=\"cinema-card-poster\">",
            "<img src=\"{img_src}\" srcset=\"{srcset}\" \
             sizes=\"(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px\" \
             alt=\"{title_esc}\" loading=\"lazy\" \
             onerror=\"this.onerror=null;this.removeAttribute('srcset');this.src='/logo.png'\">",
            "<div class=\"cinema-card-play-overlay\">",
            "<div class=\"cinema-card-play-icon\"><i class=\"fa-solid fa-play\"></i></div>",
            "</div></div>",
            "<div class=\"cinema-card-title\">{title_esc}</div>",
            "<div class=\"cinema-card-meta\">",
            "<span class=\"cinema-card-meta-text\"><i class=\"fa-solid fa-star\" \
             style=\"font-size: 0.7rem;{star_color_style}\"></i> ",
            "<span style=\"color:{star_color_inherit}\">{rating_esc}</span>",
            " {year_esc}</span>",
            "</div></div>"
        ),
        id = item.id,
        type_attr = type_attr,
        title_esc = title_esc,
        click_action = click_action,
        series_title_attr = series_title_attr,
        img_src = img_src,
        srcset = srcset,
        star_color_style = star_color_style,
        star_color_inherit = star_color_inherit,
        rating_esc = rating_esc,
        year_esc = year_esc,
    )
}

fn create_cinema_carousel_section(
    title: &str,
    carousel_id: &str,
    category: &str,
    items: &[VideoRow],
    is_main_section: bool,
    series_by_title: &HashMap<String, SeriesRow>,
) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut html = String::new();
    html.push_str("<section class=\"cinema-section\" data-category=\"");
    html.push_str(&escape_html(category));
    html.push_str("\">");
    html.push_str("<div class=\"cinema-section-header\">");
    html.push_str("<h2 class=\"cinema-section-title\">");
    html.push_str(&escape_html(title));
    html.push_str("</h2>");
    if is_main_section && (category == "movies" || category == "shows") {
        let mode = if category == "movies" {
            "movies"
        } else {
            "tvshows"
        };
        html.push_str("<div style=\"margin-left:auto;display:flex;align-items:center;gap:1rem;\">");
        html.push_str(&format!(
            "<div id=\"{mode}-sort-controls\" style=\"display:none;gap:0.75rem;align-items:center;\">"
        ));
        html.push_str("<button data-sort=\"title\" data-click=\"sortShowAll:title\" style=\"font-size:0.75rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:rgba(255,255,255,0.6);\">Name</button>");
        html.push_str("<button data-sort=\"dateAdded\" data-click=\"sortShowAll:dateAdded\" style=\"font-size:0.75rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:white;\">Date Added</button>");
        html.push_str("<button data-sort=\"lastWatched\" data-click=\"sortShowAll:lastWatched\" style=\"font-size:0.75rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:rgba(255,255,255,0.6);\">Recently Watched</button>");
        html.push_str("</div>");
        html.push_str(&format!(
            "<button id=\"{mode}-show-all-btn\" data-click=\"toggleShowAll:{mode}\" style=\"font-size:0.85rem;font-weight:500;text-transform:uppercase;letter-spacing:0.05em;cursor:pointer;transition:color 0.2s;background:none;border:none;padding:0;color:rgba(255,255,255,0.6);display:none;\">Show All</button>"
        ));
        html.push_str("</div>");
    }
    html.push_str("</div>");
    html.push_str("<div class=\"cinema-carousel-wrapper\">");
    html.push_str(&format!(
        "<button class=\"cinema-carousel-arrow cinema-carousel-arrow-left\" data-carousel=\"{carousel_id}\"><i class=\"fa-solid fa-chevron-left\"></i></button>"
    ));
    html.push_str(&format!(
        "<div class=\"cinema-carousel scrollbar-hide\" id=\"{carousel_id}\">"
    ));
    for item in items {
        html.push_str(&create_cinema_card_html(item, series_by_title));
    }
    html.push_str("</div>");
    html.push_str(&format!(
        "<button class=\"cinema-carousel-arrow cinema-carousel-arrow-right\" data-carousel=\"{carousel_id}\"><i class=\"fa-solid fa-chevron-right\"></i></button>"
    ));
    html.push_str("</div></section>");
    html
}

fn build_cinema_hero_item(
    v: &VideoRow,
    all_series: &[SeriesRow],
    watch_percent: Option<i64>,
) -> Value {
    let episode = is_episode(v);
    let kind = v.video_type.clone().unwrap_or_else(|| "movie".to_string());
    let title = v
        .title
        .clone()
        .or_else(|| v.series_title.clone())
        .unwrap_or_default();
    let series = if episode
        && v.series_title
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    {
        resolve_cinema_series(v, all_series)
    } else {
        None
    };
    let mut description = v
        .description
        .clone()
        .unwrap_or_else(|| v.overview.clone().unwrap_or_default());
    if episode && v.series_title.is_some() {
        let synopsis = series
            .and_then(|s| s.description.clone().or_else(|| s.overview.clone()))
            .unwrap_or_default();
        if !synopsis.trim().is_empty() {
            description = synopsis;
        }
    }
    let mut imdb_rating = if v.imdb_rating > 0.0 {
        Some(v.imdb_rating)
    } else {
        None
    };
    let mut tmdb_rating = if v.tmdb_rating > 0.0 {
        Some(v.tmdb_rating)
    } else {
        None
    };
    let mut release_year = v.release_year;
    if episode && let Some(s) = series {
        if imdb_rating.is_none()
            && let Some(r) = s.imdb_rating
            && r > 0.0
        {
            imdb_rating = Some(r);
        }
        if tmdb_rating.is_none()
            && let Some(r) = s.tmdb_rating
            && r > 0.0
        {
            tmdb_rating = Some(r);
        }
        if release_year.is_none()
            && let Some(y) = s.release_year
        {
            release_year = Some(y);
        }
    }
    json!({
        "id": v.id,
        "type": kind,
        "title": title,
        "seriesTitle": v.series_title,
        "description": description,
        "overview": v.overview,
        "imdbRating": imdb_rating,
        "tmdbRating": tmdb_rating,
        "releaseYear": release_year,
        "duration": v.duration,
        "favorite": v.favorite,
        "watchProgressPercent": watch_percent.unwrap_or(0),
    })
}

// ---------------------------------------------------------------- data assembly

async fn build_cinema_home(
    state: &AppState,
    ctx: &AuthContext,
) -> Result<(String, usize, usize), String> {
    let pool = &state.video_db;
    let movies = video_repo::list_cinema_movies(pool)
        .await
        .map_err(|e| format!("load cinema movies: {e}"))?;
    let episodes = video_repo::list_cinema_episodes(pool)
        .await
        .map_err(|e| format!("load cinema episodes: {e}"))?;

    // --- Continue Watching (in-progress states of the active profile)
    let mut cw_items: Vec<VideoRow> = Vec::new();
    let mut cw_percent: HashMap<i64, Option<i64>> = HashMap::new();
    let mut seen_cw: HashSet<String> = HashSet::new();
    if let Some(profile_id) = active_profile_id(state, ctx).await {
        let states = video_repo::list_in_progress_video_states(pool, profile_id)
            .await
            .map_err(|e| format!("load in-progress states: {e}"))?;
        for st in states {
            let Some(video_id) = st.video_id else {
                continue;
            };
            let video = video_repo::find_video(pool, video_id)
                .await
                .map_err(|e| format!("load in-progress video {video_id}: {e}"))?;
            let Some(video) = video else {
                continue;
            };
            if !video.is_active {
                continue;
            }
            let key = format!("cw:{}", video.id);
            if seen_cw.insert(key) {
                let percent = st.watch_progress.map(|wp| (wp * 100.0) as i64);
                cw_percent.insert(video.id, percent);
                cw_items.push(video);
            }
            if cw_items.len() >= 10 {
                break;
            }
        }
    }

    // --- TV Shows (deduped by normalized seriesTitle, one card per show)
    let mut series_map_keys: Vec<String> = Vec::new();
    let mut series_map: HashMap<String, VideoRow> = HashMap::new();
    for v in &episodes {
        let key = strip_key(v.series_title.as_deref().unwrap_or(""));
        let existing_newer = match series_map.get(&key) {
            None => None,
            Some(existing) => match (v.date_added.as_deref(), existing.date_added.as_deref()) {
                (Some(vd), Some(ed)) => Some(vd > ed),
                _ => Some(false),
            },
        };
        match existing_newer {
            None => {
                series_map_keys.push(key.clone());
                series_map.insert(key, v.clone());
            }
            Some(true) => {
                series_map.insert(key, v.clone());
            }
            Some(false) => {}
        }
    }
    let series_values: Vec<VideoRow> = series_map_keys
        .iter()
        .filter_map(|k| series_map.get(k).cloned())
        .collect();
    let tv_shows: Vec<VideoRow> = series_values.iter().take(20).cloned().collect();

    let all_series = video_repo::list_all_series(pool)
        .await
        .map_err(|e| format!("load series: {e}"))?;

    // --- Cache and enrich series entities for TV shows
    let mut series_cache: HashMap<String, SeriesRow> = HashMap::new();
    for v in &tv_shows {
        let Some(series_title) = v.series_title.as_deref() else {
            continue;
        };
        if series_title.trim().is_empty() {
            continue;
        }
        let cache_key = strip_key(series_title);
        if series_cache.contains_key(&cache_key) {
            continue;
        }
        if let Some(series) = resolve_cinema_series(v, &all_series) {
            crate::video_metadata::enrich_series_text_metadata_async(state, series.id);
            series_cache.insert(cache_key, series.clone());
        }
    }

    // --- Bulk-load every Series once by normalized title (first row wins)
    let mut all_series_by_title: HashMap<String, SeriesRow> = HashMap::new();
    for s in &all_series {
        if s.title.trim().is_empty() {
            continue;
        }
        let key = strip_key(&s.title);
        if !key.is_empty() {
            all_series_by_title.entry(key).or_insert_with(|| s.clone());
        }
    }

    // --- Trending: dedup by seriesTitle/title, sorted by rating desc
    let mut trending_keys: Vec<String> = Vec::new();
    let mut trending_map: HashMap<String, VideoRow> = HashMap::new();
    for v in movies.iter().chain(episodes.iter()) {
        // Java's `imdbRating` is a non-null Double defaulting to 0.0, so the
        // `!= null` branch always picks it (series fallback only applies to NULL rows).
        let rating = v.imdb_rating;
        let key = strip_key(
            &v.series_title
                .clone()
                .unwrap_or_else(|| v.title.clone().unwrap_or_default()),
        );
        if key.is_empty() {
            continue;
        }
        if !trending_map.contains_key(&key) {
            trending_keys.push(key.clone());
            trending_map.insert(key, v.clone());
        } else {
            let existing_rating = trending_map.get(&key).map(|e| e.imdb_rating).unwrap_or(0.0);
            if rating > existing_rating {
                trending_map.insert(key, v.clone());
            }
        }
    }
    let mut trending: Vec<VideoRow> = trending_keys
        .iter()
        .filter_map(|k| trending_map.get(k).cloned())
        .collect();
    trending.sort_by(|a, b| {
        b.imdb_rating
            .partial_cmp(&a.imdb_rating)
            .unwrap_or(Ordering::Equal)
    });
    trending.truncate(20);

    // --- Recently Updated: episodes newest first, deduped by series
    let mut recently_sorted = episodes.clone();
    recently_sorted
        .sort_by(|a, b| cmp_date_added_desc(a.date_added.as_deref(), b.date_added.as_deref()));
    let mut seen_series: HashSet<String> = HashSet::new();
    let mut deduped_updates: Vec<VideoRow> = Vec::new();
    for v in recently_sorted {
        let key = match v.series_title.as_deref() {
            Some(st) => strip_key(st),
            None => v.id.to_string(),
        };
        if seen_series.insert(key) {
            deduped_updates.push(v);
        }
    }
    deduped_updates.truncate(20);

    // --- Recently Added Movies (sorted by dateAdded, limit 20)
    let mut recently_added_movies = movies.clone();
    recently_added_movies
        .sort_by(|a, b| cmp_date_added_desc(a.date_added.as_deref(), b.date_added.as_deref()));
    recently_added_movies.truncate(20);

    // --- Movie genre map (rows with >= 2 movies, deduped across genres)
    let mut movie_groups = OrderedGroups::new();
    for v in &movies {
        for g in parse_list(&v.genres_json) {
            if !g.eq_ignore_ascii_case("anime") {
                movie_groups.push(g, v);
            }
        }
    }
    let mut movie_genre_entries: Vec<(String, Vec<VideoRow>)> = movie_groups
        .into_entries()
        .into_iter()
        .filter(|(_, list)| list.len() >= 2)
        .collect();
    movie_genre_entries.sort_by_key(|e| std::cmp::Reverse(e.1.len()));
    let mut movie_ids_in_genres: HashSet<i64> = HashSet::new();
    for (_, list) in movie_genre_entries.iter_mut() {
        let mut deduped = Vec::new();
        for v in list.drain(..) {
            if movie_ids_in_genres.insert(v.id) {
                deduped.push(v);
            }
        }
        *list = deduped;
    }
    movie_genre_entries.retain(|(_, list)| list.len() >= 2);

    // --- Recently Added TV Shows (all deduped shows sorted by dateAdded, limit 20)
    let mut recently_added_shows = series_values.clone();
    recently_added_shows
        .sort_by(|a, b| cmp_date_added_desc(a.date_added.as_deref(), b.date_added.as_deref()));
    recently_added_shows.truncate(20);

    // --- TV show genre map (deduped across genres; no minimum row size)
    let mut tv_groups = OrderedGroups::new();
    for v in &tv_shows {
        let cache_key = v.series_title.as_deref().map(strip_key);
        let series = cache_key.as_deref().and_then(|k| series_cache.get(k));
        let series_genres = series
            .map(|s| parse_list(&s.genres_json))
            .filter(|g| !g.is_empty());
        let video_series_genres = v
            .series_id
            .and_then(|sid| series_by_id(&all_series, sid))
            .map(|s| parse_list(&s.genres_json))
            .filter(|g| !g.is_empty());
        let genres = series_genres
            .or(video_series_genres)
            .unwrap_or_else(|| parse_list(&v.genres_json));
        for g in genres {
            if !g.eq_ignore_ascii_case("anime") {
                tv_groups.push(g, v);
            }
        }
    }
    let mut tv_genre_entries: Vec<(String, Vec<VideoRow>)> = tv_groups.into_entries();
    tv_genre_entries.sort_by_key(|e| std::cmp::Reverse(e.1.len()));
    let mut tv_ids_in_genres: HashSet<i64> = HashSet::new();
    for (_, list) in tv_genre_entries.iter_mut() {
        let mut deduped = Vec::new();
        for v in list.drain(..) {
            if tv_ids_in_genres.insert(v.id) {
                deduped.push(v);
            }
        }
        *list = deduped;
    }

    // --- Hero items: tiered selection
    let mut hero_items: Vec<Value> = Vec::new();
    if !cw_items.is_empty() {
        for v in cw_items.iter().take(5) {
            let percent = cw_percent.get(&v.id).copied().flatten();
            hero_items.push(build_cinema_hero_item(v, &all_series, percent));
        }
    }
    if hero_items.is_empty() {
        let mut candidates: Vec<&VideoRow> = movies
            .iter()
            .filter(|v| {
                v.description
                    .as_deref()
                    .map(|d| !d.trim().is_empty())
                    .unwrap_or(false)
                    && v.imdb_rating > 0.0
            })
            .collect();
        candidates.sort_by(|a, b| {
            b.imdb_rating
                .partial_cmp(&a.imdb_rating)
                .unwrap_or(Ordering::Equal)
        });
        for v in candidates.into_iter().take(5) {
            hero_items.push(build_cinema_hero_item(v, &all_series, None));
        }
    }
    if hero_items.is_empty() {
        let mut sorted = movies.clone();
        sorted
            .sort_by(|a, b| cmp_date_added_desc(a.date_added.as_deref(), b.date_added.as_deref()));
        for v in sorted.iter().take(5) {
            hero_items.push(build_cinema_hero_item(v, &all_series, None));
        }
    }

    // --- HTML assembly
    let mut html = String::new();
    html.push_str("<script id=\"cinema-home-data\" type=\"application/json\">");
    match serde_json::to_string(&hero_items) {
        Ok(serialized) => html.push_str(&serialized),
        Err(e) => {
            error!("Failed to serialize cinema home hero data: {}", e);
            html.push_str("{}");
        }
    }
    html.push_str("</script>");

    if !deduped_updates.is_empty() {
        html.push_str(&create_cinema_carousel_section(
            "Recently Updated",
            "recently-updated-carousel",
            "home",
            &deduped_updates,
            false,
            &all_series_by_title,
        ));
    }
    if !trending.is_empty() {
        html.push_str(&create_cinema_carousel_section(
            "Trending Now",
            "trending-carousel",
            "home",
            &trending,
            false,
            &all_series_by_title,
        ));
    }
    let movies_slice = &movies[..movies.len().min(20)];
    if !movies_slice.is_empty() {
        html.push_str(&create_cinema_carousel_section(
            "Movies",
            "movies-carousel",
            "movies",
            movies_slice,
            true,
            &all_series_by_title,
        ));
    }
    if !tv_shows.is_empty() {
        html.push_str(&create_cinema_carousel_section(
            "TV Shows",
            "tvshows-carousel",
            "shows",
            &tv_shows,
            true,
            &all_series_by_title,
        ));
    }
    if !recently_added_movies.is_empty() {
        html.push_str(&create_cinema_carousel_section(
            "Recently Added Movies",
            "movies-recently-added-carousel",
            "movies",
            &recently_added_movies,
            false,
            &all_series_by_title,
        ));
    }
    for (genre, videos) in &movie_genre_entries {
        let slug = genre_slug(genre);
        let cid = format!("movies-genre-{slug}-carousel");
        let slice = &videos[..videos.len().min(20)];
        html.push_str(&create_cinema_carousel_section(
            genre,
            &cid,
            "movies",
            slice,
            false,
            &all_series_by_title,
        ));
    }
    if !recently_added_shows.is_empty() {
        html.push_str(&create_cinema_carousel_section(
            "Recently Added TV Shows",
            "tvshows-recently-added-carousel",
            "shows",
            &recently_added_shows,
            false,
            &all_series_by_title,
        ));
    }
    for (genre, videos) in &tv_genre_entries {
        let slug = genre_slug(genre);
        let cid = format!("tvshows-genre-{slug}-carousel");
        let slice = &videos[..videos.len().min(20)];
        html.push_str(&create_cinema_carousel_section(
            genre,
            &cid,
            "shows",
            slice,
            false,
            &all_series_by_title,
        ));
    }

    Ok((html, movies.len(), episodes.len()))
}

/// `GET /api/video/ui/cinema-home-fragment`
pub async fn cinema_home_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let start = Instant::now();
    match build_cinema_home(&state, &ctx).await {
        Ok((html, movie_count, episode_count)) => {
            info!(
                "Cinema home fragment rendered in {}ms ({} movies, {} episodes)",
                start.elapsed().as_millis(),
                movie_count,
                episode_count
            );
            html_ok(html)
        }
        Err(e) => {
            error!("Error generating cinema home fragment: {}", e);
            html_ok(FALLBACK_HTML.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers_match_java() {
        assert_eq!(
            escape_html("Bad <title> & \"q\" 'x'"),
            "Bad &lt;title&gt; &amp; &quot;q&quot; &#39;x&#39;"
        );
        assert_eq!(url_encode("Show A & B"), "Show%20A%20%26%20B");
        assert_eq!(genre_slug("Sci-Fi & Action"), "sci-fi-action");
        assert_eq!(genre_slug("  Drama "), "-drama-");
        assert_eq!(rating_color(4.9), "#ff4d4f");
        assert_eq!(rating_color(5.0), "#ff8c00");
        assert_eq!(rating_color(7.0), "#46d369");
        assert_eq!(rating_color(8.0), "#4fc3f7");
        assert_eq!(rating_color(9.0), "#ffd700");
        assert_eq!(strip_key("Show A: Part 1!"), "showapart1");
    }

    #[test]
    fn parse_list_handles_nulls_and_invalid_json() {
        assert_eq!(
            parse_list(&Some("[\"Drama\",null,\"Sci-Fi\"]".to_string())),
            vec!["Drama".to_string(), "Sci-Fi".to_string()]
        );
        assert!(parse_list(&None).is_empty());
        assert!(parse_list(&Some("[]".to_string())).is_empty());
        assert!(parse_list(&Some("not json".to_string())).is_empty());
    }

    #[test]
    fn date_added_comparator_is_desc_nulls_last() {
        assert_eq!(
            cmp_date_added_desc(Some("2026-12-12T10:00:00"), Some("2026-12-11T10:00:00")),
            Ordering::Less
        );
        assert_eq!(
            cmp_date_added_desc(None, Some("2026-12-11")),
            Ordering::Greater
        );
        assert_eq!(
            cmp_date_added_desc(Some("2026-12-11"), None),
            Ordering::Less
        );
        assert_eq!(cmp_date_added_desc(None, None), Ordering::Equal);
    }

    #[test]
    fn card_html_escapes_movie_title_and_shows_rating() {
        let item = VideoRow {
            id: 7,
            video_type: Some("movie".to_string()),
            title: Some("Bad <title> & \"q\"".to_string()),
            release_year: Some(2020),
            imdb_rating: 7.5,
            ..VideoRow::default()
        };
        let html = create_cinema_card_html(&item, &HashMap::new());
        assert!(html.contains("data-video-id=\"7\""));
        assert!(html.contains("data-type=\"movie\""));
        assert!(html.contains("data-click=\"openDetailsFromCard\""));
        assert!(html.contains("data-title=\"Bad &lt;title&gt; &amp; &quot;q&quot;\""));
        assert!(html.contains("src=\"/api/video/thumbnail/7\""));
        assert!(html.contains("srcset=\"/api/video/thumbnail/7?w=144 144w, /api/video/thumbnail/7?w=288 288w, /api/video/thumbnail/7?w=400 400w\""));
        assert!(
            html.contains("this.onerror=null;this.removeAttribute('srcset');this.src='/logo.png'")
        );
        assert!(html.contains("color: #46d369;\"></i> "));
        assert!(html.contains("<span style=\"color:#46d369\">7.5</span> 2020</span>"));
        assert!(!html.contains("data-series-title"));
    }

    #[test]
    fn carousel_sort_controls_only_on_main_movie_and_show_sections() {
        let item = VideoRow {
            id: 3,
            video_type: Some("movie".to_string()),
            title: Some("Alpha".to_string()),
            ..VideoRow::default()
        };
        let map = HashMap::new();
        let movies_main = create_cinema_carousel_section(
            "Movies",
            "movies-carousel",
            "movies",
            std::slice::from_ref(&item),
            true,
            &map,
        );
        assert!(movies_main.contains("data-category=\"movies\""));
        assert!(movies_main.contains("id=\"movies-sort-controls\""));
        assert!(movies_main.contains("toggleShowAll:movies"));
        assert!(movies_main.contains("id=\"movies-carousel\""));

        let movies_plain = create_cinema_carousel_section(
            "Recently Added Movies",
            "movies-recently-added-carousel",
            "movies",
            std::slice::from_ref(&item),
            false,
            &map,
        );
        assert!(!movies_plain.contains("movies-sort-controls"));
        assert!(movies_plain.contains("data-carousel=\"movies-recently-added-carousel\""));

        let shows_main = create_cinema_carousel_section(
            "TV Shows",
            "tvshows-carousel",
            "shows",
            &[item],
            true,
            &map,
        );
        assert!(shows_main.contains("id=\"tvshows-sort-controls\""));
        assert!(shows_main.contains("toggleShowAll:tvshows"));

        let empty = create_cinema_carousel_section("Empty", "e", "home", &[], false, &map);
        assert!(empty.is_empty());
    }
}
