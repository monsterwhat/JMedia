//! Startup hook port of `Services/VideoImportService.resumeInterruptedScan()`.
//!
//! A scan killed with the process leaves its `ScanState` row in `running` and
//! nothing restarts it. At startup we detect that stale row, wait 15 s (test
//! seam `JMEDIA_SCAN_RESUME_DELAY_SECS`), validate the configured video library
//! path, then run the scan in the background. `scanner::scan_library` closes the
//! stale row as `interrupted` ("App restarted mid-scan") and skips the paths it
//! already recorded.

use std::path::PathBuf;
use std::time::Duration;

use jmedia_db::{scan_state_repo, settings_repo};
use jmedia_video::scanner;
use tracing::{debug, error, info, warn};

use crate::AppState;

const DEFAULT_RESUME_DELAY_SECS: u64 = 15;
const RESUME_DELAY_ENV: &str = "JMEDIA_SCAN_RESUME_DELAY_SECS";

fn parse_resume_delay(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

fn resume_delay_secs() -> u64 {
    match std::env::var(RESUME_DELAY_ENV) {
        Ok(raw) => match parse_resume_delay(&raw) {
            Some(v) => v,
            None => {
                warn!(
                    "Ignoring invalid {} value '{}'; using {}s",
                    RESUME_DELAY_ENV, raw, DEFAULT_RESUME_DELAY_SECS
                );
                DEFAULT_RESUME_DELAY_SECS
            }
        },
        Err(std::env::VarError::NotPresent) => DEFAULT_RESUME_DELAY_SECS,
        Err(e) => {
            warn!(
                "Ignoring unreadable {} value ({}); using {}s",
                RESUME_DELAY_ENV, e, DEFAULT_RESUME_DELAY_SECS
            );
            DEFAULT_RESUME_DELAY_SECS
        }
    }
}

/// Call once from `main` after `AppState` is built. Registers the scanner's
/// live `videoScanThreads` gate, logs the stale row (if any) and spawns the
/// delayed background resume without blocking server startup.
pub async fn resume_interrupted_scan(state: AppState) {
    crate::video_scan_executor::register_scan_gate(&state);

    let stale = match scan_state_repo::find_running_scan_state(&state.video_db).await {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            error!(
                "Failed to check for interrupted video scan at startup: {}",
                e
            );
            return;
        }
    };

    info!(
        "Video scan never finished (started {}, {} of {} files) - resuming it in the background",
        stale.start_time.as_deref().unwrap_or("null"),
        stale.processed_files,
        stale.total_files
    );

    let delay_secs = resume_delay_secs();
    tokio::spawn(async move {
        // Let startup and the enrichment workers settle before walking the library.
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;

        let settings = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                error!("Resumed video scan failed: {}", e);
                return;
            }
        };

        let library_path = settings.video_library_path.filter(|p| !p.trim().is_empty());
        let Some(library_path) = library_path else {
            warn!("Not resuming the interrupted video scan: no video library path is configured");
            return;
        };

        let root = PathBuf::from(library_path);
        let is_dir = match tokio::fs::metadata(&root).await {
            Ok(meta) => meta.is_dir(),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    debug!(
                        "Resumed video scan: could not inspect video library path {}: {}",
                        root.display(),
                        e
                    );
                }
                false
            }
        };
        if !is_dir {
            warn!(
                "Not resuming the interrupted video scan: {} is not a directory",
                root.display()
            );
            return;
        }

        // Java calls self.scan(root, false) directly (no enrichment/thumbnail
        // post-hooks); disabled scans log "Scan aborted." inside the scanner.
        debug!("Resumed video scan starting for {}", root.display());
        let summary = scanner::scan_library(&state.video_db, &root, &state.video_scan, false).await;
        debug!(
            "Resumed video scan summary: created={} updated={} skipped={} failed={}",
            summary.created, summary.updated, summary.skipped, summary.failed
        );
        info!("Resumed video scan finished");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_delay_parse_and_default() {
        assert_eq!(DEFAULT_RESUME_DELAY_SECS, 15);
        assert_eq!(parse_resume_delay("0"), Some(0));
        assert_eq!(parse_resume_delay(" 2 "), Some(2));
        assert_eq!(parse_resume_delay("15"), Some(15));
        assert_eq!(parse_resume_delay("-1"), None);
        assert_eq!(parse_resume_delay("abc"), None);
        assert_eq!(parse_resume_delay(""), None);
        assert_eq!(RESUME_DELAY_ENV, "JMEDIA_SCAN_RESUME_DELAY_SECS");
    }
}
