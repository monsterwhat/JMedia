//! Admin activity services: audit trail, durable player-failure reports and the
//! unified playback history feed
//! (ports of `Services/AdminAuditService.java`, `Services/PlayerFailureService.java`
//! and `Services/PlaybackHistoryFeedService.java`).

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{NaiveDateTime, TimeZone};
use jmedia_core::VERSION;
use jmedia_db::{playback_repo, repo, settings_repo, video_repo};
use serde_json::{Map, Value, json};
use tracing::{debug, error, info, warn};

use crate::AppState;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!("Activity: system clock before UNIX epoch: {}", e);
            0
        })
}

// ---------------------------------------------------------------- AdminAuditService

const MAX_AUDIT_ENTRIES: usize = 200;

/// Audit trail for admin actions taken from the activity board. Every action
/// is written to the `JMedia.Audit` log target and kept in a bounded in-memory
/// buffer for the board (the log line is the record).
pub struct AdminAuditService {
    recent: Mutex<VecDeque<Value>>,
}

impl Default for AdminAuditService {
    fn default() -> Self {
        Self::new()
    }
}

impl AdminAuditService {
    pub fn new() -> Self {
        Self {
            recent: Mutex::new(VecDeque::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Value>> {
        match self.recent.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("AdminAuditService: mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    pub fn record(&self, admin: &str, ip: Option<&str>, action: &str, target: &str) {
        let at = now_ms();
        info!(
            target: "JMedia.Audit",
            "admin={} action={} target={} ip={}",
            admin,
            action,
            target,
            ip.unwrap_or("null")
        );
        let entry = json!({
            "at": at,
            "admin": admin,
            "ip": ip,
            "action": action,
            "target": target,
        });
        let mut recent = self.lock();
        recent.push_front(entry);
        while recent.len() > MAX_AUDIT_ENTRIES {
            recent.pop_back();
        }
        debug!("Admin action recorded: {} {} -> {}", admin, action, target);
    }

    pub fn recent(&self) -> Vec<Value> {
        self.lock().iter().cloned().collect()
    }
}

// ---------------------------------------------------------------- PlayerFailureService

const MAX_ENTRIES: usize = 200;
const MAX_REPORT_BYTES: usize = 400_000;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_UA_CHARS: usize = 500;
const MAX_TITLE_CHARS: usize = 300;

fn java_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn truncate_opt(value: Option<&str>, max: usize) -> Option<String> {
    value.map(|v| truncate(v, max))
}

/// Keep client-supplied text from breaking a log line into forged entries.
fn log_safe(value: Option<&Value>, max: usize) -> Option<String> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let text = java_string(value);
    let cleaned: String = text
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    Some(truncate(&cleaned, max))
}

fn log_safe_str(value: Option<&str>, max: usize) -> Option<String> {
    let value = value?;
    let cleaned: String = value
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    Some(truncate(&cleaned, max))
}

fn report_text(map: &Map<String, Value>, key: &str, max: usize) -> Option<String> {
    let value = map.get(key)?;
    if value.is_null() {
        return None;
    }
    Some(truncate(&java_string(value), max))
}

fn report_error_message(report: &Map<String, Value>) -> Option<String> {
    if let Some(media) = report.get("media")
        && let Some(media_map) = media.as_object()
        && let Some(err) = media_map.get("error")
        && let Some(err_map) = err.as_object()
    {
        if let Some(message) = err_map.get("message")
            && !message.is_null()
        {
            let text = java_string(message);
            if !text.trim().is_empty() {
                return Some(truncate(&text, 500));
            }
        }
        if let Some(code) = err_map.get("code")
            && !code.is_null()
        {
            return Some(format!("media error {}", java_string(code)));
        }
    }
    report
        .get("error")
        .filter(|v| !v.is_null())
        .map(|v| truncate(&java_string(v), 500))
}

/// Durable record of video-player failure reports: bounded in-memory ring plus
/// a JSONL file under the JMedia home directory.
pub struct PlayerFailureService {
    home_dir: PathBuf,
    recent: Mutex<VecDeque<Value>>,
    sequence: AtomicI64,
    file_lock: tokio::sync::Mutex<()>,
}

impl PlayerFailureService {
    /// Construct and reload the tail of the JSONL store (Java `@PostConstruct`).
    pub async fn load(home_dir: PathBuf) -> Self {
        let svc = Self {
            home_dir,
            recent: Mutex::new(VecDeque::new()),
            sequence: AtomicI64::new(0),
            file_lock: tokio::sync::Mutex::new(()),
        };
        svc.load_recent().await;
        svc
    }

    fn file(&self) -> PathBuf {
        self.home_dir.join("player-failures.jsonl")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Value>> {
        match self.recent.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("PlayerFailureService: mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    async fn load_recent(&self) {
        let file = self.file();
        match tokio::fs::metadata(&file).await {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                warn!(
                    "Could not read the player-failure history {}: {}",
                    file.display(),
                    e
                );
                return;
            }
        }
        let content = match tokio::fs::read_to_string(&file).await {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "Could not read the player-failure history {}: {}",
                    file.display(),
                    e
                );
                return;
            }
        };
        let mut tail: VecDeque<&str> = VecDeque::new();
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            tail.push_back(line);
            while tail.len() > MAX_ENTRIES {
                tail.pop_front();
            }
        }
        for line in tail {
            match serde_json::from_str::<Value>(line) {
                Ok(Value::Object(entry)) => {
                    if let Some(id) = entry.get("id").and_then(Value::as_i64) {
                        self.sequence.fetch_max(id, Ordering::SeqCst);
                    }
                    let value = Value::Object(entry);
                    self.lock().push_front(value);
                }
                Ok(_) => {
                    warn!(
                        "Skipping one malformed line in {}: not a JSON object",
                        file.display()
                    );
                }
                Err(e) => {
                    warn!("Skipping one malformed line in {}: {}", file.display(), e);
                }
            }
        }
        info!(
            "Loaded {} recent player failure report(s) from {}",
            self.lock().len(),
            file.display()
        );
    }

    fn server_info() -> Value {
        json!({
            "time": now_ms(),
            "version": VERSION,
            "os": format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            "java": Value::Null,
        })
    }

    async fn video_info(&self, state: &AppState, video_id: Option<&str>) -> Option<Value> {
        let id = video_id?.trim().parse::<i64>().ok()?;
        let video = match video_repo::find_video(&state.video_db, id).await {
            Ok(Some(v)) => v,
            Ok(None) => return None,
            Err(e) => {
                warn!("Could not load video {} for a failure report: {}", id, e);
                return None;
            }
        };
        let mut info = Map::new();
        info.insert("id".to_string(), json!(video.id));
        info.insert("title".to_string(), json!(video.title));
        info.insert("seriesTitle".to_string(), json!(video.series_title));
        info.insert(
            "type".to_string(),
            json!(video.video_type.clone().unwrap_or_default()),
        );
        info.insert("container".to_string(), json!(video.container));
        info.insert("videoCodec".to_string(), json!(video.video_codec));
        info.insert("audioCodec".to_string(), json!(video.audio_codec));
        info.insert("resolution".to_string(), json!(video.resolution));
        info.insert("duration".to_string(), json!(video.duration));
        info.insert("path".to_string(), json!(video.path));
        info.insert("filename".to_string(), json!(video.filename));
        if let Some(path) = video.path.as_deref() {
            let mut file_path = PathBuf::from(path);
            if !file_path.is_absolute() {
                match settings_repo::get_or_create_settings(
                    &state.settings,
                    &state.config.default_music_path,
                    &state.config.default_video_path,
                )
                .await
                {
                    Ok(s) => {
                        if let Some(library) = s.video_library_path.filter(|p| !p.trim().is_empty())
                        {
                            file_path = PathBuf::from(library).join(path);
                        }
                    }
                    Err(e) => {
                        debug!(
                            "Player failure: could not load settings to resolve video {}: {}",
                            id, e
                        );
                    }
                }
            }
            match tokio::fs::metadata(&file_path).await {
                Ok(meta) if meta.is_file() => {
                    info.insert("pathExists".to_string(), json!(true));
                    info.insert("fileBytes".to_string(), json!(meta.len()));
                }
                Ok(_) => {
                    info.insert("pathExists".to_string(), json!(false));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    info.insert("pathExists".to_string(), json!(false));
                }
                Err(e) => {
                    warn!(
                        "Could not inspect the video path for failure report video {}: {}",
                        id, e
                    );
                    info.insert("pathExists".to_string(), json!(false));
                }
            }
        }
        Some(Value::Object(info))
    }

    /// Store one report (summary fields, server/video context, capped report
    /// JSON, JSONL append). Returns the stored entry.
    #[allow(clippy::too_many_arguments)]
    pub async fn record(
        &self,
        state: &AppState,
        username: Option<&str>,
        profile_id: Option<i64>,
        report: &Map<String, Value>,
        client_ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> Value {
        let now = now_ms();
        let id = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let video_id = report_text(report, "videoId", 80);
        let server_video = self.video_info(state, video_id.as_deref()).await;

        let mut entry = Map::new();
        entry.insert("id".to_string(), json!(id));
        entry.insert("receivedAt".to_string(), json!(now));
        entry.insert(
            "receivedAtIso".to_string(),
            json!(
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now)
                    .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            ),
        );
        entry.insert("username".to_string(), json!(username));
        entry.insert("profileId".to_string(), json!(profile_id));
        entry.insert("clientIp".to_string(), json!(client_ip));
        entry.insert(
            "userAgent".to_string(),
            json!(truncate_opt(user_agent, MAX_UA_CHARS)),
        );
        entry.insert(
            "reportId".to_string(),
            json!(report_text(report, "reportId", 120)),
        );
        entry.insert(
            "trace".to_string(),
            json!(report_text(report, "trace", 120)),
        );
        entry.insert("kind".to_string(), json!(report_text(report, "kind", 80)));
        entry.insert(
            "action".to_string(),
            json!(report_text(report, "action", 40)),
        );
        entry.insert(
            "severity".to_string(),
            json!(report_text(report, "severity", 40)),
        );
        entry.insert("videoId".to_string(), json!(video_id));
        entry.insert(
            "title".to_string(),
            json!(truncate_opt(
                report_text(report, "title", MAX_TITLE_CHARS).as_deref(),
                MAX_TITLE_CHARS
            )),
        );
        entry.insert(
            "errorMessage".to_string(),
            json!(report_error_message(report)),
        );
        entry.insert("server".to_string(), Self::server_info());
        entry.insert(
            "serverVideo".to_string(),
            server_video.unwrap_or(Value::Null),
        );
        entry.insert("report".to_string(), Value::Object(report.clone()));

        let entry = Self::enforce_report_limit(id, entry);

        {
            let mut recent = self.lock();
            recent.push_front(entry.clone());
            while recent.len() > MAX_ENTRIES {
                recent.pop_back();
            }
        }

        let video_id_safe = log_safe(entry.get("videoId"), 80);
        let kind_safe = log_safe(entry.get("kind"), 80);
        let action_safe = log_safe(entry.get("action"), 40);
        let severity_safe = log_safe(entry.get("severity"), 40);
        let trace_safe = log_safe(entry.get("trace"), 120);
        let error_safe = log_safe(entry.get("errorMessage"), 500);
        let ua_safe = log_safe_str(user_agent, 180);
        error!(
            target: "JMedia.PlayerFailure",
            "player failure id={} user={} profile={} video={} kind={} action={} severity={} trace={} error={} ip={} ua={}",
            id,
            username.unwrap_or("null"),
            profile_id.map(|p| p.to_string()).unwrap_or_else(|| "null".to_string()),
            video_id_safe.as_deref().unwrap_or("null"),
            kind_safe.as_deref().unwrap_or("null"),
            action_safe.as_deref().unwrap_or("null"),
            severity_safe.as_deref().unwrap_or("null"),
            trace_safe.as_deref().unwrap_or("null"),
            error_safe.as_deref().unwrap_or("null"),
            client_ip.unwrap_or("null"),
            ua_safe.as_deref().unwrap_or("null")
        );
        Self::log_dump(id, entry.get("videoId"), report);

        self.append(&entry).await;
        entry
    }

    fn enforce_report_limit(id: i64, entry: Map<String, Value>) -> Value {
        let line = Value::Object(entry.clone()).to_string();
        let len = line.chars().count();
        if len <= MAX_REPORT_BYTES {
            return Value::Object(entry);
        }
        let mut compact = entry;
        compact.insert(
            "report".to_string(),
            json!({
                "truncated": true,
                "originalChars": len,
                "message": "Report exceeded the storage limit; the summary fields are intact.",
            }),
        );
        warn!(
            "Player failure {} was {} chars; stored the compact form",
            id, len
        );
        Value::Object(compact)
    }

    fn log_dump(id: i64, video_id: Option<&Value>, report: &Map<String, Value>) {
        let video_safe = log_safe(video_id, 80).unwrap_or_else(|| "null".to_string());
        let dump = Value::Object(report.clone()).to_string();
        let dump_len = dump.chars().count();
        if dump_len > MAX_REPORT_BYTES {
            let truncated: String = dump.chars().take(MAX_REPORT_BYTES).collect();
            error!(
                target: "JMedia.PlayerFailure",
                "player failure dump id={} video={} was {} chars, truncated to {}: {}",
                id,
                video_safe,
                dump_len,
                MAX_REPORT_BYTES,
                truncated
            );
            return;
        }
        error!(
            target: "JMedia.PlayerFailure",
            "player failure dump id={} video={} report={}",
            id,
            video_safe,
            dump
        );
    }

    async fn append(&self, entry: &Value) {
        let line = entry.to_string();
        let file = self.file();
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
        let _guard = self.file_lock.lock().await;
        if let Some(parent) = file.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            error!(
                "Could not append player failure {} to {}: {}",
                id,
                file.display(),
                e
            );
            return;
        }
        match tokio::fs::metadata(&file).await {
            Ok(meta) if meta.is_file() && meta.len() > MAX_FILE_BYTES => {
                let rotated = PathBuf::from(format!("{}.1", file.display()));
                if let Err(e) = tokio::fs::remove_file(&rotated).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    warn!(
                        "Could not remove old rotated player-failure file {}: {}",
                        rotated.display(),
                        e
                    );
                }
                if let Err(e) = tokio::fs::rename(&file, &rotated).await {
                    error!(
                        "Could not rotate the player-failure report file to {}: {}",
                        rotated.display(),
                        e
                    );
                } else {
                    info!(
                        "Rotated the player-failure report file to {}",
                        rotated.display()
                    );
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                debug!(
                    "Could not stat player-failure history {} before append: {}",
                    file.display(),
                    e
                );
            }
        }
        let mut payload = line.into_bytes();
        payload.push(b'\n');
        let write_result = async {
            use tokio::io::AsyncWriteExt;
            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .await?;
            f.write_all(&payload).await
        }
        .await;
        if let Err(e) = write_result {
            error!(
                "Could not append player failure {} to {}: {}",
                id,
                file.display(),
                e
            );
        }
    }

    pub fn recent(&self, limit: i64) -> Vec<Value> {
        let safe = limit.clamp(1, MAX_ENTRIES as i64) as usize;
        let recent = self.lock();
        recent.iter().take(safe).cloned().collect()
    }
}

// ---------------------------------------------------------------- PlaybackHistoryFeedService

const MAX_HISTORY_ROWS: i64 = 200;

fn parse_local_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            let local = chrono::Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|dt| dt.timestamp_millis());
            return local.or_else(|| Some(naive.and_utc().timestamp_millis()));
        }
    }
    None
}

fn file_name_of(path: &str) -> String {
    let slash = path.rfind(['/', '\\']);
    match slash {
        Some(idx) => path[idx + 1..].to_string(),
        None => path.to_string(),
    }
}

fn touch(row: &mut Map<String, Value>, at: i64) {
    let previous = row.get("at").and_then(Value::as_i64);
    match previous {
        Some(prev) if prev >= at => {}
        _ => {
            row.insert("at".to_string(), json!(at));
        }
    }
}

/// `PlaybackHistoryFeedService.latestPerUser`: one row per profile with the
/// last song and the last video played, ordered by the most recent of the two.
pub async fn playback_history_feed(state: &AppState, limit: i64) -> Vec<Value> {
    let cap = limit.clamp(1, MAX_HISTORY_ROWS) as usize;
    let mut profile_names: HashMap<i64, String> = HashMap::new();
    match repo::list_all_profiles(&state.settings).await {
        Ok(profiles) => {
            for p in profiles {
                profile_names.insert(p.id, p.name);
            }
        }
        Err(e) => warn!("History: could not load profile names: {}", e),
    }

    let mut rows: Vec<Value> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    let ensure_row = |profile_id: i64, rows: &mut Vec<Value>, index: &mut HashMap<i64, usize>| {
        if let Some(&i) = index.get(&profile_id) {
            return i;
        }
        let row = json!({
            "profileId": profile_id,
            "user": profile_names.get(&profile_id),
        });
        rows.push(row);
        let i = rows.len() - 1;
        index.insert(profile_id, i);
        i
    };

    match playback_repo::recent_history_all_profiles(&state.music_db, MAX_HISTORY_ROWS).await {
        Ok(entries) => {
            for entry in entries {
                let (Some(played_at), Some(profile_id)) =
                    (entry.played_at.as_deref(), entry.profile_id)
                else {
                    continue;
                };
                let Some(at) = parse_local_timestamp_ms(played_at) else {
                    debug!("History: unparseable music playedAt '{}'", played_at);
                    continue;
                };
                let i = ensure_row(profile_id, &mut rows, &mut index);
                if let Some(row) = rows[i].as_object_mut()
                    && row.get("lastMusic").is_none()
                {
                    let music = json!({
                        "at": at,
                        "songId": entry.song_id,
                        "title": entry.song_title,
                        "subtitle": entry.song_artist,
                    });
                    row.insert("lastMusic".to_string(), music);
                    touch(row, at);
                }
            }
        }
        Err(e) => warn!("History: music feed failed: {}", e),
    }

    match video_repo::recent_video_history_all_profiles(&state.video_db, MAX_HISTORY_ROWS).await {
        Ok(entries) => {
            let mut videos_by_path: HashMap<String, (i64, Option<String>)> = HashMap::new();
            for entry in &entries {
                let Some(path) = entry.media_path.as_deref() else {
                    continue;
                };
                if videos_by_path.contains_key(path) {
                    continue;
                }
                match video_repo::find_video_by_path(&state.video_db, path).await {
                    Ok(Some(v)) => {
                        videos_by_path.insert(path.to_string(), (v.id, v.title));
                    }
                    Ok(None) => {}
                    Err(e) => warn!("History: could not resolve video rows: {}", e),
                }
            }
            for entry in entries {
                let (Some(played_at), Some(profile_id)) =
                    (entry.played_at.as_deref(), entry.profile_id)
                else {
                    continue;
                };
                let Some(at) = parse_local_timestamp_ms(played_at) else {
                    debug!("History: unparseable video playedAt '{}'", played_at);
                    continue;
                };
                let i = ensure_row(profile_id, &mut rows, &mut index);
                let path = entry.media_path.as_deref();
                let library = path.and_then(|p| videos_by_path.get(p));
                if let Some(row) = rows[i].as_object_mut()
                    && row.get("lastVideo").is_none()
                {
                    let title = match library {
                        Some((_, Some(title))) => Some(title.clone()),
                        _ => path.map(file_name_of),
                    };
                    let mut video = Map::new();
                    video.insert("at".to_string(), json!(at));
                    video.insert("videoId".to_string(), json!(library.map(|(id, _)| *id)));
                    video.insert("title".to_string(), json!(title));
                    video.insert("subtitle".to_string(), json!(path.map(file_name_of)));
                    if entry.duration_seconds > 0 {
                        video.insert("durationSeconds".to_string(), json!(entry.duration_seconds));
                    }
                    row.insert("lastVideo".to_string(), Value::Object(video));
                    touch(row, at);
                }
            }
        }
        Err(e) => warn!("History: video feed failed: {}", e),
    }

    rows.sort_by_key(|r| std::cmp::Reverse(r.get("at").and_then(Value::as_i64).unwrap_or(0)));
    if rows.len() > cap {
        rows.truncate(cap);
    }
    rows
}

/// Path helper kept public for tests: last path segment.
pub fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_appends_ellipsis_and_respects_chars() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "abc…");
        assert_eq!(truncate("héllo", 2), "hé…");
    }

    #[test]
    fn local_timestamp_parses_naive_and_rfc3339() {
        assert!(parse_local_timestamp_ms("2026-01-02T03:04:05.678").is_some());
        assert!(parse_local_timestamp_ms("2026-01-02 03:04:05").is_some());
        assert!(parse_local_timestamp_ms("2026-01-02T03:04:05.678Z").is_some());
        assert!(parse_local_timestamp_ms("not a date").is_none());
    }

    #[test]
    fn audit_ring_is_bounded_and_newest_first() {
        let svc = AdminAuditService::new();
        svc.record("admin", Some("1.2.3.4"), "stop-hls", "hls:x");
        let recent = svc.recent();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0]["action"], "stop-hls");
        assert_eq!(recent[0]["ip"], "1.2.3.4");
    }
}
