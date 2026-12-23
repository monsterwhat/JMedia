//! `/api/installation/*`, `/api/import/*`, the installation-related
//! `/api/settings/*` endpoints and `/ws/import-status/{profileId}`
//! (port of `API/Rest/InstallationApi.java`, `API/Rest/ImportApi.java`,
//! `API/Rest/SettingsApi.java` install routes and `API/WS/ImportStatusSocket.java`).

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use jmedia_db::settings_repo;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::http::{err, ok};
use crate::installation::UpdateComponentError;
use crate::middleware::AuthContext;

#[derive(Clone, Copy)]
enum Tool {
    PackageManager,
    Python,
    Node,
    Ffmpeg,
    Spotdl,
    Ytdlp,
    Parakeet,
    Tesseract,
    Deno,
}

async fn run_install(state: &AppState, tool: Tool, profile_id: i64) -> Result<(), String> {
    let pid = Some(profile_id);
    match tool {
        Tool::PackageManager => state.installation.install_package_manager(pid).await,
        Tool::Python => state.installation.install_python(pid).await,
        Tool::Node => state.installation.install_node(pid).await,
        Tool::Ffmpeg => state.installation.install_ffmpeg(pid).await,
        Tool::Spotdl => state.installation.install_spotdl(pid).await.map(|_| ()),
        Tool::Ytdlp => state.installation.install_ytdlp(pid).await,
        Tool::Parakeet => state.installation.install_parakeet(pid).await,
        Tool::Tesseract => state.installation.install_tesseract(pid).await,
        Tool::Deno => state.installation.install_deno(pid).await,
    }
}

async fn run_uninstall(state: &AppState, tool: Tool, profile_id: i64) -> Result<(), String> {
    let pid = Some(profile_id);
    match tool {
        Tool::Python => state.installation.uninstall_python(pid).await,
        Tool::Node => state.installation.uninstall_node(pid).await,
        Tool::Ffmpeg => state.installation.uninstall_ffmpeg(pid).await,
        Tool::Spotdl => state.installation.uninstall_spotdl(pid).await,
        Tool::Ytdlp => state.installation.uninstall_ytdlp(pid).await,
        Tool::Parakeet => state.installation.uninstall_parakeet(pid).await,
        Tool::Tesseract => state.installation.uninstall_tesseract(pid).await,
        _ => Err("Unsupported uninstall component".to_string()),
    }
}

macro_rules! install_endpoint {
    ($name:ident, $tool:expr, $started:expr, $err_log:expr, $err_prefix:expr) => {
        pub async fn $name(State(state): State<AppState>, Path(profile_id): Path<i64>) -> Response {
            match run_install(&state, $tool, profile_id).await {
                Ok(()) => ok($started),
                Err(e) => {
                    tracing::error!("{}{}", $err_log, e);
                    err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("{}{}", $err_prefix, e),
                    )
                }
            }
        }
    };
}

macro_rules! uninstall_endpoint {
    ($name:ident, $tool:expr, $started:expr, $err_log:expr, bare) => {
        pub async fn $name(State(state): State<AppState>, Path(profile_id): Path<i64>) -> Response {
            match run_uninstall(&state, $tool, profile_id).await {
                Ok(()) => ok($started),
                Err(e) => {
                    tracing::error!("{}{}", $err_log, e);
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
    };
    ($name:ident, $tool:expr, $started:expr, $err_log:expr, $err_prefix:expr) => {
        pub async fn $name(State(state): State<AppState>, Path(profile_id): Path<i64>) -> Response {
            match run_uninstall(&state, $tool, profile_id).await {
                Ok(()) => ok($started),
                Err(e) => {
                    tracing::error!("{}{}", $err_log, e);
                    err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("{}{}", $err_prefix, e),
                    )
                }
            }
        }
    };
}

// ------------------------------------------------------------ InstallationApi

pub async fn installation_status(State(state): State<AppState>) -> Response {
    ok(state.installation.get_installation_status().await)
}

install_endpoint!(
    installation_install_package_manager,
    Tool::PackageManager,
    "Package manager installation started",
    "Error installing package manager: ",
    "Error installing package manager: "
);
install_endpoint!(
    installation_install_python,
    Tool::Python,
    "Python installation started",
    "Error installing Python: ",
    "Error installing Python: "
);
install_endpoint!(
    installation_install_ffmpeg,
    Tool::Ffmpeg,
    "FFmpeg installation started",
    "Error installing FFmpeg: ",
    "Error installing FFmpeg: "
);
install_endpoint!(
    installation_install_spotdl,
    Tool::Spotdl,
    "SpotDL installation started",
    "Error installing SpotDL: ",
    "Error installing SpotDL: "
);
install_endpoint!(
    installation_install_parakeet,
    Tool::Parakeet,
    "Parakeet installation started",
    "Error installing Parakeet: ",
    "Error installing Parakeet: "
);
install_endpoint!(
    installation_install_tesseract,
    Tool::Tesseract,
    "Tesseract installation started",
    "Error installing Tesseract: ",
    "Error installing Tesseract: "
);

pub async fn installation_install_all(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
) -> Response {
    match state
        .installation
        .install_all_requirements(Some(profile_id))
        .await
    {
        Ok(()) => ok("All requirements installation started"),
        Err(e) => {
            error!("Error installing all requirements: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error installing all requirements: {e}"),
            )
        }
    }
}

uninstall_endpoint!(
    installation_uninstall_python,
    Tool::Python,
    "Python uninstallation started",
    "Error uninstalling Python: ",
    "Error uninstalling Python: "
);
uninstall_endpoint!(
    installation_uninstall_ffmpeg,
    Tool::Ffmpeg,
    "FFmpeg uninstallation started",
    "Error uninstalling FFmpeg: ",
    bare
);
uninstall_endpoint!(
    installation_uninstall_spotdl,
    Tool::Spotdl,
    "SpotDL uninstallation started",
    "Error uninstalling SpotDL: ",
    "Error uninstalling SpotDL: "
);
uninstall_endpoint!(
    installation_uninstall_parakeet,
    Tool::Parakeet,
    "Parakeet uninstallation started",
    "Error uninstalling Parakeet: ",
    "Error uninstalling Parakeet: "
);
uninstall_endpoint!(
    installation_uninstall_tesseract,
    Tool::Tesseract,
    "Tesseract uninstallation started",
    "Error uninstalling Tesseract: ",
    "Error uninstalling Tesseract: "
);

// ----------------------------------------------------------------- ImportApi

pub async fn import_status() -> Response {
    ok("Import service is running")
}

pub async fn import_default_download_path(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => {
            let library_path = settings.library_path.unwrap_or_default();
            if library_path.trim().is_empty() {
                return err(
                    StatusCode::NOT_FOUND,
                    "Music library path not configured in settings.",
                );
            }
            let import_path = std::path::PathBuf::from(library_path).join("import");
            ok(import_path.to_string_lossy().to_string())
        }
        Err(e) => {
            error!("Error getting default Import download path: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error getting default Import download path: {e}"),
            )
        }
    }
}

pub async fn import_download(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    _body: String,
) -> Response {
    state.import.start_download(
        "",
        Some(String::new()),
        None,
        None,
        Some(String::new()),
        Some(String::new()),
        false,
        Some(profile_id),
    );
    ok("Download started")
}

pub async fn import_is_importing(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    ok(state.import.is_importing())
}

pub async fn import_output_cache(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    ok(state.import.get_output_cache())
}

install_endpoint!(
    import_install_package_manager,
    Tool::PackageManager,
    "Package manager installation started",
    "Error installing package manager: ",
    "Error installing package manager: "
);
install_endpoint!(
    import_install_choco,
    Tool::PackageManager,
    "Package manager installation started",
    "Error installing package manager: ",
    "Error installing package manager: "
);
install_endpoint!(
    import_install_python,
    Tool::Python,
    "Python installation started",
    "Error installing Python: ",
    "Error installing Python: "
);
install_endpoint!(
    import_install_node,
    Tool::Node,
    "Node.js installation started",
    "Error installing Node.js: ",
    "Error installing Node.js: "
);
install_endpoint!(
    import_install_ffmpeg,
    Tool::Ffmpeg,
    "FFmpeg installation started",
    "Error installing FFmpeg: ",
    "Error installing FFmpeg: "
);
install_endpoint!(
    import_install_spotdl,
    Tool::Spotdl,
    "SpotDL installation started",
    "Error installing SpotDL: ",
    "Error installing SpotDL: "
);
install_endpoint!(
    import_install_ytdlp,
    Tool::Ytdlp,
    "yt-dlp installation started",
    "Error installing yt-dlp: ",
    "Error installing yt-dlp: "
);
install_endpoint!(
    import_install_parakeet,
    Tool::Parakeet,
    "Parakeet installation started",
    "Error installing Parakeet: ",
    "Error installing Parakeet: "
);
install_endpoint!(
    import_install_tesseract,
    Tool::Tesseract,
    "Tesseract installation started",
    "Error installing Tesseract: ",
    "Error installing Tesseract: "
);
install_endpoint!(
    import_install_deno,
    Tool::Deno,
    "Deno installation started",
    "Error installing Deno: ",
    "Error installing Deno: "
);

uninstall_endpoint!(
    import_uninstall_python,
    Tool::Python,
    "Python uninstallation started",
    "Error uninstalling Python: ",
    "Error uninstalling Python: "
);
uninstall_endpoint!(
    import_uninstall_node,
    Tool::Node,
    "Node.js uninstallation started",
    "Error uninstalling Node.js: ",
    "Error uninstalling Node.js: "
);
uninstall_endpoint!(
    import_uninstall_ffmpeg,
    Tool::Ffmpeg,
    "FFmpeg uninstallation started",
    "Error uninstalling FFmpeg: ",
    bare
);
uninstall_endpoint!(
    import_uninstall_spotdl,
    Tool::Spotdl,
    "SpotDL uninstallation started",
    "Error uninstalling SpotDL: ",
    "Error uninstalling SpotDL: "
);
uninstall_endpoint!(
    import_uninstall_ytdlp,
    Tool::Ytdlp,
    "yt-dlp uninstallation started",
    "Error uninstalling yt-dlp: ",
    "Error uninstalling yt-dlp: "
);
uninstall_endpoint!(
    import_uninstall_parakeet,
    Tool::Parakeet,
    "Parakeet uninstallation started",
    "Error uninstalling Parakeet: ",
    "Error uninstalling Parakeet: "
);
uninstall_endpoint!(
    import_uninstall_tesseract,
    Tool::Tesseract,
    "Tesseract uninstallation started",
    "Error uninstalling Tesseract: ",
    "Error uninstalling Tesseract: "
);

pub async fn import_update_component(
    State(state): State<AppState>,
    Path((component, profile_id)): Path<(String, i64)>,
) -> Response {
    let normalized = component.to_ascii_lowercase();
    match state
        .installation
        .update_component(&normalized, Some(profile_id))
        .await
    {
        Ok(true) => ok(format!("{component} updated successfully")),
        Ok(false) => err(StatusCode::CONFLICT, "An update is already in progress"),
        Err(UpdateComponentError::Unknown(message)) => {
            warn!("Update rejected for {}: {}", component, message);
            err(StatusCode::BAD_REQUEST, message)
        }
        Err(UpdateComponentError::Failed(e)) => {
            error!("Error updating {}: {}", component, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error updating {component}: {e}"),
            )
        }
    }
}

// -------------------------------------------------------- SettingsApi extras

pub async fn settings_get_install_status(
    State(state): State<AppState>,
    Path(_profile_id): Path<i64>,
) -> Response {
    ok(state.installation.get_installation_status().await)
}

#[derive(Debug, Deserialize)]
pub struct UpdateYtDlpQuery {
    pub channel: Option<String>,
}

pub async fn settings_update_ytdlp(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
    Query(query): Query<UpdateYtDlpQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    let raw_channel = match query.channel {
        Some(channel) if !channel.trim().is_empty() => channel,
        _ => match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(row) => row
                .youtube_update_channel
                .unwrap_or_else(|| "STABLE".to_string()),
            Err(e) => {
                error!("Failed to update yt-dlp: settings load failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to update yt-dlp: {e}"),
                );
            }
        },
    };
    let upper = raw_channel.to_ascii_uppercase();
    let channel_name = match upper.as_str() {
        "STABLE" => "stable",
        "NIGHTLY" => "nightly",
        "MASTER" => "master",
        _ => {
            let message = format!(
                "Failed to update yt-dlp: No enum constant Models.Settings.Settings.YtDlpUpdateChannel.{upper}"
            );
            error!("{}", message);
            return err(StatusCode::INTERNAL_SERVER_ERROR, message);
        }
    };
    info!("Updating yt-dlp to channel: {}", channel_name);
    let installation = state.installation.clone();
    let requested_channel = channel_name.to_string();
    tokio::spawn(async move {
        match installation
            .update_component("ytdlp", Some(profile_id))
            .await
        {
            Ok(true) => info!("yt-dlp updated (requested channel: {})", requested_channel),
            Ok(false) => warn!(
                "yt-dlp update skipped (requested channel: {}): another update is already in progress",
                requested_channel
            ),
            Err(UpdateComponentError::Unknown(message)) => {
                error!("Failed to update yt-dlp: {}", message);
            }
            Err(UpdateComponentError::Failed(e)) => {
                error!("Failed to update yt-dlp: {}", e);
            }
        }
    });
    ok(format!("yt-dlp update initiated to {channel_name} channel"))
}

pub async fn settings_install_requirements(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(profile_id): Path<i64>,
) -> Response {
    if !ctx.is_admin {
        return StatusCode::FORBIDDEN.into_response();
    }
    info!("Installation process started for profile: {}", profile_id);
    let import = state.import.clone();
    tokio::spawn(async move {
        match import.install_requirements(Some(profile_id)).await {
            Ok(()) => info!("Installation process completed successfully"),
            Err(e) => error!("Installation failed: {}", e),
        }
    });
    ok("Installation process started")
}

// ------------------------------------------------------- ImportStatusSocket

type WsSender = SplitSink<WebSocket, Message>;

async fn send_text(sender: &mut WsSender, text: String, profile_id: i64) -> bool {
    match sender.send(Message::Text(text.into())).await {
        Ok(()) => true,
        Err(e) => {
            debug!(
                "ImportStatusSocket: failed to send to profile {}: {}",
                profile_id, e
            );
            false
        }
    }
}

pub async fn import_status_ws(
    State(state): State<AppState>,
    Path(profile_id): Path<i64>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| handle_import_socket(socket, state, profile_id))
}

async fn handle_import_socket(socket: WebSocket, state: AppState, profile_id: i64) {
    let (mut sender, mut receiver) = socket.split();
    let mut events = state.installation.hub().subscribe();

    // OnOpen: installation status JSON, output cache, in-progress marker.
    let status = state.installation.get_installation_status().await;
    match serde_json::to_string(&status) {
        Ok(json) => {
            if !send_text(&mut sender, json, profile_id).await {
                return;
            }
        }
        Err(e) => {
            error!(
                "ImportStatusSocket: failed to serialize installation status: {}",
                e
            );
            if !send_text(
                &mut sender,
                "ERROR: Unable to load installation status.".to_string(),
                profile_id,
            )
            .await
            {
                return;
            }
        }
    }
    let history = state.import.get_output_cache();
    if !history.is_empty() && !send_text(&mut sender, history, profile_id).await {
        return;
    }
    if state.import.is_importing()
        && !send_text(&mut sender, "[IMPORT_IN_PROGRESS]".to_string(), profile_id).await
    {
        return;
    }

    loop {
        tokio::select! {
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !handle_client_message(&state, profile_id, text.as_str(), &mut sender).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            debug!("ImportStatusSocket: pong failed for profile {}", profile_id);
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        debug!("ImportStatusSocket: session for profile {} closed", profile_id);
                        break;
                    }
                    Some(Err(e)) => {
                        warn!("ImportStatusSocket: error for profile {}: {}", profile_id, e);
                        break;
                    }
                }
            }
            ev = events.recv() => {
                match ev {
                    Ok((Some(target), message)) if target == profile_id => {
                        if !send_text(&mut sender, message, profile_id).await {
                            break;
                        }
                    }
                    // Other-profile broadcasts and null-profile broadcasts are
                    // dropped, matching ImportStatusSocket.broadcast's filter.
                    Ok(_) => {}
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("ImportStatusSocket: profile {} lagged, skipped {} message(s)", profile_id, skipped);
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportRequest {
    #[serde(rename = "type")]
    request_type: Option<String>,
    url: Option<String>,
    urls: Option<Vec<String>>,
    format: Option<String>,
    download_threads: Option<i64>,
    search_threads: Option<i64>,
    download_path: Option<String>,
    playlist_name: Option<String>,
    queue_after_download: Option<bool>,
}

async fn handle_client_message(
    state: &AppState,
    profile_id: i64,
    text: &str,
    sender: &mut WsSender,
) -> bool {
    debug!(
        profile_id,
        message_len = text.len(),
        "ImportStatusSocket: received message"
    );
    let request = match serde_json::from_str::<ImportRequest>(text) {
        Ok(request) => request,
        Err(e) => {
            warn!("ImportStatusSocket: failed to parse import request: {}", e);
            return send_text(
                sender,
                "ERROR: Invalid request format.".to_string(),
                profile_id,
            )
            .await;
        }
    };
    let ImportRequest {
        request_type,
        url,
        urls,
        format,
        download_threads,
        search_threads,
        download_path,
        playlist_name,
        queue_after_download,
    } = request;
    match request_type.as_deref() {
        Some("start-import") => {
            let urls_to_process = match urls {
                Some(list) if !list.is_empty() => list,
                _ => match url {
                    Some(single) if !single.trim().is_empty() => vec![single],
                    _ => {
                        return send_text(
                            sender,
                            "ERROR: No URLs provided for import.".to_string(),
                            profile_id,
                        )
                        .await;
                    }
                },
            };
            state.import.start_downloads(
                urls_to_process,
                format,
                download_threads,
                search_threads,
                download_path,
                playlist_name,
                queue_after_download.unwrap_or(false),
                Some(profile_id),
            );
        }
        Some("cancel-import") => state.import.cancel_import(),
        _ => {}
    }
    true
}
