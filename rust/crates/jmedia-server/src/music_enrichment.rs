//! Music metadata enrichment (port of `Services/MusicEnrichmentService.java` +
//! `Services/FreeMetadataService.java` + `Services/AlbumArtService.java`).
//!
//! External providers (MusicBrainz, AcousticBrainz, Deezer, TheAudioDB) are
//! queried over async reqwest; base URLs can be overridden for offline smoke
//! tests via `MUSICBRAINZ_API_BASE`, `ACOUSTICBRAINZ_API_BASE`,
//! `DEEZER_API_BASE` and `THEAUDIODB_API_BASE`.
//!
//! Current upstream APIs:
//! - AcousticBrainz: `/low-level?recording_ids=<mbid>` returns documents keyed
//!   by recording MBID and submission offset; BPM/key/scale live in
//!   `rhythm`/`tonal` (legacy `?mbid=` is rejected with HTTP 400).
//! - TheAudioDB: the current public free key is `123`; track lookup is
//!   `/123/searchtrack.php?s=<artist>&t=<title>` (album/track thumb), with
//!   `/123/search.php?s=<artist>` as an artist-art fallback. Legacy keys `1`
//!   and `2` return HTTP 404.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jmedia_db::music_repo::{self, SongRow};
use jmedia_db::settings_repo::SettingsRow;
use serde_json::Value;
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::song_enrichment;

const MB_USER_AGENT: &str = "JMedia/1.0 (contact: dev@example.com)";
const ART_USER_AGENT: &str = "JMedia/1.0 (Album Art Downloader)";
const MUSICBRAINZ_MIN_INTERVAL_MS: u64 = 1000;

#[derive(Debug, Clone, Default)]
pub struct EnhancedMetadataResult {
    pub artist: Option<String>,
    pub title: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub artwork_url: Option<String>,
    pub bpm: i64,
    pub is_enriched: bool,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FreeMetadataResult {
    pub artist: Option<String>,
    pub title: Option<String>,
    pub album: Option<String>,
    pub release_date: Option<String>,
    pub track_number: Option<i64>,
    pub album_art_url: Option<String>,
    pub album_art_size: Option<String>,
    pub genres: Vec<String>,
    pub sources: Vec<String>,
    pub confidence: f64,
}

impl FreeMetadataResult {
    pub fn has_album_art(&self) -> bool {
        self.album_art_url
            .as_deref()
            .map(|u| !u.is_empty())
            .unwrap_or(false)
    }

    pub fn has_genres(&self) -> bool {
        !self.genres.is_empty()
    }

    pub fn is_enriched(&self) -> bool {
        self.has_album_art()
            || self.has_genres()
            || self
                .release_date
                .as_deref()
                .map(|d| !d.is_empty())
                .unwrap_or(false)
            || self
                .album
                .as_deref()
                .map(|a| !a.is_empty())
                .unwrap_or(false)
    }

    fn deduplicate_genres(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.genres.retain(|genre| seen.insert(genre.clone()));
    }
}

#[derive(Debug, Clone, Default)]
struct MbEnhancedResult {
    mbid: Option<String>,
    genre: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct AcousticResult {
    bpm: i64,
    key: Option<String>,
    key_scale: Option<String>,
    #[allow(dead_code)]
    danceability: f64,
    energy: f64,
}

#[derive(Debug, Clone, Default)]
struct DeezerEnhancedResult {
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    artwork_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct TheAudioDbEnhancedResult {
    artwork_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct FreeMbData {
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    release_date: Option<String>,
    track_number: Option<i64>,
    genres: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct FreeDeezerData {
    #[allow(dead_code)]
    artist: Option<String>,
    album_art_url: Option<String>,
    album_art_size: Option<String>,
    genres: Vec<String>,
}

impl FreeDeezerData {
    fn has_album_art(&self) -> bool {
        self.album_art_url
            .as_deref()
            .map(|u| !u.is_empty())
            .unwrap_or(false)
    }

    fn has_genres(&self) -> bool {
        !self.genres.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
struct FreeAudioDbData {
    album_art_url: Option<String>,
    album_art_size: Option<String>,
}

pub struct MusicEnrichmentService {
    client: reqwest::Client,
    last_mb: Mutex<Option<Instant>>,
}

impl Default for MusicEnrichmentService {
    fn default() -> Self {
        Self::new()
    }
}

fn now_marker() -> Option<Instant> {
    Some(Instant::now())
}

impl MusicEnrichmentService {
    pub fn new() -> Self {
        let client = match reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                error!("Failed to build music enrichment HTTP client: {}", e);
                reqwest::Client::new()
            }
        };
        Self {
            client,
            last_mb: Mutex::new(None),
        }
    }

    fn setting_enabled(value: Option<bool>) -> bool {
        value == Some(true)
    }

    fn genre_missing(song: &SongRow) -> bool {
        match song.genre.as_deref() {
            None => true,
            Some(g) => g.trim().is_empty() || g == "Unknown Genre",
        }
    }

    async fn save_song_logged(pool: &SqlitePool, song: &mut SongRow) {
        if let Err(e) = music_repo::save_song(pool, song).await {
            error!("Failed to save enriched song {}: {}", song.id, e);
        }
    }

    async fn rate_limit_musicbrainz(&self) {
        let wait = {
            let mut guard = match self.last_mb.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("MusicBrainz rate-limit lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            let now = Instant::now();
            let wait = guard
                .map(|last| {
                    Duration::from_millis(MUSICBRAINZ_MIN_INTERVAL_MS)
                        .saturating_sub(now.saturating_duration_since(last))
                })
                .unwrap_or(Duration::ZERO);
            *guard = now_marker();
            wait
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    async fn http_get_json(
        &self,
        url: &str,
        timeout_secs: u64,
        user_agent: &str,
    ) -> Result<(u16, Option<Value>), String> {
        let request = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, user_agent)
            .header(reqwest::header::ACCEPT, "application/json");
        let response =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), request.send()).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err(format!("request timed out after {timeout_secs}s")),
            };
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| format!("failed to read response: {e}"))?;
        let json = serde_json::from_str::<Value>(&text).ok();
        Ok((status, json))
    }

    // ------------------------------------------------------------ download

    pub async fn download_artwork(&self, artwork_url: &str) -> Option<Vec<u8>> {
        if artwork_url.trim().is_empty() {
            warn!("Empty image URL provided");
            return None;
        }
        info!("Downloading album art from: {}", artwork_url);
        let request = self
            .client
            .get(artwork_url)
            .header(reqwest::header::USER_AGENT, ART_USER_AGENT)
            .header(reqwest::header::ACCEPT, "image/*");
        let response = match tokio::time::timeout(Duration::from_secs(30), request.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                error!(
                    "Failed to convert album art URL to base64: {}: {}",
                    artwork_url, e
                );
                return None;
            }
            Err(_) => {
                error!(
                    "Timeout downloading artwork from: {} (30s exceeded)",
                    artwork_url
                );
                return None;
            }
        };
        let status = response.status().as_u16();
        if status != 200 {
            warn!(
                "HTTP error {} downloading album art: {}",
                status, artwork_url
            );
            return None;
        }
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes.to_vec(),
            Err(e) => {
                error!("Error downloading artwork from: {}: {}", artwork_url, e);
                return None;
            }
        };
        if bytes.is_empty() {
            warn!("Failed to download image from: {}", artwork_url);
            return None;
        }
        if !is_valid_image_data(&bytes) {
            warn!("Downloaded data is not a valid image: {}", artwork_url);
            return None;
        }
        info!(
            "Successfully downloaded album art ({} bytes) from: {}",
            bytes.len(),
            artwork_url
        );
        Some(bytes)
    }

    async fn fetch_and_save_artwork(&self, artwork_dir: &Path, url: &str) -> Option<String> {
        let bytes = self.download_artwork(url).await?;
        jmedia_music::artwork::save_artwork_async(artwork_dir, &bytes).await
    }

    // ------------------------------------------------------ provider queries

    async fn search_music_brainz(&self, artist: &str, title: &str) -> Option<MbEnhancedResult> {
        let base = env_base("MUSICBRAINZ_API_BASE", "https://musicbrainz.org/ws/2");
        let encoded_artist = url_encode(artist).replace('+', "%20");
        let encoded_title = url_encode(title).replace('+', "%20");
        let query = format!("artist:{encoded_artist} AND recording:{encoded_title}");
        let encoded_query = url_encode(&query);
        let url = format!("{base}/recording?query={encoded_query}&fmt=json&limit=1");
        self.rate_limit_musicbrainz().await;
        let mut retry = 0u32;
        let mut last_error: Option<String> = None;
        while retry < 3 {
            match self.http_get_json(&url, 15, MB_USER_AGENT).await {
                Ok((200, Some(json))) => return parse_mb_enhanced(&json),
                Ok((200, None)) => {
                    warn!("Error parsing MusicBrainz response");
                    return None;
                }
                Ok((429, _)) => {
                    retry += 1;
                    if retry < 3 {
                        let backoff_ms = 1000u64 * (1u64 << retry);
                        warn!(
                            "MusicBrainz rate limited, retrying in {}ms (attempt {}/2)",
                            backoff_ms, retry
                        );
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        continue;
                    }
                }
                Ok((status, _)) => {
                    warn!(
                        "MusicBrainz API returned status {} for {} - {}",
                        status, artist, title
                    );
                    break;
                }
                Err(e) => {
                    last_error = Some(e);
                    retry += 1;
                    if retry < 3 {
                        let backoff_ms = 1000u64 * (1u64 << retry);
                        warn!(
                            "MusicBrainz request failed (attempt {}/2), retrying in {}ms: {}",
                            retry,
                            backoff_ms,
                            last_error.as_deref().unwrap_or("")
                        );
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    }
                }
            }
        }
        if let Some(e) = last_error
            && retry >= 3
        {
            debug!(
                "Error querying MusicBrainz for {} - {} after 3 retries: {}",
                artist, title, e
            );
        }
        None
    }

    async fn get_acoustic_brainz(&self, mbid: &str) -> Option<AcousticResult> {
        let base = env_base(
            "ACOUSTICBRAINZ_API_BASE",
            "https://acousticbrainz.org/api/v1",
        );
        let url = format!("{base}/low-level?recording_ids={}", url_encode(mbid));
        match self.http_get_json(&url, 15, MB_USER_AGENT).await {
            Ok((200, Some(json))) => {
                let parsed = parse_acoustic(&json);
                if parsed.is_none() {
                    debug!("No AcousticBrainz low-level data for MBID: {}", mbid);
                }
                parsed
            }
            Ok((200, None)) => {
                warn!("Error parsing AcousticBrainz response");
                None
            }
            Ok((status, _)) => {
                warn!(
                    "AcousticBrainz API returned status {} for MBID: {}",
                    status, mbid
                );
                None
            }
            Err(e) => {
                error!("Error querying AcousticBrainz for MBID: {}: {}", mbid, e);
                None
            }
        }
    }

    async fn search_deezer(&self, artist: &str, title: &str) -> Option<DeezerEnhancedResult> {
        let base = env_base("DEEZER_API_BASE", "https://api.deezer.com");
        let query = format!("{artist} {title}");
        let url = format!("{base}/search/track/?q={}&limit=5", url_encode(&query));
        match self.http_get_json(&url, 15, MB_USER_AGENT).await {
            Ok((200, Some(json))) => parse_enhanced_deezer(&json),
            Ok((200, None)) => {
                warn!("Error parsing Deezer response");
                None
            }
            Ok((status, _)) => {
                warn!(
                    "Deezer API returned status {} for {} - {}",
                    status, artist, title
                );
                None
            }
            Err(e) => {
                error!("Error querying Deezer for {} - {}: {}", artist, title, e);
                None
            }
        }
    }

    async fn search_the_audio_db(
        &self,
        artist: &str,
        title: &str,
    ) -> Option<TheAudioDbEnhancedResult> {
        let base = env_base(
            "THEAUDIODB_API_BASE",
            "https://www.theaudiodb.com/api/v1/json",
        );
        let track_url = format!(
            "{base}/123/searchtrack.php?s={}&t={}",
            url_encode(artist),
            url_encode(title)
        );
        match self.http_get_json(&track_url, 15, MB_USER_AGENT).await {
            Ok((200, Some(json))) => {
                if let Some(result) = parse_enhanced_theaudiodb(&json) {
                    return Some(result);
                }
                debug!(
                    "TheAudioDB track search had no artwork for {} - {}",
                    artist, title
                );
            }
            Ok((200, None)) => {
                warn!(
                    "Error parsing TheAudioDB track response for {} - {}",
                    artist, title
                );
            }
            Ok((404, _)) => {
                debug!("TheAudioDB track not found for {} - {}", artist, title);
            }
            Ok((status, _)) => {
                warn!(
                    "TheAudioDB track API returned status {} for {} - {}",
                    status, artist, title
                );
            }
            Err(e) => {
                error!(
                    "Error querying TheAudioDB track endpoint for {} - {}: {}",
                    artist, title, e
                );
            }
        }

        let artist_url = format!("{base}/123/search.php?s={}", url_encode(artist));
        match self.http_get_json(&artist_url, 15, MB_USER_AGENT).await {
            Ok((200, Some(json))) => {
                if let Some(result) = parse_enhanced_theaudiodb(&json) {
                    return Some(result);
                }
                debug!("TheAudioDB artist search had no artwork for {}", artist);
            }
            Ok((200, None)) => {
                warn!("Error parsing TheAudioDB artist response for {}", artist);
            }
            Ok((404, _)) => {
                debug!("TheAudioDB artist not found for {}", artist);
            }
            Ok((status, _)) => {
                warn!(
                    "TheAudioDB artist API returned status {} for {}",
                    status, artist
                );
            }
            Err(e) => {
                error!(
                    "Error querying TheAudioDB artist endpoint for {}: {}",
                    artist, e
                );
            }
        }
        None
    }

    // ------------------------------------------------------------- enrichSong

    pub async fn enrich_song(
        &self,
        music_db: &SqlitePool,
        artwork_dir: &Path,
        settings: &SettingsRow,
        song_id: i64,
        overwrite_basic_info: bool,
    ) {
        let mut song = match music_repo::find_song(music_db, song_id).await {
            Ok(Some(song)) => song,
            Ok(None) => {
                info!(
                    "Song {} no longer exists (deleted concurrently), skipping enrichment",
                    song_id
                );
                return;
            }
            Err(e) => {
                error!("Failed to load song {} for enrichment: {}", song_id, e);
                return;
            }
        };
        let artist = song.artist.clone();
        let title = song.title.clone();
        let artist_ok = artist
            .as_deref()
            .map(|a| !a.trim().is_empty())
            .unwrap_or(false);
        let title_ok = title
            .as_deref()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);
        if !artist_ok || !title_ok {
            debug!(
                "Cannot enrich song without artist and title: {}",
                song.path.as_deref().unwrap_or("")
            );
            return;
        }
        let artist_str = artist.clone().unwrap_or_default();
        let title_str = title.clone().unwrap_or_default();

        let mut cache_applied = false;
        if !overwrite_basic_info {
            match song_enrichment::apply_song_enrichment(music_db, &mut song).await {
                Ok(applied) => cache_applied = applied,
                Err(e) => warn!(
                    "Failed to apply cached enrichment for {} - {}: {}",
                    artist_str, title_str, e
                ),
            }
        }

        if !Self::setting_enabled(settings.enable_metadata_enrichment) {
            info!(
                "Metadata enrichment disabled by user settings, skipping for: {} - {}",
                artist_str, title_str
            );
            if cache_applied {
                Self::save_song_logged(music_db, &mut song).await;
            }
            return;
        }

        let needs_music_brainz = song.musicbrainz_id.is_none();
        let needs_acoustic_brainz = song.musicbrainz_id.is_some()
            && (song.bpm <= 0
                || song
                    .genre
                    .as_deref()
                    .map(|g| g.trim().is_empty())
                    .unwrap_or(true));
        let needs_deezer = !song.has_artwork() || Self::genre_missing(&song);
        let needs_the_audio_db = !song.has_artwork();
        if !needs_music_brainz
            && !needs_acoustic_brainz
            && !needs_deezer
            && !needs_the_audio_db
            && !overwrite_basic_info
        {
            if cache_applied {
                Self::save_song_logged(music_db, &mut song).await;
            }
            return;
        }

        if needs_music_brainz {
            if !Self::setting_enabled(settings.music_brainz_enabled) {
                info!(
                    "MusicBrainz disabled by user settings, skipping for: {} - {}",
                    artist_str, title_str
                );
            } else {
                if let Some(result) = self.search_music_brainz(&artist_str, &title_str).await {
                    let mut changed = false;
                    if let Some(mbid) = result.mbid {
                        song.musicbrainz_id = Some(mbid);
                        changed = true;
                    }
                    if let Some(genre) = nonblank(result.genre)
                        && Self::genre_missing(&song)
                    {
                        song.genre = Some(genre);
                        changed = true;
                    }
                    if changed {
                        Self::save_song_logged(music_db, &mut song).await;
                        info!(
                            "Enriched song from MusicBrainz: {} - {}",
                            artist_str, title_str
                        );
                    }
                }
                tokio::time::sleep(Duration::from_millis(1000)).await;
            }
        }

        if let Some(mbid) = song.musicbrainz_id.clone()
            && (song.bpm <= 0 || overwrite_basic_info)
        {
            if !Self::setting_enabled(settings.acoustic_brainz_enabled) {
                info!(
                    "AcousticBrainz disabled by user settings, skipping for MBID: {}",
                    mbid
                );
            } else {
                if let Some(result) = self.get_acoustic_brainz(&mbid).await {
                    let mut changed = false;
                    if result.bpm > 0 {
                        song.bpm = result.bpm;
                        changed = true;
                    }
                    if let Some(key) = nonblank(result.key) {
                        song.musical_key = Some(key);
                        changed = true;
                    }
                    if let Some(key_scale) = nonblank(result.key_scale) {
                        song.key_scale = Some(key_scale);
                        changed = true;
                    }
                    if result.energy > 0.0 {
                        song.energy = Some(result.energy);
                        changed = true;
                    }
                    if changed {
                        Self::save_song_logged(music_db, &mut song).await;
                        info!(
                            "Enriched BPM/key from AcousticBrainz for {} - {}",
                            artist_str, title_str
                        );
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        if needs_deezer || overwrite_basic_info {
            if !Self::setting_enabled(settings.deezer_enabled) {
                info!(
                    "Deezer disabled by user settings, skipping for: {} - {}",
                    artist_str, title_str
                );
            } else {
                if let Some(result) = self.search_deezer(&artist_str, &title_str).await {
                    let mut updated = false;
                    if overwrite_basic_info {
                        if let Some(artist) = nonblank(result.artist) {
                            song.artist = Some(artist);
                            updated = true;
                        }
                        if let Some(title) = nonblank(result.title) {
                            song.title = Some(title);
                            updated = true;
                        }
                        if let Some(album) = nonblank(result.album) {
                            song.album = Some(album);
                            updated = true;
                        }
                    }
                    if Self::genre_missing(&song)
                        && let Some(genre) = nonblank(result.genre)
                    {
                        song.genre = Some(genre);
                        updated = true;
                    }
                    if !song.has_artwork()
                        && let Some(url) = nonblank(result.artwork_url)
                        && let Some(saved) = self.fetch_and_save_artwork(artwork_dir, &url).await
                    {
                        song.artwork_path = Some(saved);
                        updated = true;
                    }
                    if updated {
                        Self::save_song_logged(music_db, &mut song).await;
                        info!("Enriched song from Deezer: {} - {}", artist_str, title_str);
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        if (needs_the_audio_db || overwrite_basic_info) && !song.has_artwork() {
            if !Self::setting_enabled(settings.the_audio_db_enabled) {
                info!(
                    "TheAudioDB disabled by user settings, skipping for: {} - {}",
                    artist_str, title_str
                );
            } else {
                if let Some(result) = self.search_the_audio_db(&artist_str, &title_str).await
                    && let Some(url) = nonblank(result.artwork_url)
                    && let Some(saved) = self.fetch_and_save_artwork(artwork_dir, &url).await
                {
                    song.artwork_path = Some(saved);
                    Self::save_song_logged(music_db, &mut song).await;
                    info!(
                        "Enriched artwork from TheAudioDB for {} - {}",
                        artist_str, title_str
                    );
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        if let Err(e) = song_enrichment::save_song_enrichment(music_db, &song).await {
            warn!(
                "Failed to cache enrichment for {} - {}: {}",
                artist_str, title_str, e
            );
        }
    }

    // ---------------------------------------------------------- enrichMetadata

    pub async fn enrich_metadata(
        &self,
        settings: &SettingsRow,
        artist: Option<&str>,
        title: Option<&str>,
    ) -> EnhancedMetadataResult {
        let mut sources: Vec<String> = Vec::new();
        let mut parsed_artist = artist.map(str::to_string);
        let mut parsed_title = title.map(str::to_string);
        let artist_missing = parsed_artist
            .as_deref()
            .map(|a| a.trim().is_empty() || a == "Unknown Artist")
            .unwrap_or(true);
        if artist_missing
            && let Some(title_value) = parsed_title.as_deref()
            && let Some((artist_part, title_part)) = title_value.split_once(" - ")
        {
            let parsed_a = artist_part.trim().to_string();
            let parsed_t = title_part.trim().to_string();
            parsed_artist = Some(parsed_a.clone());
            parsed_title = Some(parsed_t.clone());
            info!("Parsed artist from title: '{}' - '{}'", parsed_a, parsed_t);
        }
        let parsed_artist_str = parsed_artist.as_deref().unwrap_or("");
        let parsed_title_str = parsed_title.as_deref().unwrap_or("");

        if !Self::setting_enabled(settings.enable_metadata_enrichment) {
            info!(
                "Metadata enrichment disabled by user settings, skipping for: {} - {}",
                parsed_artist_str, parsed_title_str
            );
            return EnhancedMetadataResult::default();
        }

        let mut result = EnhancedMetadataResult::default();
        let mut mbid: Option<String> = None;

        if Self::setting_enabled(settings.music_brainz_enabled) {
            if let Some(mb) = self
                .search_music_brainz(parsed_artist_str, parsed_title_str)
                .await
            {
                if let Some(id) = mb.mbid {
                    mbid = Some(id);
                    sources.push("MusicBrainz".to_string());
                }
                if let Some(genre) = nonblank(mb.genre) {
                    result.genre = Some(genre);
                    result.is_enriched = true;
                }
            }
            tokio::time::sleep(Duration::from_millis(1000)).await;
        } else {
            info!(
                "MusicBrainz disabled by user settings, skipping for: {} - {}",
                parsed_artist_str, parsed_title_str
            );
        }

        if Self::setting_enabled(settings.deezer_enabled) {
            if let Some(deezer) = self
                .search_deezer(parsed_artist_str, parsed_title_str)
                .await
            {
                sources.push("Deezer".to_string());
                result.is_enriched = true;
                if let Some(artist) = nonblank(deezer.artist) {
                    result.artist = Some(artist);
                }
                if let Some(title) = nonblank(deezer.title) {
                    result.title = Some(title);
                }
                if let Some(album) = nonblank(deezer.album) {
                    result.album = Some(album);
                }
                if let Some(genre) = nonblank(deezer.genre) {
                    result.genre = Some(genre);
                }
                if let Some(artwork) = nonblank(deezer.artwork_url) {
                    result.artwork_url = Some(artwork);
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        } else {
            info!(
                "Deezer disabled by user settings, skipping for: {} - {}",
                parsed_artist_str, parsed_title_str
            );
        }

        if result
            .artwork_url
            .as_deref()
            .map(|u| u.trim().is_empty())
            .unwrap_or(true)
        {
            if !Self::setting_enabled(settings.the_audio_db_enabled) {
                info!(
                    "TheAudioDB disabled by user settings, skipping for: {} - {}",
                    parsed_artist_str, parsed_title_str
                );
            } else {
                if let Some(ta) = self
                    .search_the_audio_db(parsed_artist_str, parsed_title_str)
                    .await
                    && let Some(artwork) = nonblank(ta.artwork_url)
                {
                    sources.push("TheAudioDB".to_string());
                    result.artwork_url = Some(artwork);
                    result.is_enriched = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        if let Some(mbid) = mbid {
            if !Self::setting_enabled(settings.acoustic_brainz_enabled) {
                info!(
                    "AcousticBrainz disabled by user settings, skipping for MBID: {}",
                    mbid
                );
            } else if let Some(ab) = self.get_acoustic_brainz(&mbid).await
                && ab.bpm > 0
            {
                sources.push("AcousticBrainz".to_string());
                result.bpm = ab.bpm;
                result.is_enriched = true;
            }
        }
        result.sources = sources;
        result
    }

    // ------------------------------------------------------- FreeMetadataService

    async fn free_search_music_brainz(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
    ) -> Option<FreeMbData> {
        let base = env_base("MUSICBRAINZ_API_BASE", "https://musicbrainz.org/ws/2");
        let artist_str = artist.unwrap_or("");
        let title_str = title.unwrap_or("");
        let query = format!(
            "artist:\"{}\" AND title:\"{}\"",
            artist_str.replace(' ', "+"),
            title_str.replace(' ', "+")
        );
        let url = format!("{base}/recording/?query={}&fmt=json", url_encode(&query));
        tokio::time::sleep(Duration::from_millis(1000)).await;
        match self.http_get_json(&url, 30, "JMedia/1.0").await {
            Ok((200, Some(json))) => parse_free_mb(&json),
            Ok((200, None)) => {
                error!("MusicBrainz search failed: invalid JSON response");
                None
            }
            Ok((status, _)) => {
                error!(
                    "MusicBrainz search failed: status {} for {} - {}",
                    status, artist_str, title_str
                );
                None
            }
            Err(e) => {
                error!("MusicBrainz search failed: {}", e);
                None
            }
        }
    }

    async fn free_search_deezer(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
    ) -> Option<FreeDeezerData> {
        let base = env_base("DEEZER_API_BASE", "https://api.deezer.com");
        let artist_str = artist.unwrap_or("");
        let title_str = title.unwrap_or("");
        let query = format!("{artist_str} {title_str}");
        let url = format!("{base}/search/track/?q={}&limit=5", url_encode(&query));
        match self.http_get_json(&url, 30, "JMedia/1.0").await {
            Ok((200, Some(json))) => parse_free_deezer(&json),
            Ok((200, None)) => {
                error!("Deezer search failed: invalid JSON response");
                None
            }
            Ok((status, _)) => {
                error!(
                    "Deezer search failed: status {} for {} - {}",
                    status, artist_str, title_str
                );
                None
            }
            Err(e) => {
                error!("Deezer search failed: {}", e);
                None
            }
        }
    }

    async fn free_search_the_audio_db(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
    ) -> Option<FreeAudioDbData> {
        let base = env_base(
            "THEAUDIODB_API_BASE",
            "https://www.theaudiodb.com/api/v1/json",
        );
        let artist_str = artist.unwrap_or("");
        let title_str = title.unwrap_or("");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let track_url = format!(
            "{base}/123/searchtrack.php?s={}&t={}",
            url_encode(artist_str),
            url_encode(title_str)
        );
        match self.http_get_json(&track_url, 30, "JMedia/1.0").await {
            Ok((200, Some(json))) => {
                if let Some(result) = parse_free_theaudiodb(&json) {
                    return Some(result);
                }
                debug!(
                    "TheAudioDB track search had no artwork for {} - {}",
                    artist_str, title_str
                );
            }
            Ok((200, None)) => {
                error!("TheAudioDB track search failed: invalid JSON response");
            }
            Ok((404, _)) => {
                debug!(
                    "TheAudioDB track not found for {} - {}",
                    artist_str, title_str
                );
            }
            Ok((status, _)) => {
                error!(
                    "TheAudioDB track search failed: status {} for {} - {}",
                    status, artist_str, title_str
                );
            }
            Err(e) => {
                error!("TheAudioDB track search failed: {}", e);
            }
        }

        let artist_url = format!("{base}/123/search.php?s={}", url_encode(artist_str));
        match self.http_get_json(&artist_url, 30, "JMedia/1.0").await {
            Ok((200, Some(json))) => {
                if let Some(result) = parse_free_theaudiodb(&json) {
                    return Some(result);
                }
                debug!("TheAudioDB artist search had no artwork for {}", artist_str);
            }
            Ok((200, None)) => {
                error!("TheAudioDB artist search failed: invalid JSON response");
            }
            Ok((404, _)) => {
                debug!("TheAudioDB artist not found for {}", artist_str);
            }
            Ok((status, _)) => {
                error!(
                    "TheAudioDB artist search failed: status {} for {}",
                    status, artist_str
                );
            }
            Err(e) => {
                error!("TheAudioDB artist search failed: {}", e);
            }
        }
        None
    }

    pub async fn free_enrich_metadata(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
    ) -> FreeMetadataResult {
        let artist_str = artist.unwrap_or("");
        let title_str = title.unwrap_or("");
        info!(
            "Starting metadata enrichment for: {} - {}",
            artist_str, title_str
        );
        let mut result = FreeMetadataResult::default();
        if let Some(mb) = self
            .free_search_music_brainz(Some(artist_str), Some(title_str))
            .await
        {
            result.artist = mb.artist;
            result.title = mb.title;
            result.release_date = mb.release_date;
            result.track_number = mb.track_number;
            result.album = mb.album;
            result.genres.extend(mb.genres);
            result.sources.push("MusicBrainz".to_string());
            result.confidence = 0.9;
            info!(
                "Found MusicBrainz data: {} - {}",
                result.artist.as_deref().unwrap_or(""),
                result.title.as_deref().unwrap_or("")
            );
        }
        if let Some(deezer) = self
            .free_search_deezer(Some(artist_str), Some(title_str))
            .await
        {
            if deezer.has_album_art() && !result.has_album_art() {
                result.album_art_url = deezer.album_art_url.clone();
                result.album_art_size = deezer.album_art_size.clone();
                result.sources.push("Deezer (Art)".to_string());
                info!("Added album art from Deezer");
            }
            if deezer.has_genres() {
                result.genres.extend(deezer.genres);
                result.sources.push("Deezer (Genres)".to_string());
            }
        }
        if !result.has_album_art()
            && let Some(adb) = self
                .free_search_the_audio_db(Some(artist_str), Some(title_str))
                .await
        {
            result.album_art_url = adb.album_art_url;
            result.album_art_size = adb.album_art_size;
            result.sources.push("TheAudioDB (Art)".to_string());
            info!("Added backup album art from TheAudioDB");
        }
        result.deduplicate_genres();
        if result.is_enriched() {
            info!(
                "Successfully enriched metadata for {} - {}",
                artist_str, title_str
            );
        } else {
            warn!(
                "Could not enrich metadata for {} - {}",
                artist_str, title_str
            );
        }
        result
    }
}

// ---------------------------------------------------------------- pure helpers

fn env_base(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.trim_end_matches('/').to_string())
}

/// Java `URLEncoder.encode(value, UTF_8)` semantics (`+` for spaces, `*` kept).
pub fn url_encode(input: &str) -> String {
    let mut out = String::new();
    for b in input.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn nonblank(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn nonblank_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
}

fn number_as_f64(value: Option<&Value>) -> f64 {
    match value {
        Some(v) => v
            .as_f64()
            .or_else(|| v.as_i64().map(|n| n as f64))
            .unwrap_or(0.0),
        None => 0.0,
    }
}

fn parse_mb_enhanced(json: &Value) -> Option<MbEnhancedResult> {
    let recording = json.get("recordings")?.as_array()?.first()?;
    let mbid = string_field(recording, "id");
    let mut genre = None;
    let mut max_count = 0i64;
    if let Some(tags) = recording.get("tags").and_then(Value::as_array) {
        for tag in tags {
            let name = tag.get("name").and_then(Value::as_str).unwrap_or("");
            let count = tag.get("count").and_then(Value::as_i64).unwrap_or(0);
            if count > max_count {
                genre = Some(name.to_string());
                max_count = count;
            }
        }
    }
    Some(MbEnhancedResult { mbid, genre })
}

fn looks_like_genre(tag_name: &str) -> bool {
    let lower = tag_name.to_lowercase();
    !lower.contains("seen live")
        && !lower.contains("acoustic")
        && !lower.contains("instrumental")
        && !lower.contains("demo")
        && tag_name.chars().count() < 30
}

fn parse_free_mb(json: &Value) -> Option<FreeMbData> {
    let recording = json.get("recordings")?.as_array()?.first()?;
    let mut data = FreeMbData::default();
    if let Some(title) = string_field(recording, "title") {
        data.title = Some(title);
    }
    if let Some(credit) = recording
        .get("artist-credit")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        && let Some(artist) = string_field(credit, "name")
    {
        data.artist = Some(artist);
    }
    if let Some(release) = recording
        .get("release-list")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        if let Some(title) = string_field(release, "title") {
            data.album = Some(title);
        }
        if let Some(date) = string_field(release, "date") {
            data.release_date = Some(date);
        }
        if let Some(track_number) = release.get("track-number") {
            data.track_number = Some(track_number.as_i64().unwrap_or(0));
        }
    }
    if let Some(tags) = recording.get("tag-list").and_then(Value::as_array) {
        for tag in tags {
            if let Some(name) = tag.get("name").and_then(Value::as_str)
                && looks_like_genre(name)
            {
                data.genres.push(name.to_string());
            }
        }
    }
    Some(data)
}

fn has_acoustic_sections(value: &Value) -> bool {
    value.get("lowlevel").is_some()
        || value.get("rhythm").is_some()
        || value.get("tonal").is_some()
        || value.get("highlevel").is_some()
}

/// Returns candidate AcousticBrainz JSON documents from either the current
/// `{ "<mbid>": { "<offset>": { "lowlevel": ... } }, "mbid_mapping": {} }`
/// response or a direct/legacy document object.
fn acoustic_documents(json: &Value) -> Vec<&Value> {
    if has_acoustic_sections(json) {
        return vec![json];
    }
    let mut docs = Vec::new();
    let Some(obj) = json.as_object() else {
        return docs;
    };
    for (key, value) in obj {
        if key == "mbid_mapping" {
            continue;
        }
        let Some(inner) = value.as_object() else {
            continue;
        };
        let mut nested: Vec<(&String, &Value)> = inner
            .iter()
            .filter(|(_, v)| has_acoustic_sections(v))
            .collect();
        if nested.is_empty() {
            if has_acoustic_sections(value) {
                docs.push(value);
            }
            continue;
        }
        nested.sort_by_key(|(k, _)| k.parse::<u64>().unwrap_or(u64::MAX));
        docs.extend(nested.into_iter().map(|(_, v)| v));
    }
    docs
}

fn parse_acoustic_document(doc: &Value) -> Option<AcousticResult> {
    let mut bpm = 0i64;
    let mut danceability = 0.0f64;
    let mut energy = 0.0f64;
    let mut key = None;
    let mut key_scale = None;

    if let Some(rhythm) = doc.get("rhythm") {
        if let Some(value) = rhythm.get("bpm") {
            bpm = number_as_f64(Some(value)).round() as i64;
        }
        if let Some(value) = rhythm.get("danceability") {
            danceability = number_as_f64(Some(value));
        }
    }
    if let Some(tonal) = doc.get("tonal") {
        key = nonblank_field(tonal, "key_key");
        key_scale = nonblank_field(tonal, "key_scale");
    }

    // Legacy/simplified payload support (the previous Java port expected these
    // fields under highlevel; real AcousticBrainz documents keep rhythm/tonal
    // separately, which is handled above).
    if let Some(high) = doc.get("highlevel") {
        if bpm == 0 {
            bpm = high
                .get("bpm")
                .and_then(|b| b.get("value"))
                .map(|v| number_as_f64(Some(v)).round() as i64)
                .unwrap_or(0);
        }
        if danceability == 0.0
            && let Some(d) = high.get("danceability")
        {
            danceability = d
                .get("value")
                .map(|v| number_as_f64(Some(v)))
                .unwrap_or(0.0);
            if danceability == 0.0 {
                danceability = d
                    .get("all")
                    .and_then(|a| a.get("danceable"))
                    .map(|v| number_as_f64(Some(v)))
                    .unwrap_or(0.0);
            }
        }
        if energy == 0.0
            && let Some(e) = high.get("energy")
        {
            energy = e
                .get("value")
                .map(|v| number_as_f64(Some(v)))
                .unwrap_or(0.0);
        }
        if key.is_none() {
            key = high
                .get("key_key")
                .and_then(|k| k.get("value"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
        }
        if key_scale.is_none() {
            key_scale = high
                .get("key_scale")
                .and_then(|k| k.get("value"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
        }
    }

    if bpm == 0 && key.is_none() && key_scale.is_none() && danceability == 0.0 && energy == 0.0 {
        return None;
    }
    Some(AcousticResult {
        bpm,
        key,
        key_scale,
        danceability,
        energy,
    })
}

fn parse_acoustic(json: &Value) -> Option<AcousticResult> {
    acoustic_documents(json)
        .into_iter()
        .find_map(parse_acoustic_document)
}

fn parse_enhanced_deezer(json: &Value) -> Option<DeezerEnhancedResult> {
    let track = json.get("data")?.as_array()?.first()?;
    let artist = string_field(track, "artist_name");
    let title = string_field(track, "title");
    let album = track.get("album");
    let album_name = album.and_then(|a| string_field(a, "title"));
    let mut artwork_url = album.and_then(|a| nonblank_field(a, "cover_medium"));
    if artwork_url.is_none() {
        artwork_url = album.and_then(|a| nonblank_field(a, "cover"));
    }
    // Java `parseDeezerResponse` always returns a null genre for the enhanced path.
    Some(DeezerEnhancedResult {
        artist,
        title,
        album: album_name,
        genre: None,
        artwork_url,
    })
}

fn theaudiodb_artwork(json: &Value) -> Option<String> {
    if let Some(track) = json
        .get("track")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
    {
        for key in [
            "strAlbumThumb",
            "strAlbumThumbHQ",
            "strTrackThumb",
            "strArtistThumb",
        ] {
            if let Some(url) = nonblank_field(track, key) {
                return Some(url);
            }
        }
    }
    if let Some(artist) = json
        .get("artists")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
    {
        for key in ["strArtistThumb", "strArtistFanart", "strArtistWideThumb"] {
            if let Some(url) = nonblank_field(artist, key) {
                return Some(url);
            }
        }
    }
    None
}

fn parse_enhanced_theaudiodb(json: &Value) -> Option<TheAudioDbEnhancedResult> {
    let artwork_url = theaudiodb_artwork(json)?;
    Some(TheAudioDbEnhancedResult {
        artwork_url: Some(artwork_url),
    })
}

fn parse_free_deezer(json: &Value) -> Option<FreeDeezerData> {
    let track = json.get("data")?.as_array()?.first()?;
    let artist = track.get("artist").and_then(|a| string_field(a, "name"));
    let mut genres = Vec::new();
    if let Some(genre_list) = track.get("genre").and_then(Value::as_array) {
        for genre in genre_list {
            if let Some(name) = genre.get("name").and_then(Value::as_str) {
                genres.push(name.to_string());
            }
        }
    }
    let album_art_url = track
        .get("album")
        .filter(|album| !album.is_null())
        .and_then(|album| album.get("cover"))
        .filter(|cover| !cover.is_null())
        .and_then(Value::as_str)
        .map(str::to_string);
    let album_art_size = if album_art_url.is_some() {
        Some("medium".to_string())
    } else {
        None
    };
    Some(FreeDeezerData {
        artist,
        album_art_url,
        album_art_size,
        genres,
    })
}

fn parse_free_theaudiodb(json: &Value) -> Option<FreeAudioDbData> {
    let thumb = theaudiodb_artwork(json)?;
    Some(FreeAudioDbData {
        album_art_url: Some(thumb),
        album_art_size: Some("medium".to_string()),
    })
}

pub fn is_valid_image_data(bytes: &[u8]) -> bool {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return true;
    }
    if bytes.len() >= 8 && bytes[0] == 0x89 && &bytes[1..4] == b"PNG" {
        return true;
    }
    if bytes.len() >= 6 && (&bytes[0..4] == b"GIF8") {
        return true;
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return true;
    }
    if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn url_encode_matches_java_url_encoder() {
        assert_eq!(url_encode("a b"), "a+b");
        assert_eq!(url_encode("A-B_C.d*"), "A-B_C.d*");
        assert_eq!(url_encode("x:y/z"), "x%3Ay%2Fz");
    }

    #[test]
    fn parses_music_brainz_enhanced_and_free() {
        let payload = json!({
            "recordings": [{
                "id": "mbid-1",
                "title": "Song",
                "tags": [{"name": "rock", "count": 3}, {"name": "pop", "count": 10}],
                "artist-credit": [{"name": "Artist"}],
                "release-list": [{"title": "Album", "date": "2020-01-02", "track-number": 4}],
                "tag-list": [{"name": "seen live"}, {"name": "Synthwave"}, {"name": "Instrumental"}, {"name": "a very long genre tag that exceeds thirty chars"}]
            }]
        });
        let enhanced = parse_mb_enhanced(&payload).unwrap();
        assert_eq!(enhanced.mbid.as_deref(), Some("mbid-1"));
        assert_eq!(enhanced.genre.as_deref(), Some("pop"));
        let free = parse_free_mb(&payload).unwrap();
        assert_eq!(free.artist.as_deref(), Some("Artist"));
        assert_eq!(free.album.as_deref(), Some("Album"));
        assert_eq!(free.release_date.as_deref(), Some("2020-01-02"));
        assert_eq!(free.track_number, Some(4));
        assert_eq!(free.genres, vec!["Synthwave".to_string()]);
    }

    #[test]
    fn parses_acoustic_and_deezer_payloads() {
        // Current AcousticBrainz `/low-level?recording_ids=` response shape:
        // recording MBID -> submission offset -> document sections.
        let acoustic = json!({
            "62e65242-dec2-48cf-aa37-2621fbbb70a8": {
                "0": {
                    "lowlevel": {"average_loudness": 0.6},
                    "rhythm": {"bpm": 155.933227539, "danceability": 0.71},
                    "tonal": {"key_key": "E", "key_scale": "major"}
                }
            },
            "mbid_mapping": {}
        });
        let parsed = parse_acoustic(&acoustic).unwrap();
        assert_eq!(parsed.bpm, 156);
        assert_eq!(parsed.key.as_deref(), Some("E"));
        assert_eq!(parsed.key_scale.as_deref(), Some("major"));
        assert!((parsed.danceability - 0.71).abs() < 1e-9);

        // Multi-offset responses pick the first usable submission.
        let multi = json!({
            "some-mbid": {
                "1": {"lowlevel": {"average_loudness": 0.4}},
                "0": {
                    "rhythm": {"bpm": 128.4},
                    "tonal": {"key_key": "C#", "key_scale": "minor"}
                }
            },
            "mbid_mapping": {}
        });
        let parsed_multi = parse_acoustic(&multi).unwrap();
        assert_eq!(parsed_multi.bpm, 128);
        assert_eq!(parsed_multi.key.as_deref(), Some("C#"));
        assert_eq!(parsed_multi.key_scale.as_deref(), Some("minor"));

        // Empty mapping means AcousticBrainz has no data for the recording.
        assert!(parse_acoustic(&json!({"mbid_mapping": {}})).is_none());

        let legacy = json!({
            "highlevel": {
                "bpm": {"value": 128.4},
                "danceability": {"value": 0.7},
                "energy": {"value": 0.8},
                "key_key": {"value": "C#"},
                "key_scale": {"value": "minor"}
            }
        });
        let parsed_legacy = parse_acoustic(&legacy).unwrap();
        assert_eq!(parsed_legacy.bpm, 128);
        assert_eq!(parsed_legacy.key.as_deref(), Some("C#"));
        assert_eq!(parsed_legacy.key_scale.as_deref(), Some("minor"));
        assert_eq!(parsed_legacy.energy, 0.8);

        let deezer = json!({
            "data": [{
                "title": "Track",
                "artist_name": "Deezer Artist",
                "artist": {"name": "Deezer Artist"},
                "album": {"title": "Album", "cover": "https://cover", "cover_medium": ""},
                "genre": [{"name": "Dance"}]
            }]
        });
        let enhanced = parse_enhanced_deezer(&deezer).unwrap();
        assert_eq!(enhanced.artist.as_deref(), Some("Deezer Artist"));
        assert_eq!(enhanced.album.as_deref(), Some("Album"));
        assert_eq!(enhanced.artwork_url.as_deref(), Some("https://cover"));
        let free = parse_free_deezer(&deezer).unwrap();
        assert_eq!(free.artist.as_deref(), Some("Deezer Artist"));
        assert_eq!(free.album_art_url.as_deref(), Some("https://cover"));
        assert_eq!(free.genres, vec!["Dance".to_string()]);
    }

    #[test]
    fn parses_theaudiodb_track_and_artist_artwork() {
        let track = json!({
            "track": [{
                "strTrack": "Enter Sandman",
                "strAlbumThumb": null,
                "strAlbumThumbHQ": null,
                "strTrackThumb": "https://r2.theaudiodb.com/images/media/track/thumb/qxpuxt1376583939.jpg"
            }]
        });
        let enhanced = parse_enhanced_theaudiodb(&track).unwrap();
        assert_eq!(
            enhanced.artwork_url.as_deref(),
            Some("https://r2.theaudiodb.com/images/media/track/thumb/qxpuxt1376583939.jpg")
        );
        let free = parse_free_theaudiodb(&track).unwrap();
        assert_eq!(
            free.album_art_url.as_deref(),
            Some("https://r2.theaudiodb.com/images/media/track/thumb/qxpuxt1376583939.jpg")
        );
        assert_eq!(free.album_art_size.as_deref(), Some("medium"));

        let artist = json!({
            "artists": [{
                "strArtist": "Metallica",
                "strArtistThumb": "https://r2.theaudiodb.com/images/media/artist/thumb/4p5mvv1789560553.jpg"
            }]
        });
        let artist_enhanced = parse_enhanced_theaudiodb(&artist).unwrap();
        assert_eq!(
            artist_enhanced.artwork_url.as_deref(),
            Some("https://r2.theaudiodb.com/images/media/artist/thumb/4p5mvv1789560553.jpg")
        );
        let artist_free = parse_free_theaudiodb(&artist).unwrap();
        assert_eq!(
            artist_free.album_art_url.as_deref(),
            Some("https://r2.theaudiodb.com/images/media/artist/thumb/4p5mvv1789560553.jpg")
        );

        assert!(parse_enhanced_theaudiodb(&json!({"track": null})).is_none());
        assert!(parse_free_theaudiodb(&json!({"artists": null})).is_none());
    }

    #[test]
    fn image_validation_checks_magic_bytes() {
        assert!(is_valid_image_data(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(is_valid_image_data(b"\x89PNG\r\n\x1a\nrest"));
        assert!(is_valid_image_data(b"GIF89a"));
        assert!(is_valid_image_data(b"RIFF1234WEBPxxxx"));
        assert!(is_valid_image_data(b"BM1234"));
        assert!(!is_valid_image_data(b"not an image"));
        assert!(!is_valid_image_data(b""));
    }

    #[test]
    fn result_helpers_detect_enrichment() {
        let mut r = FreeMetadataResult::default();
        assert!(!r.is_enriched());
        r.genres = vec!["Rock".to_string(), "Rock".to_string(), "Jazz".to_string()];
        assert!(r.has_genres());
        assert!(r.is_enriched());
        r.deduplicate_genres();
        assert_eq!(r.genres, vec!["Rock".to_string(), "Jazz".to_string()]);
    }
}
