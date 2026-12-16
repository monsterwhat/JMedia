//! Audio beat/BPM analysis service and background analysis worker
//! (port of `Services/AudioAnalysisService.java` + `Services/AnalysisWorker.java`).
//!
//! Java used TarsosDSP (FFT chroma features, ComplexOnsetDetector + BeatRoot beat
//! tracking) over an ffmpeg PCM pipe. The Rust port keeps the same pipeline and
//! database contract: ffmpeg decodes the file to 44.1 kHz mono s16le PCM, then a
//! pure-Rust radix-2 FFT / spectral-flux onset detector and beat-grid tracker
//! produce beat times, BPM, chroma features, the similarity graph, beat metadata
//! and whole-file RMS loudness. JSON columns use the Java `GzipJsonConverter`
//! BLOB encoding so sync exchange stays compatible.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jmedia_db::music_repo;
use jmedia_db::settings_repo;
use rand::Rng;
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::sync_exchange::{gzip_convert_decode, gzip_convert_encode};

pub const BEATS_PER_BAR: usize = 4;
/// Loudness target for the per-track gain offset (RMS, dBFS).
const TARGET_RMS_DB: f64 = -16.0;
const STARTUP_QUEUE_LIMIT: usize = 50;
const ANALYSIS_WINDOW_SECONDS: f64 = 360.0;
const TRANSCODE_SLOT_WAIT_MINUTES: u64 = 15;
const BACKGROUND_PERMITS: usize = 2;
const ACQUIRE_BACKGROUND_TIMEOUT_SECONDS: u64 = 120;
const SAMPLE_RATE: u32 = 44_100;
const BUFFER_SIZE: usize = 1024;
const DEFAULT_ANALYSIS_TIMEOUT_SECS: u64 = 3600;

// AnalysisWorker constants (Services/AnalysisWorker.java).
const DEFAULT_BATCH_SIZE: usize = 2;
const MIN_BATCH_SIZE: usize = 1;
const MAX_BATCH_SIZE: usize = 10;
const FAILED_RETRY_AFTER_MS: i64 = 300_000; // 5 minutes
const STUCK_PROCESSING_MS: i64 = 1_800_000; // 30 minutes
const TICK_HANG_TIMEOUT_MS: i64 = 600_000; // 10 minutes
const MAX_DEFER_MS: i64 = 120_000; // 2 minutes
const DEFAULT_STARTUP_DEFER_SECONDS: u64 = 60;
const DEFAULT_WORKER_TICK_SECS: u64 = 10;

const MIN_ONSET_FLUX: f64 = 1e-3;
const FLUX_HISTORY_FRAMES: usize = 43; // ~1 s at 1024/44100
const MIN_ONSET_GAP_SECONDS: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisStatus {
    Pending,
    Processing,
    Completed,
    Failed,
}

impl AnalysisStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Processing => "PROCESSING",
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "PENDING" => Some(Self::Pending),
            "PROCESSING" => Some(Self::Processing),
            "COMPLETED" => Some(Self::Completed),
            "FAILED" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Lightweight `SongAnalysis` view used by callers / logs.
#[derive(Debug, Clone)]
pub struct SongAnalysis {
    pub id: i64,
    pub song_id: i64,
    pub status: AnalysisStatus,
    pub beat_count: Option<i64>,
    pub average_bpm: Option<f64>,
    pub error_message: Option<String>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn encode_json_blob(text: &str) -> Option<Vec<u8>> {
    gzip_convert_encode(Some(text))
}

/// `Utils/PoolSizeResolver.resolve`: tri-state `-1 = off`, `0 = auto`, `N = manual`.
pub fn resolve_tri_state(configured: Option<i64>, auto_size: usize) -> usize {
    match configured {
        None | Some(0) => auto_size,
        Some(n) if n < 0 => 0,
        Some(n) => n as usize,
    }
}

/// `PoolSizeResolver.autoAudioAnalysisThreads`: gated by JVM heap then cores.
pub fn auto_audio_analysis_threads(cores: u64, heap_gb: u64) -> usize {
    let mut threads = 1usize;
    if heap_gb >= 4 && cores >= 8 {
        threads = 2;
    }
    if heap_gb >= 8 && cores >= 16 {
        threads = 3;
    }
    threads.min(4)
}

async fn detect_heap_gb() -> u64 {
    if let Ok(raw) = std::env::var("JMEDIA_AUDIO_ANALYSIS_HEAP_GB") {
        match raw.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && v >= 0.0 => return v as u64,
            _ => debug!(
                "JMEDIA_AUDIO_ANALYSIS_HEAP_GB is not a valid non-negative number: '{}'",
                raw
            ),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match tokio::fs::read_to_string("/proc/meminfo").await {
            Ok(text) => {
                if let Some(kb) = text.lines().find_map(|line| {
                    line.strip_prefix("MemTotal:")
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|n| n.parse::<u64>().ok())
                }) {
                    // JVM default max heap is roughly 1/4 of physical RAM.
                    return (kb / 1024 / 1024 / 4).max(1);
                }
                debug!("Could not parse MemTotal from /proc/meminfo; using default heap estimate");
            }
            Err(e) => debug!("Could not read /proc/meminfo for heap estimate: {}", e),
        }
    }
    // Non-Linux fallback estimate (matches a typical 16 GB machine's JVM max heap).
    4
}

pub async fn auto_audio_analysis_threads_runtime() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1);
    let heap_gb = detect_heap_gb().await;
    auto_audio_analysis_threads(cores, heap_gb)
}

fn startup_defer_secs() -> u64 {
    for key in [
        "JMEDIA_AUDIO_ANALYSIS_DEFER_SECS",
        "JMEDIA_STARTUP_DEFER_SECONDS",
    ] {
        if let Ok(raw) = std::env::var(key) {
            match raw.trim().parse::<i64>() {
                Ok(v) => return v.max(0) as u64,
                Err(_) => debug!("Ignoring invalid {} value '{}'", key, raw),
            }
        }
    }
    DEFAULT_STARTUP_DEFER_SECONDS
}

fn analysis_worker_tick_secs() -> u64 {
    if let Ok(raw) = std::env::var("JMEDIA_ANALYSIS_WORKER_TICK_SECS") {
        match raw.trim().parse::<u64>() {
            Ok(v) if v >= 1 => return v,
            _ => debug!(
                "Ignoring invalid JMEDIA_ANALYSIS_WORKER_TICK_SECS value '{}'",
                raw
            ),
        }
    }
    DEFAULT_WORKER_TICK_SECS
}

fn analysis_timeout_secs() -> u64 {
    if let Ok(raw) = std::env::var("JMEDIA_AUDIO_ANALYSIS_TIMEOUT_SECS") {
        match raw.trim().parse::<u64>() {
            Ok(v) if v >= 1 => return v,
            _ => debug!(
                "Ignoring invalid JMEDIA_AUDIO_ANALYSIS_TIMEOUT_SECS value '{}'",
                raw
            ),
        }
    }
    DEFAULT_ANALYSIS_TIMEOUT_SECS
}

fn resolve_pool_lock(
    lock: &Mutex<Option<Arc<Semaphore>>>,
) -> std::sync::MutexGuard<'_, Option<Arc<Semaphore>>> {
    match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("AudioAnalysisService: analysis pool lock poisoned; recovering");
            poisoned.into_inner()
        }
    }
}

pub struct AudioAnalysisService {
    pool: Mutex<Option<Arc<Semaphore>>>,
    transcode_slot: Arc<Semaphore>,
    background_permits: Arc<Semaphore>,
    tick_started_at: AtomicI64,
    defer_started_at: AtomicI64,
    startup_started: AtomicBool,
    worker_shutdown: Mutex<Option<CancellationToken>>,
    worker_handles: Mutex<Vec<JoinHandle<()>>>,
}

/// Pool-only `AudioAnalysisService.isAnalyzed`: callable from the music
/// playback actor without an `AppState` reference.
pub async fn is_song_analyzed(pool: &SqlitePool, song_id: i64) -> Result<bool, sqlx::Error> {
    let row = sqlx::query_as::<
        _,
        (
            String,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<f64>,
            Option<i64>,
        ),
    >(
        "SELECT status, beat_times_json, similar_beats_json, average_bpm, beat_count \
         FROM song_analysis WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(pool)
    .await?;
    let Some((status, beat_times, similar, average_bpm, beat_count)) = row else {
        return Ok(false);
    };
    Ok(is_analysis_ready(
        &status,
        beat_times.as_ref(),
        similar.as_ref(),
        average_bpm,
        beat_count,
    ))
}

/// Pool-only `AudioAnalysisService.queueAnalysis`: mark PENDING unless COMPLETED.
pub async fn queue_song_analysis(pool: &SqlitePool, song_id: i64) -> Result<(), String> {
    let existing = sqlx::query_as::<_, (i64, String)>(
        "SELECT id, status FROM song_analysis WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    if let Some((id, status)) = existing {
        if status.as_str() == AnalysisStatus::Completed.as_str() {
            return Ok(());
        }
        sqlx::query("UPDATE song_analysis SET status = 'PENDING' WHERE id = ?1")
            .bind(id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    } else {
        sqlx::query("INSERT INTO song_analysis (song_id, status) VALUES (?1, 'PENDING')")
            .bind(song_id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Pool-only `AudioAnalysisService.ensureUpcomingSongsAnalyzed`: queue at most
/// 3 unanalyzed songs inside `lookahead` entries (DJ transition lookahead).
pub async fn ensure_upcoming_songs_analyzed_pool(
    pool: &SqlitePool,
    song_ids: &[i64],
    lookahead: i32,
) -> Result<(), String> {
    if song_ids.is_empty() || lookahead <= 0 {
        return Ok(());
    }
    let limit = (lookahead as usize).min(song_ids.len());
    let mut count = 0usize;
    for &song_id in song_ids.iter().take(limit) {
        if count >= 3 {
            break;
        }
        let analyzed = is_song_analyzed(pool, song_id)
            .await
            .map_err(|e| e.to_string())?;
        if !analyzed
            && let Some(song) = music_repo::find_song(pool, song_id)
                .await
                .map_err(|e| e.to_string())?
        {
            queue_song_analysis(pool, song_id).await?;
            count += 1;
            info!(
                "Queued analysis for upcoming song: {} (id={})",
                song.title.as_deref().unwrap_or("null"),
                song_id
            );
        }
    }
    if count > 0 {
        info!(
            "Queued analysis for {} upcoming songs to support DJ Mode transitions",
            count
        );
    }
    Ok(())
}

impl AudioAnalysisService {
    pub fn new() -> Self {
        Self {
            pool: Mutex::new(None),
            transcode_slot: Arc::new(Semaphore::new(1)),
            background_permits: Arc::new(Semaphore::new(BACKGROUND_PERMITS)),
            tick_started_at: AtomicI64::new(0),
            defer_started_at: AtomicI64::new(0),
            startup_started: AtomicBool::new(false),
            worker_shutdown: Mutex::new(None),
            worker_handles: Mutex::new(Vec::new()),
        }
    }

    async fn resolve_pool_size(&self, state: &AppState) -> usize {
        let configured = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.audio_analysis_threads,
            Err(e) => {
                warn!(
                    "Failed to read audioAnalysisThreads setting, falling back to auto: {}",
                    e
                );
                None
            }
        };
        resolve_tri_state(configured, auto_audio_analysis_threads_runtime().await)
    }

    pub async fn is_analysis_enabled(&self, state: &AppState) -> bool {
        self.resolve_pool_size(state).await > 0
    }

    /// `AudioAnalysisService.reconfigure`: drop the cached pool so the next
    /// analysis resolves the new `audioAnalysisThreads` setting.
    pub fn reconfigure(&self) {
        let old = {
            let mut guard = resolve_pool_lock(&self.pool);
            guard.take()
        };
        drop(old);
    }

    async fn ensure_pool(&self, state: &AppState) -> Option<Arc<Semaphore>> {
        {
            let guard = resolve_pool_lock(&self.pool);
            if let Some(existing) = guard.as_ref() {
                return Some(Arc::clone(existing));
            }
        }
        let size = self.resolve_pool_size(state).await;
        if size == 0 {
            return None;
        }
        let candidate = Arc::new(Semaphore::new(size));
        let mut guard = resolve_pool_lock(&self.pool);
        if let Some(existing) = guard.as_ref() {
            return Some(Arc::clone(existing));
        }
        *guard = Some(Arc::clone(&candidate));
        Some(candidate)
    }

    /// `AudioAnalysisService.analyzeSongAsync`: queue on the analysis pool
    /// (bounded by the resolved `audioAnalysisThreads` permits; 0 = disabled).
    pub async fn analyze_song_async(&self, state: &AppState, song_id: i64) -> Option<SongAnalysis> {
        if !self.is_analysis_enabled(state).await {
            return None;
        }
        let pool = self.ensure_pool(state).await?;
        let _permit = match pool.acquire().await {
            Ok(permit) => permit,
            Err(_) => {
                warn!(
                    "AudioAnalysisService: analysis pool closed; skipping song {}",
                    song_id
                );
                return None;
            }
        };
        self.analyze_song(state, song_id).await
    }

    /// Queue all unanalyzed songs for background analysis on startup.
    pub async fn queue_unanalyzed_songs_on_startup(&self, state: &AppState) {
        let rows = match sqlx::query_as::<_, (i64, Option<String>)>(
            "SELECT s.id, (SELECT sa.status FROM song_analysis sa WHERE sa.song_id = s.id) \
             FROM song s ORDER BY s.id LIMIT ?1",
        )
        .bind((STARTUP_QUEUE_LIMIT * 4) as i64)
        .fetch_all(&state.music_db)
        .await
        {
            Ok(rows) => rows,
            Err(e) => {
                error!("Failed to queue unanalyzed songs on startup: {}", e);
                return;
            }
        };
        let mut queued = 0usize;
        for (song_id, status) in rows {
            if queued >= STARTUP_QUEUE_LIMIT {
                break;
            }
            let needs_queue = matches!(status.as_deref(), None | Some("FAILED"));
            if needs_queue {
                if let Err(e) = self.queue_analysis(state, song_id).await {
                    error!("Failed to queue unanalyzed songs on startup: {}", e);
                    return;
                }
                queued += 1;
            }
        }
        info!(
            "Queued {} unanalyzed songs for background analysis on startup",
            queued
        );
    }

    /// `AudioAnalysisService.queueAnalysis`: mark PENDING unless COMPLETED.
    pub async fn queue_analysis(&self, state: &AppState, song_id: i64) -> Result<(), String> {
        queue_song_analysis(&state.music_db, song_id).await
    }

    /// Analyse a song and persist a `song_analysis` row.
    pub async fn analyze_song(&self, state: &AppState, song_id: i64) -> Option<SongAnalysis> {
        let start = match self.begin_analysis(state, song_id).await {
            Ok(Some(start)) => start,
            Ok(None) => return None,
            Err(e) => {
                error!("Could not start analysis for song {}: {}", song_id, e);
                return None;
            }
        };
        if let Some(stub) = start.stub.clone() {
            return Some(stub);
        }

        let library_path = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.library_path.unwrap_or_default(),
            Err(e) => {
                error!(
                    "Could not load settings for analysis of song {}: {}",
                    song_id, e
                );
                return None;
            }
        };
        if library_path.trim().is_empty() {
            error!("No library path configured, cannot analyze song");
            return None;
        }
        let audio_file = Path::new(&library_path).join(&start.path);
        if tokio::fs::metadata(&audio_file).await.is_err() {
            // Missing file is not something the retry loop can fix: mark
            // COMPLETED-with-no-beats so it is not retried forever.
            let missing_path = audio_file.to_string_lossy().to_string();
            warn!(
                "Audio file not found for '{}': {}",
                start.title, missing_path
            );
            if let Err(e) = mark_missing(state, start.analysis_id, &missing_path).await {
                error!(
                    "Could not mark missing analysis {} as completed: {}",
                    start.analysis_id, e
                );
            }
            return None;
        }
        if start.duration_seconds > ANALYSIS_WINDOW_SECONDS as i64 {
            info!(
                "Analysis window capped at {}s for '{}' (track is {}s)",
                ANALYSIS_WINDOW_SECONDS as i64, start.title, start.duration_seconds
            );
        }

        let mut transcode_guard = None;
        if active_transcode_count(state).await > 0 {
            let slot = Arc::clone(&self.transcode_slot);
            match tokio::time::timeout(
                Duration::from_secs(TRANSCODE_SLOT_WAIT_MINUTES * 60),
                slot.acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => {
                    info!(
                        "Video transcode active - serialising analysis of '{}'",
                        start.title
                    );
                    transcode_guard = Some(permit);
                }
                Ok(Err(e)) => {
                    warn!(
                        "Analysis transcode slot closed for '{}': {}",
                        start.title, e
                    );
                }
                Err(_) => {
                    warn!(
                        "No free analysis slot after {} min while transcoding; analysing '{}' anyway",
                        TRANSCODE_SLOT_WAIT_MINUTES, start.title
                    );
                }
            }
        }

        let mut background_guard = None;
        let background = Arc::clone(&self.background_permits);
        match tokio::time::timeout(
            Duration::from_secs(ACQUIRE_BACKGROUND_TIMEOUT_SECONDS),
            background.acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => background_guard = Some(permit),
            Ok(Err(e)) => {
                warn!(
                    "Background media limiter closed; analysing '{}' anyway: {}",
                    start.title, e
                );
            }
            Err(_) => {
                warn!(
                    "No background media slot free after {}s; running '{}' anyway",
                    ACQUIRE_BACKGROUND_TIMEOUT_SECONDS, start.title
                );
            }
        }

        info!("Starting ADVANCED TarsosDSP analysis for: {}", start.title);
        let ffmpeg = resolve_ffmpeg(state).await;
        let result = match analyze_file(&ffmpeg, &audio_file).await {
            Ok(result) => result,
            Err(message) => {
                drop(transcode_guard);
                drop(background_guard);
                error!("ADVANCED Analysis failed for {}: {}", start.title, message);
                if let Err(e) = mark_failed(state, start.analysis_id, &message).await {
                    error!(
                        "Could not mark analysis {} as FAILED: {}",
                        start.analysis_id, e
                    );
                }
                return None;
            }
        };
        drop(transcode_guard);
        drop(background_guard);

        match self.finish_analysis(state, &start, result).await {
            Ok(analysis) => Some(analysis),
            Err(e) => {
                error!("Could not persist analysis for {}: {}", start.title, e);
                None
            }
        }
    }

    async fn begin_analysis(
        &self,
        state: &AppState,
        song_id: i64,
    ) -> Result<Option<AnalysisStart>, String> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM song WHERE id = ?1")
            .bind(song_id)
            .fetch_one(&state.music_db)
            .await
            .map_err(|e| e.to_string())?;
        if count == 0 {
            info!(
                "Song {} no longer exists (deleted concurrently), skipping analysis",
                song_id
            );
            return Ok(None);
        }
        let (path, title, duration_seconds): (Option<String>, Option<String>, i64) =
            sqlx::query_as("SELECT path, title, duration_seconds FROM song WHERE id = ?1")
                .bind(song_id)
                .fetch_one(&state.music_db)
                .await
                .map_err(|e| e.to_string())?;
        let path = path.unwrap_or_default();
        let title = title.unwrap_or_else(|| "null".to_string());

        let existing = sqlx::query_as::<_, (i64, String, Option<i64>, Option<f64>)>(
            "SELECT id, status, beat_count, average_bpm FROM song_analysis \
             WHERE song_id = ?1 LIMIT 1",
        )
        .bind(song_id)
        .fetch_optional(&state.music_db)
        .await
        .map_err(|e| e.to_string())?;

        if let Some((id, status, beat_count, average_bpm)) = &existing
            && status.as_str() == AnalysisStatus::Completed.as_str()
            && beat_count.is_some()
            && average_bpm.is_some()
        {
            info!("Song {} already analyzed", title);
            let stub = SongAnalysis {
                id: *id,
                song_id,
                status: AnalysisStatus::Completed,
                beat_count: *beat_count,
                average_bpm: *average_bpm,
                error_message: None,
            };
            return Ok(Some(AnalysisStart {
                analysis_id: *id,
                song_id,
                path,
                title,
                duration_seconds,
                stub: Some(stub),
            }));
        }

        let timestamp = now_ms();
        let analysis_id = if let Some((id, _, _, _)) = existing {
            sqlx::query(
                "UPDATE song_analysis SET status = 'PROCESSING', analysis_timestamp = ?1 \
                 WHERE id = ?2",
            )
            .bind(timestamp)
            .bind(id)
            .execute(&state.music_db)
            .await
            .map_err(|e| e.to_string())?;
            id
        } else {
            let result = sqlx::query(
                "INSERT INTO song_analysis (song_id, status, analysis_timestamp) \
                 VALUES (?1, 'PROCESSING', ?2)",
            )
            .bind(song_id)
            .bind(timestamp)
            .execute(&state.music_db)
            .await
            .map_err(|e| e.to_string())?;
            result.last_insert_rowid()
        };

        Ok(Some(AnalysisStart {
            analysis_id,
            song_id,
            path,
            title,
            duration_seconds,
            stub: None,
        }))
    }

    async fn finish_analysis(
        &self,
        state: &AppState,
        start: &AnalysisStart,
        result: Option<AnalysisResult>,
    ) -> Result<SongAnalysis, String> {
        let has_beats = result
            .as_ref()
            .map(|r| !r.beat_times.is_empty())
            .unwrap_or(false);
        if !has_beats {
            warn!(
                "TarsosDSP detected no beats for '{}' (non-percussive music?). Marking with empty data.",
                start.title
            );
            let mut tx = state.music_db.begin().await.map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE song_analysis SET beat_times_json = ?2, beat_count = 0, \
                 average_bpm = 0.0, segment_features_json = ?3, similar_beats_json = ?4, \
                 beat_metadata_json = ?5, status = 'COMPLETED', error_message = NULL \
                 WHERE id = ?1",
            )
            .bind(start.analysis_id)
            .bind(encode_json_blob("[]"))
            .bind(encode_json_blob("[]"))
            .bind(encode_json_blob("{}"))
            .bind(encode_json_blob("[]"))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(SongAnalysis {
                id: start.analysis_id,
                song_id: start.song_id,
                status: AnalysisStatus::Completed,
                beat_count: Some(0),
                average_bpm: Some(0.0),
                error_message: None,
            });
        }

        let result = result.unwrap_or(AnalysisResult {
            beat_times: Vec::new(),
            detected_bpm: 0.0,
            onset_times: Vec::new(),
            spectral_map: Vec::new(),
            rms_db: 0.0,
        });
        let beats = &result.beat_times;
        let rounded_bpm = result.detected_bpm.round() as i64;
        let beat_times_json = serde_json::to_string(beats).unwrap_or_else(|e| {
            error!("Error serializing beat times: {}", e);
            "[]".to_string()
        });
        let segment_json = build_advanced_features_json(&result);
        let similar_json = build_similarity_graph(beats, rounded_bpm);
        let metadata_json = build_beat_metadata(beats, rounded_bpm, start.duration_seconds);

        let mut tx = state.music_db.begin().await.map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE song_analysis SET beat_times_json = ?2, segment_features_json = ?3, \
             similar_beats_json = ?4, beat_metadata_json = ?5, beat_count = ?6, \
             average_bpm = ?7, status = 'COMPLETED', error_message = NULL WHERE id = ?1",
        )
        .bind(start.analysis_id)
        .bind(encode_json_blob(&beat_times_json))
        .bind(encode_json_blob(&segment_json))
        .bind(encode_json_blob(&similar_json))
        .bind(encode_json_blob(&metadata_json))
        .bind(beats.len() as i64)
        .bind(result.detected_bpm)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        if result.detected_bpm > 0.0 {
            sqlx::query("UPDATE song SET bpm = ?1, updated_at = ?2 WHERE id = ?3")
                .bind(rounded_bpm)
                .bind(music_repo::now_local_iso())
                .bind(start.song_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        if result.rms_db < 0.0 {
            let gain_db = (TARGET_RMS_DB - result.rms_db).clamp(-12.0, 6.0);
            sqlx::query("UPDATE song SET gain_db = ?1 WHERE id = ?2")
                .bind(gain_db)
                .bind(start.song_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;

        info!(
            "ADVANCED Analysis completed for: {} ({} beats, BPM: {})",
            start.title,
            beats.len(),
            rounded_bpm
        );
        Ok(SongAnalysis {
            id: start.analysis_id,
            song_id: start.song_id,
            status: AnalysisStatus::Completed,
            beat_count: Some(beats.len() as i64),
            average_bpm: Some(result.detected_bpm),
            error_message: None,
        })
    }

    /// `SongAnalysis.isReady()` for a song.
    pub async fn is_analyzed(&self, pool: &SqlitePool, song_id: i64) -> Result<bool, sqlx::Error> {
        is_song_analyzed(pool, song_id).await
    }

    pub async fn get_status(
        &self,
        pool: &SqlitePool,
        song_id: i64,
    ) -> Result<Option<AnalysisStatus>, sqlx::Error> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM song_analysis WHERE song_id = ?1 LIMIT 1")
                .bind(song_id)
                .fetch_optional(pool)
                .await?;
        Ok(status.and_then(|s| {
            let parsed = AnalysisStatus::parse(&s);
            if parsed.is_none() {
                warn!("Unknown song_analysis status '{}' for song {}", s, song_id);
            }
            parsed
        }))
    }

    pub async fn get_analyzed_count(&self, pool: &SqlitePool) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT COUNT(*) FROM song_analysis WHERE status = 'COMPLETED'")
            .fetch_one(pool)
            .await
    }

    pub async fn get_pending_count(&self, pool: &SqlitePool) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM song_analysis WHERE status IN ('PENDING', 'PROCESSING')",
        )
        .fetch_one(pool)
        .await
    }

    /// Check upcoming songs and queue up to 3 unanalyzed ones (DJ lookahead).
    pub async fn ensure_upcoming_songs_analyzed(
        &self,
        state: &AppState,
        song_ids: &[i64],
        lookahead: i32,
    ) -> Result<(), String> {
        ensure_upcoming_songs_analyzed_pool(&state.music_db, song_ids, lookahead).await
    }

    /// Random similar-beat jump target for infinite playback (-1 when unavailable).
    pub async fn get_similar_beat_jump(
        &self,
        pool: &SqlitePool,
        song_id: i64,
        current_time: f64,
    ) -> Result<f64, String> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<f64>,
                Option<i64>,
            ),
        >(
            "SELECT status, beat_times_json, similar_beats_json, average_bpm, beat_count \
             FROM song_analysis WHERE song_id = ?1 LIMIT 1",
        )
        .bind(song_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some((status, beat_times_blob, similar_blob, average_bpm, beat_count)) = row else {
            return Ok(-1.0);
        };
        if !is_analysis_ready(
            &status,
            beat_times_blob.as_ref(),
            similar_blob.as_ref(),
            average_bpm,
            beat_count,
        ) {
            return Ok(-1.0);
        }
        let beat_text = gzip_convert_decode(beat_times_blob.as_ref()).unwrap_or_default();
        let similar_text = gzip_convert_decode(similar_blob.as_ref()).unwrap_or_default();
        let beat_times: Vec<f64> = serde_json::from_str(&beat_text).unwrap_or_else(|e| {
            warn!("Error parsing beat times for song {}: {}", song_id, e);
            Vec::new()
        });
        if beat_times.is_empty() {
            return Ok(-1.0);
        }
        let similar_map: std::collections::HashMap<String, Vec<i64>> =
            serde_json::from_str(&similar_text).unwrap_or_else(|e| {
                warn!("Error parsing similar beats for song {}: {}", song_id, e);
                std::collections::HashMap::new()
            });
        let Some(current_index) = find_beat_index_at_time(&beat_times, current_time) else {
            return Ok(-1.0);
        };
        let similar_beats = similar_map
            .get(&current_index.to_string())
            .cloned()
            .unwrap_or_default();
        if similar_beats.is_empty() {
            return Ok(-1.0);
        }
        let mut valid: Vec<i64> = similar_beats
            .iter()
            .copied()
            .filter(|idx| {
                usize::try_from(*idx)
                    .ok()
                    .and_then(|i| beat_times.get(i))
                    .map(|beat_time| (beat_time - current_time).abs() > 5.0)
                    .unwrap_or(false)
            })
            .collect();
        if valid.is_empty() {
            valid = similar_beats;
        }
        let target = valid[rand::rng().random_range(0..valid.len())];
        match usize::try_from(target).ok().and_then(|i| beat_times.get(i)) {
            Some(t) => Ok(*t),
            None => Ok(-1.0),
        }
    }

    // ------------------------------------------------------------- AnalysisWorker

    async fn resolve_batch_size(state: &AppState) -> usize {
        let configured = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.analysis_worker_batch_size,
            Err(_) => return DEFAULT_BATCH_SIZE,
        };
        match configured {
            None => DEFAULT_BATCH_SIZE,
            Some(v) => v.clamp(MIN_BATCH_SIZE as i64, MAX_BATCH_SIZE as i64) as usize,
        }
    }

    /// `@Scheduled(every = "10s") void processPendingAnalyses()`.
    pub async fn process_pending_analyses(self: &Arc<Self>, state: &AppState) {
        let now = now_ms();
        let started = self.tick_started_at.load(Ordering::SeqCst);
        if started != 0 && now - started < TICK_HANG_TIMEOUT_MS {
            debug!("AnalysisWorker: previous tick still running, skipping");
            return;
        }
        if started != 0 {
            error!(
                "AnalysisWorker: previous tick appears hung (started {} ms ago) - forcing a new tick",
                now - started
            );
        }
        self.tick_started_at.store(now, Ordering::SeqCst);

        match self.run_tick(state, now).await {
            Ok(()) => {}
            Err(TickError::Database(message)) => {
                warn!(
                    "AnalysisWorker: database temporarily unavailable, skipping tick: {}",
                    message
                );
            }
            Err(TickError::Other(message)) => {
                error!(
                    "AnalysisWorker: unexpected error in processing tick: {}",
                    message
                );
            }
        }

        if self.tick_started_at.load(Ordering::SeqCst) == now {
            self.tick_started_at.store(0, Ordering::SeqCst);
        }
    }

    async fn run_tick(&self, state: &AppState, now: i64) -> Result<(), TickError> {
        if !self.is_analysis_enabled(state).await {
            debug!("AnalysisWorker: audio analysis disabled in system settings, skipping");
            return Ok(());
        }
        let batch_size = Self::resolve_batch_size(state).await;

        let active_transcodes = active_transcode_count(state).await;
        if active_transcodes > 0 {
            let previous = self.defer_started_at.load(Ordering::SeqCst);
            if previous == 0 {
                self.defer_started_at.store(now, Ordering::SeqCst);
                info!(
                    "AnalysisWorker: deferring — video transcoding in progress ({} active)",
                    active_transcodes
                );
            }
            let deferring_for = now - self.defer_started_at.load(Ordering::SeqCst);
            if deferring_for < MAX_DEFER_MS {
                debug!(
                    "AnalysisWorker: still deferring for video transcoding ({} ms so far)",
                    deferring_for
                );
                return Ok(());
            }
            warn!(
                "AnalysisWorker: video transcoding active for {} ms — processing analysis anyway to avoid starving DJ Mode",
                deferring_for
            );
            self.defer_started_at.store(0, Ordering::SeqCst);
        } else {
            self.defer_started_at.store(0, Ordering::SeqCst);
        }

        let stuck_cutoff = now_ms() - STUCK_PROCESSING_MS;
        let recovered = sqlx::query(
            "UPDATE song_analysis SET status = 'PENDING' \
             WHERE status = 'PROCESSING' AND analysis_timestamp < ?1",
        )
        .bind(stuck_cutoff)
        .execute(&state.music_db)
        .await
        .map_err(|e| TickError::Database(e.to_string()))?
        .rows_affected();
        if recovered > 0 {
            warn!(
                "AnalysisWorker: re-queued {} stuck PROCESSING row(s)",
                recovered
            );
        }

        let pending_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM song_analysis WHERE status = 'PENDING' ORDER BY id LIMIT ?1",
        )
        .bind(batch_size as i64)
        .fetch_all(&state.music_db)
        .await
        .map_err(|e| TickError::Database(e.to_string()))?;

        for analysis_id in &pending_ids {
            self.process_analysis_by_id(state, *analysis_id, "PENDING")
                .await
                .map_err(TickError::Other)?;
        }

        if pending_ids.is_empty() {
            let cutoff = now_ms() - FAILED_RETRY_AFTER_MS;
            let failed_ids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM song_analysis WHERE status = 'FAILED' \
                 AND analysis_timestamp < ?1 ORDER BY id LIMIT ?2",
            )
            .bind(cutoff)
            .bind(batch_size as i64)
            .fetch_all(&state.music_db)
            .await
            .map_err(|e| TickError::Database(e.to_string()))?;
            for analysis_id in &failed_ids {
                self.process_analysis_by_id(state, *analysis_id, "FAILED")
                    .await
                    .map_err(TickError::Other)?;
            }
        }
        Ok(())
    }

    async fn process_analysis_by_id(
        &self,
        state: &AppState,
        analysis_id: i64,
        phase: &str,
    ) -> Result<(), String> {
        let row = sqlx::query_as::<_, (i64, Option<i64>)>(
            "SELECT id, song_id FROM song_analysis WHERE id = ?1",
        )
        .bind(analysis_id)
        .fetch_optional(&state.music_db)
        .await
        .map_err(|e| e.to_string())?;
        let Some((sa_id, song_id)) = row else {
            return Ok(());
        };
        let Some(song_id) = song_id else {
            warn!(
                "AnalysisWorker: {} record {} has no song, deleting",
                phase, sa_id
            );
            sqlx::query("DELETE FROM song_analysis WHERE id = ?1")
                .bind(sa_id)
                .execute(&state.music_db)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        };
        info!(
            "AnalysisWorker: {} record {} for song id={}",
            phase, sa_id, song_id
        );
        let result = self.analyze_song(state, song_id).await;
        if let Some(result) = result
            && result.status == AnalysisStatus::Completed
            && let Err(e) = state
                .music
                .replan_dj_transitions_for_analyzed_song(song_id)
                .await
        {
            warn!(
                "AnalysisWorker: DJ transition replan failed for analyzed song {}: {}",
                song_id, e
            );
        }
        Ok(())
    }

    /// Startup hook: spawn the delayed startup queueing task and the 10 s
    /// AnalysisWorker tick loop (settings are re-read each tick).
    pub async fn init_startup(self: &Arc<Self>, state: &AppState) {
        if self
            .startup_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let shutdown = CancellationToken::new();
        {
            let mut guard = match self.worker_shutdown.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("AudioAnalysisService: shutdown lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            *guard = Some(shutdown.clone());
        }

        let startup_worker = Arc::clone(self);
        let startup_state = state.clone();
        let startup_token = shutdown.clone();
        let startup_handle = tokio::spawn(async move {
            let defer_secs = startup_defer_secs();
            if defer_secs > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(defer_secs)) => {}
                    _ = startup_token.cancelled() => return,
                }
            }
            if startup_token.is_cancelled() {
                return;
            }
            startup_worker
                .queue_unanalyzed_songs_on_startup(&startup_state)
                .await;
        });

        let tick_worker = Arc::clone(self);
        let tick_state = state.clone();
        let tick_token = shutdown.clone();
        let tick_secs = analysis_worker_tick_secs();
        let tick_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tick_token.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(tick_secs)) => {}
                }
                if tick_token.is_cancelled() {
                    break;
                }
                tick_worker.process_pending_analyses(&tick_state).await;
            }
        });

        let mut handles = match self.worker_handles.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("AudioAnalysisService: worker handles lock poisoned; recovering");
                poisoned.into_inner()
            }
        };
        handles.push(startup_handle);
        handles.push(tick_handle);
    }

    pub async fn shutdown(&self) {
        let token = {
            let mut guard = match self.worker_shutdown.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("AudioAnalysisService: shutdown lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            guard.take()
        };
        if let Some(token) = token {
            token.cancel();
        }
        let handles = {
            let mut guard = match self.worker_handles.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("AudioAnalysisService: worker handles lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            std::mem::take(&mut *guard)
        };
        for mut handle in handles {
            if tokio::time::timeout(Duration::from_secs(10), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
    }
}

impl Default for AudioAnalysisService {
    fn default() -> Self {
        Self::new()
    }
}

struct AnalysisStart {
    analysis_id: i64,
    song_id: i64,
    path: String,
    title: String,
    duration_seconds: i64,
    stub: Option<SongAnalysis>,
}

enum TickError {
    Database(String),
    Other(String),
}

async fn mark_failed(state: &AppState, analysis_id: i64, message: &str) -> Result<(), String> {
    sqlx::query(
        "UPDATE song_analysis SET status = 'FAILED', error_message = ?1, \
         analysis_timestamp = ?2 WHERE id = ?3",
    )
    .bind(message)
    .bind(now_ms())
    .bind(analysis_id)
    .execute(&state.music_db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn mark_missing(state: &AppState, analysis_id: i64, path: &str) -> Result<(), String> {
    sqlx::query(
        "UPDATE song_analysis SET status = 'COMPLETED', beat_count = 0, average_bpm = 0.0, \
         beat_times_json = ?2, segment_features_json = ?3, similar_beats_json = ?4, \
         beat_metadata_json = ?5, error_message = ?6, analysis_timestamp = ?7 WHERE id = ?1",
    )
    .bind(analysis_id)
    .bind(encode_json_blob("[]"))
    .bind(encode_json_blob("[]"))
    .bind(encode_json_blob("{}"))
    .bind(encode_json_blob("[]"))
    .bind(format!("audio file not found: {path}"))
    .bind(now_ms())
    .execute(&state.music_db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn load_analysis_by_song(
    pool: &SqlitePool,
    song_id: i64,
) -> Result<Option<SongAnalysis>, sqlx::Error> {
    let row = sqlx::query_as::<
        _,
        (
            i64,
            Option<i64>,
            String,
            Option<i64>,
            Option<f64>,
            Option<String>,
        ),
    >(
        "SELECT id, song_id, status, beat_count, average_bpm, error_message \
         FROM song_analysis WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(pool)
    .await?;
    let Some((id, row_song_id, status, beat_count, average_bpm, error_message)) = row else {
        return Ok(None);
    };
    let status = AnalysisStatus::parse(&status).unwrap_or_else(|| {
        warn!(
            "Unknown song_analysis status '{}' for song {}",
            status, song_id
        );
        AnalysisStatus::Pending
    });
    Ok(Some(SongAnalysis {
        id,
        song_id: row_song_id.unwrap_or(song_id),
        status,
        beat_count,
        average_bpm,
        error_message,
    }))
}

/// Pure `SongAnalysis.isReady()` check over the raw BLOB columns.
pub fn is_analysis_ready(
    status: &str,
    beat_times_blob: Option<&Vec<u8>>,
    similar_blob: Option<&Vec<u8>>,
    average_bpm: Option<f64>,
    beat_count: Option<i64>,
) -> bool {
    if status != AnalysisStatus::Completed.as_str() {
        return false;
    }
    let beat_text = gzip_convert_decode(beat_times_blob);
    let similar_text = gzip_convert_decode(similar_blob);
    let beat_ok = beat_text
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let similar_ok = similar_text
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    beat_ok && similar_ok && average_bpm.is_some() && beat_count.map(|c| c > 0).unwrap_or(false)
}

async fn resolve_ffmpeg(state: &AppState) -> String {
    if let Ok(explicit) = std::env::var("JMEDIA_AUDIO_ANALYSIS_FFMPEG") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    state
        .ffmpeg
        .find_ffmpeg_executable()
        .await
        .unwrap_or_else(|| "ffmpeg".to_string())
}

/// Active video transcode estimate. Java queries TranscodingService FFmpeg
/// processes; the Rust port counts active HLS sessions with live encoders.
async fn active_transcode_count(state: &AppState) -> usize {
    state
        .hls
        .snapshot_sessions()
        .await
        .iter()
        .filter(|session| {
            let active = session
                .get("state")
                .and_then(Value::as_str)
                .map(|s| s == "ACTIVE")
                .unwrap_or(false);
            let encoders = session.get("encoders").and_then(Value::as_u64).unwrap_or(0);
            active && encoders > 0
        })
        .count()
}

// ---------------------------------------------------------------- DSP analysis

struct AnalysisResult {
    beat_times: Vec<f64>,
    detected_bpm: f64,
    onset_times: Vec<f64>,
    spectral_map: Vec<(f64, [f64; 12])>,
    rms_db: f64,
}

struct FftPlan {
    n: usize,
    rev: Vec<usize>,
    cos: Vec<f64>,
    sin: Vec<f64>,
}

impl FftPlan {
    fn new(n: usize) -> Self {
        debug_assert!(n.is_power_of_two());
        let bits = n.trailing_zeros();
        let mut rev = vec![0usize; n];
        for (i, slot) in rev.iter_mut().enumerate() {
            let mut x = i;
            let mut r = 0usize;
            for _ in 0..bits {
                r = (r << 1) | (x & 1);
                x >>= 1;
            }
            *slot = r;
        }
        let mut cos = vec![0.0f64; n / 2];
        let mut sin = vec![0.0f64; n / 2];
        for (k, (c, s)) in cos.iter_mut().zip(sin.iter_mut()).enumerate() {
            let angle = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
            *c = angle.cos();
            *s = angle.sin();
        }
        Self { n, rev, cos, sin }
    }

    fn forward(&self, re: &mut [f64], im: &mut [f64]) {
        let n = self.n;
        for i in 0..n {
            let j = self.rev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            let mut start = 0usize;
            while start < n {
                for k in 0..half {
                    let tw = k * step;
                    let wr = self.cos[tw];
                    let wi = self.sin[tw];
                    let u_re = re[start + k];
                    let u_im = im[start + k];
                    let v_re = re[start + k + half] * wr - im[start + k + half] * wi;
                    let v_im = re[start + k + half] * wi + im[start + k + half] * wr;
                    re[start + k] = u_re + v_re;
                    im[start + k] = u_im + v_im;
                    re[start + k + half] = u_re - v_re;
                    im[start + k + half] = u_im - v_im;
                }
                start += len;
            }
            len <<= 1;
        }
    }
}

fn accumulate_sample(
    sample: i16,
    sum_squares: &mut f64,
    sample_count: &mut u64,
    window: &mut Vec<i16>,
    window_samples: usize,
) {
    let normalized = sample as f64 / 32768.0;
    *sum_squares += normalized * normalized;
    *sample_count += 1;
    if window.len() < window_samples {
        window.push(sample);
    }
}

async fn analyze_file(ffmpeg: &str, path: &Path) -> Result<Option<AnalysisResult>, String> {
    let timeout_secs = analysis_timeout_secs();
    let ffmpeg_owned = ffmpeg.to_string();
    let path_owned: PathBuf = path.to_path_buf();
    let fut = async move { decode_and_analyze(&ffmpeg_owned, &path_owned).await };
    match tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await {
        Ok(result) => result,
        Err(_) => Err(format!("analysis timed out after {}s", timeout_secs)),
    }
}

async fn decode_and_analyze(ffmpeg: &str, path: &Path) -> Result<Option<AnalysisResult>, String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-v")
        .arg("error")
        .arg("-nostdin")
        .arg("-i")
        .arg(path)
        .arg("-vn")
        .arg("-f")
        .arg("s16le")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg(SAMPLE_RATE.to_string())
        .arg("-");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start ffmpeg ({}): {}", ffmpeg, e))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout unavailable".to_string())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffmpeg stderr unavailable".to_string())?;
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Err(e) = stderr.read_to_end(&mut buf).await {
            debug!("Audio analysis: failed to read ffmpeg stderr: {}", e);
        }
        buf
    });

    let window_samples = (ANALYSIS_WINDOW_SECONDS * SAMPLE_RATE as f64) as usize;
    let mut window: Vec<i16> = Vec::new();
    let mut sum_squares = 0.0f64;
    let mut sample_count = 0u64;
    let mut read_buf = vec![0u8; 65_536];
    let mut carry: Option<u8> = None;
    loop {
        let n = stdout
            .read(&mut read_buf)
            .await
            .map_err(|e| format!("failed reading ffmpeg output: {}", e))?;
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        if let Some(prev) = carry.take() {
            let sample = i16::from_le_bytes([prev, read_buf[0]]);
            accumulate_sample(
                sample,
                &mut sum_squares,
                &mut sample_count,
                &mut window,
                window_samples,
            );
            i = 1;
        }
        while i + 1 < n {
            let sample = i16::from_le_bytes([read_buf[i], read_buf[i + 1]]);
            accumulate_sample(
                sample,
                &mut sum_squares,
                &mut sample_count,
                &mut window,
                window_samples,
            );
            i += 2;
        }
        if i < n {
            carry = Some(read_buf[i]);
        }
    }
    if carry.is_some() {
        debug!(
            "Audio analysis: discarding odd trailing byte from ffmpeg output for {}",
            path.display()
        );
    }

    let status = child
        .wait()
        .await
        .map_err(|e| format!("failed waiting for ffmpeg: {}", e))?;
    let stderr_bytes = match stderr_task.await {
        Ok(bytes) => bytes,
        Err(e) => {
            debug!("Audio analysis: stderr reader task failed: {}", e);
            Vec::new()
        }
    };
    if !status.success() {
        let text = String::from_utf8_lossy(&stderr_bytes);
        let trimmed = text.trim();
        let truncated: String = trimmed.chars().take(500).collect();
        return Err(format!("ffmpeg exited with {}: {}", status, truncated));
    }

    let rms_db = if sample_count > 0 {
        let rms = (sum_squares / sample_count as f64).sqrt();
        if rms > 0.0 { 20.0 * rms.log10() } else { -96.0 }
    } else {
        0.0
    };

    if window.len() < BUFFER_SIZE {
        return Ok(None);
    }
    let sample_rate = SAMPLE_RATE;
    match tokio::task::spawn_blocking(move || analyze_pcm_window(&window, sample_rate, rms_db))
        .await
    {
        Ok(result) => Ok(result),
        Err(e) => Err(format!("analysis task failed: {}", e)),
    }
}

fn analyze_pcm_window(samples: &[i16], sample_rate: u32, rms_db: f64) -> Option<AnalysisResult> {
    if sample_rate == 0 || samples.len() < BUFFER_SIZE {
        return None;
    }
    let frame_count = samples.len() / BUFFER_SIZE;
    let plan = FftPlan::new(BUFFER_SIZE);
    let mut re = vec![0.0f64; BUFFER_SIZE];
    let mut im = vec![0.0f64; BUFFER_SIZE];
    let mut prev_mags = vec![0.0f64; BUFFER_SIZE / 2];
    let mut flux_history: VecDeque<f64> = VecDeque::with_capacity(FLUX_HISTORY_FRAMES);
    let mut onset_times: Vec<f64> = Vec::new();
    let mut spectral_map: Vec<(f64, [f64; 12])> = Vec::with_capacity(frame_count);
    let mut last_onset_time: Option<f64> = None;

    for frame in 0..frame_count {
        let base = frame * BUFFER_SIZE;
        for i in 0..BUFFER_SIZE {
            re[i] = samples[base + i] as f64 / 32768.0;
            im[i] = 0.0;
        }
        plan.forward(&mut re, &mut im);
        let time = frame as f64 * BUFFER_SIZE as f64 / sample_rate as f64;
        let mut chroma = [0.0f64; 12];
        let mut flux = 0.0f64;
        for k in 0..BUFFER_SIZE / 2 {
            let magnitude = (re[k] * re[k] + im[k] * im[k]).sqrt();
            chroma[k % 12] += magnitude;
            let diff = magnitude - prev_mags[k];
            if diff > 0.0 {
                flux += diff;
            }
            prev_mags[k] = magnitude;
        }
        spectral_map.push((time, chroma));

        if time > ANALYSIS_WINDOW_SECONDS {
            continue;
        }
        let threshold = if flux_history.is_empty() {
            MIN_ONSET_FLUX
        } else {
            let len = flux_history.len() as f64;
            let mean = flux_history.iter().sum::<f64>() / len;
            let variance = flux_history
                .iter()
                .map(|v| (v - mean) * (v - mean))
                .sum::<f64>()
                / len;
            (mean + 1.5 * variance.sqrt()).max(MIN_ONSET_FLUX)
        };
        let gap_ok = last_onset_time
            .map(|last| time - last >= MIN_ONSET_GAP_SECONDS)
            .unwrap_or(true);
        if flux > 0.0 && flux > threshold && gap_ok {
            onset_times.push(time);
            last_onset_time = Some(time);
        }
        // Include silent frames (flux 0) in the adaptive threshold window so a
        // steady stream of equal-flux clicks stays above mean + 1.5*std.
        flux_history.push_back(flux);
        if flux_history.len() > FLUX_HISTORY_FRAMES {
            flux_history.pop_front();
        }
    }

    if onset_times.len() < 4 {
        return None;
    }
    let beat_times = track_beats(&onset_times)?;
    let mut intervals: Vec<f64> = beat_times
        .windows(2)
        .filter_map(|window| {
            let interval = window[1] - window[0];
            if (0.25..=1.2).contains(&interval) {
                Some(interval)
            } else {
                None
            }
        })
        .collect();
    intervals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_interval = if intervals.is_empty() {
        0.5
    } else {
        intervals[intervals.len() / 2]
    };
    let detected_bpm = if median_interval > 0.0 {
        60.0 / median_interval
    } else {
        120.0
    };
    Some(AnalysisResult {
        beat_times,
        detected_bpm,
        onset_times,
        spectral_map,
        rms_db,
    })
}

fn track_beats(onset_times: &[f64]) -> Option<Vec<f64>> {
    if onset_times.len() < 4 {
        return None;
    }
    let mut intervals: Vec<f64> = onset_times
        .windows(2)
        .filter_map(|window| {
            let interval = window[1] - window[0];
            if (0.25..=1.2).contains(&interval) {
                Some(interval)
            } else {
                None
            }
        })
        .collect();
    intervals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let period = if intervals.is_empty() {
        0.5
    } else {
        let median = intervals[intervals.len() / 2];
        // Average the intervals close to the median to remove the frame
        // quantisation bias of single onset differences.
        let tolerance = median * 0.15;
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for interval in &intervals {
            if (interval - median).abs() <= tolerance {
                sum += *interval;
                count += 1;
            }
        }
        if count > 0 {
            sum / count as f64
        } else {
            median
        }
    };
    if !period.is_finite() || period <= 0.0 {
        return None;
    }
    let start = onset_times[0];
    let end = *onset_times.last().unwrap_or(&start);
    let mut beats: Vec<f64> = Vec::new();
    let mut k = 0usize;
    loop {
        let t = start + k as f64 * period;
        if t > end + period * 0.25 || k > 100_000 {
            break;
        }
        beats.push(t);
        k += 1;
    }
    if beats.len() < 4 {
        return None;
    }
    Some(beats)
}

fn floor_spectral(spectral_map: &[(f64, [f64; 12])], time: f64) -> Option<[f64; 12]> {
    let index = spectral_map.partition_point(|(ts, _)| *ts <= time);
    if index == 0 {
        None
    } else {
        Some(spectral_map[index - 1].1)
    }
}

fn build_advanced_features_json(result: &AnalysisResult) -> String {
    let mut features: Vec<Value> = Vec::with_capacity(result.beat_times.len());
    for (i, &time) in result.beat_times.iter().enumerate() {
        let spectral = floor_spectral(&result.spectral_map, time).unwrap_or([0.0; 12]);
        let local_onsets = result
            .onset_times
            .iter()
            .filter(|&&onset| (onset - time).abs() < 0.1)
            .count() as f64;
        let strength = (0.4 + local_onsets / 5.0).min(1.0);
        features.push(json!({
            "time": time,
            "index": i,
            "beatInBar": (i % BEATS_PER_BAR) + 1,
            "barNumber": i / BEATS_PER_BAR,
            "spectral": spectral.to_vec(),
            "strength": strength,
        }));
    }
    serde_json::to_string(&features).unwrap_or_else(|e| {
        error!("Error serializing advanced features: {}", e);
        "[]".to_string()
    })
}

fn build_beat_metadata(beat_times: &[f64], _bpm: i64, duration_seconds: i64) -> String {
    let last_time = match beat_times.last() {
        Some(&last) => last,
        None => duration_seconds as f64,
    };
    let mut metadata: Vec<Value> = Vec::with_capacity(beat_times.len());
    for (i, &time) in beat_times.iter().enumerate() {
        let beat_in_bar = (i % BEATS_PER_BAR) + 1;
        let bar_number = i / BEATS_PER_BAR;
        let strength = if beat_in_bar == 1 {
            1.0
        } else if beat_in_bar == 3 {
            0.7
        } else {
            0.5
        };
        let relative_position = if last_time > 0.0 {
            time / last_time
        } else {
            0.0
        };
        metadata.push(json!({
            "index": i,
            "time": time,
            "beatInBar": beat_in_bar,
            "barNumber": bar_number,
            "strength": strength,
            "relativePosition": relative_position,
        }));
    }
    serde_json::to_string(&metadata).unwrap_or_else(|e| {
        error!("Error serializing beat metadata: {}", e);
        "[]".to_string()
    })
}

fn build_similarity_graph(beat_times: &[f64], _bpm: i64) -> String {
    let len = beat_times.len();
    if len == 0 {
        return "{}".to_string();
    }
    let last_time = beat_times[len - 1];
    let total_bars = len / BEATS_PER_BAR;
    let mut similar_beats = Map::new();
    for i in 0..len {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut similar: Vec<usize> = Vec::new();
        let beat_in_bar = i % BEATS_PER_BAR;
        let current_bar = i / BEATS_PER_BAR;
        for other_bar in 0..total_bars {
            if (other_bar as isize - current_bar as isize).abs() <= 1 {
                continue;
            }
            let other_beat_index = other_bar * BEATS_PER_BAR + beat_in_bar;
            if other_beat_index < len && seen.insert(other_beat_index) {
                similar.push(other_beat_index);
            }
        }
        let current_rel_pos = beat_times[i] / last_time;
        for (j, &other_beat) in beat_times.iter().enumerate() {
            if j == i {
                continue;
            }
            let other_rel_pos = other_beat / last_time;
            let pos_diff = (current_rel_pos - other_rel_pos).abs();
            if (pos_diff < 0.1 || (pos_diff > 0.4 && pos_diff < 0.6)) && seen.insert(j) {
                similar.push(j);
            }
        }
        if similar.len() > 10 {
            similar.truncate(10);
        }
        similar_beats.insert(i.to_string(), json!(similar));
    }
    serde_json::to_string(&Value::Object(similar_beats)).unwrap_or_else(|e| {
        error!("Error building similarity graph: {}", e);
        "{}".to_string()
    })
}

fn find_beat_index_at_time(beats: &[f64], time_seconds: f64) -> Option<usize> {
    if beats.is_empty() {
        return None;
    }
    let mut low: isize = 0;
    let mut high: isize = beats.len() as isize - 1;
    while low <= high {
        let mid = (low + high) / 2;
        let mid_value = beats[mid as usize];
        if mid_value < time_seconds {
            low = mid + 1;
        } else if mid_value > time_seconds {
            high = mid - 1;
        } else {
            return Some(mid as usize);
        }
    }
    if low >= beats.len() as isize {
        Some(beats.len() - 1)
    } else if low == 0 {
        Some(0)
    } else {
        let low_idx = low as usize;
        let diff_low = (beats[low_idx] - time_seconds).abs();
        let diff_high = (beats[low_idx - 1] - time_seconds).abs();
        if diff_low < diff_high {
            Some(low_idx)
        } else {
            Some(low_idx - 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_clicks(sample_rate: u32, seconds: f64, bpm: f64, amplitude: f64) -> Vec<i16> {
        let total = (sample_rate as f64 * seconds) as usize;
        let mut samples = vec![0i16; total];
        let interval = (60.0 / bpm * sample_rate as f64) as usize;
        let burst_len = (sample_rate as usize / 100).max(1);
        let mut position = 0usize;
        while position + burst_len <= total {
            for k in 0..burst_len {
                let fade = 1.0 - k as f64 / burst_len as f64;
                let value = fade * (k as f64 * 0.35).sin() * amplitude;
                samples[position + k] = value as i16;
            }
            position += interval;
        }
        samples
    }

    #[test]
    fn pool_size_resolution_matches_java() {
        assert_eq!(resolve_tri_state(None, 2), 2);
        assert_eq!(resolve_tri_state(Some(0), 2), 2);
        assert_eq!(resolve_tri_state(Some(-1), 2), 0);
        assert_eq!(resolve_tri_state(Some(-5), 2), 0);
        assert_eq!(resolve_tri_state(Some(3), 1), 3);

        assert_eq!(auto_audio_analysis_threads(16, 8), 3);
        assert_eq!(auto_audio_analysis_threads(8, 4), 2);
        assert_eq!(auto_audio_analysis_threads(16, 4), 2);
        assert_eq!(auto_audio_analysis_threads(7, 16), 1);
        assert_eq!(auto_audio_analysis_threads(8, 3), 1);
        assert_eq!(auto_audio_analysis_threads(4, 64), 1);
    }

    #[test]
    fn pcm_click_track_detects_beats_and_bpm() {
        let samples = synth_clicks(44_100, 6.0, 120.0, 20_000.0);
        let result = analyze_pcm_window(&samples, 44_100, -12.0).expect("beats detected");
        assert!(result.beat_times.len() >= 8);
        assert!(
            (result.detected_bpm - 120.0).abs() < 3.0,
            "bpm={}",
            result.detected_bpm
        );
        assert!(result.onset_times.len() >= 8);
        assert!(!result.spectral_map.is_empty());
        assert!(result.rms_db < 0.0);
        // Beat times are strictly increasing.
        assert!(result.beat_times.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn silence_and_non_percussive_return_none() {
        let silence = vec![0i16; 44_100 * 3];
        assert!(analyze_pcm_window(&silence, 44_100, 0.0).is_none());

        // Constant tone (exact FFT bin frequency so consecutive frames have
        // identical spectra): only the initial attack can produce an onset.
        let bin_freq = 10.0 * 44_100.0 / 1024.0;
        let tone: Vec<i16> = (0..44_100 * 3)
            .map(|i| {
                let t = i as f64 / 44_100.0;
                ((t * bin_freq * 2.0 * std::f64::consts::PI).sin() * 8000.0) as i16
            })
            .collect();
        assert!(analyze_pcm_window(&tone, 44_100, -12.0).is_none());
    }

    #[test]
    fn track_beats_handles_sparse_and_periodic_onsets() {
        assert!(track_beats(&[0.0, 0.5, 1.0]).is_none());
        let onsets: Vec<f64> = (0..10).map(|i| i as f64 * 0.5).collect();
        let beats = track_beats(&onsets).expect("beats");
        assert_eq!(beats.len(), 10);
        assert!((beats[1] - 0.5).abs() < 1e-9);
    }

    #[test]
    fn json_builders_match_java_shapes() {
        let mut spectral = Vec::new();
        for frame in 0..200 {
            let mut chroma = [0.0f64; 12];
            chroma[frame % 12] = frame as f64;
            spectral.push((frame as f64 * 1024.0 / 44100.0, chroma));
        }
        let beat_times: Vec<f64> = (0..8).map(|i| 0.5 + i as f64 * 0.5).collect();
        let result = AnalysisResult {
            beat_times: beat_times.clone(),
            detected_bpm: 120.0,
            onset_times: beat_times.clone(),
            spectral_map: spectral,
            rms_db: -14.0,
        };
        let features_json = build_advanced_features_json(&result);
        let features: Value = serde_json::from_str(&features_json).expect("features json");
        let features = features.as_array().expect("array");
        assert_eq!(features.len(), 8);
        assert_eq!(features[0]["beatInBar"], 1);
        assert_eq!(features[1]["beatInBar"], 2);
        assert_eq!(features[4]["beatInBar"], 1);
        assert_eq!(features[4]["barNumber"], 1);
        assert_eq!(
            features[0]["spectral"].as_array().map(|a| a.len()),
            Some(12)
        );
        assert!(features[0]["strength"].as_f64().unwrap_or(0.0) >= 0.5);

        let metadata_json = build_beat_metadata(&beat_times, 120, 60);
        let metadata: Value = serde_json::from_str(&metadata_json).expect("metadata json");
        let metadata = metadata.as_array().expect("array");
        assert_eq!(metadata.len(), 8);
        assert_eq!(metadata[0]["strength"].as_f64(), Some(1.0));
        assert_eq!(metadata[2]["strength"].as_f64(), Some(0.7));
        assert_eq!(metadata[1]["strength"].as_f64(), Some(0.5));
        assert_eq!(metadata[0]["relativePosition"].as_f64(), Some(0.125));
        assert_eq!(metadata[7]["relativePosition"].as_f64(), Some(1.0));

        let similar_json = build_similarity_graph(&beat_times, 120);
        let similar: Value = serde_json::from_str(&similar_json).expect("similar json");
        let entries = similar.as_object().expect("object");
        assert_eq!(entries.len(), 8);
        let first = entries["0"].as_array().expect("list");
        assert!(!first.is_empty());
        assert!(first.len() <= 10);
        assert!(!first.iter().any(|v| v.as_u64() == Some(0)));

        // Empty beat list matches Java empty-data markers.
        assert_eq!(build_similarity_graph(&[], 0), "{}");
        let empty_meta: Value =
            serde_json::from_str(&build_beat_metadata(&[], 0, 30)).expect("meta");
        assert_eq!(empty_meta.as_array().map(|a| a.len()), Some(0));

        let _ = floor_spectral(&result.spectral_map, 1.01).expect("floor");
        assert!(floor_spectral(&result.spectral_map, -1.0).is_none());
    }

    #[test]
    fn analysis_ready_checks_blob_and_counts() {
        let beat = encode_json_blob("[0.5,1.0]");
        let similar = encode_json_blob("{\"0\":[1]}");
        assert!(is_analysis_ready(
            "COMPLETED",
            beat.as_ref(),
            similar.as_ref(),
            Some(120.0),
            Some(2)
        ));
        assert!(!is_analysis_ready(
            "PENDING",
            beat.as_ref(),
            similar.as_ref(),
            Some(120.0),
            Some(2)
        ));
        assert!(!is_analysis_ready(
            "COMPLETED",
            beat.as_ref(),
            similar.as_ref(),
            Some(0.0),
            Some(0)
        ));
        assert!(!is_analysis_ready(
            "COMPLETED",
            beat.as_ref(),
            similar.as_ref(),
            None,
            Some(2)
        ));
        let blank = encode_json_blob("   ");
        assert!(!is_analysis_ready(
            "COMPLETED",
            blank.as_ref(),
            similar.as_ref(),
            Some(120.0),
            Some(2)
        ));
        // GzipJsonConverter roundtrip.
        assert_eq!(
            gzip_convert_decode(beat.as_ref()).as_deref(),
            Some("[0.5,1.0]")
        );
    }

    #[test]
    fn find_beat_index_matches_java_binary_search() {
        let beats = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(find_beat_index_at_time(&beats, 0.0), Some(0));
        assert_eq!(find_beat_index_at_time(&beats, 1.4), Some(0));
        assert_eq!(find_beat_index_at_time(&beats, 1.6), Some(1));
        assert_eq!(find_beat_index_at_time(&beats, 3.0), Some(2));
        assert_eq!(find_beat_index_at_time(&beats, 99.0), Some(3));
        assert_eq!(find_beat_index_at_time(&[], 1.0), None);
    }
}
