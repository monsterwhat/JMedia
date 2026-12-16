//! In-memory login rate limiter — port of `Services/RateLimitService.java`.
//!
//! 5 failed attempts within 15 minutes block the (ip, username) pair for 30 minutes and
//! also set an IP-only block (so `is_blocked(ip, None)` triggers, as in Java).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_FAILED_ATTEMPTS: usize = 5;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(15 * 60);
const BLOCK_DURATION: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
struct Record {
    attempts: Vec<Instant>,
    blocked_until: Option<Instant>,
}

const MAX_PAIRING_STARTS: usize = 10;
const PAIRING_START_WINDOW: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
pub struct RateLimiter {
    failed: Mutex<HashMap<String, Record>>,
    pairing_starts: Mutex<HashMap<String, Vec<Instant>>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    fn pairing_key(ip: &str) -> String {
        if ip.is_empty() {
            "unknown".to_string()
        } else {
            ip.to_string()
        }
    }

    /// QR pairing guard (separate counter from login): true when this IP has
    /// started 10+ pairings within the last hour.
    pub fn is_pairing_limited(&self, ip: &str) -> bool {
        let now = Instant::now();
        let key = Self::pairing_key(ip);
        let mut map = self
            .pairing_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(attempts) = map.get_mut(&key) else {
            return false;
        };
        attempts.retain(|t| now.duration_since(*t) <= PAIRING_START_WINDOW);
        attempts.len() >= MAX_PAIRING_STARTS
    }

    pub fn record_pairing_start(&self, ip: &str) {
        let now = Instant::now();
        let key = Self::pairing_key(ip);
        let mut map = self
            .pairing_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let attempts = map.entry(key).or_default();
        attempts.retain(|t| now.duration_since(*t) <= PAIRING_START_WINDOW);
        attempts.push(now);
    }

    fn key(ip: Option<&str>, username: Option<&str>) -> String {
        format!(
            "{}:{}",
            ip.unwrap_or("unknown"),
            username.unwrap_or("anonymous")
        )
    }

    /// True while the (ip, username) pair — or the IP alone — is blocked.
    pub fn is_blocked(&self, ip: &str, username: Option<&str>) -> bool {
        let now = Instant::now();
        let mut map = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        let mut blocked = false;

        for key in [Self::key(Some(ip), username), Self::key(Some(ip), None)] {
            if let Some(record) = map.get(&key)
                && let Some(until) = record.blocked_until
            {
                if until > now {
                    blocked = true;
                } else {
                    map.remove(&key);
                }
            }
        }
        blocked
    }

    pub fn record_failed(&self, ip: &str, username: &str) {
        let now = Instant::now();
        let key = Self::key(Some(ip), Some(username));
        let mut map = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        let record = map.entry(key).or_default();
        record.attempts.push(now);
        record
            .attempts
            .retain(|t| now.duration_since(*t) <= ATTEMPT_WINDOW);

        let attempts_len = record.attempts.len();
        if attempts_len >= MAX_FAILED_ATTEMPTS {
            let until = now + BLOCK_DURATION;
            record.blocked_until = Some(until);
            let ip_key = Self::key(Some(ip), None);
            let ip_record = map.entry(ip_key).or_default();
            ip_record.blocked_until = Some(until);
            tracing::error!(
                "SECURITY: IP {} blocked for {} minutes after {} failed attempts for user '{}'",
                ip,
                BLOCK_DURATION.as_secs() / 60,
                attempts_len,
                username
            );
        }
    }

    pub fn record_success(&self, ip: &str, username: &str) {
        let mut map = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&Self::key(Some(ip), Some(username)));
        map.remove(&Self::key(Some(ip), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_five_failures() {
        let rl = RateLimiter::new();
        for _ in 0..4 {
            rl.record_failed("10.0.0.5", "bob");
        }
        assert!(!rl.is_blocked("10.0.0.5", Some("bob")));
        rl.record_failed("10.0.0.5", "bob");
        assert!(rl.is_blocked("10.0.0.5", Some("bob")));
        assert!(rl.is_blocked("10.0.0.5", None));
        rl.record_success("10.0.0.5", "bob");
        assert!(!rl.is_blocked("10.0.0.5", Some("bob")));
    }

    #[test]
    fn pairing_limit_is_ten_starts_per_hour_per_ip_and_separate() {
        let rl = RateLimiter::new();
        assert!(!rl.is_pairing_limited("10.0.0.7"));
        for _ in 0..9 {
            rl.record_pairing_start("10.0.0.7");
        }
        assert!(!rl.is_pairing_limited("10.0.0.7"));
        rl.record_pairing_start("10.0.0.7");
        assert!(rl.is_pairing_limited("10.0.0.7"));
        assert!(!rl.is_pairing_limited("10.0.0.8"));
        // Login limiter state is untouched by pairing starts.
        assert!(!rl.is_blocked("10.0.0.7", Some("bob")));
    }
}
