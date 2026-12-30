//! Music download orchestration (port of `Services/DownloadService.java` +
//! `Services/JsRuntimeResolver.java` and the metadata matching helpers of
//! `Services/MetadataService.java`).
//!
//! External tools stay external: yt-dlp is invoked through Python (`python -m
//! yt_dlp`) and SpotDL through its direct command or `python -m spotdl`, just
//! like Java. All output is streamed line-by-line and broadcast through
//! `ImportStatusHub`; the parsed lines accumulate into [`DownloadResult`] and
//! the service-wide `lastOutputCache`.
//!
//! Offline smoke-test seams (never needed for normal operation):
//! - `JMEDIA_DOWNLOAD_YTDLP_CMD`: command prefix replacing `python -m yt_dlp`
//!   (a JSON string array or whitespace-separated tokens).
//! - `JMEDIA_DOWNLOAD_SPOTDL_CMD`: command prefix replacing SpotDL's
//!   executable / `python -m spotdl`.
//! - `JMEDIA_DOWNLOAD_SKIP_VALIDATION`: truthy value skips
//!   `InstallationService.validate_installation`. Supplying either command
//!   override also implies this bypass.
//! - `JMEDIA_YTDLP_JS_RUNTIME_ARGS`: JSON array / whitespace tokens overriding
//!   the `--js-runtimes ...` arguments (empty value forces "no runtime").
//! - `JMEDIA_DOWNLOAD_WAIT_OVERRIDE_MS`: replaces the real sleep duration of
//!   retry / rate-limit waits while keeping the Java broadcast text unchanged.
//!
//! Legacy private helpers from Java that are unreachable in the Java class
//! itself (`retryYouTube`, `tryFallbackToSpotDL`, `retryWithReducedThreads`,
//! `buildSpotDLCommand`, `buildYouTubeCommand`) are dead code in Java and are omitted; Rust uses the shared command path;
//! the active retry/rate-limit/fallback path of `executeDownloadWithRetry` is
//! preserved including its quirks.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jmedia_db::settings_repo::{self, SettingsRow};
use regex::Regex;
use sqlx::SqlitePool;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, Command};
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::installation::{ImportStatusHub, InstallationService};

const ENV_YTDLP_CMD: &str = "JMEDIA_DOWNLOAD_YTDLP_CMD";
const ENV_SPOTDL_CMD: &str = "JMEDIA_DOWNLOAD_SPOTDL_CMD";
const ENV_SKIP_VALIDATION: &str = "JMEDIA_DOWNLOAD_SKIP_VALIDATION";
const ENV_JS_RUNTIME_ARGS: &str = "JMEDIA_YTDLP_JS_RUNTIME_ARGS";
const ENV_WAIT_OVERRIDE_MS: &str = "JMEDIA_DOWNLOAD_WAIT_OVERRIDE_MS";

const YOUTUBE_RETRY_WAIT_TIME_MS: u64 = 90 * 1000;
const MAX_YOUTUBE_RETRIES: i32 = 3;
const YOUTUBE_RETRY_DELAY_MS: u64 = 2000;
const GENERIC_RETRY_BASE_MS: u64 = 2000;

const JS_RUNTIME_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const NODE_MIN_MAJOR: i64 = 22;
const BUN_MIN_VERSION: [i64; 3] = [1, 2, 11];
const BUN_MAX_VERSION: [i64; 3] = [1, 3, 14];

// Patterns for parsing download output (verbatim from DownloadService.java).
static SKIPPED_SONG_PATTERN_FORMAT1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Skipping "([^"]+)" as it's already downloaded"#).expect("valid regex")
});
static SKIPPED_SONG_PATTERN_FORMAT2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Skipping '([^']+)' by '([^']+)' as it's already downloaded"#)
        .expect("valid regex")
});
static SPOTDL_DOWNLOAD_SUCCESS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"Downloaded "(.+?)":"#).expect("valid regex"));
static YTDLP_MERGING_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\[ffmpeg\] Merging formats into "([^"]+)""#).expect("valid regex")
});
static YTDLP_AUDIO_EXTRACTION_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\[ExtractAudio\] Destination: "([^"]+)""#).expect("valid regex")
});
static YTDLP_AUDIO_EXTRACTION_UNQUOTED_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[ExtractAudio\] Destination:\s*(.+?)\s*$").expect("valid regex")
});
static YOUTUBE_RATE_LIMIT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"too many 429 error responses|rate.*limit|429|Your application has reached a rate/request limit\. Retry will occur after: (\d+) s",
    )
    .expect("valid regex")
});
static SPOTDL_RATE_LIMIT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Your application has reached a rate/request limit\. Retry will occur after: (\d+)")
        .expect("valid regex")
});

// Metadata matching helpers (MetadataService.java).
static ARTIST_SPLIT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r",\s*|\s+feat\.\s+|\s+&\s+|\s+/\s+").expect("valid regex"));
static FEAT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+feat\.\s+").expect("valid regex"));
static CLEAN_PARENS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\([^)]*\)\s*$").expect("valid regex"));
static CLEAN_REMASTER_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*-\s*\d{4}\s+Remaster\s*$").expect("valid regex"));
static CLEAN_REMASTERED_YEAR_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*-\s*\d{4}\s+Remastered\s*\d{4}\s*$").expect("valid regex"));
static CLEAN_MONO_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s*-\s*Mono Version\s*Remastered\s*\d{4}\s*$").expect("valid regex")
});
static SANITIZE_ILLEGAL_CHARS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*]"#).expect("valid regex"));
static SANITIZE_EDGE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.+|\s+\.|\s+$").expect("valid regex"));

// normalizeForMatching patterns (MetadataService.java).
static NORMALIZE_PARENS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([^)]*\)").expect("valid regex"));
static NORMALIZE_BRACKETS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]").expect("valid regex"));
static NORMALIZE_BRACES_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{[^}]*\}").expect("valid regex"));
static NORMALIZE_SUFFIX_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\s*-\s*\d{4}\s+remaster\s*$",
        r"\s*-\s*\d{4}\s+remastered\s*$",
        r"\s*-\s*mono\s+version\s*$",
        r"\s*-\s*live\s*$",
        r"\s*-\s*acoustic\s*$",
        r"\s*-\s*demo\s*$",
        r"\s*-\s*extended\s*$",
        r"\s*-\s*edit\s*$",
        r"\s*remaster\s*$",
        r"\s*remastered\s*$",
        r"\s*version\s*$",
    ]
    .into_iter()
    .map(|p| Regex::new(p).expect("valid regex"))
    .collect()
});
static NORMALIZE_PUNCTUATION_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9\s]").expect("valid regex"));
static NORMALIZE_SPACES_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("valid regex"));

// ---------------------------------------------------------------- pure helpers

/// Java `Settings.DownloadSource` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsDownloadSource {
    None,
    Youtube,
    Spotdl,
}

impl SettingsDownloadSource {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw
            .unwrap_or("YOUTUBE")
            .trim()
            .to_ascii_uppercase()
            .as_str()
        {
            "SPOTDL" => Self::Spotdl,
            "NONE" => Self::None,
            "YOUTUBE" => Self::Youtube,
            _ => Self::Youtube,
        }
    }

    /// `Settings.DownloadSource.getDisplayName()`.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Youtube => "YouTube (yt-dlp)",
            Self::Spotdl => "Spotify (SpotDL)",
        }
    }
}

/// Java `DownloadService.DownloadSource` (result marker).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadSource {
    Youtube,
    Spotdl,
    YoutubeFallback,
}

/// Java `Settings.RetrySwitchStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrySwitchStrategy {
    Immediately,
    AfterFailures,
    OnlyOnRateLimit,
    SmartAdaptive,
}

impl RetrySwitchStrategy {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw
            .unwrap_or("AFTER_FAILURES")
            .trim()
            .to_ascii_uppercase()
            .as_str()
        {
            "IMMEDIATELY" => Self::Immediately,
            "AFTER_FAILURES" => Self::AfterFailures,
            "ONLY_ON_RATE_LIMIT" => Self::OnlyOnRateLimit,
            "SMART_ADAPTIVE" => Self::SmartAdaptive,
            _ => Self::AfterFailures,
        }
    }
}

/// `DownloadService.isSongSearchQuery`: not a Spotify/YouTube URL and > 2 chars.
pub fn is_song_search_query(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    !lower.contains("spotify.com")
        && !lower.contains("youtube.com")
        && !lower.contains("youtu.be")
        && trimmed.chars().count() > 2
}

pub fn is_youtube_url(url: &str) -> bool {
    url.contains("youtube.com") || url.contains("youtu.be")
}

pub fn is_spotify_url(url: &str) -> bool {
    url.contains("spotify.com") || url.contains("open.spotify.com")
}

pub fn extract_primary_artist(raw_artist: &str) -> String {
    if raw_artist.trim().is_empty() {
        return raw_artist.to_string();
    }
    let primary = ARTIST_SPLIT_PATTERN
        .split(raw_artist)
        .next()
        .unwrap_or(raw_artist)
        .trim();
    FEAT_PATTERN
        .split(primary)
        .next()
        .unwrap_or(primary)
        .trim()
        .to_string()
}

/// `MetadataService.cleanTitle` / `DownloadService.cleanTitle`.
pub fn clean_title(title: &str) -> String {
    if title.trim().is_empty() {
        return title.to_string();
    }
    let mut cleaned = CLEAN_PARENS_PATTERN.replace_all(title, "").to_string();
    cleaned = CLEAN_REMASTER_PATTERN.replace_all(&cleaned, "").to_string();
    cleaned = CLEAN_REMASTERED_YEAR_PATTERN
        .replace_all(&cleaned, "")
        .to_string();
    cleaned = CLEAN_MONO_PATTERN.replace_all(&cleaned, "").to_string();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        title.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Java `DownloadService.sanitizeFilename` (removes path separators as well as
/// illegal filename characters — kept verbatim for parity).
pub fn sanitize_filename(filename: &str) -> String {
    let stripped = SANITIZE_ILLEGAL_CHARS_PATTERN.replace_all(filename, "");
    SANITIZE_EDGE_PATTERN.replace_all(&stripped, "").to_string()
}

/// `MetadataService.normalizeForMatching`.
pub fn normalize_for_matching(text: Option<&str>) -> String {
    let Some(text) = text else {
        return String::new();
    };
    let lower = text.to_lowercase();
    let mut normalized = NORMALIZE_SPACES_PATTERN
        .replace_all(lower.trim(), " ")
        .to_string();
    normalized = NORMALIZE_PARENS_PATTERN
        .replace_all(&normalized, "")
        .to_string();
    normalized = NORMALIZE_BRACKETS_PATTERN
        .replace_all(&normalized, "")
        .to_string();
    normalized = NORMALIZE_BRACES_PATTERN
        .replace_all(&normalized, "")
        .to_string();
    for pattern in NORMALIZE_SUFFIX_PATTERNS.iter() {
        normalized = pattern.replace_all(&normalized, "").to_string();
    }
    normalized = NORMALIZE_PUNCTUATION_PATTERN
        .replace_all(&normalized, "")
        .to_string();
    NORMALIZE_SPACES_PATTERN
        .replace_all(&normalized, " ")
        .trim()
        .to_string()
}

/// `MetadataService.calculateSimilarity`.
pub fn calculate_similarity(s1: &str, s2: &str) -> f64 {
    if s1 == s2 {
        return 1.0;
    }
    let left: Vec<char> = s1.chars().collect();
    let right: Vec<char> = s2.chars().collect();
    let max_len = left.len().max(right.len());
    if max_len == 0 {
        return 1.0;
    }
    let min_len = left.len().min(right.len());
    let matches = (0..min_len).filter(|&i| left[i] == right[i]).count();
    let mut similarity = matches as f64 / max_len as f64;
    if s1.contains(s2) || s2.contains(s1) {
        similarity = similarity.max(0.8);
    }
    similarity
}

/// `MetadataService.findBestMatch` (artist 60%, title 40%; thresholds 0.7/0.6).
pub fn find_best_match<'a>(
    search_artist: Option<&str>,
    search_title: Option<&str>,
    candidates: &'a [jmedia_db::music_repo::SongRow],
) -> Option<&'a jmedia_db::music_repo::SongRow> {
    if candidates.is_empty() {
        return None;
    }
    let search_artist = normalize_for_matching(search_artist);
    let search_title = normalize_for_matching(search_title);
    let mut best_match: Option<&jmedia_db::music_repo::SongRow> = None;
    let mut best_score = 0.0_f64;
    for candidate in candidates {
        let candidate_artist = normalize_for_matching(candidate.artist.as_deref());
        let candidate_title = normalize_for_matching(candidate.title.as_deref());
        let artist_similarity = calculate_similarity(&search_artist, &candidate_artist);
        let title_similarity = calculate_similarity(&search_title, &candidate_title);
        let combined_score = artist_similarity * 0.6 + title_similarity * 0.4;
        if artist_similarity >= 0.7 && title_similarity >= 0.6 && combined_score > best_score {
            best_match = Some(candidate);
            best_score = combined_score;
        }
    }
    best_match
}

/// Java `DownloadService.DownloadResult`.
#[derive(Debug, Clone, Default)]
pub struct DownloadResult {
    /// Sanitized file names exactly as Java stores them.
    pub downloaded_files: Vec<String>,
    /// Raw captured strings (before sanitize) aligned with `downloaded_files`.
    pub raw_downloaded_files: Vec<String>,
    /// `(artist, title)` pairs.
    pub skipped_songs: Vec<(String, String)>,
    pub output_cache: String,
    pub download_source: Option<DownloadSource>,
}

impl DownloadResult {
    pub fn add_downloaded_file(&mut self, filename: String) {
        self.raw_downloaded_files.push(filename.clone());
        self.downloaded_files.push(filename);
    }

    pub fn add_downloaded_file_with_raw(&mut self, filename: String, raw: String) {
        self.downloaded_files.push(filename);
        self.raw_downloaded_files.push(raw);
    }

    pub fn add_skipped_song(&mut self, artist: String, title: String) {
        self.skipped_songs.push((artist, title));
    }

    pub fn append_output(&mut self, output: &str) {
        self.output_cache.push_str(output);
    }

    pub fn has_processed_songs(&self) -> bool {
        !self.downloaded_files.is_empty() || !self.skipped_songs.is_empty()
    }
}

/// Pull the most useful error line out of a downloader's captured output so
/// callers (weekly import items, toasts) see the real failure (e.g. YouTube
/// HTTP 403) instead of a generic "no song was imported" message.
fn summarize_download_failure(output: &str) -> Option<String> {
    let mut last_error: Option<String> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(pos) = trimmed.find("ERROR:") {
            let text: String = trimmed[pos..].chars().take(300).collect();
            last_error = Some(text);
        } else if trimmed.starts_with("error:") || trimmed.starts_with("Error:") {
            let text: String = trimmed.chars().take(300).collect();
            last_error = Some(text);
        }
    }
    last_error
}

/// Result of parsing a single output line (`parseDownloadLine`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineEffect {
    Skipped { artist: String, title: String },
    DownloadedFile { sanitized: String, raw: String },
}

/// Pure port of the parsing branches in `DownloadService.parseDownloadLine`.
pub fn parse_line_effect(line: &str) -> Option<LineEffect> {
    let mut title: Option<String> = None;
    let mut artist: Option<String> = None;

    if let Some(caps) = SKIPPED_SONG_PATTERN_FORMAT1.captures(line) {
        let full = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        if let Some(index) = full.find(" - ") {
            let raw_artist = full[..index].trim();
            title = Some(clean_title(full[index + 3..].trim()));
            artist = Some(extract_primary_artist(raw_artist));
        }
    } else if let Some(caps) = SKIPPED_SONG_PATTERN_FORMAT2.captures(line) {
        let group1 = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        let group2 = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
        if let Some(index) = group1.find(" - ") {
            let parsed_artist = group1[..index].trim().to_string();
            let mut parsed_title = clean_title(group1[index + 3..].trim());
            if !group2.is_empty() {
                parsed_title = format!("{parsed_title} ({group2})");
            }
            artist = Some(parsed_artist);
            title = Some(parsed_title);
        } else {
            artist = Some(group1.to_string());
            title = Some(clean_title(group2));
        }
    }

    if let (Some(title), Some(artist)) = (title, artist) {
        return Some(LineEffect::Skipped { artist, title });
    }

    if let Some(caps) = SPOTDL_DOWNLOAD_SUCCESS_PATTERN.captures(line) {
        let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        return Some(LineEffect::DownloadedFile {
            sanitized: sanitize_filename(raw),
            raw: raw.to_string(),
        });
    }
    if let Some(caps) = YTDLP_MERGING_PATTERN.captures(line) {
        let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        return Some(LineEffect::DownloadedFile {
            sanitized: sanitize_filename(raw),
            raw: raw.to_string(),
        });
    }
    if let Some(caps) = YTDLP_AUDIO_EXTRACTION_PATTERN.captures(line) {
        let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        return Some(LineEffect::DownloadedFile {
            sanitized: sanitize_filename(raw),
            raw: raw.to_string(),
        });
    }
    // yt-dlp commonly logs the destination without surrounding quotes.
    if let Some(caps) = YTDLP_AUDIO_EXTRACTION_UNQUOTED_PATTERN.captures(line) {
        let raw = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        if !raw.is_empty() {
            return Some(LineEffect::DownloadedFile {
                sanitized: sanitize_filename(raw),
                raw: raw.to_string(),
            });
        }
    }
    None
}

// ---------------------------------------------------------------- rate limits

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitSource {
    Youtube,
    Spotdl,
}

impl RateLimitSource {
    /// `RateLimitSource.getDescription()`.
    pub fn description(self) -> &'static str {
        match self {
            Self::Youtube => "YouTube Rate Limit",
            Self::Spotdl => "SpotDL Rate Limit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitInfo {
    pub source: RateLimitSource,
    pub wait_time: i64,
    pub is_long_wait: bool,
}

impl RateLimitInfo {
    fn new(source: RateLimitSource, wait_time: i64) -> Self {
        Self {
            source,
            wait_time,
            is_long_wait: wait_time > 3600,
        }
    }

    /// `RateLimitInfo.getPattern()`.
    pub fn pattern(&self) -> &'static str {
        match self.source {
            RateLimitSource::Spotdl => "spotdl-rate-limit",
            RateLimitSource::Youtube => "youtube-rate-limit",
        }
    }
}

/// `DownloadService.analyzeRateLimit`.
pub fn analyze_rate_limit(output: &str) -> Option<RateLimitInfo> {
    if let Some(caps) = SPOTDL_RATE_LIMIT_PATTERN.captures(output)
        && let Some(value) = caps.get(1)
        && let Ok(wait_time) = value.as_str().parse::<i64>()
    {
        return Some(RateLimitInfo::new(RateLimitSource::Spotdl, wait_time));
    }
    if let Some(caps) = YOUTUBE_RATE_LIMIT_PATTERN.captures(output)
        && let Some(value) = caps.get(1)
        && let Ok(wait_time) = value.as_str().parse::<i64>()
    {
        return Some(RateLimitInfo::new(RateLimitSource::Youtube, wait_time));
    }
    None
}

/// `DownloadService.isRateLimitHit` (Java lowercases the output first; the
/// mixed-case pattern literals therefore never match — quirk preserved).
pub fn is_rate_limit_hit(output: &str) -> bool {
    let lower = output.to_lowercase();
    YOUTUBE_RATE_LIMIT_PATTERN.is_match(&lower) || SPOTDL_RATE_LIMIT_PATTERN.is_match(&lower)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadStrategy {
    pub source: SettingsDownloadSource,
    pub has_fallback: bool,
}

/// `DownloadService.determineDownloadStrategy`.
pub fn determine_download_strategy(
    url: &str,
    settings: &SettingsRow,
) -> Result<DownloadStrategy, String> {
    let spotify = is_spotify_url(url);
    let youtube = is_youtube_url(url);
    let search = is_song_search_query(url);
    let spotdl_enabled = settings.spotdl_enabled.unwrap_or(true);
    let youtube_enabled = settings.youtube_enabled.unwrap_or(true);

    if spotify && spotdl_enabled {
        return Ok(DownloadStrategy {
            source: SettingsDownloadSource::Spotdl,
            has_fallback: false,
        });
    }
    if youtube && youtube_enabled {
        return Ok(DownloadStrategy {
            source: SettingsDownloadSource::Youtube,
            has_fallback: false,
        });
    }
    if search {
        if youtube_enabled && spotdl_enabled {
            return Ok(DownloadStrategy {
                source: SettingsDownloadSource::parse(settings.primary_source.as_deref()),
                has_fallback: true,
            });
        }
        if youtube_enabled {
            return Ok(DownloadStrategy {
                source: SettingsDownloadSource::Youtube,
                has_fallback: false,
            });
        }
        if spotdl_enabled {
            return Ok(DownloadStrategy {
                source: SettingsDownloadSource::Spotdl,
                has_fallback: false,
            });
        }
    }
    Err("No valid download source available".to_string())
}

/// `DownloadService.getSecondarySource`.
pub fn get_secondary_source(
    _settings: &SettingsRow,
    current_source: SettingsDownloadSource,
) -> SettingsDownloadSource {
    if current_source == SettingsDownloadSource::Youtube {
        SettingsDownloadSource::Spotdl
    } else {
        SettingsDownloadSource::Youtube
    }
}

/// `DownloadService.shouldFallbackOnRateLimit` message part (returns the
/// broadcast warning when fallback should happen).
pub fn rate_limit_fallback_message(
    rate_limit: &RateLimitInfo,
    settings: &SettingsRow,
) -> Option<String> {
    if !settings.enable_smart_rate_limit_handling.unwrap_or(true) {
        return None;
    }
    if rate_limit.wait_time > 21600 {
        return Some(format!(
            "⚠️ Extreme rate limit detected ({} seconds). Automatically switching sources.\n",
            rate_limit.wait_time
        ));
    }
    if settings.fallback_on_long_wait.unwrap_or(true) {
        let max_ms = settings.max_acceptable_wait_time_ms.unwrap_or(3_600_000);
        if rate_limit.wait_time > max_ms / 1000 {
            return Some(format!(
                "⚠️ Rate limit wait time ({}s) exceeds acceptable threshold. Switching sources.\n",
                rate_limit.wait_time
            ));
        }
    }
    None
}

/// `DownloadService.shouldRetryBasedOnStrategy`.
pub fn should_retry_based_on_strategy(
    _strategy: DownloadStrategy,
    retry_count: i32,
    settings: &SettingsRow,
) -> bool {
    let switch_threshold = settings.switch_threshold.unwrap_or(3) as i32;
    match RetrySwitchStrategy::parse(settings.switch_strategy.as_deref()) {
        RetrySwitchStrategy::Immediately => false,
        RetrySwitchStrategy::AfterFailures => retry_count < switch_threshold,
        RetrySwitchStrategy::OnlyOnRateLimit => false,
        RetrySwitchStrategy::SmartAdaptive => retry_count < 2,
    }
}

/// `DownloadService.shouldSwitchToSecondary`.
pub fn should_switch_to_secondary(
    strategy: DownloadStrategy,
    retry_count: i32,
    settings: &SettingsRow,
) -> bool {
    if !strategy.has_fallback {
        return false;
    }
    let switch_threshold = settings.switch_threshold.unwrap_or(3) as i32;
    match RetrySwitchStrategy::parse(settings.switch_strategy.as_deref()) {
        RetrySwitchStrategy::Immediately => retry_count >= 1,
        RetrySwitchStrategy::AfterFailures => retry_count >= switch_threshold,
        RetrySwitchStrategy::OnlyOnRateLimit => false,
        RetrySwitchStrategy::SmartAdaptive => retry_count >= 1,
    }
}

/// `DownloadService.detectDownloadSource`.
pub fn detect_download_source(url: &str) -> DownloadSource {
    if is_song_search_query(url) {
        DownloadSource::Youtube
    } else if is_spotify_url(url) {
        DownloadSource::Spotdl
    } else if is_youtube_url(url) {
        DownloadSource::Youtube
    } else {
        DownloadSource::YoutubeFallback
    }
}

/// Redact userinfo and query/fragment from URLs before writing them to logs.
pub fn redact_url_for_log(input: &str) -> String {
    let Some(scheme_end) = input.find("://") else {
        return input.to_string();
    };
    let authority_start = scheme_end + 3;
    let rest = &input[authority_start..];
    let authority_end_rel = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end_rel];
    let mut redacted = String::with_capacity(input.len());
    redacted.push_str(&input[..authority_start]);
    if let Some(at) = authority.rfind('@') {
        redacted.push_str("***");
        redacted.push_str(&authority[at..]);
    } else {
        redacted.push_str(authority);
    }
    let after_authority = &rest[authority_end_rel..];
    match after_authority.find(['?', '#']) {
        Some(idx) => {
            redacted.push_str(&after_authority[..idx]);
            redacted.push_str("?***");
        }
        None => redacted.push_str(after_authority),
    }
    redacted
}

// ---------------------------------------------------------------- JS runtime

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsRuntimeType {
    DenoOnPath,
    DenoKnownLocation,
    Node,
    Bun,
    Override,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsRuntimeResolution {
    kind: JsRuntimeType,
    runtime_name: String,
    yt_dlp_args: Vec<String>,
}

impl JsRuntimeResolution {
    pub fn kind(&self) -> JsRuntimeType {
        self.kind
    }

    pub fn runtime_name(&self) -> &str {
        &self.runtime_name
    }

    pub fn yt_dlp_args(&self) -> Vec<String> {
        self.yt_dlp_args.clone()
    }

    pub fn has_usable_runtime(&self) -> bool {
        self.kind != JsRuntimeType::None
    }
}

struct CachedResolution {
    timestamp: Instant,
    resolution: JsRuntimeResolution,
}

/// Async port of `Services/JsRuntimeResolver.java`.
pub struct JsRuntimeResolver {
    cache: Mutex<Option<CachedResolution>>,
}

impl Default for JsRuntimeResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl JsRuntimeResolver {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(None),
        }
    }

    pub async fn resolve(&self) -> JsRuntimeResolution {
        let now = Instant::now();
        {
            let guard = match self.cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("JS runtime cache lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if let Some(cached) = guard.as_ref()
                && now.saturating_duration_since(cached.timestamp) < JS_RUNTIME_CACHE_TTL
            {
                let resolution = cached.resolution.clone();
                drop(guard);
                debug!(
                    "Using cached JS runtime resolution: {}",
                    resolution.runtime_name()
                );
                return resolution;
            }
        }
        let resolution = self.do_resolve().await;
        {
            let mut guard = match self.cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("JS runtime cache lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            *guard = Some(CachedResolution {
                timestamp: Instant::now(),
                resolution: resolution.clone(),
            });
        }
        debug!(
            "Resolved JS runtime for yt-dlp: {}",
            resolution.runtime_name()
        );
        resolution
    }

    pub async fn has_usable_runtime(&self) -> bool {
        self.resolve().await.has_usable_runtime()
    }

    pub fn reset(&self) {
        let mut guard = match self.cache.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("JS runtime cache lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        *guard = None;
        debug!("JS runtime resolution cache cleared");
    }

    async fn do_resolve(&self) -> JsRuntimeResolution {
        // Test seam: override the resolved arguments entirely.
        if let Ok(raw) = std::env::var(ENV_JS_RUNTIME_ARGS) {
            match parse_command_override(&raw) {
                Some(args) if args.is_empty() => {
                    return JsRuntimeResolution {
                        kind: JsRuntimeType::None,
                        runtime_name: "none".to_string(),
                        yt_dlp_args: Vec::new(),
                    };
                }
                Some(args) => {
                    return JsRuntimeResolution {
                        kind: JsRuntimeType::Override,
                        runtime_name: "override".to_string(),
                        yt_dlp_args: args,
                    };
                }
                None => warn!(
                    "Ignoring invalid {} override (expected a JSON string array or whitespace-separated tokens)",
                    ENV_JS_RUNTIME_ARGS
                ),
            }
        }

        // 1. deno on PATH -> yt-dlp auto-detects it, no flags needed.
        if command_on_path("deno").await {
            return JsRuntimeResolution {
                kind: JsRuntimeType::DenoOnPath,
                runtime_name: "deno".to_string(),
                yt_dlp_args: Vec::new(),
            };
        }

        // 2. deno at known off-PATH install location -> explicit path flag.
        let known_deno = known_deno_path();
        if tokio::fs::metadata(&known_deno).await.is_ok() {
            let absolute = std::path::absolute(&known_deno).unwrap_or(known_deno);
            return JsRuntimeResolution {
                kind: JsRuntimeType::DenoKnownLocation,
                runtime_name: "deno (off-PATH)".to_string(),
                yt_dlp_args: vec![
                    "--js-runtimes".to_string(),
                    format!("deno:{}", absolute.display()),
                ],
            };
        }

        // 3. node on PATH with version >= 22.
        if command_on_path("node").await {
            match get_first_version_line("node").await {
                Ok(line) => {
                    if let Some(major) = parse_major_version(&line) {
                        if major >= NODE_MIN_MAJOR {
                            return JsRuntimeResolution {
                                kind: JsRuntimeType::Node,
                                runtime_name: format!("node {major}"),
                                yt_dlp_args: vec!["--js-runtimes".to_string(), "node".to_string()],
                            };
                        }
                        debug!(
                            "Node.js found but version {} is below minimum {}",
                            major, NODE_MIN_MAJOR
                        );
                    } else {
                        debug!("Node.js found but its version could not be parsed");
                    }
                }
                Err(e) => debug!("Node probe failed: {}", e),
            }
        }

        // 4. bun on PATH with version in [1.2.11, 1.3.14].
        if command_on_path("bun").await {
            match get_first_version_line("bun").await {
                Ok(line) => match parse_version(&line) {
                    Some(version) => {
                        if version_in_range(&version, &BUN_MIN_VERSION, &BUN_MAX_VERSION) {
                            return JsRuntimeResolution {
                                kind: JsRuntimeType::Bun,
                                runtime_name: format!("bun {}", format_version(&version)),
                                yt_dlp_args: vec!["--js-runtimes".to_string(), "bun".to_string()],
                            };
                        }
                        debug!(
                            "Bun found but version {} is outside the supported range {} - {}",
                            format_version(&version),
                            format_version(&BUN_MIN_VERSION),
                            format_version(&BUN_MAX_VERSION)
                        );
                    }
                    None => debug!(
                        "Bun found but version unknown is outside the supported range {} - {}",
                        format_version(&BUN_MIN_VERSION),
                        format_version(&BUN_MAX_VERSION)
                    ),
                },
                Err(e) => debug!("Bun probe failed: {}", e),
            }
        }

        // 5. nothing usable found.
        JsRuntimeResolution {
            kind: JsRuntimeType::None,
            runtime_name: "none".to_string(),
            yt_dlp_args: Vec::new(),
        }
    }
}

fn known_deno_path() -> PathBuf {
    let home = user_home();
    if cfg!(windows) {
        PathBuf::from(home)
            .join(".deno")
            .join("bin")
            .join("deno.exe")
    } else {
        PathBuf::from(home).join(".deno").join("bin").join("deno")
    }
}

fn user_home() -> String {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default()
}

/// `JsRuntimeResolver.parseVersion`: dotted numeric prefix, ignoring a leading
/// `v`/`V` and any `-suffix` inside each dot component.
pub fn parse_version(version_output: &str) -> Option<Vec<i64>> {
    let mut cleaned = version_output.trim();
    if let Some(stripped) = cleaned.strip_prefix(['v', 'V']) {
        cleaned = stripped;
    }
    let mut nums = Vec::new();
    for part in cleaned.split('.') {
        let digits = part.split('-').next().unwrap_or(part);
        match digits.parse::<i64>() {
            Ok(value) => nums.push(value),
            Err(_) => break,
        }
    }
    if nums.is_empty() { None } else { Some(nums) }
}

pub fn parse_major_version(version_output: &str) -> Option<i64> {
    parse_version(version_output).map(|parts| parts[0])
}

pub fn compare_versions(left: &[i64], right: &[i64]) -> std::cmp::Ordering {
    let length = left.len().max(right.len());
    for i in 0..length {
        let l = left.get(i).copied().unwrap_or(0);
        let r = right.get(i).copied().unwrap_or(0);
        if l != r {
            return l.cmp(&r);
        }
    }
    std::cmp::Ordering::Equal
}

pub fn version_in_range(version: &[i64], min: &[i64], max: &[i64]) -> bool {
    compare_versions(version, min) != std::cmp::Ordering::Less
        && compare_versions(version, max) != std::cmp::Ordering::Greater
}

pub fn format_version(version: &[i64]) -> String {
    version
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(".")
}

async fn run_probe(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("{program} timed out")),
    }
}

async fn command_on_path(command: &str) -> bool {
    let probe = if cfg!(windows) { "where" } else { "which" };
    match run_probe(probe, &[command], Duration::from_secs(10)).await {
        Ok(output) => output.status.success(),
        Err(e) => {
            debug!("PATH probe for {} failed: {}", command, e);
            false
        }
    }
}

async fn get_first_version_line(command: &str) -> Result<String, String> {
    let output = run_probe(command, &["--version"], Duration::from_secs(10)).await?;
    if !output.status.success() {
        return Err(format!(
            "{command} --version failed with exit code {}",
            output.status.code().unwrap_or(-1)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first = stdout
        .lines()
        .next()
        .or_else(|| stderr.lines().next())
        .map(|line| line.trim().to_string());
    match first {
        Some(line) => Ok(line),
        None => Err(format!(
            "{command} --version failed with exit code {}",
            output.status.code().unwrap_or(-1)
        )),
    }
}

// ---------------------------------------------------------------- command seams

/// Parse a test-seam command override: JSON array of strings or
/// whitespace-separated tokens. Empty strings parse to `Some(vec![])`.
pub fn parse_command_override(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    if trimmed.starts_with('[') {
        return serde_json::from_str::<Vec<String>>(trimmed).ok();
    }
    Some(trimmed.split_whitespace().map(str::to_string).collect())
}

fn env_command_override(name: &str) -> Option<Vec<String>> {
    match std::env::var(name) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return None;
            }
            match parse_command_override(&raw) {
                Some(tokens) if !tokens.is_empty() => Some(tokens),
                Some(_) => None,
                None => {
                    warn!(
                        "Ignoring invalid {} override (expected a JSON string array or whitespace-separated tokens)",
                        name
                    );
                    None
                }
            }
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => {
            warn!("Could not read {}: {}", name, e);
            None
        }
    }
}

fn env_truthy(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        }
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => {
            warn!("Could not read {}: {}", name, e);
            false
        }
    }
}

fn env_non_empty(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => !value.trim().is_empty(),
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => {
            warn!("Could not read {}: {}", name, e);
            false
        }
    }
}

fn skip_validation_enabled() -> bool {
    env_truthy(ENV_SKIP_VALIDATION) || env_non_empty(ENV_YTDLP_CMD) || env_non_empty(ENV_SPOTDL_CMD)
}

fn wait_override_ms() -> Option<u64> {
    match std::env::var(ENV_WAIT_OVERRIDE_MS) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            match trimmed.parse::<u64>() {
                Ok(ms) => Some(ms),
                Err(e) => {
                    warn!("Ignoring invalid {} value: {}", ENV_WAIT_OVERRIDE_MS, e);
                    None
                }
            }
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => {
            warn!("Could not read {}: {}", ENV_WAIT_OVERRIDE_MS, e);
            None
        }
    }
}

// ---------------------------------------------------------------- service

/// Result of a single native process invocation.
struct CommandSpec {
    program: String,
    args: Vec<String>,
}

impl CommandSpec {
    fn from_tokens(mut tokens: Vec<String>) -> Result<Self, String> {
        if tokens.is_empty() {
            return Err("Empty download command".to_string());
        }
        let program = tokens.remove(0);
        Ok(Self {
            program,
            args: tokens,
        })
    }
}

pub struct DownloadService {
    installation: Arc<InstallationService>,
    hub: Arc<ImportStatusHub>,
    settings_db: SqlitePool,
    config: Arc<Config>,
    is_downloading: AtomicBool,
    is_cancelled: AtomicBool,
    current_process: Mutex<Option<Child>>,
    last_output_cache: Mutex<String>,
    js_runtime: JsRuntimeResolver,
}

impl DownloadService {
    pub fn new(
        installation: Arc<InstallationService>,
        settings_db: SqlitePool,
        config: Arc<Config>,
    ) -> Self {
        let hub = installation.hub().clone();
        Self {
            installation,
            hub,
            settings_db,
            config,
            is_downloading: AtomicBool::new(false),
            is_cancelled: AtomicBool::new(false),
            current_process: Mutex::new(None),
            last_output_cache: Mutex::new(String::new()),
            js_runtime: JsRuntimeResolver::new(),
        }
    }

    fn broadcast(&self, message: impl Into<String>, profile_id: Option<i64>) {
        self.hub.broadcast(profile_id, message);
    }

    fn lock_current_process(&self) -> MutexGuard<'_, Option<Child>> {
        match self.current_process.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!("Download process lock was poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn lock_output_cache(&self) -> MutexGuard<'_, String> {
        match self.last_output_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!("Download output cache lock was poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    pub fn get_last_output_cache(&self) -> String {
        self.lock_output_cache().clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::Acquire)
    }

    pub fn reset_cancelled(&self) {
        self.is_cancelled.store(false, Ordering::Release);
    }

    pub fn is_downloading(&self) -> bool {
        self.is_downloading.load(Ordering::Acquire)
    }

    /// `DownloadService.cancelDownload`.
    pub fn cancel_download(&self) {
        self.is_cancelled.store(true, Ordering::Release);
        self.kill_current_process();
    }

    fn kill_current_process(&self) {
        let mut guard = self.lock_current_process();
        if let Some(child) = guard.as_mut() {
            match child.start_kill() {
                Ok(()) => info!("Download process forcibly terminated"),
                Err(e) => debug!(
                    "Download process could not be forcibly terminated (already exited?): {}",
                    e
                ),
            }
        }
    }

    /// Kill an in-flight process and reap it asynchronously (used when the
    /// cancellation is observed while reading output lines).
    fn kill_and_reap_current_process(&self) {
        self.kill_current_process();
        let child = {
            let mut guard = self.lock_current_process();
            guard.take()
        };
        if let Some(mut child) = child {
            tokio::spawn(async move {
                match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => warn!("Failed to reap cancelled download process: {}", e),
                    Err(_) => {
                        if let Err(e) = child.start_kill() {
                            debug!("Failed to re-kill download process after timeout: {}", e);
                        }
                        warn!("Timed out waiting for cancelled download process to exit");
                    }
                }
            });
        }
    }

    /// `DownloadService.shutdown` (kills the in-flight process; there is no
    /// executor thread to shut down in the async port).
    pub fn shutdown(&self) {
        let has_process = {
            let guard = self.lock_current_process();
            guard.is_some()
        };
        if has_process {
            info!("Terminating in-flight download process on shutdown");
            self.kill_current_process();
        }
    }

    async fn load_settings(&self) -> SettingsRow {
        match settings_repo::get_or_create_settings(
            &self.settings_db,
            &self.config.default_music_path,
            &self.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings,
            Err(e) => {
                warn!(
                    "Failed to load settings for download, using defaults: {}",
                    e
                );
                SettingsRow::default_with_paths(
                    self.config.default_music_path.clone(),
                    self.config.default_video_path.clone(),
                )
            }
        }
    }

    /// Java `DownloadService.download`.
    #[allow(clippy::too_many_arguments)]
    pub async fn download(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
    ) -> Result<DownloadResult, String> {
        if self
            .is_downloading
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("A download is already in progress.".to_string());
        }
        let result = self
            .download_inner(
                url,
                format,
                download_threads,
                search_threads,
                download_path,
                profile_id,
            )
            .await;
        self.is_downloading.store(false, Ordering::Release);
        result
    }

    /// Download a song through yt-dlp only, ignoring the configured primary
    /// source and never falling back to SpotDL. Used by the weekly auto-import
    /// job; manual imports keep using [`Self::download`].
    #[allow(clippy::too_many_arguments)]
    pub async fn download_youtube(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
    ) -> Result<DownloadResult, String> {
        if self
            .is_downloading
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("A download is already in progress.".to_string());
        }
        let result = self
            .download_youtube_inner(
                url,
                format,
                download_threads,
                search_threads,
                download_path,
                profile_id,
            )
            .await;
        self.is_downloading.store(false, Ordering::Release);
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_youtube_inner(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
    ) -> Result<DownloadResult, String> {
        let settings = self.load_settings().await;
        if !skip_validation_enabled() {
            self.installation
                .validate_installation()
                .await
                .map_err(|e| {
                    warn!("Weekly import installation validation failed: {}", e);
                    e
                })?;
        }
        self.execute_download_with_retry(
            url,
            format,
            download_threads,
            search_threads,
            download_path,
            profile_id,
            &settings,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_inner(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
    ) -> Result<DownloadResult, String> {
        let settings = self.load_settings().await;

        if !skip_validation_enabled() {
            self.installation
                .validate_installation()
                .await
                .map_err(|e| {
                    warn!("Download installation validation failed: {}", e);
                    e
                })?;
        }

        self.execute_download_with_retry(
            url,
            format,
            download_threads,
            search_threads,
            download_path,
            profile_id,
            &settings,
            false,
        )
        .await
    }

    fn append_last_output_cache(&self, line: &str) {
        let mut guard = self.lock_output_cache();
        guard.push_str(line);
        guard.push('\n');
    }

    fn parse_download_line(
        &self,
        line: &str,
        result: &mut DownloadResult,
        profile_id: Option<i64>,
    ) {
        let formatted = format!("{line}\n");
        result.append_output(&formatted);
        self.append_last_output_cache(line);
        self.broadcast(formatted, profile_id);

        match parse_line_effect(line) {
            Some(LineEffect::Skipped { artist, title }) => {
                result.add_skipped_song(artist, title);
            }
            Some(LineEffect::DownloadedFile { sanitized, raw }) => {
                result.add_downloaded_file_with_raw(sanitized, raw);
            }
            None => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_download_with_retry(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
        settings: &SettingsRow,
        force_youtube: bool,
    ) -> Result<DownloadResult, String> {
        let strategy = if force_youtube {
            if !(is_song_search_query(url) || is_youtube_url(url)) {
                return Err(
                    "Weekly import only accepts yt-dlp search queries or YouTube URLs".to_string(),
                );
            }
            DownloadStrategy {
                source: SettingsDownloadSource::Youtube,
                has_fallback: false,
            }
        } else {
            determine_download_strategy(url, settings)?
        };
        let mut result = DownloadResult::default();
        let mut retry_count: i32 = 0;
        let mut should_retry = true;
        let mut current_source = strategy.source;
        let mut has_secondary = strategy.has_fallback;
        let max_retry_attempts = settings.max_retry_attempts.unwrap_or(3) as i32;

        while should_retry && retry_count <= max_retry_attempts {
            if self.is_cancelled.load(Ordering::Acquire) {
                self.broadcast("Import cancelled.\n", profile_id);
                break;
            }

            result = self
                .execute_single_download(
                    url,
                    format,
                    download_threads,
                    search_threads,
                    download_path,
                    profile_id,
                    current_source,
                    settings,
                )
                .await?;

            if self.is_cancelled.load(Ordering::Acquire) {
                self.broadcast("Import cancelled.\n", profile_id);
                break;
            }

            let rate_limit_info = analyze_rate_limit(&result.output_cache);
            if let Some(rate_limit_info) = rate_limit_info {
                if let Some(message) = rate_limit_fallback_message(&rate_limit_info, settings) {
                    self.broadcast(message, profile_id);
                    if has_secondary && retry_count < max_retry_attempts {
                        current_source = get_secondary_source(settings, current_source);
                        has_secondary = false;
                        self.broadcast(
                            format!(
                                "🔄 Switching to {} due to rate limit...\n",
                                current_source.display_name()
                            ),
                            profile_id,
                        );
                    } else {
                        break;
                    }
                } else {
                    self.execute_rate_limit_wait(&rate_limit_info, profile_id)
                        .await;
                    retry_count += 1;
                }
            } else if result.has_processed_songs() {
                self.broadcast(
                    format!(
                        "✅ Successfully downloaded from {}!\n",
                        current_source.display_name()
                    ),
                    profile_id,
                );
                return Ok(result);
            } else if should_retry_based_on_strategy(strategy, retry_count, settings) {
                if has_secondary && should_switch_to_secondary(strategy, retry_count, settings) {
                    current_source = get_secondary_source(settings, current_source);
                    has_secondary = false;
                    self.broadcast(
                        format!("🔄 Switching to {}...\n", current_source.display_name()),
                        profile_id,
                    );
                } else {
                    retry_count += 1;
                    self.execute_generic_retry_wait(retry_count, profile_id)
                        .await;
                }
            } else {
                should_retry = false;
            }
        }

        if self.is_cancelled.load(Ordering::Acquire) {
            return Ok(result);
        }
        if result.has_processed_songs() {
            return Ok(result);
        }
        let reason = summarize_download_failure(&result.output_cache).unwrap_or_else(|| {
            "Download failed: no audio file was produced (see import output for details)"
                .to_string()
        });
        warn!("Download finished without a song: {}", reason);
        Err(reason)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_download(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
        source: SettingsDownloadSource,
        settings: &SettingsRow,
    ) -> Result<DownloadResult, String> {
        let mut result = DownloadResult {
            download_source: Some(match source {
                SettingsDownloadSource::Youtube => DownloadSource::Youtube,
                _ => DownloadSource::Spotdl,
            }),
            ..Default::default()
        };

        let tokens = self
            .build_download_command(
                url,
                format,
                download_threads,
                search_threads,
                download_path,
                profile_id,
                settings,
            )
            .await?;
        self.broadcast(
            format!("Executing command: {}\n", tokens.join(" ")),
            profile_id,
        );

        let spec = CommandSpec::from_tokens(tokens)?;
        let mut command = Command::new(spec.program.as_str());
        command
            .args(&spec.args)
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|e| {
            error!("Failed to start download command '{}': {}", spec.program, e);
            format!("Cannot run program \"{}\": {}", spec.program, e)
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut stdout_open = stdout.is_some();
        let mut stderr_open = stderr.is_some();
        let mut stdout_lines = stdout.map(|s| BufReader::new(s).lines());
        let mut stderr_lines = stderr.map(|s| BufReader::new(s).lines());

        {
            let mut guard = self.lock_current_process();
            *guard = Some(child);
        }

        loop {
            if !stdout_open && !stderr_open {
                break;
            }
            let (is_stdout, line_result) = tokio::select! {
                result = next_line(&mut stdout_lines), if stdout_open => (true, result),
                result = next_line(&mut stderr_lines), if stderr_open => (false, result),
            };
            match line_result {
                Ok(Some(line)) => {
                    if self.is_cancelled.load(Ordering::Acquire) {
                        self.broadcast("Download cancelled.\n", profile_id);
                        self.kill_and_reap_current_process();
                        return Ok(result);
                    }
                    self.parse_download_line(&line, &mut result, profile_id);
                }
                Ok(None) => {
                    if is_stdout {
                        stdout_open = false;
                    } else {
                        stderr_open = false;
                    }
                }
                Err(e) => {
                    warn!(
                        "Error reading download {}: {}",
                        if is_stdout { "stdout" } else { "stderr" },
                        e
                    );
                    if is_stdout {
                        stdout_open = false;
                    } else {
                        stderr_open = false;
                    }
                }
            }
        }

        let exit_code = self.wait_for_exit().await?;
        self.broadcast(
            format!("Process finished with exit code: {exit_code}\n"),
            profile_id,
        );
        Ok(result)
    }

    async fn wait_for_exit(&self) -> Result<i32, String> {
        loop {
            let outcome = {
                let mut guard = self.lock_current_process();
                let polled = match guard.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(status)) => Some(Ok(exit_code_of(status))),
                        Ok(None) => None,
                        Err(e) => Some(Err(format!("Failed to wait for download process: {e}"))),
                    },
                    None => Some(Err("Download process handle missing".to_string())),
                };
                if polled.is_some() {
                    *guard = None;
                }
                polled
            };
            if let Some(outcome) = outcome {
                if let Err(e) = &outcome {
                    error!("{e}");
                }
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_download_command(
        &self,
        url: &str,
        format: Option<&str>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: &Path,
        profile_id: Option<i64>,
        settings: &SettingsRow,
    ) -> Result<Vec<String>, String> {
        let mut command: Vec<String> = Vec::new();

        if is_song_search_query(url) || is_youtube_url(url) {
            let mut ytdlp_override = false;
            if let Some(tokens) = env_command_override(ENV_YTDLP_CMD) {
                ytdlp_override = true;
                command.extend(tokens);
            } else {
                let python = self
                    .installation
                    .find_python_executable()
                    .await
                    .map_err(|e| {
                        error!("Failed to find Python for yt-dlp: {}", e);
                        e
                    })?;
                command.extend(
                    python
                        .split(' ')
                        .filter(|part| !part.is_empty())
                        .map(str::to_string),
                );
                command.push("-m".to_string());
                command.push("yt_dlp".to_string());
            }
            command.push("-x".to_string());
            command.push("--audio-format".to_string());
            let audio_format = format.filter(|f| !f.is_empty()).unwrap_or("mp3");
            command.push(audio_format.to_string());
            command.push("--output".to_string());
            command.push(
                download_path
                    .join("%(title)s.%(ext)s")
                    .to_string_lossy()
                    .to_string(),
            );

            // Cookies file (yt-dlp only).
            if let Some(cookies_path) = settings.cookies_file_path.as_deref() {
                match tokio::fs::metadata(cookies_path).await {
                    Ok(_) => {
                        command.push("--cookies".to_string());
                        command.push(cookies_path.to_string());
                        self.broadcast(
                            format!("🍪 Using cookies file: {cookies_path}\n"),
                            profile_id,
                        );
                    }
                    Err(e) => debug!("Could not check cookies file: {}", e),
                }
            }

            if settings.youtube_force_ipv4.unwrap_or(false) {
                command.push("-4".to_string());
            }
            if settings.youtube_force_ipv6.unwrap_or(false) {
                command.push("-6".to_string());
            }
            if let Some(user_agent) = settings
                .youtube_user_agent
                .as_deref()
                .filter(|v| !v.trim().is_empty())
            {
                command.push("--user-agent".to_string());
                command.push(user_agent.to_string());
            }
            if let Some(extractor_args) = settings
                .youtube_extractor_args
                .as_deref()
                .filter(|v| !v.trim().is_empty())
            {
                command.push("--extractor-args".to_string());
                command.push(format!("youtube:{extractor_args}"));
            }
            if let Some(impersonate) = settings
                .youtube_impersonate
                .as_deref()
                .filter(|v| !v.trim().is_empty())
            {
                self.broadcast(
                    "⚠️ Browser impersonation requires Node.js, Deno, or Bun installed\n",
                    profile_id,
                );
                command.push("--impersonate".to_string());
                command.push(impersonate.to_string());
            }
            if let Some(player_client) = settings
                .youtube_player_client
                .as_deref()
                .filter(|v| !v.trim().is_empty())
            {
                command.push("--player-client".to_string());
                command.push(player_client.to_string());
            }

            // yt-dlp requires --js-runtimes before the positional URL/ytsearch argument.
            // When the offline command override drives yt-dlp, skip host runtime
            // probes unless the runtime-args seam explicitly supplies them.
            let js_args = if ytdlp_override && std::env::var(ENV_JS_RUNTIME_ARGS).is_err() {
                Vec::new()
            } else {
                let resolution = self.js_runtime.resolve().await;
                let args = resolution.yt_dlp_args();
                if !args.is_empty() {
                    if let Some(arg) = args.get(1) {
                        debug!(
                            "Using {} for yt-dlp (--js-runtimes {})",
                            resolution.runtime_name(),
                            arg
                        );
                    } else {
                        debug!("Using {} for yt-dlp", resolution.runtime_name());
                    }
                }
                args
            };
            if !js_args.is_empty() {
                command.extend(js_args);
            }

            if is_song_search_query(url) {
                command.push(format!("ytsearch:{url}"));
                self.broadcast(format!("🔍 Searching YouTube for: {url}\n"), profile_id);
            } else {
                self.broadcast(format!("📥 Downloading from YouTube: {url}\n"), profile_id);
                command.push(url.to_string());
            }
        } else {
            // SpotDL with platform-specific execution method.
            if let Some(tokens) = env_command_override(ENV_SPOTDL_CMD) {
                command.extend(tokens);
            } else if let Some(program) = self.spotdl_direct_program().await {
                command.push(program);
            } else {
                let python = self
                    .installation
                    .find_python_executable()
                    .await
                    .map_err(|e| {
                        error!("Failed to find Python for SpotDL: {}", e);
                        e
                    })?;
                command.extend(
                    python
                        .split(' ')
                        .filter(|part| !part.is_empty())
                        .map(str::to_string),
                );
                command.push("-m".to_string());
                command.push("spotdl".to_string());
            }

            command.push(url.to_string());
            command.push("--output".to_string());
            command.push(download_path.to_string_lossy().to_string());

            let is_linux = cfg!(target_os = "linux");
            if let Some(fmt) = format.filter(|f| !f.is_empty()) {
                command.push(
                    if is_linux {
                        "--format"
                    } else {
                        "--output-format"
                    }
                    .to_string(),
                );
                command.push(fmt.to_string());
            }

            let combined_threads = match download_threads {
                Some(threads) if threads > 0 => Some(threads),
                _ => match search_threads {
                    Some(threads) if threads > 0 => Some(threads),
                    _ => None,
                },
            };
            if let Some(threads) = combined_threads {
                command.push(
                    if is_linux {
                        "--threads"
                    } else {
                        "--download-threads"
                    }
                    .to_string(),
                );
                command.push(threads.to_string());
            }
        }

        Ok(command)
    }

    async fn spotdl_direct_program(&self) -> Option<String> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let pipx_path = PathBuf::from(user_home())
            .join(".local")
            .join("bin")
            .join("spotdl");
        if tokio::fs::metadata(&pipx_path).await.is_ok() {
            return Some(pipx_path.to_string_lossy().to_string());
        }
        if command_on_path("spotdl").await {
            return Some("spotdl".to_string());
        }
        None
    }

    async fn execute_rate_limit_wait(
        &self,
        rate_limit_info: &RateLimitInfo,
        profile_id: Option<i64>,
    ) {
        let wait_ms = rate_limit_info.wait_time.max(0) as u64 * 1000;
        self.broadcast(
            format!(
                "⏱️ {} detected. Waiting {} seconds before retry...\n",
                rate_limit_info.source.description(),
                rate_limit_info.wait_time
            ),
            profile_id,
        );
        sleep_with_override(wait_ms).await;
    }

    async fn execute_generic_retry_wait(&self, retry_count: i32, profile_id: Option<i64>) {
        let wait_ms = GENERIC_RETRY_BASE_MS * retry_count.max(0) as u64;
        self.broadcast(
            format!("🔄 Retrying in {} seconds...\n", wait_ms / 1000),
            profile_id,
        );
        sleep_with_override(wait_ms).await;
    }
}

async fn sleep_with_override(computed_ms: u64) {
    let actual_ms = wait_override_ms().unwrap_or(computed_ms);
    if actual_ms > 0 {
        tokio::time::sleep(Duration::from_millis(actual_ms)).await;
    }
}

async fn next_line<R: AsyncBufRead + Unpin>(
    lines: &mut Option<Lines<R>>,
) -> std::io::Result<Option<String>> {
    match lines {
        Some(lines) => lines.next_line().await,
        None => Ok(None),
    }
}

fn exit_code_of(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(-1)
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}

// Keep the Java retry constants referenced (documents parity and silences
// dead-code warnings if the legacy constants are inspected).
const _: (u64, i32, u64) = (
    YOUTUBE_RETRY_WAIT_TIME_MS,
    MAX_YOUTUBE_RETRIES,
    YOUTUBE_RETRY_DELAY_MS,
);

#[cfg(test)]
mod tests {
    use super::*;

    fn default_settings() -> SettingsRow {
        SettingsRow::default_with_paths("/music".to_string(), "/videos".to_string())
    }

    #[test]
    fn skipped_song_format1_cleans_artist_and_title() {
        let line = "Skipping \"Daft Punk feat. Pharrell Williams - Get Lucky (Radio Edit)\" as it's already downloaded";
        assert_eq!(
            parse_line_effect(line),
            Some(LineEffect::Skipped {
                artist: "Daft Punk".to_string(),
                title: "Get Lucky".to_string(),
            })
        );
    }

    #[test]
    fn skipped_song_format1_without_separator_falls_through() {
        let line = "Skipping \"No separator here\" as it's already downloaded";
        assert_eq!(parse_line_effect(line), None);
    }

    #[test]
    fn skipped_song_format2_variants() {
        let with_dash = "Skipping 'Artist - Title' by 'Album' as it's already downloaded";
        assert_eq!(
            parse_line_effect(with_dash),
            Some(LineEffect::Skipped {
                artist: "Artist".to_string(),
                title: "Title (Album)".to_string(),
            })
        );
        let without_dash = "Skipping 'Artist' by 'Title' as it's already downloaded";
        assert_eq!(
            parse_line_effect(without_dash),
            Some(LineEffect::Skipped {
                artist: "Artist".to_string(),
                title: "Title".to_string(),
            })
        );
    }

    #[test]
    fn spotdl_and_ytdlp_download_patterns() {
        assert_eq!(
            parse_line_effect("Downloaded \"Artist - Song\": https://open.spotify.com/track/1"),
            Some(LineEffect::DownloadedFile {
                sanitized: "Artist - Song".to_string(),
                raw: "Artist - Song".to_string(),
            })
        );
        // Java sanitizeFilename removes path separators and illegal characters.
        assert_eq!(
            parse_line_effect(
                "[ffmpeg] Merging formats into \"C:\\music\\import\\Artist - Song.mp3\""
            ),
            Some(LineEffect::DownloadedFile {
                sanitized: "CmusicimportArtist - Song.mp3".to_string(),
                raw: "C:\\music\\import\\Artist - Song.mp3".to_string(),
            })
        );
        assert_eq!(
            parse_line_effect("[ExtractAudio] Destination: \"/tmp/import/Artist - Song.mp3\""),
            Some(LineEffect::DownloadedFile {
                sanitized: "tmpimportArtist - Song.mp3".to_string(),
                raw: "/tmp/import/Artist - Song.mp3".to_string(),
            })
        );
        assert_eq!(
            parse_line_effect("[ExtractAudio] Destination: C:\\music\\import\\Artist - Song.mp3"),
            Some(LineEffect::DownloadedFile {
                sanitized: "CmusicimportArtist - Song.mp3".to_string(),
                raw: "C:\\music\\import\\Artist - Song.mp3".to_string(),
            })
        );
        assert_eq!(parse_line_effect("plain output line"), None);
    }

    #[test]
    fn sanitize_filename_edges() {
        assert_eq!(sanitize_filename("..A:B?C* . "), "ABC");
        assert_eq!(sanitize_filename("  .hidden "), "hidden");
        assert_eq!(sanitize_filename("hello world"), "hello world");
    }

    #[test]
    fn clean_title_remaster_variants() {
        assert_eq!(clean_title("Song (Live)"), "Song");
        assert_eq!(clean_title("Song - 2003 Remaster"), "Song");
        assert_eq!(clean_title("Song - 2003 Remastered 2009"), "Song");
        assert_eq!(clean_title("Song - Mono Version Remastered 2002"), "Song");
        assert_eq!(clean_title("(Only Parentheses)"), "(Only Parentheses)");
        assert_eq!(clean_title("  "), "  ");
    }

    #[test]
    fn extract_primary_artist_splits_common_separators() {
        assert_eq!(extract_primary_artist("A, B"), "A");
        assert_eq!(extract_primary_artist("A feat. B"), "A");
        assert_eq!(extract_primary_artist("A & B"), "A");
        assert_eq!(extract_primary_artist("A / B"), "A");
        assert_eq!(extract_primary_artist("Solo"), "Solo");
        assert_eq!(extract_primary_artist(""), "");
    }

    #[test]
    fn url_and_search_classification() {
        assert!(is_song_search_query("Artist - Song"));
        assert!(is_song_search_query("abc"));
        assert!(!is_song_search_query("ab"));
        assert!(!is_song_search_query("   "));
        assert!(!is_song_search_query("https://open.spotify.com/track/abc"));
        assert!(!is_song_search_query("https://www.youtube.com/watch?v=abc"));
        assert!(!is_song_search_query("https://youtu.be/abc"));
        assert!(!is_song_search_query("HTTPS://YOUTUBE.COM/watch?v=abc"));
        assert!(is_youtube_url("https://youtu.be/abc"));
        assert!(is_spotify_url("https://open.spotify.com/track/abc"));
    }

    #[test]
    fn download_strategy_routing() {
        let settings = default_settings();
        let spotify = determine_download_strategy("https://open.spotify.com/track/x", &settings)
            .expect("spotify strategy");
        assert_eq!(spotify.source, SettingsDownloadSource::Spotdl);
        assert!(!spotify.has_fallback);

        let youtube =
            determine_download_strategy("https://youtu.be/x", &settings).expect("youtube strategy");
        assert_eq!(youtube.source, SettingsDownloadSource::Youtube);
        assert!(!youtube.has_fallback);

        let search = determine_download_strategy("Artist - Song", &settings).expect("search");
        assert_eq!(search.source, SettingsDownloadSource::Youtube);
        assert!(search.has_fallback);

        let mut only_spotdl = default_settings();
        only_spotdl.youtube_enabled = Some(false);
        let search = determine_download_strategy("Artist - Song", &only_spotdl).expect("search");
        assert_eq!(search.source, SettingsDownloadSource::Spotdl);
        assert!(!search.has_fallback);
        assert!(determine_download_strategy("https://youtu.be/x", &only_spotdl).is_err());

        let mut none_primary = default_settings();
        none_primary.primary_source = Some("NONE".to_string());
        let search = determine_download_strategy("Artist - Song", &none_primary).expect("search");
        assert_eq!(search.source, SettingsDownloadSource::None);
        assert!(search.has_fallback);

        let mut disabled = default_settings();
        disabled.youtube_enabled = Some(false);
        disabled.spotdl_enabled = Some(false);
        assert_eq!(
            determine_download_strategy("Artist - Song", &disabled),
            Err("No valid download source available".to_string())
        );
        assert_eq!(
            determine_download_strategy("https://open.spotify.com/track/x", &disabled),
            Err("No valid download source available".to_string())
        );
    }

    #[test]
    fn secondary_source_always_alternates() {
        let settings = default_settings();
        assert_eq!(
            get_secondary_source(&settings, SettingsDownloadSource::Youtube),
            SettingsDownloadSource::Spotdl
        );
        assert_eq!(
            get_secondary_source(&settings, SettingsDownloadSource::Spotdl),
            SettingsDownloadSource::Youtube
        );
        assert_eq!(
            get_secondary_source(&settings, SettingsDownloadSource::None),
            SettingsDownloadSource::Youtube
        );
    }

    #[test]
    fn rate_limit_analysis_patterns_and_quirks() {
        let spotdl = analyze_rate_limit(
            "Your application has reached a rate/request limit. Retry will occur after: 7200",
        )
        .expect("rate limit info");
        assert_eq!(spotdl.source, RateLimitSource::Spotdl);
        assert_eq!(spotdl.wait_time, 7200);
        assert!(spotdl.is_long_wait);
        assert_eq!(spotdl.pattern(), "spotdl-rate-limit");

        // The full YouTube wording also matches the SpotDL pattern first.
        let youtube_wording = analyze_rate_limit(
            "Your application has reached a rate/request limit. Retry will occur after: 120 s",
        )
        .expect("rate limit info");
        assert_eq!(youtube_wording.source, RateLimitSource::Spotdl);
        assert_eq!(youtube_wording.wait_time, 120);
        assert!(!youtube_wording.is_long_wait);

        // Bare "429" matches the YouTube pattern without group 1 -> Java returns null.
        assert_eq!(analyze_rate_limit("HTTP Error 429"), None);
        assert_eq!(analyze_rate_limit("nothing here"), None);
    }

    #[test]
    fn rate_limit_fallback_decisions() {
        let mut settings = default_settings();
        let extreme = RateLimitInfo::new(RateLimitSource::Spotdl, 21601);
        assert!(
            rate_limit_fallback_message(&extreme, &settings)
                .unwrap_or_default()
                .contains("Extreme rate limit detected (21601 seconds)")
        );
        let long = RateLimitInfo::new(RateLimitSource::Spotdl, 3601);
        assert!(
            rate_limit_fallback_message(&long, &settings)
                .unwrap_or_default()
                .contains("exceeds acceptable threshold")
        );
        let short = RateLimitInfo::new(RateLimitSource::Spotdl, 60);
        assert_eq!(rate_limit_fallback_message(&short, &settings), None);

        settings.enable_smart_rate_limit_handling = Some(false);
        assert_eq!(rate_limit_fallback_message(&extreme, &settings), None);
    }

    #[test]
    fn retry_and_switch_strategy_rules() {
        let mut settings = default_settings();
        let strategy = DownloadStrategy {
            source: SettingsDownloadSource::Youtube,
            has_fallback: true,
        };

        settings.switch_strategy = Some("IMMEDIATELY".to_string());
        assert!(!should_retry_based_on_strategy(strategy, 0, &settings));
        assert!(!should_switch_to_secondary(strategy, 0, &settings));
        assert!(should_switch_to_secondary(strategy, 1, &settings));

        settings.switch_strategy = Some("AFTER_FAILURES".to_string());
        settings.switch_threshold = Some(3);
        assert!(should_retry_based_on_strategy(strategy, 2, &settings));
        assert!(!should_retry_based_on_strategy(strategy, 3, &settings));
        assert!(!should_switch_to_secondary(strategy, 2, &settings));
        assert!(should_switch_to_secondary(strategy, 3, &settings));

        settings.switch_strategy = Some("ONLY_ON_RATE_LIMIT".to_string());
        assert!(!should_retry_based_on_strategy(strategy, 0, &settings));
        assert!(!should_switch_to_secondary(strategy, 9, &settings));

        settings.switch_strategy = Some("SMART_ADAPTIVE".to_string());
        assert!(should_retry_based_on_strategy(strategy, 1, &settings));
        assert!(!should_retry_based_on_strategy(strategy, 2, &settings));
        assert!(should_switch_to_secondary(strategy, 1, &settings));

        let no_fallback = DownloadStrategy {
            source: SettingsDownloadSource::Youtube,
            has_fallback: false,
        };
        assert!(!should_switch_to_secondary(no_fallback, 5, &settings));
    }

    #[test]
    fn rate_limit_hit_lowercases_output_like_java() {
        assert!(is_rate_limit_hit("Too Many 429 Error Responses"));
        assert!(is_rate_limit_hit("rate limit hit"));
        // Lowercased output still matches the `rate.*limit` alternative.
        assert!(is_rate_limit_hit(
            "Your application has reached a rate/request limit. Retry will occur after: 10"
        ));
        assert!(!is_rate_limit_hit("normal progress line"));
    }

    #[test]
    fn download_result_accumulates_and_reports_processed() {
        let mut result = DownloadResult::default();
        assert!(!result.has_processed_songs());
        result.append_output("line\n");
        assert_eq!(result.output_cache, "line\n");
        result.add_downloaded_file_with_raw("A - B".to_string(), "raw".to_string());
        assert!(result.has_processed_songs());
        assert_eq!(result.downloaded_files, vec!["A - B".to_string()]);
        assert_eq!(result.raw_downloaded_files, vec!["raw".to_string()]);
        result.add_skipped_song("Artist".to_string(), "Title".to_string());
        assert_eq!(
            result.skipped_songs,
            vec![("Artist".to_string(), "Title".to_string())]
        );
    }

    #[test]
    fn metadata_normalization_and_similarity() {
        assert_eq!(
            normalize_for_matching(Some("  Daft Punk - Get Lucky (Remastered) [Live] ")),
            "daft punk get lucky"
        );
        assert_eq!(normalize_for_matching(None), "");
        assert_eq!(normalize_for_matching(Some("Song - 2003 Remaster")), "song");
        assert_eq!(calculate_similarity("abc", "abc"), 1.0);
        assert_eq!(calculate_similarity("", ""), 1.0);
        assert_eq!(calculate_similarity("abc", "xyz"), 0.0);
        assert_eq!(calculate_similarity("abc", "abcdef"), 0.8);
        assert!((calculate_similarity("abcd", "abxx") - 0.5).abs() < 1e-9);
    }

    #[test]
    fn find_best_match_thresholds_and_best_score() {
        use jmedia_db::music_repo::SongRow;
        let candidates = vec![
            SongRow {
                id: 1,
                artist: Some("Daft Punk".to_string()),
                title: Some("Get Lucky".to_string()),
                ..Default::default()
            },
            SongRow {
                id: 2,
                artist: Some("Daft Punk".to_string()),
                title: Some("One More Time".to_string()),
                ..Default::default()
            },
            SongRow {
                id: 3,
                artist: Some("Other".to_string()),
                title: Some("Get Lucky".to_string()),
                ..Default::default()
            },
        ];
        let best =
            find_best_match(Some("Daft Punk"), Some("Get Lucky"), &candidates).expect("match");
        assert_eq!(best.id, 1);
        // Title similarity below threshold -> no match even though another candidate matches title.
        assert!(
            find_best_match(Some("Completely Different"), Some("Get Lucky"), &candidates).is_none()
        );
        assert!(find_best_match(Some("Daft Punk"), Some("Unrelated Words"), &candidates).is_none());
        assert!(find_best_match(Some("Daft Punk"), Some("Get Lucky"), &[]).is_none());
    }

    #[test]
    fn detect_download_source_classification() {
        assert_eq!(
            detect_download_source("Artist - Song"),
            DownloadSource::Youtube
        );
        assert_eq!(
            detect_download_source("https://open.spotify.com/track/x"),
            DownloadSource::Spotdl
        );
        assert_eq!(
            detect_download_source("https://youtube.com/watch?v=x"),
            DownloadSource::Youtube
        );
        // Java's isSongSearchQuery only rejects Spotify/YouTube URLs, so any
        // other URL is treated as a YouTube search query (quirk preserved).
        assert_eq!(
            detect_download_source("https://soundcloud.com/x"),
            DownloadSource::Youtube
        );
        assert_eq!(detect_download_source(""), DownloadSource::YoutubeFallback);
        assert_eq!(
            detect_download_source("ab"),
            DownloadSource::YoutubeFallback
        );
    }

    #[test]
    fn redacts_url_credentials_and_query_for_logs() {
        assert_eq!(
            redact_url_for_log("https://user:pass@example.com/a/b?token=secret#frag"),
            "https://***@example.com/a/b?***"
        );
        assert_eq!(
            redact_url_for_log("https://example.com/path"),
            "https://example.com/path"
        );
        assert_eq!(redact_url_for_log("plain text"), "plain text");
    }

    #[test]
    fn js_runtime_version_parsing_matches_java() {
        assert_eq!(parse_version("v22.13.1\n"), Some(vec![22, 13, 1]));
        assert_eq!(parse_major_version("v22.13.1"), Some(22));
        assert_eq!(parse_version("1.2.11"), Some(vec![1, 2, 11]));
        assert_eq!(parse_version("1.3.14-beta.1"), Some(vec![1, 3, 14, 1]));
        assert_eq!(parse_version("not a version"), None);
        assert_eq!(parse_major_version(""), None);
        assert!(version_in_range(
            &[1, 2, 11],
            &BUN_MIN_VERSION,
            &BUN_MAX_VERSION
        ));
        assert!(version_in_range(
            &[1, 3, 14],
            &BUN_MIN_VERSION,
            &BUN_MAX_VERSION
        ));
        assert!(!version_in_range(
            &[1, 3, 15],
            &BUN_MIN_VERSION,
            &BUN_MAX_VERSION
        ));
        assert!(!version_in_range(
            &[1, 2, 10],
            &BUN_MIN_VERSION,
            &BUN_MAX_VERSION
        ));
        assert_eq!(format_version(&[1, 2, 11]), "1.2.11");
    }

    #[test]
    fn command_override_parsing() {
        assert_eq!(
            parse_command_override(r#"["python","C:\\fake tool.py","--x"]"#),
            Some(vec![
                "python".to_string(),
                "C:\\fake tool.py".to_string(),
                "--x".to_string()
            ])
        );
        assert_eq!(
            parse_command_override("python fake.py --x"),
            Some(vec![
                "python".to_string(),
                "fake.py".to_string(),
                "--x".to_string()
            ])
        );
        assert_eq!(parse_command_override("   "), Some(Vec::new()));
        assert_eq!(parse_command_override("[not json"), None);
    }
}
