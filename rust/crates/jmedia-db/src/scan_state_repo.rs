//! Persisted video scan state (`scan_state` table, `Models/Video/ScanState.java`,
//! `VideoImportService.startScanState` / `updateScanState` / `completeScanState`).
//!
//! Java stores `processedPaths` as an `@ElementCollection` capped at 2048 chars per
//! path. SQLite stores the list as a JSON array in `processed_paths_json`; all
//! repository functions keep the same semantics (append one path per update,
//! skip overlong paths with a warning, keep the previous processed count when
//! completing with `processedFiles <= 0`).

use sqlx::{FromRow, SqlitePool};
use tracing::{error, warn};

use crate::music_repo::now_local_iso;

/// Java `@Column(length = 2048)` on `ScanState.processedPaths`.
pub const MAX_PROCESSED_PATH_CHARS: usize = 2048;

#[derive(Debug, Clone, Default, FromRow)]
pub struct ScanStateRow {
    pub id: i64,
    pub scan_type: Option<String>,
    pub status: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub total_files: i64,
    pub processed_files: i64,
    pub batch_size: i64,
    pub library_path: Option<String>,
    pub processed_paths_json: Option<String>,
    pub error_message: Option<String>,
}

impl ScanStateRow {
    /// Decoded `processedPaths` list. Malformed JSON is logged and treated as empty
    /// (matching Java's defensive null check at the call sites).
    pub fn processed_paths(&self) -> Vec<String> {
        let Some(raw) = self.processed_paths_json.as_deref() else {
            return Vec::new();
        };
        if raw.trim().is_empty() {
            return Vec::new();
        }
        match serde_json::from_str::<Vec<String>>(raw) {
            Ok(paths) => paths,
            Err(e) => {
                warn!(
                    "ScanState {}: could not parse processed_paths_json ({}); treating as empty",
                    self.id, e
                );
                Vec::new()
            }
        }
    }

    /// Java `ScanState.getProgressPercent()`.
    pub fn progress_percent(&self) -> f64 {
        if self.total_files == 0 {
            0.0
        } else {
            (self.processed_files as f64 * 100.0) / self.total_files as f64
        }
    }
}

const COLS: &str = "id, scan_type, status, start_time, end_time, total_files, processed_files, \
    batch_size, library_path, processed_paths_json, error_message";

fn select_sql(tail: &str) -> String {
    format!("SELECT {COLS} FROM scan_state {tail}")
}

/// Java `String.length()` is measured in UTF-16 code units; match the column limit.
fn java_string_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Decode a stored JSON list for an update. Logs and recovers as empty on malformed
/// data so a corrupt row cannot permanently block scan progress writes.
fn decode_paths_for_update(id: i64, raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    if raw.trim().is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(paths) => paths,
        Err(e) => {
            warn!(
                "ScanState {}: could not parse processed_paths_json during update ({}); resetting path list",
                id, e
            );
            Vec::new()
        }
    }
}

/// Start a scan row in `running` state (`VideoImportService.startScanState`).
pub async fn start_scan_state(
    pool: &SqlitePool,
    library_path: &str,
    scan_type: &str,
    total_files: i64,
    batch_size: i64,
) -> Result<ScanStateRow, sqlx::Error> {
    let start_time = now_local_iso();
    let res = sqlx::query(
        "INSERT INTO scan_state (scan_type, status, start_time, end_time, total_files, \
         processed_files, batch_size, library_path, processed_paths_json, error_message) \
         VALUES (?1, 'running', ?2, NULL, ?3, 0, ?4, ?5, '[]', NULL)",
    )
    .bind(scan_type)
    .bind(&start_time)
    .bind(total_files)
    .bind(batch_size)
    .bind(library_path)
    .execute(pool)
    .await?;
    let id = res.last_insert_rowid();
    Ok(ScanStateRow {
        id,
        scan_type: Some(scan_type.to_string()),
        status: Some("running".to_string()),
        start_time: Some(start_time),
        end_time: None,
        total_files,
        processed_files: 0,
        batch_size,
        library_path: Some(library_path.to_string()),
        processed_paths_json: Some("[]".to_string()),
        error_message: None,
    })
}

/// `VideoImportService.updateScanState` (`REQUIRES_NEW`): update the processed
/// counter and append one processed path. Overlong paths are skipped with the same
/// warning as Java so the file is retried on resume; the counter is still updated.
pub async fn update_scan_state(
    pool: &SqlitePool,
    id: i64,
    processed_files: i64,
    processed_path: Option<&str>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let existing: Option<(Option<String>,)> =
        sqlx::query_as("SELECT processed_paths_json FROM scan_state WHERE id = ?1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((raw,)) = existing else {
        // Java: ScanState.findById(state.id) == null -> no-op.
        tx.commit().await?;
        return Ok(());
    };

    let mut paths = decode_paths_for_update(id, raw.as_deref());
    if let Some(path) = processed_path
        && !path.is_empty()
    {
        let len = java_string_len(path);
        if len > MAX_PROCESSED_PATH_CHARS {
            warn!(
                "Skipping overlong scan path ({} chars, column limit 2048), file will reprocess on resume: {}",
                len, path
            );
        } else {
            paths.push(path.to_string());
        }
    }
    let json = serde_json::to_string(&paths).unwrap_or_else(|e| {
        error!(
            "ScanState {}: failed to serialize processed paths ({}); resetting path list",
            id, e
        );
        "[]".to_string()
    });

    sqlx::query(
        "UPDATE scan_state SET processed_files = ?2, processed_paths_json = ?3 WHERE id = ?1",
    )
    .bind(id)
    .bind(processed_files)
    .bind(json)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Resume seeding (`updateScanState(scanState, processedPaths.size(), null)` after
/// copying the previous scan's `processedPaths` into the new row): replace the
/// processed path list and counter in one write.
pub async fn seed_scan_state_progress(
    pool: &SqlitePool,
    id: i64,
    processed_files: i64,
    processed_paths: &[String],
) -> Result<(), sqlx::Error> {
    let mut kept: Vec<String> = Vec::with_capacity(processed_paths.len());
    for path in processed_paths {
        if path.is_empty() {
            continue;
        }
        let len = java_string_len(path);
        if len > MAX_PROCESSED_PATH_CHARS {
            warn!(
                "Skipping overlong scan path ({} chars, column limit 2048), file will reprocess on resume: {}",
                len, path
            );
            continue;
        }
        kept.push(path.clone());
    }
    let json = serde_json::to_string(&kept).unwrap_or_else(|e| {
        error!(
            "ScanState {}: failed to serialize resumed processed paths ({}); resetting path list",
            id, e
        );
        "[]".to_string()
    });
    sqlx::query(
        "UPDATE scan_state SET processed_files = ?2, processed_paths_json = ?3 WHERE id = ?1",
    )
    .bind(id)
    .bind(processed_files)
    .bind(json)
    .execute(pool)
    .await?;
    Ok(())
}

/// `VideoImportService.completeScanState` (`REQUIRES_NEW`): set status, end time,
/// error and (only when positive) the processed counter. Java quirk preserved:
/// the normal completion status string is uppercase `"COMPLETED"`.
pub async fn complete_scan_state(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    error_message: Option<&str>,
    processed_files: i64,
) -> Result<(), sqlx::Error> {
    let end_time = now_local_iso();
    if processed_files > 0 {
        sqlx::query(
            "UPDATE scan_state SET status = ?2, end_time = ?3, error_message = ?4, \
             processed_files = ?5 WHERE id = ?1",
        )
        .bind(id)
        .bind(status)
        .bind(&end_time)
        .bind(error_message)
        .bind(processed_files)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "UPDATE scan_state SET status = ?2, end_time = ?3, error_message = ?4 WHERE id = ?1",
        )
        .bind(id)
        .bind(status)
        .bind(&end_time)
        .bind(error_message)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Close every stale `running` row (Java `completeScanState(previousScan,
/// "interrupted", "App restarted mid-scan", 0)` — plus any duplicate leftover
/// running rows). Processed paths/counter are left intact for resume.
pub async fn close_running_scan_states(
    pool: &SqlitePool,
    status: &str,
    error_message: Option<&str>,
) -> Result<u64, sqlx::Error> {
    let end_time = now_local_iso();
    let res = sqlx::query(
        "UPDATE scan_state SET status = ?1, end_time = ?2, error_message = ?3 \
         WHERE status = 'running'",
    )
    .bind(status)
    .bind(&end_time)
    .bind(error_message)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Java `ScanState.findRunning()` (`status = 'running'`). Orders newest first when
/// multiple leftover rows exist so the most recent interrupted scan wins.
pub async fn find_running_scan_state(
    pool: &SqlitePool,
) -> Result<Option<ScanStateRow>, sqlx::Error> {
    let sql = select_sql("WHERE status = 'running' ORDER BY start_time DESC, id DESC LIMIT 1");
    sqlx::query_as::<_, ScanStateRow>(sqlx::AssertSqlSafe(sql))
        .fetch_optional(pool)
        .await
}

/// Java `VideoImportService.getInterruptedScan()`.
pub async fn get_interrupted_scan(pool: &SqlitePool) -> Result<Option<ScanStateRow>, sqlx::Error> {
    find_running_scan_state(pool).await
}

/// Java `ScanState.findLatest()` (`ORDER BY startTime DESC`). `id DESC` breaks
/// same-millisecond ties deterministically.
pub async fn find_latest_scan_state(
    pool: &SqlitePool,
) -> Result<Option<ScanStateRow>, sqlx::Error> {
    let sql = select_sql("ORDER BY start_time DESC, id DESC LIMIT 1");
    sqlx::query_as::<_, ScanStateRow>(sqlx::AssertSqlSafe(sql))
        .fetch_optional(pool)
        .await
}

/// Java `VideoImportService.getLastScanState()`.
pub async fn get_last_scan_state(pool: &SqlitePool) -> Result<Option<ScanStateRow>, sqlx::Error> {
    find_latest_scan_state(pool).await
}

/// Java `VideoImportService.isPathProcessed(path)`.
pub async fn is_path_processed(pool: &SqlitePool, path: &str) -> Result<bool, sqlx::Error> {
    let Some(state) = find_running_scan_state(pool).await? else {
        return Ok(false);
    };
    Ok(state.processed_paths().iter().any(|p| p == path))
}

/// Delete every scan state row (`VideoImportService.resetVideoDatabase` ->
/// `ScanState.deleteAll()`).
pub async fn delete_all_scan_states(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM scan_state").execute(pool).await?;
    Ok(res.rows_affected())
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
    async fn start_update_complete_lifecycle() {
        let pool = memory_pool().await;
        let state = start_scan_state(&pool, "/library", "incremental", 25, 10)
            .await
            .expect("start scan state");
        assert_eq!(state.status.as_deref(), Some("running"));
        assert_eq!(state.scan_type.as_deref(), Some("incremental"));
        assert_eq!(state.total_files, 25);
        assert_eq!(state.processed_files, 0);
        assert_eq!(state.batch_size, 10);
        assert!(state.start_time.is_some());
        assert!(state.end_time.is_none());
        assert!(state.processed_paths().is_empty());
        assert_eq!(state.progress_percent(), 0.0);

        let running = find_running_scan_state(&pool)
            .await
            .expect("query running")
            .expect("running row");
        assert_eq!(running.id, state.id);
        assert_eq!(
            get_interrupted_scan(&pool)
                .await
                .expect("query interrupted")
                .map(|r| r.id),
            Some(state.id)
        );
        assert_eq!(
            find_latest_scan_state(&pool)
                .await
                .expect("query latest")
                .map(|r| r.id),
            Some(state.id)
        );
        assert_eq!(
            get_last_scan_state(&pool)
                .await
                .expect("query last")
                .map(|r| r.id),
            Some(state.id)
        );

        update_scan_state(&pool, state.id, 10, Some("/library/a.mkv"))
            .await
            .expect("update path");
        let row = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(row.processed_files, 10);
        assert_eq!(row.processed_paths(), vec!["/library/a.mkv".to_string()]);
        assert_eq!(row.progress_percent(), 40.0);

        // Null and empty paths only advance the counter.
        update_scan_state(&pool, state.id, 20, None)
            .await
            .expect("update none");
        update_scan_state(&pool, state.id, 21, Some(""))
            .await
            .expect("update empty");
        let row = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(row.processed_files, 21);
        assert_eq!(row.processed_paths(), vec!["/library/a.mkv".to_string()]);

        // Overlong path (Java length limit 2048) is skipped but counter still moves.
        let overlong = format!("/library/{}", "x".repeat(MAX_PROCESSED_PATH_CHARS));
        update_scan_state(&pool, state.id, 22, Some(&overlong))
            .await
            .expect("update overlong");
        let row = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(row.processed_files, 22);
        assert_eq!(row.processed_paths(), vec!["/library/a.mkv".to_string()]);

        assert!(
            is_path_processed(&pool, "/library/a.mkv")
                .await
                .expect("check path")
        );
        assert!(
            !is_path_processed(&pool, "/library/b.mkv")
                .await
                .expect("check path")
        );

        complete_scan_state(&pool, state.id, "COMPLETED", None, 22)
            .await
            .expect("complete");
        let row = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(row.status.as_deref(), Some("COMPLETED"));
        assert!(row.end_time.is_some());
        assert_eq!(row.error_message, None);
        assert_eq!(row.processed_files, 22);

        // completeScanState only overwrites processedFiles when > 0.
        complete_scan_state(&pool, state.id, "failed", Some("boom"), 0)
            .await
            .expect("complete failed");
        let row = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(row.status.as_deref(), Some("failed"));
        assert_eq!(row.error_message.as_deref(), Some("boom"));
        assert_eq!(row.processed_files, 22);

        complete_scan_state(&pool, state.id, "cancelled", Some("Scan cancelled"), 0)
            .await
            .expect("complete cancelled");
        let row = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(row.status.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn resume_seeding_and_stale_close() {
        let pool = memory_pool().await;
        let previous = start_scan_state(&pool, "/library", "incremental", 100, 10)
            .await
            .expect("start previous");
        update_scan_state(&pool, previous.id, 10, Some("/library/one.mkv"))
            .await
            .expect("update previous");
        assert_eq!(
            close_running_scan_states(&pool, "interrupted", Some("App restarted mid-scan"))
                .await
                .expect("close running"),
            1
        );
        let closed = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(closed.status.as_deref(), Some("interrupted"));
        assert_eq!(
            closed.error_message.as_deref(),
            Some("App restarted mid-scan")
        );
        assert!(closed.end_time.is_some());
        assert_eq!(closed.processed_files, 10);
        assert_eq!(
            closed.processed_paths(),
            vec!["/library/one.mkv".to_string()]
        );
        assert!(
            find_running_scan_state(&pool)
                .await
                .expect("query running")
                .is_none()
        );

        let next = start_scan_state(&pool, "/library", "incremental", 100, 10)
            .await
            .expect("start next");
        let paths = vec!["/library/one.mkv".to_string()];
        seed_scan_state_progress(&pool, next.id, 1, &paths)
            .await
            .expect("seed progress");
        let seeded = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(seeded.id, next.id);
        assert_eq!(seeded.processed_files, 1);
        assert_eq!(seeded.processed_paths(), paths);

        // Updating a missing row is a no-op (Java findById == null).
        update_scan_state(&pool, 999_999, 5, Some("/x"))
            .await
            .expect("missing row update is no-op");
        assert_eq!(delete_all_scan_states(&pool).await.expect("delete all"), 2);
        assert!(
            find_latest_scan_state(&pool)
                .await
                .expect("latest")
                .is_none()
        );
    }

    #[tokio::test]
    async fn latest_orders_by_start_time_then_id_and_malformed_paths_recover() {
        let pool = memory_pool().await;
        let first = start_scan_state(&pool, "/a", "incremental", 1, 10)
            .await
            .expect("first");
        let second = start_scan_state(&pool, "/b", "full", 0, 10)
            .await
            .expect("second");
        sqlx::query("UPDATE scan_state SET start_time = '2026-01-01T00:00:00.000' WHERE id = ?1")
            .bind(first.id)
            .execute(&pool)
            .await
            .expect("set first time");
        sqlx::query("UPDATE scan_state SET start_time = '2026-01-02T00:00:00.000' WHERE id = ?1")
            .bind(second.id)
            .execute(&pool)
            .await
            .expect("set second time");
        let latest = find_latest_scan_state(&pool)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.id, second.id);
        assert_eq!(latest.progress_percent(), 0.0);

        sqlx::query("UPDATE scan_state SET processed_paths_json = 'not json' WHERE id = ?1")
            .bind(first.id)
            .execute(&pool)
            .await
            .expect("corrupt json");
        update_scan_state(&pool, first.id, 3, Some("/recovered.mkv"))
            .await
            .expect("update after corrupt json");
        let row =
            sqlx::query_as::<_, ScanStateRow>(sqlx::AssertSqlSafe(select_sql("WHERE id = ?1")))
                .bind(first.id)
                .fetch_one(&pool)
                .await
                .expect("row");
        assert_eq!(row.processed_paths(), vec!["/recovered.mkv".to_string()]);
        assert_eq!(row.processed_files, 3);
    }
}
