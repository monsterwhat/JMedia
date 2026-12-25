//! Video library optimizer: persistent auto-optimize queue + one-at-a-time
//! background conversion using the existing `VideoConversionService`.
//!
//! The optimizer only re-encodes eligible legacy codecs (principally H.264) to
//! HEVC, preserving streams/metadata/attachments according to the selected
//! preset. Every conversion runs with `verify_output = true` and
//! `keep_original = false`; the conversion engine verifies the temp file and
//! deletes the original only after a verified atomic swap.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use jmedia_db::settings_repo;
use jmedia_db::video_optimization_repo as repo;
use jmedia_db::video_optimization_repo::{
    MovieOptimizationStorageRow, SeriesOptimizationStorageRow, VideoOptimizationConfig,
    VideoOptimizationJob,
};
use jmedia_db::video_repo;
use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::video_conversion::{
    ConversionOptions, DEFAULT_MIN_SAVINGS_BYTES, DEFAULT_MIN_SAVINGS_PERCENT, JobStatus,
    VideoConversionService,
};

pub const PRESETS: &[&str] = &["balanced", "space_saver", "high_quality", "compatibility"];
pub const DEFAULT_PRESET: &str = "balanced";
pub const MIN_FILE_SIZE_BYTES: i64 = 50 * 1024 * 1024;
pub const AUTO_ENQUEUE_BATCH: i64 = 100;
pub const INVENTORY_LIST_LIMIT: i64 = 200;
pub const TICK_SECONDS: u64 = 15;

const ELIGIBLE_CODECS: &[&str] = &[
    "h264",
    "avc",
    "mpeg4",
    "mpeg2video",
    "wmv3",
    "vc1",
    "msmpeg4v3",
];

static TICK_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    Recommended,
    LowValue,
    NotEligible,
}

pub fn is_valid_preset(preset: &str) -> bool {
    PRESETS.contains(&preset.trim().to_lowercase().as_str())
}

pub fn preset_options(preset: &str) -> Result<ConversionOptions, String> {
    let preset = preset.trim().to_lowercase();
    let (codec, container, audio, crf, encoder_preset) = match preset.as_str() {
        "balanced" => ("hevc", "mkv", "copy", 22, "slow"),
        "space_saver" => ("hevc", "mkv", "copy", 26, "medium"),
        "high_quality" => ("hevc", "mkv", "copy", 20, "slow"),
        "compatibility" => ("h264", "mp4", "aac", 21, "medium"),
        other => return Err(format!("Unknown optimizer preset '{other}'")),
    };
    let mut options = ConversionOptions::defaults();
    options.target_codec = codec.to_string();
    options.target_container = container.to_string();
    options.target_audio_codec = audio.to_string();
    options.crf = crf;
    options.preset = Some(encoder_preset.to_string());
    options.max_height = 0;
    options.keep_original = false;
    options.verify_output = true;
    options.min_savings_percent = DEFAULT_MIN_SAVINGS_PERCENT;
    options.min_savings_bytes = DEFAULT_MIN_SAVINGS_BYTES;
    Ok(options)
}

pub fn presets_json() -> Value {
    json!([
        {
            "id": "balanced",
            "label": "Balanced — Preserve Quality",
            "description": "HEVC MKV, CRF 22 slow, copies all audio, subtitles and attachments; keeps resolution/FPS/HDR."
        },
        {
            "id": "space_saver",
            "label": "Space Saver",
            "description": "HEVC MKV, CRF 26 medium; smaller files, still copies all tracks."
        },
        {
            "id": "high_quality",
            "label": "High Quality",
            "description": "HEVC MKV, CRF 20 slow; closest to source quality, slower encode."
        },
        {
            "id": "compatibility",
            "label": "Compatibility (H.264/MP4)",
            "description": "H.264 MP4, CRF 21 medium with AAC audio for older players."
        }
    ])
}

pub fn effective_size(file_size: i64, size: i64) -> i64 {
    if file_size > 0 { file_size } else { size }
}

pub fn normalize_codec(codec: Option<&str>) -> String {
    codec.unwrap_or("").trim().to_lowercase()
}

pub fn is_eligible_codec(codec: Option<&str>) -> bool {
    let c = normalize_codec(codec);
    ELIGIBLE_CODECS.contains(&c.as_str())
}

pub fn estimated_savings_percent(codec: Option<&str>) -> i64 {
    let c = normalize_codec(codec);
    if c == "h264" || c == "avc" {
        30
    } else if ELIGIBLE_CODECS.contains(&c.as_str()) {
        25
    } else {
        0
    }
}

pub fn classify_video(video_codec: Option<&str>, file_size: i64, size: i64) -> Eligibility {
    let codec = normalize_codec(video_codec);
    if !ELIGIBLE_CODECS.contains(&codec.as_str()) {
        return Eligibility::NotEligible;
    }
    let bytes = effective_size(file_size, size);
    let pct = estimated_savings_percent(Some(&codec));
    if bytes < MIN_FILE_SIZE_BYTES
        || pct < DEFAULT_MIN_SAVINGS_PERCENT
        || bytes.saturating_mul(pct) / 100 < DEFAULT_MIN_SAVINGS_BYTES
    {
        return Eligibility::LowValue;
    }
    Eligibility::Recommended
}

pub(crate) fn config_json(config: &VideoOptimizationConfig) -> Value {
    json!({
        "enabled": config.enabled,
        "preset": config.preset,
        "minSavingsPercent": config.min_savings_percent,
        "updatedAt": config.updated_at,
    })
}

fn job_json(job: &VideoOptimizationJob) -> Value {
    json!({
        "id": job.id,
        "videoId": job.video_id,
        "seriesTitle": job.series_title,
        "title": job.title,
        "triggerSource": job.trigger_source,
        "preset": job.preset,
        "status": job.status,
        "conversionJobId": job.conversion_job_id,
        "sourceSize": job.source_size,
        "outputSize": job.output_size,
        "savedBytes": job.saved_bytes,
        "errorMessage": job.error_message,
        "createdAt": job.created_at,
        "startedAt": job.started_at,
        "finishedAt": job.finished_at,
        "updatedAt": job.updated_at,
    })
}

pub(crate) fn series_json(row: &SeriesOptimizationStorageRow) -> Value {
    json!({
        "seriesTitle": row.series_title,
        "episodeCount": row.episode_count,
        "totalBytes": row.total_bytes,
        "eligibleCount": row.eligible_count,
        "eligibleBytes": row.eligible_bytes,
        "estimatedSavingsBytes": row.estimated_savings_bytes,
    })
}

pub(crate) fn movie_json(row: &MovieOptimizationStorageRow) -> Value {
    json!({
        "id": row.id,
        "title": row.title,
        "releaseYear": row.release_year,
        "filename": row.filename,
        "videoCodec": row.video_codec,
        "container": row.container,
        "resolution": row.resolution,
        "duration": row.duration,
        "bitrate": row.bitrate,
        "sizeBytes": row.size_bytes,
        "eligible": row.eligible,
        "estimatedSavingsBytes": row.estimated_savings_bytes,
        "jobStatus": row.job_status,
    })
}

async fn library_path(state: &AppState) -> Option<PathBuf> {
    settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    .ok()
    .and_then(|s| s.video_library_path)
    .filter(|p| !p.trim().is_empty())
    .map(PathBuf::from)
}

fn resolve_media_path(library: Option<&Path>, raw: &str) -> PathBuf {
    let raw = PathBuf::from(raw);
    if raw.is_absolute() {
        raw
    } else if let Some(lib) = library {
        lib.join(raw)
    } else {
        raw
    }
}

async fn resolve_existing_media_path(
    _state: &AppState,
    library: Option<&Path>,
    raw: &str,
) -> Result<(PathBuf, i64), String> {
    if raw.trim().is_empty() {
        return Err("Video has no file path".to_string());
    }
    let path = resolve_media_path(library, raw);
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| format!("File not accessible at {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Path is not a file: {}", path.display()));
    }
    let size = meta.len() as i64;
    if size <= 0 {
        return Err(format!("File is empty: {}", path.display()));
    }
    Ok((path, size))
}

/// Repair stale zero `size`/`file_size` values for inventory refresh using
/// asynchronous metadata checks. Returns number of repaired rows.
pub async fn repair_zero_sizes(state: &AppState) -> usize {
    let rows = match repo::list_zero_size_videos(&state.video_db, 200).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!("Optimizer zero-size repair query failed: {}", e);
            return 0;
        }
    };
    if rows.is_empty() {
        return 0;
    }
    let library = library_path(state).await;
    let mut repaired = 0usize;
    for (video_id, raw_path) in rows {
        let path = resolve_media_path(library.as_deref(), &raw_path);
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                match repo::update_video_file_size(&state.video_db, video_id, meta.len() as i64)
                    .await
                {
                    Ok(_) => repaired += 1,
                    Err(e) => warn!(
                        "Optimizer could not repair stored file size for video {}: {}",
                        video_id, e
                    ),
                }
            }
            Ok(_) => debug!(
                "Optimizer zero-size repair skipped video {} (not a non-empty file): {}",
                video_id,
                path.display()
            ),
            Err(e) => debug!(
                "Optimizer zero-size repair skipped video {} ({}): {}",
                video_id,
                path.display(),
                e
            ),
        }
    }
    if repaired > 0 {
        info!("Optimizer repaired stored size for {} video(s)", repaired);
    }
    repaired
}

pub async fn build_status_json(state: &AppState, repair: bool) -> Result<Value, sqlx::Error> {
    if repair {
        let repaired = repair_zero_sizes(state).await;
        debug!(
            "Optimizer inventory refresh repaired {} size row(s)",
            repaired
        );
    }
    let pool = &state.video_db;
    let config = repo::get_config(pool).await?;
    let summary = repo::summary(pool, MIN_FILE_SIZE_BYTES, DEFAULT_MIN_SAVINGS_BYTES).await?;
    let queue = repo::counts(pool).await?;
    let saved_bytes = repo::aggregate_saved_bytes(pool).await?;
    let current = repo::find_current_job(pool).await?;
    let active_job = current.map(|job| {
        let mut value = job_json(&job);
        if let Some(conv_id) = job.conversion_job_id.as_deref()
            && let Some(conv) = state.video_conversion.get_job_status(conv_id)
        {
            let snap = conv.snapshot();
            value["progressPercent"] = json!(snap.progress_percent);
            value["message"] = json!(snap.message);
            value["conversionStatus"] = json!(snap.status.name());
            value["conversionError"] = json!(snap.error_message.unwrap_or_default());
        }
        value
    });
    let series = repo::list_series_storage(
        pool,
        MIN_FILE_SIZE_BYTES,
        DEFAULT_MIN_SAVINGS_BYTES,
        "",
        INVENTORY_LIST_LIMIT,
    )
    .await?;
    let movies = repo::list_movies_storage(
        pool,
        MIN_FILE_SIZE_BYTES,
        DEFAULT_MIN_SAVINGS_BYTES,
        "",
        INVENTORY_LIST_LIMIT,
    )
    .await?;
    let recent_jobs = repo::list_recent_jobs(pool, 25).await?;
    let recent_failures = repo::list_recent_failures(pool, 10).await?;
    let summary_value = json!({
        "totalVideos": summary.total_videos,
        "totalBytes": summary.total_bytes,
        "eligibleVideos": summary.eligible_videos,
        "eligibleBytes": summary.eligible_bytes,
        "estimatedSavingsBytes": summary.estimated_savings_bytes,
        "alreadyEfficientVideos": summary.already_efficient_videos,
        "alreadyEfficientBytes": summary.already_efficient_bytes,
        "savedBytes": saved_bytes,
    });
    Ok(json!({
        "config": config_json(&config),
        "presets": presets_json(),
        "summary": summary_value,
        "queue": {
            "queued": queue.queued,
            "autoQueued": queue.auto_queued,
            "manualQueued": queue.manual_queued,
            "running": queue.running,
            "verifying": queue.verifying,
            "completed": queue.completed,
            "failed": queue.failed,
            "skipped": queue.skipped,
        },
        "activeJob": active_job,
        "series": series.iter().map(series_json).collect::<Vec<_>>(),
        "movies": movies.iter().map(movie_json).collect::<Vec<_>>(),
        "recentJobs": recent_jobs.iter().map(job_json).collect::<Vec<_>>(),
        "recentFailures": recent_failures.iter().map(job_json).collect::<Vec<_>>(),
    }))
}

pub struct EnqueueSummary {
    pub queued: usize,
    pub already_active: usize,
    pub skipped: usize,
    pub skipped_reasons: Vec<String>,
}

impl EnqueueSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "queued": self.queued,
            "alreadyActive": self.already_active,
            "skipped": self.skipped,
            "skippedReasons": self.skipped_reasons,
        })
    }
}

/// Manually enqueue selected video IDs and/or all episodes of selected series.
/// Manual selection overrides the automatic "recommended" threshold, but still
/// rejects already-efficient/image/unknown codecs, missing files and active
/// streams.
pub async fn enqueue_manual(
    state: &AppState,
    video_ids: &[i64],
    series_titles: &[String],
    preset_override: Option<&str>,
) -> Result<EnqueueSummary, String> {
    let config = repo::get_config(&state.video_db)
        .await
        .map_err(|e| e.to_string())?;
    let preset = match preset_override {
        Some(p) if !p.trim().is_empty() => {
            if !is_valid_preset(p) {
                return Err(format!("Unknown optimizer preset '{p}'"));
            }
            p.trim().to_lowercase()
        }
        _ => {
            if is_valid_preset(&config.preset) {
                config.preset.clone()
            } else {
                DEFAULT_PRESET.to_string()
            }
        }
    };
    let _ = preset_options(&preset)?;
    let library = library_path(state).await;

    let mut ids: Vec<i64> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for id in video_ids {
        if seen.insert(*id) {
            ids.push(*id);
        }
    }
    let mut summary = EnqueueSummary {
        queued: 0,
        already_active: 0,
        skipped: 0,
        skipped_reasons: Vec::new(),
    };
    for title in series_titles {
        if title.trim().is_empty() {
            continue;
        }
        match video_repo::list_videos_by_series_title(&state.video_db, title).await {
            Ok(rows) => {
                for row in rows {
                    if seen.insert(row.id) {
                        ids.push(row.id);
                    }
                }
            }
            Err(e) => {
                warn!("Optimizer could not load series '{}': {}", title, e);
                summary.skipped += 1;
                summary
                    .skipped_reasons
                    .push(format!("Could not load series '{title}'"));
            }
        }
    }
    if ids.is_empty() {
        return Err("No videos or series selected".to_string());
    }

    for id in ids {
        let video = match video_repo::find_video(&state.video_db, id).await {
            Ok(Some(v)) => v,
            Ok(None) => {
                summary.skipped += 1;
                summary
                    .skipped_reasons
                    .push(format!("Video {id} not found"));
                continue;
            }
            Err(e) => {
                warn!("Optimizer lookup failed for video {}: {}", id, e);
                summary.skipped += 1;
                summary
                    .skipped_reasons
                    .push(format!("Video {id} lookup failed"));
                continue;
            }
        };
        if !video.is_active {
            summary.skipped += 1;
            summary
                .skipped_reasons
                .push(format!("Video {id} is inactive"));
            continue;
        }
        let codec = normalize_codec(video.video_codec.as_deref());
        if !is_eligible_codec(Some(&codec)) {
            summary.skipped += 1;
            summary.skipped_reasons.push(format!(
                "Video {id} codec '{}' is not eligible",
                if codec.is_empty() { "unknown" } else { &codec }
            ));
            continue;
        }
        if state.video_conversion.has_active_transcodes_for_video(id) {
            summary.skipped += 1;
            summary
                .skipped_reasons
                .push(format!("Video {id} is currently streaming/transcoding"));
            continue;
        }
        let Some(raw_path) = video.path.as_deref() else {
            summary.skipped += 1;
            summary
                .skipped_reasons
                .push(format!("Video {id} has no path"));
            continue;
        };
        let (abs_path, file_size) =
            match resolve_existing_media_path(state, library.as_deref(), raw_path).await {
                Ok(v) => v,
                Err(e) => {
                    debug!("Optimizer skipped video {}: {}", id, e);
                    summary.skipped += 1;
                    summary.skipped_reasons.push(format!("Video {id}: {e}"));
                    continue;
                }
            };
        let source_size = effective_size(video.file_size, video.size).max(file_size);
        let source_path = std::path::absolute(&abs_path)
            .unwrap_or(abs_path)
            .to_string_lossy()
            .to_string();
        match repo::enqueue_job(
            &state.video_db,
            id,
            video.series_title.as_deref(),
            video.title.as_deref(),
            repo::TRIGGER_MANUAL,
            &preset,
            Some(&source_path),
            source_size,
            None,
        )
        .await
        {
            Ok(Some(job)) => {
                summary.queued += 1;
                info!(
                    "Optimizer queued manual job {} for video {} (preset={})",
                    job.id, id, preset
                );
            }
            Ok(None) => {
                summary.already_active += 1;
            }
            Err(e) => {
                error!("Optimizer could not enqueue video {}: {}", id, e);
                summary.skipped += 1;
                summary
                    .skipped_reasons
                    .push(format!("Video {id} could not be queued"));
            }
        }
    }
    if summary.queued > 0 {
        kick(state.clone());
    }
    Ok(summary)
}

async fn enqueue_auto_candidates(
    state: &AppState,
    config: &VideoOptimizationConfig,
) -> Result<usize, String> {
    let candidates =
        repo::list_auto_candidate_videos(&state.video_db, MIN_FILE_SIZE_BYTES, AUTO_ENQUEUE_BATCH)
            .await
            .map_err(|e| e.to_string())?;
    let library = library_path(state).await;
    let preset = if is_valid_preset(&config.preset) {
        config.preset.clone()
    } else {
        DEFAULT_PRESET.to_string()
    };
    let mut enqueued = 0usize;
    for row in candidates {
        if classify_video(row.video_codec.as_deref(), row.file_size, row.size)
            != Eligibility::Recommended
        {
            continue;
        }
        if state
            .video_conversion
            .has_active_transcodes_for_video(row.id)
        {
            continue;
        }
        let Some(raw_path) = row.path.as_deref() else {
            continue;
        };
        let (abs_path, file_size) =
            match resolve_existing_media_path(state, library.as_deref(), raw_path).await {
                Ok(v) => v,
                Err(e) => {
                    debug!("Optimizer skipped auto candidate {}: {}", row.id, e);
                    continue;
                }
            };
        let source_size = effective_size(row.file_size, row.size).max(file_size);
        let source_path = std::path::absolute(&abs_path)
            .unwrap_or(abs_path)
            .to_string_lossy()
            .to_string();
        match repo::enqueue_job(
            &state.video_db,
            row.id,
            row.series_title.as_deref(),
            row.title.as_deref(),
            repo::TRIGGER_AUTO,
            &preset,
            Some(&source_path),
            source_size,
            None,
        )
        .await
        {
            Ok(Some(job)) => {
                enqueued += 1;
                debug!(
                    "Optimizer auto-enqueued job {} for video {}",
                    job.id, row.id
                );
            }
            Ok(None) => {}
            Err(e) => warn!("Optimizer could not auto-enqueue video {}: {}", row.id, e),
        }
    }
    Ok(enqueued)
}

fn matches_target_codec(options: &ConversionOptions, video_codec: Option<&str>) -> bool {
    let actual = normalize_codec(video_codec);
    let target = options.target_codec.to_lowercase();
    if target.starts_with("hevc") {
        actual == "hevc" || actual == "h265"
    } else if target.starts_with("av1") {
        actual == "av1"
    } else {
        actual == "h264" || actual == "avc"
    }
}

async fn reconcile_active_job(
    state: &AppState,
    job: VideoOptimizationJob,
    pool: &sqlx::SqlitePool,
) -> Result<(), String> {
    let Some(conv_id) = job.conversion_job_id.as_deref() else {
        warn!(
            "Optimizer job {} is {} without conversion job id; marking failed",
            job.id, job.status
        );
        repo::mark_job_failed(pool, job.id, "Conversion job id missing", None)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    };
    let Some(conv) = state.video_conversion.get_job_status(conv_id) else {
        warn!(
            "Optimizer job {} references missing conversion job {}; marking failed",
            job.id, conv_id
        );
        repo::mark_job_failed(pool, job.id, "Conversion job state missing", None)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    };
    let snap = conv.snapshot();
    match snap.status {
        JobStatus::Queued | JobStatus::Running => {
            if snap.status == JobStatus::Running
                && snap.progress_percent >= 95
                && job.status != repo::JOB_STATUS_VERIFYING
            {
                repo::mark_job_verifying(pool, job.id, None)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            debug!(
                "Optimizer job {} for video {} still running: {}% {}",
                job.id, job.video_id, snap.progress_percent, snap.message
            );
        }
        JobStatus::Failed => {
            let reason = snap
                .error_message
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| snap.message.clone());
            let lower = reason.to_lowercase();
            if lower.contains("cancel") {
                warn!(
                    "Optimizer job {} for video {} cancelled by user",
                    job.id, job.video_id
                );
                repo::mark_job_skipped(pool, job.id, "Cancelled by user", None)
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                error!(
                    "Optimizer job {} failed for video {}: {}",
                    job.id, job.video_id, reason
                );
                repo::mark_job_failed(pool, job.id, &reason, None)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        JobStatus::Completed => {
            let options = match preset_options(&job.preset) {
                Ok(opts) => opts,
                Err(e) => {
                    error!(
                        "Optimizer job {} has invalid stored preset '{}': {}",
                        job.id, job.preset, e
                    );
                    repo::mark_job_failed(pool, job.id, &e, None)
                        .await
                        .map_err(|e| e.to_string())?;
                    return Ok(());
                }
            };
            let video = match video_repo::find_video(pool, job.video_id).await {
                Ok(Some(v)) => v,
                Ok(None) => {
                    warn!(
                        "Optimizer job {} completed but video {} disappeared",
                        job.id, job.video_id
                    );
                    repo::mark_job_failed(pool, job.id, "Video no longer exists", None)
                        .await
                        .map_err(|e| e.to_string())?;
                    return Ok(());
                }
                Err(e) => return Err(e.to_string()),
            };
            let current_size = effective_size(video.file_size, video.size);
            let codec_ok = matches_target_codec(&options, video.video_codec.as_deref());
            let swapped = codec_ok
                && (job.source_size <= 0 || (current_size > 0 && current_size < job.source_size));
            if !swapped {
                debug!(
                    "Optimizer job {} conversion finished but final file swap is still pending (streaming); waiting",
                    job.id
                );
                return Ok(());
            }
            let output_size = current_size;
            let completed = repo::mark_job_completed(pool, job.id, output_size, None)
                .await
                .map_err(|e| e.to_string())?;
            if let Some(done) = completed {
                info!(
                    "Optimizer job {} completed for video {}: {} -> {} bytes (saved {} bytes, preset={})",
                    done.id,
                    done.video_id,
                    done.source_size,
                    done.output_size,
                    done.saved_bytes,
                    done.preset
                );
            }
        }
    }
    Ok(())
}

async fn start_claimed_job(
    state: &AppState,
    job: VideoOptimizationJob,
    config: &VideoOptimizationConfig,
    pool: &sqlx::SqlitePool,
) -> Result<(), String> {
    if state
        .video_conversion
        .has_active_transcodes_for_video(job.video_id)
    {
        debug!(
            "Optimizer job {} for video {} deferred: video is streaming/transcoding",
            job.id, job.video_id
        );
        repo::requeue_job(pool, job.id)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let video = match video_repo::find_video(pool, job.video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            warn!(
                "Optimizer job {} skipped: video {} no longer exists",
                job.id, job.video_id
            );
            repo::mark_job_skipped(pool, job.id, "Video no longer exists", None)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    };
    if !video.is_active {
        repo::mark_job_skipped(pool, job.id, "Video is inactive", None)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if !is_eligible_codec(video.video_codec.as_deref()) {
        repo::mark_job_skipped(pool, job.id, "Video codec is not eligible", None)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut options = match preset_options(&job.preset) {
        Ok(opts) => opts,
        Err(e) => {
            error!(
                "Optimizer job {} has invalid preset '{}': {}",
                job.id, job.preset, e
            );
            repo::mark_job_failed(pool, job.id, &e, None)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
    };
    options.min_savings_percent = config.min_savings_percent.max(0);
    let (input_path, output_path, temp_output) =
        match VideoConversionService::plan_conversion_paths(state, &video, &options).await {
            Ok(paths) => paths,
            Err(e) => {
                warn!(
                    "Optimizer job {} could not plan paths for video {}: {}",
                    job.id, job.video_id, e
                );
                repo::mark_job_failed(pool, job.id, &e, None)
                    .await
                    .map_err(|err| err.to_string())?;
                return Ok(());
            }
        };
    let source_size = tokio::fs::metadata(&input_path)
        .await
        .map(|m| m.len() as i64)
        .unwrap_or(job.source_size);
    let source_path = std::path::absolute(&input_path)
        .unwrap_or(input_path.clone())
        .to_string_lossy()
        .to_string();
    let output_path_str = std::path::absolute(&output_path)
        .unwrap_or(output_path.clone())
        .to_string_lossy()
        .to_string();
    let temp_path_str = std::path::absolute(&temp_output)
        .unwrap_or(temp_output.clone())
        .to_string_lossy()
        .to_string();
    let Some(conv_job) = state
        .video_conversion
        .start_conversion(state, job.video_id, options)
        .await
    else {
        warn!(
            "Optimizer job {} could not start conversion for video {}",
            job.id, job.video_id
        );
        repo::mark_job_failed(pool, job.id, "Could not start conversion job", None)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    };
    let conv_id = conv_job.job_id.clone();
    repo::mark_job_running(
        pool,
        job.id,
        &conv_id,
        Some(&source_path),
        Some(&output_path_str),
        Some(&temp_path_str),
        source_size,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    info!(
        "Optimizer started job {} for video {} (preset={}, conversionJobId={})",
        job.id, job.video_id, job.preset, conv_id
    );
    Ok(())
}

pub async fn tick(state: &AppState) -> Result<(), String> {
    let _guard = TICK_LOCK.lock().await;
    let pool = &state.video_db;
    let config = repo::get_config(pool).await.map_err(|e| e.to_string())?;
    if let Some(job) = repo::find_current_job(pool)
        .await
        .map_err(|e| e.to_string())?
    {
        return reconcile_active_job(state, job, pool).await;
    }
    let mut claimed = repo::claim_next_queued(pool, Some(repo::TRIGGER_MANUAL), None)
        .await
        .map_err(|e| e.to_string())?;
    if claimed.is_none() && config.enabled {
        let enqueued = enqueue_auto_candidates(state, &config).await?;
        if enqueued > 0 {
            info!("Optimizer auto-enqueued {} candidate(s)", enqueued);
        }
        claimed = repo::claim_next_queued(pool, Some(repo::TRIGGER_AUTO), None)
            .await
            .map_err(|e| e.to_string())?;
    }
    if let Some(job) = claimed {
        start_claimed_job(state, job, &config, pool).await?;
    }
    Ok(())
}

/// Recover optimizer jobs interrupted by a server restart: restore/clean
/// rollback and temp files, then mark the job failed with the original intact.
pub async fn recover_on_startup(state: &AppState) -> Result<(), String> {
    let pool = &state.video_db;
    let interrupted = repo::list_interrupted_jobs(pool)
        .await
        .map_err(|e| e.to_string())?;
    for job in interrupted {
        recover_interrupted_files(&job).await;
        if let Err(e) =
            repo::mark_job_failed(pool, job.id, "Interrupted by server restart", None).await
        {
            error!(
                "Optimizer could not mark interrupted job {} failed: {}",
                job.id, e
            );
        } else {
            warn!(
                "Optimizer recovered interrupted job {} for video {}",
                job.id, job.video_id
            );
        }
    }
    Ok(())
}

async fn recover_interrupted_files(job: &VideoOptimizationJob) {
    let Some(source) = job
        .source_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    let rollback = VideoConversionService::rollback_path_for(&source, job.video_id);
    if tokio::fs::metadata(&rollback).await.is_ok() {
        if tokio::fs::metadata(&source).await.is_err() {
            if let Some(output) = job
                .output_path
                .as_deref()
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from)
                && output != source
            {
                match tokio::fs::remove_file(&output).await {
                    Ok(()) => warn!(
                        "Optimizer recovery removed uncommitted output {}",
                        output.display()
                    ),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => error!(
                        "Optimizer recovery could not remove uncommitted output {}: {}",
                        output.display(),
                        e
                    ),
                }
            }
            match tokio::fs::rename(&rollback, &source).await {
                Ok(()) => warn!(
                    "Optimizer recovery restored original {} from rollback {}",
                    source.display(),
                    rollback.display()
                ),
                Err(e) => error!(
                    "Optimizer recovery could not restore original {} from {}: {}",
                    source.display(),
                    rollback.display(),
                    e
                ),
            }
        } else {
            match tokio::fs::remove_file(&rollback).await {
                Ok(()) => info!(
                    "Optimizer recovery removed leftover rollback {}",
                    rollback.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(
                    "Optimizer recovery could not remove leftover rollback {}: {}",
                    rollback.display(),
                    e
                ),
            }
        }
    }
    if let Some(temp) = job
        .temp_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
    {
        match tokio::fs::remove_file(&temp).await {
            Ok(()) => info!(
                "Optimizer recovery removed leftover temp output {}",
                temp.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                "Optimizer recovery could not remove leftover temp output {}: {}",
                temp.display(),
                e
            ),
        }
    }
}

pub async fn cancel_active(state: &AppState, clear_queued: bool) -> Result<Value, String> {
    let pool = &state.video_db;
    let mut cancelled_current = false;
    if let Some(job) = repo::find_current_job(pool)
        .await
        .map_err(|e| e.to_string())?
    {
        if let Some(conv_id) = job.conversion_job_id.as_deref() {
            if state.video_conversion.cancel_job(conv_id) {
                info!(
                    "Optimizer cancellation requested for job {} conversion {}",
                    job.id, conv_id
                );
                cancelled_current = true;
            } else {
                warn!(
                    "Optimizer job {} conversion {} was not found; marking skipped",
                    job.id, conv_id
                );
                repo::mark_job_skipped(pool, job.id, "Cancelled by user", None)
                    .await
                    .map_err(|e| e.to_string())?;
                cancelled_current = true;
            }
        } else {
            repo::mark_job_skipped(pool, job.id, "Cancelled by user", None)
                .await
                .map_err(|e| e.to_string())?;
            cancelled_current = true;
        }
    }
    let queued_cancelled = if clear_queued {
        repo::cancel_queued_jobs(pool, "Cancelled before start")
            .await
            .map_err(|e| e.to_string())?
    } else {
        0
    };
    if queued_cancelled > 0 {
        info!(
            "Optimizer marked {} queued job(s) as skipped",
            queued_cancelled
        );
    }
    Ok(json!({
        "cancelledCurrent": cancelled_current,
        "cancelledQueued": queued_cancelled,
    }))
}

pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = recover_on_startup(&state).await {
            error!("Optimizer startup recovery failed: {}", e);
        }
        let mut ticker = tokio::time::interval(Duration::from_secs(TICK_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Err(e) = tick(&state).await {
                error!("Optimizer tick failed: {}", e);
            }
        }
    })
}

/// Wake the optimizer immediately after config/enqueue/scan events.
pub fn kick(state: AppState) {
    tokio::spawn(async move {
        if let Err(e) = tick(&state).await {
            error!("Optimizer kick failed: {}", e);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_map_to_expected_conversion_options() {
        let balanced = preset_options("balanced").expect("balanced");
        assert_eq!(balanced.target_codec, "hevc");
        assert_eq!(balanced.target_container, "mkv");
        assert_eq!(balanced.target_audio_codec, "copy");
        assert_eq!(balanced.crf, 22);
        assert_eq!(balanced.preset.as_deref(), Some("slow"));
        assert!(!balanced.keep_original);
        assert!(balanced.verify_output);
        assert!(balanced.min_savings_percent >= 5);
        assert!(balanced.min_savings_bytes >= 25 * 1024 * 1024);

        let saver = preset_options("space_saver").expect("saver");
        assert_eq!(saver.crf, 26);
        assert_eq!(saver.preset.as_deref(), Some("medium"));
        let high = preset_options("high_quality").expect("high");
        assert_eq!(high.crf, 20);
        let compat = preset_options("compatibility").expect("compat");
        assert_eq!(compat.target_codec, "h264");
        assert_eq!(compat.target_container, "mp4");
        assert_eq!(compat.target_audio_codec, "aac");
        assert!(preset_options("nope").is_err());
        assert!(is_valid_preset("Balanced"));
        assert!(!is_valid_preset("nope"));
    }

    #[test]
    fn eligibility_and_savings_estimation() {
        assert_eq!(
            classify_video(Some("h264"), 1_000_000_000, 0),
            Eligibility::Recommended
        );
        assert_eq!(
            classify_video(Some("h264"), 80_000_000, 0),
            Eligibility::LowValue
        );
        assert_eq!(
            classify_video(Some("hevc"), 1_000_000_000, 0),
            Eligibility::NotEligible
        );
        assert_eq!(
            classify_video(Some("mjpeg"), 1_000_000_000, 0),
            Eligibility::NotEligible
        );
        assert_eq!(
            classify_video(Some("h265"), 1_000_000_000, 0),
            Eligibility::NotEligible
        );
        assert_eq!(
            classify_video(None, 1_000_000_000, 0),
            Eligibility::NotEligible
        );
        assert_eq!(estimated_savings_percent(Some("h264")), 30);
        assert_eq!(estimated_savings_percent(Some("mpeg4")), 25);
        assert_eq!(estimated_savings_percent(Some("hevc")), 0);
    }

    #[test]
    fn target_codec_matching_handles_aliases() {
        let hevc = preset_options("balanced").unwrap();
        assert!(matches_target_codec(&hevc, Some("hevc")));
        assert!(matches_target_codec(&hevc, Some("h265")));
        assert!(!matches_target_codec(&hevc, Some("h264")));
        let compat = preset_options("compatibility").unwrap();
        assert!(matches_target_codec(&compat, Some("h264")));
        assert!(matches_target_codec(&compat, Some("avc")));
        assert!(!matches_target_codec(&compat, Some("hevc")));
    }
}
