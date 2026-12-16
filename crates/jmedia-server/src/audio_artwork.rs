//! Album artwork embedding into audio files (port of `Services/AudioArtworkService.java`).
//!
//! Uses `lofty` instead of JAudioTagger. Format detection, the "existing artwork
//! less than 200x200 is replaceable" rule, backup/restore around the tag write
//! and the async `spawn_blocking` execution mirror the Java service.

use std::path::{Path, PathBuf};

use base64::Engine;
use lofty::config::WriteOptions;
use lofty::file::{FileType, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::TagExt;
use lofty::probe::Probe;
use lofty::tag::{Tag, TagType};
use tracing::{debug, error, info, warn};

/// `AudioArtworkService.isSupportedFormat` (name check only).
pub fn is_supported_format_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".mp3")
        || lower.ends_with(".flac")
        || lower.ends_with(".m4a")
        || lower.ends_with(".ogg")
        || lower.ends_with(".wav")
}

/// `AudioArtworkService.getTagFormat`.
pub fn tag_format(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    if lower.ends_with(".mp3") {
        "ID3v2"
    } else if lower.ends_with(".flac") {
        "Vorbis"
    } else if lower.ends_with(".m4a") {
        "MP4"
    } else if lower.ends_with(".ogg") {
        "Vorbis"
    } else if lower.ends_with(".wav") {
        "ID3v2"
    } else {
        "UNKNOWN"
    }
}

/// File must exist and have a supported extension.
pub fn is_supported_format(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    is_supported_format_name(&name)
}

/// Existing artwork is considered adequate when either dimension is >= 200 px
/// (Java `Math.max(width, height) >= 200`).
pub fn existing_artwork_is_adequate(dimensions: (u32, u32)) -> bool {
    dimensions.0.max(dimensions.1) >= 200
}

/// `AudioArtworkService.extractArtworkBytes`: first embedded picture bytes.
pub fn extract_artwork_bytes(tag: &Tag) -> Option<Vec<u8>> {
    if let Some(picture) = tag
        .pictures()
        .iter()
        .find(|p| matches!(p.pic_type(), PictureType::CoverFront))
        .or_else(|| tag.pictures().first())
        && !picture.data().is_empty()
    {
        return Some(picture.data().to_vec());
    }
    None
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let mut marker = bytes[i + 1];
        let mut j = i + 2;
        while marker == 0xFF && j < bytes.len() {
            marker = bytes[j];
            j += 1;
        }
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
            i = j;
            continue;
        }
        if marker == 0xDA {
            break;
        }
        if j + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[j], bytes[j + 1]]) as usize;
        if seg_len < 2 || j + seg_len > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let height = u16::from_be_bytes([bytes[j + 3], bytes[j + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[j + 5], bytes[j + 6]]) as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
        }
        i = j + seg_len;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 16 {
        return None;
    }
    let chunk = &bytes[12..16];
    if chunk == b"VP8X" && bytes.len() >= 30 {
        let width = 1 + (bytes[24] as u32 | (bytes[25] as u32) << 8 | (bytes[26] as u32) << 16);
        let height = 1 + (bytes[27] as u32 | (bytes[28] as u32) << 8 | (bytes[29] as u32) << 16);
        return Some((width, height));
    }
    if chunk == b"VP8 " && bytes.len() >= 30 {
        let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
        let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
        if width > 0 && height > 0 {
            return Some((width, height));
        }
    }
    if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2F {
        let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
        let width = (bits & 0x3FFF) + 1;
        let height = ((bits >> 14) & 0x3FFF) + 1;
        return Some((width, height));
    }
    None
}

/// Decode pixel dimensions from raw image header bytes (PNG/JPEG/GIF/WEBP/BMP).
pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if width > 0 && height > 0 {
            return Some((width, height));
        }
    }
    if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        if width > 0 && height > 0 {
            return Some((width, height));
        }
    }
    if bytes.len() >= 26 && &bytes[0..2] == b"BM" {
        let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let height =
            i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        if width > 0 && height > 0 {
            return Some((width, height));
        }
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return webp_dimensions(bytes);
    }
    jpeg_dimensions(bytes)
}

fn read_primary_tag(path: &Path) -> Result<Tag, String> {
    let tagged = Probe::open(path)
        .map_err(|e| e.to_string())?
        .read()
        .map_err(|e| e.to_string())?;
    tagged
        .primary_tag()
        .or_else(|| tagged.first_tag())
        .cloned()
        .ok_or_else(|| "no tag".to_string())
}

fn has_existing_artwork_blocking(path: &Path) -> bool {
    if !path.exists() || !is_supported_format(path) {
        return false;
    }
    match read_primary_tag(path) {
        Ok(tag) => extract_artwork_bytes(&tag).is_some(),
        Err(e) => {
            debug!(
                "Could not check existing artwork for {}: {}",
                path.display(),
                e
            );
            false
        }
    }
}

fn get_existing_artwork_dimensions_blocking(path: &Path) -> (u32, u32) {
    if !path.exists() {
        return (0, 0);
    }
    match read_primary_tag(path) {
        Ok(tag) => match extract_artwork_bytes(&tag) {
            Some(data) => image_dimensions(&data).unwrap_or((0, 0)),
            None => (0, 0),
        },
        Err(e) => {
            debug!(
                "Could not get artwork dimensions for {}: {}",
                path.display(),
                e
            );
            (0, 0)
        }
    }
}

pub async fn has_existing_artwork(path: &Path) -> bool {
    let path_owned = path.to_path_buf();
    match tokio::task::spawn_blocking(move || has_existing_artwork_blocking(&path_owned)).await {
        Ok(value) => value,
        Err(e) => {
            error!(
                "Could not check existing artwork for {}: task failed: {}",
                path.display(),
                e
            );
            false
        }
    }
}

pub async fn get_existing_artwork_dimensions(path: &Path) -> (u32, u32) {
    let path_owned = path.to_path_buf();
    match tokio::task::spawn_blocking(move || get_existing_artwork_dimensions_blocking(&path_owned))
        .await
    {
        Ok(value) => value,
        Err(e) => {
            error!(
                "Could not get artwork dimensions for {}: task failed: {}",
                path.display(),
                e
            );
            (0, 0)
        }
    }
}

fn should_embed_artwork_blocking(path: &Path) -> bool {
    if !is_supported_format(path) {
        debug!(
            "File format not supported for artwork embedding: {}",
            path.display()
        );
        return false;
    }
    if has_existing_artwork_blocking(path) {
        let dimensions = get_existing_artwork_dimensions_blocking(path);
        if existing_artwork_is_adequate(dimensions) {
            debug!(
                "File already has adequate artwork ({}x{}): {}",
                dimensions.0,
                dimensions.1,
                path.display()
            );
            return false;
        }
        debug!(
            "File has small artwork ({}x{}), will replace: {}",
            dimensions.0,
            dimensions.1,
            path.display()
        );
    }
    debug!("Will embed artwork in file: {}", path.display());
    true
}

/// `MetadataEnrichmentApi.shouldEmbedArtworkInFile`: supported format and no
/// adequate existing artwork (>= 200 px).
pub async fn should_embed_artwork_in_file(path: &Path) -> bool {
    let path_owned = path.to_path_buf();
    match tokio::task::spawn_blocking(move || should_embed_artwork_blocking(&path_owned)).await {
        Ok(value) => value,
        Err(e) => {
            error!(
                "Error checking artwork embedding conditions for {}: {}",
                path.display(),
                e
            );
            false
        }
    }
}

pub fn decode_base64_artwork(base64_artwork: &str) -> Option<Vec<u8>> {
    match base64::engine::general_purpose::STANDARD.decode(base64_artwork) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            error!("Artwork base64 decode failed: {}", e);
            None
        }
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.jmedia.backup", path.to_string_lossy()))
}

async fn create_backup(original: &Path, backup: &Path) -> bool {
    if tokio::fs::metadata(backup).await.is_ok()
        && let Err(e) = tokio::fs::remove_file(backup).await
    {
        debug!(
            "Could not remove old artwork backup {}: {}",
            backup.display(),
            e
        );
    }
    match tokio::fs::copy(original, backup).await {
        Ok(_) => {
            debug!("Created backup: {}", backup.display());
            true
        }
        Err(e) => {
            error!("Failed to create backup for {}: {}", original.display(), e);
            false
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

fn write_artwork_tag_blocking(path: &Path, image_bytes: &[u8]) -> Result<(), String> {
    let mut tagged = Probe::open(path)
        .map_err(|e| format!("open: {e}"))?
        .read()
        .map_err(|e| format!("read: {e}"))?;
    let tag_type = tagged.primary_tag_type();
    if tagged.primary_tag().is_none() {
        let default_type = match tagged.file_type() {
            FileType::Flac | FileType::Vorbis | FileType::Opus => TagType::VorbisComments,
            FileType::Mpeg | FileType::Aac | FileType::Aiff => TagType::Id3v2,
            FileType::Mp4 => TagType::Mp4Ilst,
            _ => tag_type,
        };
        tagged.insert_tag(Tag::new(default_type));
    }
    let tag = if tagged.primary_tag().is_some() {
        tagged.primary_tag_mut()
    } else {
        tagged.first_tag_mut()
    }
    .ok_or_else(|| "no writable tag".to_string())?;

    while !tag.pictures().is_empty() {
        tag.remove_picture(0);
    }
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
    let picture = Picture::unchecked(image_bytes.to_vec())
        .pic_type(PictureType::CoverFront)
        .mime_type(mime)
        .description("Album Cover")
        .build();
    tag.push_picture(picture);
    tag.save_to_path(path, WriteOptions::default())
        .map_err(|e| format!("save: {e}"))?;
    Ok(())
}

/// Embed raw image bytes into an audio file asynchronously with backup/restore.
pub async fn embed_artwork_in_file(path: &Path, image_bytes: Vec<u8>) -> bool {
    info!("Starting artwork embedding for: {}", path.display());
    if !is_supported_format(path) {
        warn!(
            "Unsupported file format for artwork embedding: {}",
            path.display()
        );
        return false;
    }
    if image_bytes.is_empty() {
        warn!("No artwork data provided for: {}", path.display());
        return false;
    }
    let backup = backup_path_for(path);
    if !create_backup(path, &backup).await {
        error!("Failed to create backup for: {}", path.display());
        return false;
    }

    let path_owned = path.to_path_buf();
    let task_result =
        tokio::task::spawn_blocking(move || write_artwork_tag_blocking(&path_owned, &image_bytes))
            .await;
    let success = match task_result {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            error!("Artwork embedding failed for {}: {}", path.display(), e);
            false
        }
        Err(e) => {
            error!(
                "Artwork embedding task failed for {}: {}",
                path.display(),
                e
            );
            false
        }
    };
    if !success {
        warn!(
            "Artwork embedding failed, restoring backup for: {}",
            path.display()
        );
        restore_from_backup(path, &backup).await;
        return false;
    }
    if tokio::fs::metadata(&backup).await.is_ok()
        && let Err(e) = tokio::fs::remove_file(&backup).await
    {
        warn!(
            "Could not delete artwork backup {}: {}",
            backup.display(),
            e
        );
    }
    debug!("Successfully wrote artwork to file: {}", path.display());
    info!("Successfully embedded artwork in: {}", path.display());
    true
}

/// Java-compatible base64 entry point.
pub async fn embed_artwork_base64_in_file(path: &Path, base64_artwork: &str) -> bool {
    if !is_supported_format(path) {
        warn!(
            "Unsupported file format for artwork embedding: {}",
            path.display()
        );
        return false;
    }
    if base64_artwork.trim().is_empty() {
        warn!("No artwork data provided for: {}", path.display());
        return false;
    }
    let Some(image_bytes) = decode_base64_artwork(base64_artwork) else {
        error!("Failed to decode artwork data for: {}", path.display());
        return false;
    };
    embed_artwork_in_file(path, image_bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_formats_and_tag_format_match_java() {
        for (name, format) in [
            ("song.mp3", "ID3v2"),
            ("SONG.FLAC", "Vorbis"),
            ("song.m4a", "MP4"),
            ("song.ogg", "Vorbis"),
            ("song.wav", "ID3v2"),
        ] {
            assert!(is_supported_format_name(name));
            assert_eq!(tag_format(name), format);
        }
        assert!(!is_supported_format_name("song.txt"));
        assert!(!is_supported_format_name("song"));
        assert_eq!(tag_format("song.mp4"), "UNKNOWN");
    }

    #[test]
    fn dimension_rules_match_java_threshold() {
        assert!(!existing_artwork_is_adequate((199, 199)));
        assert!(!existing_artwork_is_adequate((199, 10)));
        assert!(existing_artwork_is_adequate((200, 10)));
        assert!(existing_artwork_is_adequate((10, 200)));
        assert!(existing_artwork_is_adequate((500, 500)));
    }

    #[test]
    fn image_dimensions_parse_common_headers() {
        let mut png = vec![0u8; 24];
        png[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&300u32.to_be_bytes());
        png[20..24].copy_from_slice(&150u32.to_be_bytes());
        assert_eq!(image_dimensions(&png), Some((300, 150)));

        let mut gif = vec![0u8; 10];
        gif[0..6].copy_from_slice(b"GIF89a");
        gif[6..8].copy_from_slice(&64u16.to_le_bytes());
        gif[8..10].copy_from_slice(&32u16.to_le_bytes());
        assert_eq!(image_dimensions(&gif), Some((64, 32)));

        let mut bmp = vec![0u8; 26];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[18..22].copy_from_slice(&120i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-80i32).to_le_bytes());
        assert_eq!(image_dimensions(&bmp), Some((120, 80)));

        let mut jpeg = vec![0u8; 32];
        jpeg[0] = 0xFF;
        jpeg[1] = 0xD8;
        jpeg[2] = 0xFF;
        jpeg[3] = 0xC0;
        jpeg[4..6].copy_from_slice(&17u16.to_be_bytes());
        jpeg[6] = 8; // precision
        jpeg[7..9].copy_from_slice(&100u16.to_be_bytes()); // height
        jpeg[9..11].copy_from_slice(&200u16.to_be_bytes()); // width
        assert_eq!(image_dimensions(&jpeg), Some((200, 100)));

        let mut webp = vec![0u8; 30];
        webp[0..4].copy_from_slice(b"RIFF");
        webp[8..12].copy_from_slice(b"WEBP");
        webp[12..16].copy_from_slice(b"VP8X");
        let w = 255u32; // stored as width-1
        let h = 127u32;
        webp[24] = (w & 0xFF) as u8;
        webp[25] = ((w >> 8) & 0xFF) as u8;
        webp[26] = ((w >> 16) & 0xFF) as u8;
        webp[27] = (h & 0xFF) as u8;
        webp[28] = ((h >> 8) & 0xFF) as u8;
        webp[29] = ((h >> 16) & 0xFF) as u8;
        assert_eq!(image_dimensions(&webp), Some((256, 128)));

        assert_eq!(image_dimensions(b"not an image"), None);
        assert_eq!(image_dimensions(&[]), None);
    }

    #[test]
    fn backup_path_appends_java_suffix() {
        let path = Path::new("/music/track.mp3");
        assert_eq!(
            backup_path_for(path),
            PathBuf::from("/music/track.mp3.jmedia.backup")
        );
    }

    #[test]
    fn base64_decode_accepts_valid_and_rejects_invalid() {
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &[1u8, 2, 3, 4][..],
        );
        assert_eq!(decode_base64_artwork(&encoded), Some(vec![1, 2, 3, 4]));
        assert!(decode_base64_artwork("!!!not-base64!!!").is_none());
    }
}
