//! Audio tag reading/writing via `lofty` (replaces `jaudiotagger` usage in
//! `MetadataService`, `SettingsController.processFile` and `MetadataWriteService`).

use std::path::Path;

use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::prelude::{Accessor, ItemKey, TagExt};
use lofty::probe::Probe;
use lofty::tag::Tag;

/// Metadata extracted from an audio file's tags (plus filename/directory fallbacks).
#[derive(Debug, Clone, Default)]
pub struct ExtractedMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: Option<String>,
    pub genre: String,
    pub lyrics: Option<String>,
    pub track_number: i64,
    pub disc_number: i64,
    pub date: Option<String>,
    pub release_date: Option<String>,
    pub bpm: i64,
    pub duration_seconds: i64,
    pub explicit: bool,
    pub musicbrainz_id: Option<String>,
    /// Raw embedded artwork bytes (first picture), if any.
    pub artwork: Option<Vec<u8>>,
}

fn get_item(tag: &Tag, key: ItemKey) -> Option<String> {
    tag.get_string(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_i64(raw: &str) -> i64 {
    raw.trim().parse::<i64>().unwrap_or(0)
}

/// True for `CD1`, `Disc 2`, `disk 3` style parent directory names.
fn is_disc_dir(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("cd") {
        r
    } else if let Some(r) = lower.strip_prefix("disc") {
        r
    } else if let Some(r) = lower.strip_prefix("disk") {
        r
    } else {
        return false;
    };
    let rest = rest.trim();
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// Read tags and duration from an audio file, applying the sanitising fallbacks of
/// `MetadataService.sanitizeSongData` / `SettingsController.processFile`.
///
/// `parent_dir` is the immediate parent directory name (used for album inference).
pub fn read_metadata(path: &Path, file_name: &str, parent_dir: &str) -> Option<ExtractedMetadata> {
    let tagged = Probe::open(path).ok()?.read().ok()?;
    let duration_seconds = tagged.properties().duration().as_secs() as i64;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let mut meta = ExtractedMetadata {
        duration_seconds,
        ..Default::default()
    };

    if let Some(tag) = tag {
        meta.title = tag
            .title()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.artist = tag
            .artist()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.album = tag
            .album()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.genre = tag
            .genre()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.album_artist = get_item(tag, ItemKey::AlbumArtist);
        meta.lyrics = tag
            .get_string(ItemKey::Lyrics)
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());

        if let Some(track) = tag.track() {
            meta.track_number = track as i64;
        }
        if let Some(disk) = tag.disk() {
            meta.disc_number = disk as i64;
        }
        if let Some(bpm) =
            get_item(tag, ItemKey::IntegerBpm).or_else(|| get_item(tag, ItemKey::Bpm))
        {
            meta.bpm = parse_i64(&bpm);
        }
        if let Some(date) = tag.date() {
            meta.release_date = Some(date.to_string());
        }
        // Comment: custom JMedia fields + explicit flag.
        if let Some(comment) = tag.comment().map(|c| c.to_string()) {
            if comment.to_lowercase().contains("explicit") {
                meta.explicit = true;
            }
            parse_comment(&comment, &mut meta);
        }
        // Embedded artwork: prefer the front cover, otherwise the first picture.
        if let Some(pic) = tag
            .pictures()
            .iter()
            .find(|p| matches!(p.pic_type(), lofty::picture::PictureType::CoverFront))
            .or_else(|| tag.pictures().first())
            && !pic.data().is_empty()
        {
            meta.artwork = Some(pic.data().to_vec());
        }
    }

    // Fallbacks: filename "Artist - Title".
    if meta.title.is_empty() || meta.artist.is_empty() {
        let stem = file_name
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(file_name);
        if let Some((left, right)) = stem.split_once(" - ") {
            if meta.artist.is_empty() {
                meta.artist = left.trim().to_string();
            }
            if meta.title.is_empty() {
                meta.title = right.trim().to_string();
            }
        } else if meta.title.is_empty() {
            meta.title = stem.to_string();
        }
    }

    // Album inference from the parent directory (unless it is a disc folder).
    if meta.album.is_empty() && !parent_dir.trim().is_empty() && !is_disc_dir(parent_dir) {
        meta.album = parent_dir.trim().to_string();
    }

    if meta.title.is_empty() {
        meta.title = "Unknown Title".to_string();
    }
    if meta.artist.is_empty() {
        meta.artist = "Unknown Artist".to_string();
    }
    if meta.album.is_empty() {
        meta.album = "Unknown Album".to_string();
    }
    if meta.genre.is_empty() {
        meta.genre = "Unknown Genre".to_string();
    }
    if meta.duration_seconds < 0 {
        meta.duration_seconds = 0;
    }

    // Reject potentially corrupt files (Unknown Artist and 0:00).
    if meta.artist == "Unknown Artist" && meta.duration_seconds == 0 {
        return None;
    }

    Some(meta)
}

/// Parse `mbz:{id}` and `ReleaseDate:YYYY-MM-DD` parts of the comment tag
/// (`MetadataService.extractCustomFields` / `fillMissingFromComment`).
fn parse_comment(comment: &str, meta: &mut ExtractedMetadata) {
    for part in comment.split('|') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("mbz:") {
            let id = rest.trim();
            if !id.is_empty() && !id.contains(' ') {
                meta.musicbrainz_id = Some(id.to_string());
            }
        }
        if let Some(rest) = part.strip_prefix("ReleaseDate:") {
            let rd = rest.trim();
            if !rd.is_empty() {
                if meta.date.is_none() {
                    meta.date = Some(rd.to_string());
                }
                if meta.release_date.is_none() {
                    meta.release_date = Some(rd.to_string());
                }
            }
        }
    }
}

/// Fields written back to an audio file's tags (`MetadataWriteService`).
#[derive(Debug, Clone, Default)]
pub struct TagWrite {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub track_number: Option<i64>,
    pub disc_number: Option<i64>,
    pub year: Option<String>,
    pub lyrics: Option<String>,
    pub bpm: Option<i64>,
}

fn set_text(tag: &mut Tag, key: ItemKey, value: &Option<String>) {
    if let Some(v) = value {
        if v.is_empty() {
            tag.remove_key(key);
        } else {
            tag.insert_text(key, v.clone());
        }
    }
}

/// Write tag fields to the file (`lofty` tag writing). Runs blocking file I/O; call
/// it inside `spawn_blocking`.
pub fn write_tags(path: &Path, fields: &TagWrite) -> Result<(), String> {
    let mut tagged = Probe::open(path)
        .map_err(|e| format!("open: {e}"))?
        .read()
        .map_err(|e| format!("read: {e}"))?;
    let tag_type = tagged.primary_tag_type();
    if tagged.primary_tag().is_none() {
        let default_type = match tagged.file_type() {
            lofty::file::FileType::Flac
            | lofty::file::FileType::Vorbis
            | lofty::file::FileType::Opus => lofty::tag::TagType::VorbisComments,
            lofty::file::FileType::Mpeg
            | lofty::file::FileType::Aac
            | lofty::file::FileType::Aiff => lofty::tag::TagType::Id3v2,
            lofty::file::FileType::Mp4 => lofty::tag::TagType::Mp4Ilst,
            _ => tag_type,
        };
        tagged.insert_tag(Tag::new(default_type));
    }
    let tag = if tagged.primary_tag().is_some() {
        tagged
            .primary_tag_mut()
            .ok_or_else(|| "no writable tag".to_string())?
    } else {
        tagged
            .first_tag_mut()
            .ok_or_else(|| "no writable tag".to_string())?
    };

    set_text(tag, ItemKey::TrackTitle, &fields.title);
    set_text(tag, ItemKey::TrackArtist, &fields.artist);
    set_text(tag, ItemKey::AlbumTitle, &fields.album);
    set_text(tag, ItemKey::AlbumArtist, &fields.album_artist);
    set_text(tag, ItemKey::Genre, &fields.genre);
    set_text(tag, ItemKey::Lyrics, &fields.lyrics);
    set_text(tag, ItemKey::RecordingDate, &fields.year);
    if let Some(t) = fields.track_number
        && t > 0
    {
        tag.set_track(t as u32);
    }
    if let Some(d) = fields.disc_number
        && d > 0
    {
        tag.set_disk(d as u32);
    }
    if let Some(bpm) = fields.bpm
        && bpm > 0
    {
        tag.insert_text(ItemKey::IntegerBpm, bpm.to_string());
    }
    tag.save_to_path(path, WriteOptions::default())
        .map_err(|e| format!("save: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_dirs() {
        assert!(is_disc_dir("CD1"));
        assert!(is_disc_dir("Disc 2"));
        assert!(is_disc_dir("disk 10"));
        assert!(!is_disc_dir("Discovery"));
        assert!(!is_disc_dir(""));
    }

    #[test]
    fn comment_custom_fields() {
        let mut meta = ExtractedMetadata::default();
        parse_comment("mbz:abc-123 | ReleaseDate:2024-01-15 | Explicit", &mut meta);
        assert_eq!(meta.musicbrainz_id.as_deref(), Some("abc-123"));
        assert_eq!(meta.date.as_deref(), Some("2024-01-15"));
        assert_eq!(meta.release_date.as_deref(), Some("2024-01-15"));
    }
}
