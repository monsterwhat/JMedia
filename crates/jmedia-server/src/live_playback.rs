//! Live playback registry for browser Live TV channels and external videos
//! played through `/api/video/external/proxy/stream`
//! (port of `Services/LivePlaybackRegistry.java`).
//!
//! In-memory only, display-only, bounded, and self-expiring: nothing here is
//! used for access control or persistence.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tracing::{debug, warn};

/// No request and no byte for this long means the player is gone.
pub const IDLE_TTL_MS: i64 = 120_000;
/// A live player proves liveness with an HLS segment or a range byte this often.
pub const ACTIVE_WINDOW_MS: i64 = 30_000;
const MAX_ENTRIES: usize = 256;
const TOUCH_INTERVAL_MS: i64 = 1_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!(
                "LivePlaybackRegistry: system clock before UNIX epoch: {}",
                e
            );
            0
        })
}

#[derive(Debug)]
struct Playback {
    user_id: Option<i64>,
    kind: String,
    item_id: i64,
    title: Option<String>,
    ip: Option<String>,
    user_agent: Option<String>,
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

pub struct LivePlaybackRegistry {
    playbacks: Mutex<HashMap<String, Playback>>,
}

impl Default for LivePlaybackRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LivePlaybackRegistry {
    pub fn new() -> Self {
        Self {
            playbacks: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Playback>> {
        match self.playbacks.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("LivePlaybackRegistry: mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    /// Registers or refreshes a playback. Returns its key, or `None` when there
    /// is no item to key on (a bare external URL is not tracked).
    pub fn begin(
        &self,
        user_id: Option<i64>,
        kind: Option<&str>,
        item_id: Option<i64>,
        title: Option<&str>,
        ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> Option<String> {
        let (kind, item_id) = (kind?, item_id?);
        let now = now_ms();
        let key = format!(
            "{}|{}|{}",
            user_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "anon".to_string()),
            kind,
            item_id
        );
        let mut map = self.lock();
        map.retain(|_, p| !p.is_expired(now));
        let (requests, kind_owned, item_owned) = {
            let playback = map.entry(key.clone()).or_insert_with(|| Playback {
                user_id,
                kind: kind.to_string(),
                item_id,
                title: None,
                ip: None,
                user_agent: None,
                started_at: now,
                last_access: now,
                last_byte_at: 0,
                bytes: 0,
                requests: 0,
            });
            if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
                playback.title = Some(t.to_string());
            }
            if let Some(ip) = ip.filter(|s| !s.trim().is_empty()) {
                playback.ip = Some(ip.to_string());
            }
            if let Some(ua) = user_agent.filter(|s| !s.trim().is_empty()) {
                playback.user_agent = Some(ua.to_string());
            }
            playback.requests += 1;
            playback.last_access = now;
            (playback.requests, playback.kind.clone(), playback.item_id)
        };
        if map.len() > MAX_ENTRIES {
            let mut keys: Vec<(i64, String)> = map
                .iter()
                .map(|(k, p)| (p.last_access, k.clone()))
                .collect();
            keys.sort_by_key(|(t, _)| *t);
            let remove = keys.len() - MAX_ENTRIES;
            for (_, k) in keys.into_iter().take(remove) {
                map.remove(&k);
            }
        }
        debug!(
            "Live playback {} ({} #{}, request #{})",
            key, kind_owned, item_owned, requests
        );
        Some(key)
    }

    /// Counts bytes copied to the client.
    pub fn record_bytes(&self, key: &str, count: u64) {
        if count == 0 {
            return;
        }
        let mut map = self.lock();
        if let Some(playback) = map.get_mut(key) {
            playback.bytes = playback.bytes.saturating_add(count);
            let now = now_ms();
            if playback.last_byte_at == 0 || now - playback.last_byte_at > TOUCH_INTERVAL_MS {
                playback.last_access = now;
                playback.last_byte_at = now;
            }
        }
    }

    /// Snapshot rows for the admin activity board.
    pub fn snapshot(&self) -> Vec<Value> {
        let now = now_ms();
        let mut map = self.lock();
        map.retain(|_, p| !p.is_expired(now));
        let mut rows: Vec<Value> = map
            .iter()
            .map(|(key, p)| {
                let mut row = Map::new();
                row.insert("key".to_string(), Value::from(key.clone()));
                row.insert(
                    "userId".to_string(),
                    p.user_id.map(Value::from).unwrap_or(Value::Null),
                );
                row.insert("kind".to_string(), Value::from(p.kind.clone()));
                row.insert("itemId".to_string(), Value::from(p.item_id));
                row.insert(
                    "title".to_string(),
                    p.title.clone().map(Value::from).unwrap_or(Value::Null),
                );
                row.insert(
                    "ip".to_string(),
                    p.ip.clone().map(Value::from).unwrap_or(Value::Null),
                );
                row.insert(
                    "userAgent".to_string(),
                    p.user_agent.clone().map(Value::from).unwrap_or(Value::Null),
                );
                row.insert("startedAt".to_string(), Value::from(p.started_at));
                row.insert(
                    "lastActivity".to_string(),
                    Value::from(p.last_access.max(p.last_byte_at)),
                );
                row.insert("bytes".to_string(), Value::from(p.bytes));
                row.insert("requests".to_string(), Value::from(p.requests));
                row.insert("active".to_string(), Value::from(p.is_active(now)));
                Value::Object(row)
            })
            .collect();
        rows.sort_by(|a, b| {
            let ak = a.get("key").and_then(Value::as_str).unwrap_or("");
            let bk = b.get("key").and_then(Value::as_str).unwrap_or("");
            ak.cmp(bk)
        });
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_requires_kind_and_item_and_counts_bytes() {
        let reg = LivePlaybackRegistry::new();
        assert!(
            reg.begin(Some(1), None, Some(5), None, None, None)
                .is_none()
        );
        assert!(
            reg.begin(Some(1), Some("live"), None, None, None, None)
                .is_none()
        );
        let key = reg
            .begin(
                Some(1),
                Some("live"),
                Some(5),
                Some("Ch"),
                Some("1.2.3.4"),
                Some("UA"),
            )
            .unwrap();
        assert_eq!(key, "1|live|5");
        reg.begin(Some(1), Some("live"), Some(5), Some("Ch 2"), None, None);
        reg.record_bytes(&key, 1234);
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0]["bytes"], 1234);
        assert_eq!(snap[0]["requests"], 2);
        assert_eq!(snap[0]["title"], "Ch 2");
        assert_eq!(snap[0]["active"], true);
    }
}
