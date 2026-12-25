//! Persistence and inventory queries for the video library optimizer.
//!
//! Config is a single row (`id = 1`), jobs are durable queue/history rows.
//! Inventory/summary queries aggregate directly from the existing `video`
//! table (`file_size` / `size`), so no separate storage accounting table is
//! needed.

use sqlx::{FromRow, SqlitePool};

pub const JOB_STATUS_QUEUED: &str = "queued";
pub const JOB_STATUS_RUNNING: &str = "running";
pub const JOB_STATUS_VERIFYING: &str = "verifying";
pub const JOB_STATUS_COMPLETED: &str = "completed";
pub const JOB_STATUS_FAILED: &str = "failed";
pub const JOB_STATUS_SKIPPED: &str = "skipped";

pub const TRIGGER_AUTO: &str = "auto";
pub const TRIGGER_MANUAL: &str = "manual";

pub const DEFAULT_PRESET: &str = "balanced";
pub const DEFAULT_MIN_SAVINGS_PERCENT: i64 = 5;
pub const DEFAULT_MIN_SAVINGS_BYTES: i64 = 25 * 1024 * 1024;

fn now_iso(now: Option<&str>) -> String {
    now.map(str::to_string)
        .unwrap_or_else(crate::music_repo::now_local_iso)
}

#[derive(Debug, Clone, FromRow)]
pub struct VideoOptimizationConfig {
    pub id: i64,
    pub enabled: bool,
    pub preset: String,
    pub min_savings_percent: i64,
    pub updated_at: Option<String>,
}

impl Default for VideoOptimizationConfig {
    fn default() -> Self {
        Self {
            id: 1,
            enabled: false,
            preset: DEFAULT_PRESET.to_string(),
            min_savings_percent: DEFAULT_MIN_SAVINGS_PERCENT,
            updated_at: None,
        }
    }
}

impl VideoOptimizationConfig {
    pub fn normalized(mut self) -> Self {
        self.id = 1;
        self.preset = self.preset.trim().to_lowercase();
        if self.preset.is_empty() {
            self.preset = DEFAULT_PRESET.to_string();
        }
        self.min_savings_percent = self.min_savings_percent.clamp(0, 90);
        self
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct VideoOptimizationJob {
    pub id: i64,
    pub video_id: i64,
    pub series_title: Option<String>,
    pub title: Option<String>,
    pub trigger_source: String,
    pub preset: String,
    pub status: String,
    pub conversion_job_id: Option<String>,
    pub source_path: Option<String>,
    pub output_path: Option<String>,
    pub temp_path: Option<String>,
    pub source_size: i64,
    pub output_size: i64,
    pub saved_bytes: i64,
    pub error_message: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, FromRow)]
pub struct OptimizationQueueCounts {
    pub queued: i64,
    pub auto_queued: i64,
    pub manual_queued: i64,
    pub running: i64,
    pub verifying: i64,
    pub completed: i64,
    pub failed: i64,
    pub skipped: i64,
}

#[derive(Debug, Clone, Default, FromRow)]
pub struct LibraryOptimizationSummary {
    pub total_videos: i64,
    pub total_bytes: i64,
    pub eligible_videos: i64,
    pub eligible_bytes: i64,
    pub estimated_savings_bytes: i64,
    pub already_efficient_videos: i64,
    pub already_efficient_bytes: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct SeriesOptimizationStorageRow {
    pub series_title: String,
    pub episode_count: i64,
    pub total_bytes: i64,
    pub eligible_count: i64,
    pub eligible_bytes: i64,
    pub estimated_savings_bytes: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct MovieOptimizationStorageRow {
    pub id: i64,
    pub title: Option<String>,
    pub release_year: Option<i64>,
    pub filename: Option<String>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub resolution: Option<String>,
    pub duration: i64,
    pub bitrate: i64,
    pub size_bytes: i64,
    pub eligible: bool,
    pub estimated_savings_bytes: i64,
    pub job_status: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct OptimizationCandidateRow {
    pub id: i64,
    pub path: Option<String>,
    pub filename: Option<String>,
    pub title: Option<String>,
    pub series_title: Option<String>,
    #[sqlx(rename = "video_type")]
    pub video_type: Option<String>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub duration: i64,
    pub bitrate: i64,
    pub file_size: i64,
    pub size: i64,
    pub resolution: Option<String>,
    pub audio_codec: Option<String>,
    pub has_subtitles: bool,
    pub has_multiple_audio_track: bool,
}

const CONFIG_SELECT: &str = "SELECT id, enabled, preset, min_savings_percent, updated_at \
    FROM video_optimization_config WHERE id = 1";

const JOB_SELECT: &str = "SELECT id, video_id, series_title, title, trigger_source, preset, status, \
    conversion_job_id, source_path, output_path, temp_path, source_size, output_size, saved_bytes, \
    error_message, created_at, started_at, finished_at, updated_at FROM video_optimization_job";

pub async fn get_config(pool: &SqlitePool) -> Result<VideoOptimizationConfig, sqlx::Error> {
    let now = now_iso(None);
    sqlx::query("INSERT OR IGNORE INTO video_optimization_config (id, updated_at) VALUES (1, ?1)")
        .bind(&now)
        .execute(pool)
        .await?;
    let cfg = sqlx::query_as::<_, VideoOptimizationConfig>(CONFIG_SELECT)
        .fetch_one(pool)
        .await?;
    Ok(cfg.normalized())
}

pub async fn save_config(
    pool: &SqlitePool,
    config: &VideoOptimizationConfig,
) -> Result<VideoOptimizationConfig, sqlx::Error> {
    let now = now_iso(None);
    sqlx::query(
        "UPDATE video_optimization_config SET enabled = ?2, preset = ?3, \
         min_savings_percent = ?4, updated_at = ?5 WHERE id = 1",
    )
    .bind(config.id)
    .bind(config.enabled)
    .bind(config.preset.trim().to_lowercase())
    .bind(config.min_savings_percent.clamp(0, 90))
    .bind(&now)
    .execute(pool)
    .await?;
    get_config(pool).await
}

pub async fn find_job_by_id(
    pool: &SqlitePool,
    job_id: i64,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let sql = format!("{JOB_SELECT} WHERE id = ?1");
    sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .fetch_optional(pool)
        .await
}

pub async fn list_recent_jobs(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoOptimizationJob>, sqlx::Error> {
    let sql = format!("{JOB_SELECT} ORDER BY id DESC LIMIT ?1");
    sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
        .bind(limit.clamp(1, 100))
        .fetch_all(pool)
        .await
}

pub async fn list_recent_failures(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<VideoOptimizationJob>, sqlx::Error> {
    let sql =
        format!("{JOB_SELECT} WHERE status IN ('failed', 'skipped') ORDER BY id DESC LIMIT ?1");
    sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
        .bind(limit.clamp(1, 50))
        .fetch_all(pool)
        .await
}

pub async fn find_current_job(
    pool: &SqlitePool,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let sql =
        format!("{JOB_SELECT} WHERE status IN ('running', 'verifying') ORDER BY id ASC LIMIT 1");
    sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
        .fetch_optional(pool)
        .await
}

pub async fn list_interrupted_jobs(
    pool: &SqlitePool,
) -> Result<Vec<VideoOptimizationJob>, sqlx::Error> {
    let sql = format!("{JOB_SELECT} WHERE status IN ('running', 'verifying') ORDER BY id ASC");
    sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

pub async fn counts(pool: &SqlitePool) -> Result<OptimizationQueueCounts, sqlx::Error> {
    sqlx::query_as::<_, OptimizationQueueCounts>(
        "SELECT \
         COALESCE(SUM(CASE WHEN status = 'queued' THEN 1 ELSE 0 END), 0) AS queued, \
         COALESCE(SUM(CASE WHEN status = 'queued' AND trigger_source = 'auto' THEN 1 ELSE 0 END), 0) AS auto_queued, \
         COALESCE(SUM(CASE WHEN status = 'queued' AND trigger_source = 'manual' THEN 1 ELSE 0 END), 0) AS manual_queued, \
         COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0) AS running, \
         COALESCE(SUM(CASE WHEN status = 'verifying' THEN 1 ELSE 0 END), 0) AS verifying, \
         COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0) AS completed, \
         COALESCE(SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END), 0) AS failed, \
         COALESCE(SUM(CASE WHEN status = 'skipped' THEN 1 ELSE 0 END), 0) AS skipped \
         FROM video_optimization_job",
    )
    .fetch_one(pool)
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn enqueue_job(
    pool: &SqlitePool,
    video_id: i64,
    series_title: Option<&str>,
    title: Option<&str>,
    trigger_source: &str,
    preset: &str,
    source_path: Option<&str>,
    source_size: i64,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    let res = sqlx::query(
        "INSERT OR IGNORE INTO video_optimization_job \
         (video_id, series_title, title, trigger_source, preset, status, source_path, \
          source_size, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7, ?8, ?8)",
    )
    .bind(video_id)
    .bind(series_title)
    .bind(title)
    .bind(trigger_source)
    .bind(preset)
    .bind(source_path)
    .bind(source_size)
    .bind(&now)
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    find_job_by_id(pool, res.last_insert_rowid()).await
}

/// Claim the next queued job, optionally restricted to a trigger source.
/// Manual jobs can be claimed while auto-optimize is paused.
pub async fn claim_next_queued(
    pool: &SqlitePool,
    trigger_source: Option<&str>,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    let mut tx = pool.begin().await?;
    let mut job = match trigger_source {
        Some(trigger) => {
            let sql = format!(
                "{JOB_SELECT} WHERE status = 'queued' AND trigger_source = ?1 ORDER BY id ASC LIMIT 1"
            );
            sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
                .bind(trigger)
                .fetch_optional(&mut *tx)
                .await?
        }
        None => {
            let sql = format!("{JOB_SELECT} WHERE status = 'queued' ORDER BY id ASC LIMIT 1");
            sqlx::query_as::<_, VideoOptimizationJob>(sqlx::AssertSqlSafe(sql))
                .fetch_optional(&mut *tx)
                .await?
        }
    };
    if let Some(ref mut row) = job {
        sqlx::query(
            "UPDATE video_optimization_job SET status = 'running', started_at = ?2, updated_at = ?2 \
             WHERE id = ?1 AND status = 'queued'",
        )
        .bind(row.id)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        row.status = JOB_STATUS_RUNNING.to_string();
        row.started_at = Some(now.clone());
        row.updated_at = now;
    }
    tx.commit().await?;
    Ok(job)
}

#[allow(clippy::too_many_arguments)]
pub async fn mark_job_running(
    pool: &SqlitePool,
    job_id: i64,
    conversion_job_id: &str,
    source_path: Option<&str>,
    output_path: Option<&str>,
    temp_path: Option<&str>,
    source_size: i64,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    sqlx::query(
        "UPDATE video_optimization_job SET status = 'running', conversion_job_id = ?2, \
         source_path = COALESCE(?3, source_path), output_path = ?4, temp_path = ?5, \
         source_size = CASE WHEN source_size <= 0 AND ?6 > 0 THEN ?6 ELSE source_size END, \
         started_at = COALESCE(started_at, ?7), updated_at = ?7 WHERE id = ?1",
    )
    .bind(job_id)
    .bind(conversion_job_id)
    .bind(source_path)
    .bind(output_path)
    .bind(temp_path)
    .bind(source_size)
    .bind(&now)
    .execute(pool)
    .await?;
    find_job_by_id(pool, job_id).await
}

pub async fn mark_job_verifying(
    pool: &SqlitePool,
    job_id: i64,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    sqlx::query(
        "UPDATE video_optimization_job SET status = 'verifying', updated_at = ?2 WHERE id = ?1",
    )
    .bind(job_id)
    .bind(&now)
    .execute(pool)
    .await?;
    find_job_by_id(pool, job_id).await
}

pub async fn mark_job_completed(
    pool: &SqlitePool,
    job_id: i64,
    output_size: i64,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    sqlx::query(
        "UPDATE video_optimization_job SET status = 'completed', output_size = ?2, \
         saved_bytes = CASE WHEN source_size > ?2 THEN source_size - ?2 ELSE 0 END, \
         error_message = NULL, finished_at = ?3, updated_at = ?3 WHERE id = ?1",
    )
    .bind(job_id)
    .bind(output_size)
    .bind(&now)
    .execute(pool)
    .await?;
    find_job_by_id(pool, job_id).await
}

pub async fn mark_job_failed(
    pool: &SqlitePool,
    job_id: i64,
    error: &str,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    sqlx::query(
        "UPDATE video_optimization_job SET status = 'failed', error_message = ?2, \
         finished_at = ?3, updated_at = ?3 WHERE id = ?1",
    )
    .bind(job_id)
    .bind(error)
    .bind(&now)
    .execute(pool)
    .await?;
    find_job_by_id(pool, job_id).await
}

pub async fn mark_job_skipped(
    pool: &SqlitePool,
    job_id: i64,
    reason: &str,
    now: Option<&str>,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(now);
    sqlx::query(
        "UPDATE video_optimization_job SET status = 'skipped', error_message = ?2, \
         finished_at = ?3, updated_at = ?3 WHERE id = ?1",
    )
    .bind(job_id)
    .bind(reason)
    .bind(&now)
    .execute(pool)
    .await?;
    find_job_by_id(pool, job_id).await
}

/// Skip every queued job (used when the user explicitly clears the queue).
pub async fn cancel_queued_jobs(pool: &SqlitePool, reason: &str) -> Result<u64, sqlx::Error> {
    let now = now_iso(None);
    let res = sqlx::query(
        "UPDATE video_optimization_job SET status = 'skipped', error_message = ?1, \
         finished_at = ?2, updated_at = ?2 WHERE status = 'queued'",
    )
    .bind(reason)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Put a claimed job back into the queue without counting it as a failure.
pub async fn requeue_job(
    pool: &SqlitePool,
    job_id: i64,
) -> Result<Option<VideoOptimizationJob>, sqlx::Error> {
    let now = now_iso(None);
    sqlx::query(
        "UPDATE video_optimization_job SET status = 'queued', started_at = NULL, \
         conversion_job_id = NULL, updated_at = ?2 WHERE id = ?1",
    )
    .bind(job_id)
    .bind(&now)
    .execute(pool)
    .await?;
    find_job_by_id(pool, job_id).await
}

pub async fn aggregate_saved_bytes(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(saved_bytes), 0) FROM video_optimization_job WHERE status = 'completed'",
    )
    .fetch_one(pool)
    .await
}

/// Startup recovery helper: mark running/verifying optimizer jobs interrupted
/// by a restart as failed. Callers can clean their temp files first via
/// `list_interrupted_jobs`.
pub async fn recover_interrupted_jobs(
    pool: &SqlitePool,
    now: Option<&str>,
) -> Result<u64, sqlx::Error> {
    let now = now_iso(now);
    let res = sqlx::query(
        "UPDATE video_optimization_job SET status = 'failed', \
         error_message = 'Interrupted by server restart', finished_at = ?1, updated_at = ?1 \
         WHERE status IN ('running', 'verifying')",
    )
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

pub async fn list_auto_candidate_videos(
    pool: &SqlitePool,
    min_size_bytes: i64,
    limit: i64,
) -> Result<Vec<OptimizationCandidateRow>, sqlx::Error> {
    let sql = "SELECT v.id, v.path, v.filename, v.title, v.series_title, v.type AS video_type, \
         v.video_codec, v.container, v.duration, v.bitrate, v.file_size, v.size, v.resolution, \
         v.audio_codec, v.has_subtitles, v.has_multiple_audio_track \
         FROM video v \
         WHERE v.is_active = 1 \
           AND COALESCE(NULLIF(v.file_size, 0), v.size, 0) >= ?1 \
           AND v.path IS NOT NULL AND TRIM(v.path) <> '' \
           AND LOWER(COALESCE(v.video_codec, '')) IN ('h264','avc','mpeg4','mpeg2video','wmv3','vc1','msmpeg4v3') \
           AND NOT EXISTS (SELECT 1 FROM video_optimization_job j WHERE j.video_id = v.id) \
         ORDER BY COALESCE(NULLIF(v.file_size, 0), v.size, 0) DESC, v.id ASC LIMIT ?2";
    sqlx::query_as::<_, OptimizationCandidateRow>(sqlx::AssertSqlSafe(sql))
        .bind(min_size_bytes)
        .bind(limit.clamp(1, 2000))
        .fetch_all(pool)
        .await
}

pub async fn summary(
    pool: &SqlitePool,
    min_size_bytes: i64,
    min_savings_bytes: i64,
) -> Result<LibraryOptimizationSummary, sqlx::Error> {
    sqlx::query_as::<_, LibraryOptimizationSummary>(
        "WITH base AS ( \
            SELECT CASE \
                WHEN LOWER(COALESCE(video_codec, '')) IN ('h264', 'avc') THEN 30 \
                WHEN LOWER(COALESCE(video_codec, '')) IN ('mpeg4', 'msmpeg4v3', 'mpeg2video', 'wmv3', 'vc1') THEN 25 \
                ELSE 0 END AS pct, \
              CASE WHEN LOWER(COALESCE(video_codec, '')) IN ('hevc', 'h265', 'av1') THEN 1 ELSE 0 END AS efficient, \
              COALESCE(NULLIF(file_size, 0), size, 0) AS sz \
            FROM video WHERE is_active = 1) \
         SELECT COUNT(*) AS total_videos, COALESCE(SUM(sz), 0) AS total_bytes, \
           COALESCE(SUM(CASE WHEN pct > 0 AND sz >= ?1 AND (sz * pct / 100) >= ?2 THEN 1 ELSE 0 END), 0) AS eligible_videos, \
           COALESCE(SUM(CASE WHEN pct > 0 AND sz >= ?1 AND (sz * pct / 100) >= ?2 THEN sz ELSE 0 END), 0) AS eligible_bytes, \
           COALESCE(SUM(CASE WHEN pct > 0 AND sz >= ?1 AND (sz * pct / 100) >= ?2 THEN sz * pct / 100 ELSE 0 END), 0) AS estimated_savings_bytes, \
           COALESCE(SUM(CASE WHEN efficient = 1 THEN 1 ELSE 0 END), 0) AS already_efficient_videos, \
           COALESCE(SUM(CASE WHEN efficient = 1 THEN sz ELSE 0 END), 0) AS already_efficient_bytes \
         FROM base",
    )
    .bind(min_size_bytes)
    .bind(min_savings_bytes)
    .fetch_one(pool)
    .await
}

pub async fn list_series_storage(
    pool: &SqlitePool,
    min_size_bytes: i64,
    min_savings_bytes: i64,
    search: &str,
    limit: i64,
) -> Result<Vec<SeriesOptimizationStorageRow>, sqlx::Error> {
    let pattern = if search.trim().is_empty() {
        String::new()
    } else {
        format!("%{}%", search.trim().to_lowercase())
    };
    sqlx::query_as::<_, SeriesOptimizationStorageRow>(
        "WITH raw AS ( \
            SELECT COALESCE(NULLIF(TRIM(series_title), ''), 'Unknown') AS series_title, \
              CASE \
                WHEN LOWER(COALESCE(video_codec, '')) IN ('h264', 'avc') THEN 30 \
                WHEN LOWER(COALESCE(video_codec, '')) IN ('mpeg4', 'msmpeg4v3', 'mpeg2video', 'wmv3', 'vc1') THEN 25 \
                ELSE 0 END AS pct, \
              COALESCE(NULLIF(file_size, 0), size, 0) AS sz \
            FROM video WHERE is_active = 1 AND type = 'episode' \
              AND series_title IS NOT NULL AND TRIM(series_title) <> ''), \
         base AS ( \
            SELECT series_title, pct, sz, \
              CASE WHEN pct > 0 AND sz >= ?1 AND (sz * pct / 100) >= ?2 THEN 1 ELSE 0 END AS eligible \
            FROM raw) \
         SELECT series_title, COUNT(*) AS episode_count, COALESCE(SUM(sz), 0) AS total_bytes, \
           COALESCE(SUM(eligible), 0) AS eligible_count, \
           COALESCE(SUM(CASE WHEN eligible = 1 THEN sz ELSE 0 END), 0) AS eligible_bytes, \
           COALESCE(SUM(CASE WHEN eligible = 1 THEN sz * pct / 100 ELSE 0 END), 0) AS estimated_savings_bytes \
         FROM base WHERE (?3 = '' OR LOWER(series_title) LIKE ?3) \
         GROUP BY series_title ORDER BY total_bytes DESC, series_title ASC LIMIT ?4",
    )
    .bind(min_size_bytes)
    .bind(min_savings_bytes)
    .bind(&pattern)
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await
}

pub async fn list_movies_storage(
    pool: &SqlitePool,
    min_size_bytes: i64,
    min_savings_bytes: i64,
    search: &str,
    limit: i64,
) -> Result<Vec<MovieOptimizationStorageRow>, sqlx::Error> {
    let pattern = if search.trim().is_empty() {
        String::new()
    } else {
        format!("%{}%", search.trim().to_lowercase())
    };
    sqlx::query_as::<_, MovieOptimizationStorageRow>(
        "WITH raw AS ( \
            SELECT v.id, v.title, v.release_year, v.filename, v.video_codec, v.container, \
              v.resolution, v.duration, v.bitrate, COALESCE(NULLIF(v.file_size, 0), v.size, 0) AS size_bytes, \
              CASE \
                WHEN LOWER(COALESCE(v.video_codec, '')) IN ('h264', 'avc') THEN 30 \
                WHEN LOWER(COALESCE(v.video_codec, '')) IN ('mpeg4', 'msmpeg4v3', 'mpeg2video', 'wmv3', 'vc1') THEN 25 \
                ELSE 0 END AS pct, \
              (SELECT j.status FROM video_optimization_job j WHERE j.video_id = v.id ORDER BY j.id DESC LIMIT 1) AS job_status \
            FROM video v WHERE v.is_active = 1 \
              AND LOWER(COALESCE(v.type, '')) IN ('movie', 'short', 'documentary')) \
         SELECT id, title, release_year, filename, video_codec, container, resolution, duration, bitrate, \
           size_bytes, \
           CASE WHEN pct > 0 AND size_bytes >= ?1 AND (size_bytes * pct / 100) >= ?2 THEN 1 ELSE 0 END AS eligible, \
           CASE WHEN pct > 0 AND size_bytes >= ?1 AND (size_bytes * pct / 100) >= ?2 THEN size_bytes * pct / 100 ELSE 0 END AS estimated_savings_bytes, \
           job_status \
         FROM raw WHERE (?3 = '' OR LOWER(COALESCE(title, filename, '')) LIKE ?3) \
         ORDER BY size_bytes DESC, id ASC LIMIT ?4",
    )
    .bind(min_size_bytes)
    .bind(min_savings_bytes)
    .bind(&pattern)
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await
}

/// Repair rows whose size columns are zero/unknown. Returns updated count.
pub async fn update_video_file_size(
    pool: &SqlitePool,
    video_id: i64,
    size: i64,
) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("UPDATE video SET size = ?2, file_size = ?2 WHERE id = ?1")
        .bind(video_id)
        .bind(size)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn list_zero_size_videos(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, path FROM video WHERE is_active = 1 \
         AND COALESCE(file_size, 0) <= 0 AND COALESCE(size, 0) <= 0 \
         AND path IS NOT NULL AND TRIM(path) <> '' LIMIT ?1",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, path)| path.map(|p| (id, p)))
        .collect())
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

    async fn insert_video(
        pool: &SqlitePool,
        id: i64,
        title: &str,
        codec: &str,
        size: i64,
        video_type: &str,
        series: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO video (id, path, filename, type, title, series_title, video_codec, \
             file_size, size, duration, is_active) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 1000, 1)",
        )
        .bind(id)
        .bind(format!("/media/video-{id}.mkv"))
        .bind(format!("video-{id}.mkv"))
        .bind(video_type)
        .bind(title)
        .bind(series)
        .bind(codec)
        .bind(size)
        .execute(pool)
        .await
        .expect("insert video");
    }

    #[tokio::test]
    async fn config_defaults_and_round_trip() {
        let pool = memory_pool().await;
        let cfg = get_config(&pool).await.expect("default config");
        assert!(!cfg.enabled);
        assert_eq!(cfg.preset, DEFAULT_PRESET);
        assert_eq!(cfg.min_savings_percent, DEFAULT_MIN_SAVINGS_PERCENT);

        let updated = save_config(
            &pool,
            &VideoOptimizationConfig {
                enabled: true,
                preset: "High_Quality".to_string(),
                min_savings_percent: 12,
                ..cfg
            },
        )
        .await
        .expect("save config");
        assert!(updated.enabled);
        assert_eq!(updated.preset, "high_quality");
        assert_eq!(updated.min_savings_percent, 12);
        assert!(updated.updated_at.is_some());
    }

    #[tokio::test]
    async fn active_job_uniqueness_and_saved_totals() {
        let pool = memory_pool().await;
        let now = "2026-12-25T05:00:00.000Z";
        let job = enqueue_job(
            &pool,
            10,
            Some("Show"),
            Some("Episode"),
            TRIGGER_AUTO,
            "balanced",
            Some("/media/video-10.mkv"),
            1_000_000_000,
            Some(now),
        )
        .await
        .expect("enqueue")
        .expect("inserted");
        assert_eq!(job.status, JOB_STATUS_QUEUED);
        assert!(
            enqueue_job(
                &pool,
                10,
                Some("Show"),
                Some("Episode"),
                TRIGGER_AUTO,
                "balanced",
                None,
                1_000_000_000,
                Some(now),
            )
            .await
            .expect("duplicate")
            .is_none()
        );
        let claimed = claim_next_queued(&pool, Some(TRIGGER_AUTO), Some(now))
            .await
            .expect("claim")
            .expect("job");
        assert_eq!(claimed.id, job.id);
        assert_eq!(claimed.status, JOB_STATUS_RUNNING);
        let completed = mark_job_completed(&pool, job.id, 700_000_000, Some(now))
            .await
            .expect("complete")
            .expect("job");
        assert_eq!(completed.status, JOB_STATUS_COMPLETED);
        assert_eq!(completed.saved_bytes, 300_000_000);
        assert_eq!(
            aggregate_saved_bytes(&pool).await.expect("saved"),
            300_000_000
        );
        // Completed job no longer blocks a later active job (e.g. manual retry).
        assert!(
            enqueue_job(
                &pool,
                10,
                Some("Show"),
                Some("Episode"),
                TRIGGER_AUTO,
                "balanced",
                None,
                1_000_000_000,
                Some(now),
            )
            .await
            .expect("re-enqueue")
            .is_some()
        );
    }

    #[tokio::test]
    async fn queue_claim_order_and_trigger_filter() {
        let pool = memory_pool().await;
        let now = "2026-12-25T05:00:00.000Z";
        let auto1 = enqueue_job(
            &pool,
            1,
            None,
            None,
            TRIGGER_AUTO,
            "balanced",
            None,
            1,
            Some(now),
        )
        .await
        .unwrap()
        .unwrap();
        let manual1 = enqueue_job(
            &pool,
            2,
            None,
            None,
            TRIGGER_MANUAL,
            "balanced",
            None,
            1,
            Some(now),
        )
        .await
        .unwrap()
        .unwrap();
        let auto2 = enqueue_job(
            &pool,
            3,
            None,
            None,
            TRIGGER_AUTO,
            "balanced",
            None,
            1,
            Some(now),
        )
        .await
        .unwrap()
        .unwrap();
        // Filtered manual claim skips earlier auto jobs while auto is paused.
        let first_manual = claim_next_queued(&pool, Some(TRIGGER_MANUAL), Some(now))
            .await
            .unwrap()
            .expect("manual job");
        assert_eq!(first_manual.id, manual1.id);
        // FIFO claim then returns the first queued auto job.
        let first_auto = claim_next_queued(&pool, None, Some(now))
            .await
            .unwrap()
            .expect("auto job");
        assert_eq!(first_auto.id, auto1.id);
        let second_auto = claim_next_queued(&pool, None, Some(now))
            .await
            .unwrap()
            .expect("auto job 2");
        assert_eq!(second_auto.id, auto2.id);
    }

    #[tokio::test]
    async fn interrupted_jobs_are_recovered_as_failed() {
        let pool = memory_pool().await;
        let now = "2026-12-25T05:00:00.000Z";
        let job = enqueue_job(
            &pool,
            5,
            None,
            None,
            TRIGGER_AUTO,
            "balanced",
            None,
            1,
            Some(now),
        )
        .await
        .unwrap()
        .unwrap();
        claim_next_queued(&pool, None, Some(now)).await.unwrap();
        assert_eq!(list_interrupted_jobs(&pool).await.unwrap().len(), 1);
        assert_eq!(recover_interrupted_jobs(&pool, Some(now)).await.unwrap(), 1);
        let after = find_job_by_id(&pool, job.id).await.unwrap().unwrap();
        assert_eq!(after.status, JOB_STATUS_FAILED);
        assert!(
            after
                .error_message
                .as_deref()
                .unwrap_or("")
                .contains("Interrupted")
        );
    }

    #[tokio::test]
    async fn inventory_aggregates_sizes_and_excludes_images_or_future_jobs() {
        let pool = memory_pool().await;
        insert_video(&pool, 1, "Old Movie", "h264", 2_000_000_000, "movie", None).await;
        insert_video(
            &pool,
            2,
            "Show Ep 1",
            "h264",
            1_000_000_000,
            "episode",
            Some("Show"),
        )
        .await;
        insert_video(
            &pool,
            3,
            "Show Ep 2",
            "hevc",
            800_000_000,
            "episode",
            Some("Show"),
        )
        .await;
        insert_video(&pool, 4, "Thumb", "mjpeg", 1_000_000, "movie", None).await;

        let s = summary(&pool, 50 * 1024 * 1024, 25 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(s.total_videos, 4);
        assert_eq!(s.eligible_videos, 2);
        assert_eq!(s.already_efficient_videos, 1);
        assert_eq!(s.eligible_bytes, 3_000_000_000);
        assert_eq!(s.estimated_savings_bytes, 600_000_000 + 300_000_000);
        let series = list_series_storage(&pool, 50 * 1024 * 1024, 25 * 1024 * 1024, "", 10)
            .await
            .unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].series_title, "Show");
        assert_eq!(series[0].episode_count, 2);
        assert_eq!(series[0].eligible_count, 1);
        let movies = list_movies_storage(&pool, 50 * 1024 * 1024, 25 * 1024 * 1024, "", 10)
            .await
            .unwrap();
        assert_eq!(movies.len(), 2);
        assert!(movies.iter().any(|m| m.eligible && m.id == 1));
        assert!(movies.iter().any(|m| !m.eligible && m.id == 4));

        // Enqueue video 1 then verify auto candidates skip it and HEVC/image rows.
        enqueue_job(
            &pool,
            1,
            None,
            Some("Old Movie"),
            TRIGGER_AUTO,
            "balanced",
            None,
            1,
            None,
        )
        .await
        .unwrap();
        let candidates = list_auto_candidate_videos(&pool, 50 * 1024 * 1024, 50)
            .await
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, 2);
    }
}
