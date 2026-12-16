//! One-shot backfill of blank `imdbId` values on Series and movies, resolved
//! through the TMDb ids those rows already carry
//! (port of `Services/ImdbIdBackfillService.java`), plus the startup local
//! propagation pass that fills episode show IMDb / TMDb ids from their series.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jmedia_db::video_repo::{self, SeriesFields};
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::tmdb_client;

const NETWORK_PAUSE_MS: u64 = 25;

#[derive(Debug, Clone, Default)]
pub struct BackfillResult {
    pub series_scanned: i64,
    pub series_updated: i64,
    pub series_no_imdb: i64,
    pub movies_scanned: i64,
    pub movies_updated: i64,
    pub movies_no_imdb: i64,
    pub failed: i64,
}

pub struct ImdbIdBackfillService {
    running: AtomicBool,
}

impl Default for ImdbIdBackfillService {
    fn default() -> Self {
        Self::new()
    }
}

impl ImdbIdBackfillService {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
        }
    }

    /// Claim the pass; false when another pass is already in flight.
    pub fn try_start(&self) -> bool {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Release the pass; must be called once by whoever won `try_start`.
    pub fn finish(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

fn has_imdb_id(value: Option<&str>) -> bool {
    value.map(|s| !s.trim().is_empty()).unwrap_or(false)
}

/// Local-only pass: make every episode of a show agree with the show id that is
/// already known somewhere for that series, including the series TMDb id.
/// Returns the number of episode rows that received a show IMDb id.
pub async fn propagate_known_show_ids(pool: &SqlitePool) -> i64 {
    let series_ids: Vec<i64> = match video_repo::list_all_series(pool).await {
        Ok(list) => list.into_iter().map(|s| s.id).collect(),
        Err(e) => {
            error!("IMDb propagation: could not list series: {}", e);
            return 0;
        }
    };
    let mut series_filled = 0i64;
    let mut episodes_filled = 0i64;
    let mut tmdb_filled = 0i64;
    for series_id in series_ids {
        let outcome: Result<(i64, i64, i64), sqlx::Error> = async {
            let Some(mut series) = video_repo::find_series(pool, series_id).await? else {
                return Ok((0, 0, 0));
            };
            let mut show_id = series
                .imdb_id
                .clone()
                .filter(|s| !s.trim().is_empty());
            if show_id.is_none() {
                let known: Option<String> = sqlx::query_scalar(
                    "SELECT show_imdb_id FROM video WHERE type = 'episode' \
                     AND (LOWER(series_title) = LOWER(?1) OR series_id = ?2) \
                     AND show_imdb_id IS NOT NULL AND show_imdb_id <> '' \
                     ORDER BY id LIMIT 1",
                )
                .bind(&series.title)
                .bind(series.id)
                .fetch_optional(pool)
                .await?;
                if let Some(known) = known.filter(|s| !s.trim().is_empty()) {
                    series.imdb_id = Some(known.clone());
                    let fields = SeriesFields::from_row(&series);
                    video_repo::update_series_fields(pool, series.id, &fields).await?;
                    show_id = Some(known);
                }
            }
            let mut filled = 0i64;
            if let Some(show_id) = show_id.as_deref().filter(|s| !s.trim().is_empty()) {
                let res = sqlx::query(
                    "UPDATE video SET show_imdb_id = ?1 WHERE type = 'episode' \
                     AND (show_imdb_id IS NULL OR show_imdb_id = '') \
                     AND (LOWER(series_title) = LOWER(?2) OR series_id = ?3)",
                )
                .bind(show_id)
                .bind(&series.title)
                .bind(series.id)
                .execute(pool)
                .await?;
                filled = res.rows_affected() as i64;
            }
            let mut tmdb_id = series
                .tmdb_id
                .map(|v| v.to_string())
                .filter(|s| !s.trim().is_empty());
            if tmdb_id.is_none() {
                let known_tmdb: Option<String> = sqlx::query_scalar(
                    "SELECT tmdb_id FROM video WHERE type = 'episode' \
                     AND (LOWER(series_title) = LOWER(?1) OR series_id = ?2) \
                     AND tmdb_id IS NOT NULL AND tmdb_id <> '' \
                     ORDER BY id LIMIT 1",
                )
                .bind(&series.title)
                .bind(series.id)
                .fetch_optional(pool)
                .await?;
                if let Some(raw) = known_tmdb {
                    match raw.trim().parse::<i32>() {
                        Ok(parsed) => {
                            series.tmdb_id = Some(parsed as i64);
                            let fields = SeriesFields::from_row(&series);
                            video_repo::update_series_fields(pool, series.id, &fields).await?;
                            tmdb_id = Some(parsed.to_string());
                        }
                        Err(_) => {
                            warn!(
                                "Series '{}' has non-numeric TMDb id '{}' on an episode; not propagating",
                                series.title, raw
                            );
                        }
                    }
                }
            }
            let mut tmdb_count = 0i64;
            if let Some(tmdb_id) = tmdb_id.as_deref().filter(|s| !s.trim().is_empty()) {
                let res = sqlx::query(
                    "UPDATE video SET tmdb_id = ?1 WHERE type = 'episode' \
                     AND (tmdb_id IS NULL OR tmdb_id = '') \
                     AND (LOWER(series_title) = LOWER(?2) OR series_id = ?3)",
                )
                .bind(tmdb_id)
                .bind(&series.title)
                .bind(series.id)
                .execute(pool)
                .await?;
                tmdb_count = res.rows_affected() as i64;
            }
            let series_flag = if show_id
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                1
            } else {
                0
            };
            Ok((series_flag, filled, tmdb_count))
        }
        .await;
        match outcome {
            Ok((series_flag, filled, tmdb_count)) => {
                series_filled += series_flag;
                episodes_filled += filled;
                tmdb_filled += tmdb_count;
            }
            Err(e) => warn!(
                "Metadata propagation failed for series {}: {}",
                series_id, e
            ),
        }
    }
    if series_filled > 0 || episodes_filled > 0 || tmdb_filled > 0 {
        info!(
            "Metadata propagation: {} series id(s) taken from episodes, {} episode IMDb id(s) and {} episode TMDb id(s) filled from their series",
            series_filled, episodes_filled, tmdb_filled
        );
    }
    episodes_filled
}

async fn read_series_tmdb_if_imdb_blank(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    let Some(series) = video_repo::find_series(pool, id).await? else {
        return Ok(None);
    };
    if has_imdb_id(series.imdb_id.as_deref()) {
        return Ok(None);
    }
    Ok(series.tmdb_id)
}

async fn read_movie_tmdb_if_imdb_blank(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<String>, sqlx::Error> {
    let Some(video) = video_repo::find_video(pool, id).await? else {
        return Ok(None);
    };
    if has_imdb_id(video.imdb_id.as_deref()) {
        return Ok(None);
    }
    Ok(video.tmdb_id)
}

async fn apply_series_imdb_id(
    pool: &SqlitePool,
    id: i64,
    imdb_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(mut series) = video_repo::find_series(pool, id).await? else {
        return Ok(false);
    };
    if has_imdb_id(series.imdb_id.as_deref()) {
        return Ok(false);
    }
    series.imdb_id = Some(imdb_id.to_string());
    let fields = SeriesFields::from_row(&series);
    video_repo::update_series_fields(pool, id, &fields).await?;
    Ok(true)
}

async fn apply_movie_imdb_id(
    pool: &SqlitePool,
    id: i64,
    imdb_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(mut video) = video_repo::find_video(pool, id).await? else {
        return Ok(false);
    };
    if has_imdb_id(video.imdb_id.as_deref()) {
        return Ok(false);
    }
    video.imdb_id = Some(imdb_id.to_string());
    video_repo::update_video(pool, &video).await?;
    Ok(true)
}

enum RowAction {
    Updated,
    NoImdb,
    AlreadyHad,
}

/// Resolves IMDb ids for every Series and movie with a TMDb id but no IMDb id.
/// Never fails the caller: row-level failures are counted and logged.
pub async fn backfill_all(state: &AppState) -> BackfillResult {
    propagate_known_show_ids(&state.video_db).await;
    let series_ids: Vec<i64> = match sqlx::query_scalar(
        "SELECT id FROM series WHERE tmdb_id IS NOT NULL AND (imdb_id IS NULL OR imdb_id = '') \
         ORDER BY id",
    )
    .fetch_all(&state.video_db)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            error!(
                "IMDb backfill: could not list Series candidates, skipping Series pass: {}",
                e
            );
            return BackfillResult {
                failed: 1,
                ..BackfillResult::default()
            };
        }
    };
    let movie_ids: Vec<i64> = match sqlx::query_scalar(
        "SELECT id FROM video WHERE type = 'movie' AND tmdb_id IS NOT NULL AND tmdb_id <> '' \
         AND (imdb_id IS NULL OR imdb_id = '') ORDER BY id",
    )
    .fetch_all(&state.video_db)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            error!(
                "IMDb backfill: could not list movie candidates, skipping movie pass: {}",
                e
            );
            return BackfillResult {
                failed: 1,
                ..BackfillResult::default()
            };
        }
    };
    let mut series_cache: HashMap<i32, Option<String>> = HashMap::new();
    let mut movie_cache: HashMap<i32, Option<String>> = HashMap::new();
    let mut result = BackfillResult::default();
    info!(
        "IMDb backfill started: {} Series candidate(s), {} movie candidate(s)",
        series_ids.len(),
        movie_ids.len()
    );
    for id in series_ids {
        result.series_scanned += 1;
        let outcome: Result<RowAction, String> = async {
            let tmdb_id = read_series_tmdb_if_imdb_blank(&state.video_db, id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(tmdb_id) = tmdb_id.filter(|v| *v > 0) else {
                return Ok(RowAction::NoImdb);
            };
            let tmdb_id_i32 = tmdb_id as i32;
            let resolved = match series_cache.get(&tmdb_id_i32) {
                Some(cached) => cached.clone(),
                None => {
                    tokio::time::sleep(Duration::from_millis(NETWORK_PAUSE_MS)).await;
                    let resolved = tmdb_client::fetch_imdb_id_from_tmdb(state, tmdb_id, true).await;
                    series_cache.insert(tmdb_id_i32, resolved.clone());
                    resolved
                }
            };
            let Some(imdb_id) = resolved else {
                return Ok(RowAction::NoImdb);
            };
            let applied = apply_series_imdb_id(&state.video_db, id, &imdb_id)
                .await
                .map_err(|e| e.to_string())?;
            if applied {
                debug!(
                    "IMDb backfill: Series id={} tmdbId={} -> imdbId={}",
                    id, tmdb_id, imdb_id
                );
                Ok(RowAction::Updated)
            } else {
                debug!(
                    "IMDb backfill: Series id={} already had an imdbId, left untouched",
                    id
                );
                Ok(RowAction::AlreadyHad)
            }
        }
        .await;
        match outcome {
            Ok(RowAction::Updated) => result.series_updated += 1,
            Ok(RowAction::NoImdb) => result.series_no_imdb += 1,
            Ok(RowAction::AlreadyHad) => {}
            Err(e) => {
                result.failed += 1;
                error!("IMDb backfill failed for Series id={}: {}", id, e);
            }
        }
    }
    for id in movie_ids {
        result.movies_scanned += 1;
        let outcome: Result<RowAction, String> = async {
            let raw = read_movie_tmdb_if_imdb_blank(&state.video_db, id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(raw) = raw.filter(|v| !v.trim().is_empty()) else {
                return Ok(RowAction::NoImdb);
            };
            let Ok(tmdb_id) = raw.trim().parse::<i32>() else {
                debug!(
                    "IMDb backfill: skipping movie id={} with non-numeric tmdbId '{}'",
                    id, raw
                );
                return Ok(RowAction::NoImdb);
            };
            if tmdb_id <= 0 {
                debug!(
                    "IMDb backfill: skipping movie id={} with invalid tmdbId {}",
                    id, tmdb_id
                );
                return Ok(RowAction::NoImdb);
            }
            let resolved = match movie_cache.get(&tmdb_id) {
                Some(cached) => cached.clone(),
                None => {
                    tokio::time::sleep(Duration::from_millis(NETWORK_PAUSE_MS)).await;
                    let resolved =
                        tmdb_client::fetch_imdb_id_from_tmdb(state, tmdb_id as i64, false).await;
                    movie_cache.insert(tmdb_id, resolved.clone());
                    resolved
                }
            };
            let Some(imdb_id) = resolved else {
                return Ok(RowAction::NoImdb);
            };
            let applied = apply_movie_imdb_id(&state.video_db, id, &imdb_id)
                .await
                .map_err(|e| e.to_string())?;
            if applied {
                debug!(
                    "IMDb backfill: movie id={} tmdbId={} -> imdbId={}",
                    id, tmdb_id, imdb_id
                );
                Ok(RowAction::Updated)
            } else {
                debug!(
                    "IMDb backfill: movie id={} already had an imdbId, left untouched",
                    id
                );
                Ok(RowAction::AlreadyHad)
            }
        }
        .await;
        match outcome {
            Ok(RowAction::Updated) => result.movies_updated += 1,
            Ok(RowAction::NoImdb) => result.movies_no_imdb += 1,
            Ok(RowAction::AlreadyHad) => {}
            Err(e) => {
                result.failed += 1;
                error!("IMDb backfill failed for movie id={}: {}", id, e);
            }
        }
    }
    info!(
        "IMDb backfill finished: series scanned={}, updated={}, no-imdb={}; movies scanned={}, updated={}, no-imdb={}; failed={}",
        result.series_scanned,
        result.series_updated,
        result.series_no_imdb,
        result.movies_scanned,
        result.movies_updated,
        result.movies_no_imdb,
        result.failed
    );
    result
}
