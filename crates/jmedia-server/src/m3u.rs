//! M3U playlist parser + HTTP fetch (port of `Services/M3uParserService.java`).

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use tracing::{debug, warn};

static EXTINF_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#EXTINF:(-?\d+)(.*)$").expect("valid EXTINF regex"));
static ATTR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(tvg-id|tvg-name|tvg-logo|group-title|tvg-country|tvg-language|radio|tvg-type|catchup|catchup-type|catchup-source|catchup-days|catchup-time|catchup-enable|catchup-correction|tvg-rec|timeshift)\s*=\s*"([^"]*)""#,
    )
    .expect("valid quoted attribute regex")
});
static ATTR_UNQUOTED_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(tvg-id|tvg-name|tvg-logo|group-title|tvg-country|tvg-language|radio|tvg-type|catchup|catchup-type|catchup-source|catchup-days|catchup-time|catchup-enable|catchup-correction|tvg-rec|timeshift)\s*=\s*([^\s,]+)",
    )
    .expect("valid unquoted attribute regex")
});

#[derive(Debug, Clone, Default)]
pub struct M3uEntry {
    pub name: Option<String>,
    pub stream_url: Option<String>,
    pub logo_url: Option<String>,
    pub group_title: Option<String>,
    /// All group-title memberships (semicolon-separated in the source).
    pub group_titles: Vec<String>,
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
    pub country: Option<String>,
    pub is_radio: bool,
    pub catchup_type: Option<String>,
    pub catchup_source: Option<String>,
    pub catchup_days: Option<i64>,
    pub catchup_correction_hours: Option<f64>,
    /// `catchup-enable="0"` explicitly disables the header default.
    pub catchup_enabled: Option<bool>,
    pub duration: f64,
}

impl M3uEntry {
    fn new() -> Self {
        Self {
            duration: -1.0,
            ..Default::default()
        }
    }
}

/// Extract a URL from a string that may contain extra text
/// (e.g. "United States https://...").
fn extract_url(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let mut idx = trimmed.find("http://");
    if idx.is_none() {
        idx = trimmed.find("https://");
    }
    if let Some(i) = idx
        && i > 0
    {
        return trimmed[i..].trim().to_string();
    }
    trimmed.to_string()
}

/// Fetch M3U content from a remote URL.
pub async fn fetch_m3u_content(url: &str) -> Result<String, String> {
    let url = extract_url(url);
    // Java HttpURLConnection follows up to 20 redirects by default.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(20))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .user_agent("Mozilla/5.0 JMedia-M3U-Parser")
        .build()
        .map_err(|e| {
            error_log_fetch(&url, &e.to_string());
            e.to_string()
        })?;
    let resp = client.get(&url).send().await.map_err(|e| {
        error_log_fetch(&url, &e.to_string());
        e.to_string()
    })?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        let msg = format!("HTTP {} when fetching M3U from {}", status.as_u16(), url);
        error_log_fetch(&url, &msg);
        return Err(msg);
    }
    let bytes = resp.bytes().await.map_err(|e| {
        error_log_fetch(&url, &e.to_string());
        e.to_string()
    })?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn error_log_fetch(url: &str, message: &str) {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "<invalid-url>".to_string());
    warn!("Failed to fetch M3U content from {}: {}", host, message);
}

/// Parse M3U text content into entries.
pub fn parse(m3u_content: Option<&str>) -> Vec<M3uEntry> {
    let Some(content) = m3u_content else {
        return Vec::new();
    };
    if content.trim().is_empty() {
        return Vec::new();
    }
    let mut entries: Vec<M3uEntry> = Vec::new();
    let mut pending: Option<M3uEntry> = None;
    let mut header_defaults = M3uEntry::new();
    let mut persistent_group: Option<String> = None;
    let mut pending_inherited_group: Option<String> = None;
    let mut pending_group_open = false;

    for raw_line in content.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("#EXTM3U") {
            continue;
        }
        if trimmed.len() > 7 && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"#EXTM3U") {
            parse_attributes(&mut header_defaults, &trimmed[7..]);
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("#EXTGRP:") {
            let value = value.trim();
            persistent_group = if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
            if let Some(p) = pending.as_mut()
                && pending_group_open
            {
                set_group_titles(p, persistent_group.as_deref());
                pending_group_open = false;
                pending_inherited_group = None;
            }
            continue;
        }
        if trimmed.starts_with("#EXTINF:") {
            let entry = parse_ext_inf(trimmed);
            let mut entry = entry;
            apply_header_defaults(&mut entry, &header_defaults);
            pending_group_open = entry.group_titles.is_empty();
            pending_inherited_group = if pending_group_open {
                persistent_group.clone()
            } else {
                None
            };
            pending = Some(entry);
        } else if !trimmed.starts_with('#')
            && let Some(mut entry) = pending.take()
        {
            if pending_group_open && let Some(inherited) = pending_inherited_group.as_deref() {
                set_group_titles(&mut entry, Some(inherited));
            }
            entry.stream_url = Some(trimmed.to_string());
            entries.push(entry);
            pending_group_open = false;
            pending_inherited_group = None;
        } else if !trimmed.starts_with('#') {
            // Standalone URL without #EXTINF metadata.
            let mut entry = M3uEntry::new();
            entry.stream_url = Some(trimmed.to_string());
            entry.name = Some(extract_name_from_url(trimmed));
            entries.push(entry);
        }
        // Other # lines (e.g. #EXTVLCOPT) are skipped.
    }
    entries
}

fn parse_ext_inf(line: &str) -> M3uEntry {
    let mut entry = M3uEntry::new();
    let Some(caps) = EXTINF_PATTERN.captures(line) else {
        entry.name = Some(line.to_string());
        return entry;
    };
    let duration_text = caps.get(1).map(|m| m.as_str()).unwrap_or("-1");
    entry.duration = match duration_text.parse::<f64>() {
        Ok(v) => v,
        Err(e) => {
            debug!(
                "M3U: could not parse EXTINF duration '{}': {}",
                duration_text, e
            );
            -1.0
        }
    };
    let remainder = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    if let Some(last_comma) = remainder.rfind(',') {
        let attrs = &remainder[..last_comma];
        entry.name = Some(remainder[last_comma + 1..].trim().to_string());
        parse_attributes(&mut entry, attrs);
    } else {
        entry.name = Some(remainder.trim().to_string());
    }
    entry
}

fn parse_attributes(entry: &mut M3uEntry, attrs: &str) {
    // First try quoted values.
    for caps in ATTR_PATTERN.captures_iter(attrs) {
        let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let value = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        apply_attribute(entry, key, value);
    }
    // Then try unquoted values for any remaining attributes.
    for caps in ATTR_UNQUOTED_PATTERN.captures_iter(attrs) {
        let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let value = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        if !is_attribute_set(entry, key) {
            apply_attribute(entry, key, value);
        }
    }
    if entry.country.as_deref().is_none_or(|c| c.trim().is_empty()) {
        entry.country = derive_country(entry.tvg_id.as_deref(), entry.group_title.as_deref());
    }
}

fn apply_attribute(entry: &mut M3uEntry, key: &str, value: &str) {
    match key {
        "tvg-id" => entry.tvg_id = Some(value.to_string()),
        "tvg-name" => entry.tvg_name = Some(value.to_string()),
        "tvg-logo" => entry.logo_url = Some(value.to_string()),
        "group-title" => set_group_titles(entry, Some(value)),
        "tvg-country" => entry.country = Some(value.to_string()),
        "tvg-language" => {}
        "radio" => entry.is_radio = is_truthy(value),
        "tvg-type" => {
            if unquote(value).eq_ignore_ascii_case("radio") {
                entry.is_radio = true;
            }
        }
        "catchup" | "catchup-type" => entry.catchup_type = Some(unquote(value)),
        "catchup-source" => {
            entry.catchup_source = Some(unescape_ampersands(&unquote(value)));
        }
        "catchup-days" => entry.catchup_days = parse_integer(&unquote(value)),
        "catchup-correction" => {
            entry.catchup_correction_hours = parse_decimal(&unquote(value));
        }
        "catchup-time" => entry.catchup_days = days_from_seconds(&unquote(value)),
        "catchup-enable" => entry.catchup_enabled = Some(is_truthy(value)),
        "tvg-rec" => apply_tvg_rec(entry, value),
        "timeshift" => apply_timeshift(entry, value),
        _ => {}
    }
}

fn apply_header_defaults(entry: &mut M3uEntry, header: &M3uEntry) {
    if entry.catchup_type.is_none() {
        entry.catchup_type = header.catchup_type.clone();
    }
    if entry.catchup_source.is_none() {
        entry.catchup_source = header.catchup_source.clone();
    }
    if entry.catchup_days.is_none() {
        entry.catchup_days = header.catchup_days;
    }
    if entry.catchup_correction_hours.is_none() {
        entry.catchup_correction_hours = header.catchup_correction_hours;
    }
    if entry.catchup_enabled.is_none() {
        entry.catchup_enabled = header.catchup_enabled;
    }
}

fn apply_tvg_rec(entry: &mut M3uEntry, value: &str) {
    let Some(days) = parse_integer(&unquote(value)) else {
        return;
    };
    if days <= 0 {
        entry.catchup_enabled = Some(false);
    } else {
        entry.catchup_enabled = Some(true);
        if entry.catchup_days.is_none() {
            entry.catchup_days = Some(days);
        }
    }
}

fn apply_timeshift(entry: &mut M3uEntry, value: &str) {
    let Some(days) = parse_integer(&unquote(value)) else {
        return;
    };
    if days <= 0 {
        entry.catchup_enabled = Some(false);
    } else {
        entry.catchup_enabled = Some(true);
        if entry.catchup_days.is_none() {
            entry.catchup_days = Some(days);
        }
        if entry.catchup_type.is_none() {
            entry.catchup_type = Some("timeshift".to_string());
        }
    }
}

fn days_from_seconds(value: &str) -> Option<i64> {
    let seconds = parse_integer(value)?;
    if seconds <= 0 {
        Some(0)
    } else {
        Some(((seconds + 86_399) / 86_400).max(1))
    }
}

/// Digits-only parser; never throws and never logs for a bad M3U attribute.
fn parse_integer(value: &str) -> Option<i64> {
    let v = value.trim();
    if v.is_empty() || v.len() > 9 {
        return None;
    }
    if !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse::<i64>().ok()
}

/// Decimal parser for catchup-correction (e.g. -1, 0.5, +2).
fn parse_decimal(value: &str) -> Option<f64> {
    let v = value.trim();
    if v.is_empty() || v.len() > 12 {
        return None;
    }
    let mut dot = false;
    let mut digit = false;
    for (i, c) in v.chars().enumerate() {
        if i == 0 && (c == '+' || c == '-') {
            continue;
        }
        if c == '.' {
            if dot {
                return None;
            }
            dot = true;
        } else if c.is_ascii_digit() {
            digit = true;
        } else {
            return None;
        }
    }
    if digit { v.parse::<f64>().ok() } else { None }
}

/// Replaces the entry's memberships; the first one is the primary group.
fn set_group_titles(entry: &mut M3uEntry, value: Option<&str>) {
    entry.group_titles.clear();
    if let Some(value) = value {
        for part in value.split(';') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !entry.group_titles.iter().any(|g| g == trimmed) {
                entry.group_titles.push(trimmed.to_string());
            }
        }
    }
    entry.group_title = entry.group_titles.first().cloned();
}

/// M3U boolean attributes: "true", "1" or "yes" (quoted or not).
fn is_truthy(value: &str) -> bool {
    let v = unquote(value);
    v.eq_ignore_ascii_case("true") || v == "1" || v.eq_ignore_ascii_case("yes")
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Some playlists XML-escape the archive template's query separators.
fn unescape_ampersands(value: &str) -> String {
    value.replace("&amp;", "&")
}

fn is_attribute_set(entry: &M3uEntry, key: &str) -> bool {
    match key {
        "tvg-id" => entry.tvg_id.is_some(),
        "tvg-name" => entry.tvg_name.is_some(),
        "tvg-logo" => entry.logo_url.is_some(),
        "group-title" => entry.group_title.is_some(),
        "tvg-country" => entry.country.is_some(),
        "catchup" | "catchup-type" => entry.catchup_type.is_some(),
        "catchup-source" => entry.catchup_source.is_some(),
        "catchup-days" | "catchup-time" => entry.catchup_days.is_some(),
        "catchup-correction" => entry.catchup_correction_hours.is_some(),
        "catchup-enable" => entry.catchup_enabled.is_some(),
        "tvg-rec" => entry.catchup_enabled.is_some() || entry.catchup_days.is_some(),
        "timeshift" => entry.catchup_type.is_some() || entry.catchup_days.is_some(),
        _ => false,
    }
}

/// Derive country code from tvg-id (e.g. "ESPN.us" -> "us") or group-title.
fn derive_country(tvg_id: Option<&str>, group_title: Option<&str>) -> Option<String> {
    if let Some(tvg_id) = tvg_id
        && tvg_id.contains('.')
        && let Some(suffix) = tvg_id.rsplit('.').next()
        && suffix.chars().count() == 2
        && suffix == suffix.to_ascii_lowercase()
    {
        return Some(suffix.to_string());
    }
    if let Some(group_title) = group_title {
        let lower = group_title.to_lowercase();
        let checks: &[(&[&str], &str)] = &[
            (&["us ", "usa", "united states"], "us"),
            (&["uk ", "united kingdom", "british"], "uk"),
            (&["canada", "ca "], "ca"),
            (&["germany", "deutsch"], "de"),
            (&["france", "fran"], "fr"),
            (&["spain", "espa"], "es"),
            (&["italy", "itali"], "it"),
            (&["brazil", "brasil"], "br"),
            (&["japan", "jap"], "jp"),
            (&["korea", "korean"], "kr"),
        ];
        for (needles, code) in checks {
            if needles.iter().any(|n| lower.contains(n)) {
                return Some((*code).to_string());
            }
        }
    }
    None
}

/// Extract a display name from a URL by taking the last path segment.
fn extract_name_from_url(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        let path = parsed.path();
        let segment = path.rsplit('/').next().unwrap_or("");
        if !segment.is_empty() {
            let mut segment = segment;
            if let Some(dot) = segment.rfind('.')
                && dot > 0
            {
                segment = &segment[..dot];
            }
            return segment.replace(['-', '_'], " ");
        }
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_and_unquoted_attributes() {
        let content = r#"#EXTM3U
#EXTINF:-1 tvg-id="ESPN.us" tvg-name="ESPN" tvg-logo="http://img/e.png" group-title="Sports;News",ESPN HD
http://stream/espn
#EXTINF:-1 tvg-id=BBC.uk tvg-name=BBC group-title=UK radio=true,Radio One
http://stream/radio
"#;
        let entries = parse(Some(content));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name.as_deref(), Some("ESPN HD"));
        assert_eq!(entries[0].tvg_id.as_deref(), Some("ESPN.us"));
        assert_eq!(entries[0].country.as_deref(), Some("us"));
        assert_eq!(entries[0].group_titles, vec!["Sports", "News"]);
        assert_eq!(entries[0].group_title.as_deref(), Some("Sports"));
        assert_eq!(entries[0].stream_url.as_deref(), Some("http://stream/espn"));
        assert_eq!(entries[1].name.as_deref(), Some("Radio One"));
        assert!(entries[1].is_radio);
        assert_eq!(entries[1].tvg_id.as_deref(), Some("BBC.uk"));
        assert_eq!(entries[1].group_title.as_deref(), Some("UK"));
        // tvg-id "BBC.uk" sets country from suffix "uk" before group heuristics.
        assert_eq!(entries[1].country.as_deref(), Some("uk"));
    }

    #[test]
    fn header_catchup_defaults_and_overrides() {
        let content = r#"#EXTM3U catchup="default" catchup-days="14" catchup-correction="-1.5"
#EXTINF:-1 group-title="News",Plain
http://s/1
#EXTINF:-1 catchup-enable="0" group-title="News",Disabled
http://s/2
#EXTINF:-1 catchup-source="http://arch?start={start}&amp;utc={utc}" catchup-days="3" group-title="News",Override
http://s/3
"#;
        let entries = parse(Some(content));
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].catchup_type.as_deref(), Some("default"));
        assert_eq!(entries[0].catchup_days, Some(14));
        assert_eq!(entries[0].catchup_correction_hours, Some(-1.5));
        assert_eq!(entries[1].catchup_enabled, Some(false));
        assert_eq!(entries[2].catchup_days, Some(3));
        assert_eq!(
            entries[2].catchup_source.as_deref(),
            Some("http://arch?start={start}&utc={utc}")
        );
    }

    #[test]
    fn extgrp_persists_and_applies_to_pending() {
        let content = "#EXTM3U\n#EXTINF:-1,Ch A\n#EXTGRP:News\nhttp://s/a\n#EXTINF:-1,Ch B\nhttp://s/b\n#EXTINF:-1 group-title=\"Own\",Ch C\nhttp://s/c\n#EXTGRP:\n#EXTINF:-1,Ch D\nhttp://s/d\n";
        let entries = parse(Some(content));
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].group_title.as_deref(), Some("News"));
        assert_eq!(entries[1].group_title.as_deref(), Some("News"));
        assert_eq!(entries[2].group_title.as_deref(), Some("Own"));
        assert_eq!(entries[3].group_title, None);
    }

    #[test]
    fn legacy_catchup_attributes_and_standalone_url() {
        let content = "#EXTINF:-1 tvg-rec=\"0\" group-title=\"Movies\",Movie A\nhttp://s/a\n#EXTINF:-1 timeshift=\"2\" group-title=\"Movies\",Movie B\nhttp://s/b\n#EXTINF:-1 catchup-time=\"172800\" group-title=\"Movies\",Movie C\nhttp://s/c\nhttp://host/stand-alone_file.ts\n";
        let entries = parse(Some(content));
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].catchup_enabled, Some(false));
        assert_eq!(entries[1].catchup_enabled, Some(true));
        assert_eq!(entries[1].catchup_days, Some(2));
        assert_eq!(entries[1].catchup_type.as_deref(), Some("timeshift"));
        assert_eq!(entries[2].catchup_days, Some(2));
        assert_eq!(
            entries[3].stream_url.as_deref(),
            Some("http://host/stand-alone_file.ts")
        );
        assert_eq!(entries[3].name.as_deref(), Some("stand alone file"));
    }

    #[test]
    fn rejects_bad_attributes_and_derives_country_from_group() {
        let content = "#EXTINF:-1 catchup-days=\"abc\" catchup-correction=\"1.2.3\" group-title=\"United States News\" tvg-type=\"radio\",Ch\nhttp://s/x\n";
        let entries = parse(Some(content));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].catchup_days, None);
        assert_eq!(entries[0].catchup_correction_hours, None);
        assert!(entries[0].is_radio);
        assert_eq!(entries[0].country.as_deref(), Some("us"));
    }

    #[test]
    fn non_ascii_non_header_line_does_not_panic() {
        let entries = parse(Some("éééééééé\n#EXTM3U\n"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name.as_deref(), Some("éééééééé"));
    }
}
