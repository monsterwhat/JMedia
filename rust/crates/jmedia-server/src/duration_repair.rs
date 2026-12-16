//! Video duration repair pass — port of `VideoDurationRepairService` and the
//! `MediaAnalysisService.repairDurationIfStretched` probe logic.
//!
//! Routes:
//!  - `POST /api/video/manage/maintenance/repair-durations?series=` (admin)
//!  - `GET  /api/video/manage/maintenance/repair-durations` (admin)
//!
//! Re-probes videos in the background and corrects stored durations whose
//! container length is stretched by subtitle/attachment tails (> 30s past the
//! last video packet). One pass at a time; `start` returns `{started:false}`
//! while a pass is running.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::Utc;
use jmedia_db::video_repo;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::process::Command;
use tracing::{error, info, warn};

use crate::AppState;
use crate::middleware::AuthContext;
use crate::transcoding_service::TranscodingService;

const MEDIA_END_WINDOW_SECONDS: f64 = 60.0;
const PROBE_TIMEOUT_SECS: u64 = 30;
const REPAIR_YIELD_ACTIVE_MS: u64 = 2000;
const REPAIR_YIELD_IDLE_MS: u64 = 50;

/// Java `VideoDurationRepairService.runPass`: sleep 2s while an FFmpeg
/// transcode is active, otherwise 50ms.
fn repair_yield_ms(active_transcodes: usize) -> u64 {
    if active_transcodes > 0 {
        REPAIR_YIELD_ACTIVE_MS
    } else {
        REPAIR_YIELD_IDLE_MS
    }
}

type Q = std::collections::HashMap<String, String>;

pub struct DurationRepairService {
    running: AtomicBool,
    processed: AtomicI64,
    repaired: AtomicI64,
    total: AtomicI64,
    state: Mutex<String>,
    started_at: AtomicI64,
}

impl Default for DurationRepairService {
    fn default() -> Self {
        Self::new()
    }
}

impl DurationRepairService {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            processed: AtomicI64::new(0),
            repaired: AtomicI64::new(0),
            total: AtomicI64::new(0),
            state: Mutex::new("idle".to_string()),
            started_at: AtomicI64::new(0),
        }
    }

    fn set_state(&self, value: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *st = value.to_string();
    }

    fn state_string(&self) -> String {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Starts a pass in the background. Returns `false` when one is running.
    pub fn start(
        self: &Arc<Self>,
        pool: SqlitePool,
        series_title: Option<String>,
        transcoding: Arc<TranscodingService>,
    ) -> bool {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let series = series_title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.processed.store(0, Ordering::SeqCst);
        self.repaired.store(0, Ordering::SeqCst);
        self.total.store(0, Ordering::SeqCst);
        self.started_at
            .store(Utc::now().timestamp_millis(), Ordering::SeqCst);
        self.set_state("running");
        let svc = self.clone();
        tokio::spawn(async move {
            svc.run_pass(pool, series, transcoding).await;
        });
        true
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> Value {
        json!({
            "state": self.state_string(),
            "processed": self.processed.load(Ordering::SeqCst),
            "repaired": self.repaired.load(Ordering::SeqCst),
            "total": self.total.load(Ordering::SeqCst),
        })
    }

    async fn run_pass(
        self: Arc<Self>,
        pool: SqlitePool,
        series: Option<String>,
        transcoding: Arc<TranscodingService>,
    ) {
        let result: Result<(), String> = async {
            let ids = video_repo::list_duration_repair_video_ids(&pool, series.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            self.total.store(ids.len() as i64, Ordering::SeqCst);
            info!(
                "Duration repair: checking {} videos{}",
                ids.len(),
                series
                    .as_deref()
                    .map(|s| format!(" for series '{s}'"))
                    .unwrap_or_default()
            );
            for id in ids {
                // Yield to playback (Java sleeps 2s when transcoding, else 50ms).
                let yield_ms = repair_yield_ms(transcoding.get_active_transcode_count());
                tokio::time::sleep(StdDuration::from_millis(yield_ms)).await;
                match repair_duration_if_stretched(&pool, id).await {
                    Ok(true) => {
                        self.repaired.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(false) => {}
                    Err(e) => warn!("Duration repair failed for video {}: {}", id, e),
                }
                let done = self.processed.fetch_add(1, Ordering::SeqCst) + 1;
                if done % 100 == 0 {
                    info!(
                        "Duration repair progress: {}/{} ({} corrected)",
                        done,
                        self.total.load(Ordering::SeqCst),
                        self.repaired.load(Ordering::SeqCst)
                    );
                }
            }
            self.set_state("done");
            let elapsed_secs =
                (Utc::now().timestamp_millis() - self.started_at.load(Ordering::SeqCst)) / 1000;
            info!(
                "Duration repair finished: {}/{} checked, {} corrected in {}s",
                self.processed.load(Ordering::SeqCst),
                self.total.load(Ordering::SeqCst),
                self.repaired.load(Ordering::SeqCst),
                elapsed_secs
            );
            Ok(())
        }
        .await;
        if let Err(e) = result {
            self.set_state("failed");
            error!("Duration repair aborted: {}", e);
        }
        self.running.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- probing

fn json_number_or_string(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

/// Duration of the first video stream (`streams[].duration`), 0 when absent.
fn first_video_stream_seconds(root: &Value) -> f64 {
    let Some(streams) = root.get("streams").and_then(Value::as_array) else {
        return 0.0;
    };
    for stream in streams {
        let codec_type = stream
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if codec_type != "video" {
            continue;
        }
        // Only the first video stream speaks for the file.
        return stream
            .get("duration")
            .filter(|d| !d.is_null())
            .and_then(json_number_or_string)
            .unwrap_or(0.0);
    }
    0.0
}

async fn probe_media(path: &Path) -> Option<Value> {
    let cmd = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(StdDuration::from_secs(PROBE_TIMEOUT_SECS), cmd).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            error!("Error probing media {}: {}", path.display(), e);
            return None;
        }
        Err(_) => {
            error!("FFprobe timed out for: {}", path.display());
            return None;
        }
    };
    if !output.status.success() {
        error!(
            "FFprobe failed for: {} with exit code {:?}",
            path.display(),
            output.status.code()
        );
        return None;
    }
    match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(v) => Some(v),
        Err(e) => {
            error!("Error probing media {}: {}", path.display(), e);
            None
        }
    }
}

async fn probe_last_video_packet_seconds(path: &Path, from_seconds: f64) -> f64 {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=pts_time",
    ]);
    if from_seconds > 0.0 {
        cmd.arg("-read_intervals")
            .arg((from_seconds.round() as i64).to_string());
    }
    cmd.args(["-of", "csv=p=0"]).arg(path).kill_on_drop(true);
    let output = match tokio::time::timeout(
        StdDuration::from_secs(PROBE_TIMEOUT_SECS),
        cmd.output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            warn!(
                "Could not determine media end for {}: {}",
                path.display(),
                e
            );
            return 0.0;
        }
        Err(_) => {
            warn!(
                "Media-end probe timed out for: {} (from {}s)",
                path.display(),
                from_seconds.round() as i64
            );
            return 0.0;
        }
    };
    if !output.status.success() {
        return 0.0;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines().rev() {
        let v = line.trim();
        if v.is_empty() {
            continue;
        }
        if let Ok(n) = v.parse::<f64>() {
            return n;
        }
    }
    0.0
}

async fn media_end_seconds(path: &Path, reference_seconds: f64) -> f64 {
    let from = (reference_seconds - MEDIA_END_WINDOW_SECONDS).max(0.0);
    let mut end = probe_last_video_packet_seconds(path, from).await;
    if end <= 0.0 && from > 0.0 {
        end = probe_last_video_packet_seconds(path, (reference_seconds * 0.25).max(0.0)).await;
    }
    end
}

/// `MediaAnalysisService.resolveEffectiveDuration` (probing variant).
async fn resolve_effective_duration(root: &Value, path: &Path, container_seconds: f64) -> f64 {
    if container_seconds <= 0.0 {
        return container_seconds;
    }
    let stream_seconds = first_video_stream_seconds(root);
    if stream_seconds > 0.0 && (container_seconds - stream_seconds).abs() <= 30.0 {
        return container_seconds;
    }
    let reference_end = if stream_seconds > 0.0 {
        container_seconds.min(stream_seconds)
    } else {
        container_seconds
    };
    let media_end = media_end_seconds(path, reference_end).await;
    if media_end <= 0.0 {
        return container_seconds;
    }
    if container_seconds - media_end > 30.0 {
        warn!(
            "Container duration for {} is {}s but the media ends at {}s \
             (subtitle/attachment tail); using the media end",
            path.display(),
            container_seconds.round() as i64,
            media_end.round() as i64
        );
        return media_end;
    }
    container_seconds
}

/// `MediaAnalysisService.repairDurationIfStretched`.
pub async fn repair_duration_if_stretched(
    pool: &SqlitePool,
    video_id: i64,
) -> Result<bool, sqlx::Error> {
    let Some(video) = video_repo::find_video(pool, video_id).await? else {
        return Ok(false);
    };
    let Some(path_str) = video.path.clone().filter(|p| !p.trim().is_empty()) else {
        return Ok(false);
    };
    if video.duration <= 0 {
        return Ok(false);
    }
    let path = Path::new(&path_str);
    let stored = video.duration as f64 / 1000.0;
    let Some(root) = probe_media(path).await else {
        return Ok(false);
    };
    let effective = resolve_effective_duration(&root, path, stored).await;
    if effective <= 0.0 || stored - effective <= 30.0 {
        return Ok(false);
    }
    if let Some(mut current) = video_repo::find_video(pool, video_id).await? {
        current.duration = (effective * 1000.0).round() as i64;
        video_repo::update_video(pool, &current).await?;
    }
    info!(
        "Duration repaired for {} (id={}): {}s -> {}s",
        path_str,
        video_id,
        stored.round() as i64,
        effective.round() as i64
    );
    Ok(true)
}

// ---------------------------------------------------------------- handlers

fn admin_only(ctx: &AuthContext) -> Option<Response> {
    if ctx.is_admin {
        None
    } else {
        Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Admin access required" })),
            )
                .into_response(),
        )
    }
}

/// `POST /api/video/manage/maintenance/repair-durations?series=`
pub async fn start_duration_repair(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(q): Query<Q>,
) -> Response {
    if let Some(resp) = admin_only(&ctx) {
        return resp;
    }
    let series = q.get("series").cloned();
    let started =
        state
            .duration_repair
            .start(state.video_db.clone(), series, state.transcoding.clone());
    Json(json!({ "started": started })).into_response()
}

/// `GET /api/video/manage/maintenance/repair-durations`
pub async fn get_duration_repair_status(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if let Some(resp) = admin_only(&ctx) {
        return resp;
    }
    Json(state.duration_repair.status()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_video_stream_duration_handles_strings_numbers_and_gaps() {
        let root = json!({
            "streams": [
                {"codec_type": "audio", "duration": "99.0"},
                {"codec_type": "video", "duration": "42.5"},
                {"codec_type": "video", "duration": "1000.0"}
            ]
        });
        assert_eq!(first_video_stream_seconds(&root), 42.5);

        let numeric = json!({"streams": [{"codec_type": "video", "duration": 12.25}]});
        assert_eq!(first_video_stream_seconds(&numeric), 12.25);

        let missing = json!({"streams": [{"codec_type": "video"}]});
        assert_eq!(first_video_stream_seconds(&missing), 0.0);

        let none = json!({});
        assert_eq!(first_video_stream_seconds(&none), 0.0);
    }

    #[test]
    fn repair_yield_matches_java_active_and_idle_sleeps() {
        assert_eq!(repair_yield_ms(0), 50);
        assert_eq!(repair_yield_ms(1), 2000);
        assert_eq!(repair_yield_ms(4), 2000);
    }

    #[test]
    fn new_service_starts_idle_with_zero_counters() {
        let svc = DurationRepairService::new();
        assert!(!svc.is_running());
        let s = svc.status();
        assert_eq!(s["state"], "idle");
        assert_eq!(s["processed"], 0);
        assert_eq!(s["repaired"], 0);
        assert_eq!(s["total"], 0);
    }
}
