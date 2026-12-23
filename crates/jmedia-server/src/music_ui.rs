//! `/api/music/ui/*` HTML fragment endpoints — port of `API/Rest/MusicUiApi.java`.
//!
//! Renders the unchanged Qute templates through `crate::qute::TemplateEngine`.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::extract::{Extension, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use jmedia_core::genre;
use jmedia_db::music_repo::{self, SongListItem, SongRow};
use jmedia_db::playback_repo;
use jmedia_db::repo as settings_repo_db;
use jmedia_db::settings_repo;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::http::{err, raw_json};
use crate::middleware::AuthContext;
use crate::playback_api::active_profile_id;

type Q = HashMap<String, String>;

fn qstr(q: &Q, key: &str, default: &str) -> String {
    q.get(key).cloned().unwrap_or_else(|| default.to_string())
}

macro_rules! qi64 {
    ($q:expr, $key:expr, $default:expr) => {{
        match crate::http::query_int($q, $key) {
            Ok(value) => value.unwrap_or($default),
            Err(resp) => return resp,
        }
    }};
}

fn html(body: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html;charset=UTF-8")],
        body,
    )
        .into_response()
}

fn render_text(state: &AppState, name: &str, ctx: &Value) -> String {
    match state.templates.render(name, ctx) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Template render failed for {}: {}", name, e);
            format!(
                "<div class='notification is-danger'>Template error: {}</div>",
                e.replace('<', "&lt;")
            )
        }
    }
}

fn render_html(state: &AppState, name: &str, ctx: &Value) -> Response {
    html(render_text(state, name, ctx))
}

fn format_duration(seconds: i64) -> String {
    let m = seconds / 60;
    let s = seconds % 60;
    format!("{m}:{s:02}")
}

fn java_url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// `MusicUiApi.getPaginationNumbers`.
fn pagination_numbers(current_page: i64, total_pages: i64) -> Vec<i64> {
    let mut set: BTreeSet<i64> = BTreeSet::new();
    set.insert(1);
    set.insert(total_pages);
    for i in (current_page - 2)..=(current_page + 2) {
        if i > 0 && i <= total_pages {
            set.insert(i);
        }
    }
    let mut result = Vec::new();
    let mut last = 0i64;
    for number in set {
        if last != 0 && number - last > 1 {
            result.push(-1);
        }
        result.push(number);
        last = number;
    }
    result
}

fn song_item_json(item: &SongListItem) -> Value {
    let flac = item
        .path
        .as_deref()
        .map(|p| p.to_lowercase().ends_with(".flac"))
        .unwrap_or(false);
    json!({
        "id": item.id,
        "title": item.title,
        "artist": item.artist,
        "album": item.album,
        "durationSeconds": item.duration_seconds,
        "path": item.path,
        "dateAdded": item.date_added,
        "trackNumber": item.track_number,
        "albumId": item.album_id,
        "flac": flac,
        "isFlac": flac,
    })
}

fn song_row_ui(song: &SongRow) -> Value {
    let mut v = song.to_json();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("isFlac".to_string(), Value::Bool(song.is_flac()));
    }
    v
}

/// `SongService.PaginatedSongs` for playback UI templates.
#[allow(clippy::too_many_arguments)]
async fn songs_page(
    state: &AppState,
    playlist_id: i64,
    page: i64,
    limit: i64,
    search: &str,
    sort_by: &str,
    sort_dir: &str,
    letter: &str,
) -> Result<(Vec<Value>, i64), sqlx::Error> {
    let (items, total) = if playlist_id == 0 {
        music_repo::paginated_songs(
            &state.music_db,
            page,
            limit,
            search,
            sort_by,
            sort_dir,
            letter,
        )
        .await?
    } else {
        music_repo::paginated_playlist_songs(
            &state.music_db,
            playlist_id,
            page,
            limit,
            search,
            sort_by,
            sort_dir,
            letter,
        )
        .await?
    };
    // Java `PlaylistService.findSongsByPlaylist` constructs SongListItem with
    // the 8-arg constructor, leaving `albumId` null (unlike the all-songs
    // `SongService.findAll` projection, which passes `s.albumId`). Mobile rows
    // read `data-album-id`, so preserve that null for playlist queries.
    let is_playlist = playlist_id != 0;
    let mut out: Vec<Value> = items.iter().map(song_item_json).collect();
    if is_playlist {
        for item in &mut out {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("albumId".to_string(), Value::Null);
            }
        }
    }
    Ok((out, total))
}

async fn current_song_ui(state: &AppState, profile_id: i64) -> Value {
    state
        .music
        .get_current_song(profile_id)
        .await
        .unwrap_or(Value::Null)
}

async fn is_playing(state: &AppState, profile_id: i64) -> bool {
    state
        .music
        .get_state(profile_id)
        .await
        .ok()
        .and_then(|v| v.get("playing").and_then(Value::as_bool))
        .unwrap_or(false)
}

async fn visible_playlist(
    state: &AppState,
    profile_id: i64,
    id: i64,
) -> Option<music_repo::PlaylistRow> {
    let profile = settings_repo_db::find_profile_by_id(&state.settings, profile_id)
        .await
        .ok()
        .flatten();
    if let Some(p) = &profile
        && p.hidden_ids().contains(&id)
    {
        return None;
    }
    music_repo::find_playlist(&state.music_db, id)
        .await
        .ok()
        .flatten()
}

/// Playlists visible to a profile rendered as UI JSON (with a `songs.__count` size shim).
async fn playlist_ui_list(state: &AppState, profile_id: i64) -> Vec<Value> {
    let Some(profile) = settings_repo_db::find_profile_by_id(&state.settings, profile_id)
        .await
        .ok()
        .flatten()
    else {
        return Vec::new();
    };
    let rows =
        music_repo::list_playlists_for_profile(&state.music_db, profile.id, &profile.hidden_ids())
            .await
            .unwrap_or_default();
    let mut out = Vec::new();
    for row in rows {
        let count = music_repo::count_playlist_songs(&state.music_db, row.id)
            .await
            .unwrap_or(0);
        let mut v = row.to_json(None);
        if let Some(obj) = v.as_object_mut() {
            obj.insert("songs".to_string(), json!({ "__count": count }));
            obj.insert("songCount".to_string(), json!(count));
        }
        out.push(v);
    }
    out
}

// ---------------------------------------------------------------- queue fragments

async fn queue_fragments_page(
    state: &AppState,
    profile_id: i64,
    page: i64,
    limit: i64,
    search: &str,
) -> Result<Value, String> {
    let data = state
        .music
        .queue_page(profile_id, page, limit, search)
        .await?;
    let songs = data
        .get("songs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = data.get("total").and_then(Value::as_i64).unwrap_or(0);
    let offset = (page - 1) * limit;
    let queue_with_index: Vec<Value> = songs
        .iter()
        .enumerate()
        .map(|(i, song)| {
            let mut v = song.clone();
            if let Some(o) = v.as_object_mut() {
                let flac = o
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|p| p.to_lowercase().ends_with(".flac"))
                    .unwrap_or(false);
                o.insert("flac".to_string(), Value::Bool(flac));
                o.insert("isFlac".to_string(), Value::Bool(flac));
            }
            json!({ "song": v, "index": offset + i as i64 })
        })
        .collect();
    let total_pages = if limit > 0 {
        ((total as f64) / (limit as f64)).ceil() as i64
    } else {
        0
    };
    let current_page = page.min(total_pages).max(1);
    let page_numbers: Vec<i64> = pagination_numbers(current_page, total_pages);
    let has_more = page * limit < total;
    let next_page = page + 1;
    let current_song = current_song_ui(state, profile_id).await;
    let ctx = json!({
        "queue": queue_with_index,
        "currentSong": current_song,
        "profileId": profile_id,
        "offset": offset,
        "limit": limit,
        "totalQueueSize": total,
        "currentPage": current_page,
        "totalPages": total_pages,
        "pageNumbers": page_numbers,
        "search": search,
        "hasMore": has_more,
        "nextPage": next_page,
    });
    let html = render_text(state, "queueFragment", &ctx);
    let mobile_html = render_text(state, "mobileQueueFragment", &ctx);
    Ok(json!({ "html": html, "mobileHtml": mobile_html, "totalQueueSize": total }))
}

/// Full-queue render used by the queue UI action endpoints (`queueAllSongsUi` etc.).
async fn queue_fragments_full(
    state: &AppState,
    profile_id: i64,
    current_page: i64,
) -> Result<Value, String> {
    let total_hint = state
        .music
        .get_state(profile_id)
        .await
        .ok()
        .and_then(|v| v.get("cueSize").and_then(Value::as_i64))
        .unwrap_or(0)
        .max(1);
    let data = state
        .music
        .queue_page(profile_id, 1, total_hint, "")
        .await?;
    let songs = data
        .get("songs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = data.get("total").and_then(Value::as_i64).unwrap_or(0);
    let queue_with_index: Vec<Value> = songs
        .iter()
        .enumerate()
        .map(|(i, song)| {
            let mut v = song.clone();
            if let Some(o) = v.as_object_mut() {
                let flac = o
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|p| p.to_lowercase().ends_with(".flac"))
                    .unwrap_or(false);
                o.insert("flac".to_string(), Value::Bool(flac));
                o.insert("isFlac".to_string(), Value::Bool(flac));
            }
            json!({ "song": v, "index": i })
        })
        .collect();
    let total_pages = ((total as f64) / 50.0).ceil() as i64;
    let mut current_page = current_page.max(1);
    if current_page > total_pages && total_pages > 0 {
        current_page = total_pages;
    }
    let page_numbers: Vec<i64> = pagination_numbers(current_page, total_pages);
    let current_song = current_song_ui(state, profile_id).await;
    let ctx = json!({
        "queue": queue_with_index,
        "currentSong": current_song,
        "profileId": profile_id,
        "offset": 0,
        "limit": 50,
        "totalQueueSize": total,
        "currentPage": current_page,
        "totalPages": total_pages,
        "pageNumbers": page_numbers,
        "search": "",
        "hasMore": false,
        "nextPage": 2,
    });
    let html = render_text(state, "queueFragment", &ctx);
    let mobile_html = render_text(state, "mobileQueueFragment", &ctx);
    Ok(json!({ "html": html, "mobileHtml": mobile_html, "totalQueueSize": total }))
}

/// Shared `queueAPI.queueAllSongs` action for the UI endpoints.
async fn do_queue_all(state: &AppState, ctx: &AuthContext, id: i64) -> Result<i64, Response> {
    let pid = active_profile_id(state, ctx).await?;
    let songs: Vec<SongRow> = if id == 0 {
        music_repo::find_all_songs(&state.music_db)
            .await
            .unwrap_or_default()
    } else {
        let playlist = match visible_playlist(state, pid, id).await {
            Some(p) => p,
            None => return Err(err(StatusCode::NOT_FOUND, "Playlist not found")),
        };
        music_repo::playlist_songs(&state.music_db, playlist.id)
            .await
            .unwrap_or_default()
    };
    if !songs.is_empty() {
        let ids: Vec<i64> = songs.iter().map(|s| s.id).collect();
        state
            .music
            .queue_replace(pid, ids, None)
            .await
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    Ok(pid)
}

/// `POST /api/music/ui/playback/queue-all/{profileId}/{id}`
pub async fn ui_queue_all(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, id)): Path<(i64, i64)>,
) -> Response {
    let pid = match do_queue_all(&state, &ctx, id).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    match queue_fragments_full(&state, pid, 1).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/music/ui/queue/skip-to/{profileId}/{index}`
pub async fn ui_queue_skip_to(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, index)): Path<(i64, i32)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    if let Err(e) = state.music.queue_skip_to(pid, index).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let current_page = (index / 50) + 1;
    match queue_fragments_full(&state, pid, current_page as i64).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/music/ui/queue/remove/{profileId}/{index}`
pub async fn ui_queue_remove(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((_profile_id, index)): Path<(i64, i32)>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    if let Err(e) = state.music.queue_remove_index(pid, index).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let current_page = (index / 50) + 1;
    match queue_fragments_full(&state, pid, current_page as i64).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/music/ui/queue/clear/{profileId}`
pub async fn ui_queue_clear(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    if let Err(e) = state.music.queue_clear(pid).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match queue_fragments_full(&state, pid, 1).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `GET /api/music/ui/queue-fragment/{profileId}` (JSON: html + mobileHtml + totalQueueSize)
pub async fn get_queue_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1).max(1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let search = qstr(&q, "search", "");
    match queue_fragments_page(&state, profile_id, page, limit, &search).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `GET /api/music/ui/mobile-queue-fragment/{profileId}`
pub async fn get_mobile_queue_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1).max(1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let search = qstr(&q, "search", "");
    match queue_fragments_page(&state, profile_id, page, limit, &search).await {
        Ok(v) => {
            let mobile = v
                .get("mobileHtml")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            html(mobile)
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `GET /api/music/ui/mobile-queue-more/{profileId}`
pub async fn get_more_mobile_queue(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 2).max(1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let search = qstr(&q, "search", "");
    let data = match state
        .music
        .queue_page(profile_id, page, limit, &search)
        .await
    {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let songs = data
        .get("songs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = data.get("total").and_then(Value::as_i64).unwrap_or(0);
    if songs.is_empty() {
        return html("<div class='scroll-end'>— end —</div>".to_string());
    }
    let offset = (page - 1) * limit;
    let queue_with_index: Vec<Value> = songs
        .iter()
        .enumerate()
        .map(|(i, song)| {
            let mut v = song.clone();
            if let Some(o) = v.as_object_mut() {
                let flac = o
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|p| p.to_lowercase().ends_with(".flac"))
                    .unwrap_or(false);
                o.insert("flac".to_string(), Value::Bool(flac));
                o.insert("isFlac".to_string(), Value::Bool(flac));
            }
            json!({ "song": v, "index": offset + i as i64 })
        })
        .collect();
    let has_more = page * limit < total;
    let ctx = json!({
        "queue": queue_with_index,
        "profileId": profile_id,
        "offset": offset,
        "limit": limit,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": search,
    });
    render_html(&state, "mobileQueueItemsFragment", &ctx)
}

// ---------------------------------------------------------------- playlists / song table fragments

async fn playlists_fragment_impl(state: AppState, profile_id: i64, mobile: bool) -> Response {
    let playlists = playlist_ui_list(&state, profile_id).await;
    let ctx = json!({ "playlists": playlists, "profileId": profile_id });
    if mobile {
        render_html(&state, "mobilePlaylistFragment", &ctx)
    } else {
        render_html(&state, "playlistFragment", &ctx)
    }
}

/// `GET /api/music/ui/playlists-fragment/{profileId}`
pub async fn playlists_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
) -> Response {
    playlists_fragment_impl(state, profile_id, false).await
}

/// `GET /api/music/ui/mobile-playlists-fragment/{profileId}`
pub async fn mobile_playlists_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
) -> Response {
    playlists_fragment_impl(state, profile_id, true).await
}

/// `GET /api/music/ui/playlist-view/{profileId}/{id}`
pub async fn playlist_view(
    State(state): State<AppState>,
    Path((profile_id, id)): Path<(i64, i64)>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let playlist_id = id;
    let name = if playlist_id == 0 {
        "All Songs".to_string()
    } else {
        match visible_playlist(&state, profile_id, playlist_id).await {
            Some(p) => p.name.unwrap_or_default(),
            None => "Playlist not found".to_string(),
        }
    };
    let (songs, total) = match songs_page(
        &state,
        playlist_id,
        page,
        limit,
        &search,
        &sort_by,
        &sort_dir,
        "",
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("playlist-view query failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load songs");
        }
    };
    let has_more = page * limit < total;
    let next_page = page + 1;
    let current_song = current_song_ui(&state, profile_id).await;
    let is_playing = is_playing(&state, profile_id).await;
    let ctx = json!({
        "playlistId": playlist_id.to_string(),
        "playlistName": name,
        "songs": songs,
        "currentSong": current_song,
        "isPlaying": is_playing,
        "limit": limit,
        "currentPage": page,
        "hasMore": has_more,
        "nextPage": next_page,
        "search": search,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "profileId": profile_id.to_string(),
    });
    render_html(&state, "playlistView", &ctx)
}

/// `GET /api/music/ui/tbody/{profileId}/{id}`
pub async fn get_tbody(
    State(state): State<AppState>,
    Path((profile_id, id)): Path<(i64, i64)>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let letter = qstr(&q, "letter", "");
    let (songs, total) = match songs_page(
        &state, id, page, limit, &search, &sort_by, &sort_dir, &letter,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("tbody failed (profile={}, id={}): {}", profile_id, id, e);
            return html(
                "<tr><td colspan='6' class='has-text-centered py-5'>No songs found.</td></tr>"
                    .to_string(),
            );
        }
    };
    if songs.is_empty() {
        return html(
            "<tr><td colspan='6' class='has-text-centered py-5'>No songs found.</td></tr>"
                .to_string(),
        );
    }
    let has_more = page * limit < total;
    let current_song = current_song_ui(&state, profile_id).await;
    let is_playing = is_playing(&state, profile_id).await;
    let ctx = json!({
        "playlistId": id.to_string(),
        "songs": songs,
        "currentSong": current_song,
        "isPlaying": is_playing,
        "limit": limit,
        "currentPage": page,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": search,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "letter": letter,
        "profileId": profile_id.to_string(),
    });
    render_html(&state, "playlistTableBodyFragment", &ctx)
}

const TBODY_END: &str = "<tr><td colspan='6' class='has-text-centered has-text-grey-light py-3 is-size-7'>— end —</td></tr>";

/// `GET /api/music/ui/tbody-more/{profileId}/{id}`
pub async fn get_more_tbody(
    State(state): State<AppState>,
    Path((profile_id, id)): Path<(i64, i64)>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 2);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let (songs, total) =
        match songs_page(&state, id, page, limit, &search, &sort_by, &sort_dir, "").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "tbody-more failed (profile={}, id={}): {}",
                    profile_id,
                    id,
                    e
                );
                return html(TBODY_END.to_string());
            }
        };
    if songs.is_empty() {
        return html(TBODY_END.to_string());
    }
    let has_more = page * limit < total;
    let current_song = current_song_ui(&state, profile_id).await;
    let is_playing = is_playing(&state, profile_id).await;
    let ctx = json!({
        "playlistId": id.to_string(),
        "songs": songs,
        "currentSong": current_song,
        "isPlaying": is_playing,
        "limit": limit,
        "currentPage": page,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": search,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "profileId": profile_id.to_string(),
    });
    render_html(&state, "playlistTableBodyFragment", &ctx)
}

/// `GET /api/music/ui/mobile-letter-counts/{profileId}` (bare JSON map)
pub async fn get_mobile_letter_counts(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    match music_repo::count_by_initial_letter(&state.music_db).await {
        Ok(pairs) => {
            let mut map = Map::new();
            for (letter, count) in pairs {
                map.insert(letter, json!(count));
            }
            raw_json(Value::Object(map))
        }
        Err(e) => {
            tracing::warn!("mobile-letter-counts failed: {}", e);
            raw_json(json!({}))
        }
    }
}

/// `GET /api/music/ui/mobile-tbody/{profileId}/{id}`
pub async fn get_mobile_tbody(
    State(state): State<AppState>,
    Path((profile_id, id)): Path<(i64, i64)>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let letter = qstr(&q, "letter", "");
    let (songs, total) = match songs_page(
        &state, id, page, limit, &search, &sort_by, &sort_dir, &letter,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(
                "mobile-tbody failed (profile={}, id={}): {}",
                profile_id,
                id,
                e
            );
            return html(String::new());
        }
    };
    let has_more = page * limit < total;
    let current_song = current_song_ui(&state, profile_id).await;
    let is_playing = is_playing(&state, profile_id).await;
    let ctx = json!({
        "playlistId": id.to_string(),
        "songs": songs,
        "currentSong": current_song,
        "isPlaying": is_playing,
        "limit": limit,
        "currentPage": page,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": search,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "letter": letter,
        "profileId": profile_id.to_string(),
    });
    render_html(&state, "mobilePlaylistTableBodyFragment", &ctx)
}

const SCROLL_END: &str = "<div class='scroll-end'>— end —</div>";

/// `GET /api/music/ui/mobile-tbody-more/{profileId}/{id}`
pub async fn get_more_mobile_songs(
    State(state): State<AppState>,
    Path((profile_id, id)): Path<(i64, i64)>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 2);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let letter = qstr(&q, "letter", "");
    let (songs, total) = match songs_page(
        &state, id, page, limit, &search, &sort_by, &sort_dir, &letter,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("mobile-tbody-more failed: {}", e);
            return html(SCROLL_END.to_string());
        }
    };
    if songs.is_empty() {
        return html(SCROLL_END.to_string());
    }
    let has_more = page * limit < total;
    let ctx = json!({
        "playlistId": id.to_string(),
        "songs": songs,
        "limit": limit,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": search,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "letter": letter,
        "profileId": profile_id.to_string(),
        "genre": "",
        "genreEncoded": "",
    });
    render_html(&state, "mobileSongItemsFragment", &ctx)
}

/// `GET /api/music/ui/add-to-playlist-dialog/{profileId}/{songId}`
pub async fn add_to_playlist_dialog(
    State(state): State<AppState>,
    Path((profile_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let mut playlists = playlist_ui_list(&state, profile_id).await;
    for p in &mut playlists {
        let pid = p.get("id").and_then(Value::as_i64).unwrap_or(0);
        let contains = music_repo::playlist_contains_song(&state.music_db, pid, song_id)
            .await
            .unwrap_or(false);
        if let Some(obj) = p.as_object_mut() {
            obj.insert("containsSong".to_string(), Value::Bool(contains));
        }
    }
    let ctx = json!({ "playlists": playlists, "songId": song_id, "profileId": profile_id });
    render_html(&state, "addToPlaylistDialog", &ctx)
}

/// `POST /api/music/ui/search-suggestions/{profileId}` (form field `searchQuery`)
pub async fn search_suggestions(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let query = form.get("searchQuery").cloned().unwrap_or_default();
    if query.trim().is_empty() {
        return html(String::new());
    }
    match music_repo::paginated_songs(&state.music_db, 1, 5, &query, "title", "asc", "").await {
        Ok((items, _)) => {
            let suggestions: Vec<Value> = items.iter().map(song_item_json).collect();
            let ctx = json!({ "suggestions": suggestions, "profileId": profile_id });
            render_html(&state, "searchSuggestionsFragment", &ctx)
        }
        Err(e) => {
            tracing::error!("search-suggestions failed for '{}': {}", query, e);
            html("<div class=\"dropdown-item\">Error fetching suggestions.</div>".to_string())
        }
    }
}

/// `GET /api/music/ui/search-results/{profileId}`
pub async fn search_results(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let search = qstr(&q, "search", "");
    let ctx = json!({ "searchQuery": search, "profileId": profile_id });
    render_html(&state, "searchResultsView", &ctx)
}

/// `GET /api/music/ui/songs-fragment/{profileId}`
pub async fn songs_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let (songs, _total) =
        match songs_page(&state, 0, page, limit, &search, &sort_by, &sort_dir, "").await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("songs-fragment failed: {}", e);
                return html(
                    "<tr><td colspan='6' class='has-text-centered'>No songs found.</td></tr>"
                        .to_string(),
                );
            }
        };
    if songs.is_empty() {
        return html(
            "<tr><td colspan='6' class='has-text-centered'>No songs found.</td></tr>".to_string(),
        );
    }
    let current_song = current_song_ui(&state, profile_id).await;
    let is_playing = is_playing(&state, profile_id).await;
    let ctx = json!({
        "songs": songs,
        "currentSong": current_song,
        "isPlaying": is_playing,
        "limit": limit,
        "search": search,
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "profileId": profile_id,
    });
    render_html(&state, "allSongsFragment", &ctx)
}

// ---------------------------------------------------------------- history fragments

async fn history_with_index(
    state: &AppState,
    profile_id: i64,
    page: i64,
    limit: i64,
    search: &str,
) -> (Vec<Value>, i64) {
    let entries = playback_repo::get_history(&state.music_db, page, limit, profile_id, search)
        .await
        .unwrap_or_default();
    let total = playback_repo::get_history_count(&state.music_db, profile_id, search)
        .await
        .unwrap_or(0);
    let indexed: Vec<Value> = entries
        .into_iter()
        .enumerate()
        .map(|(i, h)| json!({ "history": h, "index": i }))
        .collect();
    (indexed, total)
}

/// `GET /api/music/ui/history-fragment/{profileId}` (JSON: html + totalHistorySize)
pub async fn history_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1).max(1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let search = qstr(&q, "search", "");
    let (history, total) = history_with_index(&state, profile_id, page, limit, &search).await;
    let total_pages = ((total as f64) / (limit as f64)).ceil() as i64;
    let current_page = page.min(total_pages).max(1);
    let page_numbers = pagination_numbers(current_page, total_pages);
    let ctx = json!({
        "history": history,
        "profileId": profile_id,
        "offset": (page - 1) * limit,
        "limit": limit,
        "totalHistorySize": total,
        "currentPage": current_page,
        "totalPages": total_pages,
        "pageNumbers": page_numbers,
        "search": search,
    });
    let html = render_text(&state, "historyFragment", &ctx);
    Json(json!({ "html": html, "totalHistorySize": total })).into_response()
}

/// `GET /api/music/ui/mobile-history-fragment/{profileId}`
pub async fn mobile_history_fragment(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1).max(1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let search = qstr(&q, "search", "");
    let (history, total) = history_with_index(&state, profile_id, page, limit, &search).await;
    let total_pages = ((total as f64) / (limit as f64)).ceil() as i64;
    let current_page = page.min(total_pages).max(1);
    let page_numbers = pagination_numbers(current_page, total_pages);
    let has_more = page * limit < total;
    let ctx = json!({
        "history": history,
        "profileId": profile_id,
        "offset": (page - 1) * limit,
        "limit": limit,
        "totalHistorySize": total,
        "currentPage": current_page,
        "totalPages": total_pages,
        "pageNumbers": page_numbers,
        "search": search,
        "hasMore": has_more,
        "nextPage": page + 1,
    });
    render_html(&state, "mobileHistoryFragment", &ctx)
}

/// `GET /api/music/ui/mobile-history-more/{profileId}`
pub async fn mobile_history_more(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 2).max(1);
    let limit = qi64!(&q, "limit", 20).max(1);
    let search = qstr(&q, "search", "");
    let (history, total) = history_with_index(&state, profile_id, page, limit, &search).await;
    if history.is_empty() {
        return html(SCROLL_END.to_string());
    }
    let has_more = page * limit < total;
    let ctx = json!({
        "history": history,
        "profileId": profile_id,
        "offset": (page - 1) * limit,
        "limit": limit,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": search,
    });
    render_html(&state, "mobileHistoryItemsFragment", &ctx)
}

// ---------------------------------------------------------------- genres / ids

/// `GET /api/music/ui/genres` (bare JSON array)
pub async fn get_distinct_genres(State(state): State<AppState>) -> Response {
    match music_repo::distinct_genre_names(&state.music_db).await {
        Ok(names) => raw_json(names),
        Err(e) => {
            tracing::error!("getDistinctGenres failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load genres")
        }
    }
}

/// `GET /api/music/ui/collection-song-ids/{profileId}?type=genre&value=`
pub async fn collection_song_ids(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let kind = qstr(&q, "type", "");
    let value = qstr(&q, "value", "");
    let mut ids: Vec<i64> = Vec::new();
    if kind.eq_ignore_ascii_case("genre")
        && !value.trim().is_empty()
        && let Some(g) = genre::resolve_all(&value).into_iter().next()
    {
        ids = music_repo::find_song_ids_by_genre_key(&state.music_db, &g.key)
            .await
            .unwrap_or_default();
    }
    let count = ids.len();
    raw_json(json!({ "songIds": ids, "count": count }))
}

/// `GET /api/music/ui/ids/{kind}?name=&artist=`
pub async fn resolve_id(
    State(state): State<AppState>,
    Path(kind): Path<String>,
    Query(q): Query<Q>,
) -> Response {
    let name = qstr(&q, "name", "");
    if name.trim().is_empty() {
        return raw_json(json!({}));
    }
    let id = if kind.eq_ignore_ascii_case("album") {
        let artist = q.get("artist").map(|s| s.trim().to_string());
        music_repo::find_album_id_for_name(&state.music_db, name.trim(), artist.as_deref())
            .await
            .unwrap_or(None)
    } else {
        music_repo::find_artist_id_by_name(&state.music_db, name.trim())
            .await
            .unwrap_or(None)
    };
    match id {
        Some(id) => raw_json(json!({ "id": id })),
        None => raw_json(json!({})),
    }
}

/// `GET /api/music/ui/album/{albumId}/song-ids`
pub async fn album_song_ids(State(state): State<AppState>, Path(album_id): Path<i64>) -> Response {
    match music_repo::find_album(&state.music_db, album_id).await {
        Ok(Some(_)) => {
            let ids = music_repo::find_song_ids_by_album_id(&state.music_db, album_id)
                .await
                .unwrap_or_default();
            let count = ids.len();
            raw_json(json!({ "songIds": ids, "count": count }))
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "Album not found"),
        Err(e) => {
            tracing::error!("album song-ids lookup failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load album")
        }
    }
}

/// `POST /api/music/ui/genres/rebuild` (202 + background genre link rebuild)
pub async fn rebuild_genres(State(state): State<AppState>) -> Response {
    let state_clone = state.clone();
    tokio::spawn(async move {
        crate::music_genre_backfill::rebuild_all(&state_clone.music_db).await;
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "success": true, "message": "Genre rebuild started" })),
    )
        .into_response()
}

// ---------------------------------------------------------------- detail pages

fn similar_songs_for(all: &[SongRow], source: &SongRow, limit: usize) -> Vec<Value> {
    let genre = source.genre.as_deref().unwrap_or("");
    if genre.trim().is_empty() {
        return Vec::new();
    }
    let tokens = crate::http::java_split_whitespace(&genre.to_lowercase());
    let bpm = source.bpm;
    let tolerance = 10i64;
    all.iter()
        .filter(|s| s.id != source.id)
        .filter(|s| s.genre.as_deref().map(|g| !g.is_empty()).unwrap_or(false))
        .filter(|s| {
            let target = s.genre.as_deref().unwrap_or("").to_lowercase();
            tokens.iter().any(|t| target.contains(t.as_str()))
        })
        .filter(|s| {
            if bpm == 0 {
                return true;
            }
            s.bpm > 0 && (s.bpm - bpm).abs() <= tolerance
        })
        .take(limit)
        .map(song_row_ui)
        .collect()
}

/// `GET /api/music/ui/song-detail/{profileId}/{songId}`
pub async fn song_detail(
    State(state): State<AppState>,
    Path((_profile_id, song_id)): Path<(i64, i64)>,
) -> Response {
    let Some(song) = music_repo::find_song(&state.music_db, song_id)
        .await
        .unwrap_or(None)
    else {
        return html("<div class='p-6 has-text-centered'><p>Song not found</p></div>".to_string());
    };
    let all = music_repo::find_all_songs(&state.music_db)
        .await
        .unwrap_or_default();
    let similar = similar_songs_for(&all, &song, 7);
    let ctx = json!({
        "song": song_row_ui(&song),
        "albumArtist": song.album_artist,
        "similarSongs": similar,
    });
    render_html(&state, "songDetailFragment", &ctx)
}

/// Java `String.hashCode` (UTF-16 code units) used for HashMap bucket order.
fn java_string_hash(s: &str) -> u32 {
    let mut h: i32 = 0;
    for unit in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(unit as i32);
    }
    h as u32
}

/// Iteration order of a default Java `HashMap` for keys inserted in the given
/// order: final capacity 16 grown at 0.75 load, buckets ascending, insertion
/// order within a bucket (sufficient for the non-treeified maps built here).
fn java_hashmap_order<'a, T>(entries: &'a [(String, T)]) -> Vec<&'a (String, T)> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut cap = 16usize;
    while entries.len() > cap * 3 / 4 {
        cap *= 2;
    }
    let mut keyed: Vec<(usize, usize, &'a (String, T))> = entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let h = java_string_hash(&entry.0);
            let spread = h ^ (h >> 16);
            let bucket = (spread as usize) & (cap - 1);
            (bucket, i, entry)
        })
        .collect();
    keyed.sort_by_key(|(bucket, i, _)| (*bucket, *i));
    keyed.into_iter().map(|(_, _, entry)| entry).collect()
}

/// `GET /api/music/ui/artist/{profileId}/{artistId}`
pub async fn artist_page(
    State(state): State<AppState>,
    Path((_profile_id, artist_id)): Path<(i64, i64)>,
) -> Response {
    let Some(artist) = music_repo::find_artist(&state.music_db, artist_id)
        .await
        .unwrap_or(None)
    else {
        return html(
            "<div class='p-6 has-text-centered'><p>Artist not found</p></div>".to_string(),
        );
    };
    let artist_name = artist.name;
    let exact = artist_name.to_lowercase();
    let all_songs = music_repo::find_songs_by_artist_name(&state.music_db, &exact)
        .await
        .unwrap_or_default();
    if all_songs.is_empty() {
        return html(format!(
            "<div class='p-6 has-text-centered'><p>No songs found for artist: {}</p></div>",
            artist_name.replace('<', "&lt;")
        ));
    }
    // Unique albums with the lowest-track-number song as representative.
    // Java `Collectors.groupingBy` uses a HashMap; reproduce its iteration order
    // before the stable year sort so same-year albums match the JVM.
    let mut album_order: Vec<String> = Vec::new();
    let mut album_first: HashMap<String, &SongRow> = HashMap::new();
    for song in &all_songs {
        let Some(album) = song.album.as_deref().filter(|a| !a.trim().is_empty()) else {
            continue;
        };
        match album_first.get(album) {
            Some(existing) => {
                if song.track_number < existing.track_number {
                    album_first.insert(album.to_string(), song);
                }
            }
            None => {
                album_order.push(album.to_string());
                album_first.insert(album.to_string(), song);
            }
        }
    }
    let album_entries: Vec<(String, &SongRow)> = album_order
        .into_iter()
        .filter_map(|name| album_first.get(&name).map(|first| (name, *first)))
        .collect();
    let mut albums: Vec<Value> = java_hashmap_order(&album_entries)
        .into_iter()
        .map(|(name, first)| {
            json!({
                "name": name,
                "artwork": if first.has_artwork() { json!(first.id) } else { Value::Null },
                "year": first.release_date.clone().unwrap_or_default(),
            })
        })
        .collect();
    albums.sort_by(|a, b| {
        let ya = a.get("year").and_then(Value::as_str).unwrap_or("");
        let yb = b.get("year").and_then(Value::as_str).unwrap_or("");
        ya.cmp(yb)
    });
    let artist_artwork: Value = all_songs
        .iter()
        .find(|s| s.has_artwork())
        .map(|s| json!(s.id))
        .unwrap_or(Value::Null);

    // Recommended artists: other artists sharing one of this artist's genres.
    let mut artist_genres: HashSet<String> = HashSet::new();
    for s in &all_songs {
        if let Some(g) = s.genre.as_deref().filter(|g| !g.trim().is_empty()) {
            artist_genres.insert(g.to_string());
        }
    }
    let mut recommended: Vec<Value> = Vec::new();
    if !artist_genres.is_empty() {
        let ids: HashSet<i64> = all_songs.iter().map(|s| s.id).collect();
        let all = music_repo::find_all_songs(&state.music_db)
            .await
            .unwrap_or_default();
        let mut score_order: Vec<String> = Vec::new();
        let mut scores: HashMap<String, (Value, i64)> = HashMap::new();
        for song in all.iter().filter(|s| !ids.contains(&s.id)) {
            let Some(genre) = song.genre.as_deref().filter(|g| !g.trim().is_empty()) else {
                continue;
            };
            let song_genre = genre.to_lowercase();
            let matches = artist_genres.iter().any(|g| {
                song_genre.contains(&g.to_lowercase()) || g.to_lowercase().contains(&song_genre)
            });
            if !matches {
                continue;
            }
            let Some(name) = song.artist.as_deref().filter(|a| !a.trim().is_empty()) else {
                continue;
            };
            if let Some(entry) = scores.get_mut(name) {
                entry.1 += 1;
            } else {
                score_order.push(name.to_string());
                scores.insert(
                    name.to_string(),
                    (
                        if song.has_artwork() {
                            json!(song.id)
                        } else {
                            Value::Null
                        },
                        1,
                    ),
                );
            }
        }
        let score_entries: Vec<(String, (Value, i64))> = score_order
            .into_iter()
            .filter_map(|name| scores.get(&name).map(|v| (name, v.clone())))
            .collect();
        let mut list: Vec<(String, Value, i64)> = java_hashmap_order(&score_entries)
            .into_iter()
            .map(|(n, (a, c))| (n.clone(), a.clone(), *c))
            .collect();
        list.sort_by_key(|x| std::cmp::Reverse(x.2));
        list.truncate(7);
        recommended = list
            .into_iter()
            .map(|(name, artwork, count)| json!({ "id": Value::Null, "name": name, "artwork": artwork, "songCount": count }))
            .collect();
    }

    let song_count = all_songs.len();
    let album_count = albums.len();
    let songs: Vec<Value> = all_songs.iter().map(song_row_ui).collect();
    let ctx = json!({
        "artistName": artist_name,
        "artistArtwork": artist_artwork,
        "songs": songs,
        "albums": albums,
        "songCount": song_count,
        "albumCount": album_count,
        "recommendedArtists": recommended,
    });
    render_html(&state, "albumArtistFragment", &ctx)
}

/// `GET /api/music/ui/album/{profileId}/{albumId}`
pub async fn album_page(
    State(state): State<AppState>,
    Path((_profile_id, album_id)): Path<(i64, i64)>,
) -> Response {
    let Some(album) = music_repo::find_album(&state.music_db, album_id)
        .await
        .unwrap_or(None)
    else {
        return html("<div class='p-6 has-text-centered'><p>Album not found</p></div>".to_string());
    };
    let normalized_album = album.name.clone();
    let all_songs = music_repo::find_songs_by_album_by_track(&state.music_db, album_id)
        .await
        .unwrap_or_default();
    if all_songs.is_empty() {
        return html(format!(
            "<div class='p-6 has-text-centered'><p>No songs found for album: {}</p></div>",
            normalized_album.replace('<', "&lt;")
        ));
    }
    let artist_name = all_songs
        .iter()
        .find_map(|s| s.artist.as_deref().filter(|a| !a.trim().is_empty()))
        .unwrap_or("Unknown Artist")
        .to_string();
    let album_artwork: Value = all_songs
        .iter()
        .find(|s| s.has_artwork())
        .map(|s| json!(s.id))
        .unwrap_or(Value::Null);
    let year = all_songs
        .iter()
        .find_map(|s| s.release_date.as_deref().filter(|d| !d.trim().is_empty()))
        .unwrap_or("")
        .to_string();
    let total_seconds: i64 = all_songs.iter().map(|s| s.duration_seconds).sum();
    let total_duration = format_duration(total_seconds);
    let first_song_id: Value = all_songs
        .first()
        .map(|s| json!(s.id))
        .unwrap_or(Value::Null);

    // Recommended artists (port of AlbumAPI's recommendation block).
    let primary_artist = artist_name.clone();
    let primary_lower = primary_artist.to_lowercase();
    let mut other_artist_songs = music_repo::find_songs_other_albums_by_artist(
        &state.music_db,
        &primary_lower,
        &normalized_album.to_lowercase(),
    )
    .await
    .unwrap_or_default();
    let other_songs = music_repo::find_songs_by_other_artists(&state.music_db, &primary_lower)
        .await
        .unwrap_or_default();
    if other_artist_songs.len() < 3 {
        let album_genres: Vec<String> = all_songs
            .iter()
            .filter_map(|s| s.genre.as_deref().filter(|g| !g.trim().is_empty()))
            .map(|g| g.to_lowercase())
            .collect();
        if !album_genres.is_empty() {
            let similar: Vec<SongRow> = other_songs
                .iter()
                .filter(|s| {
                    s.genre
                        .as_deref()
                        .map(|g| !g.trim().is_empty())
                        .unwrap_or(false)
                })
                .filter(|song| {
                    let sg = song.genre.as_deref().unwrap_or("").to_lowercase();
                    album_genres
                        .iter()
                        .any(|g| sg.contains(g.as_str()) || g.contains(sg.as_str()))
                })
                .take(20)
                .cloned()
                .collect();
            other_artist_songs.extend(similar);
        }
    }
    let build_recommended = |songs: &[SongRow]| -> Vec<(String, Value, i64)> {
        let mut order: Vec<String> = Vec::new();
        let mut data: HashMap<String, (i64, Value)> = HashMap::new();
        for song in songs {
            let Some(artist) = song.artist.as_deref().filter(|a| !a.trim().is_empty()) else {
                continue;
            };
            if artist.eq_ignore_ascii_case(&primary_artist) {
                continue;
            }
            if let Some(entry) = data.get_mut(artist) {
                entry.0 += 1;
                if entry.1.is_null() && song.has_artwork() {
                    entry.1 = json!(song.id);
                }
            } else {
                order.push(artist.to_string());
                data.insert(
                    artist.to_string(),
                    (
                        1,
                        if song.has_artwork() {
                            json!(song.id)
                        } else {
                            Value::Null
                        },
                    ),
                );
            }
        }
        let entries: Vec<(String, (i64, Value))> = order
            .into_iter()
            .filter_map(|name| data.get(&name).map(|v| (name, v.clone())))
            .collect();
        let mut list: Vec<(String, Value, i64)> = java_hashmap_order(&entries)
            .into_iter()
            .map(|(n, (c, a))| (n.clone(), a.clone(), *c))
            .collect();
        list.sort_by_key(|x| std::cmp::Reverse(x.2));
        list.truncate(7);
        list
    };
    let recommended_raw = if !other_artist_songs.is_empty() {
        build_recommended(&other_artist_songs)
    } else {
        build_recommended(&other_songs)
    };
    let mut recommended: Vec<Value> = Vec::new();
    for (name, artwork, count) in recommended_raw {
        let artist_id = if name.trim().is_empty() {
            None
        } else {
            music_repo::ensure_artist(&state.music_db, name.trim())
                .await
                .ok()
        };
        recommended
            .push(json!({ "id": artist_id, "name": name, "artwork": artwork, "songCount": count }));
    }
    let album_artist_id: Value = if album.artist.trim().is_empty() {
        Value::Null
    } else {
        match music_repo::ensure_artist(&state.music_db, album.artist.trim()).await {
            Ok(id) => json!(id),
            Err(e) => {
                tracing::warn!("album page: artistIdForName failed: {}", e);
                Value::Null
            }
        }
    };
    let songs: Vec<Value> = all_songs.iter().map(song_row_ui).collect();
    let song_count = all_songs.len();
    let ctx = json!({
        "albumId": album_id,
        "albumName": normalized_album,
        "artistName": artist_name,
        "albumArtistId": album_artist_id,
        "albumArtwork": album_artwork,
        "year": year,
        "songs": songs,
        "songCount": song_count,
        "totalDuration": total_duration,
        "firstSongId": first_song_id,
        "recommendedArtists": recommended,
    });
    render_html(&state, "albumFragment", &ctx)
}

// ---------------------------------------------------------------- mobile album / genre / playlist grids

/// `GET /api/music/ui/mobile-albums/{profileId}`
pub async fn mobile_albums(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "album");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    match music_repo::paginated_albums(&state.music_db, page, limit, &search, &sort_by, &sort_dir)
        .await
    {
        Ok((cards, total)) => {
            let albums: Vec<Value> = cards
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id, "name": c.name, "artist": c.artist, "firstSongId": c.first_song_id,
                        "songCount": c.song_count, "year": c.year(),
                    })
                })
                .collect();
            let has_more = page * limit < total;
            let ctx = json!({
                "albums": albums, "limit": limit, "hasMore": has_more, "nextPage": page + 1,
                "search": search, "sortBy": sort_by, "sortDirection": sort_dir,
                "profileId": profile_id.to_string(),
            });
            render_html(&state, "mobileAlbumGridFragment", &ctx)
        }
        Err(e) => {
            tracing::error!("mobile-albums failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load albums")
        }
    }
}

/// `GET /api/music/ui/mobile-albums-more/{profileId}`
pub async fn mobile_albums_more(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 2);
    let limit = qi64!(&q, "limit", 12);
    let search = qstr(&q, "search", "");
    let sort_by = qstr(&q, "sortBy", "album");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    match music_repo::paginated_albums(&state.music_db, page, limit, &search, &sort_by, &sort_dir)
        .await
    {
        Ok((cards, total)) => {
            if cards.is_empty() {
                return html(SCROLL_END.to_string());
            }
            let albums: Vec<Value> = cards
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id, "name": c.name, "artist": c.artist, "firstSongId": c.first_song_id,
                        "songCount": c.song_count, "year": c.year(),
                    })
                })
                .collect();
            let has_more = page * limit < total;
            let ctx = json!({
                "albums": albums, "limit": limit, "hasMore": has_more, "nextPage": page + 1,
                "search": search, "sortBy": sort_by, "sortDirection": sort_dir,
                "profileId": profile_id.to_string(),
            });
            render_html(&state, "mobileAlbumItemsFragment", &ctx)
        }
        Err(e) => {
            tracing::error!("mobile-albums-more failed: {}", e);
            html(SCROLL_END.to_string())
        }
    }
}

/// `GET /api/music/ui/mobile-genres/{profileId}`
pub async fn mobile_genres(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 20);
    let search = qstr(&q, "search", "");
    match music_repo::paginated_genres(&state.music_db, page, limit, &search).await {
        Ok((rows, total)) => {
            let genres: Vec<Value> = rows.iter().map(|g| g.to_card_json()).collect();
            let has_more = page * limit < total;
            let ctx = json!({
                "genres": genres, "limit": limit, "hasMore": has_more, "nextPage": page + 1,
                "search": search, "profileId": profile_id.to_string(),
            });
            render_html(&state, "mobileGenreGridFragment", &ctx)
        }
        Err(e) => {
            tracing::error!("mobile-genres failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load genres")
        }
    }
}

/// `GET /api/music/ui/mobile-genres-more/{profileId}`
pub async fn mobile_genres_more(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let page = qi64!(&q, "page", 2);
    let limit = qi64!(&q, "limit", 20);
    let search = qstr(&q, "search", "");
    match music_repo::paginated_genres(&state.music_db, page, limit, &search).await {
        Ok((rows, total)) => {
            if rows.is_empty() {
                return html(SCROLL_END.to_string());
            }
            let genres: Vec<Value> = rows.iter().map(|g| g.to_card_json()).collect();
            let has_more = page * limit < total;
            let ctx = json!({
                "genres": genres, "limit": limit, "hasMore": has_more, "nextPage": page + 1,
                "search": search, "profileId": profile_id.to_string(),
            });
            render_html(&state, "mobileGenreItemsFragment", &ctx)
        }
        Err(e) => {
            tracing::error!("mobile-genres-more failed: {}", e);
            html(SCROLL_END.to_string())
        }
    }
}

/// Computed genre-family cards (`SongService.findGenreFamilies`).
async fn genre_families(state: &AppState) -> Vec<Value> {
    let counts = music_repo::get_genre_counts(&state.music_db)
        .await
        .unwrap_or_default();
    let mut family_keys: HashMap<String, Vec<String>> = HashMap::new();
    let mut unmatched: Vec<String> = Vec::new();
    for row in &counts {
        let matches = genre::match_families(&row.genre_key, &row.genre_name);
        if matches.is_empty() {
            if !unmatched.contains(&row.genre_key) {
                unmatched.push(row.genre_key.clone());
            }
            continue;
        }
        for family in matches {
            let entry = family_keys.entry(family.key.to_string()).or_default();
            if !entry.contains(&row.genre_key) {
                entry.push(row.genre_key.clone());
            }
        }
    }
    let mut cards = Vec::new();
    for family in genre::FAMILIES {
        let Some(keys) = family_keys.get(family.key) else {
            continue;
        };
        if keys.is_empty() {
            continue;
        }
        let song_count = music_repo::count_distinct_songs_for_genre_keys(&state.music_db, keys)
            .await
            .unwrap_or(0);
        if song_count == 0 {
            continue;
        }
        cards.push(json!({
            "key": family.key, "name": family.name, "songCount": song_count, "genreCount": keys.len() as i64,
        }));
    }
    if !unmatched.is_empty() {
        let other_songs =
            music_repo::count_distinct_songs_for_genre_keys(&state.music_db, &unmatched)
                .await
                .unwrap_or(0);
        if other_songs > 0 {
            cards.push(json!({
                "key": "other", "name": "Other genres", "songCount": other_songs,
                "genreCount": unmatched.len() as i64,
            }));
        }
    }
    cards
}

/// `GET /api/music/ui/genre-groups/{profileId}`
pub async fn genre_groups(State(state): State<AppState>, Path(profile_id): Path<i64>) -> Response {
    let groups = genre_families(&state).await;
    let ctx = json!({ "groups": groups, "profileId": profile_id.to_string() });
    render_html(&state, "mobileGenreGroupGridFragment", &ctx)
}

async fn render_genre_family_songs(
    state: &AppState,
    profile_id: i64,
    group: &str,
    page: i64,
    limit: i64,
    sort_by: &str,
    sort_dir: &str,
) -> Response {
    let Some(family) = genre::find_family(group) else {
        return html(SCROLL_END.to_string());
    };
    let counts = music_repo::get_genre_counts(&state.music_db)
        .await
        .unwrap_or_default();
    let keys: Vec<String> = counts
        .iter()
        .filter(|c| {
            genre::match_families(&c.genre_key, &c.genre_name)
                .iter()
                .any(|f| f.key == family.key)
        })
        .map(|c| c.genre_key.clone())
        .collect();
    let (items, total) =
        music_repo::songs_by_genre_keys(&state.music_db, &keys, page, limit, sort_by, sort_dir)
            .await
            .unwrap_or_default();
    let songs: Vec<Value> = items.iter().map(song_item_json).collect();
    let has_more = page * limit < total;
    let ctx = json!({
        "songs": songs, "limit": limit, "hasMore": has_more, "nextPage": page + 1,
        "profileId": profile_id.to_string(), "groupEncoded": java_url_encode(group),
    });
    render_html(state, "mobileGenreFamilySongsFragment", &ctx)
}

/// `GET /api/music/ui/genre-family/{profileId}?group=`
pub async fn genre_family(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let group = qstr(&q, "group", "");
    let page = qi64!(&q, "page", 1);
    let limit = qi64!(&q, "limit", 20);
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let not_found = || {
        html("<div class='empty-state-container' style='width:100%;'><i class='pi pi-search-minus empty-state-icon'></i><p class='empty-state-text'>No songs found for this genre group.</p></div>".to_string())
    };
    let Some(family) = genre::find_family(&group) else {
        return not_found();
    };
    let counts = music_repo::get_genre_counts(&state.music_db)
        .await
        .unwrap_or_default();
    let mut subgenres: Vec<Value> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for c in &counts {
        let matches = genre::match_families(&c.genre_key, &c.genre_name)
            .iter()
            .any(|f| f.key == family.key);
        if !matches {
            continue;
        }
        if !keys.contains(&c.genre_key) {
            keys.push(c.genre_key.clone());
        }
        subgenres
            .push(json!({ "name": c.genre_name, "key": c.genre_key, "songCount": c.song_count }));
    }
    if keys.is_empty() {
        return not_found();
    }
    let song_count = music_repo::count_distinct_songs_for_genre_keys(&state.music_db, &keys)
        .await
        .unwrap_or(0);
    let family_json = json!({
        "key": family.key, "name": family.name, "songCount": song_count,
        "genreCount": keys.len() as i64, "subgenres": subgenres,
    });
    let header = render_text(
        &state,
        "mobileGenreFamilyHeaderFragment",
        &json!({ "family": family_json }),
    );
    let songs_resp =
        render_genre_family_songs(&state, profile_id, &group, page, limit, &sort_by, &sort_dir)
            .await;
    let songs_html = body_to_string(songs_resp).await;
    html(format!("{header}{songs_html}"))
}

async fn body_to_string(resp: Response) -> String {
    match axum::body::to_bytes(resp.into_body(), 32 * 1024 * 1024).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
        Err(_) => String::new(),
    }
}

/// `GET /api/music/ui/mobile-genre-group-songs-more/{profileId}?group=`
pub async fn mobile_genre_group_songs_more(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let group = qstr(&q, "group", "");
    let page = qi64!(&q, "page", 2);
    let limit = qi64!(&q, "limit", 20);
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    render_genre_family_songs(&state, profile_id, &group, page, limit, &sort_by, &sort_dir).await
}

async fn genre_songs_impl(state: AppState, profile_id: i64, q: Q, default_page: i64) -> Response {
    let genre = qstr(&q, "genre", "");
    let page = qi64!(&q, "page", default_page);
    let limit = qi64!(&q, "limit", 20);
    let sort_by = qstr(&q, "sortBy", "title");
    let sort_dir = qstr(&q, "sortDirection", "asc");
    let key = genre::key(&genre);
    let (items, total) =
        music_repo::songs_by_genre_key(&state.music_db, &key, page, limit, &sort_by, &sort_dir)
            .await
            .unwrap_or_default();
    if items.is_empty() {
        return html(SCROLL_END.to_string());
    }
    let songs: Vec<Value> = items.iter().map(song_item_json).collect();
    let has_more = page * limit < total;
    let ctx = json!({
        "playlistId": "0",
        "songs": songs,
        "limit": limit,
        "hasMore": has_more,
        "nextPage": page + 1,
        "search": "",
        "sortBy": sort_by,
        "sortDirection": sort_dir,
        "profileId": profile_id.to_string(),
        "genre": genre,
        "genreEncoded": java_url_encode(&genre),
    });
    render_html(&state, "mobileSongItemsFragment", &ctx)
}

/// `GET /api/music/ui/mobile-genre-songs/{profileId}?genre=`
pub async fn mobile_genre_songs(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    genre_songs_impl(state, profile_id, q, 1).await
}

/// `GET /api/music/ui/mobile-genre-songs-more/{profileId}?genre=`
pub async fn mobile_genre_songs_more(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    genre_songs_impl(state, profile_id, q, 2).await
}

async fn mobile_playlists_impl(
    state: AppState,
    profile_id: i64,
    ctx: &AuthContext,
    q: Q,
    default_page: i64,
    more: bool,
) -> Response {
    let page = qi64!(&q, "page", default_page);
    let limit = qi64!(&q, "limit", 20);
    let search = qstr(&q, "search", "");
    let profile = match settings_repo::get_active_profile(&state.settings, ctx.user_id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return html(if more {
                SCROLL_END.to_string()
            } else {
                String::new()
            });
        }
        Err(e) => {
            tracing::error!("mobile-playlists: active profile lookup failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve active profile",
            );
        }
    };
    let (rows, total) =
        music_repo::paginated_playlists(&state.music_db, profile.id, page, limit, &search)
            .await
            .unwrap_or_default();
    let hidden = profile.hidden_ids();
    let filtered: Vec<_> = rows
        .into_iter()
        .filter(|(id, _, _)| !hidden.contains(id))
        .collect();
    if more && filtered.is_empty() {
        return html(SCROLL_END.to_string());
    }
    let mut cards = Vec::new();
    for (id, name, song_count) in filtered {
        let first_song_id = music_repo::playlist_first_song_id(&state.music_db, id)
            .await
            .ok()
            .flatten();
        cards.push(json!({ "id": id, "name": name, "songCount": song_count, "firstSongId": first_song_id }));
    }
    let has_more = page * limit < total;
    let ctx_json = json!({
        "playlists": cards, "limit": limit, "hasMore": has_more, "nextPage": page + 1,
        "search": search, "profileId": profile_id.to_string(),
    });
    render_html(
        &state,
        if more {
            "mobilePlaylistItemsFragment"
        } else {
            "mobilePlaylistGridFragment"
        },
        &ctx_json,
    )
}

/// `GET /api/music/ui/mobile-playlists/{profileId}`
pub async fn mobile_playlists(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    mobile_playlists_impl(state, profile_id, &ctx, q, 1, false).await
}

/// `GET /api/music/ui/mobile-playlists-more/{profileId}`
pub async fn mobile_playlists_more(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    mobile_playlists_impl(state, profile_id, &ctx, q, 2, true).await
}

/// `POST /api/music/ui/queue/move/{profileId}?from=&to=`
pub async fn move_in_queue(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(_profile_id): Path<i64>,
    Query(q): Query<Q>,
) -> Response {
    let pid = match active_profile_id(&state, &ctx).await {
        Ok(pid) => pid,
        Err(resp) => return resp,
    };
    let from = qi64!(&q, "from", 0) as i32;
    let to = qi64!(&q, "to", 0) as i32;
    match state.music.queue_move(pid, from, to).await {
        Ok(()) => html("{\"success\":true}".to_string()),
        Err(e) => html(format!("{{\"success\":false,\"error\":{}}}", json!(e))),
    }
}
