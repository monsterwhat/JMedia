//! Live registry of progressive (non-HLS) video playbacks
//! (port of `Services/ProgressivePlaybackRegistry.java`).
//!
//! Progressive playback is a series of HTTP Range requests; this registry
//! groups them per profile + video and records the transport decision, output
//! quality, client identity and bytes served so the admin activity board can
//! show what a viewer is really getting. In-memory only; entries expire after
//! an idle period.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tracing::{debug, warn};

/// A playback with no request and no byte for this long is finished.
pub const IDLE_TTL_MS: i64 = 180_000;
/// A playback that served no byte for this long is still registered (paused or
/// buffering) but no longer counts as proof of life.
pub const ACTIVE_WINDOW_MS: i64 = 60_000;
const MAX_ENTRIES: usize = 512;
const TOUCH_INTERVAL_MS: i64 = 1_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!(
                "ProgressivePlaybackRegistry: system clock before UNIX epoch: {}",
                e
            );
            0
        })
}

struct Playback {
    profile_id: Option<i64>,
    video_id: i64,
    output_codec: Option<String>,
    output_height: i64,
    user_agent: Option<String>,
    ip: Option<String>,
    started_at: i64,
    last_access: i64,
    last_byte_at: i64,
    bytes: u64,
    requests: u64,
}

impl Playback {
    fn is_expired(&self, now: i64) -> bool {
        now - self.last_access > IDLE_TTL_MS
    }

    fn is_active(&self, now: i64) -> bool {
        self.last_byte_at > 0 && now - self.last_byte_at <= ACTIVE_WINDOW_MS
    }
}

fn key(profile_id: Option<i64>, video_id: i64) -> String {
    format!(
        "{}|{}",
        profile_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".to_string()),
        video_id
    )
}

pub struct ProgressivePlaybackRegistry {
    playbacks: Mutex<HashMap<String, Playback>>,
}

impl Default for ProgressivePlaybackRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressivePlaybackRegistry {
    pub fn new() -> Self {
        Self {
            playbacks: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Playback>> {
        match self.playbacks.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("ProgressivePlaybackRegistry: mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    /// Registers (or refreshes) the playback for this profile + video and
    /// returns its key used to report served bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &self,
        profile_id: Option<i64>,
        video_id: Option<i64>,
        output_codec: Option<&str>,
        output_height: i64,
        user_agent: Option<&str>,
        ip: Option<&str>,
    ) -> Option<String> {
        let video_id = video_id?;
        let now = now_ms();
        let key = key(profile_id, video_id);
        let mut map = self.lock();
        map.retain(|_, p| !p.is_expired(now));
        let playback = map.entry(key.clone()).or_insert_with(|| Playback {
            profile_id,
            video_id,
            output_codec: None,
            output_height: 0,
            user_agent: None,
            ip: None,
            started_at: now,
            last_access: now,
            last_byte_at: 0,
            bytes: 0,
            requests: 0,
        });
        playback.output_codec = output_codec.map(str::to_string);
        playback.output_height = output_height;
        if let Some(ua) = user_agent.filter(|s| !s.trim().is_empty()) {
            playback.user_agent = Some(ua.to_string());
        }
        if let Some(ip) = ip.filter(|s| !s.trim().is_empty()) {
            playback.ip = Some(ip.to_string());
        }
        playback.requests += 1;
        playback.last_access = now;
        let requests = playback.requests;

        // Deterministic eviction: oldest activity first.
        if map.len() > MAX_ENTRIES {
            let mut by_age: Vec<(i64, String)> = map
                .iter()
                .map(|(k, p)| (p.last_access, k.clone()))
                .collect();
            by_age.sort_by_key(|(t, _)| *t);
            let remove = by_age.len() - MAX_ENTRIES;
            for (_, k) in by_age.into_iter().take(remove) {
                if map.remove(&k).is_some() {
                    debug!(
                        "Progressive playback {} evicted from the registry ({} entries)",
                        k, MAX_ENTRIES
                    );
                }
            }
        }
        debug!(
            "Progressive playback {} for profile {:?} video {} ({} {}p, request #{})",
            key,
            profile_id,
            video_id,
            output_codec.unwrap_or("?"),
            output_height,
            requests
        );
        Some(key)
    }

    /// Records bytes actually written to the client.
    pub fn record_bytes(&self, key: Option<&str>, count: u64) {
        let Some(key) = key else { return };
        if count == 0 {
            return;
        }
        let mut map = self.lock();
        let Some(playback) = map.get_mut(key) else {
            return;
        };
        playback.bytes = playback.bytes.saturating_add(count);
        let now = now_ms();
        if playback.last_byte_at == 0 || now - playback.last_byte_at > TOUCH_INTERVAL_MS {
            playback.last_access = now;
            playback.last_byte_at = now;
        }
    }

    /// Playback rows for the activity board, newest activity first. Expired
    /// entries are dropped.
    pub fn snapshot(&self) -> Vec<Value> {
        let now = now_ms();
        let mut map = self.lock();
        map.retain(|_, p| !p.is_expired(now));
        let mut rows: Vec<(i64, Value)> = map
            .iter()
            .map(|(k, p)| {
                let last_activity = p.last_access.max(p.last_byte_at);
                let mut row = Map::new();
                row.insert("playbackKey".to_string(), Value::from(k.clone()));
                row.insert(
                    "profileId".to_string(),
                    p.profile_id.map(Value::from).unwrap_or(Value::Null),
                );
                row.insert("videoId".to_string(), Value::from(p.video_id));
                row.insert(
                    "outputCodec".to_string(),
                    p.output_codec
                        .clone()
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                row.insert("outputHeight".to_string(), Value::from(p.output_height));
                row.insert(
                    "userAgent".to_string(),
                    p.user_agent.clone().map(Value::from).unwrap_or(Value::Null),
                );
                row.insert(
                    "ip".to_string(),
                    p.ip.clone().map(Value::from).unwrap_or(Value::Null),
                );
                row.insert("startedAt".to_string(), Value::from(p.started_at));
                row.insert("lastActivity".to_string(), Value::from(last_activity));
                row.insert("bytes".to_string(), Value::from(p.bytes));
                row.insert("requests".to_string(), Value::from(p.requests));
                row.insert("active".to_string(), Value::from(p.is_active(now)));
                (last_activity, Value::Object(row))
            })
            .collect();
        rows.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        rows.into_iter().map(|(_, v)| v).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_requires_video_and_tracks_bytes() {
        let reg = ProgressivePlaybackRegistry::new();
        assert!(
            reg.begin(Some(1), None, Some("copy"), 1080, None, None)
                .is_none()
        );
        let key = reg
            .begin(
                Some(1),
                Some(7),
                Some("copy"),
                1080,
                Some("UA"),
                Some("1.2.3.4"),
            )
            .unwrap();
        assert_eq!(key, "1|7");
        let key2 = reg
            .begin(None, Some(7), Some("h264"), 720, None, None)
            .unwrap();
        assert_eq!(key2, "-|7");
        assert_eq!(key, "1|7");
        reg.begin(Some(1), Some(7), Some("h264"), 720, None, None);
        reg.record_bytes(Some(&key), 500);
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 2);
        let row = snap
            .iter()
            .find(|r| r["playbackKey"] == "1|7")
            .expect("row exists");
        assert_eq!(row["videoId"], 7);
        assert_eq!(row["outputCodec"], "h264");
        assert_eq!(row["outputHeight"], 720);
        assert_eq!(row["bytes"], 500);
        assert_eq!(row["requests"], 2);
        assert_eq!(row["active"], true);
    }
}
