use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use jmedia_core::auth::generate_bootstrap_password;
use jmedia_db::DbKind;
use jmedia_server::config::Config;
use jmedia_server::rate_limit::RateLimiter;
use jmedia_server::{AppState, app, logging};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_env()?;

    // Directories before logging init (async fs; no blocking calls on the runtime).
    tokio::fs::create_dir_all(&cfg.home_dir)
        .await
        .with_context(|| format!("creating home dir {}", cfg.home_dir.display()))?;
    tokio::fs::create_dir_all(&cfg.log_dir)
        .await
        .with_context(|| format!("creating log dir {}", cfg.log_dir.display()))?;

    let _log_guard = logging::init(&cfg.log_dir, cfg.max_log_files)?;
    jmedia_server::activity_snapshot::mark_server_started();
    tracing::info!("JMedia (Rust) {} starting", jmedia_core::VERSION);

    // SingleInstanceGuard (@Priority(1)): hold app.lock before opening DBs.
    let _instance_guard =
        jmedia_server::startup_guards::acquire_single_instance(&cfg.home_dir).await?;
    // OrphanProcessReaper: kill leftover ffmpeg/python/yt-dlp tool processes.
    jmedia_server::startup_guards::spawn_orphan_reaper();

    let settings = open_db(&cfg, DbKind::Settings).await?;
    let music = open_db(&cfg, DbKind::Music).await?;
    let video = open_db(&cfg, DbKind::Video).await?;

    bootstrap_admin(&settings).await?;

    // VideoFavoriteBackfill (idempotent startup migration): copy the legacy
    // global `video.favorite` flag into per-profile video_progress rows.
    match jmedia_db::repo::list_all_profiles(&settings).await {
        Ok(profiles) => {
            let profile_ids: Vec<i64> = profiles.iter().map(|p| p.id).collect();
            match jmedia_db::video_repo::backfill_favorites_from_legacy(&video, &profile_ids).await
            {
                Ok(filled) if filled > 0 => tracing::info!(
                    "[VideoFavoriteBackfill] Marked {} VideoState row(s) favorite from legacy column",
                    filled
                ),
                Ok(_) => {}
                Err(e) => tracing::error!(
                    "[VideoFavoriteBackfill] Backfill failed unexpectedly: {}",
                    e
                ),
            }
        }
        Err(e) => tracing::error!(
            "[VideoFavoriteBackfill] Could not load profiles for favorite backfill: {}",
            e
        ),
    }

    let config = Arc::new(cfg.clone());
    let music_handle = jmedia_server::music_controller::MusicHandle::spawn(
        music.clone(),
        settings.clone(),
        config.clone(),
    );
    // Startup reconciliation: no video can still be playing after a restart.
    if let Err(e) = jmedia_db::video_repo::reset_runtime_flags(&video).await {
        tracing::warn!("Could not reset video runtime flags at startup: {}", e);
    }
    let video_ctrl =
        jmedia_server::video_controller::VideoHandle::spawn(video.clone(), config.clone());
    // Startup reconciliation: no Xtream playback survives a restart.
    jmedia_server::xtream_session::close_active_on_startup(&video).await;
    let video_scan = Arc::new(jmedia_video::scanner::ScanProgress::new());
    let hls = Arc::new(jmedia_server::hls::HlsManager::new());
    let thumbs = Arc::new(jmedia_server::thumbnails::ThumbnailService::new(
        cfg.home_dir.clone(),
    ));
    let standardize = jmedia_server::standardization_api::StandardizationQueue::spawn(
        video.clone(),
        thumbs.clone(),
    );
    // Initial asset standardization pass on startup (RenameQueueProcessor @PostConstruct).
    standardize.enqueue_all(&video).await;
    let player_failures =
        Arc::new(jmedia_server::activity::PlayerFailureService::load(cfg.home_dir.clone()).await);
    let gpu = Arc::new(jmedia_server::gpu_detection::GpuDetectionService::new());
    let gpu_scheduler = Arc::new(jmedia_server::gpu_scheduler::GpuScheduler::with_gpu(
        gpu.clone(),
    ));
    let ffmpeg = Arc::new(
        jmedia_server::ffmpeg_discovery::FfmpegDiscoveryService::with_scheduler(
            gpu.clone(),
            gpu_scheduler.clone(),
        ),
    );
    let hdr_tone_map =
        Arc::new(jmedia_server::hdr_tone_map::HdrToneMapService::with_discovery(ffmpeg.clone()));
    let keyframe_index = Arc::new(jmedia_server::keyframe_index::KeyframeIndexService::new());
    let segment_cache = Arc::new(jmedia_server::segment_cache::SegmentCacheService::new(
        settings.clone(),
        video.clone(),
        config.clone(),
    ));
    let transcoding = jmedia_server::transcoding_service::TranscodingService::new(
        settings.clone(),
        video.clone(),
        config.clone(),
        ffmpeg.clone(),
        gpu.clone(),
        gpu_scheduler.clone(),
        hdr_tone_map.clone(),
        segment_cache.clone(),
    )
    .await;
    let import_status_hub = Arc::new(jmedia_server::installation::ImportStatusHub::new());
    let installation = Arc::new(jmedia_server::installation::InstallationService::new(
        import_status_hub,
    ));
    let import = Arc::new(jmedia_server::import_service::ImportService::new(
        installation.clone(),
        settings.clone(),
        music.clone(),
        music_handle.clone(),
        config.clone(),
    ));
    let parakeet = Arc::new(jmedia_server::parakeet::ParakeetService::new(
        cfg.home_dir.clone(),
        settings.clone(),
        video.clone(),
        cfg.default_music_path.clone(),
        cfg.default_video_path.clone(),
    ));
    let ai_subtitles = Arc::new(jmedia_server::ai_subtitle_api::AiSubtitleJobService::new(
        parakeet.clone(),
        video.clone(),
    ));
    let metadata_enrichment =
        Arc::new(jmedia_server::metadata_enrichment_worker::MetadataEnrichmentWorker::new());
    let audio_analysis = Arc::new(jmedia_server::audio_analysis::AudioAnalysisService::new());
    let dj_enrichment = Arc::new(jmedia_server::dj_enrichment::DjEnrichmentService::new());
    let state = AppState {
        settings,
        music_db: music,
        video_db: video,
        config: config.clone(),
        rate_limiter: Arc::new(RateLimiter::new()),
        music: music_handle,
        templates: Arc::new(
            jmedia_server::qute::TemplateEngine::preload(config.assets_dir.join("templates"))
                .await
                .map_err(anyhow::Error::msg)
                .context("loading HTML templates")?,
        ),
        video_ctrl,
        video_scan,
        hls: hls.clone(),
        thumbs,
        standardize,
        duration_repair: Arc::new(jmedia_server::duration_repair::DurationRepairService::new()),
        live_playback: Arc::new(jmedia_server::live_playback::LivePlaybackRegistry::new()),
        progressive_playback: Arc::new(
            jmedia_server::progressive_playback::ProgressivePlaybackRegistry::new(),
        ),
        ws_sessions: Arc::new(jmedia_server::ws_sessions::WsSessionRegistry::new()),
        audit: Arc::new(jmedia_server::activity::AdminAuditService::new()),
        player_failures,
        gpu,
        ffmpeg,
        sync: Arc::new(jmedia_server::sync_service::SyncService::new()),
        tmdb: Arc::new(jmedia_server::tmdb_catalog::TmdbCatalogService::new()),
        imdb_backfill: Arc::new(jmedia_server::imdb_backfill::ImdbIdBackfillService::new()),
        video_enrichment: Arc::new(
            jmedia_server::video_enrichment_worker::VideoEnrichmentWorker::new(),
        ),
        video_conversion: Arc::new(jmedia_server::video_conversion::VideoConversionService::new()),
        installation,
        import,
        weekly_import: Arc::new(jmedia_server::weekly_import::WeeklyImportService::new()),
        parakeet,
        ai_subtitles,
        music_enrichment: Arc::new(jmedia_server::music_enrichment::MusicEnrichmentService::new()),
        metadata_enrichment: metadata_enrichment.clone(),
        audio_analysis,
        dj_enrichment,
        keyframe_index,
        segment_cache,
        transcoding,
    };

    let _transcode_cleanup_tasks = state.transcoding.spawn_cleanup();

    // VideoImportService.onStart -> resumeInterruptedScan (also registers the
    // videoScanThreads disabled gate used by all scanner entry points).
    jmedia_server::scan_resume::resume_interrupted_scan(state.clone()).await;

    // Local-only startup pass (ImdbIdBackfillService.onStartup): copy the show
    // IMDb/TMDb ids already known on any episode across its series siblings.
    let propagation_db = state.video_db.clone();
    tokio::spawn(async move {
        let filled = jmedia_server::imdb_backfill::propagate_known_show_ids(&propagation_db).await;
        tracing::debug!(
            "startup metadata propagation finished: {} episode IMDb id(s) filled",
            filled
        );
    });

    // VideoEnrichmentWorker @PostConstruct + delayed startup sweeps.
    state.video_enrichment.init_startup(&state).await;

    // DatabaseMigration deferred data backfills (extras reclassification and
    // absolute-numbering remap), tracked in migration_state. Java defaults to
    // 60s so they never block the listener.
    let startup_backfill_delay_secs = std::env::var("JMEDIA_STARTUP_BACKFILL_DELAY_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60);
    let backfill_video_db = state.video_db.clone();
    let backfill_settings = state.settings.clone();
    let backfill_default_music = state.config.default_music_path.clone();
    let backfill_default_video = state.config.default_video_path.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(startup_backfill_delay_secs)).await;
        let root = match jmedia_db::settings_repo::get_or_create_settings(
            &backfill_settings,
            &backfill_default_music,
            &backfill_default_video,
        )
        .await
        {
            Ok(s) => s
                .video_library_path
                .filter(|p| !p.trim().is_empty())
                .map(std::path::PathBuf::from),
            Err(e) => {
                tracing::warn!(
                    "Startup backfills: could not load video library path, using filename fallback: {}",
                    e
                );
                None
            }
        };
        jmedia_video::scanner::run_startup_backfills(&backfill_video_db, root.as_deref()).await;
    });

    // SongEnrichmentBackfill @Startup: one-time cache migration after 30 s.
    // Internal test seam: JMEDIA_SONG_BACKFILL_DELAY_SECS overrides the delay.
    let backfill_delay_secs = std::env::var("JMEDIA_SONG_BACKFILL_DELAY_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30);
    let backfill_music_db = state.music_db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(backfill_delay_secs)).await;
        jmedia_server::song_enrichment::backfill_from_library(&backfill_music_db).await;
    });

    // MusicGenreBackfillService @Startup: one-time genre link backfill after 20 s.
    let genre_backfill_delay_secs = std::env::var("JMEDIA_MUSIC_GENRE_BACKFILL_DELAY_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(20);
    let genre_backfill_db = state.music_db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(genre_backfill_delay_secs)).await;
        jmedia_server::music_genre_backfill::backfill(&genre_backfill_db).await;
    });

    // Scheduled jobs: sync cron, season refresh, Xtream/session cleanup,
    // daily standardization, stream checker, listener presence, network stats.
    let _background_tasks = jmedia_server::scheduled_tasks::spawn_all(&state);
    jmedia_server::metadata_enrichment_worker::spawn_worker(
        state.clone(),
        metadata_enrichment.clone(),
    );
    state.audio_analysis.init_startup(&state).await;
    state.dj_enrichment.init_startup(&state).await;

    // VideoConversionService cleanup executor (every 5 minutes).
    let cleanup_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        interval.tick().await;
        loop {
            interval.tick().await;
            cleanup_state
                .video_conversion
                .cleanup_old_jobs(&cleanup_state)
                .await;
        }
    });

    jmedia_server::hls::spawn_cleanup(hls.clone());
    // JAX-RS matches routes with or without a trailing slash; normalize before routing.
    use tower::Layer as _;
    let router = tower_http::normalize_path::NormalizePathLayer::trim_trailing_slash()
        .layer(app(state.clone()));
    let listener = tokio::net::TcpListener::bind(cfg.bind)
        .await
        .with_context(|| format!("binding {}", cfg.bind))?;
    tracing::info!("listening on http://{}", cfg.bind);

    let desktop = jmedia_server::desktop::DesktopController::start(state.clone()).await;

    axum::serve(
        listener,
        axum::ServiceExt::<axum::extract::Request>::into_make_service_with_connect_info::<SocketAddr>(
            router,
        ),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server error")?;

    desktop.shutdown().await;
    state.dj_enrichment.stop().await;
    state.audio_analysis.shutdown().await;
    state.import.shutdown();
    jmedia_server::video_scan_executor::shutdown().await;
    hls.shutdown_all().await;
    state.transcoding.stop_all_transcoding().await;
    tracing::info!("shutdown complete");
    Ok(())
}

async fn open_db(cfg: &Config, kind: DbKind) -> anyhow::Result<sqlx::SqlitePool> {
    let path = cfg.home_dir.join(kind.file_name());
    // Parallel music scans issue concurrent reads/writes; give that pool more
    // connections than the small settings/video pools.
    let max_connections = if matches!(&kind, DbKind::Music) { 8 } else { 4 };
    let pool = jmedia_db::connect(&path, max_connections)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    jmedia_db::migrate(&pool)
        .await
        .with_context(|| format!("migrating {}", path.display()))?;
    tracing::debug!("database ready: {}", path.display());
    Ok(pool)
}

const BOOTSTRAP_ADMIN_USERNAME: &str = "admin";

/// First-run bootstrap administrator: when no account exists, create `admin`
/// with a one-time generated password and a main profile.
async fn bootstrap_admin(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    if !jmedia_db::repo::list_users(pool).await?.is_empty() {
        return Ok(());
    }
    let password = generate_bootstrap_password();
    let pw = password.clone();
    let hash = tokio::task::spawn_blocking(move || jmedia_core::auth::hash_password(&pw))
        .await
        .context("bootstrap hashing task")?
        .context("bootstrap password hashing")?;
    let id = jmedia_db::repo::create_user(pool, BOOTSTRAP_ADMIN_USERNAME, &hash, "admin").await?;
    sqlx::query("UPDATE app_user SET must_change_password = 1 WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    jmedia_db::repo::create_profile(pool, BOOTSTRAP_ADMIN_USERNAME, id, true).await?;
    tracing::info!("============================================================");
    tracing::info!("First start: created admin account with one-time password:");
    tracing::info!("    {password}");
    tracing::info!("Change it after signing in (minimum 12 characters).");
    tracing::info!("============================================================");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
