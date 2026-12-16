//! Native desktop helpers: headless / desktop-support detection and native
//! folder pickers (port of the `java.awt.GraphicsEnvironment.isHeadless()` /
//! `JFileChooser` folder chooser behavior in `API/Rest/SettingsApi.java`).
//!
//! The Java implementation opens a Swing `JFileChooser` in `DIRECTORIES_ONLY`
//! mode on the AWT event thread and waits up to 5 minutes for a selection.
//! The Rust port shells out to the native OS picker with `tokio::process`
//! (never blocking the async runtime):
//!
//! * Windows: PowerShell WinForms `FolderBrowserDialog`
//! * macOS: `osascript` `choose folder`
//! * Linux: `zenity`, falling back to `kdialog` and `yad`
//!
//! No extra crate dependency is required.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use tokio::process::Command;

/// Java `selectedPathFuture.get(5, TimeUnit.MINUTES)` timeout.
pub const PICKER_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Windows `CREATE_NO_WINDOW` process creation flag (hide console windows).
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Coarse host OS classification used by pure headless-detection helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsKind {
    Windows,
    MacOs,
    Linux,
    OtherUnix,
}

/// Current host OS.
pub fn current_os() -> OsKind {
    if cfg!(windows) {
        OsKind::Windows
    } else if cfg!(target_os = "macos") {
        OsKind::MacOs
    } else if cfg!(target_os = "linux") {
        OsKind::Linux
    } else {
        OsKind::OtherUnix
    }
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Pure equivalent of `java.awt.GraphicsEnvironment.isHeadless()`.
///
/// Java logic (`GraphicsEnvironment.getHeadlessProperty` + `isHeadless`):
/// * an explicit headless property always wins;
/// * Windows and macOS report a headless environment only when explicitly
///   requested (the Java app sets `java.awt.headless=false` explicitly);
/// * on other Unix systems AWT is headless when neither `DISPLAY` nor
///   `WAYLAND_DISPLAY` is set (Linux Wayland JREs honor `WAYLAND_DISPLAY`).
///
/// The Rust port accepts `JMEDIA_HEADLESS` (test/runtime seam) and
/// `JAVA_AWT_HEADLESS` (the JVM's `_JAVA_OPTIONS`-style env spelling) as the
/// explicit override.
pub fn is_headless_from<F>(get_env: F, os: OsKind) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    for key in ["JMEDIA_HEADLESS", "JAVA_AWT_HEADLESS"] {
        if let Some(raw) = get_env(key)
            && let Some(v) = parse_bool_flag(&raw)
        {
            return v;
        }
    }
    match os {
        OsKind::Windows | OsKind::MacOs => false,
        OsKind::Linux | OsKind::OtherUnix => {
            let has_display =
                |key: &str| get_env(key).map(|v| !v.trim().is_empty()).unwrap_or(false);
            !(has_display("DISPLAY") || has_display("WAYLAND_DISPLAY"))
        }
    }
}

/// Environment-based headless detection for the current process.
pub fn is_headless() -> bool {
    let env: HashMap<String, String> = std::env::vars().collect();
    is_headless_from(|k| env.get(k).cloned(), current_os())
}

/// Equivalent of `java.awt.Desktop.isDesktopSupported()` /
/// `SystemTray.isSupported()` in this deployment: available when the process
/// is not headless.
pub fn is_desktop_supported() -> bool {
    !is_headless()
}

/// Desktop launcher opt-out seam (`JMEDIA_DESKTOP_DISABLE=1|true|yes`).
pub fn desktop_disabled_by_env() -> bool {
    std::env::var("JMEDIA_DESKTOP_DISABLE")
        .ok()
        .and_then(|v| parse_bool_flag(&v))
        .unwrap_or(false)
}

/// Errors opening the native folder picker. `java_message()` produces the
/// message fragment Java appends to `"Error opening folder chooser: "`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerError {
    /// Environment reported headless (`GraphicsEnvironment.isHeadless()`).
    Headless,
    /// Selection timed out after 5 minutes (`TimeoutException` has a null
    /// message in Java, which string-concatenates to `"null"`).
    Timeout,
    /// No native picker tool is installed on this platform.
    Unavailable(String),
    /// Picker process failed to start or exited with an error.
    Failed(String),
}

impl PickerError {
    pub fn java_message(&self) -> String {
        match self {
            PickerError::Headless => {
                "Folder browser is not available on this server configuration".to_string()
            }
            PickerError::Timeout => "null".to_string(),
            PickerError::Unavailable(m) | PickerError::Failed(m) => m.clone(),
        }
    }
}

/// Encode a PowerShell script as `-EncodedCommand` (UTF-16LE base64). Avoids
/// all command-line quoting issues for embedded scripts.
pub fn powershell_encoded_command(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn trim_trailing_newlines(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .trim_end_matches(['\r', '\n'])
        .to_string()
}

async fn run_capture(
    mut cmd: Command,
    timeout: Duration,
) -> Result<std::process::Output, PickerError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let fut = cmd.output();
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                Err(PickerError::Unavailable(format!(
                    "Native folder picker executable not found: {e}"
                )))
            } else {
                Err(PickerError::Failed(format!(
                    "Failed to launch native folder picker: {e}"
                )))
            }
        }
        Err(_) => Err(PickerError::Timeout),
    }
}

fn stderr_summary(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        return err;
    }
    match out.status.code() {
        Some(code) => format!("Native folder picker exited with code {code}"),
        None => "Native folder picker terminated by signal".to_string(),
    }
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
fn windows_picker_script() -> &'static str {
    r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$dlg = New-Object System.Windows.Forms.FolderBrowserDialog
$dlg.Description = $env:JMEDIA_PICKER_TITLE
$dlg.ShowNewFolderButton = $true
if ($env:JMEDIA_PICKER_INITIAL -and (Test-Path -LiteralPath $env:JMEDIA_PICKER_INITIAL -PathType Container)) {
    $dlg.SelectedPath = $env:JMEDIA_PICKER_INITIAL
}
$result = $dlg.ShowDialog()
if ($result -eq [System.Windows.Forms.DialogResult]::OK) {
    [Console]::Out.Write($dlg.SelectedPath)
}
"#
}

#[cfg(windows)]
async fn pick_windows(
    title: &str,
    initial: Option<&str>,
    timeout: Duration,
) -> Result<String, PickerError> {
    let encoded = powershell_encoded_command(windows_picker_script());
    let mut cmd = Command::new("powershell.exe");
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
    cmd.env("JMEDIA_PICKER_TITLE", title);
    cmd.env("JMEDIA_PICKER_INITIAL", initial.unwrap_or(""));
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = run_capture(cmd, timeout).await?;
    if out.status.success() {
        Ok(trim_trailing_newlines(&out.stdout))
    } else {
        Err(PickerError::Failed(stderr_summary(&out)))
    }
}

// ---------------------------------------------------------------- macOS

fn applescript_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn macos_picker_script(title: &str, initial: Option<&str>) -> String {
    let title = applescript_escape(title);
    match initial {
        Some(dir) => format!(
            "POSIX path of (choose folder with prompt \"{title}\" default location (POSIX file \"{}\"))",
            applescript_escape(dir)
        ),
        None => format!("POSIX path of (choose folder with prompt \"{title}\")"),
    }
}

async fn pick_macos(
    title: &str,
    initial: Option<&str>,
    timeout: Duration,
) -> Result<String, PickerError> {
    let script = macos_picker_script(title, initial);
    let mut cmd = Command::new("osascript");
    cmd.args(["-e", &script]);
    let out = run_capture(cmd, timeout).await?;
    if out.status.success() {
        Ok(trim_trailing_newlines(&out.stdout))
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        // osascript exits 1 with "User canceled. (-128)" when the chooser is dismissed.
        if err.contains("-128") || err.to_ascii_lowercase().contains("user canceled") {
            Ok(String::new())
        } else {
            Err(PickerError::Failed(stderr_summary(&out)))
        }
    }
}

// ---------------------------------------------------------------- Linux / Unix

struct LinuxTool {
    program: &'static str,
    args: Vec<String>,
    cancel_exit_code: i32,
}

fn linux_picker_commands(title: &str, initial: Option<&str>) -> Vec<LinuxTool> {
    let mut zenity_args = vec![
        "--file-selection".to_string(),
        "--directory".to_string(),
        format!("--title={title}"),
    ];
    let mut kdialog_args = vec!["--getexistingdirectory".to_string()];
    if let Some(dir) = initial {
        kdialog_args.push(dir.to_string());
    }
    kdialog_args.push("--title".to_string());
    kdialog_args.push(title.to_string());
    let mut yad_args = vec![
        "--file-selection".to_string(),
        "--directory".to_string(),
        format!("--title={title}"),
    ];
    if let Some(dir) = initial {
        let mut with_sep = dir.to_string();
        if !with_sep.ends_with(std::path::MAIN_SEPARATOR) {
            with_sep.push(std::path::MAIN_SEPARATOR);
        }
        zenity_args.push(format!("--filename={with_sep}"));
        yad_args.push(format!("--filename={with_sep}"));
    }
    vec![
        LinuxTool {
            program: "zenity",
            args: zenity_args,
            cancel_exit_code: 1,
        },
        LinuxTool {
            program: "kdialog",
            args: kdialog_args,
            cancel_exit_code: 1,
        },
        LinuxTool {
            program: "yad",
            args: yad_args,
            cancel_exit_code: 1,
        },
    ]
}

async fn pick_linux(
    title: &str,
    initial: Option<&str>,
    timeout: Duration,
) -> Result<String, PickerError> {
    let tools = linux_picker_commands(title, initial);
    let mut unavailable: Vec<String> = Vec::new();
    for tool in tools {
        let mut cmd = Command::new(tool.program);
        cmd.args(&tool.args);
        match run_capture(cmd, timeout).await {
            Ok(out) if out.status.success() => return Ok(trim_trailing_newlines(&out.stdout)),
            Ok(out) if out.status.code() == Some(tool.cancel_exit_code) => {
                return Ok(String::new());
            }
            Ok(out) => return Err(PickerError::Failed(stderr_summary(&out))),
            Err(PickerError::Unavailable(_)) => {
                unavailable.push(tool.program.to_string());
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(PickerError::Unavailable(format!(
        "No native folder picker available (tried {})",
        unavailable.join(", ")
    )))
}

/// Open the native OS folder picker.
///
/// Returns `Ok("")` when the user cancels (Java completes the future with
/// `""`), `Ok(path)` for an approved selection, or an error that callers map
/// to the Java 500 `"Error opening folder chooser: ..."` response.
///
/// `initial` must already be validated as an existing directory by the caller
/// (Java only calls `setCurrentDirectory` when the path exists and is a dir).
pub async fn pick_folder(title: &str, initial: Option<&str>) -> Result<String, PickerError> {
    pick_folder_with_timeout(title, initial, PICKER_TIMEOUT).await
}

/// Same as [`pick_folder`] with an explicit timeout (used by tests/seams).
pub async fn pick_folder_with_timeout(
    title: &str,
    initial: Option<&str>,
    timeout: Duration,
) -> Result<String, PickerError> {
    if is_headless() {
        return Err(PickerError::Headless);
    }
    let initial = initial.filter(|p| !p.trim().is_empty());
    match current_os() {
        OsKind::Windows => {
            #[cfg(windows)]
            {
                pick_windows(title, initial, timeout).await
            }
            #[cfg(not(windows))]
            {
                let _ = (title, initial, timeout);
                Err(PickerError::Unavailable(
                    "Windows folder picker is not available on this platform".to_string(),
                ))
            }
        }
        OsKind::MacOs => pick_macos(title, initial, timeout).await,
        OsKind::Linux | OsKind::OtherUnix => pick_linux(title, initial, timeout).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn windows_and_macos_are_non_headless_by_default() {
        let env = env_of(&[]);
        assert!(!is_headless_from(|k| env.get(k).cloned(), OsKind::Windows));
        assert!(!is_headless_from(|k| env.get(k).cloned(), OsKind::MacOs));
    }

    #[test]
    fn linux_headless_follows_display_variables() {
        let empty = env_of(&[]);
        assert!(is_headless_from(|k| empty.get(k).cloned(), OsKind::Linux));

        let x11 = env_of(&[("DISPLAY", ":0")]);
        assert!(!is_headless_from(|k| x11.get(k).cloned(), OsKind::Linux));

        let wayland = env_of(&[("WAYLAND_DISPLAY", "wayland-0")]);
        assert!(!is_headless_from(
            |k| wayland.get(k).cloned(),
            OsKind::Linux
        ));

        let blank = env_of(&[("DISPLAY", "  ")]);
        assert!(is_headless_from(|k| blank.get(k).cloned(), OsKind::Linux));
    }

    #[test]
    fn explicit_headless_flag_overrides_platform_default() {
        let env = env_of(&[("JMEDIA_HEADLESS", "true")]);
        assert!(is_headless_from(|k| env.get(k).cloned(), OsKind::Windows));

        let env = env_of(&[("JMEDIA_HEADLESS", "1"), ("DISPLAY", ":0")]);
        assert!(is_headless_from(|k| env.get(k).cloned(), OsKind::Linux));

        let env = env_of(&[("JAVA_AWT_HEADLESS", "0")]);
        assert!(!is_headless_from(|k| env.get(k).cloned(), OsKind::Linux));

        let env = env_of(&[("JMEDIA_HEADLESS", "false")]);
        assert!(!is_headless_from(|k| env.get(k).cloned(), OsKind::Windows));
    }

    #[test]
    fn desktop_flag_parsing() {
        assert_eq!(parse_bool_flag("1"), Some(true));
        assert_eq!(parse_bool_flag("YES"), Some(true));
        assert_eq!(parse_bool_flag("off"), Some(false));
        assert_eq!(parse_bool_flag("maybe"), None);
    }

    #[test]
    fn powershell_encoded_command_roundtrips_utf16le() {
        let script = "Write-Output 'héllo'";
        let encoded = powershell_encoded_command(script);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("valid base64");
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), script);
    }

    #[test]
    fn applescript_escape_quotes_and_backslashes() {
        assert_eq!(applescript_escape(r#"a"b\c"#), r#"a\"b\\c"#);
        let script = macos_picker_script("Select Music Folder", Some("/music"));
        assert!(script.contains("choose folder with prompt \"Select Music Folder\""));
        assert!(script.contains("POSIX file \"/music\""));
        let no_initial = macos_picker_script("Select Video Folder", None);
        assert!(!no_initial.contains("default location"));
    }

    #[test]
    fn linux_picker_command_fallbacks() {
        let tools = linux_picker_commands("Select Music Folder", Some("/music"));
        let names: Vec<&str> = tools.iter().map(|t| t.program).collect();
        assert_eq!(names, vec!["zenity", "kdialog", "yad"]);
        assert!(tools[0].args.iter().any(|a| a == "--directory"));
        assert!(
            tools[0]
                .args
                .iter()
                .any(|a| a == "--title=Select Music Folder")
        );
        assert!(
            tools[0]
                .args
                .iter()
                .any(|a| a.starts_with("--filename=/music"))
        );
        assert_eq!(tools[1].args[0], "--getexistingdirectory");
        assert_eq!(tools[1].args[1], "/music");
    }

    #[test]
    fn picker_error_java_messages() {
        assert_eq!(PickerError::Timeout.java_message(), "null");
        assert_eq!(PickerError::Failed("boom".into()).java_message(), "boom");
        assert!(
            PickerError::Headless
                .java_message()
                .contains("Folder browser is not available")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_script_uses_folder_browser_dialog() {
        let script = windows_picker_script();
        assert!(script.contains("FolderBrowserDialog"));
        assert!(script.contains("JMEDIA_PICKER_TITLE"));
        assert!(script.contains("JMEDIA_PICKER_INITIAL"));
    }
}
