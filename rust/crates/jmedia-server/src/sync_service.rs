//! Outbound peer sync engine (port of `Services/SyncService.java`).
//!
//! Runs the requested content types in batches of five against each enabled
//! peer server through `RemoteJMediaClient.exchange`, applies the newer items
//! returned by the peer, and records a `sync_log` row plus the server's
//! last-sync status.

use std::sync::Mutex;

use jmedia_db::music_repo;
use jmedia_db::settings_repo::{self, SettingsRow};
use jmedia_db::sync_repo::{self, SyncLogRow, SyncServerRow};
use jmedia_db::video_repo;
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::AppState;
use crate::remote_client::RemoteJMediaClient;
use crate::sync_exchange::{
    self, SyncCollectionData, SyncCollectionEntryData, SyncExchangeRequest, SyncExchangeResponse,
    SyncSongData, SyncSubtitleData,
};

const BATCH_SIZE: usize = 5;

#[derive(Debug, Clone, Default)]
struct SyncRunState {
    in_progress: bool,
    current_sync_type: String,
    current_server_name: String,
    current_total_items: i64,
    current_items_processed: i64,
}

pub struct SyncService {
    run: Mutex<SyncRunState>,
    pub remote: RemoteJMediaClient,
}

impl Default for SyncService {
    fn default() -> Self {
        Self::new()
    }
}

fn map_sync_error(error: &str) -> String {
    if error.starts_with("Remote server returned HTTP") {
        format!("Remote server error: {error}")
    } else {
        error.to_string()
    }
}

impl SyncService {
    pub fn new() -> Self {
        Self {
            run: Mutex::new(SyncRunState::default()),
            remote: RemoteJMediaClient::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SyncRunState> {
        match self.run.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("SyncService: state mutex was poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    pub fn is_sync_in_progress(&self) -> bool {
        self.lock().in_progress
    }

    fn set_current(&self, server_name: &str, sync_type: &str, items_processed: i64) {
        let mut run = self.lock();
        run.current_server_name = server_name.to_string();
        run.current_sync_type = sync_type.to_string();
        run.current_total_items = 0;
        run.current_items_processed = items_processed;
    }

    fn set_items_processed(&self, items_processed: i64) {
        self.lock().current_items_processed = items_processed;
    }

    fn reset_run(&self) {
        let mut run = self.lock();
        run.in_progress = false;
        run.current_sync_type.clear();
        run.current_server_name.clear();
        run.current_total_items = 0;
        run.current_items_processed = 0;
    }

    /// Run a sync pass across all enabled servers (called from a background task).
    pub async fn sync_all_servers(&self, state: &AppState, sync_type: &str, limit: i64) {
        {
            let mut run = self.lock();
            if run.in_progress {
                warn!("[Sync] Sync already in progress, skipping");
                return;
            }
            run.in_progress = true;
            run.current_sync_type.clear();
            run.current_server_name.clear();
            run.current_total_items = 0;
            run.current_items_processed = 0;
        }
        let result = self.sync_inner(state, sync_type, limit).await;
        self.reset_run();
        if let Err(e) = result {
            warn!("[Sync] Sync run failed: {}", e);
        }
    }

    async fn sync_inner(
        &self,
        state: &AppState,
        sync_type: &str,
        limit: i64,
    ) -> Result<(), String> {
        let servers = sync_repo::list_enabled_servers(&state.settings)
            .await
            .map_err(|e| format!("Failed to list sync servers: {e}"))?;
        if servers.is_empty() {
            info!("[Sync] No enabled sync servers configured");
            return Ok(());
        }
        let settings = settings_repo::get_or_create_settings(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
        .map_err(|e| format!("Failed to load settings: {e}"))?;
        let effective_limit = if limit > 0 {
            limit
        } else {
            settings.sync_item_limit.unwrap_or(0).max(0)
        };
        for server in &servers {
            self.sync_with_server(state, server, &settings, sync_type, effective_limit)
                .await;
        }
        Ok(())
    }

    async fn sync_with_server(
        &self,
        state: &AppState,
        server: &SyncServerRow,
        settings: &SettingsRow,
        sync_type: &str,
        limit: i64,
    ) {
        info!(
            "[Sync] Starting {} sync with {} ({})",
            sync_type, server.name, server.url
        );
        let started_at = sync_repo::now_local_iso();
        let mut sync_log = match sync_repo::insert_sync_log(
            &state.settings,
            server.id,
            &started_at,
            "IN_PROGRESS",
            sync_type,
            limit,
        )
        .await
        {
            Ok(row) => row,
            Err(e) => {
                error!(
                    "[Sync] Could not create sync log for {}: {}",
                    server.name, e
                );
                return;
            }
        };
        self.set_current(&server.name, sync_type, 0);

        let result: Result<(), String> = async {
            let sync_all = sync_type == "ALL";
            if sync_all || sync_type == "MUSIC_ONLY" {
                if settings.sync_music_enabled.unwrap_or(true) {
                    self.sync_music(state, server, &mut sync_log, limit).await?;
                } else if !sync_all {
                    info!("[Sync] Music sync is disabled in settings, skipping");
                }
            }
            if sync_all || sync_type == "VIDEO_ONLY" {
                if settings.sync_video_enabled.unwrap_or(false) {
                    self.sync_video(state, server, &mut sync_log, limit).await?;
                } else if !sync_all {
                    info!("[Sync] Video sync is disabled in settings, skipping");
                }
            }
            if sync_all || sync_type == "SUBTITLES_ONLY" {
                if settings.sync_subtitles_enabled.unwrap_or(false) {
                    self.sync_subtitles(state, server, &mut sync_log, limit)
                        .await?;
                } else if !sync_all {
                    info!("[Sync] Subtitle sync is disabled in settings, skipping");
                }
            }
            if sync_all || sync_type == "COLLECTIONS_ONLY" {
                self.sync_collections(state, server, &mut sync_log, limit)
                    .await?;
            }
            if sync_all || sync_type == "PLAYLISTS_ONLY" {
                if settings.sync_playlists_enabled.unwrap_or(false) {
                    self.sync_playlists(server, &mut sync_log);
                } else if !sync_all {
                    info!("[Sync] Playlist sync is disabled in settings, skipping");
                }
            }
            if sync_all || sync_type == "TIMELINES_ONLY" {
                if settings.sync_timelines_enabled.unwrap_or(false) {
                    self.sync_timelines(server, &mut sync_log);
                } else if !sync_all {
                    info!("[Sync] Timeline sync is disabled in settings, skipping");
                }
            }
            Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                let completed_at = sync_repo::now_local_iso();
                sync_log.status = Some("SUCCESS".to_string());
                sync_log.completed_at = Some(completed_at.clone());
                if let Err(e) = sync_repo::update_server_sync_status(
                    &state.settings,
                    server.id,
                    "SUCCESS",
                    None,
                    &completed_at,
                )
                .await
                {
                    warn!(
                        "[Sync] Could not update server {} last-sync status: {}",
                        server.name, e
                    );
                }
                if let Err(e) = sync_repo::update_sync_log(&state.settings, &sync_log).await {
                    warn!("[Sync] Could not update sync log: {}", e);
                }
                info!(
                    "[Sync] Completed {} sync with {} | songs: sent={} received={} | videos: sent={} received={} | subtitles: sent={} received={} | collections: sent={} received={}",
                    sync_type,
                    server.name,
                    sync_log.songs_sent,
                    sync_log.songs_received,
                    sync_log.videos_sent,
                    sync_log.videos_received,
                    sync_log.subtitles_sent,
                    sync_log.subtitles_received,
                    sync_log.collections_sent,
                    sync_log.collections_received
                );
            }
            Err(error) => {
                let error_msg = map_sync_error(&error);
                let completed_at = sync_repo::now_local_iso();
                sync_log.status = Some("FAILED".to_string());
                sync_log.error_message = Some(error_msg.clone());
                sync_log.completed_at = Some(completed_at.clone());
                if let Err(e) = sync_repo::update_server_sync_status(
                    &state.settings,
                    server.id,
                    "FAILED",
                    Some(&error_msg),
                    &completed_at,
                )
                .await
                {
                    warn!(
                        "[Sync] Could not update server {} last-sync status: {}",
                        server.name, e
                    );
                }
                if let Err(e) = sync_repo::update_sync_log(&state.settings, &sync_log).await {
                    warn!("[Sync] Could not update sync log: {}", e);
                }
                error!("[Sync] Sync failed with {} - {}", server.name, error_msg);
            }
        }
    }

    fn append_synced_ids(sync_log: &mut SyncLogRow, ids: &str) {
        sync_log.synced_item_ids = Some(match sync_log.synced_item_ids.take() {
            Some(previous) => format!("{previous},{ids}"),
            None => ids.to_string(),
        });
    }

    // ------------------------------------------------------------ music

    async fn sync_music(
        &self,
        state: &AppState,
        server: &SyncServerRow,
        sync_log: &mut SyncLogRow,
        limit: i64,
    ) -> Result<(), String> {
        info!("[Sync] Syncing music metadata with {}", server.name);
        let last_sync = sync_repo::last_success_sync_time(&state.settings, server.id, "MUSIC_ONLY")
            .await
            .map_err(|e| format!("Failed to load last music sync time: {e}"))?;
        let all_songs = self
            .build_song_exchange_data(state, limit, last_sync.as_deref())
            .await?;
        if all_songs.is_empty() {
            info!("[Sync] No new/changed music to sync with {}", server.name);
            return Ok(());
        }
        sync_log.songs_sent = all_songs.len() as i64;
        sync_log.total_items += all_songs.len() as i64;
        sync_log.synced_item_ids = Some(
            all_songs
                .iter()
                .map(|s| format!("song:{}", s.musicbrainz_id.clone().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(","),
        );
        let total_batches = all_songs.len().div_ceil(BATCH_SIZE);
        for (index, batch) in all_songs.chunks(BATCH_SIZE).enumerate() {
            let request = SyncExchangeRequest {
                songs: Some(batch.to_vec()),
                sync_type: "MUSIC_ONLY".to_string(),
                ..SyncExchangeRequest::default()
            };
            let mut response = self
                .remote
                .exchange(&server.url, &server.api_key, &request)
                .await?;
            if response
                .songs
                .as_ref()
                .map(|v| !v.is_empty())
                .unwrap_or(false)
            {
                sync_log.songs_received +=
                    response.songs.as_ref().map(|v| v.len()).unwrap_or(0) as i64;
                self.apply_song_updates(state, &mut response).await;
            }
            sync_log.songs_updated += response.updated_ids.len() as i64;
            sync_log.songs_created += response.created_ids.len() as i64;
            sync_log.items_processed += batch.len() as i64;
            self.set_items_processed(sync_log.items_processed);
            sync_repo::update_sync_log(&state.settings, sync_log)
                .await
                .map_err(|e| format!("Failed to update sync log: {e}"))?;
            info!(
                "[Sync] Music batch {}/{} done for {}",
                index + 1,
                total_batches,
                server.name
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------ video

    async fn sync_video(
        &self,
        state: &AppState,
        server: &SyncServerRow,
        sync_log: &mut SyncLogRow,
        limit: i64,
    ) -> Result<(), String> {
        info!("[Sync] Syncing video metadata with {}", server.name);
        let last_sync = sync_repo::last_success_sync_time(&state.settings, server.id, "VIDEO_ONLY")
            .await
            .map_err(|e| format!("Failed to load last video sync time: {e}"))?;
        let all_videos = self
            .build_video_exchange_data(state, limit, last_sync.as_deref())
            .await?;
        if all_videos.is_empty() {
            info!("[Sync] No new/changed videos to sync with {}", server.name);
            return Ok(());
        }
        sync_log.videos_sent = all_videos.len() as i64;
        sync_log.total_items += all_videos.len() as i64;
        let video_ids = all_videos
            .iter()
            .map(|v| format!("video:{}", v.video_id.unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(",");
        Self::append_synced_ids(sync_log, &video_ids);
        let total_batches = all_videos.len().div_ceil(BATCH_SIZE);
        for (index, batch) in all_videos.chunks(BATCH_SIZE).enumerate() {
            let request = SyncExchangeRequest {
                videos: Some(batch.to_vec()),
                sync_type: "VIDEO_ONLY".to_string(),
                ..SyncExchangeRequest::default()
            };
            let mut response = self
                .remote
                .exchange(&server.url, &server.api_key, &request)
                .await?;
            if response
                .videos
                .as_ref()
                .map(|v| !v.is_empty())
                .unwrap_or(false)
            {
                sync_log.videos_received +=
                    response.videos.as_ref().map(|v| v.len()).unwrap_or(0) as i64;
                self.apply_video_updates(state, &mut response).await;
            }
            sync_log.videos_updated += response.updated_ids.len() as i64;
            sync_log.items_processed += batch.len() as i64;
            self.set_items_processed(sync_log.items_processed);
            sync_repo::update_sync_log(&state.settings, sync_log)
                .await
                .map_err(|e| format!("Failed to update sync log: {e}"))?;
            info!(
                "[Sync] Video batch {}/{} done for {}",
                index + 1,
                total_batches,
                server.name
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------ collections

    async fn sync_collections(
        &self,
        state: &AppState,
        server: &SyncServerRow,
        sync_log: &mut SyncLogRow,
        limit: i64,
    ) -> Result<(), String> {
        info!("[Sync] Syncing collections with {}", server.name);
        let all_collections = self.build_collection_exchange_data(state, limit).await?;
        if all_collections.is_empty() {
            info!("[Sync] No collections to sync with {}", server.name);
            return Ok(());
        }
        sync_log.collections_sent = all_collections.len() as i64;
        sync_log.total_items += all_collections.len() as i64;
        let coll_ids = all_collections
            .iter()
            .map(|c| format!("collection:{}", c.collection_id.unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(",");
        Self::append_synced_ids(sync_log, &coll_ids);
        let total_batches = all_collections.len().div_ceil(BATCH_SIZE);
        for (index, batch) in all_collections.chunks(BATCH_SIZE).enumerate() {
            let request = SyncExchangeRequest {
                collections: Some(batch.to_vec()),
                sync_type: "COLLECTIONS_ONLY".to_string(),
                ..SyncExchangeRequest::default()
            };
            let response = self
                .remote
                .exchange(&server.url, &server.api_key, &request)
                .await?;
            if response
                .collections
                .as_ref()
                .map(|v| !v.is_empty())
                .unwrap_or(false)
            {
                sync_log.collections_received +=
                    response.collections.as_ref().map(|v| v.len()).unwrap_or(0) as i64;
            }
            sync_log.items_processed += batch.len() as i64;
            self.set_items_processed(sync_log.items_processed);
            sync_repo::update_sync_log(&state.settings, sync_log)
                .await
                .map_err(|e| format!("Failed to update sync log: {e}"))?;
            info!(
                "[Sync] Collections batch {}/{} done for {}",
                index + 1,
                total_batches,
                server.name
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------ placeholders

    fn sync_playlists(&self, server: &SyncServerRow, sync_log: &mut SyncLogRow) {
        info!(
            "[Sync] Playlist sync with {} - not yet implemented",
            server.name
        );
        sync_log.playlists_sent = 0;
    }

    fn sync_timelines(&self, server: &SyncServerRow, _sync_log: &mut SyncLogRow) {
        info!(
            "[Sync] Timeline sync with {} - not yet implemented",
            server.name
        );
    }

    // ------------------------------------------------------------ subtitles

    async fn sync_subtitles(
        &self,
        state: &AppState,
        server: &SyncServerRow,
        sync_log: &mut SyncLogRow,
        limit: i64,
    ) -> Result<(), String> {
        info!("[Sync] Syncing subtitles with {}", server.name);
        let all_subtitles = self.build_subtitle_exchange_data(state, limit).await?;
        if all_subtitles.is_empty() {
            info!("[Sync] No subtitles to sync with {}", server.name);
            return Ok(());
        }
        sync_log.subtitles_sent = all_subtitles.len() as i64;
        sync_log.total_items += all_subtitles.len() as i64;
        let sub_ids = all_subtitles
            .iter()
            .map(|s| format!("subtitle:{}", s.track_id.unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(",");
        Self::append_synced_ids(sync_log, &sub_ids);
        let total_batches = all_subtitles.len().div_ceil(BATCH_SIZE);
        for (index, batch) in all_subtitles.chunks(BATCH_SIZE).enumerate() {
            let request = SyncExchangeRequest {
                subtitles: Some(batch.to_vec()),
                sync_type: "SUBTITLES_ONLY".to_string(),
                ..SyncExchangeRequest::default()
            };
            let mut response = self
                .remote
                .exchange(&server.url, &server.api_key, &request)
                .await?;
            if response
                .subtitles
                .as_ref()
                .map(|v| !v.is_empty())
                .unwrap_or(false)
            {
                sync_log.subtitles_received +=
                    response.subtitles.as_ref().map(|v| v.len()).unwrap_or(0) as i64;
                self.apply_subtitle_updates(state, &mut response).await;
            }
            sync_log.items_processed += batch.len() as i64;
            self.set_items_processed(sync_log.items_processed);
            sync_repo::update_sync_log(&state.settings, sync_log)
                .await
                .map_err(|e| format!("Failed to update sync log: {e}"))?;
            info!(
                "[Sync] Subtitles batch {}/{} done for {}",
                index + 1,
                total_batches,
                server.name
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------ builders

    async fn build_song_exchange_data(
        &self,
        state: &AppState,
        limit: i64,
        last_sync: Option<&str>,
    ) -> Result<Vec<SyncSongData>, String> {
        let songs = music_repo::list_songs_for_sync(&state.music_db, limit, last_sync)
            .await
            .map_err(|e| format!("Failed to load songs for sync: {e}"))?;
        let mut out = Vec::with_capacity(songs.len());
        for song in &songs {
            let data = sync_exchange::build_sync_data_from_song(state, song)
                .await
                .map_err(|e| format!("Failed to build song sync data: {e}"))?;
            out.push(data);
        }
        Ok(out)
    }

    async fn build_video_exchange_data(
        &self,
        state: &AppState,
        limit: i64,
        last_sync: Option<&str>,
    ) -> Result<Vec<sync_exchange::SyncVideoData>, String> {
        let videos = video_repo::list_videos_for_sync(&state.video_db, limit, last_sync)
            .await
            .map_err(|e| format!("Failed to load videos for sync: {e}"))?;
        let mut out = Vec::with_capacity(videos.len());
        for video in &videos {
            let data = sync_exchange::build_sync_video_from_local(state, video)
                .await
                .map_err(|e| format!("Failed to build video sync data: {e}"))?;
            out.push(data);
        }
        Ok(out)
    }

    async fn build_collection_exchange_data(
        &self,
        state: &AppState,
        limit: i64,
    ) -> Result<Vec<SyncCollectionData>, String> {
        let collections = sync_repo::collections_for_sync(&state.video_db, limit)
            .await
            .map_err(|e| format!("Failed to load collections for sync: {e}"))?;
        let mut out = Vec::with_capacity(collections.len());
        for collection in collections {
            let entries = sync_repo::collection_entries_for_sync(&state.video_db, collection.id)
                .await
                .map_err(|e| format!("Failed to load collection entries for sync: {e}"))?;
            let entry_data: Vec<SyncCollectionEntryData> = entries
                .into_iter()
                .map(
                    |(video_id, external_video_id, order_index, notes)| SyncCollectionEntryData {
                        video_id,
                        external_video_id,
                        order_index,
                        notes,
                    },
                )
                .collect();
            out.push(SyncCollectionData {
                collection_id: Some(collection.id),
                name: collection.name,
                description: collection.description,
                is_public: Some(collection.is_public),
                sort_order: collection.sort_order,
                cover_video_id: collection.cover_video_id,
                created_date: collection.created_date,
                updated_at: None,
                entries: Some(entry_data),
            });
        }
        Ok(out)
    }

    async fn build_subtitle_exchange_data(
        &self,
        state: &AppState,
        limit: i64,
    ) -> Result<Vec<SyncSubtitleData>, String> {
        let tracks = sync_repo::subtitles_for_sync(&state.video_db, limit)
            .await
            .map_err(|e| format!("Failed to load subtitles for sync: {e}"))?;
        Ok(tracks
            .into_iter()
            .map(|track| SyncSubtitleData {
                track_id: Some(track.id),
                video_id: track.video_id,
                filename: track.filename,
                full_path: track.full_path,
                format: track.format,
                encoding: track.encoding,
                file_size: track.file_size,
                language_code: track.language_code,
                language_name: track.language_name,
                display_name: track.display_name,
                is_forced: track.is_forced,
                is_sdh: track.is_sdh,
                is_default: track.is_default,
                is_embedded: track.is_embedded,
                is_manual: track.is_manual.unwrap_or(false),
                is_active: track.is_active,
                subtitle_content: None,
            })
            .collect())
    }

    // ------------------------------------------------------------ response appliers

    async fn apply_song_updates(&self, state: &AppState, response: &mut SyncExchangeResponse) {
        let Some(songs) = response.songs.clone() else {
            return;
        };
        for remote_song in songs {
            let Some(mbid) = remote_song
                .musicbrainz_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
            else {
                continue;
            };
            let outcome: Result<bool, sqlx::Error> = async {
                let Some(mut local) =
                    music_repo::find_song_by_musicbrainz_id(&state.music_db, &mbid).await?
                else {
                    return Ok(false);
                };
                if remote_song.updated_at.is_some()
                    && local.updated_at.is_some()
                    && !sync_exchange::is_after(
                        remote_song.updated_at.as_deref(),
                        local.updated_at.as_deref(),
                    )
                {
                    return Ok(false);
                }
                sync_exchange::apply_song_fields(&mut local, &remote_song);
                local.updated_at = Some(
                    remote_song
                        .updated_at
                        .as_deref()
                        .and_then(sync_exchange::normalize_local_dt)
                        .unwrap_or_else(sync_repo::now_local_iso),
                );
                if remote_song.beat_times.is_some() || remote_song.average_bpm.is_some() {
                    let update = sync_exchange::build_analysis_update(&remote_song);
                    sync_repo::apply_song_analysis_sync(&state.music_db, local.id, &update).await?;
                }
                music_repo::update_song(&state.music_db, &local).await?;
                Ok(true)
            }
            .await;
            match outcome {
                Ok(true) => response.updated_ids.push(mbid),
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        "[Sync] Failed to apply song update for musicbrainzId: {}: {}",
                        mbid, e
                    );
                    response.errors.push(format!("{mbid}: {e}"));
                }
            }
        }
    }

    async fn apply_video_updates(&self, state: &AppState, response: &mut SyncExchangeResponse) {
        let Some(videos) = response.videos.clone() else {
            return;
        };
        for remote_video in videos {
            let Some(video_id) = remote_video.video_id else {
                continue;
            };
            let outcome: Result<bool, sqlx::Error> = async {
                let Some(mut local) = video_repo::find_video(&state.video_db, video_id).await?
                else {
                    return Ok(false);
                };
                if remote_video.date_modified.is_some()
                    && local.date_modified.is_some()
                    && !sync_exchange::is_after(
                        remote_video.date_modified.as_deref(),
                        local.date_modified.as_deref(),
                    )
                {
                    return Ok(false);
                }
                sync_exchange::apply_video_from_sync(state, &remote_video, &mut local).await?;
                Ok(true)
            }
            .await;
            match outcome {
                Ok(true) => response.updated_ids.push(video_id.to_string()),
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        "[Sync] Failed to apply video update for id: {}: {}",
                        video_id, e
                    );
                }
            }
        }
    }

    async fn apply_subtitle_updates(&self, state: &AppState, response: &mut SyncExchangeResponse) {
        let Some(subtitles) = response.subtitles.clone() else {
            return;
        };
        for remote_track in subtitles {
            let Some(track_id) = remote_track.track_id else {
                continue;
            };
            let outcome: Result<(), sqlx::Error> = async {
                if let Some(mut local) =
                    video_repo::find_subtitle_track(&state.video_db, track_id).await?
                {
                    if let Some(v) = &remote_track.language_code {
                        local.language_code = Some(v.clone());
                    }
                    if let Some(v) = &remote_track.language_name {
                        local.language_name = Some(v.clone());
                    }
                    if let Some(v) = &remote_track.display_name {
                        local.display_name = Some(v.clone());
                    }
                    if let Some(v) = &remote_track.format {
                        local.format = Some(v.clone());
                    }
                    local.is_forced = remote_track.is_forced;
                    local.is_sdh = remote_track.is_sdh;
                    local.is_default = remote_track.is_default;
                    local.is_manual = Some(remote_track.is_manual);
                    local.is_active = remote_track.is_active;
                    sync_repo::update_subtitle_track_sync(
                        &state.video_db,
                        local.id,
                        local.language_code.as_deref(),
                        local.language_name.as_deref(),
                        local.display_name.as_deref(),
                        local.format.as_deref(),
                        local.is_forced,
                        local.is_sdh,
                        local.is_default,
                        remote_track.is_manual,
                        remote_track.is_active,
                    )
                    .await?;
                } else {
                    let video_id = match remote_track.video_id {
                        Some(vid) => video_repo::find_video(&state.video_db, vid)
                            .await?
                            .map(|_| vid),
                        None => None,
                    };
                    sync_repo::insert_subtitle_track_sync(
                        &state.video_db,
                        video_id,
                        remote_track.filename.as_deref(),
                        remote_track.full_path.as_deref(),
                        remote_track.format.as_deref(),
                        None,
                        remote_track.language_code.as_deref(),
                        remote_track.language_name.as_deref(),
                        remote_track.display_name.as_deref(),
                        remote_track.is_forced,
                        remote_track.is_sdh,
                        remote_track.is_default,
                        remote_track.is_manual,
                        remote_track.is_active,
                    )
                    .await?;
                }
                Ok(())
            }
            .await;
            if let Err(e) = outcome {
                warn!(
                    "[Sync] Failed to apply subtitle update for id: {}: {}",
                    track_id, e
                );
            }
        }
    }

    /// `GET /api/sync/status` payload.
    pub async fn status_snapshot(&self, state: &AppState) -> Value {
        let mut status = Map::new();
        let (in_progress, current) = {
            let run = self.lock();
            (run.in_progress, run.clone())
        };
        status.insert("inProgress".to_string(), json!(in_progress));
        if in_progress {
            status.insert(
                "currentSync".to_string(),
                json!({
                    "type": current.current_sync_type,
                    "serverName": current.current_server_name,
                    "totalItems": current.current_total_items,
                    "itemsProcessed": current.current_items_processed,
                }),
            );
        }
        match sync_repo::last_sync_log(&state.settings).await {
            Ok(Some(last)) => {
                status.insert(
                    "lastSync".to_string(),
                    json!({
                        "startedAt": last.started_at,
                        "completedAt": last.completed_at,
                        "status": last.status,
                        "syncType": last.sync_type,
                        "songsSent": last.songs_sent,
                        "songsReceived": last.songs_received,
                        "songsUpdated": last.songs_updated,
                        "songsCreated": last.songs_created,
                        "videosSent": last.videos_sent,
                        "videosReceived": last.videos_received,
                        "videosUpdated": last.videos_updated,
                        "collectionsSent": last.collections_sent,
                        "collectionsReceived": last.collections_received,
                        "playlistsSent": last.playlists_sent,
                        "playlistsReceived": last.playlists_received,
                        "subtitlesSent": last.subtitles_sent,
                        "subtitlesReceived": last.subtitles_received,
                        "totalItems": last.total_items,
                        "itemsProcessed": last.items_processed,
                        "error": last.error_message,
                    }),
                );
            }
            Ok(None) => {}
            Err(e) => warn!("[Sync] Failed to load last sync log: {}", e),
        }
        let music = match sync_repo::count_music_for_sync(&state.music_db).await {
            Ok(v) => v,
            Err(e) => {
                warn!("[Sync] Could not count music for sync: {}", e);
                0
            }
        };
        let videos = match sync_repo::count_active_videos(&state.video_db).await {
            Ok(v) => v,
            Err(e) => {
                warn!("[Sync] Could not count videos for sync: {}", e);
                0
            }
        };
        let collections = match sync_repo::count_collections(&state.video_db).await {
            Ok(v) => v,
            Err(e) => {
                warn!("[Sync] Could not count collections for sync: {}", e);
                0
            }
        };
        let subtitles = match sync_repo::count_active_subtitles(&state.video_db).await {
            Ok(v) => v,
            Err(e) => {
                warn!("[Sync] Could not count subtitles for sync: {}", e);
                0
            }
        };
        status.insert(
            "counts".to_string(),
            json!({
                "music": music,
                "videos": videos,
                "collections": collections,
                "subtitles": subtitles,
            }),
        );
        Value::Object(status)
    }
}
