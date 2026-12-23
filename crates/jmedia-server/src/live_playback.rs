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

#[derive(Default)]
struct RegistryState {
    map: HashMap<String, Playback>,
    /// Key insertion order, used to reproduce Java `ConcurrentHashMap`
    /// iteration order for `snapshot`.
    order: Vec<String>,
}

impl RegistryState {
    fn retain_active_order(&mut self) {
        let map = &self.map;
        self.order.retain(|key| map.contains_key(key));
    }

    fn prune_expired(&mut self, now: i64) {
        self.map.retain(|_, p| !p.is_expired(now));
        self.retain_active_order();
    }
}

/// Java `String.hashCode()` (UTF-16 code units, signed 32-bit overflow).
fn java_string_hash(value: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in value.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(unit as i32);
    }
    hash
}

/// `ConcurrentHashMap.spread(int)`: `(h ^ (h >>> 16)) & HASH_BITS`.
fn chm_spread(key: &str) -> u32 {
    let h = java_string_hash(key) as u32;
    (h ^ (h >> 16)) & 0x7fff_ffff
}

type ChmBucket = Vec<(u32, String)>;

fn chm_split_bucket(bucket: &[(u32, String)], old_capacity: usize) -> (ChmBucket, ChmBucket) {
    if bucket.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let old_bit = old_capacity as u32;
    let mut run_bit = bucket[0].0 & old_bit;
    let mut last_run = 0usize;
    for (index, (hash, _)) in bucket.iter().enumerate().skip(1) {
        let bit = *hash & old_bit;
        if bit != run_bit {
            run_bit = bit;
            last_run = index;
        }
    }
    let suffix = bucket[last_run..].to_vec();
    let (mut lo, mut hi) = if run_bit == 0 {
        (suffix, Vec::new())
    } else {
        (Vec::new(), suffix)
    };
    // Java's transfer prepends nodes before `lastRun`, reversing that prefix.
    for item in bucket[..last_run].iter() {
        if item.0 & old_bit == 0 {
            lo.insert(0, item.clone());
        } else {
            hi.insert(0, item.clone());
        }
    }
    (lo, hi)
}

/// Iteration order of `java.util.concurrent.ConcurrentHashMap<String, ?>`
/// (default table 16, lazy init, resize at `count >= sizeCtl` as in JDK 8+).
fn java_chm_key_order(insertion_order: &[String]) -> Vec<String> {
    if insertion_order.is_empty() {
        return Vec::new();
    }
    let mut buckets: Vec<ChmBucket> = vec![Vec::new(); 16];
    let mut capacity = 16usize;
    let mut size_ctl = 12i64;
    let mut count = 0i64;
    for key in insertion_order {
        let hash = chm_spread(key);
        let index = (hash as usize) & (capacity - 1);
        if buckets[index].iter().any(|(_, existing)| existing == key) {
            continue;
        }
        buckets[index].push((hash, key.clone()));
        count += 1;
        if count >= size_ctl {
            let old_capacity = capacity;
            capacity *= 2;
            let mut next: Vec<ChmBucket> = vec![Vec::new(); capacity];
            for (index, bucket) in buckets.iter().enumerate() {
                let (lo, hi) = chm_split_bucket(bucket, old_capacity);
                next[index] = lo;
                next[index + old_capacity] = hi;
            }
            buckets = next;
            size_ctl = (old_capacity as i64) * 2 - (old_capacity as i64) / 2;
        }
    }
    buckets.into_iter().flatten().map(|(_, key)| key).collect()
}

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
    playbacks: Mutex<RegistryState>,
}

impl Default for LivePlaybackRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LivePlaybackRegistry {
    pub fn new() -> Self {
        Self {
            playbacks: Mutex::new(RegistryState::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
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
        let mut state = self.lock();
        state.prune_expired(now);
        let is_new = !state.map.contains_key(&key);
        let (requests, kind_owned, item_owned) = {
            let playback = state.map.entry(key.clone()).or_insert_with(|| Playback {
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
        if is_new {
            state.order.push(key.clone());
        }
        if state.map.len() > MAX_ENTRIES {
            let mut keys: Vec<(i64, String)> = state
                .map
                .iter()
                .map(|(k, p)| (p.last_access, k.clone()))
                .collect();
            keys.sort_by_key(|(t, _)| *t);
            let remove = keys.len() - MAX_ENTRIES;
            for (_, k) in keys.into_iter().take(remove) {
                state.map.remove(&k);
            }
            state.retain_active_order();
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
        let mut state = self.lock();
        if let Some(playback) = state.map.get_mut(key) {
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
        let mut state = self.lock();
        state.prune_expired(now);
        let ordered_keys = java_chm_key_order(&state.order);
        ordered_keys
            .into_iter()
            .filter_map(|key| {
                let p = state.map.get(&key)?;
                let mut row = Map::new();
                row.insert("key".to_string(), Value::from(key));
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
                Some(Value::Object(row))
            })
            .collect()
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
