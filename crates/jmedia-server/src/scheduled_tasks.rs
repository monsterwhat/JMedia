//! Scheduled / periodic background tasks ported from Java `@Scheduled` jobs.
//!
//! Coverage map (see also `metadata_enrichment_worker.rs`, `listening_presence.rs`
//! and `network_stats.rs`):
//!  - `SyncService.scheduledSync` (`@Scheduled(cron = "{sync.schedule}")`):
//!    defaults to `0 0 3 * * ?` (application.properties `sync.schedule`), checks
//!    `Settings.syncEnabled` and runs `syncAllServers("ALL", 0)`. Java's scheduler
//!    reads the application property, NOT `Settings.syncSchedule` (the UI dropdown
//!    value is stored/displayed but unused by the scheduler) — preserved here:
//!    the cron comes from `JMEDIA_SYNC_SCHEDULE` (default `0 0 3 * * ?`), not the
//!    settings row.
//!  - `SeasonMetadataWorker.refreshStaleSeasons` every 30m -> `tmdb.refresh_due(8)`.
//!  - `XtreamSessionService.closeStaleSessions` every 60s.
//!  - `XtreamSessionService.pruneExpiredSessions` every 12h.
//!  - `SessionService.cleanupExpiredSessions` every 6h.
//!  - `StreamCheckerService.scheduledCheck` cron `0 0 */6 * * ?` (only channels
//!    with `lastChecked` null or older than 6h).
//!  - `RenameQueueProcessor.scheduledStandardization` cron `0 0 3 * * ?`.
//!
//! Already covered in Rust elsewhere and intentionally not duplicated here:
//!  - `HlsService` abandoned-session cleanup every 20s (`hls::spawn_cleanup` in main).
//!  - `VideoConversionService.cleanupOldJobs` every 5 minutes (main).
//!  - `WebSocketManager.pingMusicSessions` every 10s (per-socket ticker in
//!    `music_ws.rs`) and `cleanupStaleSessions` (sockets unregister on close;
//!    `ws_sessions` filters presence by `PRESENCE_STALE_MS`).
//!  - `PlaybackHistoryFeedService` is a read-only service consumed by
//!    `ActivityAPI` (`activity::playback_history_feed`), not a scheduled job.
//!  - `TranscodingService` cache sweeps / stalled process cleanup and
//!    `SegmentCacheService` stale-chain sweeps run through
//!    `TranscodingService::spawn_cleanup` (started in `main`).
//!  - `AnalysisWorker.processPendingAnalyses` runs through
//!    `AudioAnalysisService::init_startup` (started in `main`).

use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use chrono::{
    DateTime, Datelike, Days, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc,
};
use futures_util::stream::{self, StreamExt};
use jmedia_db::iptv_repo::{self, LiveChannelRow};
use jmedia_db::repo;
use jmedia_db::settings_repo;
use reqwest::Method;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::live_groups;

pub const DEFAULT_SYNC_SCHEDULE: &str = "0 0 3 * * ?";
pub const ENV_SYNC_SCHEDULE: &str = "JMEDIA_SYNC_SCHEDULE";
/// Environment variable names checked in order for the sync cron expression.
pub const ENV_SYNC_SCHEDULE_NAMES: &[&str] = &["JMEDIA_SYNC_SCHEDULE", "SYNC_SCHEDULE"];
pub const SEASON_REFRESH_INTERVAL_SECS: u64 = 30 * 60;
pub const XTREAM_STALE_INTERVAL_SECS: u64 = 60;
pub const XTREAM_PRUNE_INTERVAL_SECS: u64 = 12 * 60 * 60;
pub const SESSION_CLEANUP_INTERVAL_SECS: u64 = 6 * 60 * 60;
pub const DAILY_STANDARDIZATION_CRON: &str = "0 0 3 * * ?";
pub const STREAM_CHECK_CRON: &str = "0 0 */6 * * ?";
pub const STREAM_RECHECK_HOURS: i64 = 6;

// ---------------------------------------------------------------- duration parsing

/// Parse Quarkus-style `@Scheduled(every = ...)` durations such as `"60s"`,
/// `"30m"`, `"12h"`, `"5m"`, `"1h30m"`, `"500ms"` or ISO-8601 `"PT60S"`.
/// A bare number is interpreted as seconds.
pub fn parse_every_duration(raw: &str) -> Result<Duration, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("duration is empty".to_string());
    }
    if trimmed.starts_with('P') {
        return parse_iso_duration(trimmed);
    }
    let mut total_ms = 0.0_f64;
    let mut chars = trimmed.char_indices().peekable();
    let mut parsed_any = false;
    while let Some(&(start, first)) = chars.peek() {
        if first.is_whitespace() {
            chars.next();
            continue;
        }
        let mut end = start;
        let mut seen_dot = false;
        while let Some(&(idx, ch)) = chars.peek() {
            if ch.is_ascii_digit() {
                end = idx + ch.len_utf8();
                chars.next();
            } else if ch == '.' && !seen_dot {
                seen_dot = true;
                end = idx + ch.len_utf8();
                chars.next();
            } else {
                break;
            }
        }
        if end == start {
            return Err(format!("unexpected character '{first}' in duration"));
        }
        let number: f64 = trimmed[start..end]
            .parse()
            .map_err(|e| format!("invalid number '{}': {e}", &trimmed[start..end]))?;
        let mut unit = String::new();
        while let Some(&(_, ch)) = chars.peek() {
            if ch.is_ascii_alphabetic() || ch == 'µ' {
                unit.push(ch);
                chars.next();
            } else {
                break;
            }
        }
        let multiplier_ms = if unit.is_empty() {
            1_000.0
        } else {
            match unit.as_str() {
                "ns" => 0.000_001,
                "us" | "µs" => 0.001,
                "ms" => 1.0,
                "s" => 1_000.0,
                "m" => 60_000.0,
                "h" => 3_600_000.0,
                "d" => 86_400_000.0,
                "w" => 604_800_000.0,
                other => return Err(format!("unknown duration unit '{other}'")),
            }
        };
        total_ms += number * multiplier_ms;
        parsed_any = true;
        if chars.peek().is_none() {
            break;
        }
    }
    if !parsed_any || !total_ms.is_finite() || total_ms < 0.0 {
        return Err(format!("invalid duration '{trimmed}'"));
    }
    Duration::try_from_secs_f64(total_ms / 1000.0)
        .map_err(|e| format!("duration '{trimmed}' out of range: {e}"))
}

fn parse_iso_duration(raw: &str) -> Result<Duration, String> {
    let body = raw
        .strip_prefix('P')
        .ok_or_else(|| format!("invalid ISO-8601 duration '{raw}'"))?;
    if body.is_empty() {
        return Err(format!("invalid ISO-8601 duration '{raw}'"));
    }
    let mut total_ms = 0.0_f64;
    let mut in_time = false;
    let mut number = String::new();
    let mut parsed_any = false;
    for ch in body.chars() {
        if ch == 'T' {
            if !number.is_empty() {
                return Err(format!("invalid ISO-8601 duration '{raw}'"));
            }
            in_time = true;
            continue;
        }
        if ch.is_ascii_digit() || ch == '.' {
            number.push(ch);
            continue;
        }
        if number.is_empty() {
            return Err(format!("invalid ISO-8601 duration '{raw}'"));
        }
        let value: f64 = number
            .parse()
            .map_err(|e| format!("invalid ISO-8601 duration '{raw}': {e}"))?;
        number.clear();
        let multiplier_ms = match ch {
            'W' if !in_time => 604_800_000.0,
            'D' if !in_time => 86_400_000.0,
            'H' if in_time => 3_600_000.0,
            'M' if in_time => 60_000.0,
            'S' if in_time => 1_000.0,
            _ => return Err(format!("invalid ISO-8601 duration '{raw}'")),
        };
        total_ms += value * multiplier_ms;
        parsed_any = true;
    }
    if !number.is_empty() {
        return Err(format!("invalid ISO-8601 duration '{raw}'"));
    }
    if !parsed_any || !total_ms.is_finite() || total_ms < 0.0 {
        return Err(format!("invalid ISO-8601 duration '{raw}'"));
    }
    Duration::try_from_secs_f64(total_ms / 1000.0)
        .map_err(|e| format!("duration '{raw}' out of range: {e}"))
}

// ---------------------------------------------------------------- cron parser

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Second,
    Minute,
    Hour,
    DayOfMonth,
    Month,
    DayOfWeek,
}

impl FieldKind {
    fn name(self) -> &'static str {
        match self {
            Self::Second => "second",
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::DayOfMonth => "day-of-month",
            Self::Month => "month",
            Self::DayOfWeek => "day-of-week",
        }
    }

    /// Quartz domain bounds (day-of-week 1=SUN..7=SAT).
    fn bounds(self) -> (u32, u32) {
        match self {
            Self::Second | Self::Minute => (0, 59),
            Self::Hour => (0, 23),
            Self::DayOfMonth => (1, 31),
            Self::Month => (1, 12),
            Self::DayOfWeek => (1, 7),
        }
    }

    fn allows_question(self) -> bool {
        matches!(self, Self::DayOfMonth | Self::DayOfWeek)
    }

    fn parse_atom(self, token: &str) -> Result<u32, String> {
        let token = token.trim();
        if token.is_empty() {
            return Err(format!("empty value in {} field", self.name()));
        }
        if self == Self::Month {
            const MONTHS: [&str; 12] = [
                "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
            ];
            if let Some(pos) = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(token)) {
                return Ok(pos as u32 + 1);
            }
        }
        if self == Self::DayOfWeek {
            const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
            if let Some(pos) = DAYS.iter().position(|d| d.eq_ignore_ascii_case(token)) {
                return Ok(pos as u32 + 1);
            }
        }
        let value: u32 = token
            .parse()
            .map_err(|_| format!("invalid {} value '{token}'", self.name()))?;
        // Lenient Sunday alias for Unix-style 0; Quartz uses 1=SUN..7=SAT.
        if self == Self::DayOfWeek && value == 0 {
            return Ok(1);
        }
        let (min, max) = self.bounds();
        if value < min || value > max {
            return Err(format!(
                "{} value {value} out of range {min}-{max}",
                self.name()
            ));
        }
        Ok(value)
    }
}

#[derive(Debug, Clone)]
struct CronField {
    values: Vec<u32>,
    wildcard: bool,
}

impl CronField {
    fn contains(&self, value: u32) -> bool {
        self.values.binary_search(&value).is_ok()
    }
}

fn parse_cron_field(expr: &str, kind: FieldKind) -> Result<CronField, String> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Err(format!("{} field is empty", kind.name()));
    }
    let (min, max) = kind.bounds();
    if expr == "?" {
        if !kind.allows_question() {
            return Err(format!("'?' is not allowed in the {} field", kind.name()));
        }
        let values: Vec<u32> = (min..=max).collect();
        return Ok(CronField {
            values: if kind == FieldKind::DayOfWeek {
                values.into_iter().map(|v| v - 1).collect()
            } else {
                values
            },
            wildcard: true,
        });
    }
    if expr.contains('?') {
        return Err(format!("misplaced '?' in {} field '{expr}'", kind.name()));
    }
    let wildcard = matches!(expr, "*" | "*/1");
    let mut raw_values = BTreeSet::new();
    for part in expr.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty list item in {} field '{expr}'", kind.name()));
        }
        let (base, step) = match part.split_once('/') {
            Some((base, step)) => {
                let step: u32 = step
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid step in {} field '{part}'", kind.name()))?;
                if step == 0 {
                    return Err(format!(
                        "step must be > 0 in {} field '{part}'",
                        kind.name()
                    ));
                }
                (base.trim(), step)
            }
            None => (part, 1),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let start = kind.parse_atom(a)?;
            let end = kind.parse_atom(b)?;
            if start > end {
                return Err(format!(
                    "range start > end in {} field '{base}'",
                    kind.name()
                ));
            }
            (start, end)
        } else {
            let value = kind.parse_atom(base)?;
            if part.contains('/') {
                (value, max)
            } else {
                (value, value)
            }
        };
        let mut value = start;
        while value <= end {
            raw_values.insert(value);
            match value.checked_add(step) {
                Some(next) => value = next,
                None => break,
            }
        }
    }
    if raw_values.is_empty() {
        return Err(format!("{} field '{expr}' matches no values", kind.name()));
    }
    let values: Vec<u32> = if kind == FieldKind::DayOfWeek {
        raw_values.into_iter().map(|v| v - 1).collect()
    } else {
        raw_values.into_iter().collect()
    };
    Ok(CronField { values, wildcard })
}

/// Quartz-compatible 6-field cron expression
/// (`seconds minutes hours day-of-month month day-of-week`).
#[derive(Debug, Clone)]
pub struct CronSchedule {
    expression: String,
    seconds: CronField,
    minutes: CronField,
    hours: CronField,
    days_of_month: CronField,
    months: CronField,
    days_of_week: CronField,
}

const MAX_CRON_SEARCH_DAYS: u64 = 366 * 8;

impl CronSchedule {
    pub fn parse(expression: &str) -> Result<Self, String> {
        let parts: Vec<&str> = expression.split_whitespace().collect();
        if parts.len() != 6 {
            return Err(format!(
                "expected 6 cron fields (seconds minutes hours day-of-month month day-of-week), got {} in '{expression}'",
                parts.len()
            ));
        }
        // Quartz requires exactly one of day-of-month / day-of-week to be '?';
        // specifying both (or neither) is rejected by CronExpression.
        let dom_no_spec = parts[3].trim() == "?";
        let dow_no_spec = parts[5].trim() == "?";
        if dom_no_spec == dow_no_spec {
            return Err(
                "Support for specifying both a day-of-week AND a day-of-month parameter is not implemented."
                    .to_string(),
            );
        }
        Ok(Self {
            expression: expression.trim().to_string(),
            seconds: parse_cron_field(parts[0], FieldKind::Second)?,
            minutes: parse_cron_field(parts[1], FieldKind::Minute)?,
            hours: parse_cron_field(parts[2], FieldKind::Hour)?,
            days_of_month: parse_cron_field(parts[3], FieldKind::DayOfMonth)?,
            months: parse_cron_field(parts[4], FieldKind::Month)?,
            days_of_week: parse_cron_field(parts[5], FieldKind::DayOfWeek)?,
        })
    }

    pub fn expression(&self) -> &str {
        &self.expression
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        if !self.months.contains(date.month()) {
            return false;
        }
        let dom_ok = self.days_of_month.wildcard || self.days_of_month.contains(date.day());
        let weekday = date.weekday().num_days_from_sunday();
        let dow_ok = self.days_of_week.wildcard || self.days_of_week.contains(weekday);
        if self.days_of_month.wildcard && self.days_of_week.wildcard {
            true
        } else if self.days_of_month.wildcard {
            dow_ok
        } else if self.days_of_week.wildcard {
            dom_ok
        } else {
            dom_ok && dow_ok
        }
    }

    /// Next occurrence strictly after `after` in the timezone of `after`.
    pub fn next_after<Tz>(&self, after: DateTime<Tz>) -> Option<DateTime<Tz>>
    where
        Tz: TimeZone + Clone,
        Tz::Offset: Display,
    {
        let tz = after.timezone();
        let start_date = after.date_naive();
        for day_offset in 0..=MAX_CRON_SEARCH_DAYS {
            let Some(date) = start_date.checked_add_days(Days::new(day_offset)) else {
                break;
            };
            if !self.day_matches(date) {
                continue;
            }
            for &hour in &self.hours.values {
                for &minute in &self.minutes.values {
                    for &second in &self.seconds.values {
                        let result = tz.with_ymd_and_hms(
                            date.year(),
                            date.month(),
                            date.day(),
                            hour,
                            minute,
                            second,
                        );
                        let picked = match result {
                            LocalResult::Single(dt) => {
                                if dt > after {
                                    Some(dt)
                                } else {
                                    None
                                }
                            }
                            LocalResult::Ambiguous(earliest, latest) => {
                                if earliest > after {
                                    Some(earliest)
                                } else if latest > after {
                                    Some(latest)
                                } else {
                                    None
                                }
                            }
                            LocalResult::None => None,
                        };
                        if let Some(dt) = picked {
                            return Some(dt);
                        }
                    }
                }
            }
        }
        None
    }
}

/// `SyncService.scheduledSync` schedule resolution: env override (if set),
/// otherwise Java's `sync.schedule` default `0 0 3 * * ?`. The UI's
/// `Settings.syncSchedule` values are intentionally not consulted (Java quirk).
pub fn configured_sync_schedule(raw_env: Option<&str>) -> Result<Option<CronSchedule>, String> {
    let expression = raw_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SYNC_SCHEDULE);
    if expression.eq_ignore_ascii_case("manual") || expression.eq_ignore_ascii_case("disabled") {
        return Ok(None);
    }
    CronSchedule::parse(expression).map(Some)
}

/// First non-empty environment variable among `names`.
pub fn env_first(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(value) = std::env::var(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------- generic loops

fn spawn_fixed_loop<F, Fut>(every: Duration, mut job: F) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let every = every.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticker.tick().await; // consume immediate first tick (first run after one interval)
        loop {
            ticker.tick().await;
            job().await;
        }
    })
}

fn spawn_cron_loop<F, Fut>(schedule: CronSchedule, mut job: F) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let now = Local::now();
            let Some(next) = schedule.next_after(now) else {
                warn!(
                    "Scheduled task {} has no upcoming occurrence; stopping",
                    schedule.expression()
                );
                break;
            };
            let delay = next
                .signed_duration_since(Local::now())
                .to_std()
                .unwrap_or(Duration::from_millis(1))
                .max(Duration::from_millis(1));
            tokio::time::sleep(delay).await;
            job().await;
        }
    })
}

// ---------------------------------------------------------------- scheduled sync

/// `SyncService.scheduledSync`: load settings, return silently when sync is
/// disabled, otherwise log and run an `ALL` sync (limit 0). The in-progress
/// guard lives inside `SyncService::sync_all_servers`.
pub async fn run_scheduled_sync_once(state: &AppState) {
    let settings = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            error!("[Sync] Scheduled sync could not load settings: {}", e);
            return;
        }
    };
    if !settings.sync_enabled.unwrap_or(false) {
        return;
    }
    info!("[Sync] Scheduled sync triggered");
    state.sync.sync_all_servers(state, "ALL", 0).await;
}

pub fn spawn_scheduled_sync(state: AppState) -> JoinHandle<()> {
    let raw = env_first(ENV_SYNC_SCHEDULE_NAMES);
    match configured_sync_schedule(raw.as_deref()) {
        Ok(Some(schedule)) => {
            debug!("[Sync] scheduled sync cron: {}", schedule.expression());
            spawn_cron_loop(schedule, move || {
                let state = state.clone();
                async move { run_scheduled_sync_once(&state).await }
            })
        }
        Ok(None) => {
            info!("[Sync] Scheduled sync disabled by schedule 'manual'");
            tokio::spawn(async {})
        }
        Err(e) => {
            error!(
                "[Sync] Invalid sync schedule '{}': {}",
                raw.as_deref().unwrap_or(DEFAULT_SYNC_SCHEDULE),
                e
            );
            tokio::spawn(async {})
        }
    }
}

// ---------------------------------------------------------------- season metadata

/// `SeasonMetadataWorker.refreshStaleSeasons`: refresh at most 8 due seasons.
pub async fn run_season_metadata_refresh_once(state: &AppState) {
    let refreshed = state.tmdb.refresh_due(state, 8).await;
    if refreshed > 0 {
        info!("[SeasonCache] refreshed {} stale season(s)", refreshed);
    }
}

pub fn spawn_season_metadata_refresh(state: AppState) -> JoinHandle<()> {
    spawn_fixed_loop(
        Duration::from_secs(SEASON_REFRESH_INTERVAL_SECS),
        move || {
            let state = state.clone();
            async move { run_season_metadata_refresh_once(&state).await }
        },
    )
}

// ---------------------------------------------------------------- xtream sessions

pub async fn run_xtream_stale_sessions_once(state: &AppState) {
    crate::xtream_session::close_stale_sessions(&state.video_db).await;
}

pub fn spawn_xtream_stale_sessions(state: AppState) -> JoinHandle<()> {
    spawn_fixed_loop(Duration::from_secs(XTREAM_STALE_INTERVAL_SECS), move || {
        let state = state.clone();
        async move { run_xtream_stale_sessions_once(&state).await }
    })
}

pub async fn run_xtream_prune_sessions_once(state: &AppState) {
    crate::xtream_session::prune_expired_sessions(&state.video_db).await;
}

pub fn spawn_xtream_prune_sessions(state: AppState) -> JoinHandle<()> {
    spawn_fixed_loop(Duration::from_secs(XTREAM_PRUNE_INTERVAL_SECS), move || {
        let state = state.clone();
        async move { run_xtream_prune_sessions_once(&state).await }
    })
}

// ---------------------------------------------------------------- login sessions

pub fn session_cleanup_cutoff(now: DateTime<Utc>, timeout_secs: i64) -> String {
    (now - chrono::Duration::seconds(timeout_secs.max(0)))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `SessionService.cleanupExpiredSessions` (every 6h): delete active sessions
/// whose `last_activity` is older than the 30-day session timeout.
pub async fn run_session_cleanup_once(state: &AppState) {
    let cutoff = session_cleanup_cutoff(Utc::now(), state.config.session_timeout_secs);
    match repo::cleanup_expired_sessions(&state.settings, &cutoff).await {
        Ok(deleted) => {
            if deleted > 0 {
                info!("Cleaned up {} expired sessions", deleted);
            }
        }
        Err(e) => error!("Session cleanup failed: {}", e),
    }
}

pub fn spawn_session_cleanup(state: AppState) -> JoinHandle<()> {
    spawn_fixed_loop(
        Duration::from_secs(SESSION_CLEANUP_INTERVAL_SECS),
        move || {
            let state = state.clone();
            async move { run_session_cleanup_once(&state).await }
        },
    )
}

// ---------------------------------------------------------------- daily standardization

/// `RenameQueueProcessor.scheduledStandardization` (daily 03:00 local).
pub async fn run_daily_standardization_once(state: &AppState) {
    info!("Running scheduled daily asset standardization");
    state.standardize.enqueue_all(&state.video_db).await;
}

pub fn spawn_daily_standardization(state: AppState) -> JoinHandle<()> {
    match CronSchedule::parse(DAILY_STANDARDIZATION_CRON) {
        Ok(schedule) => spawn_cron_loop(schedule, move || {
            let state = state.clone();
            async move { run_daily_standardization_once(&state).await }
        }),
        Err(e) => {
            error!(
                "Could not parse daily standardization cron '{}': {}",
                DAILY_STANDARDIZATION_CRON, e
            );
            tokio::spawn(async {})
        }
    }
}

// ---------------------------------------------------------------- scheduled stream check

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_CONCURRENT_PROBES: usize = 32;

fn parse_channel_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

/// `StreamCheckerService.scheduledCheck` filter: `lastChecked IS NULL OR
/// lastChecked < now - 6h`. Unparseable timestamps are treated as due.
pub fn is_stream_check_due(last_checked: Option<&str>, now: DateTime<Utc>) -> bool {
    let Some(raw) = last_checked.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    match parse_channel_timestamp(raw) {
        Some(ts) => ts < now - chrono::Duration::hours(STREAM_RECHECK_HOURS),
        None => true,
    }
}

fn auto_stream_check_threads() -> i64 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    (cores / 2).max(2)
}

fn resolve_stream_check_threads(configured: Option<i64>) -> i64 {
    match configured {
        None | Some(0) => auto_stream_check_threads(),
        Some(n) if n < 0 => 0,
        Some(n) => n,
    }
}

async fn stream_check_disabled(state: &AppState) -> bool {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => resolve_stream_check_threads(s.stream_check_threads) <= 0,
        Err(e) => {
            warn!(
                "Stream checker: could not load settings; using auto thread size: {}",
                e
            );
            false
        }
    }
}

enum ScheduledProbe {
    Status(&'static str),
    Retry,
    NetworkError,
}

async fn scheduled_probe(
    client: &reqwest::Client,
    url: &str,
    method: Method,
    range: Option<&str>,
) -> ScheduledProbe {
    if reqwest::Url::parse(url).is_err() {
        return ScheduledProbe::Status("dead");
    }
    let mut req = if method == Method::HEAD {
        client.head(url)
    } else {
        client.get(url)
    };
    if let Some(range) = range {
        req = req.header(reqwest::header::RANGE, range);
    }
    match req.send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            // Live streams never reach EOF: read nothing, close immediately.
            drop(resp);
            match code {
                200 | 206 => ScheduledProbe::Status("working"),
                403 | 404 | 410 => ScheduledProbe::Status("dead"),
                _ => ScheduledProbe::Retry,
            }
        }
        Err(e) => {
            // Strip the URL: IPTV stream URLs can embed credentials.
            debug!("[StreamChecker] probe network error: {}", e.without_url());
            ScheduledProbe::NetworkError
        }
    }
}

async fn scheduled_check_url(client: &reqwest::Client, url: &str) -> Option<&'static str> {
    let url = url.trim();
    if url.is_empty() {
        return Some("dead");
    }
    let head = scheduled_probe(client, url, Method::HEAD, None).await;
    let status = match head {
        ScheduledProbe::Retry => {
            scheduled_probe(client, url, Method::GET, Some("bytes=0-255")).await
        }
        other => other,
    };
    match status {
        ScheduledProbe::Status(s) => Some(s),
        ScheduledProbe::Retry | ScheduledProbe::NetworkError => {
            if reqwest::Url::parse(url).is_err() {
                Some("dead")
            } else {
                None
            }
        }
    }
}

async fn scheduled_probe_channel(
    state: &AppState,
    client: &reqwest::Client,
    ch: &LiveChannelRow,
) -> &'static str {
    let url = ch.stream_url.as_deref().unwrap_or("");
    let mut status = if url.trim().is_empty() {
        Some("dead")
    } else {
        scheduled_check_url(client, url).await
    };
    if status.is_none() {
        tokio::time::sleep(RETRY_DELAY).await;
        status = if url.trim().is_empty() {
            Some("dead")
        } else {
            scheduled_check_url(client, url).await
        };
    }
    let Some(st) = status else {
        if let Err(e) = iptv_repo::touch_channel_last_checked(&state.video_db, ch.id).await {
            warn!(
                "[StreamChecker] Could not bump lastChecked for channel {}: {}",
                ch.id, e
            );
        }
        return "unchecked";
    };
    let was_visible = ch.stream_status.as_deref() != Some("dead");
    let now_visible = st != "dead";
    if let Err(e) = iptv_repo::update_channel_status(&state.video_db, ch.id, st).await {
        warn!(
            "[StreamChecker] Could not store stream status '{}' for channel {}: {}",
            st, ch.id, e
        );
        return "unchecked";
    }
    if was_visible != now_visible {
        live_groups::invalidate_categories();
    }
    st
}

/// `StreamCheckerService.scheduledCheck`: probe only channels whose
/// `lastChecked` is null or older than 6 hours, with at most 32 probes in flight.
pub async fn run_scheduled_stream_check_once(state: &AppState) {
    let channels = match iptv_repo::find_all_channels(&state.video_db).await {
        Ok(c) => c,
        Err(e) => {
            error!("Stream checker: could not load channels: {}", e);
            return;
        }
    };
    let now = Utc::now();
    let due: Vec<LiveChannelRow> = channels
        .into_iter()
        .filter(|ch| is_stream_check_due(ch.last_checked.as_deref(), now))
        .collect();
    if due.is_empty() {
        return;
    }
    info!("Stream checker: checking {} channels", due.len());
    if stream_check_disabled(state).await {
        info!(
            "Stream checker: disabled in system settings (streamCheckThreads), skipping {} channels",
            due.len()
        );
        return;
    }
    let client = match reqwest::Client::builder()
        .connect_timeout(CHECK_TIMEOUT)
        .timeout(CHECK_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(10))
        // Probes hit tens of thousands of mostly unique channel URLs; retaining
        // idle keep-alive sockets can exhaust the process FD limit.
        .pool_max_idle_per_host(0)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            error!("Stream checker: could not build HTTP client: {}", e);
            return;
        }
    };
    let total = due.len();
    let started = std::time::Instant::now();
    let mut working = 0usize;
    let mut dead = 0usize;
    let mut unchecked = 0usize;
    let mut processed = 0usize;
    let owned_state = state.clone();
    let mut stream = stream::iter(due.into_iter().map(move |ch| {
        let state = owned_state.clone();
        let client = client.clone();
        async move { scheduled_probe_channel(&state, &client, &ch).await }
    }))
    .buffer_unordered(MAX_CONCURRENT_PROBES);
    while let Some(status) = stream.next().await {
        match status {
            "working" => working += 1,
            "dead" => dead += 1,
            _ => unchecked += 1,
        }
        processed += 1;
        if processed.is_multiple_of(100) {
            info!(
                "Stream check: processed {} / {} channels...",
                processed, total
            );
        }
    }
    let elapsed = started.elapsed().as_secs();
    info!(
        "Stream check completed in {}s - {} working, {} dead, {} unchecked out of {}",
        elapsed, working, dead, unchecked, total
    );
}

pub fn spawn_scheduled_stream_check(state: AppState) -> JoinHandle<()> {
    match CronSchedule::parse(STREAM_CHECK_CRON) {
        Ok(schedule) => spawn_cron_loop(schedule, move || {
            let state = state.clone();
            async move { run_scheduled_stream_check_once(&state).await }
        }),
        Err(e) => {
            error!(
                "Could not parse stream checker cron '{}': {}",
                STREAM_CHECK_CRON, e
            );
            tokio::spawn(async {})
        }
    }
}

// ---------------------------------------------------------------- startup bundle

/// Spawn all periodic jobs implemented in this module plus the listening
/// presence and network sampler loops. `MetadataEnrichmentWorker` is spawned
/// separately via `metadata_enrichment_worker::spawn_worker`.
pub fn spawn_all(state: &AppState) -> Vec<JoinHandle<()>> {
    vec![
        spawn_scheduled_sync(state.clone()),
        spawn_season_metadata_refresh(state.clone()),
        spawn_xtream_stale_sessions(state.clone()),
        spawn_xtream_prune_sessions(state.clone()),
        spawn_session_cleanup(state.clone()),
        spawn_daily_standardization(state.clone()),
        spawn_scheduled_stream_check(state.clone()),
        crate::listening_presence::spawn(state.clone()),
        crate::network_stats::spawn(),
        crate::weekly_import::spawn(state.clone()),
        crate::video_optimizer::spawn(state.clone()),
    ]
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn parses_every_durations() {
        assert_eq!(
            parse_every_duration("60s").unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(
            parse_every_duration("30m").unwrap(),
            Duration::from_secs(1800)
        );
        assert_eq!(
            parse_every_duration("12h").unwrap(),
            Duration::from_secs(43200)
        );
        assert_eq!(
            parse_every_duration("5m").unwrap(),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_every_duration("1h30m").unwrap(),
            Duration::from_secs(5400)
        );
        assert_eq!(
            parse_every_duration("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(
            parse_every_duration("PT60S").unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(parse_every_duration("60").unwrap(), Duration::from_secs(60));
        assert!(parse_every_duration("").is_err());
        assert!(parse_every_duration("nonsense").is_err());
        assert!(parse_every_duration("5x").is_err());
    }

    #[test]
    fn parses_default_sync_cron_and_computes_next_daily_3am() {
        let schedule = CronSchedule::parse(DEFAULT_SYNC_SCHEDULE).unwrap();
        let after = Utc.with_ymd_and_hms(2026, 1, 1, 2, 0, 0).unwrap();
        let next = schedule.next_after(after).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 1, 1, 3, 0, 0).unwrap());
        let after_3 = Utc.with_ymd_and_hms(2026, 1, 1, 3, 0, 0).unwrap();
        let next2 = schedule.next_after(after_3).unwrap();
        assert_eq!(next2, Utc.with_ymd_and_hms(2026, 1, 2, 3, 0, 0).unwrap());
    }

    #[test]
    fn cron_steps_lists_ranges_and_names() {
        let step = CronSchedule::parse("0 */15 * * * ?").unwrap();
        let after = Utc.with_ymd_and_hms(2026, 5, 10, 10, 7, 30).unwrap();
        assert_eq!(
            step.next_after(after).unwrap(),
            Utc.with_ymd_and_hms(2026, 5, 10, 10, 15, 0).unwrap()
        );

        // Every 6 hours (stream checker cron).
        let six = CronSchedule::parse(STREAM_CHECK_CRON).unwrap();
        let after = Utc.with_ymd_and_hms(2026, 5, 10, 6, 30, 0).unwrap();
        assert_eq!(
            six.next_after(after).unwrap(),
            Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap()
        );

        // Day-of-week names: Monday-Friday at 03:00, starting Saturday.
        let weekdays = CronSchedule::parse("0 0 3 ? * MON-FRI").unwrap();
        let saturday = Utc.with_ymd_and_hms(2026, 5, 9, 4, 0, 0).unwrap();
        assert_eq!(
            weekdays.next_after(saturday).unwrap(),
            Utc.with_ymd_and_hms(2026, 5, 11, 3, 0, 0).unwrap()
        );

        // Month names + day-of-month list.
        let schedule = CronSchedule::parse("30 15 10 1,15 JAN-MAR ?").unwrap();
        let after = Utc.with_ymd_and_hms(2026, 1, 10, 0, 0, 0).unwrap();
        assert_eq!(
            schedule.next_after(after).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 15, 10, 15, 30).unwrap()
        );
    }

    #[test]
    fn cron_quartz_day_of_week_numbers() {
        // Quartz 1=SUN, 2=MON ... 7=SAT. 2 = Monday.
        let mondays = CronSchedule::parse("0 0 0 ? * 2").unwrap();
        let after = Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap(); // Sunday
        assert_eq!(
            mondays.next_after(after).unwrap(),
            Utc.with_ymd_and_hms(2026, 5, 11, 0, 0, 0).unwrap()
        );
        // Sunday 0 alias accepted.
        let sundays = CronSchedule::parse("0 0 0 ? * 0").unwrap();
        assert_eq!(
            sundays.next_after(after).unwrap(),
            Utc.with_ymd_and_hms(2026, 5, 17, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn cron_rejects_invalid_expressions() {
        assert!(CronSchedule::parse("0 0 3 * *").is_err()); // 5 fields
        assert!(CronSchedule::parse("0 0 3 * * ? extra").is_err());
        assert!(CronSchedule::parse("60 0 3 * * ?").is_err());
        assert!(CronSchedule::parse("0 0 3 ? * ?").is_err()); // ? in month not allowed
        assert!(CronSchedule::parse("0 0 3 * * ?/2").is_err());
        assert!(CronSchedule::parse("0 0 3 * * */0").is_err());
        assert!(CronSchedule::parse("0 0 3 * * FOO").is_err());
        assert!(CronSchedule::parse("0 0 3 * * ?").is_ok());
    }

    #[test]
    fn sync_schedule_resolution_preserves_java_property_default() {
        let default = configured_sync_schedule(None).unwrap().unwrap();
        assert_eq!(default.expression(), "0 0 3 * * ?");
        let blank = configured_sync_schedule(Some("   ")).unwrap().unwrap();
        assert_eq!(blank.expression(), "0 0 3 * * ?");
        let manual = configured_sync_schedule(Some("manual")).unwrap();
        assert!(manual.is_none());
        let custom = configured_sync_schedule(Some("0 30 4 * * ?"))
            .unwrap()
            .unwrap();
        assert_eq!(custom.expression(), "0 30 4 * * ?");
        assert!(configured_sync_schedule(Some("not a cron")).is_err());
    }

    #[test]
    fn session_cleanup_cutoff_subtracts_timeout() {
        let now = Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap();
        let cutoff = session_cleanup_cutoff(now, 30 * 24 * 60 * 60);
        assert_eq!(cutoff, "2026-04-10T12:00:00.000Z");
        let clamped = session_cleanup_cutoff(now, -5);
        assert_eq!(clamped, "2026-05-10T12:00:00.000Z");
    }

    #[test]
    fn stream_check_due_uses_null_or_older_than_six_hours() {
        let now = Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap();
        assert!(is_stream_check_due(None, now));
        assert!(is_stream_check_due(Some(""), now));
        // 6h ago exactly: not due (Java strict `< cutoff`).
        assert!(!is_stream_check_due(Some("2026-05-10 06:00:00"), now));
        assert!(is_stream_check_due(Some("2026-05-10 05:59:59"), now));
        assert!(!is_stream_check_due(Some("2026-05-10T08:00:00.000Z"), now));
        assert!(is_stream_check_due(Some("2026-05-09T12:00:00.000Z"), now));
        assert!(is_stream_check_due(Some("not-a-timestamp"), now));
    }

    #[test]
    fn stream_check_thread_resolution_matches_java_tri_state() {
        assert_eq!(resolve_stream_check_threads(Some(-1)), 0);
        assert_eq!(resolve_stream_check_threads(Some(4)), 4);
        assert!(resolve_stream_check_threads(Some(0)) >= 2);
        assert!(resolve_stream_check_threads(None) >= 2);
    }
}
