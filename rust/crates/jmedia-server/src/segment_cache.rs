//! Segment-chain cache for video streaming (port of
//! `Services/SegmentCacheService.java`).
//!
//! One chain per (videoId, audioTrackIndex, qualityHeight[, codecTag]). A
//! segment is a fragmented-MP4 file covering `[startSeconds, endSeconds)` of
//! the video, named
//! `cache-<absHash(videoId|audio|quality[|codec])>-<%.3f startSeconds>.mp4`
//! with a JSON sidecar (`<file>.json`) carrying the source identity at creation
//! time (stale detection) and the segment coverage.
//!
//! Serves coverage lookup + stale purge, start/complete lifecycle, background
//! gap backfill + positional concat converging the chain to one contiguous
//! file, reader accounting, and hourly stale-chain sweeping.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::segment_fmp4;
use crate::transcoding_service::{self, TranscodingService};

pub const STATUS_GROWING: &str = "growing";
pub const STATUS_COMPLETE: &str = "complete";

/// Cooldown after a FAILED gap transcode so a broken chain can't retry-storm.
const GAP_FAILURE_COOLDOWN_MS: i64 = 10 * 60 * 1000;
/// Merge is deferred (reader guard) at most this many times.
const MERGE_DEFER_MAX: i32 = 5;
const MERGE_DEFER_DELAY_MS: u64 = 30_000;
const COPY_BUFFER_SIZE: usize = 1024 * 1024;
const MAX_FILE_OP_ATTEMPTS: usize = 3;
const PROBE_TIMEOUT_SECONDS: u64 = 10;
/// Two times are "the same position" when they differ by less than this.
pub const TIME_EPSILON: f64 = 0.001;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!("SegmentCacheService: system clock before UNIX epoch: {e}");
            0
        })
}

/// Immutable result of a coverage lookup.
#[derive(Debug, Clone)]
pub struct SegmentCoverage {
    pub file: PathBuf,
    pub start_seconds: f64,
    /// `0.0` while the segment is still growing.
    pub end_seconds: f64,
    pub status: String,
    /// Byte offset of the fragment containing the requested time; `None` when
    /// the requested time is beyond the segment's written end.
    pub byte_offset: Option<u64>,
}

impl SegmentCoverage {
    pub fn is_growing(&self) -> bool {
        self.status == STATUS_GROWING
    }
}

impl std::fmt::Display for SegmentCoverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SegmentCoverage{{file={}, start={}, end={}, status={}, byteOffset={:?}}}",
            self.file.display(),
            self.start_seconds,
            self.end_seconds,
            self.status,
            self.byte_offset
        )
    }
}

/// JSON sidecar persisted next to each segment file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentSidecar {
    pub video_id: Option<i64>,
    pub start_seconds: Option<f64>,
    /// `null` while growing; set to the probed last-fragment end on completion.
    pub end_seconds: Option<f64>,
    pub audio_track_index: Option<i64>,
    pub quality_height: Option<i64>,
    /// Output codec of the segment's video track ("copy"/"h264"/"hevc").
    pub codec_tag: Option<String>,
    pub status: Option<String>,
    pub source_path: Option<String>,
    pub source_mtime: Option<i64>,
    pub source_size: Option<i64>,
}

#[derive(Debug, Clone)]
struct SegmentEntry {
    file: PathBuf,
    sidecar: SegmentSidecar,
}

impl SegmentEntry {
    fn start_seconds(&self) -> f64 {
        self.sidecar.start_seconds.unwrap_or(0.0)
    }

    fn is_growing(&self) -> bool {
        self.sidecar.status.as_deref() == Some(STATUS_GROWING)
    }

    fn is_complete(&self) -> bool {
        self.sidecar.status.as_deref() == Some(STATUS_COMPLETE)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ProbeParams {
    video_codec: String,
    width: i64,
    height: i64,
    pix_fmt: String,
    audio_codec: String,
    sample_rate: String,
    channels: i64,
}

impl std::fmt::Display for ProbeParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{{v={} {}x{} pix={}, a={} {}Hz {}ch}}",
            self.video_codec,
            self.width,
            self.height,
            self.pix_fmt,
            self.audio_codec,
            self.sample_rate,
            self.channels
        )
    }
}

pub struct SegmentCacheService {
    settings: SqlitePool,
    video_db: SqlitePool,
    config: Arc<Config>,
    chain_locks: Mutex<HashMap<i32, Arc<tokio::sync::Mutex<()>>>>,
    segment_readers: Mutex<HashMap<String, i64>>,
    last_gap_failure: Mutex<HashMap<i32, i64>>,
    merge_defer_counts: Mutex<HashMap<i32, i32>>,
    pending_backfills: Mutex<HashSet<String>>,
    backfill_executor_lock: tokio::sync::Mutex<()>,
    aac_config_normalized: Mutex<HashMap<String, (u64, i64)>>,
    transcoding: OnceLock<Weak<TranscodingService>>,
}

impl SegmentCacheService {
    pub fn new(settings: SqlitePool, video_db: SqlitePool, config: Arc<Config>) -> Self {
        Self {
            settings,
            video_db,
            config,
            chain_locks: Mutex::new(HashMap::new()),
            segment_readers: Mutex::new(HashMap::new()),
            last_gap_failure: Mutex::new(HashMap::new()),
            merge_defer_counts: Mutex::new(HashMap::new()),
            pending_backfills: Mutex::new(HashSet::new()),
            backfill_executor_lock: tokio::sync::Mutex::new(()),
            aac_config_normalized: Mutex::new(HashMap::new()),
            transcoding: OnceLock::new(),
        }
    }

    /// Binds the owning `TranscodingService` (called by
    /// `TranscodingService::new`). Gap backfill delegates to it.
    pub fn bind_transcoding(&self, weak: Weak<TranscodingService>) {
        if self.transcoding.set(weak).is_err() {
            warn!("SegmentCacheService: transcoding service already bound");
        }
    }

    fn transcoding(&self) -> Option<Arc<TranscodingService>> {
        self.transcoding.get().and_then(Weak::upgrade)
    }

    // ── temp dir / path helpers ────────────────────────────────────────

    /// Mirrors `TranscodingService.getTempDir`: `<videoLibraryPath>/mp4`,
    /// falling back to `<tmp>/jmedia-mp4`.
    pub async fn get_temp_dir(&self) -> Result<PathBuf, String> {
        match jmedia_db::settings_repo::get_or_create_settings(
            &self.settings,
            &self.config.default_music_path,
            &self.config.default_video_path,
        )
        .await
        {
            Ok(settings) => {
                if let Some(library_path) = settings.video_library_path
                    && !library_path.is_empty()
                {
                    let dir = PathBuf::from(&library_path).join("mp4");
                    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
                        return Err(format!(
                            "Failed to create video temp directory {}: {}",
                            dir.display(),
                            e
                        ));
                    }
                    return Ok(dir);
                }
            }
            Err(e) => {
                warn!(
                    "Failed to resolve video library path, falling back to temp dir: {}",
                    e
                );
            }
        }
        let dir = std::env::temp_dir().join("jmedia-mp4");
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            return Err(format!(
                "Failed to create temp directory {}: {}",
                dir.display(),
                e
            ));
        }
        Ok(dir)
    }

    fn chain_lock(&self, abs_hash: i32) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = match self.chain_locks.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("SegmentCacheService: chain lock map poisoned; recovering");
                poisoned.into_inner()
            }
        };
        locks
            .entry(abs_hash)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn resolve_source_path(&self, source_path: Option<&str>) -> Option<PathBuf> {
        let source_path = source_path?;
        let raw = PathBuf::from(source_path);
        if raw.is_absolute() {
            return Some(raw);
        }
        match jmedia_db::settings_repo::get_or_create_settings(
            &self.settings,
            &self.config.default_music_path,
            &self.config.default_video_path,
        )
        .await
        {
            Ok(settings) => {
                if let Some(library_path) = settings.video_library_path
                    && !library_path.is_empty()
                {
                    return Some(PathBuf::from(library_path).join(source_path));
                }
            }
            Err(e) => {
                warn!(
                    "Failed to resolve video library path for source {}: {}",
                    source_path, e
                );
            }
        }
        Some(raw)
    }

    async fn segment_path(&self, abs_hash: i32, start_seconds: f64) -> Result<PathBuf, String> {
        let dir = self.get_temp_dir().await?;
        Ok(dir.join(segment_file_name(abs_hash, start_seconds)))
    }

    async fn scan_chain(&self, abs_hash: i32) -> Vec<SegmentEntry> {
        let dir = match self.get_temp_dir().await {
            Ok(d) => d,
            Err(e) => {
                warn!("Cannot list chain {}: {}", abs_hash, e);
                return Vec::new();
            }
        };
        let prefix = format!("cache-{abs_hash}-");
        let mut entries: Vec<SegmentEntry> = Vec::new();
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Failed to list segment chain {}: {}", abs_hash, e);
                return entries;
            }
        };
        loop {
            match rd.next_entry().await {
                Ok(Some(entry)) => {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.starts_with(&prefix) || !name.ends_with(".mp4") {
                        continue;
                    }
                    let path = entry.path();
                    if let Some(sidecar) = read_sidecar(&path).await
                        && sidecar.start_seconds.is_some()
                    {
                        entries.push(SegmentEntry {
                            file: path,
                            sidecar,
                        });
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("Failed to list segment chain {}: {}", abs_hash, e);
                    break;
                }
            }
        }
        entries.sort_by(|a, b| {
            a.start_seconds()
                .partial_cmp(&b.start_seconds())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        entries
    }

    async fn purge_chain_by_hash(&self, abs_hash: i32) {
        let dir = match self.get_temp_dir().await {
            Ok(d) => d,
            Err(e) => {
                warn!("Failed to resolve temp dir for purge {}: {}", abs_hash, e);
                return;
            }
        };
        let prefix = format!("cache-{abs_hash}-");
        let mut chain_files: Vec<PathBuf> = Vec::new();
        match tokio::fs::read_dir(&dir).await {
            Ok(mut rd) => loop {
                match rd.next_entry().await {
                    Ok(Some(entry)) => {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with(&prefix)
                            && (name.ends_with(".mp4")
                                || name.ends_with(".json")
                                || name.ends_with(".done")
                                || name.ends_with(".tmp"))
                        {
                            chain_files.push(entry.path());
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("Failed to list chain for purge {}: {}", abs_hash, e);
                        break;
                    }
                }
            },
            Err(e) => {
                warn!("Failed to list chain for purge {}: {}", abs_hash, e);
            }
        }
        for file in &chain_files {
            let fname = file.file_name().map(|n| n.to_string_lossy().to_string());
            let Some(fname) = fname else { continue };
            let seg_file = if fname.ends_with(".mp4") {
                file.clone()
            } else {
                let base = if let Some(b) = fname.strip_suffix(".json") {
                    b.to_string()
                } else if let Some(b) = fname.strip_suffix(".done") {
                    b.to_string()
                } else if let Some(b) = fname.strip_suffix(".tmp") {
                    b.to_string()
                } else {
                    fname.clone()
                };
                match file.parent() {
                    Some(parent) => parent.join(base),
                    None => PathBuf::from(base),
                }
            };
            if self.get_active_reader_count(&seg_file) > 0 {
                debug!(
                    "Skipping purge of {} (active readers on segment)",
                    file.display()
                );
                continue;
            }
            delete_file_with_retry(file).await;
        }
        let reader_prefix = absolute_path_string(&dir.join(&prefix));
        {
            let mut readers = self.readers_lock();
            readers.retain(|k, v| !(k.starts_with(&reader_prefix) && *v <= 0));
        }
        self.gap_failure_lock().remove(&abs_hash);
        self.defer_counts_lock().remove(&abs_hash);
        info!("Purged segment chain {}", abs_hash);
    }

    // ── Public API ─────────────────────────────────────────────────────

    /// Returns the best segment covering `target_seconds`, or `None` on a miss.
    /// Performs stale/cross-video/codec-mismatch checks first (purging on hit).
    pub async fn find_covering_segment(
        &self,
        video_id: i64,
        target_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        source_path: Option<&Path>,
        codec_tag: Option<&str>,
    ) -> Option<SegmentCoverage> {
        let abs_hash = abs_hash_of_key(&transcoding_service::cache_key(
            video_id,
            audio_track_index,
            quality_height,
            codec_tag,
        ));
        let lock = self.chain_lock(abs_hash);
        let _guard = lock.lock().await;
        let chain = self.scan_chain(abs_hash).await;
        for entry in &chain {
            if entry.sidecar.video_id != Some(video_id) {
                warn!(
                    "Segment chain {} contains sidecar for video {} but requested {}; purging cross-video chain",
                    abs_hash,
                    format_opt_i64(entry.sidecar.video_id),
                    video_id
                );
                self.purge_chain_by_hash(abs_hash).await;
                return None;
            }
            if is_codec_mismatch(&entry.sidecar, codec_tag) {
                info!(
                    "Segment chain {} was produced for codec {} but request targets {}; purging",
                    abs_hash,
                    format_opt_str(entry.sidecar.codec_tag.as_deref()),
                    format_opt_str(codec_tag)
                );
                self.purge_chain_by_hash(abs_hash).await;
                return None;
            }
            if self.is_stale(&entry.sidecar, source_path).await {
                info!(
                    "Segment chain {} is stale (source changed), purging",
                    abs_hash
                );
                self.purge_chain_by_hash(abs_hash).await;
                return None;
            }
        }

        let mut best: Option<&SegmentEntry> = None;
        for entry in &chain {
            if entry.sidecar.video_id != Some(video_id) {
                continue;
            }
            let start = entry.start_seconds();
            if start > target_seconds + TIME_EPSILON {
                continue;
            }
            let covers = entry.is_growing()
                || entry
                    .sidecar
                    .end_seconds
                    .is_some_and(|end| end > target_seconds);
            if !covers {
                continue;
            }
            if best.is_none() || start > best.map(SegmentEntry::start_seconds).unwrap_or(-1.0) {
                best = Some(entry);
            }
        }
        let best = best?;

        let mut byte_offset: Option<u64> = None;
        if tokio::fs::metadata(&best.file).await.is_ok() {
            let rel_target = (target_seconds - best.start_seconds()).max(0.0);
            let file = best.file.clone();
            match blocking_io(move || segment_fmp4::byte_offset_for_time(&file, rel_target)).await {
                Ok(offset) => byte_offset = offset,
                Err(e) => {
                    warn!(
                        "Failed to seek segment {} for time {}: {}",
                        best.file.display(),
                        target_seconds,
                        e
                    );
                }
            }
        }
        let end = if best.is_growing() {
            0.0
        } else {
            best.sidecar.end_seconds.unwrap_or(0.0)
        };
        Some(SegmentCoverage {
            file: best.file.clone(),
            start_seconds: best.start_seconds(),
            end_seconds: end,
            status: best
                .sidecar
                .status
                .clone()
                .unwrap_or_else(|| STATUS_GROWING.to_string()),
            byte_offset,
        })
    }

    /// Creates (or reuses) the segment file starting at `target_seconds` and
    /// writes its `growing` sidecar. Idempotent; returns `None` on failure.
    pub async fn start_segment(
        &self,
        video_id: i64,
        target_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        source_path: Option<&Path>,
        codec_tag: Option<&str>,
    ) -> Option<PathBuf> {
        let abs_hash = abs_hash_of_key(&transcoding_service::cache_key(
            video_id,
            audio_track_index,
            quality_height,
            codec_tag,
        ));
        let lock = self.chain_lock(abs_hash);
        let _guard = lock.lock().await;
        let mut chain_on_start = self.scan_chain(abs_hash).await;
        let cross_video = chain_on_start
            .iter()
            .any(|e| e.sidecar.video_id != Some(video_id));
        let cross_codec = chain_on_start
            .iter()
            .any(|e| is_codec_mismatch(&e.sidecar, codec_tag));
        if cross_video || cross_codec {
            warn!(
                "Segment chain {} has {} entry; purging before start for video {} (codec {})",
                abs_hash,
                if cross_video {
                    "cross-video"
                } else {
                    "mismatched-codec"
                },
                video_id,
                format_opt_str(codec_tag)
            );
            self.purge_chain_by_hash(abs_hash).await;
            chain_on_start.clear();
        }
        if let Some(source_path) = source_path {
            let mut stale = false;
            for entry in &chain_on_start {
                if self.is_stale(&entry.sidecar, Some(source_path)).await {
                    stale = true;
                    break;
                }
            }
            if stale {
                info!(
                    "Segment chain {} is stale on start, purging before creating new segment",
                    abs_hash
                );
                self.purge_chain_by_hash(abs_hash).await;
            }
        }

        let file = match self.segment_path(abs_hash, target_seconds).await {
            Ok(f) => f,
            Err(e) => {
                warn!(
                    "Failed to start segment for video {} at {}s: {}",
                    video_id, target_seconds, e
                );
                return None;
            }
        };
        if tokio::fs::metadata(&file).await.is_ok() {
            if tokio::fs::metadata(sidecar_path(&file)).await.is_err() {
                let sidecar = self
                    .new_sidecar(
                        video_id,
                        target_seconds,
                        audio_track_index,
                        quality_height,
                        source_path,
                        codec_tag,
                    )
                    .await;
                write_sidecar(&file, &sidecar).await;
            }
            return Some(file);
        }
        if let Err(e) = self.get_temp_dir().await {
            warn!(
                "Failed to start segment for video {} at {}s: {}",
                video_id, target_seconds, e
            );
            return None;
        }
        if let Err(e) = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .await
        {
            warn!(
                "Failed to start segment for video {} at {}s: {}",
                video_id, target_seconds, e
            );
            return None;
        }
        let sidecar = self
            .new_sidecar(
                video_id,
                target_seconds,
                audio_track_index,
                quality_height,
                source_path,
                codec_tag,
            )
            .await;
        write_sidecar(&file, &sidecar).await;
        debug!(
            "Started segment {} for video {} at {}s (codec {})",
            file.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            video_id,
            target_seconds,
            format_opt_str(codec_tag)
        );
        Some(file)
    }

    /// Records a segment as complete: probes its real end time, enforces the
    /// ffprobe integrity gate, normalizes the AAC AudioSpecificConfig, flips the
    /// sidecar to `complete`, and schedules backfill/concat. Does NOT write the
    /// `.done` marker (owned by TranscodingService).
    pub async fn complete_segment(self: &Arc<Self>, segment_file: &Path) {
        if tokio::fs::metadata(segment_file).await.is_err() {
            return;
        }
        let Some(sidecar) = read_sidecar(segment_file).await else {
            warn!(
                "completeSegment called for {} but no valid sidecar exists",
                segment_file.display()
            );
            return;
        };
        let Some(video_id) = sidecar.video_id else {
            warn!(
                "completeSegment called for {} but no valid sidecar exists",
                segment_file.display()
            );
            return;
        };
        let audio = sidecar.audio_track_index.unwrap_or(-1);
        let quality = sidecar.quality_height.unwrap_or(0);
        let abs_hash = abs_hash_of_key(&transcoding_service::cache_key(
            video_id,
            audio,
            quality,
            sidecar.codec_tag.as_deref(),
        ));
        let lock = self.chain_lock(abs_hash);
        let _guard = lock.lock().await;
        let mut sidecar = sidecar;
        let file_for_probe = segment_file.to_path_buf();
        let end_seconds =
            match blocking_io(move || segment_fmp4::end_time_seconds(&file_for_probe)).await {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        "Failed to probe end time for {}: {}",
                        segment_file.display(),
                        e
                    );
                    0.0
                }
            };
        if end_seconds > 0.0 {
            let start = sidecar.start_seconds.unwrap_or(0.0);
            sidecar.end_seconds = Some(start + end_seconds);
        } else {
            warn!(
                "completeSegment: endTimeSeconds returned 0 for {}; not marking COMPLETE",
                segment_file.display()
            );
            return;
        }
        let integrity = self.probe_params(segment_file).await;
        if integrity.is_none() {
            warn!(
                "completeSegment: ffprobe rejected {} (corrupt/empty segment); discarding instead of marking COMPLETE",
                segment_file.display()
            );
            if self.get_active_reader_count(segment_file) > 0 {
                warn!(
                    "Corrupt segment {} has active readers; deferring deletion until readers release",
                    segment_file.display()
                );
            } else {
                delete_file_with_retry(segment_file).await;
                delete_file_with_retry(&sidecar_path(segment_file)).await;
                delete_file_with_retry(&done_marker_path(segment_file)).await;
            }
            return;
        }
        self.normalize_aac_config_file(segment_file).await;
        sidecar.status = Some(STATUS_COMPLETE.to_string());
        write_sidecar(segment_file, &sidecar).await;
        let file_name = segment_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        info!(
            "Completed segment {} (end={}s)",
            file_name,
            sidecar.end_seconds.unwrap_or(0.0)
        );
        if let (Some(end), Some(start)) = (sidecar.end_seconds, sidecar.start_seconds)
            && end > start + TIME_EPSILON
        {
            self.schedule_backfill(abs_hash);
        }
    }

    /// Purges the whole chain for the given video/audio/quality[/codec].
    pub async fn purge_chain(
        &self,
        video_id: i64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) {
        let abs_hash = abs_hash_of_key(&transcoding_service::cache_key(
            video_id,
            audio_track_index,
            quality_height,
            codec_tag,
        ));
        let lock = self.chain_lock(abs_hash);
        let _guard = lock.lock().await;
        self.purge_chain_by_hash(abs_hash).await;
    }

    /// Blocks until the fragment containing `target_seconds` exists in the
    /// segment (or a complete segment's recorded end covers it), or timeout.
    pub async fn wait_for_time_covered(
        &self,
        segment_file: Option<&Path>,
        target_seconds: f64,
        timeout_millis: u64,
    ) -> bool {
        let Some(segment_file) = segment_file else {
            return false;
        };
        let deadline = now_ms() + timeout_millis as i64;
        while now_ms() < deadline {
            if tokio::fs::metadata(segment_file).await.is_ok() {
                let sidecar = read_sidecar(segment_file).await;
                let rel_target = match sidecar.as_ref().and_then(|s| s.start_seconds) {
                    Some(start) => (target_seconds - start).max(0.0),
                    None => target_seconds,
                };
                let file = segment_file.to_path_buf();
                match blocking_io(move || segment_fmp4::byte_offset_for_time(&file, rel_target))
                    .await
                {
                    Ok(Some(_)) => return true,
                    Ok(None) => {}
                    Err(e) => {
                        debug!(
                            "Segment {} not readable yet while waiting for time {}s: {}",
                            segment_file.display(),
                            target_seconds,
                            e
                        );
                    }
                }
                if let Some(sidecar) = sidecar
                    && sidecar.status.as_deref() == Some(STATUS_COMPLETE)
                    && sidecar.end_seconds.is_some_and(|end| end > target_seconds)
                {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    fn readers_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, i64>> {
        match self.segment_readers.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("SegmentCacheService: reader map poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn gap_failure_lock(&self) -> std::sync::MutexGuard<'_, HashMap<i32, i64>> {
        match self.last_gap_failure.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("SegmentCacheService: gap failure map poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn defer_counts_lock(&self) -> std::sync::MutexGuard<'_, HashMap<i32, i32>> {
        match self.merge_defer_counts.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("SegmentCacheService: merge defer map poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    /// Marks a segment as being read; the merge pass will not delete it while
    /// the reader count is above zero.
    pub fn acquire_reader(&self, segment_file: &Path) {
        let key = absolute_path_string(segment_file);
        let mut readers = self.readers_lock();
        *readers.entry(key).or_insert(0) += 1;
    }

    /// Releases a previously acquired reader.
    pub fn release_reader(&self, segment_file: &Path) {
        let key = absolute_path_string(segment_file);
        let mut readers = self.readers_lock();
        let remove = match readers.get_mut(&key) {
            Some(counter) => {
                *counter -= 1;
                *counter <= 0
            }
            None => false,
        };
        if remove {
            readers.remove(&key);
        }
    }

    /// Number of active readers of a segment file.
    pub fn get_active_reader_count(&self, segment_file: &Path) -> i64 {
        let key = absolute_path_string(segment_file);
        self.readers_lock().get(&key).copied().unwrap_or(0)
    }

    /// Hourly maintenance sweep: purges every segment chain whose source file
    /// changed on disk (or is unreadable). Per-file try/catch so one corrupt
    /// sidecar cannot abort the sweep.
    pub async fn sweep_stale_chains(&self) {
        let dir = match self.get_temp_dir().await {
            Ok(d) => d,
            Err(e) => {
                warn!("Cannot sweep stale chains: {}", e);
                return;
            }
        };
        let mut sidecars: Vec<PathBuf> = Vec::new();
        match tokio::fs::read_dir(&dir).await {
            Ok(mut rd) => loop {
                match rd.next_entry().await {
                    Ok(Some(entry)) => {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with("cache-") && name.ends_with(".json") {
                            sidecars.push(entry.path());
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("Failed to list sidecars for stale sweep: {}", e);
                        break;
                    }
                }
            },
            Err(e) => {
                warn!("Failed to list sidecars for stale sweep: {}", e);
                return;
            }
        }
        for sidecar_path_buf in sidecars {
            let sidecar_file_name = sidecar_path_buf
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let data = match read_sidecar_file(&sidecar_path_buf).await {
                Some(d) => d,
                None => continue,
            };
            let source = self.resolve_source_path(data.source_path.as_deref()).await;
            if !self.is_stale(&data, source.as_deref()).await {
                continue;
            }
            let abs_hash = parse_abs_hash_from_name(&sidecar_file_name).unwrap_or_else(|| {
                abs_hash_of_key(&video_hash_key_opt(
                    data.video_id,
                    data.audio_track_index.unwrap_or(-1),
                    data.quality_height.unwrap_or(0),
                    data.codec_tag.as_deref(),
                ))
            });
            let lock = self.chain_lock(abs_hash);
            let _guard = lock.lock().await;
            let chain = self.scan_chain(abs_hash).await;
            let has_readers = chain
                .iter()
                .any(|e| self.get_active_reader_count(&e.file) > 0);
            if has_readers {
                info!(
                    "Stale chain {} has active readers, deferring purge from sweep",
                    abs_hash
                );
            } else {
                info!(
                    "Stale chain {} (source changed), purging from hourly sweep",
                    abs_hash
                );
                self.purge_chain_by_hash(abs_hash).await;
            }
        }
    }

    // ── Sidecar helpers ────────────────────────────────────────────────

    async fn new_sidecar(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        source_path: Option<&Path>,
        codec_tag: Option<&str>,
    ) -> SegmentSidecar {
        let mut sidecar = SegmentSidecar {
            video_id: Some(video_id),
            start_seconds: Some(start_seconds),
            end_seconds: None,
            audio_track_index: Some(audio_track_index),
            quality_height: Some(quality_height),
            codec_tag: codec_tag.map(str::to_string),
            status: Some(STATUS_GROWING.to_string()),
            source_path: None,
            source_mtime: None,
            source_size: None,
        };
        if let Some(source_path) = source_path {
            sidecar.source_path = Some(source_path.to_string_lossy().to_string());
            match tokio::fs::metadata(source_path).await {
                Ok(meta) => {
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    sidecar.source_mtime = Some(modified);
                    sidecar.source_size = Some(meta.len() as i64);
                }
                Err(e) => {
                    debug!(
                        "Could not stat source {} for segment sidecar: {}",
                        source_path.display(),
                        e
                    );
                    sidecar.source_mtime = Some(0);
                    sidecar.source_size = Some(0);
                }
            }
        }
        sidecar
    }

    async fn is_stale(&self, sidecar: &SegmentSidecar, source_path: Option<&Path>) -> bool {
        let Some(source_path) = source_path else {
            return true;
        };
        let expected = self
            .resolve_source_path(sidecar.source_path.as_deref())
            .await;
        if let Some(expected) = expected
            && normalize_path(&expected) != normalize_path(source_path)
        {
            return true;
        }
        let meta = match tokio::fs::metadata(source_path).await {
            Ok(m) => m,
            Err(e) => {
                debug!(
                    "Could not stat source {} for stale check: {}",
                    source_path.display(),
                    e
                );
                return true;
            }
        };
        let mtime = match meta.modified() {
            Ok(t) => t
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            Err(e) => {
                debug!(
                    "Could not read mtime of source {}: {}",
                    source_path.display(),
                    e
                );
                return true;
            }
        };
        let size = meta.len() as i64;
        if sidecar.source_mtime.is_none() || sidecar.source_size.is_none() {
            return true;
        }
        sidecar.source_mtime != Some(mtime) || sidecar.source_size != Some(size)
    }

    // ── AAC AudioSpecificConfig normalization ──────────────────────────

    /// Served segments can still be growing, so normalize the AAC config
    /// before first serve. Identity includes the file's size+mtime so a rebuilt
    /// file at the same path is normalized again.
    pub async fn ensure_aac_config_normalized(&self, segment_file: &Path) {
        if tokio::fs::metadata(segment_file).await.is_err() {
            return;
        }
        let key = absolute_path_string(segment_file);
        let identity = match tokio::fs::metadata(segment_file).await {
            Ok(meta) => {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                (meta.len(), modified)
            }
            Err(e) => {
                warn!(
                    "Cannot read attributes of {} before AAC normalization: {}",
                    segment_file.display(),
                    e
                );
                return;
            }
        };
        {
            let cache = self.aac_lock();
            if cache.get(&key) == Some(&identity) {
                return;
            }
        }
        let file = segment_file.to_path_buf();
        let ok = match blocking_io(move || {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&file)?;
            normalize_aac_config_file_sync(&file, &mut f)
        })
        .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "Could not normalize AAC config in {}: {}",
                    segment_file.display(),
                    e
                );
                false
            }
        };
        if ok {
            self.aac_lock().insert(key, identity);
        }
    }

    fn aac_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u64, i64)>> {
        match self.aac_config_normalized.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("SegmentCacheService: AAC normalization map poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    async fn normalize_aac_config_file(&self, segment_file: &Path) -> bool {
        let file = segment_file.to_path_buf();
        match blocking_io(move || {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&file)?;
            normalize_aac_config_file_sync(&file, &mut f)
        })
        .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "Could not normalize AAC config in {}: {}",
                    segment_file.display(),
                    e
                );
                false
            }
        }
    }

    // ── Backfill + concat engine ───────────────────────────────────────

    fn schedule_backfill(self: &Arc<Self>, abs_hash: i32) {
        let key = format!("pass-{abs_hash}");
        {
            let mut pending = match self.pending_backfills.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("SegmentCacheService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if !pending.insert(key.clone()) {
                return;
            }
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _exec = this.backfill_executor_lock.lock().await;
            this.run_backfill_pass(abs_hash).await;
            let mut pending = match this.pending_backfills.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("SegmentCacheService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            pending.remove(&key);
        });
    }

    async fn run_backfill_pass(self: &Arc<Self>, abs_hash: i32) {
        let lock = self.chain_lock(abs_hash);
        let _guard = lock.lock().await;
        let chain = self.scan_chain(abs_hash).await;
        if chain.len() < 2 {
            return;
        }
        let now = now_ms();
        let last_fail = self.gap_failure_lock().get(&abs_hash).copied();
        let on_cooldown = last_fail.is_some_and(|t| now - t < GAP_FAILURE_COOLDOWN_MS);
        if !on_cooldown {
            let mut i = 0usize;
            while i + 1 < chain.len() {
                let (a, b) = (chain[i].clone(), chain[i + 1].clone());
                if !a.is_complete() || !b.is_complete() {
                    i += 1;
                    continue;
                }
                let gap_start = a.sidecar.end_seconds.unwrap_or(a.start_seconds());
                let gap_end = b.start_seconds();
                if gap_end <= gap_start + TIME_EPSILON {
                    i += 1;
                    continue;
                }
                match self.fill_gap(&a, &b, gap_start, gap_end).await {
                    None => {
                        self.gap_failure_lock().insert(abs_hash, now_ms());
                        warn!(
                            "Gap fill failed for chain {}, aborting merge pass",
                            abs_hash
                        );
                        return;
                    }
                    Some(gap_temp) => {
                        self.register_gap_segment(
                            abs_hash, &gap_temp, gap_start, gap_end, &a.sidecar,
                        )
                        .await;
                    }
                }
                i += 1;
            }
        } else if let Some(last_fail) = last_fail {
            debug!(
                "Gap backfill for chain {} on cooldown (failed {}ms ago)",
                abs_hash,
                now - last_fail
            );
        }
        self.merge_chain(abs_hash).await;
    }

    async fn fill_gap(
        &self,
        a: &SegmentEntry,
        b: &SegmentEntry,
        gap_start: f64,
        gap_end: f64,
    ) -> Option<PathBuf> {
        let video_id = a.sidecar.video_id;
        let video = match video_id {
            Some(id) => match jmedia_db::video_repo::find_video(&self.video_db, id).await {
                Ok(v) => v,
                Err(e) => {
                    warn!("Video {} lookup failed for gap backfill: {}", id, e);
                    None
                }
            },
            None => None,
        };
        let Some(video) = video else {
            warn!(
                "Video {} not found for gap backfill",
                format_opt_i64(video_id)
            );
            return None;
        };
        let source = self
            .resolve_source_path(a.sidecar.source_path.as_deref())
            .await;
        let Some(source) = source else {
            warn!("Source file missing for gap backfill: null");
            return None;
        };
        if tokio::fs::metadata(&source).await.is_err() {
            warn!("Source file missing for gap backfill: {}", source.display());
            return None;
        }
        let duration = gap_end - gap_start;
        let audio_track_index = a.sidecar.audio_track_index.unwrap_or(-1);
        let quality_height = a.sidecar.quality_height.unwrap_or(0);
        let Some(transcoding) = self.transcoding() else {
            warn!(
                "Gap backfill for chain video {} skipped: TranscodingService is not bound",
                video.id
            );
            return None;
        };
        let temp = transcoding
            .run_gap_transcode(
                &video,
                &source,
                gap_start,
                duration,
                audio_track_index,
                quality_height,
                a.sidecar.codec_tag.as_deref(),
            )
            .await;
        let Some(temp) = temp else {
            warn!(
                "Gap transcode returned no file for gap [{}, {})",
                gap_start, gap_end
            );
            return None;
        };
        let gap_params = self.probe_params(&temp).await;
        let p_params = self.probe_params(&a.file).await;
        let n_params = self.probe_params(&b.file).await;
        let matches = match (&gap_params, &p_params, &n_params) {
            (Some(g), Some(p), Some(n)) => params_match(g, p) && params_match(g, n),
            _ => false,
        };
        if !matches {
            warn!(
                "Gap segment param mismatch (gap={}, P={}, N={}); discarding gap, keeping segments",
                format_probe_opt(gap_params.as_ref()),
                format_probe_opt(p_params.as_ref()),
                format_probe_opt(n_params.as_ref())
            );
            delete_file_quietly(&temp).await;
            return None;
        }
        Some(temp)
    }

    async fn register_gap_segment(
        &self,
        abs_hash: i32,
        gap_temp: &Path,
        gap_start: f64,
        gap_end: f64,
        template: &SegmentSidecar,
    ) {
        let final_file = match self.segment_path(abs_hash, gap_start).await {
            Ok(f) => f,
            Err(e) => {
                warn!(
                    "Failed to register gap segment [{}, {}): {}",
                    gap_start, gap_end, e
                );
                delete_file_quietly(gap_temp).await;
                return;
            }
        };
        if let Err(e) = move_with_retry(gap_temp, &final_file).await {
            warn!(
                "Failed to register gap segment [{}, {}): {}",
                gap_start, gap_end, e
            );
            delete_file_quietly(gap_temp).await;
            return;
        }
        let sidecar = SegmentSidecar {
            video_id: template.video_id,
            start_seconds: Some(gap_start),
            end_seconds: Some(gap_end),
            audio_track_index: template.audio_track_index,
            quality_height: template.quality_height,
            codec_tag: template.codec_tag.clone(),
            status: Some(STATUS_COMPLETE.to_string()),
            source_path: template.source_path.clone(),
            source_mtime: template.source_mtime,
            source_size: template.source_size,
        };
        write_sidecar(&final_file, &sidecar).await;
        info!(
            "Registered gap segment {} covering [{}, {})",
            final_file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            gap_start,
            gap_end
        );
    }

    async fn merge_chain(self: &Arc<Self>, abs_hash: i32) {
        let mut chain = self.scan_chain(abs_hash).await;
        if chain.len() < 2 {
            return;
        }
        let mut last_complete_index: Option<usize> = None;
        for (i, entry) in chain.iter().enumerate() {
            if entry.is_growing() {
                break;
            }
            last_complete_index = Some(i);
        }
        let Some(last_complete_index) = last_complete_index else {
            return;
        };
        if last_complete_index < 1 {
            return;
        }
        let merge_set: Vec<SegmentEntry> = chain.drain(..=last_complete_index).collect();

        for entry in &merge_set {
            if self.get_active_reader_count(&entry.file) > 0 {
                self.defer_merge(abs_hash);
                return;
            }
        }

        let reference = self.probe_params(&merge_set[0].file).await;
        let Some(reference) = reference else {
            warn!(
                "Cannot probe first segment {} of chain {} — discarding poison segment",
                merge_set[0].file.display(),
                abs_hash
            );
            if self.get_active_reader_count(&merge_set[0].file) > 0 {
                warn!(
                    "Poison segment {} has active readers; deferring removal",
                    merge_set[0].file.display()
                );
                self.defer_merge(abs_hash);
                return;
            }
            delete_file_with_retry(&merge_set[0].file).await;
            delete_file_with_retry(&sidecar_path(&merge_set[0].file)).await;
            delete_file_with_retry(&done_marker_path(&merge_set[0].file)).await;
            return;
        };

        let mut removed_any = false;
        let mut keep: Vec<SegmentEntry> = Vec::with_capacity(merge_set.len());
        for entry in merge_set.into_iter() {
            match self.probe_params(&entry.file).await {
                None => {
                    warn!(
                        "Discarding corrupt segment {} (ffprobe returned no streams) from chain {} — was serving poison bytes",
                        entry
                            .file
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        abs_hash
                    );
                    if self.get_active_reader_count(&entry.file) > 0 {
                        warn!(
                            "Corrupt segment {} has active readers; removing from merge set without deleting",
                            entry
                                .file
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default()
                        );
                        removed_any = true;
                        continue;
                    }
                    delete_file_with_retry(&entry.file).await;
                    delete_file_with_retry(&sidecar_path(&entry.file)).await;
                    delete_file_with_retry(&done_marker_path(&entry.file)).await;
                    removed_any = true;
                }
                Some(params) => {
                    if !params_match(&reference, &params) {
                        warn!(
                            "Param mismatch in chain {} ({} vs {}), skipping concat (segments remain valid)",
                            abs_hash, reference, params
                        );
                        return;
                    }
                    keep.push(entry);
                }
            }
        }
        let merge_set = keep;
        if removed_any {
            if merge_set.len() < 2 {
                return;
            }
            for entry in &merge_set {
                if self.get_active_reader_count(&entry.file) > 0 {
                    self.defer_merge(abs_hash);
                    return;
                }
            }
        }

        let merged_final = match self
            .segment_path(abs_hash, merge_set[0].start_seconds())
            .await
        {
            Ok(f) => f,
            Err(e) => {
                warn!("Merge concat failed for chain {}: {}", abs_hash, e);
                return;
            }
        };
        let merged_temp = appended_path(&merged_final, ".tmp");
        let merge_clone = merge_set.clone();
        let temp_clone = merged_temp.clone();
        if let Err(e) = blocking_io(move || concat_segments_sync(&merge_clone, &temp_clone)).await {
            warn!("Merge concat failed for chain {}: {}", abs_hash, e);
            delete_file_quietly(&merged_temp).await;
            return;
        }

        let merged_params = self.probe_params(&merged_temp).await;
        let merged_ok = match (&merged_params, &reference) {
            (Some(m), r) => params_match(r, m),
            _ => false,
        };
        if !merged_ok {
            warn!(
                "Merged output param mismatch for chain {}, discarding merge",
                abs_hash
            );
            delete_file_quietly(&merged_temp).await;
            return;
        }
        if let Err(e) = move_with_retry(&merged_temp, &merged_final).await {
            warn!("Merge concat failed for chain {}: {}", abs_hash, e);
            delete_file_quietly(&merged_temp).await;
            return;
        }

        let first = merge_set[0].sidecar.clone();
        let last = merge_set[merge_set.len() - 1].sidecar.clone();
        // Java quirk preserved: the merged sidecar does not copy codecTag.
        let merged = SegmentSidecar {
            video_id: first.video_id,
            start_seconds: first.start_seconds,
            end_seconds: Some(
                last.end_seconds
                    .unwrap_or(last.start_seconds.unwrap_or(0.0)),
            ),
            audio_track_index: first.audio_track_index,
            quality_height: first.quality_height,
            codec_tag: None,
            status: Some(STATUS_COMPLETE.to_string()),
            source_path: first.source_path.clone(),
            source_mtime: first.source_mtime,
            source_size: first.source_size,
        };
        write_sidecar(&merged_final, &merged).await;
        if let Err(e) = tokio::fs::write(done_marker_path(&merged_final), b"").await {
            warn!(
                "Failed to write completion marker for merged file {}: {}",
                merged_final.display(),
                e
            );
        }
        info!(
            "Merged chain {} into {} covering [{}, {})",
            abs_hash,
            merged_final
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            merged.start_seconds.unwrap_or(0.0),
            merged.end_seconds.unwrap_or(0.0)
        );

        let merged_final_normalized = normalize_path(&merged_final);
        for entry in &merge_set {
            if normalize_path(&entry.file) == merged_final_normalized {
                debug!(
                    "Keeping merged output {} (was the first constituent)",
                    entry.file.display()
                );
                continue;
            }
            if self.get_active_reader_count(&entry.file) > 0 {
                debug!(
                    "Keeping constituent {} (active reader)",
                    entry.file.display()
                );
                continue;
            }
            delete_file_with_retry(&entry.file).await;
            delete_file_with_retry(&sidecar_path(&entry.file)).await;
            delete_file_with_retry(&done_marker_path(&entry.file)).await;
        }
        self.defer_counts_lock().remove(&abs_hash);

        let merged_starts: HashSet<u64> = merge_set
            .iter()
            .map(|e| e.start_seconds().to_bits())
            .collect();
        let has_new = self
            .scan_chain(abs_hash)
            .await
            .iter()
            .any(|e| !merged_starts.contains(&e.start_seconds().to_bits()));
        if has_new {
            self.schedule_backfill(abs_hash);
        }
    }

    fn defer_merge(self: &Arc<Self>, abs_hash: i32) {
        let count = {
            let mut counts = self.defer_counts_lock();
            let entry = counts.entry(abs_hash).or_insert(0);
            *entry += 1;
            *entry
        };
        if count > MERGE_DEFER_MAX {
            info!(
                "Merge for chain {} deferred too many times; leaving segments separate until next trigger",
                abs_hash
            );
            self.defer_counts_lock().remove(&abs_hash);
            return;
        }
        let key = format!("defer-{abs_hash}-{count}");
        {
            let mut pending = match self.pending_backfills.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("SegmentCacheService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if !pending.insert(key.clone()) {
                return;
            }
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(MERGE_DEFER_DELAY_MS)).await;
            {
                let mut pending = match this.pending_backfills.lock() {
                    Ok(g) => g,
                    Err(poisoned) => {
                        warn!("SegmentCacheService: mutex poisoned; recovering");
                        poisoned.into_inner()
                    }
                };
                pending.remove(&key);
            }
            let _exec = this.backfill_executor_lock.lock().await;
            this.run_backfill_pass(abs_hash).await;
        });
    }

    // ── ffprobe param gate ─────────────────────────────────────────────

    async fn probe_params(&self, file: &Path) -> Option<ProbeParams> {
        let ffprobe = crate::subtitle_mux::resolve_ffprobe_executable().await;
        let Some(ffprobe) = ffprobe else {
            warn!("ffprobe not found, cannot run param gate");
            return None;
        };
        let abs = absolute_path_string(file);
        let mut cmd = Command::new(&ffprobe);
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,pix_fmt,sample_rate,channels",
            "-of",
            "json",
            abs.as_str(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        let output =
            match tokio::time::timeout(Duration::from_secs(PROBE_TIMEOUT_SECONDS), cmd.output())
                .await
            {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => {
                    warn!("Failed to probe params of {}: {}", file.display(), e);
                    return None;
                }
                Err(_) => {
                    warn!("ffprobe timed out on {}", file.display());
                    return None;
                }
            };
        if !output.status.success() {
            let code = output.status.code().unwrap_or(-1);
            warn!("ffprobe failed (exit {}) on {}", code, file.display());
            return None;
        }
        let root: Value = match serde_json::from_slice(&output.stdout) {
            Ok(v) => v,
            Err(e) => {
                warn!("Failed to probe params of {}: {}", file.display(), e);
                return None;
            }
        };
        let streams = root
            .get("streams")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
        let Some(streams) = streams else {
            warn!("ffprobe returned no streams for {}", file.display());
            return None;
        };
        let mut params = ProbeParams {
            video_codec: String::new(),
            width: -1,
            height: -1,
            pix_fmt: String::new(),
            audio_codec: String::new(),
            sample_rate: String::new(),
            channels: -1,
        };
        let mut saw_video = false;
        for stream in streams {
            let stream_type = stream
                .get("codec_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            if stream_type == "video" && !saw_video {
                saw_video = true;
                params.video_codec = json_text(stream.get("codec_name"));
                params.width = stream.get("width").and_then(Value::as_i64).unwrap_or(-1);
                params.height = stream.get("height").and_then(Value::as_i64).unwrap_or(-1);
                params.pix_fmt = json_text(stream.get("pix_fmt"));
            } else if stream_type == "audio" && params.audio_codec.is_empty() {
                params.audio_codec = json_text(stream.get("codec_name"));
                params.sample_rate = json_text(stream.get("sample_rate"));
                params.channels = stream.get("channels").and_then(Value::as_i64).unwrap_or(-1);
            }
        }
        if !saw_video {
            return None;
        }
        Some(params)
    }
}

// ── Free helpers ───────────────────────────────────────────────────────

fn format_opt_i64(v: Option<i64>) -> String {
    v.map(|x| x.to_string())
        .unwrap_or_else(|| "null".to_string())
}

fn format_opt_str(v: Option<&str>) -> String {
    v.unwrap_or("null").to_string()
}

fn format_probe_opt(v: Option<&ProbeParams>) -> String {
    v.map(|p| p.to_string())
        .unwrap_or_else(|| "null".to_string())
}

fn json_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn params_match(a: &ProbeParams, b: &ProbeParams) -> bool {
    a.video_codec == b.video_codec
        && a.width == b.width
        && a.height == b.height
        && a.pix_fmt == b.pix_fmt
        && a.audio_codec == b.audio_codec
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
}

fn is_codec_mismatch(sidecar: &SegmentSidecar, codec_tag: Option<&str>) -> bool {
    let expected = codec_tag.filter(|c| !c.is_empty());
    let actual = sidecar.codec_tag.as_deref().filter(|c| !c.is_empty());
    expected.is_some() && expected != actual
}

/// `SegmentCacheService.videoHashKey`: `TranscodingService.cacheKey`, accepting
/// a nullable video id (legacy sidecars) formatted as `null`.
pub fn video_hash_key_opt(
    video_id: Option<i64>,
    audio_track_index: i64,
    quality_height: i64,
    codec_tag: Option<&str>,
) -> String {
    let base = match video_id {
        Some(id) => format!("{id}|{audio_track_index}|{quality_height}"),
        None => format!("null|{audio_track_index}|{quality_height}"),
    };
    match codec_tag {
        Some(c) if !c.is_empty() => format!("{base}|{c}"),
        _ => base,
    }
}

pub fn abs_hash_of_key(key: &str) -> i32 {
    transcoding_service::safe_abs_hash(key)
}

/// `cache-<absHash>-<%.3f start>.mp4`.
pub fn segment_file_name(abs_hash: i32, start_seconds: f64) -> String {
    format!("cache-{abs_hash}-{start_seconds:.3}.mp4")
}

fn parse_abs_hash_from_name(name: &str) -> Option<i32> {
    let rest = name.strip_prefix("cache-")?;
    let dash = rest.find('-')?;
    rest[..dash].parse::<i32>().ok()
}

fn appended_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub fn sidecar_path(segment_file: &Path) -> PathBuf {
    appended_path(segment_file, ".json")
}

pub fn done_marker_path(segment_file: &Path) -> PathBuf {
    appended_path(segment_file, ".done")
}

pub fn absolute_path_string(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    abs.to_string_lossy().to_string()
}

/// Lexical normalization matching `Path.toAbsolutePath().normalize()` for the
/// comparisons the service performs.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

async fn blocking_io<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => res,
        Err(e) => Err(io::Error::other(format!(
            "blocking segment I/O task failed: {e}"
        ))),
    }
}

async fn read_sidecar(segment_file: &Path) -> Option<SegmentSidecar> {
    read_sidecar_file(&sidecar_path(segment_file)).await
}

async fn read_sidecar_file(sidecar_file: &Path) -> Option<SegmentSidecar> {
    match tokio::fs::read_to_string(sidecar_file).await {
        Ok(text) => match serde_json::from_str::<SegmentSidecar>(&text) {
            Ok(s) => Some(s),
            Err(e) => {
                debug!("Failed to read sidecar {}: {}", sidecar_file.display(), e);
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            debug!("Failed to read sidecar {}: {}", sidecar_file.display(), e);
            None
        }
    }
}

async fn write_sidecar(segment_file: &Path, sidecar: &SegmentSidecar) {
    let bytes = match serde_json::to_vec(sidecar) {
        Ok(b) => b,
        Err(e) => {
            warn!(
                "Failed to write sidecar for {}: {}",
                segment_file.display(),
                e
            );
            return;
        }
    };
    if let Err(e) = tokio::fs::write(sidecar_path(segment_file), bytes).await {
        warn!(
            "Failed to write sidecar for {}: {}",
            segment_file.display(),
            e
        );
    }
}

async fn move_with_retry(temp: &Path, final_path: &Path) -> io::Result<()> {
    for attempt in 0..MAX_FILE_OP_ATTEMPTS {
        match tokio::fs::rename(temp, final_path).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                warn!(
                    "Failed to move {} to {} (attempt {}/{}): {}",
                    temp.display(),
                    final_path.display(),
                    attempt + 1,
                    MAX_FILE_OP_ATTEMPTS,
                    e
                );
                if attempt < MAX_FILE_OP_ATTEMPTS - 1 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                } else {
                    return Err(e);
                }
            }
        }
    }
    Err(io::Error::other("move retries exhausted"))
}

async fn delete_file_with_retry(path: &Path) {
    for attempt in 0..MAX_FILE_OP_ATTEMPTS {
        match tokio::fs::remove_file(path).await {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                warn!(
                    "Failed to delete {} (attempt {}/{}): {}",
                    path.display(),
                    attempt + 1,
                    MAX_FILE_OP_ATTEMPTS,
                    e
                );
                if attempt < MAX_FILE_OP_ATTEMPTS - 1 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }
}

async fn delete_file_quietly(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("Failed to delete {}: {}", path.display(), e),
    }
}

fn concat_segments_sync(merge_set: &[SegmentEntry], out_temp: &Path) -> io::Result<()> {
    let first_start = merge_set[0].start_seconds();
    let track_timescales = match segment_fmp4::read_track_timescales(&merge_set[0].file) {
        Ok(map) => Some(map),
        Err(e) => {
            warn!(
                "Failed to read track timescales from {}: {}",
                merge_set[0].file.display(),
                e
            );
            None
        }
    };
    let mut out = std::fs::File::create(out_temp)?;
    let mut buffer = vec![0u8; COPY_BUFFER_SIZE];
    let mut out_pos: u64 = 0;
    for (i, entry) in merge_set.iter().enumerate() {
        let file_size = std::fs::File::open(&entry.file)?.metadata()?.len();
        let start_offset = if i == 0 {
            0
        } else {
            segment_fmp4::first_fragment_offset(&entry.file)?
        };
        let mut end_offset = file_size;
        if i + 1 < merge_set.len() {
            let next_start_rel =
                (merge_set[i + 1].start_seconds() - entry.start_seconds()).max(0.0);
            let trunc_length = segment_fmp4::truncate_length_at_time(&entry.file, next_start_rel)?;
            end_offset = trunc_length.min(file_size);
        }
        if start_offset >= end_offset {
            warn!(
                "Segment {} has no data to append (start={}, end={})",
                entry.file.display(),
                start_offset,
                end_offset
            );
            continue;
        }
        let length = end_offset - start_offset;
        if i == 0 || track_timescales.is_none() {
            copy_range(&entry.file, &mut out, start_offset, length, &mut buffer)?;
            out_pos += length;
        } else if let Some(timescales) = track_timescales.as_ref() {
            let delta_seconds = entry.start_seconds() - first_start;
            out_pos += segment_fmp4::copy_fragments_shifted(
                &entry.file,
                start_offset,
                length,
                delta_seconds,
                timescales,
                &mut out,
                out_pos,
            )?;
        }
    }
    Ok(())
}

fn copy_range(
    file: &Path,
    out: &mut std::fs::File,
    offset: u64,
    length: u64,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut input = std::fs::File::open(file)?;
    let end_of_file = input.metadata()?.len();
    if offset > end_of_file {
        return Err(io::Error::other(format!(
            "Unexpected EOF while skipping in {}",
            file.display()
        )));
    }
    input.seek(SeekFrom::Start(offset))?;
    let mut remaining = length;
    while remaining > 0 {
        let want = buffer.len().min(remaining as usize);
        let read = input.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(io::Error::other(format!(
                "Unexpected EOF while copying {}",
                file.display()
            )));
        }
        out.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

// ── AAC config box walker (in-place normalization) ────────────────────

fn normalize_aac_config_file_sync(
    segment_file: &Path,
    raf: &mut std::fs::File,
) -> io::Result<bool> {
    let length = raf.metadata()?.len();
    let mut moov_start: i64 = -1;
    let mut moov_size: usize = 0;
    let mut pos: u64 = 0;
    while pos + 8 <= length {
        raf.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 8];
        raf.read_exact(&mut hdr)?;
        let mut size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let tag_bytes = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let mut hdr_len = 8u64;
        if size == 1 {
            let mut big = [0u8; 8];
            raf.read_exact(&mut big)?;
            size = u64::from_be_bytes(big);
            hdr_len = 16;
        } else if size == 0 {
            size = length - pos;
        }
        if size < hdr_len {
            break;
        }
        if &tag_bytes == b"moov" {
            moov_start = (pos + hdr_len) as i64;
            moov_size = (size - hdr_len) as usize;
            break;
        }
        pos += size;
    }
    let file_name = segment_file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if moov_start < 0 || moov_size == 0 || moov_size > 4_000_000 {
        warn!(
            "AAC config not normalized for {}: moov not found or implausible (start={}, size={})",
            file_name, moov_start, moov_size
        );
        return Ok(false);
    }
    let mut moov = vec![0u8; moov_size];
    raf.seek(SeekFrom::Start(moov_start as u64))?;
    raf.read_exact(&mut moov)?;
    let mut dsi_length: usize = 0;
    let cfg = find_aac_specific_config(&moov, 0, moov.len(), &mut dsi_length);
    if cfg < 0 {
        debug!(
            "AAC config not normalized for {}: no DecoderSpecificInfo in moov",
            file_name
        );
        return Ok(false);
    }
    let cfg = cfg as usize;
    if dsi_length != 5 || cfg + 5 > moov.len() {
        debug!(
            "AAC config of {} is already plain LC ({} bytes)",
            file_name, dsi_length
        );
        return Ok(true);
    }
    if moov[cfg + 2] == 0x56 && moov[cfg + 3] == 0xE5 && moov[cfg + 4] == 0 {
        raf.seek(SeekFrom::Start((moov_start as u64) + cfg as u64 + 2))?;
        raf.write_all(&[0, 0, 0])?;
        info!("Cleared SBR sync extension in AAC config of {}", file_name);
    }
    Ok(true)
}

fn find_aac_specific_config(b: &[u8], start: usize, end: usize, dsi_length: &mut usize) -> isize {
    let mut i = start;
    while i + 8 <= end {
        let mut size = read_u32(b, i);
        let box_type = &b[i + 4..i + 8];
        let mut hdr = 8u64;
        if size == 1 {
            if i + 16 > end {
                return -1;
            }
            size = read_u64(b, i + 8);
            hdr = 16;
        } else if size == 0 {
            size = (end - i) as u64;
        }
        if size < hdr || i + size as usize > end {
            return -1;
        }
        let body = i + hdr as usize;
        let box_end = i + size as usize;
        if box_type == b"trak" || box_type == b"mdia" || box_type == b"minf" || box_type == b"stbl"
        {
            let r = find_aac_specific_config(b, body, box_end, dsi_length);
            if r >= 0 {
                return r;
            }
        } else if box_type == b"stsd" {
            let mut p = body + 8;
            while p + 8 <= box_end {
                let esize = read_u32(b, p);
                if esize < 8 || p + esize as usize > box_end {
                    break;
                }
                let fmt = &b[p + 4..p + 8];
                if fmt == b"mp4a" {
                    let r = find_esds_config(b, p + 36, p + esize as usize, dsi_length);
                    if r >= 0 {
                        return r;
                    }
                }
                p += esize as usize;
            }
        }
        i = box_end;
    }
    -1
}

fn find_esds_config(b: &[u8], start: usize, end: usize, dsi_length: &mut usize) -> isize {
    let mut i = start;
    while i + 8 <= end {
        let mut size = read_u32(b, i);
        let box_type = &b[i + 4..i + 8];
        let mut hdr = 8u64;
        if size == 1 {
            if i + 16 > end {
                return -1;
            }
            size = read_u64(b, i + 8);
            hdr = 16;
        }
        if size < hdr || i + size as usize > end {
            return -1;
        }
        if box_type == b"esds" {
            let box_end = i + size as usize;
            let mut p = i + hdr as usize + 4;
            if p >= box_end || b[p] != 0x03 {
                debug!("esds at {} does not start with an ES_Descriptor", i);
                return -1;
            }
            p += 1;
            let mut len_out = 0usize;
            let next = skip_descriptor_length(b, p, box_end, &mut len_out);
            if next < 0 {
                return -1;
            }
            p = next as usize;
            if p + 3 > box_end {
                return -1;
            }
            let es_flags = b[p + 2];
            p += 3;
            if es_flags & 0x80 != 0 {
                p += 2;
            }
            if es_flags & 0x40 != 0 {
                if p >= box_end {
                    return -1;
                }
                p += 1 + b[p] as usize;
            }
            if es_flags & 0x20 != 0 {
                p += 2;
            }
            if p + 1 >= box_end || b[p] != 0x04 {
                debug!("esds at {} has no DecoderConfigDescriptor", i);
                return -1;
            }
            p += 1;
            let next = skip_descriptor_length(b, p, box_end, &mut len_out);
            if next < 0 {
                return -1;
            }
            p = next as usize + 13;
            if p + 1 >= box_end || b[p] != 0x05 {
                debug!("esds at {} has no DecoderSpecificInfo", i);
                return -1;
            }
            p += 1;
            let next = skip_descriptor_length(b, p, box_end, &mut len_out);
            if next < 0 {
                return -1;
            }
            p = next as usize;
            if p + len_out > box_end {
                return -1;
            }
            *dsi_length = len_out;
            return p as isize;
        }
        i += size as usize;
    }
    -1
}

fn skip_descriptor_length(b: &[u8], mut p: usize, end: usize, len_out: &mut usize) -> isize {
    let mut len = 0usize;
    for _ in 0..4 {
        if p >= end {
            return -1;
        }
        let v = b[p];
        p += 1;
        len = (len << 7) | (v & 0x7F) as usize;
        if v & 0x80 == 0 {
            *len_out = len;
            return p as isize;
        }
    }
    -1
}

fn read_u32(b: &[u8], i: usize) -> u64 {
    ((b[i] as u64) << 24) | ((b[i + 1] as u64) << 16) | ((b[i + 2] as u64) << 8) | b[i + 3] as u64
}

fn read_u64(b: &[u8], i: usize) -> u64 {
    (read_u32(b, i) << 32) | read_u32(b, i + 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_file_name_and_sidecar_paths_match_java() {
        let hash = abs_hash_of_key(&transcoding_service::cache_key(42, 0, 720, Some("h264")));
        let name = segment_file_name(hash, 10.5);
        assert!(name.starts_with(&format!("cache-{hash}-10.500")));
        assert!(name.ends_with(".mp4"));
        let path = Path::new("/tmp").join(&name);
        assert_eq!(
            sidecar_path(&path).file_name().unwrap().to_string_lossy(),
            format!("{name}.json")
        );
        assert_eq!(
            done_marker_path(&path)
                .file_name()
                .unwrap()
                .to_string_lossy(),
            format!("{name}.done")
        );
    }

    #[test]
    fn codec_mismatch_rules_match_java() {
        let legacy = SegmentSidecar::default();
        let h264 = SegmentSidecar {
            codec_tag: Some("h264".to_string()),
            ..Default::default()
        };
        assert!(is_codec_mismatch(&h264, Some("hevc")));
        assert!(!is_codec_mismatch(&h264, Some("h264")));
        // Legacy sidecar (no codec) is accepted only by legacy requests.
        assert!(is_codec_mismatch(&legacy, Some("h264")));
        assert!(!is_codec_mismatch(&legacy, None));
        // Request without codec tag accepts any sidecar.
        assert!(!is_codec_mismatch(&h264, None));
        assert!(!is_codec_mismatch(&h264, Some("")));
    }

    #[test]
    fn video_hash_key_nullable_and_codec_partitioned() {
        assert_eq!(video_hash_key_opt(Some(7), 0, 720, None), "7|0|720");
        assert_eq!(video_hash_key_opt(Some(7), 0, 720, Some("")), "7|0|720");
        assert_eq!(
            video_hash_key_opt(Some(7), 0, 720, Some("copy")),
            "7|0|720|copy"
        );
        assert_eq!(
            video_hash_key_opt(None, -1, 0, Some("h264")),
            "null|-1|0|h264"
        );
    }

    #[test]
    fn sidecar_serializes_camel_case_fields() {
        let sidecar = SegmentSidecar {
            video_id: Some(5),
            start_seconds: Some(1.25),
            end_seconds: Some(3.0),
            audio_track_index: Some(-1),
            quality_height: Some(720),
            codec_tag: Some("h264".to_string()),
            status: Some(STATUS_COMPLETE.to_string()),
            source_path: Some("/v/a.mkv".to_string()),
            source_mtime: Some(123),
            source_size: Some(456),
        };
        let v = serde_json::to_value(&sidecar).unwrap();
        assert_eq!(v["videoId"], 5);
        assert_eq!(v["startSeconds"], 1.25);
        assert_eq!(v["endSeconds"], 3.0);
        assert_eq!(v["audioTrackIndex"], -1);
        assert_eq!(v["qualityHeight"], 720);
        assert_eq!(v["codecTag"], "h264");
        assert_eq!(v["status"], "complete");
        assert_eq!(v["sourcePath"], "/v/a.mkv");
        assert_eq!(v["sourceMtime"], 123);
        assert_eq!(v["sourceSize"], 456);
    }

    #[test]
    fn parse_hash_from_sidecar_name() {
        assert_eq!(
            parse_abs_hash_from_name("cache-12345-10.500.mp4.json"),
            Some(12345)
        );
        // Java finds the first '-' after "cache-" (empty numeric field for a
        // leading minus) and falls back to the sidecar identity, so None here.
        assert_eq!(parse_abs_hash_from_name("cache--5-x"), None);
        assert_eq!(parse_abs_hash_from_name("other-1-2.mp4"), None);
    }

    #[test]
    fn descriptor_length_and_u32_helpers() {
        let b = [0x00u8, 0x00, 0x01, 0x02];
        assert_eq!(read_u32(&b, 0), 0x102);
        let mut len = 0usize;
        let data = [0x81u8, 0x80, 0x01];
        let p = skip_descriptor_length(&data, 0, data.len(), &mut len);
        assert_eq!(p, 3);
        assert_eq!(len, (1 << 14) | 1);
        let truncated = [0x81u8, 0x80];
        assert_eq!(skip_descriptor_length(&truncated, 0, 2, &mut len), -1);
    }
}
