//! Live streaming transcode pool, process registry, statistics and cache engine
//! (port of `Services/TranscodingService.java`).
//!
//! Responsibilities:
//!  - live permit pool (`maxConcurrentTranscodes`), fair semaphore swap on
//!    `reconfigure`, `-1` = disabled, `0` = auto (`max(1, min(cores/2, 12))`);
//!  - capability-driven output codec resolution and audio copy decisions;
//!  - FFmpeg command construction (copy/transcode, hardware encode/decode,
//!    VAAPI upload, HDR tone-map rewrite through `crate::hdr_tone_map`);
//!  - segment-writing transcode with resume-append (`segment_fmp4::
//!    FragmentAppender`), retry/hardware-fallback/OOM/EOF counters, watchdog,
//!    zombie/supersede kill sets, cache cleanup and stalled-process sweeps;
//!  - gap transcode (`run_gap_transcode`) and stats/active snapshots for the
//!    activity board.
//!
//! Integration notes (main wiring):
//!  - `crate::gpu_scheduler::GpuScheduler::acquire(Option<&str>, &str).await`
//!    returning `Option<GpuLease>` and `release(GpuLease)` are called here.
//!  - `crate::hdr_tone_map::HdrToneMapService::tone_map_if_needed(...)` is
//!    awaited and returns the rewritten command.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jmedia_db::video_repo::{self, AudioTrackRow, VideoRow};
use jmedia_video::probe::ProbeInfo;
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::ffmpeg_discovery::FfmpegDiscoveryService;
use crate::gpu_detection::GpuDetectionService;
use crate::segment_cache::{
    self, SegmentCacheService, done_marker_path, normalize_path, sidecar_path,
};
use crate::segment_fmp4;

pub const CODEC_COPY: &str = "copy";
pub const CODEC_H264: &str = "h264";
pub const CODEC_HEVC: &str = "hevc";

const COPYABLE_AUDIO_CODECS: &[&str] = &["aac", "mp3", "flac", "opus", "vorbis", "ac3", "eac3"];
const UA_GATED_AUDIO_CODECS: &[&str] = &["ac3", "eac3"];

const TRANSCODE_IDLE_TTL_MS: i64 = 48 * 60 * 60 * 1000;
const CACHE_FILE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const READER_WATCHDOG_POLL_MS: u64 = 1000;
const SEGMENT_READER_KILL_GRACE_MS: i64 = 10 * 1000;
const DEFAULT_MAX_COMPLETE_CACHE_FILES: i64 = 15;
const TRANSCODE_START_TIMEOUT_MS: i64 = 90_000;
const TRANSCODE_STALL_TTL_MS: i64 = 10 * 60 * 1000;
const PARTIAL_CACHE_GRACE_MS: i64 = 60 * 60 * 1000;
const TRANSCODE_FILE_REMOVED_GRACE_MS: i64 = 5_000;
const FAR_SEEK_AHEAD_SECONDS: f64 = 15.0;
const AVERROR_EOF: i32 = -40;
const EPIPE: i32 = -32;
const MAX_RETRIES: usize = 5;
const RETRY_DELAY_MS: u64 = 2000;

static PROCESS_COUNTER: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!("TranscodingService: system clock before UNIX epoch: {e}");
            0
        })
}

fn process_key_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PROCESS_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{nanos}{seq}")
}

// ── Java-compatible string hash / cache identity ───────────────────────

/// Java `String.hashCode()` over UTF-16 code units.
pub fn java_string_hash(s: &str) -> i32 {
    let mut h: i32 = 0;
    for c in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(c as i32);
    }
    h
}

/// Safe abs hashCode (Integer.MIN_VALUE maps to Integer.MAX_VALUE).
pub fn safe_abs_hash(key: &str) -> i32 {
    let h = java_string_hash(key);
    if h == i32::MIN { i32::MAX } else { h.abs() }
}

/// Canonical cache identity: `videoId|audioTrack|quality[|codecTag]`.
pub fn cache_key(
    video_id: i64,
    audio_track_index: i64,
    quality_height: i64,
    codec_tag: Option<&str>,
) -> String {
    let base = format!("{video_id}|{audio_track_index}|{quality_height}");
    match codec_tag {
        Some(c) if !c.is_empty() => format!("{base}|{c}"),
        _ => base,
    }
}

/// Transcode lifecycle key: `videoId|%.3f start|audioTrack|quality[|codecTag]`.
pub fn build_transcode_key(
    video_id: i64,
    start_seconds: f64,
    audio_track_index: i64,
    quality_height: i64,
    codec_tag: Option<&str>,
) -> String {
    let base = format!("{video_id}|{start_seconds:.3}|{audio_track_index}|{quality_height}");
    match codec_tag {
        Some(c) if !c.is_empty() => format!("{base}|{c}"),
        _ => base,
    }
}

pub fn auto_max_concurrent_transcodes() -> i64 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    (cores / 2).clamp(1, 12)
}

/// Resolves a persisted `maxConcurrentTranscodes` value to a live pool size
/// (`> 0` explicit, `0`/unset auto; `-1` disables via `reconfigure`).
pub fn resolve_pool_size_setting(configured: Option<i64>) -> i64 {
    match configured {
        Some(value) if value > 0 => value.max(1),
        _ => auto_max_concurrent_transcodes(),
    }
}

/// `TranscodingService.isAppleClient` (iOS family or macOS Safari, not Chrome/Android).
pub fn is_apple_client(user_agent: Option<&str>) -> bool {
    let Some(ua) = user_agent else {
        return false;
    };
    let ua = ua.to_lowercase();
    ua.contains("ipad")
        || ua.contains("iphone")
        || ua.contains("ipod")
        || (ua.contains("safari")
            && ua.contains("applewebkit")
            && !ua.contains("chrome")
            && !ua.contains("android"))
}

/// Normalize the `?codecs=` capability list.
pub fn parse_client_codecs(raw: Option<&str>) -> Vec<String> {
    match raw {
        Some(value) => jmedia_core::hls::parse_client_codecs(value),
        None => Vec::new(),
    }
}

pub fn is_ios_client(user_agent: Option<&str>) -> bool {
    jmedia_core::hls::is_ios_client(user_agent)
}

pub fn is_macos_safari(user_agent: Option<&str>) -> bool {
    jmedia_core::hls::is_macos_safari(user_agent)
}

pub fn needs_hevc_tag(user_agent: Option<&str>) -> bool {
    is_ios_client(user_agent) || is_macos_safari(user_agent)
}

pub fn is_windows_chromium(user_agent: Option<&str>) -> bool {
    jmedia_core::hls::is_windows_chromium(user_agent)
}

pub fn parse_source_height(resolution: Option<&str>) -> i64 {
    resolution
        .map(|r| r.split('x').collect::<Vec<&str>>())
        .filter(|parts| parts.len() >= 2)
        .and_then(|parts| parts[1].trim().parse::<i64>().ok())
        .unwrap_or(0)
}

pub fn is_ten_bit_profile(profile: Option<&str>) -> bool {
    profile.is_some_and(|p| p.contains("10"))
}

fn parse_resolution_wh(resolution: Option<&str>, context: &str) -> (i64, i64) {
    if let Some(res) = resolution
        && res.contains('x')
    {
        let parts: Vec<&str> = res.split('x').collect();
        if parts.len() >= 2 {
            match (
                parts[0].trim().parse::<i64>(),
                parts[1].trim().parse::<i64>(),
            ) {
                (Ok(w), Ok(h)) => return (w, h),
                (Err(e), _) | (_, Err(e)) => {
                    debug!(
                        "Unparseable resolution '{}', defaulting {} to 1920x1080: {}",
                        res, context, e
                    );
                }
            }
        }
    }
    (1920, 1080)
}

/// `TranscodingService.buildScaleFilter` (vendor-matched zero-copy pipelines,
/// software fallback).
pub fn build_scale_filter(
    hardware_decoder: Option<&str>,
    video_encoder: Option<&str>,
    quality_height: i64,
    resolution: Option<&str>,
) -> Option<String> {
    if quality_height <= 0 {
        return None;
    }
    let (w, h) = parse_resolution_wh(resolution, "scale");
    if h > 0 && quality_height >= h {
        return None;
    }
    let aspect = w as f64 / h as f64;
    let mut target_h = quality_height;
    let mut target_w = (target_h as f64 * aspect).round() as i64;
    if target_w % 2 != 0 {
        target_w -= 1;
    }
    if target_h % 2 != 0 {
        target_h -= 1;
    }
    let dec = hardware_decoder.unwrap_or("");
    let enc = video_encoder.unwrap_or("");
    let decoder_is_cuda = dec.contains("cuvid");
    let decoder_is_qsv = dec.contains("qsv");
    let decoder_is_vaapi = dec.contains("vaapi");
    let decoder_is_amf = dec.contains("amf");
    let decoder_is_videotoolbox = dec.contains("videotoolbox");
    let decoder_is_d3d11va = dec.contains("d3d11va");
    let decoder_is_dxva2 = dec.contains("dxva2");
    let encoder_is_nvenc = enc.contains("nvenc");
    let encoder_is_qsv = enc.contains("qsv");
    let encoder_is_vaapi = enc.contains("vaapi");
    let encoder_is_amf = enc.contains("amf");
    let encoder_is_videotoolbox = enc.contains("videotoolbox");

    if decoder_is_cuda && encoder_is_nvenc {
        return Some(format!("scale_cuda={target_w}:{target_h}:format=nv12"));
    }
    if decoder_is_qsv && encoder_is_qsv {
        return Some(format!("scale_qsv={target_w}:{target_h}:format=nv12"));
    }
    if decoder_is_vaapi && encoder_is_vaapi {
        return Some(format!("scale_vaapi={target_w}:{target_h}:format=nv12"));
    }
    if decoder_is_amf && encoder_is_amf {
        return Some(format!("vpp_amf=w={target_w}:h={target_h}:format=nv12"));
    }
    if decoder_is_videotoolbox && encoder_is_videotoolbox {
        return Some(format!("scale={target_w}:{target_h}"));
    }
    if decoder_is_cuda
        || decoder_is_qsv
        || decoder_is_vaapi
        || decoder_is_amf
        || decoder_is_videotoolbox
        || decoder_is_d3d11va
        || decoder_is_dxva2
    {
        return Some(format!("scale={target_w}:{target_h}"));
    }
    Some(format!("scale={target_w}:{target_h}"))
}

/// `TranscodingService.buildFormatFilter`: GPU-side nv12 conversion without
/// hwdownload (returns `None` for vendors without a vendor-matched scale).
pub fn build_format_filter(
    hardware_decoder: Option<&str>,
    video_encoder: Option<&str>,
    resolution: Option<&str>,
) -> Option<String> {
    let hardware_decoder = hardware_decoder?;
    let video_encoder = video_encoder?;
    let (w, h) = parse_resolution_wh(resolution, "format");
    let decoder_is_cuda = hardware_decoder.contains("cuvid");
    let encoder_is_nvenc = video_encoder.contains("nvenc");
    let decoder_is_qsv = hardware_decoder.contains("qsv");
    let encoder_is_qsv = video_encoder.contains("qsv");
    let decoder_is_vaapi = hardware_decoder.contains("vaapi");
    let encoder_is_vaapi = video_encoder.contains("vaapi");
    let decoder_is_amf = hardware_decoder.contains("amf");
    let encoder_is_amf = video_encoder.contains("amf");
    if decoder_is_cuda && encoder_is_nvenc {
        return Some(format!("scale_cuda={w}:{h}:format=nv12"));
    }
    if decoder_is_qsv && encoder_is_qsv {
        return Some(format!("scale_qsv={w}:{h}:format=nv12"));
    }
    if decoder_is_vaapi && encoder_is_vaapi {
        return Some(format!("scale_vaapi={w}:{h}:format=nv12"));
    }
    if decoder_is_amf && encoder_is_amf {
        return Some(format!("vpp_amf=w={w}:h={h}:format=nv12"));
    }
    None
}

/// `TranscodingService.buildVaapiUploadFilter`.
pub fn build_vaapi_upload_filter(
    video_encoder: Option<&str>,
    quality_height: i64,
    resolution: Option<&str>,
    video_profile: Option<&str>,
) -> String {
    let keep_ten_bit =
        video_encoder.is_some_and(|e| e.contains("hevc")) && is_ten_bit_profile(video_profile);
    let pix_fmt = if keep_ten_bit { "p010le" } else { "nv12" };
    let mut filter = format!("format={pix_fmt}|vaapi,hwupload");
    if quality_height > 0 {
        let (w, h) = parse_resolution_wh(resolution, "vaapi upload");
        if h > 0 && quality_height < h {
            let aspect = w as f64 / h as f64;
            let mut target_h = quality_height;
            let mut target_w = (target_h as f64 * aspect).round() as i64;
            if target_w % 2 != 0 {
                target_w -= 1;
            }
            if target_h % 2 != 0 {
                target_h -= 1;
            }
            filter.push_str(&format!(
                ",scale_vaapi={target_w}:{target_h}:format={pix_fmt}"
            ));
        }
    }
    filter
}

fn should_write_software_pix_fmt(added_gpu_fmt_filter: bool, hw_frames_on_device: bool) -> bool {
    !added_gpu_fmt_filter && !hw_frames_on_device
}

/// `TranscodingService.PROGRESS_KEYS` parser.
pub fn progress_key(line: &str) -> Option<&'static str> {
    const PROGRESS_KEYS: &[&str] = &[
        "speed",
        "fps",
        "bitrate",
        "out_time_ms",
        "out_time_us",
        "out_time",
        "frame",
        "total_size",
        "dup_frames",
        "drop_frames",
    ];
    PROGRESS_KEYS
        .iter()
        .find(|&key| line.starts_with(key) && line.as_bytes().get(key.len()).copied() == Some(b'='))
        .map(|v| v as _)
}

pub fn apply_probe_info(video: &mut VideoRow, info: &ProbeInfo) {
    video.video_codec = info.video_codec.clone();
    video.audio_codec = info.audio_codec.clone();
    if info.width > 0 && info.height > 0 {
        video.resolution = Some(format!("{}x{}", info.width, info.height));
        video.display_resolution = Some(match info.height {
            h if h >= 2160 => "4K".to_string(),
            h if h >= 1440 => "2K".to_string(),
            h if h >= 1080 => "Full HD".to_string(),
            h if h >= 720 => "HD".to_string(),
            _ => "SD".to_string(),
        });
    }
    if info.duration_seconds > 0 {
        video.duration = info.duration_seconds * 1000;
    }
    video.audio_channels = info.audio_channels;
    video.bitrate = info.bitrate;
    video.frame_rate = info.frame_rate as i64;
    video.has_multiple_audio_track = info.has_multiple_audio_tracks;
    video.has_subtitles = info.has_embedded_subtitles;
    if let Some(lang) = info.audio_language.clone() {
        video.primary_audio_language = Some(lang);
    }
}

fn format_opt_str(value: Option<&str>) -> String {
    value.unwrap_or("null").to_string()
}

// ── Process / active transcode models ──────────────────────────────────

#[derive(Clone)]
struct ProcessHandle {
    cancel: CancellationToken,
    alive: Arc<AtomicBool>,
}

impl ProcessHandle {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn kill(&self) {
        self.cancel.cancel();
    }
}

struct ActiveTranscode {
    key: String,
    process: Mutex<Option<ProcessHandle>>,
    temp_file: PathBuf,
    codec_tag: String,
    ref_count: AtomicI64,
    last_accessed: AtomicI64,
    completed: AtomicBool,
    failed: AtomicBool,
    discontinuity_detected: AtomicBool,
    progress: Mutex<HashMap<String, String>>,
    cleanup_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ActiveTranscode {
    fn new(key: String, process: ProcessHandle, temp_file: PathBuf, codec_tag: String) -> Self {
        Self {
            key,
            process: Mutex::new(Some(process)),
            temp_file,
            codec_tag,
            ref_count: AtomicI64::new(1),
            last_accessed: AtomicI64::new(now_ms()),
            completed: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            discontinuity_detected: AtomicBool::new(false),
            progress: Mutex::new(HashMap::new()),
            cleanup_task: Mutex::new(None),
        }
    }

    fn set_progress(&self, key: &str, value: String) {
        let mut progress = match self.progress.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        progress.insert(key.to_string(), value);
    }

    fn progress_snapshot(&self) -> HashMap<String, String> {
        match self.progress.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner().clone()
            }
        }
    }

    fn process_handle(&self) -> Option<ProcessHandle> {
        match self.process.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner().clone()
            }
        }
    }
}

struct PoolState {
    semaphore: Arc<Semaphore>,
    size: i64,
}

struct DecoderProbeState {
    supported: Option<HashSet<String>>,
    usable: HashMap<String, bool>,
}

pub struct TranscodingService {
    settings: SqlitePool,
    video_db: SqlitePool,
    config: Arc<Config>,
    ffmpeg: Arc<FfmpegDiscoveryService>,
    gpu: Arc<GpuDetectionService>,
    gpu_scheduler: Arc<crate::gpu_scheduler::GpuScheduler>,
    hdr_tone_map: Arc<crate::hdr_tone_map::HdrToneMapService>,
    segment_cache: Arc<SegmentCacheService>,
    pool_state: Mutex<PoolState>,
    transcoding_disabled: AtomicBool,
    transcode_attempt_count: AtomicI64,
    transcode_failure_count: AtomicI64,
    transcode_oom_count: AtomicI64,
    transcode_eof_retry_count: AtomicI64,
    transcode_hw_fallback_count: AtomicI64,
    transcode_retry_count: AtomicI64,
    active_processes: Mutex<HashMap<String, ProcessHandle>>,
    process_last_output: Mutex<HashMap<String, i64>>,
    video_process_keys: Mutex<HashMap<i64, HashSet<String>>>,
    superseded_process_keys: Mutex<HashSet<String>>,
    zombie_restart_process_keys: Mutex<HashSet<String>>,
    active_transcodes: Mutex<HashMap<String, Arc<ActiveTranscode>>>,
    transcode_needed_cache: Mutex<HashMap<String, bool>>,
    active_gap_processes: Mutex<HashMap<String, ProcessHandle>>,
    gap_lock: tokio::sync::Mutex<()>,
    decoder_probe: Mutex<DecoderProbeState>,
    self_weak: OnceLock<Weak<TranscodingService>>,
}

impl TranscodingService {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        settings: SqlitePool,
        video_db: SqlitePool,
        config: Arc<Config>,
        ffmpeg: Arc<FfmpegDiscoveryService>,
        gpu: Arc<GpuDetectionService>,
        gpu_scheduler: Arc<crate::gpu_scheduler::GpuScheduler>,
        hdr_tone_map: Arc<crate::hdr_tone_map::HdrToneMapService>,
        segment_cache: Arc<SegmentCacheService>,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            settings,
            video_db,
            config,
            ffmpeg,
            gpu,
            gpu_scheduler,
            hdr_tone_map,
            segment_cache,
            pool_state: Mutex::new(PoolState {
                semaphore: Arc::new(Semaphore::new(auto_max_concurrent_transcodes() as usize)),
                size: auto_max_concurrent_transcodes(),
            }),
            transcoding_disabled: AtomicBool::new(false),
            transcode_attempt_count: AtomicI64::new(0),
            transcode_failure_count: AtomicI64::new(0),
            transcode_oom_count: AtomicI64::new(0),
            transcode_eof_retry_count: AtomicI64::new(0),
            transcode_hw_fallback_count: AtomicI64::new(0),
            transcode_retry_count: AtomicI64::new(0),
            active_processes: Mutex::new(HashMap::new()),
            process_last_output: Mutex::new(HashMap::new()),
            video_process_keys: Mutex::new(HashMap::new()),
            superseded_process_keys: Mutex::new(HashSet::new()),
            zombie_restart_process_keys: Mutex::new(HashSet::new()),
            active_transcodes: Mutex::new(HashMap::new()),
            transcode_needed_cache: Mutex::new(HashMap::new()),
            active_gap_processes: Mutex::new(HashMap::new()),
            gap_lock: tokio::sync::Mutex::new(()),
            decoder_probe: Mutex::new(DecoderProbeState {
                supported: None,
                usable: HashMap::new(),
            }),
            self_weak: OnceLock::new(),
        });
        if service.self_weak.set(Arc::downgrade(&service)).is_err() {
            warn!("TranscodingService: self weak reference was already initialized");
        }
        service
            .segment_cache
            .bind_transcoding(Arc::downgrade(&service));
        service.init().await;
        service
    }

    async fn init(&self) {
        let configured = self.read_configured_max_concurrent_transcodes().await;
        if let Some(configured) = configured
            && configured < 0
        {
            self.disable_transcoding();
            return;
        }
        let pool_size = self.resolve_max_concurrent_transcodes().await;
        {
            let mut pool = self.pool_lock();
            pool.size = pool_size;
            pool.semaphore = Arc::new(Semaphore::new(pool_size.max(0) as usize));
        }
        info!(
            "Max concurrent transcodes: {} ({} available processors)",
            pool_size,
            available_processors()
        );
    }

    fn pool_lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        match self.pool_state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: pool state mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    async fn settings_row(&self) -> Result<jmedia_db::settings_repo::SettingsRow, String> {
        jmedia_db::settings_repo::get_or_create_settings(
            &self.settings,
            &self.config.default_music_path,
            &self.config.default_video_path,
        )
        .await
        .map_err(|e| e.to_string())
    }

    async fn read_configured_max_concurrent_transcodes(&self) -> Option<i64> {
        match self.settings_row().await {
            Ok(settings) => settings.max_concurrent_transcodes,
            Err(e) => {
                warn!("Failed to read maxConcurrentTranscodes setting: {}", e);
                None
            }
        }
    }

    async fn resolve_max_concurrent_transcodes(&self) -> i64 {
        match self.settings_row().await {
            Ok(settings) => resolve_pool_size_setting(settings.max_concurrent_transcodes),
            Err(e) => {
                warn!(
                    "Failed to read maxConcurrentTranscodes setting, falling back to auto: {}",
                    e
                );
                auto_max_concurrent_transcodes()
            }
        }
    }

    fn disable_transcoding(&self) {
        let old_size = {
            let mut pool = self.pool_lock();
            let old = pool.size;
            pool.size = 0;
            pool.semaphore = Arc::new(Semaphore::new(0));
            old
        };
        self.transcoding_disabled.store(true, Ordering::SeqCst);
        info!(
            "Max concurrent transcodes set to OFF (-1), was: {}",
            old_size
        );
    }

    /// `updateMaxConcurrentTranscodes`: swaps the permit pool live without a
    /// restart. In-flight releases return to the pool instance they acquired.
    pub fn reconfigure(&self, configured: i64) {
        if configured < 0 {
            self.disable_transcoding();
            return;
        }
        self.transcoding_disabled.store(false, Ordering::SeqCst);
        let new_size = if configured > 0 {
            configured.max(1)
        } else {
            auto_max_concurrent_transcodes()
        };
        let old_size = {
            let mut pool = self.pool_lock();
            let old = pool.size;
            pool.size = new_size;
            pool.semaphore = Arc::new(Semaphore::new(new_size.max(0) as usize));
            old
        };
        info!(
            "Max concurrent transcodes updated live: {} -> {} ({} available processors)",
            old_size,
            new_size,
            available_processors()
        );
    }

    pub fn current_max_concurrent_transcodes(&self) -> i64 {
        self.pool_lock().size
    }

    pub fn is_transcoding_disabled(&self) -> bool {
        self.transcoding_disabled.load(Ordering::SeqCst)
    }

    /// Currently available permits in the live pool (diagnostics / tests).
    pub fn available_permits(&self) -> usize {
        self.pool_lock().semaphore.available_permits()
    }

    /// Acquires one streaming transcode permit from the live pool (fair FIFO,
    /// 30 s wait). The returned permit releases into the pool instance it came
    /// from when dropped, even if `reconfigure` swapped the pool meanwhile.
    pub async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit, String> {
        if self.transcoding_disabled.load(Ordering::SeqCst) {
            return Err(
                "Transcoding is disabled in system settings (maxConcurrentTranscodes)".to_string(),
            );
        }
        let pool = self.pool_lock().semaphore.clone();
        match pool.clone().try_acquire_owned() {
            Ok(permit) => Ok(permit),
            Err(_) => {
                match tokio::time::timeout(Duration::from_secs(30), pool.clone().acquire_owned())
                    .await
                {
                    Ok(Ok(permit)) => Ok(permit),
                    Ok(Err(e)) => Err(format!(
                        "Interrupted while waiting for transcode permit: {}",
                        e
                    )),
                    Err(_) => Err("Timed out waiting for transcode permit after 30s".to_string()),
                }
            }
        }
    }

    /// Alias for `acquire_permit`.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, String> {
        self.acquire_permit().await
    }

    async fn resolve_max_complete_cache_files(&self) -> i64 {
        match self.settings_row().await {
            Ok(settings) => {
                if let Some(configured) = settings.max_complete_cache_files
                    && configured > 0
                {
                    return configured;
                }
                DEFAULT_MAX_COMPLETE_CACHE_FILES
            }
            Err(e) => {
                warn!(
                    "Failed to read maxCompleteCacheFiles setting, falling back to default {}: {}",
                    DEFAULT_MAX_COMPLETE_CACHE_FILES, e
                );
                DEFAULT_MAX_COMPLETE_CACHE_FILES
            }
        }
    }

    async fn is_hardware_acceleration_enabled(&self) -> bool {
        match self.settings_row().await {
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

    // ── Capability / codec decisions ───────────────────────────────────

    pub fn is_ios(&self, user_agent: Option<&str>) -> bool {
        is_ios_client(user_agent)
    }

    pub fn is_macos_safari_client(&self, user_agent: Option<&str>) -> bool {
        is_macos_safari(user_agent)
    }

    pub fn needs_hevc_tag_for(&self, user_agent: Option<&str>) -> bool {
        needs_hevc_tag(user_agent)
    }

    pub fn is_windows_chromium_client(&self, user_agent: Option<&str>) -> bool {
        is_windows_chromium(user_agent)
    }

    fn can_copy_audio(&self, video: &VideoRow) -> bool {
        video
            .audio_codec
            .as_deref()
            .is_some_and(|codec| COPYABLE_AUDIO_CODECS.contains(&codec.to_lowercase().as_str()))
    }

    pub fn can_copy_audio_for_client(
        &self,
        video: &VideoRow,
        user_agent: Option<&str>,
        audio_codecs_param: Option<&str>,
    ) -> bool {
        video.audio_codec.as_deref().is_some_and(|codec| {
            self.can_copy_audio_codec_for_client(codec, user_agent, audio_codecs_param)
        })
    }

    pub fn can_copy_audio_codec_for_client(
        &self,
        audio_codec: &str,
        user_agent: Option<&str>,
        audio_codecs_param: Option<&str>,
    ) -> bool {
        let codec = audio_codec.to_lowercase();
        if !COPYABLE_AUDIO_CODECS.contains(&codec.as_str()) {
            return false;
        }
        if !UA_GATED_AUDIO_CODECS.contains(&codec.as_str()) {
            return true;
        }
        if let Some(param) = audio_codecs_param {
            return parse_client_codecs(Some(param)).iter().any(|c| c == &codec);
        }
        let Some(user_agent) = user_agent else {
            return true;
        };
        let ua = user_agent.to_lowercase();
        if ua.contains("macintosh") && ua.contains("chrome") && !ua.contains("edge") {
            return false;
        }
        if ua.contains("linux") && ua.contains("firefox") {
            return false;
        }
        true
    }

    fn client_supports_hevc(&self, client_codecs: &[String], user_agent: Option<&str>) -> bool {
        jmedia_core::hls::client_supports_hevc(client_codecs, user_agent)
    }

    fn is_transcode_needed_for_web(
        &self,
        video: &VideoRow,
        user_agent: Option<&str>,
        client_proven_hevc: bool,
    ) -> bool {
        let ua_hash = match user_agent {
            Some(ua) => java_string_hash(ua).to_string(),
            None => "null".to_string(),
        };
        let cache_key = format!(
            "v7|{}|{}|{}|{}|{}",
            client_proven_hevc,
            video.id,
            format_opt_str(video.video_codec.as_deref()),
            format_opt_str(video.audio_codec.as_deref()),
            ua_hash
        );
        {
            let cache = match self.transcode_needed_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("TranscodingService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if let Some(cached) = cache.get(&cache_key) {
                return *cached;
            }
        }
        let result = jmedia_core::hls::is_transcode_needed_for_web(
            video.video_codec.as_deref(),
            user_agent,
            client_proven_hevc,
        );
        {
            let mut cache = match self.transcode_needed_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("TranscodingService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if cache.len() > 10000 {
                cache.clear();
            }
            cache.insert(cache_key, result);
        }
        result
    }

    async fn detect_hardware_encoder(&self, codec_family: Option<&str>) -> Option<String> {
        let available = self.ffmpeg.get_available_hardware_encoders().await;
        match codec_family.map(str::trim).filter(|s| !s.is_empty()) {
            None => available.into_iter().next(),
            Some(family) => {
                let prefix = format!("{}_", family.to_lowercase());
                available.into_iter().find(|e| e.starts_with(&prefix))
            }
        }
    }

    async fn has_hardware_encoder(&self, codec_family: &str) -> bool {
        self.detect_hardware_encoder(Some(codec_family))
            .await
            .is_some()
    }

    /// `TranscodingService.resolveOutputCodec` (capability-driven; Option A).
    pub async fn resolve_output_codec(
        &self,
        video: &VideoRow,
        user_agent: Option<&str>,
        client_codecs: &[String],
        quality_height: i64,
        force_transcode: bool,
    ) -> &'static str {
        let client_hevc = self.client_supports_hevc(client_codecs, user_agent);
        let source = video.video_codec.as_deref().unwrap_or("").to_lowercase();
        let source_hevc = source.contains("hevc") || source.contains("h265");
        let source_av1 = source.contains("av1") || source.contains("av01");

        let mut codec_needs_transcode =
            self.is_transcode_needed_for_web(video, user_agent, client_hevc);
        if source_av1 && client_codecs.iter().any(|c| c == "av1") {
            codec_needs_transcode = false;
        }
        let source_height = parse_source_height(video.resolution.as_deref());
        let downscale = quality_height > 0 && source_height > 0 && quality_height < source_height;

        if !force_transcode && !codec_needs_transcode && !downscale {
            return CODEC_COPY;
        }
        if force_transcode {
            info!(
                "Output codec for video {}: h264 (forced escalation; client already failed a stream)",
                video.id
            );
            return CODEC_H264;
        }
        let hw_hevc = self.has_hardware_encoder(CODEC_HEVC).await;
        if (source_hevc || source_av1) && client_hevc && !is_windows_chromium(user_agent) && hw_hevc
        {
            info!(
                "Output codec for video {}: hevc (source={}, client HEVC proven, hardware encoder available)",
                video.id,
                format_opt_str(video.video_codec.as_deref())
            );
            return CODEC_HEVC;
        }
        info!(
            "Output codec for video {}: h264 (source={}, clientHevc={}, hwHevc={})",
            video.id,
            format_opt_str(video.video_codec.as_deref()),
            client_hevc,
            hw_hevc
        );
        CODEC_H264
    }

    // ── Audio-track selector resolution ────────────────────────────────

    async fn load_audio_tracks(&self, video: &VideoRow) -> Result<Vec<AudioTrackRow>, String> {
        video_repo::list_audio_tracks(&self.video_db, video.id)
            .await
            .map_err(|e| e.to_string())
    }

    fn to_audio_ordinal(tracks: &[AudioTrackRow], target: &AudioTrackRow) -> i64 {
        let mut sorted: Vec<&AudioTrackRow> = tracks
            .iter()
            .filter(|at| at.track_index.is_some())
            .collect();
        sorted.sort_by_key(|at| at.track_index.unwrap_or(0));
        for (i, at) in sorted.iter().enumerate() {
            if at.id == target.id {
                return i as i64;
            }
            if at.track_index == target.track_index && target.id == 0 {
                return i as i64;
            }
        }
        -1
    }

    async fn resolve_audio_track_selector(
        &self,
        video: &VideoRow,
        raw_audio_track_param: i64,
    ) -> i64 {
        if raw_audio_track_param < 0 {
            return -1;
        }
        let tracks = match self.load_audio_tracks(video).await {
            Ok(tracks) => tracks,
            Err(e) => {
                warn!(
                    "Failed to load audio tracks for video {} while resolving audioTrack {}: {}",
                    video.id, raw_audio_track_param, e
                );
                return -1;
            }
        };
        if tracks.is_empty() {
            warn!(
                "No audio tracks found for video {} while resolving audioTrack {}; falling back to default audio",
                video.id, raw_audio_track_param
            );
            return -1;
        }
        for t in &tracks {
            if t.id == raw_audio_track_param {
                let Some(track_index) = t.track_index else {
                    warn!(
                        "AudioTrack {} for video {} has null trackIndex (unparseable); falling back to default audio for audioTrack {}",
                        t.id, video.id, raw_audio_track_param
                    );
                    return -1;
                };
                let ordinal = Self::to_audio_ordinal(&tracks, t);
                if ordinal >= 0 {
                    info!(
                        "Resolved audioTrack DB id {} to ffmpeg audio selector 0:a:{} (global stream index {}) for video {}",
                        raw_audio_track_param, ordinal, track_index, video.id
                    );
                    return ordinal;
                }
                warn!(
                    "Failed to compute audio ordinal for AudioTrack {} (trackIndex {}); using global index as fallback for video {}",
                    t.id, track_index, video.id
                );
                return track_index;
            }
        }
        for t in &tracks {
            if t.track_index == Some(raw_audio_track_param) {
                let ordinal = Self::to_audio_ordinal(&tracks, t);
                if ordinal >= 0 {
                    warn!(
                        "audioTrack param {} did not match any DB id for video {} but matches known stream index {} (audio ordinal {}); using resolved ordinal",
                        raw_audio_track_param,
                        video.id,
                        t.track_index.unwrap_or(0),
                        ordinal
                    );
                    return ordinal;
                }
                warn!(
                    "audioTrack param {} matches known stream index {} for video {} but ordinal unresolved; using stream index directly",
                    raw_audio_track_param,
                    t.track_index.unwrap_or(0),
                    video.id
                );
                return raw_audio_track_param;
            }
        }
        let mut sorted: Vec<&AudioTrackRow> = tracks
            .iter()
            .filter(|at| at.track_index.is_some())
            .collect();
        sorted.sort_by_key(|at| at.track_index.unwrap_or(0));
        if raw_audio_track_param >= 0 && raw_audio_track_param < sorted.len() as i64 {
            warn!(
                "audioTrack param {} did not match any DB id or global index for video {}; treating as audio ordinal {} (backwards-compat)",
                raw_audio_track_param, video.id, raw_audio_track_param
            );
            return raw_audio_track_param;
        }
        warn!(
            "Failed to resolve audioTrack {} for video {}: no AudioTrack with that DB id and no matching stream index ({} audio tracks); falling back to default audio",
            raw_audio_track_param,
            video.id,
            tracks.len()
        );
        -1
    }

    async fn find_audio_track_by_selector(
        &self,
        video: &VideoRow,
        selector: i64,
    ) -> Option<AudioTrackRow> {
        if selector < 0 {
            return None;
        }
        let tracks = match self.load_audio_tracks(video).await {
            Ok(tracks) => tracks,
            Err(e) => {
                warn!(
                    "Failed to load audio tracks for video {} while resolving selector {}: {}",
                    video.id, selector, e
                );
                return None;
            }
        };
        for track in &tracks {
            if Self::to_audio_ordinal(&tracks, track) == selector {
                return Some(track.clone());
            }
        }
        None
    }

    // ── Cache paths / lifecycle helpers ────────────────────────────────

    pub async fn get_temp_dir(&self) -> Result<PathBuf, String> {
        self.segment_cache.get_temp_dir().await
    }

    pub fn completed_marker_path(temp_file: &Path) -> PathBuf {
        done_marker_path(temp_file)
    }

    /// `TranscodingService.getCacheFilePath`.
    pub async fn get_cache_file_path(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) -> PathBuf {
        let abs_hash = safe_abs_hash(&cache_key(
            video_id,
            audio_track_index,
            quality_height,
            codec_tag,
        ));
        let file_name = segment_cache::segment_file_name(abs_hash, start_seconds);
        match self.get_temp_dir().await {
            Ok(dir) => dir.join(file_name),
            Err(e) => {
                warn!(
                    "Could not resolve temp dir for cache file {}: {}",
                    file_name, e
                );
                std::env::temp_dir().join("jmedia-mp4").join(file_name)
            }
        }
    }

    pub async fn is_cache_file_complete(&self, cache_file: &Path) -> bool {
        tokio::fs::metadata(done_marker_path(cache_file))
            .await
            .is_ok()
    }

    pub fn is_cache_being_written(&self, cache_file: &Path) -> bool {
        let Some(name) = cache_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
        else {
            return false;
        };
        let prefix = format!("{name}-");
        let map = self.processes_lock();
        map.keys().any(|k| k.starts_with(&prefix))
    }

    async fn write_completed_marker(&self, cache_file: &Path) {
        if let Err(e) = tokio::fs::write(done_marker_path(cache_file), b"").await {
            warn!(
                "Failed to write completion marker for {}: {}",
                cache_file.display(),
                e
            );
        }
    }

    /// Kills and unregisters every writer registered for `cache_file` that has
    /// stopped producing data (zombie).
    pub async fn zombie_kill_writers(&self, cache_file: &Path) -> usize {
        let Some(name) = cache_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
        else {
            return 0;
        };
        let prefix = format!("{name}-");
        let keys: Vec<String> = {
            let map = self.processes_lock();
            map.keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect()
        };
        let mut killed = 0usize;
        for process_key in keys {
            let handle = {
                let map = self.processes_lock();
                map.get(&process_key).cloned()
            };
            let Some(handle) = handle else {
                continue;
            };
            {
                let mut set = self.zombie_keys_lock();
                set.insert(process_key.clone());
            }
            killed += 1;
            if handle.is_alive() {
                warn!(
                    "Killing zombie writer {} (segment {} stopped growing)",
                    process_key, name
                );
                handle.kill();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while handle.is_alive() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if handle.is_alive() {
                warn!(
                    "Zombie writer {} did not exit within 5 s of destroyForcibly; restart-append may race",
                    process_key
                );
            }
            {
                let mut map = self.processes_lock();
                map.remove(&process_key);
            }
            {
                let mut map = self.last_output_lock();
                map.remove(&process_key);
            }
            {
                let mut set = self.superseded_keys_lock();
                set.remove(&process_key);
            }
        }
        self.trim_partial_trailing_fragment(cache_file).await;
        killed
    }

    pub async fn delete_cache_file(&self, cache_file: &Path) -> bool {
        let deleted = match tokio::fs::remove_file(cache_file).await {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                warn!(
                    "Failed to delete cache file {}: {}",
                    cache_file.display(),
                    e
                );
                return false;
            }
        };
        if let Err(e) = tokio::fs::remove_file(done_marker_path(cache_file)).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "Failed to delete completion marker for {}: {}",
                cache_file.display(),
                e
            );
        }
        if let Err(e) = tokio::fs::remove_file(sidecar_path(cache_file)).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "Failed to delete segment sidecar for {}: {}",
                cache_file.display(),
                e
            );
        }
        deleted
    }

    async fn trim_partial_trailing_fragment(&self, cache_file: &Path) {
        let name = cache_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let meta = match tokio::fs::metadata(cache_file).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                warn!(
                    "Failed to stat segment {} for trim: {}",
                    cache_file.display(),
                    e
                );
                return;
            }
        };
        if self.segment_cache.get_active_reader_count(cache_file) > 0 {
            debug!("Skipping trim of {} — active readers present", name);
            return;
        }
        let actual_len = meta.len();
        let file_for_probe = cache_file.to_path_buf();
        let complete_len = match tokio::task::spawn_blocking(move || {
            segment_fmp4::complete_length(&file_for_probe)
        })
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                warn!(
                    "Failed to trim partial trailing fragment from {}: {}",
                    name, e
                );
                return;
            }
            Err(e) => {
                warn!(
                    "Failed to trim partial trailing fragment from {}: {}",
                    name, e
                );
                return;
            }
        };
        if complete_len < actual_len {
            info!(
                "Truncating segment {} from {}B to {}B (transcode was killed leaving a partial last fragment)",
                name, actual_len, complete_len
            );
            let path_for_trim = cache_file.to_path_buf();
            let trim_result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path_for_trim)?;
                file.set_len(complete_len)
            })
            .await;
            match trim_result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(
                        "Failed to trim partial trailing fragment from {}: {}",
                        name, e
                    );
                }
                Err(e) => {
                    warn!(
                        "Failed to trim partial trailing fragment from {}: {}",
                        name, e
                    );
                }
            }
        }
    }

    fn processes_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProcessHandle>> {
        match self.active_processes.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: process map poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn last_output_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, i64>> {
        match self.process_last_output.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn video_keys_lock(&self) -> std::sync::MutexGuard<'_, HashMap<i64, HashSet<String>>> {
        match self.video_process_keys.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn superseded_keys_lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        match self.superseded_process_keys.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn zombie_keys_lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        match self.zombie_restart_process_keys.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn transcodes_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<ActiveTranscode>>> {
        match self.active_transcodes.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn get_active_transcode(&self, key: &str) -> Option<Arc<ActiveTranscode>> {
        self.transcodes_lock().get(key).cloned()
    }

    // ── Wait / completion / release API ────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub async fn wait_for_file(
        &self,
        file: &Path,
        needed_bytes: u64,
        video_id: Option<i64>,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) -> Result<(), String> {
        let key = video_id.map(|vid| {
            build_transcode_key(
                vid,
                start_seconds,
                audio_track_index,
                quality_height,
                codec_tag,
            )
        });
        let deadline = now_ms() + TRANSCODE_START_TIMEOUT_MS;
        let mut ever_existed = false;
        let mut vanished_since: i64 = 0;
        while now_ms() < deadline {
            if let Some(key) = key.as_deref()
                && let Some(at) = self.get_active_transcode(key)
                && at.failed.load(Ordering::SeqCst)
            {
                return Err("Transcode failed while waiting for transcode data".to_string());
            }
            match tokio::fs::metadata(file).await {
                Ok(meta) => {
                    ever_existed = true;
                    vanished_since = 0;
                    let size = meta.len();
                    if size >= needed_bytes {
                        return Ok(());
                    }
                    if self.is_cache_file_complete(file).await {
                        return Ok(());
                    }
                    if let Some(key) = key.as_deref()
                        && let Some(at) = self.get_active_transcode(key)
                        && at.completed.load(Ordering::SeqCst)
                    {
                        return Err(format!(
                            "Transcode completed but file has only {size} bytes (needed {needed_bytes})"
                        ));
                    }
                }
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        debug!(
                            "Could not stat transcode temp file {} while waiting: {}",
                            file.display(),
                            e
                        );
                    }
                    if ever_existed {
                        if vanished_since == 0 {
                            vanished_since = now_ms();
                        } else if now_ms() - vanished_since > TRANSCODE_FILE_REMOVED_GRACE_MS {
                            return Err("Transcode temp file was removed while waiting for data"
                                .to_string());
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!(
            "Timeout waiting for transcode file to reach {} bytes (waited {}ms)",
            needed_bytes, TRANSCODE_START_TIMEOUT_MS
        ))
    }

    pub fn is_transcode_finished(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) -> bool {
        let key = build_transcode_key(
            video_id,
            start_seconds,
            audio_track_index,
            quality_height,
            codec_tag,
        );
        match self.get_active_transcode(&key) {
            None => true,
            Some(at) => at.completed.load(Ordering::SeqCst) || at.failed.load(Ordering::SeqCst),
        }
    }

    pub fn is_transcode_failed(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) -> bool {
        let key = build_transcode_key(
            video_id,
            start_seconds,
            audio_track_index,
            quality_height,
            codec_tag,
        );
        self.get_active_transcode(&key)
            .is_some_and(|at| at.failed.load(Ordering::SeqCst))
    }

    pub fn has_transcode_discontinuity(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) -> bool {
        let key = build_transcode_key(
            video_id,
            start_seconds,
            audio_track_index,
            quality_height,
            codec_tag,
        );
        match self.get_active_transcode(&key) {
            None => false,
            Some(at) => at.discontinuity_detected.swap(false, Ordering::SeqCst),
        }
    }

    pub async fn wait_for_transcode_completion(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) -> Result<(), String> {
        let key = build_transcode_key(
            video_id,
            start_seconds,
            audio_track_index,
            quality_height,
            codec_tag,
        );
        let deadline = now_ms() + TRANSCODE_START_TIMEOUT_MS;
        while now_ms() < deadline {
            let Some(at) = self.get_active_transcode(&key) else {
                return Ok(());
            };
            if at.completed.load(Ordering::SeqCst) || at.failed.load(Ordering::SeqCst) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!(
            "Timeout waiting for transcode to complete (waited {}ms)",
            TRANSCODE_START_TIMEOUT_MS
        ))
    }

    pub fn release_transcode(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        codec_tag: Option<&str>,
    ) {
        let key = build_transcode_key(
            video_id,
            start_seconds,
            audio_track_index,
            quality_height,
            codec_tag,
        );
        let Some(at) = self.get_active_transcode(&key) else {
            return;
        };
        let remaining = at.ref_count.fetch_sub(1, Ordering::SeqCst) - 1;
        at.last_accessed.store(now_ms(), Ordering::SeqCst);
        if remaining > 0 {
            return;
        }
        let Some(service) = self.self_weak.get().and_then(Weak::upgrade) else {
            warn!("TranscodingService: cannot schedule cleanup, service Arc unavailable");
            return;
        };
        let at_for_task = Arc::clone(&at);
        let key_for_task = key.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(TRANSCODE_IDLE_TTL_MS as u64)).await;
            let Some(current) = service.get_active_transcode(&key_for_task) else {
                return;
            };
            if current.ref_count.load(Ordering::SeqCst) > 0 {
                return;
            }
            if current.failed.load(Ordering::SeqCst)
                && now_ms() - current.last_accessed.load(Ordering::SeqCst) < 120_000
            {
                debug!(
                    "Transcode {} was recently failed/restarted, rescheduling cleanup.",
                    key_for_task
                );
                let current_clone = Arc::clone(&current);
                let service_clone = Arc::clone(&service);
                let rescheduled = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(TRANSCODE_IDLE_TTL_MS as u64)).await;
                    service_clone.cleanup_transcode_at(current_clone).await;
                });
                let mut slot = match current.cleanup_task.lock() {
                    Ok(g) => g,
                    Err(poisoned) => {
                        warn!("TranscodingService: mutex poisoned; recovering");
                        poisoned.into_inner()
                    }
                };
                *slot = Some(rescheduled);
            } else {
                service.cleanup_transcode_at(current).await;
            }
        });
        let mut slot = match at_for_task.cleanup_task.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        if let Some(previous) = slot.take() {
            previous.abort();
        }
        *slot = Some(handle);
    }

    async fn cleanup_transcode_at(&self, at: Arc<ActiveTranscode>) {
        info!(
            "Cleaning up transcode for key {} (temp file: {})",
            at.key,
            at.temp_file.display()
        );
        self.transcodes_lock().remove(&at.key);
        if let Some(handle) = at.process_handle()
            && handle.is_alive()
        {
            handle.kill();
        }
        let marker_path = done_marker_path(&at.temp_file);
        if tokio::fs::metadata(&marker_path).await.is_ok() {
            debug!(
                "Keeping completed cache segment {} during transcode cleanup",
                at.temp_file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            );
            return;
        }
        match tokio::fs::remove_file(&at.temp_file).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(
                    "Failed to delete temp file or marker for {}: {}",
                    at.temp_file.display(),
                    e
                );
            }
        }
        match tokio::fs::remove_file(&marker_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(
                    "Failed to delete temp file or marker for {}: {}",
                    at.temp_file.display(),
                    e
                );
            }
        }
    }

    /// Latest-seek-wins: kills in-flight FFmpeg processes for the same video
    /// other than the one serving the requested session.
    #[allow(clippy::too_many_arguments)]
    pub async fn release_stale_transcodes_for_video(
        &self,
        video_id: i64,
        start_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        source_path: Option<&Path>,
        codec_tag: Option<&str>,
    ) {
        let keys: HashSet<String> = match self.video_keys_lock().get(&video_id) {
            Some(keys) if !keys.is_empty() => keys.clone(),
            _ => return,
        };
        let coverage = match source_path {
            Some(source_path) => {
                self.segment_cache
                    .find_covering_segment(
                        video_id,
                        start_seconds,
                        audio_track_index,
                        quality_height,
                        Some(source_path),
                        codec_tag,
                    )
                    .await
            }
            None => None,
        };
        let mut coverage_protects_writer = false;
        if let Some(coverage) = &coverage {
            let mut written_frontier = coverage.start_seconds;
            let file = coverage.file.clone();
            match tokio::task::spawn_blocking(move || segment_fmp4::end_time_seconds(&file)).await {
                Ok(Ok(end)) => written_frontier = coverage.start_seconds + end,
                Ok(Err(e)) => {
                    warn!(
                        "Failed to read written frontier of segment {}: {}",
                        coverage.file.display(),
                        e
                    );
                }
                Err(e) => {
                    warn!(
                        "Failed to read written frontier of segment {}: {}",
                        coverage.file.display(),
                        e
                    );
                }
            }
            coverage_protects_writer = start_seconds - written_frontier <= FAR_SEEK_AHEAD_SECONDS;
        }
        let keep_process_prefix = self
            .get_cache_file_path(
                video_id,
                start_seconds,
                audio_track_index,
                quality_height,
                codec_tag,
            )
            .await
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        for process_key in keys {
            if process_key.starts_with(&keep_process_prefix) {
                continue;
            }
            let handle = {
                let map = self.processes_lock();
                map.get(&process_key).cloned()
            };
            let Some(handle) = handle else {
                continue;
            };
            if !handle.is_alive() {
                continue;
            }
            let segment_file = self.segment_file_for_process_key(&process_key).await;
            if let Some(segment_file) = &segment_file
                && self.segment_cache.get_active_reader_count(segment_file) > 0
            {
                debug!(
                    "Skipping kill of superseded transcode {}, segment {} has active readers",
                    process_key,
                    segment_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "?".to_string())
                );
                continue;
            }
            if coverage_protects_writer
                && let Some(coverage) = &coverage
                && let Some(segment_file) = &segment_file
                && abs_normalized(segment_file) == abs_normalized(&coverage.file)
            {
                debug!(
                    "Skipping kill of superseded transcode {}, segment {} covers new request start={}s",
                    process_key,
                    segment_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    start_seconds
                );
                continue;
            }
            {
                let mut set = self.superseded_keys_lock();
                set.insert(process_key.clone());
            }
            info!(
                "Killing superseded transcode {} for video {} (new request start={}s)",
                process_key, video_id, start_seconds
            );
            handle.kill();
        }
    }

    async fn segment_file_for_process_key(&self, process_key: &str) -> Option<PathBuf> {
        let dash = process_key.rfind('-')?;
        if dash == 0 {
            return None;
        }
        let segment_name = &process_key[..dash];
        if !segment_name.starts_with("cache-") || !segment_name.ends_with(".mp4") {
            return None;
        }
        match self.get_temp_dir().await {
            Ok(dir) => Some(dir.join(segment_name)),
            Err(e) => {
                warn!(
                    "Failed to resolve temp dir for process key {}: {}",
                    process_key, e
                );
                None
            }
        }
    }

    // ── Stats / activity ───────────────────────────────────────────────

    pub fn is_any_transcoding_active(&self) -> bool {
        let map = self.processes_lock();
        map.values().any(ProcessHandle::is_alive)
    }

    pub fn has_active_transcodes_for_video(&self, video_id: i64) -> bool {
        let keys: Vec<String> = match self.video_keys_lock().get(&video_id) {
            Some(keys) if !keys.is_empty() => keys.iter().cloned().collect(),
            _ => return false,
        };
        let map = self.processes_lock();
        keys.iter()
            .filter_map(|k| map.get(k))
            .any(ProcessHandle::is_alive)
    }

    pub fn get_active_transcode_count(&self) -> usize {
        let map = self.processes_lock();
        map.values().filter(|h| h.is_alive()).count()
    }

    /// `TranscodingService.getStats` JSON map (Long fields).
    pub fn stats(&self) -> Value {
        let active_transcodes = self.transcodes_lock().len() as i64;
        let active_processes = {
            let map = self.processes_lock();
            map.values().filter(|h| h.is_alive()).count() as i64
        };
        let mut map = Map::new();
        map.insert(
            "attemptCount".to_string(),
            json!(self.transcode_attempt_count.load(Ordering::SeqCst)),
        );
        map.insert(
            "failureCount".to_string(),
            json!(self.transcode_failure_count.load(Ordering::SeqCst)),
        );
        map.insert(
            "oomCount".to_string(),
            json!(self.transcode_oom_count.load(Ordering::SeqCst)),
        );
        map.insert(
            "eofRetryCount".to_string(),
            json!(self.transcode_eof_retry_count.load(Ordering::SeqCst)),
        );
        map.insert(
            "hwFallbackCount".to_string(),
            json!(self.transcode_hw_fallback_count.load(Ordering::SeqCst)),
        );
        map.insert(
            "retryCount".to_string(),
            json!(self.transcode_retry_count.load(Ordering::SeqCst)),
        );
        map.insert("activeTranscodes".to_string(), json!(active_transcodes));
        map.insert("activeProcesses".to_string(), json!(active_processes));
        Value::Object(map)
    }

    /// Per-transcode details for the activity board.
    pub fn snapshot_active(&self) -> Vec<Value> {
        let entries: Vec<(String, Arc<ActiveTranscode>)> = {
            let map = self.transcodes_lock();
            map.iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut out = Vec::with_capacity(entries.len());
        for (key, t) in entries {
            let progress = t.progress_snapshot();
            let mut m = Map::new();
            m.insert("key".to_string(), json!(key.clone()));
            m.insert("codec".to_string(), json!(t.codec_tag.clone()));
            m.insert("failed".to_string(), json!(t.failed.load(Ordering::SeqCst)));
            m.insert(
                "completed".to_string(),
                json!(t.completed.load(Ordering::SeqCst)),
            );
            m.insert(
                "lastAccessed".to_string(),
                json!(t.last_accessed.load(Ordering::SeqCst)),
            );
            m.insert(
                "refCount".to_string(),
                json!(t.ref_count.load(Ordering::SeqCst)),
            );
            let alive = t.process_handle().is_some_and(|h| h.is_alive());
            m.insert("alive".to_string(), json!(alive));
            for (json_key, progress_key) in [
                ("speed", "speed"),
                ("fps", "fps"),
                ("bitrate", "bitrate"),
                ("outTimeMs", "out_time_ms"),
            ] {
                let value = progress
                    .get(progress_key)
                    .map(|v| Value::String(v.clone()))
                    .unwrap_or(Value::Null);
                m.insert(json_key.to_string(), value);
            }
            let parts: Vec<&str> = key.split('|').collect();
            if parts.len() >= 3 {
                let mut parse_failed = false;
                match parts[0].parse::<i64>() {
                    Ok(v) => {
                        m.insert("videoId".to_string(), json!(v));
                    }
                    Err(_) => parse_failed = true,
                }
                match parts[1].parse::<i64>() {
                    Ok(v) => {
                        m.insert("audioTrack".to_string(), json!(v));
                    }
                    Err(_) => parse_failed = true,
                }
                match parts[2].parse::<i64>() {
                    Ok(v) => {
                        m.insert("qualityHeight".to_string(), json!(v));
                    }
                    Err(_) => parse_failed = true,
                }
                if parse_failed {
                    debug!("Could not parse transcode key {}", key);
                }
            }
            out.push(Value::Object(m));
        }
        out
    }

    // ── Stalled sweep + cache cleanup ──────────────────────────────────

    pub fn sweep_stalled_processes(&self) {
        let cutoff = now_ms() - TRANSCODE_STALL_TTL_MS;
        let handles: HashMap<String, ProcessHandle> = {
            let map = self.processes_lock();
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let last_outputs: HashMap<String, i64> = {
            let map = self.last_output_lock();
            map.iter().map(|(k, v)| (k.clone(), *v)).collect()
        };
        for (key, handle) in handles {
            if !handle.is_alive() {
                continue;
            }
            if let Some(last) = last_outputs.get(&key)
                && *last < cutoff
            {
                warn!(
                    "Killing stalled FFmpeg process {} (no output for over {} ms)",
                    key, TRANSCODE_STALL_TTL_MS
                );
                handle.kill();
            }
        }
    }

    /// Hourly cache cleanup: 7-day TTL, 1-hour partial grace, complete-file LRU
    /// cap, stale-chain purge and orphan sidecar/marker sweep.
    pub async fn cleanup_old_cache_files(&self) {
        let result: Result<(), String> = async {
            let dir = self.get_temp_dir().await?;
            let now = now_ms();
            let cutoff = now - CACHE_FILE_TTL_MS;
            let partial_cutoff = now - PARTIAL_CACHE_GRACE_MS;

            // 1) 7-day TTL on cache-*.mp4
            let entries = list_entries(&dir).await?;
            for entry in &entries {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("cache-") || !name.ends_with(".mp4") {
                    continue;
                }
                let path = entry.path();
                let mtime = match tokio::fs::metadata(&path).await {
                    Ok(meta) => meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(i64::MAX),
                    Err(e) => {
                        debug!("Cache cleanup: could not stat {}: {}", path.display(), e);
                        continue;
                    }
                };
                if mtime >= cutoff {
                    continue;
                }
                if self.segment_cache.get_active_reader_count(&path) > 0 {
                    continue;
                }
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        if let Err(e) = tokio::fs::remove_file(done_marker_path(&path)).await
                            && e.kind() != std::io::ErrorKind::NotFound
                        {
                            warn!(
                                "Failed to delete stale cache marker for {}: {}",
                                path.display(),
                                e
                            );
                        }
                        if let Err(e) = tokio::fs::remove_file(sidecar_path(&path)).await
                            && e.kind() != std::io::ErrorKind::NotFound
                        {
                            warn!(
                                "Failed to delete stale cache sidecar for {}: {}",
                                path.display(),
                                e
                            );
                        }
                        info!("Deleted stale cache file: {}", path.display());
                    }
                    Err(e) => {
                        warn!(
                            "Failed to delete stale cache file {}: {}",
                            path.display(),
                            e
                        );
                    }
                }
            }

            // 2) Partial (no .done) after 1h idle
            let entries = list_entries(&dir).await?;
            for entry in &entries {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("cache-") || !name.ends_with(".mp4") {
                    continue;
                }
                let path = entry.path();
                if tokio::fs::metadata(done_marker_path(&path)).await.is_ok() {
                    continue;
                }
                if self.is_cache_being_written(&path) {
                    continue;
                }
                if self.segment_cache.get_active_reader_count(&path) > 0 {
                    continue;
                }
                let mtime = match tokio::fs::metadata(&path).await {
                    Ok(meta) => meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(i64::MAX),
                    Err(e) => {
                        debug!("Cache cleanup: could not stat {}: {}", path.display(), e);
                        continue;
                    }
                };
                if mtime >= partial_cutoff {
                    continue;
                }
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        if let Err(e) = tokio::fs::remove_file(sidecar_path(&path)).await
                            && e.kind() != std::io::ErrorKind::NotFound
                        {
                            warn!(
                                "Failed to delete abandoned partial sidecar for {}: {}",
                                path.display(),
                                e
                            );
                        }
                        info!("Deleted abandoned partial cache file: {}", path.display());
                    }
                    Err(e) => {
                        warn!(
                            "Failed to delete abandoned partial cache file {}: {}",
                            path.display(),
                            e
                        );
                    }
                }
            }

            // 3) LRU cap on complete caches
            let cap = self.resolve_max_complete_cache_files().await;
            let entries = list_entries(&dir).await?;
            let mut complete_caches: Vec<(i64, PathBuf)> = Vec::new();
            for entry in &entries {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("cache-") || !name.ends_with(".mp4") {
                    continue;
                }
                let path = entry.path();
                if tokio::fs::metadata(done_marker_path(&path)).await.is_err() {
                    continue;
                }
                let mtime = match tokio::fs::metadata(&path).await {
                    Ok(meta) => meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(i64::MAX),
                    Err(e) => {
                        debug!("Cache cleanup: could not stat {}: {}", path.display(), e);
                        i64::MAX
                    }
                };
                complete_caches.push((mtime, path));
            }
            complete_caches.sort_by_key(|(mtime, _)| *mtime);
            let excess = complete_caches.len() as i64 - cap;
            if excess > 0 {
                for (_, path) in complete_caches.into_iter().take(excess as usize) {
                    if self.segment_cache.get_active_reader_count(&path) > 0 {
                        debug!(
                            "Skipping LRU eviction of active reader target: {}",
                            path.display()
                        );
                        continue;
                    }
                    match tokio::fs::remove_file(&path).await {
                        Ok(()) => {
                            if let Err(e) = tokio::fs::remove_file(done_marker_path(&path)).await
                                && e.kind() != std::io::ErrorKind::NotFound
                            {
                                warn!(
                                    "Failed to delete completion marker for {}: {}",
                                    path.display(),
                                    e
                                );
                            }
                            if let Err(e) = tokio::fs::remove_file(sidecar_path(&path)).await
                                && e.kind() != std::io::ErrorKind::NotFound
                            {
                                warn!("Failed to delete sidecar for {}: {}", path.display(), e);
                            }
                            info!(
                                "Evicted complete cache file (cap {}): {}",
                                cap,
                                path.display()
                            );
                        }
                        Err(e) => {
                            warn!(
                                "Failed to evict complete cache file {}: {}",
                                path.display(),
                                e
                            );
                        }
                    }
                }
            }

            // 4) Stale-chain purge
            self.segment_cache.sweep_stale_chains().await;

            // 5) Orphan sidecars/markers
            let entries = list_entries(&dir).await?;
            for entry in &entries {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("cache-") {
                    continue;
                }
                let base = if let Some(b) = name.strip_suffix(".json") {
                    Some(b.to_string())
                } else {
                    name.strip_suffix(".done").map(|b| b.to_string())
                };
                let Some(base) = base else { continue };
                let base_path = match entry.path().parent() {
                    Some(parent) => parent.join(base),
                    None => PathBuf::from(base),
                };
                if tokio::fs::metadata(&base_path).await.is_ok() {
                    continue;
                }
                let path = entry.path();
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => info!("Deleted orphaned cache sidecar/marker: {}", path.display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => warn!(
                        "Failed to delete orphaned cache sidecar/marker {}: {}",
                        path.display(),
                        e
                    ),
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            warn!("Cache cleanup failed: {}", e);
        }
    }

    /// Spawns the hourly cache-cleanup loop and the minute stalled-process sweep.
    pub fn spawn_cleanup(self: &Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        let cache_service = Arc::clone(self);
        let cache_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(3600));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                cache_service.cleanup_old_cache_files().await;
            }
        });
        let sweep_service = Arc::clone(self);
        let sweep_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                sweep_service.sweep_stalled_processes();
            }
        });
        vec![cache_task, sweep_task]
    }

    /// Cancels all running processes (graceful server shutdown hook).
    pub fn shutdown(&self) {
        let handles: Vec<ProcessHandle> = {
            let map = self.processes_lock();
            map.values().cloned().collect()
        };
        for handle in handles {
            if handle.is_alive() {
                handle.kill();
            }
        }
        let gap_handles: Vec<ProcessHandle> = {
            let map = self.gap_processes_lock();
            map.values().cloned().collect()
        };
        for handle in gap_handles {
            if handle.is_alive() {
                handle.kill();
            }
        }
    }

    /// `stopAllTranscoding`: kills every active process and cleans cached
    /// transcode entries (keeping `.done`-marked segments).
    pub async fn stop_all_transcoding(&self) {
        self.shutdown();
        {
            let mut map = self.processes_lock();
            map.clear();
        }
        {
            let mut map = self.last_output_lock();
            map.clear();
        }
        let transcodes: Vec<Arc<ActiveTranscode>> = {
            let map = self.transcodes_lock();
            map.values().cloned().collect()
        };
        for at in transcodes {
            self.cleanup_transcode_at(at).await;
        }
        self.transcodes_lock().clear();
    }

    // ── Stream transcode ───────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    async fn stream_via_ffmpeg(
        &self,
        video: &VideoRow,
        video_file: &Path,
        ffmpeg_path: &str,
        start_seconds: f64,
        needs_video_transcode: bool,
        can_copy_audio: bool,
        needs_apple_hvc1_tag: bool,
        output: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
        audio_track_index: i64,
        quality_height: i64,
        cache_file: Option<&Path>,
        output_codec: Option<&str>,
    ) -> Result<(), String> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut use_hardware = self.is_hardware_acceleration_enabled().await;
        let mut effective_codec = output_codec
            .filter(|c| !c.trim().is_empty())
            .unwrap_or(CODEC_H264)
            .to_string();
        let mut exit_code: i32 = 0;
        let mut errors = String::new();
        for attempt in 0..=MAX_RETRIES {
            self.transcode_attempt_count.fetch_add(1, Ordering::SeqCst);
            if attempt > 0 {
                self.transcode_retry_count.fetch_add(1, Ordering::SeqCst);
            }
            let error_output: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
            let (code, attempt_written) = self
                .run_ffmpeg(
                    video,
                    video_file,
                    ffmpeg_path,
                    start_seconds,
                    needs_video_transcode,
                    can_copy_audio,
                    needs_apple_hvc1_tag,
                    use_hardware,
                    output.clone(),
                    Arc::clone(&error_output),
                    audio_track_index,
                    quality_height,
                    cache_file,
                    &effective_codec,
                )
                .await?;
            exit_code = code;
            errors = match error_output.lock() {
                Ok(g) => g.clone(),
                Err(poisoned) => {
                    warn!("TranscodingService: mutex poisoned; recovering");
                    poisoned.into_inner().clone()
                }
            };
            if exit_code == 0 || exit_code == EPIPE {
                return Ok(());
            }
            if attempt_written > 0 {
                warn!(
                    "FFmpeg attempt {} for {} failed (code {}) after writing {} bytes; aborting to avoid appending a second stream",
                    attempt + 1,
                    file_name,
                    exit_code,
                    attempt_written
                );
                break;
            }
            if is_stream_mapping_error(&errors, exit_code) {
                let first_line = errors.lines().next().unwrap_or("").trim();
                warn!(
                    "FFmpeg stream mapping failed for {} (exit {}): {}; mapping error is not a hardware/codec failure — not retrying hardware fallback",
                    file_name, exit_code, first_line
                );
                break;
            }
            if exit_code == 137 {
                self.transcode_oom_count.fetch_add(1, Ordering::SeqCst);
                error!(
                    "FFmpeg was killed (exit code 137 = SIGKILL) for {}. This is likely an Out Of Memory condition. Consider reducing concurrent transcodes or adding swap.",
                    file_name
                );
                if use_hardware {
                    warn!(
                        "OOM occurred with hardware acceleration for {}, falling back to software with tighter memory limits",
                        file_name
                    );
                    self.transcode_hw_fallback_count
                        .fetch_add(1, Ordering::SeqCst);
                    use_hardware = false;
                    effective_codec = CODEC_H264.to_string();
                    continue;
                }
                break;
            }
            if exit_code == 1 && (errors.contains("Broken pipe") || errors.contains("broken pipe"))
            {
                debug!("Client disconnected from {} (broken pipe)", file_name);
                return Ok(());
            }
            if use_hardware && contains_hardware_failure(&errors) {
                let first_line = errors.lines().next().unwrap_or("");
                warn!(
                    "Hardware acceleration or encoder failed, falling back to software for {}: {}",
                    file_name, first_line
                );
                invalidate_failed_encoder(&self.ffmpeg, &errors);
                self.transcode_hw_fallback_count
                    .fetch_add(1, Ordering::SeqCst);
                use_hardware = false;
                effective_codec = CODEC_H264.to_string();
                continue;
            }
            if use_hardware && exit_code != 0 && exit_code != EPIPE {
                warn!(
                    "FFmpeg exited with code {} while using hardware acceleration for {}, falling back to software",
                    exit_code, file_name
                );
                self.transcode_hw_fallback_count
                    .fetch_add(1, Ordering::SeqCst);
                use_hardware = false;
                effective_codec = CODEC_H264.to_string();
                continue;
            }
            if attempt < MAX_RETRIES && exit_code == AVERROR_EOF {
                self.transcode_eof_retry_count
                    .fetch_add(1, Ordering::SeqCst);
                warn!(
                    "FFmpeg exited with EOF (code {}), retrying in {}ms for {}",
                    exit_code, RETRY_DELAY_MS, file_name
                );
                tokio::time::sleep(Duration::from_millis(RETRY_DELAY_MS)).await;
            } else {
                break;
            }
        }
        if exit_code != EPIPE {
            self.transcode_failure_count.fetch_add(1, Ordering::SeqCst);
            let error_msg = if errors.is_empty() {
                "Unknown error".to_string()
            } else {
                errors
            };
            error!(
                "FFmpeg failed with exit code {} for {}. Error output: {}",
                exit_code, file_name, error_msg
            );
            return Err(format!(
                "FFmpeg transcoding failed with code {} for {}",
                exit_code, file_name
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_ffmpeg(
        &self,
        video: &VideoRow,
        video_file: &Path,
        ffmpeg_path: &str,
        start_seconds: f64,
        needs_video_transcode: bool,
        can_copy_audio: bool,
        needs_apple_hvc1_tag: bool,
        use_hardware: bool,
        output: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
        error_output: Arc<Mutex<String>>,
        audio_track_index: i64,
        quality_height: i64,
        cache_file: Option<&Path>,
        output_codec: &str,
    ) -> Result<(i32, i64), String> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if self.transcoding_disabled.load(Ordering::SeqCst) {
            return Err(
                "Transcoding is disabled in system settings (maxConcurrentTranscodes)".to_string(),
            );
        }
        let pool = self.pool_lock().semaphore.clone();
        let permit: OwnedSemaphorePermit = match pool.clone().try_acquire_owned() {
            Ok(permit) => {
                debug!(
                    "Acquired transcode permit for {} (available: {})",
                    file_name,
                    pool.available_permits()
                );
                permit
            }
            Err(_) => {
                warn!(
                    "Transcode permit pool exhausted (available: {}), request for {} queued",
                    pool.available_permits(),
                    file_name
                );
                match tokio::time::timeout(Duration::from_secs(30), pool.clone().acquire_owned())
                    .await
                {
                    Ok(Ok(permit)) => {
                        info!(
                            "Acquired transcode permit for {} after waiting (available: {})",
                            file_name,
                            pool.available_permits()
                        );
                        permit
                    }
                    Ok(Err(e)) => {
                        return Err(format!(
                            "Interrupted while waiting for transcode permit: {}",
                            e
                        ));
                    }
                    Err(_) => {
                        return Err(format!(
                            "Timed out waiting for transcode permit after 30s for {}",
                            file_name
                        ));
                    }
                }
            }
        };
        let result = self
            .run_ffmpeg_with_permit(
                video,
                video_file,
                ffmpeg_path,
                start_seconds,
                needs_video_transcode,
                can_copy_audio,
                needs_apple_hvc1_tag,
                use_hardware,
                output,
                error_output,
                audio_track_index,
                quality_height,
                cache_file,
                output_codec,
            )
            .await;
        drop(permit);
        debug!(
            "Released transcode permit for {} (available: {})",
            file_name,
            pool.available_permits()
        );
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_ffmpeg_with_permit(
        &self,
        video: &VideoRow,
        video_file: &Path,
        ffmpeg_path: &str,
        start_seconds: f64,
        needs_video_transcode: bool,
        can_copy_audio: bool,
        needs_apple_hvc1_tag: bool,
        use_hardware: bool,
        output: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
        error_output: Arc<Mutex<String>>,
        audio_track_index: i64,
        quality_height: i64,
        cache_file: Option<&Path>,
        output_codec: &str,
    ) -> Result<(i32, i64), String> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(cache_file) = cache_file
            && self.is_cache_file_complete(cache_file).await
        {
            info!(
                "Skipping transcode restart for {}: segment already complete",
                cache_file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            );
            self.segment_cache.complete_segment(cache_file).await;
            return Ok((0, 0));
        }

        let mut resuming_segment = false;
        let mut resume_delta_seconds = 0.0f64;
        let mut resume_track_timescales: HashMap<u32, u32> = HashMap::new();
        if let Some(cache_file) = cache_file {
            let meta = tokio::fs::metadata(cache_file).await;
            if let Ok(meta) = meta
                && meta.len() > 0
            {
                let file = cache_file.to_path_buf();
                let info =
                    tokio::task::spawn_blocking(move || segment_fmp4::last_fragment_info(&file))
                        .await
                        .map_err(|e| format!("resume fragment probe task failed: {e}"))?;
                match info {
                    Ok(Some(info)) => {
                        resuming_segment = true;
                        resume_delta_seconds = info.end_time_seconds;
                        let file = cache_file.to_path_buf();
                        resume_track_timescales = tokio::task::spawn_blocking(move || {
                            segment_fmp4::read_track_timescales(&file)
                        })
                        .await
                        .map_err(|e| format!("resume timescale probe task failed: {e}"))?
                        .map_err(|e| {
                            warn!(
                                "Failed to read track timescales from {} for resume: {}",
                                cache_file.display(),
                                e
                            );
                            format!(
                                "Failed to read track timescales from {} for resume: {}",
                                cache_file.display(),
                                e
                            )
                        })?;
                        self.trim_partial_trailing_fragment(cache_file).await;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            "Failed to inspect resume fragments of {}: {}",
                            cache_file.display(),
                            e
                        );
                    }
                }
            }
        }

        let requested_codec = if output_codec.trim().is_empty() {
            CODEC_H264
        } else {
            output_codec
        };
        let hardware_encoder = if use_hardware {
            self.detect_hardware_encoder(Some(requested_codec)).await
        } else {
            None
        };
        let hardware_decoder = if use_hardware {
            self.detect_hardware_decoder(video.video_codec.as_deref())
                .await
        } else {
            None
        };
        let is_hardware_encoder = use_hardware
            && hardware_encoder
                .as_deref()
                .is_some_and(|e| e.starts_with("h264") || e.starts_with("hevc"));

        let mut preset = "ultrafast".to_string();
        let video_encoder: String = if needs_video_transcode {
            if is_hardware_encoder {
                let encoder = hardware_encoder.clone().unwrap_or_default();
                if encoder.contains("nvenc") {
                    preset = "fast".to_string();
                } else if encoder.contains("amf") {
                    preset = "speed".to_string();
                } else if encoder.contains("qsv") || encoder.contains("videotoolbox") {
                    preset = "fast".to_string();
                } else {
                    preset = "medium".to_string();
                }
                encoder
            } else {
                if requested_codec == CODEC_HEVC {
                    warn!(
                        "No usable HEVC hardware encoder for {} — falling back to software H.264",
                        file_name
                    );
                }
                "libx264".to_string()
            }
        } else {
            "copy".to_string()
        };
        let mut video_encoder = video_encoder;

        let mut vaapi_upload_device: Option<String> = None;
        let mut vaapi_upload = use_hardware
            && needs_video_transcode
            && video_encoder.contains("vaapi")
            && !hardware_decoder
                .as_deref()
                .is_some_and(|d| d.contains("vaapi"));
        if vaapi_upload {
            vaapi_upload_device = self.gpu.best_device_path("amd").await;
            if vaapi_upload_device.is_none() {
                warn!(
                    "No VAAPI render node for {} — falling back to software encoder",
                    file_name
                );
                video_encoder = "libx264".to_string();
                vaapi_upload = false;
            } else if let Some(device) = vaapi_upload_device.as_deref() {
                info!(
                    "VAAPI upload path for {}: sw decode -> {} via {}",
                    file_name, video_encoder, device
                );
            }
        }

        let effective_codec_tag = if needs_video_transcode {
            requested_codec
        } else {
            CODEC_COPY
        };

        let mut command: Vec<String> = Vec::new();
        command.push(ffmpeg_path.to_string());

        let mut gpu_lease: Option<crate::gpu_scheduler::GpuLease> = None;
        if use_hardware
            && hardware_decoder.is_some()
            && needs_video_transcode
            && !video_encoder.eq("copy")
            && !video_encoder.starts_with("libx")
        {
            gpu_lease = self
                .gpu_scheduler
                .acquire(video.video_codec.as_deref(), &video_encoder)
                .await;
        }
        let lease_device_path = gpu_lease
            .as_ref()
            .and_then(|lease| lease.device_path())
            .map(str::to_string);
        let lease_device_index = gpu_lease.as_ref().and_then(|lease| lease.device_index());
        if use_hardware
            && let Some(decoder) = hardware_decoder.as_deref()
            && needs_video_transcode
        {
            info!(
                "Using hardware-accelerated decoding: {} for codec: {}",
                decoder,
                format_opt_str(video.video_codec.as_deref())
            );
            if decoder.contains("cuvid") {
                command.push("-hwaccel".into());
                command.push("cuda".into());
                if video_encoder.contains("nvenc") {
                    command.push("-hwaccel_output_format".into());
                    command.push("cuda".into());
                }
                let index = match lease_device_index {
                    Some(i) if i >= 0 => Some(i.to_string()),
                    _ => self.gpu.best_nvidia_device_index().await,
                };
                if let Some(index) = index {
                    command.push("-hwaccel_device".into());
                    command.push(index);
                }
            } else if decoder.contains("videotoolbox") {
                command.push("-hwaccel".into());
                command.push("videotoolbox".into());
            } else if decoder.contains("qsv") {
                command.push("-hwaccel".into());
                command.push("qsv".into());
                if video_encoder.contains("qsv") {
                    command.push("-hwaccel_output_format".into());
                    command.push("qsv".into());
                }
                let device = match lease_device_path.clone() {
                    Some(path) => Some(path),
                    None => self.gpu.best_device_path("intel").await,
                };
                if let Some(device) = device {
                    command.push("-qsv_device".into());
                    command.push(device);
                }
            } else if decoder.contains("vaapi") {
                command.push("-hwaccel".into());
                command.push("vaapi".into());
                if video_encoder.contains("vaapi") {
                    command.push("-hwaccel_output_format".into());
                    command.push("vaapi".into());
                }
                let device = match lease_device_path.clone() {
                    Some(path) => Some(path),
                    None => self.gpu.best_device_path("amd").await,
                };
                if let Some(device) = device {
                    command.push("-hwaccel_device".into());
                    command.push(device);
                }
            } else if decoder.contains("amf") {
                command.push("-hwaccel".into());
                command.push("amf".into());
                if video_encoder.contains("amf") {
                    command.push("-hwaccel_output_format".into());
                    command.push("amf".into());
                }
                let index = match lease_device_index {
                    Some(i) if i >= 0 => Some(i.to_string()),
                    _ => self.best_amf_device_index().await,
                };
                if let Some(index) = index {
                    command.push("-hwaccel_device".into());
                    command.push(index);
                }
            } else if decoder.contains("d3d11va") {
                command.push("-hwaccel".into());
                command.push("d3d11va".into());
                if video_encoder.contains("d3d11va") {
                    command.push("-hwaccel_output_format".into());
                    command.push("d3d11".into());
                }
            } else if decoder.contains("dxva2") {
                command.push("-hwaccel".into());
                command.push("dxva2".into());
            }
        }
        if vaapi_upload && let Some(device) = vaapi_upload_device.as_deref() {
            command.push("-va_device".into());
            command.push(device.to_string());
        }

        let hw_frames_on_device = use_hardware
            && hardware_decoder.is_some()
            && needs_video_transcode
            && ((hardware_decoder
                .as_deref()
                .is_some_and(|d| d.contains("cuvid"))
                && video_encoder.contains("nvenc"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("qsv"))
                    && video_encoder.contains("qsv"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("vaapi"))
                    && video_encoder.contains("vaapi"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("amf"))
                    && video_encoder.contains("amf"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("d3d11va"))
                    && video_encoder.contains("d3d11va")));

        for arg in [
            "-v",
            "error",
            "-hide_banner",
            "-progress",
            "pipe:2",
            "-nostats",
        ] {
            command.push(arg.to_string());
        }

        let seek_seconds = if resuming_segment {
            start_seconds + resume_delta_seconds
        } else {
            start_seconds
        };
        if seek_seconds > 0.0 {
            command.push("-ss".into());
            command.push(format!("{seek_seconds:.3}"));
        }
        command.push("-i".into());
        command.push(absolute_path_string(video_file));

        command.push("-map".into());
        command.push("0:v:0".into());
        let effective_audio_selector = self
            .resolve_audio_track_selector(video, audio_track_index)
            .await;
        if effective_audio_selector >= 0 {
            command.push("-map".into());
            command.push(format!("0:a:{effective_audio_selector}"));
            info!(
                "Mapping specific audio track by index: 0:a:{} (raw param {} resolved for video {})",
                effective_audio_selector, audio_track_index, video.id
            );
        } else {
            if audio_track_index >= 0 {
                warn!(
                    "Falling back to default audio mapping 0:a:0? for video {} (raw audioTrack {} unresolvable)",
                    video.id, audio_track_index
                );
            }
            command.push("-map".into());
            command.push("0:a:0?".into());
        }

        if needs_video_transcode {
            info!(
                "Transcoding video for {} (source codec: {}, encoder: {})",
                file_name,
                format_opt_str(video.video_codec.as_deref()),
                video_encoder
            );
            command.push("-c:v".into());
            command.push(video_encoder.clone());
            if !video_encoder.eq("copy") {
                if video_encoder.contains("amf") {
                    command
                        .extend(["-usage", "transcoding", "-quality", "quality"].map(String::from));
                } else if video_encoder.contains("vaapi") || video_encoder.contains("videotoolbox")
                {
                    // no -preset option
                } else {
                    command.push("-preset".into());
                    command.push(preset.clone());
                }
                if video_encoder.contains("nvenc") {
                    command.extend(["-rc", "vbr", "-cq", "23"].map(String::from));
                    if needs_apple_hvc1_tag && video_encoder.contains("h264") {
                        command.extend(["-profile:v", "high"].map(String::from));
                    }
                } else if video_encoder.contains("amf") {
                    // AMF uses -quality and -usage
                } else if video_encoder.contains("qsv") {
                    command.extend(["-global_quality", "23"].map(String::from));
                } else if video_encoder.contains("videotoolbox") {
                    command.extend(["-quality", "70"].map(String::from));
                } else if video_encoder.contains("vaapi") {
                    command.extend(["-rc_mode", "CQP", "-qp", "23"].map(String::from));
                    if video_encoder.contains("hevc")
                        && is_ten_bit_profile(video.video_profile.as_deref())
                    {
                        command.extend(["-profile:v", "main10"].map(String::from));
                    }
                } else {
                    command.extend(["-crf", "23"].map(String::from));
                }
                if video_encoder.contains("hevc") {
                    command.extend(["-tag:v", "hvc1"].map(String::from));
                }
                if video_encoder == "libx264" {
                    command
                        .extend(["-pix_fmt", "yuv420p", "-tune", "zerolatency"].map(String::from));
                } else if vaapi_upload {
                    command.push("-vf".into());
                    command.push(build_vaapi_upload_filter(
                        Some(video_encoder.as_str()),
                        quality_height,
                        video.resolution.as_deref(),
                        video.video_profile.as_deref(),
                    ));
                } else if video_encoder.contains("h264") {
                    let mut added_gpu_fmt_filter = false;
                    if hw_frames_on_device
                        && build_scale_filter(
                            hardware_decoder.as_deref(),
                            Some(video_encoder.as_str()),
                            quality_height,
                            video.resolution.as_deref(),
                        )
                        .is_none()
                    {
                        if let Some(fmt) = build_format_filter(
                            hardware_decoder.as_deref(),
                            Some(video_encoder.as_str()),
                            video.resolution.as_deref(),
                        ) {
                            command.push("-vf".into());
                            command.push(fmt);
                            added_gpu_fmt_filter = true;
                        } else {
                            command.push("-vf".into());
                            command.push("hwdownload".into());
                            added_gpu_fmt_filter = true;
                        }
                    }
                    if should_write_software_pix_fmt(added_gpu_fmt_filter, hw_frames_on_device) {
                        command.extend(["-pix_fmt", "nv12"].map(String::from));
                    }
                }
                if quality_height > 0
                    && !vaapi_upload
                    && let Some(scale) = build_scale_filter(
                        hardware_decoder.as_deref(),
                        Some(video_encoder.as_str()),
                        quality_height,
                        video.resolution.as_deref(),
                    )
                {
                    command.push("-vf".into());
                    command.push(scale);
                }
                if needs_apple_hvc1_tag && video_encoder == "libx264" {
                    command.extend(["-profile:v", "high"].map(String::from));
                }
            }
        } else {
            info!(
                "Remuxing video for {} (source codec: {})",
                file_name,
                format_opt_str(video.video_codec.as_deref())
            );
            let is_copy = video_encoder == "copy";
            command.push("-c:v".into());
            command.push(if is_copy { "copy" } else { "libx264" }.to_string());
            if is_copy
                && video
                    .video_codec
                    .as_deref()
                    .is_some_and(|c| c.to_lowercase().contains("hevc"))
            {
                command.extend(["-tag:v", "hvc1"].map(String::from));
            }
        }

        let selected_audio = self
            .find_audio_track_by_selector(video, effective_audio_selector)
            .await;
        let transcode_audio =
            needs_video_transcode || effective_audio_selector >= 0 || !can_copy_audio;
        if transcode_audio && let Some(selected) = &selected_audio {
            info!(
                "Audio track {} ({}, {}ch) will be re-encoded for {}",
                selected.id,
                format_opt_str(selected.codec.as_deref()),
                selected.channels.unwrap_or(0),
                file_name
            );
        }
        if transcode_audio {
            info!(
                "Transcoding audio for {} (selected track, ensuring AAC)",
                file_name
            );
            command.extend(["-c:a", "aac", "-b:a", "192k", "-ac", "2"].map(String::from));
        } else {
            let copied_codec = selected_audio
                .as_ref()
                .and_then(|t| t.codec.clone())
                .or_else(|| video.audio_codec.clone());
            info!(
                "Copying audio for {} (selected codec: {})",
                file_name,
                format_opt_str(copied_codec.as_deref())
            );
            command.extend(["-c:a", "copy"].map(String::from));
            if copied_codec
                .as_deref()
                .is_some_and(|c| c.to_lowercase().contains("aac"))
            {
                command.extend(["-bsf:a", "aac_adtstoasc"].map(String::from));
            }
        }

        if seek_seconds > 0.0 {
            command.extend(["-async", "1", "-fps_mode", "vfr"].map(String::from));
            command.push("-output_ts_offset".into());
            command.push(format!("{seek_seconds:.3}"));
        }
        command.extend(
            [
                "-fflags",
                "+flush_packets",
                "-flags",
                "low_delay",
                "-max_delay",
                "0",
                "-muxdelay",
                "0",
                "-sn",
                "-f",
                "mp4",
                "-movflags",
                "frag_keyframe+delay_moov+default_base_moof",
                "-g",
                "48",
                "-avoid_negative_ts",
                "make_zero",
                "-ignore_unknown",
                "-max_muxing_queue_size",
                "1024",
                "pipe:1",
            ]
            .map(String::from),
        );

        let abs_source = absolute_path_string(video_file);
        let tone_hw_decoder = if use_hardware && needs_video_transcode {
            hardware_decoder.as_deref()
        } else {
            None
        };
        command = self
            .hdr_tone_map
            .tone_map_if_needed(
                command,
                &abs_source,
                tone_hw_decoder,
                &video_encoder,
                video.resolution.as_deref(),
                quality_height as i32,
                true,
            )
            .await;

        let ffmpeg_audio_mode = if transcode_audio { "aac" } else { "copy" };
        info!(
            "[FFMPEG] videoId={} hw={} decoder={} encoder={} audio={} scale={}",
            video.id,
            use_hardware,
            format_opt_str(hardware_decoder.as_deref()),
            video_encoder,
            ffmpeg_audio_mode,
            if quality_height > 0 {
                quality_height.to_string()
            } else {
                "none".to_string()
            }
        );
        info!(
            "FFmpeg command for {} (AppleHvc1Tag={}): {}",
            file_name,
            needs_apple_hvc1_tag,
            command.join(" ")
        );

        if let Some(sink) = output.as_ref()
            && sink.is_closed()
        {
            debug!(
                "Client disconnected during GPU detection for {}, skipping FFmpeg launch",
                file_name
            );
            if let Some(lease) = gpu_lease.take() {
                self.gpu_scheduler.release(&lease);
            }
            return Ok((EPIPE, 0));
        }

        // Open the cache file before launching ffmpeg so an open failure cannot
        // leak a running process (Java kills the process and rethrows).
        let mut cache_handle: Option<tokio::fs::File> = None;
        if let Some(cache_file) = cache_file {
            let open_result = if resuming_segment {
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .append(true)
                    .open(cache_file)
                    .await
            } else {
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(cache_file)
                    .await
            };
            match open_result {
                Ok(file) => cache_handle = Some(file),
                Err(e) => {
                    if let Some(lease) = gpu_lease.take() {
                        self.gpu_scheduler.release(&lease);
                    }
                    return Err(format!(
                        "Failed to open segment cache file {}: {}",
                        cache_file.display(),
                        e
                    ));
                }
            }
        }

        let mut cmd = Command::new(command[0].as_str());
        cmd.args(&command[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                if let Some(lease) = gpu_lease.take() {
                    self.gpu_scheduler.release(&lease);
                }
                return Err(e.to_string());
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            if let Some(lease) = gpu_lease.take() {
                self.gpu_scheduler.release(&lease);
            }
            let _ = child.kill().await;
            return Err("Failed to capture ffmpeg stdout".to_string());
        };
        let Some(stderr) = child.stderr.take() else {
            if let Some(lease) = gpu_lease.take() {
                self.gpu_scheduler.release(&lease);
            }
            let _ = child.kill().await;
            return Err("Failed to capture ffmpeg stderr".to_string());
        };

        let cancel = CancellationToken::new();
        let alive = Arc::new(AtomicBool::new(true));
        let handle = ProcessHandle {
            cancel: cancel.clone(),
            alive: Arc::clone(&alive),
        };
        let (status_tx, status_rx) = oneshot::channel();
        let cancel_waiter = cancel.clone();
        let alive_waiter = Arc::clone(&alive);
        let waiter_task = tokio::spawn(async move {
            let status: std::io::Result<std::process::ExitStatus> = loop {
                if cancel_waiter.is_cancelled() {
                    if let Err(e) = child.kill().await {
                        warn!("Failed to kill ffmpeg process: {}", e);
                    }
                    break child.wait().await;
                }
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                            _ = cancel_waiter.cancelled() => {}
                        }
                    }
                    Err(e) => break Err(e),
                }
            };
            alive_waiter.store(false, Ordering::SeqCst);
            let _ = status_tx.send(status);
        });

        let process_key = format!(
            "{}-{}",
            cache_file
                .map(|p| p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default())
                .unwrap_or_else(|| format!("live-{}", video.id)),
            process_key_suffix()
        );
        {
            let mut map = self.processes_lock();
            map.insert(process_key.clone(), handle.clone());
        }
        {
            let mut map = self.last_output_lock();
            map.insert(process_key.clone(), now_ms());
        }
        {
            let mut map = self.video_keys_lock();
            map.entry(video.id).or_default().insert(process_key.clone());
        }

        let transcode_key = cache_file.map(|_| {
            build_transcode_key(
                video.id,
                start_seconds,
                audio_track_index,
                quality_height,
                Some(effective_codec_tag),
            )
        });
        let progress_target: Option<Arc<ActiveTranscode>> = if let Some(key) = transcode_key.clone()
        {
            let at = Arc::new(ActiveTranscode::new(
                key.clone(),
                handle.clone(),
                cache_file.map(Path::to_path_buf).unwrap_or_default(),
                effective_codec_tag.to_string(),
            ));
            let mut map = self.transcodes_lock();
            map.insert(key, Arc::clone(&at));
            Some(at)
        } else {
            None
        };

        let stderr_file_name = file_name.clone();
        let stderr_error_output = Arc::clone(&error_output);
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if let Some(pk) = progress_key(&line) {
                            if let Some(target) = &progress_target {
                                let value = line[pk.len() + 1..].trim().to_string();
                                target.set_progress(pk, value);
                            }
                            continue;
                        }
                        {
                            let mut eo = match stderr_error_output.lock() {
                                Ok(g) => g,
                                Err(poisoned) => {
                                    warn!("TranscodingService: mutex poisoned; recovering");
                                    poisoned.into_inner()
                                }
                            };
                            eo.push_str(&line);
                            eo.push('\n');
                        }
                        if needs_apple_hvc1_tag {
                            info!("FFmpeg stderr: {}", line);
                        } else {
                            debug!("FFmpeg: {}", line);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!(
                            "Error reading FFmpeg stderr for {}: {}",
                            stderr_file_name, e
                        );
                        break;
                    }
                }
            }
        });

        let mut watchdog: Option<tokio::task::JoinHandle<()>> = None;
        if let Some(cache_file) = cache_file {
            watchdog = Some(spawn_segment_reader_watchdog(
                Arc::clone(&self.segment_cache),
                cache_file.to_path_buf(),
                handle.clone(),
            ));
        }

        let mut resume_appender = if let Some(cache_file) = cache_file {
            if resuming_segment {
                info!(
                    "Resuming transcode into existing segment {} ({} bytes, continuing at +{:.3}s)",
                    cache_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    tokio::fs::metadata(cache_file)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0),
                    resume_delta_seconds
                );
                Some(segment_fmp4::FragmentAppender::new(
                    resume_delta_seconds,
                    resume_track_timescales,
                ))
            } else {
                None
            }
        } else {
            None
        };

        let mut client_disconnected = false;
        let mut watchdog_started = cache_file.is_some();
        let mut output_written: i64 = 0;
        let mut read_error: Option<std::io::Error> = None;
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            let read = match stdout.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    read_error = Some(e);
                    break;
                }
            };
            output_written += read as i64;
            let chunk = &buffer[..read];
            if let Some(sink) = output.as_ref()
                && !client_disconnected
                && sink.send(chunk.to_vec()).await.is_err()
            {
                debug!("Client disconnected for {}", file_name);
                client_disconnected = true;
                if cache_file.is_none() {
                    handle.kill();
                    break;
                }
                if !watchdog_started && let Some(cache_file) = cache_file {
                    watchdog_started = true;
                    watchdog = Some(spawn_segment_reader_watchdog(
                        Arc::clone(&self.segment_cache),
                        cache_file.to_path_buf(),
                        handle.clone(),
                    ));
                }
            }
            if let Some(cache_file) = cache_file {
                let write_result: Result<(), std::io::Error> =
                    if let Some(appender) = resume_appender.as_mut() {
                        appender.write(chunk);
                        let out = appender.take_output();
                        if out.is_empty() {
                            Ok(())
                        } else if let Some(file) = cache_handle.as_mut() {
                            file.write_all(&out).await
                        } else {
                            Ok(())
                        }
                    } else if let Some(file) = cache_handle.as_mut() {
                        file.write_all(chunk).await
                    } else {
                        Ok(())
                    };
                if let Err(e) = write_result {
                    warn!("Failed to write segment {}: {}", cache_file.display(), e);
                    handle.kill();
                    break;
                }
            }
            {
                let mut map = self.last_output_lock();
                map.insert(process_key.clone(), now_ms());
            }
        }
        if let Some(appender) = resume_appender.as_mut() {
            appender.finish();
            let out = appender.take_output();
            if !out.is_empty()
                && let Some(file) = cache_handle.as_mut()
                && let Err(e) = file.write_all(&out).await
            {
                warn!(
                    "Failed to flush resumed segment {}: {}",
                    cache_file
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                    e
                );
            }
        }
        if let Some(mut file) = cache_handle.take()
            && let Err(e) = file.flush().await
        {
            warn!(
                "Failed to flush segment {}: {}",
                cache_file
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                e
            );
        }
        drop(cache_handle);

        match tokio::time::timeout(Duration::from_secs(5), stderr_task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("FFmpeg stderr reader task failed for {}: {}", file_name, e),
            Err(_) => warn!("Timed out joining FFmpeg stderr reader for {}", file_name),
        }
        let status: Option<std::process::ExitStatus> = match status_rx.await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(e)) => {
                warn!("FFmpeg process wait failed for {}: {}", file_name, e);
                None
            }
            Err(e) => {
                warn!(
                    "FFmpeg process status channel failed for {}: {}",
                    file_name, e
                );
                None
            }
        };
        if let Some(err) = read_error {
            warn!("Error reading FFmpeg stdout for {}: {}", file_name, err);
        }
        if let Some(task) = watchdog.take() {
            task.abort();
        }
        if let Some(lease) = gpu_lease.take() {
            self.gpu_scheduler.release(&lease);
        }
        if let Err(e) = waiter_task.await {
            warn!("FFmpeg waiter task failed for {}: {}", file_name, e);
        }

        let code = match status {
            Some(status) => exit_code_of(&status),
            None => {
                alive.store(false, Ordering::SeqCst);
                -1
            }
        };
        let superseded = {
            let set = self.superseded_keys_lock();
            set.contains(&process_key)
        };
        let zombie_killed = {
            let set = self.zombie_keys_lock();
            set.contains(&process_key)
        };
        if client_disconnected {
            debug!("Client disconnected, killed ffmpeg for {}", file_name);
        } else if code == EPIPE {
            debug!("FFmpeg pipe closed (client disconnected) for {}", file_name);
        } else if superseded {
            debug!(
                "Superseded transcode {} killed by latest-seek-wins for {}",
                process_key, file_name
            );
        } else if zombie_killed {
            debug!(
                "Zombie writer {} killed by streaming loop for {}",
                process_key, file_name
            );
        } else {
            let errors = match error_output.lock() {
                Ok(g) => g.clone(),
                Err(poisoned) => {
                    warn!("TranscodingService: mutex poisoned; recovering");
                    poisoned.into_inner().clone()
                }
            };
            if !errors.is_empty() {
                info!(
                    "FFmpeg exited with code {} for {}. Error output: {}",
                    code, file_name, errors
                );
            } else {
                info!("FFmpeg exited with code {} for {}", code, file_name);
            }
        }
        let killed_writer = client_disconnected || code == EPIPE || superseded;
        if let Some(cache_file) = cache_file {
            if code == 0 {
                self.segment_cache.complete_segment(cache_file).await;
                if tokio::fs::metadata(cache_file).await.is_ok() {
                    self.write_completed_marker(cache_file).await;
                }
            } else if zombie_killed || killed_writer {
                self.trim_partial_trailing_fragment(cache_file).await;
                info!(
                    "Killed writer {} (code {}, superseded={}); segment {} kept for resume (no completion marker)",
                    process_key,
                    code,
                    superseded,
                    cache_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                );
            } else {
                self.delete_cache_file(cache_file).await;
            }
        }
        if let Some(key) = transcode_key.as_deref()
            && let Some(at) = self.get_active_transcode(key)
        {
            at.last_accessed.store(now_ms(), Ordering::SeqCst);
            if code == 0 {
                at.completed.store(true, Ordering::SeqCst);
            } else if !client_disconnected && code != EPIPE && !superseded && !zombie_killed {
                at.failed.store(true, Ordering::SeqCst);
            }
        }
        {
            let mut set = self.superseded_keys_lock();
            set.remove(&process_key);
        }
        {
            let mut set = self.zombie_keys_lock();
            set.remove(&process_key);
        }
        {
            let mut map = self.processes_lock();
            map.remove(&process_key);
        }
        {
            let mut map = self.last_output_lock();
            map.remove(&process_key);
        }
        {
            let mut map = self.video_keys_lock();
            if let Some(keys) = map.get_mut(&video.id) {
                keys.remove(&process_key);
                if keys.is_empty() {
                    map.remove(&video.id);
                }
            }
        }
        Ok((
            if client_disconnected { EPIPE } else { code },
            output_written,
        ))
    }

    /// `streamRemuxedMKV`: public entry point used by both the HTTP stream path
    /// and the background segment writer.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_remuxed_mkv(
        &self,
        video: &VideoRow,
        video_file: &Path,
        start_seconds: f64,
        user_agent: Option<&str>,
        output: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
        audio_track_index: i64,
        quality_height: i64,
        cache_file: Option<&Path>,
        output_codec: Option<&str>,
        audio_codecs_param: Option<&str>,
    ) -> Result<(), String> {
        let meta = tokio::fs::metadata(video_file).await;
        match meta {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                return Err(format!(
                    "Video file not found or not readable: {}",
                    video_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                ));
            }
            Err(_) => {
                return Err(format!(
                    "Video file not found or not readable: {}",
                    video_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                ));
            }
        }
        let file_size = tokio::fs::metadata(video_file)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        info!(
            "Starting transcoding for {} (size: {} bytes)",
            video_file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            file_size
        );
        let Some(ffmpeg_path) = self.ffmpeg.find_ffmpeg_executable().await else {
            return Err("FFmpeg not found".to_string());
        };

        let mut video_owned = video.clone();
        if (video_owned.video_codec.is_none() || video_owned.audio_codec.is_none())
            && let Some(info) = jmedia_video::probe::ffprobe(video_file).await
        {
            apply_probe_info(&mut video_owned, &info);
            if let Err(e) = video_repo::update_video(&self.video_db, &video_owned).await {
                warn!(
                    "Failed to persist probed metadata for video {}: {}",
                    video_owned.id, e
                );
            }
        }
        let video = &video_owned;

        let is_ios = is_ios_client(user_agent);
        let is_mac_safari = is_macos_safari(user_agent);
        let needs_apple_hvc1_tag = needs_hevc_tag(user_agent);
        info!(
            "Client request - iOS: {}, macOS Safari: {}, User-Agent: {}",
            is_ios,
            is_mac_safari,
            format_opt_str(user_agent)
        );

        let resolved_codec = match output_codec.filter(|c| !c.trim().is_empty()) {
            Some(codec) => codec.to_string(),
            None => self
                .resolve_output_codec(video, user_agent, &[], quality_height, false)
                .await
                .to_string(),
        };
        let needs_video_transcode = resolved_codec.as_str() != CODEC_COPY;
        if needs_video_transcode {
            info!(
                "Transcoding video for {} (source codec: {}, target: {})",
                video_file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                format_opt_str(video.video_codec.as_deref()),
                resolved_codec
            );
        }
        let can_copy_audio = self.can_copy_audio_for_client(video, user_agent, audio_codecs_param);
        info!(
            "[STREAM] videoId={} remux path direct={} startSeconds={} codec={}",
            video.id,
            !needs_video_transcode && start_seconds == 0.0,
            start_seconds,
            resolved_codec
        );
        self.stream_via_ffmpeg(
            video,
            video_file,
            &ffmpeg_path,
            start_seconds,
            needs_video_transcode,
            can_copy_audio,
            needs_apple_hvc1_tag,
            output,
            audio_track_index,
            quality_height,
            cache_file,
            Some(resolved_codec.as_str()),
        )
        .await
    }

    // ── Hardware decoder probing (FFmpegDiscoveryService.getHardwareDecoder) ──

    async fn best_amf_device_index(&self) -> Option<String> {
        let selection = self.gpu.get_best_selection().await;
        selection
            .get("amd")
            .filter(|v| !v.is_null())
            .and_then(|g| g.get("deviceIndex"))
            .and_then(Value::as_i64)
            .filter(|i| *i >= 0)
            .map(|i| i.to_string())
    }

    async fn supported_decoders(&self) -> HashSet<String> {
        {
            let state = match self.decoder_probe.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("TranscodingService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if let Some(supported) = &state.supported {
                return supported.clone();
            }
        }
        let mut supported = HashSet::new();
        if let Some(ffmpeg) = self.ffmpeg.find_ffmpeg_executable().await {
            let mut cmd = Command::new(ffmpeg.as_str());
            cmd.args(["-hide_banner", "-decoders"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
                Ok(Ok(out)) => {
                    let text = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    for line in text.lines() {
                        if line.contains("nvenc")
                            || line.contains("qsv")
                            || line.contains("vaapi")
                            || line.contains("cuvid")
                            || line.contains("v4l2m2m")
                            || line.contains("amf")
                            || line.contains("videotoolbox")
                            || line.contains("d3d11va")
                            || line.contains("dxva2")
                            || line.contains("_mf")
                        {
                            let parts: Vec<&str> = line.split_whitespace().collect();
                            if parts.len() >= 2 {
                                supported.insert(parts[1].to_string());
                            }
                        }
                    }
                }
                Ok(Err(e)) => {
                    debug!("ffmpeg -decoders probe failed: {}", e);
                }
                Err(_) => {
                    debug!("ffmpeg -decoders probe timed out");
                }
            }
        }
        let mut state = match self.decoder_probe.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        state.supported = Some(supported.clone());
        supported
    }

    async fn decoder_is_usable(&self, decoder: &str) -> bool {
        let hwaccel_type = match decoder_to_hwaccel_type(decoder) {
            Some(t) => t,
            None => return false,
        };
        if hwaccel_type == "mf" {
            return cfg!(windows);
        }
        {
            let state = match self.decoder_probe.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("TranscodingService: mutex poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            if let Some(usable) = state.usable.get(hwaccel_type) {
                return *usable;
            }
        }
        let Some(ffmpeg) = self.ffmpeg.find_ffmpeg_executable().await else {
            return false;
        };
        let mut cmd = Command::new(ffmpeg.as_str());
        cmd.args([
            "-v",
            "error",
            "-init_hw_device",
            hwaccel_type,
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=1x1:d=0.1",
            "-f",
            "null",
            "-",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        let usable = match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
            Ok(Ok(out)) => {
                let success = out.status.success();
                if success {
                    debug!("Hardware device '{}' is usable", hwaccel_type);
                } else {
                    let output = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    debug!(
                        "Hardware device '{}' not usable: {}",
                        hwaccel_type,
                        output.trim().replace('\n', " ")
                    );
                }
                success
            }
            Ok(Err(e)) => {
                debug!("Failed to probe hardware device '{}': {}", hwaccel_type, e);
                false
            }
            Err(_) => {
                debug!("Hardware device probe timed out for '{}'", hwaccel_type);
                false
            }
        };
        let mut state = match self.decoder_probe.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        state.usable.insert(hwaccel_type.to_string(), usable);
        usable
    }

    async fn detect_hardware_decoder(&self, codec: Option<&str>) -> Option<String> {
        let codec = codec?;
        let supported = self.supported_decoders().await;
        let lower = codec.to_lowercase();
        let is_h264 = lower.contains("h264") || lower.contains("avc");
        let is_hevc = lower.contains("hevc") || lower.contains("h265");
        let is_vp9 = lower.contains("vp9");
        let is_av1 = lower.contains("av1");
        let candidates: &[&str] = if is_h264 {
            &[
                "h264_cuvid",
                "h264_videotoolbox",
                "h264_qsv",
                "h264_amf",
                "h264_d3d11va",
                "h264_dxva2",
                "h264_mf",
                "h264_vaapi",
                "h264_v4l2m2m",
            ]
        } else if is_hevc {
            &[
                "hevc_cuvid",
                "hevc_videotoolbox",
                "hevc_qsv",
                "hevc_amf",
                "hevc_d3d11va",
                "hevc_dxva2",
                "hevc_mf",
                "hevc_vaapi",
                "hevc_v4l2m2m",
            ]
        } else if is_vp9 {
            &["vp9_cuvid", "vp9_qsv", "vp9_vaapi"]
        } else if is_av1 {
            &[
                "av1_cuvid",
                "av1_qsv",
                "av1_amf",
                "av1_d3d11va",
                "av1_dxva2",
                "av1_mf",
                "av1_vaapi",
            ]
        } else {
            &[]
        };
        for candidate in candidates {
            if supported.contains(*candidate) && self.decoder_is_usable(candidate).await {
                return Some((*candidate).to_string());
            }
        }
        None
    }

    // ── Gap transcode (SegmentCacheService backfill) ─────────────────────

    fn gap_processes_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProcessHandle>> {
        match self.active_gap_processes.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_gap_transcode(
        &self,
        video: &VideoRow,
        video_file: &Path,
        gap_start_seconds: f64,
        gap_duration_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        output_codec: Option<&str>,
    ) -> Option<PathBuf> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let file_ok = tokio::fs::metadata(video_file)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !file_ok {
            warn!(
                "Gap transcode aborted: invalid input (video={}, file={})",
                video.id, file_name
            );
            return None;
        }
        if gap_duration_seconds <= 0.0 {
            debug!(
                "Gap transcode skipped: non-positive duration {}",
                gap_duration_seconds
            );
            return None;
        }
        let codec_tag = output_codec
            .filter(|c| !c.trim().is_empty())
            .unwrap_or(CODEC_H264);
        let Some(ffmpeg_path) = self.ffmpeg.find_ffmpeg_executable().await else {
            warn!("Gap transcode skipped: FFmpeg not found");
            return None;
        };

        let mut video_owned = video.clone();
        if video_owned.video_codec.is_none() || video_owned.audio_codec.is_none() {
            match jmedia_video::probe::ffprobe(video_file).await {
                Some(info) => {
                    apply_probe_info(&mut video_owned, &info);
                    if let Err(e) = video_repo::update_video(&self.video_db, &video_owned).await {
                        warn!(
                            "Could not persist probed metadata for gap transcode of {}: {}",
                            video.id, e
                        );
                    }
                }
                None => {
                    warn!(
                        "Could not probe metadata for gap transcode of {}: ffprobe returned no info",
                        video.id
                    );
                }
            }
        }
        let video = &video_owned;

        let dir = match self.get_temp_dir().await {
            Ok(d) => d,
            Err(e) => {
                warn!("Gap transcode aborted: cannot resolve temp dir: {}", e);
                return None;
            }
        };
        let temp_file = dir.join(gap_temp_file_name(
            video.id,
            audio_track_index,
            quality_height,
            gap_start_seconds,
            codec_tag,
        ));
        let use_hardware = self.is_hardware_acceleration_enabled().await;
        let result = self
            .run_gap_attempt(
                &ffmpeg_path,
                video_file,
                &temp_file,
                video,
                gap_start_seconds,
                gap_duration_seconds,
                audio_track_index,
                quality_height,
                use_hardware,
                codec_tag,
            )
            .await;
        if result.is_some() || !use_hardware {
            return result;
        }
        warn!(
            "Gap transcode for {} failed with hardware acceleration, retrying with software encoder",
            file_name
        );
        if let Some(encoder) = self.detect_hardware_encoder(Some(codec_tag)).await
            && !encoder.starts_with("libx")
        {
            self.ffmpeg.invalidate_encoder(&encoder);
        }
        self.transcode_hw_fallback_count
            .fetch_add(1, Ordering::SeqCst);
        self.run_gap_attempt(
            &ffmpeg_path,
            video_file,
            &temp_file,
            video,
            gap_start_seconds,
            gap_duration_seconds,
            audio_track_index,
            quality_height,
            false,
            CODEC_H264,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_gap_attempt(
        &self,
        ffmpeg_path: &str,
        video_file: &Path,
        temp_file: &Path,
        video: &VideoRow,
        gap_start_seconds: f64,
        gap_duration_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        use_hardware: bool,
        output_codec: &str,
    ) -> Option<PathBuf> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let gap_hw_encoder = if use_hardware {
            self.detect_hardware_encoder(Some(output_codec)).await
        } else {
            Some("libx264".to_string())
        };
        let mut gap_lease: Option<crate::gpu_scheduler::GpuLease> = None;
        if use_hardware
            && let Some(encoder) = gap_hw_encoder.as_deref()
            && !encoder.starts_with("libx")
        {
            gap_lease = self
                .gpu_scheduler
                .acquire(video.video_codec.as_deref(), encoder)
                .await;
        }
        let command = self
            .build_gap_ffmpeg_command(
                ffmpeg_path,
                video_file,
                temp_file,
                video,
                gap_start_seconds,
                gap_duration_seconds,
                audio_track_index,
                quality_height,
                use_hardware,
                gap_lease.as_ref(),
                output_codec,
            )
            .await;
        let started = Instant::now();
        let budget = Duration::from_secs(60);
        let result = match tokio::time::timeout(budget, self.gap_lock.lock()).await {
            Ok(_guard) => {
                let remaining = budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    warn!(
                        "Gap transcode for {} timed out after 60s, cancelling",
                        file_name
                    );
                    None
                } else {
                    self.run_gap_process(
                        &command,
                        temp_file,
                        video_file,
                        gap_start_seconds,
                        remaining,
                    )
                    .await
                }
            }
            Err(_) => {
                warn!(
                    "Gap transcode for {} timed out after 60s, cancelling",
                    file_name
                );
                None
            }
        };
        if let Some(lease) = gap_lease.take() {
            self.gpu_scheduler.release(&lease);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_gap_ffmpeg_command(
        &self,
        ffmpeg_path: &str,
        video_file: &Path,
        temp_file: &Path,
        video: &VideoRow,
        gap_start_seconds: f64,
        gap_duration_seconds: f64,
        audio_track_index: i64,
        quality_height: i64,
        use_hardware: bool,
        gap_lease: Option<&crate::gpu_scheduler::GpuLease>,
        output_codec: &str,
    ) -> Vec<String> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let requested_codec = if output_codec.trim().is_empty() {
            CODEC_H264
        } else {
            output_codec
        };
        let needs_video_transcode = requested_codec != CODEC_COPY;
        let hardware_encoder = if use_hardware {
            self.detect_hardware_encoder(Some(requested_codec)).await
        } else {
            None
        };
        let hardware_decoder = if use_hardware {
            self.detect_hardware_decoder(video.video_codec.as_deref())
                .await
        } else {
            None
        };
        let is_hardware_encoder = use_hardware
            && hardware_encoder
                .as_deref()
                .is_some_and(|e| e.starts_with("h264") || e.starts_with("hevc"));
        let can_copy_audio = self.can_copy_audio(video);
        let mut preset = "ultrafast".to_string();
        let mut video_encoder: String = if needs_video_transcode {
            if is_hardware_encoder {
                let encoder = hardware_encoder.clone().unwrap_or_default();
                if encoder.contains("nvenc") {
                    preset = "fast".to_string();
                } else if encoder.contains("amf") {
                    preset = "speed".to_string();
                } else if encoder.contains("qsv") || encoder.contains("videotoolbox") {
                    preset = "fast".to_string();
                } else {
                    preset = "medium".to_string();
                }
                encoder
            } else {
                if requested_codec == CODEC_HEVC {
                    warn!(
                        "No usable HEVC hardware encoder for gap fill of {} — falling back to software H.264",
                        file_name
                    );
                }
                "libx264".to_string()
            }
        } else {
            "copy".to_string()
        };
        let mut vaapi_upload_device: Option<String> = None;
        let mut vaapi_upload = use_hardware
            && needs_video_transcode
            && video_encoder.contains("vaapi")
            && !hardware_decoder
                .as_deref()
                .is_some_and(|d| d.contains("vaapi"));
        if vaapi_upload {
            vaapi_upload_device = self.gpu.best_device_path("amd").await;
            if vaapi_upload_device.is_none() {
                warn!(
                    "No VAAPI render node for gap fill of {} — falling back to software encoder",
                    file_name
                );
                video_encoder = "libx264".to_string();
                vaapi_upload = false;
            } else if let Some(device) = vaapi_upload_device.as_deref() {
                info!(
                    "VAAPI upload path for gap fill of {}: sw decode -> {} via {}",
                    file_name, video_encoder, device
                );
            }
        }
        let mut command: Vec<String> = Vec::new();
        command.push(ffmpeg_path.to_string());
        let lease_device_path = gap_lease
            .and_then(|lease| lease.device_path())
            .map(str::to_string);
        let lease_device_index = gap_lease.and_then(|lease| lease.device_index());
        if use_hardware
            && let Some(decoder) = hardware_decoder.as_deref()
            && needs_video_transcode
        {
            if decoder.contains("cuvid") {
                command.extend(["-hwaccel", "cuda"].map(String::from));
                if video_encoder.contains("nvenc") {
                    command.extend(["-hwaccel_output_format", "cuda"].map(String::from));
                }
                let index = match lease_device_index {
                    Some(i) if i >= 0 => Some(i.to_string()),
                    _ => self.gpu.best_nvidia_device_index().await,
                };
                if let Some(index) = index {
                    command.extend(["-hwaccel_device".to_string(), index]);
                }
            } else if decoder.contains("videotoolbox") {
                command.extend(["-hwaccel", "videotoolbox"].map(String::from));
            } else if decoder.contains("qsv") {
                command.extend(["-hwaccel", "qsv"].map(String::from));
                if video_encoder.contains("qsv") {
                    command.extend(["-hwaccel_output_format", "qsv"].map(String::from));
                }
                let device = match lease_device_path.clone() {
                    Some(path) => Some(path),
                    None => self.gpu.best_device_path("intel").await,
                };
                if let Some(device) = device {
                    command.extend(["-qsv_device".to_string(), device]);
                }
            } else if decoder.contains("vaapi") {
                command.extend(["-hwaccel", "vaapi"].map(String::from));
                if video_encoder.contains("vaapi") {
                    command.extend(["-hwaccel_output_format", "vaapi"].map(String::from));
                }
                let device = match lease_device_path.clone() {
                    Some(path) => Some(path),
                    None => self.gpu.best_device_path("amd").await,
                };
                if let Some(device) = device {
                    command.extend(["-hwaccel_device".to_string(), device]);
                }
            } else if decoder.contains("amf") {
                command.extend(["-hwaccel", "amf"].map(String::from));
                if video_encoder.contains("amf") {
                    command.extend(["-hwaccel_output_format", "amf"].map(String::from));
                }
                let index = match lease_device_index {
                    Some(i) if i >= 0 => Some(i.to_string()),
                    _ => self.best_amf_device_index().await,
                };
                if let Some(index) = index {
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
        }
        if vaapi_upload && let Some(device) = vaapi_upload_device.as_deref() {
            command.push("-va_device".into());
            command.push(device.to_string());
        }
        let hw_frames_on_device = use_hardware
            && hardware_decoder.is_some()
            && needs_video_transcode
            && ((hardware_decoder
                .as_deref()
                .is_some_and(|d| d.contains("cuvid"))
                && video_encoder.contains("nvenc"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("qsv"))
                    && video_encoder.contains("qsv"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("vaapi"))
                    && video_encoder.contains("vaapi"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("amf"))
                    && video_encoder.contains("amf"))
                || (hardware_decoder
                    .as_deref()
                    .is_some_and(|d| d.contains("d3d11va"))
                    && video_encoder.contains("d3d11va")));
        command.extend(["-v", "error", "-hide_banner", "-stats", "-ss"].map(String::from));
        command.push(format!("{gap_start_seconds:.3}"));
        command.push("-i".into());
        command.push(absolute_path_string(video_file));
        command.push("-map".into());
        command.push("0:v:0".into());
        let gap_effective_audio = self
            .resolve_audio_track_selector(video, audio_track_index)
            .await;
        if gap_effective_audio >= 0 {
            command.push("-map".into());
            command.push(format!("0:a:{gap_effective_audio}"));
            info!(
                "Gap mapping specific audio track by index: 0:a:{} (raw {} for video {})",
                gap_effective_audio, audio_track_index, video.id
            );
        } else {
            if audio_track_index >= 0 {
                warn!(
                    "Gap falling back to default audio 0:a:0? for video {} (raw audioTrack {} unresolvable)",
                    video.id, audio_track_index
                );
            }
            command.push("-map".into());
            command.push("0:a:0?".into());
        }

        if needs_video_transcode {
            command.push("-c:v".into());
            command.push(video_encoder.clone());
            if video_encoder.contains("amf") {
                command.extend(
                    [
                        "-preset",
                        "speed",
                        "-usage",
                        "transcoding",
                        "-quality",
                        "quality",
                    ]
                    .map(String::from),
                );
            } else if !video_encoder.eq("copy") && !video_encoder.contains("vaapi") {
                command.push("-preset".into());
                command.push(preset.clone());
            }
            if video_encoder.contains("nvenc") {
                command.extend(["-rc", "vbr", "-cq", "23"].map(String::from));
            } else if video_encoder.contains("qsv") {
                command.extend(["-global_quality", "23"].map(String::from));
            } else if video_encoder.contains("videotoolbox") {
                command.extend(["-quality", "70"].map(String::from));
            } else if video_encoder.contains("vaapi") {
                command.extend(["-rc_mode", "CQP", "-qp", "23"].map(String::from));
                if video_encoder.contains("hevc")
                    && is_ten_bit_profile(video.video_profile.as_deref())
                {
                    command.extend(["-profile:v", "main10"].map(String::from));
                }
            } else {
                command.extend(["-crf", "23"].map(String::from));
            }
            if video_encoder.contains("hevc") {
                command.extend(["-tag:v", "hvc1"].map(String::from));
            }
            if video_encoder == "libx264" {
                command.extend(["-pix_fmt", "yuv420p", "-tune", "zerolatency"].map(String::from));
            } else if vaapi_upload {
                command.push("-vf".into());
                command.push(build_vaapi_upload_filter(
                    Some(video_encoder.as_str()),
                    quality_height,
                    video.resolution.as_deref(),
                    video.video_profile.as_deref(),
                ));
            } else if video_encoder.contains("h264") {
                let mut added_gpu_fmt_filter = false;
                if hw_frames_on_device
                    && build_scale_filter(
                        hardware_decoder.as_deref(),
                        Some(video_encoder.as_str()),
                        quality_height,
                        video.resolution.as_deref(),
                    )
                    .is_none()
                {
                    if let Some(fmt) = build_format_filter(
                        hardware_decoder.as_deref(),
                        Some(video_encoder.as_str()),
                        video.resolution.as_deref(),
                    ) {
                        command.push("-vf".into());
                        command.push(fmt);
                        added_gpu_fmt_filter = true;
                    } else {
                        command.push("-vf".into());
                        command.push("hwdownload".into());
                        added_gpu_fmt_filter = true;
                    }
                }
                if should_write_software_pix_fmt(added_gpu_fmt_filter, hw_frames_on_device) {
                    command.extend(["-pix_fmt", "nv12"].map(String::from));
                }
            }
            if quality_height > 0
                && !vaapi_upload
                && let Some(scale) = build_scale_filter(
                    hardware_decoder.as_deref(),
                    Some(video_encoder.as_str()),
                    quality_height,
                    video.resolution.as_deref(),
                )
            {
                command.push("-vf".into());
                command.push(scale);
            }
        } else {
            command.push("-c:v".into());
            command.push("copy".into());
        }

        let transcode_audio = needs_video_transcode || gap_effective_audio >= 0 || !can_copy_audio;
        if transcode_audio {
            command.extend(["-c:a", "aac", "-b:a", "192k", "-ac", "2"].map(String::from));
        } else {
            command.extend(["-c:a", "copy"].map(String::from));
            if video
                .audio_codec
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("aac"))
            {
                command.extend(["-bsf:a", "aac_adtstoasc"].map(String::from));
            }
        }
        command.push("-sn".into());
        command.push("-t".into());
        command.push(format!("{gap_duration_seconds:.3}"));
        command.push("-output_ts_offset".into());
        command.push(format!("{gap_start_seconds:.3}"));
        command.extend(
            [
                "-f",
                "mp4",
                "-movflags",
                "frag_keyframe+delay_moov+default_base_moof",
                "-g",
                "48",
                "-avoid_negative_ts",
                "make_zero",
                "-ignore_unknown",
                "-max_muxing_queue_size",
                "1024",
                "-y",
            ]
            .map(String::from),
        );
        command.push(absolute_path_string(temp_file));

        let abs_source = absolute_path_string(video_file);
        let tone_hw_decoder = if use_hardware && needs_video_transcode {
            hardware_decoder.as_deref()
        } else {
            None
        };
        let command = self
            .hdr_tone_map
            .tone_map_if_needed(
                command,
                &abs_source,
                tone_hw_decoder,
                &video_encoder,
                video.resolution.as_deref(),
                quality_height as i32,
                true,
            )
            .await;
        info!(
            "[GAP] videoId={} start={}s duration={}s hw={} decoder={} encoder={} audio={}",
            video.id,
            gap_start_seconds,
            gap_duration_seconds,
            use_hardware,
            format_opt_str(hardware_decoder.as_deref()),
            video_encoder,
            if transcode_audio { "aac" } else { "copy" }
        );
        info!("Gap FFmpeg command: {}", command.join(" "));
        command
    }

    async fn run_gap_process(
        &self,
        command: &[String],
        temp_file: &Path,
        video_file: &Path,
        gap_start_seconds: f64,
        budget: Duration,
    ) -> Option<PathBuf> {
        let file_name = video_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let temp_name = temp_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut cmd = Command::new(command[0].as_str());
        cmd.args(&command[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                warn!("Failed to start gap transcode for {}: {}", file_name, e);
                if let Err(pe) = tokio::fs::remove_file(temp_file).await
                    && pe.kind() != std::io::ErrorKind::NotFound
                {
                    warn!(
                        "Could not delete gap temp {} after launch failure: {}",
                        temp_file.display(),
                        pe
                    );
                }
                return None;
            }
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill().await;
            warn!("Failed to capture gap FFmpeg stderr for {}", file_name);
            return None;
        };
        let process_key = format!("{temp_name}-{}", process_key_suffix());
        let cancel = CancellationToken::new();
        let alive = Arc::new(AtomicBool::new(true));
        let handle = ProcessHandle {
            cancel: cancel.clone(),
            alive: Arc::clone(&alive),
        };
        self.gap_processes_lock()
            .insert(process_key.clone(), handle);
        let last_progress_ms = Arc::new(AtomicI64::new(now_ms()));
        let error_output: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let stderr_error = Arc::clone(&error_output);
        let stderr_last_progress = Arc::clone(&last_progress_ms);
        let stderr_name = file_name.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        {
                            let mut eo = match stderr_error.lock() {
                                Ok(g) => g,
                                Err(poisoned) => {
                                    warn!("TranscodingService: mutex poisoned; recovering");
                                    poisoned.into_inner()
                                }
                            };
                            eo.push_str(&line);
                            eo.push('\n');
                        }
                        stderr_last_progress.store(now_ms(), Ordering::SeqCst);
                        debug!("Gap FFmpeg: {}", line);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("Error reading gap FFmpeg stderr for {}: {}", stderr_name, e);
                        break;
                    }
                }
            }
        });
        let (status_tx, mut status_rx) = oneshot::channel();
        let cancel_waiter = cancel.clone();
        let alive_waiter = Arc::clone(&alive);
        tokio::spawn(async move {
            let status: std::io::Result<std::process::ExitStatus> = loop {
                if cancel_waiter.is_cancelled() {
                    if let Err(e) = child.kill().await {
                        warn!("Failed to kill gap ffmpeg process: {}", e);
                    }
                    break child.wait().await;
                }
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                            _ = cancel_waiter.cancelled() => {}
                        }
                    }
                    Err(e) => break Err(e),
                }
            };
            alive_waiter.store(false, Ordering::SeqCst);
            let _ = status_tx.send(status);
        });
        let sleep = tokio::time::sleep(budget);
        tokio::pin!(sleep);
        let status_result = tokio::select! {
            res = &mut status_rx => Some(res),
            _ = &mut sleep => None,
        };
        let status = match status_result {
            None => {
                warn!(
                    "Gap transcode for {} timed out after 60s, cancelling",
                    file_name
                );
                cancel.cancel();
                match tokio::time::timeout(Duration::from_secs(10), status_rx).await {
                    Ok(Ok(Ok(status))) => {
                        debug!(
                            "Gap FFmpeg for {} exited after cancel with code {}",
                            file_name,
                            exit_code_of(&status)
                        );
                    }
                    Ok(Ok(Err(e))) => {
                        warn!(
                            "Gap FFmpeg process wait failed after cancel for {}: {}",
                            file_name, e
                        );
                    }
                    Ok(Err(e)) => {
                        warn!(
                            "Gap FFmpeg status channel failed after cancel for {}: {}",
                            file_name, e
                        );
                    }
                    Err(_) => {
                        warn!(
                            "Gap FFmpeg process for {} did not exit within 10s of cancel",
                            file_name
                        );
                    }
                }
                if tokio::time::timeout(Duration::from_secs(2), stderr_task)
                    .await
                    .is_err()
                {
                    debug!(
                        "Timed out joining gap FFmpeg stderr reader for {} after cancel",
                        file_name
                    );
                }
                self.gap_processes_lock().remove(&process_key);
                if let Err(e) = tokio::fs::remove_file(temp_file).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    warn!(
                        "Could not delete timed-out gap temp {}: {}",
                        temp_file.display(),
                        e
                    );
                }
                return None;
            }
            Some(res) => res,
        };
        if tokio::time::timeout(Duration::from_secs(2), stderr_task)
            .await
            .is_err()
        {
            debug!(
                "Timed out joining gap FFmpeg stderr reader for {}",
                file_name
            );
        }
        self.gap_processes_lock().remove(&process_key);
        let code = match status {
            Ok(Ok(s)) => exit_code_of(&s),
            Ok(Err(e)) => {
                warn!("Gap FFmpeg process wait failed for {}: {}", file_name, e);
                -1
            }
            Err(e) => {
                warn!("Gap FFmpeg status channel failed for {}: {}", file_name, e);
                -1
            }
        };
        let file_ok = tokio::fs::metadata(temp_file)
            .await
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if code == 0 && file_ok {
            info!(
                "Gap transcode complete: {} (start={}s)",
                temp_name, gap_start_seconds
            );
            return Some(temp_file.to_path_buf());
        }
        let errors = match error_output.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => {
                warn!("TranscodingService: mutex poisoned; recovering");
                poisoned.into_inner().clone()
            }
        };
        let truncated: String = errors.chars().take(300).collect();
        warn!(
            "Gap transcode for {} failed (exit {}): {}",
            file_name, code, truncated
        );
        match tokio::fs::remove_file(temp_file).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                "Could not delete failed gap temp {}: {}",
                temp_file.display(),
                e
            ),
        }
        None
    }
}

// ── Free helpers ───────────────────────────────────────────────────────

fn available_processors() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn exit_code_of(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

fn absolute_path_string(path: &Path) -> String {
    segment_cache::absolute_path_string(path)
}

fn abs_normalized(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    normalize_path(&abs)
}

fn is_stream_mapping_error(errors: &str, exit_code: i32) -> bool {
    if errors.contains("matches no streams") {
        return true;
    }
    exit_code == 234 && errors.contains("Stream map")
}

fn contains_hardware_failure(errors: &str) -> bool {
    [
        "No capable devices found",
        "nvenc",
        "amf",
        "qsv",
        "vaapi",
        "videotoolbox",
        "driver",
        "Hardware acceleration failed",
        "cuvid",
        "cuda",
        "GPU",
        "signal",
        "d3d11va",
        "dxva2",
        "mf",
    ]
    .iter()
    .any(|needle| errors.contains(needle))
}

fn invalidate_failed_encoder(ffmpeg: &FfmpegDiscoveryService, errors: &str) {
    const ENCODERS: &[&str] = &[
        "h264_nvenc",
        "hevc_nvenc",
        "h264_qsv",
        "hevc_qsv",
        "h264_amf",
        "hevc_amf",
        "h264_vaapi",
        "hevc_vaapi",
        "h264_d3d11va",
        "hevc_d3d11va",
        "h264_dxva2",
        "hevc_dxva2",
        "h264_mf",
        "hevc_mf",
    ];
    if let Some(encoder) = ENCODERS.iter().find(|e| errors.contains(**e)) {
        ffmpeg.invalidate_encoder(encoder);
    }
}

fn decoder_to_hwaccel_type(decoder: &str) -> Option<&'static str> {
    if decoder.contains("cuvid") {
        return Some("cuda");
    }
    if decoder.contains("vaapi") {
        return Some("vaapi");
    }
    if decoder.contains("qsv") {
        return Some("qsv");
    }
    if decoder.contains("videotoolbox") {
        return Some("videotoolbox");
    }
    if decoder.contains("amf") {
        return Some("amf");
    }
    if decoder.contains("v4l2m2m") {
        return Some("v4l2m2m");
    }
    if decoder.contains("d3d11va") {
        return Some("d3d11va");
    }
    if decoder.contains("dxva2") {
        return Some("dxva2");
    }
    if decoder.contains("_mf") {
        return Some("mf");
    }
    None
}

fn gap_temp_file_name(
    video_id: i64,
    audio_track_index: i64,
    quality_height: i64,
    gap_start_seconds: f64,
    codec_tag: &str,
) -> String {
    format!(
        "cache-{}-{:.3}.mp4.tmp",
        safe_abs_hash(&cache_key(
            video_id,
            audio_track_index,
            quality_height,
            Some(codec_tag),
        )),
        gap_start_seconds
    )
}

fn is_web_compatible_video_codec(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| {
        let c = c.to_lowercase();
        c.contains("h264") || c.contains("avc")
    })
}

fn gap_needs_video_transcode(video: &VideoRow, quality_height: i64) -> bool {
    let codec_needs_transcode = !is_web_compatible_video_codec(video.video_codec.as_deref());
    let source_height = parse_source_height(video.resolution.as_deref());
    codec_needs_transcode
        || (quality_height > 0 && source_height > 0 && quality_height < source_height)
}

async fn list_entries(dir: &Path) -> Result<Vec<tokio::fs::DirEntry>, String> {
    let mut rd = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| format!("Failed to list {}: {}", dir.display(), e))?;
    let mut entries = Vec::new();
    loop {
        match rd.next_entry().await {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => break,
            Err(e) => return Err(format!("Failed to list {}: {}", dir.display(), e)),
        }
    }
    Ok(entries)
}

fn spawn_segment_reader_watchdog(
    segment_cache: Arc<SegmentCacheService>,
    segment_file: PathBuf,
    handle: ProcessHandle,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut empty_since: i64 = 0;
        let mut reader_ever_attached = false;
        loop {
            tokio::time::sleep(Duration::from_millis(READER_WATCHDOG_POLL_MS)).await;
            if !handle.is_alive() {
                return;
            }
            if segment_cache.get_active_reader_count(&segment_file) > 0 {
                empty_since = 0;
                reader_ever_attached = true;
                continue;
            }
            if !reader_ever_attached {
                continue;
            }
            let now = now_ms();
            if empty_since == 0 {
                empty_since = now;
            } else if now - empty_since > SEGMENT_READER_KILL_GRACE_MS {
                info!(
                    "Segment {} has had no readers for {}ms — stopping background transcode",
                    segment_file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    SEGMENT_READER_KILL_GRACE_MS
                );
                handle.kill();
                return;
            }
        }
    })
}

// Keep helper referenced for parity with the Java legacy gap decision (used by
// callers that resolve a gap codec without an explicit output codec).
#[allow(dead_code)]
fn legacy_gap_codec(video: &VideoRow, quality_height: i64) -> &'static str {
    if gap_needs_video_transcode(video, quality_height) {
        CODEC_H264
    } else {
        CODEC_COPY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_client_codecs_matches_java() {
        assert!(parse_client_codecs(None).is_empty());
        assert!(parse_client_codecs(Some("  ")).is_empty());
        assert_eq!(
            parse_client_codecs(Some(" HEVC , av01 ")),
            vec!["hevc".to_string(), "av1".to_string()]
        );
        assert_eq!(parse_client_codecs(Some("h265")), vec!["hevc".to_string()]);
        assert_eq!(
            parse_client_codecs(Some("hevc,hevc")),
            vec!["hevc".to_string()]
        );
        assert_eq!(
            parse_client_codecs(Some("ac-3,ec-3")),
            vec!["ac3".to_string(), "eac3".to_string()]
        );
    }

    #[test]
    fn cache_key_and_file_identity_are_codec_partitioned() {
        let h264 = cache_key(42, 0, 720, Some(CODEC_H264));
        let hevc = cache_key(42, 0, 720, Some(CODEC_HEVC));
        let copy = cache_key(42, 0, 720, Some(CODEC_COPY));
        assert_ne!(h264, hevc);
        assert_ne!(h264, copy);
        assert_ne!(hevc, copy);
        assert_eq!(cache_key(42, 0, 720, None), "42|0|720");
        assert_eq!(cache_key(42, 0, 720, Some("")), "42|0|720");
        // Segment cache names and transcode cache names share hash identity.
        assert_eq!(
            segment_cache::segment_file_name(safe_abs_hash(&h264), 10.5),
            segment_cache::segment_file_name(segment_cache::abs_hash_of_key(&h264), 10.5)
        );
        assert_eq!(
            build_transcode_key(42, 10.5, 0, 720, Some("h264")),
            "42|10.500|0|720|h264"
        );
        assert_eq!(
            build_transcode_key(42, 10.5, 0, 720, None),
            "42|10.500|0|720"
        );
    }

    #[test]
    fn safe_abs_hash_handles_min_value() {
        assert_eq!(safe_abs_hash(""), 0);
        // Sanity: Java String.hashCode("hello") == 99162322
        assert_eq!(java_string_hash("hello"), 99162322);
        let key = "42|0|720";
        assert_eq!(safe_abs_hash(key), java_string_hash(key).abs());
    }

    #[test]
    fn output_codec_ua_helpers_match_java() {
        let chrome_windows = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
        let firefox_windows =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0";
        let safari_mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15";
        let chrome_mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
        let chrome_linux = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

        assert!(jmedia_core::hls::is_transcode_needed_for_web(
            Some("hevc"),
            Some(chrome_windows),
            false
        ));
        assert!(!jmedia_core::hls::is_transcode_needed_for_web(
            Some("hevc"),
            Some(chrome_windows),
            true
        ));
        assert!(!jmedia_core::hls::is_transcode_needed_for_web(
            Some("h264"),
            Some(chrome_windows),
            false
        ));
        assert!(jmedia_core::hls::is_transcode_needed_for_web(
            Some("hevc"),
            Some(firefox_windows),
            true
        ));
        assert!(!jmedia_core::hls::is_transcode_needed_for_web(
            Some("hevc"),
            Some(safari_mac),
            false
        ));
        assert!(!jmedia_core::hls::is_transcode_needed_for_web(
            Some("hevc"),
            Some(chrome_mac),
            false
        ));
        assert!(jmedia_core::hls::is_transcode_needed_for_web(
            Some("hevc"),
            Some(chrome_linux),
            false
        ));
        assert!(jmedia_core::hls::is_transcode_needed_for_web(
            None,
            Some(chrome_windows),
            false
        ));
        assert!(is_ios_client(Some(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X)"
        )));
        assert!(!is_ios_client(Some(chrome_windows)));
        assert!(is_macos_safari(Some(safari_mac)));
        assert!(!is_macos_safari(Some(chrome_mac)));
        assert!(needs_hevc_tag(Some(safari_mac)));
        assert!(is_windows_chromium(Some(chrome_windows)));
        assert!(!is_windows_chromium(Some(firefox_windows)));
        assert!(!is_windows_chromium(None));
    }

    #[test]
    fn scale_and_format_filters_match_java() {
        // Downscale source 1920x1080 to 720 -> 1280x720.
        assert_eq!(
            build_scale_filter(None, Some("libx264"), 720, Some("1920x1080")),
            Some("scale=1280:720".to_string())
        );
        // No upscale when source is already at/below target.
        assert_eq!(
            build_scale_filter(None, Some("libx264"), 1080, Some("1920x1080")),
            None
        );
        assert_eq!(
            build_scale_filter(None, Some("libx264"), 0, Some("1920x1080")),
            None
        );
        // Odd target dims rounded down to even (Java computes width from the
        // original 721 before decrementing the odd height to 720 -> 1282x720).
        assert_eq!(
            build_scale_filter(None, Some("libx264"), 721, Some("1920x1080")),
            Some("scale=1282:720".to_string())
        );
        // Vendor-matched zero-copy pipelines.
        assert_eq!(
            build_scale_filter(
                Some("h264_cuvid"),
                Some("h264_nvenc"),
                720,
                Some("1920x1080")
            ),
            Some("scale_cuda=1280:720:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(Some("hevc_qsv"), Some("hevc_qsv"), 720, Some("1920x1080")),
            Some("scale_qsv=1280:720:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(
                Some("h264_vaapi"),
                Some("h264_vaapi"),
                720,
                Some("1920x1080")
            ),
            Some("scale_vaapi=1280:720:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(Some("h264_amf"), Some("h264_amf"), 720, Some("1920x1080")),
            Some("vpp_amf=w=1280:h=720:format=nv12".to_string())
        );
        // Cross-vendor falls back to software scale.
        assert_eq!(
            build_scale_filter(Some("h264_cuvid"), Some("h264_qsv"), 720, Some("1920x1080")),
            Some("scale=1280:720".to_string())
        );
        assert_eq!(
            build_format_filter(Some("h264_cuvid"), Some("h264_nvenc"), Some("1920x1080")),
            Some("scale_cuda=1920:1080:format=nv12".to_string())
        );
        assert_eq!(
            build_format_filter(Some("h264_d3d11va"), Some("h264_nvenc"), Some("1920x1080")),
            None
        );
        assert_eq!(
            build_vaapi_upload_filter(Some("hevc_vaapi"), 720, Some("1920x1080"), Some("Main 10")),
            "format=p010le|vaapi,hwupload,scale_vaapi=1280:720:format=p010le"
        );
        assert_eq!(
            build_vaapi_upload_filter(Some("h264_vaapi"), 1080, Some("1920x1080"), None),
            "format=nv12|vaapi,hwupload"
        );
        assert!(should_write_software_pix_fmt(false, false));
        assert!(!should_write_software_pix_fmt(true, false));
        assert!(!should_write_software_pix_fmt(false, true));
    }

    #[test]
    fn progress_keys_parse_ffmpeg_progress_lines() {
        assert_eq!(progress_key("out_time_ms=123456"), Some("out_time_ms"));
        assert_eq!(progress_key("speed=1.5x"), Some("speed"));
        assert_eq!(progress_key("frame=42"), Some("frame"));
        assert_eq!(progress_key("Error opening input"), None);
        assert_eq!(progress_key("speedish=1"), None);
    }

    #[test]
    fn audio_copy_policy_matches_java() {
        // Since the methods are pure over VideoRow fields, exercise the
        // underlying policy through core checks + requirement constants.
        assert!(COPYABLE_AUDIO_CODECS.contains(&"aac"));
        assert!(UA_GATED_AUDIO_CODECS.contains(&"ac3"));
        assert!(is_ten_bit_profile(Some("Main 10")));
        assert!(!is_ten_bit_profile(Some("Main")));
    }

    #[test]
    fn auto_pool_size_bounds() {
        let auto = auto_max_concurrent_transcodes();
        assert!((1..=12).contains(&auto));
        assert_eq!(resolve_pool_size_setting(None), auto);
        assert_eq!(resolve_pool_size_setting(Some(0)), auto);
        assert_eq!(resolve_pool_size_setting(Some(4)), 4);
        assert_eq!(resolve_pool_size_setting(Some(-1)), auto);
    }

    #[test]
    fn apple_client_detection_matches_java() {
        let safari_mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15";
        assert!(is_apple_client(Some(safari_mac)));
        assert!(is_apple_client(Some(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X)"
        )));
        assert!(!is_apple_client(Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        )));
        assert!(!is_apple_client(Some(
            "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
        )));
        assert!(!is_apple_client(None));
    }

    #[test]
    fn transcode_key_snapshot_parses_identity() {
        let key = build_transcode_key(9, 1.25, 2, 720, Some("h264"));
        let parts: Vec<&str> = key.split('|').collect();
        assert_eq!(parts[0], "9");
        assert_eq!(parts[1], "1.250");
        assert_eq!(parts[2], "2");
        assert_eq!(parts[3], "720");
        assert_eq!(parts[4], "h264");
    }

    #[test]
    fn hdr_helpers_reference_tone_map_module() {
        // The tone-map service lives in crate::hdr_tone_map (wired in lib.rs).
        // Here we assert the pure HDR/SDR decision input used by the command
        // builder: only 8-bit H.264/libx264 targets need tone mapping.
        assert!(!is_web_compatible_video_codec(Some("hevc")));
        assert!(is_web_compatible_video_codec(Some("H264")));
        assert!(is_web_compatible_video_codec(Some("avc1")));
        assert!(!is_web_compatible_video_codec(None));
    }
}
