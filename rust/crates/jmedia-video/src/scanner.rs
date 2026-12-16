//! Video library scan/import (port of `VideoImportService.scan` / `processVideoFile` /
//! `UnifiedVideoEntityCreationService.createVideoFromNamingResult` with the
//! `SmartNamingService` subset in `jmedia-core::video`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use jmedia_core::video::{
    MediaTechInfo, NamingResult, RawNamingHints, detect_names, detect_smart_names,
    is_sibling_inference_eligible, language_name, parse_subtitle_sidecar, resolve_absolute_number,
};
use jmedia_db::music_repo::now_local_iso;
use jmedia_db::scan_state_repo::{self, ScanStateRow};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, AudioTrackInput, MediaFileRow, SubtitleTrackInput, VideoRow};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::probe;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mkv", ".avi", ".mov", ".wmv", ".flv", ".webm", ".m4v",
];

/// Java `VideoImportService.EXCLUDED_SCAN_DIRS` (path-component names).
const EXCLUDED_SCAN_DIRS: &[&str] = &["hls", "mp4"];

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
            "status": if running { "scanning" } else if total > 0 && current >= total { "completed" } else { "idle" },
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

/// Fast fingerprint: SHA-256 over size + first 64 KiB + last 64 KiB of the file.
async fn fingerprint(path: PathBuf, size: i64) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path).ok()?;
        let mut hasher = Sha256::new();
        hasher.update(size.to_le_bytes());
        let mut buf = vec![0u8; 64 * 1024];
        let n = file.read(&mut buf).ok()?;
        hasher.update(&buf[..n]);
        if size > 64 * 1024 {
            let start = (size as u64).saturating_sub(64 * 1024);
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut tail = vec![0u8; 64 * 1024];
            let n = file.read(&mut tail).ok()?;
            hasher.update(&tail[..n]);
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(hex, "{b:02x}");
        }
        Some(hex)
    })
    .await
    .ok()
    .flatten()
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
    filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_lowercase())
        .unwrap_or_else(|| "mp4".to_string())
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
    if !video.title_manually_edited
        && let Some(title) = naming.title.clone()
    {
        video.title = Some(title);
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
    video.release_year = naming.year.map(|y| y as i64);
    video.confidence_score = naming.confidence;
    video.content_type = Some(
        naming
            .content_type
            .clone()
            .unwrap_or_else(|| "episode".to_string()),
    );
    video.season_suffix = naming.season_suffix.clone();
    if naming.media_type == "episode" {
        if let Some(title) = naming.title.clone() {
            video.episode_title = Some(title);
        }
        if !video.title_manually_edited && video.title.is_none() {
            video.title = Some(fallback_episode_title(video));
        }
    } else {
        if !video.title_manually_edited && video.title.is_none() {
            video.title = video.filename.clone();
        }
        video.content_type = naming.content_type.clone().or(Some("movie".to_string()));
        video.season_suffix = naming.season_suffix.clone();
    }
}

async fn link_series(pool: &SqlitePool, video: &mut VideoRow, naming: &NamingResult) {
    let show = naming.show_name.as_deref().filter(|s| !s.is_empty());
    if naming.media_type == "episode"
        && video.season_number.is_some()
        && let Some(show) = show
    {
        match video_repo::ensure_series(pool, show, naming.year.map(|y| y as i64)).await {
            Ok(series) => {
                video.series_id = Some(series.id);
                if !video.series_title_manually_edited {
                    video.series_title = Some(series.title);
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

    if let (Some(mf), Some(_)) = (&existing_mf, &existing_video)
        && !force_full
        && mf.last_modified == mtime
        && mf.size == size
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
            None,
        ),
        existing_video.as_ref(),
    )
    .await;

    match existing_video {
        Some(mut video) => {
            let preserve_metadata = force_full;
            // Full scan keeps enriched metadata; incremental refresh updates naming/tech only.
            let _ = preserve_metadata;
            apply_naming(&mut video, &naming);
            link_series(pool, &mut video, &naming).await;
            apply_technical_fields(&mut video, &mf, &filename);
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
            link_series(pool, &mut video, &naming).await;
            apply_technical_fields(&mut video, &mf, &filename);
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
        process_file(pool, library_root, abs, force_full, &mut summary).await;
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
    process_file(pool, library_root, file, true, &mut summary).await;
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
        naming = detect_smart_names(
            Some(&tech),
            &filename,
            &rel,
            &RawNamingHints::default(),
            None,
        );
    }
    naming = maybe_apply_sibling_inference(&abs, naming, Some(&video)).await;
    apply_naming(&mut video, &naming);
    link_series(pool, &mut video, &naming).await;
    video.date_modified = Some(now_local_iso());
    video_repo::update_video(pool, &video)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Build audio + subtitle track inputs for a video file: embedded streams from
/// ffprobe plus sidecar subtitle files found next to the video file.
async fn build_track_inputs(
    abs: &Path,
    filename: &str,
    info: &probe::ProbeInfo,
) -> (Vec<AudioTrackInput>, Vec<SubtitleTrackInput>) {
    let abs_str = abs.to_string_lossy().to_string();
    let mut audio: Vec<AudioTrackInput> = Vec::new();
    for (i, t) in info.audio_tracks.iter().enumerate() {
        let lang_name = t.language.as_deref().map(language_name).unwrap_or_default();
        let display = if !lang_name.is_empty() {
            lang_name.clone()
        } else if let Some(title) = t.title.as_deref() {
            title.to_string()
        } else {
            format!("Track {}", i + 1)
        };
        audio.push(AudioTrackInput {
            filename: Some(filename.to_string()),
            full_path: Some(abs_str.clone()),
            format: t.codec.clone(),
            language_code: t.language.clone(),
            language_name: Some(lang_name).filter(|s| !s.is_empty()),
            display_name: Some(display),
            is_default: t.is_default,
            is_embedded: true,
            track_index: Some(t.index),
            codec: t.codec.clone(),
            channels: t.channels,
            bitrate: t.bitrate,
            sample_rate: t.sample_rate,
            title: t.title.clone(),
        });
    }

    // Embedded subtitle streams — mirrors `FFprobeSubtitleService.parseSubtitleStream`:
    // image codecs other than PGS are skipped; text codecs map to `vtt` (ass/ssa keep
    // their format), PGS is registered with format/filename "pgs".
    let mut subs: Vec<SubtitleTrackInput> = Vec::new();
    let mut subtitle_num = 0usize;
    for t in &info.subtitle_tracks {
        let codec = t.codec.clone().unwrap_or_default().to_lowercase();
        let is_pgs = codec == "hdmv_pgs_subtitle" || codec == "pgssub" || codec == "pgs";
        let is_image = matches!(
            codec.as_str(),
            "dvd_subtitle" | "dvdsub" | "dvb_subtitle" | "xsub" | "dvb_teletext" | "dvb_sub"
        );
        if is_image && !is_pgs {
            info!(
                "Skipping image-based subtitle track {} with codec '{}' - not streamable",
                t.index, codec
            );
            continue;
        }
        if !is_pgs
            && !matches!(
                codec.as_str(),
                "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text"
            )
        {
            warn!(
                "Unknown subtitle codec '{}' for track {} - skipping",
                codec, t.index
            );
            continue;
        }
        subtitle_num += 1;
        let lang_code = t
            .language
            .clone()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| "und".to_string());
        let title = t.title.clone().unwrap_or_default();
        let undetermined = lang_code == "und";
        let lang_name = if undetermined {
            if !title.is_empty() {
                title.clone()
            } else {
                format!("Track {subtitle_num}")
            }
        } else {
            language_name(&lang_code)
        };
        let display = if title.is_empty() {
            lang_name.clone()
        } else if undetermined {
            title.clone()
        } else {
            format!("{lang_name} - {title}")
        };
        let sdh = t.is_sdh
            || t.title
                .as_deref()
                .map(|s| {
                    let l = s.to_lowercase();
                    l.contains("sdh") || l.contains("hearing")
                })
                .unwrap_or(false);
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
            is_sdh: sdh,
            is_default: t.is_default,
            is_embedded: true,
            track_index: Some(t.index),
            codec: Some(codec),
        });
    }

    // Sidecar subtitle files next to the video.
    if let Some(parent) = abs.parent() {
        let stem = filename
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(filename);
        if let Ok(mut rd) = tokio::fs::read_dir(parent).await {
            loop {
                let entry = match rd.next_entry().await {
                    Ok(Some(e)) => e,
                    _ => break,
                };
                let name = entry.file_name().to_string_lossy().to_string();
                if name == filename {
                    continue;
                }
                let Ok(ft) = entry.file_type().await else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let Some(sc) = parse_subtitle_sidecar(stem, &name) else {
                    continue;
                };
                let fsize = tokio::fs::metadata(entry.path())
                    .await
                    .ok()
                    .map(|m| m.len() as i64);
                subs.push(SubtitleTrackInput {
                    filename: Some(name.clone()),
                    full_path: Some(entry.path().to_string_lossy().to_string()),
                    format: Some(sc.format.clone()),
                    encoding: None,
                    file_size: fsize,
                    language_code: Some(sc.language_code.clone()).filter(|s| !s.is_empty()),
                    language_name: Some(sc.language_name.clone()).filter(|s| !s.is_empty()),
                    display_name: Some(sc.display_name.clone()),
                    is_forced: sc.forced,
                    is_sdh: sc.sdh,
                    is_default: sc.default,
                    is_embedded: false,
                    track_index: None,
                    codec: Some(sc.format.clone()),
                });
            }
        }
    }
    subs.sort_by(|a, b| {
        b.is_embedded
            .cmp(&a.is_embedded)
            .then_with(|| a.track_index.cmp(&b.track_index))
            .then_with(|| a.filename.cmp(&b.filename))
    });
    (audio, subs)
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
    let (audio, subs) = build_track_inputs(abs, filename, info).await;
    if let Err(e) = video_repo::replace_audio_tracks_for_video(pool, video_id, &audio).await {
        warn!(
            "Video scan: audio track sync failed for video {}: {}",
            video_id, e
        );
    }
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
    let (audio, _subs) = build_track_inputs(abs, &filename, &info).await;
    if audio.is_empty() {
        return 0;
    }
    match video_repo::replace_audio_tracks_for_video(pool, video_id, &audio).await {
        Ok(()) => audio.len(),
        Err(e) => {
            warn!("Audio track sync failed for video {}: {}", video_id, e);
            0
        }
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
    let (_audio, subs) = build_track_inputs(abs, &filename, &info).await;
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
}
