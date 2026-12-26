//! Playback fragment + optimized home carousels — the second batch of
//! `API/Rest/VideoUiApi.java`:
//!  - `GET /api/video/ui/playback-fragment` (`?videoId=&collectionId=&cinema=&profileId=`)
//!  - `GET /api/video/ui/optimized-carousels`
//!
//! Ports `VideoService.getPlaybackData` / `buildInfoSection`,
//! `VideoUiApi.getCarouselData` and the hand-built carousel HTML helpers.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_core::hls::is_transcode_needed_for_web;
use jmedia_db::external_video_repo::{self, ExternalVideoRow};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, CollectionProgressRow, VideoRow, VideoStateRow};
use serde_json::{Value, json};
use tracing::{error, warn};

use crate::AppState;
use crate::middleware::AuthContext;

type Q = HashMap<String, String>;

/// `@CacheResult(cacheName = "optimized-carousels-cache")` with a 30 s
/// expire-after-write from Java `application.properties`.
static OPTIMIZED_CAROUSELS_CACHE: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
const OPTIMIZED_CAROUSELS_TTL: Duration = Duration::from_secs(30);

/// `VideoUiApi.enrichmentTriggered`: one async IntroDB probe per episode per
/// process lifetime (the Java set is never cleared).
static INTRO_ENRICHMENT_TRIGGERED: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();

fn mark_intro_enrichment_triggered(video_id: i64) -> bool {
    let mut guard = INTRO_ENRICHMENT_TRIGGERED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.insert(video_id)
}

fn spawn_on_demand_intro_enrichment(state: &AppState, video_id: i64) {
    let state_cl = state.clone();
    tokio::spawn(async move {
        match video_repo::find_video(&state_cl.video_db, video_id).await {
            Ok(Some(mut video)) => {
                let is_episode = video
                    .video_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("episode"));
                if is_episode
                    && crate::video_metadata::video_needs_intro_data(&video)
                    && let Err(e) =
                        crate::video_metadata::enrich_video_with_intro_data(&state_cl, &mut video)
                            .await
                {
                    warn!(
                        "On-demand IntroDB enrichment failed for video {}: {}",
                        video_id, e
                    );
                }
            }
            Ok(None) => {}
            Err(e) => warn!(
                "On-demand IntroDB lookup failed for video {}: {}",
                video_id, e
            ),
        }
    });
}

fn html_ok(html: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

fn escape_html_p(t: &str) -> String {
    t.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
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
    video_repo::list_states_for_profile(&state.video_db, pid)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|s| (s.video_id.unwrap_or(0), s))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_list_field(raw: Option<&str>) -> Vec<Value> {
    match raw {
        Some(s) if !s.trim().is_empty() => {
            serde_json::from_str::<Vec<Value>>(s).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

fn json_list_value(raw: Option<&str>) -> Value {
    Value::Array(parse_list_field(raw))
}

#[allow(clippy::too_many_arguments)]
async fn build_playback_fragment(
    state: &AppState,
    ctx: &AuthContext,
    video_id: i64,
    collection_id: Option<i64>,
    cinema: bool,
    profile_param: Option<i64>,
    hls_streaming: bool,
    user_agent: Option<&str>,
) -> Result<Option<String>, String> {
    let Ok(Some(item)) = video_repo::find_video(&state.video_db, video_id).await else {
        return Ok(None);
    };
    let effective_profile = match profile_param {
        Some(pid) => Some(pid),
        None => active_profile_id(state, ctx).await,
    };

    // Audio auto-selection (only when no saved preference / default exists).
    let mut item_json = item.to_json();
    let audio_tracks = video_repo::list_audio_tracks(&state.video_db, item.id)
        .await
        .unwrap_or_default();
    if let Value::Object(map) = &mut item_json
        && item.default_audio_track_id.is_none()
    {
        let pref = item
            .preferred_audio_language
            .as_deref()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or("eng");
        if let Some(best) =
            crate::audio_preferences::select_best_audio_track(&audio_tracks, Some(pref))
        {
            map.insert("defaultAudioTrackId".to_string(), json!(best.id));
            if let Some(lang) = best.language_code.as_deref() {
                map.insert("preferredAudioLanguage".to_string(), json!(lang));
            }
        }
    }

    let duration_seconds = item.duration / 1000;
    let resume_time = match effective_profile {
        Some(pid) => video_repo::get_resume_time(&state.video_db, pid, item.id, duration_seconds)
            .await
            .unwrap_or(0.0),
        None => 0.0,
    };

    let is_episode = item
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false);
    // On-demand IntroDB enrichment: async, fire-and-forget, never blocks the
    // fragment response (Java dedupes with a process-lifetime set).
    if is_episode
        && crate::video_metadata::video_needs_intro_data(&item)
        && mark_intro_enrichment_triggered(video_id)
    {
        spawn_on_demand_intro_enrichment(state, video_id);
    }
    let mut next_episode_id: Option<i64> = None;
    let mut prev_episode_id: Option<i64> = None;
    if is_episode
        && let Some(series_title) = item
            .series_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        let season = item.season_number;
        let ep_num = item.episode_number.unwrap_or(0);
        let mut next = video_repo::find_next_episode_same_season(
            &state.video_db,
            series_title,
            season,
            ep_num,
        )
        .await
        .unwrap_or(None);
        if next.is_none()
            && let Some(sn) = season
        {
            next = video_repo::find_next_episode_next_season(&state.video_db, series_title, sn)
                .await
                .unwrap_or(None);
        }
        next_episode_id = next.map(|v| v.id);
        let mut prev = video_repo::find_prev_episode_same_season(
            &state.video_db,
            series_title,
            season,
            ep_num,
        )
        .await
        .unwrap_or(None);
        if prev.is_none()
            && let Some(sn) = season
        {
            prev = video_repo::find_prev_episode_prev_season(&state.video_db, series_title, sn)
                .await
                .unwrap_or(None);
        }
        prev_episode_id = prev.map(|v| v.id);
    }

    let is_mkv = item
        .path
        .as_deref()
        .map(|p| p.to_lowercase().ends_with(".mkv"))
        .unwrap_or(false);
    let needs_transcoding =
        is_mkv || is_transcode_needed_for_web(item.video_codec.as_deref(), user_agent, false);

    let settings = settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok();
    let auto_skip_intro = settings
        .as_ref()
        .and_then(|s| s.auto_skip_intro)
        .unwrap_or(false);
    let auto_skip_recap = settings
        .as_ref()
        .and_then(|s| s.auto_skip_recap)
        .unwrap_or(false);
    let auto_skip_outro = settings
        .as_ref()
        .and_then(|s| s.auto_skip_outro)
        .unwrap_or(false);

    // Carousel items.
    let mut carousel_items: Vec<Value> = Vec::new();
    let mut current_index: i64 = 0;
    let mut carousel_title = String::new();
    let mut collection_name: Option<String> = None;
    if let Some(cid) = collection_id {
        if let Ok(Some(name)) = video_repo::find_collection_name(&state.video_db, cid).await {
            collection_name = Some(name.clone());
            carousel_title = name;
            let entries = match video_repo::list_collection_entry_ids(&state.video_db, cid).await {
                Ok(rows) => rows,
                Err(e) => {
                    error!(
                        "playback fragment: collection {} entries failed: {}",
                        cid, e
                    );
                    Vec::new()
                }
            };
            for (idx, (entry_id, video_ref, external_ref)) in (0_i64..).zip(entries) {
                if let Some(vid) = video_ref {
                    match video_repo::find_video(&state.video_db, vid).await {
                        Ok(Some(v)) => {
                            let is_current = v.id == video_id;
                            if is_current {
                                current_index = idx;
                            }
                            carousel_items.push(json!({
                                "id": v.id,
                                "title": v.title.clone().unwrap_or_default(),
                                "seriesTitle": v.series_title.clone().unwrap_or_default(),
                                "seasonNumber": v.season_number.unwrap_or(0),
                                "episodeNumber": v.episode_number.unwrap_or(0),
                                "type": v.video_type.clone().unwrap_or_default(),
                                "mediaType": "video",
                                "thumbnailPath": v.thumbnail_path,
                                "isCurrent": is_current,
                                "entryId": entry_id,
                                "collectionId": cid,
                            }));
                        }
                        Ok(None) => {
                            warn!(
                                "playback fragment: collection {} entry {} video {} missing",
                                cid, entry_id, vid
                            );
                            carousel_items.push(json!({
                                "entryId": entry_id,
                                "collectionId": cid,
                            }));
                        }
                        Err(e) => {
                            error!(
                                "playback fragment: collection {} entry {} video {} lookup failed: {}",
                                cid, entry_id, vid, e
                            );
                            carousel_items.push(json!({
                                "entryId": entry_id,
                                "collectionId": cid,
                            }));
                        }
                    }
                } else if let Some(evid) = external_ref {
                    match external_video_repo::find_external_video_by_id(&state.video_db, evid)
                        .await
                    {
                        Ok(Some(ev)) => {
                            let ext_type = if ev.entry_type.as_deref() == Some("EPISODE") {
                                "Episode"
                            } else {
                                ""
                            };
                            carousel_items.push(json!({
                                "id": ev.id,
                                "title": ev.title.clone().unwrap_or_default(),
                                "seriesTitle": ev.series_title.clone().unwrap_or_default(),
                                "seasonNumber": ev.season_number.unwrap_or(0),
                                "episodeNumber": ev.episode_number.unwrap_or(0),
                                "type": ext_type,
                                "mediaType": "external",
                                "thumbnailPath": Value::Null,
                                "isCurrent": false,
                                "entryId": entry_id,
                                "collectionId": cid,
                            }));
                        }
                        Ok(None) => {
                            warn!(
                                "playback fragment: collection {} entry {} external video {} missing",
                                cid, entry_id, evid
                            );
                            carousel_items.push(json!({
                                "entryId": entry_id,
                                "collectionId": cid,
                            }));
                        }
                        Err(e) => {
                            error!(
                                "playback fragment: collection {} entry {} external video {} lookup failed: {}",
                                cid, entry_id, evid, e
                            );
                            carousel_items.push(json!({
                                "entryId": entry_id,
                                "collectionId": cid,
                            }));
                        }
                    }
                } else {
                    // Series entries (or dangling rows) still occupy an index and
                    // carry entryId/collectionId, matching Java's carousel loop.
                    carousel_items.push(json!({
                        "entryId": entry_id,
                        "collectionId": cid,
                    }));
                }
            }
        }
    } else if is_episode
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
        for (idx, ep) in episodes.iter().enumerate() {
            let is_current = ep.id == video_id;
            if is_current {
                current_index = idx as i64;
            }
            carousel_items.push(json!({
                "id": ep.id,
                "title": ep.title.clone().unwrap_or_default(),
                "seriesTitle": ep.series_title.clone().unwrap_or_default(),
                "seasonNumber": ep.season_number.unwrap_or(0),
                "episodeNumber": ep.episode_number.unwrap_or(0),
                "type": ep.video_type.clone().unwrap_or_default(),
                "mediaType": "video",
                "thumbnailPath": ep.thumbnail_path,
                "isCurrent": is_current,
                "entryId": Value::Null,
                "collectionId": Value::Null,
            }));
        }
    } else {
        carousel_title = "Recommended".to_string();
        let trending = video_repo::list_trending_videos(&state.video_db, 20)
            .await
            .unwrap_or_default();
        for (idx, v) in trending.iter().enumerate() {
            let is_current = v.id == video_id;
            if is_current {
                current_index = idx as i64;
            }
            carousel_items.push(json!({
                "id": v.id,
                "title": v.title.clone().unwrap_or_default(),
                "seriesTitle": v.series_title.clone().unwrap_or_default(),
                "seasonNumber": v.season_number.unwrap_or(0),
                "episodeNumber": v.episode_number.unwrap_or(0),
                "type": v.video_type.clone().unwrap_or_default(),
                "mediaType": "video",
                "thumbnailPath": v.thumbnail_path,
                "isCurrent": is_current,
                "entryId": Value::Null,
                "collectionId": Value::Null,
            }));
        }
    }
    let has_carousel = !carousel_items.is_empty();

    // Info section (series-level fields for episodes, item fields otherwise).
    let series = if is_episode {
        if let Some(sid) = item.series_id {
            video_repo::find_series(&state.video_db, sid)
                .await
                .ok()
                .flatten()
        } else if let Some(title) = item.series_title.as_deref() {
            video_repo::find_series_by_title_case_insensitive(&state.video_db, title)
                .await
                .ok()
                .flatten()
        } else {
            None
        }
    } else {
        None
    };
    let s = series.as_ref();
    let series_list_or_item = |s_raw: Option<&str>, item_raw: Option<&str>| -> Value {
        let sl = parse_list_field(s_raw);
        if !sl.is_empty() {
            Value::Array(sl)
        } else {
            Value::Array(parse_list_field(item_raw))
        }
    };
    let overview = s
        .and_then(|s| s.overview.as_deref())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            item.overview
                .clone()
                .or_else(|| item.description.clone())
                .unwrap_or_default()
        });
    let tagline = s
        .and_then(|s| s.tagline.as_deref())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| item.tagline.clone().unwrap_or_default());
    let mpaa = s
        .and_then(|s| s.mpaa_rating.clone())
        .or_else(|| item.mpaa_rating.clone())
        .unwrap_or_default();
    // Java's Video.imdbRating/tmdbRating fields default to 0.0 (boxed but
    // non-null), so an unrated title serializes 0.0 rather than null.
    let imdb_rating = s.and_then(|s| s.imdb_rating).or(Some(item.imdb_rating));
    let tmdb_rating = s.and_then(|s| s.tmdb_rating).or(Some(item.tmdb_rating));
    let metacritic = s
        .and_then(|s| s.metacritic_rating)
        .or(item.metacritic_rating);
    let original_language = s
        .and_then(|s| s.original_language.clone())
        .or_else(|| item.original_language.clone())
        .unwrap_or_default();
    let status = s
        .and_then(|s| s.status.clone())
        .or_else(|| item.status.clone())
        .unwrap_or_default();
    let info_section = json!({
        "infoType": if is_episode { "episode" } else { "movie" },
        "title": item.title.clone().unwrap_or_default(),
        "seriesTitle": item.series_title.clone().unwrap_or_default(),
        "seasonNumber": item.season_number.unwrap_or(0),
        "episodeNumber": item.episode_number.unwrap_or(0),
        "episodeTitle": item.episode_title.clone().unwrap_or_default(),
        "releaseYear": item.release_year,
        "runtimeMins": item.runtime_mins,
        "mpaaRating": mpaa,
        "overview": overview,
        "tagline": tagline,
        "genres": series_list_or_item(s.and_then(|s| s.genres_json.as_deref()), item.genres_json.as_deref()),
        "imdbRating": imdb_rating,
        "tmdbRating": tmdb_rating,
        "metacriticRating": metacritic,
        "cast": series_list_or_item(s.and_then(|s| s.cast_json.as_deref()), item.cast_json.as_deref()),
        "directors": series_list_or_item(s.and_then(|s| s.directors_json.as_deref()), item.directors_json.as_deref()),
        "writers": series_list_or_item(s.and_then(|s| s.writers_json.as_deref()), item.writers_json.as_deref()),
        "productionCompanies": json_list_value(item.production_companies_json.as_deref()),
        "awards": item.awards.clone().unwrap_or_default(),
        "budget": item.budget,
        "revenue": item.revenue,
        "originalLanguage": original_language,
        "productionCountries": item.production_countries.clone().unwrap_or_default(),
        "releaseDate": item.release_date.clone().unwrap_or_default(),
        "trailerUrl": item.trailer_url.clone().unwrap_or_default(),
        "parentsGuide": item.parents_guide.clone().unwrap_or_default(),
        "collectionName": item.collection_name.clone().unwrap_or_default(),
        "franchiseName": item.franchise_name.clone().unwrap_or_default(),
        "resolution": item.resolution.clone().unwrap_or_default(),
        "displayResolution": item.display_resolution.clone().unwrap_or_default(),
        "videoCodec": item.video_codec.clone().unwrap_or_default(),
        "audioChannels": item.audio_channels,
        "status": status,
        "networks": series_list_or_item(s.and_then(|s| s.networks_json.as_deref()), item.networks_json.as_deref()),
    });

    let template = if cinema {
        "playbackFragmentCinema.html"
    } else {
        "playbackFragment.html"
    };
    let data = json!({
        "item": item_json,
        "resumeTime": resume_time,
        "needsTranscoding": needs_transcoding,
        "needsConversion": false,
        "conversionJobId": Value::Null,
        "conversionStatus": Value::Null,
        "nextEpisodeId": next_episode_id.map(|v| json!(v)).unwrap_or(Value::Null),
        "prevEpisodeId": prev_episode_id.map(|v| json!(v)).unwrap_or(Value::Null),
        "autoSkipIntro": auto_skip_intro,
        "autoSkipRecap": auto_skip_recap,
        "autoSkipOutro": auto_skip_outro,
        "hlsStreaming": hls_streaming,
        "carouselItems": carousel_items,
        "currentCarouselIndex": current_index,
        "carouselTitle": carousel_title,
        "hasCarousel": has_carousel,
        "collectionId": collection_id.map(|v| json!(v)).unwrap_or(Value::Null),
        "collectionName": collection_name.unwrap_or_default(),
        "infoSection": info_section,
    });
    state.templates.render(template, &data).map(Some)
}

/// `GET /api/video/ui/playback-fragment?videoId=&collectionId=&cinema=&profileId=`
pub async fn playback_fragment(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    Query(q): Query<Q>,
) -> Response {
    let profile_param = match crate::http::query_long(&q, "profileId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let mut hls_streaming = false;
    if let Some(pid) = profile_param {
        let profile = match jmedia_db::repo::find_profile_by_id(&state.settings, pid).await {
            Ok(Some(p)) => p,
            _ => return StatusCode::FORBIDDEN.into_response(),
        };
        if profile.user_id != Some(ctx.user_id) {
            warn!(
                "Rejected playback fragment for profile {} requested by user {}",
                pid, ctx.user_id
            );
            return StatusCode::FORBIDDEN.into_response();
        }
        hls_streaming = profile.hls_streaming;
    }
    let video_id = match crate::http::query_long(&q, "videoId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let Some(video_id) = video_id else {
        return html_ok(
            "<div class='notification is-warning'>No video available for playback</div>"
                .to_string(),
        );
    };
    let collection_id = match crate::http::query_long(&q, "collectionId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let cinema = q
        .get("cinema")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match build_playback_fragment(
        &state,
        &ctx,
        video_id,
        collection_id,
        cinema,
        profile_param,
        hls_streaming,
        user_agent.as_deref(),
    )
    .await
    {
        Ok(Some(html)) => html_ok(html),
        Ok(None) => html_ok(
            "<div class='notification is-warning'>No video available for playback</div>"
                .to_string(),
        ),
        Err(e) => {
            error!(
                "Error rendering playback fragment for video {}: {}",
                video_id, e
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ---------------------------------------------------------------- optimized carousels

fn dedupe_key(v: &VideoRow) -> String {
    let is_episode = v
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false);
    if is_episode && let Some(title) = v.series_title.as_deref() {
        let norm: String = title
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        return format!("show:{norm}");
    }
    format!("video:{}", v.id)
}

fn srcset_for(url: &str) -> String {
    format!("{url}?w=144 144w, {url}?w=288 288w, {url}?w=400 400w")
}

fn create_simple_card_html(item: &VideoRow, progress: Option<f64>) -> String {
    let title = item
        .title
        .clone()
        .or_else(|| item.series_title.clone())
        .unwrap_or_else(|| "Unknown".to_string());
    let is_episode = item
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("episode"))
        .unwrap_or(false);
    let data_attrs = if is_episode && item.series_title.is_some() {
        format!(
            "data-video-id='{}' data-series-title='{}' data-type='Episode'",
            item.id,
            escape_html_p(item.series_title.as_deref().unwrap_or(""))
        )
    } else {
        format!(
            "data-video-id='{}' data-type='{}'",
            item.id,
            escape_html_p(item.video_type.as_deref().unwrap_or("Video"))
        )
    };
    let meta = if is_episode {
        format!(
            "S{}E{}",
            item.season_number
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".to_string()),
            item.episode_number
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".to_string())
        )
    } else if let Some(year) = item.release_year {
        year.to_string()
    } else {
        String::new()
    };
    let progress_bar = match progress.filter(|p| *p > 0.0) {
        Some(p) => {
            let pct = (p * 100.0) as i64;
            format!(
                "<div class='card-progress-container'><div class='card-progress-bar' style='width: {pct}%'></div></div>"
            )
        }
        None => String::new(),
    };
    let thumb = format!("/api/video/thumbnail/{}", item.id);
    let srcset = srcset_for(&thumb);
    format!(
        "<div class='streaming-card' {data_attrs} onclick=\"window.selectItem({id}, 'details')\">\
         <div class='card-image-container'><img class='card-image' src='{thumb}' srcset='{srcset}' sizes='(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px' loading='lazy'>\
         <div class='card-play-overlay'><div class='card-play-btn' onclick=\"event.stopPropagation(); window.selectItem({id}, 'play')\"><i class='pi pi-play'></i></div></div>\
         {progress_bar}\
         </div><div class='card-content'><div class='card-title'>{title}</div><div class='card-meta'>{meta}</div></div></div>",
        id = item.id,
        title = escape_html_p(&title),
        meta = escape_html_p(&meta),
    )
}

/// `VideoUiApi.createExternalCardHTML`: external video card with either the
/// series' sample-episode thumbnail or a stylized placeholder.
fn create_external_card_html(ev: &ExternalVideoRow, thumbnail_id: Option<i64>) -> String {
    let title = ev
        .title
        .as_deref()
        .map(escape_html_p)
        .unwrap_or_else(|| "External".to_string());
    let is_episode = ev.entry_type.as_deref() == Some("EPISODE");
    let meta = if is_episode {
        format!(
            "S{}E{}",
            ev.season_number
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".to_string()),
            ev.episode_number
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".to_string())
        )
    } else {
        "External".to_string()
    };
    let meta_escaped = escape_html_p(&meta);
    if let Some(thumbnail_id) = thumbnail_id {
        let thumb = format!("/api/video/thumbnail/{thumbnail_id}");
        let srcset = srcset_for(&thumb);
        return format!(
            "<div class='streaming-card' onclick=\"playExternalEntry({id})\">\
             <div class='card-image-container'>\
             <img class='card-image' src='{thumb}' srcset='{srcset}' sizes='(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px' loading='lazy'>\
             <div class='card-play-overlay'><div class='card-play-btn' onclick=\"event.stopPropagation(); playExternalEntry({id})\"><i class='pi pi-play'></i></div></div>\
             <div style='position:absolute;top:8px;right:8px;z-index:2;'><span class='tag is-warning is-light is-small' style='font-size:0.6rem;'>Ext</span></div>\
             </div>\
             <div class='card-content'><div class='card-title'>{title}</div><div class='card-meta'>{meta_escaped}</div></div></div>",
            id = ev.id,
        );
    }
    let icon = if is_episode {
        "pi pi-desktop"
    } else {
        "pi pi-video"
    };
    let color = if is_episode { "#00d2d3" } else { "#5f27cd" };
    let label = if is_episode { "Series" } else { "External" };
    format!(
        "<div class='streaming-card' onclick=\"playExternalEntry({id})\">\
         <div class='card-image-container'>\
         <div class='carousel-empty-state' style='height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;background:rgba(255,255,255,0.03);'>\
         <i class='{icon}' style='font-size:2rem;opacity:0.4;color:{color};'></i>\
         <span class='tag is-small is-light mt-2' style='font-size:0.6rem;opacity:0.6;'>{label}</span>\
         </div>\
         </div>\
         <div class='card-content'><div class='card-title'>{title}</div><div class='card-meta'>{meta_escaped}</div></div></div>",
        id = ev.id,
    )
}

async fn external_card_html(state: &AppState, ev: &ExternalVideoRow) -> String {
    let thumbnail_id = if ev.entry_type.as_deref() == Some("EPISODE") {
        match ev.series_title.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(series_title) => {
                match external_video_repo::find_sample_episode_video_id(
                    &state.video_db,
                    series_title,
                )
                .await
                {
                    Ok(id) => id,
                    Err(e) => {
                        warn!(
                            "optimized carousels: sample episode lookup failed for '{}': {}",
                            series_title, e
                        );
                        None
                    }
                }
            }
            None => None,
        }
    } else {
        None
    };
    create_external_card_html(ev, thumbnail_id)
}

fn create_simple_carousel_html(
    title: &str,
    items: &[VideoRow],
    icon_class: &str,
    icon_color: &str,
    badge: &str,
    carousel_id: &str,
    states: &HashMap<i64, VideoStateRow>,
) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut html = String::from("<div class='streaming-carousel-section'>");
    html.push_str("<div class='carousel-header'>");
    html.push_str("<div class='carousel-title-section'>");
    html.push_str(&format!(
        "<i class='{icon_class}' style='color: {icon_color}'></i>"
    ));
    html.push_str(&format!(
        "<h2 class='carousel-title'>{}</h2>",
        escape_html_p(title)
    ));
    if !badge.is_empty() {
        html.push_str(&format!("<span class='carousel-badge'>{badge}</span>"));
    }
    html.push_str("</div>");
    html.push_str("<div class='carousel-controls'>");
    html.push_str(&format!(
        "<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('{carousel_id}', 'left')\"><i class='pi pi-chevron-left'></i></button>"
    ));
    html.push_str(&format!(
        "<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('{carousel_id}', 'right')\"><i class='pi pi-chevron-right'></i></button>"
    ));
    html.push_str("</div></div>");
    html.push_str("<div class='carousel-container'>");
    html.push_str(&format!(
        "<div class='streaming-carousel' id='{carousel_id}'>"
    ));
    for item in items {
        let progress = states.get(&item.id).and_then(|s| s.watch_progress);
        html.push_str(&create_simple_card_html(item, progress));
    }
    html.push_str("</div></div></div>");
    html
}

async fn create_collection_carousel_html(
    state: &AppState,
    items: &[CollectionProgressRow],
) -> String {
    let mut html = String::from("<div class='streaming-carousel-section'>");
    html.push_str("<div class='carousel-header'>");
    html.push_str("<div class='carousel-title-section'>");
    html.push_str("<i class='pi pi-th-large' style='color: #00b894'></i>");
    html.push_str("<h2 class='carousel-title'>Continue Watching Collections</h2>");
    html.push_str("<span class='carousel-badge'>COLLECTIONS</span>");
    html.push_str("</div>");
    html.push_str("<div class='carousel-controls'>");
    html.push_str("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('collection-progress-carousel', 'left')\"><i class='pi pi-chevron-left'></i></button>");
    html.push_str("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('collection-progress-carousel', 'right')\"><i class='pi pi-chevron-right'></i></button>");
    html.push_str("</div>");
    html.push_str("</div>");
    html.push_str("<div class='carousel-container'>");
    html.push_str("<div class='streaming-carousel' id='collection-progress-carousel'>");
    for p in items {
        let Some(collection_id) = p.collection_id else {
            continue;
        };
        let name = escape_html_p(p.collection_name.as_deref().unwrap_or("Collection"));
        let pct = (p.progress * 100.0).round() as i64;
        let mut thumbnail_id = p.last_video_id.or(p.cover_video_id);
        if thumbnail_id.is_none() {
            // Java only inspects the first entry by orderIndex; if that entry is
            // external (or a series) the thumbnail falls back to the placeholder.
            match video_repo::list_collection_entry_ids(&state.video_db, collection_id).await {
                Ok(entries) => {
                    thumbnail_id = entries.into_iter().next().and_then(|(_, vid, _)| vid);
                }
                Err(e) => {
                    warn!(
                        "optimized carousels: collection {} entries lookup failed: {}",
                        collection_id, e
                    );
                }
            }
        }
        let img_tag = match thumbnail_id {
            Some(id) => {
                let thumb = format!("/api/video/thumbnail/{id}");
                format!(
                    "<img class='card-image' src='{thumb}' srcset='{}' sizes='(min-width: 1024px) 220px, (min-width: 640px) 180px, 160px' loading='lazy'>",
                    srcset_for(&thumb)
                )
            }
            None => "<div class='carousel-empty-state' style='height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;background:rgba(255,255,255,0.04);'><i class='pi pi-th-large' style='font-size:2rem;opacity:0.3;color:#00b894;'></i></div>".to_string(),
        };
        html.push_str(&format!(
            "<div class='streaming-card' onclick=\"window.playCollection({collection_id}, {last_idx})\">\
             <div class='card-image-container'>{img_tag}\
             <div class='card-play-overlay'><div class='card-play-btn' onclick=\"event.stopPropagation(); window.playCollection({collection_id}, {last_idx})\"><i class='pi pi-play'></i></div></div>\
             <div class='continue-progress'><div class='progress-bar' style='width:{pct}%;'></div></div>\
             </div>\
             <div class='card-content'><div class='card-title'>{name}</div>\
             <div class='card-meta'>{completed}/{total} watched</div></div></div>",
            last_idx = p.last_entry_index,
            completed = p.completed_entries,
            total = p.total_entries,
        ));
    }
    html.push_str("</div></div></div>");
    html
}

/// `GET /api/video/ui/optimized-carousels`
pub async fn optimized_carousels(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    {
        let guard = OPTIMIZED_CAROUSELS_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((stored_at, cached)) = guard.as_ref()
            && stored_at.elapsed() < OPTIMIZED_CAROUSELS_TTL
        {
            return html_ok(cached.clone());
        }
    }
    let result: Result<String, String> = async {
        let profile_id = active_profile_id(&state, &ctx).await;
        let movies = video_repo::list_active_movies_by_date_added(&state.video_db, 100)
            .await
            .map_err(|e| e.to_string())?;
        let episodes = video_repo::list_active_episodes_for_carousels(&state.video_db)
            .await
            .map_err(|e| e.to_string())?;
        let states = load_states(&state, profile_id).await;

        // Continue Watching (in-progress states, deduped).
        let in_progress_states = match profile_id {
            Some(pid) => video_repo::list_in_progress_video_states(&state.video_db, pid)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let mut continue_watching: Vec<VideoRow> = Vec::new();
        let mut seen_continue: HashSet<String> = HashSet::new();
        for vs in &in_progress_states {
            let Some(vid) = vs.video_id else {
                continue;
            };
            let Ok(Some(video)) = video_repo::find_video(&state.video_db, vid).await else {
                continue;
            };
            if !video.is_active {
                continue;
            }
            if seen_continue.insert(dedupe_key(&video)) {
                continue_watching.push(video);
                if continue_watching.len() >= 10 {
                    break;
                }
            }
        }

        // New releases: movies + episodes, newest first, deduped by show/movie.
        let mut all_new: Vec<VideoRow> = movies
            .iter()
            .cloned()
            .chain(episodes.iter().cloned())
            .collect();
        all_new.sort_by(|a, b| {
            b.date_added
                .as_deref()
                .unwrap_or("")
                .cmp(a.date_added.as_deref().unwrap_or(""))
        });
        let mut seen_new: HashSet<String> = HashSet::new();
        let new_releases: Vec<VideoRow> = all_new
            .into_iter()
            .filter(|v| seen_new.insert(dedupe_key(v)))
            .take(20)
            .collect();
        let movies_top: Vec<VideoRow> = movies.iter().take(20).cloned().collect();

        // TV Shows: dedupe episodes by normalised series title.
        let mut seen_shows: HashSet<String> = HashSet::new();
        let mut tv_shows: Vec<VideoRow> = Vec::new();
        for ep in &episodes {
            let Some(title) = ep.series_title.as_deref() else {
                continue;
            };
            let norm: String = title
                .to_lowercase()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            if seen_shows.insert(norm) {
                tv_shows.push(ep.clone());
                if tv_shows.len() >= 20 {
                    break;
                }
            }
        }

        // Trending: merged list skipping the first 10 entries, deduped.
        let all_trending: Vec<VideoRow> = movies
            .iter()
            .cloned()
            .chain(episodes.iter().cloned())
            .collect();
        let skip = all_trending.len().min(10);
        let mut seen_trending: HashSet<String> = HashSet::new();
        let trending: Vec<VideoRow> = all_trending
            .into_iter()
            .skip(skip)
            .filter(|v| seen_trending.insert(dedupe_key(v)))
            .take(15)
            .collect();

        let mut html = String::from("<div class='carousels-container' style='padding: 2rem 0;'>");
        if !continue_watching.is_empty() {
            html.push_str(&create_simple_carousel_html(
                "Continue Watching",
                &continue_watching,
                "pi pi-replay",
                "#fdcb6e",
                "RESUME",
                "continue-watching-carousel",
                &states,
            ));
        }
        if let Some(pid) = profile_id {
            let progress = video_repo::list_in_progress_collections(&state.video_db, pid)
                .await
                .unwrap_or_default();
            if !progress.is_empty() {
                html.push_str(&create_collection_carousel_html(&state, &progress).await);
            }
        }
        // Recently Updated: merge local new releases and all external videos
        // (newest first, stable sort so local cards win ties), then cap at 40.
        {
            let mut card_entries: Vec<(String, String)> = new_releases
                .iter()
                .map(|v| {
                    (
                        create_simple_card_html(
                            v,
                            states.get(&v.id).and_then(|s| s.watch_progress),
                        ),
                        v.date_added.clone().unwrap_or_default(),
                    )
                })
                .collect();
            let external_videos =
                external_video_repo::find_all_external_videos_by_last_updated(&state.video_db)
                    .await
                    .map_err(|e| e.to_string())?;
            for ev in &external_videos {
                let card = external_card_html(&state, ev).await;
                card_entries.push((card, ev.last_updated.clone().unwrap_or_default()));
            }
            card_entries.sort_by(|a, b| b.1.cmp(&a.1));
            card_entries.truncate(40);
            html.push_str("<div class='streaming-carousel-section'>");
            html.push_str("<div class='carousel-header'>");
            html.push_str("<div class='carousel-title-section'>");
            html.push_str("<i class='pi pi-clock' style='color: #48c774'></i>");
            html.push_str("<h2 class='carousel-title'>Recently Updated</h2>");
            html.push_str("<span class='carousel-badge'>UPDATED</span>");
            html.push_str("</div>");
            html.push_str("<div class='carousel-controls'>");
            html.push_str("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('new-releases-carousel', 'left')\"><i class='pi pi-chevron-left'></i></button>");
            html.push_str("<button class='carousel-nav-btn' onclick=\"window.scrollCarousel('new-releases-carousel', 'right')\"><i class='pi pi-chevron-right'></i></button>");
            html.push_str("</div>");
            html.push_str("</div>");
            html.push_str("<div class='carousel-container'>");
            html.push_str("<div class='streaming-carousel' id='new-releases-carousel'>");
            for (card, _) in &card_entries {
                html.push_str(card);
            }
            html.push_str("</div></div></div>");
        }
        if !trending.is_empty() {
            html.push_str(&create_simple_carousel_html(
                "Trending Now",
                &trending,
                "pi pi-fire",
                "#ffa502",
                "TRENDING",
                "trending-carousel",
                &states,
            ));
        }
        html.push_str(&create_simple_carousel_html(
            "Movies",
            &movies_top,
            "pi pi-video",
            "#5f27cd",
            "MOVIES",
            "movies-carousel",
            &states,
        ));
        html.push_str(&create_simple_carousel_html(
            "TV Shows",
            &tv_shows,
            "pi pi-desktop",
            "#00d2d3",
            "SERIES",
            "tv-shows-carousel",
            &states,
        ));
        html.push_str("</div>");
        Ok(html)
    }
    .await;
    let rendered = match result {
        Ok(html) => html,
        Err(e) => {
            error!("Error getting optimized carousels: {}", e);
            "<div class='notification is-danger'>Failed to load carousels</div>".to_string()
        }
    };
    {
        let mut guard = OPTIMIZED_CAROUSELS_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), rendered.clone()));
    }
    html_ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn external_row(id: i64, title: Option<&str>, entry_type: Option<&str>) -> ExternalVideoRow {
        ExternalVideoRow {
            id,
            title: title.map(str::to_string),
            entry_type: entry_type.map(str::to_string),
            ..ExternalVideoRow::default()
        }
    }

    #[test]
    fn external_card_movie_uses_placeholder() {
        let ev = external_row(5, Some("Tom & Jerry"), Some("MOVIE"));
        let html = create_external_card_html(&ev, None);
        assert!(html.contains("onclick=\"playExternalEntry(5)\""));
        assert!(html.contains("<div class='card-title'>Tom &amp; Jerry</div>"));
        assert!(html.contains("<div class='card-meta'>External</div>"));
        assert!(html.contains("class='pi pi-video'"));
        assert!(html.contains("color:#5f27cd;"));
        assert!(html.contains(">External</span>"));
        assert!(!html.contains("/api/video/thumbnail/"));
    }

    #[test]
    fn external_card_episode_uses_series_thumbnail_and_meta() {
        let mut ev = external_row(7, Some("Pilot"), Some("EPISODE"));
        ev.season_number = Some(2);
        ev.episode_number = Some(3);
        let html = create_external_card_html(&ev, Some(42));
        assert!(html.contains("src='/api/video/thumbnail/42'"));
        assert!(html.contains(
            "srcset='/api/video/thumbnail/42?w=144 144w, /api/video/thumbnail/42?w=288 288w, /api/video/thumbnail/42?w=400 400w'"
        ));
        assert!(html.contains("<div class='card-meta'>S2E3</div>"));
        assert!(html.contains(">Ext</span>"));
    }

    #[test]
    fn external_card_episode_fallback_without_numbers_or_title() {
        let ev = external_row(9, None, Some("EPISODE"));
        let html = create_external_card_html(&ev, None);
        assert!(html.contains("<div class='card-title'>External</div>"));
        assert!(html.contains("<div class='card-meta'>S?E?</div>"));
        assert!(html.contains("class='pi pi-desktop'"));
        assert!(html.contains("color:#00d2d3;"));
        assert!(html.contains(">Series</span>"));
    }
}
