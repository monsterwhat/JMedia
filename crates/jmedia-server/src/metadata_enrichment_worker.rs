//! Periodic video metadata enrichment worker (port of
//! `Services/MetadataEnrichmentWorker.java`).
//!
//! Runs on a configurable schedule (`metadata.enrichment.interval`, default
//! `60s`) and processes a bounded batch per tick:
//!   1. active videos missing external IDs (plus movies without ratings) ->
//!      full metadata enrichment,
//!   2. active episodes missing intro/outro/recap timestamps -> IntroDB,
//!   4. active videos with a tmdbId but missing images -> re-enrich images,
//!   3. failed enrichments whose cooldown elapsed (only when 1/2/4 found nothing),
//!   5. slow recap-only backfill for episodes that already have intro/outro
//!      (one episode per interval, each episode at most once per week so
//!      recap-less shows do not hammer IntroDB).
//!
//! The in-memory `failed_enrichments` and `last_enrich_attempt` maps throttle
//! retries so a permanently missing field does not re-query providers on every
//! tick. Pure backoff helpers are covered by unit tests at the bottom.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jmedia_db::video_repo;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::scheduled_tasks::{env_first, parse_every_duration};
use crate::video_metadata;

pub const DEFAULT_INTERVAL: &str = "60s";
pub const DEFAULT_BATCH_SIZE: i64 = 3;
pub const DEFAULT_RETRY_COOLDOWN_MINUTES: i64 = 30;
/// `lastEnrichAttempt` entries older than the cooldown are dropped once the map
/// grows beyond this size (Java hard-coded `20000`).
pub const ATTEMPT_MAP_BOUND: usize = 20_000;
/// Minimum time between two slow recap-only backfill lookups.
pub const RECAP_BACKFILL_INTERVAL_MS: i64 = 5 * 60 * 1000;
/// An episode is revisited by the recap-only backfill at most once per week.
pub const RECAP_BACKFILL_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

pub const ENV_INTERVAL: &str = "JMEDIA_METADATA_ENRICHMENT_INTERVAL";
pub const ENV_BATCH_SIZE: &str = "JMEDIA_METADATA_ENRICHMENT_BATCH_SIZE";
pub const ENV_RETRY_COOLDOWN_MINUTES: &str = "JMEDIA_METADATA_ENRICHMENT_RETRY_COOLDOWN_MINUTES";
/// Environment variable aliases checked in order (JMEDIA_* first, then the
/// Quarkus-style uppercase property names).
pub const ENV_INTERVAL_NAMES: &[&str] = &[
    "JMEDIA_METADATA_ENRICHMENT_INTERVAL",
    "METADATA_ENRICHMENT_INTERVAL",
];
pub const ENV_BATCH_SIZE_NAMES: &[&str] = &[
    "JMEDIA_METADATA_ENRICHMENT_BATCH_SIZE",
    "METADATA_ENRICHMENT_BATCH_SIZE",
];
pub const ENV_RETRY_COOLDOWN_MINUTES_NAMES: &[&str] = &[
    "JMEDIA_METADATA_ENRICHMENT_RETRY_COOLDOWN_MINUTES",
    "METADATA_ENRICHMENT_RETRY_COOLDOWN_MINUTES",
];

#[derive(Debug, Clone)]
pub struct MetadataEnrichmentConfig {
    pub batch_size: i64,
    pub retry_cooldown_minutes: i64,
    pub interval: Duration,
}

impl Default for MetadataEnrichmentConfig {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            retry_cooldown_minutes: DEFAULT_RETRY_COOLDOWN_MINUTES,
            interval: Duration::from_secs(60),
        }
    }
}

impl MetadataEnrichmentConfig {
    pub fn retry_cooldown_ms(&self) -> i64 {
        self.retry_cooldown_minutes.saturating_mul(60_000).max(0)
    }

    /// Resolve configuration from environment seams, falling back to Java's
    /// `application.properties` defaults for invalid values.
    pub fn from_env() -> Self {
        let defaults = Self::default();
        let interval = match env_first(ENV_INTERVAL_NAMES) {
            Some(raw) => match parse_every_duration(&raw) {
                Ok(d) if !d.is_zero() => d,
                Ok(_) => {
                    warn!(
                        "MetadataEnrichmentWorker: {}='{}' is zero; using default {}",
                        ENV_INTERVAL, raw, DEFAULT_INTERVAL
                    );
                    defaults.interval
                }
                Err(e) => {
                    warn!(
                        "MetadataEnrichmentWorker: invalid {}='{}' ({}); using default {}",
                        ENV_INTERVAL, raw, e, DEFAULT_INTERVAL
                    );
                    defaults.interval
                }
            },
            None => defaults.interval,
        };

        let batch_size = match env_first(ENV_BATCH_SIZE_NAMES) {
            Some(raw) => match raw.parse::<i64>() {
                Ok(n) if n > 0 => n,
                Ok(n) => {
                    warn!(
                        "MetadataEnrichmentWorker: invalid {}='{}' (must be > 0); using default {}",
                        ENV_BATCH_SIZE, n, DEFAULT_BATCH_SIZE
                    );
                    defaults.batch_size
                }
                Err(e) => {
                    warn!(
                        "MetadataEnrichmentWorker: invalid {}='{}' ({}); using default {}",
                        ENV_BATCH_SIZE, raw, e, DEFAULT_BATCH_SIZE
                    );
                    defaults.batch_size
                }
            },
            None => defaults.batch_size,
        };

        let retry_cooldown_minutes = match env_first(ENV_RETRY_COOLDOWN_MINUTES_NAMES) {
            Some(raw) => match raw.parse::<i64>() {
                Ok(n) if n >= 0 => n,
                Ok(n) => {
                    warn!(
                        "MetadataEnrichmentWorker: invalid {}='{}' (must be >= 0); using default {}",
                        ENV_RETRY_COOLDOWN_MINUTES, n, DEFAULT_RETRY_COOLDOWN_MINUTES
                    );
                    defaults.retry_cooldown_minutes
                }
                Err(e) => {
                    warn!(
                        "MetadataEnrichmentWorker: invalid {}='{}' ({}); using default {}",
                        ENV_RETRY_COOLDOWN_MINUTES, raw, e, DEFAULT_RETRY_COOLDOWN_MINUTES
                    );
                    defaults.retry_cooldown_minutes
                }
            },
            None => defaults.retry_cooldown_minutes,
        };

        Self {
            batch_size,
            retry_cooldown_minutes,
            interval,
        }
    }
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => {
            warn!(
                "MetadataEnrichmentWorker: system clock before UNIX epoch: {}",
                e
            );
            0
        }
    }
}

fn display_opt_str(value: Option<&str>) -> &str {
    value.unwrap_or("null")
}

fn display_opt_i64(value: Option<i64>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "null".to_string(),
    }
}

/// True when a previous failure happened less than `cooldown_ms` ago (Java
/// strict `< retryCooldownMs` check in phase 1).
pub fn is_recent_failure(now_ms: i64, failed_at_ms: i64, cooldown_ms: i64) -> bool {
    now_ms.saturating_sub(failed_at_ms) < cooldown_ms
}

/// True when a previous attempt happened less than `cooldown_ms` ago (shared by
/// phases 1 and 4 to throttle all attempts, not just failures).
pub fn is_recent_attempt(now_ms: i64, last_attempt_ms: i64, cooldown_ms: i64) -> bool {
    now_ms.saturating_sub(last_attempt_ms) < cooldown_ms
}

/// True when a failed enrichment's cooldown has elapsed (`>= retryCooldownMs`,
/// phase 3 retry selection).
pub fn is_retry_due(now_ms: i64, failed_at_ms: i64, cooldown_ms: i64) -> bool {
    now_ms.saturating_sub(failed_at_ms) >= cooldown_ms
}

/// Java phase 3: failures whose cooldown elapsed, capped at `batch_size`.
/// Sorted by video id so batching is deterministic.
pub fn select_retry_ids(
    failed: &HashMap<i64, i64>,
    now_ms: i64,
    cooldown_ms: i64,
    batch_size: usize,
) -> Vec<i64> {
    let mut ids: Vec<i64> = failed
        .iter()
        .filter(|(_, failed_at)| is_retry_due(now_ms, **failed_at, cooldown_ms))
        .map(|(video_id, _)| *video_id)
        .collect();
    ids.sort_unstable();
    ids.truncate(batch_size);
    ids
}

/// True when the recap-only backfill is allowed to run again.
pub fn recap_backfill_due(now_ms: i64, last_run_ms: i64, interval_ms: i64) -> bool {
    last_run_ms <= 0 || now_ms.saturating_sub(last_run_ms) >= interval_ms
}

/// First recap-backfill candidate not attempted within `ttl_ms`.
pub fn select_recap_backfill_candidate(
    candidates: &[video_repo::VideoRow],
    attempted: &HashMap<i64, i64>,
    now_ms: i64,
    ttl_ms: i64,
) -> Option<video_repo::VideoRow> {
    candidates
        .iter()
        .find(|video| {
            !attempted
                .get(&video.id)
                .is_some_and(|attempted_at| is_recent_attempt(now_ms, *attempted_at, ttl_ms))
        })
        .cloned()
}

/// Bound `lastEnrichAttempt`: once it exceeds `max_entries`, drop entries older
/// than the cooldown cutoff (Java: `value < now - retryCooldownMs`).
pub fn prune_last_attempts(
    map: &mut HashMap<i64, i64>,
    now_ms: i64,
    cooldown_ms: i64,
    max_entries: usize,
) -> usize {
    if map.len() <= max_entries {
        return 0;
    }
    let cutoff = now_ms.saturating_sub(cooldown_ms);
    let before = map.len();
    map.retain(|_, attempted_at| *attempted_at >= cutoff);
    before - map.len()
}

/// RAII guard mirroring Java's `Semaphore guard` (released in `finally`).
struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct MetadataEnrichmentWorker {
    config: MetadataEnrichmentConfig,
    retry_cooldown_ms: i64,
    running: AtomicBool,
    /// videoId -> last failure timestamp (epoch millis).
    failed_enrichments: Mutex<HashMap<i64, i64>>,
    /// videoId -> last actual attempt timestamp (epoch millis).
    last_enrich_attempt: Mutex<HashMap<i64, i64>>,
    /// videoId -> last recap-only backfill attempt timestamp (epoch millis).
    recap_backfill_attempts: Mutex<HashMap<i64, i64>>,
    /// Epoch millis of the last recap-only backfill lookup.
    last_recap_backfill_ms: Mutex<i64>,
}

impl Default for MetadataEnrichmentWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataEnrichmentWorker {
    /// `MetadataEnrichmentWorker.@PostConstruct`: resolve config from env,
    /// compute cooldown millis and log the initialization line.
    pub fn new() -> Self {
        let worker = Self::with_config(MetadataEnrichmentConfig::from_env());
        info!(
            "MetadataEnrichmentWorker initialized: batchSize={}, retryCooldown={}min ({}ms)",
            worker.config.batch_size,
            worker.config.retry_cooldown_minutes,
            worker.retry_cooldown_ms
        );
        worker
    }

    pub fn with_config(config: MetadataEnrichmentConfig) -> Self {
        let retry_cooldown_ms = config.retry_cooldown_ms();
        Self {
            config,
            retry_cooldown_ms,
            running: AtomicBool::new(false),
            failed_enrichments: Mutex::new(HashMap::new()),
            last_enrich_attempt: Mutex::new(HashMap::new()),
            recap_backfill_attempts: Mutex::new(HashMap::new()),
            last_recap_backfill_ms: Mutex::new(0),
        }
    }

    pub fn config(&self) -> &MetadataEnrichmentConfig {
        &self.config
    }

    /// Monitoring hook (`getPendingFailureCount`).
    pub fn pending_failure_count(&self) -> usize {
        self.failed_enrichments
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: failed map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .len()
    }

    /// Monitoring hook (`isRunning`): true while a tick is executing.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn last_attempt_count(&self) -> usize {
        self.last_enrich_attempt
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: attempt map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .len()
    }

    fn remove_failure(&self, video_id: i64) {
        self.failed_enrichments
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: failed map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .remove(&video_id);
    }

    fn record_failure(&self, video_id: i64, at_ms: i64) {
        self.failed_enrichments
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: failed map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .insert(video_id, at_ms);
    }

    fn failure_recent(&self, video_id: i64, now_ms: i64, cooldown_ms: i64) -> bool {
        self.failed_enrichments
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: failed map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .get(&video_id)
            .is_some_and(|failed_at| is_recent_failure(now_ms, *failed_at, cooldown_ms))
    }

    fn attempt_recent(&self, video_id: i64, now_ms: i64, cooldown_ms: i64) -> bool {
        self.last_enrich_attempt
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: attempt map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .get(&video_id)
            .is_some_and(|last| is_recent_attempt(now_ms, *last, cooldown_ms))
    }

    fn record_attempt(&self, video_id: i64, at_ms: i64) {
        self.last_enrich_attempt
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: attempt map mutex poisoned; recovering");
                poisoned.into_inner()
            })
            .insert(video_id, at_ms);
    }

    fn bound_attempt_map(&self, now_ms: i64) {
        let mut map = self.last_enrich_attempt.lock().unwrap_or_else(|poisoned| {
            warn!("MetadataEnrichmentWorker: attempt map mutex poisoned; recovering");
            poisoned.into_inner()
        });
        let pruned =
            prune_last_attempts(&mut map, now_ms, self.retry_cooldown_ms, ATTEMPT_MAP_BOUND);
        if pruned > 0 {
            debug!(
                "MetadataEnrichmentWorker: pruned {} stale attempt entries",
                pruned
            );
        }
    }

    /// One scheduled tick (`processEnrichment`). Safe to call concurrently:
    /// overlapping ticks log and return immediately.
    pub async fn run_tick(&self, state: &AppState) {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            debug!("MetadataEnrichmentWorker: previous tick still running, skipping");
            return;
        }
        let _guard = RunningGuard(&self.running);
        if let Err(e) = self.tick_inner(state).await {
            error!(
                "MetadataEnrichmentWorker: unexpected error in processing tick: {}",
                e
            );
        }
    }

    async fn tick_inner(&self, state: &AppState) -> Result<(), String> {
        let mut total = 0usize;

        // Phase 1: Videos missing external IDs -> full metadata enrichment.
        let phase1 = match self.process_missing_external_ids(state).await {
            Ok(count) => count,
            Err(e) => {
                error!("Error querying for videos missing external IDs: {}", e);
                0
            }
        };
        total += phase1;

        // Phase 2: Episodes missing intro/outro/recap timestamps.
        let phase2 = match self.process_missing_intro_outro(state).await {
            Ok(count) => count,
            Err(e) => {
                error!("Error querying for episodes missing intro/outro: {}", e);
                0
            }
        };
        total += phase2;

        // Phase 4: Videos with IDs but missing image fields.
        let phase4 = match self.process_missing_images(state).await {
            Ok(count) => count,
            Err(e) => {
                error!("Error querying for videos missing images: {}", e);
                0
            }
        };
        total += phase4;

        // Phase 3: Retry failed enrichments, only when nothing else needs scanning.
        let phase3 = if total == 0 {
            self.process_failed_retries(state).await
        } else {
            0
        };
        total += phase3;

        // Phase 5: Slow recap-only backfill. Internally throttled to one
        // episode per RECAP_BACKFILL_INTERVAL_MS, so it runs alongside the
        // high-priority phases without competing with them.
        let phase5 = match self.process_missing_recap(state).await {
            Ok(count) => count,
            Err(e) => {
                error!("Error querying for episodes missing recap: {}", e);
                0
            }
        };
        total += phase5;

        if total > 0 {
            debug!(
                "MetadataEnrichmentWorker tick complete: {} enriched ({} IDs, {} intro/outro, {} retries, {} images, {} recap, {} pending failures)",
                total,
                phase1,
                phase2,
                phase3,
                phase4,
                phase5,
                self.pending_failure_count()
            );
        }

        // Bound the attempt map: drop entries older than the cooldown, since an
        // older entry can never suppress an attempt anyway.
        self.bound_attempt_map(now_ms());
        Ok(())
    }

    async fn process_missing_external_ids(&self, state: &AppState) -> Result<usize, String> {
        let candidates =
            video_repo::list_videos_missing_external_ids(&state.video_db, self.config.batch_size)
                .await
                .map_err(|e| e.to_string())?;
        let cooldown_ms = self.retry_cooldown_ms;
        let mut count = 0usize;
        for video in candidates {
            let video_id = video.id;
            let title = display_opt_str(video.title.as_deref());
            let failed_check_now = now_ms();
            if self.failure_recent(video_id, failed_check_now, cooldown_ms) {
                continue;
            }
            let attempt_now = now_ms();
            if self.attempt_recent(video_id, attempt_now, cooldown_ms) {
                continue;
            }
            self.record_attempt(video_id, attempt_now);
            match video_metadata::fetch_and_enrich_metadata_result(state, video_id).await {
                Ok(()) => {
                    self.remove_failure(video_id);
                    count += 1;
                }
                Err(e) => {
                    warn!(
                        "Failed to enrich IDs for '{}' (id={}): {}",
                        title, video_id, e
                    );
                    self.record_failure(video_id, now_ms());
                }
            }
        }
        Ok(count)
    }

    async fn process_missing_intro_outro(&self, state: &AppState) -> Result<usize, String> {
        let batch_size = self.config.batch_size.max(0) as usize;
        if batch_size == 0 {
            return Ok(0);
        }
        // Skip over recently-attempted/no-data rows without starving later episodes.
        let fetch_limit = (batch_size.saturating_mul(50)).max(150) as i64;
        let mut candidates =
            video_repo::list_episodes_missing_intro_outro(&state.video_db, fetch_limit)
                .await
                .map_err(|e| e.to_string())?;
        let mut count = 0usize;
        let mut attempted = 0usize;
        for video in &mut candidates {
            if attempted >= batch_size {
                break;
            }
            if video_metadata::is_intro_data_no_data_cached(Some(video.id)) {
                continue;
            }
            attempted += 1;
            info!(
                "Fetching intro/outro for '{}' S{}E{} (id={})",
                display_opt_str(video.series_title.as_deref()),
                display_opt_i64(video.season_number),
                display_opt_i64(video.episode_number),
                video.id
            );
            match video_metadata::enrich_video_with_intro_data(state, video).await {
                Ok(()) => count += 1,
                Err(e) => {
                    warn!(
                        "Failed to fetch intro/outro for episode '{}' (id={}): {}",
                        display_opt_str(video.title.as_deref()),
                        video.id,
                        e
                    );
                }
            }
        }
        Ok(count)
    }

    /// Slow, low-priority recap-only backfill for episodes that already have
    /// intro/outro markers. Runs one lookup per interval and revisits each
    /// episode at most once per `RECAP_BACKFILL_TTL_MS`, so shows without
    /// recaps do not cause repeated IntroDB traffic.
    async fn process_missing_recap(&self, state: &AppState) -> Result<usize, String> {
        let now = now_ms();
        {
            let mut last = self
                .last_recap_backfill_ms
                .lock()
                .unwrap_or_else(|poisoned| {
                    warn!(
                        "MetadataEnrichmentWorker: recap backfill clock mutex poisoned; recovering"
                    );
                    poisoned.into_inner()
                });
            if !recap_backfill_due(now, *last, RECAP_BACKFILL_INTERVAL_MS) {
                return Ok(0);
            }
            *last = now;
        }
        let candidates = video_repo::list_episodes_missing_recap(&state.video_db, 500)
            .await
            .map_err(|e| e.to_string())?;
        if candidates.is_empty() {
            return Ok(0);
        }
        let video = {
            let mut attempted = self
                .recap_backfill_attempts
                .lock()
                .unwrap_or_else(|poisoned| {
                    warn!("MetadataEnrichmentWorker: recap attempt map mutex poisoned; recovering");
                    poisoned.into_inner()
                });
            if attempted.len() > ATTEMPT_MAP_BOUND {
                let pruned = prune_last_attempts(
                    &mut attempted,
                    now,
                    RECAP_BACKFILL_TTL_MS,
                    ATTEMPT_MAP_BOUND,
                );
                if pruned > 0 {
                    debug!(
                        "MetadataEnrichmentWorker: pruned {} stale recap backfill entries",
                        pruned
                    );
                }
            }
            let selected = select_recap_backfill_candidate(
                &candidates,
                &attempted,
                now,
                RECAP_BACKFILL_TTL_MS,
            );
            if let Some(video) = &selected {
                attempted.insert(video.id, now);
            }
            selected
        };
        let Some(mut video) = video else {
            debug!("MetadataEnrichmentWorker: recap backfill has no unattempted episodes");
            return Ok(0);
        };
        if video_metadata::is_intro_data_no_data_cached(Some(video.id)) {
            debug!(
                "MetadataEnrichmentWorker: recap backfill for video {} skipped (recently checked)",
                video.id
            );
            return Ok(0);
        }
        debug!(
            "MetadataEnrichmentWorker: recap backfill looking up '{}' S{}E{} (id={})",
            display_opt_str(video.series_title.as_deref()),
            display_opt_i64(video.season_number),
            display_opt_i64(video.episode_number),
            video.id
        );
        match video_metadata::enrich_video_with_intro_data(state, &mut video).await {
            Ok(()) => Ok(1),
            Err(e) => {
                warn!(
                    "MetadataEnrichmentWorker: recap backfill failed for '{}' (id={}): {}",
                    display_opt_str(video.title.as_deref()),
                    video.id,
                    e
                );
                Ok(0)
            }
        }
    }

    async fn process_failed_retries(&self, state: &AppState) -> usize {
        let now = now_ms();
        let retry_ids = {
            let failed = self.failed_enrichments.lock().unwrap_or_else(|poisoned| {
                warn!("MetadataEnrichmentWorker: failed map mutex poisoned; recovering");
                poisoned.into_inner()
            });
            select_retry_ids(
                &failed,
                now,
                self.retry_cooldown_ms,
                self.config.batch_size.max(0) as usize,
            )
        };
        let mut count = 0usize;
        for video_id in retry_ids {
            let video = match video_repo::find_video(&state.video_db, video_id).await {
                Ok(Some(video)) => video,
                Ok(None) => {
                    self.remove_failure(video_id);
                    continue;
                }
                Err(e) => {
                    warn!("Retry failed for video id={}: {}", video_id, e);
                    self.record_failure(video_id, now);
                    continue;
                }
            };
            if !video.is_active {
                self.remove_failure(video_id);
                continue;
            }
            info!(
                "Retrying enrichment for '{}' (id={})",
                display_opt_str(video.title.as_deref()),
                video_id
            );
            match video_metadata::fetch_and_enrich_metadata_result(state, video_id).await {
                Ok(()) => {
                    self.remove_failure(video_id);
                    self.record_attempt(video_id, now);
                    count += 1;
                }
                Err(e) => {
                    warn!("Retry failed for video id={}: {}", video_id, e);
                    // Update timestamp so cooldown restarts from now.
                    self.record_failure(video_id, now);
                }
            }
        }
        count
    }

    async fn process_missing_images(&self, state: &AppState) -> Result<usize, String> {
        let candidates =
            video_repo::list_videos_missing_images(&state.video_db, self.config.batch_size)
                .await
                .map_err(|e| e.to_string())?;
        let cooldown_ms = self.retry_cooldown_ms;
        let mut count = 0usize;
        for video in candidates {
            if video_metadata::is_video_enriched(&video) {
                continue;
            }
            let attempt_now = now_ms();
            if self.attempt_recent(video.id, attempt_now, cooldown_ms) {
                continue;
            }
            self.record_attempt(video.id, attempt_now);
            match video_metadata::fetch_and_enrich_metadata_result(state, video.id).await {
                Ok(()) => count += 1,
                Err(e) => {
                    warn!(
                        "Failed to re-enrich images for '{}' (id={}): {}",
                        display_opt_str(video.title.as_deref()),
                        video.id,
                        e
                    );
                }
            }
        }
        Ok(count)
    }
}

/// Spawn the periodic tick loop. Like Quarkus `@Scheduled(every = ...)` the
/// first tick runs after one interval, not immediately at startup.
pub fn spawn_worker(state: AppState, worker: Arc<MetadataEnrichmentWorker>) -> JoinHandle<()> {
    let interval = worker.config().interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticker.tick().await; // consume immediate first tick
        loop {
            ticker.tick().await;
            worker.run_tick(&state).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_application_properties() {
        let cfg = MetadataEnrichmentConfig::default();
        assert_eq!(cfg.batch_size, 3);
        assert_eq!(cfg.retry_cooldown_minutes, 30);
        assert_eq!(cfg.interval, Duration::from_secs(60));
        assert_eq!(cfg.retry_cooldown_ms(), 30 * 60 * 1000);
    }

    #[test]
    fn recent_failure_and_attempt_use_strict_less_than_cooldown() {
        let cooldown = 30 * 60 * 1000;
        assert!(is_recent_failure(1_000, 1_000, cooldown));
        assert!(is_recent_failure(cooldown - 1, 0, cooldown));
        assert!(!is_recent_failure(cooldown, 0, cooldown));
        assert!(!is_recent_failure(cooldown + 1, 0, cooldown));
        // Clock skew backwards: saturating_sub yields 0 < cooldown, matching
        // Java's `(now - lastFail) < retryCooldownMs` which also stays true.
        assert!(is_recent_failure(5, 10, cooldown));
        assert!(is_recent_attempt(cooldown - 1, 0, cooldown));
        assert!(!is_recent_attempt(cooldown, 0, cooldown));
    }

    #[test]
    fn retry_due_is_inclusive_at_cooldown_boundary() {
        let cooldown = 30 * 60 * 1000;
        assert!(!is_retry_due(cooldown - 1, 0, cooldown));
        assert!(is_retry_due(cooldown, 0, cooldown));
        assert!(is_retry_due(cooldown + 1, 0, cooldown));
        assert!(is_retry_due(cooldown, 0, 0));
    }

    #[test]
    fn select_retry_ids_filters_cooldown_sorts_and_limits() {
        let cooldown = 1_000;
        let now = 5_000;
        let failed = HashMap::from([
            (9, 3_000), // waited 2000 -> due
            (2, 4_500), // waited 500 -> not due
            (5, 4_000), // waited 1000 -> due
            (1, 1_000), // waited 4000 -> due
            (7, 3_999), // waited 1001 -> due
        ]);
        assert_eq!(
            select_retry_ids(&failed, now, cooldown, 10),
            vec![1, 5, 7, 9]
        );
        assert_eq!(select_retry_ids(&failed, now, cooldown, 2), vec![1, 5]);
        assert!(select_retry_ids(&failed, now, cooldown, 0).is_empty());
        assert!(select_retry_ids(&HashMap::new(), now, cooldown, 10).is_empty());
    }

    #[test]
    fn prune_last_attempts_only_over_bound_and_drops_strictly_older() {
        let mut map = HashMap::from([(1, 100), (2, 500), (3, 999)]);
        let removed = prune_last_attempts(&mut map, 1_000, 500, 3);
        assert_eq!(removed, 0);
        assert_eq!(map.len(), 3);

        let removed = prune_last_attempts(&mut map, 1_000, 500, 2);
        // cutoff = 500; entries < 500 dropped (only 100)
        assert_eq!(removed, 1);
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2));
        assert!(map.contains_key(&3));
    }

    #[test]
    fn recap_backfill_is_throttled_and_skips_recent_attempts() {
        let interval = RECAP_BACKFILL_INTERVAL_MS;
        assert!(recap_backfill_due(1_000, 0, interval));
        assert!(!recap_backfill_due(1_000, 1_000, interval));
        assert!(!recap_backfill_due(999 + interval - 1, 999, interval));
        assert!(recap_backfill_due(999 + interval, 999, interval));

        let candidate = |id: i64| video_repo::VideoRow {
            id,
            ..video_repo::VideoRow::default()
        };
        let candidates = vec![candidate(10), candidate(11), candidate(12)];
        let now = 100_000_000i64;
        let attempted = HashMap::from([
            (10, now - 1_000),                 // recently attempted
            (11, now - RECAP_BACKFILL_TTL_MS), // ttl elapsed
        ]);
        let picked =
            select_recap_backfill_candidate(&candidates, &attempted, now, RECAP_BACKFILL_TTL_MS)
                .expect("candidate");
        assert_eq!(picked.id, 11);

        let all_recent = HashMap::from([(10, now), (11, now), (12, now)]);
        assert!(
            select_recap_backfill_candidate(&candidates, &all_recent, now, RECAP_BACKFILL_TTL_MS)
                .is_none()
        );
    }

    #[test]
    fn worker_tracks_hooks_and_clears_running_after_tick_guard() {
        let worker = MetadataEnrichmentWorker::with_config(MetadataEnrichmentConfig {
            batch_size: 1,
            retry_cooldown_minutes: 5,
            interval: Duration::from_secs(1),
        });
        assert!(!worker.is_running());
        assert_eq!(worker.pending_failure_count(), 0);
        assert_eq!(worker.retry_cooldown_ms, 5 * 60_000);
        worker.record_failure(42, 123);
        assert_eq!(worker.pending_failure_count(), 1);
        assert!(worker.failure_recent(42, 200, 1_000));
        worker.remove_failure(42);
        assert_eq!(worker.pending_failure_count(), 0);
        {
            worker.running.store(true, Ordering::SeqCst);
            assert!(worker.is_running());
            let _guard = RunningGuard(&worker.running);
        }
        assert!(!worker.is_running());
    }
}
