//! GPU detection for the system info endpoint (port of
//! `Services/GpuDetectionService.java`): NVIDIA via `nvidia-smi`, Linux VAAPI
//! render nodes and Windows FFmpeg hardware-device probes, with the best
//! selection per vendor exposed to `GET /api/system/gpu-info`.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

#[allow(clippy::too_many_arguments)]
fn gpu_json(
    vendor: &str,
    gpu_type: &str,
    name: &str,
    device_path: Option<&str>,
    device_index: i64,
    vram_mb: i64,
    driver_version: &str,
    supported_encoders: &[&str],
) -> Value {
    json!({
        "vendor": vendor,
        "type": gpu_type,
        "name": name,
        "devicePath": device_path,
        "deviceIndex": device_index,
        "vramMb": vram_mb,
        "hasEncoder": true,
        "hasDecoder": true,
        "driverVersion": driver_version,
        "supportedEncoders": supported_encoders,
    })
}

fn gpus_of_vendor(gpus: &[Value], vendor: &str) -> Vec<Value> {
    gpus.iter()
        .filter(|g| g.get("vendor").and_then(Value::as_str) == Some(vendor))
        .cloned()
        .collect()
}

fn max_vram(gpus: Vec<Value>) -> Option<Value> {
    let mut best: Option<Value> = None;
    for gpu in gpus {
        let vram = gpu.get("vramMb").and_then(Value::as_i64).unwrap_or(0);
        let replace = match &best {
            None => true,
            Some(current) => {
                let current_vram = current.get("vramMb").and_then(Value::as_i64).unwrap_or(0);
                vram > current_vram
            }
        };
        if replace {
            best = Some(gpu);
        }
    }
    best
}

/// `selectBest`: best NVIDIA > AMD > Intel by VRAM, else the first GPU.
fn select_best_from_gpus(gpus: &[Value]) -> Value {
    let nvidia = max_vram(gpus_of_vendor(gpus, "NVIDIA"));
    let amd = max_vram(gpus_of_vendor(gpus, "AMD"));
    let intel = max_vram(gpus_of_vendor(gpus, "INTEL"));
    let best_overall = nvidia
        .clone()
        .or_else(|| amd.clone())
        .or_else(|| intel.clone())
        .or_else(|| gpus.first().cloned());
    json!({
        "nvidia": nvidia.unwrap_or(Value::Null),
        "amd": amd.unwrap_or(Value::Null),
        "intel": intel.unwrap_or(Value::Null),
        "bestOverall": best_overall.unwrap_or(Value::Null),
    })
}

async fn run_capture(
    program: &str,
    args: &[&str],
    timeout_secs: u64,
) -> Option<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await {
        Ok(Ok(out)) => Some(out),
        Ok(Err(e)) => {
            debug!("GPU detection: '{}' could not run: {}", program, e);
            None
        }
        Err(_) => {
            warn!(
                "GPU detection: '{}' timed out after {}s, process destroyed",
                program, timeout_secs
            );
            None
        }
    }
}

async fn probe_success(program: &str, args: &[&str], timeout_secs: u64) -> bool {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.status()).await {
        Ok(Ok(status)) => status.success(),
        Ok(Err(e)) => {
            debug!("GPU detection probe '{}' failed: {}", program, e);
            false
        }
        Err(_) => {
            warn!(
                "GPU detection: '{}' probe timed out after {}s, process destroyed",
                program, timeout_secs
            );
            false
        }
    }
}

async fn find_ffmpeg_for_gpu() -> Option<String> {
    if probe_success("ffmpeg", &["-version"], 5).await {
        return Some("ffmpeg".to_string());
    }
    if cfg!(windows) && probe_success("ffmpeg.exe", &["-version"], 5).await {
        return Some("ffmpeg.exe".to_string());
    }
    None
}

async fn probe_ffmpeg_hw_device(ffmpeg: &str, device_type: &str) -> bool {
    let args = [
        "-v",
        "error",
        "-init_hw_device",
        device_type,
        "-f",
        "lavfi",
        "-i",
        "nullsrc=s=1x1:d=0.1",
        "-f",
        "null",
        "-",
    ];
    let Some(out) = run_capture(ffmpeg, &args, 10).await else {
        return false;
    };
    let success = out.status.success();
    if success {
        info!("GPU: '{}' device type is usable", device_type);
    } else {
        let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        debug!(
            "Windows GPU: '{}' not usable: {}",
            device_type,
            combined.trim().replace('\n', " ")
        );
    }
    success
}

async fn probe_ffmpeg_encoders_contain(ffmpeg: &str, encoder_name: &str) -> bool {
    let Some(out) = run_capture(ffmpeg, &["-hide_banner", "-encoders"], 10).await else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.contains(encoder_name) {
        return true;
    }
    debug!("Failed to probe encoder '{}': not listed", encoder_name);
    false
}

async fn detect_nvidia() -> Vec<Value> {
    let args = [
        "--query-gpu=index,name,memory.total,driver_version",
        "--format=csv,noheader,nounits",
    ];
    let Some(out) = run_capture("nvidia-smi", &args, 5).await else {
        debug!("NVIDIA detection failed: nvidia-smi not available");
        return Vec::new();
    };
    if !out.status.success() {
        debug!(
            "NVIDIA detection failed: nvidia-smi exit {:?}",
            out.status.code()
        );
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut gpus = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 4 {
            continue;
        }
        // Java parses each line inside the outer try/catch: a malformed line
        // aborts the rest of the scan and keeps the GPUs already collected.
        let (Ok(index), Ok(vram)) = (
            parts[0].trim().parse::<i64>(),
            parts[2].trim().parse::<i64>(),
        ) else {
            debug!(
                "NVIDIA detection failed: unparseable nvidia-smi line '{}'",
                line
            );
            return gpus;
        };
        let name = parts[1].trim();
        let driver = parts[3].trim();
        gpus.push(gpu_json(
            "NVIDIA",
            "DISCRETE",
            name,
            None,
            index,
            vram,
            driver,
            &["h264_nvenc", "hevc_nvenc", "av1_nvenc"],
        ));
    }
    gpus
}

async fn detect_vaapi() -> Vec<Value> {
    let mut gpus = Vec::new();
    let Ok(meta) = tokio::fs::metadata("/dev/dri").await else {
        return gpus;
    };
    if !meta.is_dir() {
        return gpus;
    }
    let mut render_nodes: Vec<String> = Vec::new();
    match tokio::fs::read_dir("/dev/dri").await {
        Ok(mut rd) => loop {
            match rd.next_entry().await {
                Ok(Some(entry)) => {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with("renderD") {
                        render_nodes.push(name);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("Failed to list /dev/dri: {}", e);
                    break;
                }
            }
        },
        Err(e) => {
            debug!("Could not read /dev/dri: {}", e);
            return gpus;
        }
    }
    render_nodes.sort();
    if render_nodes.is_empty() {
        return gpus;
    }
    let Some(ffmpeg) = find_ffmpeg_for_gpu().await else {
        warn!("FFmpeg not found for VAAPI detection");
        return gpus;
    };
    for node in render_nodes {
        let device_path = format!("/dev/dri/{node}");
        let vendor_hex =
            match tokio::fs::read_to_string(format!("/sys/class/drm/{node}/device/vendor")).await {
                Ok(v) => v.trim().to_string(),
                Err(e) => {
                    debug!("Could not read vendor for {}: {}", node, e);
                    String::new()
                }
            };
        let (vendor, encoders): (&str, &[&str]) = if vendor_hex.eq_ignore_ascii_case("0x8086") {
            ("INTEL", &["h264_qsv", "hevc_qsv", "av1_qsv"])
        } else if vendor_hex.eq_ignore_ascii_case("0x1002") {
            ("AMD", &["h264_vaapi", "hevc_vaapi", "av1_vaapi"])
        } else {
            continue;
        };
        let device_type = format!("vaapi=va:{device_path}");
        if !probe_ffmpeg_hw_device(&ffmpeg, &device_type).await {
            debug!("VAAPI device {} not usable via ffmpeg", node);
            continue;
        }
        gpus.push(gpu_json(
            vendor,
            "INTEGRATED",
            &format!("VAAPI Device: {node}"),
            Some(&device_path),
            -1,
            0,
            "mesa-va-drivers",
            encoders,
        ));
    }
    gpus
}

async fn detect_windows_gpu() -> Vec<Value> {
    let mut gpus = Vec::new();
    if !cfg!(windows) {
        return gpus;
    }
    let Some(ffmpeg) = find_ffmpeg_for_gpu().await else {
        warn!("FFmpeg not found for Windows GPU detection");
        return gpus;
    };
    if probe_ffmpeg_hw_device(&ffmpeg, "d3d11va").await {
        gpus.push(gpu_json(
            "UNKNOWN",
            "DISCRETE",
            "D3D11VA (DirectX 11 Video Acceleration)",
            Some("d3d11va"),
            0,
            0,
            "ffmpeg-probed",
            &[],
        ));
    }
    if probe_ffmpeg_hw_device(&ffmpeg, "dxva2").await {
        gpus.push(gpu_json(
            "UNKNOWN",
            "DISCRETE",
            "DXVA2 (DirectX Video Acceleration 2)",
            Some("dxva2"),
            0,
            0,
            "ffmpeg-probed",
            &[],
        ));
    }
    if probe_ffmpeg_hw_device(&ffmpeg, "qsv").await {
        gpus.push(gpu_json(
            "INTEL",
            "INTEGRATED",
            "Intel QuickSync (QSV)",
            Some("qsv"),
            0,
            0,
            "ffmpeg-probed",
            &["h264_qsv", "hevc_qsv", "av1_qsv"],
        ));
    }
    if probe_ffmpeg_hw_device(&ffmpeg, "amf").await {
        gpus.push(gpu_json(
            "AMD",
            "DISCRETE",
            "AMD Advanced Media Framework (AMF)",
            Some("amf"),
            0,
            0,
            "ffmpeg-probed",
            &["h264_amf", "hevc_amf", "av1_amf"],
        ));
    }
    if probe_ffmpeg_encoders_contain(&ffmpeg, "h264_mf").await {
        gpus.push(gpu_json(
            "UNKNOWN",
            "DISCRETE",
            "MediaFoundation (h264_mf)",
            Some("mf"),
            0,
            0,
            "ffmpeg-probed",
            &["h264_mf"],
        ));
    }
    if probe_ffmpeg_encoders_contain(&ffmpeg, "hevc_mf").await {
        gpus.push(gpu_json(
            "UNKNOWN",
            "DISCRETE",
            "MediaFoundation (hevc_mf)",
            Some("mf"),
            0,
            0,
            "ffmpeg-probed",
            &["hevc_mf"],
        ));
    }
    gpus
}

#[derive(Clone)]
struct GpuCache {
    selection: Value,
    all: Vec<Value>,
}

pub struct GpuDetectionService {
    cache: Mutex<Option<GpuCache>>,
}

impl Default for GpuDetectionService {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuDetectionService {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(None),
        }
    }

    async fn detect_gpus_into_cache(&self) -> GpuCache {
        info!("Starting GPU detection...");
        let mut all = Vec::new();
        all.extend(detect_nvidia().await);
        all.extend(detect_vaapi().await);
        all.extend(detect_windows_gpu().await);
        let selection = select_best_from_gpus(&all);
        let best_name = selection
            .get("bestOverall")
            .filter(|v| !v.is_null())
            .and_then(|g| g.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("None");
        info!(
            "GPU detection completed. Pool size: {}, Best GPU: {}",
            all.len(),
            best_name
        );
        for g in &all {
            let name = g.get("name").and_then(Value::as_str).unwrap_or("?");
            let vendor = g.get("vendor").and_then(Value::as_str).unwrap_or("?");
            let path = g
                .get("devicePath")
                .and_then(Value::as_str)
                .unwrap_or("null");
            let index = g.get("deviceIndex").and_then(Value::as_i64).unwrap_or(-1);
            let encoders = g.get("supportedEncoders").cloned().unwrap_or(json!([]));
            info!(
                "GPU pool entry: {} vendor={} path={} idx={} encoders={}",
                name, vendor, path, index, encoders
            );
        }
        GpuCache { selection, all }
    }

    async fn ensure_detected(&self) -> GpuCache {
        let mut guard = self.cache.lock().await;
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
        let detected = self.detect_gpus_into_cache().await;
        *guard = Some(detected.clone());
        detected
    }

    /// `getBestGpuSelection`: lazily detects on first use, caches afterwards.
    pub async fn get_best_selection(&self) -> Value {
        self.ensure_detected().await.selection
    }

    /// `getUsableGpus`: full heterogeneous GPU pool (multi-GPU aware).
    pub async fn get_usable_gpus(&self) -> Vec<Value> {
        self.ensure_detected().await.all
    }

    /// `refresh`: re-runs detection and replaces the cached pool/selection.
    pub async fn refresh(&self) {
        let detected = self.detect_gpus_into_cache().await;
        let mut guard = self.cache.lock().await;
        *guard = Some(detected);
    }

    /// Best GPU info (JSON object) for a vendor key (`nvidia`, `amd`, `intel`).
    pub async fn best_gpu_for(&self, vendor_key: &str) -> Option<Value> {
        let selection = self.get_best_selection().await;
        selection.get(vendor_key).filter(|v| !v.is_null()).cloned()
    }

    /// Best device path for a vendor entry (AMD VAAPI path / Intel QSV path).
    pub async fn best_device_path(&self, vendor: &str) -> Option<String> {
        let selection = self.get_best_selection().await;
        selection
            .get(vendor)
            .filter(|v| !v.is_null())
            .and_then(|g| g.get("devicePath"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// Best NVIDIA device index as a string (matches Java's helper).
    pub async fn best_nvidia_device_index(&self) -> Option<String> {
        let selection = self.get_best_selection().await;
        selection
            .get("nvidia")
            .filter(|v| !v.is_null())
            .and_then(|g| g.get("deviceIndex"))
            .and_then(Value::as_i64)
            .map(|i| i.to_string())
    }
}

/// Shared instance helper used by FFmpeg discovery probes.
pub type SharedGpuDetection = Arc<GpuDetectionService>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_best_prefers_nvidia_then_amd_then_intel_by_vram() {
        let gpus = vec![
            gpu_json("INTEL", "INTEGRATED", "iGPU", Some("qsv"), 0, 0, "d", &[]),
            gpu_json("NVIDIA", "DISCRETE", "RTX 3060", None, 0, 8192, "d", &[]),
            gpu_json("NVIDIA", "DISCRETE", "RTX 4070", None, 1, 12282, "d", &[]),
            gpu_json(
                "AMD",
                "DISCRETE",
                "RX 7900",
                Some("/dev/dri/renderD129"),
                0,
                16384,
                "d",
                &[],
            ),
        ];
        let best = select_best_from_gpus(&gpus);
        assert_eq!(best["nvidia"]["name"], "RTX 4070");
        assert_eq!(best["amd"]["name"], "RX 7900");
        assert_eq!(best["intel"]["name"], "iGPU");
        assert_eq!(best["bestOverall"]["name"], "RTX 4070");

        let only_amd = vec![gpu_json(
            "AMD",
            "DISCRETE",
            "RX",
            Some("amf"),
            0,
            0,
            "d",
            &[],
        )];
        let sel = select_best_from_gpus(&only_amd);
        assert!(sel["nvidia"].is_null());
        assert_eq!(sel["bestOverall"]["name"], "RX");

        let unknown = vec![gpu_json(
            "UNKNOWN",
            "DISCRETE",
            "D3D11VA",
            Some("d3d11va"),
            0,
            0,
            "d",
            &[],
        )];
        let sel = select_best_from_gpus(&unknown);
        assert!(sel["nvidia"].is_null() && sel["amd"].is_null() && sel["intel"].is_null());
        assert_eq!(sel["bestOverall"]["name"], "D3D11VA");

        let empty = select_best_from_gpus(&[]);
        assert!(empty["bestOverall"].is_null());
        assert_eq!(empty.as_object().map(|m| m.len()), Some(4));
    }
}
