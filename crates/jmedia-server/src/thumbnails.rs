//! Video artwork pipeline — port of the local/storage subset of
//! `Services/ThumbnailService.java` and `Services/VideoStoryboardService.java`:
//!  - thumbnail directory (`<home>/thumbnails`) with canonical `MediaPathResolver`
//!    names, legacy `video_<id>.webp` migration and episode/series fallback
//!  - local sidecar artwork (`poster.jpg`, `poster.png`, `folder.jpg`, `cover.jpg`,
//!    `poster.webp`) and FFmpeg frame extraction (10% / 120 s, `scale=480:-1`, webp)
//!  - width variants (144/288/400/780) cached next to the source and generated with
//!    FFmpeg (no upscaling), preserving aspect ratio and alpha-capable formats
//!  - background thumbnail regeneration worker with live `ThumbnailProcessingStatus`
//!  - storyboard contact sheets: 10x10 tiles of 160x90 frames sampled at
//!    `duration / 100` second intervals, encoded as webp
//!  - WebP→JPEG conversion for clients that cannot decode webp (series artwork)
//!
//!  - multi-size TMDB artwork downloader (`downloadMediaImages` / series variant):
//!    poster / logo / backdrop / hero / still files written as WebP, logos as PNG
//!  - `ensureSeriesMediaImages` TMDB artwork refresh + TMDb marker fast path
//!  - `ensureMediaImages` / `backfillMediaImages` remote artwork refresh loops
//!
//! Also includes hardware-accelerated frame extraction (probed hardware decoder
//! with per-path fallback to software), online TMDb poster/episode-still
//! strategies and WebP/JPEG conversion for Xtream clients.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jmedia_core::media_paths::{self, MediaNaming};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SeriesFields, SeriesRow, VideoRow};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tracing::{debug, error, info, warn};

use crate::AppState;

const TILE_WIDTH: i32 = 160;
const TILE_HEIGHT: i32 = 90;
const COLUMNS: i32 = 10;
const ROWS: i32 = 10;
const TOTAL_TILES: i32 = COLUMNS * ROWS;

/// `Services.Thumbnail.ThumbnailProcessingStatus`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbnailProcessingStatus {
    pub initial_total_jobs: i64,
    pub total_jobs: i64,
    pub processed_jobs: i64,
    pub successful_api: i64,
    pub successful_local: i64,
    pub failed: i64,
    pub is_processing: bool,
    pub current_job: String,
    pub is_online: bool,
    pub last_api_call_time: i64,
    pub estimated_time_remaining: i64,
}

impl Default for ThumbnailProcessingStatus {
    fn default() -> Self {
        Self {
            initial_total_jobs: 0,
            total_jobs: 0,
            processed_jobs: 0,
            successful_api: 0,
            successful_local: 0,
            failed: 0,
            is_processing: false,
            current_job: "Idle".to_string(),
            is_online: true,
            last_api_call_time: 0,
            estimated_time_remaining: 0,
        }
    }
}

impl ThumbnailProcessingStatus {
    /// Wire JSON including Java's three computed getters:
    /// `remainingJobs`, `progressPercentage` and `progressText`.
    pub fn to_json(&self) -> Value {
        let remaining_jobs = self.total_jobs - self.processed_jobs;
        let progress_percentage = if self.initial_total_jobs == 0 {
            0.0
        } else {
            self.processed_jobs as f64 / self.initial_total_jobs as f64 * 100.0
        };
        let progress_text = if !self.is_processing {
            "No active processing".to_string()
        } else {
            let display_current = self.processed_jobs.min(self.initial_total_jobs);
            let display_total = if self.initial_total_jobs > 0 {
                self.initial_total_jobs
            } else {
                self.total_jobs
            };
            format!(
                "Processing {display_current}/{display_total} ({progress_percentage:.1}%) - API: {}, Local: {}, Failed: {}",
                self.successful_api, self.successful_local, self.failed
            )
        };
        json!({
            "initialTotalJobs": self.initial_total_jobs,
            "totalJobs": self.total_jobs,
            "processedJobs": self.processed_jobs,
            "successfulApi": self.successful_api,
            "successfulLocal": self.successful_local,
            "failed": self.failed,
            "isProcessing": self.is_processing,
            "currentJob": self.current_job,
            "isOnline": self.is_online,
            "lastApiCallTime": self.last_api_call_time,
            "estimatedTimeRemaining": self.estimated_time_remaining,
            "remainingJobs": remaining_jobs,
            "progressPercentage": progress_percentage,
            "progressText": progress_text,
        })
    }
}

/// `VideoStoryboardService.StoryboardMetadata`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoryboardMetadata {
    pub interval: f64,
    pub width: i32,
    pub height: i32,
    pub columns: i32,
    pub rows: i32,
    pub total_tiles: i32,
    pub is_ready: bool,
}

/// Result of looking up / starting a storyboard contact sheet.
pub enum StoryboardLookup {
    Ready(PathBuf),
    Generating,
    NotFound,
}

pub struct ThumbnailService {
    home_dir: PathBuf,
    status: Mutex<ThumbnailProcessingStatus>,
    variant_locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    series_image_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    storyboard_generating: Mutex<HashSet<i64>>,
    storyboard_missing_retry_at: Mutex<HashMap<i64, i64>>,
    show_thumbnail_cache: Mutex<HashMap<String, String>>,
    episode_image_cache: Mutex<HashMap<String, String>>,
    hw_decode_failed_paths: Mutex<HashSet<String>>,
}

pub fn build_naming(video: &VideoRow) -> MediaNaming {
    MediaNaming {
        video_id: video.id,
        media_type: video.video_type.clone(),
        imdb_id: video.imdb_id.clone(),
        tmdb_id: video.tmdb_id.clone(),
        tvdb_id: video.tvdb_id.clone(),
        title: video.title.clone(),
        series_title: video.series_title.clone(),
        episode_title: video.episode_title.clone(),
        season_number: video.season_number,
        episode_number: video.episode_number,
        release_year: video.release_year,
    }
}

async fn file_exists(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// A cached resized variant is reusable only when it exists, is non-empty and
/// is at least as new as its source. A zero-byte file left behind by an
/// interrupted FFmpeg run must never be served as an image.
async fn cached_variant_is_usable(variant: &Path, source: &Path) -> bool {
    let (Ok(vm), Ok(sm)) = (
        tokio::fs::metadata(variant).await,
        tokio::fs::metadata(source).await,
    ) else {
        return false;
    };
    if !vm.is_file() || vm.len() == 0 {
        return false;
    }
    match (vm.modified(), sm.modified()) {
        (Ok(vt), Ok(st)) => vt >= st,
        _ => false,
    }
}

/// Move a completed temp output into place, replacing an older destination
/// when the platform's rename does not overwrite it (Windows).
async fn replace_file(temp: &Path, destination: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(temp, destination).await {
        Ok(()) => Ok(()),
        Err(first) => {
            if tokio::fs::metadata(destination).await.is_ok() {
                tokio::fs::remove_file(destination).await?;
                tokio::fs::rename(temp, destination).await
            } else {
                Err(first)
            }
        }
    }
}

/// Convert any image file ffmpeg can decode to WebP at `output`.
async fn convert_image_to_webp(source: &Path, output: &Path) -> bool {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-y", "-i"])
        .arg(source)
        .args(["-frames:v", "1", "-c:v", "libwebp", "-quality", "85"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() && file_exists(output).await => true,
        Ok(Ok(out)) => {
            debug!(
                "Sidecar artwork conversion failed for {}: {}",
                source.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            let _ = tokio::fs::remove_file(output).await;
            false
        }
        _ => {
            let _ = tokio::fs::remove_file(output).await;
            false
        }
    }
}

/// Settings video library path, if configured.
pub async fn library_path(state: &AppState) -> Option<String> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
}

/// Absolute path of a video file (`video.path` absolute, else joined with the library root).
pub async fn video_full_path(state: &AppState, video: &VideoRow) -> Option<PathBuf> {
    let path = video.path.as_deref().filter(|p| !p.trim().is_empty())?;
    let raw = PathBuf::from(path);
    if raw.is_absolute() {
        return Some(raw);
    }
    let lib = library_path(state).await?;
    Some(PathBuf::from(lib).join(raw))
}

/// `ThumbnailService.MediaImagePaths`: local files written by `downloadMediaImages`.
#[derive(Debug, Clone, Default)]
pub struct MediaImagePaths {
    pub poster_path: Option<String>,
    pub logo_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub hero_path: Option<String>,
    pub still_path: Option<String>,
}

fn guess_image_extension(url: &str) -> &'static str {
    let lower = url.to_lowercase();
    if lower.contains(".png") {
        ".png"
    } else if lower.contains(".webp") {
        ".webp"
    } else if lower.contains(".gif") {
        ".gif"
    } else {
        ".jpg"
    }
}

fn abs_path_string(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

/// Test seam: when `JMEDIA_IMAGE_FETCH_BASE` is set, TMDB artwork downloads are
/// fetched from that base instead of `https://image.tmdb.org/t/p` (stored URLs
/// keep the canonical TMDB form).
fn image_fetch_url(image_url: &str) -> String {
    const TMDB_IMAGE_PREFIX: &str = "https://image.tmdb.org/t/p/";
    let Ok(base) = std::env::var("JMEDIA_IMAGE_FETCH_BASE") else {
        return image_url.to_string();
    };
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return image_url.to_string();
    }
    match image_url.strip_prefix(TMDB_IMAGE_PREFIX) {
        Some(rest) => format!("{base}/{rest}"),
        None => image_url.to_string(),
    }
}

async fn download_image_bytes(image_url: &str) -> Option<Vec<u8>> {
    let fetch_url = image_fetch_url(image_url);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Error downloading image {}: {}", image_url, e);
            return None;
        }
    };
    let response = match client
        .get(&fetch_url)
        .header("User-Agent", "JMedia/1.0 (Thumbnail Downloader)")
        .header("Accept", "image/*")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("Error downloading image {}: {}", image_url, e);
            return None;
        }
    };
    let status = response.status();
    if status == reqwest::StatusCode::OK {
        return match response.bytes().await {
            Ok(bytes) => Some(bytes.to_vec()),
            Err(e) => {
                warn!("Error downloading image {}: {}", image_url, e);
                None
            }
        };
    }
    debug!("HTTP {} downloading image: {}", status.as_u16(), image_url);
    None
}

impl ThumbnailService {
    pub fn new(home_dir: PathBuf) -> Self {
        Self {
            home_dir,
            status: Mutex::new(ThumbnailProcessingStatus::default()),
            variant_locks: Mutex::new(HashMap::new()),
            series_image_locks: Mutex::new(HashMap::new()),
            storyboard_generating: Mutex::new(HashSet::new()),
            storyboard_missing_retry_at: Mutex::new(HashMap::new()),
            show_thumbnail_cache: Mutex::new(HashMap::new()),
            episode_image_cache: Mutex::new(HashMap::new()),
            hw_decode_failed_paths: Mutex::new(HashSet::new()),
        }
    }

    pub fn status(&self) -> ThumbnailProcessingStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `ThumbnailService.getThumbnailDirectory` — `<home>/thumbnails`.
    pub async fn thumbnail_dir(&self) -> PathBuf {
        let dir = self.home_dir.join(media_paths::THUMBNAIL_DIR);
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            error!(
                "Error creating thumbnail directory {}: {}",
                dir.display(),
                e
            );
            return self.home_dir.clone();
        }
        dir
    }

    /// `VideoStoryboardService.getStoryboardDirectory` - `Paths.get("storyboards")`
    /// resolved against the process working directory, falling back to `.`.
    pub async fn storyboard_dir(&self) -> PathBuf {
        let dir = PathBuf::from(media_paths::STORYBOARD_DIR);
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            error!(
                "Error creating storyboard directory {}: {}",
                dir.display(),
                e
            );
            return PathBuf::from(".");
        }
        dir
    }

    /// `VideoImportService.resetVideoDatabase`: Java clears the cwd-relative
    /// `thumbnails` and `storyboards` directories (not the actual thumbnail
    /// directory under `~/.jmedia`) and clears the in-memory lookup caches
    /// (`ThumbnailService.clearThumbnailCache`).
    pub async fn clear_generated_media(&self) {
        for dir in [
            PathBuf::from("thumbnails"),
            PathBuf::from(media_paths::STORYBOARD_DIR),
        ] {
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    warn!(
                        "Could not list generated media directory {} for reset: {}",
                        dir.display(),
                        e
                    );
                    continue;
                }
            };
            loop {
                let entry = match rd.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(e) => {
                        warn!(
                            "Could not iterate generated media directory {} for reset: {}",
                            dir.display(),
                            e
                        );
                        break;
                    }
                };
                let path = entry.path();
                if let Err(e) = tokio::fs::remove_file(&path).await {
                    warn!(
                        "Could not delete generated media file {} during reset: {}",
                        path.display(),
                        e
                    );
                }
            }
        }
        self.show_thumbnail_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.episode_image_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.hw_decode_failed_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// `ensureWidthVariant`: resized copy cached next to the source as
    /// `{cacheBaseName}_{width}.{ext}`. Returns the source unchanged for
    /// non-whitelisted widths, missing sources, upscale requests or failures.
    pub async fn ensure_width_variant(
        &self,
        source: &Path,
        cache_base: Option<&str>,
        width: i64,
        ext: &str,
    ) -> PathBuf {
        let source_path = source.to_path_buf();
        if !file_exists(&source_path).await {
            return source_path;
        }
        if width <= 0 || !media_paths::VARIANT_WIDTHS.contains(&width) {
            return source_path;
        }
        let mut normalized_ext = media_paths::normalize_ext(ext);
        if normalized_ext.is_empty() {
            normalized_ext = source_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
                .unwrap_or_default();
        }
        if normalized_ext.is_empty() {
            return source_path;
        }
        let base = cache_base
            .filter(|b| !b.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                source_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image")
                    .to_string()
            });
        let parent = source_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let variant = parent.join(media_paths::variant_file_name(
            &base,
            width,
            &normalized_ext,
        ));
        let lock = {
            let mut map = self.variant_locks.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(variant.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        if cached_variant_is_usable(&variant, &source_path).await {
            return variant;
        }
        if let Ok(vm) = tokio::fs::metadata(&variant).await
            && vm.is_file()
            && vm.len() == 0
        {
            warn!(
                "Removing empty cached width variant for source {} (width={}): {}",
                source_path.display(),
                width,
                variant.display()
            );
            if let Err(e) = tokio::fs::remove_file(&variant).await {
                warn!(
                    "Failed to remove empty cached width variant {}: {}",
                    variant.display(),
                    e
                );
            }
        }

        let Some((src_w, src_h)) = probe_image_dimensions(&source_path).await else {
            return source_path;
        };
        if src_w <= 0 || width >= src_w {
            return source_path;
        }
        let target_h = (((src_h as f64) * (width as f64) / (src_w as f64)).round() as i64).max(1);
        let temp = parent.join(format!(
            "{base}_{width}.tmp-{}.{}",
            std::process::id(),
            normalized_ext
        ));
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-v")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(&source_path)
            .arg("-vf")
            .arg(format!("scale={width}:{target_h}"));
        match normalized_ext.to_lowercase().as_str() {
            "webp" => {
                cmd.args(["-c:v", "libwebp", "-quality", "85"]);
            }
            "jpg" | "jpeg" => {
                cmd.args(["-q:v", "3"]);
            }
            _ => {}
        }
        cmd.arg(&temp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let temp_ready = tokio::fs::metadata(&temp)
                    .await
                    .map(|m| m.is_file() && m.len() > 0)
                    .unwrap_or(false);
                if !temp_ready {
                    let _ = tokio::fs::remove_file(&temp).await;
                    warn!(
                        "Failed to create width variant for source {} (width={}): empty output ({}): {}",
                        source_path.display(),
                        width,
                        temp.display(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                    return source_path;
                }
                match replace_file(&temp, &variant).await {
                    Ok(()) => variant,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&temp).await;
                        warn!(
                            "Failed to store width variant {} for source {} (width={}): {}",
                            variant.display(),
                            source_path.display(),
                            width,
                            e
                        );
                        source_path
                    }
                }
            }
            Ok(Ok(out)) => {
                let _ = tokio::fs::remove_file(&temp).await;
                warn!(
                    "Failed to create width variant for source {} (width={}): {}",
                    source_path.display(),
                    width,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                source_path
            }
            Ok(Err(e)) => {
                let _ = tokio::fs::remove_file(&temp).await;
                debug!(
                    "Width variant generation could not start for {}: {}",
                    source_path.display(),
                    e
                );
                source_path
            }
            Err(_) => {
                let _ = tokio::fs::remove_file(&temp).await;
                warn!(
                    "Width variant timed out for source {} (width={})",
                    source_path.display(),
                    width
                );
                source_path
            }
        }
    }

    /// `extractVideoFrame`: seek to 10% of the duration (max 120 s, default 10 s)
    /// and write one `scale=480:-1` webp frame, trying the probed hardware decoder
    /// first and falling back to software when it fails (remembering failed paths).
    pub async fn extract_video_frame(
        &self,
        state: &AppState,
        video_path: &Path,
        output: &Path,
        duration_ms: i64,
        codec: Option<&str>,
    ) -> bool {
        let seek_seconds = if duration_ms > 0 {
            std::cmp::min(120, (duration_ms / 1000) / 10)
        } else {
            10
        };
        if let Some(parent) = output.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let Some(ffmpeg_path) = state.ffmpeg.find_ffmpeg_executable().await else {
            error!("FFmpeg not found - cannot extract frames");
            return false;
        };
        let path_key = video_path.to_string_lossy().to_string();
        let hw_decoder = state.ffmpeg.get_hardware_decoder(codec).await;
        let failed_already = self
            .hw_decode_failed_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&path_key);
        if let Some(decoder) = hw_decoder.as_deref()
            && !failed_already
        {
            if self
                .run_ffmpeg_frame_extract(
                    &ffmpeg_path,
                    video_path,
                    output,
                    seek_seconds,
                    Some(decoder),
                )
                .await
            {
                return true;
            }
            self.hw_decode_failed_paths
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path_key);
            warn!(
                "Hardware decoder failed for thumbnail, falling back to software: {}",
                video_path.display()
            );
        }
        self.run_ffmpeg_frame_extract(&ffmpeg_path, video_path, output, seek_seconds, None)
            .await
    }

    async fn run_ffmpeg_frame_extract(
        &self,
        ffmpeg_path: &str,
        video_path: &Path,
        output: &Path,
        seek_seconds: i64,
        hw_decoder: Option<&str>,
    ) -> bool {
        let mut cmd = Command::new(ffmpeg_path);
        cmd.args(["-v", "error", "-hide_banner"]);
        if let Some(decoder) = hw_decoder {
            let hwaccel =
                crate::ffmpeg_discovery::FfmpegDiscoveryService::decoder_to_hwaccel_type(decoder)
                    .unwrap_or(decoder);
            cmd.args(["-hwaccel", hwaccel]);
            if decoder.contains("cuvid") {
                cmd.args(["-hwaccel_output_format", "cuda"]);
            }
        }
        let filter = if hw_decoder.is_some_and(|d| d.contains("cuvid")) {
            "hwdownload,scale=480:-1"
        } else {
            "scale=480:-1"
        };
        cmd.args(["-ss"])
            .arg(seek_seconds.to_string())
            .arg("-i")
            .arg(video_path)
            .args([
                "-frames:v",
                "1",
                "-c:v",
                "libwebp",
                "-quality",
                "85",
                "-vf",
                filter,
                "-f",
                "webp",
                "-max_muxing_queue_size",
                "1024",
                "-y",
            ])
            .arg(output)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() && file_exists(output).await => true,
            Ok(Ok(out)) => {
                warn!(
                    "FFmpeg frame extraction failed for: {} (exit {:?}) stderr: {}",
                    video_path.display(),
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                false
            }
            Ok(Err(e)) => {
                error!("FFmpeg frame extract run failed: {}", e);
                false
            }
            Err(_) => {
                warn!(
                    "FFmpeg frame extraction timed out for: {}",
                    video_path.display()
                );
                false
            }
        }
    }

    /// `finalizeThumbnail`: persist the generated path unless a custom path is set.
    async fn finalize_thumbnail(pool: &sqlx::SqlitePool, video_id: i64, path: &Path) -> PathBuf {
        let text = path.to_string_lossy().to_string();
        if let Err(e) = video_repo::update_video_thumbnail_path(pool, video_id, &text).await {
            warn!(
                "Failed to update thumbnail_path for video {}: {}",
                video_id, e
            );
        }
        path.to_path_buf()
    }

    /// `generateThumbnail`: existing DB path → local sidecar artwork → FFmpeg
    /// frame extraction (when `allow_ffmpeg`), with Strategy B/B+ online poster
    /// artwork when `thumbnailPreferApi` is enabled.
    ///
    /// Java `getShowCacheKey`: primary external id, show IMDb id, or
    /// lower-cased/trimmed fallback title.
    fn get_show_cache_key(video: &VideoRow, fallback_title: Option<&str>) -> Option<String> {
        if let Some(id) = build_naming(video).primary_id() {
            return Some(id);
        }
        let show_imdb_id = video
            .show_imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if video
            .video_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("episode"))
            .unwrap_or(false)
            && let Some(show_imdb) = show_imdb_id
        {
            return Some(show_imdb.to_string());
        }
        if let Some(show_imdb) = show_imdb_id {
            return Some(show_imdb.to_string());
        }
        fallback_title
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
    }

    /// Java `getEpisodeCacheKey`.
    fn get_episode_cache_key(
        video: &VideoRow,
        series_title: Option<&str>,
        season: i64,
        episode: i64,
    ) -> String {
        if let Some(show_imdb) = video
            .show_imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("{show_imdb}_S{season:02}E{episode:02}");
        }
        format!("{}_s{season}e{episode}", series_title.unwrap_or("null"))
            .trim()
            .to_lowercase()
    }

    fn thumbnail_api_delay() -> Duration {
        let millis = std::env::var("JMEDIA_THUMBNAIL_API_DELAY_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(500);
        Duration::from_millis(millis)
    }

    /// Java `downloadImage(url, outputPath)`: raw bytes written straight to
    /// the target path with a User-Agent header.
    async fn download_thumbnail_image(&self, url: &str, output_path: &Path) -> Result<(), String> {
        let raw = download_image_bytes(url)
            .await
            .ok_or_else(|| format!("Failed to download image: {url}"))?;
        if raw.is_empty() {
            return Err(format!("Failed to download image: {url}"));
        }
        tokio::fs::write(output_path, &raw)
            .await
            .map_err(|e| format!("Failed to write image {}: {e}", output_path.display()))
    }

    /// Java `downloadAndConvertToWebP`: decode and re-encode to WebP, falling
    /// back to the original bytes when conversion fails.
    async fn download_and_convert_to_webp(
        &self,
        url: &str,
        output_path: &Path,
    ) -> Result<(), String> {
        let raw = download_image_bytes(url)
            .await
            .ok_or_else(|| format!("Failed to download image: {url}"))?;
        if raw.is_empty() {
            return Err(format!("Failed to download image: {url}"));
        }
        let temp_path = output_path.with_extension("download.tmp");
        match tokio::fs::write(&temp_path, &raw).await {
            Ok(()) => {
                let converted = convert_image_to_webp(&temp_path, output_path).await;
                let _ = tokio::fs::remove_file(&temp_path).await;
                if converted {
                    return Ok(());
                }
                warn!(
                    "WebP conversion failed for {}, falling back to original format: ffmpeg conversion failed",
                    output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                );
            }
            Err(e) => {
                debug!(
                    "Could not stage thumbnail download {}: {}",
                    temp_path.display(),
                    e
                );
                let _ = tokio::fs::remove_file(&temp_path).await;
            }
        }
        tokio::fs::write(output_path, &raw)
            .await
            .map_err(|e| format!("Failed to write image {}: {e}", output_path.display()))
    }

    /// Strategy B+: after a poster URL download, fetch and store all multi-size
    /// TMDb images and persist the updated paths.
    async fn fetch_and_store_multi_images(
        &self,
        state: &AppState,
        video: &VideoRow,
        type_: &str,
        title: &str,
    ) -> Result<(), String> {
        let tmdb_images = crate::metadata_images::fetch_media_images(
            state,
            type_,
            title,
            video.release_year,
            video.series_title.as_deref(),
            video.season_number,
            video.episode_number,
            None,
        )
        .await;
        let paths = self
            .download_media_images(
                video.id,
                tmdb_images.poster_url.as_deref(),
                tmdb_images.logo_url.as_deref(),
                tmdb_images.backdrop_url.as_deref(),
                tmdb_images.hero_url.as_deref(),
                tmdb_images.still_url.as_deref(),
            )
            .await;
        let mut refresher = video.clone();
        if let Some(poster) = paths.poster_path {
            refresher.poster_path = Some(poster);
        }
        if let Some(logo) = paths.logo_path {
            refresher.logo_path = Some(logo);
        }
        if let Some(backdrop) = paths.backdrop_path {
            refresher.backdrop_path = Some(backdrop);
        }
        if let Some(hero) = paths.hero_path {
            refresher.hero_path = Some(hero);
        }
        if let Some(still) = paths.still_path {
            refresher.still_path = Some(still);
        }
        self.persist_video_image_paths(
            &state.video_db,
            video.id,
            &refresher.poster_path,
            &refresher.logo_path,
            &refresher.backdrop_path,
            &refresher.hero_path,
            &refresher.still_path,
        )
        .await
        .map_err(|e| e.to_string())
    }

    pub async fn generate_thumbnail(
        &self,
        state: &AppState,
        video: &VideoRow,
        full_path: &Path,
        allow_ffmpeg: bool,
    ) -> Option<PathBuf> {
        let pool = &state.video_db;
        if let Some(tp) = video
            .thumbnail_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
        {
            let existing = PathBuf::from(tp);
            if file_exists(&existing).await {
                info!("Using existing thumbnail for video ID {}: {}", video.id, tp);
                return Some(existing);
            }
        }
        let dir = self.thumbnail_dir().await;
        let output = dir.join(build_naming(video).thumbnail_name());

        // Strategy A: local sidecar artwork.
        if let Some(video_dir) = full_path.parent() {
            for name in [
                "poster.jpg",
                "poster.png",
                "folder.jpg",
                "cover.jpg",
                "poster.webp",
            ] {
                let sidecar = video_dir.join(name);
                if file_exists(&sidecar).await {
                    info!("Found local sidecar artwork for ID {}: {}", video.id, name);
                    // Java copies the sidecar bytes into a `.webp` path; convert to real
                    // WebP so the served Content-Type always matches the payload, falling
                    // back to a raw copy when ffmpeg cannot decode the sidecar.
                    let ok = if convert_image_to_webp(&sidecar, &output).await {
                        true
                    } else {
                        match tokio::fs::copy(&sidecar, &output).await {
                            Ok(_) => true,
                            Err(e) => {
                                warn!(
                                    "Failed to copy sidecar artwork {} for video {}: {}",
                                    sidecar.display(),
                                    video.id,
                                    e
                                );
                                false
                            }
                        }
                    };
                    if ok {
                        return Some(Self::finalize_thumbnail(pool, video.id, &output).await);
                    }
                }
            }
        }

        // Strategy B: online poster artwork (TMDb), when enabled.
        let settings = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                error!(
                    "Error generating thumbnail for video {}: failed to load settings: {}",
                    video.id, e
                );
                return None;
            }
        };
        if settings.thumbnail_prefer_api == Some(true) {
            let type_ = video
                .video_type
                .clone()
                .unwrap_or_else(|| "movie".to_string());
            let title = if type_.eq_ignore_ascii_case("episode")
                && video
                    .series_title
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
            {
                video.series_title.clone()
            } else {
                video.title.clone().or_else(|| video.series_title.clone())
            };
            if let Some(title) = title {
                let show_cache_key = Self::get_show_cache_key(video, Some(title.as_str()));
                let cached_api_url = show_cache_key.as_ref().and_then(|key| {
                    self.show_thumbnail_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(key)
                        .cloned()
                });
                if let Some(cached_url) = cached_api_url {
                    info!("Using cached poster URL for show: {}", title);
                    if let Err(e) = self.download_thumbnail_image(&cached_url, &output).await {
                        error!("Error generating thumbnail for video {}: {}", video.id, e);
                        return None;
                    }
                    info!(
                        "Strategy B+: Fetching multi-size images for cached show: {}",
                        title
                    );
                    if let Err(e) = self
                        .fetch_and_store_multi_images(state, video, &type_, &title)
                        .await
                    {
                        warn!(
                            "Strategy B+: Multi-image fetch failed for cached video {}: {}",
                            video.id, e
                        );
                    } else {
                        info!(
                            "Strategy B+: Updated image paths for cached video {}",
                            video.id
                        );
                    }
                    return Some(Self::finalize_thumbnail(pool, video.id, &output).await);
                }

                info!("Attempting online artwork fetch for: {}", title);
                let api_url = crate::metadata_images::fetch_poster_url(
                    state,
                    &type_,
                    &title,
                    video.release_year,
                )
                .await;
                tokio::time::sleep(Self::thumbnail_api_delay()).await;
                if let Some(api_url) = api_url {
                    if let Some(key) = &show_cache_key {
                        self.show_thumbnail_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(key.clone(), api_url.clone());
                    }
                    if let Err(e) = self.download_thumbnail_image(&api_url, &output).await {
                        error!("Error generating thumbnail for video {}: {}", video.id, e);
                        return None;
                    }
                    info!("Strategy B+: Fetching multi-size images for: {}", title);
                    if let Err(e) = self
                        .fetch_and_store_multi_images(state, video, &type_, &title)
                        .await
                    {
                        warn!(
                            "Strategy B+: Multi-image fetch failed for {}: {}",
                            video.id, e
                        );
                    } else {
                        info!("Strategy B+: Updated image paths for video {}", video.id);
                    }
                    return Some(Self::finalize_thumbnail(pool, video.id, &output).await);
                }
            }
        }

        // Strategy C: FFmpeg frame extraction.
        if allow_ffmpeg {
            info!(
                "No artwork found for ID {}, falling back to FFmpeg extraction",
                video.id
            );
            if self
                .extract_video_frame(
                    state,
                    full_path,
                    &output,
                    video.duration,
                    video.video_codec.as_deref(),
                )
                .await
            {
                return Some(Self::finalize_thumbnail(pool, video.id, &output).await);
            }
        } else {
            debug!(
                "Skipping FFmpeg extraction for ID {} (background queue mode)",
                video.id
            );
        }
        None
    }

    /// `getThumbnailPathWithFallback`: canonical file → legacy migration →
    /// on-demand generation → sibling-episode fallback.
    /// `generateThumbnailWithContext`: with `is_batch_mode=false` an episode
    /// with season/episode numbers first fetches the episode still (cached per
    /// episode) and stores it as WebP under the canonical thumbnail name; falls
    /// back to `generateThumbnail`. `getOrFetchEpisodeThumbnail` uses this with
    /// `false`.
    pub async fn generate_thumbnail_with_context(
        &self,
        state: &AppState,
        video: &VideoRow,
        full_path: &Path,
        is_batch_mode: bool,
    ) -> Option<PathBuf> {
        let outcome: Result<Option<PathBuf>, String> = async {
            let Some(video) = video_repo::find_video(&state.video_db, video.id)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            let canonical = self
                .thumbnail_dir()
                .await
                .join(build_naming(&video).thumbnail_name());
            if !is_batch_mode
                && video
                    .video_type
                    .as_deref()
                    .map(|t| t.eq_ignore_ascii_case("episode"))
                    .unwrap_or(false)
                && let (Some(season), Some(episode)) = (video.season_number, video.episode_number)
            {
                let key = Self::get_episode_cache_key(
                    &video,
                    video.series_title.as_deref(),
                    season,
                    episode,
                );
                let cached_episode = self
                    .episode_image_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .cloned();
                if let Some(url) = cached_episode {
                    self.download_and_convert_to_webp(&url, &canonical).await?;
                    return Ok(Some(
                        Self::finalize_thumbnail(&state.video_db, video.id, &canonical).await,
                    ));
                }
                let series_title = video.series_title.clone().unwrap_or_default();
                let episode_image = crate::metadata_images::fetch_episode_image_url(
                    state,
                    &series_title,
                    Some(season),
                    Some(episode),
                    None,
                    video.release_year,
                )
                .await;
                if let Some(url) = episode_image {
                    self.episode_image_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(key, url.clone());
                    self.download_and_convert_to_webp(&url, &canonical).await?;
                    return Ok(Some(
                        Self::finalize_thumbnail(&state.video_db, video.id, &canonical).await,
                    ));
                }
            }
            Ok(self
                .generate_thumbnail(state, &video, full_path, true)
                .await)
        }
        .await;
        match outcome {
            Ok(path) => path,
            Err(e) => {
                error!(
                    "Error generating thumbnail with context for video {}: {}",
                    video.id, e
                );
                None
            }
        }
    }

    pub async fn get_thumbnail_path_with_fallback(
        &self,
        state: &AppState,
        full_path: &Path,
        video: &VideoRow,
    ) -> Option<PathBuf> {
        let dir = self.thumbnail_dir().await;
        let canonical = dir.join(build_naming(video).thumbnail_name());
        if file_exists(&canonical).await {
            return Some(canonical);
        }
        let legacy_name = media_paths::legacy_thumbnail_name(video.id);
        let legacy = dir.join(&legacy_name);
        if file_exists(&legacy).await {
            match tokio::fs::rename(&legacy, &canonical).await {
                Ok(()) => {
                    info!(
                        "Migrated legacy thumbnail {} -> {}",
                        legacy_name,
                        canonical.display()
                    );
                    return Some(canonical);
                }
                Err(e) => {
                    warn!("Failed to migrate legacy thumbnail: {}", e);
                    return Some(legacy);
                }
            }
        }
        if let Some(generated) = self.generate_thumbnail(state, video, full_path, true).await {
            return Some(generated);
        }
        // Episode fallback: a sibling episode's thumbnail (same season first).
        if video
            .video_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("episode"))
            .unwrap_or(false)
            && let Some(series) = video
                .series_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            && let Ok(paths) = video_repo::list_episode_thumbnail_paths(
                &state.video_db,
                series,
                video.season_number,
                video.id,
            )
            .await
        {
            for path_text in paths {
                let path = PathBuf::from(path_text);
                if file_exists(&path).await {
                    return Some(path);
                }
            }
        }
        None
    }

    /// `deleteThumbnail`: remove cached, canonical and legacy files for a video.
    pub async fn delete_thumbnail(&self, pool: &sqlx::SqlitePool, video_id: i64) {
        let dir = self.thumbnail_dir().await;
        let mut targets: Vec<PathBuf> = Vec::new();
        if let Ok(Some(video)) = video_repo::find_video(pool, video_id).await {
            targets.push(dir.join(build_naming(&video).thumbnail_name()));
            if let Some(tp) = video.thumbnail_path.as_deref() {
                let p = PathBuf::from(tp);
                let inside_thumbnails =
                    tp.contains("/thumbnails/") || tp.contains("\\thumbnails\\");
                if inside_thumbnails {
                    targets.push(p);
                }
            }
        }
        targets.push(dir.join(media_paths::legacy_thumbnail_name(video_id)));
        for target in targets {
            match tokio::fs::remove_file(&target).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    warn!("Failed to delete thumbnail {}: {}", target.display(), e);
                }
            }
        }
    }

    /// `ThumbnailService.renameForExternalIds`: renames a video's thumbnail to the
    /// canonical `MediaPathResolver` name (after metadata enrichment) and updates
    /// `video.thumbnail_path` accordingly.
    pub async fn rename_for_external_ids(&self, pool: &sqlx::SqlitePool, video_id: i64) {
        if let Err(e) = self.try_rename_for_external_ids(pool, video_id).await {
            error!("Error renaming thumbnail for video {}: {}", video_id, e);
        }
    }

    async fn try_rename_for_external_ids(
        &self,
        pool: &sqlx::SqlitePool,
        video_id: i64,
    ) -> Result<(), String> {
        let Some(video) = video_repo::find_video(pool, video_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let canonical_name = build_naming(&video).thumbnail_name();
        let current_path = video.thumbnail_path.clone();
        if let Some(cur) = current_path.as_deref()
            && cur.ends_with(&canonical_name)
        {
            return Ok(());
        }
        let dir = self.thumbnail_dir().await;
        let canonical = dir.join(&canonical_name);
        let canonical_str = canonical.to_string_lossy().to_string();

        // Canonical file already exists: adopt its path.
        if file_exists(&canonical).await {
            if current_path.as_deref() != Some(canonical_str.as_str()) {
                video_repo::set_video_thumbnail_path(pool, video_id, &canonical_str)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            return Ok(());
        }

        // Legacy `video_<id>.webp` file: move it to the canonical name.
        let legacy_name = media_paths::legacy_thumbnail_name(video_id);
        let legacy = dir.join(&legacy_name);
        if file_exists(&legacy).await {
            tokio::fs::rename(&legacy, &canonical)
                .await
                .map_err(|e| e.to_string())?;
            video_repo::set_video_thumbnail_path(pool, video_id, &canonical_str)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        }

        // Stale slug-based file inside the thumbnails directory.
        if let Some(cur) = current_path.as_deref()
            && cur.contains(media_paths::THUMBNAIL_DIR)
        {
            let current_file = PathBuf::from(cur);
            if file_exists(&current_file).await && current_file != canonical {
                tokio::fs::rename(&current_file, &canonical)
                    .await
                    .map_err(|e| e.to_string())?;
                video_repo::set_video_thumbnail_path(pool, video_id, &canonical_str)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// `VideoStoryboardService.renameForExternalIds`: moves a legacy storyboard
    /// (`video_<id>.webp`) to the canonical name; an existing canonical file wins.
    pub async fn rename_storyboard_for_external_ids(&self, pool: &sqlx::SqlitePool, video_id: i64) {
        if let Err(e) = self
            .try_rename_storyboard_for_external_ids(pool, video_id)
            .await
        {
            error!("Error renaming storyboard for video {}: {}", video_id, e);
        }
    }

    async fn try_rename_storyboard_for_external_ids(
        &self,
        pool: &sqlx::SqlitePool,
        video_id: i64,
    ) -> Result<(), String> {
        let Some(video) = video_repo::find_video(pool, video_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let canonical_name = build_naming(&video).storyboard_name();
        let dir = self.storyboard_dir().await;
        let canonical = dir.join(&canonical_name);
        if file_exists(&canonical).await {
            return Ok(());
        }
        let legacy_name = media_paths::legacy_thumbnail_name(video_id);
        let legacy = dir.join(&legacy_name);
        if file_exists(&legacy).await {
            tokio::fs::rename(&legacy, &canonical)
                .await
                .map_err(|e| e.to_string())?;
            info!(
                "Renamed storyboard {} -> {} after enrichment",
                legacy_name, canonical_name
            );
        }
        Ok(())
    }

    /// `findSeriesImageFile`: existing local series image file (`series_<id>_<type>`).
    pub async fn find_series_image_file(&self, series_id: i64, image_type: &str) -> Option<String> {
        let dir = self.thumbnail_dir().await;
        let prefix = format!("series_{series_id}");
        for ext in [".webp", ".png", ".jpg"] {
            let path = dir.join(format!("{prefix}_{image_type}{ext}"));
            if file_exists(&path).await {
                return Some(abs_path_string(&path));
            }
        }
        None
    }

    /// `downloadSeriesMediaImages`: same downloader with the `series_<id>` prefix
    /// (no still image).
    pub async fn download_series_media_images(
        &self,
        series_id: i64,
        poster: Option<&str>,
        logo: Option<&str>,
        backdrop: Option<&str>,
        hero: Option<&str>,
    ) -> MediaImagePaths {
        let dir = self.thumbnail_dir().await;
        let prefix = format!("series_{series_id}");
        MediaImagePaths {
            poster_path: self
                .download_and_convert_image(&dir, &prefix, "poster", poster)
                .await,
            logo_path: self
                .download_and_convert_image(&dir, &prefix, "logo", logo)
                .await,
            backdrop_path: self
                .download_and_convert_image(&dir, &prefix, "backdrop", backdrop)
                .await,
            hero_path: self
                .download_and_convert_image(&dir, &prefix, "hero", hero)
                .await,
            still_path: None,
        }
    }

    /// `ensureSeriesMediaImages`: fetch and cache TMDB artwork for a series as
    /// `series_<id>_*` files, syncing the Series image fields (never clobbering
    /// remote URLs) and recording the TMDb id the files belong to.
    pub async fn ensure_series_media_images(&self, state: &AppState, series_id: i64) -> bool {
        // The browser requests several width variants of the same poster at once.
        // Serialize per series so concurrent requests do not race duplicate TMDb
        // downloads and file writes.
        let lock = {
            let mut map = self
                .series_image_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.entry(series_id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let outcome: Result<bool, String> = async {
            let Some(mut series) = video_repo::find_series(&state.video_db, series_id)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(false);
            };
            let title = series.title.clone();
            if title.trim().is_empty() {
                return Ok(false);
            }
            let dir = self.thumbnail_dir().await;
            let prefix = format!("series_{series_id}");
            let marker = dir.join(format!("{prefix}_tmdb.txt"));
            let current_tmdb_id = series
                .tmdb_id
                .map(|v| v.to_string())
                .unwrap_or_default()
                .trim()
                .to_string();
            let mut marker_tmdb_id = String::new();
            match tokio::fs::read_to_string(&marker).await {
                Ok(text) => marker_tmdb_id = text.trim().to_string(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!("Could not read TMDB marker for series {}: {}", series_id, e),
            }
            let has_file = |kind: &str, exts: &[&str]| {
                let dir = dir.clone();
                let prefix = prefix.clone();
                let kind = kind.to_string();
                let exts: Vec<String> = exts.iter().map(|e| e.to_string()).collect();
                async move {
                    for ext in exts {
                        if file_exists(&dir.join(format!("{prefix}_{kind}{ext}"))).await {
                            return true;
                        }
                    }
                    false
                }
            };
            let has_poster = has_file("poster", &[".webp", ".jpg", ".png"]).await;
            let has_logo = has_file("logo", &[".webp", ".png"]).await;
            let has_backdrop = has_file("backdrop", &[".webp", ".jpg", ".png"]).await;
            let has_hero = has_file("hero", &[".webp", ".jpg", ".png"]).await;
            if has_poster && has_logo && has_backdrop && has_hero {
                if marker_tmdb_id == current_tmdb_id {
                    if self
                        .sync_series_image_paths(&mut series, &dir, &prefix)
                        .await?
                    {
                        let fields = SeriesFields::from_row(&series);
                        video_repo::update_series_fields(&state.video_db, series.id, &fields)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    return Ok(false);
                }
                info!(
                    "Series {} images were fetched for tmdbId '{}' but the row now resolves to '{}' - re-fetching",
                    series_id, marker_tmdb_id, current_tmdb_id
                );
            }
            let tmdb_images = if let Some(tmdb_id) = series.tmdb_id {
                crate::metadata_images::fetch_media_images(
                    state,
                    "tv",
                    &title,
                    series.release_year,
                    None,
                    None,
                    None,
                    Some(&tmdb_id.to_string()),
                )
                .await
            } else {
                crate::metadata_images::fetch_media_images(
                    state,
                    "tv",
                    &title,
                    series.release_year,
                    None,
                    None,
                    None,
                    None,
                )
                .await
            };
            let paths = self
                .download_series_media_images(
                    series_id,
                    tmdb_images.poster_url.as_deref(),
                    tmdb_images.logo_url.as_deref(),
                    tmdb_images.backdrop_url.as_deref(),
                    tmdb_images.hero_url.as_deref(),
                )
                .await;
            let downloaded = paths.poster_path.is_some()
                || paths.logo_path.is_some()
                || paths.backdrop_path.is_some()
                || paths.hero_path.is_some();
            if self
                .sync_series_image_paths(&mut series, &dir, &prefix)
                .await?
            {
                let fields = SeriesFields::from_row(&series);
                video_repo::update_series_fields(&state.video_db, series.id, &fields)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if downloaded
                && let Err(e) = tokio::fs::write(&marker, current_tmdb_id.as_bytes()).await
            {
                warn!("Could not write TMDB marker for series {}: {}", series_id, e);
            }
            crate::video_metadata::enrich_series_text_metadata_async(state, series_id);
            Ok(downloaded)
        }
        .await;
        match outcome {
            Ok(downloaded) => downloaded,
            Err(e) => {
                error!(
                    "ensureSeriesMediaImages failed for series {}: {}",
                    series_id, e
                );
                false
            }
        }
    }

    async fn sync_series_image_paths(
        &self,
        series: &mut SeriesRow,
        dir: &Path,
        prefix: &str,
    ) -> Result<bool, String> {
        let mut updated = false;
        let is_remote =
            |p: &Option<String>| p.as_deref().map(|s| s.starts_with("http")).unwrap_or(false);
        let find_existing = |kind: &str| {
            let dir = dir.to_path_buf();
            let prefix = prefix.to_string();
            let kind = kind.to_string();
            async move {
                for ext in [".webp", ".png", ".jpg"] {
                    let path = dir.join(format!("{prefix}_{kind}{ext}"));
                    if file_exists(&path).await {
                        return Some(abs_path_string(&path));
                    }
                }
                None
            }
        };
        let poster = find_existing("poster").await;
        if series.poster_path != poster && (poster.is_some() || !is_remote(&series.poster_path)) {
            series.poster_path = poster;
            updated = true;
        }
        let logo = find_existing("logo").await;
        if series.logo_path != logo && (logo.is_some() || !is_remote(&series.logo_path)) {
            series.logo_path = logo;
            updated = true;
        }
        let backdrop = find_existing("backdrop").await;
        if series.backdrop_path != backdrop
            && (backdrop.is_some() || !is_remote(&series.backdrop_path))
        {
            series.backdrop_path = backdrop;
            updated = true;
        }
        let hero = find_existing("hero").await;
        if series.hero_path != hero && (hero.is_some() || !is_remote(&series.hero_path)) {
            series.hero_path = hero;
            updated = true;
        }
        Ok(updated)
    }

    /// `deleteMediaImages`: remove generated poster/backdrop/logo/hero/still files.
    pub async fn delete_media_images(&self, video_id: i64) {
        let dir = self.thumbnail_dir().await;
        for kind in ["poster", "backdrop", "logo", "hero", "still"] {
            for ext in ["webp", "png"] {
                let path = dir.join(format!("{video_id}_{kind}.{ext}"));
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }

    /// `downloadMediaImages`: download TMDB artwork URLs into the thumbnails
    /// directory as WebP (logos stay PNG to preserve alpha). Existing files are
    /// reused; failed WebP conversion falls back to the original format.
    pub async fn download_media_images(
        &self,
        video_id: i64,
        poster: Option<&str>,
        logo: Option<&str>,
        backdrop: Option<&str>,
        hero: Option<&str>,
        still: Option<&str>,
    ) -> MediaImagePaths {
        let dir = self.thumbnail_dir().await;
        let prefix = video_id.to_string();
        MediaImagePaths {
            poster_path: self
                .download_and_convert_image(&dir, &prefix, "poster", poster)
                .await,
            logo_path: self
                .download_and_convert_image(&dir, &prefix, "logo", logo)
                .await,
            backdrop_path: self
                .download_and_convert_image(&dir, &prefix, "backdrop", backdrop)
                .await,
            hero_path: self
                .download_and_convert_image(&dir, &prefix, "hero", hero)
                .await,
            still_path: self
                .download_and_convert_image(&dir, &prefix, "still", still)
                .await,
        }
    }

    async fn download_and_convert_image(
        &self,
        dir: &Path,
        prefix: &str,
        kind: &str,
        url: Option<&str>,
    ) -> Option<String> {
        let url = url.map(str::trim).filter(|u| !u.is_empty())?;
        let is_logo = kind == "logo";
        if is_logo {
            let png_path = dir.join(format!("{prefix}_logo.png"));
            if file_exists(&png_path).await {
                return Some(abs_path_string(&png_path));
            }
        }
        let webp_path = dir.join(format!("{prefix}_{kind}.webp"));
        if file_exists(&webp_path).await {
            return Some(abs_path_string(&webp_path));
        }
        let Some(raw_bytes) = download_image_bytes(url).await else {
            warn!("Failed to download {} image for {}: {}", kind, prefix, url);
            return None;
        };
        if raw_bytes.is_empty() {
            warn!("Failed to download {} image for {}: {}", kind, prefix, url);
            return None;
        }
        if is_logo {
            let png_path = dir.join(format!("{prefix}_logo.png"));
            return match tokio::fs::write(&png_path, &raw_bytes).await {
                Ok(()) => {
                    info!(
                        "Saved logo image as PNG for {} ({} bytes)",
                        prefix,
                        raw_bytes.len()
                    );
                    Some(abs_path_string(&png_path))
                }
                Err(e) => {
                    error!("Failed to save logo PNG for {}: {}", prefix, e);
                    None
                }
            };
        }
        let ext = guess_image_extension(url);
        let temp_path = dir.join(format!("{prefix}_{kind}_download{ext}"));
        let converted = match tokio::fs::write(&temp_path, &raw_bytes).await {
            Ok(()) => convert_image_to_webp(&temp_path, &webp_path).await,
            Err(e) => {
                debug!("Could not stage {} image for {}: {}", kind, prefix, e);
                false
            }
        };
        let _ = tokio::fs::remove_file(&temp_path).await;
        if converted {
            let size = tokio::fs::metadata(&webp_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            info!(
                "Saved {} image as WebP for {} ({} bytes)",
                kind, prefix, size
            );
            return Some(abs_path_string(&webp_path));
        }
        warn!(
            "WebP conversion failed for {} image {}, falling back to original format: ffmpeg conversion failed",
            kind, prefix
        );
        let fallback_path = dir.join(format!("{prefix}_{kind}{ext}"));
        match tokio::fs::write(&fallback_path, &raw_bytes).await {
            Ok(()) => {
                info!(
                    "Saved {} image as {} for {} (fallback, {} bytes)",
                    kind,
                    ext,
                    prefix,
                    raw_bytes.len()
                );
                Some(abs_path_string(&fallback_path))
            }
            Err(e) => {
                error!(
                    "Failed to save fallback {} image for {}: {}",
                    kind, prefix, e
                );
                None
            }
        }
    }

    /// `ThumbnailService.queueAllVideosForRegeneration`: fills the
    /// `thumbnailQueue`, which has no consumer in Java, and leaves
    /// `processingStatus` untouched. The observable effect is just the log;
    /// `/api/video/thumbnail-status` stays at its default idle values.
    pub async fn regenerate_all(self: &Arc<Self>, state: &AppState) {
        let total = match video_repo::list_all_videos(&state.video_db).await {
            Ok(v) => v.len(),
            Err(e) => {
                error!("Error queueing videos for regeneration: {}", e);
                return;
            }
        };
        info!("Queued {} videos for thumbnail regeneration", total);
    }

    /// True when `<videoId>_<kind>.(webp|jpg|png)` exists on disk.
    async fn has_media_image_file(&self, video_id: i64, kind: &str) -> bool {
        let dir = self.thumbnail_dir().await;
        for ext in ["webp", "jpg", "png"] {
            if file_exists(&dir.join(format!("{video_id}_{kind}.{ext}"))).await {
                return true;
            }
        }
        false
    }

    async fn find_existing_media_image(&self, video_id: i64, kind: &str) -> Option<String> {
        let dir = self.thumbnail_dir().await;
        for ext in ["webp", "jpg", "png"] {
            let path = dir.join(format!("{video_id}_{kind}.{ext}"));
            if file_exists(&path).await {
                return Some(abs_path_string(&path));
            }
        }
        None
    }

    /// Java `Video.persist()` subset: write the image path columns for a video.
    #[allow(clippy::too_many_arguments)]
    async fn persist_video_image_paths(
        &self,
        pool: &sqlx::SqlitePool,
        video_id: i64,
        poster: &Option<String>,
        logo: &Option<String>,
        backdrop: &Option<String>,
        hero: &Option<String>,
        still: &Option<String>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE video SET poster_path = ?2, logo_path = ?3, backdrop_path = ?4, \
             hero_path = ?5, still_path = ?6 WHERE id = ?1",
        )
        .bind(video_id)
        .bind(poster.as_deref())
        .bind(logo.as_deref())
        .bind(backdrop.as_deref())
        .bind(hero.as_deref())
        .bind(still.as_deref())
        .execute(pool)
        .await?;
        Ok(())
    }

    fn media_image_title(video: &VideoRow) -> (String, Option<String>) {
        let type_ = video
            .video_type
            .clone()
            .unwrap_or_else(|| "movie".to_string());
        let title = if type_.eq_ignore_ascii_case("episode")
            && video
                .series_title
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        {
            video.series_title.clone()
        } else {
            video.title.clone().or_else(|| video.series_title.clone())
        };
        (type_, title)
    }

    /// `ensureMediaImages`: download any missing TMDB artwork files for one
    /// video, sync existing files into the DB, and persist new paths.
    /// Returns true when at least one new image was downloaded.
    pub async fn ensure_media_images(&self, state: &AppState, video_id: i64) -> bool {
        let outcome: Result<bool, String> = async {
            let Some(mut video) = video_repo::find_video(&state.video_db, video_id)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(false);
            };
            let has_poster = self.has_media_image_file(video_id, "poster").await;
            let has_logo = self.has_media_image_file(video_id, "logo").await;
            let has_backdrop = self.has_media_image_file(video_id, "backdrop").await;
            let has_hero = self.has_media_image_file(video_id, "hero").await;

            let mut db_updated = false;
            if has_poster && video.poster_path.is_none() {
                video.poster_path = self.find_existing_media_image(video_id, "poster").await;
                if video.poster_path.is_some() {
                    db_updated = true;
                }
            }
            if has_logo
                && (video.logo_path.is_none()
                    || video
                        .logo_path
                        .as_deref()
                        .map(|p| p.starts_with("http"))
                        .unwrap_or(false))
            {
                let found = self.find_existing_media_image(video_id, "logo").await;
                if found.is_some() {
                    video.logo_path = found;
                    db_updated = true;
                }
            }
            if has_backdrop && video.backdrop_path.is_none() {
                video.backdrop_path = self.find_existing_media_image(video_id, "backdrop").await;
                if video.backdrop_path.is_some() {
                    db_updated = true;
                }
            }
            if has_hero && video.hero_path.is_none() {
                video.hero_path = self.find_existing_media_image(video_id, "hero").await;
                if video.hero_path.is_some() {
                    db_updated = true;
                }
            }
            if db_updated {
                self.persist_video_image_paths(
                    &state.video_db,
                    video_id,
                    &video.poster_path,
                    &video.logo_path,
                    &video.backdrop_path,
                    &video.hero_path,
                    &video.still_path,
                )
                .await
                .map_err(|e| e.to_string())?;
            }
            if has_poster && has_logo && has_backdrop && has_hero {
                return Ok(false);
            }
            let (type_, title_opt) = Self::media_image_title(&video);
            let Some(title) = title_opt.filter(|t| !t.trim().is_empty()) else {
                return Ok(false);
            };
            let images = crate::metadata_images::fetch_media_images(
                state,
                &type_,
                &title,
                video.release_year,
                video.series_title.as_deref(),
                video.season_number,
                video.episode_number,
                None,
            )
            .await;
            let paths = self
                .download_media_images(
                    video_id,
                    images.poster_url.as_deref(),
                    images.logo_url.as_deref(),
                    images.backdrop_url.as_deref(),
                    images.hero_url.as_deref(),
                    images.still_url.as_deref(),
                )
                .await;
            let mut downloaded = false;
            if paths.poster_path.is_some() {
                video.poster_path = paths.poster_path.clone();
                downloaded = true;
            }
            if paths.logo_path.is_some() {
                video.logo_path = paths.logo_path.clone();
                downloaded = true;
            }
            if paths.backdrop_path.is_some() {
                video.backdrop_path = paths.backdrop_path.clone();
                downloaded = true;
            }
            if paths.hero_path.is_some() {
                video.hero_path = paths.hero_path.clone();
                downloaded = true;
            }
            if paths.still_path.is_some() {
                video.still_path = paths.still_path.clone();
                downloaded = true;
            }
            if downloaded {
                self.persist_video_image_paths(
                    &state.video_db,
                    video_id,
                    &video.poster_path,
                    &video.logo_path,
                    &video.backdrop_path,
                    &video.hero_path,
                    &video.still_path,
                )
                .await
                .map_err(|e| e.to_string())?;
            }
            Ok(downloaded)
        }
        .await;
        match outcome {
            Ok(downloaded) => downloaded,
            Err(e) => {
                error!("ensureMediaImages failed for video {}: {}", video_id, e);
                false
            }
        }
    }

    /// `backfillMediaImages`: scan videos with a path and download missing
    /// artwork, 500 ms apart to respect TMDb rate limits.
    pub async fn backfill_media_images(&self, state: &AppState) {
        let rows: Result<Vec<(i64,)>, sqlx::Error> =
            sqlx::query_as("SELECT id FROM video WHERE path IS NOT NULL ORDER BY id")
                .fetch_all(&state.video_db)
                .await;
        let video_ids: Vec<i64> = match rows {
            Ok(rows) => rows.into_iter().map(|(id,)| id).collect(),
            Err(e) => {
                error!("Backfill: failed to list videos: {}", e);
                return;
            }
        };
        let total_videos = video_ids.len();
        info!(
            "Backfill: Scanning {} videos for missing multi-size images",
            total_videos
        );
        let mut processed = 0usize;
        let mut skipped = 0usize;
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut images_downloaded = 0usize;
        for video_id in video_ids {
            let has_poster = self.has_media_image_file(video_id, "poster").await;
            let has_logo = self.has_media_image_file(video_id, "logo").await;
            let has_backdrop = self.has_media_image_file(video_id, "backdrop").await;
            let has_hero = self.has_media_image_file(video_id, "hero").await;
            if has_poster && has_logo && has_backdrop && has_hero {
                skipped += 1;
                processed += 1;
                continue;
            }
            let video = match video_repo::find_video(&state.video_db, video_id).await {
                Ok(Some(v)) => v,
                Ok(None) => {
                    processed += 1;
                    continue;
                }
                Err(e) => {
                    error!("Backfill: Failed to process video {}: {}", video_id, e);
                    failed += 1;
                    processed += 1;
                    continue;
                }
            };
            let (type_, title_opt) = Self::media_image_title(&video);
            let Some(title) = title_opt.filter(|t| !t.trim().is_empty()) else {
                debug!("Backfill: Skipping video {} - no title available", video_id);
                processed += 1;
                continue;
            };
            match async {
                let images = crate::metadata_images::fetch_media_images(
                    state,
                    &type_,
                    &title,
                    video.release_year,
                    video.series_title.as_deref(),
                    video.season_number,
                    video.episode_number,
                    None,
                )
                .await;
                let paths = self
                    .download_media_images(
                        video_id,
                        images.poster_url.as_deref(),
                        images.logo_url.as_deref(),
                        images.backdrop_url.as_deref(),
                        images.hero_url.as_deref(),
                        images.still_url.as_deref(),
                    )
                    .await;
                let mut count = 0usize;
                let poster = paths.poster_path.or(video.poster_path.clone());
                let logo = paths.logo_path.or(video.logo_path.clone());
                let backdrop = paths.backdrop_path.or(video.backdrop_path.clone());
                let hero = paths.hero_path.or(video.hero_path.clone());
                let still = paths.still_path.or(video.still_path.clone());
                if poster.is_some() && poster != video.poster_path {
                    count += 1;
                }
                if logo.is_some() && logo != video.logo_path {
                    count += 1;
                }
                if backdrop.is_some() && backdrop != video.backdrop_path {
                    count += 1;
                }
                if hero.is_some() && hero != video.hero_path {
                    count += 1;
                }
                if still.is_some() && still != video.still_path {
                    count += 1;
                }
                if count > 0 {
                    self.persist_video_image_paths(
                        &state.video_db,
                        video_id,
                        &poster,
                        &logo,
                        &backdrop,
                        &hero,
                        &still,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                Ok::<usize, String>(count)
            }
            .await
            {
                Ok(count) => {
                    images_downloaded += count;
                    succeeded += 1;
                }
                Err(e) => {
                    error!("Backfill: Failed to process video {}: {}", video_id, e);
                    failed += 1;
                }
            }
            processed += 1;
            if processed.is_multiple_of(50) {
                info!(
                    "Backfill: {}/{} videos checked ({} skipped, {} succeeded, {} failed, {} images downloaded)",
                    processed, total_videos, skipped, succeeded, failed, images_downloaded
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        info!(
            "Backfill complete: {}/{} videos checked ({} skipped, {} succeeded, {} failed, {} images downloaded)",
            processed, total_videos, skipped, succeeded, failed, images_downloaded
        );
    }

    // ------------------------------------------------------------ storyboards

    fn begin_storyboard_generation(&self, video_id: i64) -> bool {
        let mut generating = self
            .storyboard_generating
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        generating.insert(video_id)
    }

    fn finish_storyboard_generation(&self, video_id: i64) {
        let mut generating = self
            .storyboard_generating
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        generating.remove(&video_id);
    }

    fn is_generating(&self, video_id: i64) -> bool {
        self.storyboard_generating
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&video_id)
    }

    /// `VideoStoryboardService.isSourceFileAvailable`: missing sources are
    /// remembered for 1 hour so repeated storyboard requests do not keep
    /// re-spawning FFmpeg.
    async fn storyboard_source_available(
        &self,
        video_id: i64,
        video: &VideoRow,
        abs: Option<&Path>,
    ) -> bool {
        let Some(abs) = abs else {
            return false;
        };
        let now = chrono::Utc::now().timestamp_millis();
        {
            let retry = self
                .storyboard_missing_retry_at
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if retry.get(&video_id).is_some_and(|t| now < *t) {
                return false;
            }
        }
        if tokio::fs::metadata(abs).await.is_ok() {
            let mut retry = self
                .storyboard_missing_retry_at
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            retry.remove(&video_id);
            return true;
        }
        let mut retry = self
            .storyboard_missing_retry_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        retry.insert(video_id, now + 60 * 60 * 1000);
        debug!(
            "Source file missing for video {}: {}",
            video_id,
            video.path.as_deref().unwrap_or("")
        );
        false
    }

    fn mark_storyboard_source_missing(&self, video_id: i64) {
        let mut retry = self
            .storyboard_missing_retry_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        retry.insert(
            video_id,
            chrono::Utc::now().timestamp_millis() + 60 * 60 * 1000,
        );
    }

    /// Check the source file exists; spawn storyboard generation on demand.
    async fn start_storyboard_generation(
        self: &Arc<Self>,
        state: &AppState,
        video: &VideoRow,
        video_id: i64,
        output: PathBuf,
    ) -> bool {
        if !self.begin_storyboard_generation(video_id) {
            return true; // already generating
        }
        let retry_at = self
            .storyboard_missing_retry_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&video_id)
            .copied();
        if retry_at.is_some_and(|t| chrono::Utc::now().timestamp_millis() < t) {
            self.finish_storyboard_generation(video_id);
            return false;
        }
        let abs = video_full_path(state, video).await;
        if !self
            .storyboard_source_available(video_id, video, abs.as_deref())
            .await
        {
            self.finish_storyboard_generation(video_id);
            return false;
        }
        let abs = abs.expect("source availability checked");
        let this = Arc::clone(self);
        let state_cl = state.clone();
        let video_cl = video.clone();
        let abs_cl = abs.clone();
        tokio::spawn(async move {
            let ok = this
                .generate_storyboard_file(&state_cl, &video_cl, &abs_cl, &output)
                .await;
            this.finish_storyboard_generation(video_id);
            if ok {
                info!("Storyboard generated successfully for video {}", video_id);
            } else {
                warn!("Storyboard generation failed for video {}", video_id);
            }
        });
        true
    }

    /// `VideoStoryboardService.getStoryboardImage` + on-demand generation.
    pub async fn storyboard_lookup(
        self: &Arc<Self>,
        state: &AppState,
        video_id: i64,
    ) -> StoryboardLookup {
        let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
            return StoryboardLookup::NotFound;
        };
        let dir = self.storyboard_dir().await;
        let canonical = dir.join(build_naming(&video).storyboard_name());
        if file_exists(&canonical).await {
            return StoryboardLookup::Ready(canonical);
        }
        let legacy_name = media_paths::legacy_thumbnail_name(video_id);
        let legacy = dir.join(&legacy_name);
        if file_exists(&legacy).await {
            match tokio::fs::rename(&legacy, &canonical).await {
                Ok(()) => {
                    info!(
                        "Migrated legacy storyboard {} -> {}",
                        legacy_name,
                        canonical.display()
                    );
                    return StoryboardLookup::Ready(canonical);
                }
                Err(e) => {
                    warn!("Failed to migrate legacy storyboard: {}", e);
                    return StoryboardLookup::Ready(legacy);
                }
            }
        }
        if self.is_generating(video_id) {
            debug!(
                "Storyboard for video {} is already being generated.",
                video_id
            );
            return StoryboardLookup::Generating;
        }
        if self
            .start_storyboard_generation(state, &video, video_id, canonical)
            .await
        {
            StoryboardLookup::Generating
        } else {
            StoryboardLookup::NotFound
        }
    }

    /// `VideoStoryboardService.getMetadata` (also triggers background generation).
    pub async fn storyboard_metadata(
        self: &Arc<Self>,
        state: &AppState,
        video_id: i64,
    ) -> Option<StoryboardMetadata> {
        let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
            warn!(
                "Storyboard metadata requested for non-existent video ID: {}",
                video_id
            );
            return None;
        };
        let dir = self.storyboard_dir().await;
        let canonical = dir.join(build_naming(&video).storyboard_name());
        let legacy = dir.join(media_paths::legacy_thumbnail_name(video_id));
        let exists = file_exists(&canonical).await || file_exists(&legacy).await;
        if !exists && !self.is_generating(video_id) {
            self.start_storyboard_generation(state, &video, video_id, canonical)
                .await;
        }
        let duration_ms = if video.duration > 0 {
            video.duration
        } else {
            0
        };
        if duration_ms <= 0 {
            return None;
        }
        let duration_seconds = duration_ms as f64 / 1000.0;
        Some(StoryboardMetadata {
            interval: duration_seconds / TOTAL_TILES as f64,
            width: TILE_WIDTH,
            height: TILE_HEIGHT,
            columns: COLUMNS,
            rows: ROWS,
            total_tiles: TOTAL_TILES,
            is_ready: exists,
        })
    }
}

/// `VideoStoryboardService.generateStoryboard` — one ffmpeg pass building the
/// 10x10 webp contact sheet; the temp file is moved into place atomically.
enum StoryboardRun {
    Success,
    MissingSource,
    Failed,
}

impl ThumbnailService {
    async fn generate_storyboard_file(
        &self,
        state: &AppState,
        video: &VideoRow,
        abs_path: &Path,
        output: &Path,
    ) -> bool {
        let video_id = video.id;
        let duration_ms = if video.duration > 0 {
            video.duration
        } else {
            0
        };
        if duration_ms <= 0 {
            return false;
        }
        let duration_seconds = duration_ms as f64 / 1000.0;
        let interval = duration_seconds / TOTAL_TILES as f64;
        let filter = format!(
            "select='isnan(prev_selected_t)+gte(t-prev_selected_t,{interval:.4})',scale={TILE_WIDTH}:{TILE_HEIGHT},tile={COLUMNS}x{ROWS}"
        );
        if let Some(parent) = output.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let temp = output.with_file_name(format!(
            "{}.tmp",
            output
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "storyboard.webp".to_string())
        ));
        let _ = tokio::fs::remove_file(&temp).await;
        let ffmpeg_path = match state.ffmpeg.find_ffmpeg_executable().await {
            Some(p) => p,
            None => {
                error!("FFmpeg not found - cannot generate storyboard");
                return false;
            }
        };
        let hw_enabled = settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        .ok()
        .and_then(|s| s.hardware_acceleration_enabled)
        .unwrap_or(true);
        let hw_decoder = if hw_enabled {
            state
                .ffmpeg
                .get_hardware_decoder(video.video_codec.as_deref())
                .await
        } else {
            None
        };
        if let Some(decoder) = hw_decoder.as_deref() {
            info!(
                "Storyboard for video {} using hardware decoder: {}",
                video_id, decoder
            );
            if matches!(
                Self::run_storyboard_ffmpeg(
                    &ffmpeg_path,
                    abs_path,
                    &filter,
                    &temp,
                    output,
                    video_id,
                    Some(decoder),
                    180
                )
                .await,
                StoryboardRun::Success
            ) {
                return true;
            }
            warn!(
                "Hardware decode failed for storyboard of video {}, falling back to software",
                video_id
            );
            let _ = tokio::fs::remove_file(&temp).await;
        }
        match Self::run_storyboard_ffmpeg(
            &ffmpeg_path,
            abs_path,
            &filter,
            &temp,
            output,
            video_id,
            None,
            600,
        )
        .await
        {
            StoryboardRun::Success => true,
            StoryboardRun::MissingSource => {
                self.mark_storyboard_source_missing(video_id);
                debug!(
                    "Source file for video {} is no longer available - skipping storyboard",
                    video_id
                );
                false
            }
            StoryboardRun::Failed => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_storyboard_ffmpeg(
        ffmpeg_path: &str,
        abs_path: &Path,
        filter: &str,
        temp: &Path,
        output: &Path,
        video_id: i64,
        hw_decoder: Option<&str>,
        timeout_seconds: u64,
    ) -> StoryboardRun {
        let mut cmd = Command::new(ffmpeg_path);
        if let Some(decoder) = hw_decoder
            && let Some(hwaccel) =
                crate::ffmpeg_discovery::FfmpegDiscoveryService::decoder_to_hwaccel_type(decoder)
        {
            // Hardware decode only (no -hwaccel_output_format): frames stay in
            // system memory, matching Java's deliberate choice for libwebp.
            cmd.arg("-hwaccel").arg(hwaccel);
        }
        cmd.arg("-i")
            .arg(abs_path)
            .arg("-vf")
            .arg(filter)
            .args([
                "-frames:v",
                "1",
                "-c:v",
                "libwebp",
                "-quality",
                "80",
                "-f",
                "webp",
                "-y",
            ])
            .arg(temp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let result = tokio::time::timeout(Duration::from_secs(timeout_seconds), cmd.output()).await;
        match result {
            Ok(Ok(out)) if out.status.success() && file_exists(temp).await => {
                if file_exists(output).await {
                    let _ = tokio::fs::remove_file(output).await;
                }
                match tokio::fs::rename(temp, output).await {
                    Ok(()) => {
                        info!("Storyboard generated successfully for video {}", video_id);
                        StoryboardRun::Success
                    }
                    Err(e) => {
                        warn!(
                            "Failed to move storyboard temp file {} into place: {}",
                            temp.display(),
                            e
                        );
                        let _ = tokio::fs::remove_file(temp).await;
                        StoryboardRun::Failed
                    }
                }
            }
            Ok(Ok(out)) => {
                let _ = tokio::fs::remove_file(temp).await;
                let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
                if combined
                    .to_lowercase()
                    .contains("no such file or directory")
                {
                    return StoryboardRun::MissingSource;
                }
                let tail: String = combined
                    .chars()
                    .rev()
                    .take(500)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                warn!(
                    "FFmpeg storyboard generation failed or timed out for video {}. Exit code: {:?}. Output summary: {}",
                    video_id,
                    out.status.code(),
                    tail.trim()
                );
                StoryboardRun::Failed
            }
            Ok(Err(e)) => {
                let _ = tokio::fs::remove_file(temp).await;
                error!(
                    "Error running FFmpeg for storyboard of video {}: {}",
                    video_id, e
                );
                StoryboardRun::Failed
            }
            Err(_) => {
                let _ = tokio::fs::remove_file(temp).await;
                warn!(
                    "FFmpeg storyboard generation failed or timed out for video {}. Exit code: TIMEOUT. Output summary: ",
                    video_id
                );
                StoryboardRun::Failed
            }
        }
    }
}

/// Probe the pixel dimensions of an image file via ffprobe.
async fn probe_image_dimensions(path: &Path) -> Option<(i64, i64)> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-of",
        "default=nw=1",
    ])
    .arg(path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut width: Option<i64> = None;
    let mut height: Option<i64> = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("width=") {
            width = v.trim().parse::<i64>().ok();
        } else if let Some(v) = line.strip_prefix("height=") {
            height = v.trim().parse::<i64>().ok();
        }
    }
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

/// `ThumbnailService.toJpegForServing`: WebP bytes are re-encoded as JPEG (alpha
/// flattened onto black); JPEG/PNG/GIF pass through with their detected MIME type.
pub async fn to_jpeg_for_serving(bytes: Vec<u8>) -> (Vec<u8>, &'static str) {
    if bytes.is_empty() {
        warn!("toJpegForServing: empty image payload, serving as-is");
        return (bytes, "image/webp");
    }
    let detected = media_paths::detect_image_content_type(&bytes);
    if let Some(content_type) = detected
        && content_type != "image/webp"
    {
        return (bytes, content_type);
    }
    if let Some(jpeg) = convert_webp_to_jpeg(&bytes).await
        && !jpeg.is_empty()
    {
        return (jpeg, "image/jpeg");
    }
    warn!(
        "toJpegForServing: conversion failed for {} bytes, serving original",
        bytes.len()
    );
    (bytes, detected.unwrap_or("image/webp"))
}

async fn convert_webp_to_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-i",
        "pipe:0",
        "-frames:v",
        "1",
        "-vf",
        "scale=iw:ih,format=yuvj420p",
        "-f",
        "mjpeg",
        "-q:v",
        "3",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let data = bytes.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&data).await;
        let _ = stdin.shutdown().await;
    });
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output()).await;
    let _ = writer.await;
    match out {
        Ok(Ok(o)) if o.status.success() && !o.stdout.is_empty() => Some(o.stdout),
        Ok(Ok(o)) => {
            debug!("WebP→JPEG conversion failed (exit {:?})", o.status.code());
            None
        }
        Ok(Err(e)) => {
            debug!("WebP→JPEG conversion could not run: {}", e);
            None
        }
        Err(_) => {
            debug!("WebP→JPEG conversion timed out");
            None
        }
    }
}

/// Series artwork path for a given image type (`poster`/`logo`/`backdrop`/`hero`).
pub fn series_image_field(series: &SeriesRow, image_type: &str) -> Option<String> {
    match image_type {
        "poster" => series.poster_path.clone(),
        "logo" => series.logo_path.clone(),
        "backdrop" => series.backdrop_path.clone(),
        "hero" => series.hero_path.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cached_variant_requires_non_empty_file() {
        let dir = std::env::temp_dir().join(format!("jmedia-variant-cache-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir)
            .await
            .expect("create temp dir");
        let source = dir.join("series_1_poster.webp");
        let variant = dir.join("series_1_poster_288.webp");
        tokio::fs::write(&source, b"source-bytes")
            .await
            .expect("write source");
        tokio::fs::write(&variant, b"resized-bytes")
            .await
            .expect("write variant");
        assert!(cached_variant_is_usable(&variant, &source).await);

        tokio::fs::write(&variant, b"")
            .await
            .expect("truncate variant");
        assert!(!cached_variant_is_usable(&variant, &source).await);

        let temp = dir.join("series_1_poster_288.tmp.webp");
        tokio::fs::write(&temp, b"new-bytes")
            .await
            .expect("write temp");
        replace_file(&temp, &variant)
            .await
            .expect("replace destination");
        assert!(!temp.exists());
        assert_eq!(
            tokio::fs::read(&variant).await.expect("read variant"),
            b"new-bytes"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
