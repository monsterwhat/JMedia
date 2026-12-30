//! External tool detection and installation manager (port of
//! `Services/InstallationService.java` + the `Services/Platform/*` operations).
//!
//! Detection results are cached for 24 hours and every install/uninstall/update
//! broadcasts progress + log lines through `ImportStatusHub` (the
//! `/ws/import-status/{profileId}` socket). Windows uses the Java
//! PowerShell/Chocolatey commands; Linux/macOS use the distro/Homebrew ones.
//!
//! Internal test seam: setting `JMEDIA_INSTALL_TEST_MODE=1` replaces process
//! execution and detection with an in-memory simulator (all tools start as
//! missing, successful installs flip them to present, uninstalls flip them back)
//! so install flows can be smoke-tested without touching the host. Optional
//! `JMEDIA_INSTALL_TEST_DELAY_MS` sleeps before each simulated command step.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

const CACHE_DURATION_MS: i64 = 24 * 60 * 60 * 1000;
const REMOTE_SCRIPT_PROPERTY: &str = "jmedia.install.allow-unverified-remote-scripts";
const PYTHON_VARIANTS_WIN: [&str; 4] = ["python", "py", "python3", "python3.13"];
const PYTHON_VARIANTS_UNIX: [&str; 5] = [
    "python3",
    "python",
    "python3.13",
    "python3.12",
    "python3.11",
];
const DRY_RUN_ENV: &str = "JMEDIA_INSTALL_TEST_MODE";
const DRY_RUN_DELAY_ENV: &str = "JMEDIA_INSTALL_TEST_DELAY_MS";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn normalize_tool_version(tool: &str, raw: &str) -> String {
    let line = raw.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return tool.to_string();
    }
    let lower_tool = tool.to_ascii_lowercase();
    let lower_line = line.to_ascii_lowercase();
    if lower_line.starts_with(&lower_tool) {
        // Keep a leading tool name once ("Python 3.12.4" -> "Python 3.12.4").
        let rest = line[tool.len()..].trim();
        if rest.is_empty() {
            line.to_string()
        } else {
            format!("{tool} {rest}")
        }
    } else {
        format!("{tool} {line}")
    }
}

/// "ffmpeg version 6.1.1-3ubuntu5 Copyright ..." -> "6.1.1-3ubuntu5".
fn compact_ffmpeg_version(first_line: &str) -> String {
    let mut parts = first_line.split_whitespace();
    let first = parts.next().unwrap_or("");
    if first.eq_ignore_ascii_case("ffmpeg")
        && parts
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("version"))
        && let Some(version) = parts.next()
    {
        return version.to_string();
    }
    first_line.trim().to_string()
}

fn user_home() -> String {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportInstallationStatus {
    pub os_name: String,
    pub choco_installed: bool,
    pub python_installed: bool,
    pub node_installed: bool,
    pub spotdl_installed: bool,
    pub ytdlp_installed: bool,
    pub ffmpeg_installed: bool,
    pub parakeet_installed: bool,
    pub tesseract_installed: bool,
    pub deno_installed: bool,
    pub choco_message: Option<String>,
    pub python_message: Option<String>,
    pub node_message: Option<String>,
    pub spotdl_message: Option<String>,
    pub ytdlp_message: Option<String>,
    pub ffmpeg_message: Option<String>,
    pub parakeet_message: Option<String>,
    pub tesseract_message: Option<String>,
    pub deno_message: Option<String>,
    pub choco_install_progress: i64,
    pub python_install_progress: i64,
    pub node_install_progress: i64,
    pub spotdl_install_progress: i64,
    pub ytdlp_install_progress: i64,
    pub ffmpeg_install_progress: i64,
    pub parakeet_install_progress: i64,
    pub tesseract_install_progress: i64,
    pub deno_install_progress: i64,
    pub choco_installing: bool,
    pub python_installing: bool,
    pub node_installing: bool,
    pub spotdl_installing: bool,
    pub ytdlp_installing: bool,
    pub ffmpeg_installing: bool,
    pub parakeet_installing: bool,
    pub tesseract_installing: bool,
    pub deno_installing: bool,
    pub all_installed: bool,
}

impl ImportInstallationStatus {
    #[allow(clippy::too_many_arguments)]
    fn new(
        os_name: String,
        choco: bool,
        python: bool,
        node: bool,
        spotdl: bool,
        ytdlp: bool,
        ffmpeg: bool,
        parakeet: bool,
        tesseract: bool,
        deno: bool,
        choco_msg: String,
        python_msg: String,
        node_msg: String,
        spotdl_msg: String,
        ytdlp_msg: String,
        ffmpeg_msg: String,
        parakeet_msg: String,
        tesseract_msg: String,
        deno_msg: String,
    ) -> Self {
        let p = |b: bool| if b { 100 } else { 0 };
        Self {
            os_name,
            choco_installed: choco,
            python_installed: python,
            node_installed: node,
            spotdl_installed: spotdl,
            ytdlp_installed: ytdlp,
            ffmpeg_installed: ffmpeg,
            parakeet_installed: parakeet,
            tesseract_installed: tesseract,
            deno_installed: deno,
            choco_message: Some(choco_msg),
            python_message: Some(python_msg),
            node_message: Some(node_msg),
            spotdl_message: Some(spotdl_msg),
            ytdlp_message: Some(ytdlp_msg),
            ffmpeg_message: Some(ffmpeg_msg),
            parakeet_message: Some(parakeet_msg),
            tesseract_message: Some(tesseract_msg),
            deno_message: Some(deno_msg),
            choco_install_progress: p(choco),
            python_install_progress: p(python),
            node_install_progress: p(node),
            spotdl_install_progress: p(spotdl),
            ytdlp_install_progress: p(ytdlp),
            ffmpeg_install_progress: p(ffmpeg),
            parakeet_install_progress: p(parakeet),
            tesseract_install_progress: p(tesseract),
            deno_install_progress: p(deno),
            choco_installing: false,
            python_installing: false,
            node_installing: false,
            spotdl_installing: false,
            ytdlp_installing: false,
            ffmpeg_installing: false,
            parakeet_installing: false,
            tesseract_installing: false,
            deno_installing: false,
            all_installed: choco && python && spotdl && ytdlp && ffmpeg,
        }
    }
}

/// WebSocket broadcast hub for `/ws/import-status/{profileId}`
/// (`API/WS/ImportStatusSocket.java`): messages are `(profile filter, text)`.
pub struct ImportStatusHub {
    tx: broadcast::Sender<(Option<i64>, String)>,
}

impl Default for ImportStatusHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ImportStatusHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(Option<i64>, String)> {
        self.tx.subscribe()
    }

    pub fn broadcast(&self, profile_id: Option<i64>, message: impl Into<String>) {
        // No receivers is the normal "no client connected" state.
        let _ = self.tx.send((profile_id, message.into()));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Windows,
    Linux,
    Mac,
}

fn current_platform() -> Platform {
    if cfg!(windows) {
        Platform::Windows
    } else if cfg!(target_os = "macos") {
        Platform::Mac
    } else {
        Platform::Linux
    }
}

fn platform_os_name() -> String {
    match current_platform() {
        Platform::Windows => "Windows".to_string(),
        Platform::Linux => "Linux".to_string(),
        Platform::Mac => "Mac OS X".to_string(),
    }
}

/// Java `InstallationService.updateComponent` outcomes that must be presented
/// differently by `ImportApi` (409 busy, 400 unknown, 500 failed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateComponentError {
    Unknown(String),
    Failed(String),
}

enum StreamOutcome {
    Exited(i32),
    TimedOut,
}

struct CachedStatus {
    timestamp: i64,
    status: ImportInstallationStatus,
}

pub struct InstallationService {
    status_cache: Mutex<Option<CachedStatus>>,
    update_in_progress: AtomicBool,
    hub: Arc<ImportStatusHub>,
    /// Internal test-mode installed flags (see module docs).
    dry_run_components: Mutex<HashSet<String>>,
}

impl InstallationService {
    pub fn new(hub: Arc<ImportStatusHub>) -> Self {
        Self {
            status_cache: Mutex::new(None),
            update_in_progress: AtomicBool::new(false),
            hub,
            dry_run_components: Mutex::new(HashSet::new()),
        }
    }

    pub fn hub(&self) -> &Arc<ImportStatusHub> {
        &self.hub
    }

    fn broadcast(&self, message: impl Into<String>, profile_id: Option<i64>) {
        self.hub.broadcast(profile_id, message);
    }

    fn broadcast_progress(
        &self,
        component: &str,
        progress: i64,
        installing: bool,
        profile_id: Option<i64>,
    ) {
        let message = format!(
            "{{\"type\": \"installation-progress\", \"component\": \"{}\", \"progress\": {}, \"installing\": {}}}\n",
            component, progress, installing
        );
        self.hub.broadcast(profile_id, message);
    }

    pub fn clear_cache(&self) {
        {
            let mut guard = match self.status_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("Installation status cache lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            *guard = None;
        }
        info!("Installation status cache cleared");
    }

    // ------------------------------------------------------------ test seam

    fn is_dry_run(&self) -> bool {
        std::env::var(DRY_RUN_ENV)
            .map(|v| {
                let t = v.trim();
                !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
            })
            .unwrap_or(false)
    }

    fn dry_installed(&self, component: &str) -> bool {
        let guard = match self.dry_run_components.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Dry-run installation state lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        guard.contains(component)
    }

    fn mark_dry_installed(&self, component: &str, installed: bool) {
        if !self.is_dry_run() {
            return;
        }
        let mut guard = match self.dry_run_components.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Dry-run installation state lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        if installed {
            guard.insert(component.to_string());
        } else {
            guard.remove(component);
        }
    }

    async fn dry_step_delay(&self) {
        if let Ok(raw) = std::env::var(DRY_RUN_DELAY_ENV)
            && let Ok(ms) = raw.trim().parse::<u64>()
            && ms > 0
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }

    // ------------------------------------------------------------ detection

    async fn command_available(&self, command: &str) -> bool {
        let probe = if current_platform() == Platform::Windows {
            "where"
        } else {
            "which"
        };
        if run_status(probe, &[command], 10).await {
            return true;
        }
        if current_platform() != Platform::Windows {
            let local_bin = format!("{}/.local/bin/{}", user_home(), command);
            if tokio::fs::metadata(&local_bin)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    fn python_variants(&self) -> &'static [&'static str] {
        if current_platform() == Platform::Windows {
            &PYTHON_VARIANTS_WIN
        } else {
            &PYTHON_VARIANTS_UNIX
        }
    }

    async fn python_module_available(&self, python: &str, module: &str) -> bool {
        run_status(python, &["-m", module, "--version"], 15).await
    }

    async fn is_package_manager_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("choco");
        }
        match current_platform() {
            Platform::Windows => run_status("choco", &["--version"], 15).await,
            Platform::Linux => {
                self.command_available("apt").await
                    || self.command_available("yum").await
                    || self.command_available("dnf").await
                    || self.command_available("pacman").await
                    || self.command_available("zypper").await
            }
            Platform::Mac => {
                self.command_available("brew").await || self.command_available("port").await
            }
        }
    }

    async fn is_python_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("python");
        }
        match current_platform() {
            Platform::Windows => {
                run_status("python", &["--version"], 15).await
                    || run_status("py", &["-3", "--version"], 15).await
            }
            _ => self.command_available("python3").await || self.command_available("python").await,
        }
    }

    async fn is_node_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("node");
        }
        run_status("node", &["--version"], 15).await
    }

    async fn is_spotdl_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("spotdl");
        }
        if self.command_available("spotdl").await {
            return true;
        }
        if current_platform() == Platform::Linux {
            let pipx_path = format!("{}/.local/bin/spotdl", user_home());
            if tokio::fs::metadata(&pipx_path)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return true;
            }
        }
        for python in self.python_variants() {
            if self.python_module_available(python, "spotdl").await {
                return true;
            }
        }
        false
    }

    async fn is_ytdlp_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("ytdlp");
        }
        if self.command_available("yt-dlp").await {
            return true;
        }
        if current_platform() == Platform::Linux {
            let pipx_path = format!("{}/.local/bin/yt-dlp", user_home());
            if tokio::fs::metadata(&pipx_path)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return true;
            }
        }
        for python in self.python_variants() {
            if self.python_module_available(python, "yt_dlp").await {
                return true;
            }
        }
        false
    }

    async fn is_ffmpeg_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("ffmpeg");
        }
        if self.command_available("ffmpeg").await {
            return true;
        }
        if current_platform() == Platform::Windows {
            for p in [
                "C:\\ProgramData\\chocolatey\\lib\\ffmpeg\\tools\\ffmpeg.exe",
                "C:\\ProgramData\\chocolatey\\bin\\ffmpeg.exe",
            ] {
                if tokio::fs::metadata(p)
                    .await
                    .map(|m| m.is_file())
                    .unwrap_or(false)
                {
                    return true;
                }
            }
        }
        false
    }

    async fn parakeet_deps_available(&self, python: &str) -> bool {
        run_status(
            python,
            &[
                "-c",
                "import torch; import librosa; from transformers import AutoModelForTDT; print('parakeet_available')",
            ],
            30,
        )
        .await
    }

    fn parakeet_venv_python() -> String {
        format!("{}/.jmedia/parakeet_venv/bin/python", user_home())
    }

    async fn is_parakeet_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("parakeet");
        }
        if current_platform() == Platform::Linux {
            let venv_python = Self::parakeet_venv_python();
            if tokio::fs::metadata(&venv_python)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
                && self.parakeet_deps_available(&venv_python).await
            {
                return true;
            }
        }
        for python in self.python_variants() {
            if self.parakeet_deps_available(python).await {
                return true;
            }
        }
        false
    }

    async fn is_tesseract_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("tesseract");
        }
        if self.command_available("tesseract").await {
            return true;
        }
        if current_platform() == Platform::Windows {
            for p in [
                "C:\\Program Files\\Tesseract-OCR\\tesseract.exe",
                "C:\\Program Files (x86)\\Tesseract-OCR\\tesseract.exe",
                "C:\\ProgramData\\chocolatey\\bin\\tesseract.exe",
            ] {
                if tokio::fs::metadata(p)
                    .await
                    .map(|m| m.is_file())
                    .unwrap_or(false)
                {
                    return true;
                }
            }
        }
        false
    }

    async fn find_deno_executable(&self) -> Option<String> {
        if self.is_dry_run() {
            return if self.dry_installed("deno") {
                Some("deno".to_string())
            } else {
                None
            };
        }
        if self.command_available("deno").await {
            return Some("deno".to_string());
        }
        let known = if current_platform() == Platform::Windows {
            format!("{}\\.deno\\bin\\deno.exe", user_home())
        } else {
            format!("{}/.deno/bin/deno", user_home())
        };
        if tokio::fs::metadata(&known)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Some(known);
        }
        None
    }

    async fn is_deno_installed(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("deno");
        }
        self.find_deno_executable().await.is_some()
    }

    async fn get_deno_version(&self) -> Option<String> {
        if self.is_dry_run() {
            return None;
        }
        let deno = self.find_deno_executable().await?;
        match capture_output(&deno, &["--version"], 10).await {
            Ok((true, combined)) => {
                let first_line = combined.lines().next().unwrap_or("").trim().to_string();
                if first_line.is_empty() {
                    None
                } else {
                    Some(first_line)
                }
            }
            Ok((false, _)) => None,
            Err(e) => {
                debug!("Failed to get Deno version: {}", e);
                None
            }
        }
    }

    async fn has_usable_js_runtime(&self) -> bool {
        if self.is_dry_run() {
            return self.dry_installed("deno") || self.dry_installed("node");
        }
        if self.find_deno_executable().await.is_some() {
            return true;
        }
        if self.command_available("node").await {
            match capture_output("node", &["--version"], 10).await {
                Ok((true, out)) => {
                    if let Some(major) = parse_major_version(&out)
                        && major >= 22
                    {
                        return true;
                    }
                    debug!("Node.js found but version is below minimum 22");
                }
                Ok((false, _)) => {}
                Err(e) => debug!("Node probe failed: {}", e),
            }
        }
        if self.command_available("bun").await {
            match capture_output("bun", &["--version"], 10).await {
                Ok((true, out)) => {
                    if let Some(v) = parse_version(&out)
                        && version_in_range(v, (1, 2, 11), (1, 3, 14))
                    {
                        return true;
                    }
                }
                Ok((false, _)) => {}
                Err(e) => debug!("Bun probe failed: {}", e),
            }
        }
        false
    }

    async fn package_manager_name(&self) -> String {
        match current_platform() {
            Platform::Windows => "Chocolatey".to_string(),
            Platform::Linux => {
                if self.command_available("apt").await {
                    "APT (Debian/Ubuntu)".to_string()
                } else if self.command_available("yum").await {
                    "YUM (RHEL/CentOS)".to_string()
                } else if self.command_available("dnf").await {
                    "DNF (Fedora)".to_string()
                } else if self.command_available("pacman").await {
                    "Pacman (Arch)".to_string()
                } else if self.command_available("zypper").await {
                    "Zypper (openSUSE)".to_string()
                } else {
                    "Unknown".to_string()
                }
            }
            Platform::Mac => {
                if self.command_available("brew").await {
                    "Homebrew".to_string()
                } else if self.command_available("port").await {
                    "MacPorts".to_string()
                } else {
                    "None".to_string()
                }
            }
        }
    }

    fn package_manager_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => "Chocolatey is not installed or not found in PATH. Please install Chocolatey first.".to_string(),
            Platform::Linux => "A package manager (like apt, yum, dnf) is required to install dependencies. Please install one using your distribution's method.".to_string(),
            Platform::Mac => "No package manager found. Please install Homebrew (recommended) or MacPorts.".to_string(),
        }
    }

    fn python_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => "Python is not installed or not found in PATH. Please install Python from python.org and ensure it's added to your system's PATH.".to_string(),
            Platform::Linux => "Python is not installed. Please install Python 3 using your system package manager.".to_string(),
            Platform::Mac => "Python is not installed. Please install Python using Homebrew: brew install python".to_string(),
        }
    }

    fn node_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => "Node.js not found. Install via Chocolatey or download from nodejs.org".to_string(),
            Platform::Linux => "Node.js not found. Install via package manager (apt/yum/dnf/pacman) or download from nodejs.org".to_string(),
            Platform::Mac => "Node.js not found. Install via Homebrew or MacPorts, or download from nodejs.org".to_string(),
        }
    }

    fn spotdl_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => "SpotDL is not installed or not found in PATH. Please install SpotDL (pip install spotdl).".to_string(),
            Platform::Linux | Platform::Mac => "SpotDL is not installed. Please install SpotDL using pip: pip install spotdl".to_string(),
        }
    }

    fn ytdlp_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => "yt-dlp is not installed or not found in PATH. Please install yt-dlp (pip install yt-dlp or choco install yt-dlp).".to_string(),
            Platform::Linux => "yt-dlp is not installed. Please install yt-dlp using your package manager (apt install yt-dlp) or pip: pip install yt-dlp".to_string(),
            Platform::Mac => "yt-dlp is not installed. Please install yt-dlp using Homebrew: brew install yt-dlp or pip: pip install yt-dlp".to_string(),
        }
    }

    fn ffmpeg_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => {
                "FFmpeg is not installed or not found in PATH. Please install FFmpeg.".to_string()
            }
            Platform::Linux => {
                "FFmpeg is not installed. Please install FFmpeg using your system package manager."
                    .to_string()
            }
            Platform::Mac => {
                "FFmpeg is not installed. Please install FFmpeg using Homebrew: brew install ffmpeg"
                    .to_string()
            }
        }
    }

    fn parakeet_install_message(&self) -> String {
        "Parakeet TDT dependencies not installed. Please install torch, librosa, and transformers from source.".to_string()
    }

    fn tesseract_install_message(&self) -> String {
        match current_platform() {
            Platform::Windows => "Tesseract OCR is not installed or not found in PATH. Please install Tesseract.".to_string(),
            Platform::Linux => "Tesseract is not installed. Please install Tesseract using your system package manager.".to_string(),
            Platform::Mac => "Tesseract is not installed. Please install Tesseract using Homebrew: brew install tesseract".to_string(),
        }
    }

    /// First non-empty line printed by `program args`, used for version
    /// labels shown in the Installation Manager.
    async fn version_line(&self, program: &str, args: &[&str]) -> Option<String> {
        if self.is_dry_run() {
            return None;
        }
        match capture_output(program, args, 15).await {
            Ok((true, combined)) => combined
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_string),
            Ok((false, _)) => None,
            Err(e) => {
                debug!("Version probe failed for {}: {}", program, e);
                None
            }
        }
    }

    async fn package_manager_version_line(&self) -> Option<String> {
        if self.is_dry_run() {
            return None;
        }
        match current_platform() {
            Platform::Windows => self.version_line("choco", &["--version"]).await,
            Platform::Linux => {
                for (program, args) in [
                    ("apt", &["--version"][..]),
                    ("apt-get", &["--version"][..]),
                    ("dnf", &["--version"][..]),
                    ("yum", &["--version"][..]),
                    ("pacman", &["--version"][..]),
                    ("zypper", &["--version"][..]),
                ] {
                    if let Some(line) = self.version_line(program, args).await {
                        return Some(line);
                    }
                }
                None
            }
            Platform::Mac => {
                for (program, args) in [("brew", &["--version"][..]), ("port", &["version"][..])] {
                    if let Some(line) = self.version_line(program, args).await {
                        return Some(line);
                    }
                }
                None
            }
        }
    }

    async fn detect_status(&self) -> ImportInstallationStatus {
        let os_name = platform_os_name();
        let choco = self.is_package_manager_installed().await;
        let python = self.is_python_installed().await;
        let node = self.is_node_installed().await;
        let spotdl = self.is_spotdl_installed().await;
        let ytdlp = self.is_ytdlp_installed().await;
        let ffmpeg = self.is_ffmpeg_installed().await;
        let parakeet = self.is_parakeet_installed().await;
        let tesseract = self.is_tesseract_installed().await;
        let deno = self.is_deno_installed().await;
        let deno_version = if deno {
            self.get_deno_version().await
        } else {
            None
        };
        let pm_name = self.package_manager_name().await;
        let pm_version = if choco {
            self.package_manager_version_line().await
        } else {
            None
        };
        let choco_message = if choco {
            match pm_version {
                Some(version) => format!("{pm_name}: {version}"),
                None => format!("{pm_name} found"),
            }
        } else {
            self.package_manager_install_message()
        };
        let python_version = if python {
            match self.find_python_executable().await {
                Ok(python_exe) => self.version_line(&python_exe, &["--version"]).await,
                Err(_) => None,
            }
        } else {
            None
        };
        let python_message = if python {
            python_version
                .map(|version| normalize_tool_version("Python", &version))
                .unwrap_or_else(|| "Python found".to_string())
        } else {
            self.python_install_message()
        };
        let node_version = if node {
            self.version_line("node", &["--version"]).await
        } else {
            None
        };
        let node_message = if node {
            node_version
                .map(|version| format!("Node.js {}", version.trim_start_matches('v')))
                .unwrap_or_else(|| "Node.js found".to_string())
        } else {
            self.node_install_message()
        };
        let spotdl_version = if spotdl {
            let mut version = self.version_line("spotdl", &["--version"]).await;
            if version.is_none() {
                let pipx_path = format!("{}/.local/bin/spotdl", user_home());
                if tokio::fs::metadata(&pipx_path)
                    .await
                    .map(|m| m.is_file())
                    .unwrap_or(false)
                {
                    version = self.version_line(&pipx_path, &["--version"]).await;
                }
            }
            if version.is_none()
                && let Ok(python_exe) = self.find_python_executable().await
            {
                version = self
                    .version_line(&python_exe, &["-m", "spotdl", "--version"])
                    .await;
            }
            version
        } else {
            None
        };
        let spotdl_message = if spotdl {
            spotdl_version
                .map(|version| normalize_tool_version("spotDL", &version))
                .unwrap_or_else(|| "SpotDL found".to_string())
        } else {
            self.spotdl_install_message()
        };
        let ytdlp_version = if ytdlp {
            self.get_ytdlp_version().await
        } else {
            None
        };
        let ytdlp_message = if ytdlp {
            ytdlp_version
                .map(|version| format!("yt-dlp {version}"))
                .unwrap_or_else(|| "yt-dlp found".to_string())
        } else {
            self.ytdlp_install_message()
        };
        let ffmpeg_version = if ffmpeg {
            self.version_line("ffmpeg", &["-version"])
                .await
                .map(|line| compact_ffmpeg_version(&line))
        } else {
            None
        };
        let ffmpeg_message = if ffmpeg {
            ffmpeg_version
                .map(|version| format!("FFmpeg {version}"))
                .unwrap_or_else(|| "FFmpeg found".to_string())
        } else {
            self.ffmpeg_install_message()
        };
        let parakeet_message = if parakeet {
            "Parakeet TDT installed".to_string()
        } else {
            self.parakeet_install_message()
        };
        let tesseract_version = if tesseract {
            let mut version = self.version_line("tesseract", &["--version"]).await;
            if version.is_none() {
                for candidate in [
                    "C:\\Program Files\\Tesseract-OCR\\tesseract.exe",
                    "C:\\Program Files (x86)\\Tesseract-OCR\\tesseract.exe",
                    "C:\\ProgramData\\chocolatey\\bin\\tesseract.exe",
                ] {
                    if tokio::fs::metadata(candidate)
                        .await
                        .map(|m| m.is_file())
                        .unwrap_or(false)
                    {
                        version = self.version_line(candidate, &["--version"]).await;
                        if version.is_some() {
                            break;
                        }
                    }
                }
            }
            version
        } else {
            None
        };
        let tesseract_message = if tesseract {
            tesseract_version
                .map(|version| normalize_tool_version("Tesseract", &version))
                .unwrap_or_else(|| "Tesseract found".to_string())
        } else {
            self.tesseract_install_message()
        };
        let deno_message = if deno {
            deno_version.unwrap_or_else(|| "Deno found".to_string())
        } else {
            "Deno not found. Install via the import tools panel or https://deno.com".to_string()
        };
        ImportInstallationStatus::new(
            os_name,
            choco,
            python,
            node,
            spotdl,
            ytdlp,
            ffmpeg,
            parakeet,
            tesseract,
            deno,
            choco_message,
            python_message,
            node_message,
            spotdl_message,
            ytdlp_message,
            ffmpeg_message,
            parakeet_message,
            tesseract_message,
            deno_message,
        )
    }

    pub async fn get_installation_status(&self) -> ImportInstallationStatus {
        let now = now_ms();
        let cached = {
            let guard = match self.status_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("Installation status cache lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            guard.as_ref().and_then(|c| {
                let age = now - c.timestamp;
                if age < CACHE_DURATION_MS {
                    Some((age, c.status.clone()))
                } else {
                    None
                }
            })
        };
        if let Some((age, status)) = cached {
            debug!("Returning cached installation status (age: {}ms)", age);
            return status;
        }

        info!("Starting library installation status detection...");
        let status = self.detect_status().await;
        info!("Library installation status detection completed:");
        let installed = |b: bool| if b { "INSTALLED" } else { "NOT INSTALLED" };
        info!(
            "  Package Manager: {} - {}",
            installed(status.choco_installed),
            status.choco_message.as_deref().unwrap_or("")
        );
        info!(
            "  Python: {} - {}",
            installed(status.python_installed),
            status.python_message.as_deref().unwrap_or("")
        );
        info!(
            "  Node.js: {} - {}",
            installed(status.node_installed),
            status.node_message.as_deref().unwrap_or("")
        );
        info!(
            "  SpotDL: {} - {}",
            installed(status.spotdl_installed),
            status.spotdl_message.as_deref().unwrap_or("")
        );
        info!(
            "  yt-dlp: {} - {}",
            installed(status.ytdlp_installed),
            status.ytdlp_message.as_deref().unwrap_or("")
        );
        info!(
            "  FFmpeg: {} - {}",
            installed(status.ffmpeg_installed),
            status.ffmpeg_message.as_deref().unwrap_or("")
        );
        info!(
            "  Parakeet: {} - {}",
            installed(status.parakeet_installed),
            status.parakeet_message.as_deref().unwrap_or("")
        );
        info!(
            "  Tesseract: {} - {}",
            installed(status.tesseract_installed),
            status.tesseract_message.as_deref().unwrap_or("")
        );
        info!(
            "  Deno: {} - {}",
            installed(status.deno_installed),
            status.deno_message.as_deref().unwrap_or("")
        );

        {
            let mut guard = match self.status_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("Installation status cache lock was poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            *guard = Some(CachedStatus {
                timestamp: now,
                status: status.clone(),
            });
        }
        status
    }

    // ------------------------------------------------------------ validation

    pub fn validate_installation_message(
        &self,
        status: &ImportInstallationStatus,
        pm_name: &str,
    ) -> Option<String> {
        if status.all_installed {
            return None;
        }
        let mut msg = String::from("SpotDL functionality requires the following external tools:\n");
        if !status.choco_installed {
            msg.push_str(&format!(
                "- Package Manager ({}): {}\n",
                pm_name,
                status.choco_message.as_deref().unwrap_or("")
            ));
        }
        if !status.python_installed {
            msg.push_str(&format!(
                "- Python: {}\n",
                status.python_message.as_deref().unwrap_or("")
            ));
        }
        if !status.spotdl_installed {
            msg.push_str(&format!(
                "- SpotDL: {}\n",
                status.spotdl_message.as_deref().unwrap_or("")
            ));
        }
        if !status.ytdlp_installed {
            msg.push_str(&format!(
                "- yt-dlp: {}\n",
                status.ytdlp_message.as_deref().unwrap_or("")
            ));
        }
        if !status.ffmpeg_installed {
            msg.push_str(&format!(
                "- FFmpeg: {}\n",
                status.ffmpeg_message.as_deref().unwrap_or("")
            ));
        }
        if !status.parakeet_installed {
            msg.push_str(&format!(
                "- Parakeet: {}\n",
                status.parakeet_message.as_deref().unwrap_or("")
            ));
        }
        Some(msg)
    }

    pub async fn validate_installation(&self) -> Result<(), String> {
        let status = self.get_installation_status().await;
        if status.all_installed {
            return Ok(());
        }
        let pm_name = self.package_manager_name().await;
        match self.validate_installation_message(&status, &pm_name) {
            Some(msg) => Err(msg),
            None => Ok(()),
        }
    }

    // ------------------------------------------------------------ exec helpers

    async fn execute_command(&self, command: &str, profile_id: Option<i64>) -> Result<(), String> {
        if self.is_dry_run() {
            self.dry_step_delay().await;
            return Ok(());
        }
        let parts: Vec<&str> = command.split(' ').filter(|p| !p.is_empty()).collect();
        let Some((program, args)) = parts.split_first() else {
            return Err("Empty command".to_string());
        };
        match run_streaming_broadcast(
            &self.hub,
            program,
            args,
            Duration::from_secs(60),
            profile_id,
        )
        .await
        {
            Ok(StreamOutcome::Exited(0)) => Ok(()),
            Ok(StreamOutcome::Exited(code)) => {
                Err(format!("Command failed with exit code: {code}: {command}"))
            }
            Ok(StreamOutcome::TimedOut) => Err(format!("Command timed out: {command}")),
            Err(e) => Err(e),
        }
    }

    async fn execute_pip_command(
        &self,
        command: &str,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        if self.is_dry_run() {
            self.dry_step_delay().await;
            return Ok(());
        }
        let parts: Vec<&str> = command.split(' ').filter(|p| !p.is_empty()).collect();
        let Some((program, args)) = parts.split_first() else {
            return Err("Empty command".to_string());
        };
        match run_streaming_broadcast(
            &self.hub,
            program,
            args,
            Duration::from_secs(1800),
            profile_id,
        )
        .await
        {
            Ok(StreamOutcome::Exited(0)) => Ok(()),
            Ok(StreamOutcome::Exited(code)) => Err(format!(
                "Pip command failed with exit code: {code}: {command}"
            )),
            Ok(StreamOutcome::TimedOut) => Err(format!("Pip command timed out: {command}")),
            Err(e) => Err(e),
        }
    }

    async fn execute_powershell_as_admin(
        &self,
        command: &str,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        if self.is_dry_run() {
            self.dry_step_delay().await;
            return Ok(());
        }
        let escaped = command.replace('"', "\"\"");
        let inner = format!(
            "Start-Process powershell.exe -ArgumentList '-Command \"{escaped}\"' -Verb RunAs -Wait"
        );
        match run_streaming_broadcast(
            &self.hub,
            "powershell.exe",
            &["-Command", &inner],
            Duration::from_secs(1800),
            profile_id,
        )
        .await
        {
            Ok(StreamOutcome::Exited(0)) => Ok(()),
            Ok(StreamOutcome::Exited(code)) => Err(format!(
                "Administrator PowerShell command failed with exit code: {code}"
            )),
            Ok(StreamOutcome::TimedOut) => {
                Err("Administrator PowerShell command timed out".to_string())
            }
            Err(e) => Err(e),
        }
    }

    async fn execute_command_as_admin(
        &self,
        command: &str,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => self.execute_powershell_as_admin(command, profile_id).await,
            _ => {
                if self.is_dry_run() {
                    self.dry_step_delay().await;
                    return Ok(());
                }
                match run_streaming_broadcast(
                    &self.hub,
                    "sudo",
                    &["bash", "-c", command],
                    Duration::from_secs(600),
                    profile_id,
                )
                .await
                {
                    Ok(StreamOutcome::Exited(0)) => Ok(()),
                    Ok(StreamOutcome::Exited(code)) => {
                        Err(format!("Command failed with exit code: {code}: {command}"))
                    }
                    Ok(StreamOutcome::TimedOut) => Err(format!("Command timed out: {command}")),
                    Err(e) => Err(e),
                }
            }
        }
    }

    async fn execute_shell_command(
        &self,
        command: &str,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        if self.is_dry_run() {
            self.dry_step_delay().await;
            return Ok(());
        }
        match current_platform() {
            Platform::Windows => self.execute_command(command, profile_id).await,
            _ => match run_streaming_broadcast(
                &self.hub,
                "bash",
                &["-c", command],
                Duration::from_secs(600),
                profile_id,
            )
            .await
            {
                Ok(StreamOutcome::Exited(0)) => Ok(()),
                Ok(StreamOutcome::Exited(code)) => {
                    Err(format!("Command failed with exit code: {code}: {command}"))
                }
                Ok(StreamOutcome::TimedOut) => Err(format!("Command timed out: {command}")),
                Err(e) => Err(e),
            },
        }
    }

    async fn run_deno_upgrade(
        &self,
        deno_executable: &str,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        match self
            .run_streaming_broadcast(deno_executable, &["upgrade"], 600, profile_id)
            .await
        {
            Ok(StreamOutcome::Exited(0)) => Ok(()),
            Ok(StreamOutcome::Exited(code)) => {
                Err(format!("Deno upgrade failed with exit code: {code}"))
            }
            Ok(StreamOutcome::TimedOut) => Err("Deno upgrade timed out".to_string()),
            Err(e) => Err(e),
        }
    }

    async fn run_streaming_broadcast(
        &self,
        program: &str,
        args: &[&str],
        timeout_secs: u64,
        profile_id: Option<i64>,
    ) -> Result<StreamOutcome, String> {
        if self.is_dry_run() {
            self.dry_step_delay().await;
            return Ok(StreamOutcome::Exited(0));
        }
        run_streaming_broadcast(
            &self.hub,
            program,
            args,
            Duration::from_secs(timeout_secs),
            profile_id,
        )
        .await
    }

    pub async fn find_python_executable(&self) -> Result<String, String> {
        if self.is_dry_run() {
            return Ok(self.python_variants()[0].to_string());
        }
        match current_platform() {
            Platform::Windows => {
                for executable in self.python_variants() {
                    if run_status(executable, &["--version"], 10).await {
                        info!("Found Python executable: {}", executable);
                        return Ok(executable.to_string());
                    }
                    debug!("Python executable {} not available", executable);
                }
            }
            _ => {
                for executable in self.python_variants() {
                    if self.command_available(executable).await {
                        info!("Found Python executable: {}", executable);
                        return Ok(executable.to_string());
                    }
                }
            }
        }
        Err(
            "Python executable not found. Please ensure Python is installed and available in PATH."
                .to_string(),
        )
    }

    pub async fn get_ytdlp_version(&self) -> Option<String> {
        if self.is_dry_run() {
            return None;
        }
        let python = match self.find_python_executable().await {
            Ok(p) => p,
            Err(e) => {
                debug!("Failed to get yt-dlp version: {}", e);
                return None;
            }
        };
        match capture_output(&python, &["-m", "yt_dlp", "--version"], 30).await {
            Ok((true, combined)) => {
                let trimmed: String = combined.lines().collect::<Vec<_>>().join("");
                let trimmed = trimmed.trim().to_string();
                if trimmed.is_empty() {
                    warn!("Failed to get yt-dlp version: empty output");
                    None
                } else {
                    Some(trimmed)
                }
            }
            Ok((false, _)) => None,
            Err(e) => {
                warn!("Failed to get yt-dlp version: {}", e);
                None
            }
        }
    }

    // ------------------------------------------------------------ install ops

    async fn do_install_package_manager(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("choco", 0, true, profile_id);
                self.broadcast(
                    "Installing Chocolatey using administrator PowerShell...\n",
                    profile_id,
                );
                let script = "Set-ExecutionPolicy Bypass -Scope Process -Force; [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor 3072; iex ((New-Object System.Net.WebClient).DownloadString('https://community.chocolatey.org/install.ps1'))";
                if let Err(e) = self.execute_powershell_as_admin(script, profile_id).await {
                    self.broadcast(
                        format!("ERROR: Failed to install Chocolatey: {e}\n"),
                        profile_id,
                    );
                    return Err(format!("Chocolatey installation failed: {e}"));
                }
                self.mark_dry_installed("choco", true);
                self.broadcast_progress("choco", 100, false, profile_id);
                self.broadcast("Chocolatey installation completed\n", profile_id);
                self.broadcast("[CHOCO_INSTALLATION_FINISHED]", profile_id);
            }
            Platform::Linux => {
                self.broadcast(
                    "Linux distributions typically come with package managers pre-installed.\n",
                    profile_id,
                );
                self.broadcast(
                    "Detected package managers: apt, yum, dnf, pacman, or zypper should be available.\n",
                    profile_id,
                );
                self.broadcast(
                    "If no package manager is found, please install one for your distribution.\n",
                    profile_id,
                );
                self.mark_dry_installed("choco", true);
            }
            Platform::Mac => {
                self.broadcast(
                    "Installing Homebrew (recommended package manager for macOS)...\n",
                    profile_id,
                );
                self.broadcast_progress("brew", 0, true, profile_id);
                let url = "https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh";
                if !allow_unverified_remote_scripts() {
                    self.broadcast(remote_script_refusal("Homebrew", url), profile_id);
                    self.broadcast(
                        format!(
                            "Review it first, then run:\n  {}\n",
                            manual_remote_command(url)
                        ),
                        profile_id,
                    );
                    self.broadcast_progress("brew", 100, false, profile_id);
                    return Err(format!(
                        "Homebrew installer was not executed: unpinned remote content. Run it manually, or allow it with -D{REMOTE_SCRIPT_PROPERTY}=true"
                    ));
                }
                let command = format!("/bin/bash -c \"$(curl -fsSL {url})\"");
                self.execute_shell_command(&command, profile_id).await?;
                self.mark_dry_installed("choco", true);
                self.broadcast_progress("brew", 100, false, profile_id);
                self.broadcast("Homebrew installation completed\n", profile_id);
                self.broadcast(
                    "Note: You may need to add Homebrew to your PATH. Run: echo 'eval \"$(/opt/homebrew/bin/brew shellenv)\"' >> ~/.zprofile\n",
                    profile_id,
                );
            }
        }
        Ok(())
    }

    async fn do_install_python(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("python", 0, true, profile_id);
                self.broadcast("Installing Python via Chocolatey...\n", profile_id);
                match self
                    .execute_powershell_as_admin(
                        "choco install python --version=3.13.9 -y",
                        profile_id,
                    )
                    .await
                {
                    Ok(()) => {
                        self.broadcast_progress("python", 100, false, profile_id);
                        self.broadcast(
                            "Python installation completed via Chocolatey\n",
                            profile_id,
                        );
                    }
                    Err(_) => {
                        self.broadcast(
                            "Chocolatey not available, downloading Python installer...\n",
                            profile_id,
                        );
                        self.broadcast_progress("python", 25, true, profile_id);
                        let download = "Invoke-WebRequest -Uri 'https://www.python.org/ftp/python/3.13.9/python-3.13.9-amd64.exe' -OutFile '$env:TEMP\\python-installer.exe'";
                        self.execute_powershell_as_admin(download, profile_id)
                            .await?;
                        self.broadcast_progress("python", 50, true, profile_id);
                        self.broadcast(
                            "Installing Python (this may take a few minutes)...\n",
                            profile_id,
                        );
                        let install = "Start-Process -FilePath '$env:TEMP\\python-installer.exe' -ArgumentList '/quiet InstallAllUsers=1 PrependPath=1 Include_test=0' -Wait -Verb RunAs";
                        self.execute_powershell_as_admin(install, profile_id)
                            .await?;
                        self.execute_powershell_as_admin(
                            "Remove-Item '$env:TEMP\\python-installer.exe' -ErrorAction SilentlyContinue",
                            profile_id,
                        )
                        .await?;
                        self.broadcast_progress("python", 100, false, profile_id);
                        self.broadcast(
                            "Python installation completed via manual installer\n",
                            profile_id,
                        );
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("python", 0, true, profile_id);
                self.broadcast(
                    "Installing Python using system package manager...\n",
                    profile_id,
                );
                if self.command_available("apt").await {
                    self.execute_command_as_admin(
                        "apt update && apt install -y python3 python3-pip python3-venv python3-full",
                        profile_id,
                    )
                    .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum install -y python3 python3-pip", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf install -y python3 python3-pip", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin(
                        "pacman -S --noconfirm python python-pip",
                        profile_id,
                    )
                    .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin(
                        "zypper install -y python3 python3-pip",
                        profile_id,
                    )
                    .await?;
                } else {
                    return Err(
                        "No supported package manager found. Please install Python manually."
                            .to_string(),
                    );
                }
                self.broadcast("Verifying pip installation...\n", profile_id);
                let python = self.find_python_executable().await?;
                if let Err(e) = self
                    .execute_command(&format!("{python} -m pip --version"), profile_id)
                    .await
                {
                    debug!("Pip verification failed: {}", e);
                    self.broadcast(
                        "Pip verification failed, attempting to fix...\n",
                        profile_id,
                    );
                    if self.command_available("apt").await {
                        self.execute_command_as_admin(
                            "apt install -y python3-distutils python3-setuptools",
                            profile_id,
                        )
                        .await?;
                        self.execute_command_as_admin(
                            &format!("{python} -m ensurepip --upgrade"),
                            profile_id,
                        )
                        .await?;
                    }
                }
                if self.command_available("apt").await && !self.command_available("pipx").await {
                    self.broadcast(
                        "Installing pipx for better Python application management...\n",
                        profile_id,
                    );
                    match self
                        .execute_command_as_admin("apt install -y pipx", profile_id)
                        .await
                    {
                        Ok(()) => {
                            if let Err(e) = self
                                .execute_command_as_admin("pipx ensurepath", profile_id)
                                .await
                            {
                                warn!("pipx ensurepath failed: {}", e);
                                self.broadcast(
                                    "Warning: Could not install pipx, will use alternative installation methods\n",
                                    profile_id,
                                );
                            }
                        }
                        Err(e) => {
                            warn!("Could not install pipx: {}", e);
                            self.broadcast(
                                "Warning: Could not install pipx, will use alternative installation methods\n",
                                profile_id,
                            );
                        }
                    }
                }
                self.broadcast_progress("python", 100, false, profile_id);
                self.broadcast("Python installation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("python", 0, true, profile_id);
                if self.command_available("brew").await {
                    self.broadcast("Installing Python using Homebrew...\n", profile_id);
                    self.execute_command("brew install python", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.broadcast("Installing Python using MacPorts...\n", profile_id);
                    self.execute_command("sudo port install python3", profile_id)
                        .await?;
                } else {
                    self.broadcast(
                        "No package manager found. Please install Python manually from python.org\n",
                        profile_id,
                    );
                    self.broadcast(
                        "Download URL: https://www.python.org/downloads/macos/\n",
                        profile_id,
                    );
                    return Err(
                        "No package manager available. Please install Python manually.".to_string(),
                    );
                }
                self.broadcast_progress("python", 100, false, profile_id);
                self.broadcast("Python installation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("python", true);
        Ok(())
    }

    async fn do_install_node(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("node", 0, true, profile_id);
                self.broadcast("Installing Node.js via Chocolatey...\n", profile_id);
                match self
                    .execute_powershell_as_admin("choco install nodejs -y", profile_id)
                    .await
                {
                    Ok(()) => {
                        self.broadcast_progress("node", 100, false, profile_id);
                        self.broadcast(
                            "Node.js installation completed via Chocolatey\n",
                            profile_id,
                        );
                    }
                    Err(_) => {
                        self.broadcast(
                            "Chocolatey not available, downloading Node.js installer...\n",
                            profile_id,
                        );
                        self.broadcast_progress("node", 25, true, profile_id);
                        let download = "Invoke-WebRequest -Uri 'https://nodejs.org/dist/v22.13.1/node-v22.13.1-x64.msi' -OutFile '$env:TEMP\\node-installer.msi'";
                        self.execute_powershell_as_admin(download, profile_id)
                            .await?;
                        self.broadcast_progress("node", 50, true, profile_id);
                        self.broadcast(
                            "Installing Node.js (this may take a few minutes)...\n",
                            profile_id,
                        );
                        let install = "Start-Process msiexec.exe -ArgumentList '/i', '$env:TEMP\\node-installer.msi', '/quiet', '/norestart' -Wait -Verb RunAs";
                        self.execute_powershell_as_admin(install, profile_id)
                            .await?;
                        self.execute_powershell_as_admin(
                            "Remove-Item '$env:TEMP\\node-installer.msi' -ErrorAction SilentlyContinue",
                            profile_id,
                        )
                        .await?;
                        self.broadcast_progress("node", 100, false, profile_id);
                        self.broadcast(
                            "Node.js installation completed via manual installer\n",
                            profile_id,
                        );
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("node", 0, true, profile_id);
                self.broadcast(
                    "Installing Node.js using system package manager...\n",
                    profile_id,
                );
                if self.command_available("apt").await {
                    self.broadcast(
                        "NodeSource is not used automatically because its bootstrap script is unpinned and runs as root. To get a newer Node.js, review and run:\n  curl -fsSL https://deb.nodesource.com/setup_22.x | sudo bash\n",
                        profile_id,
                    );
                    self.execute_command_as_admin(
                        "apt update && apt install -y nodejs npm",
                        profile_id,
                    )
                    .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum install -y nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf install -y nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin("pacman -S --noconfirm nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin("zypper install -y nodejs npm", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No supported package manager found. Please install Node.js manually from nodejs.org"
                            .to_string(),
                    );
                }
                self.broadcast_progress("node", 100, false, profile_id);
                self.broadcast("Node.js installation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("node", 0, true, profile_id);
                if self.command_available("brew").await {
                    self.broadcast("Installing Node.js using Homebrew...\n", profile_id);
                    self.execute_command("brew install node", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.broadcast("Installing Node.js using MacPorts...\n", profile_id);
                    self.execute_command("sudo port install nodejs", profile_id)
                        .await?;
                } else {
                    self.broadcast(
                        "No package manager found. Please install Node.js manually from nodejs.org\n",
                        profile_id,
                    );
                    self.broadcast("Download URL: https://nodejs.org/downloads/\n", profile_id);
                    return Err(
                        "No package manager available. Please install Node.js manually."
                            .to_string(),
                    );
                }
                self.broadcast_progress("node", 100, false, profile_id);
                self.broadcast("Node.js installation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("node", true);
        Ok(())
    }

    async fn do_install_spotdl(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("spotdl", 0, true, profile_id);
                let python = self.find_python_executable().await?;
                match async {
                    self.broadcast("Installing SpotDL via pip...\n", profile_id);
                    self.execute_command(
                        &format!("{python} -m pip install --upgrade spotdl"),
                        profile_id,
                    )
                    .await
                }
                .await
                {
                    Ok(()) => {
                        self.broadcast_progress("spotdl", 100, false, profile_id);
                        self.broadcast("SpotDL installation completed\n", profile_id);
                    }
                    Err(_) => {
                        self.broadcast(
                            "Standard installation failed, trying user install...\n",
                            profile_id,
                        );
                        self.broadcast_progress("spotdl", 50, true, profile_id);
                        match self
                            .execute_command(
                                &format!("{python} -m pip install --user --upgrade spotdl"),
                                profile_id,
                            )
                            .await
                        {
                            Ok(()) => {
                                self.broadcast_progress("spotdl", 100, false, profile_id);
                                self.broadcast(
                                    "SpotDL installation completed (user install)\n",
                                    profile_id,
                                );
                            }
                            Err(e2) => {
                                self.broadcast(
                                    "User installation also failed. Please check logs for details.\n",
                                    profile_id,
                                );
                                self.broadcast(
                                    "You may need to install SpotDL manually: pip install spotdl\n",
                                    profile_id,
                                );
                                return Err(format!("SpotDL installation failed: {e2}"));
                            }
                        }
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("spotdl", 0, true, profile_id);
                self.broadcast("Installing SpotDL...\n", profile_id);
                if self.command_available("pipx").await {
                    self.broadcast("Installing with pipx...\n", profile_id);
                    if self
                        .execute_command("pipx install spotdl", profile_id)
                        .await
                        .is_ok()
                    {
                        self.broadcast_progress("spotdl", 100, false, profile_id);
                        self.broadcast("SpotDL installation completed\n", profile_id);
                        self.mark_dry_installed("spotdl", true);
                        return Ok(());
                    }
                    self.broadcast(
                        "pipx installation failed, trying user installation...\n",
                        profile_id,
                    );
                }
                let python = self.find_python_executable().await?;
                self.broadcast("Installing with pip --user...\n", profile_id);
                if let Err(e) = self
                    .execute_command(
                        &format!("{python} -m pip install --user spotdl"),
                        profile_id,
                    )
                    .await
                {
                    self.broadcast("User installation failed\n", profile_id);
                    return Err(format!(
                        "Failed to install SpotDL. Please install pipx or ensure user directory permissions are correct. ({e})"
                    ));
                }
                self.broadcast_progress("spotdl", 100, false, profile_id);
                self.broadcast("SpotDL installation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("spotdl", 0, true, profile_id);
                self.broadcast("Installing SpotDL via pip...\n", profile_id);
                let python = self.find_python_executable().await?;
                self.execute_command(&format!("{python} -m pip install spotdl"), profile_id)
                    .await?;
                self.broadcast_progress("spotdl", 100, false, profile_id);
                self.broadcast("SpotDL installation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("spotdl", true);
        Ok(())
    }

    async fn do_install_ytdlp(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("ytdlp", 0, true, profile_id);
                self.broadcast("Installing yt-dlp...\n", profile_id);
                match self
                    .execute_powershell_as_admin("choco install yt-dlp -y", profile_id)
                    .await
                {
                    Ok(()) => {
                        self.broadcast(
                            "Attempting to install yt-dlp via Chocolatey...\n",
                            profile_id,
                        );
                        self.broadcast_progress("ytdlp", 100, false, profile_id);
                        self.broadcast(
                            "yt-dlp installation completed via Chocolatey\n",
                            profile_id,
                        );
                        self.broadcast("[YTDLP_INSTALLATION_FINISHED]", profile_id);
                    }
                    Err(_) => {
                        self.broadcast(
                            "Attempting to install yt-dlp via Chocolatey...\n",
                            profile_id,
                        );
                        self.broadcast(
                            "Chocolatey installation failed, trying pip...\n",
                            profile_id,
                        );
                        self.broadcast_progress("ytdlp", 50, true, profile_id);
                        let python = self.find_python_executable().await?;
                        self.execute_command(
                            &format!("{python} -m pip install yt-dlp"),
                            profile_id,
                        )
                        .await?;
                        self.broadcast_progress("ytdlp", 100, false, profile_id);
                        self.broadcast("yt-dlp installation completed via pip\n", profile_id);
                        self.broadcast("[YTDLP_INSTALLATION_FINISHED]", profile_id);
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("ytdlp", 0, true, profile_id);
                self.broadcast("Installing yt-dlp...\n", profile_id);
                let mut success = false;
                if self.command_available("apt").await {
                    self.broadcast("Installing via APT package manager...\n", profile_id);
                    success = self
                        .execute_command_as_admin("apt update && apt install -y yt-dlp", profile_id)
                        .await
                        .is_ok();
                } else if self.command_available("dnf").await {
                    self.broadcast("Installing via DNF package manager...\n", profile_id);
                    success = self
                        .execute_command_as_admin("dnf install -y yt-dlp", profile_id)
                        .await
                        .is_ok();
                } else if self.command_available("pacman").await {
                    self.broadcast("Installing via Pacman package manager...\n", profile_id);
                    success = self
                        .execute_command_as_admin("pacman -S --noconfirm yt-dlp", profile_id)
                        .await
                        .is_ok();
                }
                if !success {
                    self.broadcast(
                        "Package manager installation failed, trying pipx...\n",
                        profile_id,
                    );
                    if self.command_available("pipx").await {
                        self.broadcast("Installing with pipx...\n", profile_id);
                        success = self
                            .execute_command("pipx install yt-dlp", profile_id)
                            .await
                            .is_ok();
                    }
                }
                if !success {
                    self.broadcast(
                        "pipx installation failed, trying user installation...\n",
                        profile_id,
                    );
                    let python = self.find_python_executable().await?;
                    self.broadcast("Installing with pip --user...\n", profile_id);
                    if let Err(e) = self
                        .execute_command(
                            &format!("{python} -m pip install --user yt-dlp"),
                            profile_id,
                        )
                        .await
                    {
                        self.broadcast("User installation failed\n", profile_id);
                        return Err(format!(
                            "Failed to install yt-dlp. Please install manually or ensure user directory permissions are correct. ({e})"
                        ));
                    }
                }
                self.broadcast_progress("ytdlp", 100, false, profile_id);
                self.broadcast("yt-dlp installation completed\n", profile_id);
                self.broadcast("[YTDLP_INSTALLATION_FINISHED]", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("ytdlp", 0, true, profile_id);
                self.broadcast("Installing yt-dlp...\n", profile_id);
                let mut success = false;
                if self.command_available("brew").await {
                    self.broadcast("Installing yt-dlp using Homebrew...\n", profile_id);
                    match self
                        .execute_command("brew install yt-dlp", profile_id)
                        .await
                    {
                        Ok(()) => success = true,
                        Err(e) => {
                            debug!("Homebrew yt-dlp install failed: {}", e);
                            self.broadcast(
                                "Homebrew installation failed, trying pip...\n",
                                profile_id,
                            );
                        }
                    }
                }
                if !success {
                    let python = self.find_python_executable().await?;
                    self.execute_command(&format!("{python} -m pip install yt-dlp"), profile_id)
                        .await?;
                }
                self.broadcast_progress("ytdlp", 100, false, profile_id);
                self.broadcast("yt-dlp installation completed\n", profile_id);
                self.broadcast("[YTDLP_INSTALLATION_FINISHED]", profile_id);
            }
        }
        self.mark_dry_installed("ytdlp", true);
        Ok(())
    }

    async fn do_install_ffmpeg(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("ffmpeg", 0, true, profile_id);
                self.broadcast("Installing FFmpeg via Chocolatey...\n", profile_id);
                match self
                    .execute_powershell_as_admin("choco install ffmpeg -y", profile_id)
                    .await
                {
                    Ok(()) => {
                        self.broadcast_progress("ffmpeg", 100, false, profile_id);
                        self.broadcast(
                            "FFmpeg installation completed via Chocolatey\n",
                            profile_id,
                        );
                    }
                    Err(e) => {
                        let guidance = direct_download_refusal(
                            "FFmpeg",
                            "winget install --id Gyan.FFmpeg -e --accept-source-agreements --accept-package-agreements",
                            "https://ffmpeg.org/download.html#build-windows",
                        );
                        self.broadcast(guidance, profile_id);
                        return Err(format!(
                            "FFmpeg was not installed: Chocolatey is unavailable and the direct download was refused (unpinned, unverifiable archive). Install it with a package manager, then retry. {e}"
                        ));
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("ffmpeg", 0, true, profile_id);
                self.broadcast(
                    "Installing FFmpeg using system package manager...\n",
                    profile_id,
                );
                if self.command_available("apt").await {
                    self.execute_command_as_admin(
                        "apt update && apt install -y ffmpeg",
                        profile_id,
                    )
                    .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum install -y ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf install -y ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin("pacman -S --noconfirm ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin("zypper install -y ffmpeg", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No package manager available. Please install FFmpeg manually.".to_string(),
                    );
                }
                self.broadcast_progress("ffmpeg", 100, false, profile_id);
                self.broadcast("FFmpeg installation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("ffmpeg", 0, true, profile_id);
                if self.command_available("brew").await {
                    self.broadcast("Installing FFmpeg using Homebrew...\n", profile_id);
                    self.execute_command("brew install ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.broadcast("Installing FFmpeg using MacPorts...\n", profile_id);
                    self.execute_command("sudo port install ffmpeg", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No package manager available. Please install FFmpeg manually.".to_string(),
                    );
                }
                self.broadcast_progress("ffmpeg", 100, false, profile_id);
                self.broadcast("FFmpeg installation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("ffmpeg", true);
        Ok(())
    }

    async fn do_install_parakeet(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.broadcast_progress("parakeet", 0, true, profile_id);
        self.broadcast(
            "Installing Parakeet dependencies (transformers, torch, librosa)...\n",
            profile_id,
        );
        match current_platform() {
            Platform::Linux => {
                if self.command_available("apt").await {
                    self.broadcast(
                        "Installing system dependencies for Parakeet (git, libsndfile1, build-essential)...\n",
                        profile_id,
                    );
                    self.execute_command_as_admin(
                        "apt update && apt install -y git libsndfile1 build-essential",
                        profile_id,
                    )
                    .await?;
                } else if !self.command_available("git").await {
                    return Err(
                        "Git is not installed. Parakeet requires Git to install transformers from source. Please install git manually."
                            .to_string(),
                    );
                }
                let system_python = self.find_python_executable().await?;
                let venv_path = format!("{}/.jmedia/parakeet_venv", user_home());
                let venv_python = Self::parakeet_venv_python();
                let install_result: Result<(), String> = async {
                    self.broadcast("Step 1/4: Creating virtual environment...\n", profile_id);
                    self.execute_command(
                        &format!("{system_python} -m venv {venv_path}"),
                        profile_id,
                    )
                    .await?;
                    self.broadcast("Step 2/4: Installing torch in venv...\n", profile_id);
                    self.execute_command(
                        &format!("{venv_python} -m pip install torch"),
                        profile_id,
                    )
                    .await?;
                    self.broadcast("Step 3/4: Installing librosa in venv...\n", profile_id);
                    self.execute_command(
                        &format!("{venv_python} -m pip install librosa"),
                        profile_id,
                    )
                    .await?;
                    self.broadcast(
                        "Step 4/4: Installing transformers from source in venv (Parakeet TDT)...\n",
                        profile_id,
                    );
                    self.execute_command(
                        &format!("{venv_python} -m pip install git+https://github.com/huggingface/transformers"),
                        profile_id,
                    )
                    .await?;
                    Ok(())
                }
                .await;
                if let Err(e) = install_result {
                    return Err(format!(
                        "Failed to install Parakeet dependencies in venv: {e}"
                    ));
                }
            }
            _ => {
                let python = self.find_python_executable().await?;
                self.broadcast("Step 1/3: Installing torch...\n", profile_id);
                self.execute_pip_command(&format!("{python} -m pip install torch"), profile_id)
                    .await?;
                self.broadcast("Step 2/3: Installing librosa...\n", profile_id);
                self.execute_pip_command(&format!("{python} -m pip install librosa"), profile_id)
                    .await?;
                self.broadcast(
                    "Step 3/3: Installing transformers from source (Parakeet TDT)...\n",
                    profile_id,
                );
                self.execute_pip_command(
                    &format!(
                        "{python} -m pip install git+https://github.com/huggingface/transformers"
                    ),
                    profile_id,
                )
                .await?;
            }
        }
        self.mark_dry_installed("parakeet", true);
        self.broadcast_progress("parakeet", 100, false, profile_id);
        self.broadcast("Parakeet dependencies installation completed\n", profile_id);
        self.broadcast("[PARAKEET_INSTALLATION_FINISHED]", profile_id);
        Ok(())
    }

    async fn do_install_tesseract(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("tesseract", 0, true, profile_id);
                self.broadcast("Installing Tesseract via Chocolatey...\n", profile_id);
                match self
                    .execute_powershell_as_admin("choco install tesseract -y", profile_id)
                    .await
                {
                    Ok(()) => {
                        self.broadcast_progress("tesseract", 100, false, profile_id);
                        self.broadcast(
                            "Tesseract installation completed via Chocolatey\n",
                            profile_id,
                        );
                        self.broadcast("[TESSERACT_INSTALLATION_FINISHED]", profile_id);
                    }
                    Err(e) => {
                        let guidance = direct_download_refusal(
                            "Tesseract",
                            "winget install --id UB-Mannheim.TesseractOCR -e --accept-source-agreements --accept-package-agreements",
                            "https://github.com/UB-Mannheim/tesseract/wiki",
                        );
                        self.broadcast(guidance, profile_id);
                        return Err(format!(
                            "Tesseract was not installed: Chocolatey is unavailable and the direct download was refused (unpinned, unverifiable installer). Install it with a package manager, then retry. {e}"
                        ));
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("tesseract", 0, true, profile_id);
                self.broadcast(
                    "Installing Tesseract using system package manager...\n",
                    profile_id,
                );
                if self.command_available("apt").await {
                    self.execute_command_as_admin(
                        "apt update && apt install -y tesseract-ocr",
                        profile_id,
                    )
                    .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum install -y tesseract", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf install -y tesseract", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin("pacman -S --noconfirm tesseract", profile_id)
                        .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin("zypper install -y tesseract-ocr", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No supported package manager found. Please install Tesseract manually."
                            .to_string(),
                    );
                }
                self.broadcast_progress("tesseract", 100, false, profile_id);
                self.broadcast("Tesseract installation completed\n", profile_id);
                self.broadcast("[TESSERACT_INSTALLATION_FINISHED]", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("tesseract", 0, true, profile_id);
                if self.command_available("brew").await {
                    self.broadcast("Installing Tesseract using Homebrew...\n", profile_id);
                    self.execute_command("brew install tesseract", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.broadcast("Installing Tesseract using MacPorts...\n", profile_id);
                    self.execute_command("sudo port install tesseract", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No package manager available. Please install Tesseract manually."
                            .to_string(),
                    );
                }
                self.broadcast_progress("tesseract", 100, false, profile_id);
                self.broadcast("Tesseract installation completed\n", profile_id);
                self.broadcast("[TESSERACT_INSTALLATION_FINISHED]", profile_id);
            }
        }
        self.mark_dry_installed("tesseract", true);
        Ok(())
    }

    async fn do_install_deno(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("deno", 0, true, profile_id);
                self.broadcast(
                    "Installing Deno via per-user PowerShell script (no admin required)...\n",
                    profile_id,
                );
                let url = "https://deno.com/install.ps1";
                let per_user: Result<(), String> = async {
                    if !allow_unverified_remote_scripts() {
                        self.broadcast(remote_script_refusal("Deno", url), profile_id);
                        return Err(format!(
                            "Deno installer script was not executed: unpinned remote content. Install Deno manually, or allow it with -D{REMOTE_SCRIPT_PROPERTY}=true"
                        ));
                    }
                    match run_streaming_broadcast(
                        &self.hub,
                        "powershell.exe",
                        &["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &format!("irm {url} | iex")],
                        Duration::from_secs(600),
                        profile_id,
                    )
                    .await
                    {
                        Ok(StreamOutcome::Exited(0)) => Ok(()),
                        Ok(StreamOutcome::Exited(code)) => {
                            Err(format!("Deno install script failed with exit code: {code}"))
                        }
                        Ok(StreamOutcome::TimedOut) => {
                            Err("Deno install script timed out".to_string())
                        }
                        Err(e) => Err(e),
                    }
                }
                .await;
                match per_user {
                    Ok(()) => {
                        self.broadcast_progress("deno", 100, false, profile_id);
                        self.broadcast("Deno installation completed\n", profile_id);
                        self.broadcast("[DENO_INSTALLATION_FINISHED]", profile_id);
                    }
                    Err(e) => {
                        self.broadcast(
                            format!("Per-user installer not used ({e}). Trying Chocolatey...\n"),
                            profile_id,
                        );
                        self.broadcast_progress("deno", 50, true, profile_id);
                        match self
                            .execute_powershell_as_admin("choco install deno -y", profile_id)
                            .await
                        {
                            Ok(()) => {
                                self.broadcast_progress("deno", 100, false, profile_id);
                                self.broadcast(
                                    "Deno installation completed via Chocolatey\n",
                                    profile_id,
                                );
                                self.broadcast("[DENO_INSTALLATION_FINISHED]", profile_id);
                            }
                            Err(e2) => {
                                self.broadcast(
                                    format!("ERROR: Failed to install Deno: {e2}\n"),
                                    profile_id,
                                );
                                return Err(format!("Deno installation failed: {e2}"));
                            }
                        }
                    }
                }
            }
            Platform::Mac => {
                self.broadcast_progress("deno", 0, true, profile_id);
                let result: Result<(), String> = async {
                    if self.command_available("brew").await {
                        self.broadcast("Installing Deno using Homebrew...\n", profile_id);
                        self.run_streaming_broadcast("brew", &["install", "deno"], 600, profile_id)
                            .await?;
                    } else {
                        self.broadcast(
                            "Homebrew not found, installing Deno via the official per-user install script...\n",
                            profile_id,
                        );
                        let url = "https://deno.land/install.sh";
                        if !allow_unverified_remote_scripts() {
                            self.broadcast(remote_script_refusal("Deno", url), profile_id);
                            return Err(format!(
                                "Deno installer script was not executed: unpinned remote content. Install Deno manually, or allow it with -D{REMOTE_SCRIPT_PROPERTY}=true"
                            ));
                        }
                        run_streaming_broadcast(
                            &self.hub,
                            "bash",
                            &["-c", &format!("curl -fsSL {url} | sh")],
                            Duration::from_secs(600),
                            profile_id,
                        )
                        .await?;
                    }
                    Ok(())
                }
                .await;
                match result {
                    Ok(()) => {
                        self.broadcast_progress("deno", 100, false, profile_id);
                        self.broadcast("Deno installation completed\n", profile_id);
                        self.broadcast("[DENO_INSTALLATION_FINISHED]", profile_id);
                    }
                    Err(e) => {
                        self.broadcast(format!("ERROR: Failed to install Deno: {e}\n"), profile_id);
                        return Err(format!("Deno installation failed: {e}"));
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("deno", 0, true, profile_id);
                self.broadcast(
                    "Installing Deno via the official per-user install script...\n",
                    profile_id,
                );
                let result: Result<(), String> = async {
                    if self.command_available("apt").await {
                        self.execute_command_as_admin(
                            "apt update && apt install -y deno",
                            profile_id,
                        )
                        .await?;
                    } else if self.command_available("dnf").await {
                        self.execute_command_as_admin("dnf install -y deno", profile_id)
                            .await?;
                    } else if self.command_available("pacman").await {
                        self.execute_command_as_admin("pacman -S --noconfirm deno", profile_id)
                            .await?;
                    } else {
                        let url = "https://deno.land/install.sh";
                        if !allow_unverified_remote_scripts() {
                            self.broadcast(remote_script_refusal("Deno", url), profile_id);
                            return Err(format!(
                                "Deno installer script was not executed: unpinned remote content. Install Deno manually, or allow it with -D{REMOTE_SCRIPT_PROPERTY}=true"
                            ));
                        }
                        run_streaming_broadcast(
                            &self.hub,
                            "bash",
                            &["-c", &format!("curl -fsSL {url} | sh")],
                            Duration::from_secs(600),
                            profile_id,
                        )
                        .await?;
                    }
                    Ok(())
                }
                .await;
                match result {
                    Ok(()) => {
                        self.broadcast_progress("deno", 100, false, profile_id);
                        self.broadcast("Deno installation completed (~/.deno/bin)\n", profile_id);
                        self.broadcast("[DENO_INSTALLATION_FINISHED]", profile_id);
                    }
                    Err(e) => {
                        self.broadcast(format!("ERROR: Failed to install Deno: {e}\n"), profile_id);
                        return Err(format!("Deno installation failed: {e}"));
                    }
                }
            }
        }
        self.mark_dry_installed("deno", true);
        Ok(())
    }

    // ---------------------------------------------------------- uninstall ops

    async fn do_uninstall_python(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("python", 0, true, profile_id);
                self.broadcast("Uninstalling Python...\n", profile_id);
                self.execute_powershell_as_admin(
                    "Get-WmiObject -Class Win32_Product | Where-Object {$_.Name -like '*Python*'} | ForEach-Object { $_.Uninstall() }",
                    profile_id,
                )
                .await?;
                self.execute_powershell_as_admin(
                    "[Environment]::SetEnvironmentVariable('Path', ([Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' | Where-Object { $_ -notlike '*Python*' }) -join ';', 'Machine')",
                    profile_id,
                )
                .await?;
                self.broadcast_progress("python", 100, false, profile_id);
                self.broadcast("Python uninstallation completed\n", profile_id);
            }
            Platform::Linux => {
                self.broadcast_progress("python", 0, true, profile_id);
                self.broadcast(
                    "Uninstalling Python using system package manager...\n",
                    profile_id,
                );
                if self.command_available("apt").await {
                    self.execute_command_as_admin("apt remove -y python3 python3-pip", profile_id)
                        .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum remove -y python3 python3-pip", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf remove -y python3 python3-pip", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin(
                        "pacman -R --noconfirm python python-pip",
                        profile_id,
                    )
                    .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin(
                        "zypper remove -y python3 python3-pip",
                        profile_id,
                    )
                    .await?;
                } else {
                    return Err(
                        "No package manager available. Please uninstall Python manually."
                            .to_string(),
                    );
                }
                self.broadcast_progress("python", 100, false, profile_id);
                self.broadcast("Python uninstallation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("python", 0, true, profile_id);
                if self.command_available("brew").await {
                    self.broadcast("Uninstalling Python using Homebrew...\n", profile_id);
                    self.execute_command("brew uninstall python", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.broadcast("Uninstalling Python using MacPorts...\n", profile_id);
                    self.execute_command("sudo port uninstall python3", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No package manager available. Please uninstall Python manually."
                            .to_string(),
                    );
                }
                self.broadcast_progress("python", 100, false, profile_id);
                self.broadcast("Python uninstallation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("python", false);
        Ok(())
    }

    async fn do_uninstall_node(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast("Uninstalling Node.js via Chocolatey...\n", profile_id);
                self.execute_powershell_as_admin("choco uninstall nodejs -y", profile_id)
                    .await?;
                self.broadcast("Node.js uninstallation completed\n", profile_id);
            }
            Platform::Linux => {
                self.broadcast("Uninstalling Node.js...\n", profile_id);
                if self.command_available("apt").await {
                    self.execute_command_as_admin("apt remove -y nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum remove -y nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf remove -y nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin("pacman -R --noconfirm nodejs npm", profile_id)
                        .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin("zypper remove -y nodejs npm", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No package manager available. Please uninstall Node.js manually."
                            .to_string(),
                    );
                }
                self.broadcast("Node.js uninstallation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast("Uninstalling Node.js...\n", profile_id);
                if self.command_available("brew").await {
                    self.execute_command("brew uninstall node", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.execute_command("sudo port uninstall nodejs", profile_id)
                        .await?;
                } else {
                    return Err(
                        "No package manager available. Please uninstall Node.js manually."
                            .to_string(),
                    );
                }
                self.broadcast("Node.js uninstallation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("node", false);
        Ok(())
    }

    async fn do_uninstall_ffmpeg(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("ffmpeg", 0, true, profile_id);
                self.broadcast("Uninstalling FFmpeg via Chocolatey...\n", profile_id);
                match self
                    .execute_command("choco uninstall ffmpeg -y", profile_id)
                    .await
                {
                    Ok(()) => {
                        self.broadcast_progress("ffmpeg", 100, false, profile_id);
                        self.broadcast("FFmpeg uninstallation completed\n", profile_id);
                    }
                    Err(e) => {
                        debug!("FFmpeg uninstall reported an issue: {}", e);
                        self.broadcast_progress("ffmpeg", 100, false, profile_id);
                        self.broadcast(
                            "FFmpeg uninstallation completed with warnings\n",
                            profile_id,
                        );
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("ffmpeg", 0, true, profile_id);
                self.broadcast(
                    "Uninstalling FFmpeg using system package manager...\n",
                    profile_id,
                );
                if self.command_available("apt").await {
                    self.execute_command_as_admin("apt remove -y ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum remove -y ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf remove -y ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin("pacman -R --noconfirm ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("zypper").await {
                    self.execute_command_as_admin("zypper remove -y ffmpeg", profile_id)
                        .await?;
                }
                self.broadcast_progress("ffmpeg", 100, false, profile_id);
                self.broadcast("FFmpeg uninstallation completed\n", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("ffmpeg", 0, true, profile_id);
                if self.command_available("brew").await {
                    self.broadcast("Uninstalling FFmpeg using Homebrew...\n", profile_id);
                    self.execute_command("brew uninstall ffmpeg", profile_id)
                        .await?;
                } else if self.command_available("port").await {
                    self.broadcast("Uninstalling FFmpeg using MacPorts...\n", profile_id);
                    self.execute_command("sudo port uninstall ffmpeg", profile_id)
                        .await?;
                }
                self.broadcast_progress("ffmpeg", 100, false, profile_id);
                self.broadcast("FFmpeg uninstallation completed\n", profile_id);
            }
        }
        self.mark_dry_installed("ffmpeg", false);
        Ok(())
    }

    async fn do_uninstall_spotdl(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.broadcast_progress("spotdl", 0, true, profile_id);
        self.broadcast("Uninstalling SpotDL...\n", profile_id);
        let python = self.find_python_executable().await?;
        self.execute_command(&format!("{python} -m pip uninstall spotdl -y"), profile_id)
            .await?;
        self.broadcast_progress("spotdl", 100, false, profile_id);
        self.broadcast("SpotDL uninstallation completed\n", profile_id);
        self.mark_dry_installed("spotdl", false);
        Ok(())
    }

    async fn do_uninstall_ytdlp(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.broadcast_progress("ytdlp", 0, true, profile_id);
        self.broadcast("Uninstalling yt-dlp...\n", profile_id);
        match current_platform() {
            Platform::Windows => match self
                .execute_command("choco uninstall yt-dlp -y", profile_id)
                .await
            {
                Ok(()) => {
                    self.broadcast_progress("ytdlp", 100, false, profile_id);
                    self.broadcast(
                        "yt-dlp uninstallation completed via Chocolatey\n",
                        profile_id,
                    );
                    self.broadcast("[YTDLP_UNINSTALLATION_FINISHED]", profile_id);
                }
                Err(e) => {
                    debug!("Chocolatey yt-dlp uninstall failed, trying pip: {}", e);
                    let python = self.find_python_executable().await?;
                    self.execute_command(
                        &format!("{python} -m pip uninstall yt-dlp -y"),
                        profile_id,
                    )
                    .await?;
                    self.broadcast_progress("ytdlp", 100, false, profile_id);
                    self.broadcast("yt-dlp uninstallation completed via pip\n", profile_id);
                    self.broadcast("[YTDLP_UNINSTALLATION_FINISHED]", profile_id);
                }
            },
            Platform::Linux => {
                let mut success = false;
                if self.command_available("apt").await {
                    success = self
                        .execute_command_as_admin("apt remove -y yt-dlp", profile_id)
                        .await
                        .is_ok();
                } else if self.command_available("dnf").await {
                    success = self
                        .execute_command_as_admin("dnf remove -y yt-dlp", profile_id)
                        .await
                        .is_ok();
                } else if self.command_available("pacman").await {
                    success = self
                        .execute_command_as_admin("pacman -R --noconfirm yt-dlp", profile_id)
                        .await
                        .is_ok();
                }
                if !success {
                    self.broadcast(
                        "Package manager uninstallation failed, trying pip...\n",
                        profile_id,
                    );
                    let python = self.find_python_executable().await?;
                    self.execute_command(
                        &format!("{python} -m pip uninstall yt-dlp -y"),
                        profile_id,
                    )
                    .await?;
                }
                self.broadcast_progress("ytdlp", 100, false, profile_id);
                self.broadcast("yt-dlp uninstallation completed\n", profile_id);
                self.broadcast("[YTDLP_UNINSTALLATION_FINISHED]", profile_id);
            }
            Platform::Mac => {
                let mut success = false;
                if self.command_available("brew").await {
                    success = self
                        .execute_command("brew uninstall yt-dlp", profile_id)
                        .await
                        .is_ok();
                    if !success {
                        self.broadcast(
                            "Homebrew uninstallation failed, trying pip...\n",
                            profile_id,
                        );
                    }
                }
                if !success {
                    let python = self.find_python_executable().await?;
                    self.execute_command(
                        &format!("{python} -m pip uninstall yt-dlp -y"),
                        profile_id,
                    )
                    .await?;
                }
                self.broadcast_progress("ytdlp", 100, false, profile_id);
                self.broadcast("yt-dlp uninstallation completed\n", profile_id);
                self.broadcast("[YTDLP_UNINSTALLATION_FINISHED]", profile_id);
            }
        }
        self.mark_dry_installed("ytdlp", false);
        Ok(())
    }

    async fn do_uninstall_parakeet(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.broadcast_progress("parakeet", 0, true, profile_id);
        if current_platform() == Platform::Linux {
            self.broadcast(
                "Uninstalling Parakeet dependencies (removing venv)...\n",
                profile_id,
            );
            let venv_path = format!("{}/.jmedia/parakeet_venv", user_home());
            self.execute_command(&format!("rm -rf {venv_path}"), profile_id)
                .await?;
        } else {
            self.broadcast("Uninstalling Parakeet dependencies...\n", profile_id);
            let python = self.find_python_executable().await?;
            self.execute_pip_command(
                &format!("{python} -m pip uninstall transformers librosa torch -y"),
                profile_id,
            )
            .await?;
        }
        self.broadcast_progress("parakeet", 100, false, profile_id);
        self.broadcast(
            "Parakeet dependencies uninstallation completed\n",
            profile_id,
        );
        self.broadcast("[PARAKEET_UNINSTALLATION_FINISHED]", profile_id);
        self.mark_dry_installed("parakeet", false);
        Ok(())
    }

    async fn do_uninstall_tesseract(&self, profile_id: Option<i64>) -> Result<(), String> {
        match current_platform() {
            Platform::Windows => {
                self.broadcast_progress("tesseract", 0, true, profile_id);
                self.broadcast("Uninstalling Tesseract via Chocolatey...\n", profile_id);
                match self
                    .execute_command("choco uninstall tesseract -y", profile_id)
                    .await
                {
                    Ok(()) => {
                        self.broadcast_progress("tesseract", 100, false, profile_id);
                        self.broadcast("Tesseract uninstallation completed\n", profile_id);
                        self.broadcast("[TESSERACT_UNINSTALLATION_FINISHED]", profile_id);
                    }
                    Err(e) => {
                        debug!("Tesseract uninstall reported an issue: {}", e);
                        self.broadcast_progress("tesseract", 100, false, profile_id);
                        self.broadcast(
                            "Tesseract uninstallation completed with warnings\n",
                            profile_id,
                        );
                        self.broadcast("[TESSERACT_UNINSTALLATION_FINISHED]", profile_id);
                    }
                }
            }
            Platform::Linux => {
                self.broadcast_progress("tesseract", 0, true, profile_id);
                self.broadcast(
                    "Uninstalling Tesseract using system package manager...\n",
                    profile_id,
                );
                let outcome = if self.command_available("apt").await {
                    self.execute_command_as_admin("apt remove -y tesseract-ocr", profile_id)
                        .await
                } else if self.command_available("yum").await {
                    self.execute_command_as_admin("yum remove -y tesseract", profile_id)
                        .await
                } else if self.command_available("dnf").await {
                    self.execute_command_as_admin("dnf remove -y tesseract", profile_id)
                        .await
                } else if self.command_available("pacman").await {
                    self.execute_command_as_admin("pacman -R --noconfirm tesseract", profile_id)
                        .await
                } else {
                    Ok(())
                };
                if let Err(e) = outcome {
                    debug!("Tesseract uninstall reported an issue: {}", e);
                    self.broadcast(
                        "Tesseract uninstallation completed with warnings\n",
                        profile_id,
                    );
                } else {
                    self.broadcast("Tesseract uninstallation completed\n", profile_id);
                }
                self.broadcast_progress("tesseract", 100, false, profile_id);
                self.broadcast("[TESSERACT_UNINSTALLATION_FINISHED]", profile_id);
            }
            Platform::Mac => {
                self.broadcast_progress("tesseract", 0, true, profile_id);
                let outcome = if self.command_available("brew").await {
                    self.broadcast("Uninstalling Tesseract using Homebrew...\n", profile_id);
                    self.execute_command("brew uninstall tesseract", profile_id)
                        .await
                } else if self.command_available("port").await {
                    self.broadcast("Uninstalling Tesseract using MacPorts...\n", profile_id);
                    self.execute_command("sudo port uninstall tesseract", profile_id)
                        .await
                } else {
                    Ok(())
                };
                if let Err(e) = outcome {
                    debug!("Tesseract uninstall reported an issue: {}", e);
                    self.broadcast(
                        "Tesseract uninstallation completed with warnings\n",
                        profile_id,
                    );
                } else {
                    self.broadcast("Tesseract uninstallation completed\n", profile_id);
                }
                self.broadcast_progress("tesseract", 100, false, profile_id);
                self.broadcast("[TESSERACT_UNINSTALLATION_FINISHED]", profile_id);
            }
        }
        self.mark_dry_installed("tesseract", false);
        Ok(())
    }

    // ------------------------------------------------------------- update ops

    async fn do_update_ytdlp(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.broadcast_progress("ytdlp", 0, true, profile_id);
        self.broadcast("Updating yt-dlp...\n", profile_id);
        match current_platform() {
            Platform::Windows => {
                let pip_update: Result<(), String> = async {
                    let python = self.find_python_executable().await?;
                    self.execute_pip_command(
                        &format!("{python} -m pip install --upgrade yt-dlp[default]"),
                        profile_id,
                    )
                    .await
                }
                .await;
                match pip_update {
                    Ok(()) => {
                        self.broadcast_progress("ytdlp", 100, false, profile_id);
                        self.broadcast("yt-dlp update completed via pip\n", profile_id);
                    }
                    Err(_) => {
                        self.broadcast(
                            "pip update failed, trying Chocolatey upgrade...\n",
                            profile_id,
                        );
                        match self
                            .execute_powershell_as_admin("choco upgrade yt-dlp -y", profile_id)
                            .await
                        {
                            Ok(()) => {
                                self.broadcast_progress("ytdlp", 100, false, profile_id);
                                self.broadcast(
                                    "yt-dlp update completed via Chocolatey\n",
                                    profile_id,
                                );
                            }
                            Err(e2) => {
                                self.broadcast(
                                    "yt-dlp update failed. Please check logs for details.\n",
                                    profile_id,
                                );
                                return Err(format!(
                                    "yt-dlp update failed via both pip and Chocolatey: {e2}"
                                ));
                            }
                        }
                    }
                }
            }
            _ => {
                let python = self.find_python_executable().await?;
                // Prefer a per-user install so an apt/PEP-668 managed Python
                // does not block the update. User site-packages wins over the
                // distro yt-dlp for `python -m yt_dlp`.
                let user_update = self
                    .execute_pip_command(
                        &format!("{python} -m pip install --user --upgrade yt-dlp[default]"),
                        profile_id,
                    )
                    .await;
                let update_result = match user_update {
                    Ok(()) => Ok(()),
                    Err(_) => {
                        self.broadcast(
                            "pip --user update failed, retrying with --break-system-packages...\n",
                            profile_id,
                        );
                        self.execute_pip_command(
                            &format!(
                                "{python} -m pip install --user --break-system-packages --upgrade yt-dlp[default]"
                            ),
                            profile_id,
                        )
                        .await
                    }
                };
                update_result?;
                self.broadcast_progress("ytdlp", 100, false, profile_id);
                self.broadcast("yt-dlp update completed via pip\n", profile_id);
            }
        }
        self.mark_dry_installed("ytdlp", true);
        Ok(())
    }

    async fn do_update_ffmpeg(&self, profile_id: Option<i64>) -> Result<(), String> {
        if current_platform() != Platform::Windows {
            return self.do_install_ffmpeg(profile_id).await;
        }
        self.broadcast_progress("ffmpeg", 0, true, profile_id);
        self.broadcast("Updating FFmpeg via Chocolatey...\n", profile_id);
        match self
            .execute_powershell_as_admin("choco upgrade ffmpeg -y", profile_id)
            .await
        {
            Ok(()) => {
                self.broadcast_progress("ffmpeg", 100, false, profile_id);
                self.broadcast("FFmpeg update completed via Chocolatey\n", profile_id);
                self.mark_dry_installed("ffmpeg", true);
                Ok(())
            }
            Err(_) => {
                self.broadcast(
                    "Chocolatey upgrade failed, falling back to full installation...\n",
                    profile_id,
                );
                self.do_install_ffmpeg(profile_id).await
            }
        }
    }

    async fn do_update_deno(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.broadcast_progress("deno", 0, true, profile_id);
        self.broadcast("Updating Deno...\n", profile_id);
        if let Some(deno) = self.find_deno_executable().await {
            match self.run_deno_upgrade(&deno, profile_id).await {
                Ok(()) => {
                    self.broadcast_progress("deno", 100, false, profile_id);
                    self.broadcast("Deno update completed\n", profile_id);
                    self.mark_dry_installed("deno", true);
                    return Ok(());
                }
                Err(e) => {
                    debug!("Deno upgrade failed: {}", e);
                    self.broadcast("Deno upgrade failed, re-running installer...\n", profile_id);
                }
            }
        } else {
            self.broadcast("Deno not found, running installer...\n", profile_id);
        }
        self.do_install_deno(profile_id).await
    }

    // ------------------------------------------------------- public wrappers

    pub async fn install_package_manager(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_package_manager(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_python(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_python(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_node(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_node(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_ffmpeg(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_ffmpeg(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_spotdl(&self, profile_id: Option<i64>) -> Result<String, String> {
        self.do_install_spotdl(profile_id).await?;
        self.clear_cache();
        match self.find_python_executable().await {
            Ok(python) => Ok(python),
            Err(e) => {
                warn!(
                    "Could not determine Python executable after SpotDL installation: {}",
                    e
                );
                Ok(String::new())
            }
        }
    }

    pub async fn install_ytdlp(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_ytdlp(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_parakeet(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_parakeet(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_tesseract(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_tesseract(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_deno(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_install_deno(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn install_all_requirements(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.clear_cache();
        let mut status = self.get_installation_status().await;
        let pm_name = self.package_manager_name().await;

        if !status.choco_installed {
            self.broadcast(format!("Installing {pm_name}...\n"), profile_id);
            self.do_install_package_manager(profile_id).await?;
        }

        // Java refreshes status here without clearing the 24h cache, so the
        // cached pre-install snapshot decides the remaining steps (quirk kept).
        status = self.get_installation_status().await;
        if status.choco_installed {
            if !status.python_installed {
                self.broadcast("Installing Python...\n", profile_id);
                self.do_install_python(profile_id).await?;
            }

            status = self.get_installation_status().await;
            if status.python_installed {
                if !status.ffmpeg_installed {
                    self.broadcast("Installing FFmpeg...\n", profile_id);
                    self.do_install_ffmpeg(profile_id).await?;
                }
                if !status.spotdl_installed {
                    self.broadcast("Installing SpotDL...\n", profile_id);
                    self.do_install_spotdl(profile_id).await?;
                }
                if !status.ytdlp_installed {
                    self.broadcast("Installing yt-dlp...\n", profile_id);
                    self.do_install_ytdlp(profile_id).await?;
                }
                if !self.has_usable_js_runtime().await {
                    self.broadcast(
                        "No JavaScript runtime found - installing Deno (required for YouTube)\n",
                        profile_id,
                    );
                    self.do_install_deno(profile_id).await?;
                }
            }
        }

        self.broadcast("Installation process completed.\n", profile_id);
        self.broadcast("[INSTALLATION_FINISHED]", profile_id);
        Ok(())
    }

    pub async fn uninstall_python(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_python(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn uninstall_node(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_node(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn uninstall_ffmpeg(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_ffmpeg(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn uninstall_spotdl(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_spotdl(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn uninstall_ytdlp(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_ytdlp(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn uninstall_parakeet(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_parakeet(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn uninstall_tesseract(&self, profile_id: Option<i64>) -> Result<(), String> {
        let result = self.do_uninstall_tesseract(profile_id).await;
        if result.is_ok() {
            self.clear_cache();
        }
        result
    }

    pub async fn update_component(
        &self,
        component: &str,
        profile_id: Option<i64>,
    ) -> Result<bool, UpdateComponentError> {
        if self
            .update_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok(false);
        }
        let outcome: Result<(), UpdateComponentError> = match component {
            "choco" => self
                .do_install_package_manager(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "python" => self
                .do_install_python(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "node" => self
                .do_install_node(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "ffmpeg" => self
                .do_update_ffmpeg(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "spotdl" => self
                .do_install_spotdl(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "ytdlp" => self
                .do_update_ytdlp(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "parakeet" => self
                .do_install_parakeet(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "tesseract" => self
                .do_install_tesseract(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            "deno" => self
                .do_update_deno(profile_id)
                .await
                .map_err(UpdateComponentError::Failed),
            other => Err(UpdateComponentError::Unknown(format!(
                "Unknown component: {other}"
            ))),
        };
        self.update_in_progress.store(false, Ordering::SeqCst);
        match outcome {
            Ok(()) => {
                self.clear_cache();
                self.broadcast(
                    format!("[{}_UPDATE_FINISHED]\n", component.to_uppercase()),
                    profile_id,
                );
                info!("Update of {} completed", component);
                Ok(true)
            }
            Err(e) => {
                match &e {
                    UpdateComponentError::Unknown(msg) => {
                        debug!("Update request rejected: {}", msg);
                    }
                    UpdateComponentError::Failed(msg) => {
                        warn!("Update of {} failed: {}", component, msg);
                    }
                }
                Err(e)
            }
        }
    }
}

// ---------------------------------------------------------------- pure helpers

fn allow_unverified_remote_scripts() -> bool {
    [
        "JMEDIA_ALLOW_UNVERIFIED_REMOTE_SCRIPTS",
        REMOTE_SCRIPT_PROPERTY,
    ]
    .iter()
    .any(|key| {
        std::env::var(key)
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

fn manual_remote_command(url: &str) -> String {
    let shell = if url.ends_with(".ps1") {
        "powershell -File"
    } else {
        "bash"
    };
    format!("curl -fsSL {url} | sudo {shell}")
}

fn direct_download_refusal(tool: &str, winget_command: &str, manual_url: &str) -> String {
    format!(
        "Not downloading {tool} directly: the vendor's archives are rebuilt continuously and are not published with a checksum, so the download cannot be pinned or verified. Install it from a package manager instead:\n  {winget_command}\nor use Chocolatey if that is what this machine has. Manual instructions: {manual_url}\n"
    )
}

fn remote_script_refusal(tool: &str, url: &str) -> String {
    format!(
        "Refusing to execute the {tool} installer script from {url} automatically: the content is not pinned to a checksum, so what runs cannot be reviewed or repeated. Run it yourself after reading it, or start JMedia with -D{REMOTE_SCRIPT_PROPERTY}=true to accept the risk.\n"
    )
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let first = text.lines().next()?.trim();
    let token = first.split_whitespace().find(|part| {
        part.chars()
            .next()
            .map(|c| c.is_ascii_digit() || c == 'v' || c == 'V')
            .unwrap_or(false)
    })?;
    let stripped = token.trim_start_matches(['v', 'V']);
    let mut parts = stripped.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

fn parse_major_version(text: &str) -> Option<u32> {
    parse_version(text).map(|(major, _, _)| major)
}

fn version_in_range(version: (u32, u32, u32), min: (u32, u32, u32), max: (u32, u32, u32)) -> bool {
    version >= min && version <= max
}

async fn run_status(program: &str, args: &[&str], timeout_secs: u64) -> bool {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.status()).await {
        Ok(Ok(status)) => status.success(),
        Ok(Err(_)) => false,
        Err(_) => false,
    }
}

async fn capture_output(
    program: &str,
    args: &[&str],
    timeout_secs: u64,
) -> Result<(bool, String), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await {
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            Ok((output.status.success(), format!("{stdout}{stderr}")))
        }
        Ok(Err(e)) => Err(format!("Failed to run {program}: {e}")),
        Err(_) => Err(format!("Command timed out: {program}")),
    }
}

async fn run_streaming_broadcast(
    hub: &Arc<ImportStatusHub>,
    program: &str,
    args: &[&str],
    timeout: Duration,
    profile_id: Option<i64>,
) -> Result<StreamOutcome, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start command: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let hub_out = Arc::clone(hub);
    let stdout_task = tokio::spawn(async move {
        if let Some(stdout) = stdout {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            hub_out.broadcast(profile_id, format!("{trimmed}\n"));
                        }
                    }
                    Err(e) => {
                        debug!("Command stdout read ended: {}", e);
                        break;
                    }
                }
            }
        }
    });
    let hub_err = Arc::clone(hub);
    let stderr_task = tokio::spawn(async move {
        if let Some(stderr) = stderr {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            hub_err.broadcast(profile_id, format!("{trimmed}\n"));
                        }
                    }
                    Err(e) => {
                        debug!("Command stderr read ended: {}", e);
                        break;
                    }
                }
            }
        }
    });
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), stdout_task).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), stderr_task).await;
            Ok(StreamOutcome::Exited(status.code().unwrap_or(-1)))
        }
        Ok(Err(e)) => {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), stdout_task).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), stderr_task).await;
            Err(format!("Failed to wait for command: {e}"))
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), stdout_task).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), stderr_task).await;
            Ok(StreamOutcome::TimedOut)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_dto_matches_java_shape() {
        let status = ImportInstallationStatus::new(
            "Windows".to_string(),
            true,
            true,
            false,
            true,
            true,
            true,
            false,
            false,
            false,
            "Chocolatey found".to_string(),
            "Python found".to_string(),
            "node missing".to_string(),
            "SpotDL found".to_string(),
            "yt-dlp found".to_string(),
            "FFmpeg found".to_string(),
            "parakeet missing".to_string(),
            "tess missing".to_string(),
            "deno missing".to_string(),
        );
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value.get("osName"), Some(&json!("Windows")));
        assert_eq!(value.get("chocoInstalled"), Some(&json!(true)));
        assert_eq!(value.get("chocoInstallProgress"), Some(&json!(100)));
        assert_eq!(value.get("nodeInstallProgress"), Some(&json!(0)));
        assert_eq!(value.get("chocoInstalling"), Some(&json!(false)));
        assert_eq!(value.get("allInstalled"), Some(&json!(true)));
        assert_eq!(value.get("denoInstalled"), Some(&json!(false)));
        assert_eq!(value.get("denoMessage"), Some(&json!("deno missing")));
    }

    #[test]
    fn all_installed_matches_java_required_set() {
        let status = ImportInstallationStatus::new(
            "Linux".to_string(),
            true,
            true,
            false,
            true,
            true,
            true,
            false,
            false,
            false,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        );
        assert!(status.all_installed);
        let mut missing_ffmpeg = status;
        missing_ffmpeg.ffmpeg_installed = false;
        missing_ffmpeg.all_installed = false;
        assert!(!missing_ffmpeg.all_installed);
    }

    #[test]
    fn refusal_messages_are_stable() {
        let ffmpeg = direct_download_refusal("FFmpeg", "winget cmd", "https://url");
        assert!(ffmpeg.contains("Not downloading FFmpeg directly"));
        assert!(ffmpeg.contains("winget cmd"));
        let deno = remote_script_refusal("Deno", "https://deno.com/install.ps1");
        assert!(deno.contains("Refusing to execute the Deno installer script"));
        assert!(deno.contains(REMOTE_SCRIPT_PROPERTY));
        assert_eq!(
            manual_remote_command("https://deno.com/install.ps1"),
            "curl -fsSL https://deno.com/install.ps1 | sudo powershell -File"
        );
        assert_eq!(
            manual_remote_command("https://deno.land/install.sh"),
            "curl -fsSL https://deno.land/install.sh | sudo bash"
        );
    }

    #[test]
    fn version_parsing_matches_js_runtime_resolver() {
        assert_eq!(parse_version("v22.13.1\n"), Some((22, 13, 1)));
        assert_eq!(parse_major_version("v22.13.1"), Some(22));
        assert_eq!(parse_version("deno 2.1.3 (release)"), Some((2, 1, 3)));
        assert_eq!(parse_version("1.2.11\n"), Some((1, 2, 11)));
        assert_eq!(parse_version("not a version"), None);
        assert!(version_in_range((1, 2, 11), (1, 2, 11), (1, 3, 14)));
        assert!(version_in_range((1, 3, 14), (1, 2, 11), (1, 3, 14)));
        assert!(!version_in_range((1, 3, 15), (1, 2, 11), (1, 3, 14)));
        assert!(!version_in_range((1, 2, 10), (1, 2, 11), (1, 3, 14)));
    }

    #[test]
    fn validation_message_lists_missing_tools_only() {
        let hub = Arc::new(ImportStatusHub::new());
        let service = InstallationService::new(hub);
        let status = ImportInstallationStatus::new(
            "Windows".to_string(),
            true,
            false,
            true,
            true,
            true,
            false,
            false,
            true,
            true,
            "Chocolatey found".to_string(),
            "Python missing".to_string(),
            "Node.js found".to_string(),
            "SpotDL found".to_string(),
            "yt-dlp found".to_string(),
            "FFmpeg missing".to_string(),
            "Parakeet missing".to_string(),
            "Tesseract found".to_string(),
            "Deno found".to_string(),
        );
        let msg = service
            .validate_installation_message(&status, "Chocolatey")
            .expect("status is not all installed");
        assert!(msg.starts_with("SpotDL functionality requires the following external tools:\n"));
        assert!(msg.contains("- Python: Python missing\n"));
        assert!(msg.contains("- FFmpeg: FFmpeg missing\n"));
        assert!(msg.contains("- Parakeet: Parakeet missing\n"));
        assert!(!msg.contains("Package Manager"));
        assert!(!msg.contains("SpotDL:"));
    }

    #[tokio::test]
    async fn update_component_rejects_unknown_and_releases_lock() {
        let hub = Arc::new(ImportStatusHub::new());
        let service = InstallationService::new(hub);
        let first = service.update_component("bogus", None).await;
        assert_eq!(
            first,
            Err(UpdateComponentError::Unknown(
                "Unknown component: bogus".to_string()
            ))
        );
        let second = service.update_component("bogus", None).await;
        assert_eq!(
            second,
            Err(UpdateComponentError::Unknown(
                "Unknown component: bogus".to_string()
            ))
        );
    }
}
