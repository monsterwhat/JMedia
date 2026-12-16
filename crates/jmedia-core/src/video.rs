//! Pure video-library logic: filename/path naming (full `SmartNamingService` port in
//! `crate::smart_naming`) and metadata-driven season layout (`SeasonLayoutService`).

use std::collections::{BTreeMap, HashMap};

pub use crate::smart_naming::{
    MediaTechInfo, NamingResult, ProviderHint, RawNamingHints, SeasonLengthProvider,
    clean_season_name, clean_show_name, clean_title, detect_smart_names, is_bare_number_method,
    is_extras_file, is_sibling_inference_eligible, parse_provider_hint, resolve_absolute_number,
    strip_leading_bracket_tags, strip_provider_hint,
};

/// Detect media type and names from a file name and its library-relative path.
///
/// `relative_path` uses `/` or `\` separators and does not include the library root.
/// This is the scanner-facing entry point: it calls the full Java-compatible
/// `detect_smart_names` with no MediaFile technical metadata, no raw hints and no
/// season-length provider.
pub fn detect_names(filename: &str, relative_path: &str) -> NamingResult {
    detect_smart_names(
        None,
        filename,
        relative_path,
        &RawNamingHints::default(),
        None,
    )
}
// ---------------------------------------------------------------- season layout

/// Minimal episode descriptor used by the display-layout algorithm.
#[derive(Debug, Clone)]
pub struct SeasonEpisode {
    pub id: i64,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub content_type: Option<String>,
    pub season_suffix: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SeasonLayout {
    /// Display seasons in presentation order (specials, season 0, last).
    pub seasons: Vec<(i32, Vec<i64>)>,
    pub expected: BTreeMap<i32, i32>,
    pub display_episode_number: HashMap<i64, i32>,
    pub absolute_index: HashMap<i64, i32>,
    pub absolute_ranges: BTreeMap<i32, (i32, i32)>,
    pub metadata_folded: bool,
    pub regrouped: bool,
}

impl SeasonLayout {
    pub fn episodes_for(&self, season: i32) -> &[i64] {
        self.seasons
            .iter()
            .find(|(s, _)| *s == season)
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[])
    }

    fn set_season(&mut self, season: i32, ids: Vec<i64>) {
        if let Some(entry) = self.seasons.iter_mut().find(|(s, _)| *s == season) {
            entry.1 = ids;
        } else {
            self.seasons.push((season, ids));
        }
    }

    fn order_specials_last(&mut self) {
        if let Some(pos) = self.seasons.iter().position(|(s, _)| *s == 0) {
            let specials = self.seasons.remove(pos);
            self.seasons.push(specials);
        }
    }

    /// Port of `SeasonLayoutService.resolve`.
    pub fn resolve(all_episodes: &[SeasonEpisode], metadata: &BTreeMap<i32, i32>) -> Self {
        let mut layout = SeasonLayout::default();
        let mut normal: Vec<&SeasonEpisode> = Vec::new();
        let mut local: BTreeMap<i32, Vec<&SeasonEpisode>> = BTreeMap::new();
        for v in all_episodes {
            let Some(season) = v.season_number else {
                continue;
            };
            if let Some(ct) = v.content_type.as_deref()
                && !ct.eq_ignore_ascii_case("episode")
            {
                continue;
            }
            if v.season_suffix
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                continue;
            }
            normal.push(v);
            local.entry(season).or_default().push(v);
        }
        normal.sort_by_key(|v| (v.season_number.unwrap_or(0), v.episode_number.unwrap_or(0)));
        for list in local.values_mut() {
            list.sort_by_key(|v| v.episode_number.unwrap_or(0));
        }
        let metadata: BTreeMap<i32, i32> = metadata
            .iter()
            .filter(|(k, v)| **k > 0 && **v > 0)
            .map(|(k, v)| (*k, *v))
            .collect();

        let fits = !metadata.is_empty() && fits_folder_layout(&local, &metadata);
        let local_total = normal
            .iter()
            .filter(|v| v.season_number.unwrap_or(0) > 0)
            .count() as i64;
        let metadata_total: i64 = metadata.values().map(|v| *v as i64).sum();
        let local_season_count = local.keys().filter(|s| **s > 0).count() as i64;

        let mut absolute = 0;
        for v in &normal {
            if v.season_number.unwrap_or(0) > 0 {
                absolute += 1;
                layout.absolute_index.insert(v.id, absolute);
            }
        }

        if !fits && !metadata.is_empty() && local_total <= metadata_total {
            remap_by_metadata(
                &mut layout,
                &normal,
                &metadata,
                local.get(&0).map(|v| v.as_slice()).unwrap_or(&[]),
            );
            layout.regrouped = true;
        } else if !fits && !metadata.is_empty() && (metadata.len() as i64) < local_season_count {
            folded_folder_layout(&mut layout, &local, &metadata, metadata_total);
            layout.metadata_folded = true;
        } else {
            folder_layout(&mut layout, &local, &metadata);
        }
        layout
    }
}

fn fits_folder_layout(
    local: &BTreeMap<i32, Vec<&SeasonEpisode>>,
    metadata: &BTreeMap<i32, i32>,
) -> bool {
    for (season, eps) in local {
        if *season <= 0 {
            continue;
        }
        match metadata.get(season) {
            Some(expected) if eps.len() as i32 <= *expected => {}
            _ => return false,
        }
    }
    local.keys().any(|s| *s > 0)
}

fn folder_layout(
    layout: &mut SeasonLayout,
    local: &BTreeMap<i32, Vec<&SeasonEpisode>>,
    metadata: &BTreeMap<i32, i32>,
) {
    for (season, eps) in local {
        let ids: Vec<i64> = eps.iter().map(|v| v.id).collect();
        let expected = metadata.get(season).copied().unwrap_or(eps.len() as i32);
        layout.set_season(*season, ids);
        layout.expected.insert(*season, expected);
    }
    for (season, count) in metadata {
        if !layout.seasons.iter().any(|(s, _)| s == season) {
            layout.set_season(*season, Vec::new());
            layout.expected.insert(*season, *count);
        }
    }
    layout.order_specials_last();
}

fn folded_folder_layout(
    layout: &mut SeasonLayout,
    local: &BTreeMap<i32, Vec<&SeasonEpisode>>,
    metadata: &BTreeMap<i32, i32>,
    metadata_total: i64,
) {
    let order: Vec<i32> = local.keys().copied().filter(|s| *s > 0).collect();
    for (i, season) in order.iter().enumerate() {
        let group = &local[season];
        let ids: Vec<i64> = group.iter().map(|v| v.id).collect();
        layout.set_season(*season, ids);
        let first = group
            .first()
            .and_then(|v| layout.absolute_index.get(&v.id).copied());
        let start = first.unwrap_or(1);
        let next_start = if i + 1 < order.len() {
            let next = &local[&order[i + 1]];
            next.first()
                .and_then(|v| layout.absolute_index.get(&v.id).copied())
                .unwrap_or(start + group.len() as i32)
        } else {
            ((start + group.len() as i32) as i64).max(metadata_total + 1) as i32
        };
        let expected = (group.len() as i32).max(next_start - start);
        layout.expected.insert(*season, expected);
        layout
            .absolute_ranges
            .insert(*season, (start, next_start - 1));
    }
    if let Some(specials) = local.get(&0) {
        let ids: Vec<i64> = specials.iter().map(|v| v.id).collect();
        layout.expected.insert(0, ids.len() as i32);
        layout.set_season(0, ids);
    }
    for (season, count) in metadata {
        if !layout.seasons.iter().any(|(s, _)| s == season) {
            layout.set_season(*season, Vec::new());
            layout.expected.insert(*season, *count);
        }
    }
    layout.order_specials_last();
}

fn remap_by_metadata(
    layout: &mut SeasonLayout,
    ordered: &[&SeasonEpisode],
    metadata: &BTreeMap<i32, i32>,
    specials: &[&SeasonEpisode],
) {
    let mut index = 0usize;
    for (season, count) in metadata {
        let mut group = Vec::new();
        for i in 0..*count {
            if index >= ordered.len() {
                break;
            }
            let v = ordered[index];
            index += 1;
            group.push(v.id);
            layout.display_episode_number.insert(v.id, i + 1);
        }
        layout.set_season(*season, group);
        layout.expected.insert(*season, *count);
    }
    if !specials.is_empty() {
        let ids: Vec<i64> = specials.iter().map(|v| v.id).collect();
        layout.expected.insert(0, ids.len() as i32);
        layout.set_season(0, ids);
    }
    layout.order_specials_last();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sxxexx_and_season_folder() {
        let r = detect_names(
            "Show.Name.S02E05.1080p.WEB-DL.x264-GRP.mkv",
            "TV Shows/Show Name/Season 2/Show.Name.S02E05.1080p.WEB-DL.x264-GRP.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.season, Some(2));
        assert_eq!(r.episode, Some(5));
        assert_eq!(r.show_name.as_deref(), Some("Show Name"));
        assert!(r.title.is_none());
        assert_eq!(r.confidence, 1.0);
        assert_eq!(r.detection_method.as_deref(), Some("SxxExx"));
    }

    #[test]
    fn episode_title_and_xxy() {
        let r = detect_names(
            "The.Show.1x03.The.Pilot.mkv",
            "The Show/Season 1/The.Show.1x03.The.Pilot.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!((r.season, r.episode), (Some(1), Some(3)));
        assert_eq!(r.show_name.as_deref(), Some("The Show"));
        assert_eq!(r.title.as_deref(), Some("The Pilot"));
    }

    #[test]
    fn anime_numbering_and_specials() {
        let r = detect_names(
            "Show - 026 - Big Fight.mkv",
            "TV Shows/My Anime/Season 1/Show - 026 - Big Fight.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.episode, Some(26));
        assert_eq!(r.season, Some(1));
        assert_eq!(r.show_name.as_deref(), Some("My Anime"));
        assert_eq!(r.title.as_deref(), Some("Big Fight"));

        let sp = detect_names(
            "Show - 01 - Holiday.mkv",
            "My Anime/My Show/Specials/Show - 01 - Holiday.mkv",
        );
        assert_eq!(sp.season, Some(0));
        assert_eq!(sp.episode, Some(1));
        assert_eq!(sp.show_name.as_deref(), Some("My Show"));
        assert_eq!(sp.title.as_deref(), Some("Holiday"));
    }

    #[test]
    fn movie_title_year_and_release_tags() {
        let r = detect_names(
            "Blade.Runner.2049.(2017).1080p.BluRay.x264-GROUP.mkv",
            "Movies/Blade.Runner.2049.(2017).1080p.BluRay.x264-GROUP.mkv",
        );
        assert_eq!(r.media_type, "movie");
        assert_eq!(r.title.as_deref(), Some("Blade Runner"));
        assert_eq!(r.year, Some(2049));

        let m2 = detect_names(
            "Ocean's Eleven (2001).mkv",
            "Movies/Ocean's Eleven (2001).mkv",
        );
        assert_eq!(m2.media_type, "movie");
        assert_eq!(m2.year, Some(2001));
    }

    #[test]
    fn extras_and_ova() {
        let r = detect_names(
            "Show.S01E02.Featurette.mkv",
            "Shows/Show/Season 1/Extras/Show.S01E02.Featurette.mkv",
        );
        assert_eq!(r.content_type.as_deref(), Some("extra"));
        let ova = detect_names("Show OVA 02.mkv", "Shows/Show/Show OVA 02.mkv");
        assert_eq!(ova.content_type.as_deref(), Some("extra"));
        // Java SmartNamingService only sets seasonSuffix from FractionalSeason.
        assert_eq!(ova.season_suffix, None);
    }

    fn ep(id: i64, s: i32, e: i32) -> SeasonEpisode {
        SeasonEpisode {
            id,
            season_number: Some(s),
            episode_number: Some(e),
            content_type: Some("episode".into()),
            season_suffix: None,
        }
    }

    #[test]
    fn layout_folder_fits_metadata() {
        let eps = vec![ep(1, 1, 1), ep(2, 1, 2), ep(3, 2, 1), ep(4, 0, 1)];
        let mut meta = BTreeMap::new();
        meta.insert(1, 12);
        meta.insert(2, 10);
        meta.insert(3, 8);
        let layout = SeasonLayout::resolve(&eps, &meta);
        assert!(!layout.regrouped && !layout.metadata_folded);
        assert_eq!(layout.expected.get(&1), Some(&12));
        assert_eq!(layout.expected.get(&2), Some(&10));
        assert_eq!(layout.expected.get(&3), Some(&8));
        assert_eq!(layout.seasons.last().map(|(s, _)| *s), Some(0));
        assert_eq!(layout.episodes_for(1), &[1, 2]);
        assert_eq!(layout.episodes_for(3), &[] as &[i64]);
        assert_eq!(layout.episodes_for(0), &[4]);
    }

    #[test]
    fn layout_regroups_when_totals_match() {
        // Local folders: S1 has 2, S2 has 2; TMDb says S1=3, S2=1.
        let eps = vec![ep(1, 1, 1), ep(2, 1, 2), ep(3, 2, 1), ep(4, 2, 2)];
        let mut meta = BTreeMap::new();
        meta.insert(1, 3);
        meta.insert(2, 1);
        let layout = SeasonLayout::resolve(&eps, &meta);
        assert!(layout.regrouped);
        assert_eq!(layout.episodes_for(1), &[1, 2, 3]);
        assert_eq!(layout.episodes_for(2), &[4]);
        assert_eq!(layout.display_episode_number.get(&3), Some(&3));
        assert_eq!(layout.display_episode_number.get(&4), Some(&1));
    }

    #[test]
    fn layout_folded_metadata_keeps_folders() {
        // Local: 5 seasons of 2 episodes (10 total); TMDb folds them into one season of 6.
        let mut eps = Vec::new();
        let mut id = 1;
        for season in 1..=5 {
            for e in 1..=2 {
                eps.push(ep(id, season, e));
                id += 1;
            }
        }
        let mut meta = BTreeMap::new();
        meta.insert(1, 6);
        let layout = SeasonLayout::resolve(&eps, &meta);
        assert!(layout.metadata_folded);
        assert!(!layout.regrouped);
        assert_eq!(layout.episodes_for(1), &[1, 2]);
        assert_eq!(layout.episodes_for(5), &[9, 10]);
        assert_eq!(layout.expected.get(&1), Some(&2));
        assert_eq!(layout.absolute_ranges.get(&1), Some(&(1, 2)));
        assert_eq!(layout.absolute_ranges.get(&5), Some(&(9, 10)));
    }
}

// ---------------------------------------------------------------- streaming / subtitle helpers

/// Display names for common ISO 639-1/639-2 language codes.
pub fn language_name(code: &str) -> String {
    let lower = code.trim().to_lowercase();
    let name = match lower.as_str() {
        "en" | "eng" => "English",
        "es" | "spa" | "esp" => "Spanish",
        "fr" | "fre" | "fra" => "French",
        "de" | "ger" | "deu" => "German",
        "it" | "ita" => "Italian",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "pt" | "por" => "Portuguese",
        "ru" | "rus" => "Russian",
        "zh" | "chi" | "zho" | "cmn" => "Chinese",
        "ar" | "ara" => "Arabic",
        "hi" | "hin" => "Hindi",
        "nl" | "dut" | "nld" => "Dutch",
        "sv" | "swe" => "Swedish",
        "no" | "nor" | "nb" | "nob" => "Norwegian",
        "da" | "dan" => "Danish",
        "fi" | "fin" => "Finnish",
        "pl" | "pol" => "Polish",
        "tr" | "tur" => "Turkish",
        "he" | "heb" | "iw" => "Hebrew",
        "el" | "gre" | "ell" => "Greek",
        "cs" | "cze" | "ces" => "Czech",
        "hu" | "hun" => "Hungarian",
        "ro" | "rum" | "ron" => "Romanian",
        "uk" | "ukr" => "Ukrainian",
        "vi" | "vie" => "Vietnamese",
        "th" | "tha" => "Thai",
        "id" | "ind" => "Indonesian",
        "ms" | "may" | "msa" => "Malay",
        "bn" | "ben" => "Bengali",
        "ta" | "tam" => "Tamil",
        "te" | "tel" => "Telugu",
        "fa" | "per" | "fas" => "Persian",
        "ur" | "urd" => "Urdu",
        "sr" | "srp" => "Serbian",
        "hr" | "hrv" => "Croatian",
        "bg" | "bul" => "Bulgarian",
        "sk" | "slo" | "slk" => "Slovak",
        "sl" | "slv" => "Slovenian",
        "ca" | "cat" => "Catalan",
        "eu" | "baq" | "eus" => "Basque",
        "gl" | "glg" => "Galician",
        "tl" | "tgl" | "fil" => "Filipino",
        "et" | "est" => "Estonian",
        "lv" | "lav" => "Latvian",
        "lt" | "lit" => "Lithuanian",
        "is" | "ice" | "isl" => "Icelandic",
        _ => {
            if lower.is_empty() {
                return String::new();
            }
            return code.trim().to_uppercase();
        }
    };
    name.to_string()
}

/// Supported subtitle extensions for recursive sidecar discovery
/// (`EnhancedSubtitleMatcher.SUPPORTED_FORMATS`).
pub fn is_discoverable_subtitle_filename(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".srt")
        || lower.ends_with(".vtt")
        || lower.ends_with(".ass")
        || lower.ends_with(".ssa")
}

/// `EnhancedSubtitleMatcher.getFileExtension`.
pub fn subtitle_file_extension(filename: &str) -> String {
    match filename.rfind('.') {
        Some(idx) if idx > 0 && idx < filename.len() - 1 => filename[idx + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// `EnhancedSubtitleMatcher.isSubtitleForVideo(String, String)`: filename
/// match with delimiters `.`, `_`, `-`, ` ` or containing the video basename
/// followed by one of those delimiters.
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

/// `EnhancedSubtitleMatcher.isSubtitleForVideo(Path, Path, String)`: filename
/// match, any video-named subfolder component, or AI-generated naming.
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

/// Parsed subtitle sidecar file (`EnhancedSubtitleMatcher.createTrackFromFile`
/// minus the `Video` relationship).
#[derive(Debug, Clone, PartialEq)]
pub struct SidecarSubtitle {
    pub language_code: Option<String>,
    pub language_name: Option<String>,
    pub display_name: String,
    pub forced: bool,
    pub sdh: bool,
    pub is_ai_generated: bool,
    pub format: String,
}

/// Build a sidecar subtitle track from a file already matched to the video.
pub fn sidecar_subtitle_metadata(
    video_basename: &str,
    other_filename: &str,
) -> Option<SidecarSubtitle> {
    if !is_discoverable_subtitle_filename(other_filename) {
        return None;
    }
    let tags = crate::subtitle::extract_language_and_tags(other_filename);
    Some(SidecarSubtitle {
        language_code: tags.language_code,
        language_name: tags.language_name,
        display_name: tags.display_name,
        forced: tags.forced,
        sdh: tags.sdh,
        is_ai_generated: is_ai_generated_subtitle_name(other_filename, video_basename),
        format: subtitle_file_extension(other_filename),
    })
}

/// Match `other_filename` as a subtitle sidecar for a video whose file stem is
/// `video_basename` (e.g. `Movie.2020` matches `Movie.2020.en.forced.srt`).
pub fn parse_subtitle_sidecar(
    video_basename: &str,
    other_filename: &str,
) -> Option<SidecarSubtitle> {
    if !is_discoverable_subtitle_filename(other_filename)
        || !subtitle_name_matches_video(other_filename, video_basename)
    {
        return None;
    }
    sidecar_subtitle_metadata(video_basename, other_filename)
}

/// Browser direct-play container rule (`VideoStreamResource.isDirectPlayableContainer`).
pub fn is_direct_playable_container(filename: &str) -> bool {
    let lower = filename.to_lowercase();
    lower.ends_with(".mp4") || lower.ends_with(".m4v") || lower.ends_with(".mov")
}

/// MIME type for the progressive stream endpoint (always `video/mp4` for ISO BMFF).
pub fn stream_mime_type(filename: &str) -> &'static str {
    let lower = filename.to_lowercase();
    if lower.ends_with(".mp4") || lower.ends_with(".m4v") || lower.ends_with(".mov") {
        "video/mp4"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else {
        "video/mp4"
    }
}

/// MIME type used by the download endpoint (`VideoStreamResource.getMimeType`).
pub fn download_mime_type(filename: &str) -> &'static str {
    let lower = filename.to_lowercase();
    if lower.ends_with(".mp4") {
        "video/mp4"
    } else if lower.ends_with(".mkv") {
        "video/x-matroska"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".mov") {
        "video/quicktime"
    } else if lower.ends_with(".avi") {
        "video/x-msvideo"
    } else if lower.ends_with(".wmv") {
        "video/x-ms-wmv"
    } else if lower.ends_with(".flv") {
        "video/x-flv"
    } else if lower.ends_with(".m4v") {
        "video/x-m4v"
    } else if lower.ends_with(".ts") {
        "video/mp2t"
    } else {
        "video/mp4"
    }
}

/// True when an ISO BMFF (`mp4`/`mov`/`m4v`) prefix has the `moov` atom before `mdat`
/// (fast-start / web-optimized). `prefix` is the first bytes of the file.
pub fn has_fast_start(prefix: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + 8 <= prefix.len() {
        let size32 = u32::from_be_bytes([
            prefix[pos],
            prefix[pos + 1],
            prefix[pos + 2],
            prefix[pos + 3],
        ]) as u64;
        let atom_type = &prefix[pos + 4..pos + 8];
        let mut header = 8u64;
        let size = if size32 == 1 {
            if pos + 16 > prefix.len() {
                return false;
            }
            let big = u64::from_be_bytes(prefix[pos + 8..pos + 16].try_into().unwrap_or([0; 8]));
            header = 16;
            big
        } else if size32 == 0 {
            if atom_type == b"moov" {
                return true;
            }
            return false;
        } else {
            size32
        };
        if atom_type == b"moov" {
            return true;
        }
        if atom_type == b"mdat" {
            return false;
        }
        if size < header {
            return false;
        }
        pos = match pos.checked_add(size as usize) {
            Some(p) => p,
            None => return false,
        };
    }
    false
}

/// Convert SubRip (SRT) text to WebVTT (header, `,` → `.` in timestamp lines).
pub fn srt_to_vtt(srt: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for line in srt.replace("\r\n", "\n").replace('\r', "\n").lines() {
        if line.contains("-->") {
            out.push_str(&line.replace(',', "."));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn sidecar_matching() {
        let plain =
            parse_subtitle_sidecar("Breaking.Bad.S01E01.Pilot", "Breaking.Bad.S01E01.Pilot.srt")
                .unwrap();
        assert_eq!(plain.format, "srt");
        // Java scans filename parts from the end: `Bad` matches the 2-3 letter
        // language pattern and becomes the language code/name.
        assert_eq!(plain.language_code.as_deref(), Some("bad"));
        assert_eq!(plain.language_name.as_deref(), Some("BAD"));
        assert_eq!(plain.display_name, "BAD");
        // Any filename starting with `<basename>.` is flagged AI-generated by
        // Java (including ordinary `<basename>.<lang>.srt` sidecars).
        assert!(plain.is_ai_generated);
        let en = parse_subtitle_sidecar("Movie.2020", "Movie.2020.en.sdh.srt").unwrap();
        // `.sdh` is scanned first and treated as the language tag (Java quirk).
        assert_eq!(en.language_code.as_deref(), Some("sdh"));
        assert_eq!(en.language_name.as_deref(), Some("SDH"));
        assert!(en.sdh);
        assert_eq!(en.display_name, "SDH (SDH)");
        let es_sdh = parse_subtitle_sidecar("Movie.2020", "Movie.2020.es.sdh.srt").unwrap();
        // `.sdh` is scanned before `.es` and wins as the language tag too.
        assert_eq!(es_sdh.language_code.as_deref(), Some("sdh"));
        assert_eq!(es_sdh.display_name, "SDH (SDH)");
        let es = parse_subtitle_sidecar("Movie.2020", "Movie.2020.es.srt").unwrap();
        assert_eq!(es.language_code.as_deref(), Some("spa"));
        assert_eq!(es.language_name.as_deref(), Some("Español"));
        let es_forced = parse_subtitle_sidecar("Movie.2020", "Movie.2020.es.forced.srt").unwrap();
        assert_eq!(es_forced.language_code.as_deref(), Some("forced"));
        assert!(es_forced.forced);
        let fra = parse_subtitle_sidecar("Movie.2020", "Movie.2020.fra.forced.vtt").unwrap();
        // `fra` is not in Java's map and `.forced` wins the language scan.
        assert_eq!(fra.language_code.as_deref(), Some("forced"));
        assert_eq!(fra.language_name.as_deref(), Some("FORCED"));
        assert!(fra.forced);
        assert_eq!(fra.format, "vtt");
        let translated = parse_subtitle_sidecar("Movie.2020", "Movie.2020.en.fr.srt").unwrap();
        assert_eq!(translated.language_code.as_deref(), Some("fre"));
        assert_eq!(translated.language_name.as_deref(), Some("Français"));
        assert!(parse_subtitle_sidecar("Movie.2020", "Movie.2020.otherfilm.mkv").is_none());
        assert!(parse_subtitle_sidecar("Movie.2020", "Movie.2020.bogus.srt").is_some());
        assert!(parse_subtitle_sidecar("Movie.2020", "Different.srt").is_none());
        // Subfolder matching uses each relative folder component.
        assert!(subtitle_file_matches_video(
            "English.srt",
            &["Movie.2020".to_string(), "Subs".to_string()],
            "Movie.2020"
        ));
        assert!(subtitle_file_matches_video(
            "Movie.2020.parakeet.en.srt",
            &[],
            "Movie.2020"
        ));
    }

    #[test]
    fn fast_start_detection() {
        fn atom(typ: &[u8; 4], payload_len: usize) -> Vec<u8> {
            let size = (8 + payload_len) as u32;
            let mut v = size.to_be_bytes().to_vec();
            v.extend_from_slice(typ);
            v.extend(std::iter::repeat_n(0u8, payload_len));
            v
        }
        // ftyp + moov + mdat => fast start
        let mut good = atom(b"ftyp", 8);
        good.extend(atom(b"moov", 16));
        good.extend(atom(b"mdat", 32));
        assert!(has_fast_start(&good));
        // ftyp + mdat before moov => not fast start
        let mut bad = atom(b"ftyp", 8);
        bad.extend(atom(b"mdat", 32));
        bad.extend(atom(b"moov", 16));
        assert!(!has_fast_start(&bad));
        // unknown leading atoms are skipped
        let mut odd = atom(b"free", 4);
        odd.extend(atom(b"moov", 8));
        assert!(has_fast_start(&odd));
    }
    #[test]
    fn srt_to_vtt_conversion() {
        let srt = "1\r\n00:00:01,000 --> 00:00:03,500\r\nHello world\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,000\r\nSecond line\r\n";
        let vtt = srt_to_vtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.000 --> 00:00:03.500"));
        assert!(vtt.contains("Hello world"));
        assert!(!vtt.contains(','));
    }

    #[test]
    fn container_rules() {
        assert!(is_direct_playable_container("Movie.MP4"));
        assert!(is_direct_playable_container("clip.m4v"));
        assert!(!is_direct_playable_container("show.mkv"));
        assert_eq!(stream_mime_type("x.m4v"), "video/mp4");
        assert_eq!(download_mime_type("x.MKV"), "video/x-matroska");
    }
}
