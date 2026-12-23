//! Video library scan/import (port of `VideoImportService.scan` / `processVideoFile` /
//! `UnifiedVideoEntityCreationService.createVideoFromNamingResult` with the
//! `SmartNamingService` subset in `jmedia-core::video`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use jmedia_core::audio_preferences::{AudioPreferenceTrack, select_best_audio_track_index};
use jmedia_core::video::{
    MediaTechInfo, NamingResult, RawNamingHints, SeasonLengthProvider, clean_show_name,
    detect_names, detect_smart_names, is_discoverable_subtitle_filename, is_extras_file,
    is_sibling_inference_eligible, resolve_absolute_number, sidecar_subtitle_metadata,
    subtitle_file_matches_video,
};
use jmedia_db::music_repo::now_local_iso;
use jmedia_db::scan_state_repo::{self, ScanStateRow};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{
    self, AudioTrackInput, MediaFileRow, SeriesRow, SubtitleTrackInput, VideoRow,
};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::probe;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mkv", ".avi", ".mov", ".wmv", ".flv", ".webm", ".m4v",
];

/// Java `VideoImportService.EXCLUDED_SCAN_DIRS` (path-component names).
const EXCLUDED_SCAN_DIRS: &[&str] = &["hls", "mp4"];

/// Java `VideoImportService.FEATURETTE_FOLDERS` (`applyContentType`).
const FEATURETTE_FOLDERS: &[&str] = &[
    "featurette",
    "behind the scenes",
    "behind-the-scenes",
    "bts",
];

/// Java `VideoImportService.startScanState(..., 10)` batch size.
const SCAN_STATE_BATCH_SIZE: i64 = 10;

/// Settings context used by the scanner to evaluate `videoScanThreads`
/// (`VideoScanExecutor.isDisabled`) the same way Java's CDI-injected executor
/// does. Registered by `jmedia_server::video_scan_executor` / startup resume.
struct ScanGateContext {
    settings_pool: SqlitePool,
    default_music_path: String,
    default_video_path: String,
}

static SCAN_GATE: Mutex<Option<ScanGateContext>> = Mutex::new(None);

fn scan_gate_lock() -> std::sync::MutexGuard<'static, Option<ScanGateContext>> {
    match SCAN_GATE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("Video scan gate lock poisoned; recovering");
            poisoned.into_inner()
        }
    }
}

/// Register the settings database used for live `videoScanThreads` checks.
/// Replaces any previous context (useful for tests/restarts in-process).
pub fn configure_scan_gate(
    settings_pool: SqlitePool,
    default_music_path: String,
    default_video_path: String,
) {
    let mut guard = scan_gate_lock();
    *guard = Some(ScanGateContext {
        settings_pool,
        default_music_path,
        default_video_path,
    });
}

fn scan_gate_context() -> Option<(SqlitePool, String, String)> {
    let guard = scan_gate_lock();
    guard.as_ref().map(|ctx| {
        (
            ctx.settings_pool.clone(),
            ctx.default_music_path.clone(),
            ctx.default_video_path.clone(),
        )
    })
}

/// `VideoScanExecutor.autoSize()` = `max(2, availableProcessors / 2)`.
pub fn auto_scan_threads_for(cores: usize) -> usize {
    (cores / 2).max(2)
}

pub fn auto_scan_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    auto_scan_threads_for(cores)
}

/// `PoolSizeResolver.resolve(videoScanThreads, autoSize)`: `null`/0 -> auto,
/// negative -> 0 (off), positive -> manual count.
pub fn resolve_scan_threads(configured: Option<i64>, auto_size: usize) -> usize {
    match configured {
        None | Some(0) => auto_size,
        Some(n) if n < 0 => 0,
        Some(n) => n as usize,
    }
}

/// Resolve `videoScanThreads` against the settings database. Mirrors Java's
/// `resolveThreads()` catch-to-auto behavior; the failure is logged at WARN.
pub async fn resolve_video_scan_threads(
    settings_pool: &SqlitePool,
    default_music_path: &str,
    default_video_path: &str,
) -> usize {
    match settings_repo::get_or_create_settings(
        settings_pool,
        default_music_path,
        default_video_path,
    )
    .await
    {
        Ok(settings) => resolve_scan_threads(settings.video_scan_threads, auto_scan_threads()),
        Err(e) => {
            warn!(
                "VideoScanExecutor: failed to read videoScanThreads setting, falling back to auto: {}",
                e
            );
            auto_scan_threads()
        }
    }
}

/// Live `VideoScanExecutor.isDisabled()` check for scanner entry points. When no
/// settings context has been registered (standalone scanner usage/tests) scanning
/// stays enabled, matching Java's auto fallback.
pub async fn is_video_scan_disabled() -> bool {
    let Some((settings_pool, default_music, default_video)) = scan_gate_context() else {
        return false;
    };
    resolve_video_scan_threads(&settings_pool, &default_music, &default_video).await == 0
}

/// Live scan progress exposed via `GET /api/video/scan-status`
/// (`VideoImportService.ScanProgress(total, current, status, isRunning)`).
pub struct ScanProgress {
    running: AtomicBool,
    total: AtomicI64,
    current: AtomicI64,
    cancelled: AtomicBool,
}

impl Default for ScanProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanProgress {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            total: AtomicI64::new(0),
            current: AtomicI64::new(0),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn start(&self, total: i64) {
        self.total.store(total, Ordering::Relaxed);
        self.current.store(0, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.running.store(true, Ordering::Relaxed);
    }

    /// Restore the current counter after resume seeding
    /// (`currentScanProgress.set(processedPaths.size())`).
    pub fn set_current(&self, current: i64) {
        self.current.store(current, Ordering::Relaxed);
    }

    /// Request cooperative cancellation of the active scan; the scan loop stops
    /// at the next file boundary and closes the scan state as `cancelled`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn tick(&self) {
        self.current.fetch_add(1, Ordering::Relaxed);
    }

    pub fn finish(&self) {
        self.running.store(false, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> Value {
        let running = self.is_running();
        let current = self.current.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        json!({
            "total": total,
            "current": current,
            "status": if running { "RUNNING" } else { "IDLE" },
            "isRunning": running,
        })
    }
}

#[derive(Debug, Default, Clone)]
pub struct ScanSummary {
    pub found: usize,
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Stored video paths of every file that was processed successfully
    /// (including unchanged files); excludes failures.
    pub discovered_paths: Vec<String>,
}

fn is_video_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    if is_partial_or_temp(&lower) {
        return false;
    }
    VIDEO_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn is_partial_or_temp(lower: &str) -> bool {
    if lower.starts_with('.') {
        return true;
    }
    lower.contains(".tmp.")
        || lower.ends_with(".part")
        || lower.contains(".crdownload")
        || lower.contains(".download")
        || lower.contains(".!qb")
}

fn is_excluded_dir(name: &str) -> bool {
    EXCLUDED_SCAN_DIRS.contains(&name.to_lowercase().as_str())
}

fn relative_path(root: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(root).unwrap_or(file);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

async fn collect_video_files(folder: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Video scan: cannot read directory {}: {}", dir.display(), e);
                continue;
            }
        };
        loop {
            let entry = match rd.next_entry().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(e) => {
                    warn!(
                        "Video scan: directory iteration error in {}: {}",
                        dir.display(),
                        e
                    );
                    break;
                }
            };
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                if is_excluded_dir(&name) {
                    continue;
                }
                stack.push(entry.path());
            } else if ft.is_file() && is_video_file(&name) {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    out
}

async fn file_size_and_mtime(path: &Path) -> Option<(i64, i64)> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    let size = meta.len() as i64;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some((size, mtime))
}

/// Java `MediaAnalysisService.generateFingerprint`: MD5 over the size as an
/// 8-byte big-endian long, the first 1 MiB and, when the file is larger than
/// 1 MiB, the last 1 MiB.
async fn fingerprint(path: PathBuf, size: i64) -> Option<String> {
    fn read_prefix(file: &mut std::fs::File, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut total = 0usize;
        while total < buffer.len() {
            match file.read(&mut buffer[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    let display_path = path.clone();
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        const BUFFER_LEN: usize = 1024 * 1024;
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Md5::new();
        hasher.update(size.to_be_bytes());
        let mut buf = vec![0u8; BUFFER_LEN];
        let n = read_prefix(&mut file, &mut buf)?;
        if n > 0 {
            hasher.update(&buf[..n]);
        }
        if size > BUFFER_LEN as i64 {
            file.seek(SeekFrom::Start((size as u64) - BUFFER_LEN as u64))?;
            let n = read_prefix(&mut file, &mut buf)?;
            if n > 0 {
                hasher.update(&buf[..n]);
            }
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(hex, "{b:02x}");
        }
        Ok(hex)
    })
    .await;
    match result {
        Ok(Ok(hash)) => Some(hash),
        Ok(Err(e)) => {
            warn!(
                "Could not generate fingerprint for {}: {}",
                display_path.display(),
                e
            );
            None
        }
        Err(e) => {
            warn!(
                "Could not generate fingerprint for {}: {}",
                display_path.display(),
                e
            );
            None
        }
    }
}

fn calculate_display_resolution(resolution: &str) -> String {
    let parts: Vec<&str> = resolution.split('x').collect();
    if parts.len() != 2 {
        return resolution.to_string();
    }
    match parts[1].parse::<i64>() {
        Ok(h) if h >= 2160 => "4K".to_string(),
        Ok(h) if h >= 1440 => "2K".to_string(),
        Ok(h) if h >= 1080 => "Full HD".to_string(),
        Ok(h) if h >= 720 => "HD".to_string(),
        Ok(_) => "SD".to_string(),
        Err(_) => resolution.to_string(),
    }
}

fn container_from_filename(filename: &str) -> String {
    // Java `UnifiedVideoEntityCreationService.extractContainer`: only accept
    // a dot with at least one character on both sides; otherwise "mp4".
    match filename.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < filename.len() => filename[idx + 1..].to_lowercase(),
        _ => "mp4".to_string(),
    }
}

fn apply_probe_to_media_file(mf: &mut MediaFileRow, info: &probe::ProbeInfo) {
    mf.duration_seconds = info.duration_seconds;
    mf.width = info.width;
    mf.height = info.height;
    mf.video_codec = info.video_codec.clone();
    mf.audio_codec = info.audio_codec.clone();
    mf.container_format = info.container_format.clone();
    mf.bitrate = info.bitrate;
    mf.frame_rate = info.frame_rate;
    mf.pixel_format = info.pixel_format.clone();
    mf.audio_channels = info.audio_channels;
    mf.audio_language = info.audio_language.clone();
    mf.subtitle_languages = info.subtitle_languages.clone();
    mf.aspect_ratio = info.aspect_ratio.clone();
    mf.has_multiple_audio_tracks = info.has_multiple_audio_tracks;
    mf.has_embedded_subtitles = info.has_embedded_subtitles;
}

fn apply_technical_fields(video: &mut VideoRow, mf: &MediaFileRow, filename: &str) {
    let resolution = mf.resolution_string();
    video.resolution = Some(resolution.clone());
    video.display_resolution = Some(calculate_display_resolution(&resolution));
    video.video_codec = mf.video_codec.clone();
    video.audio_codec = mf.audio_codec.clone();
    video.duration = mf.duration_seconds * 1000;
    video.size = mf.size;
    video.file_size = mf.size;
    video.last_modified = mf.last_modified;
    video.quality = Some(mf.quality_indicator().to_string());
    video.container = Some(container_from_filename(filename));
    video.has_subtitles = mf.has_embedded_subtitles;
    video.media_hash = mf.media_hash.clone();
    video.release_group = mf.release_group.clone();
    video.source = mf.source.clone();
    video.has_multiple_audio_track = mf.has_multiple_audio_tracks;
    if let Some(lang) = mf.audio_language.as_deref().filter(|l| !l.is_empty()) {
        video.primary_audio_language = Some(lang.to_string());
    }
    video.auto_select_subtitles = true;
    video.bitrate = mf.bitrate;
    video.frame_rate = mf.frame_rate as i64;
    video.aspect_ratio = mf
        .aspect_ratio
        .as_deref()
        .and_then(|s| s.split(':').next())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
}

/// Java `UnifiedVideoEntityCreationService.extractSeasonFromSeasonName`:
/// fallback season extraction from a custom season folder name such as
/// "Libro 1 Agua" or "Season 2". Returns `None` when no pattern matches.
fn extract_season_from_season_name(season_name: &str) -> Option<i32> {
    if season_name.is_empty() {
        return None;
    }
    const KEYWORDS: &[&str] = &[
        "season",
        "libro",
        "temporada",
        "book",
        "volume",
        "chapter",
        "episode",
        "arco",
        "saga",
        "tome",
        "series",
        "s",
    ];
    let lower = season_name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for start in 0..bytes.len() {
        for keyword in KEYWORDS {
            let kw = keyword.as_bytes();
            if !bytes[start..].starts_with(kw) {
                continue;
            }
            let mut i = start + kw.len();
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && matches!(bytes[i], b'-' | b'_' | b'.' | b' ') {
                i += 1;
            }
            let mut digits = String::new();
            while i < bytes.len() && bytes[i].is_ascii_digit() && digits.len() < 3 {
                digits.push(bytes[i] as char);
                i += 1;
            }
            if !digits.is_empty()
                && let Ok(value) = digits.parse::<i32>()
            {
                return Some(value);
            }
        }
    }

    // Second Java pattern: `^(\d{1,3})\s*[-–—]` (bare number at the start).
    let original = season_name.as_bytes();
    let mut i = 0;
    let mut digits = String::new();
    while i < original.len() && original[i].is_ascii_digit() && digits.len() < 3 {
        digits.push(original[i] as char);
        i += 1;
    }
    if digits.is_empty() {
        return None;
    }
    while i < original.len() && original[i].is_ascii_whitespace() {
        i += 1;
    }
    let rest = &original[i..];
    let is_dash = rest.starts_with(b"-")
        || rest.starts_with("\u{2013}".as_bytes())
        || rest.starts_with("\u{2014}".as_bytes());
    if is_dash {
        digits.parse::<i32>().ok()
    } else {
        None
    }
}

/// Java `VideoImportService.applyContentType`: folder/metadata-driven content
/// type cleanup and season-number normalization after entity creation.
fn apply_content_type(video: &mut VideoRow) {
    if video.content_type.is_none() {
        video.content_type = Some("episode".to_string());
    }
    if let Some(folder) = video.folder.as_deref() {
        let folder_lower = folder.trim().to_lowercase();
        if FEATURETTE_FOLDERS.contains(&folder_lower.as_str()) {
            video.content_type = Some("featurette".to_string());
        }
    }
    let content_type = video.content_type.clone().unwrap_or_default();
    if content_type.eq_ignore_ascii_case("movie")
        && video.season_number.is_some()
        && video.folder.is_none()
    {
        video.season_number = None;
    }
    if (content_type.eq_ignore_ascii_case("extra") || content_type.eq_ignore_ascii_case("special"))
        && video.season_number.is_none()
    {
        video.season_number = Some(0);
    }
}

fn fallback_episode_title(video: &VideoRow) -> String {
    let show = video.series_title.as_deref().unwrap_or("Unknown");
    let season_label = match video.season_number {
        Some(s) => format!("S{s}"),
        None => video
            .content_type
            .as_deref()
            .map(|c| c.to_uppercase())
            .unwrap_or_else(|| "EXT".to_string()),
    };
    format!(
        "{show} - {season_label}E{}",
        video.episode_number.unwrap_or(0)
    )
}

/// Apply a naming result to a video row (port of `createVideoFromNamingResult`'s field
/// assignments, honouring the manual-edit flags).
fn apply_naming(video: &mut VideoRow, naming: &NamingResult) {
    video.video_type = Some(naming.media_type.clone());
    if !video.title_manually_edited {
        video.title = naming.title.clone();
    }
    if !video.series_title_manually_edited {
        video.series_title = naming.show_name.clone();
    }
    if !video.season_manually_edited {
        video.season_number = naming.season.map(|s| s as i64);
    }
    video.season_name = naming.season_name.clone();
    if !video.episode_manually_edited {
        video.episode_number = naming.episode.map(|e| e as i64);
    }
    video.folder = naming.folder.clone();

    if naming.media_type.eq_ignore_ascii_case("episode")
        && let Some(title) = naming.title.clone()
    {
        video.episode_title = Some(title);
    }

    // Java checks the content type that existed BEFORE assigning the naming
    // result's contentType below. Preserve that ordering so the fallback matches.
    if !video.season_manually_edited
        && video.season_number.is_none()
        && let Some(season_name) = video.season_name.as_deref().filter(|s| !s.is_empty())
    {
        let blocked = video
            .content_type
            .as_deref()
            .map(|c| {
                c.eq_ignore_ascii_case("extra")
                    || c.eq_ignore_ascii_case("featurette")
                    || c.eq_ignore_ascii_case("behind_the_scenes")
            })
            .unwrap_or(false);
        if !blocked && let Some(season) = extract_season_from_season_name(season_name) {
            video.season_number = Some(i64::from(season));
        }
    }

    video.release_year = naming.year.map(|y| y as i64);
    video.confidence_score = naming.confidence;

    if naming.media_type.eq_ignore_ascii_case("episode")
        && video.title.is_none()
        && !video.title_manually_edited
    {
        video.title = Some(fallback_episode_title(video));
    }

    // Java assigns contentType after technical/naming fallbacks and before
    // applyContentType runs in the caller.
    video.content_type = Some(
        naming
            .content_type
            .clone()
            .unwrap_or_else(|| "episode".to_string()),
    );
    video.season_suffix = naming.season_suffix.clone();
}

async fn apply_provider_hints(
    pool: &SqlitePool,
    series: &mut SeriesRow,
    naming: &NamingResult,
) -> Result<bool, sqlx::Error> {
    let mut changed = false;
    if let Some(tmdb_id) = naming.provider_tmdb_id {
        let tmdb_id = i64::from(tmdb_id);
        if series.tmdb_id != Some(tmdb_id) {
            series.tmdb_id = Some(tmdb_id);
            changed = true;
        }
    }
    if let Some(imdb_id) = naming.provider_imdb_id.as_deref() {
        let differs = series
            .imdb_id
            .as_deref()
            .map(|current| !current.eq_ignore_ascii_case(imdb_id))
            .unwrap_or(true);
        if differs {
            series.imdb_id = Some(imdb_id.to_string());
            changed = true;
        }
    }
    if let Some(tvdb_id) = naming.provider_tvdb_id {
        let tvdb_id = i64::from(tvdb_id);
        if series.tvdb_id != Some(tvdb_id) {
            series.tvdb_id = Some(tvdb_id);
            changed = true;
        }
    }
    if changed {
        video_repo::update_series_provider_hints(
            pool,
            series.id,
            series.tmdb_id,
            series.imdb_id.as_deref(),
            series.tvdb_id,
        )
        .await?;
        info!(
            "Pinned series '{}' to provider ids from the folder name: tmdb={:?} imdb={:?} tvdb={:?}",
            series.title, series.tmdb_id, series.imdb_id, series.tvdb_id
        );
    }
    Ok(changed)
}

async fn link_series(pool: &SqlitePool, video: &mut VideoRow, naming: &NamingResult) {
    let show = naming.show_name.as_deref().filter(|s| !s.is_empty());
    let standalone_movie = video
        .video_type
        .as_deref()
        .map(|t| t.eq_ignore_ascii_case("movie"))
        .unwrap_or(false)
        && video.season_number.is_none();
    if let Some(show) = show
        && !standalone_movie
    {
        match video_repo::ensure_series(pool, show, naming.year.map(|y| y as i64)).await {
            Ok(mut series) => {
                if let Err(e) = apply_provider_hints(pool, &mut series, naming).await {
                    warn!(
                        "Video scan: failed to pin provider ids on series '{}': {}",
                        show, e
                    );
                }
                video.series_id = Some(series.id);
                if !video.series_title_manually_edited {
                    video.series_title = Some(series.title);
                }
                if let Some(tmdb_id) = naming.provider_tmdb_id
                    && video
                        .tmdb_id
                        .as_deref()
                        .map(|id| id.trim().is_empty())
                        .unwrap_or(true)
                {
                    video.tmdb_id = Some(tmdb_id.to_string());
                }
            }
            Err(e) => {
                warn!("Video scan: ensure_series '{}' failed: {}", show, e);
                video.series_id = None;
            }
        }
        return;
    }
    video.series_id = None;
}

/// Look up an existing MediaFile with the same fingerprint so a moved/renamed file
/// is relocated instead of duplicated.
async fn find_relocation(
    pool: &SqlitePool,
    hash: &str,
    current_path: &str,
) -> Option<(VideoRow, MediaFileRow)> {
    let mf = sqlx::query_as::<_, MediaFileRow>(
        "SELECT id, path, size, last_modified, media_hash, type, duration_seconds, width, height, video_codec, \
         audio_codec, container_format, bitrate, frame_rate, pixel_format, audio_channels, audio_language, \
         subtitle_languages, aspect_ratio, has_multiple_audio_tracks, has_embedded_subtitles, release_group, source \
         FROM media_file WHERE media_hash = ?1 AND path <> ?2 LIMIT 1",
    )
    .bind(hash)
    .bind(current_path)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;
    let video = match mf.path.as_deref() {
        Some(p) => video_repo::find_video_by_path(pool, p)
            .await
            .ok()
            .flatten()?,
        None => return None,
    };
    Some((video, mf))
}

fn media_tech_info(mf: &MediaFileRow) -> MediaTechInfo {
    MediaTechInfo {
        duration_seconds: i32::try_from(mf.duration_seconds).unwrap_or(i32::MAX),
        width: i32::try_from(mf.width).unwrap_or(0),
        height: i32::try_from(mf.height).unwrap_or(0),
        bitrate: i32::try_from(mf.bitrate).unwrap_or(0),
        aspect_ratio: mf.aspect_ratio.clone(),
        has_multiple_audio_tracks: mf.has_multiple_audio_tracks,
        has_embedded_subtitles: mf.has_embedded_subtitles,
    }
}

/// `VideoMetadataService.parseSeasonEpisodeCountsJson` used by the season
/// length provider. Invalid/gapped entries are ignored (matching Java).
fn parse_season_counts_json(raw: Option<&str>) -> Option<BTreeMap<i32, i32>> {
    let raw = raw.filter(|s| !s.trim().is_empty())?;
    let root: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            warn!("[SeasonLengths] Failed to parse season counts JSON: {}", e);
            return None;
        }
    };
    let obj = root.as_object()?;
    let mut counts = BTreeMap::new();
    for (key, value) in obj {
        let Ok(season) = key.trim().parse::<i32>() else {
            continue;
        };
        let count = match value {
            Value::Number(n) => n.as_i64().unwrap_or(-1),
            Value::String(s) => s.trim().parse::<i64>().unwrap_or(-1),
            _ => -1,
        };
        if season > 0 && count > 0 {
            counts.insert(season, count as i32);
        }
    }
    if counts.is_empty() {
        None
    } else {
        Some(counts)
    }
}

/// `MetadataSeasonLengthProvider.parseAndValidateOverride`: seasons contiguous
/// from 1 with positive counts.
fn parse_validated_override(raw: &str) -> Option<BTreeMap<i32, i32>> {
    let counts = parse_season_counts_json(Some(raw))?;
    let size = counts.len() as i32;
    for season in 1..=size {
        if counts.get(&season).copied().unwrap_or(0) <= 0 {
            warn!(
                "[SeasonLengths] Override lengths not contiguous from 1: {}",
                raw
            );
            return None;
        }
    }
    Some(counts)
}

fn select_series_lengths(series: &SeriesRow) -> Option<BTreeMap<i32, i32>> {
    if series.force_absolute_numbering == Some(true)
        && let Some(raw) = series
            .absolute_season_lengths
            .as_deref()
            .filter(|v| !v.trim().is_empty())
    {
        if let Some(override_lengths) = parse_validated_override(raw) {
            return Some(override_lengths);
        }
        warn!(
            "[SeasonLengths] Invalid absoluteSeasonLengths override for '{}', falling through to enriched lengths",
            series.title
        );
    }
    parse_season_counts_json(series.season_episode_counts.as_deref())
}

/// Snapshot-backed port of `MetadataSeasonLengthProvider`: cleaned show title
/// -> immutable per-season episode counts. Loaded once per scan/backfill so
/// `detect_smart_names` can use the synchronous provider trait.
#[derive(Default)]
struct SeriesLengthSnapshot {
    by_title: HashMap<String, BTreeMap<i32, i32>>,
}

impl SeasonLengthProvider for SeriesLengthSnapshot {
    fn get_season_lengths(&self, show_key: &str) -> Option<BTreeMap<i32, i32>> {
        if show_key.trim().is_empty() {
            return None;
        }
        let cleaned = clean_show_name(show_key);
        if cleaned.trim().is_empty() {
            return None;
        }
        self.by_title.get(&cleaned).cloned()
    }
}

async fn load_series_length_snapshot(pool: &SqlitePool) -> SeriesLengthSnapshot {
    let all = match video_repo::list_all_series(pool).await {
        Ok(list) => list,
        Err(e) => {
            warn!(
                "[SeasonLengths] Could not load series for season-length provider: {}",
                e
            );
            return SeriesLengthSnapshot::default();
        }
    };
    let mut by_title = HashMap::new();
    for series in all {
        let cleaned = clean_show_name(&series.title);
        if cleaned.trim().is_empty() {
            continue;
        }
        if let Some(lengths) = select_series_lengths(&series) {
            by_title.entry(cleaned).or_insert(lengths);
        }
    }
    SeriesLengthSnapshot { by_title }
}

/// Java `VideoImportService.parseSeasonFolderName`: unambiguous season folder
/// forms (`Season N`, `S N`/`SN`, `T N`/`TN`, `Temporada N`, `Temp N`,
/// `Series N`, or a bare 1..999 number).
fn parse_sibling_season_folder(folder_name: &str) -> Option<i32> {
    let name = folder_name.trim();
    for prefix in ["season", "temporada", "temp", "series", "s", "t"] {
        if let (Some(head), Some(tail)) = (name.get(..prefix.len()), name.get(prefix.len()..))
            && head.eq_ignore_ascii_case(prefix)
        {
            let rest = tail.trim_start_matches(['-', '_', '.', ' ']);
            if !rest.is_empty() && rest.len() <= 3 && rest.bytes().all(|b| b.is_ascii_digit()) {
                let value = rest.parse::<i32>().ok()?;
                if value >= 1 {
                    return Some(value);
                }
            }
        }
    }
    if !name.is_empty() && name.len() <= 3 && name.bytes().all(|b| b.is_ascii_digit()) {
        let value = name.parse::<i32>().ok()?;
        if (1..=999).contains(&value) {
            return Some(value);
        }
    }
    None
}

async fn count_video_files_in_dir(dir: &Path) -> usize {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) => {
            debug!(
                "Sibling inference: could not count files in {}: {}",
                dir.display(),
                e
            );
            return 0;
        }
    };
    let mut count = 0usize;
    loop {
        match rd.next_entry().await {
            Ok(Some(entry)) => {
                let is_file = entry
                    .file_type()
                    .await
                    .map(|ft| ft.is_file())
                    .unwrap_or(false);
                let name = entry.file_name().to_string_lossy().to_string();
                if is_file && is_video_file(&name) {
                    count += 1;
                }
            }
            Ok(None) => break,
            Err(e) => {
                debug!(
                    "Sibling inference: could not count files in {}: {}",
                    dir.display(),
                    e
                );
                return 0;
            }
        }
    }
    count
}

async fn build_sibling_lengths(show_dir: &Path, folder_season: i32) -> Option<BTreeMap<i32, i32>> {
    let mut rd = match tokio::fs::read_dir(show_dir).await {
        Ok(rd) => rd,
        Err(e) => {
            debug!(
                "Sibling inference skipped: could not list {}: {}",
                show_dir.display(),
                e
            );
            return None;
        }
    };
    let mut by_season: HashMap<i32, Vec<PathBuf>> = HashMap::new();
    loop {
        match rd.next_entry().await {
            Ok(Some(entry)) => {
                let is_dir = entry
                    .file_type()
                    .await
                    .map(|ft| ft.is_dir())
                    .unwrap_or(false);
                if !is_dir {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(season) = parse_sibling_season_folder(&name)
                    && (1..=folder_season).contains(&season)
                {
                    by_season.entry(season).or_default().push(entry.path());
                }
            }
            Ok(None) => break,
            Err(e) => {
                debug!(
                    "Sibling inference skipped: could not list {}: {}",
                    show_dir.display(),
                    e
                );
                return None;
            }
        }
    }
    let show_name = show_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut lengths = BTreeMap::new();
    for season in 1..=folder_season {
        let Some(dirs) = by_season.get(&season) else {
            debug!(
                "Sibling inference skipped: season {} folder missing or ambiguous under {}",
                season, show_name
            );
            return None;
        };
        if dirs.len() != 1 {
            debug!(
                "Sibling inference skipped: season {} folder missing or ambiguous under {}",
                season, show_name
            );
            return None;
        }
        let count = count_video_files_in_dir(&dirs[0]).await as i32;
        if count <= 0 {
            debug!(
                "Sibling inference skipped: season {} folder empty under {}",
                season, show_name
            );
            return None;
        }
        lengths.insert(season, count);
    }
    Some(lengths)
}

/// Port of `VideoImportService.maybeApplySiblingInference`: remaps an episode
/// whose folder is a confirming season folder and whose bare episode number is
/// absolutely numbered across unambiguous sibling season folders.
async fn maybe_apply_sibling_inference(
    file_path: &Path,
    naming: NamingResult,
    existing_video: Option<&VideoRow>,
) -> NamingResult {
    let file_name = file_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let (Some(season), Some(episode)) = (naming.season, naming.episode) else {
        return naming;
    };
    if !is_sibling_inference_eligible(naming.detection_method.as_deref().unwrap_or("")) {
        debug!(
            "Sibling inference not eligible for {} (method={:?})",
            file_name, naming.detection_method
        );
        return naming;
    }
    if let Some(video) = existing_video
        && (video.season_manually_edited || video.episode_manually_edited)
    {
        debug!(
            "Sibling inference skipped for {}: season/episode manually edited",
            file_name
        );
        return naming;
    }
    let Some(parent) = file_path.parent() else {
        return naming;
    };
    let Some(parent_name) = parent.file_name().map(|n| n.to_string_lossy().to_string()) else {
        return naming;
    };
    let Some(folder_season) = parse_sibling_season_folder(&parent_name) else {
        debug!(
            "Sibling inference skipped for {}: parent folder is not a confirming season folder",
            file_name
        );
        return naming;
    };
    if folder_season <= 1 || folder_season != season {
        debug!(
            "Sibling inference skipped for {}: parent folder is not a confirming season folder",
            file_name
        );
        return naming;
    }
    let Some(show_dir) = parent.parent() else {
        return naming;
    };
    if !tokio::fs::metadata(show_dir)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        debug!(
            "Sibling inference skipped for {}: no show directory on disk",
            file_name
        );
        return naming;
    }
    debug!(
        "Sibling inference attempted for {} (S{}E{}, method={:?})",
        file_name, season, episode, naming.detection_method
    );
    let Some(disk_lengths) = build_sibling_lengths(show_dir, folder_season).await else {
        return naming;
    };
    let Some(remapped) = resolve_absolute_number(folder_season, episode, Some(&disk_lengths))
    else {
        debug!(
            "Sibling inference: resolver refused for {} (lengths={:?})",
            file_name, disk_lengths
        );
        return naming;
    };
    debug!(
        "Sibling inference applied for {}: S{}E{} -> S{}E{}",
        file_name, season, episode, remapped.0, remapped.1
    );
    NamingResult {
        media_type: naming.media_type,
        show_name: naming.show_name,
        title: naming.title,
        season: Some(remapped.0),
        episode: Some(remapped.1),
        season_name: naming.season_name,
        folder: naming.folder,
        year: naming.year,
        confidence: naming.confidence,
        reasoning: naming.reasoning,
        content_type: naming.content_type,
        season_suffix: naming.season_suffix,
        detection_method: naming.detection_method,
        provider_tmdb_id: None,
        provider_imdb_id: None,
        provider_tvdb_id: None,
    }
}

async fn process_file(
    pool: &SqlitePool,
    root: &Path,
    abs: &Path,
    force_full: bool,
    season_lengths: &dyn SeasonLengthProvider,
    summary: &mut ScanSummary,
) {
    let file_path_str = abs.to_string_lossy().to_string();
    let filename = abs
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let Some((size, mtime)) = file_size_and_mtime(abs).await else {
        summary.failed += 1;
        return;
    };

    let existing_mf = match video_repo::find_media_file_by_path(pool, &file_path_str).await {
        Ok(mf) => mf,
        Err(e) => {
            warn!(
                "Video scan: media_file lookup failed for {}: {}",
                file_path_str, e
            );
            summary.failed += 1;
            return;
        }
    };
    let existing_video = match video_repo::find_video_by_path(pool, &file_path_str).await {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "Video scan: video lookup failed for {}: {}",
                file_path_str, e
            );
            summary.failed += 1;
            return;
        }
    };

    // Java `processVideoFile` compares only the stored `lastModified`
    // (a missing value counts as changed); size is not part of the check.
    if let (Some(mf), Some(_)) = (&existing_mf, &existing_video)
        && !force_full
        && mf.last_modified == mtime
    {
        summary.skipped += 1;
        return;
    }

    let rel = relative_path(root, abs);

    let probe_info = match probe::ffprobe(abs).await {
        Some(info) => info,
        None => {
            warn!(
                "Video scan: ffprobe failed for {}; importing with basic metadata",
                rel
            );
            probe::ProbeInfo::default()
        }
    };

    let mut mf = existing_mf.unwrap_or_else(|| MediaFileRow {
        path: Some(file_path_str.clone()),
        file_type: Some("video".to_string()),
        ..Default::default()
    });
    mf.path = Some(file_path_str.clone());
    mf.size = size;
    mf.last_modified = mtime;
    if mf.media_hash.is_none() {
        mf.media_hash = fingerprint(abs.to_path_buf(), size).await;
    }
    apply_probe_to_media_file(&mut mf, &probe_info);
    if let Err(e) = video_repo::save_media_file(pool, &mut mf).await {
        warn!(
            "Video scan: failed to save media_file {}: {}",
            file_path_str, e
        );
        summary.failed += 1;
        return;
    }
    let tech = media_tech_info(&mf);
    let naming = maybe_apply_sibling_inference(
        abs,
        detect_smart_names(
            Some(&tech),
            &filename,
            &rel,
            &RawNamingHints::default(),
            Some(season_lengths),
        ),
        existing_video.as_ref(),
    )
    .await;

    match existing_video {
        Some(mut video) => {
            video.filename = Some(filename.clone());
            apply_naming(&mut video, &naming);
            apply_technical_fields(&mut video, &mf, &filename);
            link_series(pool, &mut video, &naming).await;
            apply_content_type(&mut video);
            video.date_modified = Some(now_local_iso());
            if let Err(e) = video_repo::update_video(pool, &video).await {
                warn!(
                    "Video scan: failed to update video {}: {}",
                    file_path_str, e
                );
                summary.failed += 1;
                return;
            }
            sync_media_tracks(pool, abs, &filename, video.id, &probe_info).await;
            summary.updated += 1;
        }
        None => {
            // Relocated / renamed file?
            if let Some(hash) = mf.media_hash.as_deref()
                && let Some((mut moved_video, mut moved_mf)) =
                    find_relocation(pool, hash, &file_path_str).await
            {
                let old_path = moved_mf.path.clone();
                moved_video.path = Some(file_path_str.clone());
                moved_video.filename = Some(filename.clone());
                moved_video.last_modified = mtime;
                moved_video.size = size;
                moved_video.file_size = size;
                if let Err(e) = video_repo::update_video(pool, &moved_video).await {
                    warn!(
                        "Video scan: failed to relocate video {}: {}",
                        moved_video.id, e
                    );
                    summary.failed += 1;
                    return;
                }
                moved_mf.path = Some(file_path_str.clone());
                moved_mf.last_modified = mtime;
                let _ = video_repo::update_media_file(pool, &moved_mf).await;
                if let Some(old) = old_path.as_deref() {
                    let _ = sqlx::query("DELETE FROM media_file WHERE path = ?1 AND id <> ?2")
                        .bind(old)
                        .bind(moved_mf.id)
                        .execute(pool)
                        .await;
                }
                summary.skipped += 1;
                return;
            }

            let mut video = VideoRow::default();
            video.path = Some(file_path_str.clone());
            video.filename = Some(filename.clone());
            video.media_hash = mf.media_hash.clone();
            video.date_added = Some(now_local_iso());
            video.date_modified = video.date_added.clone();
            video.confidence_score = naming.confidence;
            apply_naming(&mut video, &naming);
            apply_technical_fields(&mut video, &mf, &filename);
            link_series(pool, &mut video, &naming).await;
            apply_content_type(&mut video);
            if video.enrichment_status.is_none() {
                video.enrichment_status = Some("NOT_ATTEMPTED".to_string());
            }
            let new_id = match video_repo::insert_video(pool, &video).await {
                Ok(id) => id,
                Err(e) => {
                    warn!(
                        "Video scan: failed to insert video {}: {}",
                        file_path_str, e
                    );
                    summary.failed += 1;
                    return;
                }
            };
            sync_media_tracks(pool, abs, &filename, new_id, &probe_info).await;
            summary.created += 1;
        }
    }
}

async fn complete_scan_state_logged(
    pool: &SqlitePool,
    state: &Option<ScanStateRow>,
    status: &str,
    error_message: Option<&str>,
    processed_files: i64,
) {
    let Some(state) = state else {
        return;
    };
    if let Err(e) =
        scan_state_repo::complete_scan_state(pool, state.id, status, error_message, processed_files)
            .await
    {
        error!(
            "Video scan: failed to mark scan state {} as {}: {}",
            state.id, status, e
        );
    }
}

/// Shared scan lifecycle (`VideoImportService.scan`): disabled gate, stale
/// `running` row interruption/resume, persisted ScanState progress and cleanup.
async fn execute_scan(
    pool: &SqlitePool,
    library_root: &Path,
    walk_dir: &Path,
    progress: &Arc<ScanProgress>,
    force_full: bool,
    missing_message: &str,
) -> ScanSummary {
    let mut summary = ScanSummary::default();

    // VideoImportService.scan: disabled gate runs before stale-state handling.
    if is_video_scan_disabled().await {
        info!("Video scanning is disabled in system settings (videoScanThreads). Scan aborted.");
        return summary;
    }

    let scan_type = if force_full { "full" } else { "incremental" };

    // Handle leftover "running" rows from a previous process before touching disk.
    let previous = match scan_state_repo::find_running_scan_state(pool).await {
        Ok(row) => row,
        Err(e) => {
            error!("Video scan: failed to load previous scan state: {}", e);
            None
        }
    };
    let mut resumed_paths: Vec<String> = Vec::new();
    let mut is_resuming = false;
    if let Some(prev) = previous {
        if !force_full {
            info!(
                "Found interrupted scan from previous session. Will resume from where it left off."
            );
            resumed_paths = prev.processed_paths();
            info!(
                "Resuming: will skip {} already-processed files",
                resumed_paths.len()
            );
            is_resuming = true;
        }
        match scan_state_repo::close_running_scan_states(
            pool,
            "interrupted",
            Some("App restarted mid-scan"),
        )
        .await
        {
            Ok(closed) => debug!(
                "Video scan: closed {} stale running scan state row(s)",
                closed
            ),
            Err(e) => error!(
                "Video scan: failed to close stale running scan state(s): {}",
                e
            ),
        }
    }

    info!(
        "Starting video scan of directory: {} ({})",
        walk_dir.display(),
        scan_type
    );

    match tokio::fs::metadata(walk_dir).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            info!("{}: {}", missing_message, walk_dir.display());
            return summary;
        }
        Err(e) => {
            info!("{}: {}", missing_message, walk_dir.display());
            if e.kind() != std::io::ErrorKind::NotFound {
                error!("Error scanning directory: {}: {}", walk_dir.display(), e);
            } else {
                debug!(
                    "Video scan directory not found: {}: {}",
                    walk_dir.display(),
                    e
                );
            }
            return summary;
        }
    }

    info!("Scanning filesystem...");
    let files = collect_video_files(walk_dir).await;
    summary.found = files.len();
    progress.start(files.len() as i64);
    info!(
        "Video scan started ({} mode): {} files in {}",
        scan_type,
        files.len(),
        walk_dir.display()
    );

    let scan_state = match scan_state_repo::start_scan_state(
        pool,
        &walk_dir.to_string_lossy(),
        scan_type,
        files.len() as i64,
        SCAN_STATE_BATCH_SIZE,
    )
    .await
    {
        Ok(state) => Some(state),
        Err(e) => {
            error!(
                "Video scan: failed to create scan state for {}: {}",
                walk_dir.display(),
                e
            );
            None
        }
    };

    if let Some(state) = &scan_state
        && is_resuming
        && !resumed_paths.is_empty()
    {
        if let Err(e) = scan_state_repo::seed_scan_state_progress(
            pool,
            state.id,
            resumed_paths.len() as i64,
            &resumed_paths,
        )
        .await
        {
            error!(
                "Video scan: failed to persist resumed processed paths for scan state {}: {}",
                state.id, e
            );
        }
        progress.set_current(resumed_paths.len() as i64);
    }

    let resumed_set: HashSet<String> = if is_resuming && !resumed_paths.is_empty() {
        resumed_paths.into_iter().collect()
    } else {
        HashSet::new()
    };
    let files_to_process: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            resumed_set.is_empty() || !resumed_set.contains(&p.to_string_lossy().to_string())
        })
        .collect();
    let remaining_total = files_to_process.len();

    let mut processed_count: i64 = 0;
    let mut completed: usize = 0;
    let mut cancelled = false;
    let season_lengths = load_series_length_snapshot(pool).await;

    for abs in files_to_process {
        if progress.is_cancelled() {
            cancelled = true;
            warn!(
                "Video scan cancelled after {} processed files",
                processed_count
            );
            break;
        }
        let failed_before = summary.failed;
        process_file(
            pool,
            library_root,
            abs,
            force_full,
            &season_lengths,
            &mut summary,
        )
        .await;
        let succeeded = summary.failed == failed_before;
        if succeeded {
            let path_str = abs.to_string_lossy().to_string();
            summary.discovered_paths.push(path_str.clone());
            processed_count += 1;
            if let Some(state) = &scan_state
                && processed_count % SCAN_STATE_BATCH_SIZE == 0
                && let Err(e) = scan_state_repo::update_scan_state(
                    pool,
                    state.id,
                    processed_count,
                    Some(&path_str),
                )
                .await
            {
                error!(
                    "Video scan: failed to persist scan progress ({} processed) for scan state {}: {}",
                    processed_count, state.id, e
                );
            }
        }
        completed += 1;
        progress.tick();
        if completed.is_multiple_of(50) {
            info!("Discovered {} / {} files...", completed, remaining_total);
        }
    }

    progress.finish();

    if cancelled {
        complete_scan_state_logged(
            pool,
            &scan_state,
            "cancelled",
            Some("Scan cancelled"),
            processed_count,
        )
        .await;
        info!(
            "Video scan cancelled: found={} created={} updated={} skipped={} failed={}",
            summary.found, summary.created, summary.updated, summary.skipped, summary.failed
        );
        return summary;
    }

    // Java quirk preserved: normal completion writes uppercase "COMPLETED"
    // (Models/Video/ScanState.java documents lowercase "completed").
    complete_scan_state_logged(pool, &scan_state, "COMPLETED", None, processed_count).await;

    if summary.skipped > 0 {
        info!(
            "Skipped {} unchanged files (incremental scan)",
            summary.skipped
        );
    }
    info!(
        "Discovery phase completed. Found {} new or updated items.",
        summary.discovered_paths.len()
    );
    info!(
        "Video scan completed: found={} created={} updated={} skipped={} failed={}",
        summary.found, summary.created, summary.updated, summary.skipped, summary.failed
    );
    summary
}

/// Scan `library_root` and create/update video rows. When `force_full`, every file is
/// re-probed and renamed (metadata fields are left untouched).
pub async fn scan_library(
    pool: &SqlitePool,
    library_root: &Path,
    progress: &Arc<ScanProgress>,
    force_full: bool,
) -> ScanSummary {
    execute_scan(
        pool,
        library_root,
        library_root,
        progress,
        force_full,
        "Video library folder does not exist",
    )
    .await
}

/// Scan a single directory (recursively) and create/update video rows, resolving
/// relative paths against `library_root` (`VideoImportService.scanAndCreate(dir, force)`).
/// Used by the series rescan / force-refresh endpoints.
pub async fn scan_directory(
    pool: &SqlitePool,
    library_root: &Path,
    directory: &Path,
    progress: &Arc<ScanProgress>,
    force_full: bool,
) -> ScanSummary {
    execute_scan(
        pool,
        library_root,
        directory,
        progress,
        force_full,
        "Video scan directory does not exist",
    )
    .await
}

/// `VideoImportService.scanSingleFile`: re-probe and create/update one file with
/// its stored path kept as-is (force full processing). Returns `None` when the
/// path is missing or not a video file.
pub async fn scan_single_file(
    pool: &SqlitePool,
    library_root: &Path,
    file: &Path,
) -> Option<ScanSummary> {
    if !tokio::fs::metadata(file)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        return None;
    }
    let filename = file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if !is_video_file(&filename) {
        return None;
    }
    let mut summary = ScanSummary {
        found: 1,
        ..ScanSummary::default()
    };
    let season_lengths = load_series_length_snapshot(pool).await;
    process_file(
        pool,
        library_root,
        file,
        true,
        &season_lengths,
        &mut summary,
    )
    .await;
    if summary.failed == 0 {
        summary
            .discovered_paths
            .push(file.to_string_lossy().to_string());
    }
    Some(summary)
}

/// Remove videos of `video_type` whose files no longer exist on disk
/// (`VideoImportService.pruneMissingByType`, called before movies/tvshows scans).
pub async fn prune_missing_by_type(
    pool: &SqlitePool,
    video_type: &str,
    library_root: Option<&Path>,
) -> usize {
    let rows: Vec<VideoRow> = video_repo::list_videos_by_type(pool, video_type)
        .await
        .unwrap_or_default();
    let mut pruned = 0usize;
    for video in rows {
        let Some(path) = video.path.as_deref() else {
            continue;
        };
        let direct = tokio::fs::metadata(path).await.is_ok();
        let resolved = match library_root {
            Some(root) if !direct => tokio::fs::metadata(root.join(path)).await.is_ok(),
            _ => false,
        };
        if !direct && !resolved {
            info!("Pruning missing {}: {} (file not found)", video_type, path);
            match video_repo::delete_video_cascade(pool, &video).await {
                Ok(()) => pruned += 1,
                Err(e) => warn!("Video prune: failed to delete video {}: {}", video.id, e),
            }
        }
    }
    pruned
}

/// Re-scan one video's file for naming + technical metadata (`reloadMetadata(videoId)`).
pub async fn reload_video_metadata(
    pool: &SqlitePool,
    video_id: i64,
    library_root: Option<&Path>,
) -> Result<(), String> {
    let Some(mut video) = video_repo::find_video(pool, video_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Video not found".to_string());
    };
    let Some(path_str) = video.path.clone() else {
        return Err("Video has no path".to_string());
    };
    let abs = PathBuf::from(&path_str);
    let abs = match library_root {
        Some(root) if !abs.is_absolute() || tokio::fs::metadata(&abs).await.is_err() => {
            root.join(&path_str)
        }
        _ => abs,
    };
    if tokio::fs::metadata(&abs).await.is_err() {
        return Err(format!("File missing on disk: {}", abs.display()));
    }
    let filename = abs
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path_str.clone());
    let rel = match library_root {
        Some(root) => relative_path(root, &abs),
        None => filename.clone(),
    };
    let mut naming = detect_names(&filename, &rel);
    if let Some((size, mtime)) = file_size_and_mtime(&abs).await {
        let mut mf = video_repo::find_media_file_by_path(pool, &path_str)
            .await
            .unwrap_or(None)
            .unwrap_or_else(|| MediaFileRow {
                path: Some(path_str.clone()),
                file_type: Some("video".to_string()),
                ..Default::default()
            });
        let old_mtime = mf.last_modified;
        mf.size = size;
        mf.last_modified = mtime;
        if old_mtime != mtime
            && let Some(info) = probe::ffprobe(&abs).await
        {
            apply_probe_to_media_file(&mut mf, &info);
        }
        video_repo::save_media_file(pool, &mut mf)
            .await
            .map_err(|e| e.to_string())?;
        apply_technical_fields(&mut video, &mf, &filename);
        let tech = media_tech_info(&mf);
        let snapshot = load_series_length_snapshot(pool).await;
        naming = detect_smart_names(
            Some(&tech),
            &filename,
            &rel,
            &RawNamingHints::default(),
            Some(&snapshot),
        );
    }
    naming = maybe_apply_sibling_inference(&abs, naming, Some(&video)).await;
    apply_naming(&mut video, &naming);
    link_series(pool, &mut video, &naming).await;
    apply_content_type(&mut video);
    video.date_modified = Some(now_local_iso());
    video_repo::update_video(pool, &video)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

const STEP_RECLASSIFY_EXTRAS: &str = "reclassify-imported-extras";
const STEP_BACKFILL_ABSOLUTE: &str = "backfill-absolute-numbering";

async fn migration_step_done(pool: &SqlitePool, step: &str) -> bool {
    match sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM migration_state WHERE step_name = ?1")
        .bind(step)
        .fetch_one(pool)
        .await
    {
        Ok(count) => count > 0,
        Err(e) => {
            debug!(
                "Migration step check failed for '{}', will run backfill: {}",
                step, e
            );
            false
        }
    }
}

async fn mark_migration_step_done(pool: &SqlitePool, step: &str) {
    let now = now_local_iso();
    if let Err(e) = sqlx::query(
        "INSERT INTO migration_state (step_name, completed_at) VALUES (?1, ?2) \
         ON CONFLICT(step_name) DO UPDATE SET completed_at = excluded.completed_at",
    )
    .bind(step)
    .bind(&now)
    .execute(pool)
    .await
    {
        warn!(
            "Could not record migration step '{}' as done, it will re-run next boot: {}",
            step, e
        );
    }
}

/// `VideoService.reclassifyExtras`: one-time data backfill for Blu-ray extras
/// imported before extras-keyword detection existed. Self-terminating and
/// idempotent (only scans rows still marked as regular episodes).
pub async fn reclassify_extras(pool: &SqlitePool) -> Result<usize, sqlx::Error> {
    let candidates: Vec<VideoRow> = video_repo::list_videos_by_type(pool, "episode")
        .await?
        .into_iter()
        .filter(|v| {
            v.content_type
                .as_deref()
                .map(|c| c.eq_ignore_ascii_case("episode"))
                .unwrap_or(true)
        })
        .collect();
    let total = candidates.len();
    let mut reclassified = 0usize;
    for mut video in candidates {
        let filename = video.filename.clone().unwrap_or_default();
        if !is_extras_file(&filename) {
            continue;
        }
        video.content_type = Some("extra".to_string());
        video.episode_number = Some(0);
        match video_repo::update_video(pool, &video).await {
            Ok(()) => {
                reclassified += 1;
                info!("Reclassified as extra: {} (id={})", filename, video.id);
            }
            Err(e) => {
                warn!(
                    "Extras reclassification skipped for {} (id={}): {}",
                    filename, video.id, e
                );
            }
        }
    }
    if reclassified > 0 {
        info!(
            "Extras backfill: reclassified {} of {} episode rows",
            reclassified, total
        );
    }
    Ok(reclassified)
}

/// `VideoService.backfillAbsoluteNumbering`: recompute season-relative numbers
/// for eligible rows from the current provider-backed naming detection. Manual
/// season/episode edits and null values are never touched.
pub async fn backfill_absolute_numbering(
    pool: &SqlitePool,
    root_path: Option<&Path>,
) -> Result<usize, sqlx::Error> {
    let candidates: Vec<VideoRow> = video_repo::list_videos_by_type(pool, "episode")
        .await?
        .into_iter()
        .filter(|v| {
            v.content_type
                .as_deref()
                .map(|c| c.eq_ignore_ascii_case("episode"))
                .unwrap_or(true)
        })
        .collect();
    let snapshot = load_series_length_snapshot(pool).await;
    let mut scanned = 0usize;
    let mut changed = 0usize;
    let mut skipped_manual = 0usize;
    for mut video in candidates {
        if video.season_number.is_none() || video.episode_number.is_none() {
            continue;
        }
        if video.season_manually_edited || video.episode_manually_edited {
            scanned += 1;
            skipped_manual += 1;
            continue;
        }
        scanned += 1;
        let Some(path_str) = video.path.clone() else {
            continue;
        };
        let Ok(mf) = video_repo::find_media_file_by_path(pool, &path_str).await else {
            warn!(
                "Absolute backfill skipped for row id={}: media file lookup failed",
                video.id
            );
            continue;
        };
        let Some(mf) = mf else {
            continue;
        };
        let path = PathBuf::from(&path_str);
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .or_else(|| video.filename.clone());
        let Some(filename) = filename else {
            continue;
        };
        let relative = match root_path {
            Some(root) if path.starts_with(root) => relative_path(root, &path),
            _ => filename.clone(),
        };
        let tech = media_tech_info(&mf);
        let res = detect_smart_names(
            Some(&tech),
            &filename,
            &relative,
            &RawNamingHints::default(),
            Some(&snapshot),
        );
        let (Some(new_season), Some(new_episode)) = (res.season, res.episode) else {
            continue;
        };
        let new_season = i64::from(new_season);
        let new_episode = i64::from(new_episode);
        if video.season_number == Some(new_season) && video.episode_number == Some(new_episode) {
            continue;
        }
        video.season_number = Some(new_season);
        video.episode_number = Some(new_episode);
        match video_repo::update_video(pool, &video).await {
            Ok(()) => {
                changed += 1;
                info!(
                    "Absolute backfill: remapped {} (id={}) to S{}E{}",
                    filename, video.id, new_season, new_episode
                );
            }
            Err(e) => {
                warn!("Absolute backfill skipped for row id={}: {}", video.id, e);
            }
        }
    }
    info!(
        "Absolute backfill: scanned {} episode row(s), changed {}, skipped-manual {}",
        scanned, changed, skipped_manual
    );
    Ok(changed)
}

/// Startup deferred data backfills (`Migrations/DatabaseMigration`):
/// one-time extras reclassification and absolute-numbering backfill, tracked
/// in `migration_state` so later boots skip them.
pub async fn run_startup_backfills(pool: &SqlitePool, root_path: Option<&Path>) {
    if migration_step_done(pool, STEP_RECLASSIFY_EXTRAS).await {
        debug!("Extras backfill: already completed, skipping");
    } else {
        match reclassify_extras(pool).await {
            Ok(reclassified) => {
                if reclassified > 0 {
                    info!(
                        "Extras backfill: reclassified {} episode row(s) as extras",
                        reclassified
                    );
                }
                mark_migration_step_done(pool, STEP_RECLASSIFY_EXTRAS).await;
            }
            Err(e) => error!("Extras backfill failed: {}", e),
        }
    }

    if migration_step_done(pool, STEP_BACKFILL_ABSOLUTE).await {
        debug!("Absolute backfill: already completed, skipping");
    } else {
        match backfill_absolute_numbering(pool, root_path).await {
            Ok(remapped) => {
                if remapped > 0 {
                    info!(
                        "Absolute backfill: remapped {} episode row(s) to season-relative numbers",
                        remapped
                    );
                }
                mark_migration_step_done(pool, STEP_BACKFILL_ABSOLUTE).await;
            }
            Err(e) => error!("Absolute backfill failed: {}", e),
        }
    }
}

/// `FFprobeAudioService.LANGUAGE_MAP` (ISO 639-2 -> display name).
fn audio_language_name(code: &str) -> Option<&'static str> {
    match code.trim().to_lowercase().as_str() {
        "eng" => Some("English"),
        "spa" => Some("Español"),
        "fre" => Some("Français"),
        "deu" => Some("Deutsch"),
        "ita" => Some("Italiano"),
        "por" => Some("Português"),
        "jpn" => Some("日本語"),
        "kor" => Some("한국어"),
        "chi" => Some("中文"),
        "rus" => Some("Русский"),
        "ara" => Some("العربية"),
        "hin" => Some("हिन्दी"),
        "tha" => Some("ภาษาไทย"),
        "vie" => Some("Tiếng Việt"),
        "nld" => Some("Nederlands"),
        "swe" => Some("Svenska"),
        "nor" => Some("Norsk"),
        "dan" => Some("Dansk"),
        "fin" => Some("Suomi"),
        "pol" => Some("Polski"),
        "tur" => Some("Türkçe"),
        "heb" => Some("עברית"),
        "ces" => Some("Čeština"),
        "hun" => Some("Magyar"),
        "ron" => Some("Română"),
        "bul" => Some("Български"),
        "hrv" => Some("Hrvatski"),
        "srp" => Some("Српски"),
        "ukr" => Some("Українська"),
        "ell" => Some("Ελληνικά"),
        "ind" => Some("Bahasa Indonesia"),
        "msa" => Some("Bahasa Melayu"),
        "tam" => Some("தமிழ்"),
        "tel" => Some("తెలుగు"),
        "mar" => Some("मराठी"),
        "ben" => Some("বাংলা"),
        "guj" => Some("ગુજરાતી"),
        "kan" => Some("ಕನ್ನಡ"),
        "mal" => Some("മലയാളം"),
        "cat" => Some("Català"),
        "eus" => Some("Euskara"),
        "glg" => Some("Galego"),
        _ => None,
    }
}

/// `FFprobeSubtitleService.LANGUAGE_MAP` (ISO 639-2 -> display name).
fn embedded_subtitle_language_name(code: &str) -> Option<&'static str> {
    match code {
        "eng" => Some("English"),
        "spa" => Some("Español"),
        "fre" => Some("Français"),
        "deu" => Some("Deutsch"),
        "ita" => Some("Italiano"),
        "por" => Some("Português"),
        "jpn" => Some("日本語"),
        "kor" => Some("한국어"),
        "chi" => Some("中文"),
        "rus" => Some("Русский"),
        _ => None,
    }
}

fn audio_channel_layout(channels: i64) -> Option<String> {
    match channels {
        0 => None,
        1 => Some("Mono".to_string()),
        2 => Some("Stereo".to_string()),
        6 => Some("5.1".to_string()),
        8 => Some("7.1".to_string()),
        other => Some(format!("{other}ch")),
    }
}

fn java_video_basename(filename: &str) -> String {
    match filename.rfind('.') {
        Some(idx) if idx > 0 => filename[..idx].to_string(),
        _ => filename.to_string(),
    }
}

/// Discover sidecar subtitles the way `EnhancedSubtitleMatcher.discoverExternalSubtitles`
/// does: regular `.srt`/`.vtt`/`.ass`/`.ssa` files under the video folder
/// (recursive depth 3) whose filename, relative folder component, or AI-generated
/// naming matches the video basename.
async fn discover_external_subtitle_inputs(abs: &Path, filename: &str) -> Vec<SubtitleTrackInput> {
    let Some(video_dir) = abs.parent() else {
        return Vec::new();
    };
    if !tokio::fs::metadata(video_dir)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Vec::new();
    }
    let basename = java_video_basename(filename);
    let mut found: Vec<(String, PathBuf, i64)> = Vec::new();
    let mut stack: Vec<(PathBuf, usize, Vec<String>)> =
        vec![(video_dir.to_path_buf(), 0, Vec::new())];
    while let Some((dir, depth, rel_parts)) = stack.pop() {
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Error discovering subtitle files recursively: {}", e);
                continue;
            }
        };
        loop {
            let entry = match rd.next_entry().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(e) => {
                    warn!("Error discovering subtitle files recursively: {}", e);
                    break;
                }
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = match entry.file_type().await {
                Ok(ft) => ft,
                Err(e) => {
                    debug!(
                        "Error inspecting subtitle search entry {}: {}",
                        entry.path().display(),
                        e
                    );
                    continue;
                }
            };
            let next_depth = depth + 1;
            if ft.is_dir() {
                if next_depth < 3 {
                    let mut parts = rel_parts.clone();
                    parts.push(name);
                    stack.push((entry.path(), next_depth, parts));
                }
            } else if ft.is_file()
                && next_depth <= 3
                && is_discoverable_subtitle_filename(&name)
                && subtitle_file_matches_video(&name, &rel_parts, &basename)
            {
                match tokio::fs::metadata(entry.path()).await {
                    Ok(m) => found.push((name, entry.path(), m.len() as i64)),
                    Err(e) => {
                        error!(
                            "Error creating subtitle track from file {}: {}",
                            entry.path().display(),
                            e
                        );
                    }
                }
            }
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    let mut out = Vec::new();
    for (name, path, size) in found {
        let Some(meta) = sidecar_subtitle_metadata(&basename, &name) else {
            continue;
        };
        out.push(SubtitleTrackInput {
            filename: Some(name),
            full_path: Some(path.to_string_lossy().to_string()),
            format: Some(meta.format),
            encoding: None,
            file_size: Some(size),
            language_code: meta.language_code,
            language_name: meta.language_name,
            display_name: Some(meta.display_name),
            is_forced: meta.forced,
            is_sdh: meta.sdh,
            is_default: false,
            is_embedded: false,
            track_index: None,
            codec: None,
            is_ai_generated: meta.is_ai_generated,
        });
    }
    out
}

/// Build audio + subtitle track inputs for a video file, mirroring
/// `FFprobeAudioService.extractAudioTracks` and
/// `EnhancedSubtitleMatcher.discoverSubtitleTracks` (external sidecars first,
/// then embedded subtitle streams, then Java's default-track selection).
async fn build_track_inputs(
    abs: &Path,
    filename: &str,
    stored_path: &str,
    info: &probe::ProbeInfo,
) -> (Vec<AudioTrackInput>, Vec<SubtitleTrackInput>) {
    let mut audio: Vec<AudioTrackInput> = Vec::new();
    for t in &info.audio_tracks {
        let codec = t.codec.clone().unwrap_or_default();
        let index = t.index;
        let raw_lang = t.language.as_deref();
        let lang_code = match raw_lang {
            Some(s)
                if !s.trim().is_empty()
                    && !s.trim().eq_ignore_ascii_case("und")
                    && !s.trim().eq_ignore_ascii_case("unknown") =>
            {
                s.trim().to_lowercase()
            }
            _ => "und".to_string(),
        };
        let lang_name = if lang_code == "und" {
            None
        } else {
            audio_language_name(&lang_code).map(str::to_string)
        };
        let title = t
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let channels = t.channels.unwrap_or(0);
        let layout = audio_channel_layout(channels);
        let mut display = String::new();
        if let Some(lang) = &lang_name {
            display.push_str(lang);
        }
        if let Some(layout) = &layout {
            if !display.is_empty() {
                display.push(' ');
            }
            display.push_str(layout);
        }
        if display.is_empty() {
            if let Some(title) = &title {
                display.push_str(title);
            } else if t.is_default {
                display.push_str("Default");
            } else {
                display.push_str("Audio");
            }
        } else if let Some(title) = &title
            && !title.eq_ignore_ascii_case(&display)
            && lang_name
                .as_deref()
                .map(|lang| !title.eq_ignore_ascii_case(lang))
                .unwrap_or(true)
            && !display.contains(title.as_str())
        {
            display.push_str(" (");
            display.push_str(title);
            display.push(')');
        }
        audio.push(AudioTrackInput {
            filename: Some(format!("audio_{}.{}", index, codec)),
            full_path: Some(stored_path.to_string()),
            format: Some(codec.clone()),
            language_code: Some(lang_code),
            language_name: lang_name,
            display_name: Some(display),
            is_default: t.is_default,
            is_embedded: true,
            track_index: Some(index),
            codec: Some(codec),
            channels: Some(channels),
            bitrate: t.bitrate,
            sample_rate: t.sample_rate,
            title,
        });
    }

    // 1. External sidecar subtitles (Java discoverExternalSubtitles).
    let mut subs = discover_external_subtitle_inputs(abs, filename).await;

    // 2. Embedded subtitle streams (mirrors `FFprobeSubtitleService.parseSubtitleStream`):
    // image codecs other than PGS are skipped; streamable text codecs map to `vtt`
    // (ass/ssa keep their format), PGS is registered with format/filename "pgs".
    // `subtitleNum` advances for every subtitle stream, including skipped ones.
    let mut subtitle_num = 0usize;
    for t in &info.subtitle_tracks {
        subtitle_num += 1;
        let codec = t.codec.clone().unwrap_or_default();
        let is_pgs = codec == "hdmv_pgs_subtitle" || codec == "pgssub";
        let is_image = matches!(
            codec.as_str(),
            "dvd_subtitle" | "pgssub" | "hdmv_pgs_subtitle" | "dvb_subtitle"
        );
        if is_image && !is_pgs {
            debug!(
                "Skipping image-based subtitle track {} with codec '{}' - not streamable",
                t.index, codec
            );
            continue;
        }
        if !is_pgs
            && !matches!(
                codec.as_str(),
                "subrip" | "ass" | "ssa" | "webvtt" | "mov_text"
            )
        {
            warn!(
                "Unknown subtitle codec '{}' for track {} - skipping",
                codec, t.index
            );
            continue;
        }
        let lang_code = t.language.clone().unwrap_or_else(|| "und".to_string());
        let title = t.title.clone().unwrap_or_default();
        let undetermined = lang_code == "und" || lang_code.trim().is_empty();
        let lang_name = if undetermined {
            if !title.is_empty() {
                title.clone()
            } else {
                format!("Track {subtitle_num}")
            }
        } else {
            embedded_subtitle_language_name(&lang_code)
                .map(str::to_string)
                .unwrap_or_else(|| lang_code.to_uppercase())
        };
        let display = if title.is_empty() {
            lang_name.clone()
        } else if undetermined {
            title.clone()
        } else {
            format!("{lang_name} - {title}")
        };
        let (format, internal_filename) = if is_pgs {
            ("pgs".to_string(), format!("internal_{}.pgs", t.index))
        } else if codec == "ass" || codec == "ssa" {
            (codec.clone(), format!("internal_{}.{}", t.index, codec))
        } else {
            ("vtt".to_string(), format!("internal_{}.vtt", t.index))
        };
        subs.push(SubtitleTrackInput {
            filename: Some(internal_filename),
            full_path: None,
            format: Some(format),
            encoding: None,
            file_size: None,
            language_code: Some(lang_code),
            language_name: Some(lang_name),
            display_name: Some(display),
            is_forced: t.is_forced,
            is_sdh: t.is_sdh,
            is_default: t.is_default,
            is_embedded: true,
            track_index: Some(t.index),
            codec: Some(codec),
            is_ai_generated: false,
        });
    }

    // 3. EnhancedSubtitleMatcher.selectDefaultTrack: clear ffprobe/sidecar
    // defaults, pick the first `eng` track, else the first track overall.
    for track in &mut subs {
        track.is_default = false;
    }
    if let Some(eng) = subs
        .iter_mut()
        .find(|track| track.language_code.as_deref() == Some("eng"))
    {
        eng.is_default = true;
    } else if let Some(first) = subs.first_mut() {
        first.is_default = true;
    }
    (audio, subs)
}

/// Persist freshly probed audio tracks and mirror
/// `MediaAnalysisService.extractAndPersistAudioTracks`: set
/// `hasMultipleAudioTrack`, keep an existing `defaultAudioTrackId`, or
/// auto-select the best track via `AudioPreferenceEngine` and store its language.
async fn persist_audio_tracks_and_select(
    pool: &SqlitePool,
    video_id: i64,
    audio: &[AudioTrackInput],
) -> bool {
    let old_video = match video_repo::find_video(pool, video_id).await {
        Ok(video) => video,
        Err(e) => {
            warn!(
                "Video scan: could not load video {} before audio sync: {}",
                video_id, e
            );
            None
        }
    };
    let old_default = old_video.as_ref().and_then(|v| v.default_audio_track_id);
    let preferred_language = old_video
        .and_then(|v| v.preferred_audio_language)
        .filter(|v| !v.trim().is_empty());
    if let Err(e) = video_repo::replace_audio_tracks_for_video(pool, video_id, audio).await {
        warn!("Audio track sync failed for video {}: {}", video_id, e);
        return false;
    }
    if audio.is_empty() {
        return true;
    }
    let tracks = match video_repo::list_audio_tracks(pool, video_id).await {
        Ok(tracks) => tracks,
        Err(e) => {
            warn!(
                "Audio track reload after sync failed for video {}: {}",
                video_id, e
            );
            return true;
        }
    };
    if let Some(old_default) = old_default {
        if let Err(e) =
            video_repo::set_video_default_audio_track(pool, video_id, Some(old_default)).await
        {
            warn!(
                "Could not restore default audio track {} for video {}: {}",
                old_default, video_id, e
            );
        }
        return true;
    }
    let views: Vec<AudioPreferenceTrack<'_>> = tracks
        .iter()
        .map(|track| AudioPreferenceTrack {
            id: track.id,
            language_code: track.language_code.as_deref(),
            channels: track.channels,
            is_default: track.is_default,
            title: track.title.as_deref(),
            display_name: track.display_name.as_deref(),
        })
        .collect();
    if let Some(index) = select_best_audio_track_index(&views, preferred_language.as_deref()) {
        let best = &tracks[index];
        match video_repo::set_video_default_audio_track_and_language(
            pool,
            video_id,
            best.id,
            best.language_code.as_deref(),
        )
        .await
        {
            Ok(()) => info!(
                "Auto-selected default audio track {} (lang={:?}, channels={:?}) for video {}",
                best.id, best.language_code, best.channels, video_id
            ),
            Err(e) => warn!(
                "Failed to auto-select default audio track for video {}: {}",
                video_id, e
            ),
        }
    }
    true
}

/// Populate `audio_track` / `subtitle_track` rows for a video: embedded streams from
/// ffprobe plus sidecar subtitle files found next to the video file.
async fn sync_media_tracks(
    pool: &SqlitePool,
    abs: &Path,
    filename: &str,
    video_id: i64,
    info: &probe::ProbeInfo,
) {
    let stored_path = abs.to_string_lossy().to_string();
    let (audio, subs) = build_track_inputs(abs, filename, &stored_path, info).await;
    let _ = persist_audio_tracks_and_select(pool, video_id, &audio).await;
    // Subtitles merge rather than replace so manual/uploaded/AI tracks survive rescans.
    if let Err(e) = video_repo::merge_discovered_subtitle_tracks(pool, video_id, &subs).await {
        warn!(
            "Video scan: subtitle track sync failed for video {}: {}",
            video_id, e
        );
    }
}

/// On-demand audio track extraction for enrichment (`FFprobeAudioService.extractAudioTracks`
/// + `VideoService.updateAudioTracks`): probe the file and replace the audio track rows.
///
/// Runs when at least one audio stream is found.
pub async fn refresh_audio_tracks_for_video(pool: &SqlitePool, abs: &Path, video_id: i64) -> usize {
    let filename = abs
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let info = match probe::ffprobe(abs).await {
        Some(i) => i,
        None => {
            warn!("FFprobe audio track probe failed for: {}", abs.display());
            return 0;
        }
    };
    let stored_path = video_repo::find_video(pool, video_id)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.path)
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| abs.to_string_lossy().to_string());
    let (audio, _subs) = build_track_inputs(abs, &filename, &stored_path, &info).await;
    if audio.is_empty() {
        return 0;
    }
    if persist_audio_tracks_and_select(pool, video_id, &audio).await {
        audio.len()
    } else {
        0
    }
}

/// On-demand subtitle discovery: probe the file, collect embedded + sidecar
/// subtitles, and merge any new tracks into the DB preserving existing/manual rows.
pub async fn refresh_tracks_for_video(pool: &SqlitePool, abs: &Path, video_id: i64) -> usize {
    let filename = abs
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let info = match probe::ffprobe(abs).await {
        Some(i) => i,
        None => {
            warn!(
                "Subtitle discovery: ffprobe failed for {}; scanning sidecar files only",
                abs.display()
            );
            probe::ProbeInfo::default()
        }
    };
    let stored_path = abs.to_string_lossy().to_string();
    let (_audio, subs) = build_track_inputs(abs, &filename, &stored_path, &info).await;
    match video_repo::merge_discovered_subtitle_tracks(pool, video_id, &subs).await {
        Ok(n) => {
            if n > 0 {
                info!(
                    "Subtitle discovery: merged {} new tracks for video {}",
                    n, video_id
                );
            }
            n
        }
        Err(e) => {
            warn!(
                "Subtitle discovery: merge failed for video {}: {}",
                video_id, e
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn memory_video_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open in-memory sqlite");
        jmedia_db::migrate(&pool).await.expect("run migrations");
        pool
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "jmedia-scanner-test-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn scan_thread_resolution_matches_pool_size_resolver() {
        assert_eq!(resolve_scan_threads(None, 4), 4);
        assert_eq!(resolve_scan_threads(Some(0), 4), 4);
        assert_eq!(resolve_scan_threads(Some(-1), 4), 0);
        assert_eq!(resolve_scan_threads(Some(-9), 4), 0);
        assert_eq!(resolve_scan_threads(Some(1), 4), 1);
        assert_eq!(resolve_scan_threads(Some(12), 4), 12);
        assert_eq!(auto_scan_threads_for(1), 2);
        assert_eq!(auto_scan_threads_for(3), 2);
        assert_eq!(auto_scan_threads_for(4), 2);
        assert_eq!(auto_scan_threads_for(8), 4);
        assert_eq!(auto_scan_threads_for(17), 8);
    }

    #[test]
    fn scan_progress_cancel_and_current_seam() {
        let progress = ScanProgress::new();
        progress.start(10);
        progress.set_current(4);
        progress.tick();
        assert_eq!(progress.snapshot()["current"], 5);
        assert!(!progress.is_cancelled());
        progress.cancel();
        assert!(progress.is_cancelled());
        progress.finish();
        assert!(!progress.is_running());
        progress.start(3);
        assert!(!progress.is_cancelled());
        assert_eq!(progress.snapshot()["current"], 0);
    }

    #[tokio::test]
    async fn scan_library_resumes_skips_recorded_paths_and_closes_stale_row() {
        let pool = memory_video_pool().await;
        let dir = unique_temp_dir("resume");
        tokio::fs::create_dir_all(&dir)
            .await
            .expect("create temp dir");
        let file = dir.join("movie.mkv");
        tokio::fs::write(&file, b"placeholder")
            .await
            .expect("write placeholder");
        let file_path = file.to_string_lossy().to_string();

        let stale =
            scan_state_repo::start_scan_state(&pool, &dir.to_string_lossy(), "incremental", 1, 10)
                .await
                .expect("start stale scan state");
        scan_state_repo::seed_scan_state_progress(
            &pool,
            stale.id,
            1,
            std::slice::from_ref(&file_path),
        )
        .await
        .expect("seed stale paths");

        let progress = Arc::new(ScanProgress::new());
        let summary = scan_library(&pool, &dir, &progress, false).await;
        assert_eq!(summary.found, 1);
        assert_eq!(summary.created, 0);
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.failed, 0);
        assert!(summary.discovered_paths.is_empty());
        assert!(!progress.is_running());

        let stale_row = sqlx::query_as::<_, ScanStateRow>(
            "SELECT id, scan_type, status, start_time, end_time, total_files, processed_files, \
             batch_size, library_path, processed_paths_json, error_message \
             FROM scan_state WHERE id = ?1",
        )
        .bind(stale.id)
        .fetch_one(&pool)
        .await
        .expect("load stale row");
        assert_eq!(stale_row.status.as_deref(), Some("interrupted"));
        assert_eq!(
            stale_row.error_message.as_deref(),
            Some("App restarted mid-scan")
        );
        assert!(stale_row.end_time.is_some());
        assert_eq!(stale_row.processed_paths(), vec![file_path.clone()]);

        let latest = scan_state_repo::find_latest_scan_state(&pool)
            .await
            .expect("latest scan state")
            .expect("completed row");
        assert_ne!(latest.id, stale.id);
        // Java quirk: completion status is uppercase "COMPLETED".
        assert_eq!(latest.status.as_deref(), Some("COMPLETED"));
        assert_eq!(latest.scan_type.as_deref(), Some("incremental"));
        assert_eq!(latest.total_files, 1);
        assert_eq!(latest.processed_files, 1);
        assert_eq!(latest.processed_paths(), vec![file_path]);

        tokio::fs::remove_dir_all(&dir)
            .await
            .expect("remove temp dir");
    }

    fn test_naming(media_type: &str, show_name: Option<&str>, season: Option<i32>) -> NamingResult {
        NamingResult {
            media_type: media_type.to_string(),
            show_name: show_name.map(str::to_string),
            title: Some("Title".to_string()),
            season,
            episode: Some(1),
            season_name: None,
            folder: None,
            year: Some(2024),
            confidence: 1.0,
            reasoning: None,
            content_type: None,
            season_suffix: None,
            detection_method: None,
            provider_tmdb_id: None,
            provider_imdb_id: None,
            provider_tvdb_id: None,
        }
    }

    #[test]
    fn extract_season_from_season_name_matches_java_patterns() {
        assert_eq!(extract_season_from_season_name("Libro 1 Agua"), Some(1));
        assert_eq!(extract_season_from_season_name("Season 02"), Some(2));
        assert_eq!(extract_season_from_season_name("S01"), Some(1));
        assert_eq!(extract_season_from_season_name("Book 3 - Change"), Some(3));
        assert_eq!(extract_season_from_season_name("3 - Title"), Some(3));
        assert_eq!(extract_season_from_season_name("3 \u{2013} Title"), Some(3));
        assert_eq!(extract_season_from_season_name("no number"), None);
        assert_eq!(extract_season_from_season_name(""), None);
    }

    #[test]
    fn apply_content_type_matches_java_folder_and_season_rules() {
        let mut video = VideoRow {
            content_type: Some("episode".to_string()),
            folder: Some("Featurette".to_string()),
            ..Default::default()
        };
        apply_content_type(&mut video);
        assert_eq!(video.content_type.as_deref(), Some("featurette"));

        let mut movie = VideoRow {
            content_type: Some("movie".to_string()),
            season_number: Some(2),
            folder: None,
            ..Default::default()
        };
        apply_content_type(&mut movie);
        assert_eq!(movie.season_number, None);

        let mut extra = VideoRow {
            content_type: Some("extra".to_string()),
            season_number: None,
            ..Default::default()
        };
        apply_content_type(&mut extra);
        assert_eq!(extra.season_number, Some(0));

        let mut special = VideoRow {
            content_type: Some("special".to_string()),
            season_number: Some(1),
            ..Default::default()
        };
        apply_content_type(&mut special);
        assert_eq!(special.season_number, Some(1));

        let mut missing = VideoRow::default();
        apply_content_type(&mut missing);
        assert_eq!(missing.content_type.as_deref(), Some("episode"));
    }

    #[tokio::test]
    async fn link_series_applies_provider_hints_and_links_unseasoned_episodes() {
        let pool = memory_video_pool().await;
        let mut naming = test_naming("episode", Some("Pinned Show"), None);
        naming.provider_tmdb_id = Some(12345);
        naming.provider_imdb_id = Some("tt1234567".to_string());
        naming.provider_tvdb_id = Some(678);
        let mut video = VideoRow {
            video_type: Some("episode".to_string()),
            season_number: None,
            ..Default::default()
        };

        link_series(&pool, &mut video, &naming).await;

        let series_id = video.series_id.expect("episode should link to series");
        let series = video_repo::find_series(&pool, series_id)
            .await
            .expect("series lookup")
            .expect("series row");
        assert_eq!(series.tmdb_id, Some(12345));
        assert_eq!(series.imdb_id.as_deref(), Some("tt1234567"));
        assert_eq!(series.tvdb_id, Some(678));
        assert_eq!(video.tmdb_id.as_deref(), Some("12345"));
        assert_eq!(video.series_title.as_deref(), Some("Pinned Show"));

        // A standalone movie with no season must not be linked or seeded.
        let mut movie_naming = test_naming("movie", Some("Pinned Movie"), None);
        movie_naming.provider_tmdb_id = Some(999);
        let mut movie = VideoRow {
            video_type: Some("movie".to_string()),
            season_number: None,
            ..Default::default()
        };
        link_series(&pool, &mut movie, &movie_naming).await;
        assert_eq!(movie.series_id, None);
        assert_eq!(movie.tmdb_id, None);
    }

    #[test]
    fn series_season_lengths_prefer_valid_forced_override() {
        let mut series = SeriesRow {
            title: "Show".to_string(),
            season_episode_counts: Some(r#"{"1":10,"2":10}"#.to_string()),
            ..Default::default()
        };
        assert_eq!(
            select_series_lengths(&series).map(|m| m.get(&1).copied()),
            Some(Some(10))
        );
        series.force_absolute_numbering = Some(true);
        series.absolute_season_lengths = Some(r#"{"1":25,"2":25}"#.to_string());
        assert_eq!(
            select_series_lengths(&series).map(|m| m.get(&1).copied()),
            Some(Some(25))
        );
        // Invalid override falls through to the enriched counts.
        series.absolute_season_lengths = Some(r#"{"1":25,"3":25}"#.to_string());
        assert_eq!(
            select_series_lengths(&series).map(|m| m.get(&1).copied()),
            Some(Some(10))
        );
    }

    #[tokio::test]
    async fn reclassify_extras_marks_only_extra_rows() {
        let pool = memory_video_pool().await;
        let extra = VideoRow {
            path: Some("/library/Show/Season 1/Show - NCED 25 - Last Moment.mkv".to_string()),
            filename: Some("Show - NCED 25 - Last Moment.mkv".to_string()),
            video_type: Some("episode".to_string()),
            content_type: Some("episode".to_string()),
            episode_number: Some(5),
            ..Default::default()
        };
        let regular = VideoRow {
            path: Some("/library/Show/Season 1/Show S01E02.mkv".to_string()),
            filename: Some("Show S01E02.mkv".to_string()),
            video_type: Some("episode".to_string()),
            content_type: Some("episode".to_string()),
            episode_number: Some(2),
            ..Default::default()
        };
        let extra_id = video_repo::insert_video(&pool, &extra).await.unwrap();
        let regular_id = video_repo::insert_video(&pool, &regular).await.unwrap();

        assert_eq!(reclassify_extras(&pool).await.unwrap(), 1);
        let extra_row = video_repo::find_video(&pool, extra_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(extra_row.content_type.as_deref(), Some("extra"));
        assert_eq!(extra_row.episode_number, Some(0));
        let regular_row = video_repo::find_video(&pool, regular_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(regular_row.content_type.as_deref(), Some("episode"));
        assert_eq!(regular_row.episode_number, Some(2));
    }

    #[tokio::test]
    async fn backfill_absolute_numbering_remaps_bare_number_episode() {
        let pool = memory_video_pool().await;
        let root = unique_temp_dir("abs-backfill");
        let series = video_repo::ensure_series(&pool, "My Show", Some(2020))
            .await
            .unwrap();
        sqlx::query("UPDATE series SET season_episode_counts = ?2 WHERE id = ?1")
            .bind(series.id)
            .bind(r#"{"1":25,"2":25}"#)
            .execute(&pool)
            .await
            .unwrap();
        let video_path = root
            .join("TV Shows")
            .join("My Show")
            .join("Season 2")
            .join("My Show - 026 - Big Fight.mkv");
        let video_path_str = video_path.to_string_lossy().to_string();
        let mut mf = MediaFileRow {
            path: Some(video_path_str.clone()),
            file_type: Some("video".to_string()),
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        video_repo::save_media_file(&pool, &mut mf).await.unwrap();
        let video = VideoRow {
            path: Some(video_path_str.clone()),
            filename: Some("My Show - 026 - Big Fight.mkv".to_string()),
            video_type: Some("episode".to_string()),
            content_type: Some("episode".to_string()),
            series_id: Some(series.id),
            series_title: Some("My Show".to_string()),
            season_number: Some(2),
            episode_number: Some(26),
            ..Default::default()
        };
        let video_id = video_repo::insert_video(&pool, &video).await.unwrap();

        assert_eq!(
            backfill_absolute_numbering(&pool, Some(&root))
                .await
                .unwrap(),
            1
        );
        let updated = video_repo::find_video(&pool, video_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.season_number, Some(2));
        assert_eq!(updated.episode_number, Some(1));
    }
}
