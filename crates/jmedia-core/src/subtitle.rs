//! Subtitle pure logic — port of `Services/SubtitleFormatConverter`,
//! the language-tagging subset of `Services/EnhancedSubtitleMatcher`, and the
//! scoring of `Services/SubtitlePreferenceEngine`.
//!
//! All functions here are synchronous and CPU-only; callers run the file I/O
//! (ffmpeg extraction, file reads) asynchronously or in `spawn_blocking`.

use std::sync::OnceLock;

use regex::Regex;

/// `(iso639_2, displayName)` for a known 2- or 3-letter language code.
pub fn language_info(code: &str) -> Option<(&'static str, &'static str)> {
    let lower = code.trim().to_lowercase();
    let pair = match lower.as_str() {
        "en" | "eng" => ("eng", "English"),
        "es" | "spa" | "esp" => ("spa", "Spanish"),
        "fr" | "fre" | "fra" => ("fre", "French"),
        "de" | "ger" | "deu" => ("deu", "German"),
        "it" | "ita" => ("ita", "Italian"),
        "pt" | "por" => ("por", "Portuguese"),
        "ru" | "rus" => ("rus", "Russian"),
        "ja" | "jpn" => ("jpn", "Japanese"),
        "ko" | "kor" => ("kor", "Korean"),
        "zh" | "chi" | "zho" | "cmn" => ("chi", "Chinese"),
        "ar" | "ara" => ("ara", "Arabic"),
        "hi" | "hin" => ("hin", "Hindi"),
        "nl" | "dut" | "nld" => ("dut", "Dutch"),
        "sv" | "swe" => ("swe", "Swedish"),
        "no" | "nor" | "nb" | "nob" => ("nor", "Norwegian"),
        "da" | "dan" => ("dan", "Danish"),
        "fi" | "fin" => ("fin", "Finnish"),
        "pl" | "pol" => ("pol", "Polish"),
        "tr" | "tur" => ("tur", "Turkish"),
        "he" | "heb" | "iw" => ("heb", "Hebrew"),
        "el" | "gre" | "ell" => ("ell", "Greek"),
        "cs" | "cze" | "ces" => ("ces", "Czech"),
        "hu" | "hun" => ("hun", "Hungarian"),
        "ro" | "rum" | "ron" => ("ron", "Romanian"),
        "uk" | "ukr" => ("ukr", "Ukrainian"),
        "vi" | "vie" => ("vie", "Vietnamese"),
        "th" | "tha" => ("tha", "Thai"),
        "id" | "ind" => ("ind", "Indonesian"),
        "ms" | "may" | "msa" => ("msa", "Malay"),
        "bg" | "bul" => ("bul", "Bulgarian"),
        "hr" | "hrv" => ("hrv", "Croatian"),
        "sr" | "srp" => ("srp", "Serbian"),
        "sk" | "slo" | "slk" => ("slk", "Slovak"),
        "sl" | "slv" => ("slv", "Slovenian"),
        "ca" | "cat" => ("cat", "Catalan"),
        "eu" | "baq" | "eus" => ("eus", "Basque"),
        "gl" | "glg" => ("glg", "Galician"),
        "tl" | "tgl" | "fil" => ("tgl", "Filipino"),
        "et" | "est" => ("est", "Estonian"),
        "lv" | "lav" => ("lav", "Latvian"),
        "lt" | "lit" => ("lit", "Lithuanian"),
        "is" | "ice" | "isl" => ("isl", "Icelandic"),
        "fa" | "per" | "fas" => ("fas", "Persian"),
        "ur" | "urd" => ("urd", "Urdu"),
        "bn" | "ben" => ("ben", "Bengali"),
        "ta" | "tam" => ("tam", "Tamil"),
        "te" | "tel" => ("tel", "Telugu"),
        "und" => return None,
        _ => return None,
    };
    Some(pair)
}

/// `SubtitleTrackService.mapToThreeLetterLanguage`.
pub fn map_to_three_letter_language(lang: &str) -> String {
    if lang.trim().is_empty() {
        return "all".to_string();
    }
    if lang.eq_ignore_ascii_case("spl") {
        return "spl".to_string();
    }
    if lang.chars().count() == 3 {
        return lang.to_lowercase();
    }
    match lang.to_lowercase().as_str() {
        "en" => "eng".to_string(),
        "es" => "spa".to_string(),
        "fr" => "fre".to_string(),
        "de" => "deu".to_string(),
        "it" => "ita".to_string(),
        "pt" => "por".to_string(),
        "ru" => "rus".to_string(),
        "ja" => "jpn".to_string(),
        "ko" => "kor".to_string(),
        "zh" => "chi".to_string(),
        other => other.to_string(),
    }
}

/// Extracted language + flags for a subtitle filename (`EnhancedSubtitleMatcher.extractLanguageAndTags`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubtitleTags {
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub forced: bool,
    pub sdh: bool,
    pub display_name: String,
}

/// `EnhancedSubtitleMatcher.LANGUAGE_MAP`: the small set of 2/3-letter codes
/// Java recognizes for sidecar subtitle filenames (with Java's native display
/// names; anything else maps to `languageTag.toUpperCase()`).
fn enhanced_language_info(code: &str) -> Option<(&'static str, &'static str)> {
    match code.trim().to_lowercase().as_str() {
        "eng" | "en" => Some(("eng", "English")),
        "fre" | "fr" => Some(("fre", "Français")),
        "spa" | "es" => Some(("spa", "Español")),
        "spl" => Some(("spl", "Español (LATAM)")),
        "deu" | "de" => Some(("deu", "Deutsch")),
        "ita" | "it" => Some(("ita", "Italiano")),
        "por" | "pt" => Some(("por", "Português")),
        "rus" | "ru" => Some(("rus", "Русский")),
        "jpn" | "ja" => Some(("jpn", "日本語")),
        "kor" | "ko" => Some(("kor", "한국어")),
        "chi" | "zh" => Some(("chi", "中文")),
        _ => None,
    }
}

/// `EnhancedSubtitleMatcher.extractLanguageTag`: scan filename parts from the
/// end (excluding the extension). Java's `LANGUAGE_PATTERN` matches any 2-3
/// ASCII letters *or* the literal tokens `forced`/`sdh`, so a trailing
/// `.forced.` is returned as the language tag itself (a Java quirk preserved
/// here).
fn language_tag_from_filename(filename: &str) -> Option<String> {
    let lower = filename.to_lowercase();
    let parts: Vec<&str> = lower.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    for part in parts[..parts.len() - 1].iter().rev() {
        if enhanced_language_info(part).is_some() {
            return Some((*part).to_string());
        }
        let is_code =
            part.len() >= 2 && part.len() <= 3 && part.chars().all(|c| c.is_ascii_alphabetic());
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

/// Parse language code/name/forced/SDH/display name from a subtitle filename
/// (`EnhancedSubtitleMatcher.extractLanguageAndTags`).
pub fn extract_language_and_tags(filename: &str) -> SubtitleTags {
    let mut tags = SubtitleTags::default();
    if let Some(tag) = language_tag_from_filename(filename) {
        let lower = tag.to_lowercase();
        if let Some((iso, display)) = enhanced_language_info(&lower) {
            tags.language_code = Some(iso.to_string());
            tags.language_name = Some(display.to_string());
        } else {
            tags.language_code = Some(lower);
            tags.language_name = Some(tag.to_uppercase());
        }
    }
    let lower_full = filename.to_lowercase();
    tags.forced = lower_full.contains("forced");
    tags.sdh = lower_full.contains("sdh");
    let mut display = match &tags.language_name {
        Some(name) if !name.eq_ignore_ascii_case("unknown") => name.clone(),
        _ => filename.to_string(),
    };
    if tags.forced {
        display.push_str(" (Forced)");
    }
    if tags.sdh {
        display.push_str(" (SDH)");
    }
    tags.display_name = display;
    tags
}

/// `SubtitleFormatConverter.convertSRTFormattingToWebVTT`.
fn srt_formatting_to_vtt(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn srt_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:(?P<h1>\d{1,2}):)?(?P<m1>\d{1,2}):(?P<s1>\d{1,2})[,.](?P<ms1>\d{1,3})\s*-+>\s*(?:(?P<h2>\d{1,2}):)?(?P<m2>\d{1,2}):(?P<s2>\d{1,2})[,.](?P<ms2>\d{1,3})",
        )
        .expect("valid SRT timestamp regex")
    })
}

fn srt_time_to_vtt(hours: Option<&str>, minutes: &str, seconds: &str, ms: &str) -> String {
    let h: i64 = hours.and_then(|h| h.parse().ok()).unwrap_or(0);
    let m: i64 = minutes.parse().unwrap_or(0);
    let s: i64 = seconds.parse().unwrap_or(0);
    let mut ms_val: i64 = ms.parse().unwrap_or(0);
    match ms.len() {
        1 => ms_val *= 100,
        2 => ms_val *= 10,
        _ => {}
    }
    format!("{h:02}:{m:02}:{s:02}.{ms_val:03}")
}

/// `SubtitleFormatConverter.convertSRTToWebVTT` on already-decoded text.
pub fn convert_srt_to_vtt(content: &str) -> String {
    if content.trim().is_empty() {
        return "WEBVTT\n\nNOTE Empty file\n".to_string();
    }
    let mut out = String::from("WEBVTT\n\n");
    let normalized = content
        .replace('\u{feff}', "")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let re = srt_regex();
    let mut in_cue = false;
    let mut cue_text = String::new();
    for raw_line in normalized.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            if in_cue {
                out.push_str(cue_text.trim());
                out.push_str("\n\n");
                cue_text.clear();
                in_cue = false;
            }
            continue;
        }
        if let Some(caps) = re.captures(line) {
            if in_cue {
                out.push_str(cue_text.trim());
                out.push_str("\n\n");
                cue_text.clear();
            }
            let start = srt_time_to_vtt(
                caps.name("h1").map(|m| m.as_str()),
                caps.name("m1").map(|m| m.as_str()).unwrap_or("0"),
                caps.name("s1").map(|m| m.as_str()).unwrap_or("0"),
                caps.name("ms1").map(|m| m.as_str()).unwrap_or("0"),
            );
            let end = srt_time_to_vtt(
                caps.name("h2").map(|m| m.as_str()),
                caps.name("m2").map(|m| m.as_str()).unwrap_or("0"),
                caps.name("s2").map(|m| m.as_str()).unwrap_or("0"),
                caps.name("ms2").map(|m| m.as_str()).unwrap_or("0"),
            );
            out.push_str(&start);
            out.push_str(" --> ");
            out.push_str(&end);
            out.push('\n');
            in_cue = true;
        } else if in_cue {
            cue_text.push_str(&srt_formatting_to_vtt(line));
            cue_text.push('\n');
        }
    }
    if in_cue && !cue_text.is_empty() {
        out.push_str(cue_text.trim());
        out.push_str("\n\n");
    }
    if out.trim() == "WEBVTT" {
        out.push_str("NOTE No subtitle cues were found or parsed from the source file.\n");
        out.push_str(&format!("NOTE Content length: {}\n", content.len()));
        let preview: String = content.chars().take(100).collect();
        out.push_str(&format!(
            "NOTE Content preview: {}\n",
            preview.replace('\n', " [NL] ")
        ));
    }
    out
}

fn ass_time_to_vtt(ass_time: &str) -> String {
    let trimmed = ass_time.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 3 {
        return "00:00:00.000".to_string();
    }
    let (Ok(hours), Ok(minutes)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) else {
        return "00:00:00.000".to_string();
    };
    let sec_parts: Vec<&str> = parts[2].split('.').collect();
    let Ok(seconds) = sec_parts[0].parse::<i64>() else {
        return "00:00:00.000".to_string();
    };
    let mut ms: i64 = 0;
    if let Some(cs_str) = sec_parts.get(1) {
        match cs_str.len() {
            1 => ms = cs_str.parse::<i64>().unwrap_or(0) * 100,
            2 => ms = cs_str.parse::<i64>().unwrap_or(0) * 10,
            _ => {
                let three: String = cs_str.chars().take(3).collect();
                ms = three.parse::<i64>().unwrap_or(0);
            }
        }
    }
    format!("{hours:02}:{minutes:02}:{seconds:02}.{ms:03}")
}

fn clean_ass_text(text: &str) -> String {
    static BRACE_RE: OnceLock<Regex> = OnceLock::new();
    let brace = BRACE_RE.get_or_init(|| Regex::new(r"\{[^}]*\}").expect("valid ASS tag regex"));
    let stripped = brace.replace_all(text, "");
    stripped
        .replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn convert_ass_dialogue_to_vtt(line: &str) -> String {
    let Some(rest) = line.get(10..) else {
        return String::new();
    };
    let parts: Vec<&str> = rest.splitn(10, ',').collect();
    if parts.len() < 10 {
        return String::new();
    }
    let start = ass_time_to_vtt(parts[1]);
    let end = ass_time_to_vtt(parts[2]);
    let text = clean_ass_text(parts[9]);
    format!("{start} --> {end}\n{text}")
}

fn ass_to_css_color(ass_color: &str) -> String {
    if let Some(hex) = ass_color.strip_prefix("&H")
        && let Ok(color) = u64::from_str_radix(hex, 16)
    {
        let b = color & 0xFF;
        let g = (color >> 8) & 0xFF;
        let r = (color >> 16) & 0xFF;
        return format!("rgb({r}, {g}, {b})");
    }
    ass_color.to_string()
}

fn ass_style_property_to_css(prop: &str, value: &str) -> String {
    match prop.to_lowercase().as_str() {
        "primarycolour" => format!("  color: {};\n", ass_to_css_color(value)),
        "secondarycolour" => format!("  background-color: {};\n", ass_to_css_color(value)),
        "outlinecolour" => format!("  text-shadow: 2px 2px {};\n", ass_to_css_color(value)),
        "fontsize" => format!("  font-size: {value}px;\n"),
        "fontname" => format!("  font-family: '{value}';\n"),
        "bold" => {
            if value == "1" {
                "  font-weight: bold;\n".to_string()
            } else {
                String::new()
            }
        }
        "italic" => {
            if value == "1" {
                "  font-style: italic;\n".to_string()
            } else {
                String::new()
            }
        }
        "underline" => {
            if value == "1" {
                "  text-decoration: underline;\n".to_string()
            } else {
                String::new()
            }
        }
        _ => format!("  /* {prop}={value} */\n"),
    }
}

fn ass_style_to_vtt_css(line: &str) -> String {
    let body = line.get(7..).unwrap_or("");
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 2 {
        return String::new();
    }
    let mut css = format!("::cue({}) {{\n", parts[0]);
    for part in parts.iter().skip(1) {
        let kv: Vec<&str> = part.split('=').collect();
        if kv.len() == 2 {
            css.push_str(&ass_style_property_to_css(kv[0].trim(), kv[1].trim()));
        }
    }
    css.push_str("}\n");
    css
}

/// `SubtitleFormatConverter.convertASSToWebVTT` on already-decoded text.
pub fn convert_ass_to_vtt(content: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    let mut in_styles = false;
    let mut in_events = false;
    for raw_line in content.split('\n') {
        let line = raw_line.trim();
        if line.starts_with("[V4+ Styles]") {
            in_styles = true;
            in_events = false;
            out.push_str("STYLE\n");
        } else if line.starts_with("[Events]") {
            in_events = true;
            in_styles = false;
        } else if line.starts_with("Format:") {
            continue;
        } else if in_styles && line.starts_with("Style:") {
            out.push_str(&ass_style_to_vtt_css(line));
        } else if in_events && line.starts_with("Dialogue:") {
            let cue = convert_ass_dialogue_to_vtt(line);
            out.push_str(&cue);
            out.push_str("\n\n");
        }
    }
    out
}

/// `SubtitleFormatConverter.parseVttTimeToSeconds`.
pub fn parse_vtt_time_to_seconds(timestamp: &str) -> f64 {
    let parts: Vec<&str> = timestamp.trim().split(':').collect();
    match parts.len() {
        3 => {
            let h: f64 = parts[0].parse().unwrap_or(0.0);
            let m: f64 = parts[1].parse().unwrap_or(0.0);
            let s: f64 = parts[2].parse().unwrap_or(0.0);
            h * 3600.0 + m * 60.0 + s
        }
        2 => {
            let m: f64 = parts[0].parse().unwrap_or(0.0);
            let s: f64 = parts[1].parse().unwrap_or(0.0);
            m * 60.0 + s
        }
        _ => 0.0,
    }
}

/// `SubtitleFormatConverter.formatSecondsToVtt`.
pub fn format_seconds_to_vtt(seconds: f64) -> String {
    let seconds = (seconds + 0.0001).max(0.0);
    let h = (seconds / 3600.0) as i64;
    let m = ((seconds % 3600.0) / 60.0) as i64;
    let s = seconds % 60.0;
    format!("{h:02}:{m:02}:{s:06.3}").replace(',', ".")
}

/// `SubtitleFormatConverter.applyOffset` — shift all WebVTT cue timestamps.
pub fn apply_vtt_offset(vtt_content: &str, shift_seconds: f64) -> String {
    if shift_seconds == 0.0 {
        return vtt_content.to_string();
    }
    static BLANK_RE: OnceLock<Regex> = OnceLock::new();
    let blank = BLANK_RE.get_or_init(|| Regex::new(r"\n\n+").expect("valid blank-line regex"));
    let normalized = vtt_content.replace("\r\n", "\n").replace('\r', "\n");
    let mut result = String::new();
    let mut header_added = false;
    for raw_block in blank.split(&normalized) {
        let block = raw_block.trim();
        if block.is_empty() {
            continue;
        }
        if block.starts_with("WEBVTT")
            || block.starts_with("NOTE")
            || block.starts_with("STYLE")
            || block.starts_with("REGION")
        {
            result.push_str(block);
            result.push_str("\n\n");
            if block.starts_with("WEBVTT") {
                header_added = true;
            }
            continue;
        }
        let lines: Vec<&str> = block.split('\n').collect();
        let timestamp_idx = lines.iter().position(|l| l.contains(" --> "));
        if let Some(idx) = timestamp_idx {
            let parts: Vec<&str> = lines[idx].split(" --> ").collect();
            if parts.len() == 2 {
                let start = parse_vtt_time_to_seconds(parts[0]);
                let end = parse_vtt_time_to_seconds(parts[1]);
                let new_start = start + shift_seconds;
                let new_end = end + shift_seconds;
                if new_end <= 0.0 {
                    continue;
                }
                let new_start = new_start.max(0.0);
                let new_timestamp = format!(
                    "{} --> {}",
                    format_seconds_to_vtt(new_start),
                    format_seconds_to_vtt(new_end)
                );
                for (i, line) in lines.iter().enumerate() {
                    if i == idx {
                        result.push_str(&new_timestamp);
                    } else {
                        result.push_str(line);
                    }
                    result.push('\n');
                }
                result.push('\n');
            }
        } else {
            result.push_str(block);
            result.push_str("\n\n");
        }
    }
    if !header_added {
        return format!("WEBVTT\n\n{result}");
    }
    result
}

fn shift_ass_time(time_str: &str, shift_cs: i64) -> String {
    let parts: Vec<&str> = time_str.split(':').collect();
    if parts.len() != 3 {
        return time_str.to_string();
    }
    let (Ok(hours), Ok(minutes)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) else {
        return time_str.to_string();
    };
    let sec_parts: Vec<&str> = parts[2].split('.').collect();
    if sec_parts.len() != 2 {
        return time_str.to_string();
    }
    let (Ok(seconds), Ok(centiseconds)) =
        (sec_parts[0].parse::<i64>(), sec_parts[1].parse::<i64>())
    else {
        return time_str.to_string();
    };
    let mut total_cs = ((hours * 3600 + minutes * 60 + seconds) * 100) + centiseconds + shift_cs;
    if total_cs < 0 {
        total_cs = 0;
    }
    let new_hours = total_cs / 360000;
    let new_minutes = (total_cs % 360000) / 6000;
    let new_seconds = (total_cs % 6000) / 100;
    let new_cs = total_cs % 100;
    format!("{new_hours}:{new_minutes:02}:{new_seconds:02}.{new_cs:02}")
}

fn shift_ass_dialogue_line(line: &str, shift_cs: i64) -> String {
    let Some(colon_idx) = line.find(':') else {
        return line.to_string();
    };
    let prefix = &line[..=colon_idx];
    let rest = line[colon_idx + 1..].trim();
    let mut fields: Vec<&str> = rest.splitn(10, ',').collect();
    if fields.len() < 3 {
        return line.to_string();
    }
    let new_start = shift_ass_time(fields[1], shift_cs);
    let new_end = shift_ass_time(fields[2], shift_cs);
    fields[1] = &new_start;
    fields[2] = &new_end;
    format!("{prefix} {}", fields.join(","))
}

/// `SubtitleAPI.applyAssOffset` — shift all ASS/SSA Dialogue/Comment timestamps.
pub fn apply_ass_offset(ass_content: &str, shift_seconds: f64) -> String {
    if shift_seconds == 0.0 {
        return ass_content.to_string();
    }
    let shift_cs = (shift_seconds * 100.0).round() as i64;
    let mut result = String::new();
    for line in ass_content.split_terminator('\n') {
        if line.starts_with('[')
            || line.starts_with("Format:")
            || line.starts_with("Style:")
            || line.trim().is_empty()
        {
            result.push_str(line);
            result.push('\n');
        } else if line.starts_with("Dialogue:") || line.starts_with("Comment:") {
            result.push_str(&shift_ass_dialogue_line(line, shift_cs));
            result.push('\n');
        } else {
            result.push_str(line);
            result.push('\n');
        }
    }
    result
}

fn cp1252_char(byte: u8) -> char {
    match byte {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        other => other as char,
    }
}

/// `SubtitleFormatConverter.detectEncoding` + decode fallback.
pub fn decode_subtitle_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        return String::from_utf8_lossy(&bytes[3..]).to_string();
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let data = &bytes[2..];
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let data = &bytes[2..];
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|b| cp1252_char(*b)).collect(),
    }
}

/// `SubtitlePreferenceEngine` user preferences (normalized form).
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitlePrefs {
    pub preferred_language: Option<String>,
    pub enable_auto_selection: bool,
    pub prefer_forced_subtitles: bool,
    pub prefer_sdh_subtitles: bool,
    pub subtitle_style: String,
    pub subtitle_appearance: Option<String>,
}

impl Default for SubtitlePrefs {
    fn default() -> Self {
        Self {
            preferred_language: Some("eng".to_string()),
            enable_auto_selection: true,
            prefer_forced_subtitles: false,
            prefer_sdh_subtitles: false,
            subtitle_style: "default".to_string(),
            subtitle_appearance: None,
        }
    }
}

/// Minimal track view used by the preference engine.
#[derive(Debug, Clone, Default)]
pub struct TrackView<'a> {
    pub language_code: Option<&'a str>,
    pub format: Option<&'a str>,
    pub is_embedded: bool,
    pub is_forced: bool,
    pub is_sdh: bool,
    pub is_default: bool,
}

/// `SubtitlePreferenceEngine.calculateTrackScore`.
pub fn track_score(track: &TrackView<'_>, prefs: &SubtitlePrefs) -> i32 {
    let mut score = 0;
    if let (Some(pref_lang), Some(track_lang)) =
        (prefs.preferred_language.as_deref(), track.language_code)
        && pref_lang.eq_ignore_ascii_case(track_lang)
    {
        score += 100;
    }
    match track.format.map(str::to_lowercase).as_deref() {
        Some("vtt") => score += 10,
        Some("srt") => score += 5,
        _ => {}
    }
    if !track.is_embedded {
        score += 5;
    }
    if track.is_forced {
        if prefs.prefer_forced_subtitles {
            score += 20;
        } else {
            score -= 30;
        }
    }
    if track.is_sdh && prefs.prefer_sdh_subtitles {
        score += 15;
    }
    score
}

fn two_letter(code: &str) -> Option<&'static str> {
    match code.to_lowercase().as_str() {
        "eng" | "en" => Some("en"),
        "fre" | "fra" | "fr" => Some("fr"),
        "spa" | "esp" | "es" => Some("es"),
        "deu" | "ger" | "de" => Some("de"),
        "ita" | "it" => Some("it"),
        "por" | "pt" => Some("pt"),
        "rus" | "ru" => Some("ru"),
        "jpn" | "ja" => Some("ja"),
        "kor" | "ko" => Some("ko"),
        "chi" | "zho" | "zh" => Some("zh"),
        _ => None,
    }
}

/// `SubtitlePreferenceEngine.isCloseLanguageMatch`.
pub fn is_close_language_match(track_lang: &str, preferred_lang: &str) -> bool {
    if track_lang.len() == 2 && preferred_lang.len() == 2 {
        return track_lang.eq_ignore_ascii_case(preferred_lang);
    }
    match (two_letter(track_lang), two_letter(preferred_lang)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_to_vtt_basic() {
        let srt = "1\r\n00:00:01,500 --> 00:00:03,250\r\nHello <i>world</i>\r\nSecond line\r\n\r\n2\r\n00:01:02,000 --> 00:01:04,000\r\nBye\r\n";
        let vtt = convert_srt_to_vtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.500 --> 00:00:03.250\nHello <i>world</i>\nSecond line\n\n"));
        assert!(vtt.contains("00:01:02.000 --> 00:01:04.000\nBye\n\n"));
        assert!(convert_srt_to_vtt("   ").contains("NOTE Empty file"));
    }

    #[test]
    fn vtt_offset_shifts_and_drops() {
        let vtt =
            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nOne\n\n00:00:05.000 --> 00:00:07.000\nTwo\n";
        let shifted = apply_vtt_offset(vtt, -2.0);
        assert!(shifted.starts_with("WEBVTT\n\n"));
        // first cue ends at 1.0 > 0 → start clamps to 0
        assert!(shifted.contains("00:00:00.000 --> 00:00:01.000\nOne"));
        assert!(shifted.contains("00:00:03.000 --> 00:00:05.000\nTwo"));
        let dropped = apply_vtt_offset(vtt, -4.0);
        assert!(!dropped.contains("One"));
        assert!(dropped.contains("Two"));
        assert!(
            apply_vtt_offset("00:00:01.000 --> 00:00:02.000\nA\n", 0.5).starts_with("WEBVTT\n\n")
        );
    }

    #[test]
    fn ass_conversion_and_offset() {
        let ass = "[Script Info]\nTitle: x\n\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\b1}Hello\\Nworld\n";
        let vtt = convert_ass_to_vtt(ass);
        assert!(vtt.starts_with("WEBVTT\n\nSTYLE\n"));
        assert!(vtt.contains("00:00:01.000 --> 00:00:03.500\nHello\nworld"));
        let shifted = apply_ass_offset(ass, 2.0);
        assert!(shifted.contains("0:00:03.00,0:00:05.50"));
        let clamped = apply_ass_offset(ass, -5.0);
        assert!(clamped.contains("0:00:00.00,0:00:00.00"));
    }

    #[test]
    fn language_tags_and_preferences() {
        // Java scans tags from the end and treats `.forced` as a language tag
        // itself (LANGUAGE_PATTERN includes `forced`/`sdh`).
        let tags = extract_language_and_tags("Movie.2020.en.forced.srt");
        assert_eq!(tags.language_code.as_deref(), Some("forced"));
        assert_eq!(tags.language_name.as_deref(), Some("FORCED"));
        assert!(tags.forced);
        assert_eq!(tags.display_name, "FORCED (Forced)");
        let fr = extract_language_and_tags("Movie.2020.fr.srt");
        assert_eq!(fr.language_code.as_deref(), Some("fre"));
        assert_eq!(fr.language_name.as_deref(), Some("Français"));
        assert_eq!(fr.display_name, "Français");
        // `fra` is not in Java's EnhancedSubtitleMatcher map: code/name stay raw.
        let fra = extract_language_and_tags("Movie.2020.fra.srt");
        assert_eq!(fra.language_code.as_deref(), Some("fra"));
        assert_eq!(fra.language_name.as_deref(), Some("FRA"));
        let plain = extract_language_and_tags("Movie.2020.1080p.x264.srt");
        assert_eq!(plain.language_code, None);
        assert_eq!(plain.display_name, "Movie.2020.1080p.x264.srt");
        let prefs = SubtitlePrefs::default();
        let vtt_en = TrackView {
            language_code: Some("eng"),
            format: Some("vtt"),
            is_embedded: false,
            ..Default::default()
        };
        let embedded_srt_en = TrackView {
            language_code: Some("eng"),
            format: Some("srt"),
            is_embedded: true,
            ..Default::default()
        };
        assert!(track_score(&vtt_en, &prefs) > track_score(&embedded_srt_en, &prefs));
        let forced = TrackView {
            is_forced: true,
            ..embedded_srt_en.clone()
        };
        assert!(track_score(&forced, &prefs) < track_score(&embedded_srt_en, &prefs));
        assert!(is_close_language_match("eng", "en"));
        assert!(is_close_language_match("spa", "es"));
        assert!(!is_close_language_match("eng", "fr"));
    }

    #[test]
    fn decode_encodings() {
        assert_eq!(decode_subtitle_bytes(b"\xEF\xBB\xBFhello"), "hello");
        assert_eq!(decode_subtitle_bytes(&[0xFF, 0xFE, b'h', 0, b'i', 0]), "hi");
        assert_eq!(
            decode_subtitle_bytes(&[b'c', b'a', b'f', 0xE9]),
            "caf\u{e9}"
        );
        assert_eq!(
            decode_subtitle_bytes(&[0x93, b'x', 0x94]),
            "\u{201C}x\u{201D}"
        );
    }

    #[test]
    fn three_letter_mapping() {
        assert_eq!(map_to_three_letter_language("en"), "eng");
        assert_eq!(map_to_three_letter_language("es"), "spa");
        assert_eq!(map_to_three_letter_language("spl"), "spl");
        assert_eq!(map_to_three_letter_language("eng"), "eng");
        assert_eq!(map_to_three_letter_language(""), "all");
        assert_eq!(language_info("fr").unwrap().0, "fre");
    }

    #[test]
    fn ass_dialogue_with_multibyte_after_colon_is_safe() {
        let ass = "[Events]\nDialogue:é,0:00:01.00,0:00:02.00,x,x,0,0,0,,Text\n";
        let vtt = convert_ass_to_vtt(ass);
        assert!(vtt.starts_with("WEBVTT"));
    }
}
