//! Music-database repositories for playback state and playback history.
//!
//! Port of `PlaybackStateService`, `PlaybackPersistenceController` persistence and
//! `PlaybackHistoryService`.

use jmedia_core::playback::{PlaybackState, RepeatMode, ShuffleMode};
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};

use crate::music_repo::{find_songs_by_ids, now_local_iso};

const STATE_SELECT: &str = "SELECT id, profile_id, playing, current_song_id, current_playlist_id, song_name, \
    artist_name, \"current_time\", server_time, duration, volume, shuffle_mode, last_update_time, cue_json, \
    cue_index, last_songs_json, original_cue_json, repeat_mode, crossfade_duration, dj_mode_active, \
    original_crossfade_duration, dj_genre_pool_json, dj_songs_per_genre, dj_crossfade_override, dj_strictness, \
    dj_bpm_min, dj_bpm_max, dj_max_consecutive_by_artist, dj_skips_before_genre_change, dj_year_min, \
    dj_year_max, dj_next_song_id, dj_entry_time, dj_exit_time, dj_transition_planned, \
    dj_transition_confidence, dj_transition_crossfade, dj_transition_rate, dj_transition_reason \
    FROM playback_state WHERE profile_id = ?1";

#[derive(Debug, Clone, FromRow)]
struct PlaybackStateRow {
    id: i64,
    profile_id: i64,
    playing: Option<bool>,
    current_song_id: Option<i64>,
    current_playlist_id: Option<i64>,
    song_name: Option<String>,
    artist_name: Option<String>,
    current_time: Option<f64>,
    server_time: Option<i64>,
    duration: Option<f64>,
    volume: Option<f64>,
    shuffle_mode: Option<String>,
    last_update_time: Option<i64>,
    cue_json: Option<String>,
    cue_index: Option<i64>,
    last_songs_json: Option<String>,
    original_cue_json: Option<String>,
    repeat_mode: Option<String>,
    crossfade_duration: Option<i64>,
    dj_mode_active: Option<bool>,
    original_crossfade_duration: Option<i64>,
    dj_genre_pool_json: Option<String>,
    dj_songs_per_genre: Option<i64>,
    dj_crossfade_override: Option<i64>,
    dj_strictness: Option<String>,
    dj_bpm_min: Option<i64>,
    dj_bpm_max: Option<i64>,
    dj_max_consecutive_by_artist: Option<i64>,
    dj_skips_before_genre_change: Option<i64>,
    dj_year_min: Option<i64>,
    dj_year_max: Option<i64>,
    dj_next_song_id: Option<i64>,
    dj_entry_time: Option<f64>,
    dj_exit_time: Option<f64>,
    dj_transition_planned: Option<bool>,
    dj_transition_confidence: Option<f64>,
    dj_transition_crossfade: Option<i64>,
    dj_transition_rate: Option<f64>,
    dj_transition_reason: Option<String>,
}

fn parse_ids(raw: Option<&str>) -> Vec<i64> {
    raw.and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
        .unwrap_or_default()
}

fn parse_strings(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
}

fn mode_from_row(row: &PlaybackStateRow, boot_id: &str) -> PlaybackState {
    let mut st = PlaybackState::default_for(row.profile_id, boot_id);
    st.id = row.id;
    st.playing = row.playing.unwrap_or(false);
    st.current_song_id = row.current_song_id;
    st.current_playlist_id = row.current_playlist_id;
    st.song_name = row.song_name.clone();
    st.artist_name = row.artist_name.clone();
    st.current_time = row.current_time.unwrap_or(0.0);
    st.server_time = row.server_time.unwrap_or(0);
    st.duration = row.duration.unwrap_or(0.0);
    st.volume = row.volume.unwrap_or(0.8);
    st.shuffle_mode = row
        .shuffle_mode
        .as_deref()
        .and_then(ShuffleMode::parse)
        .unwrap_or(ShuffleMode::Off);
    st.last_update_time = row.last_update_time.unwrap_or(0);
    st.cue = parse_ids(row.cue_json.as_deref());
    st.cue_index = row.cue_index.unwrap_or(-1) as i32;
    st.last_songs = parse_ids(row.last_songs_json.as_deref());
    st.original_cue = parse_ids(row.original_cue_json.as_deref());
    st.repeat_mode = row
        .repeat_mode
        .as_deref()
        .and_then(RepeatMode::parse)
        .unwrap_or(RepeatMode::Off);
    st.crossfade_duration = row.crossfade_duration.unwrap_or(0) as i32;
    st.dj_mode_active = row.dj_mode_active.unwrap_or(false);
    st.original_crossfade_duration = row.original_crossfade_duration.unwrap_or(0) as i32;
    st.dj_genre_pool = parse_strings(row.dj_genre_pool_json.as_deref());
    st.dj_songs_per_genre = row.dj_songs_per_genre.unwrap_or(0) as i32;
    st.dj_crossfade_override = row.dj_crossfade_override.unwrap_or(-1) as i32;
    st.dj_strictness = row
        .dj_strictness
        .clone()
        .unwrap_or_else(|| "MEDIUM".to_string());
    st.dj_bpm_min = row.dj_bpm_min.unwrap_or(0) as i32;
    st.dj_bpm_max = row.dj_bpm_max.unwrap_or(0) as i32;
    st.dj_max_consecutive_by_artist = row.dj_max_consecutive_by_artist.unwrap_or(0) as i32;
    st.dj_skips_before_genre_change = row.dj_skips_before_genre_change.unwrap_or(1) as i32;
    st.dj_year_min = row.dj_year_min.unwrap_or(0) as i32;
    st.dj_year_max = row.dj_year_max.unwrap_or(0) as i32;
    st.dj_next_song_id = row.dj_next_song_id;
    st.dj_entry_time = row.dj_entry_time;
    st.dj_exit_time = row.dj_exit_time;
    st.dj_transition_planned = row.dj_transition_planned;
    st.dj_transition_confidence = row.dj_transition_confidence;
    st.dj_transition_crossfade = row.dj_transition_crossfade.map(|v| v as i32);
    st.dj_transition_rate = row.dj_transition_rate;
    st.dj_transition_reason = row.dj_transition_reason.clone();
    st
}

/// Load the persisted state for a profile (`None` when no row exists yet).
pub async fn load_playback_state(
    pool: &SqlitePool,
    profile_id: i64,
    boot_id: &str,
) -> Result<Option<PlaybackState>, sqlx::Error> {
    let row = sqlx::query_as::<_, PlaybackStateRow>(STATE_SELECT)
        .bind(profile_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.as_ref().map(|r| mode_from_row(r, boot_id)))
}

/// Persist the full playback state for a profile (upsert on `profile_id`), updating
/// `state.id` to the stored row id.
pub async fn save_playback_state(
    pool: &SqlitePool,
    state: &mut PlaybackState,
) -> Result<(), sqlx::Error> {
    let ids = |v: &[i64]| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string());
    let butes = |v: &[String]| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string());

    sqlx::query(
        "INSERT INTO playback_state (profile_id, playing, current_song_id, current_playlist_id, song_name, \
         artist_name, \"current_time\", server_time, duration, volume, shuffle_mode, last_update_time, cue_json, \
         cue_index, last_songs_json, original_cue_json, repeat_mode, crossfade_duration, dj_mode_active, \
         original_crossfade_duration, dj_genre_pool_json, dj_songs_per_genre, dj_crossfade_override, \
         dj_strictness, dj_bpm_min, dj_bpm_max, dj_max_consecutive_by_artist, dj_skips_before_genre_change, \
         dj_year_min, dj_year_max, dj_next_song_id, dj_entry_time, dj_exit_time, dj_transition_planned, \
         dj_transition_confidence, dj_transition_crossfade, dj_transition_rate, dj_transition_reason) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, \
         ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38) \
         ON CONFLICT (profile_id) DO UPDATE SET playing = excluded.playing, \
         current_song_id = excluded.current_song_id, current_playlist_id = excluded.current_playlist_id, \
         song_name = excluded.song_name, artist_name = excluded.artist_name, \"current_time\" = excluded.\"current_time\", \
         server_time = excluded.server_time, duration = excluded.duration, volume = excluded.volume, \
         shuffle_mode = excluded.shuffle_mode, last_update_time = excluded.last_update_time, \
         cue_json = excluded.cue_json, cue_index = excluded.cue_index, last_songs_json = excluded.last_songs_json, \
         original_cue_json = excluded.original_cue_json, repeat_mode = excluded.repeat_mode, \
         crossfade_duration = excluded.crossfade_duration, dj_mode_active = excluded.dj_mode_active, \
         original_crossfade_duration = excluded.original_crossfade_duration, \
         dj_genre_pool_json = excluded.dj_genre_pool_json, dj_songs_per_genre = excluded.dj_songs_per_genre, \
         dj_crossfade_override = excluded.dj_crossfade_override, dj_strictness = excluded.dj_strictness, \
         dj_bpm_min = excluded.dj_bpm_min, dj_bpm_max = excluded.dj_bpm_max, \
         dj_max_consecutive_by_artist = excluded.dj_max_consecutive_by_artist, \
         dj_skips_before_genre_change = excluded.dj_skips_before_genre_change, \
         dj_year_min = excluded.dj_year_min, dj_year_max = excluded.dj_year_max, \
         dj_next_song_id = excluded.dj_next_song_id, dj_entry_time = excluded.dj_entry_time, \
         dj_exit_time = excluded.dj_exit_time, dj_transition_planned = excluded.dj_transition_planned, \
         dj_transition_confidence = excluded.dj_transition_confidence, \
         dj_transition_crossfade = excluded.dj_transition_crossfade, \
         dj_transition_rate = excluded.dj_transition_rate, dj_transition_reason = excluded.dj_transition_reason",
    )
    .bind(state.profile_id)
    .bind(state.playing)
    .bind(state.current_song_id)
    .bind(state.current_playlist_id)
    .bind(&state.song_name)
    .bind(&state.artist_name)
    .bind(state.current_time)
    .bind(state.server_time)
    .bind(state.duration)
    .bind(state.volume)
    .bind(state.shuffle_mode.as_str())
    .bind(state.last_update_time)
    .bind(ids(&state.cue))
    .bind(state.cue_index as i64)
    .bind(ids(&state.last_songs))
    .bind(ids(&state.original_cue))
    .bind(state.repeat_mode.as_str())
    .bind(state.crossfade_duration as i64)
    .bind(state.dj_mode_active)
    .bind(state.original_crossfade_duration as i64)
    .bind(butes(&state.dj_genre_pool))
    .bind(state.dj_songs_per_genre as i64)
    .bind(state.dj_crossfade_override as i64)
    .bind(&state.dj_strictness)
    .bind(state.dj_bpm_min as i64)
    .bind(state.dj_bpm_max as i64)
    .bind(state.dj_max_consecutive_by_artist as i64)
    .bind(state.dj_skips_before_genre_change as i64)
    .bind(state.dj_year_min as i64)
    .bind(state.dj_year_max as i64)
    .bind(state.dj_next_song_id)
    .bind(state.dj_entry_time)
    .bind(state.dj_exit_time)
    .bind(state.dj_transition_planned)
    .bind(state.dj_transition_confidence)
    .bind(state.dj_transition_crossfade.map(|v| v as i64))
    .bind(state.dj_transition_rate)
    .bind(&state.dj_transition_reason)
    .execute(pool)
    .await?;

    let id: i64 = sqlx::query_scalar("SELECT id FROM playback_state WHERE profile_id = ?1")
        .bind(state.profile_id)
        .fetch_one(pool)
        .await?;
    state.id = id;
    Ok(())
}

pub async fn delete_playback_state(pool: &SqlitePool, profile_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playback_state WHERE profile_id = ?1")
        .bind(profile_id)
        .execute(pool)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- history

/// `PlaybackHistoryService.add`: dedupes within 5 minutes for the same profile + song.
pub async fn add_history(
    pool: &SqlitePool,
    song_id: i64,
    profile_id: i64,
) -> Result<(), sqlx::Error> {
    let now = now_local_iso();
    let five_minutes_ago = (chrono::Local::now() - chrono::Duration::minutes(5))
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM playback_history WHERE song_id = ?1 AND profile_id = ?2 AND played_at >= ?3 ORDER BY played_at DESC LIMIT 1",
    )
    .bind(song_id)
    .bind(profile_id)
    .bind(&five_minutes_ago)
    .fetch_optional(pool)
    .await?;
    if let Some(id) = existing {
        sqlx::query("UPDATE playback_history SET played_at = ?2 WHERE id = ?1")
            .bind(id)
            .bind(&now)
            .execute(pool)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO playback_history (song_id, profile_id, played_at) VALUES (?1, ?2, ?3)",
    )
    .bind(song_id)
    .bind(profile_id)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// `PlaybackHistoryService.getRecentForAllProfiles`: newest history rows across all
/// profiles (limit capped at 200) with the song title/artist for the activity feed.
#[derive(Debug, Clone, FromRow)]
pub struct AllProfileHistoryRow {
    pub profile_id: Option<i64>,
    pub played_at: Option<String>,
    pub song_id: Option<i64>,
    pub song_title: Option<String>,
    pub song_artist: Option<String>,
}

pub async fn recent_history_all_profiles(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<AllProfileHistoryRow>, sqlx::Error> {
    let cap = limit.clamp(1, 200);
    sqlx::query_as::<_, AllProfileHistoryRow>(
        "SELECT ph.profile_id AS profile_id, ph.played_at AS played_at, s.id AS song_id, \
         s.title AS song_title, s.artist AS song_artist \
         FROM playback_history ph LEFT JOIN song s ON s.id = ph.song_id \
         ORDER BY ph.played_at DESC LIMIT ?1",
    )
    .bind(cap)
    .fetch_all(pool)
    .await
}
#[derive(Debug, Clone, FromRow)]
pub struct HistoryRow {
    pub id: i64,
    pub song_id: Option<i64>,
    pub profile_id: Option<i64>,
    pub played_at: Option<String>,
}

/// `PlaybackHistoryService.getHistory` → `PlaybackHistory` JSON list (with the full
/// `Song` object embedded as `song`), newest first.
pub async fn get_history(
    pool: &SqlitePool,
    page: i64,
    page_size: i64,
    profile_id: i64,
    search: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    let page = page.max(1);
    let page_size = page_size.max(1);
    let offset = (page - 1) * page_size;
    let search = search.trim().to_lowercase();
    let rows = sqlx::query_as::<_, HistoryRow>(
        "SELECT ph.id AS id, ph.song_id AS song_id, ph.profile_id AS profile_id, ph.played_at AS played_at \
         FROM playback_history ph LEFT JOIN song s ON s.id = ph.song_id \
         WHERE ph.profile_id = ?1 \
         AND (?2 = '' OR LOWER(COALESCE(s.title,'')) LIKE ?3 OR LOWER(COALESCE(s.artist,'')) LIKE ?3) \
         ORDER BY ph.played_at DESC LIMIT ?4 OFFSET ?5",
    )
    .bind(profile_id)
    .bind(&search)
    .bind(format!("%{search}%"))
    .bind(page_size)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let song_ids: Vec<i64> = rows.iter().filter_map(|r| r.song_id).collect();
    let songs = find_songs_by_ids(pool, &song_ids).await?;
    let mut song_map: std::collections::HashMap<i64, Value> =
        songs.into_iter().map(|s| (s.id, s.to_json())).collect();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let Some(sid) = r.song_id else { continue };
        let Some(song) = song_map.remove(&sid) else {
            continue;
        };
        out.push(serde_json::json!({
            "id": r.id,
            "song": song,
            "profileId": r.profile_id,
            "playedAt": r.played_at,
        }));
    }
    Ok(out)
}

pub async fn get_history_count(
    pool: &SqlitePool,
    profile_id: i64,
    search: &str,
) -> Result<i64, sqlx::Error> {
    let search = search.trim().to_lowercase();
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM playback_history ph LEFT JOIN song s ON s.id = ph.song_id \
         WHERE ph.profile_id = ?1 \
         AND (?2 = '' OR LOWER(COALESCE(s.title,'')) LIKE ?3 OR LOWER(COALESCE(s.artist,'')) LIKE ?3)",
    )
    .bind(profile_id)
    .bind(&search)
    .bind(format!("%{search}%"))
    .fetch_one(pool)
    .await
}

pub async fn clear_history(pool: &SqlitePool, profile_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playback_history WHERE profile_id = ?1")
        .bind(profile_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn clear_history_for_all_profiles(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playback_history")
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_history_by_song_for_all_profiles(
    pool: &SqlitePool,
    song_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playback_history WHERE song_id = ?1")
        .bind(song_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn replace_song_in_history(
    pool: &SqlitePool,
    old_song_id: i64,
    new_song_id: i64,
) -> Result<(), sqlx::Error> {
    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM song WHERE id = ?1")
        .bind(new_song_id)
        .fetch_one(pool)
        .await?;
    if exists == 0 {
        return Ok(());
    }
    sqlx::query("UPDATE playback_history SET song_id = ?2 WHERE song_id = ?1")
        .bind(old_song_id)
        .bind(new_song_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// `PlaybackHistoryService.getRecentlyPlayedSongIds`.
pub async fn recently_played_song_ids(
    pool: &SqlitePool,
    count: i64,
    profile_id: i64,
) -> Result<Vec<i64>, sqlx::Error> {
    let rows: Vec<Option<i64>> = sqlx::query_scalar(
        "SELECT song_id FROM playback_history WHERE profile_id = ?1 ORDER BY played_at DESC LIMIT ?2",
    )
    .bind(profile_id)
    .bind(count.max(1))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().flatten().collect())
}

/// Last played song for a profile (`PlaybackController.getPreviousSong` fallback).
pub async fn last_played_song_id(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT song_id FROM playback_history WHERE profile_id = ?1 ORDER BY played_at DESC LIMIT 1",
    )
    .bind(profile_id)
    .fetch_optional(pool)
    .await
}

// ---------------------------------------------------------------- profile data

/// `ProfileMusicDataService.reassignProfileData`: move playlists + history to another
/// profile and drop the old playback state. Returns moved row count.
pub async fn reassign_profile_data(
    pool: &SqlitePool,
    from_profile_id: i64,
    to_profile_id: i64,
) -> Result<i64, sqlx::Error> {
    if from_profile_id == to_profile_id {
        return Ok(0);
    }
    let p = sqlx::query("UPDATE playlist SET profile_id = ?2 WHERE profile_id = ?1")
        .bind(from_profile_id)
        .bind(to_profile_id)
        .execute(pool)
        .await?
        .rows_affected() as i64;
    let h = sqlx::query("UPDATE playback_history SET profile_id = ?2 WHERE profile_id = ?1")
        .bind(from_profile_id)
        .bind(to_profile_id)
        .execute(pool)
        .await?
        .rows_affected() as i64;
    delete_playback_state(pool, from_profile_id).await?;
    Ok(p + h)
}

/// Remove all music-pool rows owned by a deleted profile.
pub async fn delete_profile_music_data(
    pool: &SqlitePool,
    profile_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM playlist_song WHERE playlist_id IN (SELECT id FROM playlist WHERE profile_id = ?1 AND is_global = 0)")
        .bind(profile_id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM playlist WHERE profile_id = ?1 AND is_global = 0")
        .bind(profile_id)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM playback_history WHERE profile_id = ?1")
        .bind(profile_id)
        .execute(pool)
        .await?;
    delete_playback_state(pool, profile_id).await?;
    Ok(())
}
