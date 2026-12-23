//! `/api/setup` endpoints — port of `API/Rest/SetupApi.java`.

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use jmedia_db::settings_repo;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::http::{err, ok};
use crate::middleware::AuthContext;
use crate::settings_api::validate_path;

#[derive(Debug, Deserialize)]
pub struct CompleteSetupForm {
    #[serde(rename = "musicLibraryPath")]
    pub music_library_path: Option<String>,
    #[serde(rename = "videoLibraryPath")]
    pub video_library_path: Option<String>,
    #[serde(rename = "installImportFeatures")]
    pub install_import_features: Option<String>,
    #[serde(rename = "outputFormat")]
    pub output_format: Option<String>,
    #[serde(rename = "downloadThreads")]
    pub download_threads: Option<String>,
    #[serde(rename = "searchThreads")]
    pub search_threads: Option<String>,
    #[serde(rename = "runAsService")]
    pub run_as_service: Option<String>,
}

fn parse_form_bool(v: Option<&str>) -> Option<bool> {
    // JAX-RS Boolean parameter conversion is `Boolean.valueOf`.
    v.map(|s| s.eq_ignore_ascii_case("true"))
}

/// `GET /api/setup/status`
pub async fn status(State(state): State<AppState>) -> Response {
    let is_first = settings_repo::first_time_setup(&state.settings)
        .await
        .unwrap_or(true);
    ok(json!({ "isFirstTimeSetup": is_first }))
}

/// `POST /api/setup/validate-paths`
pub async fn validate_paths(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(paths): Json<Map<String, Value>>,
) -> Response {
    let first_time = settings_repo::first_time_setup(&state.settings)
        .await
        .unwrap_or(true);
    if !first_time && !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut validation = Map::new();
    if let Some(music) = paths
        .get("musicLibraryPath")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        validation.insert(
            "musicLibraryValid".into(),
            Value::Bool(validate_path(music).await),
        );
    }
    if let Some(video) = paths
        .get("videoLibraryPath")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        validation.insert(
            "videoLibraryValid".into(),
            Value::Bool(validate_path(video).await),
        );
    }
    ok(Value::Object(validation))
}

/// `POST /api/setup/complete` (application/x-www-form-urlencoded)
pub async fn complete(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Form(form): Form<CompleteSetupForm>,
) -> Response {
    // JAX-RS converts @FormParam Integer before invoking the resource
    // method; present-but-invalid values answer 404.
    let download_threads = match form.download_threads.as_deref() {
        None => None,
        Some(raw) => match raw.parse::<i32>() {
            Ok(value) => Some(i64::from(value)),
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    let search_threads = match form.search_threads.as_deref() {
        None => None,
        Some(raw) => match raw.parse::<i32>() {
            Ok(value) => Some(i64::from(value)),
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    if !ctx.is_admin {
        return err(StatusCode::FORBIDDEN, "Admin access required");
    }
    let mut s = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("setup: settings load failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to complete setup: settings unavailable",
            );
        }
    };

    if let Some(p) = form
        .music_library_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        s.library_path = Some(p.to_string());
    }
    if let Some(p) = form
        .video_library_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        s.video_library_path = Some(p.to_string());
    }
    if parse_form_bool(form.install_import_features.as_deref()) == Some(true) {
        s.output_format = Some(
            form.output_format
                .clone()
                .unwrap_or_else(|| "mp3".to_string()),
        );
        s.download_threads = Some(download_threads.unwrap_or(4));
        s.search_threads = Some(search_threads.unwrap_or(4));
    }
    if let Some(v) = parse_form_bool(form.run_as_service.as_deref()) {
        s.run_as_service = Some(v);
    }
    s.first_time_setup = Some(false);

    if let Err(e) = settings_repo::save_settings(&state.settings, &s).await {
        tracing::error!("setup: settings save failed: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to complete setup: could not save settings",
        );
    }
    tracing::info!("Setup completed");
    ok(json!({ "success": true, "message": "Setup completed successfully" }))
}

/// `POST /api/setup/install-requirements`
pub async fn install_requirements(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    // SetupApi starts installation in a background thread for the default profile.
    let import = state.import.clone();
    tokio::spawn(async move {
        match import.install_requirements(Some(1)).await {
            Ok(()) => tracing::info!("Installation process completed successfully"),
            Err(e) => tracing::error!("Installation failed: {}", e),
        }
    });
    ok("Installation process started")
}

/// `POST /api/setup/reset`
pub async fn reset(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    match settings_repo::set_first_time_setup(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
        true,
    )
    .await
    {
        Ok(()) => ok("Setup reset successfully"),
        Err(e) => {
            tracing::error!("setup reset failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to reset setup: settings unavailable",
            )
        }
    }
}
