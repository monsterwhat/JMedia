//! XMLTV EPG parsing + queries (port of `Services/EpgService.java`).

use jmedia_db::iptv_repo::{self, EpgEntryRow};
use jmedia_db::music_repo::now_local_iso;
use sqlx::SqlitePool;
use tracing::{error, info};

fn xmltv_time_format() -> &'static str {
    "%Y-%m-%dT%H:%M:%S"
}

/// Parse an XMLTV timestamp (UTC normalized). Returns `YYYY-MM-DDTHH:MM:SS`.
pub fn parse_xmltv_time(xmltv_time: &str) -> Option<String> {
    if xmltv_time.trim().is_empty() {
        return None;
    }
    let parts: Vec<&str> = xmltv_time.split_whitespace().collect();
    let local = chrono::NaiveDateTime::parse_from_str(parts[0], "%Y%m%d%H%M%S").ok()?;
    let utc = if parts.len() < 2 {
        local
    } else {
        let offset_text = parts[1].strip_prefix("GMT").unwrap_or(parts[1]);
        let offset_secs = parse_offset_seconds(offset_text)?;
        local - chrono::Duration::seconds(offset_secs)
    };
    Some(utc.format(xmltv_time_format()).to_string())
}

/// Parse Java `ZoneOffset` text: Z, +02:00, +0200, +02, -5, +02:30:15.
fn parse_offset_seconds(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let (sign, rest) = match text.as_bytes()[0] {
        b'+' => (1i64, &text[1..]),
        b'-' => (-1i64, &text[1..]),
        _ => (1i64, text),
    };
    if rest.is_empty() {
        return None;
    }
    let cleaned: String = rest.chars().filter(|c| *c != ':').collect();
    if !cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes, seconds) = match cleaned.len() {
        1 | 2 => (cleaned.parse::<i64>().ok()?, 0, 0),
        3 => (
            cleaned[..1].parse::<i64>().ok()?,
            cleaned[1..].parse::<i64>().ok()?,
            0,
        ),
        4 => (
            cleaned[..2].parse::<i64>().ok()?,
            cleaned[2..].parse::<i64>().ok()?,
            0,
        ),
        6 => (
            cleaned[..2].parse::<i64>().ok()?,
            cleaned[2..4].parse::<i64>().ok()?,
            cleaned[4..].parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    if hours > 18 || minutes > 59 || seconds > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60 + seconds))
}

fn element_text(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    let child = node
        .descendants()
        .skip(1)
        .find(|c| c.is_element() && c.tag_name().name() == tag)?;
    let text: String = child
        .descendants()
        .filter(|n| n.is_text())
        .filter_map(|n| n.text())
        .collect();
    Some(text)
}

fn element_attr(node: roxmltree::Node<'_, '_>, tag: &str, attr: &str) -> Option<String> {
    let child = node
        .descendants()
        .skip(1)
        .find(|c| c.is_element() && c.tag_name().name() == tag)?;
    Some(child.attribute(attr).unwrap_or("").to_string())
}

/// Parse XMLTV content into EPG rows. Returns `(channel_count, entries)`.
pub fn parse_xmltv(xmltv_content: &str) -> Result<(usize, Vec<EpgEntryRow>), String> {
    let doc = roxmltree::Document::parse(xmltv_content).map_err(|e| e.to_string())?;
    let root = doc.root_element();
    let now = now_local_iso();
    let mut channel_count = 0usize;
    let mut entries = Vec::new();
    for node in root.descendants().filter(|n| n.is_element()) {
        match node.tag_name().name() {
            "channel" => {
                if node.attribute("id").is_some_and(|id| !id.is_empty()) {
                    let _display_name = element_text(node, "display-name");
                    channel_count += 1;
                }
            }
            "programme" => {
                let epg_channel_id = node.attribute("channel").unwrap_or("").to_string();
                let start_time = parse_xmltv_time(node.attribute("start").unwrap_or(""));
                let end_time = parse_xmltv_time(node.attribute("stop").unwrap_or(""));
                let title = element_text(node, "title");
                let description = element_text(node, "desc");
                let icon = element_attr(node, "icon", "src");
                let language = element_text(node, "language");
                let episode = element_text(node, "episode-num");
                let category = element_text(node, "category");
                let catchup_id = node
                    .attribute("catchup-id")
                    .filter(|v| !v.trim().is_empty())
                    .map(str::to_string);
                entries.push(EpgEntryRow {
                    id: 0,
                    epg_channel_id: Some(epg_channel_id),
                    title,
                    description,
                    icon,
                    start_time,
                    end_time,
                    language,
                    episode,
                    category,
                    catchup_id,
                    imported_at: Some(now.clone()),
                });
            }
            _ => {}
        }
    }
    Ok((channel_count, entries))
}

pub async fn import_xmltv_replacing_all(
    pool: &SqlitePool,
    xmltv_content: &str,
) -> Result<i64, String> {
    let (channel_count, entries) = parse_xmltv(xmltv_content).map_err(|e| {
        error!("Failed to parse XMLTV content: {}", e);
        e
    })?;
    info!("Parsed {} EPG channels from XMLTV", channel_count);
    let count = iptv_repo::replace_all_epg(pool, &entries)
        .await
        .map_err(|e| {
            error!("Failed to persist XMLTV EPG entries: {}", e);
            e.to_string()
        })?;
    info!("Imported {} EPG entries from XMLTV", count);
    Ok(count)
}

pub async fn count(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    iptv_repo::count_epg(pool).await
}

/// Parse a stored EPG timestamp (flexible formats) as a naive local/UTC datetime.
pub fn parse_stored_time(value: &str) -> Option<chrono::NaiveDateTime> {
    let formats = [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ];
    for fmt in formats {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(value.trim(), fmt) {
            return Some(dt);
        }
    }
    None
}

pub fn format_xmltv_utc(value: &str) -> Option<String> {
    parse_stored_time(value).map(|dt| dt.format("%Y%m%d%H%M%S").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmltv_time_offsets_normalize_to_utc() {
        assert_eq!(
            parse_xmltv_time("20240101120000 +0200").as_deref(),
            Some("2024-01-01T10:00:00")
        );
        assert_eq!(
            parse_xmltv_time("20240101120000").as_deref(),
            Some("2024-01-01T12:00:00")
        );
        assert_eq!(
            parse_xmltv_time("20240101120000 -0530").as_deref(),
            Some("2024-01-01T17:30:00")
        );
        assert_eq!(parse_xmltv_time("20240101120000 +bad"), None);
        assert_eq!(parse_xmltv_time(""), None);
    }

    #[test]
    fn parses_xmltv_channels_and_programmes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="JMedia">
  <channel id="cnn"><display-name>CNN</display-name></channel>
  <channel id="bbc"><display-name>BBC One</display-name></channel>
  <programme start="20240101120000 +0000" stop="20240101130000 +0000" channel="cnn" catchup-id="cu-1">
    <title>News Hour</title>
    <desc>Top stories &amp; more</desc>
    <icon src="http://img/p.png"/>
    <language>en</language>
    <category>News</category>
    <episode-num system="onscreen">S1E2</episode-num>
  </programme>
</tv>"#;
        let (channels, entries) = parse_xmltv(xml).unwrap();
        assert_eq!(channels, 2);
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e.epg_channel_id.as_deref(), Some("cnn"));
        assert_eq!(e.start_time.as_deref(), Some("2024-01-01T12:00:00"));
        assert_eq!(e.end_time.as_deref(), Some("2024-01-01T13:00:00"));
        assert_eq!(e.title.as_deref(), Some("News Hour"));
        assert_eq!(e.description.as_deref(), Some("Top stories & more"));
        assert_eq!(e.icon.as_deref(), Some("http://img/p.png"));
        assert_eq!(e.language.as_deref(), Some("en"));
        assert_eq!(e.category.as_deref(), Some("News"));
        assert_eq!(e.episode.as_deref(), Some("S1E2"));
        assert_eq!(e.catchup_id.as_deref(), Some("cu-1"));
        assert!(e.imported_at.is_some());
    }
}
