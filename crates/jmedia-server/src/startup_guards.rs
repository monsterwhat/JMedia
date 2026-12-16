//! Startup lifecycle guards: single-instance file lock and orphaned external
//! tool cleanup (ports of `Services/SingleInstanceGuard.java` and
//! `Services/OrphanProcessReaper.java`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use tokio::process::Command;
use tracing::{debug, error, info, warn};

pub const ALREADY_RUNNING_MESSAGE: &str = "JMedia is already running — close the existing instance \
     (check the system tray) before starting a new one";

/// Holds the exclusive `app.lock` file for the lifetime of the process. The OS
/// releases the lock automatically on crash or exit.
pub struct SingleInstanceGuard {
    _file: std::fs::File,
    path: PathBuf,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        info!(
            "Single-instance lock released (guard drop): {}",
            self.path.display()
        );
    }
}

/// Acquires `<home_dir>/app.lock` exclusively via `File::try_lock`. Returns an
/// error containing [`ALREADY_RUNNING_MESSAGE`] when another process holds it.
pub async fn acquire_single_instance(home_dir: &Path) -> anyhow::Result<SingleInstanceGuard> {
    let path = home_dir.join("app.lock");
    let lock_path = path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<std::fs::File, String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("Failed to acquire JMedia single-instance lock: {}", e))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(format!(
                "{} (lock file: {})",
                ALREADY_RUNNING_MESSAGE,
                lock_path.display()
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(format!(
                "Failed to acquire JMedia single-instance lock: {}",
                e
            )),
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("single-instance lock task failed: {e}"))?;
    let file = match result {
        Ok(file) => file,
        Err(message) => {
            error!("{}", message);
            return Err(anyhow::anyhow!(message));
        }
    };
    info!("Single-instance lock acquired: {}", path.display());
    Ok(SingleInstanceGuard { _file: file, path })
}

fn tool_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(ffmpeg|ffprobe|python|python3|py|spotdl|yt-dlp)(\.exe)?$")
            .expect("valid orphan tool name regex")
    })
}

fn signature_regexes() -> &'static Vec<Regex> {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        [
            r"(?i).*\-f\s+hls\s+.*\.m3u8.*",
            r"(?i).*frag_keyframe.*pipe:1.*",
            r"(?i).*\-output_ts_offset\s+[0-9.\-]+\s+.*cache\-.*\.mp4.*",
            r"(?i).*\-frames:v\s+1\s+.*libwebp.*",
            r"(?i).*\-f\s+(s16le|s16be|f32le|f32be|f24le|u8)\s+.*pipe:1.*",
            r"(?i).*\-f\s+sup\b.*",
            r"(?i).*\-m\s+whisper\b.*",
            r"(?i).*\-m\s+yt_dlp\b.*",
            r"(?i).*\-m\s+spotdl\b.*",
            r"(?i).*spotdl(\.exe)?\s+.*\-\-output\s+.*",
            r"(?i).*run_parakeet\.py.*",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("valid orphan signature regex"))
        .collect()
    })
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u64,
    pub name: String,
    pub command_line: String,
}

pub fn matches_signature(command_line: &str) -> bool {
    signature_regexes()
        .iter()
        .any(|re| re.is_match(command_line))
}

pub fn is_reapable_candidate(process: &ProcessInfo) -> bool {
    !process.command_line.trim().is_empty()
        && tool_name_regex().is_match(&process.name)
        && matches_signature(&process.command_line)
}

fn truncate(s: &str) -> String {
    if s.chars().count() > 200 {
        let mut out: String = s.chars().take(200).collect();
        out.push_str("...");
        out
    } else {
        s.to_string()
    }
}

/// Parses tab-separated `pid\tname\tcommandLine` lines (Windows PowerShell output).
pub fn parse_windows_process_lines(text: &str) -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let Some(first) = line.find('\t') else {
            continue;
        };
        if first == 0 {
            continue;
        }
        let Some(second_rel) = line[first + 1..].find('\t') else {
            continue;
        };
        let second = first + 1 + second_rel;
        let Ok(pid) = line[..first].trim().parse::<u64>() else {
            continue;
        };
        out.push(ProcessInfo {
            pid,
            name: line[first + 1..second].to_string(),
            command_line: line[second + 1..].to_string(),
        });
    }
    out
}

/// Parses `pid= comm= args=` lines (POSIX `ps` output).
pub fn parse_posix_process_lines(text: &str) -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(first) = line.find(' ') else {
            continue;
        };
        if first == 0 {
            continue;
        }
        let Some(second_rel) = line[first + 1..].find(' ') else {
            continue;
        };
        let second = first + 1 + second_rel;
        let Ok(pid) = line[..first].parse::<u64>() else {
            continue;
        };
        out.push(ProcessInfo {
            pid,
            name: line[first + 1..second].to_string(),
            command_line: line[second + 1..].to_string(),
        });
    }
    out
}

fn is_windows() -> bool {
    cfg!(windows)
}

async fn run_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            debug!("OrphanProcessReaper: could not spawn {}: {}", program, e);
            return None;
        }
    };
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Some(output),
        Ok(Err(e)) => {
            warn!("OrphanProcessReaper: {} failed: {}", program, e);
            None
        }
        Err(_) => {
            warn!(
                "OrphanProcessReaper: {} timed out after {}s",
                program,
                timeout.as_secs()
            );
            None
        }
    }
}

async fn query_windows_processes() -> Vec<ProcessInfo> {
    let script = "Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^(ffmpeg|ffprobe|python|python3|py|spotdl|yt-dlp)(\\.exe)?$' -and $_.CommandLine } | ForEach-Object { \"$($_.ProcessId)`t$($_.Name)`t$($_.CommandLine)\" }";
    let Some(output) = run_with_timeout(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", script],
        Duration::from_secs(30),
    )
    .await
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_windows_process_lines(&text)
}

async fn query_posix_processes() -> Vec<ProcessInfo> {
    let Some(output) =
        run_with_timeout("ps", &["-eo", "pid=,comm=,args="], Duration::from_secs(30)).await
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_posix_process_lines(&text)
}

async fn kill_tree(pid: u64) {
    if is_windows() {
        let pid_arg = pid.to_string();
        let _ = run_with_timeout(
            "taskkill.exe",
            &["/F", "/T", "/PID", &pid_arg],
            Duration::from_secs(5),
        )
        .await;
    } else {
        let pid_arg = pid.to_string();
        let _ = run_with_timeout("kill", &["-9", &pid_arg], Duration::from_secs(5)).await;
    }
}

/// Startup janitor: kills external tool processes left behind by a previous
/// non-graceful run whose command line matches a JMedia invocation signature.
pub async fn reap_orphans() {
    let candidates = if is_windows() {
        query_windows_processes().await
    } else {
        query_posix_processes().await
    };
    let mut killed = 0usize;
    for process in candidates {
        if !is_reapable_candidate(&process) {
            continue;
        }
        kill_tree(process.pid).await;
        killed += 1;
        warn!(
            "OrphanProcessReaper killed stale {} (pid={}): {}",
            process.name,
            process.pid,
            truncate(&process.command_line)
        );
    }
    if killed > 0 {
        warn!(
            "OrphanProcessReaper terminated {} leftover process(es) from a previous run",
            killed
        );
    }
}

/// Spawns the orphan scan in the background. `JMEDIA_DISABLE_ORPHAN_REAPER=1`
/// is an internal test seam; production defaults to running the scan.
pub fn spawn_orphan_reaper() {
    if std::env::var("JMEDIA_DISABLE_ORPHAN_REAPER")
        .ok()
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes"
        })
        .unwrap_or(false)
    {
        info!("OrphanProcessReaper disabled via JMEDIA_DISABLE_ORPHAN_REAPER");
        return;
    }
    tokio::spawn(async {
        reap_orphans().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_lines() {
        let text = "123\tffmpeg.exe\tffmpeg -f hls out.m3u8\r\nbad line\r\n456\tpython.exe\tpython -m yt_dlp url\r\n";
        let rows = parse_windows_process_lines(text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, 123);
        assert_eq!(rows[0].name, "ffmpeg.exe");
        assert!(matches_signature(&rows[0].command_line));
        assert_eq!(rows[1].pid, 456);
        assert!(matches_signature(&rows[1].command_line));
    }

    #[test]
    fn parses_posix_lines_and_filters() {
        let text = "  10 ffmpeg ffmpeg -i in.mp4 -frames:v 1 out.webp -c:v libwebp\n  11 bash bash -c echo hi\n";
        let rows = parse_posix_process_lines(text);
        assert_eq!(rows.len(), 2);
        let candidates: Vec<_> = rows.iter().filter(|p| is_reapable_candidate(p)).collect();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].pid, 10);
    }
}
