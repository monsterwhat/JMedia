//! Collections REST API and collection playback API.
//!
//! Port of `API/Rest/CollectionApi.java` (`/api/collections`),
//! `API/Rest/CollectionPlaybackAPI.java` (`/api/collections/{id}/play`,
//! progress, play-next, add-to-queue) backed by `Services/CollectionService`
//! and `Services/CollectionWatchProgressService`.
//!
//! External-video entries (`externalVideoId`) resolve against `external_video`
//! via `external_video_repo` helpers (CollectionService.addEntryWithExternalVideo);
//! collection playback still only queues/resolves local videos, matching Java.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use jmedia_core::api::ApiResponse;
use jmedia_db::external_video_repo;
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, MediaCollectionRow};
use serde_json::{Value, json};
use tracing::{error, warn};

use crate::AppState;
use crate::http::{err, ok, parse_form_body};
use crate::middleware::AuthContext;

// ---------------------------------------------------------------- helpers

/// Java returns `ApiResponse.error(...)` inside `Response.ok(...)` for these
/// collection play/queue guards: HTTP 200 with `success=false`.
fn api_error_200(message: &str) -> Response {
    Json(ApiResponse::<Value>::error(message)).into_response()
}

fn internal(message: &str) -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, message)
}

async fn active_profile_id(state: &AppState, ctx: &AuthContext) -> Option<i64> {
    settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.id)
}

fn is_owner(collection: &MediaCollectionRow, profile_id: Option<i64>) -> bool {
    collection.profile_id.is_some() && profile_id.is_some() && collection.profile_id == profile_id
}

/// JAX-RS `@FormParam Long` conversion: a present-but-unparsable value
/// answers 404 before the resource method runs.
fn form_i64(form: &HashMap<String, String>, key: &str) -> Result<Option<i64>, Response> {
    match form.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i64>()
            .map(Some)
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

/// JAX-RS `@FormParam int/Integer` conversion (32-bit range).
fn form_i32(form: &HashMap<String, String>, key: &str) -> Result<Option<i64>, Response> {
    match form.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i32>()
            .map(|v| Some(i64::from(v)))
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

/// JAX-RS `@FormParam boolean/Boolean` conversion (`Boolean.valueOf`).
fn form_bool(form: &HashMap<String, String>, key: &str) -> bool {
    form.get(key)
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

// ---------------------------------------------------------------- CollectionApi

/// `GET /api/collections`
pub async fn list_collections(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let profile_id = active_profile_id(&state, &ctx).await;
    match video_repo::list_collections(&state.video_db, profile_id, ctx.is_admin).await {
        Ok(rows) => ok(json!(rows)),
        Err(e) => {
            error!("list_collections failed: {}", e);
            internal("Failed to load collections")
        }
    }
}

/// `GET /api/collections/my`
pub async fn list_my_collections(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let Some(profile_id) = active_profile_id(&state, &ctx).await else {
        return err(StatusCode::UNAUTHORIZED, "No active profile");
    };
    match video_repo::list_collections_for_profile(&state.video_db, profile_id).await {
        Ok(rows) => ok(json!(rows)),
        Err(e) => {
            error!("list_my_collections failed: {}", e);
            internal("Failed to load collections")
        }
    }
}

/// `GET /api/collections/{id}`
pub async fn get_collection(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    let collection = match video_repo::find_collection(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("get_collection {} failed: {}", id, e);
            return internal("Failed to load collection");
        }
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    if collection.profile_id.is_some()
        && !collection.is_public
        && !ctx.is_admin
        && !is_owner(&collection, profile_id)
    {
        return err(StatusCode::NOT_FOUND, "Collection not found");
    }
    ok(json!(collection))
}

/// `POST /api/collections` (form-urlencoded: name, description, isPublic)
pub async fn create_collection(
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
    let form = parse_form_body(&body);
    let name = form
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Name is required");
    }
    let description = form.get("description").cloned();
    let is_public = form_bool(&form, "isPublic");
    let (profile_id, public_flag) = if ctx.is_admin {
        // Admin-created collections are global; Java ignores isPublic here.
        (None, false)
    } else {
        let Some(profile_id) = active_profile_id(&state, &ctx).await else {
            return err(StatusCode::UNAUTHORIZED, "No active profile");
        };
        (Some(profile_id), is_public)
    };
    match video_repo::create_collection(
        &state.video_db,
        &name,
        description.as_deref(),
        profile_id,
        public_flag,
    )
    .await
    {
        Ok(c) => ok(json!(c)),
        Err(e) => {
            error!("create_collection failed: {}", e);
            internal("Failed to create collection")
        }
    }
}

/// `PUT /api/collections/{id}` (form-urlencoded: name, description, coverVideoId)
pub async fn update_collection(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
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
    let cover_video_id = match form_i64(&form, "coverVideoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let collection = match video_repo::find_collection(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("update_collection {} lookup failed: {}", id, e);
            return internal("Failed to load collection");
        }
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    if !ctx.is_admin && !is_owner(&collection, profile_id) {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    if cover_video_id.is_some() && !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Only admins can change cover image");
    }
    let name = form.get("name").cloned();
    let description = form.get("description").cloned();
    match video_repo::update_collection(
        &state.video_db,
        id,
        name.as_deref(),
        description.as_deref(),
        cover_video_id,
    )
    .await
    {
        Ok(Some(updated)) => ok(json!(updated)),
        Ok(None) => err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("update_collection {} failed: {}", id, e);
            internal("Failed to update collection")
        }
    }
}

/// `DELETE /api/collections/{id}`
pub async fn delete_collection(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    let collection = match video_repo::find_collection(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("delete_collection {} lookup failed: {}", id, e);
            return internal("Failed to load collection");
        }
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    if !ctx.is_admin && !is_owner(&collection, profile_id) {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    match video_repo::delete_collection(&state.video_db, id).await {
        Ok(true) => ok(json!("Collection deleted")),
        Ok(false) => err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("delete_collection {} failed: {}", id, e);
            internal("Failed to delete collection")
        }
    }
}

async fn entries_as_dtos(
    state: &AppState,
    profile_id: Option<i64>,
    collection_id: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    let entries = video_repo::list_collection_entries(&state.video_db, collection_id).await?;
    let mut out: Vec<Value> = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut video_id: Option<i64> = None;
        let mut external_video_id: Option<i64> = None;
        let mut title: Option<String> = None;
        let notes = entry.notes.clone();
        let mut watch_progress: Option<f64> = None;
        let mut watched = false;
        let mut imdb_rating: Option<f64> = None;
        let mut tmdb_rating: Option<f64> = None;
        let mut release_year: Option<i64> = None;

        if let Some(vid) = entry.video_id {
            if let Some(video) = video_repo::find_video(&state.video_db, vid).await? {
                video_id = Some(vid);
                title = video.title.clone();
                imdb_rating = Some(video.imdb_rating);
                tmdb_rating = Some(video.tmdb_rating);
                release_year = video.release_year;
                if let Some(pid) = profile_id
                    && let Some(vs) =
                        video_repo::find_video_state(&state.video_db, pid, vid).await?
                {
                    watch_progress = vs.watch_progress;
                    watched = vs.watched.unwrap_or(false);
                }
            }
        } else if let Some(evid) = entry.external_video_id {
            // CollectionEntryDTO: title/watchProgress from the external row,
            // watched = watchProgress != null && watchProgress >= 0.95.
            if let Some(ev) =
                external_video_repo::find_external_video_by_id(&state.video_db, evid).await?
            {
                external_video_id = Some(ev.id);
                title = ev.title.clone();
                watch_progress = ev.watch_progress;
                watched = ev.watch_progress.is_some_and(|p| p >= 0.95);
            }
        } else if let Some(sid) = entry.series_id
            && let Some(series) = video_repo::find_series(&state.video_db, sid).await?
        {
            title = Some(series.title.clone());
            imdb_rating = series.imdb_rating;
            tmdb_rating = series.tmdb_rating;
            release_year = series.release_year;
        }
        out.push(json!({
            "id": entry.id,
            "videoId": video_id,
            "externalVideoId": external_video_id,
            "orderIndex": entry.order_index,
            "title": title,
            "notes": notes,
            "watchProgress": watch_progress,
            "watched": watched,
            "imdbRating": imdb_rating,
            "tmdbRating": tmdb_rating,
            "releaseYear": release_year,
        }));
    }
    Ok(out)
}

/// `GET /api/collections/{id}/entries`
pub async fn get_collection_entries(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    let profile_id = active_profile_id(&state, &ctx).await;
    match entries_as_dtos(&state, profile_id, id).await {
        Ok(dtos) => ok(json!(dtos)),
        Err(e) => {
            error!("get_collection_entries {} failed: {}", id, e);
            internal("Failed to load collection entries")
        }
    }
}

/// `POST /api/collections/{id}/entries`
/// (form-urlencoded: videoId, externalVideoId, seriesId, orderIndex, notes)
pub async fn add_collection_entry(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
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
    let video_id = match form_i64(&form, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let external_video_id = match form_i64(&form, "externalVideoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let series_id = match form_i64(&form, "seriesId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let order_index = match form_i32(&form, "orderIndex") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let collection = match video_repo::find_collection(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("add_collection_entry {} lookup failed: {}", id, e);
            return internal("Failed to load collection");
        }
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    if !ctx.is_admin && !is_owner(&collection, profile_id) {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    let notes = form.get("notes").cloned();
    if video_id.is_none() && external_video_id.is_none() && series_id.is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            "videoId, externalVideoId, or seriesId is required",
        );
    }

    if let Some(vid) = video_id {
        match video_repo::add_collection_entry(
            &state.video_db,
            id,
            Some(vid),
            None,
            None,
            order_index,
            notes.as_deref(),
        )
        .await
        {
            Ok(Some(entry)) => {
                if let Err(e) = video_repo::update_collection_cover_video(&state.video_db, id).await
                {
                    error!("update_collection_cover_video {} failed: {}", id, e);
                }
                ok(json!({ "id": entry.id }))
            }
            Ok(None) => err(StatusCode::NOT_FOUND, "Collection or video not found"),
            Err(e) => {
                error!("add_collection_entry video failed: {}", e);
                internal("Failed to add collection entry")
            }
        }
    } else if let Some(evid) = external_video_id {
        match external_video_repo::add_collection_entry_with_external_video(
            &state.video_db,
            id,
            evid,
            order_index,
            notes.as_deref(),
        )
        .await
        {
            Ok(Some(entry_id)) => ok(json!({ "id": entry_id })),
            Ok(None) => err(
                StatusCode::NOT_FOUND,
                "Collection or external video not found",
            ),
            Err(e) => {
                error!("add_collection_entry external failed: {}", e);
                internal("Failed to add collection entry")
            }
        }
    } else {
        let sid = series_id.unwrap_or_default();
        match video_repo::add_collection_entry(
            &state.video_db,
            id,
            None,
            None,
            Some(sid),
            order_index,
            notes.as_deref(),
        )
        .await
        {
            Ok(Some(entry)) => ok(json!({ "id": entry.id })),
            Ok(None) => err(StatusCode::NOT_FOUND, "Collection or series not found"),
            Err(e) => {
                error!("add_collection_entry series failed: {}", e);
                internal("Failed to add collection entry")
            }
        }
    }
}

/// `PUT /api/collections/entries/{entryId}` (form-urlencoded: orderIndex, notes)
pub async fn update_collection_entry(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(entry_id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    let form = parse_form_body(&body);
    let order_index = match form_i32(&form, "orderIndex") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let entry = match video_repo::find_collection_entry(&state.video_db, entry_id).await {
        Ok(Some(e)) => e,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Entry not found"),
        Err(e) => {
            error!("update_collection_entry {} lookup failed: {}", entry_id, e);
            return internal("Failed to load entry");
        }
    };
    let collection = match entry.collection_id {
        Some(cid) => video_repo::find_collection(&state.video_db, cid)
            .await
            .unwrap_or(None),
        None => None,
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    let owner = collection
        .as_ref()
        .map(|c| is_owner(c, profile_id))
        .unwrap_or(false);
    if !ctx.is_admin && !owner {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    let notes = form.get("notes").cloned();
    match video_repo::update_collection_entry(
        &state.video_db,
        entry_id,
        order_index,
        notes.as_deref(),
    )
    .await
    {
        Ok(Some(e)) => ok(json!({ "id": e.id })),
        Ok(None) => err(StatusCode::NOT_FOUND, "Entry not found"),
        Err(e) => {
            error!("update_collection_entry {} failed: {}", entry_id, e);
            internal("Failed to update entry")
        }
    }
}

/// `DELETE /api/collections/entries/{entryId}`
pub async fn delete_collection_entry(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(entry_id): Path<i64>,
) -> Response {
    let entry = match video_repo::find_collection_entry(&state.video_db, entry_id).await {
        Ok(Some(e)) => e,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Entry not found"),
        Err(e) => {
            error!("delete_collection_entry {} lookup failed: {}", entry_id, e);
            return internal("Failed to load entry");
        }
    };
    let collection = match entry.collection_id {
        Some(cid) => video_repo::find_collection(&state.video_db, cid)
            .await
            .unwrap_or(None),
        None => None,
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    let owner = collection
        .as_ref()
        .map(|c| is_owner(c, profile_id))
        .unwrap_or(false);
    if !ctx.is_admin && !owner {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    match video_repo::remove_collection_entry(&state.video_db, entry_id).await {
        Ok(true) => {
            if let Some(cid) = entry.collection_id
                && let Err(e) =
                    video_repo::update_collection_cover_video(&state.video_db, cid).await
            {
                error!("update_collection_cover_video {} failed: {}", cid, e);
            }
            ok(json!("Entry removed"))
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "Entry not found"),
        Err(e) => {
            error!("delete_collection_entry {} failed: {}", entry_id, e);
            internal("Failed to delete entry")
        }
    }
}

/// `PUT /api/collections/{id}/entries/reorder` (JSON object: `{entryId: order}`)
pub async fn reorder_collection_entries(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let collection = match video_repo::find_collection(&state.video_db, id).await {
        Ok(Some(c)) => c,
        Ok(None) => return err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("reorder_collection_entries {} lookup failed: {}", id, e);
            return internal("Failed to load collection");
        }
    };
    let profile_id = active_profile_id(&state, &ctx).await;
    if !ctx.is_admin && !is_owner(&collection, profile_id) {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    let raw: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let mut orders: Vec<(i64, i64)> = Vec::new();
    if let Some(map) = raw.as_object() {
        for (key, value) in map {
            let Ok(entry_id) = key.trim().parse::<i64>() else {
                warn!("Skipping malformed reorder entry: {}={}", key, value);
                continue;
            };
            let order = value.as_i64().or_else(|| value.as_f64().map(|f| f as i64));
            match order {
                Some(order) => orders.push((entry_id, order)),
                None => warn!("Skipping malformed reorder entry: {}={}", key, value),
            }
        }
    }
    match video_repo::reorder_collection_entries(&state.video_db, id, &orders).await {
        Ok(true) => ok(json!("Reordered")),
        Ok(false) => err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("reorder_collection_entries {} failed: {}", id, e);
            internal("Failed to reorder entries")
        }
    }
}

// ---------------------------------------------------------------- CollectionPlaybackAPI

/// `POST /api/collections/{id}/play` (form-urlencoded: startIndex, default 0)
pub async fn play_collection(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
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
    let requested = match form_i32(&form, "startIndex") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let entries = match video_repo::list_collection_entries(&state.video_db, id).await {
        Ok(rows) => rows,
        Err(e) => {
            error!("play_collection {} entries failed: {}", id, e);
            return internal("Failed to load collection");
        }
    };
    if entries.is_empty() {
        return api_error_200("Collection is empty");
    }
    let video_ids: Vec<i64> = entries.iter().filter_map(|e| e.video_id).collect();
    if video_ids.is_empty() {
        return api_error_200("No videos in collection");
    }
    let start_index = if requested < 0 || requested as usize >= video_ids.len() {
        0
    } else {
        requested as usize
    };
    let Some(profile_id) = active_profile_id(&state, &ctx).await else {
        return api_error_200("No active profile");
    };
    let video_id = video_ids[start_index];
    if let Err(e) = state
        .video_ctrl
        .play_collection(profile_id, id, video_ids.clone(), start_index)
        .await
    {
        error!("play_collection {} controller failed: {}", id, e);
        return internal("Failed to start playback");
    }
    if let Err(e) = video_repo::update_collection_progress(
        &state.video_db,
        profile_id,
        id,
        Some(video_id),
        start_index as i64,
        video_ids.len() as i64,
        start_index as i64,
    )
    .await
    {
        warn!("play_collection {} progress update failed: {}", id, e);
    }
    ok(json!({
        "videoId": video_id,
        "total": video_ids.len(),
        "startIndex": start_index,
    }))
}

/// `POST /api/collections/{id}/progress`
/// (form-urlencoded: videoId, entryIndex, totalEntries, completedEntries)
pub async fn update_collection_progress(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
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
    let video_id = match form_i64(&form, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let entry_index = match form_i32(&form, "entryIndex") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let total_entries = match form_i32(&form, "totalEntries") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let completed_entries = match form_i32(&form, "completedEntries") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    if let Some(profile_id) = active_profile_id(&state, &ctx).await
        && let Err(e) = video_repo::update_collection_progress(
            &state.video_db,
            profile_id,
            id,
            video_id,
            entry_index,
            total_entries,
            completed_entries,
        )
        .await
    {
        error!("update_collection_progress {} failed: {}", id, e);
    }
    ok(json!("Progress updated"))
}

async fn queue_collection_entry(
    state: &AppState,
    ctx: &AuthContext,
    collection_id: i64,
    entry_id: i64,
    play_next: bool,
) -> Response {
    let entries = match video_repo::list_collection_entries(&state.video_db, collection_id).await {
        Ok(rows) => rows,
        Err(e) => {
            error!(
                "queue_collection_entry collection {} entries failed: {}",
                collection_id, e
            );
            return internal("Failed to load collection");
        }
    };
    if entries.is_empty() {
        return api_error_200("Collection is empty");
    }
    let video_id = match video_repo::find_collection_entry(&state.video_db, entry_id).await {
        Ok(Some(e)) => e.video_id,
        Ok(None) => None,
        Err(e) => {
            error!("queue_collection_entry entry {} failed: {}", entry_id, e);
            return internal("Failed to load entry");
        }
    };
    let Some(video_id) = video_id else {
        return api_error_200("Entry not found or not a local video");
    };
    let Some(profile_id) = active_profile_id(state, ctx).await else {
        return api_error_200("No active profile");
    };
    match state
        .video_ctrl
        .add_to_queue(profile_id, vec![video_id], play_next)
        .await
    {
        Ok(()) => ok(json!(if play_next {
            "Added to play next"
        } else {
            "Added to queue"
        })),
        Err(e) => {
            error!("queue_collection_entry controller failed: {}", e);
            internal("Failed to update queue")
        }
    }
}

/// `POST /api/collections/{id}/entries/{entryId}/play-next`
pub async fn play_next_entry(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((collection_id, entry_id)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    queue_collection_entry(&state, &ctx, collection_id, entry_id, true).await
}

/// `POST /api/collections/{id}/entries/{entryId}/add-to-queue`
pub async fn add_entry_to_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((collection_id, entry_id)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::http::require_content_type(&headers, "application/x-www-form-urlencoded")
    {
        return resp;
    }
    queue_collection_entry(&state, &ctx, collection_id, entry_id, false).await
}

/// `GET /api/collections/{id}/progress`
pub async fn get_collection_progress(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Response {
    match video_repo::find_collection(&state.video_db, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "Collection not found"),
        Err(e) => {
            error!("get_collection_progress {} lookup failed: {}", id, e);
            return internal("Failed to load collection");
        }
    }
    let Some(profile_id) = active_profile_id(&state, &ctx).await else {
        return ok(json!({}));
    };
    match video_repo::find_collection_progress(&state.video_db, profile_id, id).await {
        Ok(Some(p)) => ok(json!({
            "lastVideoId": p.last_video_id,
            "lastEntryIndex": p.last_entry_index,
            "totalEntries": p.total_entries,
            "completedEntries": p.completed_entries,
            "progress": p.progress,
        })),
        Ok(None) => ok(json!({})),
        Err(e) => {
            error!("get_collection_progress {} failed: {}", id, e);
            internal("Failed to load collection progress")
        }
    }
}

/// `GET /api/collections/progress/in-progress`
pub async fn get_in_progress_collections(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    let Some(profile_id) = active_profile_id(&state, &ctx).await else {
        return ok(json!([]));
    };
    let rows = match video_repo::list_in_progress_watch_progress(&state.video_db, profile_id).await
    {
        Ok(rows) => rows,
        Err(e) => {
            error!("get_in_progress_collections failed: {}", e);
            return internal("Failed to load collection progress");
        }
    };
    let mut out: Vec<Value> = Vec::with_capacity(rows.len());
    for p in rows {
        let collection: Option<MediaCollectionRow> = match p.collection_id {
            Some(cid) => match video_repo::find_collection(&state.video_db, cid).await {
                Ok(c) => c,
                Err(e) => {
                    warn!(
                        "get_in_progress_collections collection {} lookup failed: {}",
                        cid, e
                    );
                    None
                }
            },
            None => None,
        };
        out.push(json!({
            "id": p.id,
            "profileId": p.profile_id,
            "collection": collection,
            "lastVideoId": p.last_video_id,
            "lastEntryIndex": p.last_entry_index,
            "totalEntries": p.total_entries,
            "completedEntries": p.completed_entries,
            "progress": p.progress,
            "lastUpdated": p.last_updated,
        }));
    }
    ok(json!(out))
}
