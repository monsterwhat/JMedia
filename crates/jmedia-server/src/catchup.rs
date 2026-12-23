//! Catch-up / timeshift URL construction
//! (port of `Services/CatchupService.java`).

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Timelike, Utc};
use jmedia_db::iptv_repo::LiveChannelRow;
use regex::Regex;
use tracing::{debug, warn};

const DEFAULT_DAYS: i64 = 7;
const MAX_DURATION_MINUTES: i64 = 24 * 60;
const ARCHIVE_GRACE_SECONDS: i64 = 3600;

static XC_LIVE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(https?://[^/]+)/(?:live|movie|series)/([^/]+)/([^/]+)/([^/.?]+)(\.[^/?]+)?(?:\?.*)?$",
    )
    .expect("valid xc live path regex")
});
static PHP_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{\((b|e)\)([^}]+)\}").expect("valid php date regex"));
static DURATION_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$?\{duration(?::(\d+))?\}").expect("valid duration token regex")
});
static OFFSET_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$?\{offset(?::(\d+))?\}").expect("valid offset token regex"));
static TIME_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$?\{(start|utc|end|utcend|timestamp|now|lutc|current_utc)(?::([^}]+))?\}")
        .expect("valid time token regex")
});
static LIVE_CREDENTIALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https?://[^/]+/(?:live|movie|series)/([^/]+)/([^/]+)/")
        .expect("valid live credentials regex")
});

pub fn is_available(ch: &LiveChannelRow) -> bool {
    let kind = ch
        .catchup_type
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let source = ch
        .catchup_source
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let days = ch.catchup_days.is_some_and(|d| d > 0);
    kind || source || days
}

pub fn archive_days(ch: &LiveChannelRow) -> i64 {
    if !is_available(ch) {
        return 0;
    }
    match ch.catchup_days {
        Some(d) if d > 0 => d,
        _ => DEFAULT_DAYS,
    }
}

pub fn is_within_archive(ch: &LiveChannelRow, start_epoch: i64, now_epoch: i64) -> bool {
    let days = archive_days(ch);
    if days <= 0 {
        return false;
    }
    let earliest = now_epoch - days * 86_400;
    start_epoch >= earliest - ARCHIVE_GRACE_SECONDS && start_epoch <= now_epoch + 300
}

fn nonblank(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn base_url(live: &str, source: Option<&str>) -> String {
    source.unwrap_or(live).to_string()
}

fn append_source(live: &str, source: &str) -> String {
    if source.starts_with('?') || source.starts_with('&') {
        return format!("{live}{source}");
    }
    let sep = if live.contains('?') { '&' } else { '?' };
    format!("{live}{sep}{source}")
}

fn with_query(url: &str, query: &str) -> String {
    if url.ends_with('?') || url.ends_with('&') {
        return format!("{url}{query}");
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}{query}")
}

fn format_xc_start(start_epoch: i64) -> String {
    match DateTime::<Utc>::from_timestamp(start_epoch, 0) {
        Some(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d:%H-%M")
            .to_string(),
        None => {
            warn!("Catch-up: invalid start epoch {} for xc start", start_epoch);
            start_epoch.to_string()
        }
    }
}

fn build_xc_url(
    ch: &LiveChannelRow,
    live: &str,
    start_epoch: i64,
    duration_minutes: i64,
) -> Option<String> {
    let Some(caps) = XC_LIVE_PATH.captures(live) else {
        warn!(
            "Catch-up type xc but the live URL is not an Xtream stream (channel {})",
            ch.id
        );
        return None;
    };
    let base = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let user = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    let pass = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let id = caps.get(4).map(|m| m.as_str()).unwrap_or("");
    let ext = caps.get(5).map(|m| m.as_str()).unwrap_or(".ts");
    Some(format!(
        "{base}/timeshift/{user}/{pass}/{duration_minutes}/{}/{id}{ext}",
        format_xc_start(start_epoch)
    ))
}

fn build_flussonic(
    base: &str,
    kind: &str,
    start_epoch: i64,
    duration_seconds: i64,
) -> Option<String> {
    if base.trim().is_empty() {
        return None;
    }
    let (path, query) = match base.find('?') {
        Some(idx) => (&base[..idx], &base[idx..]),
        None => (base, ""),
    };
    let slash = path.rfind('/')?;
    let folder = &path[..=slash];
    let last = &path[slash + 1..];
    let dash = kind == "flussonic-dash" || last.ends_with(".mpd");
    let ts = kind == "flussonic-ts" || kind == "fs" || last.ends_with(".ts");
    if dash {
        return Some(format!(
            "{folder}archive-{start_epoch}-{duration_seconds}.mpd{query}"
        ));
    }
    if ts {
        return Some(format!("{folder}timeshift_abs-{start_epoch}.ts{query}"));
    }
    if last == "index.m3u8" {
        return Some(format!(
            "{folder}archive-{start_epoch}-{duration_seconds}.m3u8{query}"
        ));
    }
    if let Some(stem) = last.strip_suffix(".m3u8") {
        return Some(format!(
            "{folder}{stem}-{start_epoch}-{duration_seconds}.m3u8{query}"
        ));
    }
    Some(format!("{folder}timeshift_abs-{start_epoch}.m3u8{query}"))
}

pub fn resolve_url(
    ch: &LiveChannelRow,
    start_epoch: i64,
    duration_minutes: i64,
    now_epoch: i64,
    catchup_id: Option<&str>,
) -> Option<String> {
    let live = ch.stream_url.as_deref().map(str::trim).unwrap_or("");
    if !is_available(ch)
        || live.is_empty()
        || duration_minutes <= 0
        || duration_minutes > MAX_DURATION_MINUTES
    {
        return None;
    }
    let duration_seconds = duration_minutes * 60;
    let correction_seconds = ch
        .catchup_correction_hours
        .map(|h| (h * 3600.0).round() as i64)
        .unwrap_or(0);
    let effective_start = start_epoch + correction_seconds;
    let effective_now = now_epoch + correction_seconds;
    let effective_end = effective_start + duration_seconds;
    let source_owned = ch.catchup_source.as_deref().map(|s| s.trim().to_string());
    let source = nonblank(&source_owned).map(str::to_string);
    let kind = ch
        .catchup_type
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();

    let template: Option<String> = match kind.as_str() {
        "" | "default" => Some(match source.as_deref() {
            Some(src) => src.to_string(),
            None => with_query(live, &format!("utc={effective_start}&lutc={effective_now}")),
        }),
        "append" => source.as_deref().map(|src| append_source(live, src)),
        "shift" => Some(with_query(
            &base_url(live, source.as_deref()),
            &format!("utc={effective_start}&lutc={effective_now}"),
        )),
        "archive" => Some(with_query(
            &base_url(live, source.as_deref()),
            &format!("archive={effective_start}&archive_end={effective_end}"),
        )),
        "timeshift" => Some(with_query(
            &base_url(live, source.as_deref()),
            &format!("timeshift={effective_start}&timenow={effective_now}"),
        )),
        "xc" | "xtream" | "xtream-codes" | "xstream" | "xstream-1" => match source.as_deref() {
            Some(src) => Some(src.to_string()),
            None => build_xc_url(ch, live, effective_start, duration_minutes),
        },
        "flussonic" | "flussonic-hls" | "flussonic-dash" | "flussonic-ts" | "fs" => {
            build_flussonic(
                &base_url(live, source.as_deref()),
                &kind,
                effective_start,
                duration_seconds,
            )
        }
        "vod" => source.as_deref().map(str::to_string),
        _ => {
            if let Some(src) = source.as_deref() {
                Some(src.to_string())
            } else {
                debug!(
                    "Unknown catch-up type '{}' on channel {}, falling back to shift",
                    kind, ch.id
                );
                Some(with_query(
                    live,
                    &format!("utc={effective_start}&lutc={effective_now}"),
                ))
            }
        }
    };
    let template = template?;
    if template.trim().is_empty() {
        return None;
    }
    if (template.contains("{catchup-id}") || template.contains("${catchup-id}"))
        && catchup_id.is_none_or(|id| id.trim().is_empty())
    {
        debug!(
            "Catch-up template for channel {} needs a programme catch-up id",
            ch.id
        );
        return None;
    }
    let resolved = fill_placeholders(
        &template,
        effective_start,
        effective_end,
        duration_seconds,
        effective_now,
        live,
        catchup_id,
    );
    if !resolved.starts_with("http://") && !resolved.starts_with("https://") {
        warn!(
            "Catch-up URL is not http(s) for channel {}: {}",
            ch.id, resolved
        );
        return None;
    }
    Some(resolved)
}

fn push_literal(out: &mut String, c: char) {
    if c == '%' {
        out.push_str("%%");
    } else {
        out.push(c);
    }
}

/// Translate the Java `DateTimeFormatter` subset used by catch-up templates to
/// a chrono strftime pattern.
fn java_pattern_to_chrono(pattern: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            let mut closed = false;
            while let Some(q) = chars.next() {
                if q == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                        push_literal(&mut out, '\'');
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    push_literal(&mut out, q);
                }
            }
            if !closed {
                return None;
            }
            continue;
        }
        if matches!(c, 'y' | 'M' | 'd' | 'H' | 'm' | 's') {
            let mut count = 1usize;
            while chars.peek() == Some(&c) {
                chars.next();
                count += 1;
            }
            let spec = match (c, count) {
                ('y', 4) | ('y', 3) | ('y', 1) => "%Y",
                ('y', 2) => "%y",
                ('M', 2) => "%m",
                ('M', 1) => "%-m",
                ('M', 3) => "%b",
                ('M', 4) => "%B",
                ('d', 2) => "%d",
                ('d', 1) => "%-d",
                ('H', 2) => "%H",
                ('H', 1) => "%-H",
                ('m', 2) => "%M",
                ('m', 1) => "%-M",
                ('s', 2) => "%S",
                ('s', 1) => "%-S",
                _ => return None,
            };
            out.push_str(spec);
        } else if c.is_ascii_alphabetic() {
            return None;
        } else {
            push_literal(&mut out, c);
        }
    }
    Some(out)
}

fn format_with_pattern(pattern: &str, epoch: i64, utc_default: bool) -> Option<String> {
    let chrono_pattern = java_pattern_to_chrono(pattern)?;
    let dt = DateTime::<Utc>::from_timestamp(epoch, 0)?;
    if utc_default {
        Some(dt.format(&chrono_pattern).to_string())
    } else {
        Some(
            dt.with_timezone(&chrono::Local)
                .format(&chrono_pattern)
                .to_string(),
        )
    }
}

fn looks_like_java_pattern(f: &str) -> bool {
    f.contains("yyyy")
        || f.contains("MM")
        || f.contains("dd")
        || f.contains("HH")
        || f.contains("mm")
        || f.contains("ss")
        || f.contains("'T'")
}

fn format_php_date(php_format: &str, epoch: i64, utc_default: bool) -> String {
    let mut java_pattern = String::new();
    for c in php_format.chars() {
        let mapped: Option<&str> = match c {
            'Y' => Some("yyyy"),
            'y' => Some("yy"),
            'm' => Some("MM"),
            'n' => Some("M"),
            'd' => Some("dd"),
            'j' => Some("d"),
            'H' => Some("HH"),
            'G' => Some("H"),
            'i' => Some("mm"),
            'M' => Some("mm"),
            's' => Some("ss"),
            'S' => Some("ss"),
            _ => None,
        };
        if let Some(m) = mapped {
            java_pattern.push_str(m);
        } else if c == '\'' {
            java_pattern.push_str("''");
        } else {
            java_pattern.push('\'');
            java_pattern.push(c);
            java_pattern.push('\'');
        }
    }
    match format_with_pattern(&java_pattern, epoch, utc_default) {
        Some(v) => v,
        None => {
            warn!("Unsupported catch-up date format '{}'", php_format);
            epoch.to_string()
        }
    }
}

pub fn format_date_token(format: &str, epoch: i64, default_zone: Option<bool>) -> String {
    if format.trim().is_empty() {
        return epoch.to_string();
    }
    let mut f = format.trim();
    let mut utc_default = default_zone.unwrap_or(false);
    if let Some(stripped) = f.strip_suffix("|UTC") {
        f = stripped;
        utc_default = true;
    } else if let Some(stripped) = f.strip_suffix("|LOCAL") {
        f = stripped;
        utc_default = false;
    }
    if looks_like_java_pattern(f) {
        match format_with_pattern(f, epoch, utc_default) {
            Some(v) => v,
            None => {
                warn!("Unsupported catch-up date pattern '{}'", format);
                epoch.to_string()
            }
        }
    } else {
        format_php_date(f, epoch, utc_default)
    }
}

fn divide_token(input: &str, pattern: &Regex, base_value: i64) -> String {
    let mut out = String::new();
    let mut last = 0usize;
    for caps in pattern.captures_iter(input) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        out.push_str(&input[last..full.start()]);
        let divisor = caps
            .get(1)
            .map(|m| m.as_str())
            .and_then(|d| d.parse::<i64>().ok());
        let value = match divisor {
            Some(d) if d > 0 => base_value / d,
            Some(d) => {
                warn!("Catch-up placeholder has non-positive divisor {}", d);
                base_value
            }
            None => base_value,
        };
        out.push_str(&value.to_string());
        last = full.end();
    }
    out.push_str(&input[last..]);
    out
}

fn replace_token(input: &str, token: &str, value: i64) -> String {
    input
        .replace(&format!("${{{token}}}"), &value.to_string())
        .replace(&format!("{{{token}}}"), &value.to_string())
}

pub fn fill_placeholders(
    template: &str,
    start_epoch: i64,
    end_epoch: i64,
    duration_seconds: i64,
    now_epoch: i64,
    live_url: &str,
    catchup_id: Option<&str>,
) -> String {
    let mut out = String::new();
    let mut last = 0usize;
    for caps in PHP_DATE.captures_iter(template) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        out.push_str(&template[last..full.start()]);
        let kind = caps.get(1).map(|m| m.as_str()).unwrap_or("b");
        let format = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let epoch = if kind == "b" { start_epoch } else { end_epoch };
        out.push_str(&format_date_token(format, epoch, Some(false)));
        last = full.end();
    }
    out.push_str(&template[last..]);
    let mut out_owned = out;

    if let Some(dt) = DateTime::<Utc>::from_timestamp(start_epoch, 0) {
        let local = dt.with_timezone(&chrono::Local);
        out_owned = out_owned
            .replace("{Y}", &format!("{:04}", local.year()))
            .replace("{m}", &format!("{:02}", local.month()))
            .replace("{d}", &format!("{:02}", local.day()))
            .replace("{H}", &format!("{:02}", local.hour()))
            .replace("{M}", &format!("{:02}", local.minute()))
            .replace("{S}", &format!("{:02}", local.second()));
    }

    out_owned = divide_token(&out_owned, &DURATION_TOKEN, duration_seconds);
    out_owned = replace_token(&out_owned, "durmin", duration_seconds / 60);
    out_owned = divide_token(&out_owned, &OFFSET_TOKEN, now_epoch - start_epoch);

    if (out_owned.contains("${login}")
        || out_owned.contains("{login}")
        || out_owned.contains("${password}")
        || out_owned.contains("{password}"))
        && let Some(caps) = LIVE_CREDENTIALS.captures(live_url)
    {
        let login =
            crate::http::decode_form_component(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        let pass =
            crate::http::decode_form_component(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        out_owned = out_owned
            .replace("${login}", &login)
            .replace("{login}", &login)
            .replace("${password}", &pass)
            .replace("{password}", &pass);
    }

    let start_iso = instant_string(start_epoch);
    let end_iso = instant_string(end_epoch);
    out_owned = out_owned
        .replace("${start_iso}", &start_iso)
        .replace("{start_iso}", &start_iso)
        .replace("${end_iso}", &end_iso)
        .replace("{end_iso}", &end_iso);

    if let Some(cid) = catchup_id {
        out_owned = out_owned
            .replace("${catchup-id}", cid)
            .replace("{catchup-id}", cid);
    }

    let mut time_out = String::new();
    let mut last = 0usize;
    for caps in TIME_TOKEN.captures_iter(&out_owned) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        time_out.push_str(&out_owned[last..full.start()]);
        let token = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let epoch = match token {
            "start" | "utc" => start_epoch,
            "end" | "utcend" => end_epoch,
            _ => now_epoch,
        };
        let format = caps.get(2).map(|m| m.as_str());
        let value = match format {
            Some(f) if !f.trim().is_empty() => {
                format_date_token(f, epoch, Some(token.starts_with("utc")))
            }
            _ => epoch.to_string(),
        };
        time_out.push_str(&value);
        last = full.end();
    }
    time_out.push_str(&out_owned[last..]);
    time_out
}

fn instant_string(epoch: i64) -> String {
    match DateTime::<Utc>::from_timestamp(epoch, 0) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        None => epoch.to_string(),
    }
}

/// Parse the Xtream timeshift start value: Unix seconds (or millis), or the
/// common `yyyy-MM-dd:HH-mm` / `yyyyMMdd-HH` forms.
pub fn parse_start(value: Option<&str>) -> Option<i64> {
    let value = value?;
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if v.chars().all(|c| c.is_ascii_digit()) {
        return match v.parse::<i64>() {
            Ok(parsed) => {
                if v.len() >= 13 {
                    Some(parsed / 1000)
                } else {
                    Some(parsed)
                }
            }
            Err(e) => {
                warn!("Catch-up start '{}' is not a valid timestamp: {}", value, e);
                None
            }
        };
    }
    let patterns = [
        ("yyyy-MM-dd:HH-mm", "%Y-%m-%d:%H-%M"),
        ("yyyy-MM-dd-HH-mm", "%Y-%m-%d-%H-%M"),
        ("yyyy-MM-dd HH:mm", "%Y-%m-%d %H:%M"),
        ("yyyyMMdd-HH", "%Y%m%d-%H"),
        ("yyyyMMddHHmm", "%Y%m%d%H%M"),
    ];
    for (name, fmt) in patterns {
        let parsed = match fmt {
            "%Y%m%d-%H" => {
                let candidate = if v.len() == 11 {
                    format!("{v}:00")
                } else {
                    v.to_string()
                };
                chrono::NaiveDateTime::parse_from_str(&candidate, "%Y%m%d-%H:%M")
            }
            "%Y%m%d%H%M" => {
                let candidate = if v.len() == 12 {
                    format!("{v}00")
                } else {
                    v.to_string()
                };
                chrono::NaiveDateTime::parse_from_str(&candidate, "%Y%m%d%H%M%S")
            }
            _ => chrono::NaiveDateTime::parse_from_str(v, fmt),
        };
        match parsed {
            Ok(dt) => {
                use chrono::TimeZone;
                return match chrono::Local.from_local_datetime(&dt) {
                    chrono::LocalResult::Single(d) => Some(d.timestamp()),
                    chrono::LocalResult::Ambiguous(d, _) => Some(d.timestamp()),
                    chrono::LocalResult::None => None,
                };
            }
            Err(_) => {
                debug!("Catch-up start '{}' does not match {}", value, name);
            }
        }
    }
    warn!(
        "Catch-up start '{}' does not match a supported format",
        value
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(kind: Option<&str>, source: Option<&str>, days: Option<i64>) -> LiveChannelRow {
        LiveChannelRow {
            id: 7,
            stream_url: Some("http://host/live/user/pass/123.ts".to_string()),
            catchup_type: kind.map(str::to_string),
            catchup_source: source.map(str::to_string),
            catchup_days: days,
            ..Default::default()
        }
    }

    #[test]
    fn availability_and_archive_window() {
        let ch = channel(Some("default"), None, None);
        assert!(is_available(&ch));
        assert_eq!(archive_days(&ch), 7);
        let ch = channel(Some("default"), None, Some(2));
        assert_eq!(archive_days(&ch), 2);
        let now = 1_700_000_000i64;
        assert!(is_within_archive(&ch, now - 3600, now));
        assert!(is_within_archive(&ch, now - 2 * 86400 - 3600, now));
        assert!(!is_within_archive(&ch, now - 2 * 86400 - 3601, now));
        assert!(is_within_archive(&ch, now + 300, now));
        assert!(!is_within_archive(&ch, now + 301, now));
        let none = channel(None, None, None);
        assert!(!is_available(&none));
        assert_eq!(archive_days(&none), 0);
    }

    #[test]
    fn builds_catchup_urls_for_all_modes() {
        let start = 1_700_000_000i64;
        let now = 1_700_000_100i64;
        let live = "http://host/live/user/pass/123.ts";
        let q = format!("utc={start}&lutc={now}");
        let ch = channel(None, None, Some(3));
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("{live}?{q}").as_str())
        );
        let ch = channel(Some("default"), Some("http://arch/{start}"), Some(3));
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some("http://arch/1700000000")
        );
        let ch = channel(Some("append"), Some("token=abc"), Some(3));
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("{live}?token=abc").as_str())
        );
        let ch = channel(Some("shift"), None, Some(3));
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("{live}?{q}").as_str())
        );
        let ch = channel(Some("archive"), None, Some(3));
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("{live}?archive={start}&archive_end={}", start + 3600).as_str())
        );
        let ch = channel(Some("timeshift"), None, Some(3));
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("{live}?timeshift={start}&timenow={now}").as_str())
        );
        let ch = channel(Some("xc"), None, Some(3));
        let xc = resolve_url(&ch, start, 60, now, None).unwrap();
        assert!(xc.starts_with("http://host/timeshift/user/pass/60/"));
        assert!(xc.ends_with("/123.ts"));
        let ch = channel(
            Some("flussonic-hls"),
            Some("http://cdn/stream/index.m3u8"),
            Some(3),
        );
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("http://cdn/stream/archive-{start}-3600.m3u8").as_str())
        );
        let ch = channel(
            Some("flussonic-dash"),
            Some("http://cdn/s/manifest.mpd?x=1"),
            Some(3),
        );
        assert_eq!(
            resolve_url(&ch, start, 60, now, None).as_deref(),
            Some(format!("http://cdn/s/archive-{start}-3600.mpd?x=1").as_str())
        );
        let ch = channel(Some("append"), None, Some(3));
        assert_eq!(resolve_url(&ch, start, 60, now, None), None);
    }

    #[test]
    fn placeholders_and_php_java_date_formats() {
        let template = "https://p/${(b)yyyyMMddHHmmss|UTC}/{duration}/{duration:60}/{offset:60}/d={durmin}/${(e)Y-m-d:H-i|UTC}/s={start}&e={utcend}&id=${catchup-id}&login={login}&password={password}";
        let out = fill_placeholders(
            template,
            0,
            3661,
            3600,
            120,
            "http://h/live/my%20user/p%40ss/1.ts",
            Some("cu-9"),
        );
        assert!(out.contains("https://p/19700101000000/3600/60/2/d=60/"));
        assert!(out.contains("1970-01-01:01-01"));
        assert!(out.contains("s=0&e=3661"));
        assert!(out.contains("id=cu-9"));
        assert!(out.contains("login=my user"));
        assert!(out.contains("password=p@ss"));
        assert_eq!(
            format_date_token("yyyyMMddHHmmss", 0, Some(true)),
            "19700101000000"
        );
        assert_eq!(format_date_token("Y-m-d", 0, Some(true)), "1970-01-01");
        assert_eq!(format_date_token("", 123, Some(true)), "123");
    }

    #[test]
    fn catchup_id_requirement_and_parse_start() {
        let ch = channel(Some("default"), Some("http://arch/{catchup-id}"), Some(3));
        let now = 1_700_000_100;
        assert_eq!(resolve_url(&ch, now, 60, now, None), None);
        assert_eq!(
            resolve_url(&ch, now, 60, now, Some("cu")).as_deref(),
            Some("http://arch/cu")
        );
        assert_eq!(parse_start(Some("1700000000")), Some(1_700_000_000));
        assert_eq!(parse_start(Some("1700000000000")), Some(1_700_000_000));
        assert_eq!(parse_start(Some("bad")), None);
        assert_eq!(parse_start(None), None);
        assert!(parse_start(Some("2024-01-01:12-30")).is_some());
        assert!(parse_start(Some("20240101-12")).is_some());
    }
}
