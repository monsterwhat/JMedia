use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_core::api::ApiResponse;
use serde_json::{Value, json};

use crate::AppState;

/// Health endpoint mirroring Quarkus SmallRye Health `/q/health` (including
/// the pretty-printed JSON body, content type and `no-store` cache header).
pub async fn health(State(state): State<AppState>) -> Response {
    let music_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.music_db)
        .await
        .is_ok();
    let default_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.settings)
        .await
        .is_ok();
    let video_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.video_db)
        .await
        .is_ok();
    let all_ok = music_ok && default_ok && video_ok;
    let up = |ok: bool| if ok { "UP" } else { "DOWN" };
    let body = format!(
        concat!(
            "{{\n",
            "    \"status\": \"{}\",\n",
            "    \"checks\": [\n",
            "        {{\n",
            "            \"name\": \"Database connections health check\",\n",
            "            \"status\": \"{}\",\n",
            "            \"data\": {{\n",
            "                \"music\": \"{}\",\n",
            "                \"<default>\": \"{}\",\n",
            "                \"video\": \"{}\"\n",
            "            }}\n",
            "        }}\n",
            "    ]\n",
            "}}"
        ),
        up(all_ok),
        up(all_ok),
        up(music_ok),
        up(default_ok),
        up(video_ok)
    );
    let status = if all_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json; charset=UTF-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Version/info endpoint using the shared API envelope.
pub async fn version(State(state): State<AppState>) -> Json<ApiResponse<Value>> {
    let db_ok: bool = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.settings)
        .await
        .is_ok();

    Json(ApiResponse::success(json!({
        "name": "jmedia",
        "version": jmedia_core::VERSION,
        "runtime": "rust",
        "settingsDbReachable": db_ok,
    })))
}
