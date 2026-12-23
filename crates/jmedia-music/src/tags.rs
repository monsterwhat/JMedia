//! Audio tag reading/writing via `lofty` (replaces `jaudiotagger` usage in
//! `MetadataService`, `SettingsController.processFile` and `MetadataWriteService`).

use std::path::{Path, PathBuf};

use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::prelude::{Accessor, ItemKey, TagExt};
use lofty::probe::Probe;
use lofty::tag::Tag;
use tracing::{debug, error, info, warn};

use crate::analysis_tag;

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
            .or_else(|| tag.get_string(ItemKey::UnsyncLyrics))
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
    pub release_date: Option<String>,
    pub explicit: bool,
    pub musicbrainz_id: Option<String>,
    pub artwork: Option<Vec<u8>>,
}

/// Java `FieldKey` supported format check (`isSupportedFormat`).
pub fn supports_metadata_write_format(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    name.ends_with(".mp3")
        || name.ends_with(".flac")
        || name.ends_with(".m4a")
        || name.ends_with(".ogg")
        || name.ends_with(".wav")
}

/// `MetadataWriteService.isUnknownValue`: placeholder or blank values are not
/// written back to tags.
fn is_unknown_value(value: &str) -> bool {
    let lower = value.to_lowercase();
    let lower = lower.trim();
    lower.is_empty() || matches!(lower, "unknown artist" | "unknown album" | "unknown genre")
}

fn write_if_present(tag: &mut Tag, key: ItemKey, value: &Option<String>) {
    if let Some(v) = value
        && !v.trim().is_empty()
        && !is_unknown_value(v)
    {
        tag.insert_text(key, v.clone());
    }
}

fn picture_from_bytes(image_bytes: &[u8]) -> lofty::picture::Picture {
    use lofty::picture::{MimeType, Picture, PictureType};
    let mime = if image_bytes.len() >= 3
        && image_bytes[0] == 0xFF
        && image_bytes[1] == 0xD8
        && image_bytes[2] == 0xFF
    {
        MimeType::Jpeg
    } else if image_bytes.len() >= 8 && &image_bytes[0..4] == b"\x89PNG" {
        MimeType::Png
    } else if image_bytes.len() >= 4 && &image_bytes[0..4] == b"GIF8" {
        MimeType::Gif
    } else if image_bytes.len() >= 2 && &image_bytes[0..2] == b"BM" {
        MimeType::Bmp
    } else if image_bytes.len() >= 12
        && &image_bytes[0..4] == b"RIFF"
        && &image_bytes[8..12] == b"WEBP"
    {
        MimeType::Unknown("image/webp".to_string())
    } else {
        MimeType::Unknown("application/octet-stream".to_string())
    };
    Picture::unchecked(image_bytes.to_vec())
        .pic_type(PictureType::CoverFront)
        .mime_type(mime)
        .description("Album Cover")
        .build()
}

fn write_artwork(tag: &mut Tag, image_bytes: &[u8]) {
    while !tag.pictures().is_empty() {
        tag.remove_picture(0);
    }
    tag.push_picture(picture_from_bytes(image_bytes));
}

fn write_custom_fields(tag: &mut Tag, fields: &TagWrite) {
    let mut custom = String::new();
    if let Some(mbz) = fields
        .musicbrainz_id
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    {
        custom.push_str("mbz:");
        custom.push_str(mbz);
        custom.push(';');
    }
    custom.push_str(&format!("app:JMedia v{}", env!("CARGO_PKG_VERSION")));
    if !custom.is_empty() {
        let existing = tag.comment().map(|c| c.to_string()).unwrap_or_default();
        if existing.trim().is_empty() {
            tag.set_comment(custom);
        } else if !existing.contains("JMedia") {
            tag.set_comment(format!("{existing} | {custom}"));
        }
    }
}

// ---------------------------------------------------------------- extras

/// Format-native fields that the generic `Tag` conversion would otherwise drop
/// (JAudioTagger edits the existing native tag in place and preserves them).
enum NativeExtras {
    Id3(Vec<lofty::id3::v2::Frame<'static>>),
    Vorbis(Vec<(String, String)>),
    Mp4(Vec<lofty::mp4::Atom<'static>>),
}

fn open_native(path: &Path) -> Option<std::fs::File> {
    match std::fs::File::open(path) {
        Ok(file) => Some(file),
        Err(e) => {
            debug!("Could not open native tag source {}: {}", path.display(), e);
            None
        }
    }
}

fn is_touched_id3_id(id: &str) -> bool {
    matches!(
        id,
        "TIT2"
            | "TPE1"
            | "TALB"
            | "TPE2"
            | "TCON"
            | "USLT"
            | "TRCK"
            | "TPOS"
            | "TBPM"
            | "TDRC"
            | "TYER"
            | "COMM"
            | "APIC"
    )
}

fn vorbis_extras(items: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    items
        .filter(|(key, _)| {
            key.eq_ignore_ascii_case(analysis_tag::FIELD_KEY)
                || lofty::tag::ItemKey::from_key(lofty::tag::TagType::VorbisComments, key.as_str())
                    .is_none()
        })
        .collect()
}

fn is_touched_mp4_ident(ident: &lofty::mp4::AtomIdent<'_>) -> bool {
    use lofty::mp4::AtomIdent;
    match ident {
        AtomIdent::Fourcc(fc) => matches!(
            *fc,
            [0xA9, b'n', b'a', b'm']
                | [0xA9, b'A', b'R', b'T']
                | [0xA9, b'a', b'l', b'b']
                | [b'a', b'A', b'R', b'T']
                | [0xA9, b'g', b'e', b'n']
                | [0xA9, b'l', b'y', b'r']
                | [b't', b'r', b'k', b'n']
                | [b'd', b'i', b's', b'k']
                | [b't', b'm', b'p', b'o']
                | [0xA9, b'd', b'a', b'y']
                | [0xA9, b'c', b'm', b't']
                | [b'c', b'o', b'v', b'r']
        ),
        AtomIdent::Freeform { .. } => false,
    }
}

fn capture_native_extras(path: &Path) -> Option<NativeExtras> {
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if lower.ends_with(".mp3") {
        let mut file = open_native(path)?;
        let audio = lofty::mpeg::MpegFile::read_from(&mut file, ParseOptions::new()).ok()?;
        let frames: Vec<_> = audio
            .id3v2()?
            .iter()
            .filter(|frame| !is_touched_id3_id(frame.id_str()))
            .cloned()
            .collect();
        if frames.is_empty() {
            return None;
        }
        return Some(NativeExtras::Id3(frames));
    }
    if lower.ends_with(".wav") {
        let mut file = open_native(path)?;
        let audio = lofty::iff::wav::WavFile::read_from(&mut file, ParseOptions::new()).ok()?;
        let frames: Vec<_> = audio
            .id3v2()?
            .iter()
            .filter(|frame| !is_touched_id3_id(frame.id_str()))
            .cloned()
            .collect();
        if frames.is_empty() {
            return None;
        }
        return Some(NativeExtras::Id3(frames));
    }
    if lower.ends_with(".flac") {
        let mut file = open_native(path)?;
        let audio = lofty::flac::FlacFile::read_from(&mut file, ParseOptions::new()).ok()?;
        let extras = vorbis_extras(
            audio
                .vorbis_comments()?
                .items()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        if extras.is_empty() {
            return None;
        }
        return Some(NativeExtras::Vorbis(extras));
    }
    if lower.ends_with(".ogg") {
        let mut file = open_native(path)?;
        if let Ok(audio) = lofty::ogg::VorbisFile::read_from(&mut file, ParseOptions::new()) {
            let extras = vorbis_extras(
                audio
                    .vorbis_comments()
                    .items()
                    .map(|(k, v)| (k.to_string(), v.to_string())),
            );
            if extras.is_empty() {
                return None;
            }
            return Some(NativeExtras::Vorbis(extras));
        }
        let mut file = open_native(path)?;
        if let Ok(audio) = lofty::ogg::OpusFile::read_from(&mut file, ParseOptions::new()) {
            let extras = vorbis_extras(
                audio
                    .vorbis_comments()
                    .items()
                    .map(|(k, v)| (k.to_string(), v.to_string())),
            );
            if extras.is_empty() {
                return None;
            }
            return Some(NativeExtras::Vorbis(extras));
        }
        return None;
    }
    if lower.ends_with(".m4a") {
        let mut file = open_native(path)?;
        let audio = lofty::mp4::Mp4File::read_from(&mut file, ParseOptions::new()).ok()?;
        let extras: Vec<_> = audio
            .ilst()?
            .into_iter()
            .filter(|atom| !is_touched_mp4_ident(atom.ident()))
            .cloned()
            .collect();
        if extras.is_empty() {
            return None;
        }
        return Some(NativeExtras::Mp4(extras));
    }
    None
}

fn restore_native_extras(path: &Path, extras: Option<NativeExtras>) {
    let Some(extras) = extras else {
        return;
    };
    let result = match extras {
        NativeExtras::Id3(frames) => {
            let lower = path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if lower.ends_with(".mp3") {
                (|| -> Result<(), String> {
                    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    let mut audio =
                        lofty::mpeg::MpegFile::read_from(&mut file, ParseOptions::new())
                            .map_err(|e| e.to_string())?;
                    drop(file);
                    if audio.id3v2().is_none() {
                        audio.set_id3v2(lofty::id3::v2::Id3v2Tag::new());
                    }
                    if let Some(tag) = audio.id3v2_mut() {
                        for frame in frames {
                            tag.insert(frame);
                        }
                    }
                    audio
                        .save_to_path(path, WriteOptions::default())
                        .map_err(|e| e.to_string())
                })()
            } else {
                (|| -> Result<(), String> {
                    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    let mut audio =
                        lofty::iff::wav::WavFile::read_from(&mut file, ParseOptions::new())
                            .map_err(|e| e.to_string())?;
                    drop(file);
                    if audio.id3v2().is_none() {
                        audio.set_id3v2(lofty::id3::v2::Id3v2Tag::new());
                    }
                    if let Some(tag) = audio.id3v2_mut() {
                        for frame in frames {
                            tag.insert(frame);
                        }
                    }
                    audio
                        .save_to_path(path, WriteOptions::default())
                        .map_err(|e| e.to_string())
                })()
            }
        }
        NativeExtras::Vorbis(items) => {
            let lower = path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if lower.ends_with(".flac") {
                (|| -> Result<(), String> {
                    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    let mut audio =
                        lofty::flac::FlacFile::read_from(&mut file, ParseOptions::new())
                            .map_err(|e| e.to_string())?;
                    drop(file);
                    if audio.vorbis_comments().is_none() {
                        audio.set_vorbis_comments(lofty::ogg::tag::VorbisComments::new());
                    }
                    let comments = audio
                        .vorbis_comments_mut()
                        .ok_or_else(|| "no Vorbis comments".to_string())?;
                    for (key, value) in items {
                        comments.push(key, value);
                    }
                    audio
                        .save_to_path(path, WriteOptions::default())
                        .map_err(|e| e.to_string())
                })()
            } else {
                (|| -> Result<(), String> {
                    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    match lofty::ogg::VorbisFile::read_from(&mut file, ParseOptions::new()) {
                        Ok(mut audio) => {
                            drop(file);
                            for (key, value) in items {
                                audio.vorbis_comments_mut().push(key, value);
                            }
                            return audio
                                .save_to_path(path, WriteOptions::default())
                                .map_err(|e| e.to_string());
                        }
                        Err(e) => {
                            debug!(
                                "Not a Vorbis stream when restoring extras for {}: {}",
                                path.display(),
                                e
                            );
                        }
                    }
                    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    let mut audio = lofty::ogg::OpusFile::read_from(&mut file, ParseOptions::new())
                        .map_err(|e| e.to_string())?;
                    drop(file);
                    for (key, value) in items {
                        audio.vorbis_comments_mut().push(key, value);
                    }
                    audio
                        .save_to_path(path, WriteOptions::default())
                        .map_err(|e| e.to_string())
                })()
            }
        }
        NativeExtras::Mp4(atoms) => (|| -> Result<(), String> {
            let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
            let mut audio = lofty::mp4::Mp4File::read_from(&mut file, ParseOptions::new())
                .map_err(|e| e.to_string())?;
            drop(file);
            if audio.ilst().is_none() {
                audio.set_ilst(lofty::mp4::Ilst::new());
            }
            if let Some(ilst) = audio.ilst_mut() {
                for atom in atoms {
                    ilst.insert(atom);
                }
            }
            audio
                .save_to_path(path, WriteOptions::default())
                .map_err(|e| e.to_string())
        })(),
    };
    if let Err(e) = result {
        warn!(
            "Could not preserve native tag extras for {}: {}",
            path.display(),
            e
        );
    }
}

/// Replace the file's artwork with `image_bytes` (Java `writeArtwork` in
/// `AudioArtworkService`/`MetadataWriteService`), preserving unrelated native
/// tag fields the generic `lofty::Tag` conversion would drop.
pub fn replace_artwork_in_file(path: &Path, image_bytes: &[u8]) -> Result<(), String> {
    let extras = capture_native_extras(path);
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
    {
        let tag = if tagged.primary_tag().is_some() {
            tagged
                .primary_tag_mut()
                .ok_or_else(|| "no writable tag".to_string())?
        } else {
            tagged
                .first_tag_mut()
                .ok_or_else(|| "no writable tag".to_string())?
        };
        write_artwork(tag, image_bytes);
        tag.save_to_path(path, WriteOptions::default())
            .map_err(|e| format!("save: {e}"))?;
    }
    restore_native_extras(path, extras);
    Ok(())
}

/// Write tag fields to the file (`lofty` tag writing). Runs blocking file I/O; call
/// it inside `spawn_blocking`.
pub fn write_tags(path: &Path, fields: &TagWrite) -> Result<(), String> {
    let extras = capture_native_extras(path);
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

    write_if_present(tag, ItemKey::TrackTitle, &fields.title);
    write_if_present(tag, ItemKey::TrackArtist, &fields.artist);
    write_if_present(tag, ItemKey::AlbumTitle, &fields.album);
    write_if_present(tag, ItemKey::AlbumArtist, &fields.album_artist);
    write_if_present(tag, ItemKey::Genre, &fields.genre);
    let tag_type = tag.tag_type();
    let lyrics_key = if tag_type == lofty::tag::TagType::Id3v2 {
        ItemKey::UnsyncLyrics
    } else {
        ItemKey::Lyrics
    };
    write_if_present(tag, lyrics_key, &fields.lyrics);
    write_if_present(tag, ItemKey::RecordingDate, &fields.year);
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
        let bpm_key = if tag.tag_type() == lofty::tag::TagType::VorbisComments {
            ItemKey::Bpm
        } else {
            ItemKey::IntegerBpm
        };
        tag.insert_text(bpm_key, bpm.to_string());
    }
    if let Some(release_date) = fields.release_date.as_deref()
        && !release_date.trim().is_empty()
    {
        tag.set_comment(format!("ReleaseDate:{release_date}"));
    }
    if fields.explicit {
        tag.set_comment("Explicit".to_string());
    }
    write_custom_fields(tag, fields);
    if let Some(bytes) = fields.artwork.as_deref()
        && !bytes.is_empty()
    {
        write_artwork(tag, bytes);
    }
    tag.save_to_path(path, WriteOptions::default())
        .map_err(|e| format!("save: {e}"))?;
    restore_native_extras(path, extras);
    Ok(())
}

// ---------------------------------------------------------------- analysis tag

fn native_read_payload(path: &Path) -> Option<String> {
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if lower.ends_with(".mp3") {
        let mut file = std::fs::File::open(path).ok()?;
        let audio = lofty::mpeg::MpegFile::read_from(&mut file, ParseOptions::new()).ok()?;
        return audio
            .id3v2()
            .and_then(|tag| tag.get_user_text(analysis_tag::ID3_TXXX_DESCRIPTION))
            .map(str::to_string);
    }
    if lower.ends_with(".wav") {
        let mut file = std::fs::File::open(path).ok()?;
        let audio = lofty::iff::wav::WavFile::read_from(&mut file, ParseOptions::new()).ok()?;
        return audio
            .id3v2()
            .and_then(|tag| tag.get_user_text(analysis_tag::ID3_TXXX_DESCRIPTION))
            .map(str::to_string);
    }
    if lower.ends_with(".flac") {
        let mut file = std::fs::File::open(path).ok()?;
        let audio = lofty::flac::FlacFile::read_from(&mut file, ParseOptions::new()).ok()?;
        let comments = audio.vorbis_comments()?;
        return comments
            .items()
            .find(|(key, _)| key.eq_ignore_ascii_case(analysis_tag::FIELD_KEY))
            .map(|(_, value)| value.to_string());
    }
    if lower.ends_with(".ogg") {
        let mut file = std::fs::File::open(path).ok()?;
        if let Ok(audio) = lofty::ogg::VorbisFile::read_from(&mut file, ParseOptions::new()) {
            return audio
                .vorbis_comments()
                .items()
                .find(|(key, _)| key.eq_ignore_ascii_case(analysis_tag::FIELD_KEY))
                .map(|(_, value)| value.to_string());
        }
        let mut file = std::fs::File::open(path).ok()?;
        if let Ok(audio) = lofty::ogg::OpusFile::read_from(&mut file, ParseOptions::new()) {
            return audio
                .vorbis_comments()
                .items()
                .find(|(key, _)| key.eq_ignore_ascii_case(analysis_tag::FIELD_KEY))
                .map(|(_, value)| value.to_string());
        }
        return None;
    }
    if lower.ends_with(".m4a") {
        let mut file = std::fs::File::open(path).ok()?;
        let audio = lofty::mp4::Mp4File::read_from(&mut file, ParseOptions::new()).ok()?;
        let ilst = audio.ilst()?;
        let ident = mp4_analysis_ident();
        let atom = ilst.get(&ident)?;
        for data in atom.data() {
            match data {
                lofty::mp4::AtomData::UTF8(text) | lofty::mp4::AtomData::UTF16(text) => {
                    return Some(text.clone());
                }
                _ => {}
            }
        }
        return None;
    }
    None
}

fn mp4_analysis_ident() -> lofty::mp4::AtomIdent<'static> {
    lofty::mp4::AtomIdent::Freeform {
        mean: std::borrow::Cow::Owned(analysis_tag::MP4_ISSUER.to_string()),
        name: std::borrow::Cow::Owned(analysis_tag::MP4_DESCRIPTOR.to_string()),
    }
}

/// Embed an encoded analysis payload into the audio file's native tag.
/// Mirrors `MetadataWriteService.embedAnalysis`.
pub fn embed_analysis_tag(path: &Path, payload: &str) -> Result<(), String> {
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if lower.ends_with(".mp3") {
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut audio = lofty::mpeg::MpegFile::read_from(&mut file, ParseOptions::new())
            .map_err(|e| e.to_string())?;
        drop(file);
        if audio.id3v2().is_none() {
            audio.set_id3v2(lofty::id3::v2::Id3v2Tag::new());
        }
        let tag = audio
            .id3v2_mut()
            .ok_or_else(|| "no ID3v2 tag".to_string())?;
        tag.insert_user_text(
            analysis_tag::ID3_TXXX_DESCRIPTION.to_string(),
            payload.to_string(),
        );
        audio
            .save_to_path(path, WriteOptions::default())
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if lower.ends_with(".wav") {
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut audio = lofty::iff::wav::WavFile::read_from(&mut file, ParseOptions::new())
            .map_err(|e| e.to_string())?;
        drop(file);
        if audio.id3v2().is_none() {
            audio.set_id3v2(lofty::id3::v2::Id3v2Tag::new());
        }
        let tag = audio
            .id3v2_mut()
            .ok_or_else(|| "no ID3v2 tag".to_string())?;
        tag.insert_user_text(
            analysis_tag::ID3_TXXX_DESCRIPTION.to_string(),
            payload.to_string(),
        );
        audio
            .save_to_path(path, WriteOptions::default())
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if lower.ends_with(".flac") {
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut audio = lofty::flac::FlacFile::read_from(&mut file, ParseOptions::new())
            .map_err(|e| e.to_string())?;
        drop(file);
        if audio.vorbis_comments().is_none() {
            audio.set_vorbis_comments(lofty::ogg::tag::VorbisComments::new());
        }
        let comments = audio
            .vorbis_comments_mut()
            .ok_or_else(|| "no Vorbis comments".to_string())?;
        comments.insert(analysis_tag::FIELD_KEY.to_string(), payload.to_string());
        audio
            .save_to_path(path, WriteOptions::default())
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if lower.ends_with(".ogg") {
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        match lofty::ogg::VorbisFile::read_from(&mut file, ParseOptions::new()) {
            Ok(mut audio) => {
                drop(file);
                audio
                    .vorbis_comments_mut()
                    .insert(analysis_tag::FIELD_KEY.to_string(), payload.to_string());
                audio
                    .save_to_path(path, WriteOptions::default())
                    .map_err(|e| e.to_string())?;
                return Ok(());
            }
            Err(_) => {
                let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                let mut audio = lofty::ogg::OpusFile::read_from(&mut file, ParseOptions::new())
                    .map_err(|e| e.to_string())?;
                drop(file);
                audio
                    .vorbis_comments_mut()
                    .insert(analysis_tag::FIELD_KEY.to_string(), payload.to_string());
                audio
                    .save_to_path(path, WriteOptions::default())
                    .map_err(|e| e.to_string())?;
                return Ok(());
            }
        }
    }
    if lower.ends_with(".m4a") {
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut audio = lofty::mp4::Mp4File::read_from(&mut file, ParseOptions::new())
            .map_err(|e| e.to_string())?;
        drop(file);
        if audio.ilst().is_none() {
            audio.set_ilst(lofty::mp4::Ilst::new());
        }
        let ilst = audio.ilst_mut().ok_or_else(|| "no MP4 ilst".to_string())?;
        ilst.retain(|atom| match atom.ident() {
            lofty::mp4::AtomIdent::Freeform { mean, name } => {
                !(mean.as_ref() == analysis_tag::MP4_ISSUER
                    && name.as_ref() == analysis_tag::MP4_DESCRIPTOR)
            }
            _ => true,
        });
        let ident = mp4_analysis_ident();
        ilst.insert(lofty::mp4::Atom::new(
            ident,
            lofty::mp4::AtomData::UTF8(payload.to_string()),
        ));
        audio
            .save_to_path(path, WriteOptions::default())
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    Err(format!(
        "analysis embedding unsupported for {}",
        path.display()
    ))
}

/// Read and decode the analysis payload embedded in an audio file's tags.
pub fn read_embedded_analysis(path: &Path) -> Option<analysis_tag::DecodedAnalysis> {
    let payload = native_read_payload(path)?;
    match analysis_tag::decode(&payload) {
        Some(decoded) => Some(decoded),
        None => {
            warn!(
                "Failed to decode embedded analysis payload for {}",
                path.display()
            );
            None
        }
    }
}

async fn restore_from_backup(original: &Path, backup: &Path) {
    if tokio::fs::metadata(backup).await.is_ok() {
        match tokio::fs::copy(backup, original).await {
            Ok(_) => info!("Restored backup for: {}", original.display()),
            Err(e) => error!("Failed to restore backup for {}: {}", original.display(), e),
        }
    }
}

/// `MetadataWriteService.writeMetadataToFile`: checks the format, creates the
/// `.jmedia.backup` copy, writes tag fields (+ embedded analysis) and restores
/// the backup on failure. Tag manipulation itself runs on `spawn_blocking`.
pub async fn write_metadata_to_file(
    path: &Path,
    fields: TagWrite,
    analysis_payload: Option<String>,
) -> Result<(), String> {
    info!("Starting metadata write for: {}", path.display());
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            error!("File not found: {}", path.display());
            return Err("File not found".to_string());
        }
        Err(e) => {
            error!("File not found: {} ({})", path.display(), e);
            return Err("File not found".to_string());
        }
    }
    if !supports_metadata_write_format(path) {
        warn!("Unsupported file format: {}", path.display());
        return Err("Unsupported file format".to_string());
    }
    let backup = PathBuf::from(format!("{}.jmedia.backup", path.to_string_lossy()));
    if tokio::fs::metadata(&backup).await.is_ok()
        && let Err(e) = tokio::fs::remove_file(&backup).await
    {
        debug!(
            "Could not remove old metadata backup {}: {}",
            backup.display(),
            e
        );
    }
    if let Err(e) = tokio::fs::copy(path, &backup).await {
        error!("Failed to create backup for {}: {}", path.display(), e);
        return Err(format!("Failed to create backup: {e}"));
    }
    debug!("Created backup: {}", backup.display());

    let path_for_task = path.to_path_buf();
    let task_result = tokio::task::spawn_blocking(move || {
        let task_path = path_for_task;
        write_tags(&task_path, &fields)?;
        if let Some(payload) = analysis_payload {
            if let Err(e) = embed_analysis_tag(&task_path, &payload) {
                debug!(
                    "Error embedding analysis data into {}: {}",
                    task_path.display(),
                    e
                );
            } else {
                debug!(
                    "Embedded analysis payload ({} chars) for {}",
                    payload.len(),
                    task_path.display()
                );
            }
        }
        Ok::<(), String>(())
    })
    .await;
    let result = match task_result {
        Ok(inner) => inner,
        Err(e) => {
            error!("Metadata write task failed for {}: {}", path.display(), e);
            Err(e.to_string())
        }
    };
    if let Err(e) = result {
        error!("Error writing metadata to {}: {}", path.display(), e);
        warn!(
            "Metadata write failed, restoring backup for: {}",
            path.display()
        );
        restore_from_backup(path, &backup).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::remove_file(&backup).await {
        debug!(
            "Could not delete metadata backup {}: {}",
            backup.display(),
            e
        );
    }
    info!("Successfully wrote metadata to: {}", path.display());
    Ok(())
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
