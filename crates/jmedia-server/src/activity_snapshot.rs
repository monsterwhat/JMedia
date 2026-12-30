//! Read-only aggregation for the admin activity board
//! (port of `Services/ActivitySnapshotService.java`).
//!
//! Each source is read through its own short query (or from memory); nothing
//! here creates playback state: music comes from the in-memory controller map,
//! video from persisted rows only, HLS/transcodes from their live maps.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::NaiveDateTime;
use jmedia_core::VERSION;
use jmedia_db::repo;
use jmedia_db::video_repo::{self, VideoRow};
use serde_json::{Map, Value, json};
use tracing::{debug, warn};

use crate::AppState;
use crate::xtream_session;

static SERVER_START: OnceLock<Instant> = OnceLock::new();
/// Previous `/proc/stat` `(total, idle)` jiffies for CPU-load deltas.
static CPU_SAMPLE: OnceLock<Mutex<Option<(u64, u64)>>> = OnceLock::new();

/// Pin server uptime to process startup (call once from `main`). Falls back to
/// the first activity request if not called.
pub fn mark_server_started() {
    let _ = SERVER_START.get_or_init(Instant::now);
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn as_long(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_bool(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)))
}

fn value_key(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn value_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// Convert session/Xtream timestamps (RFC3339, or SQLite text without an
/// offset) to epoch milliseconds. Java `Session.createdAt/lastActivity` and
/// `XtreamSession.startedAt/lastActivity` are `Instant`s (UTC), so naive
/// values left by the import (e.g. `2026-11-15 00:19:21.288`) are UTC too.
fn epoch_ms_timestamp(raw: Option<&str>) -> Option<i64> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp_millis());
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(naive.and_utc().timestamp_millis());
        }
    }
    debug!("Activity: unparseable timestamp '{}'", raw);
    None
}

fn parse_height(resolution: Option<&str>) -> Option<i64> {
    let resolution = resolution?;
    let idx = resolution.find('x')?;
    let rest = resolution.get(idx + 1..)?;
    match rest.trim().parse::<i64>() {
        Ok(h) => Some(h),
        Err(e) => {
            debug!("Activity: could not parse resolution {}: {}", resolution, e);
            None
        }
    }
}

fn effective_kbps(video: &VideoRow) -> Option<i64> {
    if video.bitrate > 0 {
        return Some(video.bitrate);
    }
    if video.size > 0 && video.duration > 0 {
        return Some(
            (video.size as f64 * 8.0 / (video.duration as f64 / 1000.0) / 1000.0).round() as i64,
        );
    }
    None
}

fn estimated_kbps(video: &VideoRow) -> bool {
    video.bitrate <= 0
}

fn source_quality(video: &VideoRow) -> Value {
    json!({
        "height": parse_height(video.resolution.as_deref()),
        "codec": video.video_codec,
        "kbps": effective_kbps(video),
        "estimated": estimated_kbps(video),
    })
}

fn quality_from_progressive(video: Option<&VideoRow>, playback: &Value) -> Value {
    let codec = playback.get("outputCodec").filter(|v| !v.is_null());
    let direct = codec
        .and_then(Value::as_str)
        .map(|c| c.eq_ignore_ascii_case("copy"))
        .unwrap_or(false);
    let source = match video {
        Some(v) => source_quality(v),
        None => json!({}),
    };
    let output = json!({
        "height": playback.get("outputHeight").cloned().unwrap_or(Value::Null),
        "codec": codec.cloned().unwrap_or(Value::Null),
    });
    json!({
        "decision": if direct { "direct" } else { "transcode" },
        "source": source,
        "output": output,
    })
}

fn quality_from_video(video: Option<&VideoRow>) -> Value {
    match video {
        None => json!({}),
        Some(v) => json!({
            "decision": "unknown",
            "source": source_quality(v),
        }),
    }
}

fn quality_from_xtream(video: &VideoRow) -> Value {
    let height = parse_height(video.resolution.as_deref());
    let kbps = effective_kbps(video);
    let estimated = estimated_kbps(video);
    let source = json!({
        "height": height,
        "codec": video.video_codec,
        "kbps": kbps,
        "estimated": estimated,
    });
    let output = json!({
        "height": height,
        "codec": video.video_codec,
        "kbps": kbps,
        "estimated": estimated,
    });
    json!({
        "decision": "direct",
        "source": source,
        "output": output,
    })
}

fn quality_from_hls(hls: &Value) -> Value {
    let codec = hls.get("outputCodec").filter(|v| !v.is_null());
    let direct = codec
        .and_then(Value::as_str)
        .map(|c| c.eq_ignore_ascii_case("copy"))
        .unwrap_or(false);
    let mut source_kbps = hls
        .get("sourceBitrate")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut estimated = false;
    if source_kbps <= 0 {
        let size = hls.get("sourceSize").and_then(Value::as_i64).unwrap_or(0);
        let duration = hls
            .get("durationSeconds")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if size > 0 && duration > 0.0 {
            source_kbps = (size as f64 * 8.0 / duration / 1000.0).round() as i64;
            estimated = true;
        }
    }
    let source = json!({
        "height": parse_height(hls.get("sourceResolution").and_then(Value::as_str)),
        "codec": hls.get("sourceVideoCodec").cloned().unwrap_or(Value::Null),
        "kbps": if source_kbps > 0 { json!(source_kbps) } else { Value::Null },
        "estimated": estimated,
    });
    let bandwidth = hls.get("outputBandwidth").and_then(Value::as_f64);
    let output = json!({
        "height": hls.get("outputHeight").cloned().unwrap_or(Value::Null),
        "codec": codec.cloned().unwrap_or(Value::Null),
        "kbps": bandwidth.map(|b| (b / 1000.0).round() as i64),
    });
    json!({
        "decision": if direct { "direct" } else { "transcode" },
        "source": source,
        "output": output,
    })
}

fn episode_label(hls: &Value) -> Option<String> {
    if let (Some(season), Some(episode)) = (
        hls.get("seasonNumber").and_then(Value::as_i64),
        hls.get("episodeNumber").and_then(Value::as_i64),
    ) {
        return Some(format!("S{season:02}E{episode:02}"));
    }
    value_string(hls.get("seriesTitle"))
}

fn put_transcode_progress(row: &mut Map<String, Value>, source: &Value) {
    if let Some(v) = source.get("speed").filter(|v| !v.is_null()) {
        row.insert("transcodeSpeed".to_string(), v.clone());
    }
    if let Some(v) = source.get("fps").filter(|v| !v.is_null()) {
        row.insert("transcodeFps".to_string(), v.clone());
    }
    if let Some(v) = source.get("bitrate").filter(|v| !v.is_null()) {
        row.insert("encodingBitrate".to_string(), v.clone());
    }
}

fn later_ms(first: Option<&Value>, second: Option<&Value>) -> Value {
    let a = as_long(first);
    let b = as_long(second);
    match (a, b) {
        (None, None) => Value::Null,
        (None, Some(b)) => json!(b),
        (Some(a), None) => json!(a),
        (Some(a), Some(b)) => json!(a.max(b)),
    }
}

/// Best live transcode per video: alive, highest quality. (The Rust progressive
/// path is stateless; kept for shape parity with the Java board aggregator.)
fn index_transcodes(active: &[Value]) -> HashMap<i64, Value> {
    let mut by_video: HashMap<i64, Value> = HashMap::new();
    for t in active {
        let Some(video_id) = as_long(t.get("videoId")) else {
            continue;
        };
        if !as_bool(t.get("alive")) {
            continue;
        }
        let height = t.get("qualityHeight").and_then(Value::as_i64).unwrap_or(0);
        let replace = match by_video.get(&video_id) {
            None => true,
            Some(current) => {
                let current_height = current
                    .get("qualityHeight")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                height > current_height
            }
        };
        if replace {
            by_video.insert(video_id, t.clone());
        }
    }
    by_video
}

fn first_kbps(quality: &Value) -> Option<i64> {
    if let Some(output) = quality.get("output").and_then(Value::as_object)
        && let Some(kbps) = output.get("kbps").and_then(Value::as_i64)
    {
        return Some(kbps);
    }
    if let Some(kbps) = quality.get("kbps").and_then(Value::as_i64) {
        return Some(kbps);
    }
    if let Some(source) = quality.get("source").and_then(Value::as_object)
        && let Some(kbps) = source.get("kbps").and_then(Value::as_i64)
    {
        return Some(kbps);
    }
    None
}

fn streaming_kbps(sessions: &[Value]) -> i64 {
    let mut total = 0i64;
    for session in sessions {
        let active = as_bool(session.get("playing"))
            || as_bool(session.get("transportActive"))
            || session.get("encoders").and_then(Value::as_i64).unwrap_or(0) > 0;
        if !active {
            continue;
        }
        if let Some(quality) = session.get("quality")
            && let Some(kbps) = first_kbps(quality)
        {
            total += kbps;
        }
    }
    total
}

async fn load_profile_names(state: &AppState) -> HashMap<i64, String> {
    let mut names = HashMap::new();
    match repo::list_all_profiles(&state.settings).await {
        Ok(profiles) => {
            for p in profiles {
                names.insert(p.id, p.name);
            }
        }
        Err(e) => warn!("Activity: could not load profile names: {}", e),
    }
    names
}

async fn load_video(state: &AppState, video_id: i64) -> Option<VideoRow> {
    match video_repo::find_video(&state.video_db, video_id).await {
        Ok(v) => v,
        Err(e) => {
            debug!("Activity: could not load video {}: {}", video_id, e);
            None
        }
    }
}

async fn music_quality(state: &AppState, song_id: Option<i64>) -> Value {
    let Some(song_id) = song_id else {
        return json!({});
    };
    let song = match jmedia_db::music_repo::find_song(&state.music_db, song_id).await {
        Ok(Some(song)) => song,
        Ok(None) => return json!({}),
        Err(e) => {
            debug!("Activity: could not load song {}: {}", song_id, e);
            return json!({});
        }
    };
    let mut quality = Map::new();
    quality.insert(
        "format".to_string(),
        json!(if song.is_flac() { "FLAC" } else { "lossy" }),
    );
    if let Some(size) = song.size
        && song.duration_seconds > 0
    {
        let kbps = (size as f64 * 8.0 / song.duration_seconds as f64 / 1000.0).round() as i64;
        quality.insert("kbps".to_string(), json!(kbps));
    }
    quality.insert("measured".to_string(), json!(false));
    Value::Object(quality)
}

async fn append_music(
    state: &AppState,
    sessions: &mut Vec<Value>,
    profile_names: &HashMap<i64, String>,
) {
    let states = match state.music.snapshot_states().await {
        Ok(v) => v,
        Err(e) => {
            warn!("Activity: music snapshot failed: {}", e);
            return;
        }
    };
    for st in states {
        let profile_id = as_long(st.get("profileId"));
        let clients = profile_id
            .map(|pid| state.ws_sessions.music_session_count(Some(pid)))
            .unwrap_or(0);
        let playing = as_bool(st.get("playing"));
        let song_id = as_long(st.get("currentSongId"));
        let quality = music_quality(state, song_id).await;
        let profile_key = profile_id
            .map(|p| p.to_string())
            .unwrap_or_else(|| "null".to_string());
        sessions.push(json!({
            "key": format!("music:{profile_key}"),
            "kind": "music",
            "transport": "music",
            "profileId": profile_id,
            "profileName": profile_id.and_then(|pid| profile_names.get(&pid)),
            "title": st.get("songName"),
            "subtitle": st.get("artistName"),
            "positionSeconds": st.get("currentTime"),
            "durationSeconds": st.get("duration"),
            "playing": playing,
            "clients": clients,
            "stale": playing && clients == 0,
            "lastActivity": st.get("lastUpdateTime"),
            "shuffleMode": st.get("shuffleMode"),
            "repeatMode": st.get("repeatMode"),
            "djModeActive": st.get("djModeActive"),
            "cueSize": st.get("cueSize"),
            "cueIndex": st.get("cueIndex"),
            "quality": quality,
            "songId": song_id,
        }));
    }
}

#[allow(clippy::too_many_arguments)]
async fn append_video(
    state: &AppState,
    sessions: &mut Vec<Value>,
    profile_names: &HashMap<i64, String>,
    hls_by_profile: &HashMap<i64, Vec<Value>>,
    consumed_hls: &mut HashSet<String>,
    progressive_by_key: &HashMap<String, Value>,
    consumed_progressive: &mut HashSet<String>,
    transcodes_by_video: &HashMap<i64, Value>,
) {
    let states = match video_repo::list_profile_session_states(&state.video_db).await {
        Ok(v) => v,
        Err(e) => {
            warn!("Activity: video state snapshot failed: {}", e);
            return;
        }
    };
    for st in states {
        let (Some(profile_id), Some(video_id)) = (st.profile_id, st.current_video_id) else {
            continue;
        };
        let clients = state.ws_sessions.video_session_count(Some(profile_id));
        let playing = st.playing;
        let mut row = Map::new();
        row.insert("key".to_string(), json!(format!("video:{profile_id}")));
        row.insert("kind".to_string(), json!("video"));
        row.insert("videoId".to_string(), json!(video_id));
        row.insert("profileId".to_string(), json!(profile_id));
        row.insert(
            "profileName".to_string(),
            json!(profile_names.get(&profile_id)),
        );
        row.insert("positionSeconds".to_string(), json!(st.current_time));
        row.insert("playing".to_string(), json!(playing));
        row.insert("clients".to_string(), json!(clients));
        row.insert("stale".to_string(), json!(playing && clients == 0));
        row.insert("lastActivity".to_string(), json!(st.last_update_time));

        let hls_row = hls_by_profile.get(&profile_id).and_then(|candidates| {
            candidates
                .iter()
                .find(|c| as_long(c.get("videoId")) == Some(video_id))
                .cloned()
        });
        if let Some(hls_row) = hls_row {
            if let Some(sid) = hls_row.get("sessionId") {
                consumed_hls.insert(value_key(sid));
            }
            row.insert("transport".to_string(), json!("hls"));
            row.insert(
                "title".to_string(),
                hls_row.get("title").cloned().unwrap_or(Value::Null),
            );
            row.insert("subtitle".to_string(), json!(episode_label(&hls_row)));
            row.insert(
                "durationSeconds".to_string(),
                hls_row
                    .get("durationSeconds")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            row.insert("quality".to_string(), quality_from_hls(&hls_row));
            row.insert(
                "sessionId".to_string(),
                hls_row.get("sessionId").cloned().unwrap_or(Value::Null),
            );
            row.insert(
                "startedAt".to_string(),
                hls_row.get("createdAt").cloned().unwrap_or(Value::Null),
            );
            row.insert(
                "hlsState".to_string(),
                hls_row.get("state").cloned().unwrap_or(Value::Null),
            );
            row.insert(
                "encoders".to_string(),
                hls_row.get("encoders").cloned().unwrap_or(Value::Null),
            );
            row.insert(
                "xtreamSessionId".to_string(),
                hls_row
                    .get("xtreamSessionId")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            put_transcode_progress(&mut row, &hls_row);
        } else {
            row.insert("transport".to_string(), json!("progressive"));
            let video = load_video(state, video_id).await;
            row.insert(
                "title".to_string(),
                json!(video.as_ref().and_then(|v| v.title.clone())),
            );
            row.insert(
                "subtitle".to_string(),
                json!(video.as_ref().and_then(|v| v.series_title.clone())),
            );
            let duration = video
                .as_ref()
                .map(|v| v.duration as f64 / 1000.0)
                .unwrap_or(0.0);
            row.insert("durationSeconds".to_string(), json!(duration));
            let playback_key = format!("{profile_id}|{video_id}");
            if let Some(playback) = progressive_by_key.get(&playback_key) {
                consumed_progressive.insert(playback_key);
                row.insert(
                    "quality".to_string(),
                    quality_from_progressive(video.as_ref(), playback),
                );
                row.insert(
                    "ip".to_string(),
                    playback.get("ip").cloned().unwrap_or(Value::Null),
                );
                row.insert(
                    "userAgent".to_string(),
                    playback.get("userAgent").cloned().unwrap_or(Value::Null),
                );
                row.insert(
                    "transportBytes".to_string(),
                    playback.get("bytes").cloned().unwrap_or(Value::Null),
                );
                row.insert(
                    "transportRequests".to_string(),
                    playback.get("requests").cloned().unwrap_or(Value::Null),
                );
                row.insert(
                    "startedAt".to_string(),
                    playback.get("startedAt").cloned().unwrap_or(Value::Null),
                );
                row.insert(
                    "lastByteAt".to_string(),
                    playback.get("lastActivity").cloned().unwrap_or(Value::Null),
                );
                let active = as_bool(playback.get("active"));
                row.insert("transportActive".to_string(), json!(active));
                if active {
                    row.insert("stale".to_string(), json!(false));
                }
                let last_activity = later_ms(row.get("lastActivity"), playback.get("lastActivity"));
                row.insert("lastActivity".to_string(), last_activity);
            } else {
                row.insert("quality".to_string(), quality_from_video(video.as_ref()));
            }
            if let Some(transcode) = transcodes_by_video.get(&video_id) {
                put_transcode_progress(&mut row, transcode);
            }
        }
        sessions.push(Value::Object(row));
    }
}

fn append_hls_without_state(
    state: &AppState,
    sessions: &mut Vec<Value>,
    profile_names: &HashMap<i64, String>,
    hls: &[Value],
    consumed_hls: &HashSet<String>,
) {
    for hls_row in hls {
        let session_id = hls_row
            .get("sessionId")
            .map(value_key)
            .unwrap_or_else(|| "null".to_string());
        if consumed_hls.contains(&session_id) {
            continue;
        }
        let Some(profile_id) = as_long(hls_row.get("profileId")) else {
            continue; // Xtream HLS is merged into its Xtream row
        };
        let encoders = hls_row.get("encoders").and_then(Value::as_i64).unwrap_or(0);
        let playing = encoders > 0;
        let clients = state.ws_sessions.video_session_count(Some(profile_id));
        let mut row = Map::new();
        row.insert("key".to_string(), json!(format!("hls:{session_id}")));
        row.insert("kind".to_string(), json!("video"));
        row.insert(
            "videoId".to_string(),
            hls_row.get("videoId").cloned().unwrap_or(Value::Null),
        );
        row.insert("transport".to_string(), json!("hls"));
        row.insert("profileId".to_string(), json!(profile_id));
        row.insert(
            "profileName".to_string(),
            json!(profile_names.get(&profile_id)),
        );
        row.insert(
            "title".to_string(),
            hls_row.get("title").cloned().unwrap_or(Value::Null),
        );
        row.insert("subtitle".to_string(), json!(episode_label(hls_row)));
        row.insert(
            "positionSeconds".to_string(),
            hls_row.get("startSeconds").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "durationSeconds".to_string(),
            hls_row
                .get("durationSeconds")
                .cloned()
                .unwrap_or(Value::Null),
        );
        row.insert("playing".to_string(), json!(playing));
        row.insert("clients".to_string(), json!(clients));
        row.insert("stale".to_string(), json!(playing && clients == 0));
        row.insert("quality".to_string(), quality_from_hls(hls_row));
        row.insert("sessionId".to_string(), json!(session_id));
        row.insert(
            "startedAt".to_string(),
            hls_row.get("createdAt").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "lastActivity".to_string(),
            hls_row.get("lastAccessed").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "hlsState".to_string(),
            hls_row.get("state").cloned().unwrap_or(Value::Null),
        );
        row.insert("encoders".to_string(), json!(encoders));
        row.insert(
            "xtreamSessionId".to_string(),
            hls_row
                .get("xtreamSessionId")
                .cloned()
                .unwrap_or(Value::Null),
        );
        put_transcode_progress(&mut row, hls_row);
        sessions.push(Value::Object(row));
    }
}

async fn append_progressive_without_state(
    state: &AppState,
    sessions: &mut Vec<Value>,
    profile_names: &HashMap<i64, String>,
    progressive: &[Value],
    consumed_progressive: &HashSet<String>,
) {
    for playback in progressive {
        let Some(playback_key) = playback
            .get("playbackKey")
            .filter(|v| !v.is_null())
            .map(value_key)
        else {
            continue;
        };
        if consumed_progressive.contains(&playback_key) {
            continue;
        }
        let profile_id = as_long(playback.get("profileId"));
        let video_id = as_long(playback.get("videoId"));
        let video = match video_id {
            Some(vid) => load_video(state, vid).await,
            None => None,
        };
        let active = as_bool(playback.get("active"));
        let clients = profile_id
            .map(|pid| state.ws_sessions.video_session_count(Some(pid)))
            .unwrap_or(0);
        let mut row = Map::new();
        row.insert(
            "key".to_string(),
            json!(format!("progressive:{playback_key}")),
        );
        row.insert("kind".to_string(), json!("video"));
        row.insert("videoId".to_string(), json!(video_id));
        row.insert("transport".to_string(), json!("progressive"));
        row.insert("profileId".to_string(), json!(profile_id));
        row.insert(
            "profileName".to_string(),
            json!(profile_id.and_then(|pid| profile_names.get(&pid))),
        );
        row.insert(
            "title".to_string(),
            json!(video.as_ref().and_then(|v| v.title.clone())),
        );
        row.insert(
            "subtitle".to_string(),
            json!(video.as_ref().and_then(|v| v.series_title.clone())),
        );
        let duration = video
            .as_ref()
            .map(|v| v.duration as f64 / 1000.0)
            .unwrap_or(0.0);
        row.insert("durationSeconds".to_string(), json!(duration));
        row.insert("playing".to_string(), json!(active));
        row.insert("transportActive".to_string(), json!(active));
        row.insert("clients".to_string(), json!(clients));
        row.insert("stale".to_string(), json!(active && clients == 0));
        row.insert(
            "ip".to_string(),
            playback.get("ip").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "userAgent".to_string(),
            playback.get("userAgent").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "transportBytes".to_string(),
            playback.get("bytes").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "transportRequests".to_string(),
            playback.get("requests").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "startedAt".to_string(),
            playback.get("startedAt").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "lastActivity".to_string(),
            playback.get("lastActivity").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "quality".to_string(),
            quality_from_progressive(video.as_ref(), playback),
        );
        sessions.push(Value::Object(row));
    }
}

async fn append_xtream(
    state: &AppState,
    sessions: &mut Vec<Value>,
    hls_by_xtream: &HashMap<String, Value>,
) {
    let recent = xtream_session::list_recent(&state.video_db, 200).await;
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let now = now_ms();
    for xs in recent {
        if !xs.active {
            continue;
        }
        let (Some(username), Some(xtype)) = (xs.username.as_deref(), xs.session_type.as_deref())
        else {
            continue;
        };
        let stream_key = xs
            .stream_id
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string());
        let key = format!("{username}|{xtype}|{stream_key}");
        let row_index = match index.get(&key) {
            Some(&i) => i,
            None => {
                let mut row = Map::new();
                row.insert("key".to_string(), json!(format!("xtream:{key}")));
                row.insert("kind".to_string(), json!("xtream"));
                row.insert("transport".to_string(), json!("xtream"));
                row.insert("username".to_string(), json!(username));
                row.insert("xtreamType".to_string(), json!(xtype));
                row.insert("streamId".to_string(), json!(xs.stream_id));
                row.insert("xtreamSessionId".to_string(), json!(xs.session_id));
                if xtype == "movie" || xtype == "series" {
                    row.insert("videoId".to_string(), json!(xs.stream_id));
                }
                let title = match xs.title.as_deref() {
                    Some(t) if !t.trim().is_empty() => t.to_string(),
                    _ => format!("#{stream_key}"),
                };
                row.insert("title".to_string(), json!(title));
                row.insert("ip".to_string(), json!(xs.ip_address));
                row.insert("userAgent".to_string(), json!(xs.user_agent));
                row.insert(
                    "startedAt".to_string(),
                    json!(epoch_ms_timestamp(xs.started_at.as_deref())),
                );
                row.insert("requests".to_string(), json!(0));
                row.insert("positionSeconds".to_string(), Value::Null);
                row.insert("durationSeconds".to_string(), Value::Null);
                row.insert("playing".to_string(), json!(true));
                row.insert("clients".to_string(), json!(0));
                row.insert("stale".to_string(), json!(false));
                row.insert("quality".to_string(), json!({}));
                rows.push(row);
                let i = rows.len() - 1;
                index.insert(key.clone(), i);
                i
            }
        };
        let row = &mut rows[row_index];
        let requests = row.get("requests").and_then(Value::as_i64).unwrap_or(0) + 1;
        row.insert("requests".to_string(), json!(requests));
        if let Some(last) = epoch_ms_timestamp(xs.last_activity.as_deref()) {
            let previous = row.get("lastActivity").and_then(Value::as_i64);
            if previous.map(|p| last > p).unwrap_or(true) {
                row.insert("lastActivity".to_string(), json!(last));
            }
        }
        let hls_row = xs
            .session_id
            .as_deref()
            .and_then(|sid| hls_by_xtream.get(sid));
        if let Some(hls_row) = hls_row {
            row.insert(
                "sessionId".to_string(),
                hls_row.get("sessionId").cloned().unwrap_or(Value::Null),
            );
            row.insert("quality".to_string(), quality_from_hls(hls_row));
            row.insert(
                "encoders".to_string(),
                hls_row.get("encoders").cloned().unwrap_or(Value::Null),
            );
            if let Some(title) = hls_row.get("title").filter(|v| !v.is_null()) {
                row.insert("title".to_string(), title.clone());
            }
        }
    }
    for mut row in rows {
        let last = row.get("lastActivity").and_then(Value::as_i64);
        let threshold = if row.get("xtreamType").and_then(Value::as_str) == Some("live") {
            180_000
        } else {
            600_000
        };
        let stale = match last {
            None => true,
            Some(last) => now - last > threshold,
        };
        row.insert("stale".to_string(), json!(stale));
        let xtype = row
            .get("xtreamType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let stream_id = as_long(row.get("streamId"));
        if (xtype == "movie" || xtype == "series")
            && let Some(stream_id) = stream_id
            && let Some(video) = load_video(state, stream_id).await
        {
            row.insert(
                "durationSeconds".to_string(),
                json!(video.duration as f64 / 1000.0),
            );
            let quality_empty = row
                .get("quality")
                .and_then(Value::as_object)
                .map(|q| q.is_empty())
                .unwrap_or(true);
            if quality_empty {
                row.insert("quality".to_string(), quality_from_xtream(&video));
            }
        }
        sessions.push(Value::Object(row));
    }
}

async fn load_user_names(state: &AppState, rows: &[Value]) -> HashMap<i64, String> {
    let mut ids: Vec<i64> = Vec::new();
    for row in rows {
        if let Some(uid) = as_long(row.get("userId"))
            && !ids.contains(&uid)
        {
            ids.push(uid);
        }
    }
    let mut names = HashMap::new();
    for uid in ids {
        match repo::find_user_by_id(&state.settings, uid).await {
            Ok(Some(user)) => {
                names.insert(uid, user.username);
            }
            Ok(None) => {}
            Err(e) => debug!("Activity: could not load user {}: {}", uid, e),
        }
    }
    names
}

fn append_live_playback(
    sessions: &mut Vec<Value>,
    rows: &[Value],
    user_names: &HashMap<i64, String>,
) {
    for playback in rows {
        let kind = playback
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let user_id = as_long(playback.get("userId"));
        let active = as_bool(playback.get("active"));
        let playback_key = playback
            .get("key")
            .map(value_key)
            .unwrap_or_else(|| "null".to_string());
        let mut row = Map::new();
        row.insert("key".to_string(), json!(format!("live:{playback_key}")));
        row.insert(
            "kind".to_string(),
            json!(if kind == "live" { "live" } else { "external" }),
        );
        row.insert("transport".to_string(), json!(kind));
        row.insert("userId".to_string(), json!(user_id));
        row.insert(
            "username".to_string(),
            json!(user_id.and_then(|id| user_names.get(&id))),
        );
        row.insert(
            "title".to_string(),
            playback.get("title").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "ip".to_string(),
            playback.get("ip").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "userAgent".to_string(),
            playback.get("userAgent").cloned().unwrap_or(Value::Null),
        );
        row.insert("positionSeconds".to_string(), Value::Null);
        row.insert("durationSeconds".to_string(), Value::Null);
        row.insert("playing".to_string(), json!(active));
        row.insert("transportActive".to_string(), json!(active));
        row.insert("stale".to_string(), json!(!active));
        row.insert(
            "startedAt".to_string(),
            playback.get("startedAt").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "lastActivity".to_string(),
            playback.get("lastActivity").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "transportBytes".to_string(),
            playback.get("bytes").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "transportRequests".to_string(),
            playback.get("requests").cloned().unwrap_or(Value::Null),
        );
        row.insert("quality".to_string(), json!({}));
        sessions.push(Value::Object(row));
    }
}

async fn load_clients(state: &AppState, profile_names: &HashMap<i64, String>) -> Vec<Value> {
    let mut clients = Vec::new();
    match repo::list_active_sessions(&state.settings).await {
        Ok(sessions) => {
            for session in sessions {
                clients.push(json!({
                    "key": format!("login:{}", session.session_id),
                    "kind": "login",
                    "sessionId": session.session_id,
                    "username": session.username,
                    "ip": session.ip_address,
                    "device": session.user_agent,
                    "createdAt": epoch_ms_timestamp(session.created_at.as_deref()),
                    "lastActivity": epoch_ms_timestamp(session.last_activity.as_deref()),
                }));
            }
        }
        Err(e) => warn!("Activity: login snapshot failed: {}", e),
    }
    for ws in state.ws_sessions.snapshot() {
        clients.push(json!({
            "key": format!("ws:{}:{}", ws.endpoint, ws.session_id),
            "kind": format!("ws-{}", ws.endpoint),
            "username": ws.profile_id.and_then(|pid| profile_names.get(&pid)),
            "profileId": ws.profile_id,
            "ip": ws.ip,
            "device": ws.user_agent,
            "createdAt": ws.connected_at,
            "lastActivity": ws.last_seen,
        }));
    }
    clients
}

#[cfg(windows)]
mod win_system_metrics {
    use super::CPU_SAMPLE;
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetSystemTimes};

    /// `[MemTotalKb, MemAvailableKb]` from `GlobalMemoryStatusEx`.
    pub(super) fn meminfo_kb() -> Option<(i64, i64)> {
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        if ok == 0 || status.ullTotalPhys == 0 {
            return None;
        }
        Some((
            (status.ullTotalPhys / 1024) as i64,
            (status.ullAvailPhys / 1024) as i64,
        ))
    }

    /// Resident set size of this process in MB (`WorkingSetSize`).
    pub(super) fn process_rss_mb() -> Option<i64> {
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let process = unsafe { GetCurrentProcess() };
        let ok = unsafe { GetProcessMemoryInfo(process, &mut counters, counters.cb) };
        if ok == 0 {
            return None;
        }
        Some((counters.WorkingSetSize / (1024 * 1024)) as i64)
    }

    fn filetime_to_u64(value: &FILETIME) -> u64 {
        ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
    }

    /// System CPU load percentage from `GetSystemTimes` deltas (first call uses
    /// the since-boot average). Kernel time includes idle time, matching the
    /// Linux `busy = total - idle` calculation.
    pub(super) fn cpu_load_pct() -> Option<f64> {
        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = idle;
        let mut user = idle;
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        let idle_ticks = filetime_to_u64(&idle);
        let total_ticks = filetime_to_u64(&kernel).saturating_add(filetime_to_u64(&user));
        let sample_lock = CPU_SAMPLE.get_or_init(|| Mutex::new(None));
        let previous = {
            let mut guard = sample_lock.lock().unwrap_or_else(|e| e.into_inner());
            let prev = *guard;
            *guard = Some((total_ticks, idle_ticks));
            prev
        };
        let (total_delta, idle_delta) = match previous {
            Some((prev_total, prev_idle))
                if total_ticks >= prev_total && idle_ticks >= prev_idle =>
            {
                (total_ticks - prev_total, idle_ticks - prev_idle)
            }
            _ => (total_ticks, idle_ticks),
        };
        if total_delta == 0 {
            return Some(0.0);
        }
        let busy = total_delta.saturating_sub(idle_delta.min(total_delta));
        let pct = busy as f64 * 100.0 / total_delta as f64;
        Some((pct * 10.0).round() / 10.0)
    }
}

/// `[MemTotalKb, MemAvailableKb]` from `/proc/meminfo`, or `None` off Linux
/// (matches `SystemInfoService.readMemInfoKb`). On Windows this reads
/// `GlobalMemoryStatusEx` instead.
#[cfg(not(windows))]
async fn read_meminfo_kb() -> Option<(i64, i64)> {
    let content = tokio::fs::read_to_string("/proc/meminfo").await.ok()?;
    let mut total: Option<i64> = None;
    let mut available: Option<i64> = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<i64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<i64>().ok());
        }
        if let (Some(t), Some(a)) = (total, available)
            && t > 0
            && a >= 0
        {
            return Some((t, a));
        }
    }
    None
}

#[cfg(windows)]
async fn read_meminfo_kb() -> Option<(i64, i64)> {
    win_system_metrics::meminfo_kb()
}

/// Resident set size of this process in MB from `/proc/self/status` (Linux) or
/// `GetProcessMemoryInfo` (Windows).
#[cfg(not(windows))]
async fn read_process_rss_mb() -> Option<i64> {
    let content = tokio::fs::read_to_string("/proc/self/status").await.ok()?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb = rest.split_whitespace().next()?.parse::<i64>().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

#[cfg(windows)]
async fn read_process_rss_mb() -> Option<i64> {
    win_system_metrics::process_rss_mb()
}

/// System CPU load percentage from `/proc/stat` deltas (first call uses the
/// since-boot average). Rounded to one decimal like Java's `getCpuLoad()`.
#[cfg(not(windows))]
async fn read_cpu_load_pct() -> Option<f64> {
    let content = tokio::fs::read_to_string("/proc/stat").await.ok()?;
    let first = content.lines().next()?;
    let mut parts = first.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let mut vals: Vec<u64> = Vec::with_capacity(8);
    for _ in 0..8 {
        match parts.next() {
            Some(v) => vals.push(v.parse::<u64>().ok()?),
            None => break,
        }
    }
    if vals.len() < 4 {
        return None;
    }
    let total = vals.iter().copied().fold(0u64, u64::saturating_add);
    let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
    let sample_lock = CPU_SAMPLE.get_or_init(|| Mutex::new(None));
    let previous = {
        let mut guard = sample_lock.lock().unwrap_or_else(|e| e.into_inner());
        let prev = *guard;
        *guard = Some((total, idle));
        prev
    };
    let (total_delta, idle_delta) = match previous {
        Some((prev_total, prev_idle)) if total >= prev_total && idle >= prev_idle => {
            (total - prev_total, idle - prev_idle)
        }
        _ => (total, idle),
    };
    if total_delta == 0 {
        return Some(0.0);
    }
    let busy = total_delta.saturating_sub(idle_delta.min(total_delta));
    let pct = busy as f64 * 100.0 / total_delta as f64;
    Some((pct * 10.0).round() / 10.0)
}

#[cfg(windows)]
async fn read_cpu_load_pct() -> Option<f64> {
    win_system_metrics::cpu_load_pct()
}

async fn system_snapshot(state: &AppState) -> Value {
    let started = *SERVER_START.get_or_init(Instant::now);
    let mut db_bytes = Map::new();
    for name in ["jmedia-settings", "jmedia-music", "jmedia-video"] {
        let file = state.config.home_dir.join(format!("{name}.db"));
        match tokio::fs::metadata(&file).await {
            Ok(meta) if meta.is_file() => {
                db_bytes.insert(name.to_string(), json!(meta.len()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => debug!("Activity: could not stat {}: {}", file.display(), e),
        }
    }
    let processors = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let rss_mb = read_process_rss_mb().await;
    let mem = read_meminfo_kb().await;
    let cpu_load = read_cpu_load_pct().await;
    let ram_total_mb = mem.map(|(total_kb, _)| total_kb / 1024);

    let mut system = Map::new();
    system.insert("version".to_string(), json!(VERSION));
    // Rust has no JVM heap. Keep the Java snapshot keys populated so the
    // activity board renders meaningful numbers: app memory is the process RSS
    // and the upper bound is the host's total RAM (the JVM's max heap behaves
    // similarly as an upper bound derived from host memory).
    system.insert("heapUsedMb".to_string(), json!(rss_mb.unwrap_or(0)));
    system.insert("heapMaxMb".to_string(), json!(ram_total_mb.unwrap_or(0)));
    system.insert(
        "uptimeMs".to_string(),
        json!(started.elapsed().as_millis() as i64),
    );
    system.insert("availableProcessors".to_string(), json!(processors));
    if let Some((total_kb, available_kb)) = mem {
        let total_mb = total_kb / 1024;
        let used_mb = (total_kb - available_kb) / 1024;
        system.insert("ramTotalMb".to_string(), json!(total_mb));
        system.insert("ramAvailableMb".to_string(), json!(available_kb / 1024));
        system.insert("ramUsedMb".to_string(), json!(used_mb));
        system.insert(
            "ramUsedPct".to_string(),
            if total_mb > 0 {
                json!((used_mb as f64 * 100.0 / total_mb as f64).round() as i64)
            } else {
                Value::Null
            },
        );
    }
    system.insert(
        "processRssMb".to_string(),
        match rss_mb {
            Some(v) => json!(v),
            None => Value::Null,
        },
    );
    if let Some(cpu) = cpu_load {
        system.insert("cpuLoadPct".to_string(), json!(cpu));
    }
    system.insert("dbBytes".to_string(), Value::Object(db_bytes));
    Value::Object(system)
}

/// TranscodingService stats shape (`GET /api/admin/stats/transcoding` and the
/// activity board's `transcoding.stats`).
pub fn transcoding_stats_value(
    transcoding: &crate::transcoding_service::TranscodingService,
) -> Value {
    transcoding.stats()
}

/// Full activity snapshot root.
pub async fn snapshot(state: &AppState) -> Value {
    let now = now_ms();
    let profile_names = load_profile_names(state).await;

    let hls = state.hls.snapshot_sessions().await;
    let mut hls_by_profile: HashMap<i64, Vec<Value>> = HashMap::new();
    let mut hls_by_xtream: HashMap<String, Value> = HashMap::new();
    for h in &hls {
        if let Some(profile_id) = as_long(h.get("profileId")) {
            hls_by_profile
                .entry(profile_id)
                .or_default()
                .push(h.clone());
        }
        if let Some(xtream_id) = h.get("xtreamSessionId").filter(|v| !v.is_null()) {
            hls_by_xtream.insert(value_key(xtream_id), h.clone());
        }
    }

    let mut sessions: Vec<Value> = Vec::new();
    let mut consumed_hls: HashSet<String> = HashSet::new();

    let progressive = state.progressive_playback.snapshot();
    let mut progressive_by_key: HashMap<String, Value> = HashMap::new();
    for playback in &progressive {
        if let Some(key) = playback.get("playbackKey").filter(|v| !v.is_null()) {
            progressive_by_key.insert(value_key(key), playback.clone());
        }
    }
    let mut consumed_progressive: HashSet<String> = HashSet::new();

    let active_transcodes: Vec<Value> = state.transcoding.snapshot_active();
    let transcodes_by_video = index_transcodes(&active_transcodes);

    append_music(state, &mut sessions, &profile_names).await;
    append_video(
        state,
        &mut sessions,
        &profile_names,
        &hls_by_profile,
        &mut consumed_hls,
        &progressive_by_key,
        &mut consumed_progressive,
        &transcodes_by_video,
    )
    .await;
    append_hls_without_state(state, &mut sessions, &profile_names, &hls, &consumed_hls);
    append_progressive_without_state(
        state,
        &mut sessions,
        &profile_names,
        &progressive,
        &consumed_progressive,
    )
    .await;
    append_xtream(state, &mut sessions, &hls_by_xtream).await;

    let live_playbacks = state.live_playback.snapshot();
    let user_names = load_user_names(state, &live_playbacks).await;
    append_live_playback(&mut sessions, &live_playbacks, &user_names);

    let clients = load_clients(state, &profile_names).await;

    let playing = sessions
        .iter()
        .filter(|s| as_bool(s.get("playing")))
        .count();
    let summary = json!({
        "playing": playing,
        "sessions": sessions.len(),
        "clients": clients.len(),
        "transcodes": state.transcoding.get_active_transcode_count(),
        "streamingKbps": streaming_kbps(&sessions),
    });

    let system =
        match tokio::time::timeout(std::time::Duration::from_secs(5), system_snapshot(state)).await
        {
            Ok(v) => v,
            Err(_) => {
                warn!("Activity: system snapshot failed: timed out");
                json!({})
            }
        };

    let transcoding = json!({
        "stats": transcoding_stats_value(&state.transcoding),
        "active": active_transcodes,
    });

    let mut root = Map::new();
    root.insert("generatedAt".to_string(), json!(now));
    root.insert("serverBootId".to_string(), json!(state.music.boot_id()));
    root.insert("sessions".to_string(), json!(sessions));
    root.insert("clients".to_string(), json!(clients));
    root.insert("summary".to_string(), summary);
    root.insert("system".to_string(), system);
    root.insert("transcoding".to_string(), transcoding);
    root.insert("audit".to_string(), json!(state.audit.recent()));
    root.insert("network".to_string(), crate::network_stats::snapshot());
    Value::Object(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_ms_timestamp_parses_rfc3339_and_naive_utc() {
        assert_eq!(epoch_ms_timestamp(Some("1970-01-01T00:00:01Z")), Some(1000));
        assert_eq!(
            epoch_ms_timestamp(Some("2026-11-15T00:19:21.288")),
            Some(1_794_701_961_288)
        );
        assert_eq!(
            epoch_ms_timestamp(Some("2026-11-15 00:19:21.288")),
            Some(1_794_701_961_288)
        );
        assert_eq!(epoch_ms_timestamp(Some("  ")), None);
        assert_eq!(epoch_ms_timestamp(None), None);
    }

    #[test]
    fn parse_height_reads_suffix_after_x() {
        assert_eq!(parse_height(Some("1920x1080")), Some(1080));
        assert_eq!(parse_height(Some("640x360")), Some(360));
        assert_eq!(parse_height(Some("1080")), None);
        assert_eq!(parse_height(Some("x")), None);
        assert_eq!(parse_height(None), None);
    }

    #[test]
    fn hls_quality_estimates_from_size_and_duration() {
        let hls = json!({
            "outputCodec": "h264",
            "outputHeight": 720,
            "outputBandwidth": 2500000,
            "sourceResolution": "1920x1080",
            "sourceVideoCodec": "hevc",
            "sourceBitrate": 0,
            "sourceSize": 10_000_000,
            "durationSeconds": 10.0,
        });
        let q = quality_from_hls(&hls);
        assert_eq!(q["decision"], "transcode");
        assert_eq!(q["source"]["height"], 1080);
        assert_eq!(q["source"]["kbps"], 8000);
        assert_eq!(q["source"]["estimated"], true);
        assert_eq!(q["output"]["height"], 720);
        assert_eq!(q["output"]["kbps"], 2500);
        assert_eq!(first_kbps(&q), Some(2500));
    }

    #[test]
    fn episode_label_prefers_season_episode() {
        let hls = json!({"seasonNumber": 2, "episodeNumber": 5, "seriesTitle": "Show"});
        assert_eq!(episode_label(&hls).as_deref(), Some("S02E05"));
        let hls2 = json!({"seasonNumber": null, "episodeNumber": null, "seriesTitle": "Show"});
        assert_eq!(episode_label(&hls2).as_deref(), Some("Show"));
        let hls3 = json!({});
        assert_eq!(episode_label(&hls3), None);
    }

    #[test]
    fn streaming_kbps_counts_active_sessions_only() {
        let sessions = vec![
            json!({"playing": true, "quality": {"output": {"kbps": 1200}}}),
            json!({"playing": false, "transportActive": true, "quality": {"source": {"kbps": 800}}}),
            json!({"playing": false, "quality": {"source": {"kbps": 999}}}),
            json!({"playing": true, "encoders": 2, "quality": {"kbps": 300}}),
        ];
        assert_eq!(streaming_kbps(&sessions), 2300);
    }
}
