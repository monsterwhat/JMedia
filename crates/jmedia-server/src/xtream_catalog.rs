//! Xtream catalogue endpoints: genres/categories, VOD, series, live channels, EPG
//! (port of the catalogue parts of `API/Rest/XtreamCodesAPI.java`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use jmedia_db::iptv_repo::{self, EpgEntryRow, LiveChannelRow};
use jmedia_db::video_repo::{self, MediaCollectionRow, SeriesRow, VideoRow};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::AppState;
use crate::epg;
use crate::live_groups;
use crate::xtream_common::{
    ALL_CATEGORY_ID, ALL_CATEGORY_NAME, COLLECTION_CATEGORY_BASE, UNCATEGORISED_CATEGORY_ID,
    UNCATEGORISED_CATEGORY_NAME, XtreamCtx, base64_encode, epoch_from_local, genre_id_list,
    hash_id, java_double_string, join_comma, json_string_list, normalize_group_name,
    numeric_category_id_vec, numeric_category_ids, parse_collection_category_id, to_display_genre,
};

fn archive_days(ch: &LiveChannelRow) -> i64 {
    let available = ch
        .catchup_type
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || ch
            .catchup_source
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || ch.catchup_days.is_some_and(|d| d > 0);
    if !available {
        return 0;
    }
    match ch.catchup_days {
        Some(d) if d > 0 => d,
        _ => 7,
    }
}

fn category_json(id: &str, name: &str) -> Value {
    json!({
        "category_id": id,
        "category_name": name,
        "parent_id": 0,
    })
}

fn added_string(value: Option<&str>) -> String {
    match value {
        Some(_) => epoch_from_local(value).to_string(),
        None => "0".to_string(),
    }
}

// ---------------------------------------------------------------- genres

async fn active_genre_rows(state: &AppState) -> Vec<(i64, String)> {
    match sqlx::query_as::<_, (i64, Option<String>)>(
        "SELECT id, name FROM genre WHERE is_active = 1 ORDER BY id",
    )
    .fetch_all(&state.video_db)
    .await
    {
        Ok(rows) => rows
            .into_iter()
            .filter_map(|(id, name)| name.filter(|n| !n.trim().is_empty()).map(|n| (id, n)))
            .collect(),
        Err(e) => {
            warn!("Xtream: active genre query failed: {}", e);
            Vec::new()
        }
    }
}

/// Distinct media genres from Video and Series rows, ordered case-insensitively.
async fn distinct_media_genres(state: &AppState) -> Vec<String> {
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let queries = [
        "SELECT genres_json FROM video WHERE genres_json IS NOT NULL",
        "SELECT genres_json FROM series WHERE genres_json IS NOT NULL",
    ];
    for sql in queries {
        match sqlx::query_as::<_, (Option<String>,)>(sql)
            .fetch_all(&state.video_db)
            .await
        {
            Ok(rows) => {
                for (raw,) in rows {
                    for name in json_string_list(raw.as_deref()) {
                        let stripped = name.trim().to_string();
                        if stripped.is_empty() {
                            continue;
                        }
                        let lower = stripped.to_lowercase();
                        names.entry(lower).or_insert(stripped);
                    }
                }
            }
            Err(e) => {
                debug!("Xtream distinctMediaGenres query failed: {}", e);
            }
        }
    }
    names.into_values().collect()
}

pub async fn genre_id_by_name(state: &AppState) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (id, name) in active_genre_rows(state).await {
        map.insert(name.to_lowercase(), id.to_string());
    }
    let mut idx = 0i64;
    for name in distinct_media_genres(state).await {
        let key = name.to_lowercase();
        if let std::collections::hash_map::Entry::Vacant(slot) = map.entry(key) {
            slot.insert((90_000 + idx).to_string());
            idx += 1;
        }
    }
    map
}

pub async fn genre_id_by_name_reverse(state: &AppState) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (id, name) in active_genre_rows(state).await {
        map.insert(id.to_string(), name);
    }
    let by_name = genre_id_by_name(state).await;
    let mut keys: Vec<&String> = by_name.keys().collect();
    keys.sort();
    for key in keys {
        if let Some(id) = by_name.get(key) {
            map.entry(id.clone())
                .or_insert_with(|| to_display_genre(key));
        }
    }
    map
}

fn build_genre_categories(ids: &HashMap<String, String>) -> Vec<Value> {
    // First lowercase genre name per category id.
    let mut pairs: Vec<(&String, &String)> = ids.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    let mut name_by_id: HashMap<String, String> = HashMap::new();
    for (lower, id) in pairs {
        name_by_id
            .entry(id.clone())
            .or_insert_with(|| lower.clone());
    }
    let mut entries: Vec<(i64, String, String)> = name_by_id
        .into_iter()
        .map(|(id, lower)| {
            let numeric = id.parse::<i64>().unwrap_or(i64::MAX);
            (numeric, id, to_display_genre(&lower))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    entries
        .into_iter()
        .map(|(_, id, display)| category_json(&id, &display))
        .collect()
}

async fn has_uncategorised(state: &AppState, for_series: bool) -> bool {
    let ids = genre_id_by_name(state).await;
    if for_series {
        match video_repo::list_all_series(&state.video_db).await {
            Ok(rows) => rows.iter().any(|s| {
                let genres = json_string_list(s.genres_json.as_deref());
                genre_id_list(&genres, &ids).first().map(String::as_str)
                    == Some(UNCATEGORISED_CATEGORY_ID)
            }),
            Err(e) => {
                debug!("Xtream hasUncategorised series query failed: {}", e);
                false
            }
        }
    } else {
        match video_repo::list_videos_by_type(&state.video_db, "movie").await {
            Ok(rows) => rows.iter().any(|v| {
                let genres = json_string_list(v.genres_json.as_deref());
                genre_id_list(&genres, &ids).first().map(String::as_str)
                    == Some(UNCATEGORISED_CATEGORY_ID)
            }),
            Err(e) => {
                debug!("Xtream hasUncategorised movie query failed: {}", e);
                false
            }
        }
    }
}

async fn used_genre_ids(state: &AppState, for_series: bool) -> HashSet<String> {
    let ids = genre_id_by_name(state).await;
    let mut used: HashSet<String> = HashSet::new();
    if for_series {
        match video_repo::list_all_series(&state.video_db).await {
            Ok(rows) => {
                for s in rows {
                    for g in json_string_list(s.genres_json.as_deref()) {
                        if let Some(id) = ids.get(&g.to_lowercase()) {
                            used.insert(id.clone());
                        }
                    }
                }
            }
            Err(e) => debug!("Xtream usedGenreIds series query failed: {}", e),
        }
    } else {
        match video_repo::list_videos_by_type(&state.video_db, "movie").await {
            Ok(rows) => {
                for v in rows {
                    for g in json_string_list(v.genres_json.as_deref()) {
                        if let Some(id) = ids.get(&g.to_lowercase()) {
                            used.insert(id.clone());
                        }
                    }
                }
            }
            Err(e) => debug!("Xtream usedGenreIds movie query failed: {}", e),
        }
    }
    used
}

pub async fn get_vod_categories(state: &AppState) -> Result<Value, sqlx::Error> {
    let ids = genre_id_by_name(state).await;
    let used = used_genre_ids(state, false).await;
    let mut categories: Vec<Value> = build_genre_categories(&ids)
        .into_iter()
        .filter(|c| {
            c.get("category_id")
                .and_then(Value::as_str)
                .is_some_and(|id| used.contains(id))
        })
        .collect();
    let uncategorised = has_uncategorised(state, false).await;
    if uncategorised {
        categories.push(category_json(
            UNCATEGORISED_CATEGORY_ID,
            UNCATEGORISED_CATEGORY_NAME,
        ));
    }
    if !used.is_empty() || uncategorised {
        categories.insert(0, category_json(ALL_CATEGORY_ID, ALL_CATEGORY_NAME));
    }
    Ok(Value::Array(categories))
}

pub async fn get_series_categories(state: &AppState) -> Result<Value, sqlx::Error> {
    let ids = genre_id_by_name(state).await;
    let used = used_genre_ids(state, true).await;
    let mut categories: Vec<Value> = build_genre_categories(&ids)
        .into_iter()
        .filter(|c| {
            c.get("category_id")
                .and_then(Value::as_str)
                .is_some_and(|id| used.contains(id))
        })
        .collect();
    let uncategorised = has_uncategorised(state, true).await;
    if uncategorised {
        categories.push(category_json(
            UNCATEGORISED_CATEGORY_ID,
            UNCATEGORISED_CATEGORY_NAME,
        ));
    }
    if !used.is_empty() || uncategorised {
        categories.insert(0, category_json(ALL_CATEGORY_ID, ALL_CATEGORY_NAME));
    }
    Ok(Value::Array(categories))
}

// ---------------------------------------------------------------- collections

async fn list_collections_for_xtream(
    state: &AppState,
) -> Result<Vec<MediaCollectionRow>, sqlx::Error> {
    let mut rows = match video_repo::list_collections(&state.video_db, None, true).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(
                "listCollectionsForXtream failed, returning empty list: {}",
                e
            );
            return Ok(Vec::new());
        }
    };
    rows.retain(|c| c.name.as_deref().is_some_and(|n| !n.trim().is_empty()));
    rows.sort_by(|a, b| {
        a.sort_order.cmp(&b.sort_order).then_with(|| {
            a.name
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b.name.as_deref().unwrap_or("").to_lowercase())
        })
    });
    Ok(rows)
}

async fn find_videos_for_collection(
    state: &AppState,
    collection_id: i64,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let Some(_collection) = video_repo::find_collection(&state.video_db, collection_id).await?
    else {
        warn!("getVodStreams: collection={} not found", collection_id);
        return Ok(Vec::new());
    };
    let entries = match video_repo::list_collection_entries(&state.video_db, collection_id).await {
        Ok(entries) => entries,
        Err(e) => {
            warn!(
                "getVodStreams: collection={} entry query failed: {}",
                collection_id, e
            );
            return Ok(Vec::new());
        }
    };
    let mut videos = Vec::new();
    for entry in entries {
        let Some(video_id) = entry.video_id else {
            continue;
        };
        if let Some(video) = video_repo::find_video(&state.video_db, video_id).await?
            && video.video_type.as_deref() == Some("movie")
        {
            videos.push(video);
        }
    }
    Ok(videos)
}

async fn resolve_parent_series(
    state: &AppState,
    video: &VideoRow,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    if let Some(series_id) = video.series_id
        && let Some(series) = video_repo::find_series(&state.video_db, series_id).await?
    {
        return Ok(Some(series));
    }
    if let Some(title) = video
        .series_title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
    {
        return video_repo::find_series_by_title(&state.video_db, title).await;
    }
    Ok(None)
}

async fn find_series_for_collection(
    state: &AppState,
    collection_id: i64,
) -> Result<Vec<SeriesRow>, sqlx::Error> {
    let Some(_collection) = video_repo::find_collection(&state.video_db, collection_id).await?
    else {
        warn!("getSeries: collection={} not found", collection_id);
        return Ok(Vec::new());
    };
    let entries = match video_repo::list_collection_entries(&state.video_db, collection_id).await {
        Ok(entries) => entries,
        Err(e) => {
            warn!(
                "getSeries: collection={} entry query failed: {}",
                collection_id, e
            );
            return Ok(Vec::new());
        }
    };
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out: Vec<SeriesRow> = Vec::new();
    for entry in entries {
        let parent = if let Some(series_id) = entry.series_id {
            video_repo::find_series(&state.video_db, series_id).await?
        } else if let Some(video_id) = entry.video_id {
            match video_repo::find_video(&state.video_db, video_id).await? {
                Some(video) if video.video_type.as_deref() == Some("episode") => {
                    resolve_parent_series(state, &video).await?
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some(series) = parent
            && seen.insert(series.id)
        {
            out.push(series);
        }
    }
    Ok(out)
}

pub async fn vod_collection_ids_by_video(
    state: &AppState,
) -> Result<HashMap<i64, Vec<String>>, sqlx::Error> {
    let mut map: HashMap<i64, Vec<String>> = HashMap::new();
    for collection in list_collections_for_xtream(state).await? {
        let cat_id = (COLLECTION_CATEGORY_BASE + collection.id).to_string();
        for video in find_videos_for_collection(state, collection.id).await? {
            let ids = map.entry(video.id).or_default();
            if !ids.contains(&cat_id) {
                ids.push(cat_id.clone());
            }
        }
    }
    Ok(map)
}

// ---------------------------------------------------------------- VOD

fn effective_movie_rating(v: &VideoRow) -> f64 {
    if v.imdb_rating != 0.0 {
        v.imdb_rating
    } else {
        v.tmdb_rating
    }
}

async fn find_movies_by_genre_name(
    state: &AppState,
    genre_name: &str,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let movies = video_repo::list_videos_by_type(&state.video_db, "movie").await?;
    let mut matches: Vec<VideoRow> = movies
        .iter()
        .filter(|v| {
            json_string_list(v.genres_json.as_deref())
                .iter()
                .any(|g| g.eq_ignore_ascii_case(genre_name))
        })
        .cloned()
        .collect();
    if !matches.is_empty() {
        matches.sort_by(|a, b| b.popularity_score.total_cmp(&a.popularity_score));
        return Ok(matches);
    }
    // Fallback (mirrors the catch path): original insertion order, still filtered.
    let mut fallback = movies;
    fallback.retain(|v| {
        json_string_list(v.genres_json.as_deref())
            .iter()
            .any(|g| g.eq_ignore_ascii_case(genre_name))
    });
    Ok(fallback)
}

pub async fn get_vod_streams(
    state: &AppState,
    ctx: &XtreamCtx,
    cat_id: Option<&str>,
) -> Result<Value, sqlx::Error> {
    let mut videos: Vec<VideoRow>;
    if let Some(collection_id) = parse_collection_category_id(cat_id) {
        videos = find_videos_for_collection(state, collection_id).await?;
        info!(
            "getVodStreams: collection={} returning {} videos",
            collection_id,
            videos.len()
        );
    } else if cat_id == Some(UNCATEGORISED_CATEGORY_ID) {
        let ids = genre_id_by_name(state).await;
        let movies = video_repo::list_videos_by_type(&state.video_db, "movie").await?;
        videos = movies
            .into_iter()
            .filter(|v| {
                let genres = json_string_list(v.genres_json.as_deref());
                genre_id_list(&genres, &ids).first().map(String::as_str)
                    == Some(UNCATEGORISED_CATEGORY_ID)
            })
            .collect();
        videos.sort_by(|a, b| b.popularity_score.total_cmp(&a.popularity_score));
        info!(
            "getVodStreams: uncategorised bucket returning {} videos",
            videos.len()
        );
    } else if let Some(cat) = cat_id.filter(|c| *c != "0" && *c != ALL_CATEGORY_ID) {
        let reverse = genre_id_by_name_reverse(state).await;
        if let Some(genre_name) = reverse.get(cat) {
            videos = find_movies_by_genre_name(state, genre_name).await?;
        } else {
            match cat.trim().parse::<i64>() {
                Ok(genre_id) => {
                    match video_repo::list_movies_by_genre_id_join(&state.video_db, genre_id).await
                    {
                        Ok(rows) => videos = rows,
                        Err(e) => {
                            debug!(
                                "getVodStreams VideoGenre join failed, returning all movies: {}",
                                e
                            );
                            videos =
                                video_repo::list_videos_by_type(&state.video_db, "movie").await?;
                        }
                    }
                }
                Err(e) => {
                    debug!(
                        "getVodStreams: ignoring non-numeric category_id={}: {}",
                        cat, e
                    );
                    videos = video_repo::list_videos_by_type(&state.video_db, "movie").await?;
                }
            }
        }
    } else {
        videos = video_repo::list_videos_by_type(&state.video_db, "movie").await?;
    }

    videos.sort_by(|a, b| {
        let ea = epoch_from_local(a.date_added.as_deref());
        let eb = epoch_from_local(b.date_added.as_deref());
        eb.cmp(&ea).then_with(|| b.id.cmp(&a.id))
    });

    let genre_ids = genre_id_by_name(state).await;
    let mut streams: Vec<Value> = Vec::new();
    for (index, v) in videos.iter().enumerate() {
        let genres = json_string_list(v.genres_json.as_deref());
        let gids = genre_id_list(&genres, &genre_ids);
        let rating = effective_movie_rating(v);
        let rating_str = java_double_string(rating);
        let rating_5based = (rating / 2.0).ceil();
        let vod_ext = v
            .container
            .as_deref()
            .map(|c| c.trim().to_lowercase())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "m3u8".to_string());
        let image = ctx.image_url(v);
        let category_id = gids.first().cloned().unwrap_or_default();
        streams.push(json!({
            "num": (index as i64) + 1,
            "name": v.title,
            "stream_id": v.id,
            "stream_icon": image,
            "movie_image": image,
            "rating": rating_str,
            "rating_5based": rating_5based,
            "added": added_string(v.date_added.as_deref()),
            "category_id": category_id,
            "container_extension": vod_ext,
            "custom_sid": "",
            "direct_source": ctx.xtream_stream_url("movie", v.id, &vod_ext),
            "stream_type": "movie",
            "category_ids": numeric_category_id_vec(&gids),
        }));
    }
    info!("getVodStreams returning {} streams", streams.len());
    Ok(Value::Array(streams))
}

// ---------------------------------------------------------------- series

async fn union_sibling_episodes(
    state: &AppState,
    ser: &SeriesRow,
    eps: Vec<VideoRow>,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let siblings = if let Some(tmdb_id) = ser.tmdb_id {
        video_repo::list_series_by_tmdb_id(&state.video_db, tmdb_id).await
    } else if !ser.title.trim().is_empty() {
        video_repo::list_series_by_title_all(&state.video_db, &ser.title).await
    } else {
        return Ok(eps);
    };
    let siblings = match siblings {
        Ok(s) => s,
        Err(e) => {
            debug!(
                "unionSiblingEpisodes lookup failed for '{}': {}",
                ser.title, e
            );
            return Ok(eps);
        }
    };
    if siblings.len() <= 1 {
        return Ok(eps);
    }
    let mut seen: HashSet<i64> = HashSet::new();
    let mut merged: Vec<VideoRow> = Vec::new();
    for v in &eps {
        if seen.insert(v.id) {
            merged.push(v.clone());
        }
    }
    for sib in &siblings {
        if sib.id == ser.id {
            continue;
        }
        for v in video_repo::list_episodes_by_series_id_xtream(&state.video_db, sib.id).await? {
            if seen.insert(v.id) {
                merged.push(v);
            }
        }
    }
    if merged.len() <= eps.len() {
        return Ok(eps);
    }
    merged.sort_by(|a, b| {
        let sa = a.season_number.unwrap_or(1);
        let sb = b.season_number.unwrap_or(1);
        sa.cmp(&sb).then_with(|| {
            a.episode_number
                .unwrap_or(0)
                .cmp(&b.episode_number.unwrap_or(0))
        })
    });
    info!(
        "findEpisodesForSeries: unioned {} sibling series rows for '{}' -> {} episodes",
        siblings.len(),
        ser.title,
        merged.len()
    );
    Ok(merged)
}

pub async fn find_episodes_for_series(
    state: &AppState,
    ser: &SeriesRow,
) -> Result<Vec<VideoRow>, sqlx::Error> {
    let eps = video_repo::list_episodes_by_series_id_xtream(&state.video_db, ser.id).await?;
    let eps = union_sibling_episodes(state, ser, eps).await?;
    if !eps.is_empty() {
        return Ok(eps);
    }
    if !ser.title.trim().is_empty() {
        let by_title =
            video_repo::list_episodes_by_series_title_xtream(&state.video_db, &ser.title, true)
                .await?;
        if !by_title.is_empty() {
            return Ok(by_title);
        }
    }
    let fallback =
        video_repo::list_episodes_by_series_id_unfiltered(&state.video_db, ser.id).await?;
    if !fallback.is_empty() {
        info!(
            "findEpisodesForSeries: series '{}' resolved {} episodes only via contentType fallback",
            ser.title,
            fallback.len()
        );
        return Ok(fallback);
    }
    if !ser.title.trim().is_empty() {
        let fallback =
            video_repo::list_episodes_by_series_title_xtream(&state.video_db, &ser.title, false)
                .await?;
        if !fallback.is_empty() {
            info!(
                "findEpisodesForSeries: series '{}' resolved {} episodes via title+contentType fallback",
                ser.title,
                fallback.len()
            );
        }
        return Ok(fallback);
    }
    Ok(eps)
}

pub async fn resolve_series(
    state: &AppState,
    series_id: &str,
) -> Result<Option<SeriesRow>, sqlx::Error> {
    if let Ok(numeric_id) = series_id.parse::<i64>()
        && let Some(matched) = video_repo::find_series(&state.video_db, numeric_id).await?
    {
        return Ok(Some(matched));
    }
    for sv in video_repo::list_all_series(&state.video_db).await? {
        if hash_id(&sv.title) == series_id {
            return Ok(Some(sv));
        }
    }
    Ok(None)
}

fn series_dedupe_key(ser: &SeriesRow) -> String {
    if let Some(tmdb_id) = ser.tmdb_id {
        return format!("tmdb:{tmdb_id}");
    }
    let normalized = ser
        .title
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!("title:{normalized}")
}

fn better_series_representative(c: &SeriesRow, best: &SeriesRow) -> bool {
    let c_tmdb = c.tmdb_id.is_some();
    let b_tmdb = best.tmdb_id.is_some();
    if c_tmdb != b_tmdb {
        return c_tmdb;
    }
    let c_poster = c
        .poster_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    let b_poster = best
        .poster_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    if c_poster != b_poster {
        return c_poster;
    }
    c.id < best.id
}

fn pick_series_representative(group: &[SeriesRow]) -> SeriesRow {
    let mut best = &group[0];
    for c in group {
        if better_series_representative(c, best) {
            best = c;
        }
    }
    best.clone()
}

fn merged_series_genres(group: &[SeriesRow]) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    for row in group {
        for g in json_string_list(row.genres_json.as_deref()) {
            if !g.trim().is_empty() && !merged.contains(&g) {
                merged.push(g);
            }
        }
    }
    if merged.is_empty() {
        return json_string_list(group[0].genres_json.as_deref());
    }
    merged
}

pub async fn get_series(
    state: &AppState,
    ctx: &XtreamCtx,
    cat_id: Option<&str>,
) -> Result<Value, sqlx::Error> {
    let mut all_series: Vec<SeriesRow>;
    if let Some(collection_id) = parse_collection_category_id(cat_id) {
        all_series = find_series_for_collection(state, collection_id).await?;
        info!(
            "getSeries: collection={} resolved to {} series",
            collection_id,
            all_series.len()
        );
    } else if cat_id == Some(UNCATEGORISED_CATEGORY_ID) {
        let ids = genre_id_by_name(state).await;
        all_series = video_repo::list_all_series(&state.video_db)
            .await?
            .into_iter()
            .filter(|s| {
                let genres = json_string_list(s.genres_json.as_deref());
                genre_id_list(&genres, &ids).first().map(String::as_str)
                    == Some(UNCATEGORISED_CATEGORY_ID)
            })
            .collect();
        info!(
            "getSeries: uncategorised bucket resolved to {} series",
            all_series.len()
        );
    } else if let Some(cat) = cat_id.filter(|c| !c.trim().is_empty() && *c != ALL_CATEGORY_ID) {
        let reverse = genre_id_by_name_reverse(state).await;
        if let Some(genre_name) = reverse.get(cat) {
            let needle = genre_name.to_lowercase();
            all_series = video_repo::list_all_series(&state.video_db)
                .await?
                .into_iter()
                .filter(|s| {
                    json_string_list(s.genres_json.as_deref())
                        .iter()
                        .any(|g| g.to_lowercase().contains(&needle))
                })
                .collect();
        } else {
            all_series = video_repo::list_all_series(&state.video_db).await?;
        }
    } else {
        all_series = video_repo::list_all_series(&state.video_db).await?;
    }

    all_series.sort_by_key(|s| std::cmp::Reverse(s.id));
    info!(
        "getSeries: found {} series rows from Series entity",
        all_series.len()
    );

    // Group by dedupe key preserving first-seen order.
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<SeriesRow>> = HashMap::new();
    for ser in all_series {
        let key = series_dedupe_key(&ser);
        if !groups.contains_key(&key) {
            group_order.push(key.clone());
        }
        groups.entry(key).or_default().push(ser);
    }

    let genre_ids = genre_id_by_name(state).await;
    let mut series_list: Vec<Value> = Vec::new();
    let mut num = 1i64;
    for key in group_order {
        let group = groups.remove(&key).unwrap_or_default();
        if group.is_empty() {
            continue;
        }
        let ser = pick_series_representative(&group);
        let eps = find_episodes_for_series(state, &ser).await?;
        if eps.is_empty() {
            info!(
                "getSeries: skipping series '{}' (id={}): no resolvable episodes",
                ser.title, ser.id
            );
            continue;
        }
        let series_id = ser.id.to_string();
        let mut cover = XtreamCtx::series_cover(ser.poster_path.as_deref(), "w500");
        let mut cover_big = XtreamCtx::series_cover(ser.poster_path.as_deref(), "w1280");
        if cover.is_none() {
            let poster_url = format!(
                "{}art/series/{}.jpg?username={}&password={}{}",
                ctx.base_uri,
                ser.id,
                ctx.username,
                ctx.password,
                ctx.art_cache_bust()
            );
            cover = Some(poster_url.clone());
            cover_big = Some(poster_url);
        }
        if cover.is_none() {
            let url = eps.first().map(|e| ctx.image_url(e)).unwrap_or_default();
            cover = Some(url.clone());
            cover_big = Some(url);
        }
        let cover = cover.unwrap_or_default();
        let cover_big = cover_big.unwrap_or_default();
        let plot = ser
            .overview
            .as_deref()
            .filter(|o| !o.trim().is_empty())
            .unwrap_or("")
            .to_string();
        let rating = match ser.tmdb_rating {
            Some(r) => java_double_string(r),
            None => "0".to_string(),
        };
        let rating_5based = ser.tmdb_rating.map(|r| (r / 2.0).ceil()).unwrap_or(0.0);
        let last_modified = chrono::Utc::now().timestamp().to_string();
        let series_genres = merged_series_genres(&group);
        let series_genre_ids = genre_id_list(&series_genres, &genre_ids);
        let year = ser.release_date.clone().unwrap_or_default();
        let cast = join_comma(&json_string_list(ser.cast_json.as_deref()));
        let director = join_comma(&json_string_list(ser.directors_json.as_deref()));
        let genre = join_comma(&series_genres);
        let youtube_trailer = ser.trailer_url.clone().unwrap_or_default();
        let mut backdrop_path: Vec<String> = Vec::new();
        if let Some(backdrop) = ser
            .backdrop_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
        {
            if let Some(bd) = XtreamCtx::series_cover(Some(backdrop), "w1280") {
                backdrop_path.push(bd);
            } else {
                backdrop_path.push(format!(
                    "{}art/seriesbackdrop/{}.jpg?username={}&password={}{}",
                    ctx.base_uri,
                    ser.id,
                    ctx.username,
                    ctx.password,
                    ctx.art_cache_bust()
                ));
            }
        }
        let category_id = series_genre_ids.first().cloned().unwrap_or_default();
        let item = json!({
            "num": num,
            "name": ser.title,
            "series_id": series_id,
            "cover": cover,
            "cover_big": cover_big,
            "plot": plot,
            "cast": cast,
            "director": director,
            "genre": genre,
            "releaseDate": ser.release_date,
            "last_modified": last_modified,
            "rating": rating,
            "rating_5based": rating_5based,
            "category_id": category_id,
            "category_ids": numeric_category_id_vec(&series_genre_ids),
            "year": year,
            "backdrop_path": backdrop_path,
            "youtube_trailer": youtube_trailer,
        });
        series_list.push(item);
        num += 1;
    }
    info!("getSeries: returning {} series", series_list.len());
    Ok(Value::Array(series_list))
}

// ---------------------------------------------------------------- live

/// `XtreamCodesAPI.getLiveCategories` cache: 120 s TTL invalidated when
/// `LiveGroupService.categoryGeneration()` changes (import/delete/visibility,
/// not per-channel stream-checker status writes).
const LIVE_CATEGORIES_TTL: Duration = Duration::from_secs(120);
type LiveCategoriesCache = OnceLock<Mutex<Option<(u64, Instant, Vec<Value>)>>>;
static LIVE_CATEGORIES_CACHE: LiveCategoriesCache = OnceLock::new();

pub async fn get_live_categories(state: &AppState) -> Result<Value, sqlx::Error> {
    let generation = live_groups::category_generation();
    {
        let guard = LIVE_CATEGORIES_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_generation, cached_at, cached)) = guard.as_ref()
            && *cached_generation == generation
            && cached_at.elapsed() < LIVE_CATEGORIES_TTL
        {
            return Ok(Value::Array(cached.clone()));
        }
    }
    let playlists = iptv_repo::list_active_playlists(&state.video_db).await?;
    let mut per_playlist: Vec<(String, String)> = Vec::new();
    for playlist in playlists {
        let channels = iptv_repo::find_channels_for_playlist(&state.video_db, playlist.id).await?;
        let any_visible = channels.iter().any(|c| c.is_visible());
        if !any_visible {
            continue;
        }
        let name = match playlist.name.as_deref().filter(|n| !n.trim().is_empty()) {
            Some(n) => n.to_string(),
            None => format!("Playlist {}", playlist.id),
        };
        per_playlist.push((playlist.id.to_string(), name));
    }
    per_playlist.sort_by_key(|(_, name)| name.to_lowercase());
    let mut categories: Vec<Value> = per_playlist
        .iter()
        .map(|(id, name)| category_json(id, name))
        .collect();
    if !categories.is_empty() {
        categories.insert(0, category_json(ALL_CATEGORY_ID, ALL_CATEGORY_NAME));
    }
    {
        let mut guard = LIVE_CATEGORIES_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some((generation, Instant::now(), categories.clone()));
    }
    Ok(Value::Array(categories))
}

async fn filter_live_by_group_id(
    state: &AppState,
    numeric_group_id: &str,
) -> Result<Vec<LiveChannelRow>, sqlx::Error> {
    let all = iptv_repo::find_all_channels(&state.video_db).await?;
    let mut group_keys_set: HashSet<String> = HashSet::new();
    for ch in all.iter().filter(|c| c.is_visible()) {
        for group in ch.all_group_titles() {
            group_keys_set.insert(normalize_group_name(&group));
        }
    }
    let mut group_keys: Vec<String> = group_keys_set.into_iter().collect();
    group_keys.sort();
    let group_ids = live_groups::ids_for(&state.video_db, &group_keys).await;
    let mut matched: Vec<LiveChannelRow> = Vec::new();
    for ch in all {
        if !ch.is_visible() {
            continue;
        }
        for group in ch.all_group_titles() {
            let key = normalize_group_name(&group);
            if group_ids.get(&key).is_some_and(|id| id == numeric_group_id) {
                matched.push(ch);
                break;
            }
        }
    }
    Ok(matched)
}

pub async fn get_live_streams(
    state: &AppState,
    ctx: &XtreamCtx,
    cat_id: Option<&str>,
) -> Result<Value, sqlx::Error> {
    let channels: Vec<LiveChannelRow>;
    let mut effective_category_id = "0".to_string();
    if let Some(cat) = cat_id.filter(|c| *c != "0" && *c != ALL_CATEGORY_ID) {
        if cat.starts_with("g_") {
            effective_category_id = cat.to_string();
            let first = cat.find('_');
            let second = first.and_then(|f| cat[f + 1..].find('_').map(|i| i + f + 1));
            let mut parsed_playlist_id: Option<i64> = None;
            let mut parsed_group_hash: Option<String> = None;
            if let (Some(second_idx), Some(first_idx)) = (second, first)
                && second_idx > 0
                && let Ok(pid) = cat[first_idx + 1..second_idx].parse::<i64>()
            {
                let gh = &cat[second_idx + 1..];
                if !gh.trim().is_empty() {
                    parsed_playlist_id = Some(pid);
                    parsed_group_hash = Some(gh.to_string());
                }
            }
            if let (Some(playlist_id), Some(group_hash)) = (parsed_playlist_id, parsed_group_hash) {
                let playlist_channels =
                    iptv_repo::find_channels_for_playlist(&state.video_db, playlist_id).await?;
                channels = playlist_channels
                    .into_iter()
                    .filter(|ch| {
                        ch.is_visible()
                            && ch
                                .all_group_titles()
                                .iter()
                                .any(|g| hash_id(g) == group_hash)
                    })
                    .collect();
                if let Some(first_ch) = channels.first() {
                    for group in first_ch.all_group_titles() {
                        if hash_id(&group) == group_hash {
                            effective_category_id =
                                live_groups::id_for(&state.video_db, &normalize_group_name(&group))
                                    .await;
                            break;
                        }
                    }
                }
            } else {
                channels = iptv_repo::find_all_channels(&state.video_db).await?;
            }
        } else if let Ok(playlist_id) = cat.parse::<i64>() {
            if iptv_repo::find_playlist(&state.video_db, playlist_id)
                .await?
                .is_some()
            {
                effective_category_id = cat.to_string();
                channels = iptv_repo::find_channels_for_playlist(&state.video_db, playlist_id)
                    .await?
                    .into_iter()
                    .filter(|c| c.is_visible())
                    .collect();
            } else {
                let filtered = filter_live_by_group_id(state, cat).await?;
                if !filtered.is_empty() {
                    effective_category_id = cat.to_string();
                    channels = filtered;
                } else {
                    channels = Vec::new();
                }
            }
        } else {
            channels = iptv_repo::find_all_channels(&state.video_db).await?;
        }
    } else {
        channels = iptv_repo::find_all_channels(&state.video_db).await?;
    }

    let mut streams: Vec<Value> = Vec::new();
    let mut num = 1i64;
    let mut hidden = 0usize;
    for ch in channels {
        if !ch.is_visible() {
            hidden += 1;
            continue;
        }
        let channel_category_id = ch
            .playlist_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "0".to_string());
        let category_id = if effective_category_id == "0" {
            channel_category_id
        } else {
            effective_category_id.clone()
        };
        let catchup_days = archive_days(&ch);
        let logo = ctx.live_channel_logo(&ch);
        streams.push(json!({
            "num": num,
            "name": ch.name,
            "stream_type": if ch.is_radio == Some(true) { "radio_streams" } else { "live" },
            "stream_id": ch.id,
            "stream_icon": logo,
            "epg_channel_id": ch.tvg_id.clone().unwrap_or_default(),
            "added": added_string(ch.created_at.as_deref()),
            "is_adult": "0",
            "category_id": category_id,
            "category_ids": numeric_category_ids(Some(&category_id)),
            "custom_sid": "",
            "tv_archive": if catchup_days > 0 { 1 } else { 0 },
            "direct_source": "",
            "tv_archive_duration": catchup_days,
        }));
        num += 1;
    }
    info!(
        "getLiveStreams: returning {} channels (hid {} confirmed dead)",
        streams.len(),
        hidden
    );
    Ok(Value::Array(streams))
}

pub async fn get_live_stream_info(
    state: &AppState,
    ctx: &XtreamCtx,
    stream_id: i64,
) -> Result<Option<Value>, sqlx::Error> {
    let Some(ch) = iptv_repo::find_channel(&state.video_db, stream_id).await? else {
        return Ok(None);
    };
    let playlist = match ch.playlist_id {
        Some(pid) => iptv_repo::find_playlist(&state.video_db, pid).await?,
        None => None,
    };
    let category_id = playlist
        .as_ref()
        .map(|p| p.id.to_string())
        .unwrap_or_else(|| "0".to_string());
    let category_ids = numeric_category_ids(Some(&category_id));
    let category_name = match &playlist {
        Some(p) => match &p.name {
            Some(n) => Value::from(n.clone()),
            None => Value::Null,
        },
        None => Value::from(""),
    };
    let catchup_days = archive_days(&ch);
    let tv_archive = if catchup_days > 0 { 1 } else { 0 };
    let logo = ctx.live_channel_logo(&ch);
    let epg_channel_id = ch.tvg_id.clone().unwrap_or_default();
    let stream_type = if ch.is_radio == Some(true) {
        "radio_streams"
    } else {
        "live"
    };
    let info = json!({
        "name": ch.name,
        "stream_icon": logo,
        "epg_channel_id": epg_channel_id,
        "category": category_name,
        "tv_archive": tv_archive,
        "tv_archive_duration": catchup_days,
        "direct_source": "",
        "custom_sid": "",
    });
    let channel = json!({
        "num": 1,
        "name": ch.name,
        "stream_type": stream_type,
        "stream_id": ch.id,
        "stream_icon": logo,
        "epg_channel_id": epg_channel_id,
        "category_id": category_id,
        "category_ids": category_ids,
        "tv_archive": tv_archive,
        "tv_archive_duration": catchup_days,
    });
    Ok(Some(json!({ "info": info, "channel": channel })))
}

// ---------------------------------------------------------------- EPG

fn build_epg_response(
    entries: &[EpgEntryRow],
    stream_id: i64,
    set_now_playing: bool,
    has_archive: i64,
) -> Value {
    let now_utc = chrono::Utc::now().naive_utc();
    let mut epg_list: Vec<Value> = Vec::new();
    for entry in entries {
        let start_naive = entry.start_time.as_deref().and_then(epg::parse_stored_time);
        let end_naive = entry.end_time.as_deref().and_then(epg::parse_stored_time);
        let start_fmt = start_naive
            .map(|dt| {
                dt.and_utc()
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        let end_fmt = end_naive
            .map(|dt| {
                dt.and_utc()
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        let start_ts = match entry.start_time {
            Some(_) => start_naive
                .map(|dt| dt.and_utc().timestamp())
                .unwrap_or(0)
                .to_string(),
            None => "0".to_string(),
        };
        let stop_ts = match entry.end_time {
            Some(_) => end_naive
                .map(|dt| dt.and_utc().timestamp())
                .unwrap_or(0)
                .to_string(),
            None => "0".to_string(),
        };
        let now_playing = if set_now_playing {
            match (start_naive, end_naive) {
                (Some(s), Some(e)) if now_utc >= s && now_utc < e => 1,
                _ => 0,
            }
        } else {
            0
        };
        epg_list.push(json!({
            "id": entry.id.to_string(),
            "epg_id": entry.epg_channel_id.clone().unwrap_or_default(),
            "title": base64_encode(entry.title.as_deref()),
            "lang": entry.language.clone().unwrap_or_else(|| "en".to_string()),
            "start": start_fmt,
            "end": end_fmt,
            "description": base64_encode(entry.description.as_deref()),
            "channel_id": entry.epg_channel_id.clone().unwrap_or_default(),
            "stream_id": stream_id.to_string(),
            "start_timestamp": start_ts,
            "stop_timestamp": stop_ts,
            "now_playing": now_playing,
            "has_archive": has_archive,
            "catchup_id": entry.catchup_id.clone().unwrap_or_default(),
        }));
    }
    json!({ "epg_listings": epg_list })
}

pub async fn get_short_epg(
    state: &AppState,
    stream_id: i64,
    epg_limit: Option<i64>,
) -> Result<Option<Value>, sqlx::Error> {
    let Some(ch) = iptv_repo::find_channel(&state.video_db, stream_id).await? else {
        return Ok(None);
    };
    let Some(epg_id) = ch.tvg_id.as_deref().filter(|t| !t.trim().is_empty()) else {
        return Ok(Some(json!({ "epg_listings": [] })));
    };
    let limit = epg_limit.filter(|l| *l > 0).unwrap_or(4);
    let now = chrono::Local::now()
        .naive_local()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let entries =
        iptv_repo::list_epg_current_and_upcoming(&state.video_db, epg_id, &now, limit).await?;
    let has_archive = if archive_days(&ch) > 0 { 1 } else { 0 };
    Ok(Some(build_epg_response(
        &entries,
        stream_id,
        false,
        has_archive,
    )))
}

pub async fn get_full_epg(state: &AppState, stream_id: i64) -> Result<Option<Value>, sqlx::Error> {
    let Some(ch) = iptv_repo::find_channel(&state.video_db, stream_id).await? else {
        return Ok(None);
    };
    let Some(epg_id) = ch.tvg_id.as_deref().filter(|t| !t.trim().is_empty()) else {
        return Ok(Some(json!({ "epg_listings": [] })));
    };
    let entries = iptv_repo::list_epg_by_channel(&state.video_db, epg_id).await?;
    let has_archive = if archive_days(&ch) > 0 { 1 } else { 0 };
    Ok(Some(build_epg_response(
        &entries,
        stream_id,
        true,
        has_archive,
    )))
}
