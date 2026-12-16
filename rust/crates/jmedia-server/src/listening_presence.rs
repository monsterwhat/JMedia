//! Listener presence watchdog (port of `Services/ListeningPresenceService.java`).
//!
//! Every 5 seconds, every profile that is currently playing is checked: if it
//! has no live music WebSocket and no recent HTTP activity for 30 seconds, the
//! server pauses playback so a closed client does not keep streaming forever.
//!
//! Wired into `playback_api::active_profile_id` via [`mark_http_activity`] and
//! started by `scheduled_tasks::spawn_all`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, error, info, warn};

use crate::AppState;

/// How long a profile may be playing with zero live listeners before the
/// server pauses it (`GRACE_MS = 30_000`).
pub const GRACE_MS: i64 = 30_000;
pub const ENFORCE_INTERVAL_SECS: u64 = 5;

static SHARED: OnceLock<Arc<ListeningPresenceService>> = OnceLock::new();

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => {
            warn!(
                "ListeningPresenceService: system clock before UNIX epoch: {}",
                e
            );
            0
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceDecision {
    /// Listener present or recent HTTP activity: clear any zero-listener timer.
    Clear,
    /// Still inside the grace window: remember `since` as the first zero time.
    Track(i64),
    /// Grace elapsed: pause now; `since` is the first zero timestamp for logging.
    Pause(i64),
}

/// Pure presence decision for one playing profile.
pub fn decide_pause(
    now_ms: i64,
    listeners: usize,
    last_http_ms: Option<i64>,
    zero_since_ms: Option<i64>,
    grace_ms: i64,
) -> PresenceDecision {
    if listeners > 0 {
        return PresenceDecision::Clear;
    }
    if last_http_ms.is_some_and(|last| now_ms.saturating_sub(last) < grace_ms) {
        return PresenceDecision::Clear;
    }
    match zero_since_ms {
        Some(since) if now_ms.saturating_sub(since) >= grace_ms => PresenceDecision::Pause(since),
        Some(since) => PresenceDecision::Track(since),
        None => PresenceDecision::Track(now_ms),
    }
}

pub struct ListeningPresenceService {
    zero_since: Mutex<HashMap<i64, i64>>,
    last_http_activity: Mutex<HashMap<i64, i64>>,
}

impl Default for ListeningPresenceService {
    fn default() -> Self {
        Self::new()
    }
}

impl ListeningPresenceService {
    pub fn new() -> Self {
        Self {
            zero_since: Mutex::new(HashMap::new()),
            last_http_activity: Mutex::new(HashMap::new()),
        }
    }

    /// Record that a client for this profile just made a music API request.
    pub fn mark_http_activity(&self, profile_id: i64, now_ms: i64) {
        self.last_http_activity
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("ListeningPresenceService: http activity map poisoned; recovering");
                poisoned.into_inner()
            })
            .insert(profile_id, now_ms);
    }

    fn last_http_for(&self, profile_id: i64) -> Option<i64> {
        self.last_http_activity
            .lock()
            .unwrap_or_else(|poisoned| {
                warn!("ListeningPresenceService: http activity map poisoned; recovering");
                poisoned.into_inner()
            })
            .get(&profile_id)
            .copied()
    }

    /// One 5-second enforcement tick. No lock is held across an `.await`.
    pub async fn enforce_once(&self, state: &AppState) {
        let now = now_ms();
        let states = match state.music.snapshot_states().await {
            Ok(states) => states,
            Err(e) => {
                debug!("ListeningPresenceService: music snapshot failed: {}", e);
                return;
            }
        };
        let playing = playing_profile_ids(&states);
        let mut to_pause: Vec<(i64, i64)> = Vec::new();
        {
            let mut zero = self.zero_since.lock().unwrap_or_else(|poisoned| {
                warn!("ListeningPresenceService: zero-since map poisoned; recovering");
                poisoned.into_inner()
            });
            for &profile_id in &playing {
                let listeners = state.ws_sessions.music_session_count(Some(profile_id));
                let last_http = self.last_http_for(profile_id);
                let existing = zero.get(&profile_id).copied();
                match decide_pause(now, listeners, last_http, existing, GRACE_MS) {
                    PresenceDecision::Clear => {
                        zero.remove(&profile_id);
                    }
                    PresenceDecision::Track(since) => {
                        zero.insert(profile_id, since);
                    }
                    PresenceDecision::Pause(since) => {
                        zero.remove(&profile_id);
                        to_pause.push((profile_id, since));
                    }
                }
            }
            // Forget profiles that stopped playing (avoid stale entries).
            zero.retain(|id, _| playing.contains(id));
        }
        for (profile_id, since) in to_pause {
            match state.music.pause(profile_id).await {
                Ok(()) => {
                    info!(
                        "Auto-paused profile {} after {} ms with no music listeners",
                        profile_id,
                        now.saturating_sub(since)
                    );
                }
                Err(e) => {
                    error!("Failed to auto-pause profile {}: {}", profile_id, e);
                }
            }
        }
    }
}

fn profile_id_from_state(state: &Value) -> Option<i64> {
    let value = state.get("profileId")?;
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|v| i64::try_from(v).ok()))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn is_playing_state(state: &Value) -> bool {
    state
        .get("playing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `PlaybackController.getPlayingProfileIds`: ids of in-memory states whose
/// `playing` flag is true.
pub fn playing_profile_ids(states: &[Value]) -> HashSet<i64> {
    let mut ids = HashSet::new();
    for state in states {
        if is_playing_state(state)
            && let Some(profile_id) = profile_id_from_state(state)
        {
            ids.insert(profile_id);
        }
    }
    ids
}

/// Process-wide service singleton (mirrors Quarkus `@ApplicationScoped`).
pub fn shared() -> &'static Arc<ListeningPresenceService> {
    SHARED.get_or_init(|| Arc::new(ListeningPresenceService::new()))
}

/// Record HTTP activity on the shared service (call from authenticated music
/// API handlers with the resolved profile id).
pub fn mark_http_activity(profile_id: i64) {
    shared().mark_http_activity(profile_id, now_ms());
}

/// Spawn the every-5-seconds presence watchdog.
pub fn spawn(state: AppState) -> JoinHandle<()> {
    let service = shared().clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(ENFORCE_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticker.tick().await; // consume immediate first tick
        loop {
            ticker.tick().await;
            service.enforce_once(&state).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn listener_or_recent_http_clears_grace_timer() {
        let now = 100_000;
        assert_eq!(
            decide_pause(now, 1, Some(now - 1_000), Some(now - 60_000), GRACE_MS),
            PresenceDecision::Clear
        );
        assert_eq!(
            decide_pause(now, 0, Some(now - 29_999), Some(now - 60_000), GRACE_MS),
            PresenceDecision::Clear
        );
        // HTTP activity 30s ago is no longer recent (strict `< GRACE_MS`).
        assert_eq!(
            decide_pause(now, 0, Some(now - 30_000), None, GRACE_MS),
            PresenceDecision::Track(now)
        );
    }

    #[test]
    fn zero_listeners_starts_timer_then_pauses_after_grace() {
        let start = 1_000;
        assert_eq!(
            decide_pause(start, 0, None, None, GRACE_MS),
            PresenceDecision::Track(start)
        );
        assert_eq!(
            decide_pause(start + 5_000, 0, None, Some(start), GRACE_MS),
            PresenceDecision::Track(start)
        );
        assert_eq!(
            decide_pause(start + 29_999, 0, None, Some(start), GRACE_MS),
            PresenceDecision::Track(start)
        );
        assert_eq!(
            decide_pause(start + 30_000, 0, None, Some(start), GRACE_MS),
            PresenceDecision::Pause(start)
        );
    }

    #[test]
    fn playing_profile_ids_reads_snapshot_states() {
        let states = vec![
            json!({ "profileId": 3, "playing": true }),
            json!({ "profileId": 4, "playing": false }),
            json!({ "profileId": "5", "playing": true }),
            json!({ "profileId": null, "playing": true }),
            json!({ "playing": true }),
        ];
        let ids = playing_profile_ids(&states);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&3));
        assert!(ids.contains(&5));
    }

    #[test]
    fn service_marks_http_activity() {
        let svc = ListeningPresenceService::new();
        assert_eq!(svc.last_http_for(7), None);
        svc.mark_http_activity(7, 1234);
        assert_eq!(svc.last_http_for(7), Some(1234));
        svc.mark_http_activity(7, 5678);
        assert_eq!(svc.last_http_for(7), Some(5678));
    }
}
