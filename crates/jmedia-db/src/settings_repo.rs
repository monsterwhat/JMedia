//! Settings-database repository for the singleton `Settings` row
//! (port of `Models/Settings/Settings.java` + `Services/SettingsService.java`).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsRow {
    pub id: i64,
    pub library_path: Option<String>,
    pub video_library_path: Option<String>,
    pub first_time_setup: Option<bool>,
    pub active_profile_ids_json: Option<String>,
    pub run_as_service: Option<bool>,
    pub output_format: Option<String>,
    pub download_threads: Option<i64>,
    pub search_threads: Option<i64>,
    pub current_version: Option<String>,
    pub last_update_check: Option<String>,
    pub auto_update_enabled: Option<bool>,
    pub thumbnail_api_delay_ms: Option<i64>,
    pub thumbnail_max_retries: Option<i64>,
    pub thumbnail_processing_threads: Option<i64>,
    pub thumbnail_prefer_api: Option<bool>,
    pub thumbnail_regenerate_on_reload: Option<bool>,
    pub tmdb_api_key: Option<String>,
    pub omdb_api_key: Option<String>,
    pub cookies_file_path: Option<String>,
    pub xtream_allow_private_stream_sources: Option<bool>,
    pub primary_source: Option<String>,
    pub secondary_source: Option<String>,
    pub youtube_enabled: Option<bool>,
    pub spotdl_enabled: Option<bool>,
    pub max_retry_attempts: Option<i64>,
    pub retry_wait_time_ms: Option<i64>,
    pub switch_strategy: Option<String>,
    pub switch_threshold: Option<i64>,
    pub enable_smart_rate_limit_handling: Option<bool>,
    pub fallback_on_long_wait: Option<bool>,
    pub max_acceptable_wait_time_ms: Option<i64>,
    pub bpm_tolerance: Option<i64>,
    pub bpm_tolerance_overrides: Option<String>,
    pub dj_mode_enabled: Option<bool>,
    pub dj_mode_sections: Option<i64>,
    pub dj_mode_trigger_percent: Option<i64>,
    pub dj_mode_bpm_tolerance: Option<i64>,
    pub dj_mode_crossfade_seconds: Option<i64>,
    pub enable_metadata_enrichment: Option<bool>,
    pub enable_bpm_extraction: Option<bool>,
    pub tmdb_enabled: Option<bool>,
    pub omdb_enabled: Option<bool>,
    pub imdb_dev_enabled: Option<bool>,
    pub tvmaze_enabled: Option<bool>,
    pub intro_db_enabled: Option<bool>,
    pub music_brainz_enabled: Option<bool>,
    pub acoustic_brainz_enabled: Option<bool>,
    pub deezer_enabled: Option<bool>,
    pub the_audio_db_enabled: Option<bool>,
    pub auto_skip_intro: Option<bool>,
    pub auto_skip_recap: Option<bool>,
    pub auto_skip_outro: Option<bool>,
    pub sync_enabled: Option<bool>,
    pub sync_schedule: Option<String>,
    pub sync_api_key: Option<String>,
    pub sync_music_enabled: Option<bool>,
    pub sync_video_enabled: Option<bool>,
    pub sync_timelines_enabled: Option<bool>,
    pub sync_playlists_enabled: Option<bool>,
    pub sync_subtitles_enabled: Option<bool>,
    pub sync_item_limit: Option<i64>,
    pub default_player: Option<String>,
    pub max_concurrent_transcodes: Option<i64>,
    pub max_complete_cache_files: Option<i64>,
    pub hardware_acceleration_enabled: Option<bool>,
    pub audio_analysis_threads: Option<i64>,
    pub analysis_worker_batch_size: Option<i64>,
    pub dj_enrichment_analysis_threads: Option<i64>,
    pub dj_enrichment_metadata_threads: Option<i64>,
    pub music_scan_threads: Option<i64>,
    pub video_scan_threads: Option<i64>,
    pub stream_check_threads: Option<i64>,
    pub video_enrichment_threads: Option<i64>,
    pub youtube_force_ipv4: Option<bool>,
    pub youtube_force_ipv6: Option<bool>,
    pub youtube_user_agent: Option<String>,
    pub youtube_extractor_args: Option<String>,
    pub youtube_impersonate: Option<String>,
    pub youtube_update_channel: Option<String>,
    pub youtube_player_client: Option<String>,
}

/// Columns in table order (used by INSERT/UPDATE statements).
const COLUMNS: &[&str] = &[
    "library_path",
    "video_library_path",
    "first_time_setup",
    "active_profile_ids_json",
    "run_as_service",
    "output_format",
    "download_threads",
    "search_threads",
    "current_version",
    "last_update_check",
    "auto_update_enabled",
    "thumbnail_api_delay_ms",
    "thumbnail_max_retries",
    "thumbnail_processing_threads",
    "thumbnail_prefer_api",
    "thumbnail_regenerate_on_reload",
    "tmdb_api_key",
    "omdb_api_key",
    "cookies_file_path",
    "xtream_allow_private_stream_sources",
    "primary_source",
    "secondary_source",
    "youtube_enabled",
    "spotdl_enabled",
    "max_retry_attempts",
    "retry_wait_time_ms",
    "switch_strategy",
    "switch_threshold",
    "enable_smart_rate_limit_handling",
    "fallback_on_long_wait",
    "max_acceptable_wait_time_ms",
    "bpm_tolerance",
    "bpm_tolerance_overrides",
    "dj_mode_enabled",
    "dj_mode_sections",
    "dj_mode_trigger_percent",
    "dj_mode_bpm_tolerance",
    "dj_mode_crossfade_seconds",
    "enable_metadata_enrichment",
    "enable_bpm_extraction",
    "tmdb_enabled",
    "omdb_enabled",
    "imdb_dev_enabled",
    "tvmaze_enabled",
    "intro_db_enabled",
    "music_brainz_enabled",
    "acoustic_brainz_enabled",
    "deezer_enabled",
    "the_audio_db_enabled",
    "auto_skip_intro",
    "auto_skip_recap",
    "auto_skip_outro",
    "sync_enabled",
    "sync_schedule",
    "sync_api_key",
    "sync_music_enabled",
    "sync_video_enabled",
    "sync_timelines_enabled",
    "sync_playlists_enabled",
    "sync_subtitles_enabled",
    "sync_item_limit",
    "default_player",
    "max_concurrent_transcodes",
    "max_complete_cache_files",
    "hardware_acceleration_enabled",
    "audio_analysis_threads",
    "analysis_worker_batch_size",
    "dj_enrichment_analysis_threads",
    "dj_enrichment_metadata_threads",
    "music_scan_threads",
    "video_scan_threads",
    "stream_check_threads",
    "video_enrichment_threads",
    "youtube_force_ipv4",
    "youtube_force_ipv6",
    "youtube_user_agent",
    "youtube_extractor_args",
    "youtube_impersonate",
    "youtube_update_channel",
    "youtube_player_client",
];

impl SettingsRow {
    pub fn default_with_paths(music_path: String, video_path: String) -> Self {
        Self {
            id: 0,
            library_path: Some(music_path),
            video_library_path: Some(video_path),
            first_time_setup: Some(true),
            active_profile_ids_json: Some("{}".to_string()),
            run_as_service: Some(false),
            output_format: Some("mp3".to_string()),
            download_threads: Some(4),
            search_threads: Some(4),
            current_version: Some("0.9.0".to_string()),
            last_update_check: None,
            auto_update_enabled: Some(true),
            thumbnail_api_delay_ms: Some(1000),
            thumbnail_max_retries: Some(3),
            thumbnail_processing_threads: Some(2),
            thumbnail_prefer_api: Some(true),
            thumbnail_regenerate_on_reload: Some(true),
            tmdb_api_key: None,
            omdb_api_key: None,
            cookies_file_path: None,
            xtream_allow_private_stream_sources: Some(false),
            primary_source: Some("YOUTUBE".to_string()),
            secondary_source: Some("SPOTDL".to_string()),
            youtube_enabled: Some(true),
            spotdl_enabled: Some(true),
            max_retry_attempts: Some(3),
            retry_wait_time_ms: Some(90_000),
            switch_strategy: Some("AFTER_FAILURES".to_string()),
            switch_threshold: Some(3),
            enable_smart_rate_limit_handling: Some(true),
            fallback_on_long_wait: Some(true),
            max_acceptable_wait_time_ms: Some(3_600_000),
            bpm_tolerance: Some(10),
            bpm_tolerance_overrides: Some("{}".to_string()),
            dj_mode_enabled: Some(false),
            dj_mode_sections: Some(12),
            dj_mode_trigger_percent: Some(15),
            dj_mode_bpm_tolerance: Some(5),
            dj_mode_crossfade_seconds: Some(8),
            enable_metadata_enrichment: Some(true),
            enable_bpm_extraction: Some(true),
            tmdb_enabled: Some(true),
            omdb_enabled: Some(true),
            imdb_dev_enabled: Some(true),
            tvmaze_enabled: Some(true),
            intro_db_enabled: Some(true),
            music_brainz_enabled: Some(true),
            acoustic_brainz_enabled: Some(true),
            deezer_enabled: Some(true),
            the_audio_db_enabled: Some(true),
            auto_skip_intro: Some(false),
            auto_skip_recap: Some(false),
            auto_skip_outro: Some(false),
            sync_enabled: Some(false),
            sync_schedule: Some("0 0 3 * * ?".to_string()),
            sync_api_key: None,
            sync_music_enabled: Some(true),
            sync_video_enabled: Some(false),
            sync_timelines_enabled: Some(false),
            sync_playlists_enabled: Some(false),
            sync_subtitles_enabled: Some(false),
            sync_item_limit: Some(0),
            default_player: Some("simple".to_string()),
            max_concurrent_transcodes: Some(0),
            max_complete_cache_files: Some(15),
            hardware_acceleration_enabled: Some(true),
            audio_analysis_threads: Some(0),
            analysis_worker_batch_size: Some(2),
            dj_enrichment_analysis_threads: Some(0),
            dj_enrichment_metadata_threads: Some(0),
            music_scan_threads: Some(0),
            video_scan_threads: Some(0),
            stream_check_threads: Some(0),
            video_enrichment_threads: Some(0),
            youtube_force_ipv4: Some(false),
            youtube_force_ipv6: Some(false),
            youtube_user_agent: None,
            youtube_extractor_args: None,
            youtube_impersonate: None,
            youtube_update_channel: Some("STABLE".to_string()),
            youtube_player_client: Some(String::new()),
        }
    }
}

/// `SELECT *` with explicit column order; sqlx maps by column name.
const SELECT_SETTINGS: &str = "SELECT id, library_path, video_library_path, first_time_setup, active_profile_ids_json, run_as_service, output_format, download_threads, search_threads, current_version, last_update_check, auto_update_enabled, thumbnail_api_delay_ms, thumbnail_max_retries, thumbnail_processing_threads, thumbnail_prefer_api, thumbnail_regenerate_on_reload, tmdb_api_key, omdb_api_key, cookies_file_path, xtream_allow_private_stream_sources, primary_source, secondary_source, youtube_enabled, spotdl_enabled, max_retry_attempts, retry_wait_time_ms, switch_strategy, switch_threshold, enable_smart_rate_limit_handling, fallback_on_long_wait, max_acceptable_wait_time_ms, bpm_tolerance, bpm_tolerance_overrides, dj_mode_enabled, dj_mode_sections, dj_mode_trigger_percent, dj_mode_bpm_tolerance, dj_mode_crossfade_seconds, enable_metadata_enrichment, enable_bpm_extraction, tmdb_enabled, omdb_enabled, imdb_dev_enabled, tvmaze_enabled, intro_db_enabled, music_brainz_enabled, acoustic_brainz_enabled, deezer_enabled, the_audio_db_enabled, auto_skip_intro, auto_skip_recap, auto_skip_outro, sync_enabled, sync_schedule, sync_api_key, sync_music_enabled, sync_video_enabled, sync_timelines_enabled, sync_playlists_enabled, sync_subtitles_enabled, sync_item_limit, default_player, max_concurrent_transcodes, max_complete_cache_files, hardware_acceleration_enabled, audio_analysis_threads, analysis_worker_batch_size, dj_enrichment_analysis_threads, dj_enrichment_metadata_threads, music_scan_threads, video_scan_threads, stream_check_threads, video_enrichment_threads, youtube_force_ipv4, youtube_force_ipv6, youtube_user_agent, youtube_extractor_args, youtube_impersonate, youtube_update_channel, youtube_player_client FROM settings ORDER BY id LIMIT 1";

/// Fetch the singleton settings row, creating it with Java defaults if absent.
pub async fn get_or_create_settings(
    pool: &SqlitePool,
    default_music_path: &str,
    default_video_path: &str,
) -> Result<SettingsRow, sqlx::Error> {
    if let Some(row) = sqlx::query_as::<_, SettingsRow>(SELECT_SETTINGS)
        .fetch_optional(pool)
        .await?
    {
        return Ok(row);
    }

    let row = SettingsRow::default_with_paths(
        default_music_path.to_string(),
        default_video_path.to_string(),
    );

    // Build a parameterised INSERT from the column list.
    let placeholders: Vec<String> = (1..=COLUMNS.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO settings ({}) VALUES ({})",
        COLUMNS.join(", "),
        placeholders.join(", ")
    );
    // Safe: `sql` is built only from the const COLUMNS list and positional placeholders.
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    // Bind in the same order as COLUMNS; keep in sync with the struct above.
    macro_rules! b {
        ($v:expr) => {
            q = q.bind($v)
        };
    }
    b!(&row.library_path);
    b!(&row.video_library_path);
    b!(&row.first_time_setup);
    b!(&row.active_profile_ids_json);
    b!(&row.run_as_service);
    b!(&row.output_format);
    b!(&row.download_threads);
    b!(&row.search_threads);
    b!(&row.current_version);
    b!(&row.last_update_check);
    b!(&row.auto_update_enabled);
    b!(&row.thumbnail_api_delay_ms);
    b!(&row.thumbnail_max_retries);
    b!(&row.thumbnail_processing_threads);
    b!(&row.thumbnail_prefer_api);
    b!(&row.thumbnail_regenerate_on_reload);
    b!(&row.tmdb_api_key);
    b!(&row.omdb_api_key);
    b!(&row.cookies_file_path);
    b!(&row.xtream_allow_private_stream_sources);
    b!(&row.primary_source);
    b!(&row.secondary_source);
    b!(&row.youtube_enabled);
    b!(&row.spotdl_enabled);
    b!(&row.max_retry_attempts);
    b!(&row.retry_wait_time_ms);
    b!(&row.switch_strategy);
    b!(&row.switch_threshold);
    b!(&row.enable_smart_rate_limit_handling);
    b!(&row.fallback_on_long_wait);
    b!(&row.max_acceptable_wait_time_ms);
    b!(&row.bpm_tolerance);
    b!(&row.bpm_tolerance_overrides);
    b!(&row.dj_mode_enabled);
    b!(&row.dj_mode_sections);
    b!(&row.dj_mode_trigger_percent);
    b!(&row.dj_mode_bpm_tolerance);
    b!(&row.dj_mode_crossfade_seconds);
    b!(&row.enable_metadata_enrichment);
    b!(&row.enable_bpm_extraction);
    b!(&row.tmdb_enabled);
    b!(&row.omdb_enabled);
    b!(&row.imdb_dev_enabled);
    b!(&row.tvmaze_enabled);
    b!(&row.intro_db_enabled);
    b!(&row.music_brainz_enabled);
    b!(&row.acoustic_brainz_enabled);
    b!(&row.deezer_enabled);
    b!(&row.the_audio_db_enabled);
    b!(&row.auto_skip_intro);
    b!(&row.auto_skip_recap);
    b!(&row.auto_skip_outro);
    b!(&row.sync_enabled);
    b!(&row.sync_schedule);
    b!(&row.sync_api_key);
    b!(&row.sync_music_enabled);
    b!(&row.sync_video_enabled);
    b!(&row.sync_timelines_enabled);
    b!(&row.sync_playlists_enabled);
    b!(&row.sync_subtitles_enabled);
    b!(&row.sync_item_limit);
    b!(&row.default_player);
    b!(&row.max_concurrent_transcodes);
    b!(&row.max_complete_cache_files);
    b!(&row.hardware_acceleration_enabled);
    b!(&row.audio_analysis_threads);
    b!(&row.analysis_worker_batch_size);
    b!(&row.dj_enrichment_analysis_threads);
    b!(&row.dj_enrichment_metadata_threads);
    b!(&row.music_scan_threads);
    b!(&row.video_scan_threads);
    b!(&row.stream_check_threads);
    b!(&row.video_enrichment_threads);
    b!(&row.youtube_force_ipv4);
    b!(&row.youtube_force_ipv6);
    b!(&row.youtube_user_agent);
    b!(&row.youtube_extractor_args);
    b!(&row.youtube_impersonate);
    b!(&row.youtube_update_channel);
    b!(&row.youtube_player_client);
    let res = q.execute(pool).await?;

    let mut created = row;
    created.id = res.last_insert_rowid();
    Ok(created)
}

/// Persist every settings column for an existing row (`SettingsService.save`).
pub async fn save_settings(pool: &SqlitePool, row: &SettingsRow) -> Result<(), sqlx::Error> {
    let sets: Vec<String> = COLUMNS
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{c} = ?{}", i + 2))
        .collect();
    let sql = format!("UPDATE settings SET {} WHERE id = ?1", sets.join(", "));
    // Safe: `sql` is built only from the const COLUMNS list and positional placeholders.
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(row.id);
    macro_rules! b {
        ($v:expr) => {
            q = q.bind($v)
        };
    }
    b!(&row.library_path);
    b!(&row.video_library_path);
    b!(&row.first_time_setup);
    b!(&row.active_profile_ids_json);
    b!(&row.run_as_service);
    b!(&row.output_format);
    b!(&row.download_threads);
    b!(&row.search_threads);
    b!(&row.current_version);
    b!(&row.last_update_check);
    b!(&row.auto_update_enabled);
    b!(&row.thumbnail_api_delay_ms);
    b!(&row.thumbnail_max_retries);
    b!(&row.thumbnail_processing_threads);
    b!(&row.thumbnail_prefer_api);
    b!(&row.thumbnail_regenerate_on_reload);
    b!(&row.tmdb_api_key);
    b!(&row.omdb_api_key);
    b!(&row.cookies_file_path);
    b!(&row.xtream_allow_private_stream_sources);
    b!(&row.primary_source);
    b!(&row.secondary_source);
    b!(&row.youtube_enabled);
    b!(&row.spotdl_enabled);
    b!(&row.max_retry_attempts);
    b!(&row.retry_wait_time_ms);
    b!(&row.switch_strategy);
    b!(&row.switch_threshold);
    b!(&row.enable_smart_rate_limit_handling);
    b!(&row.fallback_on_long_wait);
    b!(&row.max_acceptable_wait_time_ms);
    b!(&row.bpm_tolerance);
    b!(&row.bpm_tolerance_overrides);
    b!(&row.dj_mode_enabled);
    b!(&row.dj_mode_sections);
    b!(&row.dj_mode_trigger_percent);
    b!(&row.dj_mode_bpm_tolerance);
    b!(&row.dj_mode_crossfade_seconds);
    b!(&row.enable_metadata_enrichment);
    b!(&row.enable_bpm_extraction);
    b!(&row.tmdb_enabled);
    b!(&row.omdb_enabled);
    b!(&row.imdb_dev_enabled);
    b!(&row.tvmaze_enabled);
    b!(&row.intro_db_enabled);
    b!(&row.music_brainz_enabled);
    b!(&row.acoustic_brainz_enabled);
    b!(&row.deezer_enabled);
    b!(&row.the_audio_db_enabled);
    b!(&row.auto_skip_intro);
    b!(&row.auto_skip_recap);
    b!(&row.auto_skip_outro);
    b!(&row.sync_enabled);
    b!(&row.sync_schedule);
    b!(&row.sync_api_key);
    b!(&row.sync_music_enabled);
    b!(&row.sync_video_enabled);
    b!(&row.sync_timelines_enabled);
    b!(&row.sync_playlists_enabled);
    b!(&row.sync_subtitles_enabled);
    b!(&row.sync_item_limit);
    b!(&row.default_player);
    b!(&row.max_concurrent_transcodes);
    b!(&row.max_complete_cache_files);
    b!(&row.hardware_acceleration_enabled);
    b!(&row.audio_analysis_threads);
    b!(&row.analysis_worker_batch_size);
    b!(&row.dj_enrichment_analysis_threads);
    b!(&row.dj_enrichment_metadata_threads);
    b!(&row.music_scan_threads);
    b!(&row.video_scan_threads);
    b!(&row.stream_check_threads);
    b!(&row.video_enrichment_threads);
    b!(&row.youtube_force_ipv4);
    b!(&row.youtube_force_ipv6);
    b!(&row.youtube_user_agent);
    b!(&row.youtube_extractor_args);
    b!(&row.youtube_impersonate);
    b!(&row.youtube_update_channel);
    b!(&row.youtube_player_client);
    q.execute(pool).await?;
    Ok(())
}

pub async fn first_time_setup(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let flag: Option<Option<bool>> =
        sqlx::query_scalar("SELECT first_time_setup FROM settings ORDER BY id LIMIT 1")
            .fetch_optional(pool)
            .await?;
    Ok(match flag {
        Some(Some(v)) => v,
        _ => true,
    })
}

pub async fn set_first_time_setup(
    pool: &SqlitePool,
    default_music_path: &str,
    default_video_path: &str,
    value: bool,
) -> Result<(), sqlx::Error> {
    let mut row = get_or_create_settings(pool, default_music_path, default_video_path).await?;
    row.first_time_setup = Some(value);
    save_settings(pool, &row).await
}

fn parse_active_profile_ids(json: Option<&str>) -> HashMap<String, i64> {
    json.filter(|s| !s.is_empty() && *s != "{}")
        .and_then(|s| serde_json::from_str::<HashMap<String, i64>>(s).ok())
        .unwrap_or_default()
}

/// `SettingsService.getActiveProfile(userId)`: the user's selected profile, falling back to
/// their main profile.
pub async fn get_active_profile(
    pool: &SqlitePool,
    user_id: i64,
) -> Result<Option<crate::repo::ProfileRow>, sqlx::Error> {
    let Some(main_profile) = crate::repo::find_main_profile_by_user(pool, user_id).await? else {
        return Ok(None);
    };
    let settings_json: Option<Option<String>> =
        sqlx::query_scalar("SELECT active_profile_ids_json FROM settings ORDER BY id LIMIT 1")
            .fetch_optional(pool)
            .await?;
    let map = parse_active_profile_ids(settings_json.flatten().as_deref());
    let Some(active_id) = map.get(&user_id.to_string()).copied() else {
        return Ok(Some(main_profile));
    };
    match crate::repo::find_profile_by_id(pool, active_id).await? {
        Some(p) if p.user_id == Some(user_id) => Ok(Some(p)),
        _ => Ok(Some(main_profile)),
    }
}

pub async fn set_active_profile(
    pool: &SqlitePool,
    default_music_path: &str,
    default_video_path: &str,
    user_id: i64,
    profile_id: i64,
) -> Result<(), sqlx::Error> {
    let mut settings = get_or_create_settings(pool, default_music_path, default_video_path).await?;
    let mut map = parse_active_profile_ids(settings.active_profile_ids_json.as_deref());
    map.insert(user_id.to_string(), profile_id);
    settings.active_profile_ids_json =
        Some(serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string()));
    save_settings(pool, &settings).await
}
