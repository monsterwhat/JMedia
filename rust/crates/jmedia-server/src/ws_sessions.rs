//! Live WebSocket session metadata for the admin activity board
//! (port of the `sessionMeta` / presence parts of `API/WS/WebSocketManager.java`).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::warn;

/// A music socket that has not proven it is alive within this window is not a
/// listener (Java `PRESENCE_STALE_MS`).
const PRESENCE_STALE_MS: i64 = 90_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|e| {
            warn!("WsSessionRegistry: system clock before UNIX epoch: {}", e);
            0
        })
}

#[derive(Debug, Clone)]
pub struct WsSession {
    pub session_id: String,
    pub endpoint: String,
    pub profile_id: Option<i64>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub connected_at: i64,
    pub last_seen: i64,
}

pub struct WsSessionRegistry {
    sessions: Mutex<HashMap<String, WsSession>>,
}

impl Default for WsSessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WsSessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, WsSession>> {
        match self.sessions.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("WsSessionRegistry: mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    /// Registers a connected socket and returns its generated session id.
    pub fn register(
        &self,
        endpoint: &str,
        profile_id: Option<i64>,
        ip: Option<String>,
        user_agent: Option<String>,
    ) -> String {
        let session_id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let session = WsSession {
            session_id: session_id.clone(),
            endpoint: endpoint.to_string(),
            profile_id,
            ip: ip.filter(|s| !s.trim().is_empty()),
            user_agent,
            connected_at: now,
            last_seen: now,
        };
        self.lock().insert(session_id.clone(), session);
        session_id
    }

    pub fn unregister(&self, session_id: &str) {
        self.lock().remove(session_id);
    }

    /// Records proof of life (pong or any client message).
    pub fn mark_alive(&self, session_id: &str) {
        let mut map = self.lock();
        if let Some(session) = map.get_mut(session_id) {
            session.last_seen = now_ms();
        }
    }

    fn count(&self, endpoint: &str, profile_id: i64, require_presence: bool) -> usize {
        let now = now_ms();
        self.lock()
            .values()
            .filter(|s| {
                s.endpoint == endpoint
                    && s.profile_id == Some(profile_id)
                    && (!require_presence || now - s.last_seen <= PRESENCE_STALE_MS)
            })
            .count()
    }

    /// `getMusicSessionCount`: open music socket whose last proof of life is recent.
    pub fn music_session_count(&self, profile_id: Option<i64>) -> usize {
        match profile_id {
            Some(pid) => self.count("music", pid, true),
            None => 0,
        }
    }

    /// `getVideoSessionCount`: open video control socket for the profile.
    pub fn video_session_count(&self, profile_id: Option<i64>) -> usize {
        match profile_id {
            Some(pid) => self.count("video", pid, false),
            None => 0,
        }
    }

    pub fn snapshot(&self) -> Vec<WsSession> {
        let map = self.lock();
        let mut rows: Vec<WsSession> = map.values().cloned().collect();
        rows.sort_by_key(|s| s.connected_at);
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_counts_and_unregister() {
        let reg = WsSessionRegistry::new();
        let a = reg.register("music", Some(1), Some("1.2.3.4".into()), Some("UA".into()));
        let b = reg.register("music", Some(1), None, None);
        let _c = reg.register("video", Some(1), None, None);
        assert_eq!(reg.music_session_count(Some(1)), 2);
        assert_eq!(reg.music_session_count(Some(2)), 0);
        assert_eq!(reg.video_session_count(Some(1)), 1);
        reg.mark_alive(&a);
        reg.unregister(&b);
        assert_eq!(reg.music_session_count(Some(1)), 1);
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 2);
        let row = snap.iter().find(|s| s.session_id == a).expect("row exists");
        assert_eq!(row.endpoint, "music");
        assert_eq!(row.profile_id, Some(1));
        assert_eq!(row.ip.as_deref(), Some("1.2.3.4"));
    }
}
