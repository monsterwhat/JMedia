//! Background DJ enrichment service (port of `Services/DjEnrichmentService.java`).
//!
//! Two independent FIFO queues with separately sized worker pools resolved from
//! tri-state system settings (`-1 = off`, `0 = auto`, `N = manual`):
//! `metadataQueue` drives API enrichment (MusicBrainz/Deezer/TheAudioDB) and hands
//! songs that still need audio analysis to `analysisQueue`, which runs the beat
//! analyzer through `AudioAnalysisService::analyze_song_async`.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jmedia_db::music_repo::{self, SongRow};
use jmedia_db::settings_repo;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::AppState;
use crate::audio_analysis::{
    AnalysisStatus, auto_audio_analysis_threads_runtime, load_analysis_by_song, resolve_tri_state,
};

const POLL_TIMEOUT: Duration = Duration::from_secs(5);
const PAGE_SIZE: i64 = 500;
const ANA_PAGE_SIZE: i64 = 500;
const DEFAULT_STARTUP_DEFER_SECONDS: u64 = 60;
/// Soft cap so a runaway queue cannot grow without bound (Java uses an unbounded
/// `LinkedBlockingQueue`; 100k is effectively unbounded for a music library).
const MAX_QUEUE_DEPTH: usize = 100_000;

fn startup_defer_secs() -> u64 {
    for key in [
        "JMEDIA_DJ_ENRICHMENT_DEFER_SECS",
        "JMEDIA_STARTUP_DEFER_SECONDS",
    ] {
        if let Ok(raw) = std::env::var(key) {
            match raw.trim().parse::<i64>() {
                Ok(v) => return v.max(0) as u64,
                Err(_) => debug!("Ignoring invalid {} value '{}'", key, raw),
            }
        }
    }
    DEFAULT_STARTUP_DEFER_SECONDS
}

fn lock_queue<'a>(
    queue: &'a Mutex<VecDeque<i64>>,
    name: &str,
) -> std::sync::MutexGuard<'a, VecDeque<i64>> {
    match queue.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            warn!(
                "DjEnrichmentService: {} queue mutex poisoned; recovering",
                name
            );
            poisoned.into_inner()
        }
    }
}

#[derive(Debug, Clone)]
pub struct DjEnrichmentProgress {
    pub pending: i64,
    pub processed: i64,
    pub failed: i64,
    pub metadata_done: i64,
    pub analysis_done: i64,
    pub metadata_queue_size: usize,
    pub analysis_queue_size: usize,
    pub running: bool,
}

impl DjEnrichmentProgress {
    pub fn to_json(&self) -> Value {
        json!({
            "pending": self.pending,
            "processed": self.processed,
            "failed": self.failed,
            "metadataDone": self.metadata_done,
            "analysisDone": self.analysis_done,
            "metadataQueueSize": self.metadata_queue_size,
            "analysisQueueSize": self.analysis_queue_size,
            "running": self.running,
        })
    }
}

pub struct DjEnrichmentService {
    metadata_queue: Mutex<VecDeque<i64>>,
    analysis_queue: Mutex<VecDeque<i64>>,
    metadata_notify: tokio::sync::Notify,
    analysis_notify: tokio::sync::Notify,
    is_running: AtomicBool,
    metadata_pool_size: AtomicUsize,
    analysis_pool_size: AtomicUsize,
    pending: AtomicI64,
    processed: AtomicI64,
    failed: AtomicI64,
    metadata_done: AtomicI64,
    analysis_done: AtomicI64,
    cancels: Mutex<Vec<CancellationToken>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
    startup_started: AtomicBool,
}

impl DjEnrichmentService {
    pub fn new() -> Self {
        Self {
            metadata_queue: Mutex::new(VecDeque::new()),
            analysis_queue: Mutex::new(VecDeque::new()),
            metadata_notify: tokio::sync::Notify::new(),
            analysis_notify: tokio::sync::Notify::new(),
            is_running: AtomicBool::new(false),
            metadata_pool_size: AtomicUsize::new(0),
            analysis_pool_size: AtomicUsize::new(0),
            pending: AtomicI64::new(0),
            processed: AtomicI64::new(0),
            failed: AtomicI64::new(0),
            metadata_done: AtomicI64::new(0),
            analysis_done: AtomicI64::new(0),
            cancels: Mutex::new(Vec::new()),
            handles: Mutex::new(Vec::new()),
            startup_started: AtomicBool::new(false),
        }
    }

    // ------------------------------------------------------------- lifecycle

    async fn resolve_metadata_threads(&self, state: &AppState) -> usize {
        let configured = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.dj_enrichment_metadata_threads,
            Err(e) => {
                warn!(
                    "Failed to read djEnrichmentMetadataThreads setting, using default: {}",
                    e
                );
                None
            }
        };
        resolve_tri_state(configured, 1)
    }

    async fn resolve_analysis_threads(&self, state: &AppState) -> usize {
        let auto = auto_audio_analysis_threads_runtime().await;
        let configured = match settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        {
            Ok(settings) => settings.dj_enrichment_analysis_threads,
            Err(e) => {
                warn!(
                    "Failed to read djEnrichmentAnalysisThreads setting, using default: {}",
                    e
                );
                return auto;
            }
        };
        resolve_tri_state(configured, auto)
    }

    pub async fn start(self: &Arc<Self>, state: &AppState) {
        if self
            .is_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let metadata_size = self.resolve_metadata_threads(state).await;
        let analysis_size = self.resolve_analysis_threads(state).await;
        self.metadata_pool_size
            .store(metadata_size, Ordering::SeqCst);
        self.analysis_pool_size
            .store(analysis_size, Ordering::SeqCst);

        let mut cancels: Vec<CancellationToken> = Vec::new();
        let mut handles: Vec<JoinHandle<()>> = Vec::new();

        if metadata_size > 0 {
            for _ in 0..metadata_size {
                let token = CancellationToken::new();
                let worker = Arc::clone(self);
                let worker_state = state.clone();
                let loop_token = token.clone();
                let handle = tokio::spawn(async move {
                    worker.run_metadata_loop(worker_state, loop_token).await;
                });
                cancels.push(token);
                handles.push(handle);
            }
        } else {
            info!("DjEnrichmentService: metadata worker disabled in system settings");
        }

        if analysis_size > 0 {
            for _ in 0..analysis_size {
                let token = CancellationToken::new();
                let worker = Arc::clone(self);
                let worker_state = state.clone();
                let loop_token = token.clone();
                let handle = tokio::spawn(async move {
                    worker.run_analysis_loop(worker_state, loop_token).await;
                });
                cancels.push(token);
                handles.push(handle);
            }
        } else {
            info!("DjEnrichmentService: analysis worker disabled in system settings");
        }

        {
            let mut guard = match self.cancels.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("DjEnrichmentService: cancel lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            *guard = cancels;
        }
        {
            let mut guard = match self.handles.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("DjEnrichmentService: handle lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            *guard = handles;
        }
        info!(
            "DjEnrichmentService started — metadata={} threads, analysis={} threads",
            metadata_size, analysis_size
        );
    }

    pub async fn reconfigure(self: &Arc<Self>, state: &AppState) {
        self.stop().await;
        self.start(state).await;
    }

    pub async fn stop(&self) {
        if self
            .is_running
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let cancels = {
            let mut guard = match self.cancels.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("DjEnrichmentService: cancel lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            std::mem::take(&mut *guard)
        };
        for token in cancels {
            token.cancel();
        }
        self.metadata_notify.notify_waiters();
        self.analysis_notify.notify_waiters();
        let handles = {
            let mut guard = match self.handles.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    warn!("DjEnrichmentService: handle lock poisoned; recovering");
                    poisoned.into_inner()
                }
            };
            std::mem::take(&mut *guard)
        };
        for mut handle in handles {
            if tokio::time::timeout(Duration::from_secs(10), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        info!("DjEnrichmentService stopped");
    }

    /// Startup hook: start the worker pools and schedule the delayed library
    /// sweep (`DjEnrichmentService.init`).
    pub async fn init_startup(self: &Arc<Self>, state: &AppState) {
        self.start(state).await;
        if self
            .startup_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let worker = Arc::clone(self);
        let startup_state = state.clone();
        tokio::spawn(async move {
            let defer_secs = startup_defer_secs();
            if defer_secs > 0 {
                tokio::time::sleep(Duration::from_secs(defer_secs)).await;
            }
            worker.queue_all_unenriched(&startup_state).await;
        });
    }

    // ------------------------------------------------------------- queues

    fn offer_queue_raw(&self, metadata: bool, song_id: i64) -> bool {
        let (queue, name) = if metadata {
            (&self.metadata_queue, "metadata")
        } else {
            (&self.analysis_queue, "analysis")
        };
        {
            let mut guard = lock_queue(queue, name);
            if guard.len() >= MAX_QUEUE_DEPTH {
                drop(guard);
                warn!(
                    "DjEnrichmentService: {} queue full ({} entries), dropping song {}",
                    name, MAX_QUEUE_DEPTH, song_id
                );
                return false;
            }
            guard.push_back(song_id);
        }
        if metadata {
            self.metadata_notify.notify_one();
        } else {
            self.analysis_notify.notify_one();
        }
        true
    }

    fn pop_queue(&self, metadata: bool) -> Option<i64> {
        let (queue, name) = if metadata {
            (&self.metadata_queue, "metadata")
        } else {
            (&self.analysis_queue, "analysis")
        };
        lock_queue(queue, name).pop_front()
    }

    fn queue_len(queue: &Mutex<VecDeque<i64>>, name: &str) -> usize {
        lock_queue(queue, name).len()
    }

    pub fn queue_song(&self, song_id: i64) {
        if !self.offer_queue_raw(true, song_id) {
            return;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        debug!(
            "DjEnrichmentService: queued song {} for metadata (metadata queue: {}, analysis queue: {})",
            song_id,
            Self::queue_len(&self.metadata_queue, "metadata"),
            Self::queue_len(&self.analysis_queue, "analysis")
        );
    }

    /// Queue only when the song actually needs metadata or analysis work.
    pub async fn queue_song_if_needed(
        &self,
        state: &AppState,
        song: &SongRow,
    ) -> Result<bool, String> {
        if song.id <= 0 {
            return Ok(false);
        }
        if needs_metadata(song) || needs_analysis(&state.music_db, song.id).await? {
            self.queue_song(song.id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// `queueAllUnenriched`: metadata-first pass, then the extra phase for
    /// metadata-complete songs that have no `song_analysis` row.
    pub async fn queue_all_unenriched(&self, state: &AppState) {
        info!("DjEnrichmentService: scanning library for unenriched songs...");
        if let Err(e) = self.queue_all_unenriched_inner(state).await {
            error!(
                "DjEnrichmentService: failed to scan library for unenriched songs: {}",
                e
            );
        }
    }

    async fn queue_all_unenriched_inner(&self, state: &AppState) -> Result<(), String> {
        let mut total_scanned = 0i64;
        let mut metadata_queued = 0i64;
        let mut analysis_queued = 0i64;
        let mut queued_ids: HashSet<i64> = HashSet::new();
        let analysis_enabled = self.analysis_pool_size.load(Ordering::SeqCst) > 0;

        let mut last_id = 0i64;
        loop {
            let page = music_repo::list_songs_after_id(&state.music_db, last_id, PAGE_SIZE)
                .await
                .map_err(|e| e.to_string())?;
            if page.is_empty() {
                break;
            }
            let page_len = page.len();
            total_scanned += page_len as i64;
            for song in &page {
                if song.id > last_id {
                    last_id = song.id;
                }
                let needs_meta = needs_metadata(song);
                let needs_ana = needs_analysis(&state.music_db, song.id).await?;
                if !needs_meta && !needs_ana {
                    continue;
                }
                if needs_meta {
                    if queued_ids.insert(song.id) {
                        if self.offer_queue_raw(true, song.id) {
                            metadata_queued += 1;
                        } else {
                            queued_ids.remove(&song.id);
                        }
                    }
                } else if needs_ana
                    && analysis_enabled
                    && queued_ids.insert(song.id)
                    && self.offer_queue_raw(false, song.id)
                {
                    analysis_queued += 1;
                }
            }
            if page_len < PAGE_SIZE as usize {
                break;
            }
        }

        self.pending
            .fetch_add(metadata_queued + analysis_queued, Ordering::SeqCst);

        let mut extra_queued = 0i64;
        if analysis_enabled {
            let mut last_ana_id = 0i64;
            loop {
                let ana_ids: Vec<i64> = sqlx::query_scalar(
                    "SELECT s.id FROM song s \
                     WHERE s.id > ?1 \
                     AND (s.artwork_path IS NOT NULL OR s.genre IS NOT NULL OR s.bpm > 0) \
                     AND NOT EXISTS (SELECT sa.id FROM song_analysis sa WHERE sa.song_id = s.id) \
                     ORDER BY s.id LIMIT ?2",
                )
                .bind(last_ana_id)
                .bind(ANA_PAGE_SIZE)
                .fetch_all(&state.music_db)
                .await
                .map_err(|e| e.to_string())?;
                if ana_ids.is_empty() {
                    break;
                }
                let page_len = ana_ids.len();
                for id in ana_ids {
                    last_ana_id = id;
                    if !queued_ids.insert(id) {
                        continue;
                    }
                    if self.offer_queue_raw(false, id) {
                        extra_queued += 1;
                    }
                }
                if page_len < ANA_PAGE_SIZE as usize {
                    break;
                }
            }
        }
        if extra_queued > 0 {
            self.pending.fetch_add(extra_queued, Ordering::SeqCst);
            info!(
                "DjEnrichmentService: queued {} songs for analysis that already have metadata but no analysis row",
                extra_queued
            );
        }

        info!(
            "DjEnrichmentService: queued {} songs — {} for metadata, {} for analysis, {} metadata-complete (total library: {})",
            metadata_queued + analysis_queued + extra_queued,
            metadata_queued,
            analysis_queued,
            extra_queued,
            total_scanned
        );
        Ok(())
    }

    // ------------------------------------------------------------- workers

    async fn run_metadata_loop(self: Arc<Self>, state: AppState, token: CancellationToken) {
        info!("DjEnrichmentService metadata queue worker started");
        while !token.is_cancelled() && self.is_running.load(Ordering::SeqCst) {
            if let Some(song_id) = self.pop_queue(true) {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                if let Err(e) = self.process_metadata(&state, song_id).await {
                    self.failed.fetch_add(1, Ordering::SeqCst);
                    error!(
                        "DjEnrichmentService: metadata enrichment failed for song id={}: {}",
                        song_id, e
                    );
                }
                continue;
            }
            tokio::select! {
                _ = token.cancelled() => break,
                _ = self.metadata_notify.notified() => {}
                _ = tokio::time::sleep(POLL_TIMEOUT) => {}
            }
        }
        info!("DjEnrichmentService metadata queue worker stopped");
    }

    async fn run_analysis_loop(self: Arc<Self>, state: AppState, token: CancellationToken) {
        info!("DjEnrichmentService analysis queue worker started");
        while !token.is_cancelled() && self.is_running.load(Ordering::SeqCst) {
            if let Some(song_id) = self.pop_queue(false) {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                if let Err(e) = self.process_analysis(&state, song_id).await {
                    self.failed.fetch_add(1, Ordering::SeqCst);
                    error!(
                        "DjEnrichmentService: analysis failed for song id={}: {}",
                        song_id, e
                    );
                }
                continue;
            }
            tokio::select! {
                _ = token.cancelled() => break,
                _ = self.analysis_notify.notified() => {}
                _ = tokio::time::sleep(POLL_TIMEOUT) => {}
            }
        }
        info!("DjEnrichmentService analysis queue worker stopped");
    }

    async fn process_metadata(&self, state: &AppState, song_id: i64) -> Result<(), String> {
        let song = music_repo::find_song(&state.music_db, song_id)
            .await
            .map_err(|e| e.to_string())?;
        let Some(song) = song else {
            debug!(
                "DjEnrichmentService: song {} not found, skipping metadata",
                song_id
            );
            return Ok(());
        };

        let title = song.title.clone().unwrap_or_else(|| "null".to_string());
        let artist = song.artist.clone().unwrap_or_else(|| "null".to_string());
        info!(
            "DjEnrichmentService [metadata]: '{}' by {} (id={}) — artwork={}, genre={}, bpm={}",
            title,
            artist,
            song_id,
            artwork_label(&song),
            genre_label(&song),
            bpm_label(&song)
        );

        if needs_metadata(&song) {
            let settings = settings_repo::get_or_create_settings(
                &state.settings,
                &state.config.default_music_path,
                &state.config.default_video_path,
            )
            .await
            .map_err(|e| e.to_string())?;
            let artwork_dir = state.config.home_dir.join("artwork");
            state
                .music_enrichment
                .enrich_song(&state.music_db, &artwork_dir, &settings, song_id, false)
                .await;
        } else {
            info!(
                "DjEnrichmentService [metadata]: '{}' already has artwork+genre+bpm, skipping API enrichment",
                title
            );
        }

        let refreshed = music_repo::find_song(&state.music_db, song_id)
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or(song);
        info!(
            "DjEnrichmentService [metadata]: done for '{}' — artwork={}, genre={}, bpm={}",
            title,
            artwork_label(&refreshed),
            genre_label(&refreshed),
            bpm_label(&refreshed)
        );

        self.metadata_done.fetch_add(1, Ordering::SeqCst);

        if needs_analysis(&state.music_db, song_id).await? {
            if self.analysis_pool_size.load(Ordering::SeqCst) > 0 {
                self.pending.fetch_add(1, Ordering::SeqCst);
                if self.offer_queue_raw(false, song_id) {
                    debug!(
                        "DjEnrichmentService [metadata]: '{}' queued for analysis",
                        title
                    );
                } else {
                    self.pending.fetch_sub(1, Ordering::SeqCst);
                }
            } else {
                self.processed.fetch_add(1, Ordering::SeqCst);
                debug!(
                    "DjEnrichmentService [metadata]: '{}' needs analysis but analysis worker is disabled",
                    title
                );
            }
        } else {
            let processed = self.processed.fetch_add(1, Ordering::SeqCst) + 1;
            let failed = self.failed.load(Ordering::SeqCst);
            info!(
                "DjEnrichmentService: '{}' already analyzed, skipping analysis ({}/{} processed)",
                title,
                processed,
                processed + failed
            );
        }
        Ok(())
    }

    async fn process_analysis(&self, state: &AppState, song_id: i64) -> Result<(), String> {
        let song = music_repo::find_song(&state.music_db, song_id)
            .await
            .map_err(|e| e.to_string())?;
        let Some(song) = song else {
            debug!(
                "DjEnrichmentService: song {} not found, skipping analysis",
                song_id
            );
            return Ok(());
        };
        let title = song.title.clone().unwrap_or_else(|| "null".to_string());
        info!(
            "DjEnrichmentService [analysis]: '{}' — starting audio analysis",
            title
        );

        let result = state
            .audio_analysis
            .analyze_song_async(state, song_id)
            .await;
        let analysis = if result.is_some() {
            load_analysis_by_song(&state.music_db, song_id)
                .await
                .map_err(|e| e.to_string())?
        } else {
            None
        };
        if let Some(analysis) = analysis {
            match analysis.status {
                AnalysisStatus::Completed => {
                    self.analysis_done.fetch_add(1, Ordering::SeqCst);
                    let beat_count = analysis.beat_count.unwrap_or(0);
                    if beat_count > 0 {
                        let bpm = analysis
                            .average_bpm
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "null".to_string());
                        info!(
                            "DjEnrichmentService [analysis]: done for '{}' — {} beats, BPM: {}",
                            title, beat_count, bpm
                        );
                    } else {
                        info!(
                            "DjEnrichmentService [analysis]: done for '{}' — no beats detected (non-percussive?)",
                            title
                        );
                    }
                }
                AnalysisStatus::Failed => {
                    warn!(
                        "DjEnrichmentService [analysis]: failed for '{}': {}",
                        title,
                        analysis.error_message.as_deref().unwrap_or("null")
                    );
                }
                AnalysisStatus::Pending | AnalysisStatus::Processing => {}
            }
        }

        let processed = self.processed.fetch_add(1, Ordering::SeqCst) + 1;
        let failed = self.failed.load(Ordering::SeqCst);
        info!(
            "DjEnrichmentService: finished '{}' ({}/{} processed, {} failed)",
            title,
            processed,
            processed + failed,
            failed
        );
        Ok(())
    }

    // ------------------------------------------------------------- progress

    pub fn progress(&self) -> DjEnrichmentProgress {
        DjEnrichmentProgress {
            pending: self.pending.load(Ordering::SeqCst),
            processed: self.processed.load(Ordering::SeqCst),
            failed: self.failed.load(Ordering::SeqCst),
            metadata_done: self.metadata_done.load(Ordering::SeqCst),
            analysis_done: self.analysis_done.load(Ordering::SeqCst),
            metadata_queue_size: Self::queue_len(&self.metadata_queue, "metadata"),
            analysis_queue_size: Self::queue_len(&self.analysis_queue, "analysis"),
            running: self.is_running.load(Ordering::SeqCst),
        }
    }

    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::SeqCst)
    }

    pub fn queue_size(&self) -> usize {
        Self::queue_len(&self.metadata_queue, "metadata")
            + Self::queue_len(&self.analysis_queue, "analysis")
    }
}

impl Default for DjEnrichmentService {
    fn default() -> Self {
        Self::new()
    }
}

fn needs_metadata(song: &SongRow) -> bool {
    !song.has_artwork() || song.genre.is_none()
}

fn analysis_needs_work(row: Option<(&str, Option<i64>, Option<f64>)>) -> bool {
    match row {
        None => true,
        Some((status, beat_count, average_bpm)) => {
            if status == AnalysisStatus::Processing.as_str() {
                return false;
            }
            status != AnalysisStatus::Completed.as_str()
                || beat_count.is_none()
                || average_bpm.is_none()
        }
    }
}

async fn needs_analysis(pool: &SqlitePool, song_id: i64) -> Result<bool, String> {
    let row = sqlx::query_as::<_, (String, Option<i64>, Option<f64>)>(
        "SELECT status, beat_count, average_bpm FROM song_analysis \
         WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(analysis_needs_work(row.as_ref().map(
        |(status, beat_count, average_bpm)| (status.as_str(), *beat_count, *average_bpm),
    )))
}

fn artwork_label(song: &SongRow) -> &'static str {
    if song.has_artwork() {
        "present"
    } else {
        "missing"
    }
}

fn genre_label(song: &SongRow) -> String {
    match song.genre.as_deref() {
        Some(genre) => genre.to_string(),
        None => "missing".to_string(),
    }
}

fn bpm_label(song: &SongRow) -> String {
    if song.bpm > 0 {
        song.bpm.to_string()
    } else {
        "missing".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_metadata_only_checks_artwork_and_genre_presence() {
        let mut song = SongRow::default();
        assert!(needs_metadata(&song));
        song.artwork_path = Some("art.jpg".to_string());
        assert!(needs_metadata(&song));
        song.genre = Some("".to_string());
        assert!(!needs_metadata(&song));
        song.genre = None;
        song.artwork_path = None;
        assert!(needs_metadata(&song));
    }

    #[test]
    fn analysis_need_rules_match_java() {
        assert!(analysis_needs_work(None));
        assert!(!analysis_needs_work(Some(("PROCESSING", None, None))));
        assert!(analysis_needs_work(Some(("PENDING", Some(4), Some(120.0)))));
        assert!(analysis_needs_work(Some(("COMPLETED", None, Some(120.0)))));
        assert!(analysis_needs_work(Some(("COMPLETED", Some(4), None))));
        assert!(!analysis_needs_work(Some((
            "COMPLETED",
            Some(0),
            Some(0.0)
        ))));
        assert!(analysis_needs_work(Some(("FAILED", Some(4), Some(120.0)))));
    }

    #[test]
    fn progress_json_uses_java_field_names() {
        let progress = DjEnrichmentProgress {
            pending: 3,
            processed: 5,
            failed: 1,
            metadata_done: 4,
            analysis_done: 2,
            metadata_queue_size: 2,
            analysis_queue_size: 1,
            running: true,
        };
        let value = progress.to_json();
        let obj = value.as_object().expect("object");
        for key in [
            "pending",
            "processed",
            "failed",
            "metadataDone",
            "analysisDone",
            "metadataQueueSize",
            "analysisQueueSize",
            "running",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        assert_eq!(value["metadataDone"], 4);
        assert_eq!(value["analysisQueueSize"], 1);
        assert_eq!(value["running"], true);
    }

    #[test]
    fn labels_match_java_log_formatting() {
        let mut song = SongRow::default();
        assert_eq!(artwork_label(&song), "missing");
        assert_eq!(genre_label(&song), "missing");
        assert_eq!(bpm_label(&song), "missing");
        song.artwork_path = Some("cover.png".to_string());
        song.genre = Some("House".to_string());
        song.bpm = 128;
        assert_eq!(artwork_label(&song), "present");
        assert_eq!(genre_label(&song), "House");
        assert_eq!(bpm_label(&song), "128");
    }
}
