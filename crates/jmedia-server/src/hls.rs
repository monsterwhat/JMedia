//! HLS session engine — port of `Services/HlsService.java`: per-session FFmpeg
//! fMP4 encoders (copy-mode for H.264/HEVC sources, H.264 transcode otherwise),
//! hardware decode/encode with retry/fallback, HDR tone mapping, keyframe
//! aligned copy-mode start, separate audio and WebVTT subtitle stream
//! processes, master/media playlist generation (with partial playlists while
//! the encoder is still running), segment/init serving paths, idle-session
//! cleanup and shutdown. PGS subtitle renditions are OCR'd via Tesseract and
//! segmented from a generated VTT source.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jmedia_core::hls::{
    CODEC_COPY, SourceVideoInfo, derive_codecs_string, ensure_event_playlist_type,
    format_frame_rate, format_start_arg, merge_playlist_content, normalize_language_code_iso1,
    parse_client_codecs, parse_frame_rate, parse_resolution_height, parse_segment_durations,
    parse_segment_names, parse_segment_number, resolve_hls_output_codec,
    rewrite_relative_segment_paths, should_reap_session,
};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, AudioTrackRow, SubtitleTrackRow, VideoRow};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{OnceCell, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::ffmpeg_discovery::FfmpegDiscoveryService;
use crate::gpu_scheduler::GpuLease;
use crate::hdr_tone_map::HdrToneMapService;

pub const VIDEO_VARIANT: &str = "video_stream";
const MAX_ACTIVE_SESSIONS: usize = 8;
const HW_ENCODER_MAX_RETRIES: u32 = 3;
const SESSION_IDLE_TTL_MS: i64 = 60 * 1000;
const VTT_TIMESTAMP_MAP: &str = "X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct VariantConfig {
    pub name: String,
    pub height: i64,
    pub bandwidth: i64,
    pub use_hardware: bool,
    pub output_codec: String,
}

struct EncoderHandle {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

pub struct HlsSession {
    pub session_id: String,
    pub video: VideoRow,
    pub audio_tracks: Vec<AudioTrackRow>,
    pub subtitle_tracks: Vec<SubtitleTrackRow>,
    pub session_dir: PathBuf,
    pub start_seconds: f64,
    pub effective_start_seconds: f64,
    pub created_at: i64,
    pub last_accessed: AtomicI64,
    pub output_codec: String,
    pub device_token: String,
    pub profile_id: Option<i64>,
    pub xtream_session_id: Option<String>,
    pub quality_height: i64,
    pub preferred_audio_track_index: AtomicI64,
    pub variants: Vec<VariantConfig>,
    pub audio_playlist_names: Mutex<Vec<String>>,
    state: AtomicU8,
    pub stopped: AtomicBool,
    pub completed_normally: AtomicBool,
    pub master_codecs_logged: AtomicBool,
    pub source_info: OnceCell<Option<SourceVideoInfo>>,
    pub user_agent: Option<String>,
    pub audio_codecs_param: Option<String>,
    pub video_abs_path: PathBuf,
    pub library_path: Option<String>,
    ffmpeg: Arc<FfmpegDiscoveryService>,
    xtream_db: Option<SqlitePool>,
    encoders: Mutex<HashMap<String, EncoderHandle>>,
    live_processes: Mutex<HashSet<String>>,
    restart_counts: Mutex<HashMap<String, u32>>,
    last_restart_times: Mutex<HashMap<String, i64>>,
    progress: Mutex<HashMap<String, HashMap<String, String>>>,
}

impl HlsSession {
    pub fn mark_accessed(&self) {
        self.last_accessed.store(now_ms(), Ordering::SeqCst);
    }

    pub fn state(&self) -> jmedia_core::hls::SessionState {
        match self.state.load(Ordering::SeqCst) {
            1 => jmedia_core::hls::SessionState::Active,
            2 => jmedia_core::hls::SessionState::Failed,
            _ => jmedia_core::hls::SessionState::Starting,
        }
    }

    pub fn set_state(&self, state: jmedia_core::hls::SessionState) {
        let code = match state {
            jmedia_core::hls::SessionState::Starting => 0,
            jmedia_core::hls::SessionState::Active => 1,
            jmedia_core::hls::SessionState::Failed => 2,
        };
        self.state.store(code, Ordering::SeqCst);
    }

    async fn register_encoder(&self, name: &str, handle: EncoderHandle) {
        let mut map = self.encoders.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(name.to_string(), handle);
    }

    async fn remove_encoder(&self, name: &str) {
        let mut map = self.encoders.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(name);
    }

    /// `HlsSession.addProcess`: first registered process moves STARTING → ACTIVE.
    fn mark_process_started(&self, name: &str) {
        self.live_processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string());
        self.set_state(jmedia_core::hls::SessionState::Active);
    }

    fn mark_process_finished(&self, name: &str) {
        self.live_processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
    }

    fn has_alive_process(&self) -> bool {
        !self
            .live_processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// `HlsSession.activeEncoderCount`: processes currently alive.
    pub fn active_encoder_count(&self) -> usize {
        self.live_processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn get_restart_count(&self, name: &str) -> u32 {
        self.restart_counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    fn increment_restart_count(&self, name: &str) {
        let mut counts = self
            .restart_counts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = counts.entry(name.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    fn set_last_restart_time(&self, name: &str, at: i64) {
        let mut times = self
            .last_restart_times
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        times.insert(name.to_string(), at);
    }

    fn recently_restarted(&self, now: i64) -> bool {
        let times = self
            .last_restart_times
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        times.values().any(|t| (now - *t) < 120_000)
    }

    fn restart_time(&self, name: &str) -> Option<i64> {
        let times = self
            .last_restart_times
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        times.get(name).copied()
    }

    fn set_progress(&self, name: &str, key: &str, value: &str) {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        progress
            .entry(name.to_string())
            .or_default()
            .insert(key.to_string(), value.to_string());
    }

    /// Stop every encoder process and wait (bounded) for the monitor tasks.
    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let handles: Vec<EncoderHandle> = {
            let mut map = self.encoders.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, h)| h).collect()
        };
        for handle in &handles {
            handle.cancel.cancel();
        }
        for handle in handles {
            let EncoderHandle { cancel: _, task } = handle;
            if let Err(e) = tokio::time::timeout(Duration::from_secs(3), task).await {
                debug!("HLS encoder task did not stop within timeout: {}", e);
            }
        }
        self.live_processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Session registry + filesystem layout.
pub struct HlsManager {
    sessions: RwLock<HashMap<String, Arc<HlsSession>>>,
    base_dir: RwLock<Option<PathBuf>>,
}

impl Default for HlsManager {
    fn default() -> Self {
        Self::new()
    }
}

impl HlsManager {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            base_dir: RwLock::new(None),
        }
    }

    pub async fn get_session(&self, session_id: &str) -> Option<Arc<HlsSession>> {
        let map = self.sessions.read().await;
        map.get(session_id).cloned()
    }

    /// `HlsService.getHlsBasePath` — `<video-library>/hls`, else `cwd/sessions/hls`,
    /// falling back to `<temp>/jmedia-hls`.
    async fn base_dir(&self, state: &AppState) -> PathBuf {
        if let Some(dir) = self.base_dir.read().await.clone() {
            return dir;
        }
        let library = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.video_library_path,
            Err(e) => {
                warn!(
                    "Could not read settings for HLS base directory, using working directory: {}",
                    e
                );
                None
            }
        }
        .filter(|p| !p.trim().is_empty());
        let candidate = match library {
            Some(lib) => PathBuf::from(lib).join("hls"),
            None => match std::env::current_dir() {
                Ok(cwd) => cwd.join("sessions").join("hls"),
                Err(e) => {
                    warn!(
                        "Could not resolve current directory for HLS base path, using '.' : {}",
                        e
                    );
                    PathBuf::from(".").join("sessions").join("hls")
                }
            },
        };
        let dir = match tokio::fs::create_dir_all(&candidate).await {
            Ok(()) => candidate,
            Err(e) => {
                debug!(
                    "Could not create HLS base dir {} ({}), falling back to temp directory",
                    candidate.display(),
                    e
                );
                let fallback = std::env::temp_dir().join("jmedia-hls");
                if let Err(e) = tokio::fs::create_dir_all(&fallback).await {
                    warn!(
                        "Could not create HLS base dir {}: {}",
                        fallback.display(),
                        e
                    );
                }
                fallback
            }
        };
        let mut cached = self.base_dir.write().await;
        *cached = Some(dir.clone());
        dir
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session(
        &self,
        state: &AppState,
        video_id: i64,
        start_seconds: f64,
        profile_id: Option<i64>,
        preferred_audio_track_index: Option<i64>,
        quality_height: Option<i64>,
        device_token: Option<String>,
        codecs_param: Option<String>,
        user_agent: Option<String>,
        audio_codecs_param: Option<String>,
        xtream_session_id: Option<String>,
    ) -> Result<Arc<HlsSession>, String> {
        let safe_device = device_token
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let profile_part = profile_id
            .map(|p| p.to_string())
            .unwrap_or_else(|| "anon".to_string());
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let session_id = format!("vid-{video_id}-{safe_device}-{profile_part}-{nonce}");

        let video = video_repo::find_video(&state.video_db, video_id)
            .await
            .map_err(|e| format!("Video lookup failed: {e}"))?
            .ok_or_else(|| format!("Video not found: {video_id}"))?;

        let library_path = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.video_library_path,
            Err(e) => {
                warn!(
                    "HLS session {}: could not read settings for video library path: {}",
                    session_id, e
                );
                None
            }
        }
        .filter(|p| !p.trim().is_empty());
        let video_abs_path =
            resolve_video_path(library_path.as_deref(), video.path.as_deref().unwrap_or(""));

        // Re-sync subtitle tracks before snapshotting them into the HLS session so
        // freshly discovered sidecars are exposed. Discovery is best-effort.
        if video.path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
            let discovered = jmedia_video::scanner::refresh_tracks_for_video(
                &state.video_db,
                &video_abs_path,
                video_id,
            )
            .await;
            debug!(
                "HLS session {}: subtitle discovery found {} new track(s) for video {} ({}); continuing with persisted subtitle tracks",
                session_id,
                discovered,
                video_id,
                video.title.as_deref().unwrap_or("")
            );
        }

        let session_dir = self.base_dir(state).await.join(&session_id);
        if let Err(e) = tokio::fs::create_dir_all(&session_dir).await {
            return Err(format!("Cannot create HLS session directory: {e}"));
        }
        cleanup_session_directory(&session_dir).await;

        // Java snapshots `video.audioTracks` / `video.subtitleTracks` as loaded
        // (the full collections), without filtering inactive rows.
        let audio_tracks: Vec<AudioTrackRow> =
            video_repo::list_audio_tracks(&state.video_db, video_id)
                .await
                .map_err(|e| format!("Audio track lookup failed: {e}"))?;
        let subtitle_tracks: Vec<SubtitleTrackRow> =
            video_repo::list_subtitle_tracks(&state.video_db, video_id)
                .await
                .map_err(|e| format!("Subtitle track lookup failed: {e}"))?;

        let client_codecs = parse_client_codecs(codecs_param.as_deref().unwrap_or(""));
        let qh = quality_height.unwrap_or(0).max(0);
        let output_codec = resolve_hls_output_codec(
            video.video_codec.as_deref(),
            video.resolution.as_deref(),
            &client_codecs,
            user_agent.as_deref(),
            qh,
        )
        .to_string();
        info!(
            "HLS session {} output codec: {} (source {:?}, client codecs {:?}, client audio codecs {:?}, ua={:?})",
            session_id,
            output_codec,
            video.video_codec,
            client_codecs,
            audio_codecs_param,
            user_agent
        );
        // Copy-mode encoders land on the keyframe at or before the requested
        // seek; report that real content origin to the client.
        let effective_start_seconds =
            resolve_effective_start(&video, &video_abs_path, start_seconds, &output_codec).await;

        // Destroy a previous session for the same video/device/profile/output codec.
        let stale_ids: Vec<String> = {
            let map = self.sessions.read().await;
            map.values()
                .filter(|s| {
                    s.video.id == video_id
                        && s.device_token == safe_device
                        && s.profile_id == profile_id
                        && s.output_codec == output_codec
                })
                .map(|s| s.session_id.clone())
                .collect()
        };
        for stale in stale_ids {
            info!(
                "Destroying existing HLS session {} for same video/device/profile/codec re-creation",
                stale
            );
            self.destroy_session(&stale).await;
        }

        let preferred_index = match preferred_audio_track_index {
            Some(idx) if idx >= 0 => Some(idx),
            _ => {
                // Stored preference fallback: defaultAudioTrackId → its stream index.
                let effective_id = crate::audio_preferences::effective_default_audio_track_id(
                    &video,
                    &audio_tracks,
                );
                effective_id.and_then(|id| {
                    audio_tracks
                        .iter()
                        .find(|t| t.id == id && t.track_index.is_some_and(|i| i >= 0))
                        .and_then(|t| t.track_index)
                })
            }
        };

        // Evict the oldest session when at capacity.
        let oldest_id: Option<String> = {
            let map = self.sessions.read().await;
            if map.len() >= MAX_ACTIVE_SESSIONS {
                map.values()
                    .min_by_key(|s| s.created_at)
                    .map(|s| s.session_id.clone())
            } else {
                None
            }
        };
        if let Some(oldest) = oldest_id {
            info!(
                "Evicting oldest HLS session {} to make room (cap={})",
                oldest, MAX_ACTIVE_SESSIONS
            );
            self.destroy_session(&oldest).await;
        }

        let variants = determine_variants(&video, qh, &output_codec, &audio_tracks);
        let has_xtream_session = xtream_session_id.is_some();

        let now = now_ms();
        let session = Arc::new(HlsSession {
            session_id: session_id.clone(),
            video,
            audio_tracks,
            subtitle_tracks,
            session_dir,
            start_seconds,
            effective_start_seconds,
            created_at: now,
            last_accessed: AtomicI64::new(now),
            output_codec,
            device_token: safe_device,
            profile_id,
            xtream_session_id,
            quality_height: qh,
            preferred_audio_track_index: AtomicI64::new(preferred_index.unwrap_or(-1)),
            variants,
            audio_playlist_names: Mutex::new(Vec::new()),
            state: AtomicU8::new(0),
            stopped: AtomicBool::new(false),
            completed_normally: AtomicBool::new(false),
            master_codecs_logged: AtomicBool::new(false),
            source_info: OnceCell::new(),
            user_agent,
            audio_codecs_param,
            video_abs_path,
            library_path,
            ffmpeg: state.ffmpeg.clone(),
            xtream_db: if has_xtream_session {
                Some(state.video_db.clone())
            } else {
                None
            },
            encoders: Mutex::new(HashMap::new()),
            live_processes: Mutex::new(HashSet::new()),
            restart_counts: Mutex::new(HashMap::new()),
            last_restart_times: Mutex::new(HashMap::new()),
            progress: Mutex::new(HashMap::new()),
        });

        {
            let mut map = self.sessions.write().await;
            map.insert(session_id.clone(), session.clone());
        }

        for variant in session.variants.clone() {
            start_variant_encoder(&session, &variant).await;
        }
        Ok(session)
    }

    /// `HlsService.createXtreamSession`: server-side Xtream session whose HLS
    /// sub-requests (playlists/segments) need no JMedia cookie.
    pub async fn create_xtream_session(
        &self,
        state: &AppState,
        video_id: i64,
        xtream_session_id: String,
    ) -> Result<Arc<HlsSession>, String> {
        let device_token = format!("xtream:{xtream_session_id}");
        self.create_session(
            state,
            video_id,
            0.0,
            None,
            None,
            None,
            Some(device_token),
            None,
            None,
            None,
            Some(xtream_session_id),
        )
        .await
    }

    /// `HlsService.snapshotSessions`: live HLS sessions for the activity board.
    pub async fn snapshot_sessions(&self) -> Vec<Value> {
        let sessions: Vec<Arc<HlsSession>> = {
            let map = self.sessions.read().await;
            map.values().cloned().collect()
        };
        let now = now_ms();
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            let last_accessed = s.last_accessed.load(Ordering::SeqCst);
            let mut m = Map::new();
            m.insert("sessionId".to_string(), json!(s.session_id));
            m.insert("profileId".to_string(), json!(s.profile_id));
            m.insert("xtreamSessionId".to_string(), json!(s.xtream_session_id));
            m.insert("deviceToken".to_string(), json!(s.device_token));
            m.insert(
                "state".to_string(),
                json!(match s.state() {
                    jmedia_core::hls::SessionState::Starting => "STARTING",
                    jmedia_core::hls::SessionState::Active => "ACTIVE",
                    jmedia_core::hls::SessionState::Failed => "FAILED",
                }),
            );
            m.insert("outputCodec".to_string(), json!(s.output_codec));
            m.insert("qualityHeight".to_string(), json!(s.quality_height));
            m.insert("startSeconds".to_string(), json!(s.effective_start_seconds));
            m.insert("createdAt".to_string(), json!(s.created_at));
            m.insert("lastAccessed".to_string(), json!(last_accessed));
            m.insert("stale".to_string(), json!(now - last_accessed > 60_000));
            m.insert("encoders".to_string(), json!(s.active_encoder_count()));

            let mut progress: Option<Map<String, Value>> = None;
            let mut progress_height = -1i64;
            {
                let map = s.progress.lock().unwrap_or_else(|e| e.into_inner());
                for (name, p) in map.iter() {
                    if p.get("speed").is_none() {
                        continue;
                    }
                    let mut height = 0i64;
                    for v in &s.variants {
                        if &v.name == name {
                            height = v.height;
                            break;
                        }
                    }
                    if progress.is_none() || height > progress_height {
                        let mut pm = Map::new();
                        for (key, out_key) in [
                            ("speed", "speed"),
                            ("fps", "fps"),
                            ("bitrate", "bitrate"),
                            ("out_time_ms", "outTimeMs"),
                        ] {
                            pm.insert(
                                out_key.to_string(),
                                p.get(key)
                                    .map(|v| Value::from(v.as_str()))
                                    .unwrap_or(Value::Null),
                            );
                        }
                        progress = Some(pm);
                        progress_height = height;
                    }
                }
            }
            if let Some(p) = progress {
                for (k, v) in p {
                    m.insert(k, v);
                }
            }
            if let Some(v) = s.variants.first() {
                m.insert("outputHeight".to_string(), json!(v.height));
                m.insert("outputBandwidth".to_string(), json!(v.bandwidth));
                m.insert("outputCodec".to_string(), json!(v.output_codec));
            }
            let video = &s.video;
            m.insert("videoId".to_string(), json!(video.id));
            m.insert("title".to_string(), json!(video.title));
            m.insert("seriesTitle".to_string(), json!(video.series_title));
            m.insert("seasonNumber".to_string(), json!(video.season_number));
            m.insert("episodeNumber".to_string(), json!(video.episode_number));
            m.insert("sourceResolution".to_string(), json!(video.resolution));
            m.insert("sourceBitrate".to_string(), json!(video.bitrate));
            m.insert("sourceSize".to_string(), json!(video.size));
            m.insert("sourceVideoCodec".to_string(), json!(video.video_codec));
            m.insert("sourceAudioCodec".to_string(), json!(video.audio_codec));
            m.insert(
                "durationSeconds".to_string(),
                json!(video.duration as f64 / 1000.0),
            );
            out.push(Value::Object(m));
        }
        out
    }

    pub async fn destroy_session(&self, session_id: &str) {
        let removed = {
            let mut map = self.sessions.write().await;
            map.remove(session_id)
        };
        if let Some(session) = removed {
            session.stop().await;
            end_xtream_linked_session(&session, "disconnected").await;
            let dir = session.session_dir.clone();
            match tokio::fs::remove_dir_all(&dir).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    warn!(
                        "Failed to delete HLS session directory {}: {}",
                        dir.display(),
                        e
                    );
                }
            }
            info!("Destroyed HLS session {}", session_id);
        }
    }

    /// Destroy sessions that are idle/dead/failed (`cleanupAbandonedSessions`).
    pub async fn cleanup_abandoned_sessions(&self) {
        let now = now_ms();
        let snapshot: Vec<Arc<HlsSession>> = {
            let map = self.sessions.read().await;
            map.values().cloned().collect()
        };
        let mut to_remove: Vec<(String, Arc<HlsSession>)> = Vec::new();
        for session in snapshot {
            let reap = should_reap_session(
                session.state(),
                session.created_at,
                session.last_accessed.load(Ordering::SeqCst),
                session.completed_normally.load(Ordering::SeqCst),
                session.has_alive_process(),
                session.recently_restarted(now),
                now,
            );
            if reap {
                debug!(
                    "HLS session {} marked for cleanup (state={:?})",
                    session.session_id,
                    session.state()
                );
                to_remove.push((session.session_id.clone(), session));
            }
        }
        for (id, session) in &to_remove {
            end_xtream_linked_session(session, "timeout").await;
            self.destroy_session(id).await;
        }
        if !to_remove.is_empty() {
            info!("Cleaned up {} abandoned HLS sessions", to_remove.len());
        }
    }

    pub async fn shutdown_all(&self) {
        let sessions: Vec<Arc<HlsSession>> = {
            let map = self.sessions.read().await;
            map.values().cloned().collect()
        };
        for session in sessions {
            end_xtream_linked_session(&session, "disconnected").await;
            session.stop().await;
        }
        self.sessions.write().await.clear();
        info!("HlsService shutdown complete");
    }

    // ------------------------------------------------------------ playlists

    pub async fn get_master_playlist(&self, session_id: &str) -> Option<String> {
        let session = self.get_session(session_id).await?;
        session.mark_accessed();
        let source = session
            .source_info
            .get_or_init(|| async { probe_source_video(&session).await })
            .await;
        Some(build_master_playlist(&session, source.as_ref()))
    }

    pub async fn get_media_playlist(&self, session_id: &str, variant: &str) -> Option<String> {
        let session = self.get_session(session_id).await?;
        session.mark_accessed();
        let playlist_path = session.session_dir.join(format!("{variant}.m3u8"));
        match tokio::fs::read_to_string(&playlist_path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Some(build_partial_playlist(&session, variant, &HashSet::new()).await)
            }
            Err(e) => {
                warn!("Error reading playlist {}: {}", playlist_path.display(), e);
                Some(build_partial_playlist(&session, variant, &HashSet::new()).await)
            }
            Ok(content) => {
                let mut content = rewrite_relative_segment_paths(&content, session_id, variant);
                content = ensure_event_playlist_type(&content);
                if !content.contains("#EXT-X-ENDLIST") {
                    let listed = parse_segment_names(&content);
                    let partial = build_partial_playlist(&session, variant, &listed).await;
                    if !partial.is_empty() {
                        return Some(ensure_event_playlist_type(&merge_playlist_content(
                            &content, &partial,
                        )));
                    }
                }
                Some(content)
            }
        }
    }

    // ------------------------------------------------------------ segments

    pub async fn get_segment_path(&self, session_id: &str, segment_name: &str) -> Option<PathBuf> {
        let session = self.get_session(session_id).await?;
        session.mark_accessed();
        Some(session.session_dir.join(segment_name))
    }

    /// WebVTT segment path with `X-TIMESTAMP-MAP` ensured on serve.
    pub async fn get_vtt_segment_file(
        &self,
        session_id: &str,
        segment_name: &str,
    ) -> Option<PathBuf> {
        let path = self.get_segment_path(session_id, segment_name).await?;
        if !tokio::fs::metadata(&path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return None;
        }
        ensure_timestamp_map(&path).await;
        Some(path)
    }

    pub async fn get_init_segment_path(&self, session_id: &str, variant: &str) -> Option<PathBuf> {
        let session = self.get_session(session_id).await?;
        session.mark_accessed();
        Some(session.session_dir.join(format!("{variant}_init.mp4")))
    }
}

/// Spawn the periodic abandoned-session cleanup task (every 20 s).
pub fn spawn_cleanup(manager: Arc<HlsManager>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(20));
        interval.tick().await; // first run after one interval (matches Java initial delay)
        loop {
            interval.tick().await;
            manager.cleanup_abandoned_sessions().await;
        }
    });
}

// ---------------------------------------------------------------- video helpers

fn resolve_video_path(library_path: Option<&str>, video_path: &str) -> PathBuf {
    let raw = PathBuf::from(video_path);
    if raw.is_absolute() {
        return raw;
    }
    match library_path {
        Some(lib) if !lib.trim().is_empty() => PathBuf::from(lib).join(raw),
        _ => raw,
    }
}

fn resolve_file(session: &HlsSession, path: &str) -> PathBuf {
    let raw = PathBuf::from(path);
    if raw.is_absolute() {
        raw
    } else if let Some(lib) = session
        .library_path
        .as_deref()
        .filter(|l| !l.trim().is_empty())
    {
        PathBuf::from(lib).join(raw)
    } else {
        raw
    }
}

fn is_copyable_codec(codec: Option<&str>) -> bool {
    let Some(codec) = codec else {
        return false;
    };
    let lower = codec.to_lowercase();
    lower.contains("aac")
        || lower.contains("mp3")
        || lower.contains("ac3")
        || lower.contains("eac3")
        || lower.contains("ec-3")
        || lower.contains("dts")
        || lower.contains("dca")
}

/// HLS master declares AAC, so only AAC audio is copied (`isCopyableAudioForSession`).
fn is_copyable_audio_for_session(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| c.to_lowercase().contains("aac"))
}

fn is_copy_eligible_video(video: &VideoRow, audio_tracks: &[AudioTrackRow]) -> bool {
    let Some(codec) = video.video_codec.as_deref() else {
        return false;
    };
    let lower = codec.to_lowercase();
    let is_h264 = lower.contains("h264") || lower.contains("avc");
    let is_hevc = lower.contains("hevc") || lower.contains("h265");
    if !is_h264 && !is_hevc {
        return false;
    }
    audio_tracks
        .iter()
        .all(|t| is_copyable_codec(t.codec.as_deref()))
}

fn determine_variants(
    video: &VideoRow,
    quality_height: i64,
    output_codec: &str,
    audio_tracks: &[AudioTrackRow],
) -> Vec<VariantConfig> {
    let mut source_height = parse_resolution_height(video.resolution.as_deref());
    if source_height <= 0 {
        source_height = 1080;
    }
    if quality_height > 0 {
        return vec![VariantConfig {
            name: VIDEO_VARIANT.to_string(),
            height: quality_height.min(source_height),
            bandwidth: 3_000_000,
            use_hardware: true,
            output_codec: output_codec.to_string(),
        }];
    }
    if output_codec == CODEC_COPY && is_copy_eligible_video(video, audio_tracks) {
        return vec![VariantConfig {
            name: VIDEO_VARIANT.to_string(),
            height: source_height,
            bandwidth: 8_000_000,
            use_hardware: true,
            output_codec: CODEC_COPY.to_string(),
        }];
    }
    vec![VariantConfig {
        name: VIDEO_VARIANT.to_string(),
        height: 720.min(source_height),
        bandwidth: 1_000_000,
        use_hardware: true,
        output_codec: output_codec.to_string(),
    }]
}

fn is_eligible_for_copy_mode(session: &HlsSession, variant: &VariantConfig) -> bool {
    if session.output_codec != CODEC_COPY || variant.output_codec != CODEC_COPY {
        return false;
    }
    let Some(codec) = session.video.video_codec.as_deref() else {
        return false;
    };
    let lower = codec.to_lowercase();
    let is_h264 = lower.contains("h264") || lower.contains("avc");
    let is_hevc = lower.contains("hevc") || lower.contains("h265");
    if !is_h264 && !is_hevc {
        return false;
    }
    if variant.height > 0
        && let Some(res) = session.video.resolution.as_deref()
        && let Some((_, h)) = res.split_once('x')
    {
        match h.trim().parse::<i64>() {
            Ok(source_h) => {
                if variant.height < source_h {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

async fn probe_source_video(session: &HlsSession) -> Option<SourceVideoInfo> {
    let video = &session.video;
    if video.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
        return None;
    }
    let Some(ffprobe) = session.ffmpeg.find_ffprobe_executable().await else {
        warn!(
            "ffprobe not available; falling back to stored metadata for video {}",
            video.id
        );
        return None;
    };
    if ffprobe.trim().is_empty() {
        warn!(
            "ffprobe not available; falling back to stored metadata for video {}",
            video.id
        );
        return None;
    }
    let source_path = session.video_abs_path.to_string_lossy().to_string();
    let mut cmd = Command::new(&ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=profile,level,width,height,r_frame_rate",
        "-of",
        "default=nw=1",
        &source_path,
    ]);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let output = match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            warn!("Source probe failed for video {}: {}", video.id, e);
            return None;
        }
        Err(_) => {
            warn!(
                "ffprobe timed out reading stream parameters for video {}",
                video.id
            );
            return None;
        }
    };
    if !output.status.success() {
        warn!(
            "ffprobe exited {} reading stream parameters for video {}",
            output.status.code().unwrap_or(-1),
            video.id
        );
        return None;
    }
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let mut values: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=')
            && !k.trim().is_empty()
        {
            values.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let parse_opt = |key: &str| -> Option<i32> {
        let value = values.get(key)?;
        if value.trim().is_empty() {
            return None;
        }
        match value.trim().parse::<i32>() {
            Ok(v) => Some(v),
            Err(_) => {
                debug!("Ignoring non-numeric ffprobe value '{}'", value);
                None
            }
        }
    };
    let profile = values.get("profile").cloned();
    let info = SourceVideoInfo {
        profile: profile.clone(),
        level: parse_opt("level"),
        width: parse_opt("width"),
        height: parse_opt("height"),
        fps: values
            .get("r_frame_rate")
            .map(|v| parse_frame_rate(v))
            .unwrap_or(0.0),
    };
    debug!(
        "Probed source video {}: profile={}, level={}, {}x{}, fps={}",
        video.id,
        profile.as_deref().unwrap_or("null"),
        info.level
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        info.width
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        info.height
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        info.fps
    );
    Some(info)
}

// ---------------------------------------------------------------- keyframe index

struct KeyframeCache {
    map: HashMap<String, f64>,
    size: usize,
}

static KEYFRAME_CACHE: LazyLock<Mutex<KeyframeCache>> = LazyLock::new(|| {
    Mutex::new(KeyframeCache {
        map: HashMap::new(),
        size: 0,
    })
});

const KEYFRAME_LOOKBACK_MAX_SNAP_SECONDS: f64 = 10.0;
const KEYFRAME_CACHE_MAX_ENTRIES: usize = 4096;

/// `KeyframeIndexService.snapToKeyframe`: the keyframe a copy-mode seek lands on.
async fn snap_to_keyframe(source: &Path, at_seconds: f64) -> f64 {
    if at_seconds <= 0.5 {
        return at_seconds;
    }
    let abs_source = std::path::absolute(source).unwrap_or_else(|_| source.to_path_buf());
    let mut cache_key: Option<String> = None;
    match tokio::fs::metadata(source).await {
        Ok(meta) => {
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let key = format!(
                "{}|{}|{:.3}",
                abs_source.to_string_lossy(),
                modified_ms,
                at_seconds
            );
            {
                let cache = KEYFRAME_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = cache.map.get(&key) {
                    return *hit;
                }
            }
            cache_key = Some(key);
        }
        Err(e) => {
            debug!(
                "Cannot stat {} for keyframe lookup: {}",
                source.display(),
                e
            );
        }
    }
    let snapped = probe_keyframe(source, at_seconds).await;
    if let Some(key) = cache_key {
        let mut cache = KEYFRAME_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.size >= KEYFRAME_CACHE_MAX_ENTRIES {
            cache.map.clear();
            cache.size = 0;
        }
        cache.size += 1;
        cache.map.insert(key, snapped);
    }
    snapped
}

async fn probe_keyframe(source: &Path, at_seconds: f64) -> f64 {
    let file_name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let interval = format!("{at_seconds:.3}%+#1");
    let abs_source = std::path::absolute(source)
        .unwrap_or_else(|_| source.to_path_buf())
        .to_string_lossy()
        .to_string();
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-read_intervals",
        &interval,
        "-show_entries",
        "packet=pts_time,flags",
        "-of",
        "csv=p=0",
        &abs_source,
    ]);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let output = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            warn!(
                "Keyframe probe failed for {} at {}s: {}",
                file_name, at_seconds, e
            );
            return at_seconds;
        }
        Err(_) => {
            warn!(
                "Keyframe probe for {} at {}s timed out",
                file_name, at_seconds
            );
            return at_seconds;
        }
    };
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let mut keyframe = -1.0_f64;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        if parts.len() < 2 || !parts[1].to_uppercase().contains('K') {
            continue;
        }
        if let Ok(value) = parts[0].trim().parse::<f64>() {
            keyframe = value;
        }
        break;
    }
    if keyframe < 0.0 {
        debug!(
            "No keyframe reported for a seek to {}s in {}; keeping the requested position",
            at_seconds, file_name
        );
        return at_seconds;
    }
    if keyframe > at_seconds + 0.5 {
        debug!(
            "Keyframe probe for {} returned {:.3}s, past the requested {}s; keeping the request",
            file_name, keyframe, at_seconds
        );
        return at_seconds;
    }
    if at_seconds - keyframe > KEYFRAME_LOOKBACK_MAX_SNAP_SECONDS {
        info!(
            "Previous keyframe for {} is {:.2}s before the request ({:.2}s); not snapping",
            file_name,
            at_seconds - keyframe,
            at_seconds
        );
        return at_seconds;
    }
    if at_seconds - keyframe >= 0.05 {
        info!(
            "Snapshot start for {}: requested {:.3}s -> keyframe {:.3}s",
            file_name, at_seconds, keyframe
        );
    }
    keyframe
}

async fn resolve_effective_start(
    video: &VideoRow,
    video_abs_path: &Path,
    start_seconds: f64,
    output_codec: &str,
) -> f64 {
    if start_seconds <= 0.5 || output_codec != CODEC_COPY {
        return start_seconds;
    }
    if video.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
        return start_seconds;
    }
    let snapped = snap_to_keyframe(video_abs_path, start_seconds).await;
    if (snapped - start_seconds).abs() >= 0.05 {
        info!(
            "HLS copy start adjusted to keyframe {:.3}s (requested {:.3}s)",
            snapped, start_seconds
        );
    }
    snapped
}

// ---------------------------------------------------------------- subtitle / audio track helpers

fn is_text_subtitle_codec(codec: Option<&str>) -> bool {
    let Some(c) = codec else {
        return false;
    };
    let c = c.to_lowercase();
    c.contains("subrip")
        || c.contains("srt")
        || c.contains("ass")
        || c.contains("ssa")
        || c.contains("mov_text")
        || c.contains("webvtt")
        || c == "vtt"
        || c.contains("ttml")
}

fn is_text_subtitle_format(format: Option<&str>) -> bool {
    let Some(f) = format else {
        return false;
    };
    matches!(
        f.to_lowercase().as_str(),
        "srt" | "vtt" | "ass" | "ssa" | "subrip"
    )
}

fn is_pgs_track(track: &SubtitleTrackRow) -> bool {
    crate::pgs_ocr::is_pgs_track_codec_or_format(track.codec.as_deref(), track.format.as_deref())
}

/// Subtitle tracks exposable as WebVTT renditions (keeps original order).
fn servable_subtitle_tracks(session: &HlsSession) -> Vec<&SubtitleTrackRow> {
    let mut result = Vec::new();
    for track in &session.subtitle_tracks {
        let has_source = track.track_index.is_some()
            || track
                .full_path
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
        if !has_source {
            warn!(
                "Skipping subtitle track with no stream index or file for session {}",
                session.session_id
            );
            continue;
        }
        if is_pgs_track(track) {
            result.push(track);
            continue;
        }
        if !is_text_subtitle_codec(track.codec.as_deref())
            && !is_text_subtitle_format(track.format.as_deref())
        {
            warn!(
                "Skipping non-text subtitle track {:?} (codec={:?}, format={:?}) for session {}: bitmap subs cannot convert to WebVTT",
                track.track_index, track.codec, track.format, session.session_id
            );
            continue;
        }
        result.push(track);
    }
    result
}

// ---------------------------------------------------------------- encoder args

fn push_all(args: &mut Vec<String>, items: &[&str]) {
    args.extend(items.iter().map(|s| (*s).to_string()));
}

/// `HlsService.forcedIdrArgs`: encoder option that turns forced keyframes into IDRs.
fn forced_idr_args(encoder: Option<&str>) -> Vec<String> {
    let Some(encoder) = encoder else {
        return Vec::new();
    };
    if encoder.contains("nvenc") {
        return vec!["-forced-idr".to_string(), "1".to_string()];
    }
    if encoder.contains("qsv") || encoder.contains("amf") {
        return vec!["-forced_idr".to_string(), "1".to_string()];
    }
    Vec::new()
}

/// A software pixel format must never be written when frames stay on the GPU
/// (`HlsService.shouldWriteSoftwarePixFmt`, shared with VideoConversionService).
pub(crate) fn should_write_software_pix_fmt(
    added_gpu_fmt_filter: bool,
    hw_frames_on_device: bool,
) -> bool {
    !added_gpu_fmt_filter && !hw_frames_on_device
}

/// Hardware-frame pipelines always need the vendor format filter (P010 -> NV12).
fn should_use_vendor_format_filter(want_scale: bool, hw_frames_on_device: bool) -> bool {
    want_scale || hw_frames_on_device
}

/// Java `HlsService.buildScaleFilter` (vendor-matched zero-copy pipelines + CPU fallback).
fn build_scale_filter(
    hardware_decoder: Option<&str>,
    video_encoder: Option<&str>,
    quality_height: i64,
    resolution: Option<&str>,
) -> Option<String> {
    if quality_height <= 0 {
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
    let aspect = w as f64 / h as f64;
    let mut target_h = quality_height;
    let mut target_w = (target_h as f64 * aspect).round() as i64;
    if target_w % 2 != 0 {
        target_w -= 1;
    }
    if target_h % 2 != 0 {
        target_h -= 1;
    }
    let decoder = hardware_decoder.unwrap_or("");
    let encoder = video_encoder.unwrap_or("");
    let decoder_is_cuda = decoder.contains("cuvid");
    let decoder_is_qsv = decoder.contains("qsv");
    let decoder_is_vaapi = decoder.contains("vaapi");
    let decoder_is_amf = decoder.contains("amf");
    let decoder_is_videotoolbox = decoder.contains("videotoolbox");
    let encoder_is_nvenc = encoder.contains("nvenc");
    let encoder_is_qsv = encoder.contains("qsv");
    let encoder_is_vaapi = encoder.contains("vaapi");
    let encoder_is_amf = encoder.contains("amf");
    let encoder_is_videotoolbox = encoder.contains("videotoolbox");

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
    // Cross-vendor (or software decode): download and scale on CPU.
    Some(format!("scale={target_w}:{target_h}"))
}

/// Java `HlsService.buildFormatFilter`: GPU-side format conversion without scaling.
fn build_format_filter(
    hardware_decoder: Option<&str>,
    video_encoder: Option<&str>,
    resolution: Option<&str>,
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

/// Hardware encoder quality/tuning flags (`-preset`/`-rc`/`-cq`/`-global_quality`/...).
fn hardware_encoder_quality_args(encoder: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if encoder.contains("amf") {
        push_all(&mut args, &["-usage", "transcoding", "-quality", "quality"]);
    } else if encoder.contains("nvenc") || encoder.contains("qsv") {
        push_all(&mut args, &["-preset", "fast"]);
    }
    if encoder.contains("nvenc") {
        push_all(&mut args, &["-rc", "vbr", "-cq", "23"]);
    } else if encoder.contains("amf") {
        // AMF uses -quality and -usage, not -rc/-cq.
    } else if encoder.contains("qsv") {
        push_all(&mut args, &["-global_quality", "23"]);
    } else if encoder.contains("videotoolbox") {
        push_all(&mut args, &["-quality", "70"]);
    } else if encoder.contains("vaapi") {
        push_all(&mut args, &["-rc_mode", "CQP", "-qp", "23"]);
    }
    if encoder.contains("hevc") {
        push_all(&mut args, &["-tag:v", "hvc1"]);
    }
    args
}

/// Hardware decode arguments; device fallbacks are resolved by the caller.
fn hwaccel_decode_args(
    decoder: &str,
    encoder: &str,
    nvidia_index: Option<&str>,
    qsv_device: Option<&str>,
    vaapi_device: Option<&str>,
    amf_device_index: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if decoder.contains("cuvid") {
        push_all(&mut args, &["-hwaccel", "cuda"]);
        if encoder.contains("nvenc") {
            push_all(&mut args, &["-hwaccel_output_format", "cuda"]);
        }
        if let Some(index) = nvidia_index {
            push_all(&mut args, &["-hwaccel_device", index]);
        }
    } else if decoder.contains("videotoolbox") {
        push_all(&mut args, &["-hwaccel", "videotoolbox"]);
    } else if decoder.contains("qsv") {
        push_all(&mut args, &["-hwaccel", "qsv"]);
        if encoder.contains("qsv") {
            push_all(&mut args, &["-hwaccel_output_format", "qsv"]);
        }
        if let Some(device) = qsv_device {
            push_all(&mut args, &["-qsv_device", device]);
        }
    } else if decoder.contains("vaapi") {
        push_all(&mut args, &["-hwaccel", "vaapi"]);
        if encoder.contains("vaapi") {
            push_all(&mut args, &["-hwaccel_output_format", "vaapi"]);
        }
        if let Some(device) = vaapi_device {
            push_all(&mut args, &["-hwaccel_device", device]);
        }
    } else if decoder.contains("amf") {
        push_all(&mut args, &["-hwaccel", "amf"]);
        if encoder.contains("amf") {
            push_all(&mut args, &["-hwaccel_output_format", "amf"]);
        }
        if let Some(index) = amf_device_index {
            push_all(&mut args, &["-hwaccel_device", index]);
        }
    } else if decoder.contains("d3d11va") {
        push_all(&mut args, &["-hwaccel", "d3d11va"]);
        if encoder.contains("d3d11va") {
            push_all(&mut args, &["-hwaccel_output_format", "d3d11"]);
        }
    } else if decoder.contains("dxva2") {
        push_all(&mut args, &["-hwaccel", "dxva2"]);
    }
    args
}

fn parse_source_height_java(resolution: Option<&str>) -> i64 {
    let Some(res) = resolution else {
        return 1080;
    };
    if !res.contains('x') {
        return 1080;
    }
    let parts: Vec<&str> = res.split('x').collect();
    if parts.len() < 2 {
        return 1080;
    }
    parts[1].parse::<i64>().unwrap_or(1080)
}

fn track_index_spec(track: &AudioTrackRow) -> String {
    track
        .track_index
        .map(|i| i.to_string())
        .unwrap_or_else(|| "null".to_string())
}

fn build_copy_args(
    session: &HlsSession,
    variant: &VariantConfig,
    ffmpeg_path: &str,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    args.push(ffmpeg_path.to_string());
    push_all(&mut args, &["-v", "error", "-hide_banner", "-ss"]);
    args.push(format_start_arg(session.start_seconds));
    push_all(&mut args, &["-i"]);
    args.push(session.video_abs_path.to_string_lossy().to_string());
    push_all(&mut args, &["-map", "0:v:0", "-c:v", "copy"]);
    if let Some(codec) = session.video.video_codec.as_deref() {
        let lower = codec.to_lowercase();
        if lower.contains("hevc") || lower.contains("h265") {
            push_all(&mut args, &["-tag:v", "hvc1"]);
        }
    }
    if session.audio_tracks.is_empty() {
        push_all(&mut args, &["-map", "0:a?"]);
    } else if session.audio_tracks.len() == 1 {
        push_all(&mut args, &["-map"]);
        args.push(format!("0:{}", track_index_spec(&session.audio_tracks[0])));
    } else {
        push_all(&mut args, &["-map", "0:a?"]);
    }
    let copy_all_audio = session
        .audio_tracks
        .iter()
        .all(|t| is_copyable_audio_for_session(t.codec.as_deref()));
    push_all(&mut args, &["-c:a"]);
    args.push(if copy_all_audio { "copy" } else { "aac" }.to_string());
    if !copy_all_audio {
        push_all(&mut args, &["-b:a", "128k", "-ac", "2"]);
    }
    push_all(
        &mut args,
        &[
            "-f",
            "hls",
            "-hls_time",
            "6",
            "-hls_list_size",
            "0",
            "-hls_flags",
            "append_list+omit_endlist",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
        ],
    );
    args.push(format!("{}_init.mp4", variant.name));
    push_all(&mut args, &["-hls_segment_filename"]);
    args.push(format!("{}_%04d.m4s", variant.name));
    args.push(format!("{}.m3u8", variant.name));
    let copy_audio_codec = session
        .audio_tracks
        .first()
        .and_then(|t| t.codec.clone())
        .unwrap_or_else(|| "none".to_string());
    info!(
        "[HLS] session={} variant={} encoder=copy height={} hw=false audio={}({})",
        session.session_id,
        variant.name,
        variant.height,
        if copy_all_audio { "copy" } else { "aac" },
        copy_audio_codec
    );
    if copy_all_audio
        && copy_audio_codec != "none"
        && !copy_audio_codec.to_lowercase().contains("aac")
    {
        warn!(
            "[HLS] session={} master declares AAC but copies non-AAC audio {}; hls.js/MSE will reject it",
            session.session_id, copy_audio_codec
        );
    }
    info!(
        "Starting HLS copy-mode encoder for session {} variant {}: {}",
        session.session_id,
        variant.name,
        args.join(" ")
    );
    args
}

#[allow(clippy::too_many_arguments)]
async fn build_transcode_args(
    session: &Arc<HlsSession>,
    variant: &VariantConfig,
    ffmpeg_path: &str,
    use_hardware: bool,
    hw_encoder: &str,
) -> Result<(Vec<String>, Option<GpuLease>), String> {
    let mut args: Vec<String> = vec![
        ffmpeg_path.to_string(),
        "-progress".to_string(),
        "pipe:2".to_string(),
        "-nostats".to_string(),
    ];
    let mut hw_decoder: Option<String> = None;
    let mut gpu_lease: Option<GpuLease> = None;
    if use_hardware {
        hw_decoder = session
            .ffmpeg
            .get_hardware_decoder(session.video.video_codec.as_deref())
            .await;
        if hw_decoder.is_some() && hw_encoder != "libx264" {
            gpu_lease = session
                .ffmpeg
                .gpu_scheduler()
                .acquire(session.video.video_codec.as_deref(), hw_encoder)
                .await;
        }
        if let Some(decoder) = hw_decoder.as_deref() {
            info!(
                "Using hardware-accelerated decoding: {} for codec: {}",
                decoder,
                session.video.video_codec.as_deref().unwrap_or("null")
            );
            let mut nvidia_index: Option<String> = None;
            let mut qsv_device: Option<String> = None;
            let mut vaapi_device: Option<String> = None;
            let mut amf_index: Option<String> = None;
            if decoder.contains("cuvid") {
                nvidia_index = gpu_lease
                    .as_ref()
                    .and_then(|l| l.device_index())
                    .filter(|i| *i >= 0)
                    .map(|i| i.to_string());
                if nvidia_index.is_none() {
                    nvidia_index = session.ffmpeg.best_nvidia_device_index().await;
                }
            } else if decoder.contains("qsv") {
                qsv_device = gpu_lease
                    .as_ref()
                    .and_then(|l| l.device_path())
                    .map(str::to_string);
                if qsv_device.is_none() {
                    qsv_device = session.ffmpeg.best_qsv_device_path().await;
                }
            } else if decoder.contains("vaapi") {
                vaapi_device = gpu_lease
                    .as_ref()
                    .and_then(|l| l.device_path())
                    .map(str::to_string);
                if vaapi_device.is_none() {
                    vaapi_device = session.ffmpeg.best_vaapi_device_path().await;
                }
            } else if decoder.contains("amf") {
                let amf_gpu = if let Some(lease) = gpu_lease.as_ref() {
                    Some(lease.gpu.clone())
                } else {
                    session.ffmpeg.best_amf_gpu().await
                };
                amf_index = amf_gpu
                    .as_ref()
                    .and_then(|g| g.get("deviceIndex").and_then(Value::as_i64))
                    .filter(|i| *i >= 0)
                    .map(|i| i.to_string());
            }
            args.extend(hwaccel_decode_args(
                decoder,
                hw_encoder,
                nvidia_index.as_deref(),
                qsv_device.as_deref(),
                vaapi_device.as_deref(),
                amf_index.as_deref(),
            ));
        }
    }
    let hw_frames_on_device = use_hardware
        && hw_decoder.as_deref().is_some_and(|decoder| {
            (decoder.contains("cuvid") && hw_encoder.contains("nvenc"))
                || (decoder.contains("qsv") && hw_encoder.contains("qsv"))
                || (decoder.contains("vaapi") && hw_encoder.contains("vaapi"))
                || (decoder.contains("amf") && hw_encoder.contains("amf"))
                || (decoder.contains("d3d11va") && hw_encoder.contains("d3d11va"))
        });

    push_all(&mut args, &["-ss"]);
    args.push(format_start_arg(session.start_seconds));
    push_all(&mut args, &["-i"]);
    args.push(session.video_abs_path.to_string_lossy().to_string());
    match session.audio_tracks.len() {
        0 => push_all(
            &mut args,
            &["-map", "0:a?", "-c:a", "aac", "-b:a", "128k", "-ac", "2"],
        ),
        1 => {
            let track = &session.audio_tracks[0];
            push_all(&mut args, &["-map"]);
            args.push(format!("0:{}", track_index_spec(track)));
            push_all(&mut args, &["-c:a"]);
            if is_copyable_audio_for_session(track.codec.as_deref()) {
                args.push("copy".to_string());
            } else {
                push_all(&mut args, &["aac", "-b:a", "128k", "-ac", "2"]);
            }
        }
        _ => push_all(&mut args, &["-an"]),
    }
    if session.audio_tracks.len() > 1 {
        spawn_audio_streams(session).await;
    }
    spawn_subtitle_streams(session).await;
    push_all(&mut args, &["-map", "0:v:0", "-c:v"]);

    let hw_encoder_needs_device_frames = hw_encoder.contains("vaapi") || hw_encoder.contains("qsv");
    let hw_pipeline_viable =
        hw_encoder != "libx264" && (!hw_encoder_needs_device_frames || hw_decoder.is_some());
    if use_hardware && hw_encoder_needs_device_frames && hw_decoder.is_none() {
        info!(
            "Skipping HW encoder {} for session {}: SW decode cannot feed {} without hwupload, using software encoding directly",
            hw_encoder, session.session_id, hw_encoder
        );
    }
    if use_hardware && hw_pipeline_viable {
        info!("Using hardware encoder for HLS: {}", hw_encoder);
        args.push(hw_encoder.to_string());
        args.extend(hardware_encoder_quality_args(hw_encoder));
        if hw_encoder == "libx264" {
            push_all(&mut args, &["-pix_fmt", "yuv420p"]);
        } else if hw_encoder.contains("h264") {
            let mut added_gpu_fmt_filter = false;
            if hw_frames_on_device
                && build_scale_filter(
                    hw_decoder.as_deref(),
                    Some(hw_encoder),
                    variant.height,
                    session.video.resolution.as_deref(),
                )
                .is_none()
            {
                if let Some(fmt_filter) = build_format_filter(
                    hw_decoder.as_deref(),
                    Some(hw_encoder),
                    session.video.resolution.as_deref(),
                ) {
                    push_all(&mut args, &["-vf"]);
                    args.push(fmt_filter);
                    added_gpu_fmt_filter = true;
                } else {
                    push_all(&mut args, &["-vf", "hwdownload"]);
                    added_gpu_fmt_filter = true;
                }
            }
            if should_write_software_pix_fmt(added_gpu_fmt_filter, hw_frames_on_device) {
                push_all(&mut args, &["-pix_fmt", "nv12"]);
            }
        }
    } else {
        push_all(
            &mut args,
            &[
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "23",
                "-pix_fmt",
                "yuv420p",
            ],
        );
    }

    if variant.height > 0 {
        let source_h = parse_source_height_java(session.video.resolution.as_deref());
        let want_scale = variant.height < source_h;
        if should_use_vendor_format_filter(want_scale, hw_frames_on_device) {
            let filter_height = if want_scale { variant.height } else { source_h };
            if let Some(scale_filter) = build_scale_filter(
                hw_decoder.as_deref(),
                Some(hw_encoder),
                filter_height,
                session.video.resolution.as_deref(),
            ) {
                push_all(&mut args, &["-vf"]);
                args.push(scale_filter);
            }
        }
    }
    push_all(&mut args, &["-force_key_frames", "expr:gte(t,n_forced*6)"]);
    args.extend(forced_idr_args(if use_hardware && hw_pipeline_viable {
        Some(hw_encoder)
    } else {
        Some("libx264")
    }));
    push_all(
        &mut args,
        &[
            "-f",
            "hls",
            "-hls_time",
            "6",
            "-hls_list_size",
            "0",
            "-hls_flags",
            "append_list+omit_endlist+split_by_time",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
        ],
    );
    args.push(format!("{}_init.mp4", variant.name));
    push_all(&mut args, &["-hls_segment_filename"]);
    args.push(format!("{}_%04d.m4s", variant.name));
    args.push(format!("{}.m3u8", variant.name));

    let hls_encoder = if use_hardware && hw_encoder != "libx264" {
        hw_encoder
    } else {
        "libx264"
    };
    let audio_codec: Option<String> = if session.audio_tracks.is_empty() {
        Some("none".to_string())
    } else {
        session.audio_tracks[0].codec.clone()
    };
    let audio_mode = if audio_codec
        .as_deref()
        .is_some_and(|c| c.to_lowercase().contains("aac"))
    {
        "copy"
    } else {
        "aac"
    };
    info!(
        "[HLS] session={} variant={} encoder={} height={} hw={} audio={}({})",
        session.session_id,
        variant.name,
        hls_encoder,
        variant.height,
        use_hardware,
        audio_mode,
        audio_codec.as_deref().unwrap_or("null")
    );
    if audio_mode == "copy"
        && audio_codec
            .as_deref()
            .is_some_and(|c| !c.to_lowercase().contains("aac"))
    {
        warn!(
            "[HLS] session={} master declares AAC but copies non-AAC audio {}; hls.js/MSE will reject it",
            session.session_id,
            audio_codec.as_deref().unwrap_or("")
        );
    }

    let hw_used = use_hardware && hw_pipeline_viable;
    let hdr = HdrToneMapService::with_discovery(session.ffmpeg.clone());
    let source_path = session.video_abs_path.to_string_lossy().to_string();
    let args = hdr
        .tone_map_if_needed(
            args,
            &source_path,
            if hw_used { hw_decoder.as_deref() } else { None },
            if hw_used { hw_encoder } else { "libx264" },
            session.video.resolution.as_deref(),
            variant.height as i32,
            true,
        )
        .await;
    info!(
        "Starting HLS encoder for session {} variant {}: {}",
        session.session_id,
        variant.name,
        args.join(" ")
    );
    Ok((args, gpu_lease))
}

fn build_audio_stream_args(
    session: &HlsSession,
    track: &AudioTrackRow,
    ffmpeg_path: &str,
) -> Vec<String> {
    let idx = track_index_spec(track);
    let audio_name = format!("audio_{idx}");
    let mut args: Vec<String> = Vec::new();
    args.push(ffmpeg_path.to_string());
    push_all(&mut args, &["-ss"]);
    args.push(format_start_arg(session.start_seconds));
    push_all(&mut args, &["-i"]);
    args.push(session.video_abs_path.to_string_lossy().to_string());
    push_all(&mut args, &["-map"]);
    args.push(format!("0:{idx}"));
    push_all(&mut args, &["-c:a"]);
    if is_copyable_audio_for_session(track.codec.as_deref()) {
        args.push("copy".to_string());
    } else {
        push_all(&mut args, &["aac", "-b:a", "128k", "-ac", "2"]);
    }
    push_all(
        &mut args,
        &[
            "-f",
            "hls",
            "-hls_time",
            "4",
            "-hls_list_size",
            "0",
            "-hls_flags",
            "append_list+omit_endlist+split_by_time",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
        ],
    );
    args.push(format!("{audio_name}_init.mp4"));
    push_all(&mut args, &["-hls_segment_filename"]);
    args.push(format!("{audio_name}_%04d.m4s"));
    args.push(format!("{audio_name}.m3u8"));
    args
}

fn build_subtitle_stream_args(
    session: &HlsSession,
    track: &SubtitleTrackRow,
    sub_name: &str,
    source_override: Option<(&str, &str)>,
    ffmpeg_path: &str,
) -> Option<Vec<String>> {
    let (input_path, map_spec) = if let Some((input, map)) = source_override {
        (input.to_string(), map.to_string())
    } else if let Some(idx) = track.track_index {
        (
            session.video_abs_path.to_string_lossy().to_string(),
            format!("0:{idx}"),
        )
    } else {
        let full = track
            .full_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())?;
        (
            resolve_file(session, full).to_string_lossy().to_string(),
            "0:0".to_string(),
        )
    };
    let mut args: Vec<String> = Vec::new();
    args.push(ffmpeg_path.to_string());
    push_all(&mut args, &["-ss"]);
    args.push(format_start_arg(session.start_seconds));
    push_all(&mut args, &["-i"]);
    args.push(input_path);
    push_all(&mut args, &["-map"]);
    args.push(map_spec);
    push_all(
        &mut args,
        &[
            "-c:s",
            "webvtt",
            "-f",
            "segment",
            "-segment_time",
            "4",
            "-segment_list_size",
            "0",
            "-segment_list_type",
            "m3u8",
            "-segment_format",
            "webvtt",
            "-segment_list",
        ],
    );
    args.push(format!("{sub_name}.m3u8"));
    args.push(format!("{sub_name}_%04d.vtt"));
    Some(args)
}

// ---------------------------------------------------------------- encoder processes

struct StartedProcess {
    child: Child,
    lease: Option<GpuLease>,
}

struct ChildOutcome {
    exit_code: Option<i32>,
    output: String,
    cancelled: bool,
}

#[derive(Clone)]
enum AuxKind {
    Audio { track_label: String },
    Subtitle { track_label: String },
}

fn is_hardware_error(output: &str) -> bool {
    if output.is_empty() {
        return false;
    }
    let lower = output.to_lowercase();
    lower.contains("nvenc")
        || lower.contains("amf")
        || lower.contains("qsv")
        || lower.contains("vaapi")
        || lower.contains("videotoolbox")
        || lower.contains("cuvid")
        || lower.contains("cuda")
        || lower.contains("gpu")
        || lower.contains("driver")
        || lower.contains("hardware acceleration failed")
}

fn is_real_time_fatal_error(line: &str) -> bool {
    let lower = line.to_lowercase();
    lower.contains("no capable devices found")
        || lower.contains("failed (exit=-542398533)")
        || lower.contains("mfxstatus")
        || lower.contains("cannot open mfx")
        || lower.contains("hwaccel failed")
        || lower.contains("device failed")
}

/// `TranscodingService.progressKey` (FFmpeg `-progress` keys parsed by HLS).
fn parse_hls_progress_line(line: &str) -> Option<(&'static str, &str)> {
    const KEYS: &[&str] = &[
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
    for key in KEYS {
        if let Some(rest) = line.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            return Some((key, rest.trim()));
        }
    }
    None
}

async fn sleep_cancel(cancel: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

async fn start_variant_encoder(session: &Arc<HlsSession>, variant: &VariantConfig) {
    let cancel = CancellationToken::new();
    let session_cl = session.clone();
    let variant_cl = variant.clone();
    let name = variant.name.clone();
    let name_cl = name.clone();
    let cancel_cl = cancel.clone();
    let task = tokio::spawn(async move {
        run_variant_supervisor(session_cl.clone(), variant_cl, cancel_cl).await;
        session_cl.remove_encoder(&name_cl).await;
    });
    session
        .register_encoder(&name, EncoderHandle { cancel, task })
        .await;
}

async fn run_variant_supervisor(
    session: Arc<HlsSession>,
    variant: VariantConfig,
    cancel: CancellationToken,
) {
    if !variant.use_hardware {
        if let Err(e) = launch_and_monitor_sw(&session, &variant, false, &cancel).await {
            error!(
                "Failed to start SW encoder for session {} variant {}: {}",
                session.session_id, variant.name, e
            );
        }
        return;
    }
    let name = variant.name.clone();
    loop {
        if session.stopped.load(Ordering::SeqCst) || cancel.is_cancelled() {
            return;
        }
        info!(
            "Starting HW encoder for session {} variant {}",
            session.session_id, name
        );
        clean_variant_files(&session.session_dir, &name).await;
        match start_encoder_process(&session, &variant, true).await {
            Err(e) => {
                error!("Failed to start HW encoder for {}: {}", name, e);
                if session.stopped.load(Ordering::SeqCst) || cancel.is_cancelled() {
                    return;
                }
                session.set_last_restart_time(&name, now_ms());
                if !sleep_cancel(&cancel, Duration::from_secs(10)).await {
                    return;
                }
                continue;
            }
            Ok(started) => {
                session.mark_process_started(&name);
                let outcome = monitor_hw_child(&session, started.child, &name, &cancel).await;
                if let Some(lease) = started.lease.as_ref() {
                    session.ffmpeg.gpu_scheduler().release(lease);
                }
                session.mark_process_finished(&name);
                session.set_last_restart_time(&name, now_ms());
                if outcome.cancelled
                    || session.stopped.load(Ordering::SeqCst)
                    || cancel.is_cancelled()
                {
                    return;
                }
                let exit_code = outcome.exit_code.unwrap_or(-1);
                if exit_code == 0 {
                    info!(
                        "HLS encoder {} for session {} finished normally, stream complete",
                        name, session.session_id
                    );
                    finalize_playlist(&session, &name).await;
                    return;
                }
                let attempt = session.get_restart_count(&name).saturating_add(1);
                session.increment_restart_count(&name);
                if attempt >= HW_ENCODER_MAX_RETRIES {
                    warn!(
                        "HW encoder {} exited (code {}), {} consecutive failures, falling back to software",
                        name, exit_code, attempt
                    );
                    warn!(
                        "Falling back to software encoder for session {} variant {}",
                        session.session_id, name
                    );
                    clean_variant_files(&session.session_dir, &name).await;
                    match launch_and_monitor_sw(&session, &variant, false, &cancel).await {
                        Ok(()) => return,
                        Err(e) => {
                            session.set_state(jmedia_core::hls::SessionState::Failed);
                            error!(
                                "Failed to start software encoder for session {} variant {}: {}",
                                session.session_id, name, e
                            );
                            return;
                        }
                    }
                }
                warn!(
                    "HW encoder {} exited (code {}), will retry in 10s (attempt {}/{})",
                    name, exit_code, attempt, HW_ENCODER_MAX_RETRIES
                );
                if session.stopped.load(Ordering::SeqCst) {
                    return;
                }
                session.set_last_restart_time(&name, now_ms());
                if !sleep_cancel(&cancel, Duration::from_secs(10)).await {
                    return;
                }
            }
        }
    }
}

async fn launch_and_monitor_sw(
    session: &Arc<HlsSession>,
    variant: &VariantConfig,
    start_use_hardware: bool,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let name = variant.name.clone();
    let mut current_use_hardware = start_use_hardware;
    let started = start_encoder_process(session, variant, current_use_hardware).await?;
    session.mark_process_started(&name);
    info!(
        "Started HLS encoder for session {} variant {} ({}acceleration)",
        session.session_id,
        name,
        if current_use_hardware {
            "HW "
        } else {
            "software "
        }
    );
    let mut child = started.child;
    let mut lease = started.lease;
    loop {
        let outcome = monitor_sw_child(session, child, &name, cancel).await;
        if let Some(lease_ref) = lease.as_ref() {
            session.ffmpeg.gpu_scheduler().release(lease_ref);
        }
        session.mark_process_finished(&name);
        if outcome.cancelled || session.stopped.load(Ordering::SeqCst) || cancel.is_cancelled() {
            if session.stopped.load(Ordering::SeqCst) {
                debug!(
                    "HLS session {} stopped, not retrying encoder {}",
                    session.session_id, name
                );
            }
            return Ok(());
        }
        let exit_code = outcome.exit_code.unwrap_or(-1);
        if exit_code == 0 {
            info!(
                "HLS encoder {} for session {} finished normally, stream complete",
                name, session.session_id
            );
            finalize_playlist(session, &name).await;
            return Ok(());
        }
        let attempt = session.get_restart_count(&name);
        let backoff_ms = (5000i64 * (1i64 << attempt.min(5))).min(60_000) as u64;
        warn!(
            "HLS encoder {} died (exit {}, retry {}/∞), restarting in {}ms",
            name,
            exit_code,
            attempt + 1,
            backoff_ms
        );
        session.set_last_restart_time(&name, now_ms());
        if !sleep_cancel(cancel, Duration::from_millis(backoff_ms)).await {
            return Ok(());
        }
        if current_use_hardware && is_hardware_error(&outcome.output) {
            warn!(
                "HLS encoder {} failed with hardware error, switching to software",
                name
            );
            current_use_hardware = false;
        }
        clean_variant_files(&session.session_dir, &name).await;
        match start_encoder_process(session, variant, current_use_hardware).await {
            Ok(next) => {
                session.mark_process_started(&name);
                session.increment_restart_count(&name);
                info!(
                    "Restarted HLS encoder {} ({})",
                    name,
                    if current_use_hardware { "HW" } else { "SW" }
                );
                child = next.child;
                lease = next.lease;
            }
            Err(e) => {
                error!("Failed to restart HLS encoder {}: {}", name, e);
                return Ok(());
            }
        }
    }
}

async fn start_encoder_process(
    session: &Arc<HlsSession>,
    variant: &VariantConfig,
    use_hardware: bool,
) -> Result<StartedProcess, String> {
    let Some(ffmpeg_path) = session.ffmpeg.find_ffmpeg_executable().await else {
        return Err("FFmpeg executable not found".to_string());
    };
    let mut hw_encoder = "libx264".to_string();
    if use_hardware {
        let family = if variant.output_codec == "hevc" {
            "hevc"
        } else {
            "h264"
        };
        if let Some(detected) = session.ffmpeg.detect_hardware_encoder(Some(family)).await {
            hw_encoder = detected;
        } else if family == "hevc" {
            warn!(
                "No hardware HEVC encoder for HLS variant {} — software HEVC is never used for live encoding",
                variant.name
            );
        }
    }
    if is_eligible_for_copy_mode(session, variant) {
        let args = build_copy_args(session, variant, &ffmpeg_path);
        spawn_subtitle_streams(session).await;
        let child = spawn_ffmpeg_child(session, &args)?;
        return Ok(StartedProcess { child, lease: None });
    }
    let (args, lease) =
        build_transcode_args(session, variant, &ffmpeg_path, use_hardware, &hw_encoder).await?;
    match spawn_ffmpeg_child(session, &args) {
        Ok(child) => Ok(StartedProcess { child, lease }),
        Err(e) => {
            if let Some(lease_ref) = lease.as_ref() {
                session.ffmpeg.gpu_scheduler().release(lease_ref);
            }
            Err(e)
        }
    }
}

fn spawn_ffmpeg_child(session: &HlsSession, args: &[String]) -> Result<Child, String> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .current_dir(&session.session_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.spawn().map_err(|e| e.to_string())
}

async fn kill_child(child: &mut Child) {
    if let Err(e) = child.start_kill() {
        debug!("Failed to kill HLS encoder process: {}", e);
    }
    match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => debug!("Failed waiting for killed HLS encoder process: {}", e),
        Err(_) => debug!("Timed out waiting for killed HLS encoder process"),
    }
}

async fn monitor_hw_child(
    _session: &Arc<HlsSession>,
    mut child: Child,
    name: &str,
    cancel: &CancellationToken,
) -> ChildOutcome {
    let output = String::new();
    let stderr = child.stderr.take();
    let mut lines = stderr.map(|s| BufReader::new(s).lines());
    if let Some(reader) = lines.as_mut() {
        loop {
            let next = reader.next_line();
            tokio::select! {
                _ = cancel.cancelled() => {
                    kill_child(&mut child).await;
                    return ChildOutcome { exit_code: None, output, cancelled: true };
                }
                line = next => {
                    match line {
                        Ok(Some(text)) => {
                            debug!("[ffmpeg {}] {}", name, text);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!("Error reading ffmpeg output for {}: {}", name, e);
                            break;
                        }
                    }
                }
            }
        }
    }
    if cancel.is_cancelled() {
        kill_child(&mut child).await;
        return ChildOutcome {
            exit_code: None,
            output,
            cancelled: true,
        };
    }
    let exit_code = tokio::select! {
        _ = cancel.cancelled() => {
            kill_child(&mut child).await;
            return ChildOutcome { exit_code: None, output, cancelled: true };
        }
        status = child.wait() => {
            match status {
                Ok(s) => s.code(),
                Err(e) => {
                    warn!("Failed waiting for encoder process {}: {}", name, e);
                    None
                }
            }
        }
    };
    ChildOutcome {
        exit_code,
        output,
        cancelled: false,
    }
}

async fn monitor_sw_child(
    session: &Arc<HlsSession>,
    mut child: Child,
    name: &str,
    cancel: &CancellationToken,
) -> ChildOutcome {
    let mut output = String::new();
    let stderr = child.stderr.take();
    let mut lines = stderr.map(|s| BufReader::new(s).lines());
    if let Some(reader) = lines.as_mut() {
        loop {
            let next = reader.next_line();
            tokio::select! {
                _ = cancel.cancelled() => {
                    kill_child(&mut child).await;
                    return ChildOutcome { exit_code: None, output, cancelled: true };
                }
                line = next => {
                    match line {
                        Ok(Some(text)) => {
                            if let Some((key, value)) = parse_hls_progress_line(&text) {
                                session.set_progress(name, key, value);
                                continue;
                            }
                            output.push_str(&text);
                            output.push('\n');
                            debug!("[ffmpeg {}] {}", name, text);
                            if is_real_time_fatal_error(&text) {
                                output.push_str("[Fatal HW error] ");
                                output.push_str(text.trim());
                                output.push('\n');
                                warn!("Fatal encoder error detected for {}: {}", name, text.trim());
                                if let Err(e) = child.start_kill() { debug!("Failed to kill HLS encoder process: {}", e); }
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!("Error monitoring HLS encoder {}: {}", name, e);
                            return ChildOutcome { exit_code: None, output, cancelled: true };
                        }
                    }
                }
            }
        }
    }
    if cancel.is_cancelled() {
        kill_child(&mut child).await;
        return ChildOutcome {
            exit_code: None,
            output,
            cancelled: true,
        };
    }
    let exit_code = tokio::select! {
        _ = cancel.cancelled() => {
            kill_child(&mut child).await;
            return ChildOutcome { exit_code: None, output, cancelled: true };
        }
        status = child.wait() => {
            match status {
                Ok(s) => s.code(),
                Err(e) => {
                    warn!("Error waiting for HLS encoder {}: {}", name, e);
                    None
                }
            }
        }
    };
    ChildOutcome {
        exit_code,
        output,
        cancelled: false,
    }
}

async fn spawn_audio_streams(session: &Arc<HlsSession>) {
    for track in &session.audio_tracks {
        let label = track_index_spec(track);
        let audio_name = format!("audio_{label}");
        let Some(ffmpeg_path) = session.ffmpeg.find_ffmpeg_executable().await else {
            error!(
                "Failed to start audio stream for track {}: FFmpeg executable not found",
                label
            );
            continue;
        };
        let args = build_audio_stream_args(session, track, &ffmpeg_path);
        if spawn_aux_encoder(
            session,
            audio_name.clone(),
            args,
            AuxKind::Audio {
                track_label: label.clone(),
            },
        )
        .await
        {
            {
                let mut names = session
                    .audio_playlist_names
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                names.push(audio_name.clone());
            }
            info!(
                "Started audio stream {} for session {}",
                audio_name, session.session_id
            );
        }
    }
}

async fn spawn_subtitle_streams(session: &Arc<HlsSession>) {
    let servable: Vec<SubtitleTrackRow> = servable_subtitle_tracks(session)
        .into_iter()
        .cloned()
        .collect();
    if servable.is_empty() {
        return;
    }
    for (index, track) in servable.iter().enumerate() {
        let sub_name = format!("sub_{index}");
        let track_label = track
            .track_index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "null".to_string());
        let mut source_override: Option<(String, String)> = None;
        if is_pgs_track(track) {
            // PGS bitmap tracks cannot be converted to WebVTT by ffmpeg directly:
            // resolve the OCR'd WebVTT (PgsOcrService, cached per track) and
            // segment that file instead.
            let pgs_input = crate::pgs_ocr::PgsTrackInput {
                id: Some(track.id),
                track_index: track.track_index,
                full_path: track.full_path.clone(),
                video_path: Some(session.video_abs_path.to_string_lossy().to_string()),
                video_library_path: session.library_path.clone(),
            };
            let ffmpeg = match crate::pgs_ocr::env_override("JMEDIA_FFMPEG_PATH") {
                Some(path) => Some(path),
                None => crate::pgs_ocr::resolve_ffmpeg_executable().await,
            };
            match crate::pgs_ocr::get_or_create_web_vtt(&pgs_input, ffmpeg.as_deref()).await {
                Ok(vtt) => {
                    let vtt_source = session.session_dir.join(format!("pgs_src_{sub_name}.vtt"));
                    if let Err(e) = tokio::fs::write(&vtt_source, vtt.as_bytes()).await {
                        error!(
                            "PGS OCR failed for track {} in session {}: {}",
                            track_label, session.session_id, e
                        );
                        continue;
                    }
                    source_override =
                        Some((vtt_source.to_string_lossy().to_string(), "0:0".to_string()));
                }
                Err(e) => {
                    error!(
                        "PGS OCR failed for track {} in session {}: {}",
                        track_label, session.session_id, e
                    );
                    continue;
                }
            }
        }
        let Some(ffmpeg_path) = session.ffmpeg.find_ffmpeg_executable().await else {
            error!(
                "Failed to start subtitle stream for session {}: FFmpeg executable not found",
                session.session_id
            );
            continue;
        };
        let override_ref = source_override
            .as_ref()
            .map(|(input, map)| (input.as_str(), map.as_str()));
        let Some(args) =
            build_subtitle_stream_args(session, track, &sub_name, override_ref, &ffmpeg_path)
        else {
            warn!(
                "Subtitle track {} has no usable input path; skipping rendition {}",
                track.id, sub_name
            );
            continue;
        };
        if spawn_aux_encoder(
            session,
            sub_name.clone(),
            args,
            AuxKind::Subtitle {
                track_label: track_label.clone(),
            },
        )
        .await
        {
            info!(
                "Started subtitle stream {} for session {}",
                sub_name, session.session_id
            );
        }
    }
}

async fn spawn_aux_encoder(
    session: &Arc<HlsSession>,
    name: String,
    args: Vec<String>,
    kind: AuxKind,
) -> bool {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .current_dir(&session.session_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            match &kind {
                AuxKind::Audio { track_label } => {
                    error!(
                        "Failed to start audio stream for track {}: {}",
                        track_label, e
                    );
                }
                AuxKind::Subtitle { .. } => {
                    error!(
                        "Failed to start subtitle stream for session {}: {}",
                        session.session_id, e
                    );
                }
            }
            return false;
        }
    };
    let cancel = CancellationToken::new();
    let session_cl = session.clone();
    let name_cl = name.clone();
    let cancel_cl = cancel.clone();
    let kind_cl = kind.clone();
    let task = tokio::spawn(async move {
        let status = drive_aux_child(child, &name_cl, &cancel_cl).await;
        if !cancel_cl.is_cancelled()
            && let Some(status) = status
            && !status.success()
        {
            let code = status.code().unwrap_or(-1);
            match kind_cl {
                AuxKind::Audio { track_label } => {
                    warn!(
                        "Audio encoder for track {} exited with code {}",
                        track_label, code
                    );
                }
                AuxKind::Subtitle { track_label } => {
                    warn!(
                        "Subtitle encoder for track {} exited with code {}",
                        track_label, code
                    );
                }
            }
        }
        session_cl.mark_process_finished(&name_cl);
        session_cl.remove_encoder(&name_cl).await;
    });
    session
        .register_encoder(&name, EncoderHandle { cancel, task })
        .await;
    session.mark_process_started(&name);
    true
}

async fn drive_aux_child(
    mut child: Child,
    name: &str,
    cancel: &CancellationToken,
) -> Option<std::process::ExitStatus> {
    let stderr = child.stderr.take();
    let mut lines = stderr.map(|s| BufReader::new(s).lines());
    if let Some(reader) = lines.as_mut() {
        loop {
            let next = reader.next_line();
            tokio::select! {
                _ = cancel.cancelled() => {
                    kill_child(&mut child).await;
                    return None;
                }
                line = next => {
                    match line {
                        Ok(Some(text)) => {
                            debug!("[ffmpeg {}] {}", name, text);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!("Error reading ffmpeg output: {}", e);
                            break;
                        }
                    }
                }
            }
        }
    }
    tokio::select! {
        _ = cancel.cancelled() => {
            kill_child(&mut child).await;
            None
        }
        status = child.wait() => {
            match status {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!("Failed waiting for encoder process: {}", e);
                    None
                }
            }
        }
    }
}

async fn finalize_playlist(session: &HlsSession, variant_name: &str) {
    session.completed_normally.store(true, Ordering::SeqCst);
    let playlist = session.session_dir.join(format!("{variant_name}.m3u8"));
    match tokio::fs::read_to_string(&playlist).await {
        Ok(content) => {
            if !content.contains("#EXT-X-ENDLIST") {
                match tokio::fs::write(&playlist, format!("{content}#EXT-X-ENDLIST\n")).await {
                    Ok(()) => info!(
                        "Finalized HLS playlist for session {} variant {} (#EXT-X-ENDLIST added)",
                        session.session_id, variant_name
                    ),
                    Err(e) => warn!(
                        "Failed to finalize playlist for session {} variant {}: {}",
                        session.session_id, variant_name, e
                    ),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn!(
                "Failed to finalize playlist for session {} variant {}: {}",
                session.session_id, variant_name, e
            );
        }
    }
    // A clean EOF means the Xtream stream finished; endSession is idempotent.
    end_xtream_linked_session(session, "completed").await;
}

async fn clean_variant_files(dir: &Path, variant_name: &str) {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) => {
            warn!("Failed to clean segment files for {}: {}", variant_name, e);
            return;
        }
    };
    let prefix = format!("{variant_name}_");
    loop {
        match rd.next_entry().await {
            Ok(Some(entry)) => {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_segment =
                    name.starts_with(&prefix) && (name.ends_with(".m4s") || name.ends_with(".ts"));
                let is_known = name == format!("{variant_name}_init.mp4")
                    || name == format!("{variant_name}.m3u8");
                if (is_segment || is_known)
                    && let Err(e) = tokio::fs::remove_file(entry.path()).await
                {
                    warn!("Failed to clean encoder file {}: {}", name, e);
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("Failed to clean segment files for {}: {}", variant_name, e);
                break;
            }
        }
    }
}

async fn cleanup_session_directory(dir: &Path) {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "Failed to clean old segment files for session {}: {}",
                    dir.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    e
                );
            }
            return;
        }
    };
    loop {
        match rd.next_entry().await {
            Ok(Some(entry)) => {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_segment_file = name.ends_with(".ts")
                    || name.ends_with(".m4s")
                    || name.ends_with(".m3u8")
                    || name.ends_with(".mp4")
                    || name.ends_with(".vtt");
                if is_segment_file && let Err(e) = tokio::fs::remove_file(entry.path()).await {
                    warn!(
                        "Failed to clean old segment files for session {}: {}",
                        dir.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        e
                    );
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!(
                    "Failed to clean old segment files for session {}: {}",
                    dir.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    e
                );
                break;
            }
        }
    }
}

async fn end_xtream_linked_session(session: &HlsSession, reason: &str) {
    let Some(xtream_session_id) = session.xtream_session_id.as_deref() else {
        return;
    };
    let Some(pool) = session.xtream_db.as_ref() else {
        return;
    };
    match crate::xtream_session::find_by_session_id(pool, xtream_session_id).await {
        Some(row) => {
            crate::xtream_session::end_session(pool, &row, reason, false).await;
        }
        None => {
            debug!(
                "No Xtream session record for deviceToken xtream:{}",
                xtream_session_id
            );
        }
    }
}

// ---------------------------------------------------------------- playlists

fn build_master_playlist(session: &HlsSession, source: Option<&SourceVideoInfo>) -> String {
    let mut out = String::new();
    out.push_str("#EXTM3U\n");
    out.push_str("#EXT-X-VERSION:7\n");
    out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    let master_variant_height = session.variants.first().map(|v| v.height).unwrap_or(0);
    let fps =
        source
            .map(|s| s.fps)
            .filter(|f| *f > 0.0)
            .unwrap_or(if session.video.frame_rate > 0 {
                session.video.frame_rate as f64
            } else {
                30.0
            });
    let codecs = derive_codecs_string(
        session.video.video_codec.as_deref(),
        session.video.audio_codec.as_deref(),
        session.video.video_profile.as_deref(),
        session.video.resolution.as_deref(),
        fps,
        &session.output_codec,
        master_variant_height,
        source,
    );
    if !session.master_codecs_logged.swap(true, Ordering::SeqCst) {
        info!(
            "HLS master {} declares CODECS=\"{}\" (outputCodec={}, variantHeight={}, sourceProfile={:?}, sourceLevel={:?}, ua={:?})",
            session.session_id,
            codecs,
            session.output_codec,
            master_variant_height,
            source.and_then(|s| s.profile.clone()),
            source.and_then(|s| s.level),
            session.user_agent
        );
    }
    let frame_rate = format_frame_rate(fps);
    let servable_subs = servable_subtitle_tracks(session);
    let subs_attr = if servable_subs.is_empty() {
        ""
    } else {
        ",SUBTITLES=\"subs\""
    };
    let preferred_index = session.preferred_audio_track_index.load(Ordering::SeqCst);

    if session.audio_tracks.len() > 1 {
        for track in &session.audio_tracks {
            let idx = track.track_index.unwrap_or(0);
            let audio_name = format!("audio_{idx}");
            let preferred = preferred_index >= 0 && preferred_index == idx;
            let is_default = preferred || track.is_default;
            let display_name = track
                .display_name
                .clone()
                .or_else(|| track.language_name.clone())
                .unwrap_or_else(|| format!("Track {}", idx + 1));
            let language = track
                .language_code
                .clone()
                .unwrap_or_else(|| "und".to_string());
            if preferred {
                info!(
                    "Marking preferred audio track {} (index {}) as DEFAULT in master playlist for session {}",
                    display_name, idx, session.session_id
                );
            }
            out.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"{}\",LANGUAGE=\"{}\",AUTOSELECT={},DEFAULT={},URI=\"/api/hls/playlist/{}/{}.m3u8\"\n",
                display_name,
                language,
                if is_default { "YES" } else { "NO" },
                if is_default { "YES" } else { "NO" },
                session.session_id,
                audio_name
            ));
        }
    }

    if !servable_subs.is_empty() {
        for (index, track) in servable_subs.iter().enumerate() {
            let sub_name = format!("sub_{index}");
            let lang = normalize_language_code_iso1(track.language_code.as_deref());
            let raw_name = track
                .display_name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .or_else(|| track.language_name.clone().filter(|n| !n.trim().is_empty()))
                .unwrap_or_else(|| format!("Subtitle {}", index + 1));
            let name = raw_name.replace('"', "'");
            out.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{}\",LANGUAGE=\"{}\",AUTOSELECT={},DEFAULT={},FORCED={},URI=\"/api/hls/playlist/{}/{}.m3u8\"\n",
                name,
                lang,
                if track.is_default { "YES" } else { "NO" },
                if track.is_default { "YES" } else { "NO" },
                if track.is_forced { "YES" } else { "NO" },
                session.session_id,
                sub_name
            ));
        }
    }

    if session.variants.is_empty() {
        let resolution = match (source.and_then(|s| s.width), source.and_then(|s| s.height)) {
            (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w}x{h}"),
            _ => session
                .video
                .resolution
                .clone()
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| "1280x720".to_string()),
        };
        if session.audio_tracks.len() > 1 {
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION={resolution},CODECS=\"{codecs}\",AUDIO=\"audio\"{subs_attr},FRAME-RATE={frame_rate}\n"
            ));
        } else {
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION={resolution},CODECS=\"{codecs}\"{subs_attr},FRAME-RATE={frame_rate}\n"
            ));
        }
        out.push_str(&format!(
            "/api/hls/playlist/{}/{VIDEO_VARIANT}.m3u8\n",
            session.session_id
        ));
    } else {
        let (mut w, mut h) = (1920i64, 1080i64);
        match (source.and_then(|s| s.width), source.and_then(|s| s.height)) {
            (Some(sw), Some(sh)) if sw > 0 && sh > 0 => {
                w = sw as i64;
                h = sh as i64;
            }
            _ => {
                if let Some(res) = session.video.resolution.as_deref()
                    && let Some((rw, rh)) = res.split_once('x')
                {
                    match (rw.trim().parse::<i64>(), rh.trim().parse::<i64>()) {
                        (Ok(rw), Ok(rh)) => {
                            w = rw;
                            h = rh;
                        }
                        _ => debug!(
                            "Could not parse resolution '{}' for master playlist; using {}x{}",
                            res, w, h
                        ),
                    }
                }
            }
        }
        let aspect = w as f64 / h.max(1) as f64;
        for v in &session.variants {
            let mut v_w = (v.height as f64 * aspect).round() as i64;
            if v_w % 2 != 0 {
                v_w -= 1;
            }
            let mut v_h = v.height;
            if v_h % 2 != 0 {
                v_h -= 1;
            }
            let audio_attr = if session.audio_tracks.len() > 1 {
                ",AUDIO=\"audio\""
            } else {
                ""
            };
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={}x{},CODECS=\"{}\"{}{},FRAME-RATE={}\n",
                v.bandwidth, v_w, v_h, codecs, audio_attr, subs_attr, frame_rate
            ));
            out.push_str(&format!(
                "/api/hls/playlist/{}/{}.m3u8\n",
                session.session_id, v.name
            ));
        }
    }
    out
}

async fn build_partial_playlist(
    session: &HlsSession,
    variant_name: &str,
    already_listed: &HashSet<String>,
) -> String {
    let mut out = String::new();
    let segment_ext = if variant_name.starts_with("sub_") {
        ".vtt"
    } else {
        ".m4s"
    };
    let prefix = format!("{variant_name}_");
    let mut segments: Vec<String> = Vec::new();
    match tokio::fs::read_dir(&session.session_dir).await {
        Ok(mut rd) => loop {
            match rd.next_entry().await {
                Ok(Some(entry)) => {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with(&prefix) && name.ends_with(segment_ext) {
                        segments.push(name);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    debug!(
                        "No segments found for {} in {}: {}",
                        variant_name,
                        session.session_dir.display(),
                        e
                    );
                    break;
                }
            }
        },
        Err(e) => {
            debug!(
                "No segments found for {} in {}: {}",
                variant_name,
                session.session_dir.display(),
                e
            );
        }
    }
    segments.sort();
    if segments.is_empty() {
        debug!(
            "No segments found for {} in {}",
            variant_name,
            session.session_dir.display()
        );
        if already_listed.is_empty() {
            out.push_str("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n");
        }
        return out;
    }

    let playlist_path = session.session_dir.join(format!("{variant_name}.m3u8"));
    let durations = match tokio::fs::read_to_string(&playlist_path).await {
        Ok(content) => parse_segment_durations(&content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
        Err(e) => {
            warn!(
                "Failed to parse segment durations from {}: {}",
                playlist_path.display(),
                e
            );
            HashMap::new()
        }
    };
    let target_duration = durations
        .values()
        .copied()
        .fold(None::<f64>, |acc, d| Some(acc.map_or(d, |a| a.max(d))))
        .unwrap_or(6.0);

    if already_listed.is_empty() {
        out.push_str(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-PLAYLIST-TYPE:EVENT\n",
        );
        out.push_str(&format!(
            "#EXT-X-TARGETDURATION:{}\n",
            target_duration.ceil() as i64
        ));
        if !variant_name.starts_with("sub_") {
            out.push_str(&format!(
                "#EXT-X-MAP:URI=\"/api/hls/media/{}/{}/{variant_name}_init.mp4\"\n",
                session.session_id, variant_name
            ));
        }
        out.push_str(&format!(
            "#EXT-X-MEDIA-SEQUENCE:{}\n",
            parse_segment_number(&segments[0])
        ));
        if let Some(t) = session.restart_time(variant_name)
            && now_ms() - t < 120_000
        {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
    }

    for seg in &segments {
        if already_listed.contains(seg) {
            continue;
        }
        let duration = durations.get(seg).copied().unwrap_or(target_duration);
        out.push_str(&format!("#EXTINF:{duration:.3},\n"));
        out.push_str(&format!(
            "/api/hls/media/{}/{}/{seg}\n",
            session.session_id, variant_name
        ));
    }
    out
}

async fn ensure_timestamp_map(path: &Path) {
    let content = match tokio::fs::read_to_string(path).await {
        Ok(c) => c,
        Err(e) => {
            debug!(
                "Could not inject X-TIMESTAMP-MAP into {}: {}",
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                e
            );
            return;
        }
    };
    if !content.starts_with("WEBVTT") || content.contains("X-TIMESTAMP-MAP") {
        return;
    }
    let fixed = match content.find('\n') {
        Some(nl) => format!(
            "{}{}\n{}",
            &content[..=nl],
            VTT_TIMESTAMP_MAP,
            &content[nl + 1..]
        ),
        // Java substring(0, nl+1) with nl == -1 is empty, putting the map line
        // ahead of the single-line content.
        None => format!("{VTT_TIMESTAMP_MAP}\n{content}"),
    };
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{file_name}.tmp"));
    if let Err(e) = tokio::fs::write(&tmp, fixed).await {
        debug!("Could not inject X-TIMESTAMP-MAP into {}: {}", file_name, e);
        return;
    }
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        debug!("Could not inject X-TIMESTAMP-MAP into {}: {}", file_name, e);
        let _ = tokio::fs::remove_file(&tmp).await;
    }
}

/// Number of active HLS sessions (diagnostics/tests).
pub async fn active_session_count(manager: &HlsManager) -> usize {
    manager.sessions.read().await.len()
}

/// True when an HLS session for this video is still encoding/streaming.
pub async fn has_active_video(manager: &HlsManager, video_id: i64) -> bool {
    let map = manager.sessions.read().await;
    map.values().any(|s| {
        s.video.id == video_id
            && !s.stopped.load(std::sync::atomic::Ordering::SeqCst)
            && !s
                .completed_normally
                .load(std::sync::atomic::Ordering::SeqCst)
    })
}

/// Expose idle TTL for documentation/tests.
pub const SESSION_IDLE_TTL_MS_PUB: i64 = SESSION_IDLE_TTL_MS;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_writes_software_pix_fmt_for_hardware_frames() {
        assert!(!should_write_software_pix_fmt(false, true));
        assert!(!should_write_software_pix_fmt(true, true));
        assert!(!should_write_software_pix_fmt(true, false));
        assert!(should_write_software_pix_fmt(false, false));
    }

    #[test]
    fn hardware_frames_always_need_the_vendor_format_filter() {
        assert!(should_use_vendor_format_filter(false, true));
        assert!(should_use_vendor_format_filter(true, true));
        assert!(should_use_vendor_format_filter(true, false));
        assert!(!should_use_vendor_format_filter(false, false));
    }

    #[test]
    fn forced_keyframes_are_idr_on_encoders_that_need_the_option() {
        assert_eq!(
            forced_idr_args(Some("h264_nvenc")),
            vec!["-forced-idr", "1"]
        );
        assert_eq!(
            forced_idr_args(Some("hevc_nvenc")),
            vec!["-forced-idr", "1"]
        );
        assert_eq!(forced_idr_args(Some("h264_qsv")), vec!["-forced_idr", "1"]);
        assert_eq!(forced_idr_args(Some("hevc_amf")), vec!["-forced_idr", "1"]);
        assert!(forced_idr_args(Some("libx264")).is_empty());
        assert!(forced_idr_args(Some("h264_vaapi")).is_empty());
        assert!(forced_idr_args(Some("h264_videotoolbox")).is_empty());
        assert!(forced_idr_args(None).is_empty());
    }

    #[test]
    fn hardware_encoder_quality_log_args_match_java() {
        assert_eq!(
            hardware_encoder_quality_args("h264_nvenc"),
            vec!["-preset", "fast", "-rc", "vbr", "-cq", "23"]
        );
        assert_eq!(
            hardware_encoder_quality_args("h264_amf"),
            vec!["-usage", "transcoding", "-quality", "quality"]
        );
        assert_eq!(
            hardware_encoder_quality_args("h264_qsv"),
            vec!["-preset", "fast", "-global_quality", "23"]
        );
        assert_eq!(
            hardware_encoder_quality_args("h264_videotoolbox"),
            vec!["-quality", "70"]
        );
        assert_eq!(
            hardware_encoder_quality_args("h264_vaapi"),
            vec!["-rc_mode", "CQP", "-qp", "23"]
        );
        assert_eq!(
            hardware_encoder_quality_args("hevc_nvenc"),
            vec![
                "-preset", "fast", "-rc", "vbr", "-cq", "23", "-tag:v", "hvc1"
            ]
        );
    }

    #[test]
    fn hwaccel_decode_args_match_java() {
        assert_eq!(
            hwaccel_decode_args("h264_cuvid", "h264_nvenc", Some("0"), None, None, None),
            vec![
                "-hwaccel",
                "cuda",
                "-hwaccel_output_format",
                "cuda",
                "-hwaccel_device",
                "0"
            ]
        );
        assert_eq!(
            hwaccel_decode_args("hevc_cuvid", "libx264", None, None, None, None),
            vec!["-hwaccel", "cuda"]
        );
        assert_eq!(
            hwaccel_decode_args(
                "hevc_qsv",
                "h264_qsv",
                None,
                Some("/dev/dri/renderD128"),
                None,
                None
            ),
            vec![
                "-hwaccel",
                "qsv",
                "-hwaccel_output_format",
                "qsv",
                "-qsv_device",
                "/dev/dri/renderD128"
            ]
        );
        assert_eq!(
            hwaccel_decode_args(
                "hevc_vaapi",
                "h264_vaapi",
                None,
                None,
                Some("/dev/dri/renderD129"),
                None
            ),
            vec![
                "-hwaccel",
                "vaapi",
                "-hwaccel_output_format",
                "vaapi",
                "-hwaccel_device",
                "/dev/dri/renderD129"
            ]
        );
        assert_eq!(
            hwaccel_decode_args("h264_amf", "h264_amf", None, None, None, Some("0")),
            vec![
                "-hwaccel",
                "amf",
                "-hwaccel_output_format",
                "amf",
                "-hwaccel_device",
                "0"
            ]
        );
        assert_eq!(
            hwaccel_decode_args("h264_d3d11va", "h264_d3d11va", None, None, None, None),
            vec!["-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11"]
        );
        assert_eq!(
            hwaccel_decode_args("h264_dxva2", "h264_nvenc", None, None, None, None),
            vec!["-hwaccel", "dxva2"]
        );
        assert_eq!(
            hwaccel_decode_args(
                "h264_videotoolbox",
                "h264_videotoolbox",
                None,
                None,
                None,
                None
            ),
            vec!["-hwaccel", "videotoolbox"]
        );
    }

    #[test]
    fn scale_and_format_filters_match_java() {
        assert_eq!(
            build_scale_filter(
                Some("hevc_cuvid"),
                Some("h264_nvenc"),
                720,
                Some("3840x2160")
            ),
            Some("scale_cuda=1280:720:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(Some("hevc_qsv"), Some("h264_qsv"), 1080, Some("3840x2160")),
            Some("scale_qsv=1920:1080:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(
                Some("hevc_vaapi"),
                Some("h264_vaapi"),
                720,
                Some("3840x2160")
            ),
            Some("scale_vaapi=1280:720:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(Some("hevc_amf"), Some("h264_amf"), 720, Some("3840x2160")),
            Some("vpp_amf=w=1280:h=720:format=nv12".to_string())
        );
        assert_eq!(
            build_scale_filter(
                Some("hevc_videotoolbox"),
                Some("h264_videotoolbox"),
                720,
                Some("3840x2160")
            ),
            Some("scale=1280:720".to_string())
        );
        assert_eq!(
            build_scale_filter(Some("hevc_cuvid"), Some("h264_qsv"), 720, Some("3840x2160")),
            Some("scale=1280:720".to_string())
        );
        assert_eq!(
            build_format_filter(Some("hevc_qsv"), Some("h264_qsv"), Some("3840x2160")),
            Some("scale_qsv=3840:2160:format=nv12".to_string())
        );
        assert_eq!(
            build_format_filter(Some("hevc_cuvid"), Some("h264_amf"), Some("3840x2160")),
            None
        );
    }

    #[test]
    fn hardware_error_and_fatal_line_detection_match_java() {
        assert!(is_hardware_error("Error opening nvenc encoder"));
        assert!(is_hardware_error("VAAPI failure"));
        assert!(is_hardware_error("GPU driver error"));
        assert!(!is_hardware_error("plain software error"));
        assert!(!is_hardware_error(""));
        assert!(is_real_time_fatal_error("No capable devices found"));
        assert!(is_real_time_fatal_error("failed (exit=-542398533)"));
        assert!(is_real_time_fatal_error("MFXStatus initialization failed"));
        assert!(is_real_time_fatal_error("hwaccel failed"));
        assert!(!is_real_time_fatal_error("normal progress line"));
    }

    #[test]
    fn progress_key_parsing_matches_java() {
        assert_eq!(
            parse_hls_progress_line("out_time_ms=123456"),
            Some(("out_time_ms", "123456"))
        );
        assert_eq!(
            parse_hls_progress_line("speed=1.25x"),
            Some(("speed", "1.25x"))
        );
        assert_eq!(parse_hls_progress_line(" progress=continue"), None);
        assert_eq!(parse_hls_progress_line("stream_0_0_q=-1.0"), None);
    }
}
