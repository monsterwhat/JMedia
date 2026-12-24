//! Import job orchestration (port of `Services/ImportService.java`).
//!
//! Runs the complete download/import pipeline: [`DownloadService`] downloads
//! media through yt-dlp/SpotDL, `process_download_result` resolves the created
//! files, scans them into the music database (tags/artwork/enrichment cache),
//! fuzzy-matches skipped songs, creates/updates the target playlist, queues
//! the first song when requested and broadcasts every Java progress message
//! (including `[IMPORT_FINISHED]`).
//!
//! Internal test seam: `JMEDIA_IMPORT_TEST_DELAY_MS` delays the background job
//! after its start broadcast so in-progress state / cancellation can be
//! smoke-tested deterministically. Tool command overrides / validation bypass
//! are documented in [`crate::download_service`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use jmedia_db::music_repo::{self, PlaylistRow, SongRow};
use jmedia_db::repo;
use jmedia_db::settings_repo::{self, SettingsRow};
use jmedia_music::{artwork, scanner, tags};
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::download_service::{
    self, DownloadResult, DownloadService, find_best_match, is_song_search_query,
};
use crate::installation::{ImportStatusHub, InstallationService};
use crate::music_controller::MusicHandle;
use crate::song_enrichment;

struct DownloadedFileResolution {
    java_exact_path: PathBuf,
    resolved_path: Option<PathBuf>,
}

/// Outcome of one candidate in a weekly background import batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchItemStatus {
    Imported,
    AlreadyExists,
    Failed,
}

#[derive(Debug, Clone)]
pub struct BatchItemResult {
    pub query: String,
    pub status: BatchItemStatus,
    pub song_id: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BatchImportResult {
    pub items: Vec<BatchItemResult>,
    pub imported: usize,
}

#[derive(Debug, Clone)]
pub enum BatchImportError {
    Busy,
    Failed(String),
}

pub struct ImportService {
    installation: Arc<InstallationService>,
    hub: Arc<ImportStatusHub>,
    download: Arc<DownloadService>,
    settings_db: SqlitePool,
    music_db: SqlitePool,
    music: MusicHandle,
    config: Arc<Config>,
    is_importing: AtomicBool,
    is_cancelled: AtomicBool,
    current_urls: Mutex<Vec<String>>,
}

impl ImportService {
    /// Construct the import service and its download service.
    ///
    /// Wiring (main.rs):
    /// ```ignore
    /// let import = Arc::new(ImportService::new(
    ///     installation.clone(),
    ///     settings.clone(),
    ///     music.clone(),
    ///     music_handle.clone(),
    ///     config.clone(),
    /// ));
    /// ```
    pub fn new(
        installation: Arc<InstallationService>,
        settings_db: SqlitePool,
        music_db: SqlitePool,
        music: MusicHandle,
        config: Arc<Config>,
    ) -> Self {
        let download = Arc::new(DownloadService::new(
            installation.clone(),
            settings_db.clone(),
            config.clone(),
        ));
        Self::with_download_service(download, installation, settings_db, music_db, music, config)
    }

    /// Construct with a pre-built shared [`DownloadService`].
    pub fn with_download_service(
        download: Arc<DownloadService>,
        installation: Arc<InstallationService>,
        settings_db: SqlitePool,
        music_db: SqlitePool,
        music: MusicHandle,
        config: Arc<Config>,
    ) -> Self {
        let hub = installation.hub().clone();
        Self {
            installation,
            hub,
            download,
            settings_db,
            music_db,
            music,
            config,
            is_importing: AtomicBool::new(false),
            is_cancelled: AtomicBool::new(false),
            current_urls: Mutex::new(Vec::new()),
        }
    }

    pub fn download_service(&self) -> &Arc<DownloadService> {
        &self.download
    }

    fn broadcast(&self, message: impl Into<String>, profile_id: Option<i64>) {
        self.hub.broadcast(profile_id, message);
    }

    pub fn is_importing(&self) -> bool {
        self.is_importing.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::Acquire)
    }

    /// `ImportService.getOutputCache` delegates to `DownloadService.getLastOutputCache`.
    pub fn get_output_cache(&self) -> String {
        self.download.get_last_output_cache()
    }

    pub async fn install_requirements(&self, profile_id: Option<i64>) -> Result<(), String> {
        self.installation.install_all_requirements(profile_id).await
    }

    pub fn cancel_import(&self) {
        if self.is_importing.load(Ordering::Acquire) {
            self.is_cancelled.store(true, Ordering::Release);
            self.replace_current_urls(Vec::new());
            self.download.cancel_download();
            debug!("Import cancelled by user");
            // Java broadcasts the cancel notice with a null profile id; the
            // socket's `sessionProfileId.equals(profileId)` filter drops it
            // (quirk preserved).
            self.broadcast("Import cancelled by user.\n", None);
        }
    }

    pub fn shutdown(&self) {
        self.download.shutdown();
    }

    fn replace_current_urls(&self, urls: Vec<String>) {
        let mut guard = match self.current_urls.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Import current-urls lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        *guard = urls;
    }

    fn current_urls_is_empty(&self) -> bool {
        let guard = match self.current_urls.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Import current-urls lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        guard.is_empty()
    }

    fn current_urls_len(&self) -> usize {
        let guard = match self.current_urls.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Import current-urls lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        guard.len()
    }

    fn current_url_at(&self, index: usize) -> Option<String> {
        let guard = match self.current_urls.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("Import current-urls lock was poisoned; recovering");
                poisoned.into_inner()
            }
        };
        guard.get(index).cloned()
    }

    async fn apply_test_delay(&self) {
        if let Ok(raw) = std::env::var("JMEDIA_IMPORT_TEST_DELAY_MS")
            && let Ok(ms) = raw.trim().parse::<u64>()
            && ms > 0
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }

    fn finish_import(&self, profile_id: Option<i64>) {
        self.is_importing.store(false, Ordering::Release);
        self.is_cancelled.store(false, Ordering::Release);
        self.broadcast("[IMPORT_FINISHED]", profile_id);
    }

    /// Background batch import used by the weekly auto-import job.
    ///
    /// Each query is downloaded through yt-dlp only. Already-owned songs are
    /// skipped, failed downloads are recorded, and the loop stops as soon as
    /// `target_imports` new songs have been added to the library. Nothing is
    /// added to a playlist or the playback queue.
    pub async fn import_youtube_candidates(
        &self,
        queries: Vec<String>,
        target_imports: usize,
        profile_id: Option<i64>,
    ) -> Result<BatchImportResult, BatchImportError> {
        if target_imports == 0 || queries.is_empty() {
            return Ok(BatchImportResult::default());
        }
        if self
            .is_importing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(BatchImportError::Busy);
        }
        self.is_cancelled.store(false, Ordering::Release);
        self.download.reset_cancelled();
        self.replace_current_urls(queries.clone());

        let result = self
            .import_youtube_candidates_inner(&queries, target_imports, profile_id)
            .await;

        self.replace_current_urls(Vec::new());
        self.finish_import(profile_id);
        result.map_err(BatchImportError::Failed)
    }

    async fn import_youtube_candidates_inner(
        &self,
        queries: &[String],
        target_imports: usize,
        profile_id: Option<i64>,
    ) -> Result<BatchImportResult, String> {
        let settings = self.load_settings().await?;
        let library_root = self.library_root_from_settings(&settings);
        let download_path = library_root.join("import");
        tokio::fs::create_dir_all(&download_path)
            .await
            .map_err(|e| format!("Could not create import folder: {e}"))?;

        self.broadcast(
            format!(
                "Starting weekly import: up to {target_imports} new song(s) from {} candidate(s).\n",
                queries.len()
            ),
            profile_id,
        );

        let mut batch = BatchImportResult::default();
        for query in queries {
            if batch.imported >= target_imports {
                break;
            }
            if self.is_cancelled.load(Ordering::Acquire) {
                self.broadcast("Weekly import cancelled.\n", profile_id);
                break;
            }

            if let Some(existing) = self.find_existing_song(query).await {
                batch.items.push(BatchItemResult {
                    query: query.clone(),
                    status: BatchItemStatus::AlreadyExists,
                    song_id: Some(existing.id),
                    error: None,
                });
                continue;
            }

            self.broadcast(format!("Weekly import candidate: {query}\n"), profile_id);
            let download_result = self
                .download
                .download_youtube(query, None, None, None, &download_path, profile_id)
                .await;

            match download_result {
                Ok(download_result) => {
                    match self
                        .process_download_result(&download_result, &download_path, None, profile_id)
                        .await
                    {
                        Ok(songs) => {
                            let only_skipped_existing = download_result.downloaded_files.is_empty()
                                && !download_result.skipped_songs.is_empty();
                            match songs.first() {
                                Some(song) if only_skipped_existing => {
                                    batch.items.push(BatchItemResult {
                                        query: query.clone(),
                                        status: BatchItemStatus::AlreadyExists,
                                        song_id: Some(song.id),
                                        error: None,
                                    });
                                }
                                Some(song) => {
                                    batch.imported += 1;
                                    batch.items.push(BatchItemResult {
                                        query: query.clone(),
                                        status: BatchItemStatus::Imported,
                                        song_id: Some(song.id),
                                        error: None,
                                    });
                                }
                                None => {
                                    batch.items.push(BatchItemResult {
                                        query: query.clone(),
                                        status: BatchItemStatus::Failed,
                                        song_id: None,
                                        error: Some(
                                            "Download completed but no song was imported"
                                                .to_string(),
                                        ),
                                    });
                                }
                            }
                        }
                        Err(e) => {
                            batch.items.push(BatchItemResult {
                                query: query.clone(),
                                status: BatchItemStatus::Failed,
                                song_id: None,
                                error: Some(e),
                            });
                        }
                    }
                }
                Err(e) => {
                    batch.items.push(BatchItemResult {
                        query: query.clone(),
                        status: BatchItemStatus::Failed,
                        song_id: None,
                        error: Some(e),
                    });
                }
            }
        }

        self.broadcast(
            format!(
                "Weekly import finished: {} new song(s) imported from {} attempt(s).\n",
                batch.imported,
                batch.items.len()
            ),
            profile_id,
        );
        Ok(batch)
    }

    /// `ImportService.startDownload` (single URL / REST download endpoint).
    #[allow(clippy::too_many_arguments)]
    pub fn start_download(
        self: &Arc<Self>,
        url: &str,
        format: Option<String>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: Option<String>,
        playlist_name: Option<String>,
        queue_after_download: bool,
        profile_id: Option<i64>,
    ) {
        if self.is_importing.load(Ordering::Acquire) {
            warn!("An import is already in progress. Ignoring new request.");
            self.broadcast(
                "An import is already in progress. Please wait for it to complete.\n",
                profile_id,
            );
            return;
        }
        if self
            .is_importing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            debug!("Import request lost the startup race; ignoring");
            return;
        }
        self.is_cancelled.store(false, Ordering::Release);
        self.download.reset_cancelled();
        let service = Arc::clone(self);
        let url = url.to_string();
        tokio::spawn(async move {
            service
                .run_single_download(
                    url,
                    format,
                    download_threads,
                    search_threads,
                    download_path,
                    playlist_name,
                    queue_after_download,
                    profile_id,
                )
                .await;
            service.finish_import(profile_id);
        });
    }

    /// `ImportService.startDownloads` (WebSocket `start-import`).
    #[allow(clippy::too_many_arguments)]
    pub fn start_downloads(
        self: &Arc<Self>,
        urls: Vec<String>,
        format: Option<String>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: Option<String>,
        playlist_name: Option<String>,
        queue_after_download: bool,
        profile_id: Option<i64>,
    ) {
        if self.is_importing.load(Ordering::Acquire) {
            warn!("An import is already in progress. Ignoring new request.");
            self.broadcast(
                "An import is already in progress. Please wait for it to complete.\n",
                profile_id,
            );
            return;
        }
        if self
            .is_importing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            debug!("Import request lost the startup race; ignoring");
            return;
        }
        self.is_cancelled.store(false, Ordering::Release);
        self.download.reset_cancelled();
        let service = Arc::clone(self);
        tokio::spawn(async move {
            service
                .run_downloads(
                    urls,
                    format,
                    download_threads,
                    search_threads,
                    download_path,
                    playlist_name,
                    queue_after_download,
                    profile_id,
                )
                .await;
            service.finish_import(profile_id);
        });
    }

    async fn load_settings(&self) -> Result<SettingsRow, String> {
        settings_repo::get_or_create_settings(
            &self.settings_db,
            &self.config.default_music_path,
            &self.config.default_video_path,
        )
        .await
        .map_err(|e| {
            error!("Failed to load settings for import: {}", e);
            e.to_string()
        })
    }

    fn library_root_from_settings(&self, settings: &SettingsRow) -> PathBuf {
        let raw = settings
            .library_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.config.default_music_path.clone());
        absolutize(PathBuf::from(raw))
    }

    fn artwork_dir(&self) -> PathBuf {
        self.config.home_dir.join("artwork")
    }

    /// Java `DownloadService.download` calls `Paths.get(downloadPath)` directly:
    /// a missing/null value throws (the import loop broadcasts the error), while
    /// an empty string resolves against the process working directory.
    async fn resolve_download_path(&self, download_path: Option<&str>) -> Result<PathBuf, String> {
        match download_path {
            Some(raw) => Ok(absolutize(PathBuf::from(raw))),
            None => Err("downloadPath is required".to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_download(
        &self,
        url: String,
        format: Option<String>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: Option<String>,
        playlist_name: Option<String>,
        queue_after_download: bool,
        profile_id: Option<i64>,
    ) {
        self.broadcast("Starting new import process...\n", profile_id);
        self.apply_test_delay().await;
        if let Err(e) = self
            .run_single_download_inner(
                url,
                format,
                download_threads,
                search_threads,
                download_path,
                playlist_name,
                queue_after_download,
                profile_id,
            )
            .await
        {
            error!("An error occurred during the import process: {}", e);
            self.broadcast(format!("ERROR: {e}\n"), profile_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_download_inner(
        &self,
        url: String,
        format: Option<String>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: Option<String>,
        playlist_name: Option<String>,
        queue_after_download: bool,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        let resolved_path = self.resolve_download_path(download_path.as_deref()).await?;

        let download_result = self
            .download
            .download(
                &url,
                format.as_deref(),
                download_threads,
                search_threads,
                &resolved_path,
                profile_id,
            )
            .await?;

        let final_songs_for_playlist = self
            .process_download_result(
                &download_result,
                &resolved_path,
                format.as_deref(),
                profile_id,
            )
            .await?;

        if let Some(raw_name) = playlist_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        {
            self.broadcast(
                format!(
                    "Creating playlist '{raw_name}' with {} songs...\n",
                    final_songs_for_playlist.len()
                ),
                profile_id,
            );
            self.add_songs_to_playlist(raw_name, &final_songs_for_playlist, profile_id, &url)
                .await;
        } else {
            self.broadcast(
                "No playlist name provided, skipping playlist creation.\n",
                profile_id,
            );
        }

        if queue_after_download {
            self.add_song_to_queue(&final_songs_for_playlist, profile_id)
                .await;
        }

        self.broadcast("Import process fully completed.\n", profile_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_downloads(
        &self,
        urls: Vec<String>,
        format: Option<String>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: Option<String>,
        playlist_name: Option<String>,
        queue_after_download: bool,
        profile_id: Option<i64>,
    ) {
        self.replace_current_urls(urls.clone());
        self.broadcast(
            format!("Starting new import process for {} items...\n", urls.len()),
            profile_id,
        );
        self.apply_test_delay().await;
        if let Err(e) = self
            .run_downloads_inner(
                urls,
                format,
                download_threads,
                search_threads,
                download_path,
                playlist_name,
                queue_after_download,
                profile_id,
            )
            .await
        {
            error!("An error occurred during the import process: {}", e);
            self.broadcast(format!("ERROR: {e}\n"), profile_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_downloads_inner(
        &self,
        urls: Vec<String>,
        format: Option<String>,
        download_threads: Option<i64>,
        search_threads: Option<i64>,
        download_path: Option<String>,
        playlist_name: Option<String>,
        queue_after_download: bool,
        profile_id: Option<i64>,
    ) -> Result<(), String> {
        let resolved_path = self.resolve_download_path(download_path.as_deref()).await?;
        let mut all_songs_for_playlist: Vec<SongRow> = Vec::new();
        let mut index = 0usize;

        loop {
            if self.is_cancelled.load(Ordering::Acquire) || self.current_urls_is_empty() {
                self.broadcast("Import cancelled. Stopping...\n", profile_id);
                break;
            }
            let current_len = self.current_urls_len();
            if index >= current_len {
                break;
            }
            let Some(url) = self.current_url_at(index) else {
                break;
            };

            self.broadcast(
                format!(
                    "\n--- Processing item {} of {}: {} ---\n",
                    index + 1,
                    current_len,
                    url
                ),
                profile_id,
            );

            if current_len > 1
                && is_song_search_query(&url)
                && let Some(existing_song) = self.find_existing_song(&url).await
            {
                self.broadcast(
                    format!(
                        "⏭️ Song already exists in library: '{}' by '{}' - skipping download\n",
                        existing_song.title.as_deref().unwrap_or("null"),
                        existing_song.artist.as_deref().unwrap_or("null")
                    ),
                    profile_id,
                );
                all_songs_for_playlist.push(existing_song);
                index += 1;
                continue;
            }

            let item_result: Result<Vec<SongRow>, String> = async {
                let download_result = self
                    .download
                    .download(
                        &url,
                        format.as_deref(),
                        download_threads,
                        search_threads,
                        &resolved_path,
                        profile_id,
                    )
                    .await?;
                self.process_download_result(
                    &download_result,
                    &resolved_path,
                    format.as_deref(),
                    profile_id,
                )
                .await
            }
            .await;

            match item_result {
                Ok(songs_for_this_url) => {
                    let count = songs_for_this_url.len();
                    all_songs_for_playlist.extend(songs_for_this_url);
                    self.broadcast(
                        format!(
                            "Completed item {} of {}. Found {} songs.\n",
                            index + 1,
                            current_len,
                            count
                        ),
                        profile_id,
                    );
                    if self.is_cancelled.load(Ordering::Acquire) || self.current_urls_is_empty() {
                        self.broadcast("Import cancelled. Stopping...\n", profile_id);
                        break;
                    }
                }
                Err(e) => {
                    error!(
                        "Error processing item {} of {}: {}",
                        index + 1,
                        current_len,
                        download_service::redact_url_for_log(&url)
                    );
                    self.broadcast(format!("ERROR processing '{url}': {e}\n"), profile_id);

                    if current_len > 1 && is_song_search_query(&url) {
                        let is_likely_youtube_exhausted = e
                            .contains("All 3 YouTube retries failed")
                            || e.contains("YouTube retry wait interrupted")
                            || (e.contains("download process exited with error code")
                                && e.contains("YouTube"));
                        if is_likely_youtube_exhausted {
                            self.broadcast(
                                "⚠️ YouTube retries exhausted for this song. Skipping and continuing with next item...\n",
                                profile_id,
                            );
                        } else {
                            self.broadcast(
                                format!("⚠️ Skipping this song due to error: {e}\n"),
                                profile_id,
                            );
                        }
                    } else {
                        self.broadcast("Continuing with next item...\n", profile_id);
                    }
                }
            }
            index += 1;
        }

        self.broadcast("\n=== Summary ===\n", profile_id);
        self.broadcast(
            format!(
                "Processed {} items. Found {} total songs.\n",
                self.current_urls_len(),
                all_songs_for_playlist.len()
            ),
            profile_id,
        );

        if let Some(raw_name) = playlist_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        {
            self.broadcast(
                format!(
                    "Creating playlist '{raw_name}' with {} songs...\n",
                    all_songs_for_playlist.len()
                ),
                profile_id,
            );
            let original_url = format!("Song List: {}", urls.join(", "));
            self.add_songs_to_playlist(
                raw_name,
                &all_songs_for_playlist,
                profile_id,
                &original_url,
            )
            .await;
        } else {
            self.broadcast(
                "No playlist name provided, skipping playlist creation.\n",
                profile_id,
            );
        }

        if queue_after_download && !all_songs_for_playlist.is_empty() {
            self.add_song_to_queue(&all_songs_for_playlist, profile_id)
                .await;
        }

        self.broadcast("Import process fully completed.\n", profile_id);
        Ok(())
    }

    fn parse_song_query(query: &str) -> Option<(String, String)> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.find(" - ") {
            Some(index) => Some((
                trimmed[..index].trim().to_string(),
                trimmed[index + 3..].trim().to_string(),
            )),
            None => Some(("Unknown Artist".to_string(), trimmed.to_string())),
        }
    }

    async fn find_existing_song(&self, query: &str) -> Option<SongRow> {
        let (search_artist, search_title) = Self::parse_song_query(query)?;

        match music_repo::find_by_title_and_artist(&self.music_db, &search_title, &search_artist)
            .await
        {
            Ok(Some(song)) => return Some(song),
            Ok(None) => {}
            Err(e) => warn!(
                "findByTitleAndArtist failed for '{}' by '{}': {}",
                search_title, search_artist, e
            ),
        }

        let all_songs = match music_repo::find_all_songs(&self.music_db).await {
            Ok(songs) => songs,
            Err(e) => {
                error!("Failed to load songs for existing-song matching: {}", e);
                return None;
            }
        };
        find_best_match(Some(&search_artist), Some(&search_title), &all_songs).cloned()
    }

    async fn resolve_downloaded_files(
        &self,
        download_result: &DownloadResult,
        download_path: &Path,
        file_extension: &str,
    ) -> Vec<DownloadedFileResolution> {
        let canonical_root = tokio::fs::canonicalize(download_path).await.ok();
        let mut resolutions = Vec::with_capacity(download_result.downloaded_files.len());
        for (index, sanitized) in download_result.downloaded_files.iter().enumerate() {
            // Java `processDownloadResult` only checks
            // `normalizedDownloadPath.resolve(filename + fileExtension)` where
            // `filename` is already `sanitizeFilename`-processed.
            let java_exact_path = download_path.join(format!("{sanitized}{file_extension}"));
            let mut resolved_path = match tokio::fs::metadata(&java_exact_path).await {
                Ok(meta) if meta.is_file() => Some(java_exact_path.clone()),
                Ok(_) => None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    debug!(
                        "Could not read metadata for downloaded file '{}': {}",
                        java_exact_path.display(),
                        e
                    );
                    None
                }
            };

            // Modern yt-dlp reports the real destination path (including its
            // extension). Prefer that exact path when it resolves inside the
            // import directory; the historical sanitized-name branch above is
            // kept for SpotDL/legacy formats.
            if resolved_path.is_none()
                && let Some(raw) = download_result.raw_downloaded_files.get(index)
            {
                let raw_trimmed = raw.trim();
                if !raw_trimmed.is_empty() {
                    let raw_candidate = if Path::new(raw_trimmed).is_absolute() {
                        PathBuf::from(raw_trimmed)
                    } else {
                        download_path.join(raw_trimmed)
                    };
                    let inside_root = match (
                        &canonical_root,
                        tokio::fs::canonicalize(&raw_candidate).await,
                    ) {
                        (Some(root), Ok(canonical)) => {
                            let ok = canonical.starts_with(root);
                            if ok { Some(canonical) } else { None }
                        }
                        _ => None,
                    };
                    if inside_root.is_some() {
                        resolved_path = Some(raw_candidate);
                    }
                }
            }

            if resolved_path.is_none() {
                debug!(
                    "Downloaded file could not be resolved on disk: {}",
                    sanitized
                );
            }
            resolutions.push(DownloadedFileResolution {
                java_exact_path,
                resolved_path,
            });
        }
        resolutions
    }

    async fn process_download_result(
        &self,
        download_result: &DownloadResult,
        download_path: &Path,
        format: Option<&str>,
        profile_id: Option<i64>,
    ) -> Result<Vec<SongRow>, String> {
        let settings = self.load_settings().await?;
        let base_music_folder = self.library_root_from_settings(&settings);
        let normalized_download_path = absolutize(download_path.to_path_buf());

        let file_extension = format!(
            ".{}",
            format.filter(|value| !value.is_empty()).unwrap_or("mp3")
        );

        let resolutions = self
            .resolve_downloaded_files(download_result, &normalized_download_path, &file_extension)
            .await;

        let mut actually_downloaded_paths: Vec<PathBuf> = Vec::new();
        let mut actually_skipped_count = 0usize;
        for resolution in &resolutions {
            match &resolution.resolved_path {
                Some(path) => actually_downloaded_paths.push(path.clone()),
                None => actually_skipped_count += 1,
            }
        }

        if !actually_downloaded_paths.is_empty() {
            self.broadcast(
                format!(
                    "Download completed successfully. Found {} new files downloaded, {} files were already available.\n",
                    actually_downloaded_paths.len(),
                    actually_skipped_count
                ),
                profile_id,
            );
        } else {
            self.broadcast(
                format!(
                    "Download completed successfully. All {} files were already available locally.\n",
                    download_result.downloaded_files.len()
                ),
                profile_id,
            );
        }

        let mut newly_added_songs: Vec<SongRow> = Vec::new();
        if !actually_downloaded_paths.is_empty() {
            self.broadcast(
                "Download completed successfully. Triggering targeted scan for downloaded files...\n",
                profile_id,
            );
            match self
                .scan_specific_files(&actually_downloaded_paths, &base_music_folder)
                .await
            {
                Ok(songs) => {
                    self.broadcast(
                        format!(
                            "Targeted scan completed. Found {} newly added songs.\n",
                            songs.len()
                        ),
                        profile_id,
                    );
                    newly_added_songs = songs;
                }
                Err(e) => {
                    error!("An error occurred during targeted file scan: {}", e);
                    self.broadcast(
                        format!(
                            "WARNING: The targeted file scan failed. Falling back to incremental library scan. Error: {e}\n"
                        ),
                        profile_id,
                    );
                    match self
                        .scan_library_incremental(&base_music_folder, &actually_downloaded_paths)
                        .await
                    {
                        Ok(songs) => {
                            self.broadcast(
                                format!(
                                    "Incremental library scan completed. Found {} newly added songs.\n",
                                    songs.len()
                                ),
                                profile_id,
                            );
                            newly_added_songs = songs;
                        }
                        Err(e) => {
                            error!("Incremental scan also failed: {}", e);
                            self.broadcast(
                                format!(
                                    "WARNING: Incremental scan failed. Falling back to full import folder scan. Error: {e}\n"
                                ),
                                profile_id,
                            );
                            let fallback_paths: Vec<PathBuf> = resolutions
                                .iter()
                                .map(|resolution| {
                                    resolution
                                        .resolved_path
                                        .clone()
                                        .unwrap_or_else(|| resolution.java_exact_path.clone())
                                })
                                .collect();
                            match self
                                .scan_import_folder_and_find(&base_music_folder, &fallback_paths)
                                .await
                            {
                                Ok(songs) => newly_added_songs = songs,
                                Err(e) => {
                                    error!("Final fallback scan also failed: {}", e);
                                    self.broadcast(
                                        format!(
                                            "ERROR: All scan methods failed. Newly downloaded songs may not be available immediately. Error: {e}\n"
                                        ),
                                        profile_id,
                                    );
                                    newly_added_songs = Vec::new();
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut skipped_but_existing_songs: Vec<SongRow> = Vec::new();
        if !download_result.skipped_songs.is_empty() {
            let all_songs = music_repo::find_all_songs(&self.music_db)
                .await
                .map_err(|e| {
                    error!("Failed to load songs for skipped-song matching: {}", e);
                    e.to_string()
                })?;
            self.broadcast(
                format!(
                    "Processing {} skipped songs with fuzzy matching against {} DB songs\n",
                    download_result.skipped_songs.len(),
                    all_songs.len()
                ),
                profile_id,
            );
            for (parsed_artist, parsed_title) in &download_result.skipped_songs {
                match find_best_match(Some(parsed_artist), Some(parsed_title), &all_songs) {
                    Some(best_match) => {
                        skipped_but_existing_songs.push(best_match.clone());
                        self.broadcast(
                            format!(
                                "Found fuzzy match: '{parsed_title}' by '{parsed_artist}' -> DB: '{}' by '{}'\n",
                                best_match.title.as_deref().unwrap_or("null"),
                                best_match.artist.as_deref().unwrap_or("null")
                            ),
                            profile_id,
                        );
                    }
                    None => self.broadcast(
                        format!(
                            "No fuzzy match found for: '{parsed_title}' by '{parsed_artist}'\n"
                        ),
                        profile_id,
                    ),
                }
            }
        }

        let mut final_songs_for_playlist: Vec<SongRow> = Vec::new();
        let mut song_ids_in_final_list: HashSet<i64> = HashSet::new();
        for song in newly_added_songs
            .into_iter()
            .chain(skipped_but_existing_songs)
        {
            if song.id > 0 && song_ids_in_final_list.insert(song.id) {
                final_songs_for_playlist.push(song);
            }
        }

        self.broadcast(
            format!(
                "Final song list contains {} unique songs for playlist creation.\n",
                final_songs_for_playlist.len()
            ),
            profile_id,
        );
        Ok(final_songs_for_playlist)
    }

    async fn scan_specific_files(
        &self,
        target_files: &[PathBuf],
        library_root: &Path,
    ) -> Result<Vec<SongRow>, String> {
        info!(
            "Scanning {} specific downloaded files...",
            target_files.len()
        );
        let mut valid_files: Vec<PathBuf> = Vec::new();
        for file in target_files {
            match tokio::fs::metadata(file).await {
                Ok(meta) if meta.is_file() => {
                    let name = file
                        .file_name()
                        .map(|value| value.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    if scanner::SUPPORTED_AUDIO_EXTENSIONS
                        .iter()
                        .any(|extension| name.ends_with(extension))
                    {
                        valid_files.push(file.clone());
                    } else {
                        debug!("Skipping non-audio downloaded file: {}", file.display());
                    }
                }
                Ok(_) => info!("Target file not found: {}", file.display()),
                Err(e) => debug!("Target file not found: {} ({})", file.display(), e),
            }
        }
        if valid_files.is_empty() {
            info!("No valid target audio files found to scan.");
            return Ok(Vec::new());
        }

        info!(
            "Processing {} specific files from specific files...",
            valid_files.len()
        );
        let mut processed_songs: Vec<SongRow> = Vec::new();
        let mut processed_count = 0usize;
        let mut skipped_count = 0usize;
        for file in valid_files {
            processed_count += 1;
            match self.process_file_for_scan(&file, library_root).await {
                Ok(Some(song)) => processed_songs.push(song),
                Ok(None) => skipped_count += 1,
                Err(e) => {
                    error!(
                        "Error while processing downloaded file {}: {}",
                        file.display(),
                        e
                    );
                    skipped_count += 1;
                }
            }
        }
        info!(
            "Targeted scan of specific files completed. Total processed: {}, Added: {}, Skipped: {}",
            processed_count,
            processed_songs.len(),
            skipped_count
        );
        self.music.library_updated();
        Ok(processed_songs)
    }

    async fn process_file_for_scan(
        &self,
        file: &Path,
        library_root: &Path,
    ) -> Result<Option<SongRow>, String> {
        let file_name = file
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let relative_path = relative_library_path(library_root, file);

        let metadata = match tokio::fs::metadata(file).await {
            Ok(metadata) => metadata,
            Err(e) => {
                warn!("Failed to stat downloaded file {}: {}", relative_path, e);
                return Ok(None);
            }
        };
        let size = metadata.len() as i64;
        let last_modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);

        let existing = match music_repo::find_song_by_path(&self.music_db, &relative_path).await {
            Ok(song) => song,
            Err(e) => {
                error!("Failed to look up song {}: {}", relative_path, e);
                return Ok(None);
            }
        };

        let mut is_new_song = existing.is_none();
        let mut song = match existing {
            Some(song) => {
                if song.size == Some(size) && song.last_modified == Some(last_modified) {
                    // Import context: return the existing song for playlist inclusion.
                    return Ok(Some(song));
                }
                song
            }
            None => SongRow {
                path: Some(relative_path.clone()),
                date_added: Some(music_repo::now_local_iso()),
                ..Default::default()
            },
        };

        let parent_dir = file
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let path_owned = file.to_path_buf();
        let file_name_owned = file_name.clone();
        let extracted = match tokio::task::spawn_blocking(move || {
            tags::read_metadata(&path_owned, &file_name_owned, &parent_dir)
        })
        .await
        {
            Ok(Some(extracted)) => extracted,
            Ok(None) => {
                info!(
                    "Rejected song: {} (Reason: readable metadata not found)",
                    relative_path
                );
                return Ok(None);
            }
            Err(e) => {
                error!(
                    "Metadata extraction task failed for {}: {}",
                    relative_path, e
                );
                return Ok(None);
            }
        };

        let artwork_path = match &extracted.artwork {
            Some(bytes) => artwork::save_artwork_async(&self.artwork_dir(), bytes).await,
            None => None,
        };

        if is_new_song
            && !extracted.title.is_empty()
            && !extracted.artist.is_empty()
            && extracted.duration_seconds > 0
        {
            match music_repo::find_by_title_artist_and_duration(
                &self.music_db,
                &extracted.title,
                &extracted.artist,
                extracted.duration_seconds,
            )
            .await
            {
                Ok(Some(mut found)) => {
                    info!(
                        "Found existing song by title/artist/duration: {} by {}. Updating path from {} to {}",
                        extracted.title,
                        extracted.artist,
                        found.path.as_deref().unwrap_or(""),
                        relative_path
                    );
                    found.path = Some(relative_path.clone());
                    is_new_song = false;
                    song = found;
                }
                Ok(None) => {}
                Err(e) => warn!(
                    "Failed to check existing song by title/artist/duration: {}",
                    e
                ),
            }
        }

        apply_extracted(&mut song, &extracted, artwork_path);
        song.path = Some(relative_path.clone());
        song.size = Some(size);
        song.last_modified = Some(last_modified);

        if let Err(e) = music_repo::save_song(&self.music_db, &mut song).await {
            error!(
                "Failed to save scanned downloaded song {}: {}",
                relative_path, e
            );
            return Ok(None);
        }

        match song_enrichment::apply_song_enrichment(&self.music_db, &mut song).await {
            Ok(true) => {
                if let Err(e) = music_repo::save_song(&self.music_db, &mut song).await {
                    error!("Failed to re-save enriched song {}: {}", relative_path, e);
                }
            }
            Ok(false) => {}
            Err(e) => warn!(
                "Failed to apply cached enrichment for {}: {}",
                relative_path, e
            ),
        }

        if is_new_song {
            Ok(Some(song))
        } else {
            Ok(None)
        }
    }

    async fn scan_library_incremental(
        &self,
        library_root: &Path,
        target_files: &[PathBuf],
    ) -> Result<Vec<SongRow>, String> {
        info!("Starting incremental music library scan...");
        let summary =
            scanner::scan_library(&self.music_db, library_root, &self.artwork_dir(), None).await;
        info!("Incremental library scan finished: {:?}", summary);
        if let Err(e) = song_enrichment::delete_orphan_enrichments(&self.music_db).await {
            warn!("Incremental scan orphan enrichment cleanup failed: {}", e);
        }
        self.music.library_updated();

        let mut songs = Vec::new();
        for file in target_files {
            let relative = relative_library_path(library_root, file);
            match music_repo::find_song_by_path(&self.music_db, &relative).await {
                Ok(Some(song)) => songs.push(song),
                Ok(None) => {}
                Err(e) => {
                    error!("Incremental scan: failed to load song {}: {}", relative, e);
                    return Err(e.to_string());
                }
            }
        }
        Ok(songs)
    }

    async fn scan_import_folder_and_find(
        &self,
        library_root: &Path,
        downloaded_paths: &[PathBuf],
    ) -> Result<Vec<SongRow>, String> {
        info!("Scanning import folder for new songs...");
        let import_folder = library_root.join("import");
        match tokio::fs::metadata(&import_folder).await {
            Ok(meta) if meta.is_dir() => {
                let summary = scanner::scan_library(
                    &self.music_db,
                    library_root,
                    &self.artwork_dir(),
                    Some(&import_folder),
                )
                .await;
                info!("Import folder scan finished: {:?}", summary);
                self.music.library_updated();
            }
            _ => info!("Import folder does not exist: {}", import_folder.display()),
        }

        let mut seen: HashSet<String> = HashSet::new();
        let mut songs = Vec::new();
        for full_path in downloaded_paths {
            let relative = relative_library_path_result(library_root, full_path)?;
            if !seen.insert(relative.clone()) {
                continue;
            }
            match music_repo::find_song_by_path(&self.music_db, &relative).await {
                Ok(Some(song)) => songs.push(song),
                Ok(None) => {}
                Err(e) => {
                    error!("Failed to load song by relative path {}: {}", relative, e);
                    return Err(e.to_string());
                }
            }
        }
        Ok(songs)
    }

    async fn add_song_to_queue(&self, songs_to_queue: &[SongRow], profile_id: Option<i64>) {
        let Some(song_to_queue) = songs_to_queue.first() else {
            self.broadcast("No songs found to queue.\n", profile_id);
            return;
        };
        let title = song_to_queue.title.as_deref().unwrap_or("null");
        let Some(pid) = profile_id else {
            error!("Failed to queue song '{}': profile id missing", title);
            self.broadcast(
                format!("ERROR: Failed to queue song '{title}': profile id missing\n"),
                profile_id,
            );
            return;
        };
        match self
            .music
            .queue_add(pid, vec![song_to_queue.id], false)
            .await
        {
            Ok(()) => {
                self.broadcast(
                    format!("{{\"type\": \"song-queued\", \"songTitle\": \"{title}\"}}\n"),
                    profile_id,
                );
            }
            Err(e) => {
                error!("Failed to queue song '{}': {}", title, e);
                self.broadcast(
                    format!("ERROR: Failed to queue song '{title}': {e}\n"),
                    profile_id,
                );
            }
        }
    }

    async fn add_songs_to_playlist(
        &self,
        playlist_name: &str,
        songs_to_add: &[SongRow],
        profile_id: Option<i64>,
        _original_url: &str,
    ) {
        if songs_to_add.is_empty() {
            self.broadcast(
                format!("No songs found to add to playlist '{playlist_name}'.\n"),
                profile_id,
            );
            warn!("No songs provided for playlist creation: {}", playlist_name);
            return;
        }

        info!(
            "Creating/adding to playlist '{}' with {} songs",
            playlist_name,
            songs_to_add.len()
        );

        let trimmed_playlist_name = playlist_name.trim();
        if trimmed_playlist_name.eq_ignore_ascii_case("null") {
            self.broadcast(
                format!("Could not find or create playlist '{trimmed_playlist_name}'. Skipping.\n"),
                profile_id,
            );
            error!(
                "Failed to find or create playlist: {}",
                trimmed_playlist_name
            );
            return;
        }

        match self
            .find_or_create_playlist(trimmed_playlist_name, profile_id)
            .await
        {
            Ok(Some(target_playlist)) => {
                // Java checks `targetPlaylist.id == null` before assigning the
                // original link; `findOrCreatePlaylistInNewTx` always returns a
                // persisted playlist, so originalLink/isGlobal are never
                // updated here (quirk preserved; `_original_url` is unused).
                let mut add_result: Result<(), String> = Ok(());
                for song in songs_to_add {
                    if let Err(e) = music_repo::add_song_to_playlist(
                        &self.music_db,
                        target_playlist.id,
                        song.id,
                    )
                    .await
                    {
                        add_result = Err(e.to_string());
                        break;
                    }
                }
                match add_result {
                    Ok(()) => {
                        self.broadcast(
                            format!(
                                "Added {} songs to playlist '{}'.\n",
                                songs_to_add.len(),
                                trimmed_playlist_name
                            ),
                            profile_id,
                        );
                        info!(
                            "Successfully added {} songs to playlist '{}'",
                            songs_to_add.len(),
                            trimmed_playlist_name
                        );
                    }
                    Err(e) => {
                        error!("Failed to add songs to playlist: {}: {}", playlist_name, e);
                        self.broadcast(
                            format!(
                                "ERROR: Failed to add songs to playlist '{playlist_name}': {e}\n"
                            ),
                            profile_id,
                        );
                    }
                }
            }
            Ok(None) => {
                self.broadcast(
                    format!(
                        "Could not find or create playlist '{trimmed_playlist_name}'. Skipping.\n"
                    ),
                    profile_id,
                );
                error!(
                    "Failed to find or create playlist: {}",
                    trimmed_playlist_name
                );
            }
            Err(e) => {
                error!("Failed to add songs to playlist: {}: {}", playlist_name, e);
                self.broadcast(
                    format!("ERROR: Failed to add songs to playlist '{playlist_name}': {e}\n"),
                    profile_id,
                );
            }
        }
    }

    async fn find_or_create_playlist(
        &self,
        name: &str,
        profile_id: Option<i64>,
    ) -> Result<Option<PlaylistRow>, String> {
        let profile = match profile_id {
            Some(pid) => match repo::find_profile_by_id(&self.settings_db, pid).await {
                Ok(found) => found,
                Err(e) => {
                    warn!(
                        "Playlist creation: profile lookup failed for {}: {}",
                        pid, e
                    );
                    None
                }
            },
            None => None,
        };
        let effective_profile_id = profile.as_ref().map(|p| p.id).or(profile_id);

        let existing: Option<PlaylistRow> = match profile.as_ref() {
            Some(p) if p.is_main_profile => sqlx::query_as::<_, PlaylistRow>(
                "SELECT id, name, description, original_link, profile_id, is_global FROM playlist \
                 WHERE name = ?1 LIMIT 1",
            )
            .bind(name)
            .fetch_optional(&self.music_db)
            .await
            .map_err(|e| {
                error!("Failed to look up playlist '{}': {}", name, e);
                e.to_string()
            })?,
            Some(p) => sqlx::query_as::<_, PlaylistRow>(
                "SELECT id, name, description, original_link, profile_id, is_global FROM playlist \
                 WHERE name = ?1 AND (profile_id = ?2 OR is_global = 1) LIMIT 1",
            )
            .bind(name)
            .bind(p.id)
            .fetch_optional(&self.music_db)
            .await
            .map_err(|e| {
                error!("Failed to look up playlist '{}': {}", name, e);
                e.to_string()
            })?,
            None => sqlx::query_as::<_, PlaylistRow>(
                "SELECT id, name, description, original_link, profile_id, is_global FROM playlist \
                 WHERE name = ?1 AND (is_global = 1 OR profile_id IS NULL) LIMIT 1",
            )
            .bind(name)
            .fetch_optional(&self.music_db)
            .await
            .map_err(|e| {
                error!("Failed to look up playlist '{}': {}", name, e);
                e.to_string()
            })?,
        };

        if let Some(playlist) = existing {
            return Ok(Some(playlist));
        }

        let created = music_repo::create_playlist(
            &self.music_db,
            name,
            None,
            None,
            effective_profile_id,
            true,
        )
        .await
        .map_err(|e| {
            error!("Failed to create playlist '{}': {}", name, e);
            e.to_string()
        })?;
        Ok(Some(created))
    }
}

fn absolutize(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::path::absolute(&path) {
        Ok(absolute) => absolute,
        Err(e) => {
            warn!(
                "Could not resolve absolute path '{}': {}",
                path.display(),
                e
            );
            path
        }
    }
}

fn relative_library_path(root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file);
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_library_path_result(root: &Path, file: &Path) -> Result<String, String> {
    let relative = file.strip_prefix(root).map_err(|_| {
        format!(
            "Cannot relativize '{}' against music library '{}'",
            file.display(),
            root.display()
        )
    })?;
    Ok(relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/"))
}

fn apply_extracted(
    song: &mut SongRow,
    extracted: &tags::ExtractedMetadata,
    artwork_path: Option<String>,
) {
    song.title = Some(extracted.title.clone());
    song.artist = Some(extracted.artist.clone());
    song.album = Some(extracted.album.clone());
    song.album_artist = extracted.album_artist.clone();
    song.genre = Some(extracted.genre.clone());
    song.lyrics = extracted.lyrics.clone();
    song.track_number = extracted.track_number;
    song.disc_number = extracted.disc_number;
    song.date = extracted.date.clone();
    song.release_date = extracted.release_date.clone();
    song.bpm = extracted.bpm;
    song.duration_seconds = extracted.duration_seconds;
    song.explicit = extracted.explicit;
    song.musicbrainz_id = extracted.musicbrainz_id.clone();
    song.artwork_path = artwork_path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_song_query_handles_artist_title_and_bare_titles() {
        assert_eq!(
            ImportService::parse_song_query("Artist - Title"),
            Some(("Artist".to_string(), "Title".to_string()))
        );
        assert_eq!(
            ImportService::parse_song_query("  A, B - C - D  "),
            Some(("A, B".to_string(), "C - D".to_string()))
        );
        assert_eq!(
            ImportService::parse_song_query("Just a Title"),
            Some(("Unknown Artist".to_string(), "Just a Title".to_string()))
        );
        assert_eq!(ImportService::parse_song_query("   "), None);
    }

    #[test]
    fn relative_library_paths_use_forward_slashes_and_validate_root() {
        let root = Path::new("/music");
        let file = Path::new("/music/import/Artist - Song.mp3");
        assert_eq!(
            relative_library_path(root, file),
            "import/Artist - Song.mp3"
        );
        assert_eq!(
            relative_library_path_result(root, file).unwrap(),
            "import/Artist - Song.mp3"
        );
        let outside = Path::new("/other/song.mp3");
        assert!(relative_library_path_result(root, outside).is_err());
        assert!(relative_library_path(root, outside).ends_with("other/song.mp3"));
    }
}
