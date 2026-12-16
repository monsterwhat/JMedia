//! `/api/system/*` endpoints (port of `API/Rest/SystemAPI.java`).

use axum::extract::State;
use axum::response::Response;

use crate::AppState;
use crate::http::ok;

/// `GET /api/system/gpu-info`
pub async fn get_gpu_info(State(state): State<AppState>) -> Response {
    ok(state.gpu.get_best_selection().await)
}

/// `GET /api/system/codec-capabilities`
pub async fn get_codec_capabilities(State(state): State<AppState>) -> Response {
    ok(state.ffmpeg.codec_capabilities().await)
}
