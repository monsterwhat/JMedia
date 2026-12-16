//! Artwork cache (`~/.jmedia/artwork`): content-addressed files keyed by SHA-256
//! (port of `Services/ArtworkService.java`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tracing::{error, warn};

const ARTWORK_DIR: &str = "artwork";

/// Sniff the image extension from magic bytes (defaults to `.jpg`).
pub fn sniff_extension(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return ".jpg";
    }
    if bytes.len() >= 8 && bytes[0] == 0x89 && &bytes[1..4] == b"PNG" {
        return ".png";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return ".webp";
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"GIF8" {
        return ".gif";
    }
    ".jpg"
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Save artwork bytes as a content-addressed file; returns the stored filename
/// (e.g. `abc123...jpg`) or `None` when writing fails.
pub async fn save_artwork_async(artwork_dir: &Path, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let owned = bytes.to_vec();
    let (ext, hash) =
        tokio::task::spawn_blocking(move || (sniff_extension(&owned), sha256_hex(&owned)))
            .await
            .ok()?;
    let filename = format!("{hash}{ext}");
    let target = artwork_dir.join(&filename);
    if tokio::fs::metadata(&target).await.is_ok() {
        return Some(filename);
    }
    if let Err(e) = tokio::fs::create_dir_all(artwork_dir).await {
        error!(
            "Failed to create artwork directory {}: {}",
            artwork_dir.display(),
            e
        );
        return None;
    }
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = artwork_dir.join(format!(
        ".{hash}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = tokio::fs::write(&tmp, bytes).await {
        error!("Failed to write artwork file {}: {}", tmp.display(), e);
        return None;
    }
    if let Err(e) = tokio::fs::rename(&tmp, &target).await {
        // Another scan worker may have stored the same content-addressed image
        // concurrently; that is success as long as the target exists.
        if tokio::fs::metadata(&target).await.is_ok() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Some(filename);
        }
        error!(
            "Failed to move artwork file into place {}: {}",
            target.display(),
            e
        );
        let _ = tokio::fs::remove_file(&tmp).await;
        return None;
    }
    Some(filename)
}

/// Resolve an artwork reference (filename or `artwork/<name>`) to a safe path
/// inside the artwork directory.
pub fn resolve_file(artwork_dir: &Path, relative: &str) -> PathBuf {
    let mut filename = relative.trim();
    if let Some(rest) = filename.strip_prefix(&format!("{ARTWORK_DIR}/")) {
        filename = rest;
    }
    if let Some(rest) = filename.strip_prefix(&format!("{ARTWORK_DIR}\\")) {
        filename = rest;
    }
    let base = Path::new(filename)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    artwork_dir.join(base)
}

pub fn content_type(relative: &str) -> &'static str {
    let lower = relative.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else {
        "image/jpeg"
    }
}

/// Delete artwork files no longer referenced by any song or enrichment row.
pub async fn cleanup_orphans(music: &SqlitePool, artwork_dir: &Path) -> usize {
    let mut removed = 0;
    let mut rd = match tokio::fs::read_dir(artwork_dir).await {
        Ok(rd) => rd,
        Err(_) => return 0,
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        let path = entry.path();
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        if ft.is_dir() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().to_string();
        match is_artwork_referenced(music, &filename).await {
            Ok(true) => {}
            Ok(false) => match tokio::fs::remove_file(&path).await {
                Ok(()) => removed += 1,
                Err(e) => warn!("Failed to remove orphan artwork {}: {}", path.display(), e),
            },
            Err(e) => error!("Failed to check artwork references for {}: {}", filename, e),
        }
    }
    removed
}

async fn is_artwork_referenced(music: &SqlitePool, filename: &str) -> Result<bool, sqlx::Error> {
    let prefixed = format!("{ARTWORK_DIR}/{filename}");
    let song_refs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM song WHERE artwork_path = ?1 OR artwork_path = ?2",
    )
    .bind(filename)
    .bind(&prefixed)
    .fetch_one(music)
    .await?;
    if song_refs > 0 {
        return Ok(true);
    }
    let enrich_refs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM song_enrichment WHERE artwork_path = ?1 OR artwork_path = ?2",
    )
    .bind(filename)
    .bind(&prefixed)
    .fetch_one(music)
    .await?;
    Ok(enrich_refs > 0)
}

/// Delete an artwork file when nothing references it (`deleteIfUnreferenced`).
pub async fn delete_if_unreferenced(music: &SqlitePool, artwork_dir: &Path, relative: &str) {
    let mut filename = relative.trim();
    if let Some(rest) = filename.strip_prefix(&format!("{ARTWORK_DIR}/")) {
        filename = rest;
    }
    match is_artwork_referenced(music, filename).await {
        Ok(true) => {}
        Ok(false) => {
            let path = resolve_file(artwork_dir, relative);
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn!(
                    "Failed to delete unreferenced artwork {}: {}",
                    path.display(),
                    e
                );
            }
        }
        Err(e) => error!("Failed to check artwork references for {}: {}", filename, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_and_hash() {
        assert_eq!(sniff_extension(&[0xFF, 0xD8, 0xFF, 0xE0]), ".jpg");
        assert_eq!(sniff_extension(b"\x89PNG\r\n\x1a\nrest"), ".png");
        assert_eq!(sniff_extension(b"RIFF1234WEBPxxxx"), ".webp");
        assert_eq!(sniff_extension(b"GIF89a"), ".gif");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn resolve_strips_dirs() {
        let dir = Path::new("/tmp/art");
        assert_eq!(resolve_file(dir, "artwork/abc.jpg"), dir.join("abc.jpg"));
        assert_eq!(resolve_file(dir, "abc.jpg"), dir.join("abc.jpg"));
    }
}
