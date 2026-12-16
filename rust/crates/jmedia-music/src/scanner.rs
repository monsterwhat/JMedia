//! Music library scanning and song maintenance (`SettingsController.scanLibrary`,
//! `processFile`, `SongService.rescanSong` / `clearSongsByDirectory`,
//! `MetadataService.extractMetadata`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use jmedia_db::music_repo::{self, SongRow};
use sqlx::SqlitePool;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::artwork;
use crate::tags;

/// Extensions the scanner treats as audio (`SettingsController.SUPPORTED_AUDIO_EXTENSIONS`).
pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    ".mp3", ".flac", ".m4a", ".ogg", ".wav", ".opus", ".aac", ".aiff", ".aif",
];

#[derive(Debug, Default, Clone)]
pub struct ScanSummary {
    pub found: usize,
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
    pub orphans_removed: usize,
}

fn is_audio_file_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    SUPPORTED_AUDIO_EXTENSIONS
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Recursively collect audio files, skipping hidden entries (like `._song.m4a`).
async fn collect_audio_files(folder: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Scan: cannot read directory {}: {}", dir.display(), e);
                continue;
            }
        };
        loop {
            let entry = match rd.next_entry().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(e) => {
                    warn!(
                        "Scan: directory iteration error in {}: {}",
                        dir.display(),
                        e
                    );
                    break;
                }
            };
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if name.starts_with('.') {
                    continue;
                }
                if is_audio_file_name(&name) {
                    out.push(entry.path());
                }
            }
        }
    }
    out.sort();
    out
}

/// Relative library path with forward slashes (`toURI().relativize().getPath()`).
fn relative_path(root: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(root).unwrap_or(file);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

async fn file_size_and_mtime(path: &Path) -> Option<(i64, i64)> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    let size = meta.len() as i64;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some((size, mtime))
}

async fn read_metadata_blocking(
    path: PathBuf,
    file_name: String,
    parent_dir: String,
) -> Option<tags::ExtractedMetadata> {
    match tokio::task::spawn_blocking(move || tags::read_metadata(&path, &file_name, &parent_dir))
        .await
    {
        Ok(res) => res,
        Err(e) => {
            error!("Scan: metadata task failed: {}", e);
            None
        }
    }
}

fn apply_extracted(
    song: &mut SongRow,
    extracted: &tags::ExtractedMetadata,
    artwork_path: Option<String>,
) {
    song.title = Some(extracted.title.clone());
    song.artist = Some(extracted.artist.clone());
    song.album = Some(extracted.album.clone());
    song.album_artist = extracted.album_artist.clone();
    song.genre = Some(extracted.genre.clone());
    song.lyrics = extracted.lyrics.clone();
    song.track_number = extracted.track_number;
    song.disc_number = extracted.disc_number;
    song.date = extracted.date.clone();
    song.release_date = extracted.release_date.clone();
    song.bpm = extracted.bpm;
    song.duration_seconds = extracted.duration_seconds;
    song.explicit = extracted.explicit;
    song.musicbrainz_id = extracted.musicbrainz_id.clone();
    song.artwork_path = artwork_path;
}

/// Apply cached enrichment (`SongEnrichmentService.applyToSong`) without hitting any
/// external API. Returns true when the song was modified.
async fn apply_cached_enrichment(music: &SqlitePool, song: &mut SongRow) -> bool {
    let key = music_repo::enrichment_cache_key(song.artist.as_deref(), song.title.as_deref());
    let row = match music_repo::find_enrichment_by_cache_key(music, &key).await {
        Ok(Some(r)) => r,
        Ok(None) => return false,
        Err(e) => {
            warn!("Enrichment cache lookup failed for '{}': {}", key, e);
            return false;
        }
    };
    let (_key, _artist, _title, album, genre, release_date, bpm, artwork_path, _artwork_source) =
        row;
    let mut changed = false;
    if let Some(album) = album.filter(|v| !v.trim().is_empty())
        && song
            .album
            .as_deref()
            .map(|v| v.is_empty() || v == "Unknown Album")
            .unwrap_or(true)
    {
        song.album = Some(album);
        changed = true;
    }
    if let Some(genre) = genre.filter(|v| !v.trim().is_empty())
        && song
            .genre
            .as_deref()
            .map(|v| v.is_empty() || v == "Unknown Genre")
            .unwrap_or(true)
    {
        song.genre = Some(genre);
        changed = true;
    }
    if let Some(rd) = release_date.filter(|v| !v.trim().is_empty())
        && song
            .release_date
            .as_deref()
            .map(|v| v.trim().is_empty())
            .unwrap_or(true)
    {
        song.release_date = Some(rd);
        changed = true;
    }
    if let Some(bpm) = bpm.filter(|v| *v > 0)
        && song.bpm == 0
    {
        song.bpm = bpm;
        changed = true;
    }
    if let Some(ap) = artwork_path.filter(|v| !v.trim().is_empty())
        && !song.has_artwork()
    {
        song.artwork_path = Some(ap);
        changed = true;
    }
    changed
}

impl ScanSummary {
    fn merge(&mut self, other: ScanSummary) {
        self.added += other.added;
        self.updated += other.updated;
        self.skipped += other.skipped;
        self.failed += other.failed;
        self.orphans_removed += other.orphans_removed;
    }
}

fn record_scan_progress(processed: &AtomicUsize, total: usize) {
    let done = processed.fetch_add(1, Ordering::Relaxed) + 1;
    if done.is_multiple_of(50) || done == total {
        info!("Processed {} / {} files...", done, total);
    }
}

/// Scan the library (or one directory override) into the music database.
///
/// `library_root` is the configured music library path; song paths are stored
/// relative to it. Metadata reads and DB writes run on a small worker pool,
/// matching Java `SettingsController.performScan`'s parallel execution.
pub async fn scan_library(
    music: &SqlitePool,
    library_root: &Path,
    artwork_dir: &Path,
    dir_override: Option<&Path>,
) -> ScanSummary {
    let mut summary = ScanSummary::default();
    let folder = dir_override.unwrap_or(library_root);
    match tokio::fs::metadata(folder).await {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            info!("Music folder does not exist: {}", folder.display());
            return summary;
        }
    }

    let files = collect_audio_files(folder).await;
    summary.found = files.len();
    info!(
        "Found {} audio files in {}. Starting parallel metadata read...",
        files.len(),
        folder.display()
    );

    // One indexed query for the existing library instead of one lookup per file.
    let existing_map: HashMap<String, SongRow> = music_repo::find_all_songs(music)
        .await
        .unwrap_or_else(|e| {
            error!("Scan: failed to preload existing songs: {}", e);
            Vec::new()
        })
        .into_iter()
        .filter_map(|song| song.path.clone().map(|path| (path, song)))
        .collect();

    let total_files = files.len();
    let files = Arc::new(files);
    let existing_map = Arc::new(existing_map);
    let root = Arc::new(library_root.to_path_buf());
    let artwork_dir = Arc::new(artwork_dir.to_path_buf());
    let next_index = Arc::new(AtomicUsize::new(0));
    let processed = Arc::new(AtomicUsize::new(0));
    let worker_count = std::env::var("JMEDIA_MUSIC_SCAN_WORKERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(4, 16)
        })
        .min(total_files.max(1));

    let mut workers = JoinSet::new();
    for _ in 0..worker_count {
        let files = Arc::clone(&files);
        let existing_map = Arc::clone(&existing_map);
        let root = Arc::clone(&root);
        let artwork_dir = Arc::clone(&artwork_dir);
        let next_index = Arc::clone(&next_index);
        let processed = Arc::clone(&processed);
        let music = music.clone();
        workers.spawn(async move {
            let mut local = ScanSummary::default();
            loop {
                let index = next_index.fetch_add(1, Ordering::Relaxed);
                if index >= files.len() {
                    break;
                }
                let abs = &files[index];
                let rel = relative_path(&root, abs);
                let Some((size, last_modified)) = file_size_and_mtime(abs).await else {
                    local.failed += 1;
                    record_scan_progress(&processed, total_files);
                    continue;
                };
                let existing = existing_map.get(&rel).cloned();
                if let Some(song) = &existing
                    && song.size == Some(size)
                    && song.last_modified == Some(last_modified)
                {
                    local.skipped += 1;
                    record_scan_progress(&processed, total_files);
                    continue;
                }

                let file_name = abs
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let parent_dir = abs
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();

                let Some(extracted) =
                    read_metadata_blocking(abs.clone(), file_name, parent_dir).await
                else {
                    warn!(
                        "Rejected song for metadata extraction: {} (unreadable or corrupt)",
                        rel
                    );
                    local.failed += 1;
                    record_scan_progress(&processed, total_files);
                    continue;
                };
                let artwork_path = match &extracted.artwork {
                    Some(bytes) => artwork::save_artwork_async(&artwork_dir, bytes).await,
                    None => None,
                };

                let mut is_new = existing.is_none();
                let mut song = match existing {
                    Some(song) => song,
                    None => {
                        // Try to reuse an existing row with the same artist/title/duration.
                        let reused = if extracted.duration_seconds > 0 {
                            music_repo::find_by_title_artist_and_duration(
                                &music,
                                &extracted.title,
                                &extracted.artist,
                                extracted.duration_seconds,
                            )
                            .await
                            .unwrap_or(None)
                        } else {
                            None
                        };
                        match reused {
                            Some(mut found) => {
                                info!(
                                    "Found existing song by title/artist/duration: {} by {}. Updating path from {} to {}",
                                    extracted.title,
                                    extracted.artist,
                                    found.path.as_deref().unwrap_or(""),
                                    rel
                                );
                                found.path = Some(rel.clone());
                                is_new = false;
                                found
                            }
                            None => SongRow {
                                path: Some(rel.clone()),
                                date_added: Some(music_repo::now_local_iso()),
                                ..Default::default()
                            },
                        }
                    }
                };

                apply_extracted(&mut song, &extracted, artwork_path);
                song.path = Some(rel.clone());
                song.size = Some(size);
                song.last_modified = Some(last_modified);

                if let Err(e) = music_repo::save_song(&music, &mut song).await {
                    error!("Scan: failed to save song {}: {}", rel, e);
                    local.failed += 1;
                    record_scan_progress(&processed, total_files);
                    continue;
                }
                if apply_cached_enrichment(&music, &mut song).await
                    && let Err(e) = music_repo::save_song(&music, &mut song).await
                {
                    error!("Scan: failed to re-save enriched song {}: {}", rel, e);
                }
                if is_new {
                    local.added += 1;
                } else {
                    local.updated += 1;
                }
                record_scan_progress(&processed, total_files);
            }
            local
        });
    }

    while let Some(result) = workers.join_next().await {
        match result {
            Ok(local) => summary.merge(local),
            Err(e) => error!("Scan: worker task failed: {}", e),
        }
    }

    // Orphan cleanup: remove songs whose audio files no longer exist on disk.
    if let Ok(all_songs) = music_repo::find_all_songs(music).await {
        for song in all_songs {
            let exists = match song.path.as_deref() {
                Some(p) if !p.trim().is_empty() => {
                    tokio::fs::metadata(library_root.join(p)).await.is_ok()
                }
                _ => false,
            };
            if !exists {
                info!(
                    "[OrphanCleanup] Removing: {} - {} / {}",
                    song.id,
                    song.artist.as_deref().unwrap_or(""),
                    song.title.as_deref().unwrap_or("")
                );
                match music_repo::delete_song_with_preservation(music, &song).await {
                    Ok(()) => summary.orphans_removed += 1,
                    Err(e) => warn!("[OrphanCleanup] Failed to remove song {}: {}", song.id, e),
                }
            }
        }
    }

    info!(
        "Scan completed: found={} added={} updated={} skipped={} failed={} orphansRemoved={}",
        summary.found,
        summary.added,
        summary.updated,
        summary.skipped,
        summary.failed,
        summary.orphans_removed
    );
    summary
}

/// Re-extract metadata for one existing song and update the row in place
/// (`SongService.rescanSong`).
pub async fn rescan_song(
    music: &SqlitePool,
    library_root: &Path,
    artwork_dir: &Path,
    song_id: i64,
) -> Result<(), String> {
    let Some(mut song) = music_repo::find_song(music, song_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err(format!("Song with ID {song_id} not found."));
    };
    let Some(rel) = song.path.clone().filter(|p| !p.trim().is_empty()) else {
        return Err("Song file not found".to_string());
    };
    let abs = library_root.join(&rel);
    let file_name = abs
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent_dir = abs
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let extracted = read_metadata_blocking(abs.clone(), file_name, parent_dir)
        .await
        .ok_or_else(|| "Failed to extract metadata".to_string())?;
    let artwork_path = match &extracted.artwork {
        Some(bytes) => artwork::save_artwork_async(artwork_dir, bytes).await,
        None => None,
    };
    let original_id = song.id;
    let original_date_added = song.date_added.clone();
    apply_extracted(&mut song, &extracted, artwork_path);
    song.id = original_id;
    song.date_added = original_date_added;
    song.path = Some(rel);
    if let Some((size, mtime)) = file_size_and_mtime(&abs).await {
        song.size = Some(size);
        song.last_modified = Some(mtime);
    }
    music_repo::save_song(music, &mut song)
        .await
        .map_err(|e| e.to_string())?;
    // Refresh the enrichment cache with the freshly rescanned metadata.
    let key = music_repo::enrichment_cache_key(song.artist.as_deref(), song.title.as_deref());
    if let Err(e) = music_repo::save_enrichment(
        music,
        &key,
        song.artist.as_deref(),
        song.title.as_deref(),
        song.album.as_deref(),
        song.genre.as_deref(),
        song.release_date.as_deref(),
        song.bpm,
        song.artwork_path.as_deref(),
    )
    .await
    {
        warn!("Failed to cache rescanned metadata for {}: {}", key, e);
    }
    Ok(())
}

/// `SongService.clearSongsByDirectory`: drop playback state, history, playlist links,
/// analyses and (optionally prefix-filtered) songs, then sweep orphan artwork.
pub async fn clear_songs(
    music: &SqlitePool,
    artwork_dir: &Path,
    dir_path: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playback_state")
        .execute(music)
        .await?;
    sqlx::query("DELETE FROM playback_history")
        .execute(music)
        .await?;
    sqlx::query("DELETE FROM playlist_song")
        .execute(music)
        .await?;
    sqlx::query("DELETE FROM song_analysis")
        .execute(music)
        .await?;
    match dir_path.filter(|p| !p.trim().is_empty()) {
        Some(prefix) => {
            let pattern = format!("{}%", prefix.trim_end_matches(['/', '\\']));
            sqlx::query("DELETE FROM song WHERE path LIKE ?1")
                .bind(&pattern)
                .execute(music)
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM song").execute(music).await?;
        }
    }
    sqlx::query("DELETE FROM song_analysis WHERE song_id NOT IN (SELECT id FROM song)")
        .execute(music)
        .await?;
    artwork::cleanup_orphans(music, artwork_dir).await;
    Ok(())
}
