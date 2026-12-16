//! Remembers enrichment lookups that are known to fail so the app stops
//! hammering providers for dead IDs and missing entries
//! (port of `Services/EnrichmentNegativeCache.java`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use tracing::warn;

/// 404 blocks (wrong IDs / removed entries).
pub const NOT_FOUND_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// 200 response with no usable data.
pub const EMPTY_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Short cooldown for a provider that is failing rather than answering.
pub const TRANSIENT_TTL_MS: i64 = 60 * 1000;

static BLOCKS: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static SECRET_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)([?&])(api_?key)=[^&]*").expect("secret param regex"));

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<String, i64>> {
    match BLOCKS.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!("EnrichmentNegativeCache: mutex was poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

pub fn is_expired(expiry_epoch_ms: i64, now_epoch_ms: i64) -> bool {
    now_epoch_ms >= expiry_epoch_ms
}

/// True when this key is currently blocked (unknown keys and expired entries: false).
pub fn is_blocked(key: Option<&str>) -> bool {
    let Some(key) = key else {
        return false;
    };
    let mut map = lock();
    let Some(expiry) = map.get(key).copied() else {
        return false;
    };
    if is_expired(expiry, now_ms()) {
        map.remove(key);
        return false;
    }
    true
}

fn remember(key: Option<&str>, ttl_ms: i64) -> bool {
    let Some(key) = key else {
        return false;
    };
    let now = now_ms();
    let previous = lock().insert(key.to_string(), now + ttl_ms);
    match previous {
        None => true,
        Some(prev) => is_expired(prev, now),
    }
}

/// Records a 404. Returns true when this call newly blocked the key.
pub fn remember_not_found(key: Option<&str>) -> bool {
    remember(key, NOT_FOUND_TTL_MS)
}

/// Records an empty-but-successful lookup.
pub fn remember_empty(key: Option<&str>) -> bool {
    remember(key, EMPTY_TTL_MS)
}

/// Records a failed (not "empty") lookup for the short transient cooldown.
pub fn remember_transient(key: Option<&str>) -> bool {
    remember(key, TRANSIENT_TTL_MS)
}

/// Lifts every block whose key contains the given fragment.
pub fn evict_containing(fragment: Option<&str>) {
    let Some(fragment) = fragment.filter(|f| !f.trim().is_empty()) else {
        return;
    };
    lock().retain(|k, _| !k.contains(fragment));
}

/// Normalizes a fetch URL into a cache key: strips secret query params
/// (`api_key`/`apikey`, any case) so keys never retain credentials.
pub fn key_for_url(url: Option<&str>) -> Option<String> {
    let url = url?;
    Some(SECRET_PARAM.replace_all(url, "$1$2=***").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_for_url_masks_secret_params_only() {
        assert_eq!(
            key_for_url(Some(
                "https://api.example/3/tv/1?api_key=secret&append_to_response=images"
            ))
            .as_deref(),
            Some("https://api.example/3/tv/1?api_key=***&append_to_response=images")
        );
        assert_eq!(
            key_for_url(Some("https://api.example/3/search?x=1&APIKEY=abc&query=q")).as_deref(),
            Some("https://api.example/3/search?x=1&APIKEY=***&query=q")
        );
        assert_eq!(key_for_url(None), None);
    }

    #[test]
    fn blocks_ttls_and_eviction() {
        let key = "test://negative/cache/unit/1";
        assert!(!is_blocked(Some(key)));
        assert!(remember_not_found(Some(key)));
        assert!(!remember_not_found(Some(key)));
        assert!(is_blocked(Some(key)));

        let key2 = "test://negative/cache/unit/fragment";
        assert!(remember_transient(Some(key2)));
        assert!(is_blocked(Some(key2)));
        evict_containing(Some("unit/fragment"));
        assert!(!is_blocked(Some(key2)));

        let key3 = "test://negative/cache/unit/empty";
        assert!(remember_empty(Some(key3)));
        assert!(is_blocked(Some(key3)));
        evict_containing(Some("cache/unit/"));
        assert!(!is_blocked(Some(key)));
        assert!(!is_blocked(Some(key3)));

        // Expired entries are treated as unblocked and removed.
        {
            let mut map = lock();
            map.insert("test://expired".to_string(), now_ms() - 1);
        }
        assert!(!is_blocked(Some("test://expired")));
        assert!(!lock().contains_key("test://expired"));
        assert!(is_expired(100, 100));
        assert!(!is_expired(101, 100));
    }
}
