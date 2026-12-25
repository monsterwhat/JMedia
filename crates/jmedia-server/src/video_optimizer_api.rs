//! Video library optimizer API (classic Manage Library → Optimize Library).
//!
//! Routes:
//!  - `GET  /api/video/manage/optimize`             optimizeFragment.html panel
//!  - `GET  /api/video/manage/optimize/status`      config, summary, queue, inventory
//!  - `GET  /api/video/manage/optimize/inventory`   searchable series/movie storage rows
//!  - `POST /api/video/manage/optimize/config`      admin: auto toggle / preset / threshold
//!  - `POST /api/video/manage/optimize/enqueue`     admin: enqueue selected videos/series
//!  - `POST /api/video/manage/optimize/cancel`      admin: cancel active job and/or queue
//!
//! Mutating endpoints require an admin session, enforce `Content-Type:
//! application/json`, and validate their payloads before touching the queue.

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use jmedia_db::video_optimization_repo as repo;
use jmedia_db::video_optimization_repo::VideoOptimizationConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::AppState;
use crate::http::require_content_type;
use crate::middleware::AuthContext;
use crate::video_optimizer;

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn html_ok(html: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

fn require_admin(ctx: &AuthContext) -> Result<(), Response> {
    if ctx.is_admin {
        Ok(())
    } else {
        Err(json_error(StatusCode::FORBIDDEN, "Admin access required"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OptimizeConfigRequest {
    enabled: Option<bool>,
    preset: Option<String>,
    min_savings_percent: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct OptimizeEnqueueRequest {
    video_ids: Option<Vec<i64>>,
    series_titles: Option<Vec<String>>,
    preset: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct OptimizeCancelRequest {
    clear_queued: Option<bool>,
}

/// Validated enqueue payload passed to `video_optimizer::enqueue_manual`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedEnqueue {
    video_ids: Vec<i64>,
    series_titles: Vec<String>,
    preset: Option<String>,
}

fn apply_config_request(
    current: &VideoOptimizationConfig,
    request: OptimizeConfigRequest,
) -> Result<VideoOptimizationConfig, String> {
    if request.enabled.is_none()
        && request.preset.is_none()
        && request.min_savings_percent.is_none()
    {
        return Err("No configuration fields provided".to_string());
    }
    let mut next = current.clone();
    if let Some(enabled) = request.enabled {
        next.enabled = enabled;
    }
    if let Some(preset) = request.preset {
        let normalized = preset.trim().to_lowercase();
        if !video_optimizer::is_valid_preset(&normalized) {
            return Err(format!("Unknown optimizer preset '{}'", preset.trim()));
        }
        next.preset = normalized;
    }
    if let Some(percent) = request.min_savings_percent {
        if !(0..=90).contains(&percent) {
            return Err("minSavingsPercent must be between 0 and 90".to_string());
        }
        next.min_savings_percent = percent;
    }
    Ok(next)
}

fn parse_config_request(
    body: &str,
    current: &VideoOptimizationConfig,
) -> Result<VideoOptimizationConfig, String> {
    if body.trim().is_empty() {
        return Err("Request body must be a JSON object".to_string());
    }
    let request: OptimizeConfigRequest =
        serde_json::from_str(body).map_err(|_| "Invalid JSON".to_string())?;
    apply_config_request(current, request)
}

fn parse_enqueue_request(body: &str) -> Result<ParsedEnqueue, String> {
    if body.trim().is_empty() {
        return Err("Request body must be a JSON object".to_string());
    }
    let request: OptimizeEnqueueRequest =
        serde_json::from_str(body).map_err(|_| "Invalid JSON".to_string())?;
    let preset = match request.preset {
        Some(raw) if !raw.trim().is_empty() => {
            let normalized = raw.trim().to_lowercase();
            if !video_optimizer::is_valid_preset(&normalized) {
                return Err(format!("Unknown optimizer preset '{}'", raw.trim()));
            }
            Some(normalized)
        }
        _ => None,
    };
    let mut video_ids = Vec::new();
    for id in request.video_ids.unwrap_or_default() {
        if id <= 0 {
            return Err(format!("Invalid video id: {id}"));
        }
        if !video_ids.contains(&id) {
            video_ids.push(id);
        }
    }
    let mut series_titles: Vec<String> = Vec::new();
    for title in request.series_titles.unwrap_or_default() {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !series_titles.iter().any(|t| t == trimmed) {
            series_titles.push(trimmed.to_string());
        }
    }
    if video_ids.is_empty() && series_titles.is_empty() {
        return Err("No videos or series selected".to_string());
    }
    Ok(ParsedEnqueue {
        video_ids,
        series_titles,
        preset,
    })
}

fn parse_cancel_clear_queued(body: &str) -> Result<bool, String> {
    if body.trim().is_empty() {
        return Ok(true);
    }
    let request: OptimizeCancelRequest =
        serde_json::from_str(body).map_err(|_| "Invalid JSON".to_string())?;
    Ok(request.clear_queued.unwrap_or(true))
}

/// `GET /api/video/manage/optimize` — classic Manage Library optimizer panel.
pub async fn get_optimizer_panel(State(state): State<AppState>) -> Response {
    match state.templates.render("optimizeFragment.html", &json!({})) {
        Ok(html) => html_ok(html),
        Err(e) => {
            error!(
                "Optimizer panel: template optimizeFragment.html failed: {}",
                e
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to render optimizer panel",
            )
        }
    }
}

/// `GET /api/video/manage/optimize/status?repair=true`
pub async fn get_optimizer_status(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let repair = params
        .get("repair")
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);
    match video_optimizer::build_status_json(&state, repair).await {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(e) => {
            error!("Optimizer status query failed: {}", e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load optimizer status",
            )
        }
    }
}

/// `GET /api/video/manage/optimize/inventory?search=&limit=`
pub async fn get_optimizer_inventory(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let search = params.get("search").cloned().unwrap_or_default();
    let limit = match crate::http::query_int(&params, "limit") {
        Ok(value) => value.unwrap_or(video_optimizer::INVENTORY_LIST_LIMIT),
        Err(resp) => return resp,
    }
    .clamp(1, 500);
    let pool = &state.video_db;
    let series = match repo::list_series_storage(
        pool,
        video_optimizer::MIN_FILE_SIZE_BYTES,
        jmedia_db::video_optimization_repo::DEFAULT_MIN_SAVINGS_BYTES,
        &search,
        limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            error!("Optimizer inventory series query failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load optimizer inventory",
            );
        }
    };
    let movies = match repo::list_movies_storage(
        pool,
        video_optimizer::MIN_FILE_SIZE_BYTES,
        jmedia_db::video_optimization_repo::DEFAULT_MIN_SAVINGS_BYTES,
        &search,
        limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            error!("Optimizer inventory movie query failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load optimizer inventory",
            );
        }
    };
    let series_json: Vec<Value> = series.iter().map(video_optimizer::series_json).collect();
    let movies_json: Vec<Value> = movies.iter().map(video_optimizer::movie_json).collect();
    (
        StatusCode::OK,
        Json(json!({
            "search": search,
            "limit": limit,
            "series": series_json,
            "movies": movies_json,
        })),
    )
        .into_response()
}

/// `POST /api/video/manage/optimize/config`
pub async fn update_optimizer_config(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        warn!(
            "Optimizer config update rejected for non-admin user '{}'",
            ctx.username
        );
        return resp;
    }
    if let Err(resp) = require_content_type(&headers, "application/json") {
        return resp;
    }
    let current = match repo::get_config(&state.video_db).await {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("Optimizer config load failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load optimizer configuration",
            );
        }
    };
    let next = match parse_config_request(&body, &current) {
        Ok(cfg) => cfg,
        Err(message) => {
            warn!("Optimizer config update rejected: {}", message);
            return json_error(StatusCode::BAD_REQUEST, message);
        }
    };
    let saved = match repo::save_config(&state.video_db, &next).await {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("Optimizer config save failed: {}", e);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save optimizer configuration",
            );
        }
    };
    info!(
        "Optimizer config updated by '{}': enabled={} preset={} minSavingsPercent={}",
        ctx.username, saved.enabled, saved.preset, saved.min_savings_percent
    );
    video_optimizer::kick(state.clone());
    (StatusCode::OK, Json(video_optimizer::config_json(&saved))).into_response()
}

/// `POST /api/video/manage/optimize/enqueue`
pub async fn enqueue_optimizer_jobs(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        warn!(
            "Optimizer enqueue rejected for non-admin user '{}'",
            ctx.username
        );
        return resp;
    }
    if let Err(resp) = require_content_type(&headers, "application/json") {
        return resp;
    }
    let parsed = match parse_enqueue_request(&body) {
        Ok(parsed) => parsed,
        Err(message) => {
            warn!("Optimizer enqueue rejected: {}", message);
            return json_error(StatusCode::BAD_REQUEST, message);
        }
    };
    let summary = match video_optimizer::enqueue_manual(
        &state,
        &parsed.video_ids,
        &parsed.series_titles,
        parsed.preset.as_deref(),
    )
    .await
    {
        Ok(summary) => summary,
        Err(e) => {
            error!("Optimizer enqueue failed: {}", e);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    };
    info!(
        "Optimizer manual enqueue by '{}': queued={} alreadyActive={} skipped={}",
        ctx.username, summary.queued, summary.already_active, summary.skipped
    );
    (StatusCode::OK, Json(summary.to_json())).into_response()
}

/// `POST /api/video/manage/optimize/cancel`
pub async fn cancel_optimizer_jobs(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = require_admin(&ctx) {
        warn!(
            "Optimizer cancel rejected for non-admin user '{}'",
            ctx.username
        );
        return resp;
    }
    if let Err(resp) = require_content_type(&headers, "application/json") {
        return resp;
    }
    let clear_queued = match parse_cancel_clear_queued(&body) {
        Ok(clear) => clear,
        Err(message) => {
            warn!("Optimizer cancel rejected: {}", message);
            return json_error(StatusCode::BAD_REQUEST, message);
        }
    };
    match video_optimizer::cancel_active(&state, clear_queued).await {
        Ok(value) => {
            info!(
                "Optimizer cancel by '{}': clearQueued={} result={}",
                ctx.username, clear_queued, value
            );
            (StatusCode::OK, Json(value)).into_response()
        }
        Err(e) => {
            error!("Optimizer cancel failed: {}", e);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to cancel optimizer jobs",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_config() -> VideoOptimizationConfig {
        VideoOptimizationConfig::default()
    }

    #[test]
    fn config_validation_rejects_empty_bad_and_out_of_range_payloads() {
        let cfg = default_config();
        assert!(parse_config_request("", &cfg).is_err());
        assert!(parse_config_request("{}", &cfg).is_err());
        assert!(parse_config_request("not json", &cfg).is_err());
        assert!(parse_config_request("{\"preset\":\"warp9\"}", &cfg).is_err());
        assert!(parse_config_request("{\"minSavingsPercent\":-1}", &cfg).is_err());
        assert!(parse_config_request("{\"minSavingsPercent\":91}", &cfg).is_err());
        assert!(parse_config_request("{\"enabled\":\"yes\"}", &cfg).is_err());
    }

    #[test]
    fn config_validation_applies_partial_updates() {
        let cfg = default_config();
        let updated = parse_config_request(
            "{\"enabled\":true,\"preset\":\"Space_Saver\",\"minSavingsPercent\":10}",
            &cfg,
        )
        .expect("valid config");
        assert!(updated.enabled);
        assert_eq!(updated.preset, "space_saver");
        assert_eq!(updated.min_savings_percent, 10);

        let only_toggle = parse_config_request("{\"enabled\":false}", &cfg).expect("valid toggle");
        assert!(!only_toggle.enabled);
        assert_eq!(only_toggle.preset, cfg.preset);
        assert_eq!(only_toggle.min_savings_percent, cfg.min_savings_percent);
    }

    #[test]
    fn enqueue_validation_dedupes_and_rejects_invalid_selection() {
        let parsed = parse_enqueue_request(
            "{\"videoIds\":[5,5,7],\"seriesTitles\":[\" Show \",\"Show\",\"\"],\"preset\":\"High_Quality\"}",
        )
        .expect("valid enqueue");
        assert_eq!(parsed.video_ids, vec![5, 7]);
        assert_eq!(parsed.series_titles, vec!["Show".to_string()]);
        assert_eq!(parsed.preset.as_deref(), Some("high_quality"));

        assert!(parse_enqueue_request("").is_err());
        assert!(parse_enqueue_request("{\"videoIds\":[]}").is_err());
        assert!(parse_enqueue_request("{\"videoIds\":[0]}").is_err());
        assert!(parse_enqueue_request("{\"videoIds\":[-3]}").is_err());
        assert!(parse_enqueue_request("{\"seriesTitles\":[\"  \"]}").is_err());
        assert!(parse_enqueue_request("{\"videoIds\":[1],\"preset\":\"nope\"}").is_err());
        assert!(parse_enqueue_request("{\"videoIds\":\"one\"}").is_err());

        let series_only =
            parse_enqueue_request("{\"seriesTitles\":[\"Alpha\"]}").expect("series-only enqueue");
        assert!(series_only.video_ids.is_empty());
        assert_eq!(series_only.series_titles, vec!["Alpha".to_string()]);
        assert!(series_only.preset.is_none());
    }

    #[test]
    fn cancel_defaults_to_clearing_queue_and_rejects_bad_json() {
        assert!(parse_cancel_clear_queued("").expect("empty"));
        assert!(parse_cancel_clear_queued("{}").expect("default"));
        assert!(!parse_cancel_clear_queued("{\"clearQueued\":false}").expect("explicit"));
        assert!(parse_cancel_clear_queued("{bad").is_err());
        assert!(parse_cancel_clear_queued("{\"clearQueued\":\"no\"}").is_err());
    }

    #[test]
    fn mutating_endpoints_require_admin() {
        let member = AuthContext {
            session_id: "s".to_string(),
            user_id: 2,
            username: "member".to_string(),
            group_name: None,
            is_admin: false,
        };
        let admin = AuthContext {
            is_admin: true,
            ..member.clone()
        };
        assert!(require_admin(&member).is_err());
        let err = require_admin(&member).expect_err("forbidden response");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(require_admin(&admin).is_ok());
    }
}
