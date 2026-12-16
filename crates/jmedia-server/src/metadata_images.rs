//! TMDb / TVMaze artwork URL discovery (port of the artwork helpers in
//! `Services/VideoMetadataService.java`: `fetchPosterUrl`, `fetchMediaImages`,
//! `fetchEpisodeImageUrl`). Returns remote image URLs; downloading to the
//! thumbnails directory lives in `thumbnails::ThumbnailService`.

use serde_json::Value;
use tracing::warn;

use crate::AppState;
use crate::tmdb_client;
use crate::video_metadata::{
    ProviderSettings, auth_headers, fetch_meta, has_key, jtext, jtext_or_null, provider_settings,
    tmdb_url_for, tvmaze_api_base,
};

pub const TMDB_IMAGE_W342: &str = "https://image.tmdb.org/t/p/w342";
pub const TMDB_IMAGE_W500: &str = tmdb_client::TMDB_IMAGE_W500;
pub const TMDB_IMAGE_W1280: &str = "https://image.tmdb.org/t/p/w1280";
pub const TMDB_IMAGE_ORIGINAL: &str = "https://image.tmdb.org/t/p/original";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaImages {
    pub poster_url: Option<String>,
    pub logo_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub hero_url: Option<String>,
    pub still_url: Option<String>,
}

impl MediaImages {
    fn empty() -> Self {
        Self::default()
    }
}

fn is_set_tmdb_id(tmdb_id: Option<&str>) -> bool {
    tmdb_id
        .map(|s| !s.trim().is_empty() && s.trim() != "null")
        .unwrap_or(false)
}

fn usable_path(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.is_empty() && s != "null")
}

fn tvmaze_search_url(title: &str) -> String {
    let encoded = crate::external_video_api::encode_query_component(title);
    format!("{}/search/shows?q={encoded}", tvmaze_api_base())
}

fn tvmaze_poster_from_root(root: &Value) -> Option<String> {
    let Value::Array(results) = root else {
        return None;
    };
    for result in results {
        let show = result.get("show");
        let image = show.and_then(|s| s.get("image"));
        if let Some(image) = image
            && has_key(image, "medium")
        {
            return Some(jtext(image.get("medium")).unwrap_or_default());
        }
    }
    None
}

/// Picks the first English logo, else the first logo (`asText(null)` semantics).
fn pick_logo_path(images_root: &Value) -> Option<String> {
    let logos = images_root.get("logos")?.as_array()?;
    if logos.is_empty() {
        return None;
    }
    for logo in logos {
        if jtext(logo.get("iso_639_1")).unwrap_or_default() == "en" {
            return jtext_or_null(logo.get("file_path"));
        }
    }
    jtext_or_null(logos.first()?.get("file_path"))
}

/// `fetchPosterUrl`: TMDb search poster (w500) with TVMaze fallback.
pub async fn fetch_poster_url(
    state: &AppState,
    type_: &str,
    title: &str,
    year: Option<i64>,
) -> Option<String> {
    let _ = state;
    if title.trim().is_empty() {
        return None;
    }
    let settings: ProviderSettings = provider_settings(state).await;
    if settings.tmdb_enabled {
        let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
        if !tmdb_key.trim().is_empty() {
            let is_movie = type_.eq_ignore_ascii_case("movie");
            let bearer = tmdb_client::is_bearer_token(&tmdb_key);
            let headers = auth_headers(&tmdb_key);
            let query = crate::external_video_api::encode_query_component(title);
            let year_suffix = match year {
                Some(y) if is_movie => format!("&year={y}"),
                Some(y) => format!("&first_air_date_year={y}"),
                None => String::new(),
            };
            let path = if is_movie {
                "/search/movie"
            } else {
                "/search/tv"
            };
            let search_url = tmdb_url_for(
                &tmdb_key,
                bearer,
                path,
                Some(&format!("query={query}{year_suffix}")),
            );
            match fetch_meta(&search_url, &headers).await {
                Ok(Some(root)) => {
                    if let Some(first) = root
                        .get("results")
                        .and_then(Value::as_array)
                        .and_then(|r| r.first())
                    {
                        let poster_path = jtext(first.get("poster_path")).unwrap_or_default();
                        if let Some(path) = usable_path(Some(poster_path)) {
                            return Some(format!("{TMDB_IMAGE_W500}{path}"));
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("TMDb artwork fetch failed for {}: {}", title, e),
            }
        }
    }
    if settings.tvmaze_enabled {
        let url = tvmaze_search_url(title);
        match fetch_meta(&url, &[]).await {
            Ok(Some(root)) => {
                if let Some(medium) = tvmaze_poster_from_root(&root) {
                    return Some(medium);
                }
            }
            Ok(None) => {}
            Err(e) => warn!("TVMaze artwork fetch failed for {}: {}", title, e),
        }
    }
    None
}

/// `fetchEpisodeImageUrl`: episode still (w500) from TMDb, either via a known
/// show id or by searching the series title first.
pub async fn fetch_episode_image_url(
    state: &AppState,
    series_title: &str,
    season: Option<i64>,
    episode: Option<i64>,
    tmdb_id: Option<&str>,
    year: Option<i64>,
) -> Option<String> {
    let (Some(season), Some(episode)) = (season, episode) else {
        return None;
    };
    if is_set_tmdb_id(tmdb_id) {
        if series_title.trim().is_empty() {
            return None;
        }
        let settings = provider_settings(state).await;
        if !settings.tmdb_enabled {
            return None;
        }
        let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
        if tmdb_key.trim().is_empty() {
            return None;
        }
        let show_id = tmdb_id.unwrap_or_default();
        let bearer = tmdb_client::is_bearer_token(&tmdb_key);
        let headers = auth_headers(&tmdb_key);
        let episode_url = tmdb_url_for(
            &tmdb_key,
            bearer,
            &format!("/tv/{show_id}/season/{season}/episode/{episode}"),
            Some("append_to_response=credits,images"),
        );
        match fetch_meta(&episode_url, &headers).await {
            Ok(Some(episode_result)) => {
                if has_key(&episode_result, "still_path") {
                    let still = jtext(episode_result.get("still_path")).unwrap_or_default();
                    if !still.is_empty() {
                        return Some(format!("{TMDB_IMAGE_W500}{still}"));
                    }
                }
            }
            Ok(None) => {}
            Err(e) => warn!(
                "Failed to fetch episode image for {} S{}E{}: {}",
                series_title, season, episode, e
            ),
        }
        return None;
    }
    if series_title.trim().is_empty() {
        return None;
    }
    let settings = provider_settings(state).await;
    if !settings.tmdb_enabled {
        return None;
    }
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if tmdb_key.trim().is_empty() {
        return None;
    }
    let bearer = tmdb_client::is_bearer_token(&tmdb_key);
    let headers = auth_headers(&tmdb_key);
    let query = crate::external_video_api::encode_query_component(series_title);
    let year_suffix = year
        .map(|y| format!("&first_air_date_year={y}"))
        .unwrap_or_default();
    let search_url = tmdb_url_for(
        &tmdb_key,
        bearer,
        "/search/tv",
        Some(&format!("query={query}{year_suffix}")),
    );
    let search_result = match fetch_meta(&search_url, &headers).await {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "Failed to fetch episode image for {} S{}E{}: {}",
                series_title, season, episode, e
            );
            return None;
        }
    };
    let search_result = search_result?;
    let results = search_result.get("results").and_then(Value::as_array);
    let first = results.and_then(|r| (!r.is_empty()).then(|| &r[0]))?;
    let tv_show_id = jtext(first.get("id")).unwrap_or_default();
    let episode_url = tmdb_url_for(
        &tmdb_key,
        bearer,
        &format!("/tv/{tv_show_id}/season/{season}/episode/{episode}"),
        Some("append_to_response=credits,images"),
    );
    match fetch_meta(&episode_url, &headers).await {
        Ok(Some(episode_result)) => {
            if has_key(&episode_result, "still_path") {
                let still = jtext(episode_result.get("still_path")).unwrap_or_default();
                if !still.is_empty() {
                    return Some(format!("{TMDB_IMAGE_W500}{still}"));
                }
            }
        }
        Ok(None) => {}
        Err(e) => warn!(
            "Failed to fetch episode image for {} S{}E{}: {}",
            series_title, season, episode, e
        ),
    }
    None
}

/// `fetchMediaImages`: all artwork URLs for a title. When `tmdb_id` is set the
/// TMDb search is skipped; otherwise the first search result is used.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_media_images(
    state: &AppState,
    type_: &str,
    title: &str,
    year: Option<i64>,
    series_title: Option<&str>,
    season: Option<i64>,
    episode: Option<i64>,
    tmdb_id: Option<&str>,
) -> MediaImages {
    let settings = provider_settings(state).await;
    let is_episode = type_.eq_ignore_ascii_case("episode");
    let is_movie = type_.eq_ignore_ascii_case("movie");
    if is_set_tmdb_id(tmdb_id) {
        if title.trim().is_empty() {
            return MediaImages::empty();
        }
        if !settings.tmdb_enabled {
            return MediaImages::empty();
        }
        let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
        if tmdb_key.trim().is_empty() {
            return MediaImages::empty();
        }
        let id = tmdb_id.unwrap_or_default();
        let outcome: Result<MediaImages, String> = async {
            let bearer = tmdb_client::is_bearer_token(&tmdb_key);
            let headers = auth_headers(&tmdb_key);
            let mut images = MediaImages::empty();
            let detail_path = if is_movie {
                format!("/movie/{id}")
            } else {
                format!("/tv/{id}")
            };
            let detail_url = if bearer {
                format!("{}{}", tmdb_client::api_base(), detail_path)
            } else {
                let append = if is_movie {
                    "append_to_response=credits,release_dates,images"
                } else {
                    "append_to_response=credits,external_ids"
                };
                tmdb_url_for(&tmdb_key, false, &detail_path, Some(append))
            };
            let detail_root = fetch_meta(&detail_url, &headers).await?;
            if let Some(root) = &detail_root {
                if let Some(path) = usable_path(jtext_or_null(root.get("poster_path"))) {
                    images.poster_url = Some(format!("{TMDB_IMAGE_W342}{path}"));
                }
                if let Some(path) = usable_path(jtext_or_null(root.get("backdrop_path"))) {
                    images.backdrop_url = Some(format!("{TMDB_IMAGE_W1280}{path}"));
                    images.hero_url = Some(format!("{TMDB_IMAGE_ORIGINAL}{path}"));
                }
            }
            if images.poster_url.is_none() && settings.tvmaze_enabled {
                let tvmaze_url = tvmaze_search_url(title);
                match fetch_meta(&tvmaze_url, &[]).await {
                    Ok(Some(root)) => {
                        if let Some(medium) = tvmaze_poster_from_root(&root) {
                            images.poster_url = Some(medium);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => warn!("TVMaze poster fallback failed for {}: {}", title, e),
                }
            }
            // Logos
            let media = if is_movie { "movie" } else { "tv" };
            let images_url =
                tmdb_url_for(&tmdb_key, bearer, &format!("/{media}/{id}/images"), None);
            match fetch_meta(&images_url, &headers).await {
                Ok(Some(images_root)) => {
                    if has_key(&images_root, "logos")
                        && let Some(logo_path) = pick_logo_path(&images_root)
                    {
                        images.logo_url = Some(format!("{TMDB_IMAGE_W500}{logo_path}"));
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("[FetchMediaImages] Logo fetch failed for {}: {}", title, e),
            }
            // Episode still
            if is_episode && let Some(series_title) = series_title.filter(|s| !s.trim().is_empty())
            {
                images.still_url =
                    fetch_episode_image_url(state, series_title, season, episode, Some(id), year)
                        .await;
            }
            Ok(images)
        }
        .await;
        return match outcome {
            Ok(images) => images,
            Err(e) => {
                warn!(
                    "[FetchMediaImages] TMDB image fetch failed for {}: {}",
                    title, e
                );
                MediaImages::empty()
            }
        };
    }
    // Search-based overload
    if title.trim().is_empty() {
        return MediaImages::empty();
    }
    if !settings.tmdb_enabled {
        return MediaImages::empty();
    }
    let tmdb_key = tmdb_client::api_key(state).await.unwrap_or_default();
    if tmdb_key.trim().is_empty() {
        return MediaImages::empty();
    }
    let outcome: Result<MediaImages, String> = async {
        let bearer = tmdb_client::is_bearer_token(&tmdb_key);
        let headers = auth_headers(&tmdb_key);
        let query = crate::external_video_api::encode_query_component(title);
        let year_suffix = match year {
            Some(y) if is_movie => format!("&year={y}"),
            Some(y) => format!("&first_air_date_year={y}"),
            None => String::new(),
        };
        let search_path = if is_movie {
            "/search/movie"
        } else {
            "/search/tv"
        };
        let search_url = tmdb_url_for(
            &tmdb_key,
            bearer,
            search_path,
            Some(&format!("query={query}{year_suffix}")),
        );
        let Some(root) = fetch_meta(&search_url, &headers).await? else {
            return Ok(MediaImages::empty());
        };
        let Some(first) = root
            .get("results")
            .and_then(Value::as_array)
            .and_then(|r| r.first())
        else {
            return Ok(MediaImages::empty());
        };
        let mut images = MediaImages::empty();
        if let Some(path) = usable_path(jtext_or_null(first.get("poster_path"))) {
            images.poster_url = Some(format!("{TMDB_IMAGE_W342}{path}"));
        }
        if let Some(path) = usable_path(jtext_or_null(first.get("backdrop_path"))) {
            images.backdrop_url = Some(format!("{TMDB_IMAGE_W1280}{path}"));
            images.hero_url = Some(format!("{TMDB_IMAGE_ORIGINAL}{path}"));
        }
        if images.poster_url.is_none() && settings.tvmaze_enabled {
            let tvmaze_url = tvmaze_search_url(title);
            match fetch_meta(&tvmaze_url, &[]).await {
                Ok(Some(tvmaze_root)) => {
                    if let Some(medium) = tvmaze_poster_from_root(&tvmaze_root) {
                        images.poster_url = Some(medium);
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("TVMaze poster fallback failed for {}: {}", title, e),
            }
        }
        // Logos
        if let Some(tmdb_key_id) =
            jtext_or_null(first.get("id")).filter(|s| !s.is_empty() && s != "null")
        {
            let media = if is_movie { "movie" } else { "tv" };
            let images_url = tmdb_url_for(
                &tmdb_key,
                bearer,
                &format!("/{media}/{tmdb_key_id}/images"),
                None,
            );
            match fetch_meta(&images_url, &headers).await {
                Ok(Some(logo_root)) => {
                    if has_key(&logo_root, "logos")
                        && let Some(logo_path) = pick_logo_path(&logo_root)
                    {
                        images.logo_url = Some(format!("{TMDB_IMAGE_W500}{logo_path}"));
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("[FetchMediaImages] Logo fetch failed for {}: {}", title, e),
            }
        }
        if is_episode && let Some(series_title) = series_title.filter(|s| !s.trim().is_empty()) {
            images.still_url =
                fetch_episode_image_url(state, series_title, season, episode, None, year).await;
        }
        Ok(images)
    }
    .await;
    match outcome {
        Ok(images) => images,
        Err(e) => {
            warn!(
                "[FetchMediaImages] TMDB image fetch failed for {}: {}",
                title, e
            );
            MediaImages::empty()
        }
    }
}
