//! Weekly automatic music import ("Weekly Auto-Import").
//!
//! The job is fully programmatic and keyless:
//! 1. Seeds come from aggregate playback history/playlists (taste) plus a
//!    rotating Deezer chart artist (fallback: library artists).
//! 2. Deezer's public API expands those seeds into an overflow pool of related
//!    artists and top tracks.
//! 3. Owned tracks, duplicates and over-represented artists are removed, then
//!    the ordered candidates are handed to [`ImportService`] which downloads
//!    through yt-dlp until the weekly target of **new** library additions is
//!    reached (backfilling past songs already owned or failed downloads).
//!
//! There is no playlist or queue integration and no API key configuration.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, TimeZone};
use jmedia_db::music_repo::{self, SongRow, now_local_iso};
use jmedia_db::weekly_import_repo as repo;
use jmedia_db::weekly_import_repo::{
    WEEKLY_COUNT_MAX, WEEKLY_COUNT_MIN, WeeklyImportConfig, WeeklyImportItem, WeeklyImportRun,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::download_service::find_best_match;
use crate::http::{err, ok};
use crate::import_service::{BatchImportError, BatchItemStatus};
use crate::middleware::AuthContext;

// ---------------------------------------------------------------- constants

const SCHEDULER_TICK_SECS: u64 = 60;
const SCHEDULE_WINDOW_MINUTES: i64 = 30;
const RETRY_BUSY_MINUTES: i64 = 10;
const RETRY_SOURCE_MINUTES: i64 = 30;
const MAX_ATTEMPTS_PER_WEEK: i64 = 4;

const CANDIDATE_POOL_TARGET: usize = 200;
const CANDIDATE_POOL_RETURNED: usize = 90;
const TASTE_SEED_LIMIT: usize = 4;
const ROTATING_SEED_LIMIT: usize = 2;
const RELATED_ARTISTS_PER_SEED: usize = 7;
const TRACKS_PER_SEED: usize = 5;
const TRACKS_PER_RELATED_ARTIST: usize = 4;
const HISTORY_ROWS_LIMIT: i64 = 5_000;
const DEEZER_BASE_DEFAULT: &str = "https://api.deezer.com";
const DEEZER_MIN_INTERVAL_MS: u64 = 110;

// ---------------------------------------------------------------- service

/// Shared process-local coordinator for the weekly job.
pub struct WeeklyImportService {
    client: reqwest::Client,
    running: AtomicBool,
}

impl Default for WeeklyImportService {
    fn default() -> Self {
        Self::new()
    }
}

impl WeeklyImportService {
    pub fn new() -> Self {
        let client = match reqwest::Client::builder()
            .user_agent("JMedia/2 (weekly auto-import)")
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                error!("Could not build weekly import HTTP client: {}", e);
                reqwest::Client::new()
            }
        };
        Self {
            client,
            running: AtomicBool::new(false),
        }
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn is_running(&self) -> bool {
        self.running.load(AtomicOrdering::Acquire)
    }

    fn try_acquire(&self) -> bool {
        self.running
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_ok()
    }

    fn release(&self) {
        self.running.store(false, AtomicOrdering::Release);
    }
}

// ---------------------------------------------------------------- scheduling helpers

pub fn week_key_for(now: DateTime<Local>) -> String {
    let week = now.iso_week();
    format!("{}-W{:02}", week.year(), week.week())
}

fn week_index_for(now: DateTime<Local>) -> i64 {
    let week = now.iso_week();
    i64::from(week.year()) * 53 + i64::from(week.week())
}

fn local_iso(now: DateTime<Local>) -> String {
    now.format("%Y-%m-%dT%H:%M:%S%.3f").to_string()
}

fn local_iso_after(now: DateTime<Local>, minutes: i64) -> String {
    local_iso(now + ChronoDuration::minutes(minutes))
}

/// Scheduled local datetime for the ISO week containing `now`.
pub fn scheduled_for_week(
    now: DateTime<Local>,
    schedule_day: i64,
    schedule_hour: i64,
    schedule_minute: i64,
) -> Option<DateTime<Local>> {
    let day = schedule_day.clamp(1, 7);
    let monday =
        now.date_naive() - ChronoDuration::days(now.weekday().num_days_from_monday() as i64);
    let date = monday + ChronoDuration::days(day - 1);
    let naive = date.and_hms_opt(
        schedule_hour.clamp(0, 23) as u32,
        schedule_minute.clamp(0, 59) as u32,
        0,
    )?;
    Local.from_local_datetime(&naive).earliest().or_else(|| {
        Local
            .from_local_datetime(&(naive + ChronoDuration::hours(1)))
            .earliest()
    })
}

pub fn next_scheduled_time(
    config: &WeeklyImportConfig,
    now: DateTime<Local>,
) -> Option<DateTime<Local>> {
    let this_week = scheduled_for_week(
        now,
        config.schedule_day,
        config.schedule_hour,
        config.schedule_minute,
    )?;
    if this_week > now {
        Some(this_week)
    } else {
        scheduled_for_week(
            now + ChronoDuration::days(7),
            config.schedule_day,
            config.schedule_hour,
            config.schedule_minute,
        )
    }
}

fn schedule_is_due(config: &WeeklyImportConfig, now: DateTime<Local>) -> bool {
    let Some(scheduled) = scheduled_for_week(
        now,
        config.schedule_day,
        config.schedule_hour,
        config.schedule_minute,
    ) else {
        return false;
    };
    if now < scheduled {
        return false;
    }
    if config.catch_up {
        return true;
    }
    now.signed_duration_since(scheduled) <= ChronoDuration::minutes(SCHEDULE_WINDOW_MINUTES)
}

fn fnv1a(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn rng_for_week(week_key: &str, salt: &str) -> StdRng {
    StdRng::seed_from_u64(fnv1a(&[week_key, salt]))
}

fn week_jitter(week_key: &str, key: &str) -> f64 {
    fnv1a(&[week_key, "jitter", key]) as f64 / u64::MAX as f64
}

fn target_count_for(config: &WeeklyImportConfig, week_key: &str) -> i64 {
    if config.randomize_count {
        let mut rng = rng_for_week(week_key, "count");
        rng.random_range(WEEKLY_COUNT_MIN..=WEEKLY_COUNT_MAX)
    } else {
        config
            .weekly_count
            .clamp(WEEKLY_COUNT_MIN, WEEKLY_COUNT_MAX)
    }
}

// ---------------------------------------------------------------- lifecycle

/// Spawn the minute-ticking scheduler loop. Call once at startup after
/// migrations have run. Interrupted runs from a previous process are marked
/// for retry before the first tick.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let now = now_local_iso();
        match repo::recover_interrupted_runs(&state.music_db, &now).await {
            Ok(count) if count > 0 => {
                info!(runs = count, "Recovered interrupted weekly import run(s)");
            }
            Ok(_) => {}
            Err(e) => error!("Could not recover interrupted weekly import runs: {}", e),
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(SCHEDULER_TICK_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await; // consume the immediate tick
        loop {
            ticker.tick().await;
            run_scheduled_tick(&state).await;
        }
    })
}

/// One scheduler tick: run the current week's job when it is due, or retry a
/// deferred run whose retry time has arrived.
pub async fn run_scheduled_tick(state: &AppState) -> Option<WeeklyImportRun> {
    let config = match repo::get_config(&state.music_db).await {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("[WeeklyImport] could not load config: {}", e);
            return None;
        }
    };
    if !config.enabled {
        return None;
    }

    let now = Local::now();
    let week_key = week_key_for(now);
    let now_iso = local_iso(now);
    let existing = match repo::find_run_by_week(&state.music_db, &week_key).await {
        Ok(run) => run,
        Err(e) => {
            error!(week = %week_key, error = %e, "[WeeklyImport] could not load current run");
            return None;
        }
    };

    match &existing {
        None => {
            if !schedule_is_due(&config, now) {
                return None;
            }
        }
        Some(run) if run.status == repo::RUN_STATUS_DEFERRED => {
            if run.imported_count >= run.target_count {
                return None;
            }
            if let Some(retry_at) = run.next_retry_at.as_deref()
                && now_iso.as_str() < retry_at
            {
                return None;
            }
        }
        Some(_) => return None,
    }

    if !state.weekly_import.try_acquire() {
        return None;
    }
    let result = execute_run(state, &config, &week_key, existing, "scheduled").await;
    state.weekly_import.release();

    match result {
        Ok(run) => {
            if let Some(run) = &run {
                log_run_outcome(run);
            }
            run
        }
        Err(e) => {
            error!(week = %week_key, error = %e, "[WeeklyImport] scheduled run failed");
            recover_after_error(state, &week_key, &e).await;
            None
        }
    }
}

/// If a run was left in `running` after an internal error, defer it (or give
/// up for the week) so the scheduler does not ignore the week forever.
async fn recover_after_error(state: &AppState, week_key: &str, message: &str) {
    let Ok(Some(run)) = repo::find_run_by_week(&state.music_db, week_key).await else {
        return;
    };
    if run.status != repo::RUN_STATUS_RUNNING {
        return;
    }
    let now = Local::now();
    if let Err(e) = defer_or_finish(
        &state.music_db,
        &run,
        &format!("Internal error: {message}"),
        now,
    )
    .await
    {
        error!(week = %week_key, error = %e, "[WeeklyImport] could not recover failed run");
    }
}

/// Start an admin-triggered run immediately in the background. Returns an
/// error when this week's run already finished or another weekly job is active.
pub async fn start_manual_run(state: &AppState) -> Result<(), String> {
    let now = Local::now();
    let week_key = week_key_for(now);

    if let Some(run) = repo::find_run_by_week(&state.music_db, &week_key)
        .await
        .map_err(|e| {
            error!("[WeeklyImport] could not check current run: {}", e);
            e.to_string()
        })?
    {
        if run.imported_count >= run.target_count {
            return Err("This week's weekly import has already finished".to_string());
        }
        if run.status == repo::RUN_STATUS_COMPLETED || run.status == repo::RUN_STATUS_PARTIAL {
            return Err("This week's weekly import has already finished".to_string());
        }
        if run.status == repo::RUN_STATUS_RUNNING {
            return Err("A weekly import is already running".to_string());
        }
    }

    if !state.weekly_import.try_acquire() {
        return Err("A weekly import is already running".to_string());
    }

    let state_clone = state.clone();
    tokio::spawn(async move {
        let result = async {
            let config = repo::get_config(&state_clone.music_db)
                .await
                .map_err(|e| e.to_string())?;
            let existing = repo::find_run_by_week(&state_clone.music_db, &week_key)
                .await
                .map_err(|e| e.to_string())?;
            execute_run(&state_clone, &config, &week_key, existing, "manual").await
        }
        .await;
        state_clone.weekly_import.release();

        match result {
            Ok(Some(run)) => log_run_outcome(&run),
            Ok(None) => {}
            Err(e) => {
                error!(week = %week_key, error = %e, "Manual weekly import failed");
                recover_after_error(&state_clone, &week_key, &e).await;
            }
        }
    });

    Ok(())
}

fn log_run_outcome(run: &WeeklyImportRun) {
    match run.status.as_str() {
        repo::RUN_STATUS_COMPLETED => info!(
            run_id = run.id,
            week = %run.week_key,
            imported = run.imported_count,
            target = run.target_count,
            attempts = run.attempts,
            "[WeeklyImport] completed"
        ),
        repo::RUN_STATUS_PARTIAL => warn!(
            run_id = run.id,
            week = %run.week_key,
            imported = run.imported_count,
            target = run.target_count,
            message = %run.message.as_deref().unwrap_or(""),
            "[WeeklyImport] finished partial"
        ),
        repo::RUN_STATUS_DEFERRED => warn!(
            run_id = run.id,
            week = %run.week_key,
            imported = run.imported_count,
            target = run.target_count,
            next_retry = %run.next_retry_at.as_deref().unwrap_or(""),
            message = %run.message.as_deref().unwrap_or(""),
            "[WeeklyImport] deferred"
        ),
        _ => error!(
            run_id = run.id,
            week = %run.week_key,
            imported = run.imported_count,
            target = run.target_count,
            message = %run.message.as_deref().unwrap_or(""),
            "[WeeklyImport] failed"
        ),
    }
}

// ---------------------------------------------------------------- job execution

async fn execute_run(
    state: &AppState,
    config: &WeeklyImportConfig,
    week_key: &str,
    existing: Option<WeeklyImportRun>,
    trigger: &str,
) -> Result<Option<WeeklyImportRun>, String> {
    let pool = &state.music_db;
    let mut now = Local::now();
    let mut now_iso = local_iso(now);

    let run = match existing {
        Some(run) => run,
        None => {
            let target = target_count_for(config, week_key);
            repo::insert_run(pool, week_key, trigger, target, &now_iso)
                .await
                .map_err(|e| format!("Could not create weekly import run: {e}"))?
        }
    };

    let remaining = (run.target_count - run.imported_count).max(0);
    if remaining == 0 {
        return repo::finish_run(
            pool,
            run.id,
            repo::RUN_STATUS_COMPLETED,
            run.target_count,
            run.imported_count,
            run.failed_count,
            "Target already satisfied",
            &now_iso,
        )
        .await
        .map_err(|e| e.to_string());
    }

    // The import pipeline accepts one job at a time. Wait for manual imports
    // instead of competing with them.
    if state.import.is_importing() {
        let retry_at = local_iso_after(now, RETRY_BUSY_MINUTES);
        repo::defer_run(
            pool,
            run.id,
            "Another import is currently running; will retry",
            &retry_at,
            &now_iso,
        )
        .await
        .map_err(|e| e.to_string())?;
        return repo::find_run_by_id(pool, run.id)
            .await
            .map_err(|e| e.to_string());
    }

    let run = repo::mark_run_running(pool, run.id, trigger, &now_iso)
        .await
        .map_err(|e| format!("Could not claim weekly import run: {e}"))?
        .ok_or_else(|| "Weekly import run disappeared".to_string())?;

    info!(
        run_id = run.id,
        week = %run.week_key,
        target = run.target_count,
        already_imported = run.imported_count,
        attempt = run.attempts,
        "[WeeklyImport] attempt starting"
    );

    let all_songs = match music_repo::find_all_songs(pool).await {
        Ok(songs) => songs,
        Err(e) => {
            return defer_or_finish(
                pool,
                &run,
                &format!("Could not load music library: {e}"),
                now,
            )
            .await;
        }
    };

    let candidates = match build_candidate_pool(state, now, &run).await {
        Ok(candidates) => candidates,
        Err(e) => {
            return defer_or_finish(pool, &run, &format!("Deezer discovery failed: {e}"), now)
                .await;
        }
    };

    let ordered = order_candidates(candidates, &all_songs, CANDIDATE_POOL_RETURNED);
    if ordered.is_empty() {
        let (status, message) = if run.imported_count > 0 {
            (
                repo::RUN_STATUS_PARTIAL,
                format!(
                    "No new songs found; imported {} of {} this week",
                    run.imported_count, run.target_count
                ),
            )
        } else {
            (
                repo::RUN_STATUS_FAILED,
                "No new songs found for this week".to_string(),
            )
        };
        return repo::finish_run(
            pool,
            run.id,
            status,
            run.target_count,
            run.imported_count,
            run.failed_count,
            &message,
            &now_iso,
        )
        .await
        .map_err(|e| e.to_string());
    }

    let query_map: HashMap<String, &Candidate> = ordered
        .iter()
        .map(|candidate| (candidate.query(), candidate))
        .collect();
    let queries: Vec<String> = ordered.iter().map(Candidate::query).collect();

    let import_result = state
        .import
        .import_youtube_candidates(queries, remaining as usize, None)
        .await;

    now = Local::now();
    now_iso = local_iso(now);

    match import_result {
        Err(BatchImportError::Busy) => {
            let retry_at = local_iso_after(now, RETRY_BUSY_MINUTES);
            repo::defer_run(
                pool,
                run.id,
                "Another import started while preparing candidates; will retry",
                &retry_at,
                &now_iso,
            )
            .await
            .map_err(|e| e.to_string())?;
            repo::find_run_by_id(pool, run.id)
                .await
                .map_err(|e| e.to_string())
        }
        Err(BatchImportError::Failed(e)) => {
            defer_or_finish(pool, &run, &format!("Import failed: {e}"), now).await
        }
        Ok(batch) => {
            let mut failed_items = 0i64;
            for (idx, item) in batch.items.iter().enumerate() {
                let candidate = query_map.get(&item.query).copied();
                let (artist, title, deezer_id) = match candidate {
                    Some(c) => (
                        c.artist.as_str(),
                        c.title.as_str(),
                        Some(c.deezer_track_id.as_str()),
                    ),
                    None => ("", "", None),
                };
                let (status, error_text) = match item.status {
                    BatchItemStatus::Imported => (repo::ITEM_STATUS_IMPORTED, None),
                    BatchItemStatus::AlreadyExists => (repo::ITEM_STATUS_ALREADY_EXISTS, None),
                    BatchItemStatus::Failed => {
                        failed_items += 1;
                        (repo::ITEM_STATUS_FAILED, item.error.as_deref())
                    }
                };
                if let Err(e) = repo::insert_item(
                    pool,
                    run.id,
                    idx as i64,
                    artist,
                    title,
                    &item.query,
                    deezer_id,
                    status,
                    item.song_id,
                    error_text,
                    &now_iso,
                )
                .await
                {
                    error!(run_id = run.id, error = %e, "[WeeklyImport] could not record item result");
                }
            }

            let imported_total = run.imported_count + batch.imported as i64;
            let failed_total = run.failed_count + failed_items;

            if imported_total >= run.target_count {
                let message = format!("Imported {} new song(s) into the library", imported_total);
                repo::finish_run(
                    pool,
                    run.id,
                    repo::RUN_STATUS_COMPLETED,
                    run.target_count,
                    imported_total,
                    failed_total,
                    &message,
                    &now_iso,
                )
                .await
                .map_err(|e| e.to_string())
            } else if failed_items > 0 && run.attempts < MAX_ATTEMPTS_PER_WEEK {
                let retry_at = local_iso_after(now, RETRY_SOURCE_MINUTES);
                let message = format!(
                    "Imported {} of {} so far; {} candidate(s) failed, will retry",
                    imported_total, run.target_count, failed_items
                );
                repo::finish_progress(
                    pool,
                    run.id,
                    imported_total,
                    failed_total,
                    &message,
                    &now_iso,
                )
                .await
                .map_err(|e| e.to_string())?;
                repo::defer_run(pool, run.id, &message, &retry_at, &now_iso)
                    .await
                    .map_err(|e| e.to_string())?;
                repo::find_run_by_id(pool, run.id)
                    .await
                    .map_err(|e| e.to_string())
            } else if imported_total > 0 {
                let message = format!(
                    "Imported {} of {} new songs; candidate pool exhausted",
                    imported_total, run.target_count
                );
                repo::finish_run(
                    pool,
                    run.id,
                    repo::RUN_STATUS_PARTIAL,
                    run.target_count,
                    imported_total,
                    failed_total,
                    &message,
                    &now_iso,
                )
                .await
                .map_err(|e| e.to_string())
            } else {
                let message = format!(
                    "Imported 0 of {} new songs; candidate pool exhausted or downloads failed",
                    run.target_count
                );
                repo::finish_run(
                    pool,
                    run.id,
                    repo::RUN_STATUS_FAILED,
                    run.target_count,
                    imported_total,
                    failed_total,
                    &message,
                    &now_iso,
                )
                .await
                .map_err(|e| e.to_string())
            }
        }
    }
}

async fn defer_or_finish(
    pool: &SqlitePool,
    run: &WeeklyImportRun,
    message: &str,
    now: DateTime<Local>,
) -> Result<Option<WeeklyImportRun>, String> {
    let now_iso = local_iso(now);
    if run.attempts >= MAX_ATTEMPTS_PER_WEEK {
        let status = if run.imported_count > 0 {
            repo::RUN_STATUS_PARTIAL
        } else {
            repo::RUN_STATUS_FAILED
        };
        let final_message = format!(
            "{message} (giving up for this week after {} attempt(s))",
            run.attempts
        );
        return repo::finish_run(
            pool,
            run.id,
            status,
            run.target_count,
            run.imported_count,
            run.failed_count,
            &final_message,
            &now_iso,
        )
        .await
        .map_err(|e| e.to_string());
    }

    let retry_at = local_iso_after(now, RETRY_SOURCE_MINUTES);
    repo::defer_run(pool, run.id, message, &retry_at, &now_iso)
        .await
        .map_err(|e| e.to_string())?;
    repo::find_run_by_id(pool, run.id)
        .await
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- taste seeds

#[derive(Debug, Clone)]
struct SeedArtist {
    name: String,
    weight: f64,
}

fn is_ignored_artist(artist: &str) -> bool {
    matches!(
        normalize_key(artist).as_str(),
        "" | "unknown artist" | "various artists" | "va"
    )
}

fn add_artist_weight(weights: &mut HashMap<String, (String, f64)>, artist: &str, weight: f64) {
    let display = artist.trim();
    if is_ignored_artist(display) {
        return;
    }
    let key = normalize_key(display);
    let entry = weights
        .entry(key)
        .or_insert_with(|| (display.to_string(), 0.0));
    entry.1 += weight;
}

async fn gather_seeds(
    state: &AppState,
    now: DateTime<Local>,
    week_key: &str,
    deezer: &DeezerClient<'_>,
) -> Vec<SeedArtist> {
    let mut weights: HashMap<String, (String, f64)> = HashMap::new();
    let cutoff = local_iso(now - ChronoDuration::days(180));

    match sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT s.artist, ph.played_at FROM playback_history ph \
         JOIN song s ON s.id = ph.song_id \
         WHERE s.artist IS NOT NULL AND TRIM(s.artist) <> '' \
         ORDER BY ph.played_at DESC LIMIT ?1",
    )
    .bind(HISTORY_ROWS_LIMIT)
    .fetch_all(&state.music_db)
    .await
    {
        Ok(rows) => {
            for (artist, played_at) in rows {
                let weight = if played_at
                    .as_deref()
                    .map(|value| value >= cutoff.as_str())
                    .unwrap_or(false)
                {
                    3.0
                } else {
                    1.0
                };
                add_artist_weight(&mut weights, &artist, weight);
            }
        }
        Err(e) => warn!(
            "[WeeklyImport] could not read playback history for seeds: {}",
            e
        ),
    }

    match sqlx::query_scalar::<_, String>(
        "SELECT s.artist FROM playlist_song ps \
         JOIN song s ON s.id = ps.song_id \
         WHERE s.artist IS NOT NULL AND TRIM(s.artist) <> '' \
         LIMIT ?1",
    )
    .bind(HISTORY_ROWS_LIMIT)
    .fetch_all(&state.music_db)
    .await
    {
        Ok(rows) => {
            for artist in rows {
                add_artist_weight(&mut weights, &artist, 2.0);
            }
        }
        Err(e) => warn!("[WeeklyImport] could not read playlists for seeds: {}", e),
    }

    let mut taste: Vec<(String, f64)> = weights.into_values().collect();
    taste.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });

    let mut seeds: Vec<SeedArtist> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (name, _score) in taste.into_iter().take(TASTE_SEED_LIMIT) {
        if seen.insert(normalize_key(&name)) {
            seeds.push(SeedArtist { name, weight: 1.0 });
        }
    }

    // Rotating exploration seeds: current week's offset on Deezer's keyless
    // chart, falling back to the first library artists when the chart fails.
    let mut rotating: Vec<String> = Vec::new();
    match deezer.chart_artists(50).await {
        Ok(list) if !list.is_empty() => {
            let start = week_index_for(now).unsigned_abs() as usize % list.len();
            for step in 0..ROTATING_SEED_LIMIT {
                let idx = (start + step * 11 + 3) % list.len();
                rotating.push(list[idx].name.clone());
            }
        }
        Ok(_) => debug!("[WeeklyImport] Deezer chart returned no artists"),
        Err(e) => warn!(
            "[WeeklyImport] Deezer chart unavailable for rotating seed: {}",
            e
        ),
    }
    if rotating.is_empty() {
        match sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT artist FROM song \
             WHERE artist IS NOT NULL AND TRIM(artist) <> '' \
             ORDER BY LOWER(artist) LIMIT 300",
        )
        .fetch_all(&state.music_db)
        .await
        {
            Ok(list) if !list.is_empty() => {
                let start = week_index_for(now).unsigned_abs() as usize % list.len();
                for step in 0..ROTATING_SEED_LIMIT {
                    let idx = (start + step * 17 + 5) % list.len();
                    rotating.push(list[idx].clone());
                }
            }
            Ok(_) => debug!("[WeeklyImport] library empty for rotating fallback seed"),
            Err(e) => warn!("[WeeklyImport] library artist rotation failed: {}", e),
        }
    }

    for name in rotating {
        let key = normalize_key(&name);
        if !is_ignored_artist(&name) && seen.insert(key) {
            seeds.push(SeedArtist { name, weight: 0.65 });
        }
    }

    debug!(
        week = %week_key,
        seeds = ?seeds.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        "[WeeklyImport] seed artists selected"
    );
    seeds
}

// ---------------------------------------------------------------- Deezer client (keyless)

#[derive(Debug, Clone)]
struct DeezerArtist {
    id: String,
    name: String,
}

#[derive(Debug, Clone)]
struct DeezerTrack {
    id: String,
    title: String,
    artist: String,
    rank: i64,
}

fn value_to_id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_artist_list(value: &Value) -> Vec<DeezerArtist> {
    value
        .get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = row.get("id").and_then(value_to_id)?;
                    let name = row.get("name").and_then(Value::as_str)?.trim().to_string();
                    if name.is_empty() {
                        None
                    } else {
                        Some(DeezerArtist { id, name })
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_track_list(value: &Value) -> Vec<DeezerTrack> {
    value
        .get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = row.get("id").and_then(value_to_id)?;
                    let title = row.get("title").and_then(Value::as_str)?.trim().to_string();
                    let artist = row
                        .get("artist")
                        .and_then(|a| a.get("name"))
                        .and_then(Value::as_str)?
                        .trim()
                        .to_string();
                    if title.is_empty() || artist.is_empty() {
                        None
                    } else {
                        Some(DeezerTrack {
                            id,
                            title,
                            artist,
                            rank: row.get("rank").and_then(Value::as_i64).unwrap_or(0),
                        })
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

struct DeezerClient<'a> {
    http: &'a reqwest::Client,
    base: String,
}

impl<'a> DeezerClient<'a> {
    fn new(http: &'a reqwest::Client) -> Self {
        let base = std::env::var("DEEZER_API_BASE")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEEZER_BASE_DEFAULT.to_string());
        Self { http, base }
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value, String> {
        let url = format!("{}/{}", self.base, path.trim_start_matches('/'));
        let mut last_error = String::new();
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(900)).await;
            }
            tokio::time::sleep(Duration::from_millis(DEEZER_MIN_INTERVAL_MS)).await;
            match self.http.get(&url).query(query).send().await {
                Ok(response) => {
                    let code = response.status().as_u16();
                    if code == 429 || (500..=599).contains(&code) {
                        last_error = format!("HTTP {code}");
                        continue;
                    }
                    if !(200..=299).contains(&code) {
                        return Err(format!("HTTP {code}"));
                    }
                    let body = response
                        .text()
                        .await
                        .map_err(|e| format!("could not read JSON response: {e}"))?;
                    let value: Value = serde_json::from_str(&body)
                        .map_err(|e| format!("invalid JSON response: {e}"))?;
                    if let Some(api_error) = value.get("error") {
                        let message = api_error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown API error");
                        last_error = format!("API error: {message}");
                        continue;
                    }
                    return Ok(value);
                }
                Err(e) => {
                    last_error = e.without_url().to_string();
                }
            }
        }
        Err(format!("request failed: {last_error}"))
    }

    async fn search_artist(&self, name: &str) -> Result<Option<DeezerArtist>, String> {
        let value = self
            .get_json(
                "search/artist",
                &[("q", name.to_string()), ("limit", "5".to_string())],
            )
            .await?;
        let list = parse_artist_list(&value);
        let target = normalize_key(name);
        Ok(list
            .into_iter()
            .find(|artist| normalize_key(&artist.name) == target))
    }

    async fn top_tracks(&self, artist_id: &str, limit: usize) -> Result<Vec<DeezerTrack>, String> {
        let value = self
            .get_json(
                &format!("artist/{artist_id}/top"),
                &[("limit", limit.to_string())],
            )
            .await?;
        Ok(parse_track_list(&value))
    }

    async fn related_artists(
        &self,
        artist_id: &str,
        limit: usize,
    ) -> Result<Vec<DeezerArtist>, String> {
        let value = self
            .get_json(
                &format!("artist/{artist_id}/related"),
                &[("limit", limit.to_string())],
            )
            .await?;
        Ok(parse_artist_list(&value))
    }

    async fn chart_artists(&self, limit: usize) -> Result<Vec<DeezerArtist>, String> {
        let value = self
            .get_json("chart/0/artists", &[("limit", limit.to_string())])
            .await?;
        Ok(parse_artist_list(&value))
    }
}

// ---------------------------------------------------------------- candidates

#[derive(Debug, Clone)]
struct Candidate {
    artist: String,
    title: String,
    deezer_track_id: String,
    score: f64,
    first_seen: i64,
}

impl Candidate {
    fn key(&self) -> String {
        candidate_key(&self.artist, &self.title)
    }

    fn query(&self) -> String {
        format!("{} - {}", self.artist, self.title)
    }
}

fn candidate_key(artist: &str, title: &str) -> String {
    format!("{}|{}", normalize_key(artist), normalize_key(title))
}

/// Lowercase, keep Unicode alphanumerics, collapse all punctuation/whitespace.
pub fn normalize_key(value: &str) -> String {
    let lowercase: String = value.chars().flat_map(char::to_lowercase).collect();
    let mut out = String::with_capacity(lowercase.len());
    let mut pending_space = false;
    for ch in lowercase.chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            out.push(ch);
            pending_space = false;
        } else {
            pending_space = true;
        }
    }
    out
}

fn collect_candidates(
    candidates: &mut HashMap<String, Candidate>,
    tracks: Vec<DeezerTrack>,
    seed_weight: f64,
    week_key: &str,
    order_counter: &mut i64,
) {
    for (idx, track) in tracks.into_iter().enumerate() {
        if is_ignored_artist(&track.artist) {
            continue;
        }
        let key = candidate_key(&track.artist, &track.title);
        if normalize_key(&track.title).is_empty() {
            continue;
        }
        let position_factor = 1.0 / (1.0 + idx as f64 * 0.35);
        let popularity = (track.rank.max(0) as f64 / 1_000_000.0).clamp(0.0, 1.0) * 0.25;
        let contribution = seed_weight * position_factor + popularity;
        if let Some(existing) = candidates.get_mut(&key) {
            existing.score += contribution;
        } else {
            *order_counter += 1;
            let jitter = week_jitter(week_key, &key) * 0.35;
            candidates.insert(
                key,
                Candidate {
                    artist: track.artist.trim().to_string(),
                    title: track.title.trim().to_string(),
                    deezer_track_id: track.id,
                    score: contribution + jitter,
                    first_seen: *order_counter,
                },
            );
        }
    }
}

async fn build_candidate_pool(
    state: &AppState,
    now: DateTime<Local>,
    run: &WeeklyImportRun,
) -> Result<Vec<Candidate>, String> {
    let deezer = DeezerClient::new(state.weekly_import.client());
    let seeds = gather_seeds(state, now, &run.week_key, &deezer).await;
    if seeds.is_empty() {
        return Ok(Vec::new());
    }

    let mut candidates: HashMap<String, Candidate> = HashMap::new();
    let mut seen_related: HashSet<String> = HashSet::new();
    let mut matched_seeds = 0usize;
    let mut order_counter = 0i64;

    for seed in &seeds {
        if candidates.len() >= CANDIDATE_POOL_TARGET {
            break;
        }
        let Some(artist) = deezer.search_artist(&seed.name).await? else {
            debug!(seed = %seed.name, "[WeeklyImport] seed artist not found on Deezer");
            continue;
        };
        matched_seeds += 1;
        seen_related.insert(artist.id.clone());

        let tracks = deezer.top_tracks(&artist.id, TRACKS_PER_SEED).await?;
        collect_candidates(
            &mut candidates,
            tracks,
            seed.weight,
            &run.week_key,
            &mut order_counter,
        );
        if candidates.len() >= CANDIDATE_POOL_TARGET {
            break;
        }

        let related = deezer
            .related_artists(&artist.id, RELATED_ARTISTS_PER_SEED + 3)
            .await?;
        let mut processed_related = 0usize;
        for related_artist in related {
            if candidates.len() >= CANDIDATE_POOL_TARGET
                || processed_related >= RELATED_ARTISTS_PER_SEED
            {
                break;
            }
            if related_artist.id == artist.id
                || normalize_key(&related_artist.name) == normalize_key(&seed.name)
                || !seen_related.insert(related_artist.id.clone())
            {
                continue;
            }
            let tracks = deezer
                .top_tracks(&related_artist.id, TRACKS_PER_RELATED_ARTIST)
                .await?;
            collect_candidates(
                &mut candidates,
                tracks,
                seed.weight,
                &run.week_key,
                &mut order_counter,
            );
            processed_related += 1;
        }
    }

    info!(
        run_id = run.id,
        week = %run.week_key,
        seeds = seeds.len(),
        matched_seeds,
        candidates = candidates.len(),
        "[WeeklyImport] candidate pool built"
    );
    Ok(candidates.into_values().collect())
}

fn order_candidates(
    candidates: Vec<Candidate>,
    all_songs: &[SongRow],
    max_len: usize,
) -> Vec<Candidate> {
    let mut ranked: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| {
            !candidate.artist.is_empty()
                && !candidate.title.is_empty()
                && find_best_match(Some(&candidate.artist), Some(&candidate.title), all_songs)
                    .is_none()
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.first_seen.cmp(&b.first_seen))
            .then_with(|| a.key().cmp(&b.key()))
    });

    let mut per_artist: HashMap<String, usize> = HashMap::new();
    let mut ordered = Vec::new();
    for candidate in ranked {
        let artist_key = normalize_key(&candidate.artist);
        let count = per_artist.entry(artist_key).or_insert(0);
        if *count >= 2 {
            continue;
        }
        *count += 1;
        ordered.push(candidate);
        if ordered.len() >= max_len {
            break;
        }
    }
    ordered
}

// ---------------------------------------------------------------- API

fn config_json(config: &WeeklyImportConfig) -> Value {
    json!({
        "enabled": config.enabled,
        "weeklyCount": config.weekly_count,
        "randomizeCount": config.randomize_count,
        "minCount": WEEKLY_COUNT_MIN,
        "maxCount": WEEKLY_COUNT_MAX,
        "scheduleDay": config.schedule_day,
        "scheduleHour": config.schedule_hour,
        "scheduleMinute": config.schedule_minute,
        "catchUp": config.catch_up,
        "updatedAt": config.updated_at,
    })
}

fn item_json(item: &WeeklyImportItem) -> Value {
    json!({
        "id": item.id,
        "position": item.position,
        "artist": item.artist,
        "title": item.title,
        "query": item.query,
        "deezerTrackId": item.deezer_track_id,
        "status": item.status,
        "songId": item.song_id,
        "error": item.error,
        "createdAt": item.created_at,
        "finishedAt": item.finished_at,
    })
}

fn run_json(run: &WeeklyImportRun, items: Option<&[WeeklyImportItem]>) -> Value {
    let mut value = json!({
        "id": run.id,
        "weekKey": run.week_key,
        "status": run.status,
        "trigger": run.trigger_source,
        "targetCount": run.target_count,
        "importedCount": run.imported_count,
        "failedCount": run.failed_count,
        "attempts": run.attempts,
        "message": run.message,
        "createdAt": run.created_at,
        "startedAt": run.started_at,
        "finishedAt": run.finished_at,
        "nextRetryAt": run.next_retry_at,
        "updatedAt": run.updated_at,
    });
    if let Some(items) = items {
        value["items"] = Value::Array(items.iter().map(item_json).collect());
    }
    value
}

async fn status_json(state: &AppState) -> Result<Value, String> {
    let config = repo::get_config(&state.music_db)
        .await
        .map_err(|e| e.to_string())?;
    let now = Local::now();
    let week_key = week_key_for(now);
    let runs = repo::list_recent_runs(&state.music_db, 8)
        .await
        .map_err(|e| e.to_string())?;

    let last_run = runs.first().cloned();
    let last_items = match &last_run {
        Some(run) => repo::list_items_for_run(&state.music_db, run.id)
            .await
            .unwrap_or_else(|e| {
                warn!(run_id = run.id, error = %e, "[WeeklyImport] could not load run items");
                Vec::new()
            }),
        None => Vec::new(),
    };
    let recent: Vec<Value> = runs.iter().skip(1).map(|run| run_json(run, None)).collect();

    Ok(json!({
        "config": config_json(&config),
        "running": state.weekly_import.is_running(),
        "weekKey": week_key,
        "scheduledThisWeek": scheduled_for_week(
            now,
            config.schedule_day,
            config.schedule_hour,
            config.schedule_minute,
        ).map(local_iso),
        "nextScheduledAt": next_scheduled_time(&config, now).map(local_iso),
        "lastRun": last_run.as_ref().map(|run| run_json(run, Some(&last_items))),
        "recentRuns": recent,
    }))
}

/// `GET /api/music/weekly-import` (admin)
pub async fn get_weekly_import(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    match status_json(&state).await {
        Ok(value) => ok(value),
        Err(e) => {
            error!("Could not build weekly import status: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load weekly import settings",
            )
        }
    }
}

fn bad_field(field: &str) -> Response {
    err(
        StatusCode::BAD_REQUEST,
        format!("Invalid value for '{field}'"),
    )
}

/// `PUT /api/music/weekly-import` (admin)
pub async fn update_weekly_import(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(data): Json<Value>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let Value::Object(map) = data else {
        return err(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        );
    };
    let mut config = match repo::get_config(&state.music_db).await {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("Could not load weekly import config: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load weekly import settings",
            );
        }
    };

    if let Some(value) = map.get("enabled") {
        let Some(v) = value.as_bool() else {
            return bad_field("enabled");
        };
        config.enabled = v;
    }
    if let Some(value) = map.get("weeklyCount") {
        let Some(v) = value.as_i64() else {
            return bad_field("weeklyCount");
        };
        if !(WEEKLY_COUNT_MIN..=WEEKLY_COUNT_MAX).contains(&v) {
            return bad_field("weeklyCount");
        }
        config.weekly_count = v;
    }
    if let Some(value) = map.get("randomizeCount") {
        let Some(v) = value.as_bool() else {
            return bad_field("randomizeCount");
        };
        config.randomize_count = v;
    }
    if let Some(value) = map.get("scheduleDay") {
        let Some(v) = value.as_i64() else {
            return bad_field("scheduleDay");
        };
        if !(1..=7).contains(&v) {
            return bad_field("scheduleDay");
        }
        config.schedule_day = v;
    }
    if let Some(value) = map.get("scheduleHour") {
        let Some(v) = value.as_i64() else {
            return bad_field("scheduleHour");
        };
        if !(0..=23).contains(&v) {
            return bad_field("scheduleHour");
        }
        config.schedule_hour = v;
    }
    if let Some(value) = map.get("scheduleMinute") {
        let Some(v) = value.as_i64() else {
            return bad_field("scheduleMinute");
        };
        if !(0..=59).contains(&v) {
            return bad_field("scheduleMinute");
        }
        config.schedule_minute = v;
    }
    if let Some(value) = map.get("catchUp") {
        let Some(v) = value.as_bool() else {
            return bad_field("catchUp");
        };
        config.catch_up = v;
    }

    if let Err(e) = repo::save_config(&state.music_db, &config).await {
        error!("Could not save weekly import config: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save weekly import settings",
        );
    }
    info!(
        enabled = config.enabled,
        weekly_count = config.weekly_count,
        randomize_count = config.randomize_count,
        schedule_day = config.schedule_day,
        schedule_hour = config.schedule_hour,
        schedule_minute = config.schedule_minute,
        catch_up = config.catch_up,
        "Weekly import settings updated"
    );

    match status_json(&state).await {
        Ok(value) => ok(value),
        Err(e) => {
            error!("Could not build weekly import status after save: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load weekly import settings",
            )
        }
    }
}

/// `POST /api/music/weekly-import/run` (admin): start this week's run now.
pub async fn run_weekly_import_now(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    match start_manual_run(&state).await {
        Ok(()) => ok(json!({ "started": true })),
        Err(message) => err(StatusCode::CONFLICT, message),
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn local_dt(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, 0, 0)
            .single()
            .expect("valid local datetime")
    }

    fn song(id: i64, artist: &str, title: &str) -> SongRow {
        SongRow {
            id,
            artist: Some(artist.to_string()),
            title: Some(title.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn week_keys_follow_iso_weeks() {
        assert_eq!(week_key_for(local_dt(2026, 12, 24, 12)), "2026-W52");
        assert_eq!(week_key_for(local_dt(2026, 12, 28, 12)), "2026-W53");
        assert_eq!(week_key_for(local_dt(2027, 1, 1, 12)), "2026-W53");
        assert_eq!(week_key_for(local_dt(2027, 1, 4, 12)), "2027-W01");
    }

    #[test]
    fn scheduled_time_uses_iso_weekday() {
        // Thursday 2026-12-24; Monday of that week is 2026-12-21.
        let now = local_dt(2026, 12, 24, 12);
        let scheduled = scheduled_for_week(now, 1, 3, 0).unwrap();
        assert_eq!(scheduled, local_dt(2026, 12, 21, 3));
        let next = next_scheduled_time(&WeeklyImportConfig::default(), now).unwrap();
        assert_eq!(next, local_dt(2026, 12, 28, 3));
    }

    #[test]
    fn catch_up_and_window_control_due_runs() {
        let now = local_dt(2026, 12, 24, 12);
        let mut config = WeeklyImportConfig {
            schedule_day: 1,
            schedule_hour: 3,
            schedule_minute: 0,
            ..Default::default()
        };
        assert!(schedule_is_due(&config, now));

        config.catch_up = false;
        assert!(!schedule_is_due(&config, now));
        let within = local_dt(2026, 12, 21, 3);
        assert!(schedule_is_due(&config, within));
        let before = local_dt(2026, 12, 21, 2);
        assert!(!schedule_is_due(&config, before));
    }

    #[test]
    fn target_count_is_bounded_and_week_stable() {
        let mut config = WeeklyImportConfig {
            weekly_count: 12,
            ..Default::default()
        };
        assert_eq!(target_count_for(&config, "2026-W52"), 12);
        config.randomize_count = true;
        let first = target_count_for(&config, "2026-W52");
        let second = target_count_for(&config, "2026-W52");
        assert_eq!(first, second);
        assert!((WEEKLY_COUNT_MIN..=WEEKLY_COUNT_MAX).contains(&first));
        config.weekly_count = 99;
        config.randomize_count = false;
        assert_eq!(target_count_for(&config, "2026-W52"), WEEKLY_COUNT_MAX);
    }

    #[test]
    fn normalization_strips_punctuation_and_case() {
        assert_eq!(normalize_key("  Daft Punk  "), "daft punk");
        assert_eq!(
            normalize_key("Get Lucky (feat. Pharrell)"),
            "get lucky feat pharrell"
        );
        assert_eq!(normalize_key("AC/DC"), "ac dc");
        assert_eq!(normalize_key("!!!"), "");
    }

    #[test]
    fn ordering_filters_owned_dedupes_and_caps_artists() {
        let songs = vec![song(1, "Daft Punk", "One More Time")];
        let candidates = vec![
            Candidate {
                artist: "Daft Punk".into(),
                title: "One More Time (Radio Edit)".into(),
                deezer_track_id: "2".into(),
                score: 10.0,
                first_seen: 1,
            },
            Candidate {
                artist: "Justice".into(),
                title: "D.A.N.C.E.".into(),
                deezer_track_id: "3".into(),
                score: 9.0,
                first_seen: 2,
            },
            Candidate {
                artist: "Justice".into(),
                title: "Genesis".into(),
                deezer_track_id: "4".into(),
                score: 8.0,
                first_seen: 3,
            },
            Candidate {
                artist: "Justice".into(),
                title: "Waters of Nazareth".into(),
                deezer_track_id: "5".into(),
                score: 7.0,
                first_seen: 4,
            },
            Candidate {
                artist: "Kavinsky".into(),
                title: "Nightcall".into(),
                deezer_track_id: "6".into(),
                score: 6.0,
                first_seen: 5,
            },
        ];
        let ordered = order_candidates(candidates, &songs, 10);
        let queries: Vec<String> = ordered.iter().map(Candidate::query).collect();
        assert_eq!(queries.len(), 3);
        // "One More Time (Radio Edit)" is a fuzzy match for the owned track.
        assert_eq!(queries[0], "Justice - D.A.N.C.E.");
        assert_eq!(queries[1], "Justice - Genesis");
        assert_eq!(queries[2], "Kavinsky - Nightcall");
        assert_eq!(order_candidates(ordered, &songs, 2).len(), 2);
    }

    #[test]
    fn parses_deezer_payloads() {
        let artists = parse_artist_list(&json!({
            "data": [
                {"id": 27, "name": "Daft Punk"},
                {"id": "6404", "name": "Justice"},
                {"id": 1, "name": "  "}
            ]
        }));
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].id, "27");
        assert_eq!(artists[1].name, "Justice");

        let tracks = parse_track_list(&json!({
            "data": [
                {"id": 3135553, "title": "One More Time", "rank": 934309, "artist": {"name": "Daft Punk"}},
                {"id": 2, "title": "No Artist"}
            ]
        }));
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].artist, "Daft Punk");
        assert_eq!(tracks[0].rank, 934309);
    }
}
