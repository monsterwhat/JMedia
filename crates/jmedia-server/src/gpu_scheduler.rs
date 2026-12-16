//! GPU scheduler (port of `Services/GpuScheduler.java`): capability-filtered,
//! load-balanced GPU leases for hardware-accelerated video encoding.
//!
//! Each variant/transcode acquires one lease per hardware encoder process and
//! releases it when the process exits. `HlsService`, `VideoConversionService`
//! and `TranscodingService` share the same scheduler instance (via
//! `FfmpegDiscoveryService::gpu_scheduler()` or an `Arc<GpuScheduler>` stored in
//! `AppState`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tracing::{debug, info, warn};

use crate::gpu_detection::{GpuDetectionService, SharedGpuDetection};

/// `GpuScheduler.GpuLease`: a leased GPU from the heterogeneous pool.
#[derive(Debug, Clone)]
pub struct GpuLease {
    pub gpu: Value,
}

impl GpuLease {
    pub fn gpu(&self) -> &Value {
        &self.gpu
    }

    pub fn vendor(&self) -> &str {
        self.gpu.get("vendor").and_then(Value::as_str).unwrap_or("")
    }

    pub fn name(&self) -> &str {
        self.gpu.get("name").and_then(Value::as_str).unwrap_or("")
    }

    pub fn device_path(&self) -> Option<&str> {
        self.gpu
            .get("devicePath")
            .filter(|v| !v.is_null())
            .and_then(Value::as_str)
    }

    pub fn device_index(&self) -> Option<i64> {
        self.gpu.get("deviceIndex").and_then(Value::as_i64)
    }

    pub fn supports_encoder(&self, encoder: &str) -> bool {
        self.gpu
            .get("supportedEncoders")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().any(|v| v.as_str() == Some(encoder)))
            .unwrap_or(false)
    }
}

pub struct GpuScheduler {
    gpu: SharedGpuDetection,
    load_by_key: Mutex<HashMap<String, Arc<AtomicI64>>>,
}

impl Default for GpuScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuScheduler {
    /// Standalone scheduler with its own lazily-detected GPU cache.
    pub fn new() -> Self {
        Self::with_gpu(Arc::new(GpuDetectionService::new()))
    }

    /// Scheduler sharing an existing `GpuDetectionService` instance.
    pub fn with_gpu(gpu: SharedGpuDetection) -> Self {
        Self {
            gpu,
            load_by_key: Mutex::new(HashMap::new()),
        }
    }

    pub fn gpu(&self) -> &SharedGpuDetection {
        &self.gpu
    }

    fn key_of(gpu: &Value) -> String {
        if let Some(path) = gpu
            .get("devicePath")
            .filter(|v| !v.is_null())
            .and_then(Value::as_str)
        {
            return path.to_string();
        }
        let vendor = gpu.get("vendor").and_then(Value::as_str).unwrap_or("");
        let index = gpu.get("deviceIndex").and_then(Value::as_i64).unwrap_or(-1);
        format!("{vendor}:{index}")
    }

    fn load_counter(&self, key: &str) -> Arc<AtomicI64> {
        let mut map = match self.load_by_key.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("GpuScheduler: load map mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(AtomicI64::new(0)))
            .clone()
    }

    fn gpu_supports_encoder(gpu: &Value, encoder: &str) -> bool {
        gpu.get("supportedEncoders")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().any(|v| v.as_str() == Some(encoder)))
            .unwrap_or(false)
    }

    /// `GpuScheduler.acquire`: pick the least-loaded capable GPU for the
    /// requested encoder/codec family, or `None` when software should be used.
    pub async fn acquire(&self, video_codec: Option<&str>, hw_encoder: &str) -> Option<GpuLease> {
        let pool = self.gpu.get_usable_gpus().await;
        if pool.is_empty() || hw_encoder.is_empty() || hw_encoder.starts_with("libx") {
            return None;
        }
        let codec_family = codec_family_of(video_codec);
        let backend = backend_of(hw_encoder);
        let eligible: Vec<Value> = pool
            .into_iter()
            .filter(|g| backend_of_gpu(g) == backend)
            .filter(|g| Self::gpu_supports_encoder(g, hw_encoder))
            .filter(|g| {
                codec_family
                    .map(|family| Self::gpu_supports_encoder(g, &format!("{family}_{backend}")))
                    .unwrap_or(true)
            })
            .collect();
        if eligible.is_empty() {
            debug!(
                "GpuScheduler: no capable GPU for codec={} encoder={}, software fallback",
                video_codec.unwrap_or("null"),
                hw_encoder
            );
            return None;
        }
        let best = eligible.into_iter().min_by_key(|g| {
            let key = Self::key_of(g);
            self.load_counter(&key).load(Ordering::SeqCst)
        })?;
        let key = Self::key_of(&best);
        let load = self.load_counter(&key).fetch_add(1, Ordering::SeqCst) + 1;
        info!(
            "GpuScheduler: acquired {} for codec={} encoder={} (load={})",
            key,
            video_codec.unwrap_or("null"),
            hw_encoder,
            load
        );
        Some(GpuLease { gpu: best })
    }

    /// `GpuScheduler.release`: decrement the lease's GPU load (clamped at 0).
    pub fn release(&self, lease: &GpuLease) {
        if lease.gpu.is_null() {
            return;
        }
        let key = Self::key_of(&lease.gpu);
        let counter = self.load_counter(&key);
        let mut remaining = counter.fetch_sub(1, Ordering::SeqCst) - 1;
        if remaining < 0 {
            counter.store(0, Ordering::SeqCst);
            remaining = 0;
        }
        info!("GpuScheduler: released {} (load={})", key, remaining);
    }

    /// Convenience wrapper for Java-style nullable leases.
    pub fn release_opt(&self, lease: Option<&GpuLease>) {
        if let Some(lease) = lease {
            self.release(lease);
        }
    }
}

/// `GpuScheduler.codecFamilyOf`.
pub fn codec_family_of(video_codec: Option<&str>) -> Option<&'static str> {
    let codec = video_codec?;
    let c = codec.to_lowercase();
    if c.contains("av1") {
        return Some("av1");
    }
    if c.contains("hevc") || c.contains("h265") || c.contains("h.265") {
        return Some("hevc");
    }
    if c.contains("h264") || c.contains("avc") || c.contains("h.264") {
        return Some("h264");
    }
    if c.contains("vp9") {
        return Some("vp9");
    }
    None
}

/// `GpuScheduler.backendOf`: maps encoder names to vendor backend names.
pub fn backend_of(encoder: &str) -> String {
    if encoder.is_empty() {
        return String::new();
    }
    if encoder.contains("nvenc") || encoder.contains("cuvid") || encoder.contains("cuda") {
        return "nvenc".to_string();
    }
    if encoder.contains("qsv") {
        return "qsv".to_string();
    }
    if encoder.contains("vaapi") {
        return "vaapi".to_string();
    }
    if encoder.contains("amf") {
        return "amf".to_string();
    }
    if encoder.contains("videotoolbox") {
        return "videotoolbox".to_string();
    }
    encoder.to_string()
}

/// `GpuScheduler.backendOfGpu`.
pub fn backend_of_gpu(g: &Value) -> String {
    let vendor = g.get("vendor").and_then(Value::as_str).unwrap_or("");
    match vendor {
        "NVIDIA" => "nvenc".to_string(),
        "INTEL" => {
            let supports_qsv = g
                .get("supportedEncoders")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter().any(|v| {
                        matches!(
                            v.as_str(),
                            Some("h264_qsv") | Some("hevc_qsv") | Some("av1_qsv")
                        )
                    })
                })
                .unwrap_or(false);
            if supports_qsv {
                "qsv".to_string()
            } else {
                "vaapi".to_string()
            }
        }
        "AMD" => "vaapi".to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codec_families_match_java() {
        assert_eq!(codec_family_of(Some("h264")), Some("h264"));
        assert_eq!(codec_family_of(Some("avc1")), Some("h264"));
        assert_eq!(codec_family_of(Some("HEVC")), Some("hevc"));
        assert_eq!(codec_family_of(Some("h265")), Some("hevc"));
        assert_eq!(codec_family_of(Some("av1")), Some("av1"));
        assert_eq!(codec_family_of(Some("vp9")), Some("vp9"));
        assert_eq!(codec_family_of(Some("mpeg2video")), None);
        assert_eq!(codec_family_of(None), None);
    }

    #[test]
    fn backends_match_java() {
        assert_eq!(backend_of("h264_nvenc"), "nvenc");
        assert_eq!(backend_of("hevc_cuvid"), "nvenc");
        assert_eq!(backend_of("h264_qsv"), "qsv");
        assert_eq!(backend_of("hevc_vaapi"), "vaapi");
        assert_eq!(backend_of("h264_amf"), "amf");
        assert_eq!(backend_of("h264_videotoolbox"), "videotoolbox");
        assert_eq!(backend_of("weird"), "weird");
        assert_eq!(backend_of(""), "");

        let nvidia = json!({"vendor":"NVIDIA","supportedEncoders":["h264_nvenc"]});
        assert_eq!(backend_of_gpu(&nvidia), "nvenc");
        let intel_qsv = json!({"vendor":"INTEL","supportedEncoders":["h264_qsv","hevc_qsv"]});
        assert_eq!(backend_of_gpu(&intel_qsv), "qsv");
        let intel_vaapi = json!({"vendor":"INTEL","supportedEncoders":[]});
        assert_eq!(backend_of_gpu(&intel_vaapi), "vaapi");
        let amd = json!({"vendor":"AMD","supportedEncoders":["h264_vaapi"]});
        assert_eq!(backend_of_gpu(&amd), "vaapi");
        let unknown = json!({"vendor":"UNKNOWN","supportedEncoders":[]});
        assert_eq!(backend_of_gpu(&unknown), "");
    }

    #[test]
    fn lease_accessors_read_gpu_json() {
        let gpu = json!({
            "vendor": "AMD",
            "name": "RX 7900",
            "devicePath": "/dev/dri/renderD129",
            "deviceIndex": 0,
            "supportedEncoders": ["h264_vaapi", "hevc_vaapi"]
        });
        let lease = GpuLease { gpu };
        assert_eq!(lease.vendor(), "AMD");
        assert_eq!(lease.name(), "RX 7900");
        assert_eq!(lease.device_path(), Some("/dev/dri/renderD129"));
        assert_eq!(lease.device_index(), Some(0));
        assert!(lease.supports_encoder("h264_vaapi"));
        assert!(!lease.supports_encoder("av1_vaapi"));

        let nvidia = GpuLease {
            gpu: json!({"vendor":"NVIDIA","name":"RTX","devicePath":null,"deviceIndex":1,"supportedEncoders":[]}),
        };
        assert_eq!(nvidia.device_path(), None);
        assert_eq!(nvidia.device_index(), Some(1));
    }
}
