//! JMedia Rust server library: router + shared state.

pub mod activity;
pub mod activity_api;
pub mod activity_snapshot;
pub mod ai_subtitle_api;
pub mod artwork_api;
pub mod audio_analysis;
pub mod audio_artwork;
pub mod audio_preferences;
pub mod auth_api;
pub mod catchup;
pub mod cinema_home;
pub mod collections_api;
pub mod collections_ui;
pub mod config;
pub mod desktop;
pub mod dj_enrichment;
pub mod dj_transition;
pub mod download_service;
pub mod duration_repair;
pub mod enrichment_negative;
pub mod epg;
pub mod episode_split;
pub mod external_video_api;
pub mod ffmpeg_discovery;
pub mod genre_api;
pub mod gpu_detection;
pub mod gpu_scheduler;
pub mod hdr_tone_map;
pub mod hls;
pub mod hls_api;
pub mod http;
pub mod imdb_api;
pub mod imdb_backfill;
pub mod imdb_backfill_api;
pub mod import_api;
pub mod import_service;
pub mod installation;
pub mod intro_db;
pub mod iptv_auth;
pub mod iptv_public_api;
pub mod keyframe_index;
pub mod library_requests_api;
pub mod listening_presence;
pub mod live_groups;
pub mod live_playback;
pub mod logging;
pub mod m3u;
pub mod m3u_api;
pub mod metadata_enrichment_api;
pub mod metadata_enrichment_worker;
pub mod metadata_images;
pub mod middleware;
pub mod music_controller;
pub mod music_enrichment;
pub mod music_genre_backfill;
pub mod music_transcode;
pub mod music_ui;
pub mod music_ws;
pub mod native_dialogs;
pub mod network_stats;
pub mod pages;
pub mod pairing_api;
pub mod parakeet;
pub mod pgs_ocr;
pub mod playback_api;
pub mod playback_ui;
pub mod playlists_api;
pub mod profiles_api;
pub mod progressive_playback;
pub mod queue_api;
pub mod qute;
pub mod rate_limit;
pub mod remote_client;
pub mod routes;
pub mod scan_resume;
pub mod scheduled_tasks;
pub mod segment_cache;
pub mod segment_fmp4;
pub mod series_api;
pub mod settings_api;
pub mod settings_extra_api;
pub mod settings_music_api;
pub mod setup_api;
pub mod song_api;
pub mod song_enrichment;
pub mod standardization_api;
pub mod startup_guards;
pub mod stream_check;
pub mod subtitle_api;
pub mod subtitle_mux;
pub mod sync_api;
pub mod sync_exchange;
pub mod sync_service;
pub mod system_api;
pub mod thumbnails;
pub mod thumbnails_api;
pub mod tmdb_catalog;
pub mod tmdb_client;
pub mod transcoding_service;
pub mod update_api;
pub mod users_api;
pub mod video_api;
pub mod video_category_api;
pub mod video_controller;
pub mod video_conversion;
pub mod video_enrichment_worker;
pub mod video_manage_api;
pub mod video_metadata;
pub mod video_optimizer;
pub mod video_optimizer_api;
pub mod video_playback_api;
pub mod video_queue_api;
pub mod video_resolve_api;
pub mod video_scan_executor;
pub mod video_stream_api;
pub mod video_ui;
pub mod video_ws;
pub mod wasm_api;
pub mod weekly_import;
pub mod ws_sessions;
pub mod xtream_api;
pub mod xtream_catalog;
pub mod xtream_category_admin_api;
pub mod xtream_common;
pub mod xtream_session;
pub mod xtream_stream_api;

use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderName, HeaderValue, Method, header};
use axum::routing::{delete, get, post, put};
use sqlx::SqlitePool;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::ServeDir;

use crate::config::Config;
use crate::music_controller::MusicHandle;
use crate::rate_limit::RateLimiter;
use crate::video_controller::VideoHandle;

/// Shared application state (replaces Quarkus CDI).
#[derive(Clone)]
pub struct AppState {
    pub settings: SqlitePool,
    /// Music library database pool (`jmedia-music.db`).
    pub music_db: SqlitePool,
    /// Video library database pool (`jmedia-video.db`).
    pub video_db: SqlitePool,
    pub config: Arc<Config>,
    pub rate_limiter: Arc<RateLimiter>,
    /// Playback actor handle (state machine, queue, persistence, WS events).
    pub music: MusicHandle,
    /// Qute-compatible template engine for the unchanged HTML templates.
    pub templates: Arc<crate::qute::TemplateEngine>,
    /// Video playback actor handle (state machine, queue, WS events).
    pub video_ctrl: VideoHandle,
    /// Live progress of the background video library scan.
    pub video_scan: Arc<jmedia_video::scanner::ScanProgress>,
    /// HLS session engine (transcode/remux sessions, playlists, segments).
    pub hls: Arc<crate::hls::HlsManager>,
    /// Video artwork pipeline (thumbnails, media images, storyboards).
    pub thumbs: Arc<crate::thumbnails::ThumbnailService>,
    /// Asset standardization rename queue processor.
    pub standardize: Arc<crate::standardization_api::StandardizationQueue>,
    /// Background video duration repair pass state.
    pub duration_repair: Arc<crate::duration_repair::DurationRepairService>,
    /// Display-only registry for browser Live TV / external proxy playbacks.
    pub live_playback: Arc<crate::live_playback::LivePlaybackRegistry>,
    /// Live registry of progressive (non-HLS) video playbacks.
    pub progressive_playback: Arc<crate::progressive_playback::ProgressivePlaybackRegistry>,
    /// Live WebSocket session metadata (music/video sockets) for the activity board.
    pub ws_sessions: Arc<crate::ws_sessions::WsSessionRegistry>,
    /// Admin audit trail buffer for the activity board.
    pub audit: Arc<crate::activity::AdminAuditService>,
    /// Durable player-failure dump store.
    pub player_failures: Arc<crate::activity::PlayerFailureService>,
    /// GPU detection cache for `/api/system/gpu-info` and hardware probes.
    pub gpu: Arc<crate::gpu_detection::GpuDetectionService>,
    /// FFmpeg encoder discovery cache for `/api/system/codec-capabilities`.
    pub ffmpeg: Arc<crate::ffmpeg_discovery::FfmpegDiscoveryService>,
    /// Peer sync state and remote client (sync API / exchange).
    pub sync: Arc<crate::sync_service::SyncService>,
    /// TMDb catalogue service (show/season snapshots + external search caches).
    pub tmdb: Arc<crate::tmdb_catalog::TmdbCatalogService>,
    /// One-shot TMDb -> IMDb id backfill pass.
    pub imdb_backfill: Arc<crate::imdb_backfill::ImdbIdBackfillService>,
    /// Background video metadata enrichment worker (full / genre / release-date queues).
    pub video_enrichment: Arc<crate::video_enrichment_worker::VideoEnrichmentWorker>,
    /// Permanent video conversion / audio remux jobs and batch queues.
    pub video_conversion: Arc<crate::video_conversion::VideoConversionService>,
    /// External tool detection/install manager shared by Installation/Import/Settings APIs.
    pub installation: Arc<crate::installation::InstallationService>,
    /// Import job lifecycle + music download pipeline.
    pub import: Arc<crate::import_service::ImportService>,
    /// Weekly automatic music import coordinator (keyless Deezer discovery + yt-dlp).
    pub weekly_import: Arc<crate::weekly_import::WeeklyImportService>,
    /// Parakeet/NLLB subtitle sidecar wrapper (availability, generation, translation).
    pub parakeet: Arc<crate::parakeet::ParakeetService>,
    /// AI subtitle batch job service (listings/jobs behind `/api/ai-subtitles/*`).
    pub ai_subtitles: Arc<crate::ai_subtitle_api::AiSubtitleJobService>,
    /// Music metadata enrichment provider client (MusicBrainz/Deezer/TheAudioDB).
    pub music_enrichment: Arc<crate::music_enrichment::MusicEnrichmentService>,
    /// Periodic video metadata enrichment worker.
    pub metadata_enrichment: Arc<crate::metadata_enrichment_worker::MetadataEnrichmentWorker>,
    /// Audio beat/BPM analysis pool + AnalysisWorker.
    pub audio_analysis: Arc<crate::audio_analysis::AudioAnalysisService>,
    /// Background DJ metadata/analysis enrichment service.
    pub dj_enrichment: Arc<crate::dj_enrichment::DjEnrichmentService>,
    /// Shared keyframe seek snapping service.
    pub keyframe_index: Arc<crate::keyframe_index::KeyframeIndexService>,
    /// Progressive segment cache service.
    pub segment_cache: Arc<crate::segment_cache::SegmentCacheService>,
    /// Live transcoding pool, process registry and gap/cache service.
    pub transcoding: Arc<crate::transcoding_service::TranscodingService>,
}

/// RFC3339 UTC timestamp with millisecond precision (matches Java `Instant.toString()`).
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Build the axum application router. `main` passes real pools; tests can pass test pools.
pub fn app(state: AppState) -> Router {
    use tower_http::compression::Predicate as _;
    use tower_http::compression::predicate::{NotForContentType, SizeAbove};

    let static_dir = state.config.assets_dir.join("META-INF-resources");
    // Quarkus has `quarkus.http.enable-compression=true` and compresses gzip /
    // deflate responses of any size. Keep binary media streams (video/audio and
    // already-compressed blobs) identity so Range streaming is untouched.
    let compression = tower_http::compression::CompressionLayer::new().compress_when(
        SizeAbove::new(1)
            .and(NotForContentType::GRPC)
            .and(NotForContentType::IMAGES)
            .and(NotForContentType::SSE)
            .and(NotForContentType::const_new("video/"))
            .and(NotForContentType::const_new("audio/"))
            .and(NotForContentType::const_new("application/octet-stream"))
            .and(
                |status: axum::http::StatusCode,
                 _: axum::http::Version,
                 _: &axum::http::HeaderMap,
                 _: &axum::http::Extensions| {
                    !matches!(
                        status,
                        axum::http::StatusCode::SWITCHING_PROTOCOLS
                            | axum::http::StatusCode::NO_CONTENT
                            | axum::http::StatusCode::NOT_MODIFIED
                    )
                },
            ),
    );

    Router::new()
        // Pages (SPA shell + dock)
        .route("/", get(pages::root))
        .route("/music", get(pages::music_dock))
        .route("/music/{*rest}", get(pages::music_dock))
        .route("/music-classic", get(pages::index_page))
        .route("/music-classic/{*rest}", get(pages::music_classic_redirect))
        .route("/settings", get(pages::index_page))
        .route("/import", get(pages::index_page))
        .route("/video", get(pages::index_page))
        .route("/video/{*rest}", get(pages::index_page))
        .route("/video-test", get(pages::index_page))
        .route("/video-classic", get(pages::index_page))
        .route("/setup", get(pages::setup_page))
        .route("/classic", get(pages::classic_page))
        .route("/login.html", get(pages::login_page))
        .route("/change-password.html", get(pages::change_password_page))
        // Health / meta (Quarkus exposes `/q/health`, not `/health`)
        .route("/q/health", get(routes::health))
        .route("/api/meta/version", get(routes::version))
        .route("/api/system/gpu-info", get(system_api::get_gpu_info))
        .route(
            "/api/system/codec-capabilities",
            get(system_api::get_codec_capabilities),
        )
        // Sync API + peer exchange
        .route("/api/sync/trigger", post(sync_api::trigger_sync))
        .route(
            "/api/sync/trigger/{sync_type}",
            post(sync_api::trigger_sync_by_type),
        )
        .route("/api/sync/status", get(sync_api::get_sync_status))
        .route(
            "/api/sync/settings",
            get(sync_api::get_sync_settings).put(sync_api::update_sync_settings),
        )
        .route(
            "/api/sync/settings/generate-api-key",
            post(sync_api::generate_api_key),
        )
        .route("/api/sync/logs", get(sync_api::get_sync_logs))
        .route(
            "/api/sync/servers",
            get(sync_api::list_servers).post(sync_api::add_server),
        )
        .route(
            "/api/sync/servers/test-connection",
            post(sync_api::test_connection),
        )
        .route(
            "/api/sync/servers/{id}",
            put(sync_api::update_server).delete(sync_api::delete_server),
        )
        .route("/api/sync/ping", get(sync_api::ping))
        .route("/api/sync/exchange", post(sync_api::exchange))
        .route("/api/update/check", get(update_api::check_for_updates_handler))
        .route("/api/update/latest", get(update_api::get_latest_info))
        .route("/api/update/version", get(update_api::get_version))
        // Auth
        .route("/api/auth/login", post(auth_api::login))
        .route("/api/auth/logout", post(auth_api::logout))
        .route("/api/auth/status", get(auth_api::status))
        .route("/api/auth/current-user", get(auth_api::current_user))
        .route("/api/auth/is-admin", get(auth_api::is_admin))
        .route("/api/auth/change-password", post(auth_api::change_password))
        // Users & sessions
        .route(
            "/api/users",
            get(users_api::list_users).post(users_api::create_user),
        )
        .route(
            "/api/users/{id}",
            put(users_api::update_user).delete(users_api::delete_user),
        )
        .route("/api/users/sessions", get(users_api::list_sessions))
        .route(
            "/api/users/sessions/cleanup",
            delete(users_api::cleanup_sessions),
        )
        .route(
            "/api/users/sessions/xtream",
            get(users_api::list_xtream_sessions).delete(users_api::clear_xtream_sessions),
        )
        .route(
            "/api/users/sessions/{id}",
            get(users_api::list_sessions_by_user).delete(users_api::revoke_session),
        )
        // Profiles
        .route(
            "/api/profiles",
            get(profiles_api::get_all_profiles).post(profiles_api::create_profile),
        )
        .route(
            "/api/profiles/current",
            get(profiles_api::get_current_profile),
        )
        .route(
            "/api/profiles/hidden-playlists",
            get(profiles_api::get_hidden_playlists),
        )
        .route(
            "/api/profiles/hidden-playlists/{id}",
            post(profiles_api::hide_playlist).delete(profiles_api::unhide_playlist),
        )
        .route(
            "/api/profiles/switch/{id}",
            post(profiles_api::switch_profile),
        )
        .route(
            "/api/profiles/{id}",
            get(profiles_api::get_profile)
                .put(profiles_api::update_profile)
                .delete(profiles_api::delete_profile),
        )
        .route("/api/settings/https/status", get(settings_extra_api::https_status))
        .route("/api/settings/https/generate", post(settings_extra_api::https_generate))
        .route(
            "/api/settings/browse/list-folders",
            get(settings_extra_api::list_folders),
        )
        .route(
            "/api/settings/{profile_id}/browse-folder",
            get(settings_extra_api::browse_folder),
        )
        .route(
            "/api/settings/{profile_id}/browse-video-folder",
            get(settings_extra_api::browse_folder),
        )
        .route(
            "/api/settings/{profile_id}/import-sources",
            post(settings_extra_api::update_import_sources),
        )
        .route(
            "/api/settings/{profile_id}/scanVideo",
            post(settings_extra_api::scan_video),
        )
        .route(
            "/api/settings/{profile_id}/upload-cookies",
            post(settings_extra_api::upload_cookies),
        )
        .route(
            "/api/settings/{profile_id}/install-status",
            get(import_api::settings_get_install_status),
        )
        .route(
            "/api/settings/{profile_id}/update-yt-dlp",
            post(import_api::settings_update_ytdlp),
        )
        .route(
            "/api/settings/{profile_id}/install-requirements",
            post(import_api::settings_install_requirements),
        )
        .route(
            "/api/settings/{profile_id}/cookies",
            delete(settings_extra_api::delete_cookies),
        )
        .route(
            "/api/settings/{profile_id}/directories",
            get(settings_extra_api::list_directories).post(settings_extra_api::add_directory),
        )
        .route(
            "/api/settings/{profile_id}/directories/{id}",
            delete(settings_extra_api::delete_directory),
        )
        .route(
            "/api/settings/{profile_id}/directories/{id}/enable",
            put(settings_extra_api::toggle_directory),
        )
        .route(
            "/api/settings/{profile_id}/max-concurrent-transcodes",
            post(settings_extra_api::set_max_concurrent_transcodes),
        )
        .route(
            "/api/settings/{profile_id}/system-performance",
            post(settings_extra_api::set_system_performance),
        )
        // Settings (first slice)
        .route(
            "/api/settings/metadata-toggles",
            get(settings_api::get_metadata_toggles).post(settings_api::save_metadata_toggles),
        )
        .route(
            "/api/settings/xtream-toggles",
            post(settings_api::save_xtream_toggles),
        )
        .route(
            "/api/settings/tmdb-api-key",
            post(settings_api::save_tmdb_api_key),
        )
        .route(
            "/api/settings/{profile_id}/sidebar-position",
            get(settings_api::get_sidebar_position).post(settings_api::update_sidebar_position),
        )
        .route(
            "/api/settings/{profile_id}/hls-streaming",
            get(settings_api::get_hls_streaming).post(settings_api::update_hls_streaming),
        )
        .route(
            "/api/settings/{profile_id}/video-library-path",
            post(settings_api::set_video_library_path),
        )
        .route(
            "/api/settings/{profile_id}/music-library-path",
            post(settings_api::set_music_library_path),
        )
        .route(
            "/api/settings/{profile_id}/bpm-tolerance",
            get(settings_api::get_bpm_tolerance).post(settings_api::set_bpm_tolerance),
        )
        .route(
            "/api/settings/{profile_id}/default-player",
            get(settings_api::get_default_player).post(settings_api::set_default_player),
        )
        .route(
            "/api/settings/{profile_id}/auto-skip",
            post(settings_api::update_auto_skip),
        )
        .route(
            "/api/settings/{profile_id}/hardware-acceleration",
            post(settings_api::set_hardware_acceleration),
        )
        .route(
            "/api/settings/{profile_id}/max-complete-cache-files",
            post(settings_api::set_max_complete_cache_files),
        )
        .route(
            "/api/settings/{profile_id}/toggle-run-as-service",
            post(settings_api::toggle_run_as_service),
        )
        .route(
            "/api/settings/{profile_id}/validate-paths",
            post(settings_api::validate_paths),
        )
        .route(
            "/api/settings/{profile_id}",
            get(settings_api::get_settings),
        )
        // Settings — music maintenance actions
        .route(
            "/api/settings/clearPlaybackHistory/{profile_id}",
            post(settings_music_api::clear_playback_history),
        )
        .route(
            "/api/settings/{profile_id}/scanLibrary",
            post(settings_music_api::scan_library),
        )
        .route(
            "/api/settings/{profile_id}/resetLibrary",
            post(settings_music_api::reset_library),
        )
        .route(
            "/api/settings/{profile_id}/clearSongs",
            post(settings_music_api::clear_songs),
        )
        .route(
            "/api/settings/{profile_id}/reloadMetadata",
            post(settings_music_api::reload_metadata),
        )
        .route(
            "/api/settings/{profile_id}/deleteDuplicates",
            post(settings_music_api::delete_duplicates),
        )
        .route(
            "/api/settings/{profile_id}/cleanOrphans",
            post(settings_music_api::clean_orphans),
        )
        .route(
            "/api/settings/{profile_id}/rescan-song/{id}",
            post(settings_music_api::rescan_song),
        )
        .route(
            "/api/settings/{profile_id}/songs/{id}",
            delete(settings_music_api::delete_song),
        )
        .route(
            "/api/settings/{profile_id}/fixAlbums",
            post(settings_music_api::fix_albums),
        )
        // Setup
        .route("/api/setup/status", get(setup_api::status))
        .route("/api/setup/validate-paths", post(setup_api::validate_paths))
        .route("/api/setup/complete", post(setup_api::complete))
        .route(
            "/api/setup/install-requirements",
            post(setup_api::install_requirements),
        )
        .route("/api/setup/reset", post(setup_api::reset))
        // InstallationApi + ImportApi
        .route(
            "/api/installation/status",
            get(import_api::installation_status),
        )
        .route(
            "/api/installation/install/package-manager/{profile_id}",
            post(import_api::installation_install_package_manager),
        )
        .route(
            "/api/installation/install/python/{profile_id}",
            post(import_api::installation_install_python),
        )
        .route(
            "/api/installation/install/ffmpeg/{profile_id}",
            post(import_api::installation_install_ffmpeg),
        )
        .route(
            "/api/installation/install/spotdl/{profile_id}",
            post(import_api::installation_install_spotdl),
        )
        .route(
            "/api/installation/install/parakeet/{profile_id}",
            post(import_api::installation_install_parakeet),
        )
        .route(
            "/api/installation/install/tesseract/{profile_id}",
            post(import_api::installation_install_tesseract),
        )
        .route(
            "/api/installation/install/all/{profile_id}",
            post(import_api::installation_install_all),
        )
        .route(
            "/api/installation/uninstall/python/{profile_id}",
            post(import_api::installation_uninstall_python),
        )
        .route(
            "/api/installation/uninstall/ffmpeg/{profile_id}",
            post(import_api::installation_uninstall_ffmpeg),
        )
        .route(
            "/api/installation/uninstall/spotdl/{profile_id}",
            post(import_api::installation_uninstall_spotdl),
        )
        .route(
            "/api/installation/uninstall/parakeet/{profile_id}",
            post(import_api::installation_uninstall_parakeet),
        )
        .route(
            "/api/installation/uninstall/tesseract/{profile_id}",
            post(import_api::installation_uninstall_tesseract),
        )
        .route("/api/import/status", get(import_api::import_status))
        .route(
            "/api/import/{profile_id}/default-download-path",
            get(import_api::import_default_download_path),
        )
        .route(
            "/api/import/download/{profile_id}",
            post(import_api::import_download),
        )
        .route(
            "/api/import/{profile_id}/is-importing",
            get(import_api::import_is_importing),
        )
        .route(
            "/api/import/{profile_id}/output-cache",
            get(import_api::import_output_cache),
        )
        .route(
            "/api/import/install/package-manager/{profile_id}",
            post(import_api::import_install_package_manager),
        )
        .route(
            "/api/import/install/choco/{profile_id}",
            post(import_api::import_install_choco),
        )
        .route(
            "/api/import/install/python/{profile_id}",
            post(import_api::import_install_python),
        )
        .route(
            "/api/import/install/node/{profile_id}",
            post(import_api::import_install_node),
        )
        .route(
            "/api/import/install/ffmpeg/{profile_id}",
            post(import_api::import_install_ffmpeg),
        )
        .route(
            "/api/import/install/spotdl/{profile_id}",
            post(import_api::import_install_spotdl),
        )
        .route(
            "/api/import/install/ytdlp/{profile_id}",
            post(import_api::import_install_ytdlp),
        )
        .route(
            "/api/import/install/parakeet/{profile_id}",
            post(import_api::import_install_parakeet),
        )
        .route(
            "/api/import/install/tesseract/{profile_id}",
            post(import_api::import_install_tesseract),
        )
        .route(
            "/api/import/install/deno/{profile_id}",
            post(import_api::import_install_deno),
        )
        .route(
            "/api/import/uninstall/python/{profile_id}",
            post(import_api::import_uninstall_python),
        )
        .route(
            "/api/import/uninstall/node/{profile_id}",
            post(import_api::import_uninstall_node),
        )
        .route(
            "/api/import/uninstall/ffmpeg/{profile_id}",
            post(import_api::import_uninstall_ffmpeg),
        )
        .route(
            "/api/import/uninstall/spotdl/{profile_id}",
            post(import_api::import_uninstall_spotdl),
        )
        .route(
            "/api/import/uninstall/ytdlp/{profile_id}",
            post(import_api::import_uninstall_ytdlp),
        )
        .route(
            "/api/import/uninstall/parakeet/{profile_id}",
            post(import_api::import_uninstall_parakeet),
        )
        .route(
            "/api/import/uninstall/tesseract/{profile_id}",
            post(import_api::import_uninstall_tesseract),
        )
        .route(
            "/api/import/update/{component}/{profile_id}",
            post(import_api::import_update_component),
        )
        .route(
            "/ws/import-status/{profile_id}",
            get(import_api::import_status_ws),
        )
        // Music playback API
        .route(
            "/api/music/playback/current/{profile_id}",
            get(playback_api::get_current_song),
        )
        .route(
            "/api/music/playback/previousSong/{profile_id}",
            get(playback_api::get_previous_song),
        )
        .route(
            "/api/music/playback/nextSong/{profile_id}",
            get(playback_api::get_next_song),
        )
        .route(
            "/api/music/playback/state/{profile_id}",
            get(playback_api::get_state),
        )
        .route(
            "/api/music/playback/toggle/{profile_id}",
            post(playback_api::toggle_play),
        )
        .route(
            "/api/music/playback/play/{profile_id}",
            post(playback_api::play),
        )
        .route(
            "/api/music/playback/pause/{profile_id}",
            post(playback_api::pause),
        )
        .route(
            "/api/music/playback/next/{profile_id}",
            post(playback_api::next),
        )
        .route(
            "/api/music/playback/previous/{profile_id}",
            post(playback_api::previous),
        )
        .route(
            "/api/music/playback/transition-started/{profile_id}",
            post(playback_api::transition_started),
        )
        .route(
            "/api/music/playback/select/{profile_id}/{id}",
            post(playback_api::select),
        )
        .route(
            "/api/music/playback/shuffle/{profile_id}",
            post(playback_api::toggle_shuffle),
        )
        .route(
            "/api/music/playback/shuffle-set/{profile_id}/{mode}",
            post(playback_api::set_shuffle),
        )
        .route(
            "/api/music/playback/repeat-set/{profile_id}/{mode}",
            post(playback_api::set_repeat),
        )
        .route(
            "/api/music/playback/dj-mode/{profile_id}",
            post(playback_api::toggle_dj_mode),
        )
        .route(
            "/api/music/playback/dj-mode-set/{profile_id}/{active}",
            post(playback_api::set_dj_mode),
        )
        .route(
            "/api/music/playback/dj-settings/{profile_id}",
            get(playback_api::get_dj_settings).post(playback_api::save_dj_settings),
        )
        .route(
            "/api/music/playback/repeat/{profile_id}",
            post(playback_api::toggle_repeat),
        )
        .route(
            "/api/music/playback/volume/{profile_id}/{level}",
            post(playback_api::set_volume),
        )
        .route(
            "/api/music/playback/position/{profile_id}/{seconds}",
            post(playback_api::set_position),
        )
        .route(
            "/api/music/playback/crossfade/{profile_id}",
            get(playback_api::get_crossfade),
        )
        .route(
            "/api/music/playback/crossfade/{profile_id}/{seconds}",
            post(playback_api::set_crossfade),
        )
        .route(
            "/api/music/playback/queue-all/{profile_id}/{id}",
            post(queue_api::playback_queue_all),
        )
        // Music queue / history / cover / streaming
        .route("/api/music/queue/{profile_id}", get(queue_api::get_queue))
        .route(
            "/api/music/queue-playlist/{profile_id}/{playlist_id}",
            post(queue_api::queue_playlist),
        )
        .route(
            "/api/music/queue-genre-family/{profile_id}/{group_key}",
            post(queue_api::queue_genre_family),
        )
        .route("/api/music/cover/{id}", get(queue_api::get_song_cover))
        .route(
            "/api/music/queue/add/{profile_id}/{song_id}",
            post(queue_api::add_song_to_queue),
        )
        .route(
            "/api/music/queue/add-many/{profile_id}",
            post(queue_api::add_many_to_queue),
        )
        .route(
            "/api/music/queue/replace/{profile_id}",
            post(queue_api::replace_queue),
        )
        .route(
            "/api/music/queue/add-next/{profile_id}/{song_id}",
            post(queue_api::add_next_to_queue),
        )
        .route(
            "/api/music/queue/skip-to/{profile_id}/{index}",
            post(queue_api::skip_to_queue_index),
        )
        .route(
            "/api/music/queue/remove/{profile_id}/{index}",
            post(queue_api::remove_from_queue),
        )
        .route(
            "/api/music/queue/clear/{profile_id}",
            post(queue_api::clear_queue),
        )
        .route(
            "/api/music/history/{profile_id}",
            get(queue_api::get_history),
        )
        .route(
            "/api/music/weekly-import",
            get(weekly_import::get_weekly_import).put(weekly_import::update_weekly_import),
        )
        .route(
            "/api/music/weekly-import/run",
            post(weekly_import::run_weekly_import_now),
        )
        .route(
            "/api/music/queue/similar/{profile_id}/{song_id}",
            post(queue_api::queue_similar),
        )
        .route(
            "/api/music/stream/artwork/{song_id}",
            get(queue_api::get_stream_artwork),
        )
        .route(
            "/api/music/stream/{profile_id}/{id}",
            get(queue_api::stream_music),
        )
        // Music playlists
        .route("/api/music/playlists", post(playlists_api::create_playlist))
        .route(
            "/api/music/playlists/",
            post(playlists_api::create_playlist),
        )
        .route(
            "/api/music/playlists/add/{playlist_id}/{song_id}",
            post(playlists_api::add_song_to_playlist),
        )
        .route(
            "/api/music/playlists/create-from-text/{profile_id}",
            post(playlists_api::create_playlist_from_text),
        )
        .route(
            "/api/music/playlists/{id}",
            get(playlists_api::list_playlists)
                .put(playlists_api::update_playlist)
                .delete(playlists_api::delete_playlist),
        )
        .route(
            "/api/music/playlists/{playlist_id}/song-ids",
            get(playlists_api::get_playlist_song_ids),
        )
        .route(
            "/api/music/playlists/{playlist_id}/songs/bulk",
            post(playlists_api::add_songs_bulk),
        )
        .route(
            "/api/music/playlists/{playlist_id}/songs/{song_id}",
            post(playlists_api::add_song_to_playlist_by_path)
                .delete(playlists_api::remove_song_from_playlist),
        )
        .route(
            "/api/music/playlists/{playlist_id}/songs/{song_id}/toggle/{profile_id}",
            post(playlists_api::toggle_song_in_playlist),
        )
        .route(
            "/api/music/playlists/{playlist_id}/toggle-shared",
            post(playlists_api::toggle_playlist_shared),
        )
        // Songs / albums / music admin
        .route("/api/song/{id}/lyrics", get(song_api::get_song_lyrics))
        .route(
            "/api/song/{id}/generate-lyrics",
            post(song_api::generate_lyrics),
        )
        .route(
            "/api/song/{id}/write-metadata",
            post(song_api::write_metadata),
        )
        .route(
            "/api/song/write-all-metadata",
            post(song_api::write_all_metadata),
        )
        .route(
            "/api/song/{id}/analyze-audio",
            post(song_api::analyze_audio),
        )
        .route(
            "/api/metadata/enrich/{song_id}",
            post(metadata_enrichment_api::enrich_single_song),
        )
        .route(
            "/api/metadata/batch-enrich",
            post(metadata_enrichment_api::enrich_batch_songs),
        )
        .route(
            "/api/metadata/enrich-all-missing",
            post(metadata_enrichment_api::enrich_all_missing_songs),
        )
        .route(
            "/api/metadata/enrichment-status/{profile_id}",
            get(metadata_enrichment_api::get_enrichment_status),
        )
        .route(
            "/api/metadata/dj-enrichment-progress",
            get(metadata_enrichment_api::get_dj_enrichment_progress),
        )
        .route(
            "/api/metadata/library-status",
            get(metadata_enrichment_api::get_library_status),
        )
        .route(
            "/api/metadata/dj-enrichment/queue-all",
            post(metadata_enrichment_api::queue_all_dj_enrichment),
        )
        .route("/api/music/albums", get(song_api::list_albums))
        .route("/api/music/albums/assign", post(song_api::assign_album))
        .route(
            "/api/music/admin/backfill-albums",
            post(song_api::backfill_albums),
        )
        .route(
            "/api/music/admin/cleanup-albums",
            post(song_api::cleanup_albums),
        )
        // Music UI fragments (Qute templates)
        .route(
            "/api/music/ui/playback/queue-all/{profile_id}/{id}",
            post(music_ui::ui_queue_all),
        )
        .route(
            "/api/music/ui/queue/skip-to/{profile_id}/{index}",
            post(music_ui::ui_queue_skip_to),
        )
        .route(
            "/api/music/ui/queue/remove/{profile_id}/{index}",
            post(music_ui::ui_queue_remove),
        )
        .route(
            "/api/music/ui/queue/clear/{profile_id}",
            post(music_ui::ui_queue_clear),
        )
        .route(
            "/api/music/ui/playlists-fragment/{profile_id}",
            get(music_ui::playlists_fragment),
        )
        .route(
            "/api/music/ui/mobile-playlists-fragment/{profile_id}",
            get(music_ui::mobile_playlists_fragment),
        )
        .route(
            "/api/music/ui/playlist-view/{profile_id}/{id}",
            get(music_ui::playlist_view),
        )
        .route(
            "/api/music/ui/tbody/{profile_id}/{id}",
            get(music_ui::get_tbody),
        )
        .route(
            "/api/music/ui/tbody-more/{profile_id}/{id}",
            get(music_ui::get_more_tbody),
        )
        .route(
            "/api/music/ui/mobile-letter-counts/{profile_id}",
            get(music_ui::get_mobile_letter_counts),
        )
        .route(
            "/api/music/ui/mobile-tbody/{profile_id}/{id}",
            get(music_ui::get_mobile_tbody),
        )
        .route(
            "/api/music/ui/mobile-tbody-more/{profile_id}/{id}",
            get(music_ui::get_more_mobile_songs),
        )
        .route(
            "/api/music/ui/queue-fragment/{profile_id}",
            get(music_ui::get_queue_fragment),
        )
        .route(
            "/api/music/ui/mobile-queue-fragment/{profile_id}",
            get(music_ui::get_mobile_queue_fragment),
        )
        .route(
            "/api/music/ui/mobile-queue-more/{profile_id}",
            get(music_ui::get_more_mobile_queue),
        )
        .route(
            "/api/music/ui/add-to-playlist-dialog/{profile_id}/{song_id}",
            get(music_ui::add_to_playlist_dialog),
        )
        .route(
            "/api/music/ui/search-suggestions/{profile_id}",
            post(music_ui::search_suggestions),
        )
        .route(
            "/api/music/ui/search-results/{profile_id}",
            get(music_ui::search_results),
        )
        .route(
            "/api/music/ui/songs-fragment/{profile_id}",
            get(music_ui::songs_fragment),
        )
        .route(
            "/api/music/ui/history-fragment/{profile_id}",
            get(music_ui::history_fragment),
        )
        .route(
            "/api/music/ui/mobile-history-fragment/{profile_id}",
            get(music_ui::mobile_history_fragment),
        )
        .route(
            "/api/music/ui/mobile-history-more/{profile_id}",
            get(music_ui::mobile_history_more),
        )
        .route("/api/music/ui/genres", get(music_ui::get_distinct_genres))
        .route(
            "/api/music/ui/collection-song-ids/{profile_id}",
            get(music_ui::collection_song_ids),
        )
        .route("/api/music/ui/ids/{kind}", get(music_ui::resolve_id))
        .route(
            "/api/music/ui/album/{album_id}/song-ids",
            get(music_ui::album_song_ids),
        )
        .route(
            "/api/music/ui/genres/rebuild",
            post(music_ui::rebuild_genres),
        )
        .route(
            "/api/music/ui/song-detail/{profile_id}/{song_id}",
            get(music_ui::song_detail),
        )
        .route(
            "/api/music/ui/artist/{profile_id}/{artist_id}",
            get(music_ui::artist_page),
        )
        .route(
            "/api/music/ui/album/{profile_id}/{album_id}",
            get(music_ui::album_page),
        )
        .route(
            "/api/music/ui/mobile-albums/{profile_id}",
            get(music_ui::mobile_albums),
        )
        .route(
            "/api/music/ui/mobile-albums-more/{profile_id}",
            get(music_ui::mobile_albums_more),
        )
        .route(
            "/api/music/ui/mobile-genres/{profile_id}",
            get(music_ui::mobile_genres),
        )
        .route(
            "/api/music/ui/mobile-genres-more/{profile_id}",
            get(music_ui::mobile_genres_more),
        )
        .route(
            "/api/music/ui/genre-groups/{profile_id}",
            get(music_ui::genre_groups),
        )
        .route(
            "/api/music/ui/genre-family/{profile_id}",
            get(music_ui::genre_family),
        )
        .route(
            "/api/music/ui/mobile-genre-group-songs-more/{profile_id}",
            get(music_ui::mobile_genre_group_songs_more),
        )
        .route(
            "/api/music/ui/mobile-genre-songs/{profile_id}",
            get(music_ui::mobile_genre_songs),
        )
        .route(
            "/api/music/ui/mobile-genre-songs-more/{profile_id}",
            get(music_ui::mobile_genre_songs_more),
        )
        .route(
            "/api/music/ui/mobile-playlists/{profile_id}",
            get(music_ui::mobile_playlists),
        )
        .route(
            "/api/music/ui/mobile-playlists-more/{profile_id}",
            get(music_ui::mobile_playlists_more),
        )
        .route(
            "/api/music/ui/queue/move/{profile_id}",
            post(music_ui::move_in_queue),
        )
        // Music WebSocket
        .route("/api/music/ws/{profile_id}", get(music_ws::music_ws))
        // Video playback API
        .route(
            "/api/video/playback/toggle",
            post(video_playback_api::toggle_play),
        )
        .route(
            "/api/video/playback/play/{video_id}",
            post(video_playback_api::play_video),
        )
        .route("/api/video/playback/play", post(video_playback_api::play))
        .route(
            "/api/video/playback/pause",
            post(video_playback_api::pause_video),
        )
        .route(
            "/api/video/playback/next",
            post(video_playback_api::next_video),
        )
        .route(
            "/api/video/playback/previous",
            post(video_playback_api::previous_video),
        )
        .route(
            "/api/video/playback/seek/{seconds}",
            post(video_playback_api::seek_to),
        )
        .route(
            "/api/video/playback/volume/{level}",
            post(video_playback_api::set_volume),
        )
        .route(
            "/api/video/playback/volume",
            post(video_playback_api::set_volume_from_query),
        )
        .route(
            "/api/video/playback/progress",
            post(video_playback_api::report_progress),
        )
        .route(
            "/api/video/playback/failure",
            post(video_playback_api::report_player_failure),
        )
        .route(
            "/api/video/playback/current",
            get(video_playback_api::get_current_video),
        )
        .route(
            "/api/video/playback/audio-preference",
            post(video_playback_api::update_audio_preference),
        )
        .route(
            "/api/video/playback/next/{video_id}",
            get(video_playback_api::get_next_episode),
        )
        .route(
            "/api/video/playback/previous/{video_id}",
            get(video_playback_api::get_previous_episode),
        )
        .route(
            "/api/video/playback/select-subtitle",
            post(video_playback_api::select_subtitle),
        )
        .route(
            "/api/video/playback/select-audio",
            post(video_playback_api::select_audio),
        )
        .route(
            "/api/video/playback/set-subtitle-offset",
            post(video_playback_api::set_subtitle_offset),
        )
        .route(
            "/api/video/playback/subtitle-tracks",
            get(video_playback_api::get_subtitle_tracks),
        )
        .route(
            "/api/video/playback/audio-tracks",
            get(video_playback_api::get_audio_tracks),
        )
        // Video queue API
        .route(
            "/api/video/queue/add/{video_id}",
            post(video_queue_api::add_to_queue),
        )
        .route(
            "/api/video/queue/add",
            post(video_queue_api::add_multiple_to_queue),
        )
        .route(
            "/api/video/queue/remove/{video_id}",
            post(video_queue_api::remove_from_queue),
        )
        .route("/api/video/queue/clear", post(video_queue_api::clear_queue))
        .route(
            "/api/video/queue/skip-to/{index}",
            post(video_queue_api::skip_to_queue_index),
        )
        .route(
            "/api/video/queue/next",
            post(video_queue_api::next_in_queue),
        )
        .route(
            "/api/video/queue/previous",
            post(video_queue_api::previous_in_queue),
        )
        // Video browse / progress / scan API
        .route("/api/video/videos", get(video_api::get_all_videos))
        .route(
            "/api/video/content-type/{content_type}",
            get(video_api::get_videos_by_content_type),
        )
        .route(
            "/api/video/continue-watching",
            get(video_api::get_continue_watching),
        )
        .route("/api/video/shows", get(video_api::get_all_series_titles))
        .route(
            "/api/video/shows/{series_title}/seasons",
            get(video_api::get_seasons_for_series),
        )
        .route(
            "/api/video/shows/{series_title}/seasons/{season_number}/episodes",
            get(video_api::get_episodes_for_season),
        )
        .route("/api/video/movies", get(video_api::get_all_movies))
        .route("/api/video/genres", get(video_api::get_all_genres))
        .route(
            "/api/video/genres/multiple",
            get(video_api::get_videos_by_multiple_genres),
        )
        .route(
            "/api/video/genre/{genre_slug}",
            get(video_api::get_videos_by_genre),
        )
        .route(
            "/api/video/genre/{genre_slug}/recommendations",
            get(video_api::get_recommended_by_genre),
        )
        .route(
            "/api/video/carousels/genre",
            get(video_api::get_all_genre_carousels),
        )
        .route("/api/video/watchlist", get(video_api::get_watchlist))
        .route(
            "/api/video/watchlist/toggle/{video_id}",
            post(video_api::toggle_watchlist),
        )
        .route(
            "/api/video/progress/{video_id}/toggle-watched",
            post(video_api::toggle_watched),
        )
        .route(
            "/api/video/progress/{video_id}/remove-from-continue-watching",
            post(video_api::remove_from_continue_watching),
        )
        .route(
            "/api/video/progress/{video_id}",
            post(video_api::report_progress),
        )
        .route("/api/video/scan", post(video_api::scan_video_library))
        .route("/api/video/scan/movies", post(video_api::scan_movies))
        .route("/api/video/scan/tvshows", post(video_api::scan_tv_shows))
        .route("/api/video/scan-status", get(video_api::get_scan_status))
        .route(
            "/api/video/reload-metadata",
            post(video_api::reload_video_metadata),
        )
        .route(
            "/api/video/reload-metadata/{video_id}",
            post(video_api::reload_single_video_metadata),
        )
        .route(
            "/api/video/metadata/{video_id}/reload",
            post(video_api::reload_metadata_for_video),
        )
        .route(
            "/api/video/metadata/series/{series_title}/reload",
            post(video_api::reload_metadata_for_series),
        )
        .route(
            "/api/video/metadata/series/{series_title}/season/{season_number}/reload",
            post(video_api::reload_metadata_for_season),
        )
        .route(
            "/api/video/reset-database",
            post(video_api::reset_video_database),
        )
        .route(
            "/api/video/clear-history",
            post(video_api::clear_video_history),
        )
        .route("/api/video/clear-all", post(video_api::clear_all_videos))
        .route(
            "/api/video/regenerate-thumbnails",
            post(thumbnails_api::regenerate_thumbnails),
        )
        // HLS session engine
        .route(
            "/api/hls/session/{session_id}",
            post(hls_api::create_session).delete(hls_api::destroy_session),
        )
        .route(
            "/api/hls/session/{session_id}/keepalive",
            post(hls_api::keepalive_session),
        )
        .route("/api/hls/master/{file}", get(hls_api::get_master_playlist))
        .route(
            "/api/hls/playlist/{session_id}/{file}",
            get(hls_api::get_variant_playlist),
        )
        .route(
            "/api/hls/media/{session_id}/{variant}/init.mp4",
            get(hls_api::get_init_segment),
        )
        .route(
            "/api/hls/media/{session_id}/{variant}/{segment}",
            get(hls_api::get_segment),
        )
        // Video metadata management (VideoManagementApi)
        .route("/api/video/manage", get(video_manage_api::get_manage_panel))
        .route(
            "/api/video/manage/series/{series_title}",
            get(video_manage_api::get_series_episodes_panel),
        )
        .route(
            "/api/video/manage/needs-attention",
            get(video_manage_api::get_needs_attention_panel),
        )
        .route(
            "/api/video/manage/maintenance/repair-durations",
            get(duration_repair::get_duration_repair_status)
                .post(duration_repair::start_duration_repair),
        )
        .route("/api/video/manage/edit/{id}", get(video_manage_api::get_edit_fragment))
        .route("/api/video/manage/edit-series/{series_title}", get(video_manage_api::get_edit_series_fragment))
        .route("/api/video/manage/update/{id}", post(video_manage_api::update_video))
        .route("/api/video/manage/series/update", post(video_manage_api::update_series))
        .route("/api/video/manage/series/rescan", post(video_manage_api::rescan_series))
        .route(
            "/api/video/manage/series/update-and-refetch",
            post(video_manage_api::update_series_and_refetch),
        )
        .route(
            "/api/video/manage/series/refetch-images",
            post(video_manage_api::refetch_series_images),
        )
        .route(
            "/api/video/manage/series/force-refresh",
            post(video_manage_api::force_refresh_series),
        )
        .route(
            "/api/video/manage/movie/force-refresh",
            post(video_manage_api::force_refresh_movie),
        )
        .route("/api/video/manage/titles/clean-brackets", post(video_manage_api::clean_bracketed_titles))
        .route(
            "/api/video/genres/scan",
            post(video_category_api::scan_categories),
        )
        .route(
            "/api/video/genres/scan-status",
            get(video_category_api::get_scan_status),
        )
        .route(
            "/api/video/genres/scan-series/{series_title}",
            post(video_category_api::scan_series_categories),
        )
        .route(
            "/api/video/resolve/{token}",
            get(video_resolve_api::resolve_auto),
        )
        .route(
            "/api/video/resolve/{kind}/{token}",
            get(video_resolve_api::resolve_typed),
        )
        .route("/wasm/{name}", get(wasm_api::get_wasm))
        .route("/api/admin/activity", get(activity_api::get_activity))
        .route(
            "/api/admin/activity/history",
            get(activity_api::activity_history),
        )
        .route(
            "/api/admin/activity/player-failures",
            get(activity_api::player_failures),
        )
        .route(
            "/api/admin/activity/hls/{session_id}/stop",
            post(activity_api::stop_hls),
        )
        .route(
            "/api/admin/activity/xtream/{session_id}/stop",
            post(activity_api::stop_xtream),
        )
        .route(
            "/api/admin/activity/login/{session_id}/stop",
            post(activity_api::stop_login),
        )
        .route(
            "/api/admin/stats/transcoding",
            get(activity_api::transcoding_stats),
        )
        .route(
            "/api/admin/xtream-categories/titles",
            get(xtream_category_admin_api::list_titles),
        )
        .route(
            "/api/admin/xtream-categories/genres",
            get(xtream_category_admin_api::list_genres),
        )
        .route(
            "/api/admin/xtream-categories/titles/bulk-genres",
            put(xtream_category_admin_api::bulk_assign_genres),
        )
        .route(
            "/api/admin/xtream-categories/titles/bulk-primary",
            put(xtream_category_admin_api::bulk_set_primary),
        )
        .route(
            "/api/admin/xtream-categories/titles/{kind}/{id}",
            get(xtream_category_admin_api::get_title_genres)
                .put(xtream_category_admin_api::set_title_genres),
        )
        .route("/art/movie/{file}", get(artwork_api::movie_artwork))
        .route("/art/series/{file}", get(artwork_api::series_artwork))
        .route(
            "/art/seriesbackdrop/{file}",
            get(artwork_api::series_backdrop_artwork),
        )
        .route(
            "/movie/{username}/{password}/{file}",
            get(xtream_stream_api::stream_movie),
        )
        .route(
            "/series/{username}/{password}/{file}",
            get(xtream_stream_api::stream_series),
        )
        .route(
            "/live/{username}/{password}/{file}",
            get(xtream_stream_api::stream_live),
        )
        .route(
            "/timeshift/{username}/{password}/{duration}/{start}/{channel_file}",
            get(xtream_stream_api::stream_timeshift),
        )
        .route(
            "/streaming/timeshift.php",
            get(xtream_stream_api::stream_timeshift_query),
        )
        .route("/player_api.php", get(xtream_api::handle_request))
        .route(
            "/player_api.php/proxy/stream",
            get(xtream_api::proxy_stream_handler),
        )
        .route("/get.php", get(iptv_public_api::get_php))
        .route("/xmltv.php", get(iptv_public_api::xmltv_php))
        .route("/api/epg/import", post(iptv_public_api::epg_import))
        .route("/api/epg/status", get(iptv_public_api::epg_status))
        .route("/api/video/m3u/import", post(m3u_api::import_playlist))
        .route("/api/video/m3u/playlists", get(m3u_api::list_playlists))
        .route("/api/video/m3u/channels", get(m3u_api::list_channels))
        .route(
            "/api/video/m3u/channels/{id}",
            delete(m3u_api::delete_channel),
        )
        .route(
            "/api/video/m3u/channels/{id}/status",
            post(m3u_api::update_channel_status),
        )
        .route(
            "/api/video/m3u/channels/{id}/favorite",
            post(m3u_api::toggle_favorite),
        )
        .route("/api/video/m3u/check-status", post(m3u_api::check_status))
        .route("/api/video/m3u/groups", get(m3u_api::list_groups))
        .route("/api/video/m3u/stream/{id}", get(m3u_api::stream_channel))
        .route(
            "/api/video/m3u/refresh/{id}",
            post(m3u_api::refresh_playlist),
        )
        .route(
            "/api/video/m3u/{id}",
            put(m3u_api::update_playlist).delete(m3u_api::delete_playlist),
        )
        .route("/api/video/external/fragment", get(external_video_api::get_fragment))
        .route("/api/video/external/list", get(external_video_api::list))
        .route("/api/video/external/create", post(external_video_api::create))
        .route("/api/video/external/proxy/stream", get(external_video_api::proxy_stream))
        .route("/api/video/external/series-titles", get(external_video_api::series_titles))
        .route(
            "/api/video/external/series/{series_title}/seasons",
            get(external_video_api::series_seasons),
        )
        .route(
            "/api/video/external/series/{series_title}/seasons/{season_number}/episodes",
            get(external_video_api::series_episodes),
        )
        .route("/api/video/external/movies", get(external_video_api::movies))
        .route(
            "/api/video/external/{id}",
            get(external_video_api::get)
                .put(external_video_api::update)
                .delete(external_video_api::delete),
        )
        .route(
            "/api/video/external/{id}/progress",
            post(external_video_api::update_progress),
        )
        .route("/api/video/manage/prune-missing", post(video_manage_api::prune_missing))
        .route(
            "/api/video/manage/split/analyze",
            post(video_manage_api::split_analyze),
        )
        .route(
            "/api/video/manage/split/apply",
            post(video_manage_api::split_apply),
        )
        .route("/api/video/manage/ignore", post(video_manage_api::set_metadata_ignored))
        .route("/api/video/manage/ignore-series", post(video_manage_api::set_series_metadata_ignored))
        .route("/api/video/manage/unlock-title/{id}", post(video_manage_api::unlock_title))
        .route("/api/video/manage/unlock-series", post(video_manage_api::unlock_series))
        .route("/api/video/manage/rename-series", post(video_manage_api::rename_series))
        .route("/api/video/manage/mass-rename-episodes", post(video_manage_api::mass_rename_episodes))
        .route(
            "/api/video/manage/convert/batch",
            post(video_manage_api::start_batch_conversion),
        )
        .route(
            "/api/video/manage/convert/batch/status/{batch_id}",
            get(video_manage_api::get_batch_status),
        )
        .route(
            "/api/video/manage/convert/{id}",
            post(video_manage_api::start_conversion),
        )
        .route(
            "/api/video/manage/convert/status/{job_id}",
            get(video_manage_api::get_conversion_status),
        )
        .route(
            "/api/video/manage/convert/cancel/{job_id}",
            post(video_manage_api::cancel_conversion_job),
        )
        .route(
            "/api/video/manage/convert/batch/{batch_id}/cancel",
            post(video_manage_api::cancel_conversion_batch),
        )
        // Video library optimizer (persistent queue, auto-optimize worker)
        .route(
            "/api/video/manage/optimize",
            get(video_optimizer_api::get_optimizer_panel),
        )
        .route(
            "/api/video/manage/optimize/status",
            get(video_optimizer_api::get_optimizer_status),
        )
        .route(
            "/api/video/manage/optimize/inventory",
            get(video_optimizer_api::get_optimizer_inventory),
        )
        .route(
            "/api/video/manage/optimize/config",
            post(video_optimizer_api::update_optimizer_config),
        )
        .route(
            "/api/video/manage/optimize/enqueue",
            post(video_optimizer_api::enqueue_optimizer_jobs),
        )
        .route(
            "/api/video/manage/optimize/cancel",
            post(video_optimizer_api::cancel_optimizer_jobs),
        )
        .route(
            "/api/video/manage/re-enrich/{id}",
            post(video_manage_api::re_enrich_video),
        )
        .route(
            "/api/video/manage/search-enrich/{id}",
            post(video_manage_api::search_enrich_video),
        )
        .route(
            "/api/video/manage/verification",
            get(video_manage_api::get_verification_panel),
        )
        .route(
            "/api/video/manage/verification/preview/{id}",
            get(video_manage_api::get_verification_preview),
        )
        .route(
            "/api/video/manage/verification/apply/{id}",
            post(video_manage_api::apply_verification),
        )
        .route(
            "/api/video/manage/verification/re-enrich-blind/{id}",
            post(video_manage_api::re_enrich_blind),
        )
        // Standardization / asset rename queue (StandardizationApi)
        .route("/api/standardize/start", post(standardization_api::start_standardization))
        .route("/api/standardize/status", get(standardization_api::get_status))
        .route("/api/standardize/queue/{video_id}", post(standardization_api::queue_video))
        .route("/api/standardize/clear", post(standardization_api::clear_queue))
        // QR pairing for TV clients (PairingAPI)
        .route("/api/pairing/start", post(pairing_api::start))
        .route("/api/pairing/land/{code}", get(pairing_api::land))
        .route("/api/pairing/claim", post(pairing_api::claim))
        .route("/api/pairing/redeem", post(pairing_api::redeem))
        // Genre management / seeding (GenreAPI)
        .route("/api/genres/seed", post(genre_api::seed_genres))
        .route("/api/genres/auto-assign", post(genre_api::auto_assign_genres))
        .route("/api/genres/rebuild", post(genre_api::rebuild_genres))
        .route("/api/genres/stats", get(genre_api::get_genre_stats))
        .route("/api/genres/validate", get(genre_api::validate_genres))
        // Series API (SeriesAPI)
        .route("/api/series", get(series_api::list_series).post(series_api::create_series))
        .route("/api/series/{id}", get(series_api::get_series).put(series_api::update_series).delete(series_api::delete_series))
        .route("/api/series/{id}/episodes", get(series_api::get_series_episodes))
        // Media library requests (MediaRequestResource)
        .route("/api/library/requests", get(library_requests_api::list_requests).post(library_requests_api::create_request))
        .route("/api/library/requests/{id}", axum::routing::patch(library_requests_api::update_request_status))
        // Collections (CollectionApi + CollectionPlaybackAPI + CollectionUiApi)
        .route("/api/collections", get(collections_api::list_collections).post(collections_api::create_collection))
        .route("/api/collections/my", get(collections_api::list_my_collections))
        .route("/api/collections/progress/in-progress", get(collections_api::get_in_progress_collections))
        .route("/api/collections/entries/{entry_id}", put(collections_api::update_collection_entry).delete(collections_api::delete_collection_entry))
        .route("/api/collections/{id}", get(collections_api::get_collection).put(collections_api::update_collection).delete(collections_api::delete_collection))
        .route("/api/collections/{id}/entries", get(collections_api::get_collection_entries).post(collections_api::add_collection_entry))
        .route("/api/collections/{id}/entries/reorder", put(collections_api::reorder_collection_entries))
        .route("/api/collections/{id}/entries/{entry_id}/play-next", post(collections_api::play_next_entry))
        .route("/api/collections/{id}/entries/{entry_id}/add-to-queue", post(collections_api::add_entry_to_queue))
        .route("/api/collections/{id}/play", post(collections_api::play_collection))
        .route("/api/collections/{id}/progress", get(collections_api::get_collection_progress).post(collections_api::update_collection_progress))
        // Video UI fragments (VideoUiApi first batch)
        .route("/api/video/ui/collections-fragment", get(collections_ui::collections_fragment))
        .route("/api/video/ui/collections-fragment-more", get(collections_ui::collections_fragment_more))
        .route("/api/video/ui/collections/{collection_id}/entries-fragment", get(collections_ui::collection_entries_fragment))
        .route("/api/video/ui/cinema-home-fragment", get(cinema_home::cinema_home_fragment))
        .route("/api/video/ui/playback-fragment", get(playback_ui::playback_fragment))
        .route("/api/video/ui/optimized-carousels", get(playback_ui::optimized_carousels))
        .route("/api/video/ui/hero-fragment", get(video_ui::hero_fragment))
        .route("/api/video/ui/movies-fragment", get(video_ui::movies_fragment))
        .route("/api/video/ui/movies-fragment-more", get(video_ui::movies_fragment_more))
        .route("/api/video/ui/shows-fragment", get(video_ui::shows_fragment))
        .route("/api/video/ui/shows-fragment-more", get(video_ui::shows_fragment_more))
        .route("/api/video/ui/shows/{series_title}/seasons-fragment", get(video_ui::seasons_fragment))
        .route(
            "/api/video/ui/shows/{series_title}/seasons/{season_number}/episodes-fragment",
            get(video_ui::episodes_fragment),
        )
        .route(
            "/api/video/ui/shows/{series_title}/seasons/{season_number}/folders/{folder_name}/episodes-fragment",
            get(video_ui::folder_episodes_fragment),
        )
        .route(
            "/api/video/ui/shows/{series_title}/extras/{content_type}/episodes-fragment",
            get(video_ui::extras_episodes_fragment),
        )
        .route("/api/video/ui/history-fragment", get(video_ui::history_fragment))
        .route("/api/video/ui/history-fragment-more", get(video_ui::history_fragment_more))
        .route("/api/video/ui/admin-history-fragment", get(video_ui::admin_history_fragment))
        .route("/api/video/ui/admin-history-fragment-more", get(video_ui::admin_history_fragment_more))
        .route("/api/video/ui/watchlist-fragment", get(video_ui::watchlist_fragment))
        .route("/api/video/ui/watchlist-fragment-more", get(video_ui::watchlist_fragment_more))
        .route("/api/video/ui/details-fragment/{video_id}", get(video_ui::details_fragment))
        .route("/api/video/ui/subtitle-selector-fragment", get(video_ui::subtitle_selector_fragment))
        .route("/api/video/ui/subtitle-settings-fragment", get(video_ui::subtitle_settings_fragment))
        .route("/api/video/ui/live-tv-fragment", get(video_ui::live_tv_fragment))
        .route(
            "/api/video/ui/live-channel-playback-fragment",
            get(video_ui::live_channel_playback_fragment),
        )
        .route(
            "/api/video/ui/search-external",
            get(video_ui::search_external),
        )
        .route(
            "/api/video/ui/external-details",
            get(video_ui::external_details),
        )
        .route(
            "/api/video/ui/external-season",
            get(video_ui::external_season),
        )
        .route("/api/video/ui/suggestion-fragment", get(video_ui::suggestion_fragment))
        .route("/api/video/ui/suggestion", post(video_ui::submit_suggestion))
        .route("/api/video/ui/suggestion/{id}", delete(video_ui::delete_suggestion))
        .route("/api/video/ui/admin-suggestions-fragment", get(video_ui::admin_suggestions_fragment))
        .route("/api/video/ui/requests-fragment", get(video_ui::requests_fragment))
        .route("/api/video/ui/now-playing-fragment", get(video_ui::now_playing_fragment))
        .route("/api/video/ui/now-playing-carousel", get(video_ui::now_playing_carousel))
        .route("/api/video/ui/series/{series_title}/episodes", get(video_ui::series_episodes_json))        // Thumbnails, media images, storyboards
        .route(
            "/api/video/thumbnail/batch",
            get(thumbnails_api::get_batch_thumbnails),
        )
        .route(
            "/api/video/thumbnail-status",
            get(thumbnails_api::get_thumbnail_status),
        )
        .route(
            "/api/video/thumbnail/{video_id}",
            get(thumbnails_api::get_thumbnail),
        )
        .route(
            "/api/video/thumbnail/{video_id}/fetch",
            post(thumbnails_api::fetch_thumbnail),
        )
        .route(
            "/api/video/thumbnail/{video_id}/extract",
            post(thumbnails_api::extract_thumbnail),
        )
        .route(
            "/api/video/poster/{video_id}",
            get(thumbnails_api::get_poster),
        )
        .route(
            "/api/video/backdrop/{video_id}",
            get(thumbnails_api::get_backdrop),
        )
        .route("/api/video/hero/{video_id}", get(thumbnails_api::get_hero))
        .route("/api/video/logo/{video_id}", get(thumbnails_api::get_logo))
        .route(
            "/api/video/storyboard/{video_id}",
            get(thumbnails_api::get_storyboard),
        )
        .route(
            "/api/video/storyboard/{video_id}/tiles",
            get(thumbnails_api::get_storyboard_tiles),
        )
        .route(
            "/api/video/storyboard/{video_id}/metadata",
            get(thumbnails_api::get_storyboard_metadata),
        )
        .route(
            "/api/series/{series_id}/poster",
            get(thumbnails_api::get_series_poster),
        )
        .route(
            "/api/series/{series_id}/backdrop",
            get(thumbnails_api::get_series_backdrop),
        )
        .route(
            "/api/series/{series_id}/logo",
            get(thumbnails_api::get_series_logo),
        )
        .route(
            "/api/series/{series_id}/hero",
            get(thumbnails_api::get_series_hero),
        )
        .route(
            "/api/video/subtitles/track/{track_id}",
            get(subtitle_api::stream_subtitle),
        )
        .route(
            "/api/video/subtitles/track/{track_id}/raw",
            get(subtitle_api::stream_raw_subtitle),
        )
        .route(
            "/api/video/subtitles/preference",
            post(subtitle_api::set_subtitle_preference),
        )
        .route(
            "/api/video/subtitles/per-video-preference",
            post(subtitle_api::set_per_video_preference),
        )
        .route(
            "/api/video/subtitles/{video_id}",
            get(subtitle_api::get_subtitle_tracks),
        )
        .route(
            "/api/video/subtitles/{video_id}/local-files",
            get(subtitle_api::local_files),
        )
        .route(
            "/api/video/subtitles/{video_id}/add-local",
            post(subtitle_api::add_local),
        )
        .route(
            "/api/video/subtitles/{video_id}/upload",
            post(subtitle_api::upload_subtitle),
        )
        .route(
            "/api/video/subtitles/{video_id}/generate",
            post(subtitle_api::generate_subtitle),
        )
        .route(
            "/api/video/subtitles/{video_id}/generate/status",
            get(subtitle_api::generation_status),
        )
        .route(
            "/api/video/subtitles/{video_id}/generate/cancel",
            post(subtitle_api::cancel_generation),
        )
        .route(
            "/api/video/subtitles/{video_id}/translate",
            post(subtitle_api::translate_subtitle),
        )
        // AI subtitles (AiSubtitleApi)
        .route(
            "/api/ai-subtitles/videos",
            get(ai_subtitle_api::list_videos),
        )
        .route("/api/ai-subtitles/shows", get(ai_subtitle_api::list_shows))
        .route(
            "/api/ai-subtitles/shows/{series_title}/episodes",
            get(ai_subtitle_api::list_show_episodes),
        )
        .route(
            "/api/ai-subtitles/generate",
            post(ai_subtitle_api::generate),
        )
        .route("/api/ai-subtitles/status", get(ai_subtitle_api::status))
        .route(
            "/api/ai-subtitles/completed",
            get(ai_subtitle_api::completed),
        )
        .route(
            "/api/ai-subtitles/track/{track_id}",
            delete(ai_subtitle_api::delete_track),
        )
        .route("/api/ai-subtitles/cancel", post(ai_subtitle_api::cancel))
        .route(
            "/api/ai-subtitles/languages",
            get(ai_subtitle_api::languages),
        )
        .route(
            "/api/video/backfill-images",
            post(thumbnails_api::backfill_images),
        )
        .route(
            "/api/video/backfill/imdb",
            post(imdb_backfill_api::start_imdb_backfill),
        )
        .route(
            "/api/video/backfill/imdb/status",
            get(imdb_backfill_api::get_imdb_backfill_status),
        )
        .route(
            "/api/video/stream/{video_id}/mode",
            get(video_stream_api::stream_mode),
        )
        .route(
            "/api/video/stream/{target}",
            get(video_stream_api::stream_video),
        )
        .route(
            "/api/video/download/{target}",
            get(video_stream_api::download_video),
        )
        .route(
            "/api/video/series/{series_id}",
            get(video_api::get_videos_by_series),
        )
        .route(
            "/api/video/{video_id}/audio-tracks",
            get(video_api::get_video_audio_tracks),
        )
        .route("/api/video/{video_id}", get(video_api::get_video))
        // Video WebSocket
        .route("/api/video/ws/{profile_id}", get(video_ws::video_ws))
        // Static assets (css, js, lib, icons, images) - unchanged Java resources.
        .fallback_service(ServeDir::new(static_dir))
        // JAX-RS answers 404 when a `@PathParam` cannot be converted to its
        // declared numeric/boolean type; axum's `Path` rejection is a plain
        // `400 Invalid URL: ...` text body.
        .layer(axum::middleware::from_fn(
            middleware::map_path_rejection_to_not_found,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::auth_middleware,
        ))
        .layer(axum::middleware::from_fn(
            middleware::cache_headers_middleware,
        ))
        // Added last = outermost: strip unsupported Accept-Encoding values
        // before tower-http's compression middleware can turn them into 406.
        .layer(compression)
        .layer(axum::middleware::from_fn(
            middleware::normalize_accept_encoding,
        ))
        // Quarkus `quarkus.http.cors.*` configuration from Java
        // application.properties. Runs before the application filters, like the
        // Vert.x CORS handler.
        .layer(cors_layer())
        // Added last = outermost: counts the app's own request/response body
        // bytes for the Activity Bandwidth tile (see network_stats.rs).
        .layer(axum::middleware::from_fn(middleware::track_app_network))
        .with_state(state)
}

/// CORS policy matching the Java `application.properties`:
/// origins `http://localhost:8080,http://127.0.0.1:8080,http://192.168.100.99:8080,https://music.playdeca.com`,
/// methods `GET,POST,PUT,DELETE,OPTIONS` and the listed request headers.
fn cors_layer() -> CorsLayer {
    let origins = [
        "http://localhost:8080",
        "http://127.0.0.1:8080",
        "http://192.168.100.99:8080",
        "https://music.playdeca.com",
    ]
    .into_iter()
    .map(HeaderValue::from_static)
    .collect::<Vec<_>>();
    let headers = [
        header::CONTENT_TYPE,
        header::AUTHORIZATION,
        HeaderName::from_static("x-jmedia-sync-key"),
        HeaderName::from_static("x-user-id"),
        HeaderName::from_static("hx-request"),
        HeaderName::from_static("hx-boosted"),
        HeaderName::from_static("hx-trigger"),
        HeaderName::from_static("hx-trigger-name"),
        HeaderName::from_static("hx-target"),
        HeaderName::from_static("hx-current-url"),
        HeaderName::from_static("hx-prompt"),
    ];
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(headers)
        .max_age(std::time::Duration::from_secs(24 * 60 * 60))
}
