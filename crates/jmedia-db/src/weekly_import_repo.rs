//! Persistence for the weekly automatic music import job.
//!
//! The job itself is global (it imports into the shared music library); all
//! state lives in the music database alongside the library tables.

use sqlx::{FromRow, SqlitePool};

use crate::music_repo::now_local_iso;

pub const WEEKLY_COUNT_MIN: i64 = 5;
pub const WEEKLY_COUNT_MAX: i64 = 15;
pub const WEEKLY_COUNT_DEFAULT: i64 = 10;

pub const RUN_STATUS_RUNNING: &str = "running";
pub const RUN_STATUS_COMPLETED: &str = "completed";
pub const RUN_STATUS_PARTIAL: &str = "partial";
pub const RUN_STATUS_FAILED: &str = "failed";
pub const RUN_STATUS_DEFERRED: &str = "deferred";

pub const ITEM_STATUS_IMPORTED: &str = "imported";
pub const ITEM_STATUS_ALREADY_EXISTS: &str = "already_exists";
pub const ITEM_STATUS_FAILED: &str = "failed";

#[derive(Debug, Clone, FromRow)]
pub struct WeeklyImportConfig {
    pub id: i64,
    pub enabled: bool,
    pub weekly_count: i64,
    pub randomize_count: bool,
    pub schedule_day: i64,
    pub schedule_hour: i64,
    pub schedule_minute: i64,
    pub catch_up: bool,
    pub updated_at: Option<String>,
}

impl Default for WeeklyImportConfig {
    fn default() -> Self {
        Self {
            id: 1,
            enabled: true,
            weekly_count: WEEKLY_COUNT_DEFAULT,
            randomize_count: false,
            schedule_day: 1,
            schedule_hour: 3,
            schedule_minute: 0,
            catch_up: true,
            updated_at: None,
        }
    }
}

impl WeeklyImportConfig {
    /// Clamp stored values to the supported ranges before use.
    pub fn normalized(mut self) -> Self {
        self.weekly_count = self.weekly_count.clamp(WEEKLY_COUNT_MIN, WEEKLY_COUNT_MAX);
        self.schedule_day = self.schedule_day.clamp(1, 7);
        self.schedule_hour = self.schedule_hour.clamp(0, 23);
        self.schedule_minute = self.schedule_minute.clamp(0, 59);
        self
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct WeeklyImportRun {
    pub id: i64,
    pub week_key: String,
    pub status: String,
    pub trigger_source: String,
    pub target_count: i64,
    pub imported_count: i64,
    pub failed_count: i64,
    pub attempts: i64,
    pub message: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub next_retry_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct WeeklyImportItem {
    pub id: i64,
    pub run_id: i64,
    pub position: i64,
    pub artist: String,
    pub title: String,
    pub query: String,
    pub deezer_track_id: Option<String>,
    pub status: String,
    pub song_id: Option<i64>,
    pub error: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

const CONFIG_SELECT: &str = "SELECT id, enabled, weekly_count, randomize_count, schedule_day, \
    schedule_hour, schedule_minute, catch_up, updated_at FROM weekly_import_config WHERE id = 1";

const RUN_SELECT_BY_WEEK: &str = "SELECT id, week_key, status, trigger_source, target_count, imported_count, \
    failed_count, attempts, message, created_at, started_at, finished_at, next_retry_at, updated_at \
    FROM weekly_import_run WHERE week_key = ?1";

const RUN_SELECT_BY_ID: &str = "SELECT id, week_key, status, trigger_source, target_count, imported_count, \
    failed_count, attempts, message, created_at, started_at, finished_at, next_retry_at, updated_at \
    FROM weekly_import_run WHERE id = ?1";

const RUN_SELECT_RECENT: &str = "SELECT id, week_key, status, trigger_source, target_count, imported_count, \
    failed_count, attempts, message, created_at, started_at, finished_at, next_retry_at, updated_at \
    FROM weekly_import_run ORDER BY id DESC LIMIT ?1";

const ITEM_SELECT_BY_RUN: &str = "SELECT id, run_id, position, artist, title, query, deezer_track_id, status, \
    song_id, error, created_at, finished_at FROM weekly_import_item \
    WHERE run_id = ?1 ORDER BY position ASC, id ASC";

pub async fn get_config(pool: &SqlitePool) -> Result<WeeklyImportConfig, sqlx::Error> {
    let now = now_local_iso();
    sqlx::query("INSERT OR IGNORE INTO weekly_import_config (id, updated_at) VALUES (1, ?1)")
        .bind(&now)
        .execute(pool)
        .await?;
    let cfg = sqlx::query_as::<_, WeeklyImportConfig>(CONFIG_SELECT)
        .fetch_one(pool)
        .await?;
    Ok(cfg.normalized())
}

pub async fn save_config(
    pool: &SqlitePool,
    config: &WeeklyImportConfig,
) -> Result<WeeklyImportConfig, sqlx::Error> {
    let now = now_local_iso();
    sqlx::query(
        "UPDATE weekly_import_config SET enabled = ?2, weekly_count = ?3, randomize_count = ?4, \
         schedule_day = ?5, schedule_hour = ?6, schedule_minute = ?7, catch_up = ?8, updated_at = ?9 \
         WHERE id = 1",
    )
    .bind(config.id)
    .bind(config.enabled)
    .bind(config.weekly_count)
    .bind(config.randomize_count)
    .bind(config.schedule_day)
    .bind(config.schedule_hour)
    .bind(config.schedule_minute)
    .bind(config.catch_up)
    .bind(&now)
    .execute(pool)
    .await?;
    get_config(pool).await
}

pub async fn find_run_by_week(
    pool: &SqlitePool,
    week_key: &str,
) -> Result<Option<WeeklyImportRun>, sqlx::Error> {
    sqlx::query_as::<_, WeeklyImportRun>(RUN_SELECT_BY_WEEK)
        .bind(week_key)
        .fetch_optional(pool)
        .await
}

pub async fn find_run_by_id(
    pool: &SqlitePool,
    run_id: i64,
) -> Result<Option<WeeklyImportRun>, sqlx::Error> {
    sqlx::query_as::<_, WeeklyImportRun>(RUN_SELECT_BY_ID)
        .bind(run_id)
        .fetch_optional(pool)
        .await
}

pub async fn list_recent_runs(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<WeeklyImportRun>, sqlx::Error> {
    sqlx::query_as::<_, WeeklyImportRun>(RUN_SELECT_RECENT)
        .bind(limit.clamp(1, 100))
        .fetch_all(pool)
        .await
}

pub async fn insert_run(
    pool: &SqlitePool,
    week_key: &str,
    trigger_source: &str,
    target_count: i64,
    now: &str,
) -> Result<WeeklyImportRun, sqlx::Error> {
    sqlx::query(
        "INSERT INTO weekly_import_run \
         (week_key, status, trigger_source, target_count, imported_count, failed_count, attempts, \
          created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, 0, 0, 0, ?5, ?5)",
    )
    .bind(week_key)
    .bind(RUN_STATUS_DEFERRED)
    .bind(trigger_source)
    .bind(target_count)
    .bind(now)
    .execute(pool)
    .await?;
    find_run_by_week(pool, week_key)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

/// Claim the run for one execution attempt.
pub async fn mark_run_running(
    pool: &SqlitePool,
    run_id: i64,
    trigger_source: &str,
    now: &str,
) -> Result<Option<WeeklyImportRun>, sqlx::Error> {
    sqlx::query(
        "UPDATE weekly_import_run SET status = ?2, trigger_source = ?3, attempts = attempts + 1, \
         started_at = ?4, finished_at = NULL, next_retry_at = NULL, message = NULL, updated_at = ?4 \
         WHERE id = ?1",
    )
    .bind(run_id)
    .bind(RUN_STATUS_RUNNING)
    .bind(trigger_source)
    .bind(now)
    .execute(pool)
    .await?;
    find_run_by_id(pool, run_id).await
}

/// Mark the run as waiting for a later retry without finalizing it.
pub async fn defer_run(
    pool: &SqlitePool,
    run_id: i64,
    message: &str,
    next_retry_at: &str,
    now: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE weekly_import_run SET status = ?2, message = ?3, next_retry_at = ?4, updated_at = ?5 \
         WHERE id = ?1",
    )
    .bind(run_id)
    .bind(RUN_STATUS_DEFERRED)
    .bind(message)
    .bind(next_retry_at)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Persist intermediate counts after an import batch before deferring a retry.
pub async fn finish_progress(
    pool: &SqlitePool,
    run_id: i64,
    imported_count: i64,
    failed_count: i64,
    message: &str,
    now: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE weekly_import_run SET imported_count = ?2, failed_count = ?3, message = ?4, \
         updated_at = ?5 WHERE id = ?1",
    )
    .bind(run_id)
    .bind(imported_count)
    .bind(failed_count)
    .bind(message)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Finalize the run with its accumulated counts.
#[allow(clippy::too_many_arguments)]
pub async fn finish_run(
    pool: &SqlitePool,
    run_id: i64,
    status: &str,
    target_count: i64,
    imported_count: i64,
    failed_count: i64,
    message: &str,
    now: &str,
) -> Result<Option<WeeklyImportRun>, sqlx::Error> {
    sqlx::query(
        "UPDATE weekly_import_run SET status = ?2, target_count = ?3, imported_count = ?4, \
         failed_count = ?5, message = ?6, finished_at = ?7, next_retry_at = NULL, updated_at = ?7 \
         WHERE id = ?1",
    )
    .bind(run_id)
    .bind(status)
    .bind(target_count)
    .bind(imported_count)
    .bind(failed_count)
    .bind(message)
    .bind(now)
    .execute(pool)
    .await?;
    find_run_by_id(pool, run_id).await
}

/// Startup recovery: a run left in `running` by a crash is retried later.
pub async fn recover_interrupted_runs(pool: &SqlitePool, now: &str) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE weekly_import_run SET status = ?1, message = 'Interrupted by restart; will retry', \
         next_retry_at = ?2, updated_at = ?2 WHERE status = ?3",
    )
    .bind(RUN_STATUS_DEFERRED)
    .bind(now)
    .bind(RUN_STATUS_RUNNING)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE weekly_import_item SET status = ?1, error = 'Interrupted by restart', finished_at = ?2 \
         WHERE status = 'importing'",
    )
    .bind(ITEM_STATUS_FAILED)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_item(
    pool: &SqlitePool,
    run_id: i64,
    position: i64,
    artist: &str,
    title: &str,
    query: &str,
    deezer_track_id: Option<&str>,
    status: &str,
    song_id: Option<i64>,
    error: Option<&str>,
    now: &str,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO weekly_import_item \
         (run_id, position, artist, title, query, deezer_track_id, status, song_id, error, created_at, finished_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
    )
    .bind(run_id)
    .bind(position)
    .bind(artist)
    .bind(title)
    .bind(query)
    .bind(deezer_track_id)
    .bind(status)
    .bind(song_id)
    .bind(error)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn list_items_for_run(
    pool: &SqlitePool,
    run_id: i64,
) -> Result<Vec<WeeklyImportItem>, sqlx::Error> {
    sqlx::query_as::<_, WeeklyImportItem>(ITEM_SELECT_BY_RUN)
        .bind(run_id)
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn memory_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open in-memory sqlite");
        crate::migrate(&pool).await.expect("run migrations");
        pool
    }

    #[tokio::test]
    async fn config_defaults_and_round_trip() {
        let pool = memory_pool().await;
        let cfg = get_config(&pool).await.expect("get default config");
        assert!(cfg.enabled);
        assert_eq!(cfg.weekly_count, WEEKLY_COUNT_DEFAULT);
        assert!(!cfg.randomize_count);
        assert_eq!(cfg.schedule_day, 1);
        assert_eq!(cfg.schedule_hour, 3);
        assert_eq!(cfg.schedule_minute, 0);
        assert!(cfg.catch_up);

        let updated = save_config(
            &pool,
            &WeeklyImportConfig {
                enabled: false,
                weekly_count: 15,
                randomize_count: true,
                schedule_day: 5,
                schedule_hour: 22,
                schedule_minute: 45,
                catch_up: false,
                ..cfg
            },
        )
        .await
        .expect("save config");
        assert!(!updated.enabled);
        assert_eq!(updated.weekly_count, 15);
        assert!(updated.randomize_count);
        assert_eq!(updated.schedule_day, 5);
        assert_eq!(updated.schedule_hour, 22);
        assert_eq!(updated.schedule_minute, 45);
        assert!(!updated.catch_up);
    }

    #[tokio::test]
    async fn run_lifecycle_and_recovery() {
        let pool = memory_pool().await;
        let now = "2026-12-21T03:00:00.000";
        let run = insert_run(&pool, "2026-W52", "scheduled", 10, now)
            .await
            .expect("insert run");
        assert_eq!(run.status, RUN_STATUS_DEFERRED);
        assert_eq!(run.attempts, 0);

        let running = mark_run_running(&pool, run.id, "scheduled", now)
            .await
            .expect("mark running")
            .expect("run exists");
        assert_eq!(running.status, RUN_STATUS_RUNNING);
        assert_eq!(running.attempts, 1);

        // Simulate a crash leaving the run "running"; startup recovery defers it.
        let recovered = recover_interrupted_runs(&pool, "2026-12-21T03:05:00.000")
            .await
            .expect("recover");
        assert_eq!(recovered, 1);
        let after_recovery = find_run_by_id(&pool, run.id)
            .await
            .expect("find run")
            .expect("run exists");
        assert_eq!(after_recovery.status, RUN_STATUS_DEFERRED);
        assert_eq!(
            after_recovery.next_retry_at.as_deref(),
            Some("2026-12-21T03:05:00.000")
        );

        insert_item(
            &pool,
            run.id,
            0,
            "Justice",
            "D.A.N.C.E.",
            "Justice - D.A.N.C.E.",
            Some("3"),
            ITEM_STATUS_IMPORTED,
            Some(42),
            None,
            now,
        )
        .await
        .expect("insert item");
        insert_item(
            &pool,
            run.id,
            1,
            "Kavinsky",
            "Nightcall",
            "Kavinsky - Nightcall",
            Some("6"),
            ITEM_STATUS_FAILED,
            None,
            Some("download failed"),
            now,
        )
        .await
        .expect("insert failed item");

        finish_progress(&pool, run.id, 6, 1, "partial progress", now)
            .await
            .expect("finish progress");
        defer_run(&pool, run.id, "will retry", "2026-12-21T03:35:00.000", now)
            .await
            .expect("defer");
        let deferred = find_run_by_week(&pool, "2026-W52")
            .await
            .expect("find by week")
            .expect("run exists");
        assert_eq!(deferred.status, RUN_STATUS_DEFERRED);
        assert_eq!(deferred.imported_count, 6);
        assert_eq!(deferred.failed_count, 1);

        let finished = finish_run(
            &pool,
            run.id,
            RUN_STATUS_COMPLETED,
            10,
            10,
            1,
            "done",
            "2026-12-21T04:00:00.000",
        )
        .await
        .expect("finish run")
        .expect("run exists");
        assert_eq!(finished.status, RUN_STATUS_COMPLETED);
        assert_eq!(finished.imported_count, 10);
        assert!(finished.finished_at.is_some());

        let items = list_items_for_run(&pool, run.id).await.expect("list items");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].status, ITEM_STATUS_IMPORTED);
        assert_eq!(items[0].song_id, Some(42));
        assert_eq!(items[1].status, ITEM_STATUS_FAILED);
        assert_eq!(items[1].error.as_deref(), Some("download failed"));

        let recent = list_recent_runs(&pool, 5).await.expect("recent runs");
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].week_key, "2026-W52");
    }
}
