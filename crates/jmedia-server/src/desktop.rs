//! Desktop startup behavior (port of `Controllers/DesktopController.java`).
//!
//! Java `@Startup` behavior reproduced here:
//!
//! 1. Logs the GPL banner, `"Application starting..."`, `"Application started."`.
//! 2. Adds a system tray icon (tooltip `"JMedia"`, popup menu `"Open JMedia"` /
//!    `"Exit"`, double-click opens the app) when `SystemTray.isSupported()`.
//!    The Java icon is `META-INF/resources/logo.png`; the Rust asset lives at
//!    `<assets_dir>/META-INF-resources/logo.png` (with fallbacks).
//!    If the image is missing Java logs `"Failed to load tray icon image!"`.
//! 3. Opens the default browser at `http://localhost:8080` (or
//!    `http://localhost:8080/setup` while first-time setup is pending) when
//!    `Desktop.isDesktopSupported()`.
//! 4. Schedules `UpdateService.checkForUpdatesAsync()` on startup: if an update
//!    is available, persists `lastUpdateCheck` and logs the release tag.
//! 5. Tracks `activeClients` / `hasHadClient` via `clientConnected()` /
//!    `clientDisconnected()`.
//! 6. On shutdown stops the scheduler, removes the tray icon and logs
//!    `"Application shutting down."`.
//!
//! Java has no HTTP endpoints for desktop/system desktop info — `SystemAPI`
//! only exposes GPU/codec info (already ported in `system_api.rs`), so no
//! `system_api.rs` change is required.
//!
//! Wiring (see report): `pub mod desktop;` in `lib.rs`; in `main.rs` after the
//! router/listener is ready call
//! `let desktop = jmedia_server::desktop::DesktopController::start(state.clone()).await;`
//! and after `axum::serve(...).await?` call `desktop.shutdown().await;`.
//!
//! Windows tray implementation: a long-lived hidden PowerShell process hosting
//! a WinForms `NotifyIcon`. `Exit` kills the server process tree
//! (`taskkill /PID <server> /T /F`), matching Java `System.exit(0)` after
//! removing the icon; `Open JMedia` / double-click opens the browser URL via
//! `Start-Process`. `DesktopController::shutdown()` terminates the helper.
//!
//! Test/runtime seams: `JMEDIA_HEADLESS=1` (headless detection, disables
//! browser/tray), `JMEDIA_DESKTOP_DISABLE=1` (disable browser/tray launch),
//! `JMEDIA_DESKTOP_BASE_URL` (override the default
//! `http://localhost:8080` target for tests).

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use jmedia_db::settings_repo;
use serde_json::Value;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::native_dialogs;

/// Java `DesktopController` GPL banner (logged after a leading newline).
pub const STARTUP_BANNER: &str = "JMedia - Free Software\n\
This program comes with ABSOLUTELY NO WARRANTY; for details see GPL-3.0.txt.\n\
This is free software, and you are welcome to redistribute it\n\
under certain conditions; see GPL-3.0.txt for details.";

/// Java hardcoded browser URL base (`DesktopController.startBrowser`).
pub const DEFAULT_BASE_URL: &str = "http://localhost:8080";

/// Resolve the desktop browser base URL: `JMEDIA_DESKTOP_BASE_URL` seam or the
/// Java hardcoded `http://localhost:8080`. Trailing slashes are trimmed.
pub fn resolve_desktop_base_url(override_value: Option<String>) -> String {
    override_value
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
}

fn desktop_base_url() -> String {
    resolve_desktop_base_url(std::env::var("JMEDIA_DESKTOP_BASE_URL").ok())
}

/// Java: `setupController.isFirstTimeSetup() ? base + "/setup" : base`.
pub fn desktop_target_url(base_url: &str, first_time_setup: bool) -> String {
    let base = base_url.trim_end_matches('/');
    if first_time_setup {
        format!("{base}/setup")
    } else {
        base.to_string()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartupUpdateOutcome {
    UpdateAvailable(String),
    NoUpdate,
    Failed(String),
}

/// Parse the `{success,data,error}` payload returned by
/// `update_api::get_latest_info` into the equivalent of Java
/// `UpdateService.checkForUpdates()` + `UpdateInfo.isUpdateAvailable()`.
pub fn parse_startup_update_response(body: &Value) -> StartupUpdateOutcome {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("invalid response")
            .to_string();
        return StartupUpdateOutcome::Failed(msg);
    }
    let Some(data) = body.get("data") else {
        return StartupUpdateOutcome::Failed("invalid response".to_string());
    };
    if !data
        .get("updateAvailable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return StartupUpdateOutcome::NoUpdate;
    }
    match data
        .get("latestRelease")
        .and_then(|r| r.get("tagName"))
        .and_then(Value::as_str)
    {
        Some(tag) if !tag.is_empty() => StartupUpdateOutcome::UpdateAvailable(tag.to_string()),
        _ => StartupUpdateOutcome::Failed("missing latest release tag".to_string()),
    }
}

struct TrayHandle {
    child: tokio::process::Child,
}

/// Port of `Controllers/DesktopController.java`.
pub struct DesktopController {
    active_clients: AtomicI32,
    has_had_client: AtomicBool,
    base_url: String,
    tray: tokio::sync::Mutex<Option<TrayHandle>>,
    update_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl DesktopController {
    /// Java `@Startup onStart(@Observes StartupEvent ev)`: logs banner,
    /// starts tray and browser, schedules startup update check.
    pub async fn start(state: AppState) -> Self {
        let base_url = desktop_base_url();
        Self::start_with_base_url(state, base_url).await
    }

    /// Same as [`DesktopController::start`] with an explicit browser base URL.
    pub async fn start_with_base_url(state: AppState, base_url: String) -> Self {
        info!("\n{}", STARTUP_BANNER);
        info!("Application starting...");

        let first_time = match settings_repo::first_time_setup(&state.settings).await {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "Desktop startup: could not read first-time setup flag, assuming true: {}",
                    e
                );
                true
            }
        };
        let url = desktop_target_url(&base_url, first_time);

        let tray = start_tray_icon(&base_url, &state).await;

        let controller = Self {
            active_clients: AtomicI32::new(0),
            has_had_client: AtomicBool::new(false),
            base_url,
            tray: tokio::sync::Mutex::new(tray),
            update_task: std::sync::Mutex::new(None),
        };

        controller.start_browser(&url).await;
        info!("Application started.");

        // Check for updates on startup (`checkForUpdatesOnStartup`).
        controller.check_for_updates_on_startup(state);

        controller
    }

    /// Browser base URL used for startup/tray open actions.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Java `startBrowser`: opens the target URL when desktop is supported.
    async fn start_browser(&self, url: &str) {
        if native_dialogs::desktop_disabled_by_env() {
            debug!("Desktop browser launch skipped (JMEDIA_DESKTOP_DISABLE)");
            return;
        }
        if !native_dialogs::is_desktop_supported() {
            debug!("Desktop browser launch skipped: desktop not supported (headless)");
            return;
        }
        open_browser_url(url).await;
    }

    /// Java `checkForUpdatesOnStartup`: submit `checkForUpdatesAsync` to the
    /// single-thread scheduler. Logs `"Error scheduling update check"` on
    /// failure.
    pub fn check_for_updates_on_startup(&self, state: AppState) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let state_for_task = state.clone();
                let join = handle.spawn(async move {
                    run_startup_update_check(state_for_task).await;
                });
                match self.update_task.lock() {
                    Ok(mut slot) => *slot = Some(join),
                    Err(e) => {
                        error!("Error scheduling update check: {}", e);
                        join.abort();
                    }
                }
            }
            Err(e) => error!("Error scheduling update check: {}", e),
        }
    }

    /// Java `clientConnected()`.
    pub fn client_connected(&self) {
        info!("Client connected.");
        self.active_clients.fetch_add(1, Ordering::SeqCst);
        self.has_had_client.store(true, Ordering::SeqCst);
    }

    /// Java `clientDisconnected()` (clamps to zero).
    pub fn client_disconnected(&self) {
        info!("Client disconnected.");
        let count = self.active_clients.fetch_sub(1, Ordering::SeqCst) - 1;
        if count < 0 {
            self.active_clients.store(0, Ordering::SeqCst);
        }
    }

    /// Java `getActiveClients()`.
    pub fn active_clients(&self) -> i32 {
        self.active_clients.load(Ordering::SeqCst)
    }

    /// Java `hasHadClient`.
    pub fn has_had_client(&self) -> bool {
        self.has_had_client.load(Ordering::SeqCst)
    }

    /// Java `@PreDestroy shutdownScheduler()`: stop the scheduler, remove the
    /// tray icon, log `"Application shutting down."`.
    pub async fn shutdown(&self) {
        let task = match self.update_task.lock() {
            Ok(mut slot) => slot.take(),
            Err(e) => {
                warn!("Desktop shutdown: update task lock poisoned: {}", e);
                None
            }
        };
        if let Some(handle) = task {
            handle.abort();
        }
        let tray = self.tray.lock().await.take();
        if let Some(mut tray) = tray {
            match tray.child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) => {
                    if let Err(e) = tray.child.kill().await {
                        warn!("Desktop shutdown: could not stop tray helper: {}", e);
                    }
                    if let Err(e) = tray.child.wait().await {
                        warn!("Desktop shutdown: could not reap tray helper: {}", e);
                    }
                }
                Err(e) => warn!("Desktop shutdown: tray helper state check failed: {}", e),
            }
        }
        info!("Application shutting down.");
    }
}

// ---------------------------------------------------------------- update check

async fn run_startup_update_check(state: AppState) {
    let response = crate::update_api::get_latest_info(axum::extract::State(state.clone())).await;
    let bytes = match axum::body::to_bytes(response.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            error!("Error checking for updates: {}", e);
            return;
        }
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            error!("Error checking for updates: {}", e);
            return;
        }
    };
    match parse_startup_update_response(&body) {
        StartupUpdateOutcome::UpdateAvailable(tag) => {
            let mut settings = match settings_repo::get_or_create_settings(
                &state.settings,
                &state.config.default_music_path,
                &state.config.default_video_path,
            )
            .await
            {
                Ok(s) => s,
                Err(e) => {
                    error!("Error checking for updates: {}", e);
                    return;
                }
            };
            settings.last_update_check = Some(crate::now_rfc3339());
            if let Err(e) = settings_repo::save_settings(&state.settings, &settings).await {
                error!("Error checking for updates: {}", e);
                return;
            }
            // Java notifyUpdateAvailable() currently only logs/prints the tag.
            info!("Update available: {}", tag);
        }
        StartupUpdateOutcome::NoUpdate => {}
        StartupUpdateOutcome::Failed(msg) => {
            if msg.starts_with("Error ")
                || msg.starts_with("Unable to")
                || msg.starts_with("No stable")
            {
                debug!("Startup update check result: {}", msg);
            } else {
                error!("Failed to check for updates: {}", msg);
            }
        }
    }
}

// ---------------------------------------------------------------- browser

/// Open a URL in the OS default browser (equivalent of
/// `Desktop.getDesktop().browse(URI)`). No-op when headless/disabled.
pub async fn open_browser_url(url: &str) {
    if native_dialogs::desktop_disabled_by_env() || !native_dialogs::is_desktop_supported() {
        return;
    }
    let mut cmd = browser_command(url);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(native_dialogs::CREATE_NO_WINDOW);
    let url_for_task = url.to_string();
    match cmd.spawn() {
        Ok(mut child) => {
            tokio::spawn(async move {
                match child.wait().await {
                    Ok(status) if !status.success() => warn!(
                        "Browser launch for {} exited with {:?}",
                        url_for_task,
                        status.code()
                    ),
                    Ok(_) => {}
                    Err(e) => warn!(
                        "Browser launch for {} could not be reaped: {}",
                        url_for_task, e
                    ),
                }
            });
        }
        Err(e) => warn!("Failed to open browser for {}: {}", url, e),
    }
}

fn browser_command(url: &str) -> tokio::process::Command {
    if cfg!(windows) {
        let mut c = tokio::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler").arg(url);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = tokio::process::Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = tokio::process::Command::new("xdg-open");
        c.arg(url);
        c
    }
}

// ---------------------------------------------------------------- tray icon

#[cfg(windows)]
fn windows_tray_script() -> &'static str {
    r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$iconPath = $env:JMEDIA_TRAY_ICON
$parentPid = [int]$env:JMEDIA_TRAY_PARENT_PID
$notify = New-Object System.Windows.Forms.NotifyIcon
$notify.Text = 'JMedia'
$bmp = $null
if ($iconPath -and (Test-Path -LiteralPath $iconPath -PathType Leaf)) {
    $bmp = New-Object System.Drawing.Bitmap($iconPath)
    $notify.Icon = [System.Drawing.Icon]::FromHandle($bmp.GetHicon())
} else {
    $notify.Icon = [System.Drawing.SystemIcons]::Application
    [Console]::Out.WriteLine('Failed to load tray icon image!')
}
$menu = New-Object System.Windows.Forms.ContextMenuStrip
$openItem = New-Object System.Windows.Forms.ToolStripMenuItem('Open JMedia')
$openItem.add_Click({
    # Server evaluates first-time setup at click time (Java listener behavior)
    # and opens the default browser.
    [Console]::Out.WriteLine('OPEN')
    [Console]::Out.Flush()
})
$exitItem = New-Object System.Windows.Forms.ToolStripMenuItem('Exit')
$exitItem.add_Click({
    try {
        $notify.Visible = $false
        $notify.Dispose()
    } catch { }
    # Java DesktopController: remove tray icon, then System.exit(0)
    try { & taskkill.exe /PID $parentPid /T /F | Out-Null } catch { }
    [System.Windows.Forms.Application]::Exit()
})
$menu.Items.Add($openItem) | Out-Null
$menu.Items.Add($exitItem) | Out-Null
$notify.ContextMenuStrip = $menu
$notify.add_MouseDoubleClick({
    [Console]::Out.WriteLine('OPEN')
    [Console]::Out.Flush()
})
$notify.Visible = $true
# If the server is force-killed its tray helper would otherwise linger and
# leave a ghost icon behind; poll the parent PID and remove the icon when gone.
$parentTimer = New-Object System.Windows.Forms.Timer
$parentTimer.Interval = 2000
$parentTimer.add_Tick({
    if (-not (Get-Process -Id $parentPid -ErrorAction SilentlyContinue)) {
        try {
            $notify.Visible = $false
            $notify.Dispose()
        } catch { }
        $parentTimer.Stop()
        [System.Windows.Forms.Application]::Exit()
    }
})
$parentTimer.Start()
[System.Windows.Forms.Application]::Run()
"#
}

async fn find_tray_icon(assets_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let candidates = [
        assets_dir.join("META-INF-resources").join("logo.png"),
        assets_dir
            .join("META-INF")
            .join("resources")
            .join("logo.png"),
        assets_dir.join("logo.png"),
    ];
    for candidate in candidates {
        match tokio::fs::metadata(&candidate).await {
            Ok(meta) if meta.is_file() => return Some(candidate),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                debug!(
                    "Tray icon candidate {} could not be inspected: {}",
                    candidate.display(),
                    e
                )
            }
        }
    }
    None
}

async fn start_tray_icon(base_url: &str, state: &AppState) -> Option<TrayHandle> {
    if native_dialogs::desktop_disabled_by_env() {
        debug!("System tray skipped (JMEDIA_DESKTOP_DISABLE)");
        return None;
    }
    if !native_dialogs::is_desktop_supported() {
        // Java: SystemTray.isSupported() false -> prints this and returns.
        info!("System tray not supported!");
        return None;
    }
    if !cfg!(windows) {
        // Java SystemTray is Windows/AWT-only in this deployment; on Unix-like
        // hosts there is no portable shell tray helper, so mirror the Java
        // "not supported" path.
        info!("System tray not supported!");
        return None;
    }
    #[cfg(windows)]
    {
        let Some(icon) = find_tray_icon(&state.config.assets_dir).await else {
            // Java: iconImage == null -> logs this and does not add an icon.
            info!("Failed to load tray icon image!");
            return None;
        };
        match spawn_windows_tray(base_url, &icon, state.clone()) {
            Ok(handle) => Some(handle),
            Err(e) => {
                error!("Failed to add tray icon: {}", e);
                None
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (base_url, state);
        None
    }
}

#[cfg(windows)]
fn spawn_windows_tray(
    base_url: &str,
    icon: &std::path::Path,
    state: AppState,
) -> std::io::Result<TrayHandle> {
    let encoded = native_dialogs::powershell_encoded_command(windows_tray_script());
    let mut cmd = tokio::process::Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-STA",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-EncodedCommand",
        &encoded,
    ]);
    cmd.env("JMEDIA_TRAY_ICON", icon.as_os_str());
    cmd.env("JMEDIA_TRAY_PARENT_PID", std::process::id().to_string());
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd.creation_flags(native_dialogs::CREATE_NO_WINDOW);
    let mut child = cmd.spawn()?;
    if let Some(stdout) = child.stdout.take() {
        let base_url = base_url.to_string();
        let tray_state = state;
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) if line.trim() == "OPEN" => {
                        let base_for_open = base_url.clone();
                        let state_for_open = tray_state.clone();
                        tokio::spawn(async move {
                            // Java tray listener re-checks isFirstTimeSetup() per click.
                            let first_time =
                                match settings_repo::first_time_setup(&state_for_open.settings)
                                    .await
                                {
                                    Ok(v) => v,
                                    Err(e) => {
                                        warn!(
                                            "Tray open: could not read first-time setup flag: {}",
                                            e
                                        );
                                        true
                                    }
                                };
                            let target = desktop_target_url(&base_for_open, first_time);
                            open_browser_url(&target).await;
                        });
                    }
                    Ok(Some(line)) if !line.trim().is_empty() => {
                        info!("Tray helper: {}", line.trim());
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        debug!("Tray helper stdout read ended: {}", e);
                        break;
                    }
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) if !line.trim().is_empty() => {
                        warn!("Tray helper error: {}", line.trim());
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        debug!("Tray helper stderr read ended: {}", e);
                        break;
                    }
                }
            }
        });
    }
    Ok(TrayHandle { child })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn base_url_override_and_default() {
        assert_eq!(resolve_desktop_base_url(None), "http://localhost:8080");
        assert_eq!(
            resolve_desktop_base_url(Some("   ".into())),
            "http://localhost:8080"
        );
        assert_eq!(
            resolve_desktop_base_url(Some("http://127.0.0.1:9090/".into())),
            "http://127.0.0.1:9090"
        );
    }

    #[test]
    fn target_url_matches_java_setup_switch() {
        assert_eq!(
            desktop_target_url("http://localhost:8080", true),
            "http://localhost:8080/setup"
        );
        assert_eq!(
            desktop_target_url("http://localhost:8080/", false),
            "http://localhost:8080"
        );
    }

    #[test]
    fn startup_update_response_parsing() {
        let available = json!({
            "success": true,
            "data": {
                "updateAvailable": true,
                "message": "Update available",
                "latestRelease": { "tagName": "v2.0.0" },
                "currentVersion": "1.0.0"
            },
            "error": null
        });
        assert_eq!(
            parse_startup_update_response(&available),
            StartupUpdateOutcome::UpdateAvailable("v2.0.0".into())
        );

        let up_to_date = json!({
            "success": true,
            "data": { "updateAvailable": false, "latestRelease": null },
            "error": null
        });
        assert_eq!(
            parse_startup_update_response(&up_to_date),
            StartupUpdateOutcome::NoUpdate
        );

        let failed = json!({
            "success": false,
            "data": null,
            "error": "Unable to fetch release information"
        });
        assert_eq!(
            parse_startup_update_response(&failed),
            StartupUpdateOutcome::Failed("Unable to fetch release information".into())
        );

        let missing_tag = json!({
            "success": true,
            "data": { "updateAvailable": true, "latestRelease": null }
        });
        assert!(matches!(
            parse_startup_update_response(&missing_tag),
            StartupUpdateOutcome::Failed(_)
        ));
    }

    #[test]
    fn client_counters_clamp_at_zero() {
        let controller = DesktopController {
            active_clients: AtomicI32::new(0),
            has_had_client: AtomicBool::new(false),
            base_url: DEFAULT_BASE_URL.to_string(),
            tray: tokio::sync::Mutex::new(None),
            update_task: std::sync::Mutex::new(None),
        };
        controller.client_disconnected();
        assert_eq!(controller.active_clients(), 0);
        controller.client_connected();
        controller.client_connected();
        assert_eq!(controller.active_clients(), 2);
        assert!(controller.has_had_client());
        controller.client_disconnected();
        controller.client_disconnected();
        controller.client_disconnected();
        assert_eq!(controller.active_clients(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn tray_script_contains_java_menu_actions() {
        let script = windows_tray_script();
        assert!(script.contains("NotifyIcon"));
        assert!(script.contains("$notify.Text = 'JMedia'"));
        assert!(script.contains("Open JMedia"));
        assert!(script.contains("ToolStripMenuItem('Exit')"));
        assert!(script.contains("add_MouseDoubleClick"));
        assert!(script.contains("taskkill.exe"));
    }

    #[test]
    fn browser_command_uses_platform_launcher() {
        let cmd = browser_command("http://localhost:8080/setup");
        let dbg = format!("{:?}", cmd.as_std());
        if cfg!(windows) {
            assert!(dbg.contains("rundll32"));
            assert!(dbg.contains("url.dll,FileProtocolHandler"));
        } else if cfg!(target_os = "macos") {
            assert!(dbg.contains("open"));
        } else {
            assert!(dbg.contains("xdg-open"));
        }
        assert!(dbg.contains("http://localhost:8080/setup"));
    }
}
