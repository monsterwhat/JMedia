//! On-demand sidecar subtitle mux (port of `Services/SubtitleMuxService.java`
//! plus the sidecar-discovery subset of `Services/EnhancedSubtitleMatcher.java`).
//!
//! Muxes missing sidecar subtitles into the media file itself on first play so
//! progressive (native-container) Xtream streams carry selectable subtitle tracks
//! with instant seeking — no HLS session needed. Runs at most once per missing
//! track set per file: stream-copy only, verified before an atomic replace, and
//! never throws to the caller (any failure falls back to the original file).
//!
//! The check-and-queue happens inline (fast ffprobe + directory scan); the actual
//! remux runs in a background task serialized by a global gate (Java uses a
//! single-thread executor).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jmedia_core::subtitle::map_to_three_letter_language;
use jmedia_db::settings_repo;
use jmedia_db::video_repo::VideoRow;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::AppState;
use crate::pgs_ocr::{env_override, probe_tool, resolve_via_path_tool};

const MUX_TIMEOUT: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const ENV_FFPROBE_PATH: &str = "JMEDIA_FFPROBE_PATH";
const ENV_FFMPEG_PATH: &str = "JMEDIA_FFMPEG_PATH";

// ---------------------------------------------------------------- pure helpers

/// `EnhancedSubtitleMatcher.isSubtitleForVideo(String, String)`: filename match
/// with delimiters `.`, `_`, `-`, ` ` or containing the video basename followed
/// by one of those delimiters.
pub fn subtitle_name_matches_video(sub_name: &str, video_basename: &str) -> bool {
    let sub = sub_name.to_lowercase();
    let vid = video_basename.to_lowercase();
    if vid.is_empty() {
        return false;
    }
    if let Some(rest) = sub.strip_prefix(&vid) {
        if rest.is_empty() {
            return true;
        }
        if rest
            .chars()
            .next()
            .is_some_and(|c| matches!(c, '.' | '_' | '-' | ' '))
        {
            return true;
        }
    }
    if let Some(index) = sub.find(&vid) {
        let rest = &sub[index + vid.len()..];
        match rest.chars().next() {
            Some(c) => matches!(c, '.' | '_' | '-' | ' '),
            None => true,
        }
    } else {
        false
    }
}

/// `EnhancedSubtitleMatcher.isAiGeneratedSubtitleForVideo`.
pub fn is_ai_generated_subtitle_name(filename: &str, video_basename: &str) -> bool {
    let lower = filename.to_lowercase();
    let vid = video_basename.to_lowercase();
    if lower.starts_with(&format!("{vid}.")) {
        return true;
    }
    lower.contains(&vid) && (lower.contains(".parakeet.") || lower.contains(".ai."))
}

/// True when the file belongs to this video: filename match, sits in a
/// video-named subfolder (each relative folder component checked with the same
/// rules), or looks like an AI-generated subtitle for this video.
pub fn subtitle_file_matches_video(
    filename: &str,
    relative_folders: &[String],
    video_basename: &str,
) -> bool {
    if subtitle_name_matches_video(filename, video_basename) {
        return true;
    }
    if relative_folders
        .iter()
        .any(|part| subtitle_name_matches_video(part, video_basename))
    {
        return true;
    }
    is_ai_generated_subtitle_name(filename, video_basename)
}

/// Supported sidecar subtitle extensions for recursive discovery.
pub fn is_discoverable_subtitle_filename(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".srt")
        || lower.ends_with(".vtt")
        || lower.ends_with(".ass")
        || lower.ends_with(".ssa")
}

fn known_language_iso639_2(part: &str) -> Option<&'static str> {
    match part {
        "eng" | "en" => Some("eng"),
        "fre" | "fr" => Some("fre"),
        "spa" | "es" => Some("spa"),
        "spl" => Some("spl"),
        "deu" | "de" => Some("deu"),
        "ita" | "it" => Some("ita"),
        "por" | "pt" => Some("por"),
        "rus" | "ru" => Some("rus"),
        "jpn" | "ja" => Some("jpn"),
        "kor" | "ko" => Some("kor"),
        "chi" | "zh" => Some("chi"),
        _ => None,
    }
}

fn known_language_display_name(code: &str) -> Option<&'static str> {
    match code {
        "eng" => Some("English"),
        "fre" => Some("Français"),
        "spa" => Some("Español"),
        "spl" => Some("Español (LATAM)"),
        "deu" => Some("Deutsch"),
        "ita" => Some("Italiano"),
        "por" => Some("Português"),
        "rus" => Some("Русский"),
        "jpn" => Some("日本語"),
        "kor" => Some("한국어"),
        "chi" => Some("中文"),
        _ => None,
    }
}

/// `EnhancedSubtitleMatcher.extractLanguageTag` + `normalizeLanguageCode`.
/// Scans filename parts from the end (before the extension); note Java's
/// `LANGUAGE_PATTERN` also matches the literal tokens `forced` and `sdh`, so a
/// trailing `.forced.` tag is treated as a language code — preserved here.
pub fn extract_sidecar_language_code(filename: &str) -> Option<String> {
    let lower = filename.to_lowercase();
    let parts: Vec<&str> = lower.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    for part in parts[..parts.len() - 1].iter().rev() {
        if let Some(iso) = known_language_iso639_2(part) {
            return Some(iso.to_string());
        }
        let is_code = matches!(part.len(), 2 | 3) && part.chars().all(|c| c.is_ascii_alphabetic());
        let is_special = *part == "forced" || *part == "sdh";
        if (is_code || is_special) && *part != "srt" && *part != "vtt" {
            if matches!(
                *part,
                "720p" | "1080p" | "2160p" | "x264" | "x265" | "aac" | "dts"
            ) {
                continue;
            }
            return Some((*part).to_string());
        }
    }
    None
}

/// One sidecar subtitle discovered next to a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSubtitle {
    pub filename: String,
    pub full_path: String,
    pub format: String,
    pub language_code: Option<String>,
    pub language_name: Option<String>,
}

impl DiscoveredSubtitle {
    /// `languageCode` when present, else `mapToThreeLetterLanguage(languageName)`
    /// (which returns `"all"` for an untagged sidecar — Java quirk preserved).
    pub fn effective_language(&self) -> String {
        let raw = match self
            .language_code
            .as_deref()
            .filter(|c| !c.trim().is_empty())
        {
            Some(code) => code.to_string(),
            None => map_to_three_letter_language(self.language_name.as_deref().unwrap_or("")),
        };
        let lower = raw.to_lowercase();
        if lower.trim().is_empty() {
            "und".to_string()
        } else {
            lower
        }
    }
}

/// Format filter used before muxing (`SubtitleMuxService.findMissingSubtitles`).
pub fn is_muxable_sidecar_format(format: &str) -> bool {
    matches!(
        format.to_lowercase().as_str(),
        "srt" | "vtt" | "ass" | "ssa" | "subrip"
    )
}

/// `SubtitleMuxService.findMissingSubtitles` extension allow-list.
pub fn is_mux_candidate_path(path: &Path) -> bool {
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    lower.ends_with(".mp4") || lower.ends_with(".m4v") || lower.ends_with(".mkv")
}

/// Subtitle codec chosen for the target container (`mov_text` for MP4/M4V,
/// `srt` for MKV); `None` when the container is not muxable.
pub fn subtitle_mux_codec(video_path: &Path) -> Option<&'static str> {
    let lower = video_path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if lower.ends_with(".mp4") || lower.ends_with(".m4v") {
        Some("mov_text")
    } else if lower.ends_with(".mkv") {
        Some("srt")
    } else {
        None
    }
}

/// Sibling temp path `<name><ext>.mux<ext>` keeping a real container extension
/// so ffmpeg infers the muxer.
pub fn mux_temp_path(video_path: &Path) -> PathBuf {
    let base_name = video_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let container_ext = match base_name.rfind('.') {
        Some(idx) => base_name[idx..].to_string(),
        None => ".mp4".to_string(),
    };
    video_path.with_file_name(format!("{base_name}.mux{container_ext}"))
}

/// Build the ffmpeg arguments for muxing `missing` sidecars into `video_path`.
pub fn build_mux_args(
    video_path: &Path,
    missing: &[DiscoveredSubtitle],
    sub_codec: &str,
    embedded_count: usize,
    tmp: &Path,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    args.extend(["-v", "error", "-hide_banner", "-i"].map(str::to_string));
    args.push(video_path.to_string_lossy().to_string());
    for subtitle in missing {
        args.push("-i".to_string());
        args.push(subtitle.full_path.clone());
    }
    args.extend(["-map", "0"].map(str::to_string));
    for i in 0..missing.len() {
        args.push("-map".to_string());
        args.push(format!("{}:0", i + 1));
    }
    args.extend(["-c", "copy", "-c:s"].map(str::to_string));
    args.push(sub_codec.to_string());
    for (i, subtitle) in missing.iter().enumerate() {
        let lang = subtitle.effective_language();
        if !lang.trim().is_empty() && !lang.eq_ignore_ascii_case("und") {
            args.push(format!("-metadata:s:s:{}", embedded_count + i));
            args.push(format!("language={}", lang.to_lowercase()));
        }
    }
    args.push(tmp.to_string_lossy().to_string());
    args
}

/// Parse non-blank trimmed lines from ffprobe's merged output.
pub fn parse_probe_lines(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// One entry PER subtitle stream (duplicates kept): untagged streams come back
/// as a bare codec with no comma and count as `und`.
pub fn embedded_subtitle_languages(lines: &[String]) -> Vec<String> {
    let mut langs = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() >= 2 && !parts[1].trim().is_empty() {
            langs.push(parts[1].trim().to_lowercase());
        } else {
            langs.push("und".to_string());
        }
    }
    langs
}

/// Verification rule: the muxed file must contain at least `missing_count`
/// more subtitle streams than the source.
pub fn mux_verification_ok(before: usize, after: usize, missing_count: usize) -> bool {
    after >= before + missing_count
}

// ---------------------------------------------------------------- tool discovery

fn ffprobe_cache() -> &'static Mutex<Option<String>> {
    static CACHE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn derive_ffprobe_from_ffmpeg(ffmpeg: &str) -> Option<String> {
    let derived = if ffmpeg.ends_with(".exe") {
        ffmpeg.replace("ffmpeg.exe", "ffprobe.exe")
    } else {
        ffmpeg.replace("ffmpeg", "ffprobe")
    };
    if derived == ffmpeg {
        None
    } else {
        Some(derived)
    }
}

/// Resolve ffprobe (env override `JMEDIA_FFPROBE_PATH`, derivation from an
/// explicit FFmpeg path, PATH lookups, hardcoded install paths).
pub async fn resolve_ffprobe_executable() -> Option<String> {
    if let Some(path) = env_override(ENV_FFPROBE_PATH) {
        return Some(path);
    }
    let cache = ffprobe_cache();
    let mut guard = cache.lock().await;
    if let Some(path) = guard.as_ref() {
        return Some(path.clone());
    }
    if let Some(ffmpeg) = env_override(ENV_FFMPEG_PATH)
        && let Some(derived) = derive_ffprobe_from_ffmpeg(&ffmpeg)
        && tokio::fs::metadata(&derived).await.is_ok()
        && probe_tool(&derived, &["-version"], 10).await
    {
        *guard = Some(derived.clone());
        return Some(derived);
    }
    for candidate in ["ffprobe", "ffprobe.exe"] {
        if probe_tool(candidate, &["-version"], 10).await {
            *guard = Some(candidate.to_string());
            return Some(candidate.to_string());
        }
    }
    if let Some(resolved) = resolve_via_path_tool("ffprobe").await
        && probe_tool(&resolved, &["-version"], 10).await
    {
        *guard = Some(resolved.clone());
        return Some(resolved);
    }
    const HARDCODED: &[&str] = &[
        "C:\\ProgramData\\chocolatey\\lib\\ffmpeg\\tools\\ffprobe.exe",
        "C:\\ProgramData\\chocolatey\\bin\\ffprobe.exe",
        "C:\\ffmpeg\\bin\\ffprobe.exe",
        "C:\\Program Files\\FFmpeg\\bin\\ffprobe.exe",
        "/usr/bin/ffprobe",
        "/usr/local/bin/ffprobe",
        "/opt/homebrew/bin/ffprobe",
    ];
    for candidate in HARDCODED {
        if tokio::fs::metadata(candidate).await.is_ok()
            && probe_tool(candidate, &["-version"], 10).await
        {
            *guard = Some((*candidate).to_string());
            return Some((*candidate).to_string());
        }
    }
    debug!("ffprobe not found after all detection attempts");
    None
}

async fn probe_subtitle_lines(ffprobe: &str, video_path: &Path) -> Result<Vec<String>, String> {
    let mut cmd = Command::new(ffprobe);
    cmd.arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("s")
        .arg("-show_entries")
        .arg("stream=codec_name:stream_tags=language")
        .arg("-of")
        .arg("csv=p=0")
        .arg(video_path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("ffprobe subtitle probe failed: {e}")),
        Err(_) => return Err("ffprobe subtitle probe timed out".to_string()),
    };
    let mut combined = output.stdout;
    combined.extend_from_slice(&output.stderr);
    Ok(parse_probe_lines(&String::from_utf8_lossy(&combined)))
}

async fn embedded_subtitle_count(ffprobe: &str, video_path: &Path) -> usize {
    match probe_subtitle_lines(ffprobe, video_path).await {
        Ok(lines) => lines.len(),
        Err(e) => {
            debug!(
                "Subtitle count probe failed for {}: {}",
                video_path.display(),
                e
            );
            0
        }
    }
}

// ---------------------------------------------------------------- recursive sidecar discovery

async fn discover_sidecar_tracks(video_path: &Path) -> Vec<DiscoveredSubtitle> {
    let Some(video_dir) = video_path.parent() else {
        return Vec::new();
    };
    if !tokio::fs::metadata(video_dir)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Vec::new();
    }
    let video_filename = video_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let basename = match video_filename.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => video_filename,
    };

    let mut results: Vec<DiscoveredSubtitle> = Vec::new();
    let mut stack: Vec<(PathBuf, usize, Vec<String>)> =
        vec![(video_dir.to_path_buf(), 0, Vec::new())];
    while let Some((dir, depth, rel_parts)) = stack.pop() {
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Error discovering subtitle files recursively: {}", e);
                continue;
            }
        };
        loop {
            let entry = match rd.next_entry().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(e) => {
                    warn!("Error discovering subtitle files recursively: {}", e);
                    break;
                }
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = match entry.file_type().await {
                Ok(ft) => ft,
                Err(e) => {
                    debug!(
                        "Error inspecting subtitle search entry {}: {}",
                        entry.path().display(),
                        e
                    );
                    continue;
                }
            };
            let next_depth = depth + 1;
            if ft.is_dir() {
                if next_depth < 3 {
                    let mut parts = rel_parts.clone();
                    parts.push(name);
                    stack.push((entry.path(), next_depth, parts));
                }
            } else if ft.is_file()
                && next_depth <= 3
                && is_discoverable_subtitle_filename(&name)
                && subtitle_file_matches_video(&name, &rel_parts, &basename)
            {
                let format = name
                    .rsplit_once('.')
                    .map(|(_, ext)| ext.to_lowercase())
                    .unwrap_or_default();
                let language_code = extract_sidecar_language_code(&name);
                let language_name = language_code.as_deref().map(|code| {
                    known_language_display_name(code)
                        .map(str::to_string)
                        .unwrap_or_else(|| code.to_uppercase())
                });
                results.push(DiscoveredSubtitle {
                    filename: name,
                    full_path: entry.path().to_string_lossy().to_string(),
                    format,
                    language_code,
                    language_name,
                });
            }
        }
    }
    results.sort_by(|a, b| a.full_path.cmp(&b.full_path));
    results
}

// ---------------------------------------------------------------- service

async fn resolve_absolute(state: &AppState, video_path: &str) -> Option<PathBuf> {
    if video_path.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(video_path);
    if path.is_absolute() {
        return Some(path);
    }
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => match settings.video_library_path.filter(|l| !l.trim().is_empty()) {
            Some(lib) => Some(PathBuf::from(lib).join(path)),
            None => Some(path),
        },
        Err(e) => {
            debug!("Could not resolve library path: {}", e);
            Some(path)
        }
    }
}

async fn find_missing_subtitles(
    state: &AppState,
    video: &VideoRow,
) -> Result<Vec<DiscoveredSubtitle>, String> {
    let Some(video_path) = resolve_absolute(state, video.path.as_deref().unwrap_or("")).await
    else {
        return Ok(Vec::new());
    };
    if !tokio::fs::metadata(&video_path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
        || !is_mux_candidate_path(&video_path)
    {
        return Ok(Vec::new());
    }
    let Some(ffprobe) = resolve_ffprobe_executable().await else {
        return Ok(Vec::new());
    };

    let lines = probe_subtitle_lines(&ffprobe, &video_path).await?;
    let mut embedded_counts: HashMap<String, usize> = HashMap::new();
    for lang in embedded_subtitle_languages(&lines) {
        let key = if lang.trim().is_empty() {
            "und".to_string()
        } else {
            lang.to_lowercase()
        };
        *embedded_counts.entry(key).or_insert(0) += 1;
    }

    let discovered = discover_sidecar_tracks(&video_path).await;
    let mut missing: Vec<DiscoveredSubtitle> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for track in discovered {
        if track.full_path.trim().is_empty() {
            continue;
        }
        if !is_muxable_sidecar_format(&track.format) {
            continue;
        }
        if !tokio::fs::metadata(&track.full_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let lang = track.effective_language();
        seen.push(format!("{}->{}", track.filename, lang));
        // Multiset match: one embedded track covers one sidecar of the same
        // language; "und" matches "und" so untagged tracks don't duplicate.
        let have = embedded_counts.get(&lang).copied().unwrap_or(0);
        if have > 0 {
            embedded_counts.insert(lang, have - 1);
            continue;
        }
        missing.push(track);
    }
    info!(
        "Subtitle mux check for video {}: embedded={:?} discovered={:?} missing={}",
        video.id,
        embedded_counts,
        seen,
        missing.len()
    );
    Ok(missing)
}

async fn cleanup_temp(path: &Path, video_id: i64) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "Failed to delete temp subtitle mux file {} for video {}: {}",
            path.display(),
            video_id,
            e
        );
    }
}

async fn mux_missing_subtitles(
    state: &AppState,
    video: &VideoRow,
    missing: &[DiscoveredSubtitle],
) -> Result<bool, String> {
    let Some(video_path) = resolve_absolute(state, video.path.as_deref().unwrap_or("")).await
    else {
        return Ok(false);
    };
    if !tokio::fs::metadata(&video_path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        return Ok(false);
    }
    let Some(sub_codec) = subtitle_mux_codec(&video_path) else {
        return Ok(false);
    };
    let Some(ffprobe) = resolve_ffprobe_executable().await else {
        return Ok(false);
    };
    let ffmpeg = match env_override(ENV_FFMPEG_PATH) {
        Some(path) => Some(path),
        None => state.ffmpeg.find_ffmpeg_executable().await,
    };
    let Some(ffmpeg) = ffmpeg else {
        return Ok(false);
    };
    if missing.is_empty() {
        debug!("No missing sidecar subtitles to mux for video {}", video.id);
        return Ok(false);
    }

    let embedded_count = embedded_subtitle_count(&ffprobe, &video_path).await;
    let tmp = mux_temp_path(&video_path);
    if let Err(e) = tokio::fs::remove_file(&tmp).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!(
            "Failed to delete stale temp mux file {}: {}",
            tmp.display(),
            e
        ));
    }
    let args = build_mux_args(&video_path, missing, sub_codec, embedded_count, &tmp);
    info!(
        "Muxing {} subtitle track(s) into video {} ({})",
        missing.len(),
        video.id,
        video_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    );
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(MUX_TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            cleanup_temp(&tmp, video.id).await;
            return Err(format!("Subtitle mux process failed: {e}"));
        }
        Err(_) => {
            cleanup_temp(&tmp, video.id).await;
            warn!("Subtitle mux timed out for video {}", video.id);
            return Ok(false);
        }
    };
    if !output.status.success() {
        cleanup_temp(&tmp, video.id).await;
        let mut combined = output.stdout;
        combined.extend_from_slice(&output.stderr);
        let text = String::from_utf8_lossy(&combined);
        warn!(
            "Subtitle mux failed for video {}: {}",
            video.id,
            text.trim()
        );
        return Ok(false);
    }
    let before = match probe_subtitle_lines(&ffprobe, &video_path).await {
        Ok(lines) => lines.len(),
        Err(e) => {
            cleanup_temp(&tmp, video.id).await;
            return Err(e);
        }
    };
    let after = match probe_subtitle_lines(&ffprobe, &tmp).await {
        Ok(lines) => lines.len(),
        Err(e) => {
            cleanup_temp(&tmp, video.id).await;
            return Err(e);
        }
    };
    if !mux_verification_ok(before, after, missing.len()) {
        cleanup_temp(&tmp, video.id).await;
        warn!(
            "Subtitle mux verification failed for video {} (tracks {} -> {}, expected +{})",
            video.id,
            before,
            after,
            missing.len()
        );
        return Ok(false);
    }
    if let Err(e) = tokio::fs::rename(&tmp, &video_path).await {
        cleanup_temp(&tmp, video.id).await;
        return Err(format!("Subtitle mux replace failed: {e}"));
    }
    info!(
        "Embedded {} subtitle track(s) into video {}",
        missing.len(),
        video.id
    );

    let refreshed =
        jmedia_video::scanner::refresh_tracks_for_video(&state.video_db, &video_path, video.id)
            .await;
    debug!(
        "Subtitle refresh after mux for video {}: {} new track(s)",
        video.id, refreshed
    );
    Ok(true)
}

/// `SubtitleMuxService` singleton behaviour (locks + single-flight gate).
pub struct SubtitleMuxService {
    video_locks: Mutex<HashMap<i64, Arc<Mutex<()>>>>,
    mux_gate: Mutex<()>,
}

impl SubtitleMuxService {
    pub fn new() -> Self {
        Self {
            video_locks: Mutex::new(HashMap::new()),
            mux_gate: Mutex::new(()),
        }
    }

    /// Fast check-and-queue; always returns `false` (the remux runs in the
    /// background, matching Java). Never propagates errors.
    pub async fn ensure_embedded_subtitles(
        &'static self,
        state: &AppState,
        video: &VideoRow,
    ) -> bool {
        if video
            .path
            .as_deref()
            .map(|p| p.trim().is_empty())
            .unwrap_or(true)
        {
            return false;
        }
        let lock = {
            let mut locks = self.video_locks.lock().await;
            locks
                .entry(video.id)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _video_guard = lock.lock().await;
        let missing = match find_missing_subtitles(state, video).await {
            Ok(missing) => missing,
            Err(e) => {
                warn!(
                    "Subtitle mux check failed for video {} ({}); serving original file: {}",
                    video.id,
                    video.filename.as_deref().unwrap_or(""),
                    e
                );
                return false;
            }
        };
        if missing.is_empty() {
            return false;
        }
        let service = self;
        let state_cl = state.clone();
        let video_cl = video.clone();
        tokio::spawn(async move {
            // Single-thread executor semantics: one remux at a time; re-check under
            // the gate because a queued task may find the tracks already embedded.
            let _mux_guard = service.mux_gate.lock().await;
            let still_missing = match find_missing_subtitles(&state_cl, &video_cl).await {
                Ok(m) => m,
                Err(e) => {
                    warn!(
                        "Background subtitle mux failed for video {} ({}); serving original file: {}",
                        video_cl.id,
                        video_cl.filename.as_deref().unwrap_or(""),
                        e
                    );
                    return;
                }
            };
            if still_missing.is_empty() {
                return;
            }
            if let Err(e) = mux_missing_subtitles(&state_cl, &video_cl, &still_missing).await {
                warn!(
                    "Background subtitle mux failed for video {} ({}); serving original file: {}",
                    video_cl.id,
                    video_cl.filename.as_deref().unwrap_or(""),
                    e
                );
            }
        });
        false
    }
}

impl Default for SubtitleMuxService {
    fn default() -> Self {
        Self::new()
    }
}

/// Process-wide singleton (Java `@ApplicationScoped`).
pub fn global() -> &'static SubtitleMuxService {
    static SERVICE: OnceLock<SubtitleMuxService> = OnceLock::new();
    SERVICE.get_or_init(SubtitleMuxService::new)
}

/// `SubtitleMuxService.ensureEmbeddedSubtitles(video)`.
pub async fn ensure_embedded_subtitles(state: &AppState, video: &VideoRow) -> bool {
    global().ensure_embedded_subtitles(state, video).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_name_matching_follows_java_rules() {
        assert!(subtitle_name_matches_video(
            "Movie.2020.en.srt",
            "Movie.2020"
        ));
        assert!(subtitle_name_matches_video(
            "Movie.2020_en.srt",
            "Movie.2020"
        ));
        assert!(subtitle_name_matches_video(
            "Movie.2020-en.srt",
            "Movie.2020"
        ));
        assert!(subtitle_name_matches_video(
            "Movie.2020 en.srt",
            "Movie.2020"
        ));
        assert!(subtitle_name_matches_video(
            "prefix.Movie.2020.en.srt",
            "Movie.2020"
        ));
        assert!(!subtitle_name_matches_video(
            "Movie.20201.en.srt",
            "Movie.2020"
        ));
        assert!(!subtitle_name_matches_video("Other.en.srt", "Movie.2020"));
    }

    #[test]
    fn sidecar_folder_and_ai_matching() {
        let basename = "Movie.2020";
        let folders = vec!["Subs".to_string()];
        assert!(!subtitle_file_matches_video(
            "Other.srt",
            &folders,
            basename
        ));
        let folders = vec!["Movie.2020".to_string()];
        assert!(subtitle_file_matches_video(
            "English.srt",
            &folders,
            basename
        ));
        assert!(subtitle_file_matches_video(
            "Movie.2020.parakeet.en.srt",
            &[],
            basename
        ));
        assert!(subtitle_file_matches_video(
            "Movie.2020.en.srt",
            &[],
            basename
        ));
    }

    #[test]
    fn language_extraction_preserves_java_quirks() {
        assert_eq!(
            extract_sidecar_language_code("Movie.en.srt").as_deref(),
            Some("eng")
        );
        assert_eq!(
            extract_sidecar_language_code("Movie.spa.srt").as_deref(),
            Some("spa")
        );
        assert_eq!(
            extract_sidecar_language_code("Movie.eng.srt").as_deref(),
            Some("eng")
        );
        // Java LANGUAGE_PATTERN includes forced/sdh, scanned from the end first.
        assert_eq!(
            extract_sidecar_language_code("Movie.en.forced.srt").as_deref(),
            Some("forced")
        );
        assert_eq!(extract_sidecar_language_code("Movie.srt").as_deref(), None);
        let untagged = DiscoveredSubtitle {
            filename: "Movie.srt".to_string(),
            full_path: "/v/Movie.srt".to_string(),
            format: "srt".to_string(),
            language_code: None,
            language_name: None,
        };
        // mapToThreeLetterLanguage("") == "all" quirk.
        assert_eq!(untagged.effective_language(), "all");
        let unknown = DiscoveredSubtitle {
            filename: "Movie.xyz.srt".to_string(),
            full_path: "/v/Movie.xyz.srt".to_string(),
            format: "srt".to_string(),
            language_code: Some("xyz".to_string()),
            language_name: Some("XYZ".to_string()),
        };
        assert_eq!(unknown.effective_language(), "xyz");
    }

    #[test]
    fn container_codec_and_temp_path() {
        assert_eq!(subtitle_mux_codec(Path::new("/v/a.mp4")), Some("mov_text"));
        assert_eq!(subtitle_mux_codec(Path::new("/v/a.M4V")), Some("mov_text"));
        assert_eq!(subtitle_mux_codec(Path::new("/v/a.mkv")), Some("srt"));
        assert_eq!(subtitle_mux_codec(Path::new("/v/a.avi")), None);
        assert_eq!(
            mux_temp_path(Path::new("/v/a.mp4")),
            PathBuf::from("/v/a.mp4.mux.mp4")
        );
        assert_eq!(
            mux_temp_path(Path::new("/v/name")),
            PathBuf::from("/v/name.mux.mp4")
        );
        assert!(is_mux_candidate_path(Path::new("/v/a.mkv")));
        assert!(!is_mux_candidate_path(Path::new("/v/a.avi")));
    }

    #[test]
    fn mux_args_map_streams_and_metadata() {
        let missing = vec![
            DiscoveredSubtitle {
                filename: "Movie.en.srt".to_string(),
                full_path: "/v/Movie.en.srt".to_string(),
                format: "srt".to_string(),
                language_code: Some("eng".to_string()),
                language_name: Some("English".to_string()),
            },
            DiscoveredSubtitle {
                filename: "Movie.und.srt".to_string(),
                full_path: "/v/Movie.und.srt".to_string(),
                format: "srt".to_string(),
                language_code: Some("und".to_string()),
                language_name: None,
            },
        ];
        let args = build_mux_args(
            Path::new("/v/a.mp4"),
            &missing,
            "mov_text",
            1,
            Path::new("/v/a.mp4.mux.mp4"),
        );
        assert_eq!(
            args,
            vec![
                "-v",
                "error",
                "-hide_banner",
                "-i",
                "/v/a.mp4",
                "-i",
                "/v/Movie.en.srt",
                "-i",
                "/v/Movie.und.srt",
                "-map",
                "0",
                "-map",
                "1:0",
                "-map",
                "2:0",
                "-c",
                "copy",
                "-c:s",
                "mov_text",
                "-metadata:s:s:1",
                "language=eng",
                "/v/a.mp4.mux.mp4",
            ]
        );
    }

    #[test]
    fn probe_line_parsing_and_language_multiset() {
        let lines = parse_probe_lines("mov_text,eng\r\nsubrip\n\nmov_text,spa\n");
        assert_eq!(lines.len(), 3);
        let langs = embedded_subtitle_languages(&lines);
        assert_eq!(langs, vec!["eng", "und", "spa"]);
        assert!(mux_verification_ok(2, 4, 2));
        assert!(!mux_verification_ok(2, 3, 2));
    }
}
