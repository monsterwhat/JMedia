//! HDR to SDR tone mapping for every FFmpeg pipeline (port of
//! `Services/HdrToneMapService.java`): detects PQ/HLG sources with ffprobe,
//! probes the installed FFmpeg's filters once, picks the best tone-mapping
//! method per command (QSV > VAAPI > libplacebo > OpenCL > CPU) and rewrites
//! finished FFmpeg commands (drops builder `-vf`/`-pix_fmt`, removes
//! `-hwaccel_output_format` when frames return to system memory, inserts
//! device setup before `-i`, adds the plan's `-vf`/`-pix_fmt` after `-c:v`).

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::process::Command;
use tracing::{info, warn};

use crate::ffmpeg_discovery::FfmpegDiscoveryService;
use crate::gpu_detection::GpuDetectionService;

/// Tallest live stream the CPU tone mapper can keep up with.
pub const CPU_REALTIME_MAX_HEIGHT: i32 = 1080;

/// HDR10/HLG to SDR BT.709 on the CPU: linearise, BT.2020 to BT.709, Hable curve, back to 8-bit BT.709.
pub const CPU_TONE_MAP: &str = "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Qsv,
    Vaapi,
    Libplacebo,
    Opencl,
    Cpu,
}

#[allow(non_upper_case_globals)]
impl Method {
    pub const QSV: Method = Method::Qsv;
    pub const VAAPI: Method = Method::Vaapi;
    pub const LIBPLACEBO: Method = Method::Libplacebo;
    pub const OPENCL: Method = Method::Opencl;
    pub const CPU: Method = Method::Cpu;

    pub fn name(self) -> &'static str {
        match self {
            Method::Qsv => "QSV",
            Method::Vaapi => "VAAPI",
            Method::Libplacebo => "libplacebo",
            Method::Opencl => "OpenCL",
            Method::Cpu => "CPU",
        }
    }
}

/// Alias for callers using idiomatic Rust casing.
pub type ToneMapMethod = Method;

/// How to tone-map one command (`HdrToneMapService.Plan`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub method: Method,
    pub frames_on_device: bool,
    pub pre_input_args: Vec<String>,
    pub filter: String,
    pub software_pix_fmt: Option<String>,
    pub width: i32,
    pub height: i32,
}

impl Plan {
    pub fn method(&self) -> Method {
        self.method
    }
    pub fn frames_on_device(&self) -> bool {
        self.frames_on_device
    }
    pub fn pre_input_args(&self) -> &[String] {
        &self.pre_input_args
    }
    pub fn filter(&self) -> &str {
        &self.filter
    }
    pub fn software_pix_fmt(&self) -> Option<&str> {
        self.software_pix_fmt.as_deref()
    }
    pub fn width(&self) -> i32 {
        self.width
    }
    pub fn height(&self) -> i32 {
        self.height
    }
}

pub type ToneMapPlan = Plan;

/// True when the output cannot carry HDR: H.264 is always 8-bit SDR here.
pub fn needs_tone_map(source_is_hdr: bool, video_encoder: Option<&str>) -> bool {
    source_is_hdr
        && video_encoder
            .map(|v| v.contains("h264") || v == "libx264")
            .unwrap_or(false)
}

/// True when the file's main video stream is PQ (HDR10/HDR10+/DV base) or HLG.
pub fn is_hdr_transfer(color_transfer: Option<&str>) -> bool {
    let Some(transfer) = color_transfer else {
        return false;
    };
    let t = transfer.trim().to_lowercase();
    t == "smpte2084" || t == "arib-std-b67"
}

fn dims(src_w: i32, src_h: i32, h: i32) -> [i32; 2] {
    let mut w = if src_h > 0 {
        (src_w as f64 * h as f64 / src_h as f64).round() as i32
    } else {
        src_w
    };
    let mut h = h;
    if w % 2 != 0 {
        w -= 1;
    }
    if h % 2 != 0 {
        h -= 1;
    }
    [w, h]
}

fn parse_source_resolution(resolution: Option<&str>) -> (i32, i32) {
    let mut src_w = 1920;
    let mut src_h = 1080;
    if let Some(res) = resolution
        && res.contains('x')
    {
        let parts: Vec<&str> = res.split('x').collect();
        if parts.len() >= 2
            && let Ok(w) = parts[0].trim().parse::<i32>()
        {
            src_w = w;
            if let Ok(h) = parts[1].trim().parse::<i32>() {
                src_h = h;
            }
        }
    }
    (src_w, src_h)
}

/// Pure planner (`HdrToneMapService.plan(Set, ...)`).
pub fn plan_with_filters(
    filters: &HashSet<String>,
    hw_decoder: Option<&str>,
    video_encoder: Option<&str>,
    resolution: Option<&str>,
    target_height: i32,
    realtime: bool,
) -> Option<Plan> {
    let (src_w, src_h) = parse_source_resolution(resolution);
    let dec = hw_decoder.unwrap_or("");
    let enc = video_encoder.unwrap_or("");
    let x264 = enc == "libx264";
    let soft_fmt = if x264 { "yuv420p" } else { "nv12" };

    let h = if target_height > 0 && target_height < src_h {
        target_height
    } else {
        src_h
    };

    if dec.contains("qsv") && enc.contains("qsv") && filters.contains("vpp_qsv") {
        let wh = dims(src_w, src_h, h);
        return Some(Plan {
            method: Method::QSV,
            frames_on_device: true,
            pre_input_args: Vec::new(),
            filter: format!("vpp_qsv=w={}:h={}:format=nv12:tonemap=1", wh[0], wh[1]),
            software_pix_fmt: None,
            width: wh[0],
            height: wh[1],
        });
    }
    if dec.contains("vaapi") && enc.contains("vaapi") && filters.contains("tonemap_vaapi") {
        let wh = dims(src_w, src_h, h);
        let mut f = "tonemap_vaapi=format=nv12:t=bt709:m=bt709:p=bt709".to_string();
        if wh[1] != src_h && filters.contains("scale_vaapi") {
            f.push_str(&format!(",scale_vaapi=w={}:h={}", wh[0], wh[1]));
        }
        return Some(Plan {
            method: Method::VAAPI,
            frames_on_device: true,
            pre_input_args: Vec::new(),
            filter: f,
            software_pix_fmt: None,
            width: wh[0],
            height: wh[1],
        });
    }

    // Remaining methods take frames in system memory. A VAAPI encoder then
    // needs the result uploaded again.
    let upload = if enc.contains("vaapi") {
        ",format=nv12,hwupload"
    } else {
        ""
    };
    let pix_fmt = if enc.contains("vaapi") {
        None
    } else {
        Some(soft_fmt.to_string())
    };

    if filters.contains("libplacebo") {
        let wh = dims(src_w, src_h, h);
        let f = format!(
            "libplacebo=w={}:h={}:tonemapping=auto:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=yuv420p{}",
            wh[0], wh[1], upload
        );
        return Some(Plan {
            method: Method::LIBPLACEBO,
            frames_on_device: false,
            pre_input_args: Vec::new(),
            filter: f,
            software_pix_fmt: pix_fmt,
            width: wh[0],
            height: wh[1],
        });
    }
    if filters.contains("tonemap_opencl") {
        let wh = dims(src_w, src_h, h);
        let scale = if wh[1] != src_h {
            format!("scale={}:{},", wh[0], wh[1])
        } else {
            String::new()
        };
        let f = format!(
            "{}format=p010le,hwupload,tonemap_opencl=tonemap=hable:desat=0:t=bt709:m=bt709:p=bt709:r=tv:format=nv12,hwdownload,format=nv12{}",
            scale, upload
        );
        return Some(Plan {
            method: Method::OPENCL,
            frames_on_device: false,
            pre_input_args: vec![
                "-init_hw_device".to_string(),
                "opencl=ocl".to_string(),
                "-filter_hw_device".to_string(),
                "ocl".to_string(),
            ],
            filter: f,
            software_pix_fmt: pix_fmt,
            width: wh[0],
            height: wh[1],
        });
    }
    if filters.contains("zscale") && filters.contains("tonemap") {
        let cpu_h = if realtime {
            h.min(CPU_REALTIME_MAX_HEIGHT)
        } else {
            h
        };
        let wh = dims(src_w, src_h, cpu_h);
        let scale = if wh[1] != src_h {
            format!("scale={}:{},", wh[0], wh[1])
        } else {
            String::new()
        };
        let f = format!("{}{}{}", scale, CPU_TONE_MAP, upload);
        return Some(Plan {
            method: Method::CPU,
            frames_on_device: false,
            pre_input_args: Vec::new(),
            filter: f,
            software_pix_fmt: pix_fmt,
            width: wh[0],
            height: wh[1],
        });
    }
    None
}

/// Apply a plan by rewriting a finished FFmpeg command (`HdrToneMapService.apply`).
pub fn apply(command: Vec<String>, plan: Option<&Plan>) -> Vec<String> {
    let Some(plan) = plan else {
        return command;
    };
    let Some(input) = command.iter().position(|a| a == "-i") else {
        return command;
    };
    let Some(codec) = command.iter().position(|a| a == "-c:v") else {
        return command;
    };
    if codec + 1 >= command.len() {
        return command;
    }
    let mut out: Vec<String> = Vec::with_capacity(command.len() + 8);
    let mut i = 0usize;
    while i < command.len() {
        let arg = &command[i];
        let pair = i + 1 < command.len();
        if pair && (arg == "-vf" || arg == "-filter:v" || arg == "-pix_fmt") {
            i += 2;
            continue;
        }
        if pair && !plan.frames_on_device && arg == "-hwaccel_output_format" {
            i += 2;
            continue;
        }
        if i == input {
            out.extend(plan.pre_input_args.iter().cloned());
        }
        out.push(arg.clone());
        if i == codec {
            i += 1;
            out.push(command[i].clone());
            out.push("-vf".to_string());
            out.push(plan.filter.clone());
            if let Some(pix_fmt) = &plan.software_pix_fmt {
                out.push("-pix_fmt".to_string());
                out.push(pix_fmt.clone());
            }
        }
        i += 1;
    }
    out
}

/// Convenience for callers holding a non-optional plan.
pub fn apply_plan(command: Vec<String>, plan: &Plan) -> Vec<String> {
    apply(command, Some(plan))
}

fn describe_methods(filters: &HashSet<String>) -> String {
    let mut methods: Vec<&str> = Vec::new();
    if filters.contains("vpp_qsv") {
        methods.push("QSV");
    }
    if filters.contains("tonemap_vaapi") {
        methods.push("VAAPI");
    }
    if filters.contains("libplacebo") {
        methods.push("libplacebo");
    }
    if filters.contains("tonemap_opencl") {
        methods.push("OpenCL");
    }
    if filters.contains("zscale") && filters.contains("tonemap") {
        methods.push("CPU");
    }
    if methods.is_empty() {
        "none".to_string()
    } else {
        methods.join(", ")
    }
}

pub struct HdrToneMapService {
    discovery: Arc<FfmpegDiscoveryService>,
}

impl Default for HdrToneMapService {
    fn default() -> Self {
        Self::new()
    }
}

impl HdrToneMapService {
    /// Standalone instance with its own discovery service (Java-style `new`).
    pub fn new() -> Self {
        Self::with_discovery(Arc::new(FfmpegDiscoveryService::new(Arc::new(
            GpuDetectionService::new(),
        ))))
    }

    /// Instance sharing an existing `FfmpegDiscoveryService` (and its caches).
    pub fn with_discovery(discovery: Arc<FfmpegDiscoveryService>) -> Self {
        Self { discovery }
    }

    pub fn discovery(&self) -> &Arc<FfmpegDiscoveryService> {
        &self.discovery
    }

    pub fn needs_tone_map(source_is_hdr: bool, video_encoder: Option<&str>) -> bool {
        crate::hdr_tone_map::needs_tone_map(source_is_hdr, video_encoder)
    }

    pub fn is_hdr_transfer(color_transfer: Option<&str>) -> bool {
        crate::hdr_tone_map::is_hdr_transfer(color_transfer)
    }

    /// `isHdr(absolutePath)`: true when the main video stream is PQ or HLG.
    /// Cached per file version (path + mtime + length).
    pub async fn is_hdr(&self, absolute_path: &str) -> bool {
        self.is_hdr_opt(Some(absolute_path)).await
    }

    pub async fn is_hdr_opt(&self, absolute_path: Option<&str>) -> bool {
        let Some(absolute_path) = absolute_path else {
            return false;
        };
        let (modified_ms, length) = match tokio::fs::metadata(Path::new(absolute_path)).await {
            Ok(meta) => {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                (modified, meta.len() as i64)
            }
            Err(_) => (0, 0),
        };
        let key = format!("{absolute_path}|{modified_ms}|{length}");
        {
            match self.discovery.hdr_cache.lock() {
                Ok(cache) => {
                    if let Some(hit) = cache.get(&key) {
                        return *hit;
                    }
                }
                Err(poisoned) => {
                    if let Some(hit) = poisoned.into_inner().get(&key).copied() {
                        return hit;
                    }
                }
            }
        }
        let hdr = self.probe_hdr(absolute_path).await;
        match self.discovery.hdr_cache.lock() {
            Ok(mut cache) => {
                cache.insert(key, hdr);
            }
            Err(poisoned) => {
                warn!("HdrToneMapService: HDR cache mutex poisoned; recovering");
                poisoned.into_inner().insert(key, hdr);
            }
        }
        hdr
    }

    async fn probe_hdr(&self, path: &str) -> bool {
        let Some(ffprobe) = self.discovery.find_ffprobe_executable().await else {
            return false;
        };
        let mut cmd = Command::new(&ffprobe);
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=color_transfer",
            "-of",
            "default=nw=1:nk=1",
            path,
        ]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        let output = match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                warn!("HDR probe failed for {}: {}", path, e);
                return false;
            }
            Err(_) => {
                warn!("HDR probe failed for {}: ffprobe timed out", path);
                return false;
            }
        };
        let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
        let transfer = combined.lines().next().map(str::to_string);
        let hdr = is_hdr_transfer(transfer.as_deref());
        if hdr {
            info!(
                "HDR source ({}): {}",
                transfer.as_deref().unwrap_or(""),
                path
            );
        }
        hdr
    }

    async fn probe_filters(&self) -> HashSet<String> {
        let mut names = HashSet::new();
        let Some(ffmpeg) = self.discovery.find_ffmpeg_executable().await else {
            return names;
        };
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-filters"]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
            Ok(Ok(out)) => {
                let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
                for line in combined.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 3 && parts[2].contains("->") {
                        names.insert(parts[1].to_string());
                    }
                }
            }
            Ok(Err(e)) => {
                warn!("Could not list FFmpeg filters: {}", e);
            }
            Err(_) => {
                warn!("Could not list FFmpeg filters: ffmpeg timed out");
            }
        }
        names
    }

    /// `availableFilters`: filter names of the installed FFmpeg, read once.
    pub async fn available_filters(&self) -> HashSet<String> {
        {
            let guard = self.discovery.hdr_filters.lock().await;
            if let Some(filters) = guard.as_ref() {
                return filters.clone();
            }
        }
        let names = self.probe_filters().await;
        let mut guard = self.discovery.hdr_filters.lock().await;
        if let Some(filters) = guard.as_ref() {
            return filters.clone();
        }
        *guard = Some(names.clone());
        info!("Tone mapping available via: {}", describe_methods(&names));
        names
    }

    /// Pure planner with explicit filter set (`HdrToneMapService.plan(Set, ...)`).
    pub fn plan_with_filters(
        filters: &HashSet<String>,
        hw_decoder: Option<&str>,
        video_encoder: Option<&str>,
        resolution: Option<&str>,
        target_height: i32,
        realtime: bool,
    ) -> Option<Plan> {
        crate::hdr_tone_map::plan_with_filters(
            filters,
            hw_decoder,
            video_encoder,
            resolution,
            target_height,
            realtime,
        )
    }

    /// `plan(hwDecoder, videoEncoder, resolution, targetHeight, realtime)` with
    /// the installed FFmpeg's filters.
    pub async fn plan(
        &self,
        hw_decoder: Option<&str>,
        video_encoder: &str,
        resolution: Option<&str>,
        target_height: i32,
        realtime: bool,
    ) -> Option<Plan> {
        let filters = self.available_filters().await;
        crate::hdr_tone_map::plan_with_filters(
            &filters,
            hw_decoder,
            Some(video_encoder),
            resolution,
            target_height,
            realtime,
        )
    }

    /// `apply(command, plan)`.
    pub fn apply(command: Vec<String>, plan: Option<&Plan>) -> Vec<String> {
        crate::hdr_tone_map::apply(command, plan)
    }

    /// Convenience for callers holding a non-optional plan.
    pub fn apply_plan(command: Vec<String>, plan: &Plan) -> Vec<String> {
        crate::hdr_tone_map::apply(command, Some(plan))
    }

    /// Plans and applies when the source is HDR and the encoder is 8-bit; otherwise returns the command unchanged.
    #[allow(clippy::too_many_arguments)]
    pub async fn tone_map_if_needed(
        &self,
        command: Vec<String>,
        source_path: &str,
        hw_decoder: Option<&str>,
        video_encoder: &str,
        resolution: Option<&str>,
        target_height: i32,
        realtime: bool,
    ) -> Vec<String> {
        if !crate::hdr_tone_map::needs_tone_map(self.is_hdr(source_path).await, Some(video_encoder))
        {
            return command;
        }
        let Some(plan) = self
            .plan(
                hw_decoder,
                video_encoder,
                resolution,
                target_height,
                realtime,
            )
            .await
        else {
            warn!(
                "HDR source {} is being encoded to {} without tone mapping: this FFmpeg build has no tone-map filter (needs vpp_qsv, tonemap_vaapi, libplacebo, tonemap_opencl or zscale)",
                source_path, video_encoder
            );
            return command;
        };
        info!(
            "Tone-mapping HDR to SDR via {} at {}x{} for {}",
            plan.method.name(),
            plan.width,
            plan.height,
            source_path
        );
        crate::hdr_tone_map::apply(command, Some(&plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn essentials() -> HashSet<String> {
        set(&[
            "vpp_qsv",
            "scale_qsv",
            "tonemap_vaapi",
            "scale_vaapi",
            "scale_cuda",
            "zscale",
            "tonemap",
            "scale",
        ])
    }

    fn full() -> HashSet<String> {
        set(&[
            "vpp_qsv",
            "tonemap_vaapi",
            "scale_vaapi",
            "libplacebo",
            "tonemap_opencl",
            "zscale",
            "tonemap",
        ])
    }

    #[test]
    fn only_hdr_to_h264_is_tone_mapped() {
        assert!(HdrToneMapService::needs_tone_map(true, Some("h264_nvenc")));
        assert!(HdrToneMapService::needs_tone_map(true, Some("libx264")));
        assert!(HdrToneMapService::needs_tone_map(true, Some("h264_qsv")));
        assert!(!HdrToneMapService::needs_tone_map(true, Some("hevc_nvenc")));
        assert!(!HdrToneMapService::needs_tone_map(true, Some("copy")));
        assert!(!HdrToneMapService::needs_tone_map(
            false,
            Some("h264_nvenc")
        ));
        assert!(!HdrToneMapService::needs_tone_map(true, None));
    }

    #[test]
    fn recognises_pq_and_hlg() {
        assert!(is_hdr_transfer(Some("smpte2084")));
        assert!(is_hdr_transfer(Some("arib-std-b67")));
        assert!(!is_hdr_transfer(Some("bt709")));
        assert!(!is_hdr_transfer(None));
    }

    #[test]
    fn intel_arc_uses_vpp_qsv_on_the_gpu() {
        let p = plan_with_filters(
            &essentials(),
            Some("hevc_qsv"),
            Some("h264_qsv"),
            Some("3840x2160"),
            0,
            true,
        )
        .unwrap();
        assert_eq!(p.method, Method::QSV);
        assert!(p.frames_on_device);
        assert_eq!(p.filter, "vpp_qsv=w=3840:h=2160:format=nv12:tonemap=1");
        assert_eq!(p.software_pix_fmt, None);

        let p = plan_with_filters(
            &essentials(),
            Some("hevc_qsv"),
            Some("h264_qsv"),
            Some("3840x2160"),
            720,
            true,
        )
        .unwrap();
        assert_eq!(p.filter, "vpp_qsv=w=1280:h=720:format=nv12:tonemap=1");
    }

    #[test]
    fn vaapi_tonemaps_then_scales_on_the_gpu() {
        let p = plan_with_filters(
            &essentials(),
            Some("hevc_vaapi"),
            Some("h264_vaapi"),
            Some("3840x2160"),
            1080,
            true,
        )
        .unwrap();
        assert_eq!(p.method, Method::VAAPI);
        assert_eq!(
            p.filter,
            "tonemap_vaapi=format=nv12:t=bt709:m=bt709:p=bt709,scale_vaapi=w=1920:h=1080"
        );
    }

    #[test]
    fn nvidia_on_essentials_falls_back_to_cpu_capped_at_1080() {
        let p = plan_with_filters(
            &essentials(),
            Some("hevc_cuvid"),
            Some("h264_nvenc"),
            Some("3840x2160"),
            0,
            true,
        )
        .unwrap();
        assert_eq!(p.method, Method::CPU);
        assert!(!p.frames_on_device);
        assert_eq!(p.height, 1080);
        assert!(p.filter.starts_with("scale=1920:1080,zscale=t=linear"));
        assert_eq!(p.software_pix_fmt.as_deref(), Some("nv12"));
    }

    #[test]
    fn cpu_conversion_keeps_full_resolution() {
        let p = plan_with_filters(
            &essentials(),
            None,
            Some("libx264"),
            Some("3840x2160"),
            0,
            false,
        )
        .unwrap();
        assert_eq!(p.height, 2160);
        assert_eq!(p.filter, CPU_TONE_MAP);
        assert_eq!(p.software_pix_fmt.as_deref(), Some("yuv420p"));
    }

    #[test]
    fn nvidia_prefers_libplacebo_when_build_has_it() {
        let p = plan_with_filters(
            &full(),
            Some("hevc_cuvid"),
            Some("h264_nvenc"),
            Some("3840x2160"),
            0,
            true,
        )
        .unwrap();
        assert_eq!(p.method, Method::LIBPLACEBO);
        assert_eq!(p.height, 2160);
    }

    #[test]
    fn opencl_when_there_is_no_libplacebo() {
        let p = plan_with_filters(
            &set(&["tonemap_opencl", "zscale", "tonemap"]),
            Some("hevc_cuvid"),
            Some("h264_nvenc"),
            Some("3840x2160"),
            0,
            true,
        )
        .unwrap();
        assert_eq!(p.method, Method::OPENCL);
        assert_eq!(
            p.pre_input_args,
            vec!["-init_hw_device", "opencl=ocl", "-filter_hw_device", "ocl"]
        );
    }

    #[test]
    fn no_method_without_any_tonemap_filter() {
        assert_eq!(
            plan_with_filters(
                &set(&["scale"]),
                Some("hevc_cuvid"),
                Some("h264_nvenc"),
                Some("3840x2160"),
                0,
                true
            ),
            None
        );
    }

    #[test]
    fn cpu_plan_replaces_gpu_filter_and_brings_frames_to_memory() {
        let built: Vec<String> = [
            "ffmpeg",
            "-hwaccel",
            "cuda",
            "-hwaccel_output_format",
            "cuda",
            "-i",
            "in.mkv",
            "-map",
            "0:v:0",
            "-c:v",
            "h264_nvenc",
            "-preset",
            "fast",
            "-vf",
            "scale_cuda=1920:1080:format=nv12",
            "-f",
            "mp4",
            "pipe:1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let p = plan_with_filters(
            &essentials(),
            Some("hevc_cuvid"),
            Some("h264_nvenc"),
            Some("3840x2160"),
            1080,
            true,
        )
        .unwrap();
        let out = apply(built, Some(&p));
        assert!(!out.contains(&"-hwaccel_output_format".to_string()));
        assert!(!out.contains(&"scale_cuda=1920:1080:format=nv12".to_string()));
        assert_eq!(out.iter().filter(|a| *a == "-vf").count(), 1);
        let c = out.iter().position(|a| a == "-c:v").unwrap();
        assert_eq!(
            &out[c..c + 6],
            &[
                "-c:v",
                "h264_nvenc",
                "-vf",
                p.filter.as_str(),
                "-pix_fmt",
                "nv12"
            ]
        );
        assert_eq!(out.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn qsv_plan_keeps_frames_on_the_gpu() {
        let built: Vec<String> = [
            "ffmpeg",
            "-hwaccel",
            "qsv",
            "-hwaccel_output_format",
            "qsv",
            "-i",
            "in.mkv",
            "-c:v",
            "h264_qsv",
            "-pix_fmt",
            "nv12",
            "out.mp4",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let p = plan_with_filters(
            &essentials(),
            Some("hevc_qsv"),
            Some("h264_qsv"),
            Some("1920x1080"),
            0,
            true,
        )
        .unwrap();
        let out = apply(built, Some(&p));
        assert!(out.contains(&"-hwaccel_output_format".to_string()));
        assert!(!out.contains(&"-pix_fmt".to_string()));
        let c = out.iter().position(|a| a == "-c:v").unwrap();
        assert_eq!(
            &out[c..c + 4],
            &["-c:v", "h264_qsv", "-vf", p.filter.as_str()]
        );
    }

    #[test]
    fn device_setup_goes_before_the_input() {
        let built: Vec<String> = ["ffmpeg", "-i", "in.mkv", "-c:v", "libx264", "out.mp4"]
            .into_iter()
            .map(String::from)
            .collect();
        let p = plan_with_filters(
            &set(&["tonemap_opencl"]),
            None,
            Some("libx264"),
            Some("1920x1080"),
            0,
            true,
        )
        .unwrap();
        let out = apply(built, Some(&p));
        assert_eq!(
            &out[0..6],
            &[
                "ffmpeg",
                "-init_hw_device",
                "opencl=ocl",
                "-filter_hw_device",
                "ocl",
                "-i"
            ]
        );
    }
}
