//! Series REST API — port of `API/Rest/SeriesAPI.java` + `Services/SeriesService.java`.
//!
//! Routes:
//!  - `GET    /api/series?page=0&size=50`
//!  - `GET    /api/series/{id}`
//!  - `GET    /api/series/{id}/episodes`
//!  - `POST   /api/series` (admin, JSON body)
//!  - `PUT    /api/series/{id}` (admin, JSON body, partial update)
//!  - `DELETE /api/series/{id}` (admin; unlinks episodes, keeps videos)
//!
//! `find(id)` in Java also tries `videoMetadataService.ensureSeriesTextMetadata(id)`,
//! which the Rust handler triggers before loading the series row.

use std::collections::HashMap;

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use jmedia_db::video_repo::{self, SeriesFields, SeriesRow};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::{debug, error, info};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

type Q = HashMap<String, String>;

/// JSON body accepted by `POST /api/series` and `PUT /api/series/{id}`
/// (`Models.Video.Series` entity fields serialized by Jackson). `seasonEpisodeCounts`
/// is derived metadata and is ignored by `SeriesService`; unknown fields are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SeriesInput {
    title: Option<String>,
    description: Option<String>,
    tagline: Option<String>,
    overview: Option<String>,
    logo_path: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    hero_path: Option<String>,
    fanart_path: Option<String>,
    still_path: Option<String>,
    genres: Option<Vec<String>>,
    directors: Option<Vec<String>>,
    writers: Option<Vec<String>>,
    #[serde(rename = "cast")]
    cast_members: Option<Vec<String>>,
    production_companies: Option<Vec<String>>,
    networks: Option<Vec<String>>,
    imdb_rating: Option<f64>,
    tmdb_rating: Option<f64>,
    metacritic_rating: Option<f64>,
    vote_count: Option<i64>,
    popularity_score: Option<f64>,
    release_year: Option<i64>,
    runtime_mins: Option<i64>,
    mpaa_rating: Option<String>,
    status: Option<String>,
    original_language: Option<String>,
    production_countries: Option<String>,
    release_date: Option<String>,
    trailer_url: Option<String>,
    parents_guide: Option<String>,
    absolute_season_lengths: Option<String>,
    force_absolute_numbering: Option<bool>,
    imdb_id: Option<String>,
    tmdb_id: Option<i64>,
    tvdb_id: Option<i64>,
    budget: Option<i64>,
    revenue: Option<i64>,
    collection_name: Option<String>,
    franchise_name: Option<String>,
    akas: Option<Vec<String>>,
    keywords: Option<Vec<String>>,
}

fn list_to_json(items: &[String]) -> String {
    match serde_json::to_string(items) {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to serialize series string list: {}", e);
            "[]".to_string()
        }
    }
}

fn json_list_field(src: &Option<Vec<String>>) -> Option<String> {
    src.as_ref().map(|items| list_to_json(items))
}

fn fields_from_input(input: &SeriesInput) -> SeriesFields {
    SeriesFields {
        logo_path: input.logo_path.clone(),
        poster_path: input.poster_path.clone(),
        backdrop_path: input.backdrop_path.clone(),
        hero_path: input.hero_path.clone(),
        fanart_path: input.fanart_path.clone(),
        still_path: input.still_path.clone(),
        title: input
            .title
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string(),
        description: input.description.clone(),
        tagline: input.tagline.clone(),
        overview: input.overview.clone(),
        genres_json: json_list_field(&input.genres),
        directors_json: json_list_field(&input.directors),
        writers_json: json_list_field(&input.writers),
        cast_json: json_list_field(&input.cast_members),
        production_companies_json: json_list_field(&input.production_companies),
        networks_json: json_list_field(&input.networks),
        imdb_rating: input.imdb_rating,
        tmdb_rating: input.tmdb_rating,
        metacritic_rating: input.metacritic_rating,
        vote_count: input.vote_count,
        popularity_score: input.popularity_score,
        release_year: input.release_year,
        runtime_mins: input.runtime_mins,
        mpaa_rating: input.mpaa_rating.clone(),
        status: input.status.clone(),
        original_language: input.original_language.clone(),
        production_countries: input.production_countries.clone(),
        release_date: input.release_date.clone(),
        trailer_url: input.trailer_url.clone(),
        parents_guide: input.parents_guide.clone(),
        absolute_season_lengths: input.absolute_season_lengths.clone(),
        force_absolute_numbering: input.force_absolute_numbering,
        imdb_id: input.imdb_id.clone(),
        tmdb_id: input.tmdb_id,
        tvdb_id: input.tvdb_id,
        budget: input.budget,
        revenue: input.revenue,
        collection_name: input.collection_name.clone(),
        franchise_name: input.franchise_name.clone(),
        akas_json: json_list_field(&input.akas),
        keywords_json: json_list_field(&input.keywords),
    }
}

fn set_string(dst: &mut Option<String>, src: &Option<String>) {
    if let Some(v) = src {
        *dst = Some(v.clone());
    }
}

fn set_copy<T: Copy>(dst: &mut Option<T>, src: Option<T>) {
    if let Some(v) = src {
        *dst = Some(v);
    }
}

fn set_list(dst: &mut Option<String>, src: &Option<Vec<String>>) {
    if let Some(items) = src {
        *dst = Some(list_to_json(items));
    }
}

/// `SeriesService.update`: only non-null input fields overwrite; title only when
/// non-blank after trimming.
fn apply_input(fields: &mut SeriesFields, input: &SeriesInput) {
    if let Some(title) = input.title.as_deref() {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            fields.title = trimmed.to_string();
        }
    }
    set_string(&mut fields.description, &input.description);
    set_string(&mut fields.tagline, &input.tagline);
    set_string(&mut fields.overview, &input.overview);
    set_string(&mut fields.logo_path, &input.logo_path);
    set_string(&mut fields.poster_path, &input.poster_path);
    set_string(&mut fields.backdrop_path, &input.backdrop_path);
    set_string(&mut fields.hero_path, &input.hero_path);
    set_string(&mut fields.fanart_path, &input.fanart_path);
    set_string(&mut fields.still_path, &input.still_path);
    set_list(&mut fields.genres_json, &input.genres);
    set_list(&mut fields.directors_json, &input.directors);
    set_list(&mut fields.writers_json, &input.writers);
    set_list(&mut fields.cast_json, &input.cast_members);
    set_list(
        &mut fields.production_companies_json,
        &input.production_companies,
    );
    set_list(&mut fields.networks_json, &input.networks);
    set_copy(&mut fields.imdb_rating, input.imdb_rating);
    set_copy(&mut fields.tmdb_rating, input.tmdb_rating);
    set_copy(&mut fields.metacritic_rating, input.metacritic_rating);
    set_copy(&mut fields.vote_count, input.vote_count);
    set_copy(&mut fields.popularity_score, input.popularity_score);
    set_copy(&mut fields.release_year, input.release_year);
    set_copy(&mut fields.runtime_mins, input.runtime_mins);
    set_string(&mut fields.mpaa_rating, &input.mpaa_rating);
    set_string(&mut fields.status, &input.status);
    set_string(&mut fields.original_language, &input.original_language);
    set_string(
        &mut fields.production_countries,
        &input.production_countries,
    );
    set_string(&mut fields.release_date, &input.release_date);
    set_string(&mut fields.trailer_url, &input.trailer_url);
    set_string(&mut fields.parents_guide, &input.parents_guide);
    set_string(
        &mut fields.absolute_season_lengths,
        &input.absolute_season_lengths,
    );
    set_copy(
        &mut fields.force_absolute_numbering,
        input.force_absolute_numbering,
    );
    set_string(&mut fields.imdb_id, &input.imdb_id);
    set_copy(&mut fields.tmdb_id, input.tmdb_id);
    set_copy(&mut fields.tvdb_id, input.tvdb_id);
    set_copy(&mut fields.budget, input.budget);
    set_copy(&mut fields.revenue, input.revenue);
    set_string(&mut fields.collection_name, &input.collection_name);
    set_string(&mut fields.franchise_name, &input.franchise_name);
    set_list(&mut fields.akas_json, &input.akas);
    set_list(&mut fields.keywords_json, &input.keywords);
}

/// `GET /api/series?page=0&size=50`
pub async fn list_series(State(state): State<AppState>, Query(q): Query<Q>) -> Response {
    let page = match crate::http::query_int(&q, "page") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let size = match crate::http::query_int(&q, "size") {
        Ok(value) => value.unwrap_or(50),
        Err(resp) => return resp,
    };
    let safe_size = if size > 0 { size } else { 1 };
    let total = match video_repo::count_series(&state.video_db).await {
        Ok(n) => n,
        Err(e) => {
            error!("list_series count failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    let rows = match video_repo::list_series_paginated(&state.video_db, page, safe_size).await {
        Ok(rows) => rows,
        Err(e) => {
            error!("list_series page failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    let total_pages = ((total as f64) / (safe_size as f64)).ceil() as i64;
    ok(json!({
        "series": rows,
        "page": page,
        "size": size,
        "totalItems": total,
        "totalPages": total_pages,
    }))
}

/// `GET /api/series/{id}`
pub async fn get_series(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    crate::video_metadata::ensure_series_text_metadata(&state, id).await;
    match video_repo::find_series(&state.video_db, id).await {
        Ok(Some(series)) => ok(json!(series)),
        Ok(None) => err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            error!("get_series {} failed: {}", id, e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series")
        }
    }
}

/// `GET /api/series/{id}/episodes` — episodes grouped by season number.
pub async fn get_series_episodes(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let series: SeriesRow = match video_repo::find_series(&state.video_db, id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            error!("get_series_episodes {} lookup failed: {}", id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    let episodes = match video_repo::list_episodes_by_series_id(&state.video_db, id, None, 0).await
    {
        Ok(rows) => rows,
        Err(e) => {
            error!("get_series_episodes {} episodes failed: {}", id, e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load series episodes",
            );
        }
    };
    let mut grouped: Map<String, Value> = Map::new();
    for ep in &episodes {
        let Some(season) = ep.season_number else {
            continue;
        };
        let key = season.to_string();
        let entry = grouped
            .entry(key)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = entry {
            list.push(ep.to_json());
        }
    }
    ok(json!({
        "seriesId": series.id,
        "seriesTitle": series.title,
        "seasons": Value::Object(grouped),
    }))
}

/// `POST /api/series` (admin, JSON `Series` body)
pub async fn create_series(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let input: Option<SeriesInput> = match serde_json::from_str::<Option<SeriesInput>>(&body) {
        Ok(v) => v,
        Err(e) => {
            debug!("create_series invalid JSON body: {}", e);
            return err(StatusCode::BAD_REQUEST, "Invalid request body");
        }
    };
    let Some(input) = input else {
        return err(StatusCode::BAD_REQUEST, "Title is required");
    };
    let has_title = input
        .title
        .as_deref()
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false);
    if !has_title {
        return err(StatusCode::BAD_REQUEST, "Title is required");
    }
    let fields = fields_from_input(&input);
    match video_repo::insert_series(&state.video_db, &fields).await {
        Ok(series) => {
            info!("Created series: {} (id={})", series.title, series.id);
            ok(json!(series))
        }
        Err(e) => {
            error!("create_series failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create series")
        }
    }
}

/// `PUT /api/series/{id}` (admin, JSON `Series` body, partial update)
pub async fn update_series(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let input: Option<SeriesInput> = match serde_json::from_str::<Option<SeriesInput>>(&body) {
        Ok(v) => v,
        Err(e) => {
            debug!("update_series {} invalid JSON body: {}", id, e);
            return err(StatusCode::BAD_REQUEST, "Invalid request body");
        }
    };
    let existing: SeriesRow = match video_repo::find_series(&state.video_db, id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            error!("update_series {} lookup failed: {}", id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    let input = input.unwrap_or_default();
    let mut fields = SeriesFields::from_row(&existing);
    apply_input(&mut fields, &input);
    match video_repo::update_series_fields(&state.video_db, id, &fields).await {
        Ok(Some(series)) => {
            info!("Updated series: {} (id={})", series.title, series.id);
            ok(json!(series))
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            error!("update_series {} failed: {}", id, e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update series")
        }
    }
}

/// `DELETE /api/series/{id}` (admin; unlinks episodes, keeps videos)
pub async fn delete_series(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let title = match video_repo::find_series(&state.video_db, id).await {
        Ok(Some(s)) => s.title,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            error!("delete_series {} lookup failed: {}", id, e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load series");
        }
    };
    match video_repo::delete_series_unlink(&state.video_db, id).await {
        Ok(true) => {
            info!("Deleted series: {} (id={}) - episodes unlinked", title, id);
            ok(json!("Series deleted"))
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "Series not found"),
        Err(e) => {
            error!("delete_series {} failed: {}", id, e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to delete series")
        }
    }
}
