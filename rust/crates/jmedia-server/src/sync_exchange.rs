//! Incoming sync exchange: DTOs and merge logic (port of
//! `Services/SyncExchangeService.java`, `Models/DTOs/Sync*.java` and the
//! `GzipJsonConverter` used by `song_analysis`).

use std::io::{Read, Write};

use chrono::NaiveDateTime;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use jmedia_db::music_repo::{self, SongRow};
use jmedia_db::sync_repo::{self, SongAnalysisSyncUpdate};
use jmedia_db::video_repo::{self, SeriesFields, VideoRow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, warn};

use crate::AppState;

// ---------------------------------------------------------------- DTOs

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncSongData {
    pub musicbrainz_id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: i64,
    pub disc_number: i64,
    pub date: Option<String>,
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub lyrics: Option<String>,
    pub explicit: bool,
    pub bpm: i64,
    pub duration_seconds: i64,
    pub artwork_base64: Option<String>,
    pub updated_at: Option<String>,
    pub beat_times: Option<Vec<f64>>,
    pub segment_features_json: Option<String>,
    pub similar_beats_json: Option<String>,
    pub beat_metadata_json: Option<String>,
    pub beat_count: Option<i64>,
    pub average_bpm: Option<f64>,
    pub analysis_timestamp: Option<i64>,
    pub analysis_status: Option<String>,
    pub analysis_error_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncVideoData {
    pub video_id: Option<i64>,
    pub title: Option<String>,
    pub series_title: Option<String>,
    pub episode_title: Option<String>,
    #[serde(rename = "type")]
    pub video_type: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub release_year: Option<i64>,
    pub description: Option<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub imdb_rating: Option<f64>,
    pub tmdb_rating: Option<f64>,
    pub metacritic_rating: Option<f64>,
    pub user_rating: Option<f64>,
    pub mpaa_rating: Option<String>,
    pub genres: Option<Vec<String>>,
    pub directors: Option<Vec<String>>,
    pub writers: Option<Vec<String>>,
    #[serde(rename = "cast")]
    pub cast_list: Option<Vec<String>>,
    pub original_language: Option<String>,
    pub runtime_mins: Option<i64>,
    pub status: Option<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<String>,
    pub hero_path: Option<String>,
    pub collection_name: Option<String>,
    pub favorite: Option<bool>,
    pub date_modified: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncCollectionEntryData {
    pub video_id: Option<i64>,
    pub external_video_id: Option<i64>,
    pub order_index: i64,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncCollectionData {
    pub collection_id: Option<i64>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub is_public: Option<bool>,
    pub sort_order: i64,
    pub cover_video_id: Option<i64>,
    pub created_date: Option<String>,
    pub updated_at: Option<String>,
    pub entries: Option<Vec<SyncCollectionEntryData>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncSubtitleData {
    pub track_id: Option<i64>,
    pub video_id: Option<i64>,
    pub filename: Option<String>,
    pub full_path: Option<String>,
    pub format: Option<String>,
    pub encoding: Option<String>,
    pub file_size: Option<i64>,
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub display_name: Option<String>,
    pub is_forced: bool,
    #[serde(rename = "isSDH")]
    pub is_sdh: bool,
    pub is_default: bool,
    pub is_embedded: bool,
    pub is_manual: bool,
    pub is_active: bool,
    pub subtitle_content: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncExchangeRequest {
    pub songs: Option<Vec<SyncSongData>>,
    pub videos: Option<Vec<SyncVideoData>>,
    pub collections: Option<Vec<SyncCollectionData>>,
    pub subtitles: Option<Vec<SyncSubtitleData>>,
    pub sync_type: String,
    pub limit: i64,
}

impl SyncExchangeRequest {
    pub fn sync_type_or_default(&self) -> String {
        if self.sync_type.is_empty() {
            "ALL".to_string()
        } else {
            self.sync_type.clone()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncExchangeResponse {
    pub songs: Option<Vec<SyncSongData>>,
    pub videos: Option<Vec<SyncVideoData>>,
    pub collections: Option<Vec<SyncCollectionData>>,
    pub subtitles: Option<Vec<SyncSubtitleData>>,
    pub updated_ids: Vec<String>,
    pub created_ids: Vec<String>,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------- gzip converter

const MIN_GZIP_SIZE: usize = 64;

/// `GzipJsonConverter.convertToDatabaseColumn`: header byte + raw or gzip body.
pub fn gzip_convert_encode(attribute: Option<&str>) -> Option<Vec<u8>> {
    let attribute = attribute?;
    let raw = attribute.as_bytes();
    let mut out = Vec::with_capacity(raw.len() + 1);
    if raw.len() >= MIN_GZIP_SIZE {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        match encoder.write_all(raw).and_then(|_| encoder.finish()) {
            Ok(compressed) if compressed.len() + 1 < raw.len() => {
                out.push(0x01);
                out.extend_from_slice(&compressed);
                return Some(out);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(
                    "GzipJsonConverter: gzip compression failed for {} bytes: {}",
                    raw.len(),
                    e
                );
            }
        }
    }
    out.push(0x00);
    out.extend_from_slice(raw);
    Some(out)
}

/// `GzipJsonConverter.convertToEntityAttribute`.
pub fn gzip_convert_decode(db_data: Option<&Vec<u8>>) -> Option<String> {
    let data = db_data?;
    if data.is_empty() {
        return None;
    }
    match data[0] {
        0x00 => String::from_utf8(data[1..].to_vec()).ok(),
        0x01 => {
            let mut decoder = GzDecoder::new(&data[1..]);
            let mut out = Vec::new();
            match decoder.read_to_end(&mut out) {
                Ok(_) => String::from_utf8(out).ok(),
                Err(e) => {
                    tracing::error!(
                        "GzipJsonConverter: failed to decode {} bytes of stored data: {}",
                        data.len(),
                        e
                    );
                    None
                }
            }
        }
        _ => String::from_utf8(data.clone()).ok(),
    }
}

// ---------------------------------------------------------------- timestamps

fn parse_local_dt(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(dt);
        }
    }
    None
}

pub(crate) fn normalize_local_dt(raw: &str) -> Option<String> {
    parse_local_dt(raw).map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3f").to_string())
}

fn compare_dates(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_local_dt(a), parse_local_dt(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

/// `a.isAfter(b)` for nullable LocalDateTime strings.
pub(crate) fn is_after(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => compare_dates(a, b) == std::cmp::Ordering::Greater,
        _ => false,
    }
}

// ---------------------------------------------------------------- songs

pub(crate) fn apply_song_fields(song: &mut SongRow, remote: &SyncSongData) {
    song.title = remote.title.clone();
    song.artist = remote.artist.clone();
    song.album = remote.album.clone();
    song.album_artist = remote.album_artist.clone();
    song.track_number = remote.track_number;
    song.disc_number = remote.disc_number;
    song.date = remote.date.clone();
    song.release_date = remote.release_date.clone();
    song.genre = remote.genre.clone();
    song.lyrics = remote.lyrics.clone();
    song.explicit = remote.explicit;
    song.bpm = remote.bpm;
    song.duration_seconds = remote.duration_seconds;
}

fn analysis_status_from_sync(raw: &str) -> String {
    let upper = raw.trim().to_uppercase();
    match upper.as_str() {
        "PENDING" | "PROCESSING" | "COMPLETED" | "FAILED" => upper,
        _ => "PENDING".to_string(),
    }
}

pub(crate) fn build_analysis_update(remote: &SyncSongData) -> SongAnalysisSyncUpdate {
    let mut update = SongAnalysisSyncUpdate::default();
    if let Some(beats) = &remote.beat_times {
        let json_text = if beats.is_empty() {
            "[]".to_string()
        } else {
            serde_json::to_string(beats).unwrap_or_else(|_| "[]".to_string())
        };
        update.beat_times_json = gzip_convert_encode(Some(&json_text));
    }
    if let Some(v) = remote.segment_features_json.as_deref() {
        update.segment_features_json = gzip_convert_encode(Some(v));
    }
    if let Some(v) = remote.similar_beats_json.as_deref() {
        update.similar_beats_json = gzip_convert_encode(Some(v));
    }
    if let Some(v) = remote.beat_metadata_json.as_deref() {
        update.beat_metadata_json = gzip_convert_encode(Some(v));
    }
    update.beat_count = remote.beat_count;
    update.average_bpm = remote.average_bpm;
    update.analysis_timestamp = remote.analysis_timestamp;
    if let Some(status) = remote.analysis_status.as_deref() {
        update.status = Some(analysis_status_from_sync(status));
    }
    update.error_message = remote.analysis_error_message.clone();
    update
}

fn parse_beat_times(decoded: Option<&str>) -> Vec<f64> {
    let Some(text) = decoded else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<f64>>(text).unwrap_or_default()
}

pub(crate) async fn build_sync_data_from_song(
    state: &AppState,
    song: &SongRow,
) -> Result<SyncSongData, sqlx::Error> {
    let mut data = SyncSongData {
        musicbrainz_id: song.musicbrainz_id.clone(),
        title: song.title.clone(),
        artist: song.artist.clone(),
        album: song.album.clone(),
        album_artist: song.album_artist.clone(),
        track_number: song.track_number,
        disc_number: song.disc_number,
        date: song.date.clone(),
        release_date: song.release_date.clone(),
        genre: song.genre.clone(),
        lyrics: None,
        explicit: song.explicit,
        bpm: song.bpm,
        duration_seconds: song.duration_seconds,
        artwork_base64: None,
        updated_at: song.updated_at.clone(),
        ..SyncSongData::default()
    };
    if let Some(analysis) = sync_repo::get_song_analysis(&state.music_db, song.id).await? {
        let beat_times_text = gzip_convert_decode(analysis.beat_times_json.as_ref());
        data.beat_times = Some(parse_beat_times(beat_times_text.as_deref()));
        data.segment_features_json = gzip_convert_decode(analysis.segment_features_json.as_ref());
        data.similar_beats_json = gzip_convert_decode(analysis.similar_beats_json.as_ref());
        data.beat_metadata_json = gzip_convert_decode(analysis.beat_metadata_json.as_ref());
        data.beat_count = analysis.beat_count;
        data.average_bpm = analysis.average_bpm;
        data.analysis_timestamp = analysis.analysis_timestamp;
        data.analysis_status = analysis.status;
        data.analysis_error_message = analysis.error_message;
    }
    Ok(data)
}

async fn process_song_exchange(
    state: &AppState,
    songs: &[SyncSongData],
    response: &mut SyncExchangeResponse,
) {
    let mut newer_songs = Vec::new();
    for remote in songs {
        let Some(mbid) = remote
            .musicbrainz_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let outcome: Result<(), sqlx::Error> = async {
            let Some(mut local) =
                music_repo::find_song_by_musicbrainz_id(&state.music_db, &mbid).await?
            else {
                response
                    .errors
                    .push(format!("{mbid}: skipped (not found locally)"));
                return Ok(());
            };
            let remote_newer = is_after(remote.updated_at.as_deref(), local.updated_at.as_deref());
            let local_newer = remote.updated_at.is_none()
                || local.updated_at.is_none()
                || is_after(local.updated_at.as_deref(), remote.updated_at.as_deref());
            if remote_newer {
                apply_song_fields(&mut local, remote);
                let (album_id, artist_id) = music_repo::resolve_ids(
                    &state.music_db,
                    local.album.as_deref(),
                    local.album_artist.as_deref(),
                    local.artwork_path.as_deref(),
                    local.release_date.as_deref(),
                    local.artist.as_deref(),
                )
                .await?;
                local.album_id = Some(album_id);
                local.artist_id = Some(artist_id);
                local.updated_at = Some(
                    remote
                        .updated_at
                        .as_deref()
                        .and_then(normalize_local_dt)
                        .unwrap_or_else(sync_repo::now_local_iso),
                );
                if remote.beat_times.is_some() || remote.average_bpm.is_some() {
                    let update = build_analysis_update(remote);
                    sync_repo::apply_song_analysis_sync(&state.music_db, local.id, &update).await?;
                }
                music_repo::update_song(&state.music_db, &local).await?;
                if let Err(e) = sync_repo::save_song_enrichment_sync(&state.music_db, &local).await
                {
                    warn!(
                        "[SyncExchange] Failed to cache synced metadata for {}: {}",
                        mbid, e
                    );
                }
                response.updated_ids.push(mbid.clone());
            } else if local_newer {
                let local_data = build_sync_data_from_song(state, &local).await?;
                newer_songs.push(local_data);
            }
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            warn!("[SyncExchange] Failed to process song: {}: {}", mbid, e);
            response.errors.push(format!("{mbid}: {e}"));
        }
    }
    response.songs = Some(newer_songs);
}

// ---------------------------------------------------------------- videos

fn json_list_to_sync(raw: Option<&str>) -> Option<Vec<String>> {
    raw.map(|text| serde_json::from_str::<Vec<String>>(text).unwrap_or_default())
}

fn json_list_to_text(values: &Option<Vec<String>>) -> Option<String> {
    values
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()))
}

async fn find_series_for_video(
    state: &AppState,
    video: &VideoRow,
) -> Result<Option<video_repo::SeriesRow>, sqlx::Error> {
    match video.series_id {
        Some(id) => video_repo::find_series(&state.video_db, id).await,
        None => Ok(None),
    }
}

pub(crate) async fn apply_video_from_sync(
    state: &AppState,
    remote: &SyncVideoData,
    local: &mut VideoRow,
) -> Result<(), sqlx::Error> {
    // Episode-level fields always go to Video.
    if let Some(v) = &remote.title {
        local.title = Some(v.clone());
    }
    if let Some(v) = &remote.series_title {
        local.series_title = Some(v.clone());
    }
    if let Some(v) = &remote.episode_title {
        local.episode_title = Some(v.clone());
    }
    if let Some(v) = &remote.video_type {
        local.video_type = Some(v.clone());
    }
    if let Some(v) = remote.season_number {
        local.season_number = Some(v);
    }
    if let Some(v) = remote.episode_number {
        local.episode_number = Some(v);
    }
    if let Some(v) = remote.release_year {
        local.release_year = Some(v);
    }
    if let Some(v) = remote.user_rating {
        local.user_rating = v;
    }
    if let Some(v) = &remote.collection_name {
        local.collection_name = Some(v.clone());
    }
    if let Some(v) = remote.favorite {
        local.favorite = v;
    }
    if let Some(v) = remote.date_modified.as_deref() {
        local.date_modified = Some(normalize_local_dt(v).unwrap_or_else(|| v.to_string()));
    }

    let series = find_series_for_video(state, local).await?;
    if let Some(s) = series {
        let series_id = s.id;
        let mut fields = SeriesFields::from_row(&s);
        if let Some(v) = &remote.description {
            fields.description = Some(v.clone());
        }
        if let Some(v) = &remote.tagline {
            fields.tagline = Some(v.clone());
        }
        if let Some(v) = &remote.overview {
            fields.overview = Some(v.clone());
        }
        if let Some(v) = remote.imdb_rating {
            fields.imdb_rating = Some(v);
        }
        if let Some(v) = remote.tmdb_rating {
            fields.tmdb_rating = Some(v);
        }
        if let Some(v) = remote.metacritic_rating {
            fields.metacritic_rating = Some(v);
        }
        if let Some(v) = &remote.mpaa_rating {
            fields.mpaa_rating = Some(v.clone());
        }
        if let Some(v) = json_list_to_text(&remote.genres) {
            fields.genres_json = Some(v);
        }
        if let Some(v) = json_list_to_text(&remote.directors) {
            fields.directors_json = Some(v);
        }
        if let Some(v) = json_list_to_text(&remote.writers) {
            fields.writers_json = Some(v);
        }
        if let Some(v) = json_list_to_text(&remote.cast_list) {
            fields.cast_json = Some(v);
        }
        if let Some(v) = &remote.original_language {
            fields.original_language = Some(v.clone());
        }
        if let Some(v) = remote.runtime_mins {
            fields.runtime_mins = Some(v);
        }
        if let Some(v) = &remote.status {
            fields.status = Some(v.clone());
        }
        if let Some(v) = &remote.imdb_id {
            fields.imdb_id = Some(v.clone());
        }
        if let Some(v) = &remote.tmdb_id
            && let Ok(parsed) = v.trim().parse::<i32>()
        {
            fields.tmdb_id = Some(parsed as i64);
        }
        if let Some(v) = &remote.hero_path {
            fields.hero_path = Some(v.clone());
        }
        video_repo::update_series_fields(&state.video_db, series_id, &fields).await?;
    } else {
        if let Some(v) = &remote.description {
            local.description = Some(v.clone());
        }
        if let Some(v) = &remote.tagline {
            local.tagline = Some(v.clone());
        }
        if let Some(v) = &remote.overview {
            local.overview = Some(v.clone());
        }
        if let Some(v) = remote.imdb_rating {
            local.imdb_rating = v;
        }
        if let Some(v) = remote.tmdb_rating {
            local.tmdb_rating = v;
        }
        if let Some(v) = remote.metacritic_rating {
            local.metacritic_rating = Some(v);
        }
        if let Some(v) = &remote.mpaa_rating {
            local.mpaa_rating = Some(v.clone());
        }
        if let Some(v) = json_list_to_text(&remote.genres) {
            local.genres_json = Some(v);
        }
        if let Some(v) = json_list_to_text(&remote.directors) {
            local.directors_json = Some(v);
        }
        if let Some(v) = json_list_to_text(&remote.writers) {
            local.writers_json = Some(v);
        }
        if let Some(v) = json_list_to_text(&remote.cast_list) {
            local.cast_json = Some(v);
        }
        if let Some(v) = &remote.original_language {
            local.original_language = Some(v.clone());
        }
        if let Some(v) = remote.runtime_mins {
            local.runtime_mins = Some(v);
        }
        if let Some(v) = &remote.status {
            local.status = Some(v.clone());
        }
        if let Some(v) = &remote.imdb_id {
            local.imdb_id = Some(v.clone());
        }
        if let Some(v) = &remote.tmdb_id {
            local.tmdb_id = Some(v.clone());
        }
        if let Some(v) = &remote.hero_path {
            local.hero_path = Some(v.clone());
        }
    }
    video_repo::update_video(&state.video_db, local).await?;
    Ok(())
}

pub(crate) async fn build_sync_video_from_local(
    state: &AppState,
    video: &VideoRow,
) -> Result<SyncVideoData, sqlx::Error> {
    let mut data = SyncVideoData {
        video_id: Some(video.id),
        title: video.title.clone(),
        series_title: video.series_title.clone(),
        episode_title: video.episode_title.clone(),
        video_type: video.video_type.clone(),
        season_number: video.season_number,
        episode_number: video.episode_number,
        user_rating: Some(video.user_rating),
        collection_name: video.collection_name.clone(),
        favorite: Some(video.favorite),
        date_modified: video.date_modified.clone(),
        ..SyncVideoData::default()
    };
    if let Some(s) = find_series_for_video(state, video).await? {
        data.description = s.description.clone();
        data.tagline = s.tagline.clone();
        data.overview = s.overview.clone();
        data.imdb_rating = s.imdb_rating;
        data.tmdb_rating = s.tmdb_rating;
        data.metacritic_rating = s.metacritic_rating;
        data.mpaa_rating = s.mpaa_rating.clone();
        data.genres = json_list_to_sync(s.genres_json.as_deref());
        data.directors = json_list_to_sync(s.directors_json.as_deref());
        data.writers = json_list_to_sync(s.writers_json.as_deref());
        data.cast_list = json_list_to_sync(s.cast_json.as_deref());
        data.original_language = s.original_language.clone();
        data.runtime_mins = s.runtime_mins;
        data.status = s.status.clone();
        data.imdb_id = s.imdb_id.clone();
        data.tmdb_id = s.tmdb_id.map(|v| v.to_string());
        data.hero_path = s.hero_path.clone();
        data.release_year = s.release_year;
    }
    Ok(data)
}

async fn process_video_exchange(
    state: &AppState,
    videos: &[SyncVideoData],
    response: &mut SyncExchangeResponse,
) {
    let mut newer_videos = Vec::new();
    for remote in videos {
        let Some(video_id) = remote.video_id else {
            continue;
        };
        let outcome: Result<(), sqlx::Error> = async {
            let Some(mut local) = video_repo::find_video(&state.video_db, video_id).await? else {
                debug!(
                    "[SyncExchange] Video {} not found locally, skipping",
                    video_id
                );
                return Ok(());
            };
            if is_after(
                remote.date_modified.as_deref(),
                local.date_modified.as_deref(),
            ) {
                apply_video_from_sync(state, remote, &mut local).await?;
                response.updated_ids.push(video_id.to_string());
            } else if remote.date_modified.is_none()
                || local.date_modified.is_none()
                || is_after(
                    local.date_modified.as_deref(),
                    remote.date_modified.as_deref(),
                )
            {
                let local_data = build_sync_video_from_local(state, &local).await?;
                newer_videos.push(local_data);
            }
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            warn!(
                "[SyncExchange] Failed to process video: {}: {}",
                video_id, e
            );
        }
    }
    response.videos = Some(newer_videos);
}

// ---------------------------------------------------------------- collections

async fn process_collection_exchange(
    state: &AppState,
    collections: &[SyncCollectionData],
    response: &mut SyncExchangeResponse,
) {
    let newer_collections: Vec<SyncCollectionData> = Vec::new();
    for remote in collections {
        let Some(collection_id) = remote.collection_id else {
            continue;
        };
        let outcome: Result<(), sqlx::Error> = async {
            let Some(mut local) =
                sync_repo::find_collection_for_sync(&state.video_db, collection_id).await?
            else {
                debug!(
                    "[SyncExchange] Collection {} not found locally, skipping",
                    collection_id
                );
                return Ok(());
            };
            if let Some(v) = &remote.name {
                local.name = Some(v.clone());
            }
            if let Some(v) = &remote.description {
                local.description = Some(v.clone());
            }
            if let Some(v) = remote.is_public {
                local.is_public = v;
            }
            if let Some(v) = remote.cover_video_id {
                local.cover_video_id = Some(v);
            }
            local.sort_order = remote.sort_order;
            sync_repo::update_collection_for_sync(&state.video_db, &local).await?;
            response.updated_ids.push(collection_id.to_string());
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            warn!(
                "[SyncExchange] Failed to process collection: {}: {}",
                collection_id, e
            );
        }
    }
    response.collections = Some(newer_collections);
}

// ---------------------------------------------------------------- subtitles

async fn process_subtitle_exchange(
    state: &AppState,
    subtitles: &[SyncSubtitleData],
    response: &mut SyncExchangeResponse,
) {
    let newer_subtitles: Vec<SyncSubtitleData> = Vec::new();
    for remote in subtitles {
        let Some(track_id) = remote.track_id else {
            continue;
        };
        let outcome: Result<(), sqlx::Error> = async {
            let mut existing = video_repo::find_subtitle_track(&state.video_db, track_id).await?;
            if existing.is_none()
                && let Some(full_path) = remote
                    .full_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            {
                existing =
                    sync_repo::find_subtitle_track_by_full_path(&state.video_db, full_path).await?;
            }
            if let Some(mut track) = existing {
                if let Some(v) = &remote.language_code {
                    track.language_code = Some(v.clone());
                }
                if let Some(v) = &remote.language_name {
                    track.language_name = Some(v.clone());
                }
                if let Some(v) = &remote.display_name {
                    track.display_name = Some(v.clone());
                }
                if let Some(v) = &remote.format {
                    track.format = Some(v.clone());
                }
                track.is_forced = remote.is_forced;
                track.is_sdh = remote.is_sdh;
                track.is_default = remote.is_default;
                track.is_manual = Some(remote.is_manual);
                track.is_active = remote.is_active;
                sync_repo::update_subtitle_track_sync(
                    &state.video_db,
                    track.id,
                    track.language_code.as_deref(),
                    track.language_name.as_deref(),
                    track.display_name.as_deref(),
                    track.format.as_deref(),
                    track.is_forced,
                    track.is_sdh,
                    track.is_default,
                    remote.is_manual,
                    remote.is_active,
                )
                .await?;
                response.updated_ids.push(track.id.to_string());
            } else {
                let video_id = match remote.video_id {
                    Some(vid) => video_repo::find_video(&state.video_db, vid)
                        .await?
                        .map(|_| vid),
                    None => None,
                };
                sync_repo::insert_subtitle_track_sync(
                    &state.video_db,
                    video_id,
                    remote.filename.as_deref(),
                    remote.full_path.as_deref(),
                    remote.format.as_deref(),
                    remote.file_size,
                    remote.language_code.as_deref(),
                    remote.language_name.as_deref(),
                    remote.display_name.as_deref(),
                    remote.is_forced,
                    remote.is_sdh,
                    remote.is_default,
                    remote.is_manual,
                    remote.is_active,
                )
                .await?;
                // Java's merge() on a freshly constructed track leaves its
                // id null, so the response falls back to the remote trackId.
                response.updated_ids.push(track_id.to_string());
            }
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            warn!(
                "[SyncExchange] Failed to process subtitle track: {}: {}",
                track_id, e
            );
        }
    }
    response.subtitles = Some(newer_subtitles);
}

// ---------------------------------------------------------------- entry point

pub(crate) fn log_exchange_entered(request: Option<&SyncExchangeRequest>) {
    match request {
        None => tracing::info!(
            "[SyncExchange] exchange() entered — songs=null videos=null collections=null type=null"
        ),
        Some(req) => {
            let songs = req
                .songs
                .as_ref()
                .map(|v| v.len().to_string())
                .unwrap_or_else(|| "null".to_string());
            let videos = req
                .videos
                .as_ref()
                .map(|v| v.len().to_string())
                .unwrap_or_else(|| "null".to_string());
            let collections = req
                .collections
                .as_ref()
                .map(|v| v.len().to_string())
                .unwrap_or_else(|| "null".to_string());
            let sync_type = if req.sync_type.is_empty() {
                "ALL".to_string()
            } else {
                req.sync_type.clone()
            };
            tracing::info!(
                "[SyncExchange] exchange() entered — songs={} videos={} collections={} type={}",
                songs,
                videos,
                collections,
                sync_type
            );
        }
    }
}

pub async fn exchange(
    state: &AppState,
    request: &SyncExchangeRequest,
) -> Result<SyncExchangeResponse, String> {
    log_exchange_entered(Some(request));
    let mut response = SyncExchangeResponse::default();
    if let Some(songs) = &request.songs
        && !songs.is_empty()
    {
        process_song_exchange(state, songs, &mut response).await;
    }
    if let Some(videos) = &request.videos
        && !videos.is_empty()
    {
        process_video_exchange(state, videos, &mut response).await;
    }
    if let Some(subtitles) = &request.subtitles
        && !subtitles.is_empty()
    {
        process_subtitle_exchange(state, subtitles, &mut response).await;
    }
    if let Some(collections) = &request.collections
        && !collections.is_empty()
    {
        process_collection_exchange(state, collections, &mut response).await;
    }
    Ok(response)
}

pub fn empty_response() -> SyncExchangeResponse {
    SyncExchangeResponse::default()
}

/// Helper used by remote-sync code: converting a request body value into the
/// typed request, accepting JSON `null`.
pub fn parse_request(body: &[u8]) -> Result<Option<SyncExchangeRequest>, String> {
    let text = std::str::from_utf8(body).map_err(|e| format!("Invalid UTF-8 body: {e}"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value::<SyncExchangeRequest>(value)
        .map(Some)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_converter_roundtrips_raw_and_compressed() {
        let small = "[]";
        let encoded = gzip_convert_encode(Some(small)).unwrap();
        assert_eq!(encoded[0], 0x00);
        assert_eq!(gzip_convert_decode(Some(&encoded)).as_deref(), Some(small));

        let long = serde_json::to_string(&vec![1.25_f64; 200]).unwrap();
        let encoded = gzip_convert_encode(Some(&long)).unwrap();
        assert_eq!(encoded[0], 0x01);
        assert_eq!(
            gzip_convert_decode(Some(&encoded)).as_deref(),
            Some(long.as_str())
        );
        assert!(gzip_convert_encode(None).is_none());
        assert!(gzip_convert_decode(None).is_none());
        assert!(gzip_convert_decode(Some(&vec![])).is_none());
    }

    #[test]
    fn timestamp_compare_helpers() {
        assert!(is_after(
            Some("2026-01-02T00:00:00.000"),
            Some("2026-01-01T00:00:00.000")
        ));
        assert!(!is_after(
            Some("2026-01-01T00:00:00"),
            Some("2026-01-01T00:00:00.000")
        ));
        assert!(!is_after(None, Some("2026-01-01T00:00:00")));
        assert_eq!(
            normalize_local_dt("2026-01-01T00:00:00").as_deref(),
            Some("2026-01-01T00:00:00.000")
        );
    }

    #[test]
    fn parse_request_accepts_null_and_defaults() {
        assert!(parse_request(b"null").unwrap().is_none());
        assert!(parse_request(b"").unwrap().is_none());
        let req = parse_request(br#"{"songs":[{"musicbrainzId":"mb-1","title":"T"}]}"#)
            .unwrap()
            .unwrap();
        assert_eq!(req.sync_type, "");
        assert_eq!(req.sync_type_or_default(), "ALL");
        assert_eq!(
            req.songs.unwrap()[0].musicbrainz_id.as_deref(),
            Some("mb-1")
        );
    }

    #[test]
    fn sync_models_serialize_camel_case_fields() {
        let video = SyncVideoData {
            video_id: Some(5),
            video_type: Some("movie".into()),
            cast_list: Some(vec!["A".into()]),
            ..SyncVideoData::default()
        };
        let value = serde_json::to_value(&video).unwrap();
        assert_eq!(value["videoId"], 5);
        assert_eq!(value["type"], "movie");
        assert_eq!(value["cast"][0], "A");
        let empty = serde_json::to_value(SyncExchangeResponse::default()).unwrap();
        assert_eq!(empty["updatedIds"], serde_json::json!([]));
        assert_eq!(empty["createdIds"], serde_json::json!([]));
        assert!(empty["songs"].is_null());
    }
}
