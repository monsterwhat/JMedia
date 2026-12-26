//! Video conversion engine (port of `Services/VideoConversionService.java`):
//! permanent transcoding to H.264/HEVC/AV1 MP4/MKV with hardware encoder
//! attempts (GPU scheduler leases, per-encoder fallback to software and failure
//! tracking), HDR-to-SDR tone mapping, batch queues, deferred finalize while
//! streaming, image-subtitle extraction and permanent audio remux.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, VideoRow};
use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::gpu_scheduler::GpuLease;
use crate::hdr_tone_map::HdrToneMapService;

const ORIGINAL_SUFFIX: &str = ".original";
const MP4_COMPATIBLE_AUDIO_CODECS: &[&str] = &["aac", "mp3", "opus", "vorbis", "ac3", "eac3"];
const TEXT_SUBTITLE_CODECS: &[&str] = &["subrip", "ass", "ssa", "mov_text", "text"];
const AUDIO_REMUX_COPY_CODECS: &[&str] = &["aac", "mp3", "flac"];
const AUDIO_REMUX_FAILED_COOLDOWN_MS: i64 = 30 * 60 * 1000;
const FFMPEG_STALL_TIMEOUT_MS: u64 = 15 * 60 * 1000;
const QUEUED_JOB_TTL_MS: i64 = 60 * 60 * 1000;
const PENDING_FINALIZE_TTL_MS: i64 = 2 * 60 * 60 * 1000;
const BATCH_TTL_MS: i64 = 30 * 60 * 1000;
const COMPLETED_JOB_TTL_MS: i64 = 5 * 60 * 1000;

static TIME_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"time=(\d+):(\d+):(\d+)\.(\d+)").expect("ffmpeg time regex"));
static FRAME_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"frame=\s*(\d+)").expect("ffmpeg frame regex"));

fn parse_frame_rate(raw: &str) -> f64 {
    let raw = raw.trim();
    if raw.is_empty() {
        return 0.0;
    }
    if let Some((num, den)) = raw.split_once('/') {
        let num = num.trim().parse::<f64>().unwrap_or(0.0);
        let den = den.trim().parse::<f64>().unwrap_or(0.0);
        if num > 0.0 && den > 0.0 {
            return num / den;
        }
        return 0.0;
    }
    raw.parse::<f64>().unwrap_or(0.0)
}

fn progress_from_frame(frame: f64, total_frames: f64) -> Option<f64> {
    if !frame.is_finite() || !total_frames.is_finite() || frame < 0.0 || total_frames <= 0.0 {
        return None;
    }
    Some((frame * 100.0 / total_frames).clamp(0.0, 99.0))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub const DEFAULT_MIN_SAVINGS_PERCENT: i64 = 5;
pub const DEFAULT_MIN_SAVINGS_BYTES: i64 = 25 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct ConversionOptions {
    pub target_codec: String,
    pub target_container: String,
    pub target_audio_codec: String,
    pub crf: i64,
    pub preset: Option<String>,
    pub max_height: i64,
    pub keep_original: bool,
    /// When true, validate the produced file (streams, duration, colour/HDR,
    /// packet scan and size savings) before replacing the input.
    pub verify_output: bool,
    pub min_savings_percent: i64,
    pub min_savings_bytes: i64,
}

impl Default for ConversionOptions {
    fn default() -> Self {
        Self::defaults()
    }
}

impl ConversionOptions {
    pub fn defaults() -> Self {
        Self {
            target_codec: "h264".to_string(),
            target_container: "mp4".to_string(),
            target_audio_codec: "aac".to_string(),
            crf: 23,
            preset: None,
            max_height: 0,
            keep_original: true,
            verify_output: false,
            min_savings_percent: DEFAULT_MIN_SAVINGS_PERCENT,
            min_savings_bytes: DEFAULT_MIN_SAVINGS_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

impl JobStatus {
    pub fn name(self) -> &'static str {
        match self {
            JobStatus::Queued => "QUEUED",
            JobStatus::Running => "RUNNING",
            JobStatus::Completed => "COMPLETED",
            JobStatus::Failed => "FAILED",
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub job_id: String,
    pub video_id: i64,
    pub status: JobStatus,
    pub progress_percent: i64,
    pub message: String,
    pub error_message: Option<String>,
    pub start_time: i64,
    pub end_time: i64,
}

#[derive(Debug, Clone)]
pub struct BatchSnapshot {
    pub batch_id: String,
    pub total: i64,
    pub completed: i64,
    pub failed: i64,
    pub remaining: i64,
    pub active: bool,
    pub cancelled: bool,
}

struct JobState {
    status: JobStatus,
    progress_percent: i64,
    message: String,
    error_message: Option<String>,
    end_time: i64,
    options: ConversionOptions,
}

pub struct ConversionJob {
    pub job_id: String,
    pub video_id: i64,
    pub start_time: i64,
    state: Mutex<JobState>,
    cancelled: AtomicBool,
}

impl ConversionJob {
    fn new(job_id: String, video_id: i64) -> Self {
        Self {
            job_id,
            video_id,
            start_time: now_ms(),
            state: Mutex::new(JobState {
                status: JobStatus::Queued,
                progress_percent: 0,
                message: String::new(),
                error_message: None,
                end_time: 0,
                options: ConversionOptions::defaults(),
            }),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn lock(&self) -> MutexGuard<'_, JobState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("VideoConversionService: job state mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    pub fn status(&self) -> JobStatus {
        self.lock().status
    }

    fn set_options(&self, options: ConversionOptions) {
        self.lock().options = options;
    }

    fn options(&self) -> ConversionOptions {
        self.lock().options.clone()
    }

    fn start(&self, message: &str) {
        let mut st = self.lock();
        st.status = JobStatus::Running;
        st.message = message.to_string();
        st.progress_percent = 0;
    }

    fn set_progress(&self, progress_percent: i64, message: &str) {
        let mut st = self.lock();
        st.progress_percent = progress_percent;
        st.message = message.to_string();
    }

    fn set_message(&self, message: &str) {
        self.lock().message = message.to_string();
    }

    fn update_progress(&self, pct: i64, message: &str) {
        let mut st = self.lock();
        st.progress_percent = st.progress_percent.max(pct);
        st.message = message.to_string();
    }

    fn complete(&self, message: &str) {
        let mut st = self.lock();
        st.status = JobStatus::Completed;
        st.progress_percent = 100;
        st.message = message.to_string();
        st.end_time = now_ms();
    }

    fn fail(&self, message: &str) {
        let mut st = self.lock();
        st.status = JobStatus::Failed;
        st.error_message = Some(message.to_string());
        st.end_time = now_ms();
    }

    pub fn snapshot(&self) -> JobSnapshot {
        let st = self.lock();
        JobSnapshot {
            job_id: self.job_id.clone(),
            video_id: self.video_id,
            status: st.status,
            progress_percent: st.progress_percent,
            message: st.message.clone(),
            error_message: st.error_message.clone(),
            start_time: self.start_time,
            end_time: st.end_time,
        }
    }
}

pub struct BatchInfo {
    pub batch_id: String,
    pub video_ids: Vec<i64>,
    pub completed: AtomicI64,
    pub failed: AtomicI64,
    pub active: AtomicBool,
    pub cancelled: AtomicBool,
}

impl BatchInfo {
    fn new(batch_id: String, video_ids: Vec<i64>) -> Self {
        Self {
            batch_id,
            video_ids,
            completed: AtomicI64::new(0),
            failed: AtomicI64::new(0),
            active: AtomicBool::new(true),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn total(&self) -> i64 {
        self.video_ids.len() as i64
    }

    pub fn processed(&self) -> i64 {
        self.completed.load(Ordering::SeqCst) + self.failed.load(Ordering::SeqCst)
    }

    pub fn remaining(&self) -> i64 {
        self.total() - self.processed()
    }

    pub fn snapshot(&self) -> BatchSnapshot {
        BatchSnapshot {
            batch_id: self.batch_id.clone(),
            total: self.total(),
            completed: self.completed.load(Ordering::SeqCst),
            failed: self.failed.load(Ordering::SeqCst),
            remaining: self.remaining(),
            active: self.active.load(Ordering::SeqCst),
            cancelled: self.cancelled.load(Ordering::SeqCst),
        }
    }
}

#[derive(Clone)]
struct PendingFinalize {
    input_path: PathBuf,
    temp_output: PathBuf,
    output_path: PathBuf,
    keep_original: bool,
    target_container: Option<String>,
    created_at: i64,
}

/// RAII marker for an active FFmpeg streaming process (prevents swapping a
/// converted file underneath a live stream; finalized on next stream open).
pub struct StreamLease {
    streams: Arc<Mutex<HashMap<i64, usize>>>,
    video_id: i64,
}

impl Drop for StreamLease {
    fn drop(&mut self) {
        let mut streams = match self.streams.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(count) = streams.get_mut(&self.video_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                streams.remove(&self.video_id);
            }
        }
    }
}

struct JobStart {
    job: Option<Arc<ConversionJob>>,
    created: bool,
}

pub struct VideoConversionService {
    jobs: Mutex<HashMap<String, Arc<ConversionJob>>>,
    video_to_job: Mutex<HashMap<i64, String>>,
    batches: Mutex<HashMap<String, Arc<BatchInfo>>>,
    audio_remux_last_failure: Mutex<HashMap<i64, i64>>,
    pending_finalizes: Mutex<HashMap<i64, PendingFinalize>>,
    finalize_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    pending_queue: Mutex<VecDeque<i64>>,
    pending_batch_options: Mutex<HashMap<i64, ConversionOptions>>,
    cancelled_queue_videos: Mutex<HashSet<i64>>,
    workflow_pending_cleanup: Mutex<Vec<PathBuf>>,
    queue_processing: AtomicBool,
    conversion_lock: tokio::sync::Mutex<()>,
    job_create_lock: tokio::sync::Mutex<()>,
    active_streams: Arc<Mutex<HashMap<i64, usize>>>,
}

impl Default for VideoConversionService {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoConversionService {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            video_to_job: Mutex::new(HashMap::new()),
            batches: Mutex::new(HashMap::new()),
            audio_remux_last_failure: Mutex::new(HashMap::new()),
            pending_finalizes: Mutex::new(HashMap::new()),
            finalize_locks: Mutex::new(HashMap::new()),
            pending_queue: Mutex::new(VecDeque::new()),
            pending_batch_options: Mutex::new(HashMap::new()),
            cancelled_queue_videos: Mutex::new(HashSet::new()),
            workflow_pending_cleanup: Mutex::new(Vec::new()),
            queue_processing: AtomicBool::new(false),
            conversion_lock: tokio::sync::Mutex::new(()),
            job_create_lock: tokio::sync::Mutex::new(()),
            active_streams: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    // ---------------------------------------------------------------- stream activity leases

    pub fn begin_stream(&self, video_id: i64) -> StreamLease {
        {
            let mut streams = self.streams_lock();
            *streams.entry(video_id).or_insert(0) += 1;
        }
        StreamLease {
            streams: Arc::clone(&self.active_streams),
            video_id,
        }
    }

    fn streams_lock(&self) -> MutexGuard<'_, HashMap<i64, usize>> {
        match self.active_streams.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("VideoConversionService: stream lease map poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    pub fn has_active_transcodes_for_video(&self, video_id: i64) -> bool {
        self.streams_lock().get(&video_id).copied().unwrap_or(0) > 0
    }

    // ---------------------------------------------------------------- job lookup

    pub fn get_job_status(&self, job_id: &str) -> Option<Arc<ConversionJob>> {
        match self.jobs.lock() {
            Ok(g) => g.get(job_id).cloned(),
            Err(poisoned) => poisoned.into_inner().get(job_id).cloned(),
        }
    }

    pub fn get_batch_info(&self, batch_id: &str) -> Option<Arc<BatchInfo>> {
        match self.batches.lock() {
            Ok(g) => g.get(batch_id).cloned(),
            Err(poisoned) => poisoned.into_inner().get(batch_id).cloned(),
        }
    }

    pub fn cancel_job(&self, job_id: &str) -> bool {
        if let Some(job) = self.get_job_status(job_id) {
            job.cancel();
            true
        } else {
            false
        }
    }

    pub fn cancel_video_job(&self, video_id: i64) -> Option<String> {
        let job_id = match self.video_to_job.lock() {
            Ok(g) => g.get(&video_id).cloned(),
            Err(poisoned) => poisoned.into_inner().get(&video_id).cloned(),
        }?;
        self.cancel_job(&job_id);
        Some(job_id)
    }

    /// Cancel a batch and all of its active/queued jobs. Returns true when the
    /// batch exists.
    pub fn cancel_batch(&self, batch_id: &str) -> bool {
        let Some(batch) = self.get_batch_info(batch_id) else {
            return false;
        };
        batch.cancelled.store(true, Ordering::SeqCst);
        match self.cancelled_queue_videos.lock() {
            Ok(mut q) => {
                for id in &batch.video_ids {
                    q.insert(*id);
                }
            }
            Err(poisoned) => {
                let mut q = poisoned.into_inner();
                for id in &batch.video_ids {
                    q.insert(*id);
                }
            }
        }
        for video_id in &batch.video_ids {
            self.cancel_video_job(*video_id);
        }
        true
    }

    fn is_mp4_file(video: &VideoRow) -> bool {
        if let Some(container) = video.container.as_deref()
            && container.to_lowercase().contains("mp4")
        {
            return true;
        }
        video
            .path
            .as_deref()
            .map(|p| p.to_lowercase().ends_with(".mp4"))
            .unwrap_or(false)
    }

    fn pending_finalize_exists(&self, video_id: i64) -> bool {
        match self.pending_finalizes.lock() {
            Ok(g) => g.contains_key(&video_id),
            Err(poisoned) => poisoned.into_inner().contains_key(&video_id),
        }
    }

    async fn create_or_get_job(&self, state: &AppState, video_id: i64) -> JobStart {
        let _create_guard = self.job_create_lock.lock().await;
        let existing_job_id = {
            let video_to_job = match self.video_to_job.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            video_to_job.get(&video_id).cloned()
        };
        if let Some(job_id) = &existing_job_id
            && let Some(existing) = self.get_job_status(job_id)
            && matches!(existing.status(), JobStatus::Queued | JobStatus::Running)
        {
            return JobStart {
                job: Some(existing),
                created: false,
            };
        }
        let Ok(video) = video_repo::find_video(&state.video_db, video_id).await else {
            return JobStart {
                job: None,
                created: false,
            };
        };
        let Some(video) = video else {
            return JobStart {
                job: None,
                created: false,
            };
        };
        if let Some(job_id) = &existing_job_id
            && let Some(existing) = self.get_job_status(job_id)
            && existing.status() == JobStatus::Completed
            && (Self::is_mp4_file(&video) || self.pending_finalize_exists(video_id))
        {
            return JobStart {
                job: Some(existing),
                created: false,
            };
        }
        let job_id = format!("conv-{video_id}-{}", now_ms());
        let job = Arc::new(ConversionJob::new(job_id.clone(), video_id));
        match self.jobs.lock() {
            Ok(mut g) => {
                g.insert(job_id.clone(), job.clone());
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(job_id.clone(), job.clone());
            }
        }
        match self.video_to_job.lock() {
            Ok(mut g) => {
                g.insert(video_id, job_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(video_id, job_id);
            }
        }
        JobStart {
            job: Some(job),
            created: true,
        }
    }

    // ---------------------------------------------------------------- batch queue

    pub fn start_batch_conversion(
        self: &Arc<Self>,
        state: &AppState,
        video_ids: Option<Vec<i64>>,
        options: Option<ConversionOptions>,
    ) -> Option<String> {
        let video_ids = video_ids.filter(|ids| !ids.is_empty())?;
        let batch_id = format!("batch-{}", now_ms());
        let mut seen: HashSet<i64> = HashSet::new();
        let mut unique_ids: Vec<i64> = Vec::new();
        for id in video_ids {
            if seen.insert(id) {
                unique_ids.push(id);
            }
        }
        let batch = Arc::new(BatchInfo::new(batch_id.clone(), unique_ids.clone()));
        match self.batches.lock() {
            Ok(mut g) => {
                g.insert(batch_id.clone(), batch);
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(batch_id.clone(), batch);
            }
        }
        for id in unique_ids {
            let active = {
                let mapping = match self.video_to_job.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                mapping
                    .get(&id)
                    .and_then(|jid| self.get_job_status(jid))
                    .map(|job| matches!(job.status(), JobStatus::Queued | JobStatus::Running))
                    .unwrap_or(false)
            };
            if active {
                continue;
            }
            let already_pending = {
                let queue = match self.pending_queue.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                queue.contains(&id)
            };
            if !already_pending {
                match self.pending_queue.lock() {
                    Ok(mut g) => g.push_back(id),
                    Err(poisoned) => poisoned.into_inner().push_back(id),
                }
                if let Some(opts) = &options {
                    match self.pending_batch_options.lock() {
                        Ok(mut g) => {
                            g.insert(id, opts.clone());
                        }
                        Err(poisoned) => {
                            poisoned.into_inner().insert(id, opts.clone());
                        }
                    }
                }
            }
        }
        self.kick_batch_queue(state);
        Some(batch_id)
    }

    fn kick_batch_queue(self: &Arc<Self>, state: &AppState) {
        if self.queue_processing.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = Arc::clone(self);
        let state_clone = state.clone();
        tokio::spawn(async move {
            this.run_batch_loop(state_clone).await;
        });
    }

    fn queue_empty(&self) -> bool {
        match self.pending_queue.lock() {
            Ok(g) => g.is_empty(),
            Err(poisoned) => poisoned.into_inner().is_empty(),
        }
    }

    async fn run_batch_loop(self: Arc<Self>, state: AppState) {
        loop {
            let next = match self.pending_queue.lock() {
                Ok(mut g) => g.pop_front(),
                Err(poisoned) => poisoned.into_inner().pop_front(),
            };
            let Some(video_id) = next else {
                self.queue_processing.store(false, Ordering::SeqCst);
                if !self.queue_empty()
                    && self
                        .queue_processing
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    continue;
                }
                break;
            };
            let cancelled_queued = match self.cancelled_queue_videos.lock() {
                Ok(mut g) => g.remove(&video_id),
                Err(poisoned) => poisoned.into_inner().remove(&video_id),
            };
            if cancelled_queued {
                match self.pending_batch_options.lock() {
                    Ok(mut g) => {
                        g.remove(&video_id);
                    }
                    Err(poisoned) => {
                        poisoned.into_inner().remove(&video_id);
                    }
                }
                info!(
                    "Skipping cancelled queued conversion for video {}",
                    video_id
                );
                continue;
            }
            let options = match self.pending_batch_options.lock() {
                Ok(mut g) => g.remove(&video_id),
                Err(poisoned) => poisoned.into_inner().remove(&video_id),
            };
            let guard = self.conversion_lock.lock().await;
            let start = self.create_or_get_job(&state, video_id).await;
            if let Some(job) = start.job {
                if start.created {
                    if let Some(opts) = options {
                        job.set_options(opts);
                    }
                    let mut missing_video = false;
                    match video_repo::find_video(&state.video_db, video_id).await {
                        Ok(Some(video)) => {
                            if let Err(e) = self.run_conversion(&state, &job, &video).await {
                                error!("Conversion failed for video {}: {}", video_id, e);
                                job.fail(&e);
                            }
                        }
                        Ok(None) => {
                            // Java leaves the freshly created job QUEUED and does not
                            // count it toward the batch when the row disappeared.
                            missing_video = true;
                        }
                        Err(e) => {
                            error!("Conversion failed for video {}: {}", video_id, e);
                            job.fail(&e.to_string());
                        }
                    }
                    if !missing_video {
                        self.update_batch_for_video(video_id, job.status());
                    }
                } else {
                    self.update_batch_for_video(video_id, job.status());
                }
            }
            drop(guard);
        }
    }

    fn update_batch_for_video(&self, video_id: i64, status: JobStatus) {
        let mut batches = match self.batches.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut to_remove: Vec<String> = Vec::new();
        for (batch_key, batch) in batches.iter() {
            if !batch.active.load(Ordering::SeqCst) || batch.cancelled.load(Ordering::SeqCst) {
                continue;
            }
            if batch.video_ids.contains(&video_id) {
                if status == JobStatus::Completed {
                    batch.completed.fetch_add(1, Ordering::SeqCst);
                } else if status == JobStatus::Failed {
                    batch.failed.fetch_add(1, Ordering::SeqCst);
                }
                if batch.processed() >= batch.total() {
                    batch.active.store(false, Ordering::SeqCst);
                    to_remove.push(batch_key.clone());
                }
                break;
            }
        }
        for key in to_remove {
            batches.remove(&key);
        }
    }

    // ---------------------------------------------------------------- public conversion entry points

    pub async fn start_conversion(
        self: &Arc<Self>,
        state: &AppState,
        video_id: i64,
        options: ConversionOptions,
    ) -> Option<Arc<ConversionJob>> {
        let start = self.create_or_get_job(state, video_id).await;
        let job = start.job?;
        if !start.created {
            return Some(job);
        }
        job.set_options(options);
        let this = Arc::clone(self);
        let state_clone = state.clone();
        let job_clone = Arc::clone(&job);
        tokio::spawn(async move {
            let guard = this.conversion_lock.lock().await;
            let outcome = match video_repo::find_video(&state_clone.video_db, video_id).await {
                Ok(Some(video)) => this.run_conversion(&state_clone, &job_clone, &video).await,
                Ok(None) => Err(format!("Video {video_id} no longer exists")),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = outcome {
                error!("Conversion failed for video {}: {}", video_id, e);
                job_clone.fail(&e);
            }
            this.update_batch_for_video(video_id, job_clone.status());
            drop(guard);
        });
        Some(job)
    }

    fn is_audio_remux_candidate(video: &VideoRow) -> bool {
        let Some(vc) = video.video_codec.as_deref() else {
            return false;
        };
        let vc = vc.to_lowercase();
        let copyable =
            vc.contains("h264") || vc.contains("avc") || vc.contains("hevc") || vc.contains("h265");
        if !copyable {
            return false;
        }
        let Some(ac) = video.audio_codec.as_deref() else {
            return false;
        };
        let ac = ac.to_lowercase();
        !AUDIO_REMUX_COPY_CODECS.contains(&ac.as_str())
    }

    pub async fn start_audio_remux_if_needed(
        self: &Arc<Self>,
        state: &AppState,
        video_id: i64,
    ) -> Option<Arc<ConversionJob>> {
        let video = match video_repo::find_video(&state.video_db, video_id).await {
            Ok(Some(v)) => v,
            Ok(None) => return None,
            Err(e) => {
                warn!("Audio remux: lookup failed for video {}: {}", video_id, e);
                return None;
            }
        };
        if !Self::is_audio_remux_candidate(&video) {
            return None;
        }
        let last_failure = match self.audio_remux_last_failure.lock() {
            Ok(g) => g.get(&video_id).copied(),
            Err(poisoned) => poisoned.into_inner().get(&video_id).copied(),
        };
        if let Some(last) = last_failure {
            let now = now_ms();
            if now - last < AUDIO_REMUX_FAILED_COOLDOWN_MS {
                debug!(
                    "Skipping audio remux for video {} (failed {}ms ago, cooldown active)",
                    video_id,
                    now - last
                );
                return None;
            }
        }
        let start = self.create_or_get_job(state, video_id).await;
        let job = start.job?;
        if !start.created {
            return Some(job);
        }
        let this = Arc::clone(self);
        let state_clone = state.clone();
        let job_clone = Arc::clone(&job);
        tokio::spawn(async move {
            let guard = this.conversion_lock.lock().await;
            if let Err(e) = this.run_audio_remux(&state_clone, &job_clone, &video).await {
                error!("Audio remux failed for video {}: {}", video_id, e);
                job_clone.fail(&e);
                match this.audio_remux_last_failure.lock() {
                    Ok(mut g) => {
                        g.insert(video_id, now_ms());
                    }
                    Err(poisoned) => {
                        poisoned.into_inner().insert(video_id, now_ms());
                    }
                }
                this.update_batch_for_video(video_id, job_clone.status());
            }
            drop(guard);
        });
        Some(job)
    }

    // ---------------------------------------------------------------- helpers

    async fn license_path_value(state: &AppState) -> Option<String> {
        match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.video_library_path.filter(|p| !p.trim().is_empty()),
            Err(e) => {
                warn!(
                    "VideoConversionService: could not read video library path setting: {}",
                    e
                );
                None
            }
        }
    }

    pub(crate) async fn resolve_video_input_path(
        state: &AppState,
        video: &VideoRow,
    ) -> Result<PathBuf, String> {
        let library_path = Self::license_path_value(state).await;
        let Some(raw_path) = video.path.as_deref() else {
            return Err("Video has no file path".to_string());
        };
        let raw = PathBuf::from(raw_path);
        let input_path = if raw.is_absolute() {
            raw
        } else if let Some(lib) = library_path {
            Path::new(&lib).join(&raw)
        } else {
            raw
        };
        if !tokio::fs::metadata(&input_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err(format!("Input file not found: {}", input_path.display()));
        }
        Ok(input_path)
    }

    /// Compute the input, final output and hidden temp-output paths for a
    /// conversion. Shared with the optimizer job planner so persisted paths
    /// match what `run_conversion` actually uses.
    pub(crate) async fn plan_conversion_paths(
        state: &AppState,
        video: &VideoRow,
        options: &ConversionOptions,
    ) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        let input_path = Self::resolve_video_input_path(state, video).await?;
        let input_file_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let base_name = match video.filename.as_deref() {
            Some(filename) => Self::strip_extension(filename),
            None => Self::strip_extension(&input_file_name),
        };
        let output_ext = options.target_container.to_lowercase();
        let parent = input_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut output_path = parent.join(format!("{base_name}.{output_ext}"));
        if tokio::fs::metadata(&output_path).await.is_ok()
            && Self::normalize_key(&output_path) != Self::normalize_key(&input_path)
        {
            output_path = parent.join(format!("{base_name}-{}.{output_ext}", video.id));
        }
        let temp_output = parent.join(format!(".{base_name}.tmp.{output_ext}"));
        Ok((input_path, output_path, temp_output))
    }

    fn strip_extension(name: &str) -> String {
        match name.rsplit_once('.') {
            Some((base, ext)) if !ext.is_empty() && !ext.contains('.') => base.to_string(),
            _ => name.to_string(),
        }
    }

    fn software_encoder(target_codec: &str) -> &'static str {
        if target_codec.starts_with("hevc") {
            "libx265"
        } else if target_codec.starts_with("av1") {
            "libsvtav1"
        } else {
            "libx264"
        }
    }

    async fn ffmpeg_path(state: &AppState) -> Result<String, String> {
        match state.ffmpeg.find_ffmpeg_executable().await {
            Some(path) => Ok(path),
            None => Err("FFmpeg not found. Please install FFmpeg and restart.".to_string()),
        }
    }

    fn normalize_key(path: &Path) -> String {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut text = abs.to_string_lossy().replace('/', "\\");
        if cfg!(windows) {
            text = text.to_lowercase();
        }
        while text.contains("\\\\") && !text.starts_with("\\\\") {
            text = text.replace("\\\\", "\\");
        }
        text
    }

    async fn backup_path_for(input: &Path) -> PathBuf {
        let file_name = input
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent = input.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut candidate = parent.join(format!("{file_name}{ORIGINAL_SUFFIX}"));
        let mut n = 1usize;
        while tokio::fs::metadata(&candidate).await.is_ok() {
            candidate = parent.join(format!("{file_name}{ORIGINAL_SUFFIX}.{n}"));
            n += 1;
        }
        candidate
    }

    async fn move_with_retry(from: &Path, to: &Path) -> Result<(), String> {
        let max_attempts = 3;
        for attempt in 0..max_attempts {
            match tokio::fs::rename(from, to).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!(
                        "Failed to move {} to {} (attempt {}/{}): {}",
                        from.display(),
                        to.display(),
                        attempt + 1,
                        max_attempts,
                        e
                    );
                    if attempt == max_attempts - 1 {
                        return Err(e.to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        Ok(())
    }

    async fn move_temp_to_final(temp_output: &Path, output_path: &Path) -> Result<(), String> {
        let max_attempts = 3;
        for attempt in 0..max_attempts {
            if tokio::fs::metadata(output_path).await.is_ok()
                && let Err(e) = tokio::fs::remove_file(output_path).await
            {
                warn!(
                    "Failed to remove existing output file {} before move: {}",
                    output_path.display(),
                    e
                );
            }
            match tokio::fs::rename(temp_output, output_path).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!(
                        "Failed to move temp output to final (attempt {}/{}): {}",
                        attempt + 1,
                        max_attempts,
                        e
                    );
                    if attempt < max_attempts - 1 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    } else {
                        return Err(e.to_string());
                    }
                }
            }
        }
        Ok(())
    }

    async fn delete_file_with_retry(path: &Path) -> bool {
        let max_attempts = 3;
        for attempt in 0..max_attempts {
            match tokio::fs::remove_file(path).await {
                Ok(()) => {
                    info!("Deleted original file: {}", path.display());
                    return true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    info!("Deleted original file: {}", path.display());
                    return true;
                }
                Err(e) => {
                    warn!(
                        "Failed to delete original file (attempt {}/{}): {}",
                        attempt + 1,
                        max_attempts,
                        e
                    );
                    if attempt < max_attempts - 1 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            }
        }
        warn!(
            "Could not delete original file after {} attempts: {}",
            max_attempts,
            path.display()
        );
        false
    }

    // ---------------------------------------------------------------- probing helpers

    async fn probe_subtitle_streams(ffprobe_path: &str, input: &Path) -> (Vec<usize>, Vec<usize>) {
        let cmd = Command::new(ffprobe_path)
            .args([
                "-v",
                "error",
                "-select_streams",
                "s",
                "-show_entries",
                "stream=index,codec_name",
                "-of",
                "csv=p=0",
            ])
            .arg(input)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let output = match tokio::time::timeout(Duration::from_secs(30), cmd).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                warn!("Failed to probe subtitle streams: {}", e);
                return (Vec::new(), Vec::new());
            }
            Err(_) => {
                warn!("FFprobe subtitle probe timed out for: {}", input.display());
                return (Vec::new(), Vec::new());
            }
        };
        if !output.status.success() {
            warn!(
                "FFprobe subtitle probe failed (exit {}), skipping subtitle mapping",
                output.status.code().unwrap_or(-1)
            );
            return (Vec::new(), Vec::new());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut text_streams = Vec::new();
        let mut image_streams = Vec::new();
        let mut subtitle_type_index = 0usize;
        for line in stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((_, codec)) = line.split_once(',') else {
                continue;
            };
            let codec = codec.to_lowercase();
            if TEXT_SUBTITLE_CODECS.contains(&codec.as_str()) {
                text_streams.push(subtitle_type_index);
            } else {
                image_streams.push(subtitle_type_index);
            }
            subtitle_type_index += 1;
        }
        debug!(
            "Found {} text and {} image subtitle stream(s) in {}",
            text_streams.len(),
            image_streams.len(),
            input.display()
        );
        (text_streams, image_streams)
    }

    async fn probe_source_video(ffprobe_path: &str, input: &Path) -> SourceVideoInfo {
        let cmd = Command::new(ffprobe_path)
            .args([
                "-v",
                "error",
                "-select_streams",
                "V:0",
                "-show_entries",
                "stream=pix_fmt,color_transfer,color_primaries,color_space,avg_frame_rate,r_frame_rate",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(input)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let output = match tokio::time::timeout(Duration::from_secs(30), cmd).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                warn!("Failed to probe video stream of {}: {}", input.display(), e);
                return SourceVideoInfo::default();
            }
            Err(_) => {
                warn!("FFprobe video probe timed out for: {}", input.display());
                return SourceVideoInfo::default();
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut values: HashMap<String, String> = HashMap::new();
        for line in stdout.lines() {
            let line = line.trim();
            if let Some((k, v)) = line.split_once('=')
                && !k.is_empty()
            {
                values.insert(k.to_string(), v.to_string());
            }
        }
        let avg_rate = values
            .get("avg_frame_rate")
            .map(|v| parse_frame_rate(v))
            .unwrap_or(0.0);
        let r_rate = values
            .get("r_frame_rate")
            .map(|v| parse_frame_rate(v))
            .unwrap_or(0.0);
        SourceVideoInfo {
            pix_fmt: values.get("pix_fmt").cloned(),
            color_transfer: values.get("color_transfer").cloned(),
            color_primaries: values.get("color_primaries").cloned(),
            color_space: values.get("color_space").cloned(),
            frame_rate: if avg_rate > 0.0 { avg_rate } else { r_rate },
        }
    }

    async fn probe_audio_tracks(input: &Path) -> Vec<ConversionAudioTrack> {
        match jmedia_video::probe::ffprobe(input).await {
            Some(info) => info
                .audio_tracks
                .into_iter()
                .map(|t| ConversionAudioTrack {
                    codec: t.codec,
                    channels: t.channels,
                    is_default: t.is_default,
                })
                .collect(),
            None => {
                warn!(
                    "Failed to probe audio tracks for conversion: {}",
                    input.display()
                );
                Vec::new()
            }
        }
    }

    // ---------------------------------------------------------------- command building

    fn build_scale_filter(
        hardware_decoder: Option<&str>,
        video_encoder: &str,
        target_height: i64,
        resolution: Option<&str>,
        gpu_format: &str,
    ) -> Option<String> {
        if target_height <= 0 {
            return None;
        }
        let mut w = 1920i64;
        let mut h = 1080i64;
        if let Some(res) = resolution
            && res.contains('x')
        {
            let parts: Vec<&str> = res.split('x').collect();
            if parts.len() >= 2
                && let (Ok(wi), Ok(hi)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>())
            {
                w = wi;
                h = hi;
            }
        }
        if h > 0 && target_height >= h {
            return None;
        }
        let aspect = w as f64 / h as f64;
        let mut target_h = target_height;
        let mut target_w = (target_h as f64 * aspect).round() as i64;
        if target_w % 2 != 0 {
            target_w -= 1;
        }
        if target_h % 2 != 0 {
            target_h -= 1;
        }
        let decoder = hardware_decoder.unwrap_or("");
        let decoder_is_cuda = decoder.contains("cuvid");
        let decoder_is_qsv = decoder.contains("qsv");
        let decoder_is_vaapi = decoder.contains("vaapi");
        let decoder_is_amf = decoder.contains("amf");
        let decoder_is_videotoolbox = decoder.contains("videotoolbox");
        let encoder_is_nvenc = video_encoder.contains("nvenc");
        let encoder_is_qsv = video_encoder.contains("qsv");
        let encoder_is_vaapi = video_encoder.contains("vaapi");
        let encoder_is_amf = video_encoder.contains("amf");
        let encoder_is_videotoolbox = video_encoder.contains("videotoolbox");
        if decoder_is_cuda && encoder_is_nvenc {
            return Some(format!(
                "scale_cuda={target_w}:{target_h}:format={gpu_format}"
            ));
        }
        if decoder_is_qsv && encoder_is_qsv {
            return Some(format!(
                "scale_qsv={target_w}:{target_h}:format={gpu_format}"
            ));
        }
        if decoder_is_vaapi && encoder_is_vaapi {
            return Some(format!(
                "scale_vaapi={target_w}:{target_h}:format={gpu_format}"
            ));
        }
        if decoder_is_amf && encoder_is_amf {
            return Some(format!(
                "vpp_amf=w={target_w}:h={target_h}:format={gpu_format}"
            ));
        }
        if decoder_is_videotoolbox && encoder_is_videotoolbox {
            return Some(format!("scale={target_w}:{target_h}"));
        }
        Some(format!("scale={target_w}:{target_h}"))
    }

    fn build_format_filter(
        hardware_decoder: Option<&str>,
        video_encoder: Option<&str>,
        resolution: Option<&str>,
        gpu_format: &str,
    ) -> Option<String> {
        let hardware_decoder = hardware_decoder?;
        let video_encoder = video_encoder?;
        let mut w = 1920i64;
        let mut h = 1080i64;
        if let Some(res) = resolution
            && res.contains('x')
        {
            let parts: Vec<&str> = res.split('x').collect();
            if parts.len() >= 2
                && let (Ok(wi), Ok(hi)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>())
            {
                w = wi;
                h = hi;
            }
        }
        let decoder_is_cuda = hardware_decoder.contains("cuvid");
        let encoder_is_nvenc = video_encoder.contains("nvenc");
        let decoder_is_qsv = hardware_decoder.contains("qsv");
        let encoder_is_qsv = video_encoder.contains("qsv");
        let decoder_is_vaapi = hardware_decoder.contains("vaapi");
        let encoder_is_vaapi = video_encoder.contains("vaapi");
        let decoder_is_amf = hardware_decoder.contains("amf");
        let encoder_is_amf = video_encoder.contains("amf");
        if decoder_is_cuda && encoder_is_nvenc {
            return Some(format!("scale_cuda={w}:{h}:format={gpu_format}"));
        }
        if decoder_is_qsv && encoder_is_qsv {
            return Some(format!("scale_qsv={w}:{h}:format={gpu_format}"));
        }
        if decoder_is_vaapi && encoder_is_vaapi {
            return Some(format!("scale_vaapi={w}:{h}:format={gpu_format}"));
        }
        if decoder_is_amf && encoder_is_amf {
            return Some(format!("vpp_amf=w={w}:h={h}:format={gpu_format}"));
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_ffmpeg_command(
        state: &AppState,
        ffmpeg_path: &str,
        input_file: &Path,
        temp_output: &Path,
        video: &VideoRow,
        video_encoder: &str,
        is_hardware_attempt: bool,
        hardware_decoder: Option<&str>,
        preset: &str,
        text_subtitle_streams: &[usize],
        options: &ConversionOptions,
        gpu_lease: Option<&GpuLease>,
        source: &SourceVideoInfo,
        audio_tracks: &[ConversionAudioTrack],
    ) -> Result<Vec<String>, String> {
        let mut command: Vec<String> = Vec::new();
        command.push(ffmpeg_path.to_string());

        let target_codec = &options.target_codec;
        let is_mkv = options.target_container.eq_ignore_ascii_case("mkv");
        let crf = options.crf;
        let max_height = options.max_height;
        let software_encoder = Self::software_encoder(target_codec);
        let ten_bit = keeps_high_bit_depth(target_codec, source);
        let gpu_format = if ten_bit { "p010" } else { "nv12" };

        // True when decoded frames stay on the device (vendor match).
        let hw_frames_on_device = is_hardware_attempt
            && hardware_decoder.is_some_and(|decoder| {
                (decoder.contains("cuvid") && video_encoder.contains("nvenc"))
                    || (decoder.contains("qsv") && video_encoder.contains("qsv"))
                    || (decoder.contains("vaapi") && video_encoder.contains("vaapi"))
                    || (decoder.contains("amf") && video_encoder.contains("amf"))
                    || (decoder.contains("d3d11va") && video_encoder.contains("d3d11va"))
            });
        // Software decode feeding a VAAPI/QSV encoder needs an explicit device
        // and hwupload filter chain.
        let needs_upload_filter = is_hardware_attempt
            && !hw_frames_on_device
            && (video_encoder.contains("qsv") || video_encoder.contains("vaapi"));

        // HW decoder setup (mirrors HlsService / TranscodingService).
        if is_hardware_attempt && let Some(decoder) = hardware_decoder {
            info!(
                "Using hardware-accelerated decoding: {} for codec: {}",
                decoder,
                video.video_codec.as_deref().unwrap_or("null")
            );
            let mut nvidia_index: Option<String> = None;
            let mut qsv_device: Option<String> = None;
            let mut vaapi_device: Option<String> = None;
            let mut amf_index: Option<String> = None;
            if decoder.contains("cuvid") {
                nvidia_index = gpu_lease
                    .and_then(|l| l.device_index())
                    .filter(|i| *i >= 0)
                    .map(|i| i.to_string());
                if nvidia_index.is_none() {
                    nvidia_index = state.ffmpeg.best_nvidia_device_index().await;
                }
            } else if decoder.contains("qsv") {
                qsv_device = gpu_lease.and_then(|l| l.device_path()).map(str::to_string);
                if qsv_device.is_none() {
                    qsv_device = state.ffmpeg.best_qsv_device_path().await;
                }
            } else if decoder.contains("vaapi") {
                vaapi_device = gpu_lease.and_then(|l| l.device_path()).map(str::to_string);
                if vaapi_device.is_none() {
                    vaapi_device = state.ffmpeg.best_vaapi_device_path().await;
                }
            } else if decoder.contains("amf") {
                let amf_gpu = if let Some(lease) = gpu_lease {
                    Some(lease.gpu.clone())
                } else {
                    state.ffmpeg.best_amf_gpu().await
                };
                amf_index = amf_gpu
                    .as_ref()
                    .and_then(|g| g.get("deviceIndex").and_then(serde_json::Value::as_i64))
                    .filter(|i| *i >= 0)
                    .map(|i| i.to_string());
            }
            if decoder.contains("cuvid") {
                command.extend(["-hwaccel", "cuda"].map(String::from));
                if video_encoder.contains("nvenc") {
                    command.extend(["-hwaccel_output_format", "cuda"].map(String::from));
                }
                if let Some(index) = nvidia_index {
                    command.extend(["-hwaccel_device".to_string(), index]);
                }
            } else if decoder.contains("videotoolbox") {
                command.extend(["-hwaccel", "videotoolbox"].map(String::from));
            } else if decoder.contains("qsv") {
                command.extend(["-hwaccel", "qsv"].map(String::from));
                if video_encoder.contains("qsv") {
                    command.extend(["-hwaccel_output_format", "qsv"].map(String::from));
                }
                if let Some(device) = qsv_device {
                    command.extend(["-qsv_device".to_string(), device]);
                }
            } else if decoder.contains("vaapi") {
                command.extend(["-hwaccel", "vaapi"].map(String::from));
                if video_encoder.contains("vaapi") {
                    command.extend(["-hwaccel_output_format", "vaapi"].map(String::from));
                }
                if let Some(device) = vaapi_device {
                    command.extend(["-hwaccel_device".to_string(), device]);
                }
            } else if decoder.contains("amf") {
                command.extend(["-hwaccel", "amf"].map(String::from));
                if video_encoder.contains("amf") {
                    command.extend(["-hwaccel_output_format", "amf"].map(String::from));
                }
                if let Some(index) = amf_index {
                    command.extend(["-hwaccel_device".to_string(), index]);
                }
            } else if decoder.contains("d3d11va") {
                command.extend(["-hwaccel", "d3d11va"].map(String::from));
                if video_encoder.contains("d3d11va") {
                    command.extend(["-hwaccel_output_format", "d3d11"].map(String::from));
                }
            } else if decoder.contains("dxva2") {
                command.extend(["-hwaccel", "dxva2"].map(String::from));
            }
        } else if needs_upload_filter {
            info!(
                "Using hardware encoder {} with software decoding for codec: {}",
                video_encoder,
                video.video_codec.as_deref().unwrap_or("null")
            );
            if video_encoder.contains("qsv") {
                let device = match gpu_lease.and_then(|l| l.device_path()) {
                    Some(path) => Some(path.to_string()),
                    None => state.ffmpeg.best_qsv_device_path().await,
                };
                let hw_device = match device {
                    Some(path) if !path.trim().is_empty() => format!("qsv=hw:{path}"),
                    _ => "qsv=hw".to_string(),
                };
                command.extend([
                    "-init_hw_device".to_string(),
                    hw_device,
                    "-filter_hw_device".to_string(),
                    "hw".to_string(),
                ]);
            } else if video_encoder.contains("vaapi") {
                let device = match gpu_lease.and_then(|l| l.device_path()) {
                    Some(path) => Some(path.to_string()),
                    None => state.ffmpeg.best_vaapi_device_path().await,
                };
                let hw_device = match device {
                    Some(path) if !path.trim().is_empty() => format!("vaapi=va:{path}"),
                    _ => "vaapi=va".to_string(),
                };
                command.extend([
                    "-init_hw_device".to_string(),
                    hw_device,
                    "-filter_hw_device".to_string(),
                    "va".to_string(),
                ]);
            }
        }

        command.extend(["-v", "error", "-hide_banner", "-stats", "-i"].map(String::from));
        command.push(
            std::path::absolute(input_file)
                .unwrap_or_else(|_| input_file.to_path_buf())
                .to_string_lossy()
                .to_string(),
        );
        command.extend(["-map", "0:V", "-c:v"].map(String::from));
        command.push(video_encoder.to_string());

        if video_encoder != software_encoder {
            command.extend(hardware_quality_args(video_encoder, crf, preset, ten_bit));
            if needs_upload_filter {
                if let Some(filter) = build_upload_filter(
                    video_encoder,
                    max_height,
                    video.resolution.as_deref(),
                    ten_bit,
                    gpu_format,
                ) {
                    command.push("-vf".to_string());
                    command.push(filter);
                }
            } else if video_encoder.contains("h264") || video_encoder.contains("hevc") {
                let mut added_gpu_fmt_filter = false;
                if hw_frames_on_device
                    && Self::build_scale_filter(
                        hardware_decoder,
                        video_encoder,
                        max_height,
                        video.resolution.as_deref(),
                        gpu_format,
                    )
                    .is_none()
                {
                    if let Some(fmt_filter) = Self::build_format_filter(
                        hardware_decoder,
                        Some(video_encoder),
                        video.resolution.as_deref(),
                        gpu_format,
                    ) {
                        command.push("-vf".to_string());
                        command.push(fmt_filter);
                        added_gpu_fmt_filter = true;
                    } else {
                        command.push("-vf".to_string());
                        command.push("hwdownload".to_string());
                        added_gpu_fmt_filter = true;
                    }
                }
                if crate::hls::should_write_software_pix_fmt(
                    added_gpu_fmt_filter,
                    hw_frames_on_device,
                ) {
                    command.push("-pix_fmt".to_string());
                    command.push(if ten_bit { "p010le" } else { "nv12" }.to_string());
                }
            }
        } else {
            command.extend(["-preset", preset, "-crf", &crf.to_string()].map(String::from));
            command.push("-pix_fmt".to_string());
            command.push(if ten_bit { "yuv420p10le" } else { "yuv420p" }.to_string());
        }

        if !needs_upload_filter
            && max_height > 0
            && let Some(scale) = Self::build_scale_filter(
                hardware_decoder,
                video_encoder,
                max_height,
                video.resolution.as_deref(),
                gpu_format,
            )
        {
            command.push("-vf".to_string());
            command.push(scale);
        }

        command.push("-map".to_string());
        command.push("0:a?".to_string());
        command.extend(audio_args(
            audio_tracks,
            &options.target_audio_codec,
            is_mkv,
        ));
        if is_mkv {
            command.extend(["-map", "0:s?", "-c:s", "copy"].map(String::from));
            command.extend(mkv_attachment_args(is_mkv));
        } else if !text_subtitle_streams.is_empty() {
            for idx in text_subtitle_streams {
                command.push("-map".to_string());
                command.push(format!("0:s:{idx}"));
            }
            command.extend(["-c:s", "mov_text"].map(String::from));
        } else {
            command.push("-sn".to_string());
        }
        command.extend(["-map_chapters", "0", "-map_metadata", "0"].map(String::from));
        if !is_mkv {
            command.extend(["-movflags", "+faststart"].map(String::from));
        }
        command.extend(["-avoid_negative_ts", "make_zero", "-y"].map(String::from));
        command.push(
            std::path::absolute(temp_output)
                .unwrap_or_else(|_| temp_output.to_path_buf())
                .to_string_lossy()
                .to_string(),
        );

        if needs_tone_map(target_codec, source) {
            let hdr = HdrToneMapService::with_discovery(state.ffmpeg.clone());
            let plan = hdr
                .plan(
                    if is_hardware_attempt {
                        hardware_decoder
                    } else {
                        None
                    },
                    video_encoder,
                    video.resolution.as_deref(),
                    max_height as i32,
                    false,
                )
                .await;
            let Some(plan) = plan else {
                // Never write a permanently washed-out copy.
                return Err("This video is HDR and the installed FFmpeg has no tone-mapping filter (zscale, libplacebo, tonemap_opencl, vpp_qsv or tonemap_vaapi). Convert to HEVC or AV1 to keep HDR, or install a full FFmpeg build.".to_string());
            };
            info!(
                "Conversion of video {} tone-maps HDR to SDR via {} at {}x{}",
                video.id,
                plan.method.name(),
                plan.width,
                plan.height
            );
            command = HdrToneMapService::apply(command, Some(&plan));
        }
        info!("Convert FFmpeg command: {}", command.join(" "));
        Ok(command)
    }

    fn build_audio_remux_command(
        ffmpeg_path: &str,
        input_file: &Path,
        temp_output: &Path,
        video: &VideoRow,
        audio_tracks: &[ConversionAudioTrack],
        text_subtitle_streams: &[usize],
    ) -> Vec<String> {
        let mut command: Vec<String> = Vec::new();
        command.push(ffmpeg_path.to_string());
        command.extend(["-v", "error", "-hide_banner", "-stats", "-i"].map(String::from));
        command.push(input_file.to_string_lossy().to_string());
        command.extend(["-map", "0:v:0", "-c:v", "copy"].map(String::from));
        let video_codec = video.video_codec.clone().unwrap_or_default().to_lowercase();
        if video_codec.contains("hevc") || video_codec.contains("h265") {
            command.extend(["-tag:v", "hvc1"].map(String::from));
        }
        command.push("-map".to_string());
        command.push("0:a".to_string());
        if audio_tracks.is_empty() {
            command.extend(["-c:a", "aac", "-b:a", "192k"].map(String::from));
        } else {
            for (i, track) in audio_tracks.iter().enumerate() {
                let codec = track.codec.clone().unwrap_or_default().to_lowercase();
                if AUDIO_REMUX_COPY_CODECS.contains(&codec.as_str()) {
                    command.push(format!("-c:a:{i}"));
                    command.push("copy".to_string());
                    if codec == "aac" {
                        command.push(format!("-bsf:a:{i}"));
                        command.push("aac_adtstoasc".to_string());
                    }
                } else {
                    command.push(format!("-c:a:{i}"));
                    command.push("aac".to_string());
                    command.push(format!("-b:a:{i}"));
                    command.push("192k".to_string());
                }
            }
            for (i, track) in audio_tracks.iter().enumerate() {
                if track.is_default {
                    command.push(format!("-disposition:a:{i}"));
                    command.push("default".to_string());
                    break;
                }
            }
        }
        if !text_subtitle_streams.is_empty() {
            for idx in text_subtitle_streams {
                command.push("-map".to_string());
                command.push(format!("0:s:{idx}"));
            }
            command.extend(["-c:s", "mov_text"].map(String::from));
        } else {
            command.push("-sn".to_string());
        }
        command.extend(["-map_chapters", "0", "-map_metadata", "0"].map(String::from));
        command.extend(
            [
                "-movflags",
                "+faststart",
                "-avoid_negative_ts",
                "make_zero",
                "-y",
            ]
            .map(String::from),
        );
        command.push(temp_output.to_string_lossy().to_string());
        info!("Audio remux FFmpeg command: {}", command.join(" "));
        command
    }

    // ---------------------------------------------------------------- ffmpeg execution

    async fn run_ffmpeg_process(
        job: &ConversionJob,
        command: &[String],
        video: &VideoRow,
        _input_file: &Path,
        _output_path: &Path,
        _temp_output: &Path,
        frame_rate: f64,
    ) -> Result<(), String> {
        job.start("Starting conversion...");
        let duration_ms = if video.duration > 0 {
            video.duration
        } else {
            0
        };
        let total_frames = if frame_rate > 0.0 && duration_ms > 0 {
            duration_ms as f64 / 1000.0 * frame_rate
        } else {
            0.0
        };
        let mut command_ref = Command::new(&command[0]);
        command_ref.args(&command[1..]);
        let mut child = command_ref
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Failed to start FFmpeg: {e}"))?;
        let stderr = child.stderr.take();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let reader_handle = tokio::spawn(async move {
            let Some(mut stderr) = stderr else {
                return;
            };
            let mut buf = [0u8; 4096];
            let mut pending = String::new();
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                        while let Some(pos) = pending.find(['\r', '\n']) {
                            let line = pending[..pos].to_string();
                            pending.drain(..=pos);
                            // Receiver closed early only on the stall/cancel path; not an error.
                            if tx.send(line).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        debug!("FFmpeg stderr reader ended: {}", e);
                        break;
                    }
                }
            }
            if !pending.is_empty() && tx.send(pending).is_err() {
                debug!("FFmpeg stderr remainder dropped: receiver closed");
            }
        });
        let mut captured = String::new();
        let mut last_progress = Instant::now();
        let exit_code: i32 = loop {
            tokio::select! {
                status = child.wait() => {
                    match status {
                        Ok(s) => break s.code().unwrap_or(-1),
                        Err(e) => return Err(format!("Failed to wait for FFmpeg: {e}")),
                    }
                }
                line = rx.recv() => {
                    if let Some(line) = line {
                        captured.push_str(&line);
                        captured.push('\n');
                        last_progress = Instant::now();
                        let mut line_pct: Option<f64> = None;
                        if line.contains("time=")
                            && let Some(caps) = TIME_PATTERN.captures(&line)
                        {
                            let h = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()).unwrap_or(0);
                            let m = caps.get(2).and_then(|m| m.as_str().parse::<i64>().ok()).unwrap_or(0);
                            let s = caps.get(3).and_then(|m| m.as_str().parse::<i64>().ok()).unwrap_or(0);
                            let frac = caps.get(4).map(|m| m.as_str()).unwrap_or("");
                            let frac_ms = if frac.len() >= 2 {
                                frac[..2].parse::<i64>().unwrap_or(0) * 10
                            } else {
                                frac.parse::<i64>().unwrap_or(0) * 10
                            };
                            let pts_ms = h * 3_600_000 + m * 60_000 + s * 1_000 + frac_ms;
                            if duration_ms > 0 {
                                line_pct = Some((pts_ms as f64 * 100.0 / duration_ms as f64).clamp(0.0, 99.0));
                            }
                        }
                        if line_pct.is_none()
                            && line.contains("frame=")
                            && total_frames > 0.0
                            && let Some(caps) = FRAME_PATTERN.captures(&line)
                            && let Some(frame) =
                                caps.get(1).and_then(|m| m.as_str().parse::<f64>().ok())
                        {
                            line_pct = progress_from_frame(frame, total_frames);
                        }
                        if let Some(pct) = line_pct {
                            let pct_int = pct.floor() as i64;
                            let label = if pct < 10.0 {
                                format!("{pct:.1}")
                            } else {
                                format!("{pct:.0}")
                            };
                            job.update_progress(pct_int, &format!("Converting... {label}%"));
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if job.is_cancelled() {
                        warn!(
                            "Conversion job {} for video {} cancelled; terminating FFmpeg",
                            job.job_id, video.id
                        );
                        if let Err(e) = child.kill().await {
                            warn!("Failed to kill cancelled FFmpeg process: {}", e);
                        }
                        match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => warn!("Failed waiting for cancelled FFmpeg process: {}", e),
                            Err(_) => warn!("Timed out waiting for cancelled FFmpeg process to exit"),
                        }
                        return Err("Conversion cancelled".to_string());
                    }
                    if last_progress.elapsed() > Duration::from_millis(FFMPEG_STALL_TIMEOUT_MS) {
                        if let Err(e) = child.kill().await {
                            warn!("Failed to kill stalled FFmpeg process: {}", e);
                        }
                        match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => warn!("Failed waiting for stalled FFmpeg process: {}", e),
                            Err(_) => warn!("Timed out waiting for stalled FFmpeg process to exit"),
                        }
                        error!(
                            "FFmpeg conversion stalled for video {} after {} minutes",
                            video.id,
                            FFMPEG_STALL_TIMEOUT_MS / 60_000
                        );
                        return Err(format!(
                            "FFmpeg stalled (no progress output for {} minutes) and was terminated",
                            FFMPEG_STALL_TIMEOUT_MS / 60_000
                        ));
                    }
                }
            }
        };
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(line)) => {
                    captured.push_str(&line);
                    captured.push('\n');
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        if tokio::time::timeout(Duration::from_secs(2), reader_handle)
            .await
            .is_err()
        {
            debug!("FFmpeg stderr reader did not finish within drain timeout");
        }
        if exit_code != 0 {
            let error_output = captured;
            if error_output.contains("Subtitle codec") && error_output.contains("is not supported")
            {
                warn!("Subtitle stream not compatible with mov_text, retrying without subtitles");
                let mut retry_command: Vec<String> = command.to_vec();
                if let Some(s_idx) = retry_command.iter().position(|a| a == "-c:s") {
                    if s_idx + 1 < retry_command.len() {
                        retry_command.remove(s_idx + 1);
                        retry_command.remove(s_idx);
                    } else {
                        retry_command.remove(s_idx);
                    }
                }
                if let Some(map_idx) = retry_command.iter().position(|a| a == "-map") {
                    let idx = map_idx;
                    while idx + 1 < retry_command.len()
                        && retry_command[idx] == "-map"
                        && retry_command[idx + 1].contains("0:s")
                    {
                        retry_command.remove(idx + 1);
                        retry_command.remove(idx);
                    }
                }
                let mut retry = Command::new(&retry_command[0]);
                retry.args(&retry_command[1..]);
                let mut child2 = retry
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| format!("Failed to start FFmpeg retry: {e}"))?;
                let stderr2 = child2.stderr.take();
                let drain2 = tokio::spawn(async move {
                    if let Some(mut stderr) = stderr2 {
                        let mut buf = [0u8; 4096];
                        loop {
                            match stderr.read(&mut buf).await {
                                Ok(0) => break,
                                Ok(_) => {}
                                Err(e) => {
                                    debug!("FFmpeg retry stderr reader ended: {}", e);
                                    break;
                                }
                            }
                        }
                    }
                });
                let status2 = child2
                    .wait()
                    .await
                    .map_err(|e| format!("Failed to wait for FFmpeg retry: {e}"))?;
                if tokio::time::timeout(Duration::from_secs(2), drain2)
                    .await
                    .is_err()
                {
                    debug!("FFmpeg retry stderr reader did not finish within drain timeout");
                }
                if !status2.success() {
                    return Err(format!(
                        "FFmpeg conversion failed (exit code {}) after subtitle retry. Check logs.",
                        status2.code().unwrap_or(-1)
                    ));
                }
            } else {
                let summary = if error_output.chars().count() > 200 {
                    let cut: String = error_output.chars().take(200).collect();
                    format!("{cut}...")
                } else {
                    error_output.clone()
                };
                return Err(format!(
                    "FFmpeg conversion failed (exit code {}): {}",
                    exit_code,
                    summary.trim()
                ));
            }
        }
        Ok(())
    }

    async fn extract_image_subtitle_streams(
        ffmpeg_path: &str,
        input_file: &Path,
        output_path: &Path,
        image_streams: &[usize],
    ) {
        let Some(output_dir) = output_path.parent() else {
            warn!("Cannot determine output directory for subtitle extraction");
            return;
        };
        let file_name = output_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let base_name = Self::strip_extension(&file_name);
        for (i, stream_idx) in image_streams.iter().enumerate() {
            let sub_output = output_dir.join(format!("{base_name}.subtitle_{i}.sup"));
            let cmd = Command::new(ffmpeg_path)
                .args(["-v", "error", "-hide_banner", "-i"])
                .arg(input_file)
                .args(["-map", &format!("0:s:{stream_idx}"), "-c:s", "copy", "-y"])
                .arg(&sub_output)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status();
            match tokio::time::timeout(Duration::from_secs(30), cmd).await {
                Ok(Ok(status)) if status.success() => info!(
                    "Extracted subtitle stream {} as {}",
                    stream_idx,
                    sub_output
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                ),
                Ok(Ok(status)) => warn!(
                    "Failed to extract subtitle stream {} (exit {})",
                    stream_idx,
                    status.code().unwrap_or(-1)
                ),
                Ok(Err(e)) => warn!("Failed to extract subtitle stream {}: {}", stream_idx, e),
                Err(_) => warn!("Timed out extracting subtitle stream {}", stream_idx),
            }
        }
    }

    // ---------------------------------------------------------------- run + finalize

    async fn is_hardware_acceleration_enabled(state: &AppState) -> bool {
        match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.hardware_acceleration_enabled.unwrap_or(true),
            Err(e) => {
                debug!(
                    "Could not read hardware acceleration setting, defaulting to enabled: {}",
                    e
                );
                true
            }
        }
    }

    async fn run_conversion(
        &self,
        state: &AppState,
        job: &ConversionJob,
        video: &VideoRow,
    ) -> Result<(), String> {
        job.start("Starting conversion...");
        let ffmpeg_path = Self::ffmpeg_path(state).await?;
        let options = job.options();
        let (input_path, output_path, temp_output) =
            Self::plan_conversion_paths(state, video, &options).await?;
        // Check disk space (conservative: input size + 1 GB free), matching Java.
        if let Some(parent_dir) = input_path.parent()
            && tokio::fs::metadata(parent_dir).await.is_ok()
        {
            let input_size = tokio::fs::metadata(&input_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            let free_bytes = free_space_bytes(parent_dir).unwrap_or(0);
            let needed = input_size.saturating_add(1_073_741_824);
            if free_bytes < needed {
                return Err(format!(
                    "Insufficient disk space. Need at least {:.1} GB free, but only {:.1} GB available.",
                    needed as f64 / 1_073_741_824.0,
                    free_bytes as f64 / 1_073_741_824.0
                ));
            }
        }

        let ffprobe_path = state.ffmpeg.find_ffprobe_executable().await;
        let (text_subtitle_streams, image_subtitle_streams) = match ffprobe_path.as_deref() {
            Some(ffprobe) => Self::probe_subtitle_streams(ffprobe, &input_path).await,
            None => (Vec::new(), Vec::new()),
        };
        let source_video = match ffprobe_path.as_deref() {
            Some(ffprobe) => Self::probe_source_video(ffprobe, &input_path).await,
            None => SourceVideoInfo::default(),
        };
        let use_hardware = Self::is_hardware_acceleration_enabled(state).await;
        let mut hardware_decoder = if use_hardware {
            state
                .ffmpeg
                .get_hardware_decoder(video.video_codec.as_deref())
                .await
        } else {
            None
        };
        if hardware_decoder.is_some()
            && hardware_decode_unsupported(video.video_codec.as_deref(), &source_video)
        {
            info!(
                "Video {} source ({} {}) is not supported by hardware decoders; using hardware encoders with software decoding",
                video.id,
                video.video_codec.as_deref().unwrap_or("unknown"),
                source_video.pix_fmt.as_deref().unwrap_or("unknown")
            );
            hardware_decoder = None;
        }
        let hw_encoders = state.ffmpeg.get_available_hardware_encoders().await;
        let target_codec = options.target_codec.clone();
        let attempt_encoders = select_attempt_encoders(&target_codec, use_hardware, &hw_encoders);
        let software_encoder = Self::software_encoder(&target_codec).to_string();

        if needs_tone_map(&target_codec, &source_video) {
            info!(
                "Video {} is HDR ({}); tone-mapping to SDR for {}",
                video.id,
                source_video.color_transfer.as_deref().unwrap_or("null"),
                target_codec
            );
        }
        let audio_tracks = Self::probe_audio_tracks(&input_path).await;

        let mut last_exception: Option<String> = None;
        let mut conversion_started = false;
        for encoder in attempt_encoders {
            if conversion_started {
                break;
            }
            let is_hardware_attempt = encoder != software_encoder;
            let preset = select_conversion_preset(&options, &encoder, is_hardware_attempt);
            let lease = if is_hardware_attempt {
                state
                    .ffmpeg
                    .gpu_scheduler()
                    .acquire(video.video_codec.as_deref(), &encoder)
                    .await
            } else {
                None
            };
            // Hardware encoders can still be used when hardware decoding fails
            // (for example 10-bit H.264 "Hi10P", which GPU decoders reject): retry
            // the same encoder with software decoding before trying the next one.
            let decode_attempts: Vec<Option<&str>> = if is_hardware_attempt {
                match hardware_decoder.as_deref() {
                    Some(decoder) => vec![Some(decoder), None],
                    None => vec![None],
                }
            } else {
                vec![None]
            };
            for (attempt_idx, decoder) in decode_attempts.iter().enumerate() {
                let is_last_decode_attempt = attempt_idx + 1 == decode_attempts.len();
                let attempt = async {
                    let command = Self::build_ffmpeg_command(
                        state,
                        &ffmpeg_path,
                        &input_path,
                        &temp_output,
                        video,
                        &encoder,
                        is_hardware_attempt,
                        *decoder,
                        &preset,
                        &text_subtitle_streams,
                        &options,
                        lease.as_ref(),
                        &source_video,
                        &audio_tracks,
                    )
                    .await?;
                    Self::run_ffmpeg_process(
                        job,
                        &command,
                        video,
                        &input_path,
                        &output_path,
                        &temp_output,
                        source_video.frame_rate,
                    )
                    .await
                }
                .await;
                match attempt {
                    Ok(()) => {
                        conversion_started = true;
                        break;
                    }
                    Err(e) => {
                        last_exception = Some(e.clone());
                        if is_hardware_attempt && !is_last_decode_attempt {
                            warn!(
                                "Hardware decode '{}' failed for video {} with encoder '{}'; retrying with software decoding: {}",
                                decoder.unwrap_or("none"),
                                video.id,
                                encoder,
                                e
                            );
                        } else {
                            warn!("Encoder '{}' failed for video {}: {}", encoder, video.id, e);
                            if is_hardware_attempt {
                                state.ffmpeg.record_encoder_failure(&encoder);
                            }
                        }
                        match tokio::fs::remove_file(&temp_output).await {
                            Ok(()) => {}
                            Err(fe) if fe.kind() == std::io::ErrorKind::NotFound => {}
                            Err(fe) => {
                                debug!(
                                    "Could not delete partial temp file {}: {}",
                                    temp_output.display(),
                                    fe
                                );
                            }
                        }
                        if encoder == software_encoder {
                            return Err(e);
                        }
                    }
                }
            }
            if let Some(lease_ref) = lease.as_ref() {
                state.ffmpeg.gpu_scheduler().release(lease_ref);
            }
            if conversion_started {
                break;
            }
        }
        if !conversion_started && let Some(e) = last_exception {
            return Err(e);
        }
        self.finalize_conversion(
            state,
            job,
            video,
            &input_path,
            &temp_output,
            &output_path,
            &ffmpeg_path,
            &image_subtitle_streams,
        )
        .await
    }

    async fn run_audio_remux(
        &self,
        state: &AppState,
        job: &ConversionJob,
        video: &VideoRow,
    ) -> Result<(), String> {
        job.start("Starting audio remux...");
        let ffmpeg_path = Self::ffmpeg_path(state).await?;
        let input_path = Self::resolve_video_input_path(state, video).await?;
        let input_file_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let base_name = match video.filename.as_deref() {
            Some(filename) => Self::strip_extension(filename),
            None => Self::strip_extension(&input_file_name),
        };
        let parent = input_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let output_path = parent.join(format!("{base_name}-{}.mp4", video.id));
        let temp_output = parent.join(format!(".{base_name}-{}.tmp.mp4", video.id));
        let audio_tracks = Self::probe_audio_tracks(&input_path).await;
        let ffprobe_path = state.ffmpeg.find_ffprobe_executable().await;
        let (text_subtitle_streams, image_subtitle_streams) = match ffprobe_path.as_deref() {
            Some(ffprobe) => Self::probe_subtitle_streams(ffprobe, &input_path).await,
            None => (Vec::new(), Vec::new()),
        };
        let command = Self::build_audio_remux_command(
            &ffmpeg_path,
            &input_path,
            &temp_output,
            video,
            &audio_tracks,
            &text_subtitle_streams,
        );
        Self::run_ffmpeg_process(
            job,
            &command,
            video,
            &input_path,
            &output_path,
            &temp_output,
            0.0,
        )
        .await?;
        self.finalize_conversion(
            state,
            job,
            video,
            &input_path,
            &temp_output,
            &output_path,
            &ffmpeg_path,
            &image_subtitle_streams,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_conversion(
        &self,
        state: &AppState,
        job: &ConversionJob,
        video: &VideoRow,
        input_path: &Path,
        temp_output: &Path,
        output_path: &Path,
        ffmpeg_path: &str,
        image_subtitle_streams: &[usize],
    ) -> Result<(), String> {
        job.set_progress(99, "Verifying output...");
        let meta = tokio::fs::metadata(temp_output).await;
        let temp_ok = meta.map(|m| m.len() > 0).unwrap_or(false);
        if !temp_ok {
            warn!(
                "Conversion for video {} produced an empty or missing temp output: {}",
                video.id,
                temp_output.display()
            );
            Self::cleanup_temp_file(temp_output).await;
            return Err("Conversion produced an empty or missing output file".to_string());
        }
        let options = job.options();
        if options.verify_output
            && let Err(e) =
                Self::verify_converted_output(state, &options, input_path, temp_output, ffmpeg_path)
                    .await
        {
            warn!(
                "Converted output verification failed for video {}: {}",
                video.id, e
            );
            Self::cleanup_temp_file(temp_output).await;
            return Err(e);
        }
        if !image_subtitle_streams.is_empty() {
            job.set_message("Extracting subtitles...");
            Self::extract_image_subtitle_streams(
                ffmpeg_path,
                input_path,
                output_path,
                image_subtitle_streams,
            )
            .await;
        }
        let keep_original = options.keep_original;
        let target_container = Some(options.target_container.clone());
        job.set_progress(99, "Updating database...");
        let streaming = state.transcoding.has_active_transcodes_for_video(video.id);
        if streaming {
            {
                let mut pending = match self.pending_finalizes.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                pending.insert(
                    video.id,
                    PendingFinalize {
                        input_path: input_path.to_path_buf(),
                        temp_output: temp_output.to_path_buf(),
                        output_path: output_path.to_path_buf(),
                        keep_original,
                        target_container,
                        created_at: now_ms(),
                    },
                );
            }
            job.complete("Converted; finalize deferred until video is no longer streaming");
            info!(
                "Deferred finalize for video {} (actively streaming); file swap + DB update pending",
                video.id
            );
            return Ok(());
        }
        let cleanup_pending = self
            .swap_in_converted_file(
                state,
                &video.id,
                input_path,
                temp_output,
                output_path,
                keep_original,
                target_container.as_deref(),
            )
            .await?;
        let cleanup_note = if let Some(path) = cleanup_pending {
            warn!(
                "Conversion completed for video {} but original cleanup is pending: {}",
                video.id,
                path.display()
            );
            self.queue_cleanup_retry(path);
            true
        } else {
            false
        };
        let input_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let message = if keep_original {
            format!(
                "Conversion completed successfully! Original kept as {input_name}{ORIGINAL_SUFFIX}"
            )
        } else if cleanup_note {
            "Conversion completed successfully; original cleanup pending".to_string()
        } else {
            "Conversion completed successfully!".to_string()
        };
        job.complete(&message);
        Ok(())
    }

    fn queue_cleanup_retry(&self, path: PathBuf) {
        match self.workflow_pending_cleanup.lock() {
            Ok(mut g) => g.push(path),
            Err(poisoned) => poisoned.into_inner().push(path),
        }
    }

    async fn cleanup_temp_file(path: &Path) {
        match tokio::fs::remove_file(path).await {
            Ok(()) => {
                debug!("Removed converted temp file: {}", path.display());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!("Converted temp file already absent: {}", path.display());
            }
            Err(e) => {
                warn!(
                    "Could not remove converted temp file {}: {}",
                    path.display(),
                    e
                );
            }
        }
    }

    fn finalize_lock_for(&self, video_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = match self.finalize_locks.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        locks
            .entry(video_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn verify_converted_output(
        state: &AppState,
        options: &ConversionOptions,
        input_path: &Path,
        temp_output: &Path,
        ffmpeg_path: &str,
    ) -> Result<(), String> {
        let input_meta = tokio::fs::metadata(input_path)
            .await
            .map_err(|e| format!("Could not stat original input: {e}"))?;
        let temp_meta = tokio::fs::metadata(temp_output)
            .await
            .map_err(|e| format!("Could not stat converted temp output: {e}"))?;
        validate_savings(
            input_meta.len() as i64,
            temp_meta.len() as i64,
            options.min_savings_percent,
            options.min_savings_bytes,
        )?;
        let source_probe = jmedia_video::probe::ffprobe(input_path)
            .await
            .ok_or_else(|| "FFprobe could not read the original input".to_string())?;
        let output_probe = jmedia_video::probe::ffprobe(temp_output)
            .await
            .ok_or_else(|| "FFprobe could not read the converted output".to_string())?;
        let ffprobe_bin = state
            .ffmpeg
            .find_ffprobe_executable()
            .await
            .unwrap_or_else(|| "ffprobe".to_string());
        let source_color = Self::probe_source_video(&ffprobe_bin, input_path).await;
        let output_color = Self::probe_source_video(&ffprobe_bin, temp_output).await;
        validate_probe_metadata(
            options,
            &source_probe,
            &output_probe,
            &source_color,
            &output_color,
        )?;
        Self::verify_packet_scan(ffmpeg_path, temp_output).await?;
        info!(
            "Converted output verified: {} -> {} ({} -> {} bytes)",
            input_path.display(),
            temp_output.display(),
            input_meta.len(),
            temp_meta.len()
        );
        Ok(())
    }

    async fn verify_packet_scan(ffmpeg_path: &str, temp_output: &Path) -> Result<(), String> {
        let mut command = Command::new(ffmpeg_path);
        command
            .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
            .arg(temp_output)
            .args([
                "-map", "0:v:0", "-map", "0:a:0", "-c", "copy", "-f", "null", "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = match tokio::time::timeout(Duration::from_secs(300), command.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                warn!("FFmpeg output packet-scan could not start: {}", e);
                return Err(format!("Could not run packet-scan verification: {e}"));
            }
            Err(_) => {
                warn!("FFmpeg output packet-scan timed out");
                return Err("Packet-scan verification timed out".to_string());
            }
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        let bad_lines: Vec<&str> = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !is_benign_ffmpeg_verify_line(line))
            .collect();
        if !output.status.success() {
            let detail = if bad_lines.is_empty() {
                format!("exit code {}", output.status.code().unwrap_or(-1))
            } else {
                bad_lines.join(" | ")
            };
            warn!("FFmpeg packet-scan verification failed: {}", detail);
            return Err(format!("Converted output packet scan failed: {detail}"));
        }
        if !bad_lines.is_empty() {
            let detail = bad_lines.join(" | ");
            warn!("FFmpeg packet-scan reported output errors: {}", detail);
            return Err(format!(
                "Converted output packet scan reported errors: {detail}"
            ));
        }
        Ok(())
    }

    pub(crate) fn rollback_path_for(input_path: &Path, video_id: i64) -> PathBuf {
        let file_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent = input_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        parent.join(format!(".{file_name}.rollback-{video_id}.tmp"))
    }

    #[allow(clippy::too_many_arguments)]
    async fn swap_in_converted_file(
        &self,
        state: &AppState,
        video_id: &i64,
        input_path: &Path,
        temp_output: &Path,
        output_path: &Path,
        keep_original: bool,
        target_container: Option<&str>,
    ) -> Result<Option<PathBuf>, String> {
        let video_id = *video_id;
        let _same_path = Self::normalize_key(input_path) == Self::normalize_key(output_path);
        let lock = self.finalize_lock_for(video_id);
        let _guard = lock.lock().await;
        if keep_original {
            let mut backup: Option<PathBuf> = None;
            if tokio::fs::metadata(input_path).await.is_ok() {
                let backup_path = Self::backup_path_for(input_path).await;
                if let Err(e) = Self::move_with_retry(input_path, &backup_path).await {
                    warn!(
                        "Could not back up original {} for video {}: {}",
                        input_path.display(),
                        video_id,
                        e
                    );
                    Self::cleanup_temp_file(temp_output).await;
                    return Err(e);
                }
                info!(
                    "Kept original for video {} as {}",
                    video_id,
                    backup_path.display()
                );
                backup = Some(backup_path);
            }
            if let Err(e) = Self::move_temp_to_final(temp_output, output_path).await {
                warn!(
                    "Could not move converted output into place for video {}: {}",
                    video_id, e
                );
                Self::cleanup_temp_file(temp_output).await;
                if let Some(backup_path) = backup
                    && let Err(restore_error) =
                        Self::move_with_retry(&backup_path, input_path).await
                {
                    error!(
                        "Could not restore original {} from {}: {}",
                        input_path.display(),
                        backup_path.display(),
                        restore_error
                    );
                }
                return Err(e);
            }
            if let Err(e) = self
                .update_video_record(state, video_id, output_path, target_container)
                .await
            {
                error!(
                    "Could not update database after conversion for video {}: {}; restoring original",
                    video_id, e
                );
                match tokio::fs::remove_file(output_path).await {
                    Ok(()) => {}
                    Err(remove_err) if remove_err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(remove_err) => warn!(
                        "Could not remove new output {} during rollback: {}",
                        output_path.display(),
                        remove_err
                    ),
                }
                if let Some(backup_path) = backup
                    && let Err(restore_error) =
                        Self::move_with_retry(&backup_path, input_path).await
                {
                    error!(
                        "Could not restore original {} from {}: {}",
                        input_path.display(),
                        backup_path.display(),
                        restore_error
                    );
                }
                return Err(e);
            }
            return Ok(None);
        }

        let rollback_path = Self::rollback_path_for(input_path, video_id);
        if tokio::fs::metadata(&rollback_path).await.is_ok() {
            let msg = format!(
                "Rollback file already exists for video {}: {}",
                video_id,
                rollback_path.display()
            );
            warn!("{}", msg);
            Self::cleanup_temp_file(temp_output).await;
            return Err(msg);
        }
        if let Err(e) = Self::move_with_retry(input_path, &rollback_path).await {
            error!(
                "Could not stage original {} to rollback path {}: {}",
                input_path.display(),
                rollback_path.display(),
                e
            );
            Self::cleanup_temp_file(temp_output).await;
            return Err(e);
        }
        if let Err(e) = Self::move_temp_to_final(temp_output, output_path).await {
            error!(
                "Could not install converted output for video {}: {}; restoring original",
                video_id, e
            );
            Self::cleanup_temp_file(temp_output).await;
            if let Err(restore_error) = Self::move_with_retry(&rollback_path, input_path).await {
                error!(
                    "Could not restore original {} from {}: {}",
                    input_path.display(),
                    rollback_path.display(),
                    restore_error
                );
            }
            return Err(e);
        }
        if let Err(e) = self
            .update_video_record(state, video_id, output_path, target_container)
            .await
        {
            error!(
                "Database update failed after conversion for video {}: {}; restoring original",
                video_id, e
            );
            match tokio::fs::remove_file(output_path).await {
                Ok(()) => {}
                Err(remove_err) if remove_err.kind() == std::io::ErrorKind::NotFound => {}
                Err(remove_err) => warn!(
                    "Could not remove new output {} during rollback: {}",
                    output_path.display(),
                    remove_err
                ),
            }
            Self::cleanup_temp_file(temp_output).await;
            if let Err(restore_error) = Self::move_with_retry(&rollback_path, input_path).await {
                error!(
                    "Could not restore original {} from {}: {}",
                    input_path.display(),
                    rollback_path.display(),
                    restore_error
                );
            }
            return Err(e);
        }
        if Self::delete_file_with_retry(&rollback_path).await {
            info!(
                "Deleted original file after verified replacement: {}",
                rollback_path.display()
            );
            Ok(None)
        } else {
            warn!(
                "Converted video {} committed but rollback original cleanup failed: {}; scheduling retry",
                video_id,
                rollback_path.display()
            );
            Ok(Some(rollback_path))
        }
    }

    pub async fn finalize_pending_if_idle(&self, state: &AppState, video_id: i64) -> bool {
        let pending = {
            let map = match self.pending_finalizes.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(&video_id).cloned()
        };
        let Some(pending) = pending else {
            return false;
        };
        if state.transcoding.has_active_transcodes_for_video(video_id) {
            debug!(
                "Finalize still deferred for video {} (actively streaming)",
                video_id
            );
            return false;
        }
        {
            let mut map = match self.pending_finalizes.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            match map.get(&video_id) {
                Some(current)
                    if current.temp_output == pending.temp_output
                        && current.created_at == pending.created_at =>
                {
                    map.remove(&video_id);
                }
                _ => return false,
            }
        }
        let Ok(Some(_video)) = video_repo::find_video(&state.video_db, video_id).await else {
            return false;
        };
        if tokio::fs::metadata(&pending.temp_output).await.is_err() {
            warn!(
                "Deferred finalize for video {}: converted file {} is gone, nothing to swap",
                video_id,
                pending.temp_output.display()
            );
            return false;
        }
        match self
            .swap_in_converted_file(
                state,
                &video_id,
                &pending.input_path,
                &pending.temp_output,
                &pending.output_path,
                pending.keep_original,
                pending.target_container.as_deref(),
            )
            .await
        {
            Ok(cleanup_pending) => {
                if let Some(path) = cleanup_pending {
                    warn!(
                        "Deferred finalize completed for video {} but original cleanup is pending: {}",
                        video_id,
                        path.display()
                    );
                    self.queue_cleanup_retry(path);
                }
                info!(
                    "Completed deferred finalize for video {}: path={}",
                    video_id,
                    pending.output_path.display()
                );
                true
            }
            Err(e) => {
                warn!("Deferred finalize failed for video {}: {}", video_id, e);
                match self.pending_finalizes.lock() {
                    Ok(mut g) => {
                        g.insert(video_id, pending);
                    }
                    Err(poisoned) => {
                        poisoned.into_inner().insert(video_id, pending);
                    }
                }
                false
            }
        }
    }

    async fn update_video_record(
        &self,
        state: &AppState,
        video_id: i64,
        output_path: &Path,
        target_container: Option<&str>,
    ) -> Result<(), String> {
        let Ok(Some(mut managed)) = video_repo::find_video(&state.video_db, video_id).await else {
            return Ok(());
        };
        let old_path = managed.path.clone();
        let new_path = std::path::absolute(output_path)
            .unwrap_or_else(|_| output_path.to_path_buf())
            .to_string_lossy()
            .to_string();
        let new_filename = output_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let meta = tokio::fs::metadata(output_path)
            .await
            .map_err(|e| e.to_string())?;
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or_else(now_ms);
        managed.path = Some(new_path.clone());
        managed.filename = Some(new_filename);
        managed.size = size;
        managed.file_size = size;
        managed.last_modified = mtime;
        managed.video_codec = None;
        managed.audio_codec = None;
        managed.resolution = None;
        managed.display_resolution = None;
        let probe_info = jmedia_video::probe::ffprobe(output_path).await;
        if let Some(info) = &probe_info {
            managed.video_codec = info.video_codec.clone();
            managed.audio_codec = info.audio_codec.clone();
            if info.width > 0 && info.height > 0 {
                managed.resolution = Some(format!("{}x{}", info.width, info.height));
                managed.display_resolution = Some(match info.height {
                    h if h >= 2160 => "4K".to_string(),
                    h if h >= 1440 => "2K".to_string(),
                    h if h >= 1080 => "Full HD".to_string(),
                    h if h >= 720 => "HD".to_string(),
                    _ => "SD".to_string(),
                });
            }
            if info.duration_seconds > 0 {
                managed.duration = info.duration_seconds * 1000;
            }
            managed.audio_channels = info.audio_channels;
            managed.bitrate = info.bitrate;
            managed.frame_rate = info.frame_rate as i64;
            managed.has_multiple_audio_track = info.has_multiple_audio_tracks;
            managed.has_subtitles = info.has_embedded_subtitles;
            if let Some(lang) = &info.audio_language {
                managed.primary_audio_language = Some(lang.clone());
            }
        }
        let container = target_container
            .map(|c| c.trim().to_lowercase())
            .filter(|c| !c.is_empty())
            .or_else(|| {
                output_path
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .filter(|e| !e.is_empty())
            })
            .or_else(|| {
                probe_info
                    .as_ref()
                    .and_then(|i| i.container_format.clone())
                    .map(|c| c.to_lowercase())
            })
            .unwrap_or_else(|| "unknown".to_string());
        managed.container = Some(container.clone());
        managed.format = Some(container.clone());
        video_repo::update_video(&state.video_db, &managed)
            .await
            .map_err(|e| e.to_string())?;

        // Refresh the matching MediaFile for both moved and same-path
        // replacements (e.g. in-place MKV -> HEVC MKV).
        let mut media_file = None;
        if let Some(old) = old_path.as_deref() {
            match video_repo::find_media_file_by_path(&state.video_db, old).await {
                Ok(Some(mf)) => media_file = Some(mf),
                Ok(None) => debug!("No MediaFile found for old path: {}", old),
                Err(e) => warn!(
                    "Could not look up MediaFile for old path {} after conversion: {}",
                    old, e
                ),
            }
        }
        if media_file.is_none() {
            match video_repo::find_media_file_by_path(&state.video_db, &new_path).await {
                Ok(Some(mf)) => media_file = Some(mf),
                Ok(None) => debug!("No MediaFile found for new path: {}", new_path),
                Err(e) => warn!(
                    "Could not look up MediaFile for new path {} after conversion: {}",
                    new_path, e
                ),
            }
        }
        if let Some(mut mf) = media_file {
            mf.path = Some(new_path.clone());
            mf.size = size;
            mf.last_modified = mtime;
            if let Some(info) = &probe_info {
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
            match video_repo::save_media_file(&state.video_db, &mut mf).await {
                Ok(_) => info!("Updated MediaFile {}: path={}", mf.id, new_path),
                Err(e) => warn!(
                    "Could not re-analyze MediaFile {} after conversion: {}",
                    mf.id, e
                ),
            }
        }
        info!(
            "Updated video record {}: path={}, container={}, size={}",
            video_id, new_path, container, size
        );
        Ok(())
    }

    // ---------------------------------------------------------------- cleanup

    pub async fn cleanup_old_jobs(&self, state: &AppState) {
        let _ = state;
        let now = now_ms();
        let cleanup_paths: Vec<PathBuf> = match self.workflow_pending_cleanup.lock() {
            Ok(mut g) => g.drain(..).collect(),
            Err(poisoned) => poisoned.into_inner().drain(..).collect(),
        };
        let mut retry_paths = Vec::new();
        for path in cleanup_paths {
            if Self::delete_file_with_retry(&path).await {
                info!(
                    "Completed delayed cleanup of converted original: {}",
                    path.display()
                );
            } else {
                warn!(
                    "Delayed cleanup of converted original still failing: {}",
                    path.display()
                );
                retry_paths.push(path);
            }
        }
        if !retry_paths.is_empty() {
            match self.workflow_pending_cleanup.lock() {
                Ok(mut g) => g.extend(retry_paths),
                Err(poisoned) => poisoned.into_inner().extend(retry_paths),
            }
        }
        {
            let mut jobs = match self.jobs.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let removed_jobs: Vec<(String, i64)> = {
                let mut to_remove = Vec::new();
                for (job_id, job) in jobs.iter() {
                    let snap = job.snapshot();
                    if matches!(snap.status, JobStatus::Completed | JobStatus::Failed)
                        && now - snap.end_time > COMPLETED_JOB_TTL_MS
                    {
                        to_remove.push((job_id.clone(), job.video_id));
                    } else if snap.status == JobStatus::Queued
                        && now - snap.start_time > QUEUED_JOB_TTL_MS
                    {
                        warn!(
                            "Evicting zombie QUEUED job {} for video {} (queued {}ms ago, TTL exceeded)",
                            job_id,
                            job.video_id,
                            now - snap.start_time
                        );
                        to_remove.push((job_id.clone(), job.video_id));
                    }
                }
                for (job_id, _) in &to_remove {
                    jobs.remove(job_id);
                }
                to_remove
            };
            drop(jobs);
            if !removed_jobs.is_empty() {
                let mut mapping = match self.video_to_job.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                for (job_id, video_id) in removed_jobs {
                    if mapping
                        .get(&video_id)
                        .map(|s| s == &job_id)
                        .unwrap_or(false)
                    {
                        mapping.remove(&video_id);
                    }
                }
            }
        }
        match self.audio_remux_last_failure.lock() {
            Ok(mut g) => {
                g.retain(|_, t| now - *t <= AUDIO_REMUX_FAILED_COOLDOWN_MS);
            }
            Err(poisoned) => {
                poisoned
                    .into_inner()
                    .retain(|_, t| now - *t <= AUDIO_REMUX_FAILED_COOLDOWN_MS);
            }
        }
        match self.pending_finalizes.lock() {
            Ok(mut g) => {
                let mut stale = Vec::new();
                for (id, pending) in g.iter() {
                    if now - pending.created_at > PENDING_FINALIZE_TTL_MS {
                        warn!(
                            "Evicting stale pendingFinalize for video {} (age {}ms, TTL exceeded)",
                            id,
                            now - pending.created_at
                        );
                        stale.push(*id);
                    }
                }
                for id in stale {
                    g.remove(&id);
                }
            }
            Err(poisoned) => {
                poisoned
                    .into_inner()
                    .retain(|_, p| now - p.created_at <= PENDING_FINALIZE_TTL_MS);
            }
        }
        match self.batches.lock() {
            Ok(mut g) => g.retain(|_, b| b.active.load(Ordering::SeqCst)),
            Err(poisoned) => poisoned
                .into_inner()
                .retain(|_, b| b.active.load(Ordering::SeqCst)),
        }
        let _ = BATCH_TTL_MS;
    }
}

// ---------------------------------------------------------------- pure helpers

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceVideoInfo {
    pub pix_fmt: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    pub color_space: Option<String>,
    pub frame_rate: f64,
}

impl SourceVideoInfo {
    pub fn is_high_bit_depth(&self) -> bool {
        let Some(pix_fmt) = self.pix_fmt.as_deref() else {
            return false;
        };
        let lower = pix_fmt.to_lowercase();
        [
            "10le", "10be", "12le", "12be", "14le", "14be", "16le", "16be",
        ]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    }

    pub fn is_hdr(&self) -> bool {
        let Some(transfer) = self.color_transfer.as_deref() else {
            return false;
        };
        let lower = transfer.to_lowercase();
        lower == "smpte2084" || lower == "arib-std-b67"
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConversionAudioTrack {
    pub codec: Option<String>,
    pub channels: Option<i64>,
    pub is_default: bool,
}

pub fn keeps_high_bit_depth(target_codec: &str, source: &SourceVideoInfo) -> bool {
    source.is_high_bit_depth() && !target_codec.starts_with("h264")
}

/// MKV keeps fonts/attachments (ASS fonts, cover attachments) by copying the
/// Matroska attachment streams. MP4 cannot carry arbitrary attachments.
pub fn mkv_attachment_args(is_mkv: bool) -> Vec<String> {
    if is_mkv {
        ["-map", "0:t?", "-c:t", "copy"]
            .into_iter()
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    }
}

pub fn needs_tone_map(target_codec: &str, source: &SourceVideoInfo) -> bool {
    source.is_hdr() && target_codec.starts_with("h264")
}

/// Sources whose pixel format hardware decoders cannot handle. 10-bit H.264
/// ("Hi10P", common in anime releases) is not supported by QSV, VAAPI or NVDEC,
/// so hardware encoding has to run with software decoding.
pub fn hardware_decode_unsupported(video_codec: Option<&str>, source: &SourceVideoInfo) -> bool {
    let codec = video_codec.unwrap_or("").to_lowercase();
    let is_h264 = codec.contains("h264") || codec.contains("avc");
    is_h264 && source.is_high_bit_depth()
}

/// Filter chain that uploads software-decoded frames for a VAAPI/QSV encoder,
/// with optional software scaling before the upload.
pub fn build_upload_filter(
    video_encoder: &str,
    max_height: i64,
    resolution: Option<&str>,
    ten_bit: bool,
    gpu_format: &str,
) -> Option<String> {
    let is_vaapi = video_encoder.contains("vaapi");
    let is_qsv = video_encoder.contains("qsv");
    if !is_vaapi && !is_qsv {
        return None;
    }
    let mut filters: Vec<String> = Vec::new();
    if max_height > 0
        && let Some(scale) = VideoConversionService::build_scale_filter(
            None,
            video_encoder,
            max_height,
            resolution,
            gpu_format,
        )
    {
        filters.push(scale);
    }
    if is_vaapi {
        let pix_fmt = if ten_bit { "p010le" } else { "nv12" };
        filters.push(format!("format={pix_fmt}|vaapi,hwupload"));
    } else {
        let pix_fmt = if ten_bit { "p010" } else { "nv12" };
        filters.push(format!("format={pix_fmt},hwupload=extra_hw_frames=64"));
    }
    Some(filters.join(","))
}

/// `runConversion` encoder attempt list: matching hardware encoders first
/// (from `getAvailableHardwareEncoders`, priority order), software last.
pub fn select_attempt_encoders(
    target_codec: &str,
    use_hardware: bool,
    hw_encoders: &[String],
) -> Vec<String> {
    let mut attempt_encoders: Vec<String> = Vec::new();
    if use_hardware {
        for enc in hw_encoders {
            let matches = if target_codec.starts_with("hevc") {
                enc.starts_with("hevc")
            } else if target_codec.starts_with("av1") {
                enc.starts_with("av1")
            } else {
                enc.starts_with("h264")
            };
            if matches && !attempt_encoders.contains(enc) {
                attempt_encoders.push(enc.clone());
            }
        }
    }
    let software = if target_codec.starts_with("hevc") {
        "libx265"
    } else if target_codec.starts_with("av1") {
        "libsvtav1"
    } else {
        "libx264"
    };
    attempt_encoders.push(software.to_string());
    attempt_encoders
}

/// Java per-encoder preset selection in `runConversion`.
pub fn select_conversion_preset(
    options: &ConversionOptions,
    encoder: &str,
    is_hardware_attempt: bool,
) -> String {
    if let Some(preset) = &options.preset {
        return preset.clone();
    }
    if is_hardware_attempt {
        if encoder.contains("nvenc") {
            "fast".to_string()
        } else if encoder.contains("amf") {
            "speed".to_string()
        } else if encoder.contains("qsv") || encoder.contains("videotoolbox") {
            "fast".to_string()
        } else {
            "medium".to_string()
        }
    } else {
        "veryfast".to_string()
    }
}

/// Hardware encoder quality/profile flags for `buildFfmpegCommand`.
pub fn hardware_quality_args(
    video_encoder: &str,
    crf: i64,
    preset: &str,
    ten_bit: bool,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if video_encoder.contains("nvenc") {
        args.extend(["-preset", preset, "-rc", "vbr", "-cq"].map(String::from));
        args.push(crf.to_string());
        if !video_encoder.contains("av1") {
            let profile = if video_encoder.contains("hevc") {
                if ten_bit { "main10" } else { "main" }
            } else {
                "high"
            };
            args.extend(["-profile:v", profile].map(String::from));
        }
    } else if video_encoder.contains("amf") {
        args.extend(["-usage", "transcoding", "-quality", "quality"].map(String::from));
    } else if video_encoder.contains("qsv") {
        args.extend(["-preset", preset, "-global_quality"].map(String::from));
        args.push(crf.to_string());
    } else if video_encoder.contains("videotoolbox") {
        args.extend(["-quality", "70"].map(String::from));
    } else if video_encoder.contains("vaapi") {
        args.extend(["-rc_mode", "CQP", "-qp"].map(String::from));
        args.push(crf.to_string());
    } else {
        args.extend(["-preset", preset, "-crf"].map(String::from));
        args.push(crf.to_string());
    }
    if ten_bit && video_encoder.contains("hevc") && !video_encoder.contains("nvenc") {
        args.extend(["-profile:v", "main10"].map(String::from));
    }
    args
}

pub fn is_audio_codec_mp4_compatible(audio_codec: Option<&str>) -> bool {
    let Some(codec) = audio_codec else {
        return true;
    };
    MP4_COMPATIBLE_AUDIO_CODECS.contains(&codec.to_lowercase().as_str())
}

pub fn audio_args(
    tracks: &[ConversionAudioTrack],
    target_audio_codec: &str,
    is_mkv: bool,
) -> Vec<String> {
    let target = target_audio_codec.to_lowercase();
    let encoder = if target == "copy" {
        "aac".to_string()
    } else {
        target.clone()
    };
    let mut args: Vec<String> = Vec::new();
    if tracks.is_empty() {
        if target == "copy" && is_mkv {
            args.extend(["-c:a", "copy"].map(String::from));
        } else {
            args.extend([
                "-c:a".to_string(),
                encoder,
                "-b:a".to_string(),
                "384k".to_string(),
            ]);
        }
        return args;
    }
    for (i, track) in tracks.iter().enumerate() {
        let codec = track.codec.as_deref().map(|c| c.to_lowercase());
        let copy = if target == "copy" {
            is_mkv || is_audio_codec_mp4_compatible(codec.as_deref())
        } else if is_mkv {
            codec.as_deref() == Some(target.as_str())
        } else {
            codec
                .as_deref()
                .map(|c| is_audio_codec_mp4_compatible(Some(c)))
                .unwrap_or(false)
        };
        if copy {
            args.push(format!("-c:a:{i}"));
            args.push("copy".to_string());
            if codec.as_deref() == Some("aac") && !is_mkv {
                args.push(format!("-bsf:a:{i}"));
                args.push("aac_adtstoasc".to_string());
            }
            continue;
        }
        let mut channels = track.channels.filter(|c| *c > 0).unwrap_or(2);
        let dolby = encoder == "ac3" || encoder == "eac3";
        if dolby && channels > 6 {
            args.push(format!("-ac:a:{i}"));
            args.push("6".to_string());
            channels = 6;
        }
        let bitrate = if channels <= 2 {
            "192k"
        } else if channels <= 6 {
            if dolby { "448k" } else { "384k" }
        } else {
            "512k"
        };
        args.push(format!("-c:a:{i}"));
        args.push(encoder.clone());
        args.push(format!("-b:a:{i}"));
        args.push(bitrate.to_string());
    }
    args
}

/// Validate the optimizer's minimum savings thresholds. Returns saved bytes.
pub fn validate_savings(
    source_size: i64,
    output_size: i64,
    min_percent: i64,
    min_bytes: i64,
) -> Result<i64, String> {
    if source_size <= 0 {
        return Err("Original input size is unknown or zero".to_string());
    }
    if output_size <= 0 {
        return Err("Converted output size is zero".to_string());
    }
    if output_size >= source_size {
        return Err(format!(
            "Converted output is not smaller ({} -> {} bytes)",
            source_size, output_size
        ));
    }
    let saved = source_size - output_size;
    if min_percent > 0
        && (saved as i128) * 100 < (source_size as i128) * (min_percent.max(0) as i128)
    {
        return Err(format!(
            "Converted output savings too small: {:.1}% saved, minimum is {}%",
            saved as f64 * 100.0 / source_size as f64,
            min_percent
        ));
    }
    if min_bytes > 0 && saved < min_bytes {
        return Err(format!(
            "Converted output savings too small: {} bytes saved, minimum is {} bytes",
            saved, min_bytes
        ));
    }
    Ok(saved)
}

/// Expected codec of an audio track after conversion, mirroring `audio_args`.
pub fn expected_audio_codec_for_conversion(
    source_codec: Option<&str>,
    target_audio_codec: &str,
    is_mkv: bool,
) -> Option<String> {
    let source = source_codec?.trim().to_lowercase();
    if source.is_empty() {
        return None;
    }
    let target = target_audio_codec.trim().to_lowercase();
    let encoder = if target == "copy" {
        "aac".to_string()
    } else {
        target.clone()
    };
    let copy = if target == "copy" {
        is_mkv || is_audio_codec_mp4_compatible(Some(&source))
    } else if is_mkv {
        source == target
    } else {
        is_audio_codec_mp4_compatible(Some(&source))
    };
    Some(if copy { source } else { encoder })
}

/// The only FFmpeg `-v error` line tolerated by output verification is the
/// known benign Opus packet-header message emitted on otherwise valid files.
pub fn is_benign_ffmpeg_verify_line(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("[opus @ ") && line.ends_with("] Error parsing Opus packet header.")
}

/// Validate probed metadata of the converted output against the source.
pub fn validate_probe_metadata(
    options: &ConversionOptions,
    source: &jmedia_video::probe::ProbeInfo,
    output: &jmedia_video::probe::ProbeInfo,
    source_color: &SourceVideoInfo,
    output_color: &SourceVideoInfo,
) -> Result<(), String> {
    let target = options.target_codec.trim().to_lowercase();
    let expected_video = if target.starts_with("hevc") || target.starts_with("h265") {
        "hevc"
    } else if target.starts_with("av1") {
        "av1"
    } else {
        "h264"
    };
    let actual_video = output
        .video_codec
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let codec_ok = actual_video == expected_video
        || (expected_video == "h264" && actual_video == "avc")
        || (expected_video == "hevc" && actual_video == "h265");
    if !codec_ok {
        return Err(format!(
            "Video codec mismatch: expected {}, got {}",
            expected_video,
            if actual_video.is_empty() {
                "<missing>"
            } else {
                &actual_video
            }
        ));
    }

    if source.duration_seconds > 0 {
        if output.duration_seconds <= 0 {
            return Err("Converted output has no duration".to_string());
        }
        let tolerance = (2i64).max((source.duration_seconds as f64 * 0.02).round() as i64);
        let diff = (source.duration_seconds - output.duration_seconds).abs();
        if diff > tolerance {
            return Err(format!(
                "Duration mismatch: source={}s output={}s (tolerance {}s)",
                source.duration_seconds, output.duration_seconds, tolerance
            ));
        }
    }

    if source.width > 0 && source.height > 0 {
        if options.max_height <= 0 {
            if output.width != source.width || output.height != source.height {
                return Err(format!(
                    "Resolution changed: {}x{} -> {}x{}",
                    source.width, source.height, output.width, output.height
                ));
            }
        } else if output.width <= 0
            || output.height <= 0
            || output.width > source.width
            || output.height > source.height
            || output.height > options.max_height + 2
        {
            return Err(format!(
                "Resolution violates max height {}: source={}x{} output={}x{}",
                options.max_height, source.width, source.height, output.width, output.height
            ));
        }
    }

    if source.frame_rate > 0.0 {
        if output.frame_rate <= 0.0 {
            return Err("Converted output frame rate is missing".to_string());
        }
        let tol = (source.frame_rate * 0.005).max(0.1);
        if (source.frame_rate - output.frame_rate).abs() > tol {
            return Err(format!(
                "Frame rate changed: {:.3} -> {:.3}",
                source.frame_rate, output.frame_rate
            ));
        }
    }

    if source.audio_tracks.len() != output.audio_tracks.len() {
        return Err(format!(
            "Audio track count changed: {} -> {}",
            source.audio_tracks.len(),
            output.audio_tracks.len()
        ));
    }
    let is_mkv = options.target_container.eq_ignore_ascii_case("mkv");
    for (i, (src_track, out_track)) in source
        .audio_tracks
        .iter()
        .zip(output.audio_tracks.iter())
        .enumerate()
    {
        if let Some(expected) = expected_audio_codec_for_conversion(
            src_track.codec.as_deref(),
            &options.target_audio_codec,
            is_mkv,
        ) {
            let actual = out_track.codec.as_deref().unwrap_or("").trim();
            if !actual.eq_ignore_ascii_case(&expected) {
                return Err(format!(
                    "Audio track {} codec mismatch: expected {}, got {}",
                    i,
                    expected,
                    if actual.is_empty() {
                        "<missing>"
                    } else {
                        actual
                    }
                ));
            }
        }
    }

    if is_mkv {
        if source.subtitle_tracks.len() != output.subtitle_tracks.len() {
            return Err(format!(
                "Subtitle track count changed: {} -> {}",
                source.subtitle_tracks.len(),
                output.subtitle_tracks.len()
            ));
        }
    } else {
        let expected_text = source
            .subtitle_tracks
            .iter()
            .filter(|t| {
                t.codec
                    .as_deref()
                    .map(|c| {
                        let c = c.to_lowercase();
                        TEXT_SUBTITLE_CODECS.contains(&c.as_str())
                    })
                    .unwrap_or(false)
            })
            .count();
        if output.subtitle_tracks.len() != expected_text {
            return Err(format!(
                "MP4 text subtitle track count mismatch: expected {} got {}",
                expected_text,
                output.subtitle_tracks.len()
            ));
        }
    }

    if source_color.is_hdr()
        && !needs_tone_map(&options.target_codec, source_color)
        && !output_color.is_hdr()
    {
        return Err("HDR colour transfer was not preserved in converted output".to_string());
    }
    if source_color.is_high_bit_depth()
        && keeps_high_bit_depth(&options.target_codec, source_color)
        && !output_color.is_high_bit_depth()
    {
        return Err("High bit depth was not preserved in converted output".to_string());
    }
    if !(options.target_codec.starts_with("h264") && source_color.is_hdr()) {
        let comparisons = [
            (
                "color_transfer",
                source_color.color_transfer.as_deref(),
                output_color.color_transfer.as_deref(),
            ),
            (
                "color_primaries",
                source_color.color_primaries.as_deref(),
                output_color.color_primaries.as_deref(),
            ),
            (
                "color_space",
                source_color.color_space.as_deref(),
                output_color.color_space.as_deref(),
            ),
        ];
        for (name, src, out) in comparisons {
            if let Some(src) = src.filter(|s| !s.trim().is_empty()) {
                let out = out.unwrap_or("").trim();
                if !out.eq_ignore_ascii_case(src.trim()) {
                    return Err(format!(
                        "Colour metadata {} mismatch: source={}, output={}",
                        name,
                        src,
                        if out.is_empty() { "<missing>" } else { out }
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Free bytes available to the current process on the filesystem containing
/// `path` (`File.getFreeSpace()` equivalent).
fn free_space_bytes(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut available: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 { Some(available) } else { None }
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
        if rc == 0 {
            Some(stats.f_bavail as u64 * stats.f_frsize as u64)
        } else {
            None
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(codec: Option<&str>, channels: Option<i64>) -> ConversionAudioTrack {
        ConversionAudioTrack {
            codec: codec.map(str::to_string),
            channels,
            is_default: false,
        }
    }

    #[test]
    fn high_bit_depth_and_tone_map_rules() {
        let sdr8 = SourceVideoInfo {
            pix_fmt: Some("yuv420p".to_string()),
            color_transfer: Some("bt709".to_string()),
            ..Default::default()
        };
        let hdr10 = SourceVideoInfo {
            pix_fmt: Some("yuv420p10le".to_string()),
            color_transfer: Some("smpte2084".to_string()),
            ..Default::default()
        };
        let hlg = SourceVideoInfo {
            pix_fmt: Some("yuv420p10be".to_string()),
            color_transfer: Some("arib-std-b67".to_string()),
            ..Default::default()
        };
        assert!(!sdr8.is_high_bit_depth());
        assert!(hdr10.is_high_bit_depth());
        assert!(hdr10.is_hdr());
        assert!(hlg.is_hdr());
        assert!(!keeps_high_bit_depth("h264", &hdr10));
        assert!(keeps_high_bit_depth("hevc", &hdr10));
        assert!(keeps_high_bit_depth("av1", &hlg));
        assert!(needs_tone_map("h264", &hdr10));
        assert!(!needs_tone_map("hevc", &hdr10));
        assert!(!needs_tone_map("h264", &sdr8));
    }

    #[test]
    fn audio_args_match_java_rules() {
        assert!(is_audio_codec_mp4_compatible(None));
        assert!(is_audio_codec_mp4_compatible(Some("AC3")));
        assert!(!is_audio_codec_mp4_compatible(Some("dts")));

        let empty = audio_args(&[], "aac", false);
        assert_eq!(empty, vec!["-c:a", "aac", "-b:a", "384k"]);
        let empty_copy_mkv = audio_args(&[], "copy", true);
        assert_eq!(empty_copy_mkv, vec!["-c:a", "copy"]);

        let tracks = vec![
            track(Some("aac"), Some(2)),
            track(Some("ac3"), Some(6)),
            track(Some("dts"), Some(8)),
        ];
        let mp4 = audio_args(&tracks, "aac", false);
        assert_eq!(
            mp4,
            vec![
                "-c:a:0",
                "copy",
                "-bsf:a:0",
                "aac_adtstoasc",
                "-c:a:1",
                "copy",
                "-c:a:2",
                "aac",
                "-b:a:2",
                "512k"
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
        let mkv_copy = audio_args(&tracks, "copy", true);
        assert_eq!(
            mkv_copy,
            vec!["-c:a:0", "copy", "-c:a:1", "copy", "-c:a:2", "copy"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        let eac3_71 = audio_args(&[track(Some("dts"), Some(8))], "eac3", false);
        assert_eq!(
            eac3_71,
            vec!["-ac:a:0", "6", "-c:a:0", "eac3", "-b:a:0", "448k"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        let mkv_same = audio_args(&[track(Some("ac3"), Some(6))], "ac3", true);
        assert_eq!(
            mkv_same,
            vec!["-c:a:0", "copy"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn strip_extension_and_scale_filter() {
        assert_eq!(
            VideoConversionService::strip_extension("movie.mkv"),
            "movie"
        );
        assert_eq!(VideoConversionService::strip_extension("movie"), "movie");
        assert_eq!(
            VideoConversionService::strip_extension("my.movie.mp4"),
            "my.movie"
        );
        assert_eq!(
            VideoConversionService::build_scale_filter(
                None,
                "libx264",
                720,
                Some("1920x1080"),
                "nv12"
            ),
            Some("scale=1280:720".to_string())
        );
        assert_eq!(
            VideoConversionService::build_scale_filter(
                None,
                "libx264",
                1080,
                Some("1920x1080"),
                "nv12"
            ),
            None
        );
        assert_eq!(
            VideoConversionService::build_scale_filter(
                None,
                "libx264",
                0,
                Some("1920x1080"),
                "nv12"
            ),
            None
        );
        assert_eq!(
            VideoConversionService::build_scale_filter(None, "libx264", 720, None, "nv12"),
            Some("scale=1280:720".to_string())
        );
        assert_eq!(
            VideoConversionService::build_scale_filter(
                Some("hevc_cuvid"),
                "h264_nvenc",
                720,
                Some("3840x2160"),
                "p010"
            ),
            Some("scale_cuda=1280:720:format=p010".to_string())
        );
        assert_eq!(
            VideoConversionService::build_format_filter(
                Some("hevc_qsv"),
                Some("h264_qsv"),
                Some("3840x2160"),
                "nv12"
            ),
            Some("scale_qsv=3840:2160:format=nv12".to_string())
        );
        assert_eq!(
            VideoConversionService::build_format_filter(
                Some("hevc_cuvid"),
                Some("h264_amf"),
                Some("3840x2160"),
                "nv12"
            ),
            None
        );
    }

    #[test]
    fn hi10p_h264_skips_hardware_decode() {
        let hi10p = SourceVideoInfo {
            pix_fmt: Some("yuv420p10le".to_string()),
            ..Default::default()
        };
        let eight_bit = SourceVideoInfo {
            pix_fmt: Some("yuv420p".to_string()),
            ..Default::default()
        };
        assert!(hardware_decode_unsupported(Some("h264"), &hi10p));
        assert!(hardware_decode_unsupported(Some("avc1"), &hi10p));
        assert!(!hardware_decode_unsupported(Some("h264"), &eight_bit));
        assert!(!hardware_decode_unsupported(Some("hevc"), &hi10p));
        assert!(!hardware_decode_unsupported(None, &hi10p));
    }

    #[test]
    fn upload_filters_for_software_decode_hardware_encode() {
        assert_eq!(
            build_upload_filter("hevc_qsv", 0, Some("1920x1080"), true, "p010"),
            Some("format=p010,hwupload=extra_hw_frames=64".to_string())
        );
        assert_eq!(
            build_upload_filter("hevc_qsv", 720, Some("1920x1080"), true, "p010"),
            Some("scale=1280:720,format=p010,hwupload=extra_hw_frames=64".to_string())
        );
        assert_eq!(
            build_upload_filter("h264_qsv", 1080, Some("1920x1080"), false, "nv12"),
            Some("format=nv12,hwupload=extra_hw_frames=64".to_string())
        );
        assert_eq!(
            build_upload_filter("hevc_vaapi", 0, Some("1920x1080"), true, "p010"),
            Some("format=p010le|vaapi,hwupload".to_string())
        );
        assert_eq!(
            build_upload_filter("h264_vaapi", 720, Some("1920x1080"), false, "nv12"),
            Some("scale=1280:720,format=nv12|vaapi,hwupload".to_string())
        );
        assert_eq!(
            build_upload_filter("hevc_nvenc", 0, Some("1920x1080"), true, "p010"),
            None
        );
    }

    #[test]
    fn attempt_encoders_and_presets_match_java() {
        let hw = vec![
            "hevc_nvenc".to_string(),
            "hevc_qsv".to_string(),
            "h264_nvenc".to_string(),
        ];
        assert_eq!(
            select_attempt_encoders("hevc", true, &hw),
            vec![
                "hevc_nvenc".to_string(),
                "hevc_qsv".to_string(),
                "libx265".to_string()
            ]
        );
        assert_eq!(
            select_attempt_encoders("h264", true, &hw),
            vec!["h264_nvenc".to_string(), "libx264".to_string()]
        );
        assert_eq!(
            select_attempt_encoders("av1", true, &hw),
            vec!["libsvtav1".to_string()]
        );
        assert_eq!(
            select_attempt_encoders("h264", false, &hw),
            vec!["libx264".to_string()]
        );
        let mut opts = ConversionOptions::defaults();
        opts.preset = Some("slow".to_string());
        assert_eq!(select_conversion_preset(&opts, "h264_nvenc", true), "slow");
        opts.preset = None;
        assert_eq!(select_conversion_preset(&opts, "h264_nvenc", true), "fast");
        assert_eq!(select_conversion_preset(&opts, "h264_amf", true), "speed");
        assert_eq!(select_conversion_preset(&opts, "hevc_qsv", true), "fast");
        assert_eq!(
            select_conversion_preset(&opts, "h264_videotoolbox", true),
            "fast"
        );
        assert_eq!(
            select_conversion_preset(&opts, "h264_vaapi", true),
            "medium"
        );
        assert_eq!(
            select_conversion_preset(&opts, "libx264", false),
            "veryfast"
        );
    }

    #[test]
    fn hardware_quality_args_match_java() {
        assert_eq!(
            hardware_quality_args("h264_nvenc", 23, "fast", false),
            vec![
                "-preset",
                "fast",
                "-rc",
                "vbr",
                "-cq",
                "23",
                "-profile:v",
                "high"
            ]
        );
        assert_eq!(
            hardware_quality_args("hevc_nvenc", 23, "fast", true),
            vec![
                "-preset",
                "fast",
                "-rc",
                "vbr",
                "-cq",
                "23",
                "-profile:v",
                "main10"
            ]
        );
        assert_eq!(
            hardware_quality_args("av1_nvenc", 23, "fast", false),
            vec!["-preset", "fast", "-rc", "vbr", "-cq", "23"]
        );
        assert_eq!(
            hardware_quality_args("hevc_qsv", 23, "fast", true),
            vec![
                "-preset",
                "fast",
                "-global_quality",
                "23",
                "-profile:v",
                "main10"
            ]
        );
        assert_eq!(
            hardware_quality_args("h264_amf", 23, "speed", false),
            vec!["-usage", "transcoding", "-quality", "quality"]
        );
        assert_eq!(
            hardware_quality_args("h264_videotoolbox", 23, "fast", false),
            vec!["-quality", "70"]
        );
        assert_eq!(
            hardware_quality_args("h264_vaapi", 23, "medium", false),
            vec!["-rc_mode", "CQP", "-qp", "23"]
        );
    }

    #[test]
    fn optimizer_conversion_defaults_are_backward_compatible() {
        let opts = ConversionOptions::defaults();
        assert!(!opts.verify_output);
        assert_eq!(opts.min_savings_percent, DEFAULT_MIN_SAVINGS_PERCENT);
        assert_eq!(opts.min_savings_bytes, DEFAULT_MIN_SAVINGS_BYTES);
        assert!(opts.keep_original);
    }

    #[test]
    fn savings_validation_and_attachment_flags() {
        let saved = validate_savings(1_000_000_000, 700_000_000, 5, 25 * 1024 * 1024)
            .expect("30% saving passes");
        assert_eq!(saved, 300_000_000);
        assert!(validate_savings(1_000_000_000, 980_000_000, 5, 25 * 1024 * 1024).is_err());
        assert!(validate_savings(1_000_000_000, 1_100_000_000, 5, 25 * 1024 * 1024).is_err());
        assert!(validate_savings(0, 100, 5, 25 * 1024 * 1024).is_err());
        assert_eq!(
            validate_savings(120_060_380, 112_720_034, 0, 0).expect("any positive saving passes"),
            7_340_346
        );
        assert_eq!(
            mkv_attachment_args(true),
            vec!["-map", "0:t?", "-c:t", "copy"]
        );
        assert!(mkv_attachment_args(false).is_empty());
    }

    #[test]
    fn audio_codec_expectations_match_audio_args() {
        assert_eq!(
            expected_audio_codec_for_conversion(Some("opus"), "copy", true),
            Some("opus".to_string())
        );
        assert_eq!(
            expected_audio_codec_for_conversion(Some("dts"), "copy", false),
            Some("aac".to_string())
        );
        assert_eq!(
            expected_audio_codec_for_conversion(Some("ac3"), "copy", false),
            Some("ac3".to_string())
        );
        assert_eq!(
            expected_audio_codec_for_conversion(Some("dts"), "aac", true),
            Some("aac".to_string())
        );
        assert_eq!(
            expected_audio_codec_for_conversion(None, "copy", true),
            None
        );
    }

    #[test]
    fn ffmpeg_verify_lines_ignore_only_known_opus_noise() {
        assert!(is_benign_ffmpeg_verify_line(
            "[opus @ 0x55b86672c8c0] Error parsing Opus packet header."
        ));
        assert!(!is_benign_ffmpeg_verify_line(
            "[matroska,webm @ 0x1] 0x00 at pos 11526016 invalid as first byte of an EBML number"
        ));
        assert!(!is_benign_ffmpeg_verify_line(
            "[hevc @ 0x1] Could not find ref with POC 981"
        ));
    }

    #[test]
    fn probe_metadata_validation_checks_streams_hdr_and_colour() {
        let mut opts = ConversionOptions::defaults();
        opts.target_codec = "hevc".to_string();
        opts.target_container = "mkv".to_string();
        opts.target_audio_codec = "copy".to_string();
        opts.max_height = 0;
        let mut source = jmedia_video::probe::ProbeInfo {
            duration_seconds: 1432,
            width: 1920,
            height: 1080,
            video_codec: Some("h264".to_string()),
            frame_rate: 23.976,
            audio_codec: Some("opus".to_string()),
            ..Default::default()
        };
        source.audio_tracks = vec![jmedia_video::probe::ProbeTrack {
            codec: Some("opus".to_string()),
            ..Default::default()
        }];
        source.subtitle_tracks = vec![jmedia_video::probe::ProbeTrack {
            codec: Some("ass".to_string()),
            ..Default::default()
        }];
        let mut output = source.clone();
        output.video_codec = Some("hevc".to_string());
        let src_color = SourceVideoInfo {
            pix_fmt: Some("yuv420p10le".to_string()),
            color_transfer: Some("smpte2084".to_string()),
            color_primaries: Some("bt2020".to_string()),
            color_space: Some("bt2020nc".to_string()),
            ..Default::default()
        };
        let out_color = src_color.clone();
        assert!(validate_probe_metadata(&opts, &source, &output, &src_color, &out_color).is_ok());
        let mut wrong_codec = output.clone();
        wrong_codec.video_codec = Some("h264".to_string());
        assert!(
            validate_probe_metadata(&opts, &source, &wrong_codec, &src_color, &out_color).is_err()
        );
        let mut missing_sub = output.clone();
        missing_sub.subtitle_tracks.clear();
        assert!(
            validate_probe_metadata(&opts, &source, &missing_sub, &src_color, &out_color).is_err()
        );
        let sdr_color = SourceVideoInfo {
            pix_fmt: Some("yuv420p".to_string()),
            color_transfer: Some("bt709".to_string()),
            color_primaries: Some("bt709".to_string()),
            color_space: Some("bt709".to_string()),
            ..Default::default()
        };
        let mut wrong_color = sdr_color.clone();
        wrong_color.color_primaries = Some("bt2020".to_string());
        assert!(validate_probe_metadata(&opts, &source, &output, &sdr_color, &sdr_color).is_ok());
        assert!(
            validate_probe_metadata(&opts, &source, &output, &sdr_color, &wrong_color).is_err()
        );
    }

    #[test]
    fn frame_rate_and_frame_progress_fallback() {
        assert!((parse_frame_rate("24000/1001") - 23.976023976).abs() < 0.001);
        assert_eq!(parse_frame_rate("25"), 25.0);
        assert_eq!(parse_frame_rate(""), 0.0);
        assert_eq!(parse_frame_rate("0/0"), 0.0);
        assert_eq!(progress_from_frame(500.0, 1000.0), Some(50.0));
        assert_eq!(progress_from_frame(999.0, 1000.0), Some(99.0));
        assert_eq!(progress_from_frame(1200.0, 1000.0), Some(99.0));
        assert_eq!(progress_from_frame(0.0, 1000.0), Some(0.0));
        assert_eq!(progress_from_frame(10.0, 0.0), None);
        assert_eq!(progress_from_frame(10.0, f64::NAN), None);
    }
}
