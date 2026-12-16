//! Parakeet TDT / NLLB sidecar wrapper (port of `Services/ParakeetService.java`).
//!
//! The Python model runs out-of-process via the bundled `run_parakeet.py`
//! (extracted to `<JMEDIA home>/scripts/run_parakeet.py`), reading progress lines
//! (`PROGRESS:`, `STAGE:`, `DEVICE:`, `PARAKEET:`, `ERROR:`, `WARN:`) from the
//! merged stdout/stderr stream. Single-video generation/translation updates the
//! pollable generation state; batch jobs pass a progress callback and do not.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SubtitleTrackRow, VideoRow};
use serde::Serialize;
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

const EMBEDDED_SCRIPT: &str = include_str!("../assets/scripts/run_parakeet.py");
const ALLOWED_SUBTITLE_EXTENSIONS: &[&str] = &[".srt", ".vtt", ".ass", ".ssa", ".sub", ".idx"];
const VIDEO_CONTAINER_EXTENSIONS: &[&str] = &[
    ".mp4", ".mkv", ".avi", ".webm", ".ts", ".mov", ".m4v", ".flv", ".wmv", ".mpg", ".mpeg",
];
const PYTHON_VARIANTS_WIN: &[&str] = &["python", "py", "python3", "python3.13"];
const PYTHON_VARIANTS_UNIX: &[&str] = &[
    "python3",
    "python",
    "python3.13",
    "python3.12",
    "python3.11",
];

pub const LANGUAGES: &[(&str, &str)] = &[
    ("bg", "Bulgarian"),
    ("hr", "Croatian"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("nl", "Dutch"),
    ("en", "English"),
    ("et", "Estonian"),
    ("fi", "Finnish"),
    ("fr", "French"),
    ("de", "German"),
    ("el", "Greek"),
    ("hu", "Hungarian"),
    ("it", "Italian"),
    ("lv", "Latvian"),
    ("lt", "Lithuanian"),
    ("mt", "Maltese"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("es", "Spanish"),
    ("sv", "Swedish"),
    ("uk", "Ukrainian"),
    ("ja", "Japanese"),
    ("zh", "Chinese"),
    ("ko", "Korean"),
    ("ar", "Arabic"),
    ("hi", "Hindi"),
    ("tr", "Turkish"),
    ("no", "Norwegian"),
    ("th", "Thai"),
    ("vi", "Vietnamese"),
    ("id", "Indonesian"),
    ("ms", "Malay"),
    ("he", "Hebrew"),
];

pub type ProgressCallback = Arc<dyn Fn(f64) + Send + Sync>;

pub fn get_language_name(iso_code: &str) -> &'static str {
    LANGUAGES
        .iter()
        .find(|(code, _)| *code == iso_code)
        .map(|(_, name)| *name)
        .unwrap_or("English")
}

pub fn normalize_language_code(code: &str) -> String {
    if code.trim().eq_ignore_ascii_case("spl") {
        "es".to_string()
    } else {
        code.to_string()
    }
}

fn get_file_extension(filename: &str) -> String {
    match filename.rfind('.') {
        Some(idx) if idx > 0 && idx < filename.len() - 1 => filename[idx + 1..].to_lowercase(),
        _ => String::new(),
    }
}

fn is_image_based_subtitle_codec(codec: Option<&str>) -> bool {
    let Some(codec) = codec else {
        return false;
    };
    let c = codec.to_lowercase();
    c.contains("pgs")
        || c.contains("pgssub")
        || c.contains("hdmv")
        || c.contains("dvd")
        || c.contains("dvb")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationStatus {
    pub running: bool,
    pub video_id: Option<i64>,
    pub progress: i32,
    pub stage: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct GenerationState {
    video_id: i64,
    progress: i32,
    stage: Option<String>,
    running: bool,
    error: Option<String>,
}

pub struct ParakeetService {
    home_dir: PathBuf,
    settings_db: SqlitePool,
    video_db: SqlitePool,
    default_music_path: String,
    default_video_path: String,
    generation_state: Mutex<GenerationState>,
    cancel_token: Mutex<Option<CancellationToken>>,
}

enum ProcessResult {
    Success,
    Cancelled,
    Failed { inner: String },
}

enum WaitOutcome {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

impl ParakeetService {
    pub fn new(
        home_dir: PathBuf,
        settings_db: SqlitePool,
        video_db: SqlitePool,
        default_music_path: String,
        default_video_path: String,
    ) -> Self {
        Self {
            home_dir,
            settings_db,
            video_db,
            default_music_path,
            default_video_path,
            generation_state: Mutex::new(GenerationState::default()),
            cancel_token: Mutex::new(None),
        }
    }

    fn generation_state(&self) -> std::sync::MutexGuard<'_, GenerationState> {
        match self.generation_state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Parakeet generation state lock was poisoned; recovering");
                poisoned.into_inner()
            }
        }
    }

    fn replace_cancel_token(&self, token: Option<CancellationToken>) {
        let mut guard = match self.cancel_token.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Parakeet cancellation lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        *guard = token;
    }

    fn start_generation_state(&self, video_id: i64) {
        let mut state = self.generation_state();
        state.video_id = video_id;
        state.progress = 0;
        state.stage = Some("initializing".to_string());
        state.running = true;
        state.error = None;
    }

    fn complete_generation_state(&self) {
        let mut state = self.generation_state();
        state.progress = 100;
        state.stage = Some("completed".to_string());
        state.running = false;
    }

    fn fail_generation_state(&self, error_message: &str) {
        let mut state = self.generation_state();
        state.running = false;
        state.error = Some(error_message.to_string());
    }

    pub fn get_generation_status(&self) -> GenerationStatus {
        let state = self.generation_state();
        GenerationStatus {
            running: state.running,
            video_id: if state.running {
                Some(state.video_id)
            } else {
                None
            },
            progress: state.progress,
            stage: state.stage.clone().unwrap_or_else(|| "idle".to_string()),
            error: state.error.clone(),
        }
    }

    pub fn cancel_generation(&self) {
        {
            let mut state = self.generation_state();
            state.running = false;
            state.error = Some("Generation cancelled".to_string());
        }
        let token = {
            let guard = match self.cancel_token.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("Parakeet cancellation lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            guard.clone()
        };
        if let Some(token) = token {
            token.cancel();
        }
    }

    fn test_mode(&self) -> Option<bool> {
        let raw = std::env::var("JMEDIA_PARAKEET_TEST_MODE").ok()?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    pub async fn is_parakeet_available(&self) -> bool {
        if let Some(flag) = self.test_mode() {
            debug!("Parakeet availability overridden by test mode: {}", flag);
            return flag;
        }
        let python = match self.resolve_parakeet_python().await {
            Ok(p) => p,
            Err(e) => {
                debug!("Parakeet not available: {}", e);
                return false;
            }
        };
        let mut cmd = Command::new(&python);
        cmd.args([
            "-c",
            "from transformers import AutoModelForTDT, AutoProcessor; AutoProcessor.from_pretrained('nvidia/parakeet-tdt-0.6b-v3'); print('ok')",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(30), cmd.status()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(e)) => {
                debug!("Parakeet not available: {}", e);
                false
            }
            Err(_) => {
                debug!("Parakeet not available: availability check timed out");
                false
            }
        }
    }

    fn python_variants() -> &'static [&'static str] {
        if cfg!(windows) {
            PYTHON_VARIANTS_WIN
        } else {
            PYTHON_VARIANTS_UNIX
        }
    }

    async fn resolve_parakeet_python(&self) -> Result<String, String> {
        if let Ok(explicit) = std::env::var("JMEDIA_PARAKEET_PYTHON")
            && !explicit.trim().is_empty()
        {
            return Ok(explicit);
        }
        if cfg!(all(unix, not(target_os = "macos"))) {
            let home = std::env::var("HOME").unwrap_or_default();
            let venv = format!("{home}/.jmedia/parakeet_venv/bin/python");
            if tokio::fs::metadata(&venv)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return Ok(venv);
            }
        }
        for executable in Self::python_variants() {
            let mut cmd = Command::new(executable);
            cmd.arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            match tokio::time::timeout(Duration::from_secs(10), cmd.status()).await {
                Ok(Ok(status)) if status.success() => {
                    info!("Found Python executable: {}", executable);
                    return Ok((*executable).to_string());
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => debug!("Python executable {} not available: {}", executable, e),
                Err(_) => debug!("Python executable {} timed out", executable),
            }
        }
        Err(
            "Python executable not found. Please ensure Python is installed and available in PATH."
                .to_string(),
        )
    }

    async fn resolve_script_path(&self) -> Result<PathBuf, String> {
        if let Ok(explicit) = std::env::var("JMEDIA_PARAKEET_SCRIPT")
            && !explicit.trim().is_empty()
        {
            return Ok(PathBuf::from(explicit));
        }
        let script_dir = self.home_dir.join("scripts");
        tokio::fs::create_dir_all(&script_dir).await.map_err(|e| {
            format!(
                "Failed to create script directory {}: {e}",
                script_dir.display()
            )
        })?;
        let script_path = script_dir.join("run_parakeet.py");
        let bundled = EMBEDDED_SCRIPT.as_bytes();
        if let Ok(existing) = tokio::fs::read(&script_path).await
            && existing == bundled
        {
            return Ok(script_path);
        }
        let temp_file = script_dir.join(format!("run_parakeet-{}.tmp", uuid::Uuid::new_v4()));
        if let Err(e) = tokio::fs::write(&temp_file, bundled).await {
            if let Err(cleanup) = tokio::fs::remove_file(&temp_file).await {
                debug!(
                    "Failed to delete temporary Parakeet script {}: {}",
                    temp_file.display(),
                    cleanup
                );
            }
            return Err(format!("Failed to write Parakeet script: {e}"));
        }
        if tokio::fs::metadata(&script_path).await.is_ok()
            && let Err(e) = tokio::fs::remove_file(&script_path).await
        {
            warn!(
                "Failed to remove stale Parakeet script {}: {}",
                script_path.display(),
                e
            );
            if let Err(cleanup) = tokio::fs::remove_file(&temp_file).await {
                debug!(
                    "Failed to delete temporary Parakeet script {}: {}",
                    temp_file.display(),
                    cleanup
                );
            }
            return Err(format!("Failed to replace Parakeet script: {e}"));
        }
        if let Err(e) = tokio::fs::rename(&temp_file, &script_path).await {
            if let Err(cleanup) = tokio::fs::remove_file(&temp_file).await {
                debug!(
                    "Failed to delete temporary Parakeet script {}: {}",
                    temp_file.display(),
                    cleanup
                );
            }
            return Err(format!("Failed to move Parakeet script into place: {e}"));
        }
        info!(
            "Extracted Parakeet script from JAR to: {}",
            script_path.display()
        );
        Ok(script_path)
    }

    async fn resolve_video_path(&self, video_path: &str) -> PathBuf {
        let raw = PathBuf::from(video_path);
        if raw.is_absolute() {
            return raw;
        }
        match settings_repo::get_or_create_settings(
            &self.settings_db,
            &self.default_music_path,
            &self.default_video_path,
        )
        .await
        {
            Ok(settings) => {
                if let Some(library_path) = settings
                    .video_library_path
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                {
                    return PathBuf::from(library_path).join(video_path);
                }
            }
            Err(e) => {
                warn!(
                    "Could not resolve video library path for {}: {}",
                    video_path, e
                );
            }
        }
        raw
    }

    // ------------------------------------------------------------- spawn APIs

    /// Single-video generation path from `SubtitleAPI`: starts the pollable
    /// generation state synchronously and runs the process in the background.
    pub fn spawn_generate(
        self: &Arc<Self>,
        video: VideoRow,
        language: String,
        audio_track_index: i32,
    ) {
        let lang = normalize_language_code(&language);
        let token = CancellationToken::new();
        self.replace_cancel_token(Some(token.clone()));
        self.start_generation_state(video.id);
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let _ = service
                .execute_generate(video, lang, audio_track_index, None, true, token)
                .await;
        });
    }

    /// Single-track translation path from `SubtitleAPI` (pollable state).
    pub fn spawn_translate(
        self: &Arc<Self>,
        video: VideoRow,
        track: SubtitleTrackRow,
        language: String,
    ) -> Result<(), String> {
        let token = CancellationToken::new();
        self.replace_cancel_token(Some(token.clone()));
        let lang = normalize_language_code(&language);
        let lang_name = get_language_name(&lang);

        if let Some(source_code) = track
            .language_code
            .as_deref()
            .filter(|code| !code.trim().is_empty())
        {
            let source_lang = source_code.to_lowercase();
            let target_lang = lang.to_lowercase();
            if source_lang.eq_ignore_ascii_case(&target_lang)
                || (source_code.chars().count() == 3 && source_lang.starts_with(&target_lang))
            {
                info!(
                    "Subtitle already in target language {} for track '{}' (id={}), skipping translation",
                    lang,
                    track.filename.clone().unwrap_or_default(),
                    track.id
                );
                return Ok(());
            }
        }
        if track.video_id != Some(video.id) {
            return Err(format!(
                "Subtitle track has no associated video: {}",
                track.filename.clone().unwrap_or_default()
            ));
        }
        self.start_generation_state(video.id);
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let _ = service
                .execute_translate(video, track, lang, lang_name, None, true, token)
                .await;
        });
        Ok(())
    }

    /// Batch path (`AiSubtitleJobService`): no generation-state updates; the
    /// supplied callback receives progress percentages.
    pub async fn generate_for_batch(
        self: &Arc<Self>,
        video: &VideoRow,
        language: &str,
        progress_cb: ProgressCallback,
    ) -> Result<String, String> {
        let lang = normalize_language_code(language);
        let token = CancellationToken::new();
        self.replace_cancel_token(Some(token.clone()));
        self.execute_generate(video.clone(), lang, -1, Some(progress_cb), false, token)
            .await
    }

    // ---------------------------------------------------------- process runner

    fn handle_parakeet_line(
        &self,
        line: &str,
        output: &mut VecDeque<String>,
        progress_kind: &str,
        progress_cb: Option<&ProgressCallback>,
        track_state: bool,
    ) {
        output.push_back(line.to_string());
        if output.len() > 20 {
            output.pop_front();
        }
        if let Some(rest) = line.strip_prefix("PROGRESS:") {
            match rest.trim().parse::<f64>() {
                Ok(progress) => {
                    if let Some(cb) = progress_cb {
                        cb(progress);
                    }
                    if track_state {
                        let mut state = self.generation_state();
                        state.progress = progress.round() as i32;
                        state.stage = Some(progress_kind.to_string());
                    }
                }
                Err(_) => debug!("Failed to parse progress from: {}", line),
            }
        } else if let Some(rest) = line.strip_prefix("STAGE:") {
            if track_state {
                let mut state = self.generation_state();
                state.stage = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("DEVICE:") {
            info!("Parakeet using device: {}", rest);
        } else if let Some(rest) = line.strip_prefix("PARAKEET:") {
            info!("Parakeet: {}", rest);
        } else if line.starts_with("ERROR:") || line.starts_with("WARN:") {
            warn!("Parakeet: {}", line);
        } else {
            debug!("Parakeet: {}", line);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_process(
        &self,
        cmd: &mut Command,
        label: &str,
        progress_kind: &str,
        progress_cb: Option<&ProgressCallback>,
        track_state: bool,
        token: &CancellationToken,
        cancel_log_prefix: &str,
    ) -> ProcessResult {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                return ProcessResult::Failed {
                    inner: format!("Failed to start Parakeet process: {e}"),
                };
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let stdout_task = stdout.map(|stdout| {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                            if tx.send(trimmed).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            debug!("Parakeet output read ended: {}", e);
                            break;
                        }
                    }
                }
            })
        });
        let stderr_task = stderr.map(|stderr| {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                            if tx.send(trimmed).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            debug!("Parakeet output read ended: {}", e);
                            break;
                        }
                    }
                }
            })
        });
        drop(tx);

        let mut output: VecDeque<String> = VecDeque::new();
        let mut reader_done = false;
        while !reader_done {
            tokio::select! {
                _ = token.cancelled() => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    info!("{} for: {}", cancel_log_prefix, label);
                    return ProcessResult::Cancelled;
                }
                line = rx.recv() => {
                    match line {
                        Some(text) => {
                            self.handle_parakeet_line(
                                &text,
                                &mut output,
                                progress_kind,
                                progress_cb,
                                track_state,
                            );
                        }
                        None => reader_done = true,
                    }
                }
            }
        }

        let wait_outcome = tokio::select! {
            _ = token.cancelled() => WaitOutcome::Cancelled,
            waited = tokio::time::timeout(Duration::from_secs(3600), child.wait()) => {
                match waited {
                    Ok(result) => WaitOutcome::Exited(result),
                    Err(_) => WaitOutcome::TimedOut,
                }
            }
        };
        let status = match wait_outcome {
            WaitOutcome::Exited(Ok(status)) => status,
            WaitOutcome::Exited(Err(e)) => {
                return ProcessResult::Failed {
                    inner: format!("Failed to wait for Parakeet process: {e}"),
                };
            }
            WaitOutcome::TimedOut => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                error!("Parakeet process timed out after 60 minutes for: {}", label);
                return ProcessResult::Failed {
                    inner: "Parakeet process timed out after 60 minutes".to_string(),
                };
            }
            WaitOutcome::Cancelled => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                info!("{} for: {}", cancel_log_prefix, label);
                return ProcessResult::Cancelled;
            }
        };
        if let Some(handle) = stdout_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        if let Some(handle) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        if status.success() {
            ProcessResult::Success
        } else {
            let code = status.code().unwrap_or(-1);
            let start = output.len().saturating_sub(10);
            let details: Vec<String> = output.iter().skip(start).cloned().collect();
            let details = details.join("\n");
            error!(
                "Parakeet failed with exit code: {}. Last output:\n{}",
                code, details
            );
            ProcessResult::Failed {
                inner: format!("Parakeet process failed (exit {code}). Last output: {details}"),
            }
        }
    }

    fn fail_run(
        &self,
        track_state: bool,
        failure_prefix: &str,
        label: &str,
        log_action: &str,
        inner: String,
    ) -> Result<String, String> {
        let full = format!("{failure_prefix}: {inner}");
        error!("Error {} ({}): {}", log_action, label, inner);
        if track_state {
            self.fail_generation_state(&full);
        }
        Err(full)
    }

    fn cancel_run(
        &self,
        track_state: bool,
        cancel_log_prefix: &str,
        label: &str,
    ) -> Result<String, String> {
        info!("{} for: {}", cancel_log_prefix, label);
        if track_state {
            self.fail_generation_state("Generation cancelled");
        }
        Err("Generation cancelled".to_string())
    }

    async fn pre_refresh_paths(&self, video_id: i64) -> Result<HashSet<String>, sqlx::Error> {
        let tracks = video_repo::list_subtitle_tracks(&self.video_db, video_id).await?;
        Ok(tracks
            .into_iter()
            .filter_map(|track| track.full_path)
            .collect())
    }

    async fn mark_new_ai_track(
        &self,
        video_id: i64,
        lang: &str,
        pre_paths: &HashSet<String>,
        video_filename: &str,
    ) -> Result<(), sqlx::Error> {
        let tracks = video_repo::list_subtitle_tracks(&self.video_db, video_id).await?;
        let mut target: Option<SubtitleTrackRow> = None;
        if !lang.is_empty() {
            let suffix = format!(".{}.srt", lang.to_lowercase());
            for track in &tracks {
                let path_match = track
                    .full_path
                    .as_deref()
                    .map(|p| p.to_lowercase().ends_with(&suffix))
                    .unwrap_or(false);
                let name_match = track
                    .filename
                    .as_deref()
                    .map(|f| f.to_lowercase().ends_with(&suffix))
                    .unwrap_or(false);
                if path_match || name_match {
                    target = Some(track.clone());
                    break;
                }
            }
        }
        if target.is_none() {
            target = tracks
                .iter()
                .filter(|track| {
                    track
                        .full_path
                        .as_deref()
                        .map(|p| !pre_paths.contains(p))
                        .unwrap_or(false)
                })
                .max_by_key(|track| track.id)
                .cloned();
        }
        if let Some(track) = target {
            video_repo::set_subtitle_track_ai_generated(&self.video_db, track.id, true).await?;
            info!(
                "Marked subtitle track '{}' (id={}) as AI-generated for video: {}",
                track.filename.clone().unwrap_or_default(),
                track.id,
                video_filename
            );
        } else {
            warn!(
                "No new subtitle track found to mark as AI-generated for video: {}",
                video_filename
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------- generation

    #[allow(clippy::too_many_arguments)]
    async fn execute_generate(
        self: &Arc<Self>,
        video: VideoRow,
        lang: String,
        audio_track_index: i32,
        progress_cb: Option<ProgressCallback>,
        track_state: bool,
        token: CancellationToken,
    ) -> Result<String, String> {
        let filename = video.filename.clone().unwrap_or_default();
        let language_name = get_language_name(&lang);
        if token.is_cancelled() {
            return self.cancel_run(track_state, "Parakeet transcription cancelled", &filename);
        }
        let video_path_str = video.path.clone().unwrap_or_default();
        if video_path_str.trim().is_empty() {
            return self.fail_run(
                track_state,
                "Error transcribing with Parakeet",
                &filename,
                "transcribing with Parakeet",
                format!("Video path is null or empty for: {filename}"),
            );
        }
        let video_path = self.resolve_video_path(&video_path_str).await;
        if !tokio::fs::metadata(&video_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return self.fail_run(
                track_state,
                "Error transcribing with Parakeet",
                &filename,
                "transcribing with Parakeet",
                format!("Video file not found: {video_path_str}"),
            );
        }
        let Some(output_dir) = video_path.parent().map(Path::to_path_buf) else {
            return self.fail_run(
                track_state,
                "Error transcribing with Parakeet",
                &filename,
                "transcribing with Parakeet",
                format!("Cannot determine output directory for: {filename}"),
            );
        };
        info!(
            "Starting Parakeet transcription for: {} (language: {}, audioTrack: {})",
            filename,
            language_name,
            if audio_track_index >= 0 {
                audio_track_index.to_string()
            } else {
                "default".to_string()
            }
        );
        let python_exec = match self.resolve_parakeet_python().await {
            Ok(p) => p,
            Err(e) => {
                return self.fail_run(
                    track_state,
                    "Error transcribing with Parakeet",
                    &filename,
                    "transcribing with Parakeet",
                    e,
                );
            }
        };
        let script_path = match self.resolve_script_path().await {
            Ok(p) => p,
            Err(e) => {
                return self.fail_run(
                    track_state,
                    "Error transcribing with Parakeet",
                    &filename,
                    "transcribing with Parakeet",
                    e,
                );
            }
        };
        let mut args: Vec<String> = vec![
            script_path.to_string_lossy().to_string(),
            "--audio".to_string(),
            video_path.to_string_lossy().to_string(),
            "--output".to_string(),
            output_dir.to_string_lossy().to_string(),
            "--language".to_string(),
            lang.clone(),
        ];
        if let Some(source_language) = video
            .primary_audio_language
            .as_deref()
            .filter(|code| !code.trim().is_empty())
        {
            args.push("--source-language".to_string());
            args.push(source_language.to_string());
        }
        if audio_track_index >= 0 {
            args.push("--audio-index".to_string());
            args.push(audio_track_index.to_string());
        }
        debug!("Parakeet command: {} {}", python_exec, args.join(" "));
        let mut cmd = Command::new(&python_exec);
        cmd.args(&args);
        match self
            .run_process(
                &mut cmd,
                &filename,
                "transcribing",
                progress_cb.as_ref(),
                track_state,
                &token,
                "Parakeet transcription cancelled",
            )
            .await
        {
            ProcessResult::Cancelled => {
                self.cancel_run(track_state, "Parakeet transcription cancelled", &filename)
            }
            ProcessResult::Failed { inner } => self.fail_run(
                track_state,
                "Error transcribing with Parakeet",
                &filename,
                "transcribing with Parakeet",
                inner,
            ),
            ProcessResult::Success => {
                info!("Parakeet transcription completed for: {}", filename);
                let pre_paths = match self.pre_refresh_paths(video.id).await {
                    Ok(paths) => paths,
                    Err(e) => {
                        return self.fail_run(
                            track_state,
                            "Error transcribing with Parakeet",
                            &filename,
                            "transcribing with Parakeet",
                            format!("Failed to list subtitle tracks: {e}"),
                        );
                    }
                };
                let refreshed = jmedia_video::scanner::refresh_tracks_for_video(
                    &self.video_db,
                    &video_path,
                    video.id,
                )
                .await;
                debug!(
                    "Parakeet refresh discovered {} new track(s) for video {}",
                    refreshed, video.id
                );
                if let Err(e) = self
                    .mark_new_ai_track(video.id, &lang, &pre_paths, &filename)
                    .await
                {
                    return self.fail_run(
                        track_state,
                        "Error transcribing with Parakeet",
                        &filename,
                        "transcribing with Parakeet",
                        format!("Failed to mark AI subtitle track: {e}"),
                    );
                }
                if track_state {
                    self.complete_generation_state();
                }
                Ok("Success".to_string())
            }
        }
    }

    // ------------------------------------------------------------ translation

    #[allow(clippy::too_many_arguments)]
    async fn execute_translate(
        self: &Arc<Self>,
        video: VideoRow,
        track: SubtitleTrackRow,
        lang: String,
        language_name: &'static str,
        progress_cb: Option<ProgressCallback>,
        track_state: bool,
        token: CancellationToken,
    ) -> Result<String, String> {
        let mut temp_extracted_file: Option<PathBuf> = None;
        let result = self
            .execute_translate_inner(
                &video,
                &track,
                &lang,
                language_name,
                progress_cb,
                track_state,
                &token,
                &mut temp_extracted_file,
            )
            .await;
        if let Some(temp_file) = temp_extracted_file {
            match tokio::fs::remove_file(&temp_file).await {
                Ok(()) => debug!(
                    "Cleaned up temp extracted subtitle file: {}",
                    temp_file.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    debug!(
                        "Temp extracted subtitle file already removed: {}",
                        temp_file.display()
                    );
                }
                Err(e) => warn!(
                    "Failed to delete temp extracted subtitle file {}: {}",
                    temp_file.display(),
                    e
                ),
            }
        }
        result
    }

    async fn extract_embedded_subtitle_to_temp_file(
        &self,
        track: &SubtitleTrackRow,
        track_index: i64,
        resolved_video: &Path,
    ) -> Result<PathBuf, String> {
        let suffix = match track.format.as_deref().map(|f| f.to_lowercase()).as_deref() {
            Some("vtt") | Some("webvtt") => "vtt",
            Some("ass") | Some("ssa") => "ass",
            _ => "srt",
        };
        let temp_file =
            std::env::temp_dir().join(format!("jmedia-extract-{}.{suffix}", uuid::Uuid::new_v4()));
        debug!(
            "Extracting embedded subtitle: ffmpeg -v quiet -y -i {} -map 0:{} {}",
            resolved_video.display(),
            track_index,
            temp_file.display()
        );
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "quiet", "-y", "-i"])
            .arg(resolved_video)
            .args(["-map", &format!("0:{track_index}")])
            .arg(&temp_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(output)) => {
                if !output.status.success() {
                    let combined = format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let code = output.status.code().unwrap_or(-1);
                    if let Err(e) = tokio::fs::remove_file(&temp_file).await
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        debug!(
                            "Failed to delete temp subtitle file {}: {}",
                            temp_file.display(),
                            e
                        );
                    }
                    return Err(format!(
                        "FFmpeg failed to extract subtitle track {track_index} (exit {code}): {}",
                        combined.trim()
                    ));
                }
                Ok(temp_file)
            }
            Ok(Err(e)) => {
                if let Err(cleanup) = tokio::fs::remove_file(&temp_file).await
                    && cleanup.kind() != std::io::ErrorKind::NotFound
                {
                    debug!(
                        "Failed to delete temp subtitle file {}: {}",
                        temp_file.display(),
                        cleanup
                    );
                }
                Err(format!("Failed to start FFmpeg: {e}"))
            }
            Err(_) => {
                if let Err(cleanup) = tokio::fs::remove_file(&temp_file).await
                    && cleanup.kind() != std::io::ErrorKind::NotFound
                {
                    debug!(
                        "Failed to delete temp subtitle file {}: {}",
                        temp_file.display(),
                        cleanup
                    );
                }
                Err(format!(
                    "FFmpeg subtitle extraction timed out for track {track_index}"
                ))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_translate_inner(
        self: &Arc<Self>,
        video: &VideoRow,
        track: &SubtitleTrackRow,
        lang: &str,
        language_name: &'static str,
        progress_cb: Option<ProgressCallback>,
        track_state: bool,
        token: &CancellationToken,
        temp_file_out: &mut Option<PathBuf>,
    ) -> Result<String, String> {
        let filename = video.filename.clone().unwrap_or_default();
        let track_filename = track.filename.clone().unwrap_or_default();
        let failure_prefix = "Error translating subtitles with Parakeet";
        let log_action = "translating subtitles with Parakeet";
        if token.is_cancelled() {
            return self.cancel_run(
                track_state,
                "Parakeet subtitle translation cancelled",
                &filename,
            );
        }
        let video_path_str = video.path.clone().unwrap_or_default();
        if video_path_str.trim().is_empty() {
            return self.fail_run(
                track_state,
                failure_prefix,
                &filename,
                log_action,
                format!("Video path is null or empty for: {filename}"),
            );
        }
        let resolved_video = self.resolve_video_path(&video_path_str).await;
        if !tokio::fs::metadata(&resolved_video)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return self.fail_run(
                track_state,
                failure_prefix,
                &filename,
                log_action,
                format!("Video file not found: {video_path_str}"),
            );
        }
        let output_dir = resolved_video.parent().map(Path::to_path_buf).or_else(|| {
            std::path::absolute(&resolved_video)
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
        });
        let Some(output_dir) = output_dir else {
            return self.fail_run(
                track_state,
                failure_prefix,
                &filename,
                log_action,
                format!("Cannot determine output directory for: {filename}"),
            );
        };

        let is_embedded = track.is_embedded || track.track_index.is_some();
        let translate_input_path: String;
        if is_embedded {
            let Some(track_index) = track.track_index else {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Embedded subtitle track has no stream index (trackIndex is null): {track_filename}"
                    ),
                );
            };
            if is_image_based_subtitle_codec(track.codec.as_deref()) {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Embedded subtitle codec '{}' is image-based (PGS/DVD) and cannot be translated as text: {track_filename}",
                        track.codec.clone().unwrap_or_default()
                    ),
                );
            }
            info!(
                "Embedded subtitle track detected (index {} codec {}), extracting via ffmpeg for translation: {}",
                track_index,
                track.codec.clone().unwrap_or_default(),
                track_filename
            );
            let temp_file = match self
                .extract_embedded_subtitle_to_temp_file(track, track_index, &resolved_video)
                .await
            {
                Ok(path) => path,
                Err(e) => {
                    return self.fail_run(track_state, failure_prefix, &filename, log_action, e);
                }
            };
            *temp_file_out = Some(temp_file.clone());
            let size = tokio::fs::metadata(&temp_file)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            if size == 0 {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Failed to extract embedded subtitle track {track_index} \u{2014} ffmpeg produced no output for: {track_filename}"
                    ),
                );
            }
            let ext = get_file_extension(&temp_file.to_string_lossy());
            let ext_lower = if ext.is_empty() {
                String::new()
            } else {
                format!(".{}", ext.to_lowercase())
            };
            if !ALLOWED_SUBTITLE_EXTENSIONS.contains(&ext_lower.as_str()) {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Extracted subtitle has unsupported extension '{ext_lower}': {}",
                        temp_file.display()
                    ),
                );
            }
            let absolute = std::path::absolute(&temp_file).unwrap_or(temp_file);
            translate_input_path = absolute.to_string_lossy().to_string();
            info!(
                "Extracted embedded track {} to temp file {} ({} bytes)",
                track_index, translate_input_path, size
            );
        } else {
            let Some(full_path) = track
                .full_path
                .clone()
                .filter(|path| !path.trim().is_empty())
            else {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!("Subtitle track has no file path: {track_filename}"),
                );
            };
            let ext = get_file_extension(&full_path);
            if ext.is_empty() {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Subtitle file has no extension and cannot be validated as subtitle: {full_path}"
                    ),
                );
            }
            let ext_with_dot = format!(".{}", ext.to_lowercase());
            if VIDEO_CONTAINER_EXTENSIONS.contains(&ext_with_dot.as_str()) {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Refusing to translate video container '{full_path}' (.{ext} is a video format, not a subtitle format). For embedded tracks, extraction via ffmpeg is required."
                    ),
                );
            }
            if !ALLOWED_SUBTITLE_EXTENSIONS.contains(&ext_with_dot.as_str()) {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!(
                        "Subtitle file has unsupported extension '.{ext}' (expected .srt/.vtt/.ass/.ssa/.sub/.idx): {full_path} \u{2014} video containers (.mp4/.mkv/.avi/.webm/.ts) cannot be translated"
                    ),
                );
            }
            let mut input_path = PathBuf::from(&full_path);
            if !input_path.is_absolute()
                && let Some(video_dir) = resolved_video.parent()
            {
                input_path = video_dir.join(input_path);
            }
            if !tokio::fs::metadata(&input_path)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return self.fail_run(
                    track_state,
                    failure_prefix,
                    &filename,
                    log_action,
                    format!("Subtitle file not found: {full_path}"),
                );
            }
            let absolute = std::path::absolute(&input_path).unwrap_or(input_path);
            translate_input_path = absolute.to_string_lossy().to_string();
        }

        info!(
            "Starting Parakeet subtitle translation for: {} (track: {}, language: {})",
            filename, track_filename, language_name
        );
        let python_exec = match self.resolve_parakeet_python().await {
            Ok(p) => p,
            Err(e) => {
                return self.fail_run(track_state, failure_prefix, &filename, log_action, e);
            }
        };
        let script_path = match self.resolve_script_path().await {
            Ok(p) => p,
            Err(e) => {
                return self.fail_run(track_state, failure_prefix, &filename, log_action, e);
            }
        };
        let mut args: Vec<String> = vec![
            script_path.to_string_lossy().to_string(),
            "--translate".to_string(),
            translate_input_path.clone(),
            "--output".to_string(),
            output_dir.to_string_lossy().to_string(),
            "--language".to_string(),
            lang.to_string(),
        ];
        if let Some(source_language) = track
            .language_code
            .as_deref()
            .filter(|code| !code.trim().is_empty())
        {
            args.push("--source-language".to_string());
            args.push(source_language.to_string());
        }
        debug!("Parakeet command: {} {}", python_exec, args.join(" "));
        let mut cmd = Command::new(&python_exec);
        cmd.args(&args);
        match self
            .run_process(
                &mut cmd,
                &filename,
                "translating",
                progress_cb.as_ref(),
                track_state,
                token,
                "Parakeet subtitle translation cancelled",
            )
            .await
        {
            ProcessResult::Cancelled => self.cancel_run(
                track_state,
                "Parakeet subtitle translation cancelled",
                &filename,
            ),
            ProcessResult::Failed { inner } => {
                self.fail_run(track_state, failure_prefix, &filename, log_action, inner)
            }
            ProcessResult::Success => {
                info!("Parakeet subtitle translation completed for: {}", filename);
                self.rename_translated_temp_output(
                    video,
                    lang,
                    &resolved_video,
                    &output_dir,
                    &translate_input_path,
                    temp_file_out.as_deref(),
                )
                .await;
                let pre_paths = match self.pre_refresh_paths(video.id).await {
                    Ok(paths) => paths,
                    Err(e) => {
                        return self.fail_run(
                            track_state,
                            failure_prefix,
                            &filename,
                            log_action,
                            format!("Failed to list subtitle tracks: {e}"),
                        );
                    }
                };
                let refreshed = jmedia_video::scanner::refresh_tracks_for_video(
                    &self.video_db,
                    &resolved_video,
                    video.id,
                )
                .await;
                debug!(
                    "Parakeet refresh discovered {} new track(s) for video {}",
                    refreshed, video.id
                );
                if let Err(e) = self
                    .mark_new_ai_track(video.id, lang, &pre_paths, &filename)
                    .await
                {
                    return self.fail_run(
                        track_state,
                        failure_prefix,
                        &filename,
                        log_action,
                        format!("Failed to mark AI subtitle track: {e}"),
                    );
                }
                if track_state {
                    self.complete_generation_state();
                }
                Ok("Success".to_string())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn rename_translated_temp_output(
        &self,
        video: &VideoRow,
        lang: &str,
        resolved_video: &Path,
        output_dir: &Path,
        translate_input_path: &str,
        temp_extracted_file: Option<&Path>,
    ) {
        let filename = video.filename.clone().unwrap_or_default();
        let input_name = if let Some(temp) = temp_extracted_file {
            temp.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            Path::new(translate_input_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        };
        let input_stem = match input_name.rfind('.') {
            Some(idx) if idx > 0 => input_name[..idx].to_string(),
            _ => input_name.clone(),
        };
        let produced_path = output_dir.join(format!("{input_stem}.{}.srt", lang.to_lowercase()));
        let is_temp_stem = input_stem.starts_with("jmedia-extract-");
        if is_temp_stem && tokio::fs::metadata(&produced_path).await.is_ok() {
            let video_file_for_base = if !filename.is_empty() {
                filename.clone()
            } else {
                resolved_video
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            };
            let video_base = match video_file_for_base.rfind('.') {
                Some(idx) if idx > 0 => video_file_for_base[..idx].to_string(),
                _ => video_file_for_base.clone(),
            };
            let expected_file = format!("{video_base}.{}.srt", lang.to_lowercase());
            let expected_path = output_dir.join(&expected_file);
            let produced_name = produced_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !produced_name.eq_ignore_ascii_case(&expected_file) {
                let mut target_path = expected_path;
                let mut counter = 1;
                while tokio::fs::metadata(&target_path).await.is_ok() {
                    let collision = format!("{video_base}.{}_{}.srt", lang.to_lowercase(), counter);
                    target_path = output_dir.join(collision);
                    counter += 1;
                }
                match tokio::fs::rename(&produced_path, &target_path).await {
                    Ok(()) => {
                        let target_name = target_path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        info!(
                            "Renamed translated subtitle from '{}' to '{}' for video: {}",
                            produced_name, target_name, filename
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Failed to rename translated subtitle to video basename for {}: {}",
                            filename, e
                        );
                    }
                }
            } else {
                debug!(
                    "Produced subtitle name already matches convention, no rename needed: {}",
                    produced_name
                );
            }
        } else if !is_temp_stem {
            let produced_name = produced_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            debug!(
                "Sidecar translation, keeping produced name as-is: {}",
                produced_name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_names_and_spl_normalization() {
        assert_eq!(get_language_name("en"), "English");
        assert_eq!(get_language_name("es"), "Spanish");
        assert_eq!(get_language_name("he"), "Hebrew");
        assert_eq!(get_language_name("unknown"), "English");
        assert_eq!(normalize_language_code("spl"), "es");
        assert_eq!(normalize_language_code("SPL"), "es");
        assert_eq!(normalize_language_code("en"), "en");
        assert_eq!(LANGUAGES.len(), 37);
    }

    #[test]
    fn extension_and_codec_checks() {
        assert_eq!(get_file_extension("movie.en.srt"), "srt");
        assert_eq!(get_file_extension("movie.SRT"), "srt");
        assert_eq!(get_file_extension("noext"), "");
        assert_eq!(get_file_extension(".hidden"), "");
        assert_eq!(get_file_extension("trailing."), "");
        assert!(is_image_based_subtitle_codec(Some("hdmv_pgs_subtitle")));
        assert!(is_image_based_subtitle_codec(Some("DVD_SUBTITLE")));
        assert!(!is_image_based_subtitle_codec(Some("subrip")));
        assert!(!is_image_based_subtitle_codec(None));
    }

    #[test]
    fn video_container_extensions_match_java_set() {
        for ext in [
            ".mp4", ".mkv", ".avi", ".webm", ".ts", ".mov", ".m4v", ".flv", ".wmv", ".mpg", ".mpeg",
        ] {
            assert!(VIDEO_CONTAINER_EXTENSIONS.contains(&ext));
        }
        for ext in [".srt", ".vtt", ".ass", ".ssa", ".sub", ".idx"] {
            assert!(ALLOWED_SUBTITLE_EXTENSIONS.contains(&ext));
        }
    }
}
