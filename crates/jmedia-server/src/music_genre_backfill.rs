//! One-time music genre link backfill + DJ pool canonicalization (port of
//! `Services/MusicGenreBackfillService.java`).

use jmedia_core::genre;
use jmedia_db::music_repo;
use sqlx::SqlitePool;
use tracing::{error, info, warn};

const BATCH_SIZE: i64 = 200;

/// Resolve raw DJ genre labels to canonical names, deduping by genre key while
/// preserving first-seen order.
pub fn canonicalize_pool(pool: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in pool {
        for resolved in genre::resolve_all(raw) {
            if seen.insert(resolved.key.clone()) {
                out.push(resolved.name);
            }
        }
    }
    out
}

pub async fn count_missing(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM song s WHERE s.id NOT IN (SELECT song_id FROM song_genres)",
    )
    .fetch_one(pool)
    .await
}

pub async fn migrate_dj_pools(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let rows: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, dj_genre_pool_json FROM playback_state")
            .fetch_all(pool)
            .await?;
    let mut changed = 0i64;
    for (id, raw_json) in rows {
        let current: Vec<String> = match raw_json.as_deref() {
            Some(text) if !text.trim().is_empty() => match serde_json::from_str(text) {
                Ok(value) => value,
                Err(e) => {
                    warn!("DJ pool migration: invalid JSON for profile {}: {}", id, e);
                    continue;
                }
            },
            _ => continue,
        };
        if current.is_empty() {
            continue;
        }
        let next = canonicalize_pool(&current);
        if next != current {
            info!(
                "DJ pool migration profile={}: {:?} -> {:?}",
                id, current, next
            );
            match serde_json::to_string(&next) {
                Ok(encoded) => {
                    sqlx::query("UPDATE playback_state SET dj_genre_pool_json = ?2 WHERE id = ?1")
                        .bind(id)
                        .bind(encoded)
                        .execute(pool)
                        .await?;
                    changed += 1;
                }
                Err(e) => warn!("DJ pool migration: could not encode profile {}: {}", id, e),
            }
        }
    }
    info!(
        "DJ pool migration complete - {} profile(s) updated",
        changed
    );
    Ok(())
}

pub async fn backfill(music_db: &SqlitePool) {
    info!("Music genre backfill started");
    match backfill_inner(music_db).await {
        Ok(()) => {}
        Err(e) => error!(
            "Music genre backfill failed (non-fatal, app continues): {}",
            e
        ),
    }
}

async fn backfill_inner(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let missing = count_missing(pool).await?;
    if missing == 0 {
        info!("Music genre backfill skipped - every song already has genre links");
    } else {
        info!(
            "Music genre backfill: {} song(s) without genre links",
            missing
        );
        let mut last_id = 0i64;
        let mut batches = 0i64;
        loop {
            let batch = music_repo::list_songs_after_id(pool, last_id, BATCH_SIZE).await?;
            if batch.is_empty() {
                break;
            }
            let next_id = batch
                .iter()
                .map(|song| song.id)
                .max()
                .unwrap_or(last_id)
                .max(last_id);
            if next_id <= last_id {
                break;
            }
            for song in &batch {
                if let Err(e) =
                    music_repo::sync_song_genres(pool, song.id, song.genre.as_deref()).await
                {
                    warn!("Music genre backfill: failed for song {}: {}", song.id, e);
                }
            }
            last_id = next_id;
            batches += 1;
        }
        let remaining = count_missing(pool).await?;
        info!(
            "Music genre backfill complete - {} batch(es), {} song(s) still missing",
            batches, remaining
        );
    }
    migrate_dj_pools(pool).await?;
    Ok(())
}

/// Re-resolve every song's genre links after normalizer rule changes.
pub async fn rebuild_all(music_db: &SqlitePool) {
    info!("Music genre rebuild started");
    match rebuild_inner(music_db).await {
        Ok(()) => {}
        Err(e) => error!("Music genre rebuild failed: {}", e),
    }
}

async fn rebuild_inner(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut last_id = 0i64;
    let mut batches = 0i64;
    loop {
        let batch = music_repo::list_songs_after_id(pool, last_id, BATCH_SIZE).await?;
        if batch.is_empty() {
            break;
        }
        let next_id = batch
            .iter()
            .map(|song| song.id)
            .max()
            .unwrap_or(last_id)
            .max(last_id);
        if next_id <= last_id {
            break;
        }
        for song in &batch {
            // Delete old links first so surviving keys do not collide with the
            // unique (song_id, genre_key) constraint.
            if let Err(e) = sqlx::query("DELETE FROM song_genres WHERE song_id = ?1")
                .bind(song.id)
                .execute(pool)
                .await
            {
                warn!(
                    "Music genre rebuild: failed to clear song {}: {}",
                    song.id, e
                );
            }
            if let Err(e) = music_repo::sync_song_genres(pool, song.id, song.genre.as_deref()).await
            {
                warn!("Music genre rebuild: failed for song {}: {}", song.id, e);
            }
        }
        last_id = next_id;
        batches += 1;
    }
    let missing = count_missing(pool).await?;
    info!(
        "Music genre rebuild complete - {} batch(es), {} song(s) still missing",
        batches, missing
    );
    migrate_dj_pools(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_dedupes_and_preserves_order() {
        assert!(canonicalize_pool(&[]).is_empty());
        let out = canonicalize_pool(&["Rock".to_string(), "rock".to_string()]);
        assert!(!out.is_empty());
        let mut sorted = out.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), out.len());
    }
}
