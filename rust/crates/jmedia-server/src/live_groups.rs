//! Stable live-TV group -> Xtream `category_id` mapping
//! (port of `Services/LiveGroupService.java` / `Models.Video.LiveGroupCategory`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use jmedia_db::iptv_repo;
use md5::{Digest, Md5};
use sqlx::SqlitePool;
use tracing::warn;

pub const LIVE_GROUP_ID_BASE: i64 = 1_000_000;
const LEGACY_ID_RANGE: i64 = 8_000_000;
/// Highest id the legacy 1M..8,999,999 hash could produce.
pub const LEGACY_ID_MAX: i64 = LIVE_GROUP_ID_BASE + LEGACY_ID_RANGE - 1;

static CATEGORY_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Bumped when the live category list may have changed (import/delete/visibility).
pub fn category_generation() -> u64 {
    CATEGORY_GENERATION.load(Ordering::SeqCst)
}

pub fn invalidate_categories() {
    CATEGORY_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// The pre-1.31 name hash: UUID.nameUUIDFromBytes("live-group:" + key)
/// `.getMostSignificantBits() & Long.MAX_VALUE`, mapped into the 1M..8,999,999 range.
pub fn legacy_id(normalized_group: &str) -> String {
    if normalized_group.trim().is_empty() {
        return "0".to_string();
    }
    let mut hasher = Md5::new();
    hasher.update(format!("live-group:{normalized_group}").as_bytes());
    let mut bytes: [u8; 16] = hasher.finalize().into();
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut msb_bytes = [0u8; 8];
    msb_bytes.copy_from_slice(&bytes[..8]);
    let msb = u64::from_be_bytes(msb_bytes) as i64;
    let h = msb & i64::MAX;
    (LIVE_GROUP_ID_BASE + (h % LEGACY_ID_RANGE)).to_string()
}

fn parse_id(value: &str) -> i64 {
    value.trim().parse::<i64>().unwrap_or(0)
}

/// Pure allocation step (no DB): returns ids for keys not already mapped.
pub fn plan_new_ids(existing: &HashMap<String, String>, keys: &[String]) -> Vec<(String, String)> {
    let mut planned: Vec<(String, String)> = Vec::new();
    let mut planned_keys: HashSet<String> = HashSet::new();
    let mut used: HashSet<String> = existing.values().cloned().collect();
    let mut max_allocated = LEGACY_ID_MAX;
    for value in existing.values() {
        max_allocated = max_allocated.max(parse_id(value));
    }
    for key in keys {
        if key.trim().is_empty() || existing.contains_key(key) || planned_keys.contains(key) {
            continue;
        }
        let mut candidate = parse_id(&legacy_id(key));
        if used.contains(&candidate.to_string()) {
            max_allocated += 1;
            candidate = max_allocated;
        } else {
            max_allocated = max_allocated.max(candidate);
        }
        used.insert(candidate.to_string());
        planned_keys.insert(key.clone());
        planned.push((key.clone(), candidate.to_string()));
    }
    planned
}

/// Id for one group; "0" for an empty group.
pub async fn id_for(pool: &SqlitePool, normalized_group: &str) -> String {
    if normalized_group.trim().is_empty() {
        return "0".to_string();
    }
    let ids = ids_for(pool, &[normalized_group.to_string()]).await;
    ids.get(normalized_group)
        .cloned()
        .unwrap_or_else(|| "0".to_string())
}

/// Resolve ids for every key, allocating and persisting rows for new groups.
/// Idempotent: existing mappings never change.
pub async fn ids_for(pool: &SqlitePool, normalized_groups: &[String]) -> HashMap<String, String> {
    if normalized_groups.is_empty() {
        return HashMap::new();
    }
    let mut ids: HashMap<String, String> = HashMap::new();
    match iptv_repo::load_group_categories(pool).await {
        Ok(rows) => {
            for (group_key, category_id) in rows {
                ids.insert(group_key, category_id.to_string());
            }
        }
        Err(e) => warn!(
            "[LiveGroups] could not read category ids; allocating in memory only: {}",
            e
        ),
    }
    let planned = plan_new_ids(&ids, normalized_groups);
    if planned.is_empty() {
        return ids;
    }
    for (key, id_str) in planned {
        ids.insert(key.clone(), id_str.clone());
        if let Err(e) = iptv_repo::insert_group_category(pool, &key, parse_id(&id_str)).await {
            warn!(
                "[LiveGroups] could not persist category id for '{}': {}",
                key, e
            );
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_id_is_deterministic_in_legacy_range() {
        let a = legacy_id("news");
        let b = legacy_id("news");
        assert_eq!(a, b);
        let n: i64 = a.parse().unwrap();
        assert!((LIVE_GROUP_ID_BASE..=LEGACY_ID_MAX).contains(&n));
        assert_eq!(legacy_id("  "), "0");
        // Documented stable value for the legacy hash (kept across versions).
        assert_eq!(a, "5761902");
    }

    #[test]
    fn plan_new_ids_allocates_and_resolves_collisions() {
        let mut existing = HashMap::new();
        existing.insert("old".to_string(), "5000000".to_string());
        let news = legacy_id("news");
        existing.insert("taken".to_string(), news.clone());
        let planned = plan_new_ids(
            &existing,
            &[
                "news".to_string(),
                "sports".to_string(),
                "sports".to_string(),
                "".to_string(),
                "old".to_string(),
            ],
        );
        assert_eq!(planned.len(), 2);
        let news_id = planned
            .iter()
            .find(|(k, _)| k == "news")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_ne!(news_id, news, "collision should jump above LEGACY_ID_MAX");
        assert_eq!(news_id.parse::<i64>().unwrap(), LEGACY_ID_MAX + 1);
        let sports_id = planned
            .iter()
            .find(|(k, _)| k == "sports")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_ne!(sports_id, news);
        assert_ne!(sports_id, news_id);
    }
}
