//! Background video metadata enrichment worker (port of
//! `Services/VideoEnrichmentWorker.java`).
//!
//! Four queues share a pool of async workers: full enrichment, genre-only
//! video sweeps, genre-only series sweeps and release-date backfill. Pool size
//! follows the tri-state `videoEnrichmentThreads` setting (-1 off, 0/null auto,
//! N manual) and can be reconfigured live.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jmedia_db::settings_repo;
use jmedia_db::video_repo::{self, SeriesRow};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::video_metadata;

const POLL_IDLE_MS: u64 = 100;

#[derive(Debug, Clone)]
pub struct EnrichmentProgress {
    pub pending: i64,
    pub processed: i64,
    pub failed: i64,
    pub enriched: i64,
    pub not_found: i64,
    pub queue_size: usize,
    pub running: bool,
}

#[derive(Debug, Clone)]
pub struct CategoryProgress {
    pub pending: i64,
    pub processed: i64,
    pub queue_size: usize,
    pub running: bool,
}

pub struct VideoEnrichmentWorker {
    is_running: AtomicBool,
    worker_pool_size: AtomicUsize,
    queue: Mutex<VecDeque<i64>>,
    category_queue: Mutex<VecDeque<i64>>,
    category_series_queue: Mutex<VecDeque<i64>>,
    release_date_queue: Mutex<VecDeque<i64>>,
    pending: AtomicI64,
    processed: AtomicI64,
    failed: AtomicI64,
    enriched: AtomicI64,
    not_found: AtomicI64,
    category_pending: AtomicI64,
    category_processed: AtomicI64,
    release_date_pending: AtomicI64,
    release_date_processed: AtomicI64,
    cancels: Mutex<Vec<CancellationToken>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for VideoEnrichmentWorker {
    fn default() -> Self {
        Self::new()
    }
}

fn lock_queue<'a>(
    queue: &'a Mutex<VecDeque<i64>>,
    name: &str,
) -> std::sync::MutexGuard<'a, VecDeque<i64>> {
    match queue.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!(
                "VideoEnrichmentWorker: {} queue mutex poisoned; recovering",
                name
            );
            poisoned.into_inner()
        }
    }
}

fn pop_queue(queue: &Mutex<VecDeque<i64>>, name: &str) -> Option<i64> {
    lock_queue(queue, name).pop_front()
}

fn push_queue(queue: &Mutex<VecDeque<i64>>, name: &str, id: i64) {
    lock_queue(queue, name).push_back(id);
}

impl VideoEnrichmentWorker {
    pub fn new() -> Self {
        Self {
            is_running: AtomicBool::new(false),
            worker_pool_size: AtomicUsize::new(0),
            queue: Mutex::new(VecDeque::new()),
            category_queue: Mutex::new(VecDeque::new()),
            category_series_queue: Mutex::new(VecDeque::new()),
            release_date_queue: Mutex::new(VecDeque::new()),
            pending: AtomicI64::new(0),
            processed: AtomicI64::new(0),
            failed: AtomicI64::new(0),
            enriched: AtomicI64::new(0),
            not_found: AtomicI64::new(0),
            category_pending: AtomicI64::new(0),
            category_processed: AtomicI64::new(0),
            release_date_pending: AtomicI64::new(0),
            release_date_processed: AtomicI64::new(0),
            cancels: Mutex::new(Vec::new()),
            handles: Mutex::new(Vec::new()),
        }
    }

    fn auto_io_threads() -> usize {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        (cores / 2).clamp(2, 8)
    }

    async fn resolve_worker_threads(state: &AppState) -> usize {
        let configured = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(s) => s.video_enrichment_threads,
            Err(e) => {
                warn!(
                    "Failed to read videoEnrichmentThreads setting, using default: {}",
                    e
                );
                None
            }
        };
        match configured {
            None | Some(0) => Self::auto_io_threads(),
            Some(n) if n < 0 => 0,
            Some(n) => n as usize,
        }
    }

    /// `VideoEnrichmentWorker.start`: claim the running flag and spawn the pool.
    pub async fn start(self: &Arc<Self>, state: &AppState) {
        if self
            .is_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let threads = Self::resolve_worker_threads(state).await;
        self.worker_pool_size.store(threads, Ordering::SeqCst);
        if threads > 0 {
            let mut cancels = Vec::with_capacity(threads);
            let mut handles = Vec::with_capacity(threads);
            for _ in 0..threads {
                let token = CancellationToken::new();
                let worker = Arc::clone(self);
                let worker_state = state.clone();
                let loop_token = token.clone();
                let handle = tokio::spawn(async move {
                    worker.run_loop(worker_state, loop_token).await;
                });
                cancels.push(token);
                handles.push(handle);
            }
            match self.cancels.lock() {
                Ok(mut g) => *g = cancels,
                Err(poisoned) => *poisoned.into_inner() = cancels,
            }
            match self.handles.lock() {
                Ok(mut g) => *g = handles,
                Err(poisoned) => *poisoned.into_inner() = handles,
            }
        } else {
            info!("VideoEnrichmentWorker: enrichment workers disabled in system settings");
        }
        info!(
            "VideoEnrichmentWorker started with {} virtual threads",
            threads
        );
    }

    pub async fn stop(&self) {
        if self
            .is_running
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let cancels = match self.cancels.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        for token in cancels {
            token.cancel();
        }
        let handles = match self.handles.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        for mut handle in handles {
            if tokio::time::timeout(Duration::from_secs(15), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        info!("VideoEnrichmentWorker stopped");
    }

    pub async fn reconfigure(self: &Arc<Self>, state: &AppState) {
        self.stop().await;
        self.start(state).await;
    }

    /// Startup hook: start the workers and schedule the delayed library sweeps
    /// (`VideoEnrichmentWorker.init` startup thread: 5 s delay, then unenriched
    /// videos, missing genres, missing release dates and series posters).
    pub async fn init_startup(self: &Arc<Self>, state: &AppState) {
        self.start(state).await;
        let worker = Arc::clone(self);
        let state_clone = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            worker.queue_all_unenriched(&state_clone).await;
            worker.queue_all_missing_genres(&state_clone).await;
            worker.queue_all_missing_release_dates(&state_clone).await;
            worker.backfill_series_posters(&state_clone).await;
        });
    }

    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::SeqCst)
    }

    pub fn is_enabled(&self) -> bool {
        self.worker_pool_size.load(Ordering::SeqCst) > 0
    }

    pub fn queue_size(&self) -> usize {
        lock_queue(&self.queue, "main").len()
    }

    pub fn progress(&self) -> EnrichmentProgress {
        EnrichmentProgress {
            pending: self.pending.load(Ordering::SeqCst),
            processed: self.processed.load(Ordering::SeqCst),
            failed: self.failed.load(Ordering::SeqCst),
            enriched: self.enriched.load(Ordering::SeqCst),
            not_found: self.not_found.load(Ordering::SeqCst),
            queue_size: self.queue_size(),
            running: self.is_running(),
        }
    }

    pub fn category_progress(&self) -> CategoryProgress {
        let queue_size = lock_queue(&self.category_queue, "category").len()
            + lock_queue(&self.category_series_queue, "category-series").len();
        CategoryProgress {
            pending: self.category_pending.load(Ordering::SeqCst),
            processed: self.category_processed.load(Ordering::SeqCst),
            queue_size,
            running: self.is_running(),
        }
    }

    pub fn queue_video(&self, video_id: i64) {
        if self.worker_pool_size.load(Ordering::SeqCst) == 0 {
            return;
        }
        push_queue(&self.queue, "main", video_id);
        self.pending.fetch_add(1, Ordering::SeqCst);
    }

    pub async fn queue_all_unenriched(&self, state: &AppState) {
        if self.worker_pool_size.load(Ordering::SeqCst) == 0 {
            debug!(
                "VideoEnrichmentWorker: enrichment disabled in system settings, skipping queue sweep"
            );
            return;
        }
        info!("VideoEnrichmentWorker: scanning library for unenriched videos...");
        let all_videos = match video_repo::list_all_videos(&state.video_db).await {
            Ok(v) => v,
            Err(e) => {
                error!(
                    "VideoEnrichmentWorker: failed to scan library for unenriched videos: {}",
                    e
                );
                return;
            }
        };
        let total = all_videos.len();
        let mut queued = 0usize;
        for video in &all_videos {
            if video_metadata::needs_enrichment(video) {
                push_queue(&self.queue, "main", video.id);
                queued += 1;
                self.pending.fetch_add(1, Ordering::SeqCst);
            }
        }
        info!(
            "VideoEnrichmentWorker: queued {}/{} videos for enrichment",
            queued, total
        );
    }

    pub async fn queue_all_missing_genres(&self, state: &AppState) -> i64 {
        if self.worker_pool_size.load(Ordering::SeqCst) == 0 {
            info!(
                "VideoEnrichmentWorker: enrichment disabled in system settings, skipping genre backfill"
            );
            return 0;
        }
        info!("VideoEnrichmentWorker: scanning library for videos missing genres...");
        let all_videos = match video_repo::list_all_videos(&state.video_db).await {
            Ok(v) => v,
            Err(e) => {
                error!(
                    "VideoEnrichmentWorker: failed to scan library for videos missing genres: {}",
                    e
                );
                return 0;
            }
        };
        let series_map: HashMap<i64, SeriesRow> =
            match video_repo::list_all_series(&state.video_db).await {
                Ok(list) => list.into_iter().map(|s| (s.id, s)).collect(),
                Err(e) => {
                    warn!(
                        "VideoEnrichmentWorker: could not load series for genre backfill: {}",
                        e
                    );
                    HashMap::new()
                }
            };
        let mut queued = 0i64;
        let mut episodes_scanned = 0usize;
        for video in &all_videos {
            if !video.is_active {
                continue;
            }
            let is_movie = video
                .video_type
                .as_deref()
                .map(|t| t.eq_ignore_ascii_case("movie"))
                .unwrap_or(false);
            if is_movie && video_metadata::needs_category_enrichment(video, None) {
                push_queue(&self.category_queue, "category", video.id);
                queued += 1;
                self.category_pending.fetch_add(1, Ordering::SeqCst);
            }
        }
        let mut seen_series: HashSet<i64> = HashSet::new();
        let mut series_queued = 0usize;
        for video in &all_videos {
            if !video.is_active || !video.is_episode() {
                continue;
            }
            episodes_scanned += 1;
            let series = video.series_id.and_then(|sid| series_map.get(&sid));
            if !video_metadata::needs_category_enrichment(video, series) {
                continue;
            }
            match video.series_id {
                None => {
                    push_queue(&self.category_queue, "category", video.id);
                    queued += 1;
                    self.category_pending.fetch_add(1, Ordering::SeqCst);
                }
                Some(sid) => {
                    if seen_series.insert(sid) {
                        push_queue(&self.category_series_queue, "category-series", sid);
                        series_queued += 1;
                        self.category_pending.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        info!(
            "VideoEnrichmentWorker: queued {} movies and {} series for genre backfill ({} episodes scanned)",
            queued, series_queued, episodes_scanned
        );
        queued + series_queued as i64
    }

    pub async fn queue_series_genres(&self, state: &AppState, series_title: Option<&str>) -> i64 {
        if self.worker_pool_size.load(Ordering::SeqCst) == 0 {
            info!(
                "VideoEnrichmentWorker: enrichment disabled in system settings, skipping series genre backfill"
            );
            return 0;
        }
        let Some(series_title) = series_title.filter(|s| !s.trim().is_empty()) else {
            warn!("VideoEnrichmentWorker: queueSeriesGenres called with blank seriesTitle");
            return 0;
        };
        match video_repo::find_series_by_title(&state.video_db, series_title).await {
            Ok(Some(series)) => {
                push_queue(&self.category_series_queue, "category-series", series.id);
                self.category_pending.fetch_add(1, Ordering::SeqCst);
                info!(
                    "VideoEnrichmentWorker: queued series '{}' for genre backfill",
                    series_title
                );
                return 1;
            }
            Ok(None) => {}
            Err(e) => {
                error!(
                    "VideoEnrichmentWorker: failed to look up series '{}' for genre backfill: {}",
                    series_title, e
                );
            }
        }
        info!(
            "VideoEnrichmentWorker: scanning series '{}' for episodes missing genres...",
            series_title
        );
        let episodes = match video_repo::list_all_videos(&state.video_db).await {
            Ok(list) => list
                .into_iter()
                .filter(|v| {
                    v.is_active && v.is_episode() && v.series_title.as_deref() == Some(series_title)
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                error!(
                    "VideoEnrichmentWorker: failed to scan series '{}' for episodes missing genres: {}",
                    series_title, e
                );
                return 0;
            }
        };
        let total = episodes.len();
        let mut queued = 0usize;
        for video in &episodes {
            if video_metadata::needs_category_enrichment(video, None) {
                push_queue(&self.category_queue, "category", video.id);
                queued += 1;
                self.category_pending.fetch_add(1, Ordering::SeqCst);
            }
        }
        info!(
            "VideoEnrichmentWorker: queued {}/{} episodes for genre backfill in series '{}'",
            queued, total, series_title
        );
        queued as i64
    }

    pub async fn queue_all_missing_release_dates(&self, state: &AppState) -> i64 {
        if self.worker_pool_size.load(Ordering::SeqCst) == 0 {
            info!(
                "VideoEnrichmentWorker: enrichment disabled in system settings, skipping release-date backfill"
            );
            return 0;
        }
        info!(
            "VideoEnrichmentWorker: scanning library for enriched movies missing release dates..."
        );
        let all_videos = match video_repo::list_all_videos(&state.video_db).await {
            Ok(v) => v,
            Err(e) => {
                error!(
                    "VideoEnrichmentWorker: failed to scan library for movies missing release dates: {}",
                    e
                );
                return 0;
            }
        };
        let mut queued = 0i64;
        for video in &all_videos {
            if !video.is_active {
                continue;
            }
            let is_movie = video
                .video_type
                .as_deref()
                .map(|t| t.eq_ignore_ascii_case("movie"))
                .unwrap_or(false);
            if !is_movie || video_metadata::blank_opt(&video.tmdb_id) {
                continue;
            }
            if !video_metadata::needs_release_date_enrichment(video) {
                continue;
            }
            push_queue(&self.release_date_queue, "release-date", video.id);
            queued += 1;
            self.release_date_pending.fetch_add(1, Ordering::SeqCst);
        }
        info!(
            "VideoEnrichmentWorker: queued {} movies for release-date backfill",
            queued
        );
        queued
    }

    pub async fn backfill_series_posters(&self, state: &AppState) {
        info!("VideoEnrichmentWorker: scanning library for series missing posters...");
        let all = match video_repo::list_all_series(&state.video_db).await {
            Ok(list) => list,
            Err(e) => {
                warn!(
                    "VideoEnrichmentWorker: series poster backfill failed: {}",
                    e
                );
                return;
            }
        };
        let mut fixed = 0i64;
        let mut scanned = 0i64;
        for series in &all {
            scanned += 1;
            if series
                .poster_path
                .as_deref()
                .map(|p| p.starts_with("http"))
                .unwrap_or(false)
            {
                continue;
            }
            if state
                .thumbs
                .find_series_image_file(series.id, "poster")
                .await
                .is_some()
            {
                continue;
            }
            if state
                .thumbs
                .ensure_series_media_images(state, series.id)
                .await
            {
                fixed += 1;
            }
        }
        info!(
            "VideoEnrichmentWorker: series poster backfill scanned {} series, fetched images for {}",
            scanned, fixed
        );
    }

    async fn run_loop(self: Arc<Self>, state: AppState, token: CancellationToken) {
        info!("VideoEnrichmentWorker queue worker started");
        while !token.is_cancelled() {
            if let Some(id) = pop_queue(&self.queue, "main") {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                self.process_video(&state, id).await;
                continue;
            }
            if let Some(id) = pop_queue(&self.category_queue, "category") {
                self.category_pending.fetch_sub(1, Ordering::SeqCst);
                self.process_category_video(&state, id).await;
                continue;
            }
            if let Some(id) = pop_queue(&self.category_series_queue, "category-series") {
                self.category_pending.fetch_sub(1, Ordering::SeqCst);
                self.process_category_series(&state, id).await;
                continue;
            }
            if let Some(id) = pop_queue(&self.release_date_queue, "release-date") {
                self.release_date_pending.fetch_sub(1, Ordering::SeqCst);
                self.process_release_date_video(&state, id).await;
                continue;
            }
            tokio::select! {
                _ = token.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(POLL_IDLE_MS)) => {}
            }
        }
        info!("VideoEnrichmentWorker queue worker stopped");
    }

    async fn process_video(&self, state: &AppState, video_id: i64) {
        let outcome: Result<(), String> = async {
            let video = video_repo::find_video(&state.video_db, video_id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(video) = video else {
                debug!(
                    "VideoEnrichmentWorker: video {} not found or inactive, skipping",
                    video_id
                );
                return Ok(());
            };
            if !video.is_active {
                debug!(
                    "VideoEnrichmentWorker: video {} not found or inactive, skipping",
                    video_id
                );
                return Ok(());
            }
            if !video_metadata::needs_enrichment(&video) {
                debug!(
                    "VideoEnrichmentWorker: video {} ({}) doesn't need enrichment, skipping",
                    video_id,
                    video.title.as_deref().unwrap_or("null")
                );
                return Ok(());
            }
            info!(
                "VideoEnrichmentWorker: enriching '{}' (id={}, type={})",
                video.title.as_deref().unwrap_or("null"),
                video_id,
                video.video_type.as_deref().unwrap_or("null")
            );
            video_metadata::fetch_and_enrich_metadata(state, video_id).await;
            let updated = video_repo::find_video(&state.video_db, video_id)
                .await
                .map_err(|e| e.to_string())?;
            let (has_tmdb, title) = match &updated {
                Some(v) => (
                    v.tmdb_id
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false),
                    v.title
                        .clone()
                        .or_else(|| video.title.clone())
                        .unwrap_or_default(),
                ),
                None => (false, video.title.clone().unwrap_or_default()),
            };
            if has_tmdb {
                self.enriched.fetch_add(1, Ordering::SeqCst);
            } else {
                self.not_found.fetch_add(1, Ordering::SeqCst);
            }
            self.processed.fetch_add(1, Ordering::SeqCst);
            info!(
                "VideoEnrichmentWorker: done for '{}' (total: {} enriched, {} not-found, {} failed)",
                title,
                self.enriched.load(Ordering::SeqCst),
                self.not_found.load(Ordering::SeqCst),
                self.failed.load(Ordering::SeqCst)
            );
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            self.failed.fetch_add(1, Ordering::SeqCst);
            error!(
                "VideoEnrichmentWorker: failed for video id={}: {}",
                video_id, e
            );
        }
    }

    async fn process_category_video(&self, state: &AppState, video_id: i64) {
        let outcome: Result<(), String> = async {
            let video = video_repo::find_video(&state.video_db, video_id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(video) = video.filter(|v| v.is_active) else {
                debug!(
                    "VideoEnrichmentWorker: category video {} not found or inactive, skipping",
                    video_id
                );
                return Ok(());
            };
            let series = match video.series_id {
                Some(sid) => video_repo::find_series(&state.video_db, sid)
                    .await
                    .map_err(|e| e.to_string())?,
                None => None,
            };
            if !video_metadata::needs_category_enrichment(&video, series.as_ref()) {
                debug!(
                    "VideoEnrichmentWorker: video {} ({}) already has genres, skipping",
                    video_id,
                    video.title.as_deref().unwrap_or("null")
                );
                return Ok(());
            }
            info!(
                "VideoEnrichmentWorker: enriching genres for '{}' (id={}, type={})",
                video.title.as_deref().unwrap_or("null"),
                video_id,
                video.video_type.as_deref().unwrap_or("null")
            );
            video_metadata::enrich_genres_only(state, video_id).await;
            let processed = self.category_processed.fetch_add(1, Ordering::SeqCst) + 1;
            info!(
                "VideoEnrichmentWorker: genre enrichment done for '{}' (category processed: {})",
                video.title.as_deref().unwrap_or("null"),
                processed
            );
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            error!(
                "VideoEnrichmentWorker: failed genre enrichment for video id={}: {}",
                video_id, e
            );
        }
    }

    async fn process_category_series(&self, state: &AppState, series_id: i64) {
        let outcome: Result<(), String> = async {
            let series = video_repo::find_series(&state.video_db, series_id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(series) = series else {
                debug!(
                    "VideoEnrichmentWorker: category series {} not found, skipping",
                    series_id
                );
                return Ok(());
            };
            if !video_metadata::json_list(&series.genres_json).is_empty() {
                let rows =
                    video_metadata::propagate_series_genres_to_episodes(state, series_id).await;
                let processed = self.category_processed.fetch_add(1, Ordering::SeqCst) + 1;
                info!(
                    "VideoEnrichmentWorker: propagated {} genre rows for series '{}' (category processed: {})",
                    rows, series.title, processed
                );
                return Ok(());
            }
            let episodes = video_repo::list_episodes_by_series_id(&state.video_db, series_id, None, 0)
                .await
                .map_err(|e| e.to_string())?;
            let mut first_missing: Option<i64> = None;
            for ep in &episodes {
                if video_metadata::needs_category_enrichment(ep, Some(&series)) {
                    first_missing = Some(ep.id);
                    break;
                }
            }
            let Some(first_missing) = first_missing else {
                self.category_processed.fetch_add(1, Ordering::SeqCst);
                debug!(
                    "VideoEnrichmentWorker: series '{}' needs no genre work, skipping",
                    series.title
                );
                return Ok(());
            };
            video_metadata::enrich_genres_only(state, first_missing).await;
            let reloaded = video_repo::find_series(&state.video_db, series_id)
                .await
                .map_err(|e| e.to_string())?;
            let has_genres = reloaded
                .as_ref()
                .map(|s| !video_metadata::json_list(&s.genres_json).is_empty())
                .unwrap_or(false);
            if has_genres {
                let before_increment = self.category_processed.load(Ordering::SeqCst);
                let rows =
                    video_metadata::propagate_series_genres_to_episodes(state, series_id).await;
                info!(
                    "VideoEnrichmentWorker: fetched genres for series '{}', propagated {} rows (category processed: {})",
                    series.title,
                    rows,
                    before_increment + 1
                );
            } else {
                warn!(
                    "VideoEnrichmentWorker: no genres found for series '{}', skipping its episodes",
                    series.title
                );
            }
            self.category_processed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            error!(
                "VideoEnrichmentWorker: failed genre enrichment for series id={}: {}",
                series_id, e
            );
        }
    }

    async fn process_release_date_video(&self, state: &AppState, video_id: i64) {
        let outcome: Result<(), String> = async {
            let video = video_repo::find_video(&state.video_db, video_id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(video) = video.filter(|v| v.is_active) else {
                debug!(
                    "VideoEnrichmentWorker: release-date video {} not found or inactive, skipping",
                    video_id
                );
                return Ok(());
            };
            if !video_metadata::needs_release_date_enrichment(&video) {
                debug!(
                    "VideoEnrichmentWorker: video {} ({}) already has a release date, skipping",
                    video_id,
                    video.title.as_deref().unwrap_or("null")
                );
                return Ok(());
            }
            info!(
                "VideoEnrichmentWorker: enriching release date for '{}' (id={}, type={})",
                video.title.as_deref().unwrap_or("null"),
                video_id,
                video.video_type.as_deref().unwrap_or("null")
            );
            video_metadata::enrich_release_date_only(state, video_id).await;
            let processed = self.release_date_processed.fetch_add(1, Ordering::SeqCst) + 1;
            info!(
                "VideoEnrichmentWorker: release-date enrichment done for '{}' (release-date processed: {})",
                video.title.as_deref().unwrap_or("null"),
                processed
            );
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            error!(
                "VideoEnrichmentWorker: failed release-date enrichment for video id={}: {}",
                video_id, e
            );
        }
    }
}
