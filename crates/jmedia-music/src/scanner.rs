//! Music library scanning and song maintenance (`SettingsController.scanLibrary`,
//! `processFile`, `SongService.rescanSong` / `clearSongsByDirectory`,
//! `MetadataService.extractMetadata`).

use std::collections::HashMap;
use std::io::Write;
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

/// `GzipJsonConverter.convertToDatabaseColumn` encoding for the analysis
/// JSON columns (header byte 0 = raw, 1 = gzip when >= 64 bytes and smaller).
fn encode_analysis_blob(text: &str) -> Vec<u8> {
    const MIN_GZIP_SIZE: usize = 64;
    let raw = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len() + 1);
    if raw.len() >= MIN_GZIP_SIZE {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        match encoder.write_all(raw).and_then(|_| encoder.finish()) {
            Ok(compressed) if compressed.len() + 1 < raw.len() => {
                out.push(0x01);
                out.extend_from_slice(&compressed);
                return out;
            }
            Ok(_) => {}
            Err(e) => warn!(
                "GzipJsonConverter: gzip compression failed for {} bytes: {}",
                raw.len(),
                e
            ),
        }
    }
    out.push(0x00);
    out.extend_from_slice(raw);
    out
}

async fn persist_restored_analysis(
    music: &SqlitePool,
    song_id: i64,
    analysis: &crate::analysis_tag::DecodedAnalysis,
) -> Result<(), String> {
    let beat_times = encode_analysis_blob(&analysis.beat_times_json);
    let segment_features = encode_analysis_blob(&analysis.segment_features_json);
    let similar_beats = encode_analysis_blob(&analysis.similar_beats_json);
    let beat_metadata = encode_analysis_blob(&analysis.beat_metadata_json);
    let existing_id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM song_analysis WHERE song_id = ?1 LIMIT 1")
            .bind(song_id)
            .fetch_optional(music)
            .await
            .map_err(|e| {
                error!("Failed to look up analysis row for song {}: {}", song_id, e);
                e.to_string()
            })?;
    if let Some(id) = existing_id {
        sqlx::query(
            "UPDATE song_analysis SET beat_times_json = ?2, segment_features_json = ?3, \
             similar_beats_json = ?4, beat_metadata_json = ?5, beat_count = ?6, \
             average_bpm = ?7, analysis_timestamp = ?8, status = 'COMPLETED', \
             error_message = NULL WHERE id = ?1",
        )
        .bind(id)
        .bind(beat_times.as_slice())
        .bind(segment_features.as_slice())
        .bind(similar_beats.as_slice())
        .bind(beat_metadata.as_slice())
        .bind(analysis.beat_count)
        .bind(analysis.average_bpm)
        .bind(analysis.analysis_timestamp)
        .execute(music)
        .await
        .map_err(|e| {
            error!(
                "Failed to update restored analysis for song {}: {}",
                song_id, e
            );
            e.to_string()
        })?;
    } else {
        sqlx::query(
            "INSERT INTO song_analysis (song_id, beat_times_json, segment_features_json, \
             similar_beats_json, beat_metadata_json, beat_count, average_bpm, \
             analysis_timestamp, status, error_message) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'COMPLETED', NULL)",
        )
        .bind(song_id)
        .bind(beat_times.as_slice())
        .bind(segment_features.as_slice())
        .bind(similar_beats.as_slice())
        .bind(beat_metadata.as_slice())
        .bind(analysis.beat_count)
        .bind(analysis.average_bpm)
        .bind(analysis.analysis_timestamp)
        .execute(music)
        .await
        .map_err(|e| {
            error!(
                "Failed to save restored analysis for song {}: {}",
                song_id, e
            );
            e.to_string()
        })?;
    }
    info!(
        "Restored audio analysis from embedded tag for song {}",
        song_id
    );
    Ok(())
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
    let rel = song.path.clone().unwrap_or_default();
    let abs = library_root.join(&rel);
    if tokio::fs::metadata(&abs).await.is_err() {
        return Err(format!("Song file not found at {}", abs.display()));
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
    let Some(extracted) = read_metadata_blocking(abs.clone(), file_name, parent_dir).await else {
        warn!("Failed to extract metadata during rescan for song: {}", rel);
        return Ok(());
    };
    let artwork_path = match &extracted.artwork {
        Some(bytes) => artwork::save_artwork_async(artwork_dir, bytes).await,
        None => None,
    };
    let existing_completed = match sqlx::query_scalar::<_, String>(
        "SELECT status FROM song_analysis WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(music)
    .await
    {
        Ok(Some(status)) => status == "COMPLETED",
        Ok(None) => false,
        Err(e) => {
            error!(
                "Failed to read existing analysis status for song {}: {}",
                song_id, e
            );
            return Err(e.to_string());
        }
    };
    let restored_analysis = if existing_completed {
        None
    } else {
        let abs_for_analysis = abs.clone();
        match tokio::task::spawn_blocking(move || tags::read_embedded_analysis(&abs_for_analysis))
            .await
        {
            Ok(analysis) => analysis,
            Err(e) => {
                warn!(
                    "Failed to read embedded analysis for song {}: {}",
                    song_id, e
                );
                None
            }
        }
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
    if !existing_completed && let Some(analysis) = restored_analysis {
        persist_restored_analysis(music, song_id, &analysis).await?;
    }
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

/// Case/whitespace-insensitive key part for duplicate detection
/// (`SettingsController.normalizeDuplicateKey`).
fn normalize_duplicate_key(value: &str) -> String {
    value
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

struct DuplicateFile {
    path: PathBuf,
    relative_path: String,
    from_import: bool,
    modified_ms: i64,
}

/// Summary of `SettingsController.deleteDuplicateSongs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DuplicateCleanupSummary {
    pub scanned_files: usize,
    pub duplicate_files: usize,
    pub files_deleted: usize,
    pub orphans_removed: usize,
}

/// Delete orphan song rows (`SongService.deleteOrphanSongs`): rows whose file no
/// longer exists under `library_root`. Uses playlist-preserving deletes and
/// removes unreferenced artwork.
async fn delete_orphan_song_rows(
    music: &SqlitePool,
    library_root: &Path,
    artwork_dir: &Path,
) -> usize {
    let songs = match music_repo::find_all_songs(music).await {
        Ok(songs) => songs,
        Err(e) => {
            warn!("[OrphanCleanup] Failed to list songs: {}", e);
            return 0;
        }
    };
    let mut removed = 0usize;
    for song in songs {
        let exists = match song.path.as_deref().filter(|p| !p.trim().is_empty()) {
            Some(rel) => tokio::fs::metadata(library_root.join(rel)).await.is_ok(),
            None => false,
        };
        if exists {
            continue;
        }
        info!(
            "[OrphanCleanup] Removing: {} - {} / {}",
            song.id,
            song.artist.as_deref().unwrap_or(""),
            song.title.as_deref().unwrap_or("")
        );
        match music_repo::delete_song_with_preservation(music, &song).await {
            Ok(()) => {
                if let Some(art) = song.artwork_path.as_deref() {
                    artwork::delete_if_unreferenced(music, artwork_dir, art).await;
                }
                removed += 1;
            }
            Err(e) => warn!("[OrphanCleanup] Failed to remove song {}: {}", song.id, e),
        }
    }
    removed
}

/// Public wrapper used by `/api/settings/{profileId}/cleanOrphans`.
pub async fn clean_orphan_songs(
    music: &SqlitePool,
    library_root: &Path,
    artwork_dir: &Path,
) -> usize {
    delete_orphan_song_rows(music, library_root, artwork_dir).await
}

/// `SettingsController.deleteDuplicateSongs`: scan audio files under the library
/// (or a specific directory), group by normalized title/artist/album/duration,
/// keep main-library copies over import copies (older files first within a
/// source), and delete the duplicate files together with their DB rows while
/// preserving playlist/history references.
pub async fn delete_duplicate_songs(
    music: &SqlitePool,
    library_root: &Path,
    artwork_dir: &Path,
    dir_path: Option<&str>,
    dry_run: bool,
) -> Result<DuplicateCleanupSummary, sqlx::Error> {
    let mut summary = DuplicateCleanupSummary::default();
    let scan_all = dir_path.map(|p| p.trim().is_empty()).unwrap_or(true);
    let import_folder = library_root.join("import");
    let roots: Vec<PathBuf> = if scan_all {
        vec![library_root.to_path_buf(), import_folder.clone()]
    } else {
        vec![PathBuf::from(dir_path.unwrap().trim())]
    };
    let label = if scan_all {
        "all music".to_string()
    } else {
        dir_path.unwrap().to_string()
    };
    info!(
        "[DuplicateCheck] {} — scanning {}",
        if dry_run {
            "Dry run"
        } else {
            "Deleting duplicate songs"
        },
        label
    );

    let mut groups: HashMap<String, Vec<DuplicateFile>> = HashMap::new();
    for root in roots {
        match tokio::fs::metadata(&root).await {
            Ok(m) if m.is_dir() => {}
            _ => {
                info!(
                    "[DuplicateCheck] Folder does not exist, skipping: {}",
                    root.display()
                );
                continue;
            }
        }
        let files = collect_audio_files(&root).await;
        info!(
            "[DuplicateCheck] {} candidate file(s) under {}",
            files.len(),
            root.display()
        );
        let file_count = files.len();
        let mut processed = 0usize;
        for file in files {
            let from_import = file.starts_with(&import_folder);
            // A full scan visits the import folder on its own; do not count it twice.
            if scan_all && root == library_root && from_import {
                continue;
            }
            let file_name = file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let parent_dir = file
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let metadata = read_metadata_blocking(file.clone(), file_name, parent_dir).await;
            processed += 1;
            if processed.is_multiple_of(500) {
                info!("[DuplicateCheck] scanned {}/{}", processed, file_count);
            }
            let Some(metadata) = metadata else {
                error!(
                    "[DuplicateCheck] Skipping unidentifiable file (metadata extraction failed): {}",
                    file.display()
                );
                continue;
            };
            let modified_ms = tokio::fs::metadata(&file)
                .await
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let key = format!(
                "{}\u{0}{}\u{0}{}\u{0}{}",
                normalize_duplicate_key(&metadata.title),
                normalize_duplicate_key(&metadata.artist),
                normalize_duplicate_key(&metadata.album),
                metadata.duration_seconds
            );
            groups.entry(key).or_default().push(DuplicateFile {
                relative_path: relative_path(library_root, &file),
                path: file,
                from_import,
                modified_ms,
            });
        }
    }
    summary.scanned_files = groups.values().map(Vec::len).sum();
    if summary.scanned_files == 0 {
        info!(
            "[DuplicateCheck] No songs found in {} to check for duplicates.",
            label
        );
        return Ok(summary);
    }

    let mut to_delete: Vec<DuplicateFile> = Vec::new();
    for (_, mut group) in groups {
        if group.len() < 2 {
            continue;
        }
        // Keep main-library copies over import copies, then the older file.
        group.sort_by(|a, b| {
            a.from_import
                .cmp(&b.from_import)
                .then_with(|| a.modified_ms.cmp(&b.modified_ms))
                .then_with(|| a.path.cmp(&b.path))
        });
        to_delete.extend(group.into_iter().skip(1));
    }
    summary.duplicate_files = to_delete.len();
    info!(
        "[DuplicateCheck] Scanned {} identifiable file(s); found {} duplicate file(s) to {}.",
        summary.scanned_files,
        summary.duplicate_files,
        if dry_run { "report" } else { "delete" }
    );
    if dry_run {
        for dup in &to_delete {
            info!(
                "[DuplicateCheck] Would delete duplicate ({}): {}",
                if dup.from_import { "import" } else { "main" },
                dup.path.display()
            );
        }
        return Ok(summary);
    }

    for dup in to_delete {
        let song = match music_repo::find_song_by_path(music, &dup.relative_path).await {
            Ok(song) => song,
            Err(e) => {
                warn!(
                    "[DuplicateCheck] Failed to look up DB row for {}: {}",
                    dup.relative_path, e
                );
                continue;
            }
        };
        let mut db_deleted = true;
        if let Some(song) = &song {
            match music_repo::delete_song_with_preservation(music, song).await {
                Ok(()) => {
                    if let Some(art) = song.artwork_path.as_deref() {
                        artwork::delete_if_unreferenced(music, artwork_dir, art).await;
                    }
                }
                Err(e) => {
                    error!(
                        "[DuplicateCheck] Failed to delete DB row for {}: {}",
                        dup.path.display(),
                        e
                    );
                    db_deleted = false;
                }
            }
        }
        if !db_deleted {
            continue;
        }
        match tokio::fs::remove_file(&dup.path).await {
            Ok(()) => {
                summary.files_deleted += 1;
                info!(
                    "[DuplicateCheck] Deleted duplicate file{}: {}",
                    if song.is_some() {
                        " and preserved playlists"
                    } else {
                        " (no DB entry found)"
                    },
                    dup.path.display()
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!(
                    "[DuplicateCheck] Duplicate file already missing: {}",
                    dup.path.display()
                );
            }
            Err(e) => error!(
                "[DuplicateCheck] Failed to delete physical file {}: {}",
                dup.path.display(),
                e
            ),
        }
    }

    summary.orphans_removed = delete_orphan_song_rows(music, library_root, artwork_dir).await;
    info!(
        "[DuplicateCheck] Duplicate file deletion completed. {} duplicate files deleted; {} orphan row(s) removed.",
        summary.files_deleted, summary.orphans_removed
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_keys_normalize_case_and_whitespace() {
        assert_eq!(normalize_duplicate_key("  The   Song "), "the song");
        assert_eq!(normalize_duplicate_key(""), "");
    }
}
