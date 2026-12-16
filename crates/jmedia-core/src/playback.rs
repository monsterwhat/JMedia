//! Music playback domain types (port of `Models/Music/PlaybackState.java` and
//! `Models/DTOs/DjSettingsDTO.java`), plus pure queue/window helpers.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Queue window bounds (`PlaybackQueueController.MAX_QUEUE_AHEAD/BEHIND`).
pub const MAX_QUEUE_AHEAD: usize = 500;
pub const MAX_QUEUE_BEHIND: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ShuffleMode {
    #[default]
    Off,
    Shuffle,
    SmartShuffle,
}

impl ShuffleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ShuffleMode::Off => "OFF",
            ShuffleMode::Shuffle => "SHUFFLE",
            ShuffleMode::SmartShuffle => "SMART_SHUFFLE",
        }
    }

    /// Java `ShuffleMode.valueOf(mode.toUpperCase())`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "OFF" => Some(ShuffleMode::Off),
            "SHUFFLE" => Some(ShuffleMode::Shuffle),
            "SMART_SHUFFLE" => Some(ShuffleMode::SmartShuffle),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RepeatMode {
    #[default]
    Off,
    One,
    All,
}

impl RepeatMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RepeatMode::Off => "OFF",
            RepeatMode::One => "ONE",
            RepeatMode::All => "ALL",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "OFF" => Some(RepeatMode::Off),
            "ONE" => Some(RepeatMode::One),
            "ALL" => Some(RepeatMode::All),
            _ => None,
        }
    }
}

/// Persisted + in-memory playback state for one profile.
#[derive(Debug, Clone)]
pub struct PlaybackState {
    pub id: i64,
    pub profile_id: i64,
    pub playing: bool,
    pub current_song_id: Option<i64>,
    pub current_playlist_id: Option<i64>,
    pub song_name: Option<String>,
    pub artist_name: Option<String>,
    pub current_time: f64,
    pub server_time: i64,
    pub duration: f64,
    pub volume: f64,
    pub shuffle_mode: ShuffleMode,
    pub last_update_time: i64,
    pub cue: Vec<i64>,
    pub cue_index: i32,
    pub last_songs: Vec<i64>,
    pub original_cue: Vec<i64>,
    pub repeat_mode: RepeatMode,
    pub crossfade_duration: i32,
    // DJ Mode state
    pub dj_mode_active: bool,
    pub original_crossfade_duration: i32,
    // DJ settings (persisted per profile, `@JsonIgnore` in WS/state payloads)
    pub dj_genre_pool: Vec<String>,
    pub dj_songs_per_genre: i32,
    pub dj_crossfade_override: i32,
    pub dj_strictness: String,
    pub dj_bpm_min: i32,
    pub dj_bpm_max: i32,
    pub dj_max_consecutive_by_artist: i32,
    pub dj_skips_before_genre_change: i32,
    pub dj_year_min: i32,
    pub dj_year_max: i32,
    // DJ Mode transition planning (persisted)
    pub dj_next_song_id: Option<i64>,
    pub dj_entry_time: Option<f64>,
    pub dj_exit_time: Option<f64>,
    pub dj_transition_planned: Option<bool>,
    pub dj_transition_confidence: Option<f64>,
    pub dj_transition_crossfade: Option<i32>,
    pub dj_transition_rate: Option<f64>,
    pub dj_transition_reason: Option<String>,
    // Runtime-only (not persisted)
    pub position_version: i64,
    pub server_boot_id: String,
    pub smart_shuffle_retarget_pending: bool,
    pub dj_genre_skip_count: i32,
    pub last_played_album: Option<String>,
    pub last_played_artist: Option<String>,
    pub consecutive_album_plays: i32,
    pub consecutive_artist_plays: i32,
}

impl PlaybackState {
    /// `PlaybackStateService.createDefaultState`: volume 0.8, cueIndex -1.
    pub fn default_for(profile_id: i64, boot_id: &str) -> Self {
        Self {
            id: 0,
            profile_id,
            playing: false,
            current_song_id: None,
            current_playlist_id: None,
            song_name: None,
            artist_name: None,
            current_time: 0.0,
            server_time: 0,
            duration: 0.0,
            volume: 0.8,
            shuffle_mode: ShuffleMode::Off,
            last_update_time: 0,
            cue: Vec::new(),
            cue_index: -1,
            last_songs: Vec::new(),
            original_cue: Vec::new(),
            repeat_mode: RepeatMode::Off,
            crossfade_duration: 0,
            dj_mode_active: false,
            original_crossfade_duration: 0,
            dj_genre_pool: Vec::new(),
            dj_songs_per_genre: 0,
            dj_crossfade_override: -1,
            dj_strictness: "MEDIUM".to_string(),
            dj_bpm_min: 0,
            dj_bpm_max: 0,
            dj_max_consecutive_by_artist: 0,
            dj_skips_before_genre_change: 1,
            dj_year_min: 0,
            dj_year_max: 0,
            dj_next_song_id: None,
            dj_entry_time: None,
            dj_exit_time: None,
            dj_transition_planned: None,
            dj_transition_confidence: None,
            dj_transition_crossfade: None,
            dj_transition_rate: None,
            dj_transition_reason: None,
            position_version: 0,
            server_boot_id: boot_id.to_string(),
            smart_shuffle_retarget_pending: false,
            dj_genre_skip_count: 0,
            last_played_album: None,
            last_played_artist: None,
            consecutive_album_plays: 0,
            consecutive_artist_plays: 0,
        }
    }

    /// Fill defaults for columns that may be NULL in older rows
    /// (`PlaybackController.getState`).
    pub fn apply_loaded_defaults(&mut self) {
        if self.current_song_id.is_none() && !self.cue.is_empty() {
            self.current_song_id = Some(self.cue[0]);
            self.cue_index = 0;
        }
        self.playing = false;
    }

    /// `PlaybackQueueController.enforceQueueWindow`.
    pub fn enforce_queue_window(&mut self) {
        if self.cue_index > MAX_QUEUE_BEHIND as i32 {
            let drop = self.cue_index as usize - MAX_QUEUE_BEHIND;
            let drop = drop.min(self.cue.len());
            self.cue.drain(0..drop);
            self.cue_index -= drop as i32;
        }
        let max = self.cue_index.max(0) as usize + 1 + MAX_QUEUE_AHEAD;
        if self.cue.len() > max {
            self.cue.truncate(max);
        }
    }

    /// `PlaybackController.clearDjTransitionPlan`.
    pub fn clear_dj_transition_plan(&mut self) {
        self.dj_next_song_id = None;
        self.dj_entry_time = None;
        self.dj_exit_time = None;
        self.dj_transition_planned = None;
        self.dj_transition_confidence = None;
        self.dj_transition_crossfade = None;
        self.dj_transition_rate = None;
        self.dj_transition_reason = None;
    }

    /// Wire/WS JSON shape (Jackson serialization of the Java entity).
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "profileId": self.profile_id,
            "playing": self.playing,
            "currentSongId": self.current_song_id,
            "currentPlaylistId": self.current_playlist_id,
            "songName": self.song_name,
            "artistName": self.artist_name,
            "currentTime": self.current_time,
            "serverTime": self.server_time,
            "duration": self.duration,
            "volume": self.volume,
            "shuffleMode": self.shuffle_mode.as_str(),
            "lastUpdateTime": self.last_update_time,
            // Java `PlaybackState` carries `@JsonIgnoreProperties(value =
            // {"cue","originalCue","lastSongs"})`: the collections themselves are
            // omitted from the wire payload (only their `*Size` getters are sent).
            "cueIndex": self.cue_index,
            "repeatMode": self.repeat_mode.as_str(),
            "crossfadeDuration": self.crossfade_duration,
            "djModeActive": self.dj_mode_active,
            "originalCrossfadeDuration": self.original_crossfade_duration,
            "djNextSongId": self.dj_next_song_id,
            "djEntryTime": self.dj_entry_time,
            "djExitTime": self.dj_exit_time,
            "djTransitionPlanned": self.dj_transition_planned,
            "djTransitionConfidence": self.dj_transition_confidence,
            "djTransitionCrossfade": self.dj_transition_crossfade,
            "djTransitionRate": self.dj_transition_rate,
            "djTransitionReason": self.dj_transition_reason,
            "positionVersion": self.position_version,
            "serverBootId": self.server_boot_id,
            // `@Transient` Smart Shuffle tracking fields are serialized by Java
            // (they are plain fields without `@JsonIgnore`).
            "lastPlayedAlbum": self.last_played_album,
            "lastPlayedArtist": self.last_played_artist,
            "consecutiveAlbumPlays": self.consecutive_album_plays,
            "consecutiveArtistPlays": self.consecutive_artist_plays,
            "cueSize": self.cue.len(),
            "originalCueSize": self.original_cue.len(),
            "lastSongsSize": self.last_songs.len(),
        })
    }

    /// `DjSettingsDTO` payload.
    pub fn dj_settings(&self) -> DjSettings {
        DjSettings {
            genre_pool: self.dj_genre_pool.clone(),
            songs_per_genre: self.dj_songs_per_genre,
            crossfade: self.dj_crossfade_override,
            strictness: self.dj_strictness.clone(),
            bpm_min: self.dj_bpm_min,
            bpm_max: self.dj_bpm_max,
            max_consecutive_by_artist: self.dj_max_consecutive_by_artist,
            skips_before_genre_change: self.dj_skips_before_genre_change,
            year_min: self.dj_year_min,
            year_max: self.dj_year_max,
            enabled: self.dj_mode_active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DjSettings {
    #[serde(default)]
    pub genre_pool: Vec<String>,
    #[serde(default)]
    pub songs_per_genre: i32,
    #[serde(default = "default_crossfade")]
    pub crossfade: i32,
    #[serde(default = "default_strictness")]
    pub strictness: String,
    #[serde(default)]
    pub bpm_min: i32,
    #[serde(default)]
    pub bpm_max: i32,
    #[serde(default)]
    pub max_consecutive_by_artist: i32,
    #[serde(default = "default_skip_threshold")]
    pub skips_before_genre_change: i32,
    #[serde(default)]
    pub year_min: i32,
    #[serde(default)]
    pub year_max: i32,
    #[serde(default)]
    pub enabled: bool,
}

fn default_crossfade() -> i32 {
    -1
}
fn default_strictness() -> String {
    "MEDIUM".to_string()
}
fn default_skip_threshold() -> i32 {
    1
}

impl Default for DjSettings {
    fn default() -> Self {
        Self {
            genre_pool: Vec::new(),
            songs_per_genre: 0,
            crossfade: -1,
            strictness: "MEDIUM".to_string(),
            bpm_min: 0,
            bpm_max: 0,
            max_consecutive_by_artist: 0,
            skips_before_genre_change: 1,
            year_min: 0,
            year_max: 0,
            enabled: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_shape() {
        let st = PlaybackState::default_for(7, "boot");
        let v = st.to_json();
        assert_eq!(v["profileId"], 7);
        assert_eq!(v["volume"], 0.8);
        assert_eq!(v["shuffleMode"], "OFF");
        assert_eq!(v["repeatMode"], "OFF");
        assert_eq!(v["cueSize"], 0);
        assert_eq!(v["cueIndex"], -1);
        assert_eq!(v["serverBootId"], "boot");
        assert!(v.get("djGenrePool").is_none());
        // Java omits the raw collections and includes the transient Smart
        // Shuffle tracking fields.
        assert!(v.get("cue").is_none());
        assert!(v.get("originalCue").is_none());
        assert!(v.get("lastSongs").is_none());
        assert!(v.get("lastPlayedAlbum").is_some_and(Value::is_null));
        assert!(v.get("lastPlayedArtist").is_some_and(Value::is_null));
        assert_eq!(v["consecutiveAlbumPlays"], 0);
        assert_eq!(v["consecutiveArtistPlays"], 0);
    }

    #[test]
    fn queue_window_trims_both_sides() {
        let mut st = PlaybackState::default_for(1, "b");
        st.cue = (0..900).collect();
        st.cue_index = 300;
        st.enforce_queue_window();
        assert_eq!(st.cue.len(), 100 + 1 + 500);
        assert_eq!(st.cue_index, 100);
        assert_eq!(st.cue[0], 200);
        assert_eq!(st.cue[100], 300);
    }

    #[test]
    fn mode_roundtrip() {
        assert_eq!(
            ShuffleMode::parse("smart_shuffle"),
            Some(ShuffleMode::SmartShuffle)
        );
        assert_eq!(RepeatMode::parse("all"), Some(RepeatMode::All));
        assert_eq!(RepeatMode::parse("bogus"), None);
    }
}
