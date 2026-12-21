//! Pure helpers for the HLS session engine — port of the static decision logic in
//! `Services/HlsService.java` (CODECS derivation, level tables, frame-rate
//! formatting, subtitle language normalization, playlist rewriting/merging,
//! session reap rule) and the capability/User-Agent checks from
//! `Services/TranscodingService.java`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

pub const CODEC_COPY: &str = "copy";
pub const CODEC_H264: &str = "h264";
pub const CODEC_HEVC: &str = "hevc";

/// Cached bitstream parameters (copy-mode CODECS derivation).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceVideoInfo {
    pub profile: Option<String>,
    pub level: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub fps: f64,
}

/// Normalize the `?codecs=` capability list (`TranscodingService.parseClientCodecs`).
pub fn parse_client_codecs(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in raw.split(',') {
        let mut c = token.trim().to_lowercase();
        if c.is_empty() {
            continue;
        }
        match c.as_str() {
            "h265" => c = CODEC_HEVC.to_string(),
            "av01" => c = "av1".to_string(),
            "ac-3" => c = "ac3".to_string(),
            "ec-3" => c = "eac3".to_string(),
            _ => {}
        }
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

pub fn is_ios_client(user_agent: Option<&str>) -> bool {
    user_agent.is_some_and(|ua| {
        let ua = ua.to_lowercase();
        ua.contains("iphone") || ua.contains("ipad") || ua.contains("ipod")
    })
}

pub fn is_macos_safari(user_agent: Option<&str>) -> bool {
    user_agent.is_some_and(|ua| {
        let ua = ua.to_lowercase();
        ua.contains("macintosh")
            && ua.contains("safari")
            && !ua.contains("chrome")
            && !ua.contains("firefox")
            && !ua.contains("edg")
    })
}

pub fn is_windows_chromium(user_agent: Option<&str>) -> bool {
    match user_agent {
        Some(ua) => {
            let ua = ua.to_lowercase();
            if !ua.contains("windows") || ua.contains("firefox") {
                return false;
            }
            ua.contains("chrome")
                || ua.contains("chromium")
                || ua.contains("edg/")
                || ua.contains("opr/")
        }
        None => false,
    }
}

/// `TranscodingService.clientSupportsHevc`.
pub fn client_supports_hevc(client_codecs: &[String], user_agent: Option<&str>) -> bool {
    if !client_codecs.is_empty() {
        return client_codecs.iter().any(|c| c == CODEC_HEVC || c == "h265");
    }
    is_ios_client(user_agent) || is_macos_safari(user_agent)
}

/// `TranscodingService.isTranscodeNeededForWeb` — whether the source video codec
/// needs a video re-encode for this client.
pub fn is_transcode_needed_for_web(
    video_codec: Option<&str>,
    user_agent: Option<&str>,
    client_proven_hevc: bool,
) -> bool {
    let Some(codec) = video_codec else {
        return true;
    };
    let codec = codec.to_lowercase();
    if codec.contains("h264") || codec.contains("avc") {
        false
    } else if codec.contains("hevc") || codec.contains("h265") {
        match user_agent {
            Some(ua) => {
                let ua = ua.to_lowercase();
                if ua.contains("windows") && !ua.contains("firefox") {
                    !client_proven_hevc
                } else {
                    !((ua.contains("macintosh")
                        && (ua.contains("safari") || ua.contains("chrome")))
                        || is_ios_client(user_agent))
                }
            }
            None => true,
        }
    } else if codec.contains("vp9") || codec.contains("av1") || codec.contains("av01") {
        is_ios_client(user_agent)
    } else {
        true
    }
}

/// `HlsService` output-codec resolution (HEVC is never a transcode target, so
/// only `copy` / `h264` are returned).
pub fn resolve_hls_output_codec(
    video_codec: Option<&str>,
    resolution: Option<&str>,
    client_codecs: &[String],
    user_agent: Option<&str>,
    quality_height: i64,
) -> &'static str {
    let client_hevc = client_supports_hevc(client_codecs, user_agent);
    let source = video_codec.unwrap_or("").to_lowercase();
    let source_av1 = source.contains("av1") || source.contains("av01");
    let mut needs_transcode = is_transcode_needed_for_web(video_codec, user_agent, client_hevc);
    if source_av1 && client_codecs.iter().any(|c| c == "av1") {
        needs_transcode = false;
    }
    let source_height = parse_resolution_height(resolution);
    let downscale = quality_height > 0 && source_height > 0 && quality_height < source_height;
    if !needs_transcode && !downscale {
        CODEC_COPY
    } else {
        CODEC_H264
    }
}

pub fn parse_resolution_height(resolution: Option<&str>) -> i64 {
    resolution
        .and_then(|r| r.split_once('x'))
        .and_then(|(_, h)| h.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

/// Output width at `height`, preserving the source aspect (16:9 fallback), even.
pub fn derive_output_width(resolution: Option<&str>, height: i64) -> i64 {
    let target_height = if height > 0 { height } else { 1080 };
    let (mut src_w, mut src_h) = (16i64, 9i64);
    if let Some(res) = resolution
        && let Some((w, h)) = res.split_once('x')
        && let (Ok(w), Ok(h)) = (w.trim().parse::<i64>(), h.trim().parse::<i64>())
        && w > 0
        && h > 0
    {
        src_w = w;
        src_h = h;
    }
    let mut width = (target_height as f64 * src_w as f64 / src_h as f64).round() as i64;
    if width % 2 != 0 {
        width -= 1;
    }
    width.max(2)
}

const LEVEL_IDC: [&str; 9] = ["1E", "1F", "20", "28", "2A", "32", "33", "34", "3C"];
const LEVEL_MAX_FS: [i64; 9] = [1620, 3600, 5120, 8192, 8704, 22080, 36864, 36864, 139264];
const LEVEL_MAX_MBPS: [i64; 9] = [
    40500, 108000, 216000, 245760, 522240, 589824, 983040, 2073600, 4177920,
];

/// Lowest H.264 level idc (hex string) covering the frame size and macroblock rate.
pub fn derive_avc_level_idc(width: i64, height: i64, fps: f64) -> &'static str {
    let w = width.max(16);
    let h = height.max(16);
    let mb_frame = ((w + 15) / 16) * ((h + 15) / 16);
    let mb_rate = (mb_frame as f64 * fps).round() as i64;
    for i in 0..LEVEL_IDC.len() {
        if mb_frame <= LEVEL_MAX_FS[i] && mb_rate <= LEVEL_MAX_MBPS[i] {
            return LEVEL_IDC[i];
        }
    }
    LEVEL_IDC[LEVEL_IDC.len() - 1]
}

pub fn derive_avc1_for_dimensions(width: i64, height: i64, fps: f64) -> String {
    format!("avc1.6400{}", derive_avc_level_idc(width, height, fps))
}

/// Lowest HEVC level covering width x height x fps.
pub fn derive_hvc_level(width: i64, height: i64, fps: f64) -> i32 {
    let (w, h) = (width.max(1), height.max(1));
    let samples = w * h;
    let rate = (samples as f64 * fps).round() as i64;
    const LEVELS: [(i32, i64, i64); 13] = [
        (30, 36864, 552960),
        (60, 122880, 3686400),
        (63, 245760, 7372800),
        (90, 552960, 16588800),
        (93, 983040, 33177600),
        (120, 2228224, 66846720),
        (123, 2228224, 133693440),
        (150, 8912896, 267386880),
        (153, 8912896, 534773760),
        (156, 8912896, 1069547520),
        (180, 35651584, 1069547520),
        (183, 35651584, 2139095040),
        (186, 35651584, 4278190080),
    ];
    for (level, max_samples, max_rate) in LEVELS {
        if samples <= max_samples && rate <= max_rate {
            return level;
        }
    }
    186
}

/// `HlsService.formatFrameRate` — decimal-floating-point: `24 -> "24.0"`, `23.976 -> "23.976"`.
pub fn format_frame_rate(fps: f64) -> String {
    if fps <= 0.0 {
        return "30.0".to_string();
    }
    let rounded = (fps * 1000.0).round() / 1000.0;
    if (rounded - rounded.round()).abs() < 0.0005 {
        format!("{}.0", rounded.round() as i64)
    } else {
        format!("{rounded:.3}")
    }
}

/// Parse ffprobe `r_frame_rate` (`"24000/1001"` or `"24"`).
pub fn parse_frame_rate(value: &str) -> f64 {
    let value = value.trim();
    if value.is_empty() {
        return 0.0;
    }
    if let Some((num, den)) = value.split_once('/') {
        let n = num.trim().parse::<f64>().unwrap_or(0.0);
        let d = den.trim().parse::<f64>().unwrap_or(0.0);
        if d > 0.0 { n / d } else { 0.0 }
    } else {
        value.parse::<f64>().unwrap_or(0.0)
    }
}

/// `HlsService.deriveHvcCodec`.
pub fn derive_hvc_codec(
    profile_name: Option<&str>,
    resolution: Option<&str>,
    frame_rate: f64,
    source: Option<&SourceVideoInfo>,
) -> String {
    let mut profile = "1";
    if let Some(p) = profile_name {
        let vp = p.to_lowercase();
        if vp.contains("10") {
            profile = "2";
        } else if vp.contains("still") {
            profile = "3";
        }
    }
    let mut level = source.and_then(|s| s.level).filter(|l| *l > 0).unwrap_or(0);
    if level <= 0 {
        let (w, h) = match source.and_then(|s| Some((s.width?, s.height?))) {
            Some((w, h)) if w > 0 && h > 0 => (w as i64, h as i64),
            _ => {
                let height = parse_resolution_height(resolution);
                (
                    derive_output_width(resolution, if height > 0 { height } else { 1080 }),
                    if height > 0 { height } else { 1080 },
                )
            }
        };
        let fps = source
            .map(|s| s.fps)
            .filter(|f| *f > 0.0)
            .unwrap_or(if frame_rate > 0.0 { frame_rate } else { 30.0 });
        level = derive_hvc_level(w, h, fps);
    }
    format!("hvc1.{profile}.4.L{level}.B0")
}

/// `HlsService.deriveAvc1Codec`.
pub fn derive_avc1_codec(
    profile_name: Option<&str>,
    resolution: Option<&str>,
    frame_rate: f64,
    source: Option<&SourceVideoInfo>,
) -> String {
    let mut profile = "6400";
    if let Some(p) = profile_name {
        let vp = p.to_lowercase();
        if vp.contains("baseline") {
            profile = "4200";
        } else if vp.contains("main") && !vp.contains("high") {
            profile = "4D00";
        }
    }
    let level_idc: i64 = if let Some(level) = source.and_then(|s| s.level).filter(|l| *l > 0) {
        level as i64
    } else {
        let height = parse_resolution_height(resolution);
        let target_h = if height > 0 { height } else { 1080 };
        let width = derive_output_width(resolution, target_h);
        let fps = source
            .map(|s| s.fps)
            .filter(|f| *f > 0.0)
            .unwrap_or(if frame_rate > 0.0 { frame_rate } else { 30.0 });
        i64::from_str_radix(derive_avc_level_idc(width, target_h, fps), 16).unwrap_or(0x1F)
    };
    format!("avc1.{profile}{level_idc:02X}")
}

/// `HlsService.deriveCodecsString` — RFC 6381 CODECS for the master playlist.
#[allow(clippy::too_many_arguments)]
pub fn derive_codecs_string(
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
    video_profile: Option<&str>,
    resolution: Option<&str>,
    frame_rate: f64,
    output_codec: &str,
    output_height: i64,
    source: Option<&SourceVideoInfo>,
) -> String {
    let mut audio_str = "mp4a.40.2";
    if output_codec == CODEC_COPY {
        let mut video_str = "avc1.64001F".to_string();
        if let Some(vc) = video_codec {
            let vc = vc.to_lowercase();
            if vc.contains("hevc") || vc.contains("h265") {
                let profile = source
                    .and_then(|s| s.profile.clone())
                    .or_else(|| video_profile.map(str::to_string));
                video_str = derive_hvc_codec(profile.as_deref(), resolution, frame_rate, source);
            } else if vc.contains("h264") || vc.contains("avc") {
                let profile = source
                    .and_then(|s| s.profile.clone())
                    .or_else(|| video_profile.map(str::to_string));
                video_str = derive_avc1_codec(profile.as_deref(), resolution, frame_rate, source);
            }
        }
        if let Some(ac) = audio_codec
            && ac.to_lowercase().contains("mp3")
        {
            audio_str = "mp4a.40.34";
        }
        return format!("{video_str},{audio_str}");
    }
    let mut source_resolution = resolution.map(str::to_string);
    if let Some(s) = source
        && let (Some(w), Some(h)) = (s.width, s.height)
        && w > 0
        && h > 0
    {
        source_resolution = Some(format!("{w}x{h}"));
    }
    let height = if output_height > 0 {
        output_height
    } else {
        parse_resolution_height(source_resolution.as_deref())
    };
    let width = derive_output_width(source_resolution.as_deref(), height);
    let fps = source
        .map(|s| s.fps)
        .filter(|f| *f > 0.0)
        .unwrap_or(if frame_rate > 0.0 { frame_rate } else { 30.0 });
    format!(
        "{},{}",
        derive_avc1_for_dimensions(width, height, fps),
        audio_str
    )
}

/// ISO 639-2 (bibliographic) → ISO 639-1 for the HLS SUBTITLES `LANGUAGE`
/// attribute (`HlsService.normalizeLanguageCode`).
pub fn normalize_language_code_iso1(language_code: Option<&str>) -> String {
    let Some(raw) = language_code else {
        return "und".to_string();
    };
    let trimmed = raw.trim().to_lowercase();
    if trimmed.is_empty() {
        return "und".to_string();
    }
    let code = trimmed.split('-').next().unwrap_or("");
    if code.chars().count() == 2 {
        return code.to_string();
    }
    if code.chars().count() == 3 {
        let mapped = match code {
            "aar" => "aa",
            "abk" => "ab",
            "afr" => "af",
            "amh" => "am",
            "ara" => "ar",
            "asm" => "as",
            "aym" => "ay",
            "aze" => "az",
            "bak" => "ba",
            "bel" => "be",
            "ben" => "bn",
            "bos" => "bs",
            "bre" => "br",
            "bul" => "bg",
            "cat" => "ca",
            "ces" | "cze" => "cs",
            "cos" => "co",
            "cym" | "wel" => "cy",
            "dan" => "da",
            "deu" | "ger" => "de",
            "div" => "dv",
            "dzo" => "dz",
            "ell" | "gre" => "el",
            "eng" => "en",
            "epo" => "eo",
            "est" => "et",
            "eus" | "baq" => "eu",
            "ewe" => "ee",
            "fao" => "fo",
            "fas" | "per" => "fa",
            "fij" => "fj",
            "fin" => "fi",
            "fra" | "fre" => "fr",
            "fry" => "fy",
            "ful" => "ff",
            "gla" => "gd",
            "gle" => "ga",
            "glg" => "gl",
            "glv" => "gv",
            "grn" => "gn",
            "guj" => "gu",
            "hat" => "ht",
            "hau" => "ha",
            "heb" => "he",
            "hin" => "hi",
            "hrv" => "hr",
            "hun" => "hu",
            "hye" | "arm" => "hy",
            "ibo" => "ig",
            "ind" => "id",
            "isl" | "ice" => "is",
            "ita" => "it",
            "jav" => "jv",
            "jpn" => "ja",
            "kan" => "kn",
            "kat" | "geo" => "ka",
            "kaz" => "kk",
            "khm" => "km",
            "kin" => "rw",
            "kir" => "ky",
            "kor" => "ko",
            "kur" => "ku",
            "lao" => "lo",
            "lat" => "la",
            "lav" => "lv",
            "lit" => "lt",
            "ltz" => "lb",
            "lug" => "lg",
            "mal" => "ml",
            "mar" => "mr",
            "mkd" | "mac" => "mk",
            "mlg" => "mg",
            "mlt" => "mt",
            "mon" => "mn",
            "mri" | "mao" => "mi",
            "msa" | "may" => "ms",
            "mya" | "bur" => "my",
            "nep" => "ne",
            "nld" | "dut" => "nl",
            "nno" => "nn",
            "nob" => "nb",
            "nor" => "no",
            "nya" => "ny",
            "oci" => "oc",
            "ori" => "or",
            "pan" => "pa",
            "pol" => "pl",
            "por" => "pt",
            "pus" => "ps",
            "que" => "qu",
            "roh" => "rm",
            "ron" | "rum" => "ro",
            "run" => "rn",
            "rus" => "ru",
            "sag" => "sg",
            "san" => "sa",
            "sin" => "si",
            "slk" | "slo" => "sk",
            "slv" => "sl",
            "sme" => "se",
            "smo" => "sm",
            "sna" => "sn",
            "snd" => "sd",
            "som" => "so",
            "sot" => "st",
            "spa" | "spl" => "es",
            "sqi" | "alb" => "sq",
            "srp" => "sr",
            "sun" => "su",
            "swa" => "sw",
            "swe" => "sv",
            "tam" => "ta",
            "tat" => "tt",
            "tel" => "te",
            "tgk" => "tg",
            "tgl" => "tl",
            "tha" => "th",
            "tir" => "ti",
            "ton" => "to",
            "tsn" => "tn",
            "tso" => "ts",
            "tuk" => "tk",
            "tur" => "tr",
            "twi" => "tw",
            "uig" => "ug",
            "ukr" => "uk",
            "urd" => "ur",
            "uzb" => "uz",
            "vie" => "vi",
            "vol" => "vo",
            "wln" => "wa",
            "wol" => "wo",
            "xho" => "xh",
            "yid" => "yi",
            "yor" => "yo",
            "zha" => "za",
            "zul" => "zu",
            "chi" | "zho" => "zh",
            "bod" | "tib" => "bo",
            _ => "und",
        };
        return mapped.to_string();
    }
    "und".to_string()
}

/// Join encoder playlist content with locally appended segment lines.
pub fn merge_playlist_content(content: &str, partial: &str) -> String {
    if content.is_empty() {
        return partial.to_string();
    }
    if partial.is_empty() {
        return content.to_string();
    }
    if content.ends_with('\n') {
        format!("{content}{partial}")
    } else {
        format!("{content}\n{partial}")
    }
}

/// Mark a growing local-library playlist as an EVENT (hls.js must not treat it as live).
pub fn ensure_event_playlist_type(content: &str) -> String {
    if content.contains("#EXT-X-PLAYLIST-TYPE:") {
        return content.to_string();
    }
    if let Some(version) = content.find("#EXT-X-VERSION:")
        && let Some(line_end) = content[version..].find('\n')
    {
        let cut = version + line_end + 1;
        return format!(
            "{}#EXT-X-PLAYLIST-TYPE:EVENT\n{}",
            &content[..cut],
            &content[cut..]
        );
    }
    format!("#EXT-X-PLAYLIST-TYPE:EVENT\n{content}")
}

/// Rewrite relative segment URIs and `EXT-X-MAP` URIs to `/api/hls/media/...` URLs.
pub fn rewrite_relative_segment_paths(playlist: &str, session_id: &str, variant: &str) -> String {
    let prefix = format!("/api/hls/media/{session_id}/{variant}/");
    let lines: Vec<&str> = playlist.split('\n').collect();
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let is_segment =
            (trimmed.ends_with(".ts") || trimmed.ends_with(".m4s") || trimmed.ends_with(".vtt"))
                && !trimmed.starts_with('/')
                && !trimmed.starts_with('#');
        if is_segment {
            out.push_str(&prefix);
            out.push_str(trimmed);
        } else if let Some(rest) = trimmed.strip_prefix("#EXT-X-MAP:URI=\"") {
            if let Some(idx) = rest.find('"') {
                let uri = &rest[..idx];
                let filename = uri.rsplit(['\\', '/']).next().unwrap_or(uri);
                out.push_str("#EXT-X-MAP:URI=\"");
                out.push_str(&prefix);
                out.push_str(filename);
                out.push('"');
            } else {
                out.push_str(line);
            }
        } else {
            out.push_str(line);
        }
        if i < lines.len() - 1 {
            out.push('\n');
        }
    }
    out
}

/// Segment names listed in a playlist (`.ts`, `.m4s`, `.vtt` lines).
pub fn parse_segment_names(playlist: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in playlist.split('\n') {
        let trimmed = line.trim();
        if (trimmed.ends_with(".ts") || trimmed.ends_with(".m4s") || trimmed.ends_with(".vtt"))
            && !trimmed.starts_with('#')
        {
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
            names.insert(name.to_string());
        }
    }
    names
}

/// Numeric segment index from `variant_0001.m4s` (`0` when not parseable).
pub fn parse_segment_number(filename: &str) -> i64 {
    let Some(dot) = filename.rfind('.') else {
        return 0;
    };
    let ext = &filename[dot + 1..];
    if ext != "ts" && ext != "m4s" {
        return 0;
    }
    let stem = &filename[..dot];
    let Some(underscore) = stem.rfind('_') else {
        return 0;
    };
    stem[underscore + 1..].parse::<i64>().unwrap_or(0)
}

/// Parse `#EXTINF:` durations keyed by the following segment filename.
pub fn parse_segment_durations(playlist: &str) -> HashMap<String, f64> {
    let mut durations = HashMap::new();
    let lines: Vec<&str> = playlist.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#EXTINF:")
            && let Some(comma) = rest.find(',')
            && let Ok(duration) = rest[..comma].trim().parse::<f64>()
        {
            for next in lines.iter().skip(i + 1) {
                let seg_line = next.trim();
                if !seg_line.is_empty() && !seg_line.starts_with('#') {
                    let name = seg_line.rsplit('/').next().unwrap_or(seg_line);
                    durations.insert(name.to_string(), duration);
                    break;
                }
            }
        }
    }
    durations
}

/// ffmpeg `-ss` argument formatting (`HlsService.startAtArg`).
pub fn format_start_arg(start_seconds: f64) -> String {
    let safe = if start_seconds.is_finite() {
        start_seconds.max(0.0)
    } else {
        0.0
    };
    format!("{safe:.3}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Starting,
    Active,
    Failed,
}

/// Completed HLS sessions stay available after the encoder finishes so a
/// viewer can keep watching across pauses, seeks and tab throttling. The
/// browser destroys the session explicitly on teardown; this TTL is only the
/// fallback for abandoned sessions.
pub const COMPLETED_SESSION_IDLE_TTL_MS: i64 = 60 * 60 * 1000;

/// Session cleanup invariant (`HlsService.shouldReapSession`).
pub fn should_reap_session(
    state: SessionState,
    created_at: i64,
    last_accessed: i64,
    completed_normally: bool,
    has_alive_process: bool,
    recently_restarted: bool,
    now: i64,
) -> bool {
    const STARTUP_DEADLINE_MS: i64 = 30 * 1000;
    const IDLE_TTL_MS: i64 = 60 * 1000;
    match state {
        SessionState::Starting => (now - created_at) >= STARTUP_DEADLINE_MS,
        SessionState::Failed => true,
        SessionState::Active => {
            if recently_restarted {
                return false;
            }
            if !has_alive_process {
                return !(completed_normally
                    && (now - last_accessed) <= COMPLETED_SESSION_IDLE_TTL_MS);
            }
            (now - last_accessed) > IDLE_TTL_MS
        }
    }
}

/// Parse one ffmpeg `-progress` line into `(key, value)` when it is a known progress key.
pub fn parse_progress_line(line: &str) -> Option<(&str, &str)> {
    const KEYS: &[&str] = &[
        "frame",
        "fps",
        "stream_0_0_q",
        "bitrate",
        "total_size",
        "out_time_us",
        "out_time_ms",
        "out_time",
        "dup_frames",
        "drop_frames",
        "speed",
        "progress",
    ];
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    if KEYS.contains(&key) {
        Some((key, value.trim()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_codec_parsing_and_policy() {
        let codecs = parse_client_codecs(" HEVC, h265, av01, ac-3,ec-3 ");
        assert_eq!(codecs, vec!["hevc", "av1", "ac3", "eac3"]);
        // H.264 copies for everyone
        assert_eq!(
            resolve_hls_output_codec(
                Some("h264"),
                Some("1920x1080"),
                &[],
                Some("Mozilla/5.0 Chrome"),
                0
            ),
            "copy"
        );
        // HEVC: Windows Chromium without proof transcodes; with codecs=hevc copies
        let win_chrome = "Mozilla/5.0 (Windows NT 10.0) Chrome/120 Safari/537.36";
        assert_eq!(
            resolve_hls_output_codec(Some("hevc"), Some("1920x1080"), &[], Some(win_chrome), 0),
            "h264"
        );
        assert_eq!(
            resolve_hls_output_codec(
                Some("hevc"),
                Some("1920x1080"),
                &parse_client_codecs("hevc"),
                Some(win_chrome),
                0
            ),
            "copy"
        );
        // macOS Safari copies HEVC
        let mac_safari =
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Version/17.0 Safari/605.1.15";
        assert_eq!(
            resolve_hls_output_codec(Some("hevc"), Some("1920x1080"), &[], Some(mac_safari), 0),
            "copy"
        );
        // iOS copies VP9/AV1, desktop Firefox transcodes VP9
        assert_eq!(
            resolve_hls_output_codec(
                Some("vp9"),
                Some("1920x1080"),
                &[],
                Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0) Safari"),
                0
            ),
            "h264"
        );
        let ff = "Mozilla/5.0 (X11; Linux x86_64; rv:120.0) Gecko/20100101 Firefox/120.0";
        assert_eq!(
            resolve_hls_output_codec(Some("vp9"), Some("1920x1080"), &[], Some(ff), 0),
            "copy"
        );
        // quality downscale forces transcode
        assert_eq!(
            resolve_hls_output_codec(Some("h264"), Some("1920x1080"), &[], Some(win_chrome), 720),
            "h264"
        );
        // unknown codec transcodes
        assert_eq!(
            resolve_hls_output_codec(
                Some("mpeg2video"),
                Some("1920x1080"),
                &[],
                Some(win_chrome),
                0
            ),
            "h264"
        );
    }

    #[test]
    fn codec_strings_and_levels() {
        assert_eq!(format_frame_rate(24.0), "24.0");
        assert_eq!(format_frame_rate(23.976), "23.976");
        assert_eq!(format_frame_rate(29.97002997), "29.970");
        assert_eq!(format_frame_rate(0.0), "30.0");
        assert_eq!(parse_frame_rate("24000/1001"), 23.976023976023978);
        assert_eq!(parse_frame_rate("24"), 24.0);
        assert_eq!(parse_frame_rate(""), 0.0);
        assert_eq!(derive_output_width(Some("1920x1080"), 720), 1280);
        assert_eq!(derive_output_width(Some("1440x1080"), 480), 640);
        assert_eq!(derive_avc_level_idc(1920, 1080, 24.0), "28");
        assert_eq!(derive_avc_level_idc(1920, 1080, 60.0), "2A");
        assert_eq!(derive_avc_level_idc(1280, 720, 30.0), "1F");
        assert_eq!(
            derive_avc1_codec(None, Some("1920x1080"), 24.0, None),
            "avc1.640028"
        );
        assert_eq!(
            derive_avc1_codec(Some("Main"), Some("1280x720"), 24.0, None),
            "avc1.4D001F"
        );
        assert_eq!(
            derive_hvc_codec(Some("Main 10"), Some("1920x1080"), 24.0, None),
            "hvc1.2.4.L120.B0"
        );
        // Transcode codecs
        let s = derive_codecs_string(
            Some("hevc"),
            Some("ac3"),
            None,
            Some("1920x1080"),
            24.0,
            "h264",
            720,
            None,
        );
        assert_eq!(s, "avc1.64001F,mp4a.40.2");
        // Copy codecs with probed source level
        let source = SourceVideoInfo {
            profile: Some("High".into()),
            level: Some(40),
            width: Some(1920),
            height: Some(1080),
            fps: 24.0,
        };
        let s = derive_codecs_string(
            Some("h264"),
            Some("mp3"),
            Some("High"),
            Some("1920x1080"),
            24.0,
            "copy",
            1080,
            Some(&source),
        );
        assert_eq!(s, "avc1.640028,mp4a.40.34");
    }

    #[test]
    fn language_codes() {
        assert_eq!(normalize_language_code_iso1(Some("eng")), "en");
        assert_eq!(normalize_language_code_iso1(Some("spa")), "es");
        assert_eq!(normalize_language_code_iso1(Some("spl")), "es");
        assert_eq!(normalize_language_code_iso1(Some("fre")), "fr");
        assert_eq!(normalize_language_code_iso1(Some("es")), "es");
        assert_eq!(normalize_language_code_iso1(Some("es-AR")), "es");
        assert_eq!(normalize_language_code_iso1(Some("und")), "und");
        assert_eq!(normalize_language_code_iso1(None), "und");
        assert_eq!(normalize_language_code_iso1(Some("xyz")), "und");
    }

    #[test]
    fn playlist_helpers() {
        let playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXTINF:6.000,\nvideo_stream_0000.m4s\n#EXT-X-MAP:URI=\"video_stream_init.mp4\"\n#EXTINF:4.500,\nvideo_stream_0001.m4s\n";
        let rewritten = rewrite_relative_segment_paths(playlist, "sess", "video_stream");
        assert!(rewritten.contains("\n/api/hls/media/sess/video_stream/video_stream_0000.m4s\n"));
        assert!(
            rewritten.contains(
                "#EXT-X-MAP:URI=\"/api/hls/media/sess/video_stream/video_stream_init.mp4\""
            )
        );
        assert!(rewritten.contains("/api/hls/media/sess/video_stream/video_stream_0001.m4s"));
        let event = ensure_event_playlist_type(&rewritten);
        assert!(event.starts_with("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:EVENT\n"));
        assert_eq!(ensure_event_playlist_type(&event), event);
        let names = parse_segment_names(&rewritten);
        assert!(names.contains("video_stream_0000.m4s"));
        assert!(names.contains("video_stream_0001.m4s"));
        let durations = parse_segment_durations(playlist);
        assert_eq!(durations.get("video_stream_0000.m4s"), Some(&6.0));
        assert_eq!(durations.get("video_stream_0001.m4s"), Some(&4.5));
        assert_eq!(parse_segment_number("video_stream_0007.m4s"), 7);
        assert_eq!(parse_segment_number("sub_0_0003.vtt"), 0);
        assert_eq!(merge_playlist_content("a\n", "b\n"), "a\nb\n");
        assert_eq!(merge_playlist_content("a", "b"), "a\nb");
        assert_eq!(merge_playlist_content("a", ""), "a");
        assert_eq!(merge_playlist_content("", "b"), "b");
        assert_eq!(format_start_arg(12.3456), "12.346");
        assert_eq!(format_start_arg(-5.0), "0.000");
        assert_eq!(format_start_arg(f64::NAN), "0.000");
        assert_eq!(parse_progress_line("speed=1.5x"), Some(("speed", "1.5x")));
        assert_eq!(parse_progress_line("frame=24"), Some(("frame", "24")));
        assert_eq!(parse_progress_line("hello world"), None);
    }

    #[test]
    fn session_reap_rules() {
        let now = 1_000_000;
        assert!(should_reap_session(
            SessionState::Starting,
            now - 31_000,
            now - 31_000,
            false,
            false,
            false,
            now
        ));
        assert!(!should_reap_session(
            SessionState::Starting,
            now - 5_000,
            now - 5_000,
            false,
            false,
            false,
            now
        ));
        assert!(should_reap_session(
            SessionState::Failed,
            now,
            now,
            false,
            false,
            false,
            now
        ));
        // active with alive process: reap only after idle TTL
        assert!(should_reap_session(
            SessionState::Active,
            now - 120_000,
            now - 61_000,
            false,
            true,
            false,
            now
        ));
        assert!(!should_reap_session(
            SessionState::Active,
            now - 120_000,
            now - 30_000,
            false,
            true,
            false,
            now
        ));
        // recently restarted never reaped
        assert!(!should_reap_session(
            SessionState::Active,
            now - 500_000,
            now - 500_000,
            false,
            false,
            true,
            now
        ));
        // dead process: keep completed sessions while recently accessed
        assert!(!should_reap_session(
            SessionState::Active,
            now - 120_000,
            now - 30_000,
            true,
            false,
            false,
            now
        ));
        // A completed session survives a paused/viewer-idle stretch well beyond
        // the encoder's 60s idle TTL (dropping it produced 503 segment errors).
        assert!(!should_reap_session(
            SessionState::Active,
            now - 3_600_000,
            now - 10 * 60_000,
            true,
            false,
            false,
            now
        ));
        // It is only reaped after the long completed-session grace period.
        assert!(!should_reap_session(
            SessionState::Active,
            now - 3_600_000,
            now - COMPLETED_SESSION_IDLE_TTL_MS,
            true,
            false,
            false,
            now
        ));
        assert!(should_reap_session(
            SessionState::Active,
            now - 3_600_000,
            now - COMPLETED_SESSION_IDLE_TTL_MS - 1,
            true,
            false,
            false,
            now
        ));
        assert!(should_reap_session(
            SessionState::Active,
            now - 120_000,
            now - 10_000,
            false,
            false,
            false,
            now
        ));
    }
}
