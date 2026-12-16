//! iOS FLAC -> AAC/M4A cached transcode (port of `Services/MusicTranscodeService.java`).
//!
//! iOS plays FLAC in a bare audio element, but routing it through Web Audio
//! (required for the crossfade/volume path) is unreliable. FLAC is therefore
//! transcoded once to AAC/M4A and cached; all other clients keep the lossless
//! original. The cache is bounded (2 GiB) and evicted oldest-first.
//!
//! Test seams:
//! - `JMEDIA_MUSIC_TRANSCODE_DIR`: overrides the cache directory.
//! - `JMEDIA_HOME`: used as `<home>/music-transcode` when the cache dir override
//!   is unset (default mirrors Java's `~/.jmedia/music-transcode`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

const AAC_BITRATE_KBPS: u32 = 256;
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(180);
const ENV_TRANSCODE_DIR: &str = "JMEDIA_MUSIC_TRANSCODE_DIR";
const ENV_HOME: &str = "JMEDIA_HOME";

// ---------------------------------------------------------------- pure helpers

/// `MusicTranscodeService.isIOSClient`: case-sensitive substring checks.
pub fn is_ios_client(user_agent: Option<&str>) -> bool {
    let Some(ua) = user_agent else {
        return false;
    };
    ua.contains("iPhone")
        || ua.contains("iPad")
        || ua.contains("iPod")
        // iPadOS 13+ reports a desktop macOS UA plus Mobile/…
        || (ua.contains("Macintosh") && ua.contains("Mobile/"))
}

/// `MusicTranscodeService.isFlac(File)`.
pub fn is_flac_file(source: &Path) -> bool {
    source
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase().ends_with(".flac"))
        .unwrap_or(false)
}

/// Cache key `song-<id>-<length>-<lastModifiedMs>-aac<bitrate>`.
pub fn transcode_cache_key(song_id: i64, source_len: u64, source_modified_ms: u64) -> String {
    format!("song-{song_id}-{source_len}-{source_modified_ms}-aac{AAC_BITRATE_KBPS}")
}

/// Final cached file name for a key.
pub fn transcode_output_name(key: &str) -> String {
    format!("{key}.m4a")
}

/// In-progress temp file name for a key (keeps a real `.m4a` extension).
pub fn transcode_temp_name(key: &str) -> String {
    format!("{key}.tmp.m4a")
}

/// Java truncates the ffmpeg process log to its first 500 chars for the warning.
pub fn truncate_process_log(process_log: &str, max_chars: usize) -> String {
    if process_log.chars().count() > max_chars {
        process_log.chars().take(max_chars).collect()
    } else {
        process_log.to_string()
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        Ok(_) => None,
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => {
            debug!("Environment variable {} could not be read: {}", name, e);
            None
        }
    }
}

fn user_home_dir() -> PathBuf {
    env_nonempty("USERPROFILE")
        .or_else(|| env_nonempty("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Default cache directory: `JMEDIA_MUSIC_TRANSCODE_DIR` override, else
/// `<JMEDIA_HOME>/music-transcode` (or `~/.jmedia/music-transcode` like Java).
pub fn default_cache_dir() -> PathBuf {
    if let Some(custom) = env_nonempty(ENV_TRANSCODE_DIR) {
        return PathBuf::from(custom.trim());
    }
    let home = env_nonempty(ENV_HOME)
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home_dir().join(".jmedia"));
    home.join("music-transcode")
}

async fn is_usable(path: &Path) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.is_file() && meta.len() > 0,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!(
                "Could not inspect transcode cache file {}: {}",
                path.display(),
                e
            );
            false
        }
    }
}

async fn cleanup_temp(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "Could not delete temp FLAC transcode file {}: {}",
            path.display(),
            e
        );
    }
}

// ---------------------------------------------------------------- service

pub struct MusicTranscodeService {
    cache_dir: PathBuf,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl MusicTranscodeService {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Returns an iOS-playable file (cached AAC/M4A) or the original source when
    /// transcoding is unavailable/fails, so a failure never blocks playback.
    pub async fn ensure_ios_playable(
        &self,
        song_id: i64,
        source: &Path,
        ffmpeg: Option<&str>,
    ) -> PathBuf {
        let original = source.to_path_buf();
        if !is_flac_file(source) {
            return original;
        }
        let Some(ffmpeg) = ffmpeg.map(str::trim).filter(|f| !f.is_empty()) else {
            warn!(
                "FLAC transcode skipped for song {}: ffmpeg not available",
                song_id
            );
            return original;
        };
        let meta = match tokio::fs::metadata(source).await {
            Ok(meta) => meta,
            Err(e) => {
                warn!("FLAC transcode error for song {}: {}", song_id, e);
                return original;
            }
        };
        let source_len = meta.len();
        let modified_ms = match meta.modified() {
            Ok(time) => match time.duration_since(UNIX_EPOCH) {
                Ok(delta) => delta.as_millis() as u64,
                Err(e) => {
                    debug!("Could not read FLAC mtime for song {}: {}", song_id, e);
                    0
                }
            },
            Err(e) => {
                debug!("Could not read FLAC mtime for song {}: {}", song_id, e);
                0
            }
        };
        if let Err(e) = tokio::fs::create_dir_all(&self.cache_dir).await {
            warn!("FLAC transcode error for song {}: {}", song_id, e);
            return original;
        }
        let key = transcode_cache_key(song_id, source_len, modified_ms);
        let output = self.cache_dir.join(transcode_output_name(&key));
        if is_usable(&output).await {
            return output;
        }

        let lock = {
            let mut locks = self.locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        if is_usable(&output).await {
            return output;
        }
        let temp = self.cache_dir.join(transcode_temp_name(&key));
        if let Err(e) = tokio::fs::remove_file(&temp).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("FLAC transcode error for song {}: {}", song_id, e);
            return original;
        }
        let started = Instant::now();

        let mut cmd = Command::new(ffmpeg);
        cmd.arg("-y")
            .arg("-v")
            .arg("error")
            .arg("-i")
            .arg(source)
            .arg("-map")
            .arg("0:a:0")
            .arg("-vn")
            .arg("-ac")
            .arg("2")
            .arg("-ar")
            .arg("44100")
            .arg("-c:a")
            .arg("aac")
            .arg("-b:a")
            .arg(format!("{AAC_BITRATE_KBPS}k"))
            .arg("-movflags")
            .arg("+faststart")
            .arg("-f")
            .arg("mp4")
            .arg(&temp);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let process_output = match tokio::time::timeout(TRANSCODE_TIMEOUT, cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                warn!("FLAC transcode error for song {}: {}", song_id, e);
                cleanup_temp(&temp).await;
                return original;
            }
            Err(_) => {
                warn!(
                    "FLAC transcode timed out for song {} after {}s",
                    song_id,
                    TRANSCODE_TIMEOUT.as_secs()
                );
                cleanup_temp(&temp).await;
                return original;
            }
        };
        let exit_code = process_output.status.code();
        if !process_output.status.success() || !is_usable(&temp).await {
            let mut combined = process_output.stdout;
            combined.extend_from_slice(&process_output.stderr);
            let process_log = String::from_utf8_lossy(&combined);
            let truncated = truncate_process_log(&process_log, 500);
            warn!(
                "FLAC transcode failed for song {} (exit {}): {}",
                song_id,
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                truncated
            );
            cleanup_temp(&temp).await;
            return original;
        }
        if let Err(e) = tokio::fs::rename(&temp, &output).await {
            warn!("FLAC transcode error for song {}: {}", song_id, e);
            cleanup_temp(&temp).await;
            return original;
        }
        let file_name = output
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        info!(
            "FLAC transcode ready for song {} in {} ms -> {}",
            song_id,
            started.elapsed().as_millis(),
            file_name
        );
        self.cleanup_cache().await;
        output
    }

    /// Keep the cache bounded; oldest files are removed first.
    async fn cleanup_cache(&self) {
        let mut rd = match tokio::fs::read_dir(&self.cache_dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Could not clean FLAC transcode cache: {}", e);
                return;
            }
        };
        let mut files: Vec<(PathBuf, u64, u64)> = Vec::new();
        loop {
            let entry = match rd.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    warn!("Could not clean FLAC transcode cache: {}", e);
                    break;
                }
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".m4a") {
                continue;
            }
            let path = entry.path();
            let (size, modified_ms) = match tokio::fs::metadata(&path).await {
                Ok(meta) => {
                    let size = meta.len();
                    let modified = match meta.modified() {
                        Ok(time) => time
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0),
                        Err(e) => {
                            warn!(
                                "Could not read transcode cache mtime for {}: {}",
                                path.display(),
                                e
                            );
                            0
                        }
                    };
                    (size, modified)
                }
                Err(e) => {
                    warn!(
                        "Could not read transcode cache size for {}: {}",
                        path.display(),
                        e
                    );
                    (0, 0)
                }
            };
            files.push((path, size, modified_ms));
        }
        let total: u64 = files.iter().map(|(_, size, _)| *size).sum();
        if total <= MAX_CACHE_BYTES {
            return;
        }
        files.sort_by_key(|(_, _, modified_ms)| *modified_ms);
        let mut remaining = total;
        for (path, file_size, _) in files {
            if remaining <= MAX_CACHE_BYTES {
                break;
            }
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    remaining = remaining.saturating_sub(file_size);
                    info!(
                        "Evicted FLAC transcode cache file {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    );
                }
                Err(e) => {
                    warn!(
                        "Could not evict transcode cache file {}: {}",
                        path.display(),
                        e
                    );
                }
            }
        }
    }
}

impl Default for MusicTranscodeService {
    fn default() -> Self {
        Self::new(default_cache_dir())
    }
}

/// Process-wide singleton (Java `@ApplicationScoped`).
pub fn global() -> &'static MusicTranscodeService {
    static SERVICE: OnceLock<MusicTranscodeService> = OnceLock::new();
    SERVICE.get_or_init(|| MusicTranscodeService::new(default_cache_dir()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ios_user_agent_detection_matches_java() {
        assert!(is_ios_client(Some(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0) AppleWebKit/605.1.15"
        )));
        assert!(is_ios_client(Some("Mozilla/5.0 (iPad; CPU OS 17_0)")));
        assert!(is_ios_client(Some("iPod touch")));
        // iPadOS 13+ desktop-mode UA.
        assert!(is_ios_client(Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Mobile/15E148"
        )));
        // Desktop Safari (no Mobile/) keeps the lossless original.
        assert!(!is_ios_client(Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Version/17.0 Safari/605.1.15"
        )));
        assert!(!is_ios_client(Some("Mozilla/5.0 (Linux; Android 14)")));
        // Java contains() is case-sensitive.
        assert!(!is_ios_client(Some("iphone")));
        assert!(!is_ios_client(Some("")));
        assert!(!is_ios_client(None));
    }

    #[test]
    fn cache_key_and_filenames_match_java() {
        let key = transcode_cache_key(42, 123_456_789, 1_700_000_000_000);
        assert_eq!(key, "song-42-123456789-1700000000000-aac256");
        assert_eq!(
            transcode_output_name(&key),
            "song-42-123456789-1700000000000-aac256.m4a"
        );
        assert_eq!(
            transcode_temp_name(&key),
            "song-42-123456789-1700000000000-aac256.tmp.m4a"
        );
        assert_eq!(transcode_cache_key(7, 0, 0), "song-7-0-0-aac256");
    }

    #[test]
    fn flac_detection_uses_lowercase_extension() {
        assert!(is_flac_file(Path::new("/music/Track.flac")));
        assert!(is_flac_file(Path::new("Track.FLAC")));
        assert!(!is_flac_file(Path::new("/music/Track.mp3")));
        assert!(!is_flac_file(Path::new("/music/flac")));
    }

    #[test]
    fn process_log_is_truncated_to_500_chars() {
        let long = "x".repeat(600);
        let truncated = truncate_process_log(&long, 500);
        assert_eq!(truncated.chars().count(), 500);
        assert_eq!(truncate_process_log("short", 500), "short");
    }
}
