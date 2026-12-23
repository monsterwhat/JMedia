//! Admin curation API for Xtream categories (poster grid)
//! (port of `API/Rest/XtreamCategoryAdminAPI.java`).

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jmedia_db::video_repo::{self, GenreRow, SeriesRow, VideoRow};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

const GENRE_COLS: &str =
    "id, name, slug, description, color, icon, sort_order, is_active, parent_genre_id";

fn forbidden() -> Response {
    err(StatusCode::FORBIDDEN, "Admin access required")
}

fn require_admin(ctx: &AuthContext) -> Result<(), Response> {
    if ctx.is_admin {
        Ok(())
    } else {
        Err(forbidden())
    }
}

fn parse_long_or_null(value: Option<&str>) -> Option<i64> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    value.parse::<i64>().ok()
}

fn to_long_list(value: Option<&Value>) -> Vec<i64> {
    let mut out = Vec::new();
    let Some(Value::Array(items)) = value else {
        return out;
    };
    for item in items {
        match item {
            Value::Number(n) => {
                if let Some(v) = n.as_i64() {
                    out.push(v);
                } else if let Some(v) = n.as_f64() {
                    out.push(v as i64);
                }
            }
            Value::Null => {}
            other => {
                let text = match other {
                    Value::String(s) => s.clone(),
                    _ => other.to_string(),
                };
                match text.parse::<i64>() {
                    Ok(v) => out.push(v),
                    Err(_) => debug!("Ignoring non-numeric id: {}", text),
                }
            }
        }
    }
    out
}

fn year_of(release_date: Option<&str>) -> String {
    match release_date {
        Some(value) if value.chars().count() >= 4 => value.chars().take(4).collect(),
        _ => String::new(),
    }
}

fn slugify(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut slug = String::new();
    let mut dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if dash && !slug.is_empty() {
                slug.push('-');
            }
            dash = false;
            slug.push(ch);
        } else {
            dash = true;
        }
    }
    slug
}

fn json_string_list(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(list) => list,
        Err(e) => {
            debug!("xtream-categories: could not parse genre list: {}", e);
            Vec::new()
        }
    }
}

async fn list_all_genres(pool: &SqlitePool) -> Result<Vec<GenreRow>, sqlx::Error> {
    sqlx::query_as::<_, GenreRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {GENRE_COLS} FROM genre ORDER BY id"
    )))
    .fetch_all(pool)
    .await
}

async fn find_genre_by_id(pool: &SqlitePool, id: i64) -> Result<Option<GenreRow>, sqlx::Error> {
    sqlx::query_as::<_, GenreRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {GENRE_COLS} FROM genre WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

async fn create_auto_genre(
    pool: &SqlitePool,
    name: &str,
    sort_order: i64,
) -> Result<GenreRow, sqlx::Error> {
    let slug = slugify(name);
    let res =
        sqlx::query("INSERT INTO genre (name, slug, sort_order, is_active) VALUES (?1, ?2, ?3, 1)")
            .bind(name)
            .bind(&slug)
            .bind(sort_order)
            .execute(pool)
            .await?;
    let id = res.last_insert_rowid();
    Ok(GenreRow {
        id,
        name: Some(name.to_string()),
        slug: Some(slug),
        description: None,
        color: None,
        icon: None,
        sort_order: Some(sort_order),
        is_active: true,
        parent_genre_id: None,
    })
}

fn add_genre_name_case_insensitive(names: &mut BTreeMap<String, String>, name: &str) {
    let stripped = name.trim();
    if stripped.is_empty() {
        return;
    }
    names
        .entry(stripped.to_lowercase())
        .or_insert_with(|| stripped.to_string());
}

/// `ensurePresetGenres`: create missing Genre rows for genres referenced by media.
async fn ensure_preset_genres(pool: &SqlitePool) -> i64 {
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    match video_repo::list_videos_by_type(pool, "movie").await {
        Ok(movies) => {
            for v in movies {
                for n in json_string_list(v.genres_json.as_deref()) {
                    add_genre_name_case_insensitive(&mut names, &n);
                }
            }
        }
        Err(e) => warn!("ensurePresetGenres movie scan failed: {}", e),
    }
    match video_repo::list_all_series(pool).await {
        Ok(series) => {
            for s in series {
                for n in json_string_list(s.genres_json.as_deref()) {
                    add_genre_name_case_insensitive(&mut names, &n);
                }
            }
        }
        Err(e) => warn!("ensurePresetGenres series scan failed: {}", e),
    }
    let genres = match list_all_genres(pool).await {
        Ok(g) => g,
        Err(e) => {
            warn!("ensurePresetGenres genre scan failed: {}", e);
            return 0;
        }
    };
    let mut existing: BTreeMap<String, String> = BTreeMap::new();
    let mut max_sort = 0i64;
    let mut has_sort = false;
    for g in &genres {
        if let Some(name) = g.name.as_deref() {
            existing
                .entry(name.trim().to_lowercase())
                .or_insert_with(|| name.trim().to_string());
        }
        if let Some(sort) = g.sort_order
            && (!has_sort || sort > max_sort)
        {
            max_sort = sort;
            has_sort = true;
        }
    }
    let mut created = 0i64;
    for (key, name) in names {
        if existing.contains_key(&key) {
            continue;
        }
        let sort_order = if has_sort {
            max_sort += 1;
            max_sort
        } else {
            has_sort = true;
            0
        };
        match create_auto_genre(pool, &name, sort_order).await {
            Ok(row) => {
                if let Some(n) = row.name.as_deref() {
                    existing.insert(n.trim().to_lowercase(), n.trim().to_string());
                }
                created += 1;
            }
            Err(e) => warn!(
                "ensurePresetGenres could not create genre '{}': {}",
                name, e
            ),
        }
    }
    created
}

fn json_display_list(raw: Option<&str>) -> Value {
    json!(json_string_list(raw))
}

async fn first_episode_thumbnail(state: &AppState, ser: &SeriesRow) -> String {
    let title = ser.title.trim();
    if title.is_empty() {
        return String::new();
    }
    match sqlx::query_scalar::<_, i64>(
        "SELECT id FROM video WHERE LOWER(series_title) = LOWER(?1) ORDER BY id LIMIT 1",
    )
    .bind(title)
    .fetch_optional(&state.video_db)
    .await
    {
        Ok(Some(id)) => format!("/api/video/thumbnail/{id}"),
        Ok(None) => String::new(),
        Err(e) => {
            debug!("firstEpisodeThumbnail failed for series {}: {}", ser.id, e);
            String::new()
        }
    }
}

// ---------------------------------------------------------------- titles

async fn list_movie_titles(
    state: &AppState,
    query: &str,
    genre_id: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Value, sqlx::Error> {
    let genre_filter_id = parse_long_or_null(genre_id);
    let genre_ids: Option<HashSet<i64>> = match genre_filter_id {
        Some(gid) => {
            let ids: Vec<(i64,)> = sqlx::query_as(
                "SELECT DISTINCT video_id FROM video_genres WHERE genre_id = ?1 AND video_id IS NOT NULL",
            )
            .bind(gid)
            .fetch_all(&state.video_db)
            .await?;
            Some(ids.into_iter().map(|(id,)| id).collect())
        }
        None => None,
    };
    let mut movies = video_repo::list_videos_by_type(&state.video_db, "movie").await?;
    movies.retain(|v| {
        if let Some(ids) = &genre_ids
            && !ids.contains(&v.id)
        {
            return false;
        }
        if !query.is_empty() {
            let title = v.title.as_deref().unwrap_or("").to_lowercase();
            if !title.contains(query) {
                return false;
            }
        }
        true
    });
    movies.sort_by(|a, b| a.title.cmp(&b.title));
    let total = movies.len() as i64;
    let page_index = offset / limit.max(1);
    let start = (page_index * limit).max(0) as usize;
    let end = (start + limit as usize).min(movies.len());
    let mut items: Vec<Value> = Vec::new();
    if start < movies.len() {
        for v in &movies[start..end] {
            let mut item = Map::new();
            item.insert("id".to_string(), json!(v.id));
            item.insert(
                "title".to_string(),
                json!(v.title.clone().unwrap_or_default()),
            );
            item.insert(
                "posterUrl".to_string(),
                json!(format!("/api/video/thumbnail/{}", v.id)),
            );
            item.insert(
                "genres".to_string(),
                json_display_list(v.genres_json.as_deref()),
            );
            item.insert(
                "year".to_string(),
                json!(year_of(v.release_date.as_deref())),
            );
            items.push(Value::Object(item));
        }
    }
    Ok(json!({ "success": true, "data": items, "total": total }))
}

async fn list_series_titles(
    state: &AppState,
    query: &str,
    genre_id: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Value, sqlx::Error> {
    let genre_filter_id = parse_long_or_null(genre_id);
    let mut genre_filter_name: Option<String> = None;
    if let Some(gid) = genre_filter_id {
        match find_genre_by_id(&state.video_db, gid).await? {
            Some(g) => genre_filter_name = g.name,
            None => return Ok(json!({ "success": true, "data": [], "total": 0 })),
        }
    }
    let mut all = video_repo::list_all_series(&state.video_db).await?;
    all.sort_by(|a, b| a.title.cmp(&b.title));
    let filtered: Vec<&SeriesRow> = all
        .iter()
        .filter(|s| {
            if !query.is_empty() && !s.title.to_lowercase().contains(query) {
                return false;
            }
            if let Some(wanted) = genre_filter_name.as_deref() {
                let genres = json_string_list(s.genres_json.as_deref());
                if !genres.iter().any(|g| g.eq_ignore_ascii_case(wanted)) {
                    return false;
                }
            }
            true
        })
        .collect();
    let total = filtered.len() as i64;
    let from = (offset.max(0) as usize).min(filtered.len());
    let to = (from + limit.max(0) as usize).min(filtered.len());
    let mut items: Vec<Value> = Vec::new();
    for s in &filtered[from..to] {
        let mut item = Map::new();
        item.insert("id".to_string(), json!(s.id));
        item.insert("title".to_string(), json!(s.title.clone()));
        item.insert(
            "posterUrl".to_string(),
            json!(first_episode_thumbnail(state, s).await),
        );
        item.insert(
            "genres".to_string(),
            json_display_list(s.genres_json.as_deref()),
        );
        item.insert(
            "year".to_string(),
            json!(year_of(s.release_date.as_deref())),
        );
        items.push(Value::Object(item));
    }
    Ok(json!({ "success": true, "data": items, "total": total }))
}

/// `GET /api/admin/xtream-categories/titles`
pub async fn list_titles(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        return resp;
    }
    let kind = params
        .get("type")
        .cloned()
        .unwrap_or_else(|| "movie".to_string());
    let query = params
        .get("q")
        .map(|q| q.trim().to_lowercase())
        .unwrap_or_default();
    let genre_id = params.get("genreId").map(String::as_str);
    let offset = match crate::http::query_int(&params, "offset") {
        Ok(value) => value.unwrap_or(0).max(0),
        Err(resp) => return resp,
    };
    let limit = match crate::http::query_int(&params, "limit") {
        Ok(value) => value.unwrap_or(48).clamp(1, 200),
        Err(resp) => return resp,
    };
    let result = if kind.eq_ignore_ascii_case("series") {
        list_series_titles(&state, &query, genre_id, offset, limit).await
    } else {
        list_movie_titles(&state, &query, genre_id, offset, limit).await
    };
    match result {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(e) => {
            error!("Failed to list Xtream titles type={}: {}", kind, e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list titles")
        }
    }
}

// ---------------------------------------------------------------- genres

/// `GET /api/admin/xtream-categories/genres`
pub async fn list_genres(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        return resp;
    }
    let backfilled = ensure_preset_genres(&state.video_db).await;
    if backfilled > 0 {
        info!("Backfilled {} preset genres missing entities", backfilled);
    }
    let mut genres = match list_all_genres(&state.video_db).await {
        Ok(g) => g,
        Err(e) => {
            error!("Failed to list Xtream genres: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list genres");
        }
    };
    genres.sort_by(|a, b| {
        let ao = a.sort_order.unwrap_or(i64::MAX);
        let bo = b.sort_order.unwrap_or(i64::MAX);
        ao.cmp(&bo).then_with(|| {
            a.name
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b.name.as_deref().unwrap_or("").to_lowercase())
        })
    });
    let movies = match video_repo::list_videos_by_type(&state.video_db, "movie").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to load movies for Xtream genres: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list genres");
        }
    };
    let series = match video_repo::list_all_series(&state.video_db).await {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to load series for Xtream genres: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list genres");
        }
    };
    let movie_genres: Vec<Vec<String>> = movies
        .iter()
        .map(|v| json_string_list(v.genres_json.as_deref()))
        .collect();
    let series_genres: Vec<Vec<String>> = series
        .iter()
        .map(|s| json_string_list(s.genres_json.as_deref()))
        .collect();
    let mut items: Vec<Value> = Vec::new();
    for g in &genres {
        let title_count: i64 = match g.name.as_deref() {
            Some(name) => {
                let movie_count = movie_genres
                    .iter()
                    .filter(|list| list.iter().any(|n| n.eq_ignore_ascii_case(name)))
                    .count() as i64;
                let series_count = series_genres
                    .iter()
                    .filter(|list| list.iter().any(|n| n.eq_ignore_ascii_case(name)))
                    .count() as i64;
                movie_count + series_count
            }
            None => 0,
        };
        items.push(json!({
            "id": g.id,
            "name": g.name,
            "color": g.color,
            "icon": g.icon,
            "sortOrder": g.sort_order,
            "isActive": g.is_active,
            "titleCount": title_count,
        }));
    }
    ok(items)
}

// ---------------------------------------------------------------- movie genre helpers

async fn load_genre_join_rows(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<Vec<GenreRow>, sqlx::Error> {
    sqlx::query_as::<_, GenreRow>(sqlx::AssertSqlSafe(
        "SELECT g.id, g.name, g.slug, g.description, g.color, g.icon, g.sort_order, \
         g.is_active, g.parent_genre_id FROM video_genres vg JOIN genre g ON g.id = vg.genre_id \
         WHERE vg.video_id = ?1 ORDER BY vg.order_index ASC, vg.id ASC",
    ))
    .bind(video_id)
    .fetch_all(pool)
    .await
}

/// `currentMovieGenres`: current text genres (auto-creating missing entities) plus
/// existing VideoGenre join rows, preserving order and de-duplicating by id.
async fn current_movie_genres(
    pool: &SqlitePool,
    video: &VideoRow,
) -> Result<Vec<GenreRow>, sqlx::Error> {
    let all_genres = list_all_genres(pool).await?;
    let mut by_name: HashMap<String, GenreRow> = HashMap::new();
    let mut max_sort = 0i64;
    let mut has_sort = false;
    for g in &all_genres {
        if let Some(name) = g.name.as_deref() {
            by_name
                .entry(name.trim().to_lowercase())
                .or_insert_with(|| g.clone());
        }
        if let Some(sort) = g.sort_order
            && (!has_sort || sort > max_sort)
        {
            max_sort = sort;
            has_sort = true;
        }
    }
    let mut ordered: Vec<(i64, GenreRow)> = Vec::new();
    for name in json_string_list(video.genres_json.as_deref()) {
        let stripped = name.trim();
        if stripped.is_empty() {
            continue;
        }
        let key = stripped.to_lowercase();
        let genre = match by_name.get(&key) {
            Some(g) => g.clone(),
            None => {
                let sort_order = if has_sort {
                    max_sort += 1;
                    max_sort
                } else {
                    has_sort = true;
                    0
                };
                let created = create_auto_genre(pool, stripped, sort_order).await?;
                info!(
                    "Auto-created genre id={} name={} during title curation",
                    created.id,
                    created.name.as_deref().unwrap_or("")
                );
                by_name.insert(key, created.clone());
                created
            }
        };
        if !ordered.iter().any(|(id, _)| *id == genre.id) {
            ordered.push((genre.id, genre));
        }
    }
    for genre in load_genre_join_rows(pool, video.id).await? {
        if !ordered.iter().any(|(id, _)| *id == genre.id) {
            ordered.push((genre.id, genre));
        }
    }
    Ok(ordered.into_iter().map(|(_, g)| g).collect())
}

async fn save_movie_genre_order(
    pool: &SqlitePool,
    video: &VideoRow,
    ordered: &[GenreRow],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM video_genres WHERE video_id = ?1")
        .bind(video.id)
        .execute(pool)
        .await?;
    let mut names: Vec<String> = Vec::new();
    for (order, g) in ordered.iter().enumerate() {
        sqlx::query(
            "INSERT INTO video_genres (video_id, genre_id, relevance, order_index) \
             VALUES (?1, ?2, 1.0, ?3)",
        )
        .bind(video.id)
        .bind(g.id)
        .bind(order as i64)
        .execute(pool)
        .await?;
        if let Some(name) = g.name.as_deref() {
            names.push(name.to_string());
        }
    }
    let genres_json = serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string());
    sqlx::query("UPDATE video SET genres_json = ?2 WHERE id = ?1")
        .bind(video.id)
        .bind(genres_json)
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_series_genre_names(
    pool: &SqlitePool,
    series_id: i64,
    names: &[String],
) -> Result<(), sqlx::Error> {
    let genres_json = serde_json::to_string(names).unwrap_or_else(|_| "[]".to_string());
    sqlx::query("UPDATE series SET genres_json = ?2 WHERE id = ?1")
        .bind(series_id)
        .bind(genres_json)
        .execute(pool)
        .await?;
    Ok(())
}

async fn apply_movie_genres(
    pool: &SqlitePool,
    video_id: i64,
    add_genres: &[(i64, GenreRow)],
    remove_set: &HashSet<i64>,
) -> Result<bool, sqlx::Error> {
    let Some(video) = video_repo::find_video(pool, video_id).await? else {
        return Ok(false);
    };
    let current = current_movie_genres(pool, &video).await?;
    let mut ordered: Vec<(i64, GenreRow)> = Vec::new();
    for g in current {
        if !remove_set.contains(&g.id) && !ordered.iter().any(|(id, _)| *id == g.id) {
            ordered.push((g.id, g));
        }
    }
    for (gid, g) in add_genres {
        if !ordered.iter().any(|(id, _)| id == gid) {
            ordered.push((*gid, g.clone()));
        }
    }
    if ordered.is_empty() {
        debug!(
            "bulkAssignGenres: skipping video {} to avoid leaving it genre-empty",
            video_id
        );
        return Ok(false);
    }
    let rows: Vec<GenreRow> = ordered.into_iter().map(|(_, g)| g).collect();
    save_movie_genre_order(pool, &video, &rows).await?;
    Ok(true)
}

async fn apply_series_genres(
    pool: &SqlitePool,
    series_id: i64,
    add_genres: &[(i64, GenreRow)],
    remove_set: &HashSet<i64>,
) -> Result<bool, sqlx::Error> {
    let Some(series) = video_repo::find_series(pool, series_id).await? else {
        return Ok(false);
    };
    let mut id_to_name: HashMap<i64, String> = HashMap::new();
    for g in list_all_genres(pool).await? {
        if let Some(name) = g.name {
            id_to_name.insert(g.id, name);
        }
    }
    let mut remove_names: HashSet<String> = HashSet::new();
    for gid in remove_set {
        if let Some(name) = id_to_name.get(gid) {
            remove_names.insert(name.to_lowercase());
        }
    }
    let mut result: Vec<String> = Vec::new();
    for name in json_string_list(series.genres_json.as_deref()) {
        let stripped = name.trim();
        if stripped.is_empty() || remove_names.contains(&stripped.to_lowercase()) {
            continue;
        }
        if !result
            .iter()
            .any(|kept| kept.eq_ignore_ascii_case(stripped))
        {
            result.push(stripped.to_string());
        }
    }
    for (_, g) in add_genres {
        let Some(name) = g.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) else {
            continue;
        };
        if !result.iter().any(|kept| kept.eq_ignore_ascii_case(name)) {
            result.push(name.to_string());
        }
    }
    if result.is_empty() {
        debug!(
            "bulkAssignGenres: skipping series {} to avoid leaving it genre-empty",
            series_id
        );
        return Ok(false);
    }
    set_series_genre_names(pool, series_id, &result).await?;
    Ok(true)
}

async fn promote_movie_primary(
    pool: &SqlitePool,
    video_id: i64,
    genre: &GenreRow,
) -> Result<bool, sqlx::Error> {
    let Some(video) = video_repo::find_video(pool, video_id).await? else {
        return Ok(false);
    };
    let mut ordered: Vec<(i64, GenreRow)> = vec![(genre.id, genre.clone())];
    for g in current_movie_genres(pool, &video).await? {
        if g.id != genre.id && !ordered.iter().any(|(id, _)| *id == g.id) {
            ordered.push((g.id, g));
        }
    }
    let rows: Vec<GenreRow> = ordered.into_iter().map(|(_, g)| g).collect();
    save_movie_genre_order(pool, &video, &rows).await?;
    Ok(true)
}

async fn promote_series_primary(
    pool: &SqlitePool,
    series_id: i64,
    genre_name: &str,
) -> Result<bool, sqlx::Error> {
    let Some(series) = video_repo::find_series(pool, series_id).await? else {
        return Ok(false);
    };
    let mut result: Vec<String> = vec![genre_name.to_string()];
    for name in json_string_list(series.genres_json.as_deref()) {
        let stripped = name.trim();
        if stripped.is_empty() || stripped.eq_ignore_ascii_case(genre_name) {
            continue;
        }
        if !result
            .iter()
            .any(|kept| kept.eq_ignore_ascii_case(stripped))
        {
            result.push(stripped.to_string());
        }
    }
    set_series_genre_names(pool, series_id, &result).await?;
    Ok(true)
}

// ---------------------------------------------------------------- mutations

/// `PUT /api/admin/xtream-categories/titles/bulk-genres`
pub async fn bulk_assign_genres(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        return resp;
    }
    if body.is_null() {
        return err(StatusCode::BAD_REQUEST, "Request body required");
    }
    let kind = match body.get("kind") {
        Some(Value::Null) | None => "movie".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let ids = to_long_list(body.get("ids"));
    let add = to_long_list(body.get("add"));
    let remove = to_long_list(body.get("remove"));
    if ids.is_empty() || (add.is_empty() && remove.is_empty()) {
        return err(
            StatusCode::BAD_REQUEST,
            "ids and at least one of add/remove are required",
        );
    }
    let mut add_genres: Vec<(i64, GenreRow)> = Vec::new();
    for gid in &add {
        match find_genre_by_id(&state.video_db, *gid).await {
            Ok(Some(g)) => {
                if let Some(existing) = add_genres.iter_mut().find(|(id, _)| id == gid) {
                    existing.1 = g;
                } else {
                    add_genres.push((*gid, g));
                }
            }
            Ok(None) => warn!("bulkAssignGenres: unknown genre id {} ignored", gid),
            Err(e) => {
                error!("bulkAssignGenres genre lookup failed for {}: {}", gid, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Bulk update failed");
            }
        }
    }
    let remove_set: HashSet<i64> = remove.iter().copied().collect();
    let series = kind.eq_ignore_ascii_case("series");
    let mut updated = 0i64;
    for id in &ids {
        let result = if series {
            apply_series_genres(&state.video_db, *id, &add_genres, &remove_set).await
        } else {
            apply_movie_genres(&state.video_db, *id, &add_genres, &remove_set).await
        };
        match result {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(e) => {
                error!("bulkAssignGenres failed kind={}: {}", kind, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Bulk update failed");
            }
        }
    }
    info!(
        "bulkAssignGenres kind={} titles={} updated={} add={} remove={}",
        kind,
        ids.len(),
        updated,
        add.len(),
        remove.len()
    );
    ok(json!({ "updated": updated }))
}

/// `PUT /api/admin/xtream-categories/titles/bulk-primary`
pub async fn bulk_set_primary(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        return resp;
    }
    if body.is_null() {
        return err(StatusCode::BAD_REQUEST, "Request body required");
    }
    let kind = match body.get("kind") {
        Some(Value::Null) | None => "movie".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let ids = to_long_list(body.get("ids"));
    let genre_id = match body.get("genreId") {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(v) => Some(v),
            Err(_) => {
                debug!("bulkSetPrimary ignoring non-numeric genreId: {}", s);
                None
            }
        },
        Some(Value::Null) | None => None,
        Some(other) => {
            debug!("bulkSetPrimary ignoring non-numeric genreId: {}", other);
            None
        }
    };
    let Some(genre_id) = genre_id.filter(|_| !ids.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "ids and genreId are required");
    };
    let genre = match find_genre_by_id(&state.video_db, genre_id).await {
        Ok(Some(g)) => g,
        Ok(None) => return err(StatusCode::BAD_REQUEST, "Unknown genre"),
        Err(e) => {
            error!("bulkSetPrimary genre lookup failed for {}: {}", genre_id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Set primary failed");
        }
    };
    let Some(primary_name) = genre
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
    else {
        return err(StatusCode::BAD_REQUEST, "Unknown genre");
    };
    let series = kind.eq_ignore_ascii_case("series");
    let mut updated = 0i64;
    for id in &ids {
        let result = if series {
            promote_series_primary(&state.video_db, *id, &primary_name).await
        } else {
            promote_movie_primary(&state.video_db, *id, &genre).await
        };
        match result {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(e) => {
                error!("bulkSetPrimary failed kind={}: {}", kind, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Set primary failed");
            }
        }
    }
    info!(
        "bulkSetPrimary kind={} titles={} updated={} genre={}",
        kind,
        ids.len(),
        updated,
        primary_name
    );
    ok(json!({ "updated": updated }))
}

/// `GET /api/admin/xtream-categories/titles/{kind}/{id}`
pub async fn get_title_genres(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((kind, id)): Path<(String, i64)>,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        return resp;
    }
    let series = kind.eq_ignore_ascii_case("series");
    let (title, names) = if series {
        match video_repo::find_series(&state.video_db, id).await {
            Ok(Some(s)) => (s.title.clone(), json_string_list(s.genres_json.as_deref())),
            Ok(None) => return err(StatusCode::NOT_FOUND, "Title not found"),
            Err(e) => {
                error!("getTitleGenres series lookup failed for {}: {}", id, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load title");
            }
        }
    } else {
        match video_repo::find_video(&state.video_db, id).await {
            Ok(Some(v)) => (
                v.title.clone().unwrap_or_default(),
                json_string_list(v.genres_json.as_deref()),
            ),
            Ok(None) => return err(StatusCode::NOT_FOUND, "Title not found"),
            Err(e) => {
                error!("getTitleGenres video lookup failed for {}: {}", id, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load title");
            }
        }
    };
    let all_genres = match list_all_genres(&state.video_db).await {
        Ok(g) => g,
        Err(e) => {
            error!("getTitleGenres genre lookup failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load title");
        }
    };
    let mut entity_ids: HashMap<String, i64> = HashMap::new();
    for g in all_genres {
        if let Some(name) = g.name.as_deref() {
            entity_ids.entry(name.trim().to_lowercase()).or_insert(g.id);
        }
    }
    let mut genres: Vec<Value> = Vec::new();
    for n in names {
        let stripped = n.trim();
        if stripped.is_empty() {
            continue;
        }
        let gid = entity_ids.get(&stripped.to_lowercase()).copied();
        genres.push(json!({
            "id": gid,
            "name": stripped,
        }));
    }
    ok(json!({
        "id": id,
        "title": title,
        "genres": genres,
    }))
}

/// `PUT /api/admin/xtream-categories/titles/{kind}/{id}`
pub async fn set_title_genres(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((kind, id)): Path<(String, i64)>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        return resp;
    }
    let genre_ids = to_long_list(if body.is_null() {
        None
    } else {
        body.get("genreIds")
    });
    if genre_ids.is_empty() {
        return err(StatusCode::BAD_REQUEST, "genreIds must not be empty");
    }
    let mut ordered: Vec<GenreRow> = Vec::new();
    for gid in genre_ids {
        let genre = match find_genre_by_id(&state.video_db, gid).await {
            Ok(Some(g)) => g,
            Ok(None) => {
                return err(StatusCode::BAD_REQUEST, format!("Unknown genre id: {gid}"));
            }
            Err(e) => {
                error!("setTitleGenres genre lookup failed for {}: {}", gid, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Save failed");
            }
        };
        if genre.name.as_deref().is_none_or(|n| n.trim().is_empty()) {
            return err(StatusCode::BAD_REQUEST, format!("Unknown genre id: {gid}"));
        }
        if !ordered.iter().any(|kept| kept.id == genre.id) {
            ordered.push(genre);
        }
    }
    let series = kind.eq_ignore_ascii_case("series");
    let updated: i64 = if series {
        match video_repo::find_series(&state.video_db, id).await {
            Ok(Some(_)) => {
                let names: Vec<String> = ordered
                    .iter()
                    .filter_map(|g| g.name.as_deref().map(|n| n.trim().to_string()))
                    .collect();
                if let Err(e) = set_series_genre_names(&state.video_db, id, &names).await {
                    error!("setTitleGenres failed kind={} id={}: {}", kind, id, e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "Save failed");
                }
                1
            }
            Ok(None) => 0,
            Err(e) => {
                error!("setTitleGenres failed kind={} id={}: {}", kind, id, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Save failed");
            }
        }
    } else {
        match video_repo::find_video(&state.video_db, id).await {
            Ok(Some(video)) => {
                if let Err(e) = save_movie_genre_order(&state.video_db, &video, &ordered).await {
                    error!("setTitleGenres failed kind={} id={}: {}", kind, id, e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "Save failed");
                }
                1
            }
            Ok(None) => 0,
            Err(e) => {
                error!("setTitleGenres failed kind={} id={}: {}", kind, id, e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Save failed");
            }
        }
    };
    if updated == 0 {
        return err(StatusCode::NOT_FOUND, "Title not found");
    }
    ok(json!({ "updated": updated }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_and_year_and_long_list() {
        assert_eq!(slugify("Science Fiction!"), "science-fiction");
        assert_eq!(slugify("  --A B--"), "a-b");
        assert_eq!(year_of(Some("2021-05-01")), "2021");
        assert_eq!(year_of(Some("21")), "");
        assert_eq!(year_of(None), "");
        let v = json!([1, "2", null, "x", 3.9]);
        assert_eq!(to_long_list(Some(&v)), vec![1, 2, 3]);
        assert_eq!(to_long_list(None), Vec::<i64>::new());
    }
}
