//! Keyframe-aligned seek resolution (port of `Services/KeyframeIndexService.java`).
//!
//! ffmpeg cannot cut mid-GOP when the video is stream-copied. A copy seek to
//! `N` starts at the previous keyframe `K`; the stream path normalises the
//! negative timestamps to zero, so element time 0 is content `K`. Asking the
//! demuxer where a seek actually lands (one packet at `N`) returns exactly that
//! keyframe. Both the stream path and the subtitle/HLS paths call this service so
//! they agree on the same position. Results are cached per source file version and
//! seek point (hard cap 4096 entries).
//!
//! Integration (main wiring):
//! ```ignore
//! // AppState
//! pub keyframe_index: Arc<crate::keyframe_index::KeyframeIndexService>,
//! // main
//! keyframe_index: Arc::new(jmedia_server::keyframe_index::KeyframeIndexService::new()),
//! // video_stream_api / hls / subtitle_api
//! let start = state.keyframe_index.snap_to_keyframe(&file_path, requested_start).await;
//! ```

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use tokio::process::Command;
use tracing::{debug, info, warn};

/// Look this far before the target for the preceding keyframe (Java constant;
/// the probe itself asks the demuxer directly).
pub const LOOKBACK_SECONDS: f64 = 15.0;
/// Never snap back further than this — a huge jump looks worse than the offset.
pub const MAX_SNAP_SECONDS: f64 = 10.0;
const PROBE_TIMEOUT_SECONDS: u64 = 20;
const MAX_CACHE_ENTRIES: usize = 4096;

/// Environment override for the ffprobe binary used by keyframe probing.
pub const ENV_KEYFRAME_FFPROBE: &str = "JMEDIA_KEYFRAME_FFPROBE";

pub struct KeyframeIndexService {
    cache: Mutex<HashMap<String, f64>>,
}

impl Default for KeyframeIndexService {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyframeIndexService {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, f64>> {
        match self.cache.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("KeyframeIndexService: cache mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    /// Cache key for `(source, atSeconds)`: absolute path + mtime millis + `%.3f` position.
    pub fn cache_key(absolute_path: &str, modified_millis: i64, at_seconds: f64) -> String {
        format!("{absolute_path}|{modified_millis}|{at_seconds:.3}")
    }

    /// Clears the keyframe cache (diagnostics / tests).
    pub fn clear_cache(&self) {
        self.lock_cache().clear();
    }

    /// Number of cached keyframe entries.
    pub fn cached_entry_count(&self) -> usize {
        self.lock_cache().len()
    }

    /// Returns the keyframe time a copy seek to `at_seconds` would start at.
    ///
    /// Equal to `at_seconds` when it is non-positive/<= 0.5s, already a keyframe,
    /// when no keyframe is close enough (> 10s behind or > 0.5s ahead), or when
    /// probing fails. Never panics; probe failures keep the requested position.
    pub async fn snap_to_keyframe(&self, source: &Path, at_seconds: f64) -> f64 {
        if at_seconds <= 0.5 {
            return at_seconds;
        }
        let mut key: Option<String> = None;
        match tokio::fs::metadata(source).await {
            Ok(meta) => {
                let modified_millis = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let abs = absolute_path_string(source);
                let k = Self::cache_key(&abs, modified_millis, at_seconds);
                {
                    let cache = self.lock_cache();
                    if let Some(hit) = cache.get(&k) {
                        return *hit;
                    }
                }
                key = Some(k);
            }
            Err(e) => {
                debug!(
                    "Cannot stat {} for keyframe lookup: {}",
                    source.display(),
                    e
                );
            }
        }

        let snapped = self.probe(source, at_seconds).await;
        if let Some(key) = key {
            let mut cache = self.lock_cache();
            if cache.len() + 1 > MAX_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(key, snapped);
        }
        snapped
    }

    async fn probe(&self, source: &Path, at_seconds: f64) -> f64 {
        let interval = format!("{at_seconds:.3}%+#1");
        let ffprobe = resolve_keyframe_ffprobe().await;
        let abs_path = absolute_path_string(source);
        let mut cmd = Command::new(ffprobe.as_str());
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-read_intervals",
            interval.as_str(),
            "-show_entries",
            "packet=pts_time,flags",
            "-of",
            "csv=p=0",
            abs_path.as_str(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        let output =
            match tokio::time::timeout(Duration::from_secs(PROBE_TIMEOUT_SECONDS), cmd.output())
                .await
            {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => {
                    warn!(
                        "Keyframe probe failed for {} at {}s: {}",
                        file_name_string(source),
                        at_seconds,
                        e
                    );
                    return at_seconds;
                }
                Err(_) => {
                    warn!(
                        "Keyframe probe for {} at {}s timed out",
                        file_name_string(source),
                        at_seconds
                    );
                    return at_seconds;
                }
            };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let keyframe = match first_keyframe_from_csv(&stdout) {
            Some(v) => v,
            None => {
                debug!(
                    "No keyframe reported for a seek to {}s in {}; keeping the requested position",
                    at_seconds,
                    file_name_string(source)
                );
                return at_seconds;
            }
        };
        if keyframe > at_seconds + 0.5 {
            debug!(
                "Keyframe probe for {} returned {:.3}s, past the requested {}s; keeping the request",
                file_name_string(source),
                keyframe,
                at_seconds
            );
            return at_seconds;
        }
        if at_seconds - keyframe > MAX_SNAP_SECONDS {
            info!(
                "Previous keyframe for {} is {:.2}s before the request ({:.2}s); not snapping",
                file_name_string(source),
                at_seconds - keyframe,
                at_seconds
            );
            return at_seconds;
        }
        if at_seconds - keyframe >= 0.05 {
            info!(
                "Snapshot start for {}: requested {:.3}s -> keyframe {:.3}s",
                file_name_string(source),
                at_seconds,
                keyframe
            );
        }
        keyframe
    }
}

/// Parse ffprobe `packet=pts_time,flags` CSV output: the first line whose flags
/// contain `K` yields its parsed pts time. A K line with an unparseable time ends
/// the scan with `None` (mirrors the Java catch-then-break quirk).
pub fn first_keyframe_from_csv(output: &str) -> Option<f64> {
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        if parts.len() < 2 || !parts[1].to_uppercase().contains('K') {
            continue;
        }
        return parts[0].trim().parse::<f64>().ok();
    }
    None
}

fn file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

fn absolute_path_string(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    abs.to_string_lossy().to_string()
}

async fn resolve_keyframe_ffprobe() -> String {
    if let Ok(explicit) = std::env::var(ENV_KEYFRAME_FFPROBE) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    crate::subtitle_mux::resolve_ffprobe_executable()
        .await
        .unwrap_or_else(|| "ffprobe".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_first_keyframe_packet_line() {
        let csv = "12.000000,K__\n12.040000,__\n12.500000,__\n";
        assert_eq!(first_keyframe_from_csv(csv), Some(12.0));
        let with_header = "pts_time,flags\n117.743000,K__\n117.800000,__\n";
        assert_eq!(first_keyframe_from_csv(with_header), Some(117.743));
        assert_eq!(first_keyframe_from_csv(""), None);
        assert_eq!(first_keyframe_from_csv("1.0,__\n2.0,__\n"), None);
    }

    #[test]
    fn unparseable_keyframe_time_ends_scan_like_java() {
        let csv = "oops,K__\n12.000000,K__\n";
        assert_eq!(first_keyframe_from_csv(csv), None);
    }

    #[test]
    fn cache_key_uses_absolute_path_mtime_and_three_decimals() {
        let key = KeyframeIndexService::cache_key("/videos/movie.mkv", 1_700_000_000_123, 120.0);
        assert_eq!(key, "/videos/movie.mkv|1700000000123|120.000");
        let key2 = KeyframeIndexService::cache_key("/videos/movie.mkv", 1, 5.6789);
        assert_eq!(key2, "/videos/movie.mkv|1|5.679");
    }

    #[tokio::test]
    async fn non_positive_small_positions_are_returned_unchanged() {
        let svc = KeyframeIndexService::new();
        let fake = Path::new("definitely-not-a-real-file.mkv");
        assert_eq!(svc.snap_to_keyframe(fake, 0.0).await, 0.0);
        assert_eq!(svc.snap_to_keyframe(fake, 0.5).await, 0.5);
        assert_eq!(svc.snap_to_keyframe(fake, -3.0).await, -3.0);
    }
}
