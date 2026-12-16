//! Admin endpoints to kick off the TMDb -> IMDb id backfill and poll whether it
//! is running (port of `API/Rest/ImdbBackfillResource.java`).

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tracing::{debug, info, warn};

use crate::AppState;
use crate::http::err;
use crate::imdb_backfill;
use crate::middleware::AuthContext;

/// `POST /api/video/backfill/imdb` — 202 when this request owns the pass, 409
/// when one is already in flight, 403 for non-admins.
pub async fn start_imdb_backfill(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        warn!("IMDb backfill start rejected: admin access required");
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    if !state.imdb_backfill.try_start() {
        info!("IMDb backfill start ignored: a pass is already running");
        return (
            StatusCode::CONFLICT,
            Json(json!({ "started": false, "reason": "already running" })),
        )
            .into_response();
    }
    let state_clone = state.clone();
    let service = state.imdb_backfill.clone();
    tokio::spawn(async move {
        let result = imdb_backfill::backfill_all(&state_clone).await;
        debug!(
            "IMDb backfill pass finished: updated series={} movies={} failed={}",
            result.series_updated, result.movies_updated, result.failed
        );
        service.finish();
    });
    info!("IMDb backfill started by admin");
    (StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response()
}

/// `GET /api/video/backfill/imdb/status` — whether a backfill pass is running.
pub async fn get_imdb_backfill_status(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        warn!("IMDb backfill status rejected: admin access required");
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    (
        StatusCode::OK,
        Json(json!({ "running": state.imdb_backfill.is_running() })),
    )
        .into_response()
}
