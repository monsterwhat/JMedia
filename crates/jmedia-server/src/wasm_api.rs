//! `/wasm/{name}` — serves the JASSUB WebAssembly binaries with
//! `Content-Type: application/wasm` (port of `API/Rest/WasmAssetResource.java`).

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use tracing::{error, warn};

use crate::AppState;

const ALLOWED: [&str; 2] = ["jassub-worker.wasm", "jassub-worker-modern.wasm"];

/// `GET /wasm/{name}`
pub async fn get_wasm(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if !ALLOWED.contains(&name.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = state
        .config
        .assets_dir
        .join("META-INF-resources")
        .join("lib")
        .join("jassub")
        .join("wasm")
        .join(&name);
    match tokio::fs::read(&path).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/wasm")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(bytes))
            .unwrap_or_else(|e| {
                error!("Could not build WASM asset response for {}: {}", name, e);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!(
                "WASM asset missing from the classpath: META-INF/resources/lib/jassub/wasm/{}",
                name
            );
            StatusCode::NOT_FOUND.into_response()
        }
        Err(e) => {
            error!("Could not read WASM asset {}: {}", name, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
