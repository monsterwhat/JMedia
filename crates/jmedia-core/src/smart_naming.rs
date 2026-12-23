//! Full port of Java `Services/SmartNamingService.java` (JMedia v1.53.6).
//!
//! Pure filename + library-relative-path naming logic: episode/movie detection,
//! path/folder analysis, season extraction, title/show cleaning, provider hints,
//! extras/bonus content, confidence scoring, reasoning and detection method.
//! No file system, process or network access.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid smart-naming regex"))
}

macro_rules! regexes {
    ($($name:ident = $pat:expr;)*) => {
        $(
            fn $name() -> &'static Regex {
                static CELL: OnceLock<Regex> = OnceLock::new();
                re(&CELL, $pat)
            }
        )*
    };
}

const RELEASE_TERMS: &str = r"720p|1080p|2160p|4k|480p|360p|576p|bluray|bdrip|brrip|brip|dvdrip|hdrip|cam|camrip|hdcam|hdcamrip|web-dl|webrip|re-?webrip|hdtv|tvrip|pdtv|telesync|remux|screener|scr|dvdscr|workprint|ppv|yts|yify|imax|hybrid|hdr|hdr10\+|hdr10plus|dolbyvision|dv|theatrical|remastered|restored|extended|collector|ultimate|repack|rerip|internal|x264|x265|xvid|divx|vp9|av1|hevc|aac|aac2[\s\.]0|aac5[\s\.]1|flac|opus|lpcm|ac3|ac35[\s\.]1|eac3|dtshd[\s\.]ma|dts-hd-ma|dts[\s-]?hd|dtsx|dts-x|dts|dts5[\s\.]1|truehd|atmos|ddp|ddp5[\s\.]1|dd5[\s\.]1|dd2[\s\.]0|5\.1|7\.1|\d+ch|stereo|mono|yts\.mx|yts\.am|dual[\s-]?audio|multi[\s-]?audio|tri[\s-]?audio|multi[\s-]?subs?|10bits?|latino|dubbed|subbed|readnfo|uncensored|colorized|stv|rarbg|ettv|shaanig|nitro|fgt|ozlem|juggs|axxo|klaxxon|vostfr|amzn|hmax|galaxytv|galaxyrg|tgx|rzerox|mazar|pahe\.in|800mb|proper|uncut|unrated|directors?.cut|nf|galaxyty|complete|eztv|eztv\.re|ext\.to|kontrast|elite|hodl|galaxyty|galaxy-tv|galaxy_tv|re-?enc|h264|h265|avc1|avc|mp4a|hevc|rapta|psa|splice|flux|silence|rmteam";

fn release_clean() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(&format!(r"(?i)\b({RELEASE_TERMS})($|[\s\._-])")).expect("valid release regex")
    })
}

fn metadata_brackets() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)(\[[^\]]*?({RELEASE_TERMS}|arco|saga|season|temporada)[^\]]*?\]|\([^\)]*?({RELEASE_TERMS}|arco|saga|season|temporada)[^\)]*?\))"
        ))
        .expect("valid metadata brackets regex")
    })
}

regexes! {
    // Episode detection patterns (same order as Java detectEpisodeInfo)
    episode_sxxexx = r"(?i)(.*?)[\s\._-]*[sS](\d{1,2})[\s\._-]*[eE](\d{1,3})(.*)";
    episode_sxxexx_prefix = r"(?i)(.*?)[sS](\d{1,2})[\s\._-]*[eE](\d{1,3})";
    episode_xxy = r"(?i)(.*?)(\b[0-3]?\d)[x×]([0-1]?\d{1,2}\b)(.*)";
    episode_only = r"(?i)(.*?)[eE]pisode[\s\._-]*(\d{1,3})(.*)";
    episode_simple = r"(?i)(.*?)[\s\._-]+(\d{1,3})(v\d+)?(.*)\.[^.]+$";
    episode_e_only = r"(?i)(.*?)[\s\._\[\(-]+[eE](\d{1,3})(.*)";
    episode_sp = r"(?i)(.*?)[\s\._-]*[sS][pP](\d{1,3})(.*)";
    episode_bare_number = r"(?i)^(\d{1,4})\.[^.]+$";
    episode_dash = r"(?i)^(\d{1,4})\s*[-–—]\s*(.+)$";
    episode_show_number_dash = r"(?i)^([a-z]{2,}.*?)\s+(\d{1,4})\s*[-–—]\s*(.+)$";
    episode_temporada_cap = r"(?i)(.*?)[\s\._-]*(?:temporada|temp)[\s\._-]*(\d{1,2})[\s\._-]*(?:cap[íi]tulo|cap|episodio|ep|e)[\s\._\-]*(\d{1,3})(.*)";
    episode_season_cap_dash = r"(?i)^([a-z]{2,}.*?)\s+(\d{1,2})\s*[-–—]\s*Cap[\s\._-]*(\d{1,3})(.*)";
    episode_cap_only = r"(?i)(.*?)[\s\._\[\(-]+(?:cap[íi]tulo|cap|episodio)[\s\._-]*(\d{1,3})(.*)";
    episode_one_pace = r"(?i)(?:\[[^\]]*\])?\[(\d{1,3})\]\s+(.+?)\s+(\d{1,3})\.[a-z0-9]+$";
    episode_dash_trailing = r"(?i)^.+?\s+-\s+(\d{1,3})\b(.*)$";

    // Season/folder patterns
    season_name_pattern = r"(?i)^s\d{1,3}$";
    season_embedded_pattern = r"(?i).*\.s\d{1,3}.*";
    season_word_pattern = r"(?i)(season|libro|temporada|book|volume|chapter|episode|arco|saga|tome|series)[s]?[-_. ]?\d{1,3}.*";
    specials_pattern = r"(?i)(specials?)";
    extras_folder_pattern = r"(?i)(extras?|xtras?|behind the scenes|deleted scenes|outtakes|bloopers|interviews|bonus|featurette|shorts|pilot|sneak peek)";
    extras_keyword_pattern = r"(?i)[\s\._\[\]\(\)\-]+(?:pv|trailer|teaser|preview|promo|menu|textless|creditless|ncop|nced|music video|mv|lookback|recap|encyclopedia|bonus|making of|behind the scenes|deleted scenes|outtakes|bloopers|interview|digest|tv spot|cm|special preview)(?:[\s\._\[\]\(\)\-]+|\d+|$)";
    bonus_content_base = r"(?i)\b(?:ova|oad|oav)";
    provider_id_token = r"(?i)[\{\[]\s*(tmdb|imdb|tvdb)\s*(?:id)?\s*[-_\s]?\s*(tt\d{5,}|\d{1,10})\s*[\}\]]";
    www_folder_pattern = r"(?i)^www\..+\..+$";
    series_folder_pattern = r"(?i)series\s*(\d+).*";
    temporada_short_pattern = r"(?i)^t(\d{1,3})$";
    season_combined_pattern = r"(?i)(?:season|temporada|libro|book|volume|chapter|arco|saga|tome)[s]?[-_. ]?(\d+).*?[sS](\d{2,})";
    season_sxx_only_pattern = r"(?i).*?[\s\._-][sS](\d{1,3})[\s\._-].*";
    season_number_dash_pattern = r"(?i)^\d{1,3}\s*[-–—]\s*(.+)$";
    season_bare_s_pattern = r"(?i)^s\d{1,3}$";
    season_movie_pattern = r"(?i)s\d{1,3}m\d{2}";
    season_text_n_text = r"(?i)[a-z]{2,}.*?\s+(\d{1,3})\s+[a-z\-–—].*";
    season_bracket_range = r"(?i)^\[(\d{1,3})-\d{1,3}\]\s+[a-z].*";
    content_type_sxxmxx = r"(?i)S(\d{1,3})M(\d{2})";
    content_type_sxxxn = r"(?i)S(\d{1,3})X(\d{1,2})";
    content_type_sxxxep = r"(?i)S(\d{1,3})X(\d{1,3})";
    season_fractional = r"(?i)Season\s+(\d+)\.(\d+)";

    // TV show cleanup patterns for titles
    tv_show_pattern_1 = r"(?i)season.*\d+.*episode.*\d+";
    tv_show_pattern_2 = r"(?i)s\d+.*e\d+";
    tv_show_pattern_3 = r"(?i)\d+x\d+";
    tv_show_pattern_4 = r"(?i)episode.*\d+";
    tv_show_pattern_5 = r"(?i)\bpart\s*\d+\b";

    // Misc cleanup patterns
    leading_brackets_pattern = r"(?i)^[\[\(].*?[\]\)]\s*";
    trailing_brackets_pattern = r"(?i)\s*[\[\(].*?[\]\)]$";
    leading_sequence_pattern = r"^(?:\d+[\s\.\-_]*)+";
    year_paren_pattern = r"\((19|20)\d{2}[-)]\)";
    year_standalone_pattern = r"\b(19|20)\d{2}\b";
    season_split_a = r"(?i)\s+(?:season|temporada|temp|arco|saga|libro|book|volume|vol|tome)\s*\d+";
    season_split_b = r"(?i)\s+S\d{2,}";
    season_split_c = r"(?i)\.s\d{2,}";
    season_split_d = r"(?i)\s+series\s*\d+";
    season_split_e = r"(?i)\s+t\d{1,3}";
    season_range_pattern = r"(?i)\s+s\d{1,2}\s*-\s*s\d{1,2}|\s*\[\d+-\d+\]|\s*\d+-\d+";
    complete_split_pattern = r"(?i)\s+complete|\.complete";
    specials_split_pattern = r"(?i)\s+specials?|\.specials?";
    plus_media_pattern = r"(?i)\s*\+\s*(movies?|spinoffs?|extras?|specials?|season).*";
    t_split_pattern = r"(?i)\s+t\d{1,3}";
    book_split_pattern = r"(?i)\s+(temporada|temp|libro|book|volume|chapter|vol|tome|arco|saga)[s]?\s*\d+";
    lower_s_split_pattern = r"(?i)\s+s\d{1,3}$";
    complex_s_split_pattern = r"(?i)[\.\-_ ]s\d{2}[\.\-_ ]";
    quality_paren_pattern = r"(?i)\s*\(\d{3,4}p[\s-]*[a-z]*\)\s*$";
    single_digit_paren_pattern = r"(?i)\s*\(\dp[\s-]*[a-z]*\)\s*$";
    season_episode_remove_pattern = r"(?i)\b(season|series|episode|e|part|temporada|cap[íi]tulo|episodio|tome|volume|vol|libro|book|chapter|arco|saga)[s]?\s*[\d\-]+";
    standalone_sxx_pattern = r"(?i)\bS\d{1,2}\b";
    temporada_t_pattern = r"(?i)\bt\d{1,3}\b";
    cleanup_chars_pattern = r"[._\-\[\]\(\)]+";
    whitespace_pattern = r"\s+";
    file_extension_pattern = r"(?i)\.(mkv|mp4|avi|mov|wmv|flv|webm|m4v|mpg|mpeg)$";
    strip_extension_pattern = r"\.[^.]+$";
    file_folder_pattern = r"(?i).*\.(mkv|mp4|avi|mov|wmv|flv|webm|m4v|mpg|mpeg)$";
    season_name_simple_pattern = r"^s\d+$";
    season_num_simple_pattern = r"^season\s*\d+$";
    season_t_simple_pattern = r"^t\d+$";
    season_digits_only_pattern = r"^\d+$";
    reserved_show_pattern = r"(?i)^(mkv|mp4|avi|show|series|season|arco|saga|temporada|temp)$";
    media_type_movie_word_pattern = r"(?i)^(movies?|films?)(\s|$)";
    quality_folder_pattern = r"^(1080p|720p|2160p|4k|bluray|web-dl|webrip|hdtv|dvdrip|x264|x265|hevc|remux|hdr|dolbyvision|web)?$";
    year_only_pattern = r"^\d{4}$";
    quality_hint_pattern = r"(?i)^[\s\._-]*(720p|1080p|2160p|4k|nf|webrip|x264|x265|hevc|galaxytg|galaxyty|hdtv|bluray).*";
    season_clean_paren = r"(?i)\s*\(\d{3,4}p.*\)\s*$";
    season_clean_bracket = r"(?i)\s*\[\d{3,4}p.*\]\s*$";
    imdb_id_pattern = r"(?i)tt\d{5,}";

    // extractSeasonFromFolder helpers
    word_season_pattern = r"(?i)(season|libro|temporada|book|volume|chapter|episode|arco|saga|tome|series)[s]?[-_. ]?(\d{1,3})";
    sxx_folder_pattern = r"(?i)^s(\d{1,3})$";
    embedded_dot_s = r"(?i)\.s(\d{1,3})\.";
    numeric_folder_pattern = r"^\d{1,3}$";
    anime_x_folder_pattern = r"(?i)(\d+)[xX]\d+";
    complex_s_folder_pattern = r"(?i)[\.\-_ ]s(\d{2})[\.\-_ ]";
    year_season_folder_pattern = r".*s\d{1,3}.*season\s*(\d+).*";
    season_inner_pattern = r"(?i)season\s*(\d+)";
    num_dash_folder_pattern = r"(?i)^(\d{1,3})\s*[-–—]";
    movie_season_folder_pattern = r"(?i)s(\d{1,3})m\d{2}";
    s_prefix_folder_pattern = r"(?i)^s(\d{1,3})[\s\._-]";
    standalone_s_folder_pattern = r"(?i)[\s\-_]s(\d{1,3})(?:[\s\-_]|$)";
}

fn full_captures<'t>(regex: &Regex, text: &'t str) -> Option<regex::Captures<'t>> {
    let caps = regex.captures(text)?;
    let whole = caps.get(0)?;
    if whole.start() == 0 && whole.end() == text.len() {
        Some(caps)
    } else {
        None
    }
}

fn full_match(regex: &Regex, text: &str) -> bool {
    regex
        .find(text)
        .is_some_and(|m| m.start() == 0 && m.end() == text.len())
}

fn cap_str<'t>(caps: &regex::Captures<'t>, index: usize) -> &'t str {
    caps.get(index).map(|m| m.as_str()).unwrap_or("")
}

fn parse_i32(text: &str) -> Option<i32> {
    text.parse::<i32>().ok()
}

fn strip_extension(filename: &str) -> String {
    strip_extension_pattern().replace(filename, "").into_owned()
}

fn java_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn single_upper(c: char) -> char {
    c.to_uppercase().next().unwrap_or(c)
}

fn single_lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn to_title_case(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut result = String::with_capacity(input.len());
    let mut capitalize_next = true;
    for c in input.chars() {
        if c.is_whitespace() {
            capitalize_next = true;
            result.push(c);
        } else if capitalize_next {
            result.push(single_upper(c));
            capitalize_next = false;
        } else {
            result.push(single_lower(c));
        }
    }
    result
}

fn java_is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r')
}

fn next_char(text: &str, byte_end: usize) -> Option<char> {
    text.get(byte_end..).and_then(|rest| rest.chars().next())
}

/// Returns the first match of Java's `SEASON_SPLIT_PATTERN`, handling the two
/// lookahead alternatives without requiring lookaround in the regex crate.
fn consider_split_candidate<'a>(
    best: &mut Option<(usize, usize, usize)>,
    candidate: Option<regex::Match<'a>>,
    alt: usize,
) {
    if let Some(m) = candidate {
        let item = (m.start(), m.end(), alt);
        let better = match *best {
            None => true,
            Some((bs, _, ba)) => m.start() < bs || (m.start() == bs && alt < ba),
        };
        if better {
            *best = Some(item);
        }
    }
}

fn find_season_split(text: &str) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None; // (start, end, alt_index)
    consider_split_candidate(&mut best, season_split_a().find(text), 0);
    consider_split_candidate(&mut best, season_split_b().find(text), 1);
    let dot_match = season_split_c().find_iter(text).find(|m| {
        matches!(
            next_char(text, m.end()),
            None | Some(' ')
                | Some('\t')
                | Some('\n')
                | Some('\x0B')
                | Some('\x0C')
                | Some('\r')
                | Some('.')
        )
    });
    consider_split_candidate(&mut best, dot_match, 2);
    consider_split_candidate(&mut best, season_split_d().find(text), 3);
    let t_match = season_split_e()
        .find_iter(text)
        .find(|m| match next_char(text, m.end()) {
            None => true,
            Some(')') => true,
            Some(c) if java_is_space(c) => true,
            _ => false,
        });
    consider_split_candidate(&mut best, t_match, 4);
    best.map(|(s, e, _)| (s, e))
}

fn find_lookahead_t(text: &str) -> Option<regex::Match<'_>> {
    t_split_pattern()
        .find_iter(text)
        .find(|m| match next_char(text, m.end()) {
            None => true,
            Some(')') => true,
            Some(c) if java_is_space(c) => true,
            _ => false,
        })
}

fn has_bonus_content(filename: &str) -> bool {
    for m in bonus_content_base().find_iter(filename) {
        let follows_letter = next_char(filename, m.end()).is_some_and(|c| c.is_ascii_alphabetic());
        if !follows_letter {
            return true;
        }
    }
    false
}

fn full_path_names(relative_path: &str) -> Vec<String> {
    relative_path
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn split_path_segments(relative_path: &str) -> Vec<String> {
    let replaced = relative_path.replace('\\', "/");
    let mut parts: Vec<String> = replaced.split('/').map(|s| s.to_string()).collect();
    while parts.len() > 1 && parts.last().is_some_and(|s| s.is_empty()) {
        parts.pop();
    }
    parts
}

// ---------------------------------------------------------------- provider hints

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderHint {
    pub tmdb_id: Option<i32>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<i32>,
}

impl ProviderHint {
    pub fn is_empty(&self) -> bool {
        self.tmdb_id.is_none() && self.imdb_id.is_none() && self.tvdb_id.is_none()
    }
}

/// Port of `SmartNamingService.parseProviderHint`.
pub fn parse_provider_hint(raw: &str) -> Option<ProviderHint> {
    if raw.trim().is_empty() {
        return None;
    }
    let mut tmdb: Option<i32> = None;
    let mut tvdb: Option<i32> = None;
    let mut imdb: Option<String> = None;
    let mut found = false;
    for caps in provider_id_token().captures_iter(raw) {
        let kind = cap_str(&caps, 1).to_lowercase();
        let value = cap_str(&caps, 2);
        match kind.as_str() {
            "tmdb" => {
                if let Ok(parsed) = value.parse::<i32>() {
                    tmdb = Some(parsed);
                    found = true;
                }
            }
            "tvdb" => {
                if let Ok(parsed) = value.parse::<i32>() {
                    tvdb = Some(parsed);
                    found = true;
                }
            }
            _ => {
                if !full_match(imdb_id_pattern(), value) {
                    continue;
                }
                imdb = Some(value.to_lowercase());
                found = true;
            }
        }
    }
    if found {
        Some(ProviderHint {
            tmdb_id: tmdb,
            imdb_id: imdb,
            tvdb_id: tvdb,
        })
    } else {
        None
    }
}

/// Port of `SmartNamingService.stripProviderHint`.
pub fn strip_provider_hint(raw: &str) -> String {
    let replaced = provider_id_token().replace_all(raw, " ");
    whitespace_pattern()
        .replace_all(&replaced, " ")
        .trim()
        .to_string()
}

/// Port of `SmartNamingService.stripLeadingBracketTags`.
pub fn strip_leading_bracket_tags(raw: &str) -> String {
    let mut cleaned = raw.to_string();
    loop {
        let rest = leading_brackets_pattern().find(&cleaned).and_then(|m| {
            if m.end() == 0 {
                None
            } else {
                Some(cleaned[m.end()..].to_string())
            }
        });
        match rest {
            Some(next) => cleaned = next,
            None => break,
        }
    }
    cleaned.trim().to_string()
}

fn cut_prefix_if_long(cleaned: &str, start: usize) -> Option<String> {
    let prefix = &cleaned[..start];
    if java_len(prefix.trim()) > 1 {
        Some(prefix.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------- cleaning

/// Port of `SmartNamingService.cleanShowName`.
pub fn clean_show_name(name: &str) -> String {
    if name.trim().is_empty() {
        return "Unknown Show".to_string();
    }
    let mut cleaned = strip_provider_hint(name);

    let release_start = release_clean().find(&cleaned).map(|m| m.start());
    if let Some(start) = release_start
        && java_len(&cleaned[..start]) > 1
    {
        let cut = cleaned[..start].trim().to_string();
        cleaned = cut;
    }

    let season_split_start = find_season_split(&cleaned).map(|(start, _)| start);
    if let Some(start) = season_split_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let t_start = find_lookahead_t(&cleaned).map(|m| m.start());
    if let Some(start) = t_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let book_start = book_split_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = book_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let lower_s_start = lower_s_split_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = lower_s_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let complete_start = complete_split_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = complete_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let specials_start = specials_split_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = specials_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let range_start = season_range_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = range_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let plus_start = plus_media_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = plus_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    let complex_start = complex_s_split_pattern().find(&cleaned).map(|m| m.start());
    if let Some(start) = complex_start
        && let Some(cut) = cut_prefix_if_long(&cleaned, start)
    {
        cleaned = cut;
    }

    cleaned = quality_paren_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = strip_leading_bracket_tags(&cleaned);
    cleaned = trailing_brackets_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = metadata_brackets().replace_all(&cleaned, " ").into_owned();
    cleaned = single_digit_paren_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = leading_sequence_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = year_paren_pattern().replace_all(&cleaned, "").into_owned();
    cleaned = year_standalone_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = release_clean().replace_all(&cleaned, " ").into_owned();
    cleaned = season_episode_remove_pattern()
        .replace_all(&cleaned, " ")
        .into_owned();
    cleaned = standalone_sxx_pattern()
        .replace_all(&cleaned, " ")
        .into_owned();
    cleaned = temporada_t_pattern()
        .replace_all(&cleaned, " ")
        .into_owned();
    cleaned = cleanup_chars_pattern()
        .replace_all(&cleaned, " ")
        .trim()
        .to_string();
    cleaned = whitespace_pattern().replace_all(&cleaned, " ").into_owned();
    cleaned = to_title_case(cleaned.trim());

    if cleaned.is_empty() {
        return "Unknown Show".to_string();
    }
    if file_extension_pattern().is_match(&cleaned) {
        return "Unknown Show".to_string();
    }
    if java_len(&cleaned) < 2 || full_match(reserved_show_pattern(), &cleaned) {
        return "Unknown Show".to_string();
    }
    cleaned
}

/// Port of `SmartNamingService.cleanTitle`.
pub fn clean_title(title: &str) -> String {
    if title.trim().is_empty() {
        return "Unknown Title".to_string();
    }
    let mut cleaned = title.to_string();
    cleaned = file_extension_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = strip_leading_bracket_tags(&cleaned);
    cleaned = metadata_brackets().replace_all(&cleaned, " ").into_owned();

    let metadata_start = release_clean().find(&cleaned).map(|m| m.start());
    if let Some(start) = metadata_start {
        let cut = cleaned[..start].trim().to_string();
        cleaned = cut;
    }

    cleaned = leading_sequence_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = year_paren_pattern().replace_all(&cleaned, "").into_owned();
    cleaned = year_standalone_pattern()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = release_clean().replace_all(&cleaned, " ").into_owned();
    cleaned = cleanup_chars_pattern()
        .replace_all(&cleaned, " ")
        .trim()
        .to_string();
    cleaned = whitespace_pattern().replace_all(&cleaned, " ").into_owned();
    let result = to_title_case(cleaned.trim());
    if result.is_empty() {
        "Unknown Title".to_string()
    } else {
        result
    }
}

/// Port of `SmartNamingService.cleanSeasonName`.
pub fn clean_season_name(season_name: &str) -> String {
    if season_name.trim().is_empty() {
        return season_name.to_string();
    }
    let mut cleaned = season_name.to_string();
    cleaned = season_clean_paren().replace_all(&cleaned, "").into_owned();
    cleaned = season_clean_bracket()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = metadata_brackets().replace_all(&cleaned, " ").into_owned();
    cleaned = release_clean().replace_all(&cleaned, " ").into_owned();
    cleaned = cleanup_chars_pattern()
        .replace_all(&cleaned, " ")
        .trim()
        .to_string();
    cleaned = whitespace_pattern().replace_all(&cleaned, " ").into_owned();
    to_title_case(&cleaned)
}

fn is_generic_name(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    let lower = name.to_lowercase();
    lower == "movie"
        || lower == "video"
        || lower == "mkv"
        || lower == "mp4"
        || lower == "avi"
        || lower == "m4v"
        || (!lower.is_empty() && lower.bytes().all(|b| b.is_ascii_digit()))
        || lower == "vid"
        || lower == "film"
        || lower == "unknown title"
}

// ---------------------------------------------------------------- path analysis

#[derive(Debug, Default)]
struct PathAnalysis {
    parent_folder: String,
    grand_parent_folder: String,
    has_season_folder: bool,
    has_tv_indicator: bool,
    has_movie_folder_pattern: bool,
    directory_type_hint: Option<String>,
    library_root_index: i32,
    show_folder: Option<String>,
    season_folder: Option<String>,
    sub_folder: Option<String>,
    is_flat_structure: bool,
    has_extras_folder: bool,
    media_type_hint: Option<String>,
}

fn analyze_path_structure(relative_path: &str) -> PathAnalysis {
    let mut analysis = PathAnalysis {
        library_root_index: -1,
        ..PathAnalysis::default()
    };

    let names = full_path_names(relative_path);
    let name_count = names.len();
    analysis.parent_folder = if name_count > 1 {
        names[name_count - 2].clone()
    } else {
        String::new()
    };
    analysis.grand_parent_folder = if name_count > 2 {
        names[name_count - 3].clone()
    } else {
        String::new()
    };

    let path_segments = split_path_segments(relative_path);
    let path_parts_lower: Vec<String> = relative_path
        .to_lowercase()
        .replace('\\', "/")
        .split('/')
        .map(|s| s.to_string())
        .collect();
    let full_path_lower = relative_path.to_lowercase().replace('\\', "/");

    for (i, segment) in path_parts_lower.iter().enumerate() {
        if analysis.library_root_index == -1
            && (segment == "movies"
                || segment == "movie"
                || segment == "films"
                || segment == "film"
                || segment.starts_with("movie ")
                || segment.ends_with(" movies")
                || segment.contains(" movie "))
        {
            analysis.directory_type_hint = Some("movie".to_string());
            analysis.library_root_index = i as i32;
        }
        if analysis.library_root_index == -1
            && (segment == "tv shows"
                || segment == "tv"
                || segment == "shows"
                || segment == "tvshow"
                || segment == "tvseries"
                || segment == "series"
                || segment.starts_with("tv ")
                || segment.contains("tv show")
                || segment.contains("tv serie"))
        {
            analysis.directory_type_hint = Some("episode".to_string());
            analysis.library_root_index = i as i32;
        }
    }

    if analysis.library_root_index != -1
        && path_segments.len() > analysis.library_root_index as usize + 1
    {
        let mut show_idx = analysis.library_root_index as usize + 1;
        let mut show_folder = path_segments[show_idx].clone();
        if www_folder_pattern().is_match(&show_folder) && path_segments.len() > show_idx + 1 {
            show_idx += 1;
            show_folder = path_segments[show_idx].clone();
        }
        let show_folder_looks_like_show = !is_season_folder_name(&show_folder)
            && !full_match(file_folder_pattern(), &show_folder);
        if show_folder_looks_like_show && path_segments.len() == show_idx + 2 {
            analysis.is_flat_structure = true;
        }
    }

    if analysis.directory_type_hint.is_none()
        && (full_path_lower.contains("/tv shows/")
            || full_path_lower.contains("/tv-shows/")
            || full_path_lower.contains("/tv_shows/")
            || full_path_lower.contains("/tvseries/"))
    {
        analysis.directory_type_hint = Some("episode".to_string());
    }

    if analysis.library_root_index != -1
        && path_segments.len() > analysis.library_root_index as usize + 1
    {
        let mut show_idx = analysis.library_root_index as usize + 1;
        if www_folder_pattern().is_match(&path_segments[show_idx])
            && path_segments.len() > show_idx + 1
        {
            show_idx += 1;
        }

        if show_idx < path_segments.len() - 1 {
            analysis.show_folder = Some(path_segments[show_idx].clone());
            let show_folder_has_season = is_season_folder_name(&path_segments[show_idx]);

            let mut found_season_idx: Option<usize> = None;
            let mut found_season_folder: Option<String> = None;
            let mut intermediate_folders: Vec<String> = Vec::new();

            for (i, folder) in path_segments.iter().enumerate().skip(show_idx + 1) {
                if full_match(file_folder_pattern(), folder) {
                    break;
                }
                if extras_folder_pattern().is_match(folder) {
                    analysis.has_extras_folder = true;
                    continue;
                }
                if www_folder_pattern().is_match(folder) {
                    continue;
                }
                if is_season_folder_name(folder) {
                    found_season_idx = Some(i);
                    found_season_folder = Some(folder.clone());
                    break;
                } else {
                    let folder_lower = folder.to_lowercase();
                    if !quality_folder_pattern().is_match(&folder_lower)
                        && !year_only_pattern().is_match(&folder_lower)
                    {
                        intermediate_folders.push(folder.clone());
                    }
                }
            }

            if found_season_folder.is_none() && !intermediate_folders.is_empty() {
                let last_intermediate = intermediate_folders.last().cloned().unwrap_or_default();
                for j in ((show_idx + 1)..path_segments.len()).rev() {
                    let seg = &path_segments[j];
                    if *seg == last_intermediate && !full_match(file_folder_pattern(), seg) {
                        let seg_lower = seg.to_lowercase();
                        if !quality_folder_pattern().is_match(&seg_lower)
                            && !year_only_pattern().is_match(&seg_lower)
                            && extract_season_from_folder(seg).is_some()
                        {
                            found_season_idx = Some(j);
                            found_season_folder = Some(seg.clone());
                        }
                        break;
                    }
                }
            }

            if let Some(folder) = found_season_folder {
                analysis.season_folder = Some(folder);
                let found_idx = found_season_idx.unwrap_or(show_idx);
                let sub_idx = found_idx + 1;
                if sub_idx < path_segments.len() {
                    let next_segment = &path_segments[sub_idx];
                    if !full_match(file_folder_pattern(), next_segment) {
                        analysis.sub_folder = Some(next_segment.clone());
                    }
                }
            } else if show_folder_has_season
                && path_segments.len() <= analysis.library_root_index as usize + 2
            {
                let raw_show_folder = path_segments[show_idx].clone();
                analysis.season_folder = Some(raw_show_folder.clone());
                analysis.show_folder = Some(clean_show_name(&raw_show_folder));
            }
        }
    }

    let is_season_folder = is_season_folder_name(&analysis.parent_folder);
    let is_season_embedded = full_match(season_embedded_pattern(), &analysis.parent_folder);
    let is_season_word = full_match(season_word_pattern(), &analysis.parent_folder);
    analysis.has_season_folder = is_season_folder
        || is_season_embedded
        || is_season_word
        || analysis.season_folder.is_some();
    if analysis.has_extras_folder && analysis.season_folder.is_none() {
        analysis.has_season_folder = false;
    }

    for indicator in [
        "season",
        "series",
        "episode",
        "tvshow",
        "libro",
        "temporada",
        "arco",
        "saga",
        "complete",
        "specials",
    ] {
        if full_path_lower.contains(indicator) {
            analysis.has_tv_indicator = true;
            break;
        }
    }

    analysis.has_movie_folder_pattern = year_paren_pattern().is_match(&analysis.parent_folder)
        || analysis.parent_folder.to_lowercase().contains("movie")
        || analysis.parent_folder.to_lowercase().contains("film");

    if media_type_movie_word_pattern().is_match(&analysis.parent_folder)
        || media_type_movie_word_pattern().is_match(&analysis.grand_parent_folder)
    {
        analysis.media_type_hint = Some("movie".to_string());
    }

    analysis
}

// ---------------------------------------------------------------- technical analysis

#[derive(Debug, Clone, Default)]
pub struct MediaTechInfo {
    pub duration_seconds: i32,
    pub width: i32,
    pub height: i32,
    pub bitrate: i32,
    pub aspect_ratio: Option<String>,
    pub has_multiple_audio_tracks: bool,
    pub has_embedded_subtitles: bool,
}

impl MediaTechInfo {
    fn is_typical_movie_duration(&self) -> bool {
        self.duration_seconds >= 3600 && self.duration_seconds <= 18000
    }

    fn is_typical_episode_duration(&self) -> bool {
        self.duration_seconds >= 900 && self.duration_seconds <= 5400
    }

    fn is_widescreen(&self) -> bool {
        if let Some(aspect) = &self.aspect_ratio {
            let parts: Vec<&str> = aspect.split(':').collect();
            if parts.len() == 2
                && let (Ok(a), Ok(b)) = (parts[0].parse::<f32>(), parts[1].parse::<f32>())
            {
                let ratio = a / b;
                return ratio > 1.5;
            }
        }
        let calc = (self.width * 9) as f32 / (self.height as f32 * 16.0);
        calc >= 0.9
    }
}

#[derive(Debug, Clone, Default)]
pub struct RawNamingHints {
    pub raw_media_type: Option<String>,
    pub raw_show_name: Option<String>,
    pub raw_title: Option<String>,
    pub raw_season: Option<i32>,
    pub raw_episode: Option<i32>,
    pub raw_year: Option<i32>,
}

#[derive(Debug, Default)]
struct TechnicalAnalysis {
    duration: i32,
    is_typical_movie_duration: bool,
    is_typical_episode_duration: bool,
    has_multiple_audio: bool,
    is_widescreen: bool,
    has_movie_quality_indicator: bool,
}

fn analyze_technical_metadata(media: Option<&MediaTechInfo>, filename: &str) -> TechnicalAnalysis {
    let duration = media.map(|m| m.duration_seconds).unwrap_or(0);
    let mut analysis = TechnicalAnalysis {
        duration,
        is_typical_movie_duration: media.is_some_and(|m| m.is_typical_movie_duration()),
        is_typical_episode_duration: media.is_some_and(|m| m.is_typical_episode_duration()),
        has_multiple_audio: media.is_some_and(|m| m.has_multiple_audio_tracks),
        is_widescreen: media.is_some_and(|m| m.is_widescreen()),
        has_movie_quality_indicator: false,
    };

    let lower = filename.to_lowercase();
    for indicator in [
        "bluray", "bdrip", "brrip", "brip", "dvdrip", "web-dl", "webrip", "hdcam", "ts", "tc",
        "yts", "yify", "imax",
    ] {
        if lower.contains(&format!(".{indicator}."))
            || lower.contains(&format!("-{indicator}-"))
            || lower.contains(&format!(" {indicator} "))
            || lower.contains(&format!("[{indicator}]"))
            || lower.contains(&format!("({indicator})"))
        {
            analysis.has_movie_quality_indicator = true;
            break;
        }
    }
    analysis
}

// ---------------------------------------------------------------- season folder helpers

fn is_season_folder_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if full_match(season_name_pattern(), name) {
        return true;
    }
    if full_match(season_embedded_pattern(), name) {
        return true;
    }
    if season_word_pattern().is_match(name) {
        return true;
    }
    if full_match(series_folder_pattern(), name) {
        return true;
    }
    if full_match(numeric_folder_pattern(), name)
        && let Ok(num) = name.parse::<i32>()
        && (1..=99).contains(&num)
    {
        return true;
    }
    if full_match_anime_sxx(name) {
        return true;
    }
    if full_match(specials_pattern(), name) {
        return true;
    }
    if full_match(temporada_short_pattern(), name) {
        return true;
    }
    if full_match(season_number_dash_pattern(), name) {
        return true;
    }
    if full_match(season_bare_s_pattern(), name) {
        return true;
    }
    if full_match_s_prefix(name) {
        return true;
    }
    if full_match(season_movie_pattern(), name) {
        return true;
    }
    if season_sxx_only_pattern().is_match(name) {
        return true;
    }
    if standalone_s_folder_pattern().is_match(name) {
        return true;
    }
    if full_match(season_text_n_text(), name) {
        return true;
    }
    if full_match(season_bracket_range(), name) {
        return true;
    }
    false
}

/// Static helpers for small inline Java `String.matches` calls.
fn full_match_anime_sxx(name: &str) -> bool {
    static CELL: OnceLock<Regex> = OnceLock::new();
    let regex = re(&CELL, r"(?i)\d+[xX]\d+.*");
    full_match(regex, name)
}

fn full_match_s_prefix(name: &str) -> bool {
    static CELL: OnceLock<Regex> = OnceLock::new();
    let regex = re(&CELL, r"(?i)^s\d{1,3}[\s\._-].*");
    full_match(regex, name)
}

fn extract_season_from_folder(folder_name: &str) -> Option<i32> {
    if folder_name.is_empty() {
        return None;
    }
    let name_lower = folder_name.to_lowercase();

    if let Some(caps) = season_combined_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = word_season_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 2))
    {
        return Some(v);
    }
    if let Some(caps) = series_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = full_captures(sxx_folder_pattern(), folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = embedded_dot_s().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = full_captures(temporada_short_pattern(), folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if full_match(numeric_folder_pattern(), folder_name)
        && let Ok(num) = folder_name.parse::<i32>()
    {
        return if (1..=999).contains(&num) {
            Some(num)
        } else {
            None
        };
    }
    if let Some(caps) = anime_x_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = complex_s_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if full_match(year_season_folder_pattern(), &name_lower)
        && let Some(caps) = season_inner_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = num_dash_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = movie_season_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = full_captures(sxx_folder_pattern(), folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = s_prefix_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = season_text_n_text().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = season_bracket_range().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    if let Some(caps) = standalone_s_folder_pattern().captures(folder_name)
        && let Some(v) = parse_i32(cap_str(&caps, 1))
    {
        return Some(v);
    }
    None
}

// ---------------------------------------------------------------- episode detection

#[derive(Debug, Default)]
struct EpisodeDetection {
    season: Option<i32>,
    episode: Option<i32>,
    title_hint: Option<String>,
    show_name_hint: Option<String>,
    has_episode_pattern: bool,
    detection_method: Option<String>,
    confidence: f64,
    content_type: Option<String>,
    season_suffix: Option<String>,
}

fn apply_strip_ext(text: &str) -> String {
    strip_extension_pattern().replace(text, "").into_owned()
}

fn detect_episode_info(filename: &str, path_analysis: &PathAnalysis) -> EpisodeDetection {
    let mut detection = EpisodeDetection::default();

    // 1. SxxExx
    if let Some(caps) = full_captures(episode_sxxexx(), filename) {
        let prefix = cap_str(&caps, 1).trim();
        detection.season = parse_i32(cap_str(&caps, 2));
        detection.episode = parse_i32(cap_str(&caps, 3));
        let hint = cap_str(&caps, 4).trim();
        if !prefix.is_empty() {
            detection.show_name_hint = Some(clean_show_name(prefix));
        }
        let hint_clean = apply_strip_ext(hint);
        if full_match(quality_hint_pattern(), &hint_clean) {
            detection.title_hint = None;
        } else {
            detection.title_hint = Some(hint_clean.trim().to_string());
        }
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SxxExx".to_string());
        detection.confidence = 0.9;
        return detection;
    }

    // 2. Spanish Temporada Cap
    if let Some(caps) = full_captures(episode_temporada_cap(), filename) {
        let prefix = cap_str(&caps, 1).trim();
        detection.season = parse_i32(cap_str(&caps, 2));
        detection.episode = parse_i32(cap_str(&caps, 3));
        if !prefix.is_empty() {
            detection.show_name_hint = Some(clean_show_name(prefix));
        }
        let hint = cap_str(&caps, 4).trim();
        detection.title_hint = Some(apply_strip_ext(hint).trim().to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("TemporadaCap".to_string());
        detection.confidence = 0.9;
        return detection;
    }

    // 3. Spanish Show Season - Cap Episode
    if let Some(caps) = full_captures(episode_season_cap_dash(), filename) {
        let show_hint = cap_str(&caps, 1);
        detection.season = parse_i32(cap_str(&caps, 2));
        detection.episode = parse_i32(cap_str(&caps, 3));
        detection.show_name_hint = Some(show_hint.to_string());
        let hint = cap_str(&caps, 4).trim();
        detection.title_hint = Some(apply_strip_ext(hint).trim().to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SeasonCapDash".to_string());
        detection.confidence = 0.85;
        return detection;
    }

    // 4. SxxMxx content type movie
    if let Some(caps) = content_type_sxxmxx().captures(filename) {
        detection.season = parse_i32(cap_str(&caps, 1));
        detection.content_type = Some("movie".to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SxxMxx".to_string());
        detection.confidence = 0.85;
        return detection;
    }

    // 5. SxxN special
    if let Some(caps) = content_type_sxxxn().captures(filename) {
        detection.season = parse_i32(cap_str(&caps, 1));
        detection.episode = Some(0);
        detection.content_type = Some("special".to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SxxN".to_string());
        detection.confidence = 0.8;
        return detection;
    }

    // 6. SxxXep
    if let Some(caps) = content_type_sxxxep().captures(filename) {
        detection.season = parse_i32(cap_str(&caps, 1));
        detection.episode = Some(0);
        detection.content_type = Some("special".to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SxxXep".to_string());
        detection.confidence = 0.85;
        return detection;
    }

    // 7. XxY
    if let Some(caps) = full_captures(episode_xxy(), filename) {
        detection.season = parse_i32(cap_str(&caps, 2));
        detection.episode = parse_i32(cap_str(&caps, 3));
        let hint = cap_str(&caps, 4).trim();
        detection.title_hint = Some(apply_strip_ext(hint));
        detection.has_episode_pattern = true;
        detection.detection_method = Some("XxY".to_string());
        detection.confidence = 0.8;
        return detection;
    }

    // 8. Episode word only
    if let Some(caps) = full_captures(episode_only(), filename) {
        detection.season = None;
        detection.episode = parse_i32(cap_str(&caps, 2));
        let hint = cap_str(&caps, 3).trim();
        detection.title_hint = Some(apply_strip_ext(hint));
        detection.has_episode_pattern = true;
        detection.detection_method = Some("EpisodeOnly".to_string());
        detection.confidence = 0.7;
        return detection;
    }

    // 9. E only
    if let Some(caps) = full_captures(episode_e_only(), filename) {
        detection.season = None;
        detection.episode = parse_i32(cap_str(&caps, 2));
        let hint = cap_str(&caps, 3).trim();
        detection.title_hint = Some(apply_strip_ext(hint));
        detection.has_episode_pattern = true;
        detection.detection_method = Some("EOnly".to_string());
        detection.confidence = 0.75;
        return detection;
    }

    // 10. Spanish Cap only
    if let Some(caps) = full_captures(episode_cap_only(), filename) {
        detection.season = None;
        detection.episode = parse_i32(cap_str(&caps, 2));
        let hint = cap_str(&caps, 3).trim();
        detection.title_hint = Some(apply_strip_ext(hint).trim().to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("CapOnly".to_string());
        detection.confidence = 0.75;
        return detection;
    }

    // 11. SP specials
    if let Some(caps) = full_captures(episode_sp(), filename) {
        detection.season = Some(0);
        detection.episode = parse_i32(cap_str(&caps, 2));
        let hint = cap_str(&caps, 3).trim();
        detection.title_hint = Some(apply_strip_ext(hint));
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SP".to_string());
        detection.confidence = 0.75;
        return detection;
    }

    // 12. Fractional season in filename
    if let Some(caps) = season_fractional().captures(filename) {
        detection.season = parse_i32(cap_str(&caps, 1));
        let fractional_part = cap_str(&caps, 2);
        let filename_lower = filename.to_lowercase();
        let mut suffix = format!("part{fractional_part}");
        if filename_lower.contains("ova") {
            suffix = "OVA".to_string();
        } else if filename_lower.contains("oad") {
            suffix = "OAD".to_string();
        }
        detection.season_suffix = Some(suffix);
        detection.has_episode_pattern = true;
        detection.detection_method = Some("FractionalSeason".to_string());
        detection.confidence = 0.7;
        return detection;
    }

    // 13. One Pace / fan-edit naming
    if let Some(caps) = episode_one_pace().captures(filename) {
        detection.season = parse_i32(cap_str(&caps, 1));
        detection.episode = parse_i32(cap_str(&caps, 3));
        detection.title_hint = Some(cap_str(&caps, 2).trim().to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("OnePace".to_string());
        detection.confidence = 0.85;
        return detection;
    }

    // 14. "1 - Title" (does not return yet)
    if let Some(caps) = full_captures(episode_dash(), filename) {
        let num_str = cap_str(&caps, 1);
        let title_hint = cap_str(&caps, 2);
        if num_str.len() <= 4
            && let Ok(num) = num_str.parse::<i32>()
            && num > 0
            && num < 10000
        {
            detection.episode = Some(num);
            detection.title_hint = Some(title_hint.to_string());
            detection.has_episode_pattern = true;
            detection.detection_method = Some("DashNumber".to_string());
            detection.confidence = 0.7;
        }
    }

    // 15. Bare number file "1.mp4"
    if let Some(caps) = full_captures(episode_bare_number(), filename)
        && !detection.has_episode_pattern
        && let Ok(num) = cap_str(&caps, 1).parse::<i32>()
        && num > 0
        && num < 10000
    {
        detection.season = None;
        detection.episode = Some(num);
        detection.has_episode_pattern = true;
        detection.detection_method = Some("BareNumber".to_string());
        detection.confidence = 0.65;
    }

    // 16. Extras keywords (PV / trailer / menu / NCED / ...)
    if !detection.has_episode_pattern && extras_keyword_pattern().is_match(filename) {
        detection.episode = Some(0);
        detection.content_type = Some("extra".to_string());
        detection.has_episode_pattern = true;
        detection.detection_method = Some("ExtrasKeyword".to_string());
        detection.confidence = 0.9;
        return detection;
    }

    // 17. Explicit trailing number after " - "
    if let Some(caps) = full_captures(episode_dash_trailing(), filename)
        && !detection.has_episode_pattern
        && let Ok(num) = cap_str(&caps, 1).parse::<i32>()
        && num > 0
        && num < 1000
    {
        detection.episode = Some(num);
        let hint = apply_strip_ext(cap_str(&caps, 2).trim());
        if !hint.is_empty() {
            detection.title_hint = Some(hint);
        }
        detection.has_episode_pattern = true;
        detection.detection_method = Some("DashTrailingNumber".to_string());
        detection.confidence = 0.7;
    }

    // 18. Simple trailing number
    if let Some(caps) = full_captures(episode_simple(), filename)
        && !detection.has_episode_pattern
        && let Ok(num) = cap_str(&caps, 2).parse::<i32>()
        && num > 0
        && num < 1000
    {
        detection.season = None;
        detection.episode = Some(num);
        let group4 = cap_str(&caps, 4);
        if !group4.trim().is_empty() {
            detection.title_hint = Some(apply_strip_ext(group4.trim()));
        }
        detection.has_episode_pattern = true;
        detection.detection_method = Some("SimpleNumber".to_string());
        detection.confidence = 0.6;
        return detection;
    }

    // 19. "Naruto 153 - Title"
    if let Some(caps) = full_captures(episode_show_number_dash(), filename)
        && !detection.has_episode_pattern
    {
        let show_hint = cap_str(&caps, 1);
        let num_str = cap_str(&caps, 2);
        let title_hint = cap_str(&caps, 3);
        if num_str.len() <= 4
            && let Ok(num) = num_str.parse::<i32>()
            && num > 0
            && num < 10000
        {
            detection.season = None;
            detection.episode = Some(num);
            detection.title_hint = Some(title_hint.to_string());
            detection.show_name_hint = Some(show_hint.to_string());
            detection.has_episode_pattern = true;
            detection.detection_method = Some("ShowNumberDash".to_string());
            return detection;
        }
    }

    // Path-based season extraction
    let should_extract_season =
        path_analysis.has_season_folder || path_analysis.season_folder.is_some();
    if should_extract_season {
        if let Some(season_folder) = path_analysis.season_folder.as_deref() {
            detection.season = extract_season_from_folder(season_folder);
            detection.detection_method = Some("PathStructure".to_string());
        } else {
            detection.season = extract_season_from_folder(&path_analysis.parent_folder);
            detection.detection_method = Some("PathStructure".to_string());
        }
        detection.confidence = 0.7;
    }

    // Fractional season in the season folder name
    if detection.season.is_some()
        && let Some(season_folder) = path_analysis.season_folder.as_deref()
        && let Some(caps) = season_fractional().captures(season_folder)
    {
        let fractional_part = cap_str(&caps, 2);
        let folder_lower = season_folder.to_lowercase();
        let mut suffix = format!("part{fractional_part}");
        if folder_lower.contains("ova") {
            suffix = "OVA".to_string();
        } else if folder_lower.contains("oad") {
            suffix = "OAD".to_string();
        }
        detection.season_suffix = Some(suffix);
    }

    if let Some(sub_folder) = path_analysis.sub_folder.as_deref()
        && extras_folder_pattern().is_match(sub_folder)
    {
        detection.content_type = Some("extra".to_string());
    }

    if detection.season.is_none()
        && path_analysis.show_folder.is_some()
        && !path_analysis.has_season_folder
    {
        if path_analysis.has_extras_folder {
            detection.content_type = Some("extra".to_string());
            detection.detection_method = Some("ExtrasContent".to_string());
            detection.confidence = 0.6;
            detection.has_episode_pattern = true;
        } else {
            detection.season = Some(1);
            detection.detection_method = Some("PathStructureDefault".to_string());
            detection.confidence = 0.5;
        }
    }

    if detection.season.is_none() && path_analysis.is_flat_structure {
        detection.season = Some(1);
        detection.detection_method = Some("FlatStructureDefault".to_string());
        detection.confidence = 0.6;
    }

    detection
}

/// Port of `SmartNamingService.isExtrasFile`.
pub fn is_extras_file(filename: &str) -> bool {
    if filename.trim().is_empty() {
        return false;
    }
    if full_match(episode_sxxexx(), filename) {
        return false;
    }
    if full_match(episode_temporada_cap(), filename) {
        return false;
    }
    if full_match(episode_season_cap_dash(), filename) {
        return false;
    }
    if content_type_sxxmxx().is_match(filename) {
        return false;
    }
    if content_type_sxxxn().is_match(filename) {
        return false;
    }
    if content_type_sxxxep().is_match(filename) {
        return false;
    }
    if full_match(episode_xxy(), filename) {
        return false;
    }
    if full_match(episode_only(), filename) {
        return false;
    }
    if full_match(episode_e_only(), filename) {
        return false;
    }
    if full_match(episode_cap_only(), filename) {
        return false;
    }
    if full_match(episode_sp(), filename) {
        return false;
    }
    if season_fractional().is_match(filename) {
        return false;
    }
    if episode_one_pace().is_match(filename) {
        return false;
    }
    if full_match(episode_dash(), filename) {
        return false;
    }
    if full_match(episode_bare_number(), filename) {
        return false;
    }
    extras_keyword_pattern().is_match(filename)
}

// ---------------------------------------------------------------- absolute numbering

const ABSOLUTE_BARE_METHODS: &[&str] = &[
    "ShowNumberDash",
    "DashNumber",
    "BareNumber",
    "SimpleNumber",
    "EpisodeOnly",
    "EOnly",
    "CapOnly",
];

/// Port of `SmartNamingService.isBareNumberMethod`.
pub fn is_bare_number_method(method: &str) -> bool {
    if method == "PathStructure" {
        return true;
    }
    let core = method.split('+').next().unwrap_or(method);
    ABSOLUTE_BARE_METHODS.contains(&core)
}

/// Port of `SmartNamingService.isSiblingInferenceEligible`.
pub fn is_sibling_inference_eligible(detection_method: &str) -> bool {
    if detection_method.contains("+Absolute") {
        return false;
    }
    is_bare_number_method(detection_method)
}

/// Port of `SmartNamingService.resolveAbsoluteNumber`.
pub fn resolve_absolute_number(
    folder_season: i32,
    number: i32,
    season_lengths: Option<&BTreeMap<i32, i32>>,
) -> Option<(i32, i32)> {
    if folder_season <= 0 || number <= 0 {
        return None;
    }
    let lengths = season_lengths?;
    if lengths.is_empty() {
        return None;
    }
    let seasons: Vec<i32> = lengths.keys().copied().collect();
    let mut start = 1i32;
    for (expected, s) in (1i32..).zip(seasons) {
        if s != expected {
            return None;
        }
        let count = *lengths.get(&s)?;
        if count <= 0 {
            return None;
        }
        let end = start + count - 1;
        if number >= start && number <= end {
            if s != folder_season {
                return None;
            }
            let relative = number - start + 1;
            if relative == number {
                return None;
            }
            return Some((s, relative));
        }
        start = end + 1;
    }
    None
}

/// Optional metadata-backed season-length source (Java `SeasonLengthProvider`).
pub trait SeasonLengthProvider: Send + Sync {
    fn get_season_lengths(&self, show_key: &str) -> Option<BTreeMap<i32, i32>>;
}

// ---------------------------------------------------------------- media type / title / show / year

#[derive(Debug)]
struct MediaTypeDecision {
    media_type: String,
    confidence: f64,
    reasoning: String,
}

fn determine_media_type(
    raw_media_type: Option<&str>,
    episode_detection: &EpisodeDetection,
    tech_analysis: &TechnicalAnalysis,
    path_analysis: &PathAnalysis,
    _filename: &str,
) -> MediaTypeDecision {
    if path_analysis.media_type_hint.as_deref() == Some("movie") {
        return MediaTypeDecision {
            media_type: "movie".to_string(),
            confidence: 0.9,
            reasoning: "Media type hint from folder name: movie".to_string(),
        };
    }

    if episode_detection.content_type.as_deref() == Some("movie") {
        return MediaTypeDecision {
            media_type: "movie".to_string(),
            confidence: 0.85,
            reasoning: "SxxMxx content type explicitly marks as movie".to_string(),
        };
    }

    if matches!(
        episode_detection.content_type.as_deref(),
        Some("featurette") | Some("extra") | Some("behind_the_scenes") | Some("interview")
    ) && (path_analysis.sub_folder.is_some() || path_analysis.has_extras_folder)
        && path_analysis.directory_type_hint.as_deref() != Some("movie")
    {
        return MediaTypeDecision {
            media_type: "episode".to_string(),
            confidence: 0.85,
            reasoning: "Extras/featurette subfolder content: episode".to_string(),
        };
    }

    let mut movie_score = 0.0f64;
    let mut episode_score = 0.0f64;
    let mut reasoning = String::new();

    if path_analysis.directory_type_hint.as_deref() == Some("movie") {
        movie_score += 3.0;
        reasoning.push_str("Directory hint: Movie (+3.0); ");
    } else if path_analysis.directory_type_hint.as_deref() == Some("episode") {
        episode_score += 3.0;
        reasoning.push_str("Directory hint: TV Show (+3.0); ");
    }

    if raw_media_type == Some("episode") {
        episode_score += 0.4;
        reasoning.push_str("Raw detection: episode (+0.4); ");
    } else if raw_media_type == Some("movie") {
        movie_score += 0.4;
        reasoning.push_str("Raw detection: movie (+0.4); ");
    }

    if episode_detection.has_episode_pattern {
        episode_score += 1.5;
        reasoning.push_str("Episode pattern found (+1.5); ");
    }

    if episode_detection.content_type.as_deref() == Some("movie") {
        movie_score += 2.0;
        reasoning.push_str("SxxMxx content type: movie (+2.0); ");
    } else if episode_detection.content_type.as_deref() == Some("extra") {
        episode_score += 0.5;
        reasoning.push_str("SxxN content type: extra (+0.5 episode); ");
    }

    if path_analysis.has_season_folder {
        episode_score += 1.2;
        reasoning.push_str("Season folder structure (+1.2); ");
    }

    if tech_analysis.is_typical_movie_duration && !tech_analysis.is_typical_episode_duration {
        movie_score += 0.3;
        reasoning.push_str("Duration suggests movie (+0.3); ");
    } else if tech_analysis.is_typical_episode_duration && !tech_analysis.is_typical_movie_duration
    {
        episode_score += 0.3;
        reasoning.push_str("Duration suggests episode (+0.3); ");
    } else if tech_analysis.is_typical_episode_duration
        && tech_analysis.is_typical_movie_duration
        && tech_analysis.duration > 3600
    {
        movie_score += 0.1;
        reasoning.push_str("Overlapping duration, slightly long (+0.1 movie); ");
    }

    if tech_analysis.has_movie_quality_indicator {
        movie_score += 0.2;
        reasoning.push_str("Movie quality indicator (+0.2); ");
    }

    if path_analysis.has_tv_indicator {
        episode_score += 0.3;
        reasoning.push_str("TV indicator in path (+0.3); ");
    } else if path_analysis.has_movie_folder_pattern {
        movie_score += 0.2;
        reasoning.push_str("Movie folder pattern (+0.2); ");
    }

    if tech_analysis.has_multiple_audio {
        movie_score += 0.1;
        reasoning.push_str("Multiple audio tracks (+0.1 movie); ");
    }

    if tech_analysis.is_widescreen {
        movie_score += 0.05;
        reasoning.push_str("Widescreen format (+0.05 movie); ");
    }

    let final_type = if episode_score >= movie_score {
        "episode"
    } else {
        "movie"
    };
    let confidence = (episode_score - movie_score).abs() / (episode_score + movie_score + 0.1);

    MediaTypeDecision {
        media_type: final_type.to_string(),
        confidence,
        reasoning,
    }
}

fn extract_show_name(
    raw_show_name: Option<&str>,
    filename: &str,
    path_analysis: &PathAnalysis,
    episode_detection: &EpisodeDetection,
    relative_path: &str,
) -> String {
    if let Some(show_folder) = path_analysis.show_folder.as_deref()
        && !show_folder.is_empty()
        && !is_season_folder_name(show_folder)
    {
        let show_from_path = clean_show_name(show_folder);
        if show_from_path != "Unknown Show" && java_len(&show_from_path) > 1 {
            return show_from_path;
        }
    }

    if let Some(hint) = episode_detection.show_name_hint.as_deref()
        && hint != "Unknown Show"
    {
        return hint.to_string();
    }

    if path_analysis.directory_type_hint.as_deref() == Some("episode")
        && path_analysis.library_root_index != -1
    {
        let names = full_path_names(relative_path);
        let show_folder_index = (path_analysis.library_root_index + 1) as usize;
        if show_folder_index < names.len() {
            let folder_name = names[show_folder_index].clone();
            if is_season_folder_name(&folder_name) {
                if show_folder_index + 1 < names.len() {
                    let gp_index = show_folder_index + 1;
                    if gp_index < names.len() - 1 {
                        let grand_parent_name = names[gp_index].clone();
                        if !is_season_folder_name(&grand_parent_name)
                            && !extras_folder_pattern().is_match(&grand_parent_name)
                        {
                            let gp_show_name = clean_show_name(&grand_parent_name);
                            if gp_show_name != "Unknown Show"
                                && !eq_ignore_case(&gp_show_name, "movies")
                                && !eq_ignore_case(&gp_show_name, "tv shows")
                                && !eq_ignore_case(&gp_show_name, "shows")
                            {
                                return gp_show_name;
                            }
                        }
                    }
                }
                let show_folder_cleaned = clean_show_name(&folder_name);
                if show_folder_cleaned != "Unknown Show" && java_len(&show_folder_cleaned) > 1 {
                    return show_folder_cleaned;
                }
                if let Some(raw) = raw_show_name
                    && !raw.trim().is_empty()
                {
                    let cleaned = clean_show_name(raw);
                    if cleaned != "Unknown Show" {
                        return cleaned;
                    }
                }
                if let Some(caps) = episode_sxxexx_prefix().captures(filename) {
                    let name = clean_show_name(cap_str(&caps, 1));
                    if name != "Unknown Show" && java_len(&name) > 1 {
                        return name;
                    }
                }
            } else {
                let folder_show_name = clean_show_name(&folder_name);
                if folder_show_name != "Unknown Show" {
                    return folder_show_name;
                }
            }
        }
    }

    if !path_analysis.grand_parent_folder.is_empty() {
        let parent_lower = path_analysis.parent_folder.to_lowercase();
        let parent_is_metadata = is_season_folder_name(&parent_lower);
        let parent_is_extras = extras_folder_pattern().is_match(&path_analysis.parent_folder);
        let grand_parent_is_extras =
            extras_folder_pattern().is_match(&path_analysis.grand_parent_folder);

        if (parent_is_metadata || path_analysis.has_season_folder || parent_is_extras)
            && !grand_parent_is_extras
        {
            let folder_show_name = clean_show_name(&path_analysis.grand_parent_folder);
            if folder_show_name != "Unknown Show"
                && !eq_ignore_case(&folder_show_name, "tv shows")
                && !eq_ignore_case(&folder_show_name, "shows")
            {
                return folder_show_name;
            }

            if !path_analysis.parent_folder.is_empty() {
                let cleaned_parent = clean_show_name(&path_analysis.parent_folder);
                if cleaned_parent != "Unknown Show"
                    && !eq_ignore_case(&cleaned_parent, "tv shows")
                    && !eq_ignore_case(&cleaned_parent, "shows")
                    && !eq_ignore_case(&cleaned_parent, "movies")
                    && java_len(&cleaned_parent) > 1
                {
                    return cleaned_parent;
                }
            }
        }
    }

    if let Some(caps) = episode_sxxexx_prefix().captures(filename) {
        let name_from_filename = clean_show_name(cap_str(&caps, 1));
        if name_from_filename != "Unknown Show" && java_len(&name_from_filename) > 1 {
            return name_from_filename;
        }
    }

    if !path_analysis.parent_folder.is_empty() {
        let parent_is_extras = extras_folder_pattern().is_match(&path_analysis.parent_folder);
        if !parent_is_extras {
            let folder_show_name = clean_show_name(&path_analysis.parent_folder);
            if folder_show_name != "Unknown Show"
                && !eq_ignore_case(&folder_show_name, "tv shows")
                && !eq_ignore_case(&folder_show_name, "shows")
                && !eq_ignore_case(&folder_show_name, "movies")
                && !path_analysis.has_season_folder
            {
                return folder_show_name;
            }
        }
    }

    if let Some(raw) = raw_show_name
        && !raw.trim().is_empty()
    {
        let cleaned = clean_show_name(raw);
        if cleaned != "Unknown Show" {
            return cleaned;
        }
    }

    "Unknown Show".to_string()
}

fn extract_title(
    _raw_title: Option<&str>,
    filename: &str,
    episode_detection: &EpisodeDetection,
    media_type: &str,
    path_analysis: &PathAnalysis,
    show_name: &str,
) -> Option<String> {
    if path_analysis.sub_folder.is_some() {
        let raw_name = strip_extension(filename);
        let without_tags = strip_leading_bracket_tags(&raw_name);
        return Some(if without_tags.is_empty() {
            raw_name
        } else {
            without_tags
        });
    }

    if media_type == "movie" {
        let filename_title = clean_title(&strip_extension(filename));
        if is_generic_name(&filename_title) && !path_analysis.parent_folder.is_empty() {
            return Some(clean_title(&path_analysis.parent_folder));
        }
        return Some(filename_title);
    }

    if let Some(title_hint) = episode_detection.title_hint.as_deref()
        && !title_hint.trim().is_empty()
    {
        let cleaned_hint = clean_title(title_hint);
        if !eq_ignore_case(&cleaned_hint, "Unknown Title") && java_len(&cleaned_hint) > 1 {
            return Some(cleaned_hint);
        }
    }

    if media_type == "episode"
        && is_generic_name(&strip_extension(filename))
        && !path_analysis.parent_folder.is_empty()
        && !path_analysis.has_season_folder
    {
        let parent_title = clean_title(&path_analysis.parent_folder);
        if !eq_ignore_case(&parent_title, show_name) && !is_generic_name(&parent_title) {
            return Some(parent_title);
        }
    }

    let mut filename_without_ext = strip_extension(filename);
    for pattern in [
        tv_show_pattern_1(),
        tv_show_pattern_2(),
        tv_show_pattern_3(),
        tv_show_pattern_4(),
        tv_show_pattern_5(),
    ] {
        filename_without_ext = pattern
            .replace_all(&filename_without_ext, "")
            .trim()
            .to_string();
    }

    let final_title = clean_title(&filename_without_ext);

    if media_type == "episode" {
        if show_name == "Unknown Show" {
            return Some(final_title);
        }
        if eq_ignore_case(&final_title, show_name) || is_generic_name(&final_title) {
            return None;
        }
        if java_len(&final_title) > 20
            && final_title
                .to_lowercase()
                .contains(&show_name.to_lowercase())
        {
            return None;
        }
    }

    if eq_ignore_case(&final_title, "Unknown Title") {
        None
    } else {
        Some(final_title)
    }
}

fn extract_year(
    raw_year: Option<i32>,
    filename: &str,
    path_analysis: &PathAnalysis,
) -> Option<i32> {
    if let Some(year) = raw_year {
        return Some(year);
    }
    if let Some(m) = year_standalone_pattern().find(filename)
        && let Ok(year) = m.as_str().parse::<i32>()
    {
        return Some(year);
    }
    let combined = format!(
        "{} {}",
        path_analysis.parent_folder, path_analysis.grand_parent_folder
    );
    for part in combined.split(' ') {
        if let Some(m) = year_standalone_pattern().find(part)
            && let Ok(year) = m.as_str().parse::<i32>()
        {
            return Some(year);
        }
    }
    None
}

fn calculate_final_confidence(
    media_type_decision: &MediaTypeDecision,
    episode_detection: &EpisodeDetection,
    tech_analysis: &TechnicalAnalysis,
    path_analysis: &PathAnalysis,
) -> f64 {
    let mut base_confidence = media_type_decision.confidence;
    if episode_detection.has_episode_pattern {
        base_confidence += 0.1;
    }
    if episode_detection.confidence > 0.8 {
        base_confidence += 0.1;
    }
    if tech_analysis.is_typical_movie_duration || tech_analysis.is_typical_episode_duration {
        base_confidence += 0.05;
    }
    if path_analysis.has_season_folder {
        base_confidence += 0.05;
    }
    base_confidence.min(1.0)
}

fn generate_reasoning(
    media_type_decision: &MediaTypeDecision,
    episode_detection: &EpisodeDetection,
    tech_analysis: &TechnicalAnalysis,
    path_analysis: &PathAnalysis,
) -> String {
    let mut reasoning = format!("Media Type: {}", media_type_decision.reasoning);
    if episode_detection.has_episode_pattern {
        reasoning.push_str(&format!(
            "Episode pattern: {}; ",
            episode_detection
                .detection_method
                .as_deref()
                .unwrap_or("null")
        ));
    }
    if tech_analysis.is_typical_movie_duration {
        reasoning.push_str("Duration matches movie pattern; ");
    } else if tech_analysis.is_typical_episode_duration {
        reasoning.push_str("Duration matches episode pattern; ");
    }
    if path_analysis.has_season_folder {
        reasoning.push_str("Season folder detected; ");
    }
    reasoning
}

// ---------------------------------------------------------------- public result / entry points

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NamingResult {
    /// "movie" or "episode"
    pub media_type: String,
    pub show_name: Option<String>,
    pub title: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub season_name: Option<String>,
    pub folder: Option<String>,
    pub year: Option<i32>,
    pub confidence: f64,
    /// "episode", "extra", "special", "movie", ...
    pub content_type: Option<String>,
    pub season_suffix: Option<String>,
    /// `SmartNamingService.NamingResult.reasoning`
    pub reasoning: Option<String>,
    /// Raw episode detection method (e.g. "SxxExx", "DashNumber", "PathStructure+PathSeason")
    pub detection_method: Option<String>,
    pub provider_tmdb_id: Option<i32>,
    pub provider_imdb_id: Option<String>,
    pub provider_tvdb_id: Option<i32>,
}

/// Full port of `SmartNamingService.detectSmartNames`. The default Rust scanner
/// entry point calls this with `media = None`, raw hints empty, no provider.
pub fn detect_smart_names(
    media: Option<&MediaTechInfo>,
    filename: &str,
    relative_path: &str,
    raw: &RawNamingHints,
    season_length_provider: Option<&dyn SeasonLengthProvider>,
) -> NamingResult {
    let path_analysis = analyze_path_structure(relative_path);
    let tech_analysis = analyze_technical_metadata(media, filename);
    let mut episode_detection = detect_episode_info(filename, &path_analysis);

    if episode_detection.season.is_none()
        && let Some(season_folder) = path_analysis.season_folder.as_deref()
        && let Some(path_season) = extract_season_from_folder(season_folder)
    {
        episode_detection.season = Some(path_season);
        let base = episode_detection
            .detection_method
            .take()
            .unwrap_or_else(|| "null".to_string());
        episode_detection.detection_method = Some(format!("{base}+PathSeason"));
        if episode_detection.confidence < 0.7 {
            episode_detection.confidence = 0.7;
        }
    }

    // Absolute numbering remap when a season-length provider is wired.
    if episode_detection.season.is_some()
        && episode_detection.episode.is_some()
        && episode_detection
            .detection_method
            .as_deref()
            .is_some_and(is_bare_number_method)
        && let Some(provider) = season_length_provider
    {
        let show_key = episode_detection
            .show_name_hint
            .as_deref()
            .or(path_analysis.show_folder.as_deref());
        if let Some(show_key) = show_key
            && let Some(lengths) = provider.get_season_lengths(show_key)
            && let Some((season, episode)) = resolve_absolute_number(
                episode_detection.season.unwrap_or(0),
                episode_detection.episode.unwrap_or(0),
                Some(&lengths),
            )
        {
            episode_detection.season = Some(season);
            episode_detection.episode = Some(episode);
            let base = episode_detection
                .detection_method
                .as_deref()
                .unwrap_or("null");
            episode_detection.detection_method = Some(format!("{base}+Absolute"));
            if episode_detection.confidence < 0.85 {
                episode_detection.confidence = 0.85;
            }
        }
    }

    if episode_detection.season.is_none()
        && path_analysis.season_folder.is_none()
        && !path_analysis.is_flat_structure
        && !path_analysis.has_extras_folder
    {
        let mut has_specials_in_path = specials_pattern()
            .is_match(&path_analysis.grand_parent_folder)
            || specials_pattern().is_match(&path_analysis.parent_folder);
        if !has_specials_in_path {
            let path_lower = relative_path.to_lowercase().replace('\\', "/");
            has_specials_in_path = path_lower.contains("specials")
                || path_lower.contains("/special/")
                || path_lower.ends_with("/special");
        }
        if has_specials_in_path {
            episode_detection.season = Some(0);
        }
    }

    let media_type_decision = determine_media_type(
        raw.raw_media_type.as_deref(),
        &episode_detection,
        &tech_analysis,
        &path_analysis,
        filename,
    );
    let final_show_name = extract_show_name(
        raw.raw_show_name.as_deref(),
        filename,
        &path_analysis,
        &episode_detection,
        relative_path,
    );
    let final_title = extract_title(
        raw.raw_title.as_deref(),
        filename,
        &episode_detection,
        &media_type_decision.media_type,
        &path_analysis,
        &final_show_name,
    );
    let final_year = extract_year(raw.raw_year, filename, &path_analysis);
    let final_confidence = calculate_final_confidence(
        &media_type_decision,
        &episode_detection,
        &tech_analysis,
        &path_analysis,
    );
    let reasoning = generate_reasoning(
        &media_type_decision,
        &episode_detection,
        &tech_analysis,
        &path_analysis,
    );

    let mut season_name_from_path: Option<String> = None;
    if let Some(season_folder) = path_analysis.season_folder.as_deref()
        && !season_folder.is_empty()
    {
        let name_lower = season_folder.to_lowercase();
        if !full_match(season_name_simple_pattern(), &name_lower)
            && !full_match(season_num_simple_pattern(), &name_lower)
            && !full_match(season_t_simple_pattern(), &name_lower)
            && !full_match(season_digits_only_pattern(), &name_lower)
        {
            season_name_from_path = Some(clean_season_name(season_folder));
        }
    }

    let mut result = NamingResult {
        media_type: media_type_decision.media_type,
        show_name: Some(final_show_name),
        title: final_title,
        season: episode_detection.season,
        episode: episode_detection.episode,
        season_name: season_name_from_path,
        folder: path_analysis.sub_folder.clone(),
        year: final_year,
        confidence: final_confidence,
        content_type: episode_detection.content_type.clone(),
        season_suffix: episode_detection.season_suffix.clone(),
        reasoning: Some(reasoning),
        detection_method: episode_detection.detection_method.clone(),
        provider_tmdb_id: None,
        provider_imdb_id: None,
        provider_tvdb_id: None,
    };

    let mut provider_hint = path_analysis
        .show_folder
        .as_deref()
        .and_then(parse_provider_hint);
    if provider_hint.is_none() {
        provider_hint = parse_provider_hint(relative_path);
    }
    if let Some(hint) = provider_hint.filter(|h| !h.is_empty()) {
        result.provider_tmdb_id = hint.tmdb_id;
        result.provider_imdb_id = hint.imdb_id;
        result.provider_tvdb_id = hint.tvdb_id;
    }

    let is_extras_subfolder = path_analysis
        .sub_folder
        .as_deref()
        .is_some_and(|sf| extras_folder_pattern().is_match(sf));
    if (path_analysis.has_extras_folder || is_extras_subfolder)
        && (result.content_type.is_none() || result.content_type.as_deref() == Some("episode"))
    {
        result.content_type = Some("extra".to_string());
    }
    if has_bonus_content(filename)
        && (result.content_type.is_none() || result.content_type.as_deref() == Some("episode"))
    {
        result.content_type = Some("extra".to_string());
    }
    result.season_suffix = episode_detection.season_suffix;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(filename: &str, path: &str) -> NamingResult {
        detect_smart_names(None, filename, path, &RawNamingHints::default(), None)
    }

    struct MapProvider(BTreeMap<i32, i32>);

    impl SeasonLengthProvider for MapProvider {
        fn get_season_lengths(&self, _show_key: &str) -> Option<BTreeMap<i32, i32>> {
            Some(self.0.clone())
        }
    }

    fn lengths(counts: &[i32]) -> BTreeMap<i32, i32> {
        counts
            .iter()
            .enumerate()
            .map(|(i, c)| ((i + 1) as i32, *c))
            .collect()
    }

    // Provider hints
    #[test]
    fn provider_hint_parse_and_strip() {
        let h =
            parse_provider_hint("Great Show (2004) {tmdb-12345} [tvdbid-678] [imdbid-TT0133093]")
                .unwrap();
        assert_eq!(h.tmdb_id, Some(12345));
        assert_eq!(h.tvdb_id, Some(678));
        assert_eq!(h.imdb_id.as_deref(), Some("tt0133093"));
        assert!(!h.is_empty());
        assert_eq!(
            strip_provider_hint("Great Show (2004) {tmdb-12345} [tvdbid-678]"),
            "Great Show (2004)"
        );
        assert!(parse_provider_hint("").is_none());
        assert!(parse_provider_hint("Great Show").is_none());
        assert!(parse_provider_hint("{imdb-12345}").is_none());
        assert!(parse_provider_hint("{tmdbid-99999999999}").is_none());
    }

    #[test]
    fn provider_hint_detected_from_show_folder_and_path() {
        let r = names(
            "S01E01.mkv",
            "TV Shows/Great Show (2004) {tmdb-54321}/Season 1/S01E01.mkv",
        );
        assert_eq!(r.show_name.as_deref(), Some("Great Show"));
        assert_eq!(r.provider_tmdb_id, Some(54321));
        assert_eq!(r.provider_imdb_id, None);
        assert_eq!(r.provider_tvdb_id, None);

        let r2 = names(
            "S01E02 [imdb-tt1234567].mkv",
            "TV Shows/Another Show/Season 1/S01E02 [imdb-tt1234567].mkv",
        );
        assert_eq!(r2.provider_imdb_id.as_deref(), Some("tt1234567"));

        let r3 = names(
            "S01E03.mkv",
            "TV Shows/Third Show {tvdb-777}/Season 1/S01E03.mkv",
        );
        assert_eq!(r3.provider_tvdb_id, Some(777));
        assert_eq!(r3.show_name.as_deref(), Some("Third Show"));
    }

    // Show/title/season cleaning helpers
    #[test]
    fn clean_show_name_java_quirks() {
        assert_eq!(
            clean_show_name("Solo Leveling 1080p Dual Audio BDRip 10 bits DD+ x265-EMBER"),
            "Solo Leveling"
        );
        assert_eq!(
            clean_show_name("Family Guy The Complete Seasons 1-19 (1999-)"),
            "Family Guy The"
        );
        assert_eq!(
            clean_show_name("Archer Season 6 (1080p x265 Joy)"),
            "Archer"
        );
        assert_eq!(
            clean_show_name("Great Show (2020) {tmdb-123}"),
            "Great Show"
        );
        assert_eq!(clean_show_name("[Judas] Bleach - 257"), "Bleach 257");
        assert_eq!(clean_show_name(""), "Unknown Show");
        assert_eq!(clean_show_name("Show"), "Unknown Show");
        assert_eq!(clean_show_name("mkv"), "Unknown Show");
        assert_eq!(clean_show_name("A"), "Unknown Show");
        assert_eq!(clean_show_name("My Show S01-S12"), "My Show");
        assert_eq!(clean_show_name("My Show Season 2"), "My Show");
        assert_eq!(clean_show_name("My Show + Movies + Spinoffs"), "My Show");
    }

    #[test]
    fn clean_title_cases() {
        assert_eq!(
            clean_title("Blade.Runner.2049.(2017).1080p.BluRay"),
            "Blade Runner"
        );
        assert_eq!(
            clean_title("Show.S01E05.The.Pilot.1080p.WEB-DL"),
            "Show S01e05 The Pilot"
        );
        assert_eq!(
            clean_title("[Judas] Bleach - NCED 25 - Last Moment"),
            "Bleach Nced 25 Last Moment"
        );
        assert_eq!(clean_title("Movie.2020.1080p.BluRay.x264-GROUP"), "Movie");
        assert_eq!(clean_title("   "), "Unknown Title");
        assert_eq!(clean_title(""), "Unknown Title");
        assert_eq!(clean_title("Song (Live)"), "Song Live");
    }

    #[test]
    fn clean_season_name_cases() {
        assert_eq!(
            clean_season_name("Archer Season 6  (1080p x265 Joy)"),
            "Archer Season 6"
        );
        assert_eq!(
            clean_season_name("2 - Saga de Piccolo Jr"),
            "2 Saga De Piccolo Jr"
        );
        assert_eq!(clean_season_name("Season 2.5 OVA"), "Season 2 5 Ova");
    }

    #[test]
    fn strip_leading_bracket_tags_cases() {
        assert_eq!(
            strip_leading_bracket_tags("[Judas] Bleach - 257"),
            "Bleach - 257"
        );
        assert_eq!(
            strip_leading_bracket_tags("[Group][1080p] Show - 01"),
            "Show - 01"
        );
        assert_eq!(strip_leading_bracket_tags("Show"), "Show");
        assert_eq!(strip_leading_bracket_tags("[Judas]"), "");
        assert_eq!(strip_leading_bracket_tags("(Round) Tag Show"), "Tag Show");
    }

    #[test]
    fn extras_file_classifier_matches_java_order() {
        assert!(is_extras_file("Bleach TYBW PV 01.mkv"));
        assert!(is_extras_file("Show NCED 12.mkv"));
        assert!(!is_extras_file("Show.S01E01.Interview.mkv"));
        assert!(is_extras_file("Show - 01 - Interview.mkv"));
        assert!(!is_extras_file("01 - Trailer.mkv"));
        assert!(!is_extras_file("Show - 6.mp4"));
        assert!(!is_extras_file(""));
    }

    // Season folder names and extraction
    #[test]
    fn season_folder_variants() {
        let s = names("episode.mkv", "TV Shows/My Show/Season 3/episode.mkv");
        assert_eq!(s.season, Some(3));
        assert_eq!(s.season_name, None);
        assert_eq!(s.detection_method.as_deref(), Some("PathStructure"));

        let s01 = names("episode.mkv", "TV Shows/My Show/S01/episode.mkv");
        assert_eq!(s01.season, Some(1));
        assert_eq!(s01.season_name, None);

        let t2 = names("episode.mkv", "TV Shows/My Show/T2/episode.mkv");
        assert_eq!(t2.season, Some(2));
        assert_eq!(t2.season_name, None);

        let bare = names("episode.mkv", "TV Shows/My Show/4/episode.mkv");
        assert_eq!(bare.season, Some(4));
        assert_eq!(bare.season_name, None);

        let temp = names("episode.mkv", "TV Shows/My Show/Temporada 3/episode.mkv");
        assert_eq!(temp.season, Some(3));
        assert_eq!(temp.season_name.as_deref(), Some("Temporada 3"));

        let series = names("episode.mkv", "TV Shows/My Show/Series 4/episode.mkv");
        assert_eq!(series.season, Some(4));
        assert_eq!(series.season_name.as_deref(), Some("Series 4"));

        let custom = names(
            "episode.mkv",
            "TV Shows/One Piece/2 - Saga de Piccolo Jr/episode.mkv",
        );
        assert_eq!(custom.season, Some(2));
        assert_eq!(custom.season_name.as_deref(), Some("2 Saga De Piccolo Jr"));

        let bracket = names(
            "episode.mkv",
            "TV Shows/One Piece/[1-7] Romance Dawn/episode.mkv",
        );
        assert_eq!(bracket.season, Some(1));
        assert_eq!(bracket.season_name.as_deref(), Some("1 7 Romance Dawn"));

        let season6 = names(
            "episode.mkv",
            "TV Shows/Archer/Archer Season 6 (1080p x265 Joy)/episode.mkv",
        );
        assert_eq!(season6.season, Some(6));
        assert_eq!(season6.season_name.as_deref(), Some("Archer Season 6"));
    }

    #[test]
    fn season_name_exclusions_in_detect() {
        let specials = names("episode.mkv", "TV Shows/My Show/Specials/episode.mkv");
        assert_eq!(specials.media_type, "episode");
        assert_eq!(specials.season, None);
        assert_eq!(specials.season_name.as_deref(), Some("Specials"));
    }

    #[test]
    fn fractional_season_folder_and_filename() {
        let r = names(
            "episode.mkv",
            "TV Shows/Blue Exorcist/Season 2.5 OVA/episode.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.season, Some(2));
        assert_eq!(r.season_suffix.as_deref(), Some("OVA"));
        assert_eq!(r.season_name.as_deref(), Some("Season 2 5 Ova"));

        let f = names(
            "Show Season 5.5.mkv",
            "Shows/Show/Season 5/Show Season 5.5.mkv",
        );
        assert_eq!(f.media_type, "episode");
        assert_eq!(f.season, Some(5));
        assert_eq!(f.episode, None);
        assert_eq!(f.season_suffix.as_deref(), Some("part5"));
        assert_eq!(f.detection_method.as_deref(), Some("FractionalSeason"));

        let o = names(
            "Show Season 2.5 OVA.mkv",
            "Shows/Show/Season 2/Show Season 2.5 OVA.mkv",
        );
        assert_eq!(o.season, Some(2));
        assert_eq!(o.season_suffix.as_deref(), Some("OVA"));
    }

    #[test]
    fn s1_mp4_and_shinden_folders() {
        let s1 = names(
            "some_episode.mp4",
            "TV Shows/Naruto Kai/S1 MP4/some_episode.mp4",
        );
        assert_eq!(s1.media_type, "episode");
        assert_eq!(s1.season, Some(1));

        let shinden = names(
            "some_episode.mkv",
            "TV Shows/Naruto Kai/Shinden 1 - Itachi Shinden - Book of Light and Darkness/some_episode.mkv",
        );
        assert_eq!(shinden.media_type, "episode");
        assert_eq!(shinden.season, Some(1));
    }

    #[test]
    fn folder_context_extras_and_season_defaults() {
        let family = names(
            "S01E01.mp4",
            "TV Shows/Family Guy The Complete Seasons 1-19 (1999-)/Season 1/S01E01.mp4",
        );
        assert_eq!(family.media_type, "episode");
        assert_eq!(family.season, Some(1));
        assert_eq!(family.episode, Some(1));
        assert_eq!(family.show_name.as_deref(), Some("Family Guy The"));
        assert!((family.confidence - 1.0).abs() < 1e-9);

        let extras = names(
            "Family Guy - Something Something Dark Side.mp4",
            "TV Shows/Family Guy The Complete Seasons 1-19 (1999-)/DVD Extras/Family Guy - Something Something Dark Side.mp4",
        );
        assert_eq!(extras.media_type, "episode");
        assert_eq!(extras.show_name.as_deref(), Some("Family Guy The"));
        assert_eq!(extras.season, None);
        assert_eq!(extras.content_type.as_deref(), Some("extra"));
        assert_eq!(extras.detection_method.as_deref(), Some("ExtrasContent"));

        let movie = names(
            "Family Guy The Movie.mp4",
            "TV Shows/Family Guy The Complete Seasons 1-19 (1999-)/Movies/Family Guy The Movie.mp4",
        );
        assert_eq!(movie.media_type, "movie");
        assert_eq!(movie.show_name.as_deref(), Some("Family Guy The"));

        let standalone = names(
            "Family Guy - Star Wars Parody.mp4",
            "TV Shows/Family Guy The Complete Seasons 1-19 (1999-)/Family Guy - Star Wars Parody.mp4",
        );
        assert_eq!(standalone.media_type, "episode");
        assert!(standalone.season.is_some());
        assert_eq!(standalone.show_name.as_deref(), Some("Family Guy The"));

        let vol = names(
            "some_episode.mkv",
            "TV Shows/Show/Vol. 2 Extras/some_episode.mkv",
        );
        assert_eq!(vol.media_type, "episode");
        assert_eq!(vol.season, None);
        assert_eq!(vol.content_type.as_deref(), Some("extra"));

        let collection = names(
            "Random Episode.mkv",
            "TV Shows/Family Guy Season 1 to 19 Including the Movie and DVD Extras Complete Collection [NVEnc H265 1080p][AAC 6Ch]/DVD Extras Vol. 1 - Vol. 7/Vol. 2 Extras/Random Episode.mkv",
        );
        assert_eq!(collection.media_type, "episode");
        assert_eq!(collection.season, None);
        assert_eq!(collection.content_type.as_deref(), Some("extra"));
    }

    #[test]
    fn root_episode_paths_and_specials_fallback() {
        let root = names("episode.mp4", "Show/episode.mp4");
        assert_eq!(root.media_type, "episode");
        assert_eq!(root.season, None);

        let plain = names("Something.mp4", "TV Shows/Show/DVD Extras/Something.mp4");
        assert_eq!(plain.media_type, "episode");
        assert_eq!(plain.season, None);
        assert_eq!(plain.content_type.as_deref(), Some("extra"));

        let special = names(
            "Show - 01 - Holiday.mkv",
            "My Anime/My Show/Specials/Show - 01 - Holiday.mkv",
        );
        assert_eq!(special.media_type, "episode");
        assert_eq!(special.season, Some(0));
        assert_eq!(special.episode, Some(1));
        assert_eq!(special.show_name.as_deref(), Some("My Show"));
        assert_eq!(special.title.as_deref(), Some("Holiday"));
    }

    #[test]
    fn movie_folder_and_year_parity_quirks() {
        let r = names(
            "Blade.Runner.2049.(2017).1080p.BluRay.x264-GROUP.mkv",
            "Movies/Blade.Runner.2049.(2017).1080p.BluRay.x264-GROUP.mkv",
        );
        assert_eq!(r.media_type, "movie");
        assert_eq!(r.title.as_deref(), Some("Blade Runner"));
        assert_eq!(r.year, Some(2049));
        assert_eq!(r.show_name.as_deref(), Some("Unknown Show"));

        let m2 = names(
            "Ocean's Eleven (2001).mkv",
            "Movies/Ocean's Eleven (2001).mkv",
        );
        assert_eq!(m2.media_type, "movie");
        assert_eq!(m2.title.as_deref(), Some("Ocean's Eleven"));
        assert_eq!(m2.year, Some(2001));
        assert_eq!(m2.show_name.as_deref(), Some("Unknown Show"));
        assert_eq!(m2.confidence, 0.9);
    }

    // Official SmartNamingServiceTest scenarios
    #[test]
    fn trailer_park_boys_scenarios() {
        let ep = names(
            "S01E01.mp4",
            "TV Shows/Trailer Park Boys S01-S12 (1999-) + Movies + Spinoffs/Trailer Park Boys S01 (360p re-dvdrip)/S01E01.mp4",
        );
        assert_eq!(ep.media_type, "episode");
        assert_eq!(ep.show_name.as_deref(), Some("Trailer Park Boys"));
        assert_eq!(ep.season, Some(1));
        assert_eq!(ep.episode, Some(1));

        let m = names(
            "Trailer Park Boys S06M01 The Movie (2006 360p re-blurip).mp4",
            "TV Shows/Trailer Park Boys S01-S12 (1999-) + Movies + Spinoffs/Trailer Park Boys S06M01 The Movie (2006 360p re-blurip).mp4",
        );
        assert_eq!(m.media_type, "movie");
        assert_eq!(m.show_name.as_deref(), Some("Trailer Park Boys"));
        assert_eq!(m.season, Some(6));
        assert_eq!(m.content_type.as_deref(), Some("movie"));
        assert_eq!(m.detection_method.as_deref(), Some("SxxMxx"));

        let xtras = names(
            "Trailer Park Boys - Live in Dublin (2014).mp4",
            "TV Shows/Trailer Park Boys S01-S12 (1999-) + Movies + Spinoffs/Xtras/Trailer Park Boys - Live in Dublin (2014).mp4",
        );
        assert_eq!(xtras.show_name.as_deref(), Some("Trailer Park Boys"));
        assert_eq!(xtras.media_type, "episode");
        assert_eq!(xtras.season, None);
        assert_eq!(xtras.content_type.as_deref(), Some("extra"));

        let x01 = names(
            "Trailer Park Boys S10X01 Out of the Park Europe (2016-).mp4",
            "TV Shows/Trailer Park Boys S01-S12 (1999-) + Movies + Spinoffs/Trailer Park Boys S10X01 Out of the Park Europe (2016-).mp4",
        );
        assert_eq!(x01.show_name.as_deref(), Some("Trailer Park Boys"));
        assert_eq!(x01.season, Some(10));
        assert_eq!(x01.episode, Some(0));
        assert_eq!(x01.content_type.as_deref(), Some("special"));
        assert_eq!(x01.detection_method.as_deref(), Some("SxxN"));

        let s00 = names(
            "Trailer Park Boys S00M01 (1999 360p re-dvdrip).mp4",
            "TV Shows/Trailer Park Boys S01-S12 (1999-) + Movies + Spinoffs/Trailer Park Boys S00M01 (1999 360p re-dvdrip).mp4",
        );
        assert_eq!(s00.media_type, "movie");
        assert_eq!(s00.show_name.as_deref(), Some("Trailer Park Boys"));
        assert_eq!(s00.season, Some(0));
        assert_eq!(s00.content_type.as_deref(), Some("movie"));
    }

    #[test]
    fn kaiju_title_ending_in_number_and_absolute_remap() {
        let k = names(
            "Kaiju No. 8 - 013 - Kaiju Weapon.mkv",
            "TV Shows/Kaiju No 8/Season 2/Kaiju No. 8 - 013 - Kaiju Weapon.mkv",
        );
        assert_eq!(k.media_type, "episode");
        assert_eq!(k.season, Some(2));
        assert_eq!(k.episode, Some(13));
        assert_eq!(k.detection_method.as_deref(), Some("PathStructure"));
        assert!(is_sibling_inference_eligible(
            k.detection_method.as_deref().unwrap()
        ));

        let provider = MapProvider(lengths(&[25, 25]));
        let remapped = detect_smart_names(
            None,
            "My Show - 026 - Big Fight.mkv",
            "TV Shows/My Show/Season 2/My Show - 026 - Big Fight.mkv",
            &RawNamingHints::default(),
            Some(&provider),
        );
        assert_eq!(remapped.season, Some(2));
        assert_eq!(remapped.episode, Some(1));
        assert_eq!(
            remapped.detection_method.as_deref(),
            Some("PathStructure+Absolute")
        );

        let no_provider = names(
            "Shangri-La Frontier - 026 - Half-Naked Birdman And The Gang In Golem Paradise.mkv",
            "TV Shows/Shangri-La Frontier/Season 2/Shangri-La Frontier - 026 - Half-Naked Birdman And The Gang In Golem Paradise.mkv",
        );
        assert_eq!(no_provider.season, Some(2));
        assert_eq!(no_provider.episode, Some(26));
    }

    #[test]
    fn bonus_and_extras_override_rules() {
        let r = names(
            "Show.S01E02.Featurette.mkv",
            "Shows/Show/Season 1/Extras/Show.S01E02.Featurette.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.season, Some(1));
        assert_eq!(r.episode, Some(2));
        assert_eq!(r.content_type.as_deref(), Some("extra"));
        assert_eq!(r.title.as_deref(), Some("Show.S01E02.Featurette"));

        let ova = names("Show OVA 02.mkv", "Shows/Show/Show OVA 02.mkv");
        assert_eq!(ova.media_type, "episode");
        assert_eq!(ova.episode, Some(2));
        assert_eq!(ova.season, None);
        assert_eq!(ova.content_type.as_deref(), Some("extra"));
        assert_eq!(ova.season_suffix, None);
        assert_eq!(ova.show_name.as_deref(), Some("Unknown Show"));

        let glued = names(
            "One Punch Man - Ova1.mkv",
            "TV Shows/One Punch Man/Season 1/OVA & OAD/One Punch Man - Ova1.mkv",
        );
        assert_eq!(glued.content_type.as_deref(), Some("extra"));

        let zero_padded = names(
            "Show - OVA01.mkv",
            "TV Shows/Show/Season 1/Show - OVA01.mkv",
        );
        assert_eq!(zero_padded.content_type.as_deref(), Some("extra"));

        let separated = names(
            "One Punch Man S2 OVA - 01.mkv",
            "TV Shows/One Punch Man/Season 2/OVA/One Punch Man S2 OVA - 01.mkv",
        );
        assert_eq!(separated.content_type.as_deref(), Some("extra"));

        let ovation = names(
            "Ovation - 01.mkv",
            "TV Shows/Ovation/Season 1/Ovation - 01.mkv",
        );
        assert_ne!(ovation.content_type.as_deref(), Some("extra"));
    }

    #[test]
    fn extras_folder_simple_and_dash_patterns() {
        let r = names("Show - 6.mp4", "TV Shows/Show/Extras/Show - 6.mp4");
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.content_type.as_deref(), Some("extra"));
        assert_eq!(r.season, None);

        let family = names(
            "Family Guy - Vol. 1 Disk 1 - Extra 6.mp4",
            "TV Shows/Family Guy Season 1 to 19 Including the Movie and DVD Extras Complete Collection [NVEnc H265 1080p][AAC 6Ch]/DVD Extras Vol. 1 - Vol. 7/Vol. 1 Extras/Family Guy - Vol. 1 Disk 1 - Extra 6.mp4",
        );
        assert_eq!(family.media_type, "episode");
        assert_eq!(family.content_type.as_deref(), Some("extra"));

        let bts = names(
            "Extra 6.mp4",
            "TV Shows/Show/Season 1/Behind the Scenes/Extra 6.mp4",
        );
        assert_eq!(bts.media_type, "episode");
        assert_eq!(bts.content_type.as_deref(), Some("extra"));
        assert_eq!(bts.season, Some(1));
        assert_eq!(bts.episode, Some(6));
        assert_eq!(
            bts.detection_method.as_deref(),
            Some("SimpleNumber+PathSeason")
        );
    }

    #[test]
    fn leading_bracket_titles_in_subfolders() {
        let r = names(
            "[Judas] Bleach - 257.mkv",
            "TV Shows/Bleach (2004) [tmdbid-30984]/Season 1/Bleach 252-279 [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs]/[Judas] Bleach - 257.mkv",
        );
        assert_eq!(r.title.as_deref(), Some("Bleach - 257"));
        assert_eq!(r.show_name.as_deref(), Some("Bleach"));
        assert_eq!(r.provider_tmdb_id, Some(30984));

        let f = names(
            "[Judas] Bleach - NCED 25 - Last Moment.mkv",
            "TV Shows/Bleach (2004) [tmdbid-30984]/Season 1/Bleach 280-308 [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs]/Extras/[Judas] Bleach - NCED 25 - Last Moment.mkv",
        );
        assert_eq!(f.title.as_deref(), Some("Bleach - NCED 25 - Last Moment"));
        assert_eq!(f.content_type.as_deref(), Some("extra"));
        assert_eq!(
            f.detection_method.as_deref(),
            Some("ExtrasKeyword+PathSeason")
        );
    }

    // Episode detection branches in order
    #[test]
    fn sxxexx_confidence_reasoning_and_method() {
        let r = names(
            "Show.Name.S02E05.1080p.WEB-DL.x264-GRP.mkv",
            "TV Shows/Show Name/Season 2/Show.Name.S02E05.1080p.WEB-DL.x264-GRP.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.season, Some(2));
        assert_eq!(r.episode, Some(5));
        assert_eq!(r.show_name.as_deref(), Some("Show Name"));
        assert_eq!(r.title, None);
        assert_eq!(r.season_name, None);
        assert_eq!(r.folder, None);
        assert_eq!(r.content_type, None);
        assert_eq!(r.detection_method.as_deref(), Some("SxxExx"));
        assert_eq!(r.confidence, 1.0);
        let reasoning = r.reasoning.as_deref().unwrap();
        assert!(reasoning.contains("Directory hint: TV Show (+3.0); "));
        assert!(reasoning.contains("Episode pattern found (+1.5); "));
        assert!(reasoning.contains("Season folder structure (+1.2); "));
        assert!(reasoning.contains("Movie quality indicator (+0.2); "));
        assert!(reasoning.contains("Episode pattern: SxxExx; "));
        assert!(reasoning.contains("Season folder detected; "));
    }

    #[test]
    fn xxy_episode_branch() {
        let r = names(
            "The.Show.1x03.The.Pilot.mkv",
            "The Show/Season 1/The.Show.1x03.The.Pilot.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!((r.season, r.episode), (Some(1), Some(3)));
        assert_eq!(r.show_name.as_deref(), Some("The Show"));
        assert_eq!(r.title.as_deref(), Some("The Pilot"));
        assert_eq!(r.detection_method.as_deref(), Some("XxY"));
        assert_eq!(r.confidence, 1.0);
    }

    #[test]
    fn temporada_cap_and_spanish_branches() {
        let r = names(
            "Mi Serie Temporada 2 Capitulo 3 El Inicio.mkv",
            "Anime/Mi Serie/Mi Serie Temporada 2 Capitulo 3 El Inicio.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.season, Some(2));
        assert_eq!(r.episode, Some(3));
        assert_eq!(r.show_name.as_deref(), Some("Mi Serie"));
        assert_eq!(r.title.as_deref(), Some("El Inicio"));
        assert_eq!(r.detection_method.as_deref(), Some("TemporadaCap"));

        let dash = names(
            "Shingeki no kyojin 2 - Cap 1 audio latino.mp4",
            "Anime/Shingeki no kyojin 2 - Cap 1 audio latino.mp4",
        );
        assert_eq!(dash.media_type, "episode");
        assert_eq!(dash.season, Some(2));
        assert_eq!(dash.episode, Some(1));
        assert_eq!(dash.show_name.as_deref(), Some("Shingeki no kyojin"));
        // "latino" is a RELEASE_TERM, so cleanTitle cuts everything from it.
        assert_eq!(dash.title.as_deref(), Some("Audio"));
        assert_eq!(dash.detection_method.as_deref(), Some("SeasonCapDash"));

        let cap = names(
            "Mi Show Cap 4 La Noche.mkv",
            "TV Shows/Mi Show/Season 1/Mi Show Cap 4 La Noche.mkv",
        );
        assert_eq!(cap.episode, Some(4));
        assert_eq!(cap.season, Some(1));
        assert_eq!(cap.title.as_deref(), Some("La Noche"));
        assert_eq!(cap.detection_method.as_deref(), Some("CapOnly+PathSeason"));
        assert_eq!(cap.confidence, 1.0);
    }

    #[test]
    fn episode_only_e_only_and_sp_branches() {
        let ep = names(
            "My Show Episode 03 The Beginning.mkv",
            "TV Shows/My Show/Season 1/My Show Episode 03 The Beginning.mkv",
        );
        assert_eq!(ep.media_type, "episode");
        assert_eq!(ep.season, Some(1));
        assert_eq!(ep.episode, Some(3));
        assert_eq!(
            ep.detection_method.as_deref(),
            Some("EpisodeOnly+PathSeason")
        );
        assert_eq!(ep.title.as_deref(), Some("The Beginning"));

        let e = names(
            "[Group] My Show E02 The Return.mkv",
            "TV Shows/My Show/Season 1/[Group] My Show E02 The Return.mkv",
        );
        assert_eq!(e.media_type, "episode");
        assert_eq!(e.season, Some(1));
        assert_eq!(e.episode, Some(2));
        assert_eq!(e.title.as_deref(), Some("The Return"));
        assert_eq!(e.detection_method.as_deref(), Some("EOnly+PathSeason"));

        let sp = names(
            "Show SP01 Holiday.mkv",
            "TV Shows/My Show/Show SP01 Holiday.mkv",
        );
        assert_eq!(sp.media_type, "episode");
        assert_eq!(sp.season, Some(0));
        assert_eq!(sp.episode, Some(1));
        assert_eq!(sp.show_name.as_deref(), Some("My Show"));
        assert_eq!(sp.title.as_deref(), Some("Holiday"));
        assert_eq!(sp.detection_method.as_deref(), Some("SP"));
    }

    #[test]
    fn one_pace_dash_bare_simple_and_show_dash() {
        let one_pace = names(
            "[Reaktor][02] Skypiea 02.mkv",
            "Anime/One Pace/[Reaktor][02] Skypiea 02.mkv",
        );
        assert_eq!(one_pace.media_type, "episode");
        assert_eq!(one_pace.season, Some(2));
        assert_eq!(one_pace.episode, Some(2));
        assert_eq!(one_pace.title.as_deref(), Some("Skypiea"));
        assert_eq!(one_pace.detection_method.as_deref(), Some("OnePace"));

        let dash = names(
            "03 - The Third Episode.mkv",
            "TV Shows/My Show/Season 1/03 - The Third Episode.mkv",
        );
        assert_eq!(dash.season, Some(1));
        assert_eq!(dash.episode, Some(3));
        assert_eq!(dash.title.as_deref(), Some("The Third Episode"));
        assert_eq!(dash.detection_method.as_deref(), Some("PathStructure"));

        let bare = names("01.mkv", "01.mkv");
        assert_eq!(bare.media_type, "episode");
        assert_eq!(bare.episode, Some(1));
        assert_eq!(bare.season, None);
        assert_eq!(bare.detection_method.as_deref(), Some("BareNumber"));

        let simple = names("My Show 07 The Title.mkv", "My Show 07 The Title.mkv");
        assert_eq!(simple.media_type, "episode");
        assert_eq!(simple.episode, Some(7));
        assert_eq!(simple.title.as_deref(), Some("The Title"));
        assert_eq!(simple.detection_method.as_deref(), Some("SimpleNumber"));

        let show_dash = names("Naruto 153 - The Title", "Anime/Naruto 153 - The Title");
        assert_eq!(show_dash.media_type, "episode");
        assert_eq!(show_dash.episode, Some(153));
        assert_eq!(show_dash.show_name.as_deref(), Some("Naruto"));
        assert_eq!(show_dash.title.as_deref(), Some("The Title"));
        assert_eq!(
            show_dash.detection_method.as_deref(),
            Some("ShowNumberDash")
        );
    }

    #[test]
    fn dash_trailing_overrides_show_title_number() {
        // Mirrors SmartNamingServiceTest.testTitleEndingInNumberDoesNotOverrideDashEpisode.
        let r = names(
            "Kaiju No. 8 - 013 - Kaiju Weapon.mkv",
            "TV Shows/Kaiju No 8/Season 2/Kaiju No. 8 - 013 - Kaiju Weapon.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.season, Some(2));
        assert_eq!(r.episode, Some(13));
        assert_eq!(r.title.as_deref(), Some("Kaiju Weapon"));
        assert!(
            is_sibling_inference_eligible(r.detection_method.as_deref().unwrap_or("")),
            "detection must stay eligible for absolute-number remapping, got: {:?}",
            r.detection_method
        );
    }

    #[test]
    fn extras_keyword_branch_sets_episode_zero() {
        let r = names(
            "Bleach TYBW PV 01.mkv",
            "TV Shows/Bleach/Season 2/Bleach TYBW PV 01.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.episode, Some(0));
        assert_eq!(r.season, Some(2));
        assert_eq!(r.content_type.as_deref(), Some("extra"));
        assert_eq!(
            r.detection_method.as_deref(),
            Some("ExtrasKeyword+PathSeason")
        );
    }

    #[test]
    fn flat_structure_and_default_season_branches() {
        let flat = names("file.mkv", "TV Shows/My Show/file.mkv");
        assert_eq!(flat.media_type, "episode");
        assert_eq!(flat.season, Some(1));
        assert_eq!(flat.show_name.as_deref(), Some("My Show"));
        assert_eq!(
            flat.detection_method.as_deref(),
            Some("PathStructureDefault")
        );
        assert_eq!(flat.title.as_deref(), Some("File"));
        assert_eq!(flat.content_type, None);

        let root = names("random.mkv", "random.mkv");
        assert_eq!(root.media_type, "episode");
        assert_eq!(root.season, None);
        assert_eq!(root.show_name.as_deref(), Some("Unknown Show"));
        assert_eq!(root.title.as_deref(), Some("Random"));
        assert_eq!(root.confidence, 0.0);
        assert!(
            root.reasoning
                .as_deref()
                .unwrap()
                .starts_with("Media Type: ")
        );
    }

    // media type / technical analysis / raw hints
    #[test]
    fn media_type_scores_and_tech_metadata() {
        let plain = names("Clip.mkv", "Incoming/Clip.mkv");
        assert_eq!(plain.media_type, "episode");
        assert_eq!(plain.confidence, 0.0);

        let info = MediaTechInfo {
            duration_seconds: 7200,
            width: 1920,
            height: 1080,
            bitrate: 5_000_000,
            aspect_ratio: Some("16:9".to_string()),
            has_multiple_audio_tracks: true,
            has_embedded_subtitles: false,
        };
        let movie = detect_smart_names(
            Some(&info),
            "Clip.mkv",
            "Incoming/Clip.mkv",
            &RawNamingHints::default(),
            None,
        );
        assert_eq!(movie.media_type, "movie");
        assert!((movie.confidence - 0.868_181_8).abs() < 1e-6);
        let reasoning = movie.reasoning.as_deref().unwrap();
        assert!(reasoning.contains("Duration suggests movie (+0.3); "));
        assert!(reasoning.contains("Multiple audio tracks (+0.1 movie); "));
        assert!(reasoning.contains("Widescreen format (+0.05 movie); "));
        assert!(reasoning.contains("Duration matches movie pattern; "));

        let overlapping = MediaTechInfo {
            duration_seconds: 4000,
            width: 1920,
            height: 1080,
            bitrate: 0,
            aspect_ratio: None,
            has_multiple_audio_tracks: false,
            has_embedded_subtitles: false,
        };
        let both = detect_smart_names(
            Some(&overlapping),
            "Clip.mkv",
            "Incoming/Clip.mkv",
            &RawNamingHints::default(),
            None,
        );
        assert_eq!(both.media_type, "movie");
        assert!(
            both.reasoning
                .as_deref()
                .unwrap()
                .contains("Overlapping duration, slightly long (+0.1 movie); ")
        );
    }

    #[test]
    fn raw_hints_and_media_type_hint_priority() {
        let raw = RawNamingHints {
            raw_media_type: Some("episode".to_string()),
            raw_show_name: Some("Override Show".to_string()),
            raw_title: Some("Ignored".to_string()),
            raw_season: None,
            raw_episode: None,
            raw_year: Some(1999),
        };
        let r = detect_smart_names(None, "Movie.mkv", "Movies/Movie.mkv", &raw, None);
        assert_eq!(r.year, Some(1999));
        assert_eq!(r.show_name.as_deref(), Some("Override Show"));
        assert_eq!(r.media_type, "movie");
        assert_eq!(r.detection_method, None);

        let raw_ep = RawNamingHints {
            raw_media_type: Some("episode".to_string()),
            ..RawNamingHints::default()
        };
        let e = detect_smart_names(None, "Clip.mkv", "Incoming/Clip.mkv", &raw_ep, None);
        assert_eq!(e.media_type, "episode");
        assert!((e.confidence - 0.8).abs() < 1e-9);
        assert!(
            e.reasoning
                .as_deref()
                .unwrap()
                .contains("Raw detection: episode (+0.4); ")
        );
    }

    // resolveAbsoluteNumber and eligibility
    #[test]
    fn absolute_number_resolution_matches_java_tests() {
        let l = lengths(&[25, 25]);
        assert_eq!(resolve_absolute_number(2, 26, Some(&l)), Some((2, 1)));
        assert_eq!(resolve_absolute_number(2, 50, Some(&l)), Some((2, 25)));
        assert_eq!(resolve_absolute_number(1, 1, Some(&l)), None);
        assert_eq!(resolve_absolute_number(1, 25, Some(&l)), None);
        assert_eq!(resolve_absolute_number(2, 5, Some(&l)), None);
        assert_eq!(resolve_absolute_number(2, 25, Some(&l)), None);
        assert_eq!(resolve_absolute_number(1, 26, Some(&l)), None);
        assert_eq!(resolve_absolute_number(2, 51, Some(&l)), None);
        assert_eq!(resolve_absolute_number(3, 60, Some(&l)), None);

        let empty = BTreeMap::new();
        assert_eq!(resolve_absolute_number(2, 26, Some(&empty)), None);
        assert_eq!(resolve_absolute_number(2, 26, None), None);
        let mut gapped = BTreeMap::new();
        gapped.insert(1, 25);
        gapped.insert(3, 10);
        assert_eq!(resolve_absolute_number(2, 26, Some(&gapped)), None);
        assert_eq!(
            resolve_absolute_number(2, 26, Some(&lengths(&[25, 0]))),
            None
        );
        assert_eq!(resolve_absolute_number(0, 26, Some(&l)), None);
        assert_eq!(resolve_absolute_number(2, 0, Some(&l)), None);
    }

    #[test]
    fn bare_number_method_and_sibling_eligibility() {
        for method in [
            "ShowNumberDash",
            "DashNumber",
            "BareNumber",
            "SimpleNumber",
            "EpisodeOnly",
            "EOnly",
            "CapOnly",
            "PathStructure",
        ] {
            assert!(is_bare_number_method(method), "{method}");
            assert!(is_sibling_inference_eligible(method), "{method}");
        }
        assert!(is_bare_number_method("DashNumber+PathSeason"));
        assert!(!is_bare_number_method("PathStructure+PathSeason"));
        assert!(!is_bare_number_method("DashTrailingNumber"));
        assert!(!is_bare_number_method("SxxExx"));
        assert!(!is_sibling_inference_eligible("PathStructure+Absolute"));
        assert!(!is_sibling_inference_eligible("SxxExx"));
    }

    #[test]
    fn ova_markers_with_glued_numbers_and_word_boundaries() {
        assert!(has_bonus_content("One Punch Man - Ova1.mkv"));
        assert!(has_bonus_content("Show - OVA01.mkv"));
        assert!(has_bonus_content("One Punch Man S2 OVA - 01.mkv"));
        assert!(has_bonus_content("Show OAD 2.mkv"));
        assert!(has_bonus_content("Show OAV.mkv"));
        assert!(!has_bonus_content("Ovation - 01.mkv"));
        assert!(!has_bonus_content("novacaine.mkv"));
        let r = names(
            "Ovation - 01.mkv",
            "TV Shows/Ovation/Season 1/Ovation - 01.mkv",
        );
        assert_eq!(r.media_type, "episode");
        assert_eq!(r.episode, Some(1));
        assert_eq!(r.season, Some(1));
        assert_eq!(r.detection_method.as_deref(), Some("PathStructure"));
    }

    #[test]
    fn movie_quality_indicator_detection_in_tech() {
        let tech = analyze_technical_metadata(None, "Movie.BluRay.2020.mkv");
        assert!(tech.has_movie_quality_indicator);
        let tech2 = analyze_technical_metadata(None, "Movie.bluray-2020.mkv");
        assert!(!tech2.has_movie_quality_indicator);
        let tech3 = analyze_technical_metadata(None, "Movie [imax] 2020.mkv");
        assert!(tech3.has_movie_quality_indicator);
        let tech4 = analyze_technical_metadata(None, "Movie (yify) 2020.mkv");
        assert!(tech4.has_movie_quality_indicator);
    }

    #[test]
    fn provider_hint_parse_last_value_wins_and_invalid_ignored() {
        let h = parse_provider_hint("{tmdb-1} {tmdb-2} {imdb-tt123456} {imdb-tt999999}").unwrap();
        assert_eq!(h.tmdb_id, Some(2));
        assert_eq!(h.imdb_id.as_deref(), Some("tt999999"));
        let invalid = parse_provider_hint("{tmdb-1} {imdb-12345} {tvdb-7}").unwrap();
        assert_eq!(invalid.imdb_id, None);
        assert_eq!(invalid.tvdb_id, Some(7));
        assert_eq!(strip_provider_hint("Show {tmdb-1} [tvdb-2]"), "Show");
    }
}
