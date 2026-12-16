//! FFmpeg encoder/decoder discovery for streaming, conversion and the system
//! info endpoints (port of `Services/FFmpegDiscoveryService.java`): locates
//! `ffmpeg`/`ffprobe`, probes which hardware encoders/decoders/hwaccels are
//! actually usable, tracks runtime encoder failures and invalidation, builds
//! the codec capability map for `GET /api/system/codec-capabilities`, and owns
//! the shared `GpuScheduler` and HDR probe caches.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::gpu_detection::SharedGpuDetection;
use crate::gpu_scheduler::GpuScheduler;

const PRIORITY_ENCODERS: &[&str] = &[
    "h264_nvenc",
    "hevc_nvenc",
    "av1_nvenc",
    "h264_videotoolbox",
    "hevc_videotoolbox",
    "h264_amf",
    "hevc_amf",
    "av1_amf",
    "h264_qsv",
    "hevc_qsv",
    "av1_qsv",
    "h264_vaapi",
    "hevc_vaapi",
    "av1_vaapi",
    "h264_v4l2m2m",
    "h264_omx",
];

const HARDCODED_FFMPEG_PATHS: &[&str] = &[
    "C:\\ProgramData\\chocolatey\\lib\\ffmpeg\\tools\\ffmpeg.exe",
    "C:\\ProgramData\\chocolatey\\bin\\ffmpeg.exe",
    "C:\\ffmpeg\\bin\\ffmpeg.exe",
    "C:\\Program Files\\FFmpeg\\bin\\ffmpeg.exe",
    "/usr/bin/ffmpeg",
    "/usr/local/bin/ffmpeg",
    "/opt/homebrew/bin/ffmpeg",
];

const HARDCODED_FFPROBE_PATHS: &[&str] = &[
    "C:\\ProgramData\\chocolatey\\lib\\ffmpeg\\tools\\ffprobe.exe",
    "C:\\ProgramData\\chocolatey\\bin\\ffprobe.exe",
    "C:\\ffmpeg\\bin\\ffprobe.exe",
    "C:\\Program Files\\FFmpeg\\bin\\ffprobe.exe",
    "/usr/bin/ffprobe",
    "/usr/local/bin/ffprobe",
    "/opt/homebrew/bin/ffprobe",
];

const ENCODER_FAILURE_WINDOW_MS: i64 = 300_000;
const ENCODER_MAX_FAILURES: usize = 5;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct EncodersProbe {
    stdout: String,
    combined: String,
}

async fn probe_executable(path: &str, args: &[&str], timeout_secs: u64) -> bool {
    let mut cmd = Command::new(path);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.status()).await {
        Ok(Ok(status)) => status.success(),
        Ok(Err(e)) => {
            debug!("Probe failed for {}: {}", path, e);
            false
        }
        Err(_) => {
            debug!("Probe timed out for: {}", path);
            false
        }
    }
}

async fn resolve_via_where(tool: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let mut cmd = Command::new("where");
    cmd.arg(tool);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::null());
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let line = stdout.lines().next().unwrap_or("").trim().to_string();
            if line.is_empty() { None } else { Some(line) }
        }
        Ok(Ok(_)) => None,
        Ok(Err(e)) => {
            debug!("where.exe {} failed: {}", tool, e);
            None
        }
        Err(_) => {
            debug!("where.exe {} timed out, process destroyed", tool);
            None
        }
    }
}

async fn find_in_directory(dir: &Path, target_file_name: &str) -> Vec<String> {
    let mut results = Vec::new();
    let meta = match tokio::fs::metadata(dir).await {
        Ok(m) => m,
        Err(_) => return results,
    };
    if !meta.is_dir() {
        return results;
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    while let Some((current, depth)) = stack.pop() {
        let mut rd = match tokio::fs::read_dir(&current).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!(
                    "Error searching {} for {}: {}",
                    dir.display(),
                    target_file_name,
                    e
                );
                continue;
            }
        };
        loop {
            match rd.next_entry().await {
                Ok(Some(entry)) => {
                    let path = entry.path();
                    // FOLLOW_LINKS semantics: metadata() follows symlinks.
                    let entry_meta = match tokio::fs::metadata(&path).await {
                        Ok(m) => m,
                        Err(e) => {
                            debug!(
                                "Error searching {} for {}: {}",
                                dir.display(),
                                target_file_name,
                                e
                            );
                            continue;
                        }
                    };
                    if entry_meta.is_dir() {
                        if depth < 6 {
                            stack.push((path, depth + 1));
                        }
                    } else if entry_meta.is_file() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.eq_ignore_ascii_case(target_file_name) {
                            results.push(path.to_string_lossy().to_string());
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!(
                        "Error searching {} for {}: {}",
                        dir.display(),
                        target_file_name,
                        e
                    );
                    break;
                }
            }
        }
    }
    results
}

pub struct FfmpegDiscoveryService {
    gpu: SharedGpuDetection,
    gpu_scheduler: Arc<GpuScheduler>,
    ffmpeg_path: tokio::sync::Mutex<Option<String>>,
    ffprobe_path: tokio::sync::Mutex<Option<String>>,
    available_hw: Mutex<Option<Vec<String>>>,
    available_hw_probe_lock: tokio::sync::Mutex<()>,
    hardware_encoder: Mutex<Option<String>>,
    probed_usable: Mutex<HashSet<String>>,
    probed_failed: Mutex<HashSet<String>>,
    encoder_failure_timestamps: Mutex<HashMap<String, Vec<i64>>>,
    supported_decoders: tokio::sync::Mutex<Option<HashSet<String>>>,
    probed_usable_hwaccels: Mutex<HashSet<String>>,
    probed_failed_hwaccels: Mutex<HashSet<String>>,
    /// `HdrToneMapService` probe caches, shared by every service instance that
    /// wraps this discovery service.
    pub(crate) hdr_cache: Mutex<HashMap<String, bool>>,
    pub(crate) hdr_filters: tokio::sync::Mutex<Option<HashSet<String>>>,
}

impl FfmpegDiscoveryService {
    pub fn new(gpu: SharedGpuDetection) -> Self {
        Self::with_scheduler(gpu.clone(), Arc::new(GpuScheduler::with_gpu(gpu)))
    }

    /// Constructor sharing an externally created `GpuScheduler` (recommended
    /// when AppState exposes one scheduler to all transcode services).
    pub fn with_scheduler(gpu: SharedGpuDetection, gpu_scheduler: Arc<GpuScheduler>) -> Self {
        Self {
            gpu,
            gpu_scheduler,
            ffmpeg_path: tokio::sync::Mutex::new(None),
            ffprobe_path: tokio::sync::Mutex::new(None),
            available_hw: Mutex::new(None),
            available_hw_probe_lock: tokio::sync::Mutex::new(()),
            hardware_encoder: Mutex::new(None),
            probed_usable: Mutex::new(HashSet::new()),
            probed_failed: Mutex::new(HashSet::new()),
            encoder_failure_timestamps: Mutex::new(HashMap::new()),
            supported_decoders: tokio::sync::Mutex::new(None),
            probed_usable_hwaccels: Mutex::new(HashSet::new()),
            probed_failed_hwaccels: Mutex::new(HashSet::new()),
            hdr_cache: Mutex::new(HashMap::new()),
            hdr_filters: tokio::sync::Mutex::new(None),
        }
    }

    pub fn gpu_scheduler(&self) -> Arc<GpuScheduler> {
        self.gpu_scheduler.clone()
    }

    fn lock<'a>(
        set: &'a Mutex<HashSet<String>>,
        label: &str,
    ) -> std::sync::MutexGuard<'a, HashSet<String>> {
        match set.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!(
                    "FFmpegDiscoveryService: {} mutex was poisoned; recovering inner state",
                    label
                );
                poisoned.into_inner()
            }
        }
    }

    fn cached_available_hw(&self) -> Option<Vec<String>> {
        match self.available_hw.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    async fn discover_ffmpeg(&self) -> Option<String> {
        if probe_executable("ffmpeg", &["-version"], 10).await {
            return Some("ffmpeg".to_string());
        }
        if probe_executable("ffmpeg.exe", &["-version"], 10).await {
            return Some("ffmpeg.exe".to_string());
        }
        if let Some(where_path) = resolve_via_where("ffmpeg").await
            && probe_executable(&where_path, &["-version"], 10).await
        {
            return Some(where_path);
        }
        for candidate in HARDCODED_FFMPEG_PATHS {
            let exists = tokio::fs::metadata(candidate).await.is_ok();
            if exists && probe_executable(candidate, &["-version"], 10).await {
                return Some((*candidate).to_string());
            }
        }
        if cfg!(windows) {
            let choco = Path::new("C:\\ProgramData\\chocolatey\\lib\\ffmpeg");
            let is_dir = tokio::fs::metadata(choco)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if is_dir {
                for candidate in find_in_directory(choco, "ffmpeg.exe").await {
                    if probe_executable(&candidate, &["-version"], 10).await {
                        return Some(candidate);
                    }
                }
            }
        }
        warn!("FFmpeg not found after all detection attempts");
        None
    }

    pub async fn find_ffmpeg_executable(&self) -> Option<String> {
        let mut guard = self.ffmpeg_path.lock().await;
        if let Some(path) = guard.as_ref() {
            return Some(path.clone());
        }
        let found = self.discover_ffmpeg().await;
        if let Some(path) = &found {
            *guard = Some(path.clone());
        }
        found
    }

    async fn discover_ffprobe(&self, ffmpeg_cached: Option<String>) -> Option<String> {
        if let Some(ffmpeg) = ffmpeg_cached {
            let derived = if ffmpeg.ends_with(".exe") {
                ffmpeg.replace("ffmpeg.exe", "ffprobe.exe")
            } else {
                ffmpeg.replace("ffmpeg", "ffprobe")
            };
            if tokio::fs::metadata(&derived).await.is_ok()
                && probe_executable(&derived, &["-version"], 10).await
            {
                return Some(derived);
            }
        }
        if probe_executable("ffprobe", &["-version"], 10).await {
            return Some("ffprobe".to_string());
        }
        if probe_executable("ffprobe.exe", &["-version"], 10).await {
            return Some("ffprobe.exe".to_string());
        }
        if let Some(where_path) = resolve_via_where("ffprobe").await
            && probe_executable(&where_path, &["-version"], 10).await
        {
            return Some(where_path);
        }
        for candidate in HARDCODED_FFPROBE_PATHS {
            let exists = tokio::fs::metadata(candidate).await.is_ok();
            if exists && probe_executable(candidate, &["-version"], 10).await {
                return Some((*candidate).to_string());
            }
        }
        if cfg!(windows) {
            let choco = Path::new("C:\\ProgramData\\chocolatey\\lib\\ffmpeg");
            let is_dir = tokio::fs::metadata(choco)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if is_dir {
                for candidate in find_in_directory(choco, "ffprobe.exe").await {
                    if probe_executable(&candidate, &["-version"], 10).await {
                        return Some(candidate);
                    }
                }
            }
        }
        warn!("FFprobe not found after all detection attempts");
        None
    }

    pub async fn find_ffprobe_executable(&self) -> Option<String> {
        let ffmpeg_cached = {
            let guard = self.ffmpeg_path.lock().await;
            guard.clone()
        };
        let mut guard = self.ffprobe_path.lock().await;
        if let Some(path) = guard.as_ref() {
            return Some(path.clone());
        }
        let found = self.discover_ffprobe(ffmpeg_cached).await;
        if let Some(path) = &found {
            *guard = Some(path.clone());
        }
        found
    }

    pub(crate) fn filter_priority_encoders(text: &str) -> Vec<&'static str> {
        PRIORITY_ENCODERS
            .iter()
            .copied()
            .filter(|encoder| text.contains(encoder))
            .collect()
    }

    async fn run_encoders_probe(&self, ffmpeg: &str) -> Option<EncodersProbe> {
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-hide_banner", "-encoders"]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr);
                let combined = format!("{stdout}{stderr}");
                Some(EncodersProbe { stdout, combined })
            }
            Ok(Err(e)) => {
                warn!("Failed to query ffmpeg encoders: {}", e);
                None
            }
            Err(_) => {
                warn!("ffmpeg -encoders probe timed out");
                None
            }
        }
    }

    async fn is_encoder_usable(&self, encoder: &str) -> bool {
        {
            let usable = Self::lock(&self.probed_usable, "usable-encoders");
            if usable.contains(encoder) {
                return true;
            }
            let failed = Self::lock(&self.probed_failed, "failed-encoders");
            if failed.contains(encoder) {
                return false;
            }
        }
        let Some(ffmpeg) = self.find_ffmpeg_executable().await else {
            return false;
        };
        let mut args: Vec<String> = vec!["-v".into(), "error".into(), "-hide_banner".into()];
        if encoder.ends_with("_vaapi") {
            let device = self.best_vaapi_device_path().await;
            let hw_device = match device.filter(|d| !d.trim().is_empty()) {
                Some(d) => format!("vaapi=va:{d}"),
                None => "vaapi".to_string(),
            };
            args.extend([
                "-init_hw_device".into(),
                hw_device,
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "testsrc=duration=0.1:size=320x240:rate=1".into(),
                "-vf".into(),
                "format=nv12,hwupload".into(),
                "-c:v".into(),
                encoder.to_string(),
                "-frames:v".into(),
                "1".into(),
                "-f".into(),
                "null".into(),
                "-".into(),
            ]);
        } else if encoder.ends_with("_qsv") {
            args.extend([
                "-init_hw_device".into(),
                "qsv=hw".into(),
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "testsrc=duration=0.1:size=320x240:rate=1".into(),
                "-vf".into(),
                "format=nv12,hwupload=extra_hw_frames=64".into(),
                "-c:v".into(),
                encoder.to_string(),
                "-frames:v".into(),
                "1".into(),
                "-f".into(),
                "null".into(),
                "-".into(),
            ]);
        } else {
            args.extend([
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "testsrc=duration=0.1:size=320x240:rate=1".into(),
                "-c:v".into(),
                encoder.to_string(),
                "-frames:v".into(),
                "1".into(),
                "-f".into(),
                "null".into(),
                "-".into(),
            ]);
        }
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(&args);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        cmd.kill_on_drop(true);
        let mut exit_code: Option<i32> = None;
        let mut had_error = false;
        let success = match tokio::time::timeout(Duration::from_secs(15), cmd.status()).await {
            Ok(Ok(status)) => {
                exit_code = status.code();
                status.success()
            }
            Ok(Err(e)) => {
                debug!("Encoder probe failed for '{}': {}", encoder, e);
                had_error = true;
                false
            }
            Err(_) => {
                debug!("Encoder probe timed out for '{}'", encoder);
                false
            }
        };
        if success {
            Self::lock(&self.probed_usable, "usable-encoders").insert(encoder.to_string());
            debug!("Encoder '{}' verified usable", encoder);
            true
        } else {
            Self::lock(&self.probed_failed, "failed-encoders").insert(encoder.to_string());
            if !had_error {
                debug!(
                    "Encoder '{}' not usable (exit={})",
                    encoder,
                    exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-1".to_string())
                );
            }
            false
        }
    }

    async fn detect_available_hardware_encoders(&self) -> Vec<String> {
        let mut available = Vec::new();
        let Some(ffmpeg) = self.find_ffmpeg_executable().await else {
            return available;
        };
        let Some(probe) = self.run_encoders_probe(&ffmpeg).await else {
            return available;
        };
        for encoder in Self::filter_priority_encoders(&probe.combined) {
            if self.is_encoder_usable(encoder).await {
                available.push(encoder.to_string());
            }
        }
        available
    }

    pub async fn get_available_hardware_encoders(&self) -> Vec<String> {
        if let Some(cached) = self.cached_available_hw() {
            return cached;
        }
        let _probe_guard = self.available_hw_probe_lock.lock().await;
        if let Some(cached) = self.cached_available_hw() {
            return cached;
        }
        let mut available = self.detect_available_hardware_encoders().await;
        // An invalidation that raced with this probe must still win.
        {
            let failed = Self::lock(&self.probed_failed, "failed-encoders");
            available.retain(|enc| !failed.contains(enc));
        }
        match self.available_hw.lock() {
            Ok(mut g) => *g = Some(available.clone()),
            Err(poisoned) => *poisoned.into_inner() = Some(available.clone()),
        }
        available
    }

    fn cached_hardware_encoder(&self) -> Option<String> {
        match self.hardware_encoder.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// `detectHardwareEncoder()`: first usable hardware encoder, else `libx264`.
    pub async fn detect_hardware_encoder_default(&self) -> String {
        if let Some(cached) = self.cached_hardware_encoder() {
            return cached;
        }
        let encoders = self.get_available_hardware_encoders().await;
        let chosen = encoders
            .first()
            .cloned()
            .unwrap_or_else(|| "libx264".to_string());
        match self.hardware_encoder.lock() {
            Ok(mut g) => {
                if g.is_none() {
                    *g = Some(chosen.clone());
                }
                g.clone().unwrap_or(chosen)
            }
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                if g.is_none() {
                    *g = Some(chosen.clone());
                }
                g.clone().unwrap_or(chosen)
            }
        }
    }

    /// `detectHardwareEncoder(String codecFamily)`: highest-priority usable
    /// encoder for that codec family, or `None` (never falls back to software).
    pub async fn detect_hardware_encoder(&self, codec_family: Option<&str>) -> Option<String> {
        let Some(family) = codec_family.filter(|f| !f.trim().is_empty()) else {
            return Some(self.detect_hardware_encoder_default().await);
        };
        let prefix = format!("{}_", family.to_lowercase());
        for encoder in self.get_available_hardware_encoders().await {
            if encoder.starts_with(&prefix) {
                return Some(encoder);
            }
        }
        None
    }

    /// `hasHardwareEncoder(String codecFamily)`.
    pub async fn has_hardware_encoder(&self, codec_family: Option<&str>) -> bool {
        self.detect_hardware_encoder(codec_family).await.is_some()
    }

    async fn compute_codec_capabilities(&self) -> Value {
        let hw_encoders = self.get_available_hardware_encoders().await;
        let mut h264: Vec<Value> = Vec::new();
        let mut hevc: Vec<Value> = Vec::new();
        let mut av1: Vec<Value> = Vec::new();
        for enc in &hw_encoders {
            let entry = json!({ "encoder": enc, "hardware": true });
            if enc.starts_with("h264_") {
                h264.push(entry);
            } else if enc.starts_with("hevc_") {
                hevc.push(entry);
            } else if enc.starts_with("av1_") {
                av1.push(entry);
            }
        }
        if let Some(ffmpeg) = self.find_ffmpeg_executable().await
            && let Some(probe) = self.run_encoders_probe(&ffmpeg).await
        {
            let output = &probe.stdout;
            if output.contains("libx264") {
                h264.push(json!({ "encoder": "libx264", "hardware": false }));
            }
            if output.contains("libx265") {
                hevc.push(json!({ "encoder": "libx265", "hardware": false }));
            }
            if output.contains("libsvtav1") {
                av1.push(json!({ "encoder": "libsvtav1", "hardware": false }));
            }
        }
        let mut result = Map::new();
        result.insert("h264".to_string(), Value::Array(h264));
        result.insert("hevc".to_string(), Value::Array(hevc));
        result.insert("av1".to_string(), Value::Array(av1));
        Value::Object(result)
    }

    /// `getCodecCapabilities`: {h264, hevc, av1} arrays of {encoder, hardware}.
    /// Java computes this on each call (hardware-encoder list itself is cached).
    pub async fn codec_capabilities(&self) -> Value {
        self.compute_codec_capabilities().await
    }

    // ------------------------------------------------------------ HLS / conversion helpers

    pub async fn best_gpu_selection(&self) -> Value {
        self.gpu.get_best_selection().await
    }

    pub async fn best_nvidia_device_index(&self) -> Option<String> {
        self.gpu.best_nvidia_device_index().await
    }

    pub async fn best_qsv_device_path(&self) -> Option<String> {
        self.gpu.best_device_path("intel").await
    }

    /// Java's `getBestVaaPiDevicePath` (AMD entry device path).
    pub async fn best_vaapi_device_path(&self) -> Option<String> {
        self.gpu.best_device_path("amd").await
    }

    /// Java's `getBestAmfGpu` (AMD GPU info, or None).
    pub async fn best_amf_gpu(&self) -> Option<Value> {
        self.gpu.best_gpu_for("amd").await
    }

    // ------------------------------------------------------------ decoders / hwaccel

    /// `decoderToHwaccelType`.
    pub fn decoder_to_hwaccel_type(decoder: &str) -> Option<&'static str> {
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

    async fn probe_supported_decoders(&self) -> HashSet<String> {
        let mut names = HashSet::new();
        let Some(ffmpeg) = self.find_ffmpeg_executable().await else {
            return names;
        };
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-decoders"]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        cmd.kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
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
                            names.insert(parts[1].to_string());
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                debug!("Failed to query ffmpeg decoders: {}", e);
            }
            Err(_) => {
                debug!("ffmpeg -decoders probe timed out");
            }
        }
        names
    }

    async fn is_hwaccel_usable(&self, hwaccel_type: &str) -> bool {
        {
            let usable = Self::lock(&self.probed_usable_hwaccels, "usable-hwaccels");
            if usable.contains(hwaccel_type) {
                return true;
            }
            let failed = Self::lock(&self.probed_failed_hwaccels, "failed-hwaccels");
            if failed.contains(hwaccel_type) {
                return false;
            }
        }
        let Some(ffmpeg) = self.find_ffmpeg_executable().await else {
            return false;
        };
        let mut cmd = Command::new(&ffmpeg);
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
        ]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        let mut output = String::new();
        let mut timed_out = false;
        let success = match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
            Ok(Ok(out)) => {
                let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
                output = combined;
                out.status.success()
            }
            Ok(Err(e)) => {
                Self::lock(&self.probed_failed_hwaccels, "failed-hwaccels")
                    .insert(hwaccel_type.to_string());
                debug!("Failed to probe hardware device '{}': {}", hwaccel_type, e);
                return false;
            }
            Err(_) => {
                timed_out = true;
                debug!("Hardware device probe timed out for '{}'", hwaccel_type);
                false
            }
        };
        if success {
            Self::lock(&self.probed_usable_hwaccels, "usable-hwaccels")
                .insert(hwaccel_type.to_string());
            debug!("Hardware device '{}' is usable", hwaccel_type);
        } else {
            Self::lock(&self.probed_failed_hwaccels, "failed-hwaccels")
                .insert(hwaccel_type.to_string());
            let trimmed = if timed_out { "" } else { output.trim() };
            debug!(
                "Hardware device '{}' not usable: {}",
                hwaccel_type,
                trimmed.replace('\n', " ")
            );
        }
        success
    }

    async fn decoder_is_usable(&self, decoder: &str) -> bool {
        let Some(hwaccel_type) = Self::decoder_to_hwaccel_type(decoder) else {
            return false;
        };
        if hwaccel_type == "mf" {
            return cfg!(windows);
        }
        self.is_hwaccel_usable(hwaccel_type).await
    }

    async fn first_usable_decoder(
        &self,
        supported: &HashSet<String>,
        candidates: &[&str],
    ) -> Option<String> {
        for candidate in candidates {
            if supported.contains(*candidate) && self.decoder_is_usable(candidate).await {
                return Some((*candidate).to_string());
            }
        }
        None
    }

    /// `getHardwareDecoder(String codec)`.
    pub async fn get_hardware_decoder(&self, codec: Option<&str>) -> Option<String> {
        let supported = {
            let mut guard = self.supported_decoders.lock().await;
            if guard.is_none() {
                *guard = Some(self.probe_supported_decoders().await);
            }
            guard.as_ref().cloned().unwrap_or_default()
        };
        let codec = codec?;
        let lower = codec.to_lowercase();
        let is_h264 = lower.contains("h264") || lower.contains("avc");
        let is_hevc = lower.contains("hevc") || lower.contains("h265");
        let is_vp9 = lower.contains("vp9");
        let is_av1 = lower.contains("av1");
        if is_h264 {
            return self
                .first_usable_decoder(
                    &supported,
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
                    ],
                )
                .await;
        } else if is_hevc {
            return self
                .first_usable_decoder(
                    &supported,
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
                    ],
                )
                .await;
        } else if is_vp9 {
            return self
                .first_usable_decoder(&supported, &["vp9_cuvid", "vp9_qsv", "vp9_vaapi"])
                .await;
        } else if is_av1 {
            return self
                .first_usable_decoder(
                    &supported,
                    &[
                        "av1_cuvid",
                        "av1_qsv",
                        "av1_amf",
                        "av1_d3d11va",
                        "av1_dxva2",
                        "av1_mf",
                        "av1_vaapi",
                    ],
                )
                .await;
        }
        None
    }

    // ------------------------------------------------------------ per-device probing

    /// `probeEncodersForDevice`: probes which encoders a specific GPU supports.
    pub async fn probe_encoders_for_device(&self, gpu: &Value) -> HashSet<String> {
        let mut supported = HashSet::new();
        let Some(ffmpeg) = self.find_ffmpeg_executable().await else {
            return supported;
        };
        let vendor = gpu.get("vendor").and_then(Value::as_str).unwrap_or("");
        let candidates: &[&str] = match vendor {
            "NVIDIA" => &["h264_nvenc", "hevc_nvenc", "av1_nvenc"],
            "INTEL" => &["h264_qsv", "hevc_qsv", "av1_qsv"],
            "AMD" => &["h264_vaapi", "hevc_vaapi", "av1_vaapi"],
            _ => return supported,
        };
        let device_path = gpu
            .get("devicePath")
            .filter(|v| !v.is_null())
            .and_then(Value::as_str);
        let device_label = device_path.map(str::to_string).unwrap_or_else(|| {
            gpu.get("deviceIndex")
                .and_then(Value::as_i64)
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".to_string())
        });
        for enc in candidates {
            let mut cmd = Command::new(&ffmpeg);
            let vaapi_device_arg = device_path
                .map(|p| format!("vaapi=va:{p}"))
                .unwrap_or_default();
            if enc.ends_with("_vaapi") && device_path.is_some() {
                cmd.args([
                    "-v",
                    "error",
                    "-hide_banner",
                    "-init_hw_device",
                    vaapi_device_arg.as_str(),
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=0.1:size=320x240:rate=1",
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    enc,
                    "-frames:v",
                    "1",
                    "-f",
                    "null",
                    "-",
                ]);
            } else if enc.ends_with("_qsv")
                && device_path.is_some_and(|p| p.starts_with("/dev/dri/"))
            {
                cmd.args([
                    "-v",
                    "error",
                    "-hide_banner",
                    "-init_hw_device",
                    vaapi_device_arg.as_str(),
                    "-init_hw_device",
                    "qsv=hw@va",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=0.1:size=320x240:rate=1",
                    "-vf",
                    "format=nv12,hwupload=extra_hw_frames=64",
                    "-c:v",
                    enc,
                    "-frames:v",
                    "1",
                    "-f",
                    "null",
                    "-",
                ]);
            } else if enc.ends_with("_qsv") || enc.ends_with("_nvenc") || enc.ends_with("_amf") {
                cmd.args([
                    "-v",
                    "error",
                    "-hide_banner",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=0.1:size=320x240:rate=1",
                    "-c:v",
                    enc,
                    "-frames:v",
                    "1",
                    "-f",
                    "null",
                    "-",
                ]);
            } else {
                continue;
            }
            cmd.stdin(Stdio::null());
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
            cmd.kill_on_drop(true);
            match tokio::time::timeout(Duration::from_secs(15), cmd.status()).await {
                Ok(Ok(status)) => {
                    if status.success() {
                        supported.insert((*enc).to_string());
                        info!("Device {} supports {}", device_label, enc);
                    }
                }
                Ok(Err(e)) => {
                    debug!(
                        "Per-device probe failed: {} on {}: {}",
                        enc, device_label, e
                    );
                }
                Err(_) => {
                    debug!("Per-device probe timed out: {} on {}", enc, device_label);
                }
            }
        }
        supported
    }

    // ------------------------------------------------------------ failure tracking

    /// `invalidateEncoder`: mark an encoder permanently failed after runtime errors.
    pub fn invalidate_encoder(&self, encoder: &str) {
        Self::lock(&self.probed_failed, "failed-encoders").insert(encoder.to_string());
        Self::lock(&self.probed_usable, "usable-encoders").remove(encoder);
        match self.available_hw.lock() {
            Ok(mut g) => {
                if let Some(list) = g.as_mut()
                    && let Some(pos) = list.iter().position(|e| e == encoder)
                {
                    list.remove(pos);
                }
            }
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                if let Some(list) = g.as_mut()
                    && let Some(pos) = list.iter().position(|e| e == encoder)
                {
                    list.remove(pos);
                }
            }
        }
        match self.hardware_encoder.lock() {
            Ok(mut g) => {
                if g.as_deref() == Some(encoder) {
                    *g = None;
                }
            }
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                if g.as_deref() == Some(encoder) {
                    *g = None;
                }
            }
        }
        warn!("Encoder '{}' invalidated due to runtime failure", encoder);
    }

    /// `recordEncoderFailure`: invalidates after 5 failures in a rolling 5-minute window.
    pub fn record_encoder_failure(&self, encoder: &str) {
        let now = now_ms();
        let mut timestamps = match self.encoder_failure_timestamps.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("FFmpegDiscoveryService: encoder failure tracker poisoned; recovering");
                poisoned.into_inner()
            }
        };
        let failures = timestamps.entry(encoder.to_string()).or_default();
        failures.push(now);
        failures.retain(|t| now - *t <= ENCODER_FAILURE_WINDOW_MS);
        warn!(
            "Encoder '{}' failure {}/{} in the last 5 minutes",
            encoder,
            failures.len(),
            ENCODER_MAX_FAILURES
        );
        if failures.len() >= ENCODER_MAX_FAILURES {
            self.invalidate_encoder(encoder);
            failures.clear();
        }
    }

    pub fn get_invalidated_encoders_count(&self) -> usize {
        Self::lock(&self.probed_failed, "failed-encoders").len()
    }

    pub fn invalidated_encoders(&self) -> Vec<String> {
        let failed = Self::lock(&self.probed_failed, "failed-encoders");
        let mut out: Vec<String> = failed.iter().cloned().collect();
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu_detection::GpuDetectionService;

    #[test]
    fn filter_priority_keeps_priority_order_and_ignores_unknown() {
        let text =
            "h264_vaapi h264_nvenc libx264 av1_amf h264_videotoolbox bogus_encoder hevc_nvenc";
        let filtered = FfmpegDiscoveryService::filter_priority_encoders(text);
        assert_eq!(
            filtered,
            vec![
                "h264_nvenc",
                "hevc_nvenc",
                "h264_videotoolbox",
                "av1_amf",
                "h264_vaapi"
            ]
        );
        assert!(FfmpegDiscoveryService::filter_priority_encoders("libx264").is_empty());
    }

    #[test]
    fn decoder_hwaccel_type_mapping_matches_java() {
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("h264_cuvid"),
            Some("cuda")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("hevc_vaapi"),
            Some("vaapi")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("av1_qsv"),
            Some("qsv")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("h264_videotoolbox"),
            Some("videotoolbox")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("hevc_amf"),
            Some("amf")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("h264_v4l2m2m"),
            Some("v4l2m2m")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("h264_d3d11va"),
            Some("d3d11va")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("h264_dxva2"),
            Some("dxva2")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("hevc_mf"),
            Some("mf")
        );
        assert_eq!(
            FfmpegDiscoveryService::decoder_to_hwaccel_type("h264"),
            None
        );
    }

    #[test]
    fn invalidation_and_failure_threshold() {
        let gpu = Arc::new(GpuDetectionService::new());
        let svc = FfmpegDiscoveryService::new(gpu);
        svc.invalidate_encoder("h264_nvenc");
        assert_eq!(svc.invalidated_encoders(), vec!["h264_nvenc".to_string()]);

        for _ in 0..4 {
            svc.record_encoder_failure("hevc_qsv");
        }
        assert_eq!(svc.invalidated_encoders(), vec!["h264_nvenc".to_string()]);
        svc.record_encoder_failure("hevc_qsv");
        assert_eq!(
            svc.invalidated_encoders(),
            vec!["h264_nvenc".to_string(), "hevc_qsv".to_string()]
        );
    }
}
