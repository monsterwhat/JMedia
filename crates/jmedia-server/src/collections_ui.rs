//! Server-rendered collection UI fragments.
//!
//! Port of `API/Rest/CollectionUiApi.java`:
//!  - `GET /api/video/ui/collections-fragment`
//!  - `GET /api/video/ui/collections-fragment-more`
//!  - `GET /api/video/ui/collections/{collectionId}/entries-fragment`
//!
//! Backed by `CollectionService` (`findPaginatedCollections`, `countCollections`,
//! `getEntriesFragment`, `organizeActiveVideos`) and the Qute templates
//! `collectionListContent.html`, `collectionItemsFragment.html` and
//! `collectionEntriesContent.html`.

use std::collections::{BTreeMap, HashMap};

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_db::external_video_repo::{self, ExternalVideoRow};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, MediaCollectionRow};
use serde_json::{Map, Value, json};
use tracing::error;

use crate::AppState;
use crate::middleware::AuthContext;

type Q = HashMap<String, String>;

fn html_ok(html: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

macro_rules! qi64 {
    ($q:expr, $key:expr, $default:expr) => {{
        match crate::http::query_int($q, $key) {
            Ok(value) => value.unwrap_or($default),
            Err(resp) => return resp,
        }
    }};
}

async fn active_profile_id(state: &AppState, ctx: &AuthContext) -> Option<i64> {
    settings_repo::get_active_profile(&state.settings, ctx.user_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.id)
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

// ---------------------------------------------------------------- collections list

async fn collections_common(state: &AppState, ctx: &AuthContext, q: &Q, more: bool) -> Response {
    let page = qi64!(q, "page", 1);
    let limit = qi64!(q, "limit", 40);
    let safe_limit = if limit > 0 { limit } else { 1 };
    let profile_id = active_profile_id(state, ctx).await;
    let total_items =
        match video_repo::count_collections(&state.video_db, profile_id, ctx.is_admin).await {
            Ok(n) => n,
            Err(e) => {
                error!("count_collections failed: {}", e);
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
    let total_pages = ((total_items as f64) / (safe_limit as f64)).ceil() as i64;
    let has_more = page < total_pages;
    let next_page = page + 1;
    let collections = match video_repo::list_collections_paginated(
        &state.video_db,
        page,
        safe_limit,
        profile_id,
        ctx.is_admin,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            error!("list_collections_paginated failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let data = json!({
        "collections": collections,
        "totalItems": total_items,
        "limit": limit,
        "nextPage": next_page,
        "hasMore": has_more,
    });
    let (template, context) = if more {
        ("collectionItemsFragment.html", "collections-fragment-more")
    } else {
        ("collectionListContent.html", "collections-fragment")
    };
    render_or_500(state, template, &data, context)
}

/// `GET /api/video/ui/collections-fragment?page=&limit=`
pub async fn collections_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    collections_common(&state, &ctx, &q, false).await
}

/// `GET /api/video/ui/collections-fragment-more?page=&limit=`
pub async fn collections_fragment_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    collections_common(&state, &ctx, &q, true).await
}

// ---------------------------------------------------------------- entries fragment / organize

/// `CollectionService.organizeActiveVideos`: active local and external videos
/// split into movie cards and a
/// series → seasons → episodes picker structure.
async fn organize_active_videos(
    state: &AppState,
    video_entry_map: &HashMap<i64, i64>,
    external_video_entry_map: &HashMap<i64, i64>,
) -> Result<(Value, Value), sqlx::Error> {
    let videos = video_repo::list_active_videos(&state.video_db).await?;
    let external_videos: Vec<ExternalVideoRow> =
        sqlx::query_as("SELECT * FROM external_video ORDER BY id")
            .fetch_all(&state.video_db)
            .await?;
    let mut movies: Vec<Value> = Vec::new();
    let mut series_eps: HashMap<String, Vec<Value>> = HashMap::new();

    for v in videos {
        let mut item = Map::new();
        let title = v.title.clone().unwrap_or_default();
        let series_title = v.series_title.clone().unwrap_or_default();
        let video_type = v.video_type.clone().unwrap_or_default();
        item.insert("id".to_string(), json!(v.id));
        item.insert("title".to_string(), json!(title));
        item.insert("seriesTitle".to_string(), json!(series_title));
        item.insert("type".to_string(), json!(video_type));
        item.insert(
            "seasonNumber".to_string(),
            json!(v.season_number.unwrap_or(0)),
        );
        item.insert(
            "episodeNumber".to_string(),
            json!(v.episode_number.unwrap_or(0)),
        );
        item.insert("releaseYear".to_string(), json!(v.release_year));
        item.insert("mediaType".to_string(), json!("video"));
        let entry_id = video_entry_map.get(&v.id).copied();
        item.insert("inCollection".to_string(), json!(entry_id.is_some()));
        item.insert("entryId".to_string(), json!(entry_id));

        let is_episode = v
            .video_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("episode"))
            .unwrap_or(false);
        let has_series = v
            .series_title
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let value = Value::Object(item);
        if is_episode && has_series {
            series_eps
                .entry(v.series_title.clone().unwrap_or_default())
                .or_default()
                .push(value);
        } else {
            movies.push(value);
        }
    }
    for ev in external_videos {
        let mut item = Map::new();
        let title = ev.title.clone().unwrap_or_default();
        let series_title = ev.series_title.clone().unwrap_or_default();
        let media_type = match ev.entry_type.as_deref() {
            Some("EPISODE") => "episode",
            Some("MOVIE") => "movie",
            _ => "",
        };
        item.insert("id".to_string(), json!(ev.id));
        item.insert("title".to_string(), json!(title));
        item.insert("seriesTitle".to_string(), json!(series_title));
        item.insert("type".to_string(), json!(media_type));
        item.insert(
            "seasonNumber".to_string(),
            json!(ev.season_number.unwrap_or(0)),
        );
        item.insert(
            "episodeNumber".to_string(),
            json!(ev.episode_number.unwrap_or(0)),
        );
        item.insert("releaseYear".to_string(), json!(0));
        item.insert("mediaType".to_string(), json!("external"));
        item.insert("sourceType".to_string(), json!(ev.source_type));
        let entry_id = external_video_entry_map.get(&ev.id).copied();
        item.insert("inCollection".to_string(), json!(entry_id.is_some()));
        item.insert("entryId".to_string(), json!(entry_id));

        let is_episode = ev.entry_type.as_deref() == Some("EPISODE");
        let has_series = ev
            .series_title
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let value = Value::Object(item);
        if is_episode && has_series {
            series_eps
                .entry(ev.series_title.unwrap_or_default())
                .or_default()
                .push(value);
        } else {
            movies.push(value);
        }
    }

    let mut keys: Vec<String> = series_eps.keys().cloned().collect();
    keys.sort_by_key(|k| k.to_lowercase());

    let mut series_list: Vec<Value> = Vec::new();
    for key in keys {
        let Some(mut eps) = series_eps.remove(&key) else {
            continue;
        };
        eps.sort_by_key(|e| {
            let sn = e.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0);
            let en = e.get("episodeNumber").and_then(Value::as_i64).unwrap_or(0);
            (sn, en)
        });
        let mut season_map: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
        for ep in eps {
            let sn = ep.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0);
            season_map.entry(sn).or_default().push(ep);
        }
        let mut seasons: Vec<Value> = Vec::new();
        let mut total_episodes: i64 = 0;
        for (sn, episode_list) in season_map {
            let total = episode_list.len() as i64;
            let thumbnail_id = episode_list
                .first()
                .and_then(|ep| ep.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            seasons.push(json!({
                "seasonNumber": sn,
                "episodes": episode_list,
                "total": total,
                "thumbnailId": thumbnail_id,
            }));
            total_episodes += total;
        }
        let series_thumbnail = seasons
            .first()
            .and_then(|s| s.get("thumbnailId"))
            .cloned()
            .unwrap_or(Value::Null);
        series_list.push(json!({
            "seriesTitle": key,
            "seasons": seasons,
            "total": total_episodes,
            "thumbnailId": series_thumbnail,
        }));
    }

    let movies_value = if movies.is_empty() {
        Value::Null
    } else {
        json!(movies)
    };
    let series_value = if series_list.is_empty() {
        Value::Null
    } else {
        json!(series_list)
    };
    Ok((movies_value, series_value))
}

/// `GET /api/video/ui/collections/{collectionId}/entries-fragment`
pub async fn collection_entries_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(collection_id): Path<i64>,
) -> Response {
    let collection: MediaCollectionRow =
        match video_repo::find_collection(&state.video_db, collection_id).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                return html_ok(
                    "<div class='notification is-danger'>Collection not found</div>".to_string(),
                );
            }
            Err(e) => {
                error!(
                    "collection_entries_fragment {} lookup failed: {}",
                    collection_id, e
                );
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };

    let entry_rows = match video_repo::list_collection_entries(&state.video_db, collection_id).await
    {
        Ok(rows) => rows,
        Err(e) => {
            error!(
                "collection_entries_fragment {} entries failed: {}",
                collection_id, e
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let mut view_entries: Vec<Value> = Vec::with_capacity(entry_rows.len());
    let mut video_entry_map: HashMap<i64, i64> = HashMap::new();
    let mut external_video_entry_map: HashMap<i64, i64> = HashMap::new();
    let mut series_entry_map: HashMap<i64, i64> = HashMap::new();
    let mut first_video_id: Option<i64> = None;

    for entry in entry_rows {
        let video = match entry.video_id {
            Some(vid) => match video_repo::find_video(&state.video_db, vid).await {
                Ok(Some(v)) => Some(v),
                Ok(None) => None,
                Err(e) => {
                    error!("collection_entries_fragment video {} failed: {}", vid, e);
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            },
            None => None,
        };
        let external_video = match entry.external_video_id {
            Some(eid) => {
                match external_video_repo::find_external_video_by_id(&state.video_db, eid).await {
                    Ok(ev) => ev,
                    Err(e) => {
                        error!(
                            "collection_entries_fragment external video {} failed: {}",
                            eid, e
                        );
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                }
            }
            None => None,
        };
        let series = match entry.series_id {
            Some(sid) => match video_repo::find_series(&state.video_db, sid).await {
                Ok(s) => s,
                Err(e) => {
                    error!("collection_entries_fragment series {} failed: {}", sid, e);
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            },
            None => None,
        };
        if let Some(v) = &video {
            video_entry_map.insert(v.id, entry.id);
            if first_video_id.is_none() {
                first_video_id = Some(v.id);
            }
        } else if let Some(ev) = &external_video {
            external_video_entry_map.insert(ev.id, entry.id);
        } else if let Some(s) = &series {
            series_entry_map.insert(s.id, entry.id);
        }
        let video_json = video.as_ref().map(|v| v.to_json()).unwrap_or(Value::Null);
        let external_json = external_video
            .as_ref()
            .map(external_video_repo::external_video_entity_json)
            .unwrap_or(Value::Null);
        view_entries.push(json!({
            "id": entry.id,
            "video": video_json,
            "externalVideo": external_json,
            "series": series,
            "orderIndex": entry.order_index,
            "notes": entry.notes,
        }));
    }

    let hero_image_id = collection.cover_video_id.or(first_video_id);
    let (movies, series_list) =
        match organize_active_videos(&state, &video_entry_map, &external_video_entry_map).await {
            Ok(v) => v,
            Err(e) => {
                error!("organize_active_videos failed: {}", e);
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };

    let series_map_json: Map<String, Value> = series_entry_map
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let video_map_json: Map<String, Value> = video_entry_map
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let external_map_json: Map<String, Value> = external_video_entry_map
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();

    let data = json!({
        "collection": collection,
        "entries": view_entries,
        "movies": movies,
        "seriesList": series_list,
        "seriesEntryMap": Value::Object(series_map_json),
        "externalVideoEntryMap": Value::Object(external_map_json),
        "videoEntryMap": Value::Object(video_map_json),
        "heroImageId": hero_image_id,
        "isAdmin": ctx.is_admin,
    });
    render_or_500(
        &state,
        "collectionEntriesContent.html",
        &data,
        "collection-entries-fragment",
    )
}
