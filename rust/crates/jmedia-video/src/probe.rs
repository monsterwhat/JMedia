//! External `ffprobe` wrapper used by the video scanner (replaces the ffprobe calls
//! in `MediaAnalysisService`). FFprobe stays an external tool.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

#[derive(Debug, Clone, Default)]
pub struct ProbeInfo {
    pub duration_seconds: i64,
    pub width: i64,
    pub height: i64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container_format: Option<String>,
    pub bitrate: i64,
    pub frame_rate: f64,
    pub pixel_format: Option<String>,
    pub audio_channels: i64,
    pub audio_language: Option<String>,
    pub subtitle_languages: Option<String>,
    pub aspect_ratio: Option<String>,
    pub has_multiple_audio_tracks: bool,
    pub has_embedded_subtitles: bool,
    /// Ordered audio streams (index = container stream index).
    pub audio_tracks: Vec<ProbeTrack>,
    /// Ordered subtitle streams.
    pub subtitle_tracks: Vec<ProbeTrack>,
}

/// One embedded audio or subtitle stream reported by ffprobe.
#[derive(Debug, Clone, Default)]
pub struct ProbeTrack {
    pub index: i64,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<i64>,
    pub bitrate: Option<i64>,
    pub sample_rate: Option<i64>,
    pub is_default: bool,
    pub is_forced: bool,
    /// Subtitle "hearing impaired" disposition (used for SDH flagging).
    pub is_sdh: bool,
}

fn parse_fraction(raw: &str) -> f64 {
    if let Some((a, b)) = raw.split_once('/') {
        let n = a.trim().parse::<f64>().unwrap_or(0.0);
        let d = b.trim().parse::<f64>().unwrap_or(0.0);
        if d > 0.0 {
            return n / d;
        }
    }
    raw.trim().parse::<f64>().unwrap_or(0.0)
}

/// Run `ffprobe -v error -print_format json -show_format -show_streams <path>`.
/// Returns None when ffprobe is unavailable or the file cannot be parsed.
pub async fn ffprobe(path: &Path) -> Option<ProbeInfo> {
    let cmd = Command::new("ffprobe")
        .arg("-v")
        .arg("error")
        .arg("-print_format")
        .arg("json")
        .arg("-show_format")
        .arg("-show_streams")
        .arg(path)
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(Duration::from_secs(30), cmd).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            tracing::warn!(
                "ffprobe could not be executed for {}: {}",
                path.display(),
                e
            );
            return None;
        }
        Err(_) => {
            tracing::warn!("ffprobe timed out for {}", path.display());
            return None;
        }
    };
    if !output.status.success() {
        tracing::warn!(
            "ffprobe failed for {} ({}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return None;
    }
    let json: Value = serde_json::from_slice(&output.stdout).ok()?;

    let mut info = ProbeInfo::default();
    if let Some(format) = json.get("format") {
        info.duration_seconds = format
            .get("duration")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .map(|d| d.round() as i64)
            .or_else(|| {
                format
                    .get("duration")
                    .and_then(Value::as_f64)
                    .map(|d| d.round() as i64)
            })
            .unwrap_or(0);
        info.bitrate = format
            .get("bit_rate")
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .or_else(|| v.as_i64())
            })
            .unwrap_or(0);
        info.container_format = format
            .get("format_name")
            .and_then(Value::as_str)
            .map(|s| s.split(',').next().unwrap_or(s).to_string());
    }

    let streams = json
        .get("streams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut audio_streams = 0i64;
    let mut subtitle_languages: Vec<String> = Vec::new();
    let mut video_channels = 0i64;
    for stream in &streams {
        let codec_type = stream
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tags = stream.get("tags");
        let language = tags
            .and_then(|t| t.get("language"))
            .and_then(Value::as_str)
            .map(str::to_string);
        match codec_type {
            "video" if info.width == 0 && info.height == 0 => {
                // Skip attached cover art streams.
                let disposition_attached = stream
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if disposition_attached == 1 {
                    continue;
                }
                info.width = stream.get("width").and_then(Value::as_i64).unwrap_or(0);
                info.height = stream.get("height").and_then(Value::as_i64).unwrap_or(0);
                info.video_codec = stream
                    .get("codec_name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                info.pixel_format = stream
                    .get("pix_fmt")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                info.frame_rate = stream
                    .get("avg_frame_rate")
                    .or_else(|| stream.get("r_frame_rate"))
                    .and_then(Value::as_str)
                    .map(parse_fraction)
                    .unwrap_or(0.0);
                if let Some(d) = stream.get("duration").and_then(|v| {
                    v.as_str()
                        .and_then(|s| s.parse::<f64>().ok())
                        .or_else(|| v.as_f64())
                }) && info.duration_seconds == 0
                {
                    info.duration_seconds = d.round() as i64;
                }
                video_channels = stream.get("channels").and_then(Value::as_i64).unwrap_or(0);
            }
            "audio" => {
                audio_streams += 1;
                let codec = stream
                    .get("codec_name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let channels = stream.get("channels").and_then(Value::as_i64);
                let title = tags
                    .and_then(|t| t.get("title"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let disposition = stream.get("disposition");
                info.audio_tracks.push(ProbeTrack {
                    index: stream
                        .get("index")
                        .and_then(Value::as_i64)
                        .unwrap_or(audio_streams - 1),
                    codec: codec.clone(),
                    language: language.clone(),
                    title: title.clone(),
                    channels,
                    bitrate: stream.get("bit_rate").and_then(|v| {
                        v.as_str()
                            .and_then(|s| s.parse::<i64>().ok())
                            .or_else(|| v.as_i64())
                    }),
                    sample_rate: stream.get("sample_rate").and_then(|v| {
                        v.as_str()
                            .and_then(|s| s.parse::<i64>().ok())
                            .or_else(|| v.as_i64())
                    }),
                    is_default: disposition
                        .and_then(|d| d.get("default"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        == 1,
                    is_forced: disposition
                        .and_then(|d| d.get("forced"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        == 1,
                    is_sdh: false,
                });
                if audio_streams == 1 {
                    info.audio_codec = codec;
                    let ch = channels.unwrap_or(0);
                    info.audio_channels = if ch > 0 { ch } else { video_channels };
                    info.audio_language = language.clone();
                    if info.audio_language.is_none() {
                        info.audio_language = title;
                    }
                }
            }
            "subtitle" => {
                if let Some(lang) = language.clone()
                    && !subtitle_languages.contains(&lang)
                {
                    subtitle_languages.push(lang);
                }
                let disposition = stream.get("disposition");
                info.subtitle_tracks.push(ProbeTrack {
                    index: stream.get("index").and_then(Value::as_i64).unwrap_or(0),
                    codec: stream
                        .get("codec_name")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    language,
                    title: tags
                        .and_then(|t| t.get("title"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    channels: None,
                    bitrate: None,
                    sample_rate: None,
                    is_default: disposition
                        .and_then(|d| d.get("default"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        == 1,
                    is_forced: disposition
                        .and_then(|d| d.get("forced"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        == 1,
                    is_sdh: disposition
                        .and_then(|d| d.get("hearing_impaired"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        == 1,
                });
            }
            _ => {}
        }
    }
    info.has_multiple_audio_tracks = audio_streams > 1;
    info.has_embedded_subtitles = !subtitle_languages.is_empty()
        || streams
            .iter()
            .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("subtitle"));
    if info.subtitle_languages.is_none() && !subtitle_languages.is_empty() {
        info.subtitle_languages = Some(subtitle_languages.join(","));
    }
    if info.width > 0 && info.height > 0 {
        let ratio = info.width as f64 / info.height as f64;
        info.aspect_ratio = Some(format!("{:.2}:1", ratio));
    }
    Some(info)
}
