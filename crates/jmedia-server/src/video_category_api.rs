//! Category-only scan endpoints for movies and TV shows (port of
//! `API/Rest/VideoCategoryApi.java`). Triggers the genre backfill queues of
//! `VideoEnrichmentWorker` so Xtream clients see complete category lists.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;
use tracing::info;

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;

const SKIPPED_MESSAGE: &str =
    "Category scan skipped: video enrichment is disabled in system settings.";

/// `POST /api/video/genres/scan`
pub async fn scan_categories(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    if !state.video_enrichment.is_enabled() {
        info!("Category scan skipped: video enrichment is disabled in system settings");
        return ok(SKIPPED_MESSAGE);
    }
    let state_clone = state.clone();
    let worker = state.video_enrichment.clone();
    tokio::spawn(async move {
        let queued = worker.queue_all_missing_genres(&state_clone).await;
        info!(
            "Category scan sweep finished, queued {} videos for genre backfill",
            queued
        );
    });
    info!("Category scan triggered by admin: queueing videos missing genres");
    ok("Category scan started: queueing videos missing genres.")
}

/// `GET /api/video/genres/scan-status`
pub async fn get_scan_status(State(state): State<AppState>) -> Response {
    let progress = state.video_enrichment.category_progress();
    ok(json!({
        "pending": progress.pending,
        "processed": progress.processed,
        "queueSize": progress.queue_size,
        "isRunning": progress.running,
    }))
}

/// `POST /api/video/genres/scan-series/{seriesTitle}`
pub async fn scan_series_categories(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(series_title): Path<String>,
) -> Response {
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    if series_title.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "seriesTitle is required");
    }
    if !state.video_enrichment.is_enabled() {
        info!(
            "Series category scan skipped for '{}': video enrichment is disabled in system settings",
            series_title
        );
        return ok(SKIPPED_MESSAGE);
    }
    let state_clone = state.clone();
    let worker = state.video_enrichment.clone();
    let title_for_task = series_title.clone();
    tokio::spawn(async move {
        let queued = worker
            .queue_series_genres(&state_clone, Some(&title_for_task))
            .await;
        info!(
            "Series category scan sweep finished for '{}', queued {} episodes",
            title_for_task, queued
        );
    });
    info!("Category scan triggered for series '{}'", series_title);
    ok(format!(
        "Category scan started for series '{series_title}'."
    ))
}
