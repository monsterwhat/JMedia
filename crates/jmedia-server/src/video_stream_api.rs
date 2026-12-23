//! Video streaming + download endpoints — port of `API/Rest/VideoStreamResource.java`:
//!  - `GET /api/video/stream/{videoId}/mode` — `{"mode":"direct"}` or `{"mode":"stream"}`
//!  - `GET /api/video/stream/{videoId}.mp4` — direct Range-served file when direct-playable,
//!    otherwise keyframe-snapped, capability-driven fragmented-MP4 streaming through the
//!    segment-chain cache (`SegmentCacheService` + `TranscodingService`), including
//!    iOS Safari probes, resume-append writers, zombie/relaunch recovery, grow streams
//!    and byte-range serving.
//!  - `GET /api/video/download/{videoId}` — attachment download with Range support
//!
//! Decisions mirror Java: ISO-BMFF direct-play containers only, fast-start (`moov`
//! before `mdat`), browser-decodable codecs, no quality/audio-track override, and
//! client audio capabilities (`?audioCodecs=`) gate AC3/EAC3 copying.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use futures_util::stream;
use jmedia_core::video::{
    download_mime_type, has_fast_start, is_direct_playable_container, stream_mime_type,
};
use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, VideoRow};
use jmedia_video::probe;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::middleware::ClientIp;
use crate::segment_cache::{self, SegmentCacheService};
use crate::segment_fmp4;
use crate::transcoding_service::{
    self, CODEC_COPY, TranscodingService, is_ios_client, parse_client_codecs, parse_source_height,
};

type Q = HashMap<String, String>;

const DEFAULT_QUALITY_HEIGHT: i64 = 720;
const ZOMBIE_NO_GROWTH_MS: i64 = 20_000;
const ZOMBIE_RESTART_SETTLE_MS: u64 = 750;
const WRITER_GONE_GRACE_MS: i64 = 5_000;
const FAR_SEEK_AHEAD_SECONDS: f64 = 15.0;
const MAX_WRITER_RELAUNCHES: i32 = 3;
const WRITER_REGISTRATION_DEADLINE_MS: u64 = 15_000;
const STREAM_SESSION_GAP_MS: i64 = 120_000;
const STREAM_LOG_MAX_ENTRIES: usize = 4096;
const STREAM_FAILURE_TTL_MS: i64 = 5 * 60_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!("VideoStreamResource: system clock before UNIX epoch: {e}");
            0
        })
}

fn lock_recover<'a, T>(m: &'a Mutex<T>, label: &str) -> MutexGuard<'a, T> {
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!(
                "VideoStreamResource: {} mutex was poisoned; recovering",
                label
            );
            poisoned.into_inner()
        }
    }
}

fn is_truthy(value: Option<&str>) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) => matches!(v.as_str(), "1" | "true" | "yes" | "on"),
        None => false,
    }
}

fn opt_or_null(value: Option<&str>) -> String {
    value.unwrap_or("null").to_string()
}

fn file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn truncate_header(value: Option<&str>) -> String {
    match value {
        Some(v) => v.chars().take(50).collect(),
        None => "none".to_string(),
    }
}

fn hash_hex(value: &str) -> String {
    let h = transcoding_service::java_string_hash(value);
    format!("{:x}", h as u32)
}

fn normalized_abs_string(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    segment_cache::normalize_path(&abs)
        .to_string_lossy()
        .to_string()
}

// ── Global caches (Java static maps) ───────────────────────────────────

struct StreamFailure {
    expires_at: i64,
    file_size: u64,
    file_mtime: i64,
}

fn stream_failures() -> &'static Mutex<HashMap<i64, StreamFailure>> {
    static MAP: OnceLock<Mutex<HashMap<i64, StreamFailure>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stream_last_request() -> &'static Mutex<HashMap<String, i64>> {
    static MAP: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn launch_in_flight_map() -> &'static Mutex<HashMap<String, i32>> {
    static MAP: OnceLock<Mutex<HashMap<String, i32>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn restart_in_flight_map() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn restart_generation_map() -> &'static Mutex<HashMap<String, Arc<AtomicI32>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<AtomicI32>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn segment_locks() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_identity(meta: &std::fs::Metadata) -> (u64, i64) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    (meta.len(), mtime)
}

fn is_stream_failure_cached(video_id: i64, file_size: u64, file_mtime: i64) -> bool {
    let mut map = lock_recover(stream_failures(), "stream-failures");
    let Some(failure) = map.get(&video_id) else {
        return false;
    };
    if now_ms() >= failure.expires_at
        || failure.file_size != file_size
        || failure.file_mtime != file_mtime
    {
        map.remove(&video_id);
        return false;
    }
    true
}

fn cache_stream_failure(video_id: i64, file_size: u64, file_mtime: i64) {
    let mut map = lock_recover(stream_failures(), "stream-failures");
    map.insert(
        video_id,
        StreamFailure {
            expires_at: now_ms() + STREAM_FAILURE_TTL_MS,
            file_size,
            file_mtime,
        },
    );
    if map.len() > STREAM_LOG_MAX_ENTRIES {
        let cutoff = now_ms() - STREAM_FAILURE_TTL_MS;
        map.retain(|_, f| f.expires_at >= cutoff);
    }
}

fn stream_session_key(video_id: i64, start_seconds: f64, audio_track: i64, quality: i64) -> String {
    format!("{video_id}|{start_seconds:.3}|{audio_track}|{quality}")
}

fn should_log_stream_start(session_key: &str) -> bool {
    let now = now_ms();
    let mut map = lock_recover(stream_last_request(), "stream-last-request");
    let last = map.insert(session_key.to_string(), now);
    let first_or_new_session = last.is_none_or(|t| now - t > STREAM_SESSION_GAP_MS);
    if map.len() > STREAM_LOG_MAX_ENTRIES {
        let cutoff = now - 30 * 60_000;
        map.retain(|_, t| *t >= cutoff);
    }
    first_or_new_session
}

fn launch_in_flight(cache_file: &Path) -> bool {
    let key = normalized_abs_string(cache_file);
    let map = lock_recover(launch_in_flight_map(), "launch-in-flight");
    map.get(&key).copied().unwrap_or(0) > 0
}

fn mark_launch_started(key: &str) {
    let mut map = lock_recover(launch_in_flight_map(), "launch-in-flight");
    *map.entry(key.to_string()).or_insert(0) += 1;
}

fn mark_launch_finished(key: &str) {
    let mut map = lock_recover(launch_in_flight_map(), "launch-in-flight");
    let remove = match map.get_mut(key) {
        Some(count) => {
            *count -= 1;
            *count <= 0
        }
        None => false,
    };
    if remove {
        map.remove(key);
    }
}

fn restart_flags(segment_key: &str) -> (Arc<AtomicBool>, Arc<AtomicI32>) {
    let inflight = {
        let mut map = lock_recover(restart_in_flight_map(), "restart-in-flight");
        Arc::clone(
            map.entry(segment_key.to_string())
                .or_insert_with(|| Arc::new(AtomicBool::new(false))),
        )
    };
    let generation = {
        let mut map = lock_recover(restart_generation_map(), "restart-generation");
        Arc::clone(
            map.entry(segment_key.to_string())
                .or_insert_with(|| Arc::new(AtomicI32::new(0))),
        )
    };
    (inflight, generation)
}

fn remove_restart_flags(segment_key: &str) {
    {
        let mut map = lock_recover(restart_in_flight_map(), "restart-in-flight");
        map.remove(segment_key);
    }
    {
        let mut map = lock_recover(restart_generation_map(), "restart-generation");
        map.remove(segment_key);
    }
}

fn segment_lock(cache_file: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let key = normalized_abs_string(cache_file);
    let mut map = lock_recover(segment_locks(), "segment-locks");
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn is_writer_active(transcoding: &TranscodingService, cache_file: &Path) -> bool {
    transcoding.is_cache_being_written(cache_file) || launch_in_flight(cache_file)
}

fn is_client_disconnect_message(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "broken pipe",
        "connection reset",
        "connection aborted",
        "stream closed",
        "connection has been closed",
        "failed to write",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

// ── Path / probe helpers ───────────────────────────────────────────────

async fn video_library_path_raw(state: &AppState) -> Option<String> {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => settings.video_library_path,
        Err(e) => {
            warn!(
                "VideoStreamResource: could not read video library path: {}",
                e
            );
            None
        }
    }
}

fn resolve_file_path(library_path: &str, video_path: &str) -> PathBuf {
    let base = PathBuf::from(video_path);
    if base.is_absolute() {
        base
    } else {
        PathBuf::from(library_path).join(base)
    }
}

async fn has_fast_start_file(path: &Path) -> bool {
    let name = file_name_string(path);
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) => {
            warn!("hasFastStart check failed for {}: {}", name, e);
            return false;
        }
    };
    let mut header = vec![0u8; 65536];
    let mut read = 0usize;
    while read < header.len() {
        match file.read(&mut header[read..]).await {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) => {
                warn!("hasFastStart check failed for {}: {}", name, e);
                return false;
            }
        }
    }
    if read < 8 {
        return false;
    }
    header.truncate(read);
    has_fast_start(&header)
}

async fn probe_and_persist(state: &AppState, video: &mut VideoRow, file_path: &Path) {
    let Some(info) = probe::ffprobe(file_path).await else {
        return;
    };
    transcoding_service::apply_probe_info(video, &info);
    if let Err(e) = video_repo::update_video(&state.video_db, video).await {
        warn!(
            "Failed to persist probed metadata for video {}: {}",
            video.id, e
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn serves_raw_file(
    transcoding: &TranscodingService,
    video: &VideoRow,
    video_file: &Path,
    user_agent: Option<&str>,
    is_fast_start: bool,
    transcode_needed: bool,
    quality_height: i64,
    audio_track_index: i64,
    audio_codecs_param: Option<&str>,
) -> bool {
    if quality_height > 0 || !is_fast_start || transcode_needed || audio_track_index >= 0 {
        return false;
    }
    let filename = file_name_string(video_file);
    if !is_direct_playable_container(&filename) {
        return false;
    }
    if parse_source_height(video.resolution.as_deref()) <= 0 {
        return false;
    }
    transcoding.can_copy_audio_for_client(video, user_agent, audio_codecs_param)
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|c| c == value) {
        list.push(value.to_string());
    }
}

fn plain(status: StatusCode, body: impl Into<String>) -> Response {
    (status, body.into()).into_response()
}

// ── /mode ──────────────────────────────────────────────────────────────

/// `GET /api/video/stream/{videoId}/mode`
pub async fn stream_mode(
    State(state): State<AppState>,
    AxPath(video_id): AxPath<i64>,
    headers: HeaderMap,
    Query(q): Query<Q>,
) -> Response {
    if video_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(video_path) = video.path.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let library_path = video_library_path_raw(&state).await;
    let base_path = PathBuf::from(&video_path);
    let file_path = if base_path.is_absolute() || library_path.is_none() {
        base_path
    } else {
        PathBuf::from(library_path.unwrap_or_default()).join(&video_path)
    };
    let is_file = tokio::fs::metadata(&file_path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false);
    if !is_file || video.video_codec.is_none() {
        return Json(json!({ "mode": "stream" })).into_response();
    }
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let audio_track = match crate::http::query_int(&q, "audioTrack") {
        Ok(value) => value.unwrap_or(-1),
        Err(resp) => return resp,
    };
    let quality = match crate::http::query_int(&q, "quality") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let audio_codecs_param = q.get("audioCodecs").cloned();
    let mut client_codecs = parse_client_codecs(q.get("codecs").map(String::as_str));
    if is_truthy(q.get("nativeHevc").map(String::as_str)) {
        push_unique(&mut client_codecs, "hevc");
    }
    if is_truthy(q.get("nativeAv1").map(String::as_str)) {
        push_unique(&mut client_codecs, "av1");
    }
    let is_mkv = file_name_string(&file_path)
        .to_lowercase()
        .ends_with(".mkv");
    let is_fast_start = !is_mkv && has_fast_start_file(&file_path).await;
    let output_codec = state
        .transcoding
        .resolve_output_codec(
            &video,
            user_agent.as_deref(),
            &client_codecs,
            quality,
            is_truthy(q.get("forceTranscode").map(String::as_str)),
        )
        .await;
    let transcode_needed = output_codec != CODEC_COPY;
    let raw = serves_raw_file(
        &state.transcoding,
        &video,
        &file_path,
        user_agent.as_deref(),
        is_fast_start,
        transcode_needed,
        quality,
        audio_track,
        audio_codecs_param.as_deref(),
    );
    Json(json!({ "mode": if raw { "direct" } else { "stream" } })).into_response()
}

// ── /stream/{videoId}.mp4 ──────────────────────────────────────────────

/// `GET /api/video/stream/{videoId}.mp4`
#[allow(clippy::too_many_arguments)]
pub async fn stream_video(
    State(state): State<AppState>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    AxPath(target): AxPath<String>,
    headers: HeaderMap,
    Query(q): Query<Q>,
) -> Response {
    let target = target.as_str();
    // Java routes only `/stream/{videoId:[0-9]+}.mp4`; other shapes never
    // reach the handler and answer 404.
    let Some(id_part) = target.strip_suffix(".mp4") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if id_part.is_empty() || !id_part.bytes().all(|b| b.is_ascii_digit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(video_id) = id_part.parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if video_id <= 0 {
        return plain(StatusCode::BAD_REQUEST, "Invalid video ID");
    }
    let native_hevc = is_truthy(q.get("nativeHevc").map(String::as_str));
    let native_av1 = is_truthy(q.get("nativeAv1").map(String::as_str));
    let force_transcode = is_truthy(q.get("forceTranscode").map(String::as_str));
    let audio_track = match crate::http::query_int(&q, "audioTrack") {
        Ok(value) => value.unwrap_or(-1),
        Err(resp) => return resp,
    };
    let mut quality = match crate::http::query_int(&q, "quality") {
        Ok(value) => value.unwrap_or(0),
        Err(resp) => return resp,
    };
    let requested_start = match crate::http::query_double(&q, "start") {
        Ok(value) => value.unwrap_or(0.0),
        Err(resp) => return resp,
    };
    let profile_id = match crate::http::query_long(&q, "profileId") {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let codecs_param = q.get("codecs").cloned();
    let audio_codecs_param = q.get("audioCodecs").cloned();
    let trace = q.get("trace").cloned();
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    state
        .video_conversion
        .finalize_pending_if_idle(&state, video_id)
        .await;
    let Ok(Some(mut video)) = video_repo::find_video(&state.video_db, video_id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let library_path = match video_library_path_raw(&state).await {
        Some(p) if !p.trim().is_empty() => p,
        _ => {
            error!("Video library path is not configured.");
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Video library path not configured.",
            );
        }
    };
    let Some(video_path) = video.path.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let file_path = resolve_file_path(&library_path, &video_path);
    let meta = match tokio::fs::metadata(&file_path).await {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            warn!("Video file not found: {}", file_path.display());
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            debug!("Video file not found: {} ({})", file_path.display(), e);
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let (file_size, file_mtime) = file_identity(&meta);
    if is_stream_failure_cached(video_id, file_size, file_mtime) {
        warn!(
            "[STREAM] videoId={} file={} short-circuited (cached unreadable-file failure)",
            video_id,
            file_name_string(&file_path)
        );
        return plain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Video file is unreadable or still downloading",
        );
    }

    let filename_lower = file_name_string(&file_path).to_lowercase();
    let is_mkv = filename_lower.ends_with(".mkv");
    let start_seconds = state
        .keyframe_index
        .snap_to_keyframe(&file_path, requested_start)
        .await;
    if let Some(trace_id) = trace.as_deref().filter(|t| !t.trim().is_empty()) {
        info!(
            "[trace:{}] streamVideo called: videoId={} start={}s audioTrack={} quality={} range={} isMKV={}",
            trace_id,
            video_id,
            start_seconds,
            audio_track,
            quality,
            truncate_header(range_header.as_deref()),
            is_mkv
        );
    }

    if video.video_codec.is_none() || video.audio_codec.is_none() {
        probe_and_persist(&state, &mut video, &file_path).await;
    }
    if video.video_codec.is_none() {
        cache_stream_failure(video_id, file_size, file_mtime);
        warn!(
            "[STREAM] videoId={} file={} has no readable video stream (unreadable/partial file); returning 422",
            video_id,
            file_name_string(&file_path)
        );
        return plain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Video file is unreadable or still downloading",
        );
    }

    let mut client_codecs = parse_client_codecs(codecs_param.as_deref());
    if native_hevc {
        push_unique(&mut client_codecs, "hevc");
    }
    if native_av1 {
        push_unique(&mut client_codecs, "av1");
    }
    let is_fast_start = !is_mkv && has_fast_start_file(&file_path).await;
    let mut output_codec = state
        .transcoding
        .resolve_output_codec(
            &video,
            user_agent.as_deref(),
            &client_codecs,
            quality,
            force_transcode,
        )
        .await;
    let mut transcode_needed = output_codec != CODEC_COPY;
    if force_transcode {
        info!(
            "[STREAM] videoId={} forcing transcode (client escalation after playback failure)",
            video_id
        );
    }

    if quality <= 0 {
        let source_height = parse_source_height(video.resolution.as_deref());
        if serves_raw_file(
            &state.transcoding,
            &video,
            &file_path,
            user_agent.as_deref(),
            is_fast_start,
            transcode_needed,
            quality,
            audio_track,
            audio_codecs_param.as_deref(),
        ) {
            if should_log_stream_start(&stream_session_key(
                video_id,
                start_seconds,
                audio_track,
                quality,
            )) {
                info!(
                    "[STREAM] videoId={} file={} codec={}/{} path=direct-faststart res={}",
                    video_id,
                    file_name_string(&file_path),
                    opt_or_null(video.video_codec.as_deref()),
                    opt_or_null(video.audio_codec.as_deref()),
                    opt_or_null(video.resolution.as_deref())
                );
            }
            let direct_playback_key = state.progressive_playback.begin(
                profile_id,
                Some(video_id),
                Some(CODEC_COPY),
                source_height,
                user_agent.as_deref(),
                Some(client_ip.as_str()),
            );
            return stream_direct_file(
                &state,
                &file_path,
                range_header.as_deref(),
                trace.as_deref(),
                direct_playback_key,
            )
            .await;
        }
        if source_height > 0 {
            quality = source_height;
        } else {
            quality = DEFAULT_QUALITY_HEIGHT;
        }
        output_codec = state
            .transcoding
            .resolve_output_codec(
                &video,
                user_agent.as_deref(),
                &client_codecs,
                quality,
                force_transcode,
            )
            .await;
        transcode_needed = output_codec != CODEC_COPY;
    }

    if should_log_stream_start(&stream_session_key(
        video_id,
        start_seconds,
        audio_track,
        quality,
    )) {
        info!(
            "[STREAM] videoId={} file={} codec={}/{} path=fragmented-mp4 isMKV={} transcodeNeeded={} outputCodec={} quality={}",
            video_id,
            file_name_string(&file_path),
            opt_or_null(video.video_codec.as_deref()),
            opt_or_null(video.audio_codec.as_deref()),
            is_mkv,
            transcode_needed,
            output_codec,
            quality
        );
    }
    state
        .transcoding
        .release_stale_transcodes_for_video(
            video_id,
            start_seconds,
            audio_track,
            quality,
            Some(file_path.as_path()),
            Some(output_codec),
        )
        .await;
    let playback_key = state.progressive_playback.begin(
        profile_id,
        Some(video_id),
        Some(output_codec),
        quality,
        user_agent.as_deref(),
        Some(client_ip.as_str()),
    );
    stream_remuxed_mkv_handler(
        &state,
        &video,
        &file_path,
        file_size as i64,
        start_seconds,
        user_agent.as_deref(),
        range_header.as_deref(),
        audio_track,
        quality,
        trace.as_deref(),
        output_codec,
        audio_codecs_param.as_deref(),
        playback_key,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn stream_remuxed_mkv_handler(
    state: &AppState,
    video: &VideoRow,
    video_file: &Path,
    file_size: i64,
    start_seconds: f64,
    user_agent: Option<&str>,
    range_header: Option<&str>,
    audio_track: i64,
    quality: i64,
    trace: Option<&str>,
    output_codec: &str,
    audio_codecs_param: Option<&str>,
    playback_key: Option<String>,
) -> Response {
    let video_id = video.id;
    if let Some(trace_id) = trace.filter(|t| !t.trim().is_empty()) {
        info!(
            "[trace:{}] streamRemuxedMKV: videoId={} start={}s",
            trace_id, video_id, start_seconds
        );
    }
    let estimated_final_size = (file_size as f64 * 1.10) as i64;

    let tiny_range_probe = range_header.is_some_and(|r| {
        let t = r.trim().to_ascii_lowercase();
        t == "bytes=0-0" || t == "bytes=0-1"
    }) && is_ios_client(user_agent);
    if tiny_range_probe {
        let probe_coverage = state
            .segment_cache
            .find_covering_segment(
                video_id,
                start_seconds,
                audio_track,
                quality,
                Some(video_file),
                Some(output_codec),
            )
            .await;
        let mut probe_total = estimated_final_size;
        let mut etag = hash_hex(&format!(
            "{}|{:.3}|{}|{}|{}",
            video_id, start_seconds, audio_track, quality, output_codec
        ));
        if let Some(cov) = probe_coverage.as_ref() {
            etag = hash_hex(&format!(
                "{}|{:.3}",
                file_name_string(&cov.file),
                cov.start_seconds
            ));
            let mut effective_offset = cov.byte_offset;
            if effective_offset.is_some() && start_seconds - cov.start_seconds < 0.5 {
                effective_offset = Some(0);
            }
            if let Some(offset) = effective_offset {
                let mut probe_init: i64 = 0;
                let mut size_ok = true;
                if offset > 0 {
                    let file_for_probe = cov.file.clone();
                    match tokio::task::spawn_blocking(move || {
                        segment_fmp4::first_fragment_offset(&file_for_probe)
                    })
                    .await
                    {
                        Ok(Ok(init)) => {
                            probe_init = init as i64;
                            if probe_init > offset as i64 {
                                probe_init = offset as i64;
                            }
                        }
                        Ok(Err(e)) => {
                            debug!(
                                "Failed to size segment {} for Safari probe: {}",
                                cov.file.display(),
                                e
                            );
                            size_ok = false;
                        }
                        Err(e) => {
                            debug!(
                                "Failed to size segment {} for Safari probe: {}",
                                cov.file.display(),
                                e
                            );
                            size_ok = false;
                        }
                    }
                }
                if size_ok {
                    match tokio::fs::metadata(&cov.file).await {
                        Ok(meta) => {
                            probe_total = (probe_init + (meta.len() as i64 - offset as i64)).max(1);
                        }
                        Err(e) => {
                            debug!(
                                "Failed to size segment {} for Safari probe: {}",
                                cov.file.display(),
                                e
                            );
                        }
                    }
                }
            }
        }
        info!(
            "[trace:{}] iOS Safari bytes=0-1 probe for videoId={}, returning empty 206 (total={})",
            trace.unwrap_or("-"),
            video_id,
            probe_total
        );
        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CONTENT_RANGE, format!("bytes 0-1/{probe_total}"))
            .header(header::CONTENT_LENGTH, "0")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let coverage = state
        .segment_cache
        .find_covering_segment(
            video_id,
            start_seconds,
            audio_track,
            quality,
            Some(video_file),
            Some(output_codec),
        )
        .await;
    if let Some(cov) = coverage {
        let mut off = cov.byte_offset;
        if off.is_none() && start_seconds - cov.start_seconds < 0.5 {
            off = Some(0);
        }
        if off.is_none() {
            let mut wait_for_grow = false;
            let mut written_frontier = cov.start_seconds;
            let file_for_probe = cov.file.clone();
            match tokio::task::spawn_blocking(move || {
                segment_fmp4::end_time_seconds(&file_for_probe)
            })
            .await
            {
                Ok(Ok(end)) => {
                    written_frontier = cov.start_seconds + end;
                    wait_for_grow = start_seconds - written_frontier <= FAR_SEEK_AHEAD_SECONDS;
                }
                Ok(Err(e)) => {
                    debug!(
                        "Failed to read written frontier of segment {}: {}",
                        cov.file.display(),
                        e
                    );
                }
                Err(e) => {
                    debug!(
                        "Failed to read written frontier of segment {}: {}",
                        cov.file.display(),
                        e
                    );
                }
            }
            if wait_for_grow
                && state
                    .segment_cache
                    .wait_for_time_covered(Some(cov.file.as_path()), start_seconds, 10_000)
                    .await
            {
                let rel_target = (start_seconds - cov.start_seconds).max(0.0);
                let file_for_probe = cov.file.clone();
                match tokio::task::spawn_blocking(move || {
                    segment_fmp4::byte_offset_for_time(&file_for_probe, rel_target)
                })
                .await
                {
                    Ok(Ok(offset)) => off = offset,
                    Ok(Err(e)) => {
                        warn!(
                            "Failed to re-probe segment {} for time {}s: {}",
                            cov.file.display(),
                            start_seconds,
                            e
                        );
                        off = None;
                    }
                    Err(e) => {
                        warn!(
                            "Failed to re-probe segment {} for time {}s: {}",
                            cov.file.display(),
                            start_seconds,
                            e
                        );
                        off = None;
                    }
                }
            } else if wait_for_grow {
                info!(
                    "Segment {} did not cover time {}s within timeout; falling back to direct transcode",
                    file_name_string(&cov.file),
                    start_seconds
                );
            } else {
                info!(
                    "Segment {} far behind seek target {}s (written frontier {}s); starting fresh transcode",
                    file_name_string(&cov.file),
                    start_seconds,
                    format!("{written_frontier:.1}")
                );
            }
        }
        if let Some(offset) = off {
            let mut offset = offset as i64;
            if start_seconds - cov.start_seconds < 0.5 {
                offset = 0;
            }
            if should_log_stream_start(
                &(stream_session_key(video_id, start_seconds, audio_track, quality) + "|segment"),
            ) {
                info!(
                    "Serving from segment {} (start={}s, baseOffset={}) for video {} (start={}s)",
                    file_name_string(&cov.file),
                    cov.start_seconds,
                    offset,
                    video_id,
                    start_seconds
                );
            }
            touch_segment_mtime(&cov.file).await;
            if cov.is_growing() {
                let _ = ensure_segment_writer(
                    state,
                    video,
                    video_file,
                    &cov.file,
                    cov.start_seconds,
                    user_agent,
                    audio_track,
                    quality,
                    output_codec,
                    audio_codecs_param,
                    "range request hit a growing segment",
                )
                .await;
            }
            return stream_from_segment(
                state,
                video,
                video_file,
                &cov.file,
                start_seconds,
                range_header,
                audio_track,
                quality,
                trace,
                user_agent,
                estimated_final_size,
                offset,
                cov.start_seconds,
                true,
                output_codec,
                audio_codecs_param,
                playback_key,
            )
            .await;
        }
    }

    if output_codec != CODEC_COPY {
        info!(
            "[STREAM] videoId={} codec not playable by this client — serving on-the-fly transcode to {} (source file untouched)",
            video_id, output_codec
        );
    }
    if let Some(trace_id) = trace.filter(|t| !t.trim().is_empty()) {
        info!(
            "[trace:{}] Falling back to direct remux for video {}",
            trace_id, video_id
        );
    }
    debug!(
        "Fallback direct remux stream for video {} (start={}s, audio={})",
        video_id,
        start_seconds,
        if audio_track >= 0 {
            audio_track.to_string()
        } else {
            "default".to_string()
        }
    );
    stream_remuxed_mkv_direct(
        state,
        video,
        video_file,
        file_size,
        start_seconds,
        user_agent,
        audio_track,
        quality,
        trace,
        range_header,
        output_codec,
        audio_codecs_param,
        playback_key,
    )
    .await
}

async fn touch_segment_mtime(segment_file: &Path) {
    let path = segment_file.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        match std::fs::OpenOptions::new().write(true).open(&path) {
            Ok(file) => file.set_modified(SystemTime::now()),
            Err(_) => {
                let file = std::fs::File::open(&path)?;
                file.set_modified(SystemTime::now())
            }
        }
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => debug!(
            "Failed to refresh mtime of segment {}: {}",
            segment_file.display(),
            e
        ),
        Err(e) => debug!(
            "Failed to refresh mtime of segment {}: {}",
            segment_file.display(),
            e
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_remuxed_mkv_direct(
    state: &AppState,
    video: &VideoRow,
    video_file: &Path,
    file_size: i64,
    start_seconds: f64,
    user_agent: Option<&str>,
    audio_track: i64,
    quality: i64,
    trace: Option<&str>,
    range_header: Option<&str>,
    output_codec: &str,
    audio_codecs_param: Option<&str>,
    playback_key: Option<String>,
) -> Response {
    let video_id = video.id;
    if let Some(trace_id) = trace.filter(|t| !t.trim().is_empty()) {
        info!(
            "[trace:{}] streamRemuxedMKVDirect: videoId={} start={}s",
            trace_id, video_id, start_seconds
        );
    }
    let cache_file = match state
        .segment_cache
        .start_segment(
            video_id,
            start_seconds,
            audio_track,
            quality,
            Some(video_file),
            Some(output_codec),
        )
        .await
    {
        Some(path) => path,
        None => {
            error!(
                "Failed to create segment for video {} at {}s",
                video_id, start_seconds
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let estimated_final_size = (file_size as f64 * 1.10) as i64;
    let lock = segment_lock(&cache_file);
    let guard = lock.lock().await;
    if !is_writer_active(&state.transcoding, &cache_file) {
        launch_segment_writer(
            state,
            &format!("direct-transcode-{video_id}"),
            None,
            None,
            video.clone(),
            video_file.to_path_buf(),
            start_seconds,
            user_agent.map(str::to_string),
            audio_track,
            quality,
            cache_file.clone(),
            output_codec.to_string(),
            audio_codecs_param.map(str::to_string),
        );
    }
    drop(guard);
    stream_from_segment(
        state,
        video,
        video_file,
        &cache_file,
        start_seconds,
        range_header,
        audio_track,
        quality,
        trace,
        user_agent,
        estimated_final_size,
        0,
        start_seconds,
        false,
        output_codec,
        audio_codecs_param,
        playback_key,
    )
    .await
}

fn segment_unavailable_response(
    retry_after: Option<&str>,
    current_size: i64,
    segment_start: f64,
) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(
            header::CONTENT_RANGE,
            format!("bytes */{}", current_size.max(0)),
        )
        .header("X-Stream-Origin", format!("{segment_start:.3}"));
    if let Some(retry) = retry_after {
        builder = builder.header(header::RETRY_AFTER, retry);
    }
    builder
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
}

struct ReaderGuard {
    segment_cache: Arc<SegmentCacheService>,
    file: PathBuf,
}

impl ReaderGuard {
    fn new(segment_cache: Arc<SegmentCacheService>, file: PathBuf) -> Self {
        segment_cache.acquire_reader(&file);
        Self {
            segment_cache,
            file,
        }
    }
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.segment_cache.release_reader(&self.file);
    }
}

struct TranscodeReleaseGuard {
    transcoding: Arc<TranscodingService>,
    video_id: i64,
    start_seconds: f64,
    audio_track_index: i64,
    quality_height: i64,
    codec_tag: String,
}

impl Drop for TranscodeReleaseGuard {
    fn drop(&mut self) {
        self.transcoding.release_transcode(
            self.video_id,
            self.start_seconds,
            self.audio_track_index,
            self.quality_height,
            Some(self.codec_tag.as_str()),
        );
    }
}

struct RestartMapGuard {
    segment_key: String,
}

impl Drop for RestartMapGuard {
    fn drop(&mut self) {
        remove_restart_flags(&self.segment_key);
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_from_segment(
    state: &AppState,
    video: &VideoRow,
    video_file: &Path,
    temp_file: &Path,
    start_seconds: f64,
    range_header: Option<&str>,
    audio_track_index: i64,
    quality_height: i64,
    trace: Option<&str>,
    user_agent: Option<&str>,
    estimated_final_size: i64,
    base_offset: i64,
    segment_start: f64,
    is_segment: bool,
    output_codec: &str,
    audio_codecs_param: Option<&str>,
    playback_key: Option<String>,
) -> Response {
    let video_id = video.id;
    let temp_name = file_name_string(temp_file);
    if let Some(trace_id) = trace.filter(|t| !t.trim().is_empty()) {
        info!(
            "[trace:{}] streamFromSegment: videoId={} start={}s segmentStart={}s baseOffset={} range={}",
            trace_id,
            video_id,
            start_seconds,
            segment_start,
            base_offset,
            truncate_header(range_header)
        );
    }
    let reader_guard = ReaderGuard::new(Arc::clone(&state.segment_cache), temp_file.to_path_buf());

    if state.transcoding.is_transcode_failed(
        video_id,
        segment_start,
        audio_track_index,
        quality_height,
        Some(output_codec),
    ) {
        warn!(
            "Transcode for segment {} already failed for video {} (segmentStart={}s, audio={}, quality={}, codec={}), returning 503",
            temp_name, video_id, segment_start, audio_track_index, quality_height, output_codec
        );
        state.transcoding.release_transcode(
            video_id,
            segment_start,
            audio_track_index,
            quality_height,
            Some(output_codec),
        );
        state.transcoding.delete_cache_file(temp_file).await;
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    if !state.transcoding.is_cache_file_complete(temp_file).await
        && !state.transcoding.is_cache_being_written(temp_file)
    {
        let writer_deadline =
            Instant::now() + Duration::from_millis(WRITER_REGISTRATION_DEADLINE_MS);
        loop {
            if state.transcoding.is_cache_being_written(temp_file)
                || state.transcoding.is_cache_file_complete(temp_file).await
            {
                break;
            }
            if Instant::now() >= writer_deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !state.transcoding.is_cache_being_written(temp_file)
            && !state.transcoding.is_cache_file_complete(temp_file).await
        {
            let current_size = tokio::fs::metadata(temp_file)
                .await
                .map(|m| m.len() as i64)
                .unwrap_or_else(|ioe| {
                    debug!(
                        "Could not read size of unwritten segment {}: {}",
                        temp_name, ioe
                    );
                    0
                });
            warn!(
                "No transcode writer for segment {} of video {} after {}ms - returning 503 so the client retries",
                temp_name, video_id, WRITER_REGISTRATION_DEADLINE_MS
            );
            drop(reader_guard);
            return segment_unavailable_response(Some("1"), current_size, segment_start);
        }
    }

    let wait_result = state
        .transcoding
        .wait_for_file(
            temp_file,
            65536,
            Some(video_id),
            segment_start,
            audio_track_index,
            quality_height,
            Some(output_codec),
        )
        .await;
    let file_length: i64 = match wait_result {
        Ok(()) => match tokio::fs::metadata(temp_file).await {
            Ok(meta) => meta.len() as i64,
            Err(e) => {
                error!("Cannot get size of temp file for video {}: {}", video_id, e);
                let current_size = 0i64;
                drop(reader_guard);
                return segment_unavailable_response(Some("1"), current_size, segment_start);
            }
        },
        Err(e) => {
            error!("Cannot get size of temp file for video {}: {}", video_id, e);
            let current_size = tokio::fs::metadata(temp_file)
                .await
                .map(|m| m.len() as i64)
                .unwrap_or_else(|size_ex| {
                    debug!(
                        "Could not read size of temp file {} after wait failure: {}",
                        temp_name, size_ex
                    );
                    0
                });
            drop(reader_guard);
            return segment_unavailable_response(Some("1"), current_size, segment_start);
        }
    };

    state
        .segment_cache
        .ensure_aac_config_normalized(temp_file)
        .await;

    let mut init_len: i64 = 0;
    if base_offset > 0 {
        let file_for_probe = temp_file.to_path_buf();
        let first_try = tokio::task::spawn_blocking(move || {
            segment_fmp4::first_fragment_offset(&file_for_probe)
        })
        .await;
        let init_result: Result<u64, String> = match first_try {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match init_result {
            Ok(v) => init_len = v as i64,
            Err(e) => {
                warn!(
                    "Cannot determine init segment length for {} (attempt 1): {}",
                    temp_name, e
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
                let file_for_probe = temp_file.to_path_buf();
                match tokio::task::spawn_blocking(move || {
                    segment_fmp4::first_fragment_offset(&file_for_probe)
                })
                .await
                {
                    Ok(Ok(v)) => init_len = v as i64,
                    Ok(Err(e2)) => {
                        error!(
                            "Cannot read init segment for {} after retry — refusing to serve corrupt stream: {}",
                            temp_name, e2
                        );
                        drop(reader_guard);
                        return plain(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Cannot read segment init data",
                        );
                    }
                    Err(e2) => {
                        error!(
                            "Cannot read init segment for {} after retry — refusing to serve corrupt stream: {}",
                            temp_name, e2
                        );
                        drop(reader_guard);
                        return plain(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Cannot read segment init data",
                        );
                    }
                }
            }
        }
        if init_len > base_offset {
            init_len = base_offset;
        }
    }
    let browser_total = (init_len + (file_length - base_offset)).max(0);

    let complete_at_start = state.transcoding.is_cache_file_complete(temp_file).await;
    let (start, mut end, open_ended_range) = parse_stream_range(
        range_header,
        browser_total,
        estimated_final_size,
        complete_at_start,
    );

    if complete_at_start && start >= browser_total {
        info!(
            "Client requested bytes {} >= total {} on completed segment {} — returning 416",
            start, browser_total, temp_name
        );
        state.transcoding.release_transcode(
            video_id,
            segment_start,
            audio_track_index,
            quality_height,
            Some(output_codec),
        );
        drop(reader_guard);
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{browser_total}"))
            .header(header::CONTENT_LENGTH, "0")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_TYPE, "video/mp4")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
    }

    let original_end = end;
    if end >= browser_total && start < browser_total {
        end = browser_total - 1;
    }
    if start > end {
        end = original_end;
    }

    let etag = if is_segment {
        hash_hex(&format!("{}|{:.3}", temp_name, segment_start))
    } else {
        hash_hex(&format!(
            "{}|{:.3}|{}|{}|{}",
            video.id, start_seconds, audio_track_index, quality_height, output_codec
        ))
    };
    debug!(
        "Stream: range {}-{} (len={}) for video {} (etag={})",
        start,
        end,
        end - start + 1,
        video_id,
        etag
    );

    let xcode_finished = state.transcoding.is_cache_file_complete(temp_file).await;
    let target_byte = if xcode_finished { end } else { start };
    let mut wait_target = if target_byte < init_len {
        target_byte + 1
    } else {
        base_offset + (target_byte - init_len) + 1
    };
    if !xcode_finished {
        wait_target += 1024 * 1024;
        wait_target = wait_target.min(file_length + 5 * 1024 * 1024);
    }
    if let Err(e) = state
        .transcoding
        .wait_for_file(
            temp_file,
            wait_target.max(1) as u64,
            Some(video_id),
            segment_start,
            audio_track_index,
            quality_height,
            Some(output_codec),
        )
        .await
    {
        error!(
            "Timeout waiting for requested byte range {}-{} for video {}: {}",
            start, end, video_id, e
        );
        state.transcoding.release_transcode(
            video_id,
            segment_start,
            audio_track_index,
            quality_height,
            Some(output_codec),
        );
        let current_size = tokio::fs::metadata(temp_file)
            .await
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        if state.transcoding.is_transcode_failed(
            video_id,
            segment_start,
            audio_track_index,
            quality_height,
            Some(output_codec),
        ) {
            info!(
                "Transcode failed for video {} (segmentStart={}s) while waiting for range {}-{} — deleting stale segment {}",
                video_id, segment_start, start, end, temp_name
            );
            state.transcoding.delete_cache_file(temp_file).await;
        }
        drop(reader_guard);
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(
                header::CONTENT_RANGE,
                format!(
                    "bytes */{}",
                    (init_len + (current_size - base_offset)).max(0)
                ),
            )
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
    }

    let transcode_finished = state.transcoding.is_cache_file_complete(temp_file).await;
    let grow_stream = open_ended_range && !transcode_finished && estimated_final_size > start;
    let relaunches = Arc::new(AtomicI32::new(0));

    let current_file_size: i64 = if transcode_finished {
        match tokio::fs::metadata(temp_file).await {
            Ok(meta) => meta.len() as i64,
            Err(e) => {
                error!(
                    "Segment {} not ready for range {}-{} for video {}: {}",
                    temp_name, start, end, video_id, e
                );
                drop(reader_guard);
                return Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .header(
                        header::CONTENT_RANGE,
                        format!(
                            "bytes */{}",
                            (init_len + (file_length - base_offset)).max(0)
                        ),
                    )
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
            }
        }
    } else {
        let start_file_byte = base_offset + (start - init_len).max(0);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut writer_gone_since: i64 = 0;
        let mut no_growth_since: i64 = 0;
        let mut last_complete: i64 = -1;
        let mut restart_pending = false;
        let complete_len: u64 = loop {
            let file_for_probe = temp_file.to_path_buf();
            let complete = match tokio::task::spawn_blocking(move || {
                segment_fmp4::complete_length(&file_for_probe)
            })
            .await
            {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    error!(
                        "Segment {} not ready for range {}-{} for video {}: {}",
                        temp_name, start, end, video_id, e
                    );
                    drop(reader_guard);
                    return Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .header(
                            header::CONTENT_RANGE,
                            format!(
                                "bytes */{}",
                                (init_len + (file_length - base_offset)).max(0)
                            ),
                        )
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
                }
                Err(e) => {
                    error!(
                        "Segment {} not ready for range {}-{} for video {}: {}",
                        temp_name, start, end, video_id, e
                    );
                    drop(reader_guard);
                    return Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .header(
                            header::CONTENT_RANGE,
                            format!(
                                "bytes */{}",
                                (init_len + (file_length - base_offset)).max(0)
                            ),
                        )
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
                }
            };
            if complete as i64 > start_file_byte {
                break complete;
            }
            if Instant::now() > deadline {
                let e = format!("Timeout waiting for fragment containing byte {start_file_byte}");
                error!(
                    "Segment {} not ready for range {}-{} for video {}: {}",
                    temp_name, start, end, video_id, e
                );
                drop(reader_guard);
                return Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .header(
                        header::CONTENT_RANGE,
                        format!(
                            "bytes */{}",
                            (init_len + (file_length - base_offset)).max(0)
                        ),
                    )
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
            }
            let being_written = is_writer_active(&state.transcoding, temp_file);
            if being_written {
                writer_gone_since = 0;
                restart_pending = false;
                if complete as i64 > last_complete {
                    last_complete = complete as i64;
                    no_growth_since = 0;
                } else if no_growth_since == 0 {
                    no_growth_since = now_ms();
                } else if now_ms() - no_growth_since > ZOMBIE_NO_GROWTH_MS {
                    warn!(
                        "Segment writer for video {} stalled (no growth for {}ms) while waiting for fragment — killing zombie and restarting transcode (segmentStart={}s)",
                        video_id, ZOMBIE_NO_GROWTH_MS, segment_start
                    );
                    let killed = state.transcoding.zombie_kill_writers(temp_file).await;
                    if killed > 0 {
                        restart_pending = true;
                        launch_segment_writer(
                            state,
                            &format!("zombie-restart-{video_id}"),
                            Some(ZOMBIE_RESTART_SETTLE_MS),
                            None,
                            video.clone(),
                            video_file.to_path_buf(),
                            segment_start,
                            user_agent.map(str::to_string),
                            audio_track_index,
                            quality_height,
                            temp_file.to_path_buf(),
                            output_codec.to_string(),
                            audio_codecs_param.map(str::to_string),
                        );
                    }
                    no_growth_since = 0;
                }
            } else {
                no_growth_since = 0;
                last_complete = complete as i64;
                if !restart_pending {
                    if writer_gone_since == 0 {
                        writer_gone_since = now_ms();
                    } else if now_ms() - writer_gone_since > WRITER_GONE_GRACE_MS {
                        let relaunched =
                            if relaunches.load(Ordering::SeqCst) < MAX_WRITER_RELAUNCHES {
                                ensure_segment_writer(
                                    state,
                                    video,
                                    video_file,
                                    temp_file,
                                    segment_start,
                                    user_agent,
                                    audio_track_index,
                                    quality_height,
                                    output_codec,
                                    audio_codecs_param,
                                    "writer gone before response headers",
                                )
                                .await
                            } else {
                                false
                            };
                        if relaunched {
                            relaunches.fetch_add(1, Ordering::SeqCst);
                            writer_gone_since = 0;
                        } else {
                            let e = format!(
                                "Writer gone for segment {}, fragment containing byte {} will never complete",
                                temp_name, start_file_byte
                            );
                            error!(
                                "Segment {} not ready for range {}-{} for video {}: {}",
                                temp_name, start, end, video_id, e
                            );
                            drop(reader_guard);
                            return Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .header(
                                    header::CONTENT_RANGE,
                                    format!(
                                        "bytes */{}",
                                        (init_len + (file_length - base_offset)).max(0)
                                    ),
                                )
                                .body(Body::empty())
                                .unwrap_or_else(|_| {
                                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                                });
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        complete_len as i64
    };
    let current_browser_total = (init_len + (current_file_size - base_offset)).max(0);
    let content_length: i64 = if start < current_browser_total {
        let adjusted_end = end.min(current_browser_total - 1);
        adjusted_end - start + 1
    } else {
        0
    };
    let has_discontinuity = state.transcoding.has_transcode_discontinuity(
        video_id,
        segment_start,
        audio_track_index,
        quality_height,
        Some(output_codec),
    );

    let final_start = start;
    let final_end = end;
    let final_base_offset = base_offset;
    let final_init_len = init_len;
    let range_request = range_header.is_some();

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let task_state = state.clone();
    let task_video = video.clone();
    let task_video_file = video_file.to_path_buf();
    let task_temp_file = temp_file.to_path_buf();
    let task_output_codec = output_codec.to_string();
    let task_audio_codecs_param = audio_codecs_param.map(str::to_string);
    let task_user_agent = user_agent.map(str::to_string);
    let task_playback_key = playback_key.clone();
    let task_estimated_final_size = estimated_final_size;
    let task_segment_start = segment_start;
    let task_relaunches = Arc::clone(&relaunches);
    let task_transcoding = Arc::clone(&state.transcoding);
    let task_transcode_guard = TranscodeReleaseGuard {
        transcoding: Arc::clone(&state.transcoding),
        video_id,
        start_seconds: segment_start,
        audio_track_index,
        quality_height,
        codec_tag: output_codec.to_string(),
    };
    tokio::spawn(async move {
        let _reader_guard = reader_guard;
        let _transcode_guard = task_transcode_guard;
        let state = task_state;
        let transcoding = task_transcoding;
        let video = task_video;
        let video_file = task_video_file;
        let temp_file = task_temp_file;
        let output_codec = task_output_codec;
        let audio_codecs_param = task_audio_codecs_param;
        let user_agent = task_user_agent;
        let playback_key = task_playback_key;
        let mut file = match tokio::fs::File::open(&temp_file).await {
            Ok(f) => f,
            Err(e) => {
                if !is_client_disconnect_message(&e.to_string()) {
                    error!(
                        "Streaming error for segment file of video {}: {}",
                        video_id, e
                    );
                }
                return;
            }
        };
        let mut remaining: Option<i64> = if grow_stream {
            Some((task_estimated_final_size - final_start).max(0))
        } else if range_request || transcode_finished {
            Some(content_length)
        } else {
            None
        };
        let registry = state.progressive_playback.clone();

        // Region 1: init segment prefix.
        let header_end = (final_init_len - 1).min(final_end);
        if final_start <= header_end {
            if let Err(e) = file.seek(SeekFrom::Start(final_start.max(0) as u64)).await {
                if !is_client_disconnect_message(&e.to_string()) {
                    error!(
                        "Streaming error for segment file of video {}: {}",
                        video_id, e
                    );
                }
                return;
            }
            let mut header_bytes = header_end - final_start + 1;
            while header_bytes > 0 && remaining != Some(0) {
                let mut read_size = 65536i64.min(header_bytes);
                if let Some(rem) = remaining {
                    read_size = read_size.min(rem);
                }
                if read_size <= 0 {
                    break;
                }
                let mut buf = vec![0u8; read_size as usize];
                match file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(Ok(Bytes::from(buf))).await.is_err() {
                            return;
                        }
                        registry.record_bytes(playback_key.as_deref(), n as u64);
                        header_bytes -= n as i64;
                        if let Some(rem) = remaining.as_mut() {
                            *rem -= n as i64;
                        }
                    }
                    Err(e) => {
                        if !is_client_disconnect_message(&e.to_string()) {
                            error!(
                                "Streaming error for segment file of video {}: {}",
                                video_id, e
                            );
                        }
                        return;
                    }
                }
            }
        }

        // Region 2: payload from baseOffset.
        let payload_start = final_start.max(final_init_len);
        if remaining != Some(0) && payload_start <= final_end {
            let seek_pos = final_base_offset + (payload_start - final_init_len);
            if let Err(e) = file.seek(SeekFrom::Start(seek_pos.max(0) as u64)).await {
                if !is_client_disconnect_message(&e.to_string()) {
                    error!(
                        "Streaming error for segment file of video {}: {}",
                        video_id, e
                    );
                }
                return;
            }
            let segment_key = file_name_string(&temp_file);
            let (restart_in_flight, restart_generation) = restart_flags(&segment_key);
            let _restart_guard = RestartMapGuard {
                segment_key: segment_key.clone(),
            };
            let mut no_growth_since: i64 = 0;
            loop {
                if remaining == Some(0) {
                    break;
                }
                let mut read_size = match remaining {
                    None => 65536i64,
                    Some(rem) => 65536i64.min(rem),
                };
                if grow_stream {
                    let file_for_probe = temp_file.clone();
                    let safe_boundary = match tokio::task::spawn_blocking(move || {
                        segment_fmp4::complete_length(&file_for_probe)
                    })
                    .await
                    {
                        Ok(Ok(v)) => v as i64,
                        Ok(Err(e)) => {
                            error!(
                                "Streaming error for segment file of video {}: {}",
                                video_id, e
                            );
                            return;
                        }
                        Err(e) => {
                            error!(
                                "Streaming error for segment file of video {}: {}",
                                video_id, e
                            );
                            return;
                        }
                    };
                    let safe_remaining = (safe_boundary - final_start).max(0);
                    let served = (task_estimated_final_size - final_start) - remaining.unwrap_or(0);
                    let safe_read = (safe_remaining - served).max(0);
                    read_size = read_size.min(safe_read);
                }
                let mut chunk: Option<Bytes> = None;
                if read_size > 0 {
                    let mut buf = vec![0u8; read_size as usize];
                    match file.read(&mut buf).await {
                        Ok(0) => {}
                        Ok(n) => {
                            buf.truncate(n);
                            chunk = Some(Bytes::from(buf));
                        }
                        Err(e) => {
                            if !is_client_disconnect_message(&e.to_string()) {
                                error!(
                                    "Streaming error for segment file of video {}: {}",
                                    video_id, e
                                );
                            }
                            return;
                        }
                    }
                }
                if let Some(bytes) = chunk {
                    let len = bytes.len();
                    if tx.send(Ok(bytes)).await.is_err() {
                        debug!(
                            "Client disconnected while streaming segment for video {}",
                            video_id
                        );
                        return;
                    }
                    registry.record_bytes(playback_key.as_deref(), len as u64);
                    no_growth_since = 0;
                    if let Some(rem) = remaining.as_mut() {
                        *rem -= len as i64;
                    }
                    continue;
                }
                // EOF / no safe bytes: consult writer state.
                let cache_complete = transcoding.is_cache_file_complete(&temp_file).await;
                if cache_complete {
                    debug!(
                        "Segment writer finished, stopping stream for video {}",
                        video_id
                    );
                    break;
                }
                let being_written = is_writer_active(&transcoding, &temp_file);
                if !being_written && !restart_in_flight.load(Ordering::SeqCst) {
                    let relaunched =
                        if task_relaunches.load(Ordering::SeqCst) < MAX_WRITER_RELAUNCHES {
                            ensure_segment_writer(
                                &state,
                                &video,
                                &video_file,
                                &temp_file,
                                task_segment_start,
                                user_agent.as_deref(),
                                audio_track_index,
                                quality_height,
                                &output_codec,
                                audio_codecs_param.as_deref(),
                                "reader reached the written prefix",
                            )
                            .await
                        } else {
                            false
                        };
                    if relaunched {
                        task_relaunches.fetch_add(1, Ordering::SeqCst);
                        no_growth_since = 0;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    if is_writer_active(&transcoding, &temp_file) {
                        no_growth_since = 0;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    warn!(
                        "Segment {} has no writer and could not be relaunched ({} attempt(s)) — ending stream for video {}",
                        file_name_string(&temp_file),
                        task_relaunches.load(Ordering::SeqCst),
                        video_id
                    );
                    break;
                }
                if !being_written {
                    no_growth_since = 0;
                } else if no_growth_since == 0 {
                    no_growth_since = now_ms();
                } else if now_ms() - no_growth_since > ZOMBIE_NO_GROWTH_MS {
                    warn!(
                        "Segment writer for video {} stalled (no growth for {}ms) — killing zombie and restarting transcode (segmentStart={}s)",
                        video_id, ZOMBIE_NO_GROWTH_MS, task_segment_start
                    );
                    let killed = transcoding.zombie_kill_writers(&temp_file).await;
                    if killed > 0 {
                        let generation = restart_generation.fetch_add(1, Ordering::SeqCst) + 1;
                        restart_in_flight.store(true, Ordering::SeqCst);
                        restart_segment_writer(
                            &state,
                            &video,
                            &video_file,
                            &temp_file,
                            task_segment_start,
                            user_agent.as_deref(),
                            audio_track_index,
                            quality_height,
                            Arc::clone(&restart_in_flight),
                            Arc::clone(&restart_generation),
                            generation,
                            &output_codec,
                            audio_codecs_param.as_deref(),
                        );
                    }
                    no_growth_since = 0;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });

    let origin_seconds =
        resolve_origin_seconds(temp_file, start_seconds, segment_start, base_offset).await;
    let cache_control = if transcode_finished {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let status = if range_request {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::CACHE_CONTROL, cache_control)
        .header("X-Stream-Origin", format!("{origin_seconds:.3}"))
        .header(header::ETAG, format!("\"{etag}\""));
    if transcode_finished || (range_request && !grow_stream) {
        builder = builder.header(header::CONTENT_LENGTH, content_length.to_string());
    }
    if range_request {
        if transcode_finished {
            let response_end = final_end.min(current_browser_total - 1);
            builder = builder.header(
                header::CONTENT_RANGE,
                format!("bytes {final_start}-{response_end}/{current_browser_total}"),
            );
        } else {
            let reported_size = current_browser_total
                .max(final_end + 1)
                .max(estimated_final_size);
            builder = builder.header(
                header::CONTENT_RANGE,
                format!(
                    "bytes {final_start}-{}/{reported_size}",
                    final_end.min(reported_size - 1)
                ),
            );
        }
    }
    if has_discontinuity {
        builder = builder.header("X-Stream-Discontinuity", "true");
    }
    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    builder
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_stream_range(
    range_header: Option<&str>,
    browser_total: i64,
    estimated_final_size: i64,
    complete: bool,
) -> (i64, i64, bool) {
    let mut start = 0i64;
    let mut end = browser_total - 1;
    let mut open_ended = false;
    let Some(rh) = range_header else {
        return (start, end, open_ended);
    };
    if !rh.starts_with("bytes=") {
        return (start, end, open_ended);
    }
    let range_value = rh[6..].trim();
    if let Some(suffix_str) = range_value.strip_prefix('-') {
        match suffix_str.trim().parse::<i64>() {
            Ok(suffix) => {
                start = (browser_total - suffix).max(0);
                end = browser_total - 1;
            }
            Err(e) => {
                warn!("Invalid Range header '{}': {}", rh, e);
                start = 0;
                end = browser_total - 1;
            }
        }
    } else {
        let parts: Vec<&str> = range_value.split('-').collect();
        match parts.first().and_then(|p| p.trim().parse::<i64>().ok()) {
            Some(s) => {
                start = s;
                if parts.len() > 1 && !parts[1].trim().is_empty() {
                    match parts[1].trim().parse::<i64>() {
                        Ok(e) => end = e,
                        Err(e) => {
                            warn!("Invalid Range header '{}': {}", rh, e);
                            start = 0;
                            end = browser_total - 1;
                            return (start, end, false);
                        }
                    }
                } else {
                    open_ended = true;
                    if complete || estimated_final_size <= start {
                        end = browser_total - 1;
                    } else {
                        end = estimated_final_size - 1;
                    }
                }
            }
            None => {
                warn!("Invalid Range header '{}': invalid start", rh);
                start = 0;
                end = browser_total - 1;
            }
        }
    }
    (start, end, open_ended)
}

async fn resolve_origin_seconds(
    segment_file: &Path,
    start_seconds: f64,
    segment_start: f64,
    base_offset: i64,
) -> f64 {
    if base_offset <= 0 {
        return segment_start;
    }
    let file_for_probe = segment_file.to_path_buf();
    match tokio::task::spawn_blocking(move || {
        segment_fmp4::fragment_time_at(&file_for_probe, base_offset as u64)
    })
    .await
    {
        Ok(Ok(rel)) if rel >= 0.0 => segment_start + rel,
        Ok(Ok(_)) => start_seconds,
        Ok(Err(e)) => {
            debug!(
                "Could not resolve fragment time at offset {} in {}: {}",
                base_offset,
                file_name_string(segment_file),
                e
            );
            start_seconds
        }
        Err(e) => {
            debug!(
                "Could not resolve fragment time at offset {} in {}: {}",
                base_offset,
                file_name_string(segment_file),
                e
            );
            start_seconds
        }
    }
}

// ── Writer launch / restart / ensure ───────────────────────────────────

struct WriterRestartGuard {
    inflight: Arc<AtomicBool>,
    generation: Arc<AtomicI32>,
    expected: i32,
}

struct WriterLaunchGuard {
    transcoding: Arc<TranscodingService>,
    video_id: i64,
    segment_start: f64,
    audio_track_index: i64,
    quality_height: i64,
    output_codec: String,
    cache_key: String,
    post_launch: Option<WriterRestartGuard>,
}

impl Drop for WriterLaunchGuard {
    fn drop(&mut self) {
        if let Some(post) = self.post_launch.take()
            && post.generation.load(Ordering::SeqCst) == post.expected
        {
            post.inflight.store(false, Ordering::SeqCst);
        }
        self.transcoding.release_transcode(
            self.video_id,
            self.segment_start,
            self.audio_track_index,
            self.quality_height,
            Some(self.output_codec.as_str()),
        );
        mark_launch_finished(&self.cache_key);
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_segment_writer(
    state: &AppState,
    _thread_name: &str,
    pre_launch_delay_ms: Option<u64>,
    post_launch: Option<WriterRestartGuard>,
    video: VideoRow,
    video_file: PathBuf,
    segment_start: f64,
    user_agent: Option<String>,
    audio_track_index: i64,
    quality_height: i64,
    cache_file: PathBuf,
    output_codec: String,
    audio_codecs_param: Option<String>,
) {
    let cache_key = normalized_abs_string(&cache_file);
    mark_launch_started(&cache_key);
    let task_state = state.clone();
    let transcoding = task_state.transcoding.clone();
    tokio::spawn(async move {
        let _launch_guard = WriterLaunchGuard {
            transcoding: Arc::clone(&transcoding),
            video_id: video.id,
            segment_start,
            audio_track_index,
            quality_height,
            output_codec: output_codec.clone(),
            cache_key: cache_key.clone(),
            post_launch,
        };
        if let Some(delay) = pre_launch_delay_ms {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if output_codec == CODEC_COPY {
            let can_copy_audio = transcoding.can_copy_audio_for_client(
                &video,
                user_agent.as_deref(),
                audio_codecs_param.as_deref(),
            );
            if !can_copy_audio {
                let _ = task_state
                    .video_conversion
                    .start_audio_remux_if_needed(&task_state, video.id)
                    .await;
            }
        }
        match transcoding
            .stream_remuxed_mkv(
                &video,
                &video_file,
                segment_start,
                user_agent.as_deref(),
                None,
                audio_track_index,
                quality_height,
                Some(cache_file.as_path()),
                Some(output_codec.as_str()),
                audio_codecs_param.as_deref(),
            )
            .await
        {
            Ok(()) => {}
            Err(e) => {
                if is_client_disconnect_message(&e) {
                    debug!(
                        "Background transcode for video {} ended after client disconnect: {}",
                        video.id, e
                    );
                } else {
                    error!("Background transcode for video {} failed: {}", video.id, e);
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn restart_segment_writer(
    state: &AppState,
    video: &VideoRow,
    video_file: &Path,
    cache_file: &Path,
    segment_start: f64,
    user_agent: Option<&str>,
    audio_track_index: i64,
    quality_height: i64,
    restart_in_flight: Arc<AtomicBool>,
    restart_generation: Arc<AtomicI32>,
    generation: i32,
    output_codec: &str,
    audio_codecs_param: Option<&str>,
) {
    let post = Some(WriterRestartGuard {
        inflight: restart_in_flight,
        generation: restart_generation,
        expected: generation,
    });
    launch_segment_writer(
        state,
        &format!("zombie-restart-{}", video.id),
        Some(ZOMBIE_RESTART_SETTLE_MS),
        post,
        video.clone(),
        video_file.to_path_buf(),
        segment_start,
        user_agent.map(str::to_string),
        audio_track_index,
        quality_height,
        cache_file.to_path_buf(),
        output_codec.to_string(),
        audio_codecs_param.map(str::to_string),
    );
}

#[allow(clippy::too_many_arguments)]
async fn ensure_segment_writer(
    state: &AppState,
    video: &VideoRow,
    video_file: &Path,
    cache_file: &Path,
    segment_start: f64,
    user_agent: Option<&str>,
    audio_track_index: i64,
    quality_height: i64,
    output_codec: &str,
    audio_codecs_param: Option<&str>,
    reason: &str,
) -> bool {
    if tokio::fs::metadata(cache_file).await.is_err() {
        return false;
    }
    if state.transcoding.is_cache_file_complete(cache_file).await {
        return false;
    }
    if launch_in_flight(cache_file) {
        return true;
    }
    if state.transcoding.is_cache_being_written(cache_file) {
        return false;
    }
    let segment_key = file_name_string(cache_file);
    let (restart_in_flight, restart_generation) = restart_flags(&segment_key);
    if restart_in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return true;
    }
    let generation = restart_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let lock = segment_lock(cache_file);
    let _guard = lock.lock().await;
    if launch_in_flight(cache_file) {
        return true;
    }
    if state.transcoding.is_cache_being_written(cache_file) {
        // Preserve Java quirk: the stale restart engine entry was never
        // actually cleared while waiting for the lock; clear it so future
        // relaunches keep working.
        if restart_generation.load(Ordering::SeqCst) == generation {
            restart_in_flight.store(false, Ordering::SeqCst);
        }
        return false;
    }
    info!(
        "Segment {} has no writer while serving video {} ({}), relaunching from {}s to resume its prefix",
        segment_key, video.id, reason, segment_start
    );
    restart_segment_writer(
        state,
        video,
        video_file,
        cache_file,
        segment_start,
        user_agent,
        audio_track_index,
        quality_height,
        restart_in_flight,
        restart_generation,
        generation,
        output_codec,
        audio_codecs_param,
    );
    true
}

// ── Direct file streaming ──────────────────────────────────────────────

async fn stream_direct_file(
    state: &AppState,
    video_file: &Path,
    range_header: Option<&str>,
    trace: Option<&str>,
    playback_key: Option<String>,
) -> Response {
    let name = file_name_string(video_file);
    if let Some(trace_id) = trace.filter(|t| !t.trim().is_empty()) {
        info!(
            "[trace:{}] streamDirectFile: file={} range={}",
            trace_id,
            name,
            truncate_header(range_header)
        );
    }
    let file_length = match tokio::fs::metadata(video_file).await {
        Ok(meta) => meta.len() as i64,
        Err(e) => {
            error!("Streaming error for {}: {}", video_file.display(), e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let mut start = 0i64;
    let mut end = file_length - 1;
    if let Some(rh) = range_header
        && rh.starts_with("bytes=")
    {
        match parse_direct_range(rh, file_length) {
            Ok((s, e)) => {
                start = s;
                end = e;
            }
            Err(()) => {
                return streaming_range_not_satisfiable(file_length, stream_mime_type(&name));
            }
        }
    }
    if start >= file_length {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{file_length}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
    }
    let content_length = end - start + 1;
    let mime_type = stream_mime_type(&name);
    let mut file = match tokio::fs::File::open(video_file).await {
        Ok(f) => f,
        Err(e) => {
            if !is_client_disconnect_message(&e.to_string()) {
                error!("Streaming error for {}: {}", video_file.display(), e);
            }
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if start > 0
        && let Err(e) = file.seek(SeekFrom::Start(start as u64)).await
    {
        if !is_client_disconnect_message(&e.to_string()) {
            error!("Streaming error for {}: {}", video_file.display(), e);
        }
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let registry = state.progressive_playback.clone();
    let error_path = video_file.display().to_string();
    let stream =
        ReaderStream::with_capacity(file.take(content_length as u64), 65536).map(move |item| {
            match &item {
                Ok(bytes) => registry.record_bytes(playback_key.as_deref(), bytes.len() as u64),
                Err(e) => {
                    if !is_client_disconnect_message(&e.to_string()) {
                        error!("Streaming error for {}: {}", error_path, e);
                    }
                }
            }
            item
        });
    let status = if range_header.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, mime_type)
        .header(header::CONTENT_LENGTH, content_length.to_string())
        .header(header::CACHE_CONTROL, "public, max-age=86400, immutable");
    if range_header.is_some() {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{file_length}"),
        );
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn streaming_range_not_satisfiable(file_length: i64, mime: &str) -> Response {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(header::CONTENT_RANGE, format!("bytes */{file_length}"))
        .header(header::CONTENT_LENGTH, "0")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, mime)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response())
}

fn parse_direct_range(header_value: &str, file_length: i64) -> Result<(i64, i64), ()> {
    let value = header_value[6..].trim();
    let (start, mut end) = if let Some(suffix_str) = value.strip_prefix('-') {
        match suffix_str.trim().parse::<i64>() {
            Ok(suffix) => ((file_length - suffix).max(0), file_length - 1),
            Err(e) => {
                warn!("Invalid Range header '{}': {}", header_value, e);
                return Ok((0, file_length - 1));
            }
        }
    } else {
        let parts: Vec<&str> = value.split('-').collect();
        match parts.first().and_then(|p| p.trim().parse::<i64>().ok()) {
            Some(s) => {
                let end = if parts.len() > 1 && !parts[1].trim().is_empty() {
                    match parts[1].trim().parse::<i64>() {
                        Ok(e) => e,
                        Err(e) => {
                            warn!("Invalid Range header '{}': {}", header_value, e);
                            return Ok((0, file_length - 1));
                        }
                    }
                } else {
                    file_length - 1
                };
                (s, end)
            }
            None => {
                warn!("Invalid Range header '{}': invalid start", header_value);
                return Ok((0, file_length - 1));
            }
        }
    };
    if end >= file_length {
        end = file_length - 1;
    }
    if start > end {
        return Err(());
    }
    Ok((start, end))
}

// ── Download ───────────────────────────────────────────────────────────

fn parse_download_range(range_header: Option<&str>, len: i64) -> Result<(i64, i64), ()> {
    let mut start = 0i64;
    let mut end = len - 1;
    let Some(header_value) = range_header.filter(|v| v.starts_with("bytes=")) else {
        return Ok((start, end));
    };
    let value = header_value[6..].trim();
    if let Some(suffix) = value.strip_prefix('-') {
        match suffix.trim().parse::<i64>() {
            Ok(s) => {
                start = (len - s).max(0);
                end = len - 1;
            }
            Err(e) => {
                warn!(
                    "Invalid Range header '{}' for download: {}",
                    header_value, e
                );
                return Ok((0, len - 1));
            }
        }
    } else {
        let mut parts = value.splitn(2, '-');
        let first = parts.next().unwrap_or("").trim().to_string();
        let second = parts
            .next()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        match first.parse::<i64>() {
            Ok(s) => {
                start = s;
                if !second.is_empty() {
                    match second.parse::<i64>() {
                        Ok(e) => end = e,
                        Err(e) => {
                            warn!(
                                "Invalid Range header '{}' for download: {}",
                                header_value, e
                            );
                            return Ok((0, len - 1));
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    "Invalid Range header '{}' for download: {}",
                    header_value, e
                );
                return Ok((0, len - 1));
            }
        }
    }
    if end >= len {
        end = len - 1;
    }
    if start > end {
        return Err(());
    }
    Ok((start, end))
}

/// `GET /api/video/download/{videoId}` — file download with Range support.
pub async fn download_video(
    State(state): State<AppState>,
    AxPath(target): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    // JAX-RS matches `{videoId:[0-9]+}`, so non-numeric paths are 404 rather
    // than a 400 path-extraction error.
    if target.is_empty() || !target.bytes().all(|b| b.is_ascii_digit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(video_id) = target.parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if video_id <= 0 {
        return plain(StatusCode::BAD_REQUEST, "Invalid video ID");
    }
    let Ok(Some(video)) = video_repo::find_video(&state.video_db, video_id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let library_path = match video_library_path_raw(&state).await {
        Some(p) if !p.trim().is_empty() => p,
        _ => {
            error!("Video library path is not configured.");
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Video library path not configured.",
            );
        }
    };
    let Some(video_path) = video.path.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let file = resolve_file_path(&library_path, &video_path);
    let meta = match tokio::fs::metadata(&file).await {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            warn!("Video file not found for download: {}", file.display());
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            warn!(
                "Video file not found for download: {} ({})",
                file.display(),
                e
            );
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let file_length = meta.len() as i64;
    let raw_name = file_name_string(&file);
    let mime_type = download_mime_type(&raw_name);
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let is_range_request = range_header
        .map(|v| v.starts_with("bytes="))
        .unwrap_or(false);
    let (start, end) = match parse_download_range(range_header, file_length) {
        Ok(pair) => pair,
        Err(()) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{file_length}"))
                .header(header::CONTENT_LENGTH, "0")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_TYPE, mime_type)
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        }
    };
    if start >= file_length && file_length > 0 {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{file_length}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
    }
    let content_length = (end - start + 1).max(0);
    let safe_filename = raw_name.replace('"', "");
    let encoded = percent_encode_filename(&safe_filename);
    let content_disposition =
        format!("attachment; filename=\"{safe_filename}\"; filename*=UTF-8''{encoded}");
    info!(
        "[DOWNLOAD] videoId={} file={} range={} length={}",
        video_id,
        safe_filename,
        range_header.unwrap_or("full"),
        file_length
    );
    let status = if is_range_request {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut file_handle = match tokio::fs::File::open(&file).await {
        Ok(f) => f,
        Err(e) => {
            error!("Download open failed for {}: {}", file.display(), e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if start > 0
        && let Err(e) = file_handle.seek(SeekFrom::Start(start as u64)).await
    {
        error!("Download seek failed for {}: {}", file.display(), e);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let stream = ReaderStream::with_capacity(file_handle.take(content_length as u64), 64 * 1024);
    let mut builder = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, mime_type)
        .header(header::CONTENT_LENGTH, content_length.to_string())
        .header(header::CONTENT_DISPOSITION, content_disposition)
        .header(header::CACHE_CONTROL, "private, max-age=0, must-revalidate");
    if is_range_request {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{file_length}"),
        );
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Java `URLEncoder.encode(name, UTF_8).replace("+", "%20")`.
fn percent_encode_filename(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(*b as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_range_parser_matches_java() {
        assert_eq!(parse_direct_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_direct_range("bytes=100-", 1000), Ok((100, 999)));
        assert_eq!(parse_direct_range("bytes=-50", 1000), Ok((950, 999)));
        assert_eq!(parse_direct_range("bytes=-5000", 1000), Ok((0, 999)));
        assert_eq!(parse_direct_range("bytes=900-5000", 1000), Ok((900, 999)));
        assert_eq!(parse_direct_range("bytes=500-100", 1000), Err(()));
        assert_eq!(parse_direct_range("bytes=abc", 1000), Ok((0, 999)));
    }

    #[test]
    fn stream_range_parser_handles_open_ended_growing_segments() {
        // Complete segment: open-ended clamps to actual total.
        let (s, e, open) = parse_stream_range(Some("bytes=100-"), 500, 900, true);
        assert_eq!((s, e, open), (100, 499, true));
        // Growing segment: open-ended extends to estimated size.
        let (s, e, open) = parse_stream_range(Some("bytes=100-"), 500, 900, false);
        assert_eq!((s, e, open), (100, 899, true));
        // Estimated size below start falls back to current total.
        let (s, e, open) = parse_stream_range(Some("bytes=1000-"), 500, 900, false);
        assert_eq!((s, e, open), (1000, 499, true));
        // Explicit end clamped later by caller, parser returns raw end.
        let (s, e, open) = parse_stream_range(Some("bytes=0-1"), 500, 900, false);
        assert_eq!((s, e, open), (0, 1, false));
        // Suffix range.
        let (s, e, open) = parse_stream_range(Some("bytes=-100"), 500, 900, false);
        assert_eq!((s, e, open), (400, 499, false));
        // Invalid numeric end resets full range.
        let (s, e, open) = parse_stream_range(Some("bytes=10-xx"), 500, 900, false);
        assert_eq!((s, e, open), (0, 499, false));
        // Non-bytes header ignored.
        let (s, e, open) = parse_stream_range(Some("items=0-1"), 500, 900, false);
        assert_eq!((s, e, open), (0, 499, false));
    }

    #[test]
    fn truthy_and_hash_helpers_match_java() {
        for yes in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(is_truthy(Some(yes)), "expected truthy for {yes}");
        }
        for no in ["0", "false", "", "off", "no"] {
            assert!(!is_truthy(Some(no)), "expected falsy for {no}");
        }
        assert!(!is_truthy(None));
        // Integer.toHexString(1) == "1"; negative wraps to unsigned hex.
        assert_eq!(hash_hex("hello"), format!("{:x}", 99162322u32));
        assert_eq!(hash_hex(""), "0");
    }

    #[test]
    fn stream_session_key_formats_start_three_decimals() {
        assert_eq!(stream_session_key(7, 10.5, -1, 720), "7|10.500|-1|720");
        assert_eq!(stream_session_key(7, 0.0, 0, 0), "7|0.000|0|0");
    }

    #[test]
    fn client_disconnect_message_detection() {
        assert!(is_client_disconnect_message("write error: Broken pipe"));
        assert!(is_client_disconnect_message("Connection reset by peer"));
        assert!(!is_client_disconnect_message(
            "FFmpeg transcoding failed with code 1"
        ));
    }
}
