//! Music playback actor: owns per-profile `PlaybackState`, drives the 500 ms
//! playback tick, persists state and publishes WebSocket events.
//!
//! Port of `Controllers/PlaybackController.java`, `Controllers/PlaybackQueueController.java`,
//! `Controllers/PlaybackPersistenceController.java` and `Services/PlaybackStateService.java`.
//! Single actor task + mpsc channel = no locks held across `.await`.
//! DJ Mode transition planning uses `crate::dj_transition` (port of
//! `Services/DjTransitionService` + `Services/DjScoring`) with the same lifecycle
//! events, persistence columns and analysis lookahead/replan hooks as Java.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jmedia_core::genre;
use jmedia_core::playback::{DjSettings, MAX_QUEUE_AHEAD, PlaybackState, RepeatMode, ShuffleMode};
use jmedia_core::shuffle::{ShuffleOptions, ShuffleTrack, perceived_shuffle_order};
use jmedia_db::music_repo::{self, SongRow};
use jmedia_db::{playback_repo, repo, settings_repo};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::audio_analysis;
use crate::config::Config;
use crate::dj_transition;

const ADVANCE_ECHO_WINDOW: Duration = Duration::from_secs(2);
const MIN_DJ_TRANSITION_GAP: Duration = Duration::from_secs(15);
const BROADCAST_THROTTLE: Duration = Duration::from_millis(250);
const PLAYBACK_TICK_MS: u64 = 500;
const MIN_SAVE_INTERVAL: Duration = Duration::from_secs(1);
const DJ_CLIENT_GRACE_SECONDS: f64 = 30.0;
const DJ_PLAN_DEPTH_GUARD: i32 = 3;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Small thread-safe PRNG for shuffle (xorshift64*); avoids a `rand` dependency.
fn next_random() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut s = STATE.load(Ordering::Relaxed);
    if s == 0 {
        s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
    }
    loop {
        let mut x = s;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let next = x;
        match STATE.compare_exchange_weak(s, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next.wrapping_mul(0x2545_F491_4F6C_DD1D),
            Err(cur) => s = cur,
        }
    }
}

fn shuffle_slice<T>(v: &mut [T]) {
    if v.len() < 2 {
        return;
    }
    for i in (1..v.len()).rev() {
        let j = (next_random() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

/// Fresh per-shuffle seed so repeated shuffle/smart-shuffle runs differ.
fn fresh_shuffle_seed() -> u64 {
    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as u64,
        Err(e) => {
            tracing::warn!(
                "System clock is before UNIX_EPOCH while seeding shuffle: {}",
                e
            );
            0
        }
    };
    next_random() ^ nanos.rotate_left(23)
}

fn shuffle_track_for_song(song: &SongRow) -> ShuffleTrack {
    let canonical_genre = genre_key(song.genre.as_deref());
    ShuffleTrack {
        id: song.id,
        artist: song.artist.clone(),
        album: song.album.clone(),
        genre: (!canonical_genre.is_empty()).then_some(canonical_genre),
        bpm: song.bpm,
    }
}

fn genre_key(raw: Option<&str>) -> String {
    genre::resolve_all(raw.unwrap_or(""))
        .into_iter()
        .next()
        .map(|g| g.key)
        .unwrap_or_default()
}

fn canonical_keys(raw: &str) -> Vec<String> {
    genre::resolve_all(raw).into_iter().map(|g| g.key).collect()
}

fn genre_tokens(raw: &str) -> Vec<String> {
    // SongService.normalizeGenre: lowercase, separators -> space, collapse.
    let mut normalized = String::with_capacity(raw.len());
    for ch in raw.to_lowercase().chars() {
        if matches!(ch, '/' | '&' | ',' | ';' | '|') {
            normalized.push(' ');
        } else {
            normalized.push(ch);
        }
    }
    normalized
        .split_whitespace()
        .map(|s| s.to_string())
        .collect()
}

fn is_genre_pool_unrestricted(st: &PlaybackState) -> bool {
    st.dj_genre_pool.is_empty()
}

pub fn has_dj_restriction(st: &PlaybackState) -> bool {
    !is_genre_pool_unrestricted(st) || st.dj_year_min > 0 || st.dj_year_max > 0
}

pub fn is_genre_allowed(st: &PlaybackState, raw_genre: Option<&str>) -> bool {
    if is_genre_pool_unrestricted(st) {
        return true;
    }
    let song_keys = canonical_keys(raw_genre.unwrap_or(""));
    for allowed in &st.dj_genre_pool {
        for key in canonical_keys(allowed) {
            if song_keys.contains(&key) {
                return true;
            }
        }
    }
    let song_tokens = genre_tokens(raw_genre.unwrap_or(""));
    for allowed in &st.dj_genre_pool {
        for token in genre_tokens(allowed) {
            if song_tokens.contains(&token) {
                return true;
            }
        }
    }
    false
}

pub fn is_year_allowed(st: &PlaybackState, release_date: Option<&str>) -> bool {
    let min_year = st.dj_year_min;
    let max_year = st.dj_year_max;
    if min_year <= 0 && max_year <= 0 {
        return true;
    }
    let Some(rd) = release_date.filter(|v| !v.trim().is_empty()) else {
        return false;
    };
    let mut chars = rd.chars();
    let prefix: String = chars.by_ref().take(4).collect();
    if prefix.chars().count() < 4 {
        return false;
    }
    let Ok(year) = prefix.parse::<i32>() else {
        return false;
    };
    if min_year > 0 && year < min_year {
        return false;
    }
    if max_year > 0 && year > max_year {
        return false;
    }
    true
}

fn song_genre_allowed(song: &SongRow, st: &PlaybackState) -> bool {
    is_genre_allowed(st, song.genre.as_deref()) && is_year_allowed(st, song.release_date.as_deref())
}

/// `Settings.getBpmToleranceForGenre`.
fn bpm_tolerance_for_genre(
    base_tolerance: Option<i64>,
    overrides: Option<&str>,
    genre: &str,
) -> i64 {
    let default_tolerance = base_tolerance.unwrap_or(10);
    if genre.trim().is_empty() {
        return default_tolerance;
    }
    let genre_lower = genre.to_lowercase();
    if let Some(raw) = overrides.filter(|s| !s.is_empty() && *s != "{}") {
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => {
                let mut entries: Vec<(String, i64)> = Vec::new();
                let mut valid = true;
                for (key, value) in map {
                    match value.as_i64() {
                        Some(number) => entries.push((key, number)),
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    if let Some((_, value)) = entries
                        .iter()
                        .find(|(key, _)| key.as_str() == genre_lower.as_str())
                    {
                        return *value;
                    }
                    for (key, value) in entries {
                        if genre_lower.contains(key.as_str()) || key.contains(genre_lower.as_str())
                        {
                            return value;
                        }
                    }
                } else {
                    tracing::debug!(
                        "Settings: bpmToleranceOverrides contains non-integer values; using default tolerance"
                    );
                }
            }
            Ok(_) => {
                tracing::debug!(
                    "Settings: bpmToleranceOverrides is not a JSON object; using default tolerance"
                );
            }
            Err(e) => {
                tracing::debug!(
                    "Settings: could not parse bpmToleranceOverrides JSON: {}",
                    e
                );
            }
        }
    }
    default_tolerance
}

/// Smart Shuffle strictness override: LOW=15, HIGH=3, otherwise
/// `djModeBpmTolerance` (default 5).
fn apply_strictness_bpm_tolerance(
    _base_tolerance: i64,
    strictness: &str,
    dj_mode_bpm_tolerance: Option<i64>,
) -> i64 {
    if strictness.eq_ignore_ascii_case("LOW") {
        15
    } else if strictness.eq_ignore_ascii_case("HIGH") {
        3
    } else {
        dj_mode_bpm_tolerance.unwrap_or(5)
    }
}

/// Candidate score for Smart Shuffle's manual/skip re-target.
/// Rewards close BPM for a smooth transition while penalizing repeated artists
/// and albums so the perceived-random spacing of the queue is preserved.
fn smart_candidate_score(
    candidate: &SongRow,
    last_album: Option<&str>,
    last_artist: Option<&str>,
    consecutive_albums: i32,
    current_song: &SongRow,
) -> i32 {
    let mut score = 0i32;
    let candidate_album = candidate.album.as_deref();
    let candidate_artist = candidate.artist.as_deref();

    if let Some(artist) = candidate_artist
        && !artist.trim().is_empty()
        && let Some(last) = last_artist
        && artist.eq_ignore_ascii_case(last)
    {
        score -= 4;
    }

    if let Some(album) = candidate_album
        && !album.trim().is_empty()
        && let Some(last) = last_album
        && album.eq_ignore_ascii_case(last)
    {
        score -= 2;
        if consecutive_albums >= 4 {
            score -= 1;
        }
    }

    if current_song.bpm > 0 && candidate.bpm > 0 {
        let diff = (candidate.bpm - current_song.bpm).abs();
        if diff <= 3 {
            score += 2;
        } else if diff <= 8 {
            score += 1;
        } else if diff > 30 {
            score -= 1;
        }
    }
    score
}

/// `PlaybackQueueController.countConsecutiveSameGenre` history scan.
fn consecutive_same_genre_streak(
    current_genre: &str,
    recent_song_ids: &[i64],
    recent_by_id: &HashMap<i64, SongRow>,
) -> i32 {
    let mut streak = 1;
    for id in recent_song_ids {
        let Some(song) = recent_by_id.get(id) else {
            break;
        };
        if genre_key(song.genre.as_deref()) != current_genre {
            break;
        }
        streak += 1;
    }
    streak
}

/// `PlaybackQueueController.countConsecutiveSameArtistFromHistory` scan.
fn consecutive_same_artist_count(
    current_artist: &str,
    recent_song_ids: &[i64],
    recent_by_id: &HashMap<i64, SongRow>,
) -> i32 {
    let mut count = 0;
    for id in recent_song_ids {
        let Some(song) = recent_by_id.get(id) else {
            break;
        };
        let Some(candidate_artist) = song.artist.as_deref() else {
            break;
        };
        if candidate_artist.trim().is_empty() {
            break;
        }
        if current_artist.eq_ignore_ascii_case(candidate_artist) {
            count += 1;
        } else {
            break;
        }
    }
    count
}

/// `PlaybackQueueController.enforceMaxConsecutiveByArtistInCue` over a
/// preloaded song map.
fn enforce_artist_cap_in_cue(
    st: &PlaybackState,
    cue: &mut [i64],
    songs_by_id: &HashMap<i64, SongRow>,
) {
    let cap = st.dj_max_consecutive_by_artist;
    if cap <= 0 || cue.len() <= 1 {
        return;
    }
    let mut last_artist: Option<String> = None;
    let mut streak = 0i32;
    for i in 0..cue.len() {
        let artist = songs_by_id.get(&cue[i]).and_then(|s| s.artist.clone());
        let matches_last = match (&artist, &last_artist) {
            (Some(a), Some(last)) => !a.trim().is_empty() && a.eq_ignore_ascii_case(last),
            _ => false,
        };
        if matches_last {
            streak += 1;
        } else {
            streak = 1;
            last_artist = artist.clone();
        }
        if streak > cap {
            let mut swap_idx = None;
            for (j, candidate_id) in cue.iter().enumerate().skip(i + 1) {
                let candidate_artist = songs_by_id
                    .get(candidate_id)
                    .and_then(|s| s.artist.as_deref());
                let acceptable = match candidate_artist {
                    None => true,
                    Some(ca) if ca.trim().is_empty() => true,
                    Some(ca) => match artist.as_deref() {
                        Some(a) => !ca.eq_ignore_ascii_case(a),
                        None => true,
                    },
                };
                if acceptable {
                    swap_idx = Some(j);
                    break;
                }
            }
            let Some(j) = swap_idx else { break };
            cue.swap(i, j);
            streak = 1;
            last_artist = songs_by_id.get(&cue[i]).and_then(|s| s.artist.clone());
        }
    }
}

// ---------------------------------------------------------------- events & handle

#[derive(Debug, Clone)]
pub enum MusicEvent {
    State { profile_id: i64, payload: Value },
    HistoryUpdate { profile_id: i64 },
    LibraryUpdate,
}

#[derive(Clone)]
pub struct MusicHandle {
    tx: mpsc::Sender<Cmd>,
    events: broadcast::Sender<MusicEvent>,
    boot_id: String,
}

type UnitReply = oneshot::Sender<Result<(), String>>;

enum Cmd {
    GetState {
        profile_id: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    SnapshotStates {
        reply: oneshot::Sender<Result<Vec<Value>, String>>,
    },
    GetCurrentSong {
        profile_id: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    GetPreviousSong {
        profile_id: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    GetNextSong {
        profile_id: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Toggle {
        profile_id: i64,
        reply: UnitReply,
    },
    Play {
        profile_id: i64,
        reply: UnitReply,
    },
    Pause {
        profile_id: i64,
        reply: UnitReply,
    },
    Next {
        profile_id: i64,
        ended_song_id: Option<i64>,
        reply: UnitReply,
    },
    Previous {
        profile_id: i64,
        reply: UnitReply,
    },
    TransitionStarted {
        profile_id: i64,
        reply: UnitReply,
    },
    Select {
        profile_id: i64,
        song_id: i64,
        reply: UnitReply,
    },
    Shuffle {
        profile_id: i64,
        reply: UnitReply,
    },
    ShuffleSet {
        profile_id: i64,
        mode: ShuffleMode,
        reply: UnitReply,
    },
    Repeat {
        profile_id: i64,
        reply: UnitReply,
    },
    RepeatSet {
        profile_id: i64,
        mode: RepeatMode,
        reply: UnitReply,
    },
    DjToggle {
        profile_id: i64,
        reply: UnitReply,
    },
    DjSet {
        profile_id: i64,
        active: bool,
        reply: UnitReply,
    },
    DjSettingsGet {
        profile_id: i64,
        reply: oneshot::Sender<Result<DjSettings, String>>,
    },
    DjSettingsSave {
        profile_id: i64,
        settings: DjSettings,
        reply: UnitReply,
    },
    Volume {
        profile_id: i64,
        level: f64,
        reply: UnitReply,
    },
    Position {
        profile_id: i64,
        seconds: f64,
        reply: UnitReply,
    },
    CrossfadeGet {
        profile_id: i64,
        reply: oneshot::Sender<Result<i32, String>>,
    },
    CrossfadeSet {
        profile_id: i64,
        seconds: i32,
        reply: UnitReply,
    },
    QueueGet {
        profile_id: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    QueueAdd {
        profile_id: i64,
        song_ids: Vec<i64>,
        play_next: bool,
        reply: UnitReply,
    },
    QueueRemoveSong {
        profile_id: i64,
        song_id: i64,
        reply: UnitReply,
    },
    QueueRemoveIndex {
        profile_id: i64,
        index: i32,
        reply: UnitReply,
    },
    QueueSkipTo {
        profile_id: i64,
        index: i32,
        reply: UnitReply,
    },
    QueueClear {
        profile_id: i64,
        reply: UnitReply,
    },
    QueueReplace {
        profile_id: i64,
        song_ids: Vec<i64>,
        start_song_id: Option<i64>,
        reply: UnitReply,
    },
    QueueMove {
        profile_id: i64,
        from: i32,
        to: i32,
        reply: UnitReply,
    },
    History {
        profile_id: i64,
        page: i64,
        page_size: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    QueuePage {
        profile_id: i64,
        page: i64,
        limit: i64,
        search: String,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    ReplanDjTransitionsForAnalyzedSong {
        song_id: i64,
        reply: UnitReply,
    },
}

impl MusicHandle {
    /// Start the playback actor on the current tokio runtime.
    pub fn spawn(music: SqlitePool, settings: SqlitePool, config: Arc<Config>) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let (events, _) = broadcast::channel(1024);
        let boot_id = uuid::Uuid::new_v4().to_string();
        let actor = Actor {
            music,
            settings,
            config,
            states: HashMap::new(),
            last_save: HashMap::new(),
            last_broadcast: HashMap::new(),
            recent_advances: HashMap::new(),
            last_dj_transition_started: HashMap::new(),
            events: events.clone(),
            boot_id: boot_id.clone(),
        };
        tokio::spawn(actor.run(rx));
        Self {
            tx,
            events,
            boot_id,
        }
    }

    /// Boot id stamped on every state (activity snapshot root).
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    /// `PlaybackController.snapshotStates`: loaded in-memory states.
    pub async fn snapshot_states(&self) -> Result<Vec<Value>, String> {
        self.ask(|reply| Cmd::SnapshotStates { reply }).await
    }

    pub fn subscribe(&self) -> broadcast::Receiver<MusicEvent> {
        self.events.subscribe()
    }

    async fn ask<R>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<R, String>>) -> Cmd,
    ) -> Result<R, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(make(tx))
            .await
            .map_err(|_| "Music controller unavailable".to_string())?;
        rx.await
            .map_err(|_| "Music controller dropped the request".to_string())?
    }

    async fn unit(&self, make: impl FnOnce(UnitReply) -> Cmd) -> Result<(), String> {
        self.ask(make).await
    }

    pub async fn get_state(&self, profile_id: i64) -> Result<Value, String> {
        self.ask(|reply| Cmd::GetState { profile_id, reply }).await
    }
    pub async fn get_current_song(&self, profile_id: i64) -> Result<Value, String> {
        self.ask(|reply| Cmd::GetCurrentSong { profile_id, reply })
            .await
    }
    pub async fn get_previous_song(&self, profile_id: i64) -> Result<Value, String> {
        self.ask(|reply| Cmd::GetPreviousSong { profile_id, reply })
            .await
    }
    pub async fn get_next_song(&self, profile_id: i64) -> Result<Value, String> {
        self.ask(|reply| Cmd::GetNextSong { profile_id, reply })
            .await
    }
    pub async fn toggle(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Toggle { profile_id, reply }).await
    }
    pub async fn play(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Play { profile_id, reply }).await
    }
    pub async fn pause(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Pause { profile_id, reply }).await
    }
    pub async fn next(&self, profile_id: i64, ended_song_id: Option<i64>) -> Result<(), String> {
        self.unit(|reply| Cmd::Next {
            profile_id,
            ended_song_id,
            reply,
        })
        .await
    }
    pub async fn previous(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Previous { profile_id, reply }).await
    }
    pub async fn transition_started(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::TransitionStarted { profile_id, reply })
            .await
    }
    pub async fn select(&self, profile_id: i64, song_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Select {
            profile_id,
            song_id,
            reply,
        })
        .await
    }
    pub async fn shuffle(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Shuffle { profile_id, reply }).await
    }
    pub async fn shuffle_set(&self, profile_id: i64, mode: ShuffleMode) -> Result<(), String> {
        self.unit(|reply| Cmd::ShuffleSet {
            profile_id,
            mode,
            reply,
        })
        .await
    }
    pub async fn repeat(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::Repeat { profile_id, reply }).await
    }
    pub async fn repeat_set(&self, profile_id: i64, mode: RepeatMode) -> Result<(), String> {
        self.unit(|reply| Cmd::RepeatSet {
            profile_id,
            mode,
            reply,
        })
        .await
    }
    pub async fn dj_toggle(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::DjToggle { profile_id, reply }).await
    }
    pub async fn dj_set(&self, profile_id: i64, active: bool) -> Result<(), String> {
        self.unit(|reply| Cmd::DjSet {
            profile_id,
            active,
            reply,
        })
        .await
    }
    pub async fn dj_settings_get(&self, profile_id: i64) -> Result<DjSettings, String> {
        self.ask(|reply| Cmd::DjSettingsGet { profile_id, reply })
            .await
    }
    pub async fn dj_settings_save(
        &self,
        profile_id: i64,
        settings: DjSettings,
    ) -> Result<(), String> {
        self.unit(|reply| Cmd::DjSettingsSave {
            profile_id,
            settings,
            reply,
        })
        .await
    }
    pub async fn volume(&self, profile_id: i64, level: f64) -> Result<(), String> {
        self.unit(|reply| Cmd::Volume {
            profile_id,
            level,
            reply,
        })
        .await
    }
    pub async fn position(&self, profile_id: i64, seconds: f64) -> Result<(), String> {
        self.unit(|reply| Cmd::Position {
            profile_id,
            seconds,
            reply,
        })
        .await
    }
    pub async fn crossfade_get(&self, profile_id: i64) -> Result<i32, String> {
        self.ask(|reply| Cmd::CrossfadeGet { profile_id, reply })
            .await
    }
    pub async fn crossfade_set(&self, profile_id: i64, seconds: i32) -> Result<(), String> {
        self.unit(|reply| Cmd::CrossfadeSet {
            profile_id,
            seconds,
            reply,
        })
        .await
    }
    pub async fn queue_get(&self, profile_id: i64) -> Result<Value, String> {
        self.ask(|reply| Cmd::QueueGet { profile_id, reply }).await
    }
    pub async fn queue_add(
        &self,
        profile_id: i64,
        song_ids: Vec<i64>,
        play_next: bool,
    ) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueAdd {
            profile_id,
            song_ids,
            play_next,
            reply,
        })
        .await
    }
    pub async fn queue_remove_song(&self, profile_id: i64, song_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueRemoveSong {
            profile_id,
            song_id,
            reply,
        })
        .await
    }
    pub async fn queue_remove_index(&self, profile_id: i64, index: i32) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueRemoveIndex {
            profile_id,
            index,
            reply,
        })
        .await
    }
    pub async fn queue_skip_to(&self, profile_id: i64, index: i32) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueSkipTo {
            profile_id,
            index,
            reply,
        })
        .await
    }
    pub async fn queue_clear(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueClear { profile_id, reply })
            .await
    }
    pub async fn queue_replace(
        &self,
        profile_id: i64,
        song_ids: Vec<i64>,
        start_song_id: Option<i64>,
    ) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueReplace {
            profile_id,
            song_ids,
            start_song_id,
            reply,
        })
        .await
    }
    pub async fn queue_move(&self, profile_id: i64, from: i32, to: i32) -> Result<(), String> {
        self.unit(|reply| Cmd::QueueMove {
            profile_id,
            from,
            to,
            reply,
        })
        .await
    }
    pub async fn history(
        &self,
        profile_id: i64,
        page: i64,
        page_size: i64,
    ) -> Result<Value, String> {
        self.ask(|reply| Cmd::History {
            profile_id,
            page,
            page_size,
            reply,
        })
        .await
    }
    pub async fn queue_page(
        &self,
        profile_id: i64,
        page: i64,
        limit: i64,
        search: &str,
    ) -> Result<Value, String> {
        let search = search.to_string();
        self.ask(|reply| Cmd::QueuePage {
            profile_id,
            page,
            limit,
            search,
            reply,
        })
        .await
    }
    /// `PlaybackController.replanDjTransitionsForAnalyzedSong`: called by the
    /// analysis worker when a song finishes beat analysis.
    pub async fn replan_dj_transitions_for_analyzed_song(
        &self,
        song_id: i64,
    ) -> Result<(), String> {
        self.unit(|reply| Cmd::ReplanDjTransitionsForAnalyzedSong { song_id, reply })
            .await
    }
    pub fn library_updated(&self) {
        let _ = self.events.send(MusicEvent::LibraryUpdate);
    }
}

// ---------------------------------------------------------------- actor

struct Actor {
    music: SqlitePool,
    settings: SqlitePool,
    #[allow(dead_code)]
    config: Arc<Config>,
    states: HashMap<i64, PlaybackState>,
    last_save: HashMap<i64, Instant>,
    last_broadcast: HashMap<i64, Instant>,
    recent_advances: HashMap<i64, VecDeque<(i64, Instant)>>,
    last_dj_transition_started: HashMap<i64, Instant>,
    events: broadcast::Sender<MusicEvent>,
    boot_id: String,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::Receiver<Cmd>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(PLAYBACK_TICK_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    match cmd {
                        Some(cmd) => self.handle_cmd(cmd).await,
                        None => break,
                    }
                }
                _ = ticker.tick() => self.process_ticks().await,
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::GetState { profile_id, reply } => {
                let r = self.get_state(profile_id).await.map(|s| s.to_json());
                let _ = reply.send(r);
            }
            Cmd::SnapshotStates { reply } => {
                let out: Vec<Value> = self
                    .states
                    .values()
                    .map(|s| {
                        serde_json::json!({
                            "profileId": s.profile_id,
                            "currentSongId": s.current_song_id,
                            "songName": s.song_name,
                            "artistName": s.artist_name,
                            "duration": s.duration,
                            "currentTime": s.current_time,
                            "playing": s.playing,
                            "volume": s.volume,
                            "shuffleMode": s.shuffle_mode.as_str(),
                            "repeatMode": s.repeat_mode.as_str(),
                            "djModeActive": s.dj_mode_active,
                            "cueSize": s.cue.len(),
                            "cueIndex": s.cue_index,
                            "lastUpdateTime": s.last_update_time,
                            "serverTime": s.server_time,
                        })
                    })
                    .collect();
                let _ = reply.send(Ok(out));
            }
            Cmd::GetCurrentSong { profile_id, reply } => {
                let _ = reply.send(self.get_current_song(profile_id).await);
            }
            Cmd::GetPreviousSong { profile_id, reply } => {
                let _ = reply.send(self.get_previous_song(profile_id).await);
            }
            Cmd::GetNextSong { profile_id, reply } => {
                let _ = reply.send(self.get_next_song(profile_id).await);
            }
            Cmd::Toggle { profile_id, reply } => {
                let _ = reply.send(self.toggle_play(profile_id).await);
            }
            Cmd::Play { profile_id, reply } => {
                let _ = reply.send(self.resume_playback(profile_id).await);
            }
            Cmd::Pause { profile_id, reply } => {
                let _ = reply.send(self.pause_playback(profile_id).await);
            }
            Cmd::Next {
                profile_id,
                ended_song_id,
                reply,
            } => {
                let _ = reply.send(self.next(profile_id, ended_song_id).await);
            }
            Cmd::Previous { profile_id, reply } => {
                let _ = reply.send(self.previous(profile_id).await);
            }
            Cmd::TransitionStarted { profile_id, reply } => {
                let _ = reply.send(self.handle_transition_started(profile_id).await);
            }
            Cmd::Select {
                profile_id,
                song_id,
                reply,
            } => {
                let _ = reply.send(self.select_song(song_id, profile_id).await);
            }
            Cmd::Shuffle { profile_id, reply } => {
                let _ = reply.send(self.toggle_shuffle(profile_id).await);
            }
            Cmd::ShuffleSet {
                profile_id,
                mode,
                reply,
            } => {
                let _ = reply.send(self.set_shuffle(profile_id, mode).await);
            }
            Cmd::Repeat { profile_id, reply } => {
                let _ = reply.send(self.toggle_repeat(profile_id).await);
            }
            Cmd::RepeatSet {
                profile_id,
                mode,
                reply,
            } => {
                let _ = reply.send(self.set_repeat(profile_id, mode).await);
            }
            Cmd::DjToggle { profile_id, reply } => {
                let _ = reply.send(self.toggle_dj_mode(profile_id).await);
            }
            Cmd::DjSet {
                profile_id,
                active,
                reply,
            } => {
                let _ = reply.send(self.set_dj_mode(profile_id, active).await);
            }
            Cmd::DjSettingsGet { profile_id, reply } => {
                let r = self.get_state(profile_id).await.map(|s| s.dj_settings());
                let _ = reply.send(r);
            }
            Cmd::DjSettingsSave {
                profile_id,
                settings,
                reply,
            } => {
                let _ = reply.send(self.save_dj_settings(profile_id, settings).await);
            }
            Cmd::Volume {
                profile_id,
                level,
                reply,
            } => {
                let _ = reply.send(self.change_volume(level, profile_id).await);
            }
            Cmd::Position {
                profile_id,
                seconds,
                reply,
            } => {
                let _ = reply.send(self.set_seconds(seconds, profile_id).await);
            }
            Cmd::CrossfadeGet { profile_id, reply } => {
                let r = self
                    .get_state(profile_id)
                    .await
                    .map(|s| s.crossfade_duration);
                let _ = reply.send(r);
            }
            Cmd::CrossfadeSet {
                profile_id,
                seconds,
                reply,
            } => {
                let _ = reply.send(self.set_crossfade_duration(seconds, profile_id).await);
            }
            Cmd::QueueGet { profile_id, reply } => {
                let _ = reply.send(self.get_queue(profile_id).await);
            }
            Cmd::QueueAdd {
                profile_id,
                song_ids,
                play_next,
                reply,
            } => {
                let _ = reply.send(self.add_to_queue(song_ids, play_next, profile_id).await);
            }
            Cmd::QueueRemoveSong {
                profile_id,
                song_id,
                reply,
            } => {
                let _ = reply.send(self.remove_song_from_queue(song_id, profile_id).await);
            }
            Cmd::QueueRemoveIndex {
                profile_id,
                index,
                reply,
            } => {
                let _ = reply.send(self.remove_from_queue_index(index, profile_id).await);
            }
            Cmd::QueueSkipTo {
                profile_id,
                index,
                reply,
            } => {
                let _ = reply.send(self.skip_to_queue_index(index, profile_id).await);
            }
            Cmd::QueueClear { profile_id, reply } => {
                let _ = reply.send(self.clear_queue(profile_id).await);
            }
            Cmd::QueueReplace {
                profile_id,
                song_ids,
                start_song_id,
                reply,
            } => {
                let _ = reply.send(
                    self.replace_queue(song_ids, start_song_id, profile_id)
                        .await,
                );
            }
            Cmd::QueueMove {
                profile_id,
                from,
                to,
                reply,
            } => {
                let _ = reply.send(self.move_in_queue(from, to, profile_id).await);
            }
            Cmd::History {
                profile_id,
                page,
                page_size,
                reply,
            } => {
                let r = playback_repo::get_history(&self.music, page, page_size, profile_id, "")
                    .await
                    .map(Value::Array)
                    .map_err(|e| {
                        tracing::error!("history load failed: {}", e);
                        "Failed to load history".to_string()
                    });
                let _ = reply.send(r);
            }
            Cmd::QueuePage {
                profile_id,
                page,
                limit,
                search,
                reply,
            } => {
                let r = self.queue_page(profile_id, page, limit, &search).await;
                let _ = reply.send(r);
            }
            Cmd::ReplanDjTransitionsForAnalyzedSong { song_id, reply } => {
                let _ = reply.send(self.replan_dj_transitions_for_analyzed_song(song_id).await);
            }
        }
    }

    /// `PlaybackController.getQueuePageView` + `getCurrentSongView`.
    async fn queue_page(
        &mut self,
        profile_id: i64,
        page: i64,
        limit: i64,
        search: &str,
    ) -> Result<Value, String> {
        let st = self.get_state(profile_id).await?;
        let ids = st.cue.clone();
        let limit = limit.max(1);
        let page = page.max(1);
        if ids.is_empty() {
            return Ok(serde_json::json!({ "songs": [], "total": 0 }));
        }
        let map_err = |e: sqlx::Error| {
            tracing::error!("queue page load failed: {}", e);
            "Failed to load queue".to_string()
        };
        if !search.trim().is_empty() {
            let total = music_repo::count_ids_with_search(&self.music, &ids, search)
                .await
                .map_err(map_err)?;
            let offset = (page - 1) * limit;
            if offset >= total {
                return Ok(serde_json::json!({ "songs": [], "total": total }));
            }
            let songs = music_repo::queue_page_views(&self.music, &ids, search, offset, limit)
                .await
                .map_err(map_err)?;
            return Ok(serde_json::json!({ "songs": songs, "total": total }));
        }
        let total = ids.len() as i64;
        let offset = (page - 1) * limit;
        if offset >= total {
            return Ok(serde_json::json!({ "songs": [], "total": total }));
        }
        let end = (offset + limit).min(total) as usize;
        let page_ids = &ids[offset as usize..end];
        let songs =
            music_repo::queue_page_views(&self.music, page_ids, "", 0, page_ids.len() as i64)
                .await
                .map_err(map_err)?;
        Ok(serde_json::json!({ "songs": songs, "total": total }))
    }

    // ------------------------------------------------------------ persistence helpers

    async fn find_song(&self, id: i64) -> Option<SongRow> {
        match music_repo::find_song(&self.music, id).await {
            Ok(song) => song,
            Err(e) => {
                tracing::error!("Song lookup failed for id {}: {}", id, e);
                None
            }
        }
    }

    async fn load_all_songs(&self) -> Vec<SongRow> {
        match music_repo::find_all_songs(&self.music).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!("Music library song lookup failed: {}", e);
                Vec::new()
            }
        }
    }

    /// `PlaybackQueueController.enforceQueueWindow`, including its trim log.
    fn enforce_queue_window(&self, st: &mut PlaybackState) {
        let before_index = st.cue_index;
        let before_cue = st.cue.len();
        let before_orig = st.original_cue.len();
        st.enforce_queue_window();
        if before_index != st.cue_index || before_cue != st.cue.len() {
            let max = st.cue_index.max(0) as usize + 1 + MAX_QUEUE_AHEAD;
            tracing::info!(
                "Trimmed playback queue window for profile {}: cueIndex {} -> {}, cue {} -> {}, originalCue {} (kept), max={}",
                st.profile_id,
                before_index,
                st.cue_index,
                before_cue,
                st.cue.len(),
                before_orig,
                max
            );
        }
    }

    async fn add_history(&self, song_id: i64, profile_id: i64) {
        if let Err(e) = playback_repo::add_history(&self.music, song_id, profile_id).await {
            tracing::error!(
                "Failed to add playback history for song {} / profile {}: {}",
                song_id,
                profile_id,
                e
            );
        }
    }

    fn broadcast_history(&self, profile_id: i64) {
        let _ = self.events.send(MusicEvent::HistoryUpdate { profile_id });
    }

    fn broadcast_state(&self, st: &PlaybackState) {
        let _ = self.events.send(MusicEvent::State {
            profile_id: st.profile_id,
            payload: st.to_json(),
        });
    }

    async fn maybe_persist(&mut self, profile_id: i64, st: &mut PlaybackState, force: bool) {
        let now = Instant::now();
        if !force
            && let Some(last) = self.last_save.get(&profile_id)
            && now.duration_since(*last) < MIN_SAVE_INTERVAL
        {
            return;
        }
        if let Err(e) = playback_repo::save_playback_state(&self.music, st).await {
            tracing::error!(
                "Failed to persist playback state for profile {}: {}",
                profile_id,
                e
            );
            return;
        }
        self.last_save.insert(profile_id, now);
    }

    /// `PlaybackStateService.getOrCreateState` + `PlaybackController.getState`.
    async fn get_state(&mut self, profile_id: i64) -> Result<PlaybackState, String> {
        if let Some(st) = self.states.get(&profile_id) {
            return Ok(st.clone());
        }
        match repo::find_profile_by_id(&self.settings, profile_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return Err(format!("Profile with ID {profile_id} not found.")),
            Err(e) => {
                tracing::error!("Profile lookup failed for {}: {}", profile_id, e);
                return Err("Failed to load profile".to_string());
            }
        }
        let mut st = match playback_repo::load_playback_state(
            &self.music,
            profile_id,
            &self.boot_id,
        )
        .await
        {
            Ok(Some(st)) => st,
            Ok(None) => PlaybackState::default_for(profile_id, &self.boot_id),
            Err(e) => {
                tracing::error!(
                    "Failed to load playback state for profile {}: {}",
                    profile_id,
                    e
                );
                PlaybackState::default_for(profile_id, &self.boot_id)
            }
        };
        st.apply_loaded_defaults();
        if st.cue.len() > 502 {
            self.enforce_queue_window(&mut st);
        }
        st.server_boot_id = self.boot_id.clone();
        self.states.insert(profile_id, st.clone());
        Ok(st)
    }

    /// `PlaybackController.updateState`.
    async fn update_state(
        &mut self,
        profile_id: i64,
        mut st: PlaybackState,
        should_broadcast: bool,
    ) -> Result<PlaybackState, String> {
        if let Some(song_id) = st.current_song_id {
            match self.find_song(song_id).await {
                Some(song) => {
                    st.artist_name = song.artist.clone();
                    st.song_name = song.title.clone();
                    st.duration = song.duration_seconds as f64;
                }
                None => {
                    st.artist_name = Some("Unknown Artist".to_string());
                    st.song_name = Some("Unknown Title".to_string());
                    st.duration = 0.0;
                }
            }
        }
        let now = now_ms();
        st.server_time = now;
        st.server_boot_id = self.boot_id.clone();
        st.last_update_time = now;
        self.maybe_persist(profile_id, &mut st, false).await;
        self.states.insert(profile_id, st.clone());
        if should_broadcast {
            self.broadcast_state(&st);
        }
        Ok(st)
    }

    async fn broadcast_state_if_necessary(
        &mut self,
        profile_id: i64,
        st: PlaybackState,
    ) -> Result<(), String> {
        // Java mutates the in-memory PlaybackState object directly before the
        // throttle check, so the new position is retained even when a broadcast
        // is skipped. Keep the map in sync before deciding whether to persist /
        // broadcast.
        self.states.insert(profile_id, st.clone());
        let now = Instant::now();
        let due = self
            .last_broadcast
            .get(&profile_id)
            .map(|last| now.duration_since(*last) >= BROADCAST_THROTTLE)
            .unwrap_or(true);
        if due {
            self.last_broadcast.insert(profile_id, now);
            self.update_state(profile_id, st, true).await?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ playback tick

    async fn process_ticks(&mut self) {
        let playing: Vec<i64> = self
            .states
            .values()
            .filter(|s| s.playing && s.current_song_id.is_some())
            .map(|s| s.profile_id)
            .collect();
        for profile_id in playing {
            if let Err(e) = self.process_playback_tick(profile_id).await {
                tracing::error!("Playback tick failed for profile {}: {}", profile_id, e);
            }
        }
    }

    async fn process_playback_tick(&mut self, profile_id: i64) -> Result<(), String> {
        let Ok(mut st) = self.get_state(profile_id).await else {
            return Ok(());
        };
        if !(st.playing && st.current_song_id.is_some()) {
            return Ok(());
        }
        let new_time = st.current_time + (PLAYBACK_TICK_MS as f64 / 1000.0);
        let crossfade_duration = st.crossfade_duration;
        let crossfade_threshold = st.duration - crossfade_duration as f64;
        let dj_active = st.dj_mode_active;
        let dj_planned = st.dj_transition_planned == Some(true);

        if dj_active && dj_planned && st.dj_exit_time.is_some() && st.duration > 0.0 {
            let dj_fade = st
                .dj_transition_crossfade
                .filter(|v| *v > 0)
                .unwrap_or(crossfade_duration);
            let dj_advance_time = st.dj_exit_time.unwrap_or(0.0) + dj_fade as f64;
            if new_time >= dj_advance_time {
                if new_time >= dj_advance_time + DJ_CLIENT_GRACE_SECONDS {
                    tracing::info!(
                        "[DJ] Frontend did not report the transition within {}s, falling back to server-side advance",
                        DJ_CLIENT_GRACE_SECONDS as i32
                    );
                    self.handle_song_ended(profile_id).await?;
                } else {
                    st.current_time = new_time;
                    self.broadcast_state_if_necessary(profile_id, st).await?;
                }
            } else {
                st.current_time = new_time;
                self.broadcast_state_if_necessary(profile_id, st).await?;
            }
        } else if ((!dj_active || dj_planned)
            && crossfade_duration > 0
            && st.duration > crossfade_duration as f64
            && new_time >= crossfade_threshold
            && st.duration > 0.0)
            || (new_time >= st.duration && st.duration > 0.0)
        {
            self.handle_song_ended(profile_id).await?;
        } else {
            st.current_time = new_time;
            self.broadcast_state_if_necessary(profile_id, st).await?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ state operations

    async fn select_song(&mut self, id: i64, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        let current_id = st.current_song_id;
        let current = match current_id {
            Some(cid) => self.find_song(cid).await,
            None => None,
        };
        st.clear_dj_transition_plan();

        if let Some(cur) = &current
            && cur.id == id
        {
            st.playing = !st.playing;
            tracing::info!(
                "Playback toggled for song: {}",
                cur.title.as_deref().unwrap_or("")
            );
            if !st.playing {
                self.stop_playback_timer(profile_id);
            }
            self.update_state(profile_id, st, true).await?;
            return Ok(());
        }
        // Save the current song to history before selecting a new one.
        if let Some(prev_id) = st.current_song_id
            && let Some(finished) = self.find_song(prev_id).await
        {
            self.add_history(finished.id, profile_id).await;
            self.broadcast_history(profile_id);
        }
        let new_song = self.find_song(id).await;
        st.current_song_id = Some(id);
        st.artist_name = Some(
            new_song
                .as_ref()
                .and_then(|s| s.artist.clone())
                .unwrap_or_else(|| "Unknown Artist".to_string()),
        );
        st.song_name = Some(
            new_song
                .as_ref()
                .and_then(|s| s.title.clone())
                .unwrap_or_else(|| "Unknown Title".to_string()),
        );
        st.duration = new_song
            .as_ref()
            .map(|s| s.duration_seconds as f64)
            .unwrap_or(0.0);
        st.playing = true;
        st.current_time = 0.0;
        if st.shuffle_mode == ShuffleMode::SmartShuffle {
            st.smart_shuffle_retarget_pending = true;
        }
        tracing::info!("Song selected: {}", st.song_name.as_deref().unwrap_or(""));
        self.queue_add_to_state(&mut st, &[id], false);
        if let Some(pos) = st.cue.iter().position(|x| *x == id) {
            st.cue_index = pos as i32;
        }
        if st.dj_mode_active {
            self.plan_dj_transition_for_new_song(&mut st, profile_id)
                .await;
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    /// Java `stopPlaybackTimer`: in the actor there is no per-profile task to
    /// cancel, but the broadcast throttle entry is cleared like Java.
    fn stop_playback_timer(&mut self, profile_id: i64) {
        if self.last_broadcast.remove(&profile_id).is_some() {
            tracing::info!("Playback timer stopped for profile: {}", profile_id);
        }
    }

    async fn stop_playback(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        self.queue_clear_state(&mut st);
        self.stop_playback_timer(profile_id);
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    fn record_advance_from(&mut self, profile_id: i64, song_id: Option<i64>) {
        let Some(song_id) = song_id else { return };
        let now = Instant::now();
        let records = self.recent_advances.entry(profile_id).or_default();
        records.push_front((song_id, now));
        while let Some((_, t)) = records.back() {
            if now.duration_since(*t) > ADVANCE_ECHO_WINDOW {
                records.pop_back();
            } else {
                break;
            }
        }
    }

    fn is_echo_advance(&self, profile_id: i64, ended_song_id: Option<i64>) -> bool {
        let Some(ended) = ended_song_id else {
            return false;
        };
        let Some(records) = self.recent_advances.get(&profile_id) else {
            return false;
        };
        let now = Instant::now();
        records
            .iter()
            .any(|(id, t)| *id == ended && now.duration_since(*t) <= ADVANCE_ECHO_WINDOW)
    }

    async fn advance_song(
        &mut self,
        forward: bool,
        from_song_end: bool,
        profile_id: i64,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        self.record_advance_from(profile_id, st.current_song_id);

        // Repeat ONE repeats only on a natural end.
        if from_song_end && st.repeat_mode == RepeatMode::One {
            st.current_time = 0.0;
            st.playing = true;
            st.dj_entry_time = None;
            st.position_version += 1;
            self.update_state(profile_id, st, true).await?;
            return Ok(());
        }

        let max_attempts = 2000;
        for attempt in 0..max_attempts {
            let mut skipped_early = false;
            if !from_song_end && st.duration > 0.0 {
                let percent_played = (st.current_time / st.duration) * 100.0;
                if percent_played < 20.0 {
                    skipped_early = true;
                }
            }
            let next_song_id = self
                .queue_advance(
                    &mut st,
                    forward,
                    skipped_early,
                    !from_song_end,
                    profile_id,
                    0,
                )
                .await;

            let Some(next_id) = next_song_id else {
                if !forward
                    && st.repeat_mode == RepeatMode::All
                    && let Ok(history_ids) =
                        playback_repo::recently_played_song_ids(&self.music, 10, profile_id).await
                {
                    for h_id in history_ids {
                        if Some(h_id) != st.current_song_id
                            && let Some(history_song) = self.find_song(h_id).await
                        {
                            st.current_song_id = Some(h_id);
                            st.artist_name = history_song.artist.clone();
                            st.song_name = history_song.title.clone();
                            st.duration = history_song.duration_seconds as f64;
                            st.playing = true;
                            st.current_time = 0.0;
                            self.update_state(profile_id, st, true).await?;
                            return Ok(());
                        }
                    }
                }
                tracing::info!(
                    "No next song found for profile {}. Stopping playback. [cueSize={} cueIndex={} repeat={:?} shuffle={:?} currentSong={:?}]",
                    profile_id,
                    st.cue.len(),
                    st.cue_index,
                    st.repeat_mode,
                    st.shuffle_mode,
                    st.current_song_id
                );
                self.stop_playback_timer(profile_id);
                st.playing = false;
                st.current_song_id = None;
                self.update_state(profile_id, st, true).await?;
                return Ok(());
            };

            if from_song_end
                && Some(next_id) == st.current_song_id
                && st.repeat_mode != RepeatMode::All
            {
                tracing::warn!(
                    "advanceSong resolved to the current song on natural end; forcing stop to avoid double restart."
                );
                self.stop_playback_timer(profile_id);
                st.playing = false;
                st.current_song_id = None;
                st.dj_entry_time = None;
                self.update_state(profile_id, st, true).await?;
                return Ok(());
            }

            if let Some(new_song) = self.find_song(next_id).await {
                if let Some(cur_id) = st.current_song_id
                    && cur_id != next_id
                    && let Some(cur) = self.find_song(cur_id).await
                {
                    self.add_history(cur.id, profile_id).await;
                    self.broadcast_history(profile_id);
                }
                st.current_song_id = Some(next_id);
                st.artist_name = new_song.artist.clone();
                st.song_name = new_song.title.clone();
                st.duration = new_song.duration_seconds as f64;
                st.playing = true;
                let entry_time = st.dj_entry_time;
                st.current_time = entry_time.unwrap_or(0.0);
                st.dj_entry_time = None;
                if st.dj_mode_active {
                    if st.crossfade_duration == 0 {
                        st.crossfade_duration = 8;
                    }
                    st.clear_dj_transition_plan();
                    self.plan_dj_transition_for_new_song(&mut st, profile_id)
                        .await;
                }
                self.update_state(profile_id, st, true).await?;
                return Ok(());
            } else {
                tracing::warn!(
                    "Song with ID {} not found in database. Removing from queue and trying next (attempt {})",
                    next_id,
                    attempt + 1
                );
                self.queue_remove_from_state(&mut st, next_id);
            }
        }
        tracing::error!(
            "Maximum attempts reached while trying to find a valid next song for profile {}",
            profile_id
        );
        self.stop_playback(profile_id).await?;
        Ok(())
    }

    async fn next(&mut self, profile_id: i64, ended_song_id: Option<i64>) -> Result<(), String> {
        if let Some(ended) = ended_song_id {
            if self.is_echo_advance(profile_id, Some(ended)) {
                tracing::info!(
                    "Ignoring echoed next for ended song {} (already advanced).",
                    ended
                );
                return Ok(());
            }
            let st = self.get_state(profile_id).await?;
            if Some(ended) != st.current_song_id {
                tracing::info!(
                    "Ignoring stale next echo for song {} (no longer current).",
                    ended
                );
                return Ok(());
            }
            return self.handle_song_ended(profile_id).await;
        }
        let mut st = self.get_state(profile_id).await?;
        st.clear_dj_transition_plan();
        self.states.insert(profile_id, st);
        tracing::info!("Skipped to next song.");
        self.advance_song(true, false, profile_id).await
    }

    async fn previous(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.clear_dj_transition_plan();
        tracing::info!("Skipped to previous song.");
        let has_previous_track = if !st.cue.is_empty() {
            st.cue_index > 0 || (st.repeat_mode == RepeatMode::All && st.cue.len() > 1)
        } else {
            false
        };
        if st.current_time > 3.0 {
            st.current_time = 0.0;
            st.position_version += 1;
            self.update_state(profile_id, st, true).await?;
            return Ok(());
        }
        self.states.insert(profile_id, st.clone());
        if has_previous_track {
            return self.advance_song(false, false, profile_id).await;
        }
        st.current_time = 0.0;
        st.position_version += 1;
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn handle_transition_started(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.dj_transition_planned == Some(true) && st.dj_next_song_id.is_some() {
            let now = Instant::now();
            if let Some(last) = self.last_dj_transition_started.get(&profile_id)
                && now.duration_since(*last) < MIN_DJ_TRANSITION_GAP
            {
                tracing::warn!("Ignoring rapid DJ transition for profile {}", profile_id);
                return Ok(());
            }
            self.last_dj_transition_started.insert(profile_id, now);
            let old_song_id = st.current_song_id;
            let next_song_id = st.dj_next_song_id.unwrap_or(0);
            let entry_time = st.dj_entry_time;
            self.record_advance_from(profile_id, old_song_id);
            if let Some(old) = old_song_id
                && let Some(cur) = self.find_song(old).await
            {
                self.add_history(cur.id, profile_id).await;
                self.broadcast_history(profile_id);
            }
            if let Some(next_song) = self.find_song(next_song_id).await {
                self.queue_advance(&mut st, true, false, false, profile_id, 0)
                    .await;
                Self::align_cue_to_song(&mut st, next_song_id);
                st.current_song_id = Some(next_song_id);
                st.artist_name = next_song.artist.clone();
                st.song_name = next_song.title.clone();
                st.duration = next_song.duration_seconds as f64;
                st.current_time = entry_time.unwrap_or(0.0);
                st.position_version += 1;
                st.playing = true;
                st.clear_dj_transition_plan();
                if st.dj_mode_active {
                    tracing::info!(
                        "[DJ] Planning next transition for new song: {}",
                        next_song.title.as_deref().unwrap_or("null")
                    );
                    self.plan_dj_transition_for_new_song(&mut st, profile_id)
                        .await;
                }
                self.update_state(profile_id, st, true).await?;
            }
        }
        Ok(())
    }

    fn align_cue_to_song(st: &mut PlaybackState, song_id: i64) {
        match st.cue.iter().position(|x| *x == song_id) {
            Some(idx) => st.cue_index = idx as i32,
            None => {
                let idx = st.cue_index.max(0).min(st.cue.len() as i32) as usize;
                st.cue.insert(idx, song_id);
                st.cue_index = idx as i32;
            }
        }
    }

    async fn handle_song_ended(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.dj_mode_active {
            st.clear_dj_transition_plan();
        }
        self.states.insert(profile_id, st);
        tracing::info!("Song ended naturally.");
        self.advance_song(true, true, profile_id).await
    }

    async fn pause_playback(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.playing = false;
        self.stop_playback_timer(profile_id);
        tracing::info!("Playback paused (force).");
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn resume_playback(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.playing {
            return Ok(());
        }
        if st.current_song_id.is_none() {
            self.states.insert(profile_id, st);
            return self.advance_song(true, false, profile_id).await;
        }
        st.playing = true;
        tracing::info!("Playback resumed (direct).");
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn toggle_play(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.current_song_id.is_none() && !st.playing {
            self.states.insert(profile_id, st);
            return self.advance_song(true, false, profile_id).await;
        }
        st.playing = !st.playing;
        if !st.playing {
            self.stop_playback_timer(profile_id);
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn set_shuffle(&mut self, profile_id: i64, mode: ShuffleMode) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.shuffle_mode == mode {
            return self.update_state(profile_id, st, true).await.map(|_| ());
        }
        st.clear_dj_transition_plan();
        st.smart_shuffle_retarget_pending = false;
        match mode {
            ShuffleMode::Shuffle => self.init_shuffle(&mut st).await,
            ShuffleMode::SmartShuffle => self.init_smart_shuffle(&mut st, profile_id).await,
            ShuffleMode::Off => self.clear_shuffle(&mut st),
        }
        st.shuffle_mode = mode;
        if st.dj_mode_active {
            self.plan_next_dj_transition(&mut st, profile_id).await;
        }
        tracing::info!("Shuffle mode set to: {}", mode.as_str());
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn toggle_shuffle(&mut self, profile_id: i64) -> Result<(), String> {
        let st = self.get_state(profile_id).await?;
        let new_mode = match st.shuffle_mode {
            ShuffleMode::Off => ShuffleMode::Shuffle,
            ShuffleMode::Shuffle => ShuffleMode::SmartShuffle,
            ShuffleMode::SmartShuffle => ShuffleMode::Off,
        };
        let mut st = st;
        st.clear_dj_transition_plan();
        st.smart_shuffle_retarget_pending = false;
        match new_mode {
            ShuffleMode::Shuffle => self.init_shuffle(&mut st).await,
            ShuffleMode::SmartShuffle => self.init_smart_shuffle(&mut st, profile_id).await,
            ShuffleMode::Off => self.clear_shuffle(&mut st),
        }
        st.shuffle_mode = new_mode;
        if st.dj_mode_active {
            self.plan_next_dj_transition(&mut st, profile_id).await;
        }
        tracing::info!("Shuffle mode set to: {}", new_mode.as_str());
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn set_dj_mode(&mut self, profile_id: i64, active: bool) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        let was_active = st.dj_mode_active;
        if was_active == active {
            return self.update_state(profile_id, st, true).await.map(|_| ());
        }
        st.dj_mode_active = active;
        if active {
            st.original_crossfade_duration = st.crossfade_duration;
            if st.crossfade_duration == 0 {
                st.crossfade_duration = 8;
            }
            self.plan_next_dj_transition(&mut st, profile_id).await;
            tracing::info!("DJ Mode activated (set)");
        } else {
            let original = st.original_crossfade_duration;
            st.crossfade_duration = original;
            st.original_crossfade_duration = 0;
            st.clear_dj_transition_plan();
            tracing::info!("DJ Mode deactivated (set)");
        }
        self.maybe_persist(profile_id, &mut st, true).await;
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn toggle_dj_mode(&mut self, profile_id: i64) -> Result<(), String> {
        let st = self.get_state(profile_id).await?;
        self.set_dj_mode(profile_id, !st.dj_mode_active).await
    }

    async fn save_dj_settings(&mut self, profile_id: i64, dto: DjSettings) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        let old_genre_pool = st.dj_genre_pool.clone();
        let old_songs_per_genre = st.dj_songs_per_genre;
        let old_bpm_min = st.dj_bpm_min;
        let old_bpm_max = st.dj_bpm_max;
        let old_max_consec = st.dj_max_consecutive_by_artist;
        let old_skips = st.dj_skips_before_genre_change;
        let old_year_min = st.dj_year_min;
        let old_year_max = st.dj_year_max;

        st.dj_genre_pool = dto.genre_pool;
        st.dj_songs_per_genre = dto.songs_per_genre.clamp(0, 10);
        st.dj_crossfade_override = dto.crossfade.clamp(-1, 6);
        let strictness = dto.strictness.to_uppercase();
        st.dj_strictness = match strictness.as_str() {
            "LOW" | "MEDIUM" | "HIGH" => strictness,
            _ => "MEDIUM".to_string(),
        };
        let bpm_min = dto.bpm_min.max(0);
        let mut bpm_max = dto.bpm_max.max(0);
        if bpm_min > bpm_max && bpm_max > 0 {
            bpm_max = bpm_min;
        }
        st.dj_bpm_min = bpm_min;
        st.dj_bpm_max = bpm_max;
        st.dj_max_consecutive_by_artist = dto.max_consecutive_by_artist.clamp(0, 10);
        st.dj_skips_before_genre_change = dto.skips_before_genre_change.clamp(0, 10);
        let year_min = dto.year_min.max(0);
        let mut year_max = dto.year_max.max(0);
        if year_min > year_max && year_max > 0 {
            year_max = year_min;
        }
        st.dj_year_min = year_min;
        st.dj_year_max = year_max;

        self.maybe_persist(profile_id, &mut st, true).await;

        let selection_changed = old_genre_pool != st.dj_genre_pool
            || old_songs_per_genre != st.dj_songs_per_genre
            || old_bpm_min != st.dj_bpm_min
            || old_bpm_max != st.dj_bpm_max
            || old_max_consec != st.dj_max_consecutive_by_artist
            || old_year_min != st.dj_year_min
            || old_year_max != st.dj_year_max;
        if st.shuffle_mode == ShuffleMode::SmartShuffle && selection_changed {
            self.init_smart_shuffle(&mut st, profile_id).await;
        }
        if st.dj_mode_active {
            st.clear_dj_transition_plan();
            self.plan_next_dj_transition(&mut st, profile_id).await;
        }
        if old_skips != st.dj_skips_before_genre_change {
            st.dj_genre_skip_count = 0;
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn toggle_repeat(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.repeat_mode = match st.repeat_mode {
            RepeatMode::Off => RepeatMode::One,
            RepeatMode::One => RepeatMode::All,
            RepeatMode::All => RepeatMode::Off,
        };
        tracing::info!("Repeat mode toggled to: {}", st.repeat_mode.as_str());
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn set_repeat(&mut self, profile_id: i64, mode: RepeatMode) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.repeat_mode = mode;
        tracing::info!("Repeat mode set to: {}", mode.as_str());
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn change_volume(&mut self, level: f64, profile_id: i64) -> Result<(), String> {
        // Java PlaybackController.changeVolume maps negatives and NaN to 0.0,
        // then caps values above 1.0.
        let level = if level < 0.0 || level.is_nan() {
            0.0
        } else if level > 1.0 {
            1.0
        } else {
            level
        };
        let mut st = self.get_state(profile_id).await?;
        st.volume = level;
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn set_seconds(&mut self, seconds: f64, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.current_time = if seconds.is_nan() {
            seconds
        } else {
            seconds.max(0.0)
        };
        st.position_version += 1;
        if st.dj_mode_active {
            st.clear_dj_transition_plan();
            self.plan_next_dj_transition(&mut st, profile_id).await;
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn set_crossfade_duration(
        &mut self,
        seconds: i32,
        profile_id: i64,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.crossfade_duration = seconds.clamp(0, 10);
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn get_current_song(&mut self, profile_id: i64) -> Result<Value, String> {
        let st = self.get_state(profile_id).await?;
        if let Some(id) = st.current_song_id {
            return Ok(self
                .find_song(id)
                .await
                .map(|s| s.to_json())
                .unwrap_or(Value::Null));
        }
        if let Some(first) = st.cue.first() {
            return Ok(self
                .find_song(*first)
                .await
                .map(|s| s.to_json())
                .unwrap_or(Value::Null));
        }
        let all = music_repo::find_all_songs(&self.music)
            .await
            .unwrap_or_default();
        Ok(all.first().map(|s| s.to_json()).unwrap_or(Value::Null))
    }

    async fn get_previous_song(&mut self, profile_id: i64) -> Result<Value, String> {
        let st = self.get_state(profile_id).await?;
        if st.cue.is_empty() || st.cue_index <= 0 {
            let last = playback_repo::last_played_song_id(&self.music, profile_id)
                .await
                .unwrap_or(None);
            let song = match last {
                Some(id) => self.find_song(id).await,
                None => None,
            };
            return Ok(song.map(|s| s.to_json()).unwrap_or(Value::Null));
        }
        let prev = st.cue[(st.cue_index - 1) as usize];
        Ok(self
            .find_song(prev)
            .await
            .map(|s| s.to_json())
            .unwrap_or(Value::Null))
    }

    async fn get_next_song(&mut self, profile_id: i64) -> Result<Value, String> {
        let st = self.get_state(profile_id).await?;
        if st.cue.is_empty() || st.cue_index >= st.cue.len() as i32 - 1 {
            return Ok(Value::Null);
        }
        let next = st.cue[(st.cue_index + 1) as usize];
        Ok(self
            .find_song(next)
            .await
            .map(|s| s.to_json())
            .unwrap_or(Value::Null))
    }

    async fn add_to_queue(
        &mut self,
        song_ids: Vec<i64>,
        play_next: bool,
        profile_id: i64,
    ) -> Result<(), String> {
        if song_ids.is_empty() {
            return Ok(());
        }
        let mut st = self.get_state(profile_id).await?;
        self.queue_add_to_state(&mut st, &song_ids, play_next);
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn remove_song_from_queue(
        &mut self,
        song_id: i64,
        profile_id: i64,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        self.queue_remove_from_state(&mut st, song_id);
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn clear_queue(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        self.queue_clear_state(&mut st);
        self.stop_playback_timer(profile_id);
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn move_in_queue(&mut self, from: i32, to: i32, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.cue.is_empty()
            || from < 0
            || from as usize >= st.cue.len()
            || to < 0
            || to as usize >= st.cue.len()
        {
            return Ok(());
        }
        let item = st.cue.remove(from as usize);
        st.cue.insert(to as usize, item);
        let current_idx = st.cue_index;
        if current_idx == from {
            st.cue_index = to;
        } else if from < current_idx && to >= current_idx {
            st.cue_index = current_idx - 1;
        } else if from > current_idx && to <= current_idx {
            st.cue_index = current_idx + 1;
        }
        self.enforce_queue_window(&mut st);
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn get_queue(&mut self, profile_id: i64) -> Result<Value, String> {
        let st = self.get_state(profile_id).await?;
        let songs = music_repo::find_songs_by_ids(&self.music, &st.cue)
            .await
            .map_err(|e| {
                tracing::error!("Queue load failed: {}", e);
                "Failed to load queue".to_string()
            })?;
        Ok(Value::Array(songs.iter().map(|s| s.to_json()).collect()))
    }

    async fn replace_queue(
        &mut self,
        song_ids: Vec<i64>,
        start_song_id: Option<i64>,
        profile_id: i64,
    ) -> Result<(), String> {
        if song_ids.is_empty() {
            return Ok(());
        }
        // Deduplicate preserving order (LinkedHashSet).
        let mut ids: Vec<i64> = Vec::new();
        for id in song_ids {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let mut st = self.get_state(profile_id).await?;
        let previous_song_id = st.current_song_id;
        st.clear_dj_transition_plan();
        st.current_playlist_id = None;
        let mode = st.shuffle_mode;
        let requested = start_song_id.filter(|id| ids.contains(id));

        st.cue = ids.clone();
        st.original_cue = ids.clone();
        st.cue_index = -1;
        st.current_song_id = None;
        st.current_time = 0.0;
        st.playing = false;

        match mode {
            ShuffleMode::Shuffle => {
                if let Some(req) = requested {
                    st.current_song_id = Some(req);
                }
                self.init_shuffle(&mut st).await;
            }
            ShuffleMode::SmartShuffle => {
                if let Some(req) = requested {
                    st.current_song_id = Some(req);
                }
                self.init_smart_shuffle(&mut st, profile_id).await;
            }
            ShuffleMode::Off => {}
        }

        let target = if let Some(req) = requested {
            req
        } else if mode != ShuffleMode::Off && !st.cue.is_empty() {
            st.cue[0]
        } else {
            ids[0]
        };

        let song = self.find_song(target).await;
        if let Some(prev_id) = previous_song_id
            && prev_id != target
            && let Some(prev_song) = self.find_song(prev_id).await
        {
            self.add_history(prev_song.id, profile_id).await;
            self.broadcast_history(profile_id);
        }
        st.current_song_id = Some(target);
        st.cue_index = st
            .cue
            .iter()
            .position(|x| *x == target)
            .map(|i| i as i32)
            .unwrap_or(-1);
        st.song_name = Some(
            song.as_ref()
                .and_then(|s| s.title.clone())
                .unwrap_or_else(|| "Unknown Title".to_string()),
        );
        st.artist_name = Some(
            song.as_ref()
                .and_then(|s| s.artist.clone())
                .unwrap_or_else(|| "Unknown Artist".to_string()),
        );
        st.duration = song
            .as_ref()
            .map(|s| s.duration_seconds as f64)
            .unwrap_or(0.0);
        st.current_time = 0.0;
        st.playing = true;
        st.last_songs.clear();
        if mode == ShuffleMode::SmartShuffle && requested.is_some() {
            st.smart_shuffle_retarget_pending = true;
        }
        if st.dj_mode_active {
            self.plan_next_dj_transition(&mut st, profile_id).await;
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn skip_to_queue_index(&mut self, index: i32, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.cue.is_empty() || index < 0 || index as usize >= st.cue.len() {
            tracing::warn!(
                "skipToQueueIndex: index {} is outside the queue ({} entries)",
                index,
                st.cue.len()
            );
            return Ok(());
        }
        let index = index as usize;
        let new_cue: Vec<i64> = st.cue[index..].to_vec();
        let shuffled = matches!(
            st.shuffle_mode,
            ShuffleMode::Shuffle | ShuffleMode::SmartShuffle
        );
        if shuffled && !st.original_cue.is_empty() {
            let remaining: Vec<i64> = new_cue.clone();
            let new_orig: Vec<i64> = st
                .original_cue
                .iter()
                .copied()
                .filter(|id| remaining.contains(id))
                .collect();
            st.original_cue = new_orig;
        }
        st.cue = new_cue;
        st.cue_index = 0;
        st.current_song_id = st.cue.first().copied();
        st.current_time = 0.0;
        st.playing = true;
        self.enforce_queue_window(&mut st);

        let new_song = match st.current_song_id {
            Some(id) => self.find_song(id).await,
            None => None,
        };
        st.artist_name = Some(
            new_song
                .as_ref()
                .and_then(|s| s.artist.clone())
                .unwrap_or_else(|| "Unknown Artist".to_string()),
        );
        st.song_name = Some(
            new_song
                .as_ref()
                .and_then(|s| s.title.clone())
                .unwrap_or_else(|| "Unknown Title".to_string()),
        );
        st.duration = new_song
            .as_ref()
            .map(|s| s.duration_seconds as f64)
            .unwrap_or(0.0);
        st.clear_dj_transition_plan();
        if st.dj_mode_active && st.current_song_id.is_some() {
            if st.crossfade_duration == 0 {
                st.crossfade_duration = 8;
            }
            self.plan_dj_transition_for_new_song(&mut st, profile_id)
                .await;
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    async fn remove_from_queue_index(&mut self, index: i32, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.cue.is_empty() || index < 0 || index as usize >= st.cue.len() {
            return Ok(());
        }
        let song_to_remove = st.cue[index as usize];
        let previous_song_id = st.current_song_id;
        let plan_references_removed = st.dj_next_song_id == Some(song_to_remove);
        self.queue_remove_from_state(&mut st, song_to_remove);
        let current_changed = previous_song_id != st.current_song_id;
        if current_changed || plan_references_removed {
            st.clear_dj_transition_plan();
            if st.dj_mode_active && st.current_song_id.is_some() {
                self.plan_dj_transition_for_new_song(&mut st, profile_id)
                    .await;
            }
        }
        if current_changed && !st.playing {
            self.stop_playback_timer(profile_id);
        }
        self.update_state(profile_id, st, true).await?;
        Ok(())
    }

    // ------------------------------------------------------------ queue helpers (sync)

    fn queue_add_to_state(&self, st: &mut PlaybackState, song_ids: &[i64], play_next: bool) {
        if song_ids.is_empty() {
            return;
        }
        let mut insert_index = if play_next && st.cue_index >= 0 {
            (st.cue_index + 1) as usize
        } else {
            st.cue.len()
        };
        for id in song_ids {
            if !st.cue.contains(id) {
                if insert_index > st.cue.len() {
                    insert_index = st.cue.len();
                }
                st.cue.insert(insert_index, *id);
                insert_index += 1;
            }
        }
        self.enforce_queue_window(st);
    }

    fn queue_remove_from_state(&self, st: &mut PlaybackState, song_id: i64) {
        if let Some(index) = st.cue.iter().position(|x| *x == song_id) {
            st.cue.remove(index);
            if st.current_song_id == Some(song_id) {
                if st.cue.is_empty() || index >= st.cue.len() {
                    st.cue.clear();
                    st.cue_index = -1;
                    st.current_song_id = None;
                    st.playing = false;
                    st.current_time = 0.0;
                } else {
                    let next_index = index.min(st.cue.len() - 1);
                    st.cue_index = next_index as i32;
                    st.current_song_id = Some(st.cue[next_index]);
                    st.current_time = 0.0;
                }
            } else if index < st.cue_index as usize {
                st.cue_index -= 1;
            }
        }
        self.enforce_queue_window(st);
    }

    fn queue_clear_state(&self, st: &mut PlaybackState) {
        st.cue.clear();
        st.original_cue.clear();
        st.cue_index = -1;
        st.current_song_id = None;
        st.playing = false;
        st.current_time = 0.0;
        st.last_songs.clear();
        st.clear_dj_transition_plan();
        st.dj_genre_skip_count = 0;
    }

    async fn load_shuffle_tracks(&self, ids: &[i64]) -> Option<Vec<ShuffleTrack>> {
        let songs = match music_repo::find_songs_by_ids(&self.music, ids).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!("Shuffle metadata lookup failed: {}", e);
                return None;
            }
        };
        let by_id: HashMap<i64, SongRow> = songs.into_iter().map(|s| (s.id, s)).collect();
        Some(
            ids.iter()
                .map(|id| {
                    by_id
                        .get(id)
                        .map(shuffle_track_for_song)
                        .unwrap_or_else(|| ShuffleTrack {
                            id: *id,
                            ..ShuffleTrack::default()
                        })
                })
                .collect(),
        )
    }

    async fn init_shuffle(&mut self, st: &mut PlaybackState) {
        if st.original_cue.is_empty() {
            st.original_cue = st.cue.clone();
        }
        if st.cue.is_empty() {
            return;
        }
        let ids = st.cue.clone();
        let pinned = st.current_song_id.filter(|id| ids.contains(id));
        let seed = fresh_shuffle_seed();
        let order = match self.load_shuffle_tracks(&ids).await {
            Some(tracks) => {
                perceived_shuffle_order(&tracks, pinned, seed, &ShuffleOptions::standard())
            }
            None => {
                tracing::error!(
                    "Shuffle metadata load failed; falling back to plain Fisher-Yates order"
                );
                let mut cue = ids;
                if let Some(current) = pinned
                    && let Some(pos) = cue.iter().position(|x| *x == current)
                {
                    cue.remove(pos);
                    shuffle_slice(&mut cue);
                    cue.insert(0, current);
                } else {
                    shuffle_slice(&mut cue);
                }
                cue
            }
        };
        st.cue = order;
        st.cue_index = 0;
        self.enforce_queue_window(st);
    }

    fn clear_shuffle(&self, st: &mut PlaybackState) {
        if !st.original_cue.is_empty() {
            let restored = st.original_cue.clone();
            st.cue = restored.clone();
            st.original_cue = restored;
        }
        if let Some(current) = st.current_song_id {
            match st.cue.iter().position(|x| *x == current) {
                Some(idx) => st.cue_index = idx as i32,
                None => {
                    st.cue.insert(0, current);
                    st.cue_index = 0;
                }
            }
        } else {
            st.cue_index = -1;
        }
        self.enforce_queue_window(st);
    }

    /// `PlaybackQueueController.enforceMaxConsecutiveByArtistInCue` over a
    /// preloaded song map.
    fn enforce_max_consecutive_by_artist(
        &self,
        st: &PlaybackState,
        cue: &mut [i64],
        songs_by_id: &HashMap<i64, SongRow>,
    ) {
        enforce_artist_cap_in_cue(st, cue, songs_by_id);
    }

    /// DB-backed wrapper matching Java's `enforceMaxConsecutiveByArtistInCue`.
    async fn enforce_max_consecutive_by_artist_in_cue(&self, st: &PlaybackState, cue: &mut [i64]) {
        let cap = st.dj_max_consecutive_by_artist;
        if cap <= 0 || cue.len() <= 1 {
            return;
        }
        let songs = match music_repo::find_songs_by_ids(&self.music, cue).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!("Artist cap song lookup failed: {}", e);
                return;
            }
        };
        let songs_by_id: HashMap<i64, SongRow> = songs.into_iter().map(|s| (s.id, s)).collect();
        self.enforce_max_consecutive_by_artist(st, cue, &songs_by_id);
    }

    fn build_song_pool<'a>(
        &self,
        st: &PlaybackState,
        all_songs: &'a [SongRow],
    ) -> Vec<&'a SongRow> {
        let apply_filters = st.shuffle_mode == ShuffleMode::SmartShuffle;
        let source: Vec<&SongRow> = if !st.original_cue.is_empty() {
            let by_id: HashMap<i64, &SongRow> = all_songs.iter().map(|s| (s.id, s)).collect();
            st.original_cue
                .iter()
                .filter_map(|id| by_id.get(id).copied())
                .collect()
        } else {
            all_songs.iter().collect()
        };
        let mut seen: HashSet<i64> = HashSet::new();
        let mut out: Vec<&SongRow> = Vec::new();
        for song in source {
            if !seen.insert(song.id) {
                continue;
            }
            if !apply_filters {
                out.push(song);
                continue;
            }
            let genre_ok =
                is_genre_pool_unrestricted(st) || is_genre_allowed(st, song.genre.as_deref());
            let year_ok = is_year_allowed(st, song.release_date.as_deref());
            let min_bpm = st.dj_bpm_min.max(0) as i64;
            let max_bpm = st.dj_bpm_max.max(0) as i64;
            if genre_ok
                && year_ok
                && (min_bpm <= 0 || song.bpm >= min_bpm)
                && (max_bpm <= 0 || song.bpm <= max_bpm)
            {
                out.push(song);
            }
        }
        out
    }

    /// `PlaybackQueueController.libraryPool`: filtered source pool, or every
    /// song in the library when the filtered pool is empty.
    async fn library_pool(&self, st: &PlaybackState) -> Vec<i64> {
        let all_songs = self.load_all_songs().await;
        let pool: Vec<i64> = self
            .build_song_pool(st, &all_songs)
            .into_iter()
            .map(|s| s.id)
            .collect();
        if pool.is_empty() {
            all_songs.iter().map(|s| s.id).collect()
        } else {
            pool
        }
    }

    /// `PlaybackQueueController.extendCueFromSource`.
    fn extend_cue_from_source(st: &mut PlaybackState, wrap_when_exhausted: bool) -> bool {
        if st.original_cue.is_empty() || st.cue.is_empty() {
            return false;
        }
        let Some(current_id) = st.current_song_id else {
            return false;
        };
        let Some(source_index) = st.original_cue.iter().position(|x| *x == current_id) else {
            return false;
        };
        let mut tail: Vec<i64> = st.original_cue[source_index + 1..].to_vec();
        if tail.is_empty() {
            if !wrap_when_exhausted {
                return false;
            }
            tail = st.original_cue.clone();
        }
        let mut present: HashSet<i64> = st.cue.iter().copied().collect();
        let before = st.cue.len();
        for id in tail {
            if present.insert(id) {
                st.cue.push(id);
            }
        }
        st.cue.len() > before
    }

    /// `PlaybackQueueController.ensureQueueWindow`: extend a Shuffle OFF queue
    /// from its source, or refill a SMART_SHUFFLE / Repeat ALL queue when the
    /// current song became the last entry in the window.
    async fn ensure_queue_window(&mut self, st: &mut PlaybackState) {
        if st.cue.is_empty() || st.cue_index < 0 {
            return;
        }
        if st.cue.len() as i32 - st.cue_index > 1 {
            return;
        }
        if st.shuffle_mode == ShuffleMode::Off
            && Self::extend_cue_from_source(st, st.repeat_mode == RepeatMode::All)
        {
            return;
        }
        let should_refill =
            st.repeat_mode == RepeatMode::All || st.shuffle_mode == ShuffleMode::SmartShuffle;
        if !should_refill {
            return;
        }
        let profile_id = st.profile_id;
        self.refill_cue_from_pool(st, profile_id, true).await;
    }

    async fn refill_cue_from_pool(
        &mut self,
        st: &mut PlaybackState,
        profile_id: i64,
        manual_advance: bool,
    ) {
        let continuous = st.shuffle_mode != ShuffleMode::Off;
        if st.repeat_mode != RepeatMode::All && !manual_advance && !continuous {
            return;
        }
        let all_songs = self.load_all_songs().await;
        let mut pool_ids: Vec<i64> = self
            .build_song_pool(st, &all_songs)
            .into_iter()
            .map(|s| s.id)
            .collect();
        tracing::info!(
            "[refill] shuffle={:?} repeat={:?} manual={} originalCue={} pool={}",
            st.shuffle_mode,
            st.repeat_mode,
            manual_advance,
            st.original_cue.len(),
            pool_ids.len()
        );
        let smart = st.shuffle_mode == ShuffleMode::SmartShuffle;
        if continuous && pool_ids.len() <= 1 {
            tracing::info!(
                "Shuffle pool too small ({} song(s), originalCue={}); refilling from the full library",
                pool_ids.len(),
                st.original_cue.len()
            );
            pool_ids = all_songs.iter().map(|s| s.id).collect();
        }
        if pool_ids.is_empty() && smart && has_dj_restriction(st) {
            pool_ids = all_songs.iter().map(|s| s.id).collect();
        }
        if pool_ids.is_empty() {
            return;
        }
        if pool_ids.len() == 1 && smart && has_dj_restriction(st) {
            let widened: Vec<i64> = all_songs.iter().map(|s| s.id).collect();
            if widened.len() > 1 {
                pool_ids = widened;
            }
        }
        st.cue = pool_ids;
        st.original_cue.clear();
        st.cue_index = -1;
        match st.shuffle_mode {
            ShuffleMode::Shuffle => self.init_shuffle(st).await,
            ShuffleMode::SmartShuffle => self.init_smart_shuffle(st, profile_id).await,
            ShuffleMode::Off => {}
        }
        self.enforce_queue_window(st);
    }

    async fn init_smart_shuffle(&mut self, st: &mut PlaybackState, profile_id: i64) {
        st.smart_shuffle_retarget_pending = false;
        let mut pool_ids: Vec<i64> = if !st.original_cue.is_empty() {
            st.original_cue.clone()
        } else {
            st.cue.clone()
        };
        let mut seeded_from_library = false;
        if pool_ids.is_empty() && st.dj_mode_active && has_dj_restriction(st) {
            let all_songs = self.load_all_songs().await;
            pool_ids = all_songs.iter().map(|s| s.id).collect();
            seeded_from_library = true;
        }
        if pool_ids.is_empty() {
            return;
        }
        if !seeded_from_library && st.original_cue.is_empty() {
            st.original_cue = pool_ids.clone();
        }
        let songs = match music_repo::find_songs_by_ids(&self.music, &pool_ids).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!(
                    "Smart Shuffle song lookup failed for profile {}: {}",
                    profile_id,
                    e
                );
                return;
            }
        };
        let min_bpm = st.dj_bpm_min.max(0) as i64;
        let max_bpm = st.dj_bpm_max.max(0) as i64;
        let filtered: Vec<SongRow> = songs
            .into_iter()
            .filter(|s| {
                (is_genre_pool_unrestricted(st) || is_genre_allowed(st, s.genre.as_deref()))
                    && is_year_allowed(st, s.release_date.as_deref())
                    && (min_bpm <= 0 || s.bpm >= min_bpm)
                    && (max_bpm <= 0 || s.bpm <= max_bpm)
            })
            .collect();
        if filtered.is_empty() {
            tracing::warn!(
                "Smart Shuffle pool is empty after filters for profile {}; keeping the current queue",
                profile_id
            );
            return;
        }
        let bpm_tolerance = self.effective_bpm_tolerance(st, "").await;
        let tracks: Vec<ShuffleTrack> = filtered.iter().map(shuffle_track_for_song).collect();
        let pinned = st
            .current_song_id
            .filter(|id| filtered.iter().any(|song| song.id == *id));
        let seed = fresh_shuffle_seed();
        let mut new_cue =
            perceived_shuffle_order(&tracks, pinned, seed, &ShuffleOptions::smart(bpm_tolerance));
        if st.dj_max_consecutive_by_artist > 0 {
            let songs_by_id: HashMap<i64, SongRow> =
                filtered.into_iter().map(|song| (song.id, song)).collect();
            self.enforce_max_consecutive_by_artist(st, &mut new_cue, &songs_by_id);
        }

        let current_id = st.current_song_id;
        st.cue = new_cue;
        match current_id {
            Some(cur) => match st.cue.iter().position(|x| *x == cur) {
                Some(idx) => st.cue_index = idx as i32,
                None => {
                    st.cue.insert(0, cur);
                    st.cue_index = 0;
                }
            },
            None => {
                if !st.cue.is_empty() {
                    st.cue_index = 0;
                    st.current_song_id = Some(st.cue[0]);
                } else {
                    st.cue_index = -1;
                }
            }
        }
        if let Err(e) =
            audio_analysis::ensure_upcoming_songs_analyzed_pool(&self.music, &st.cue, 5).await
        {
            tracing::warn!(
                "DJ lookahead analysis queueing failed after smart shuffle for profile {}: {}",
                profile_id,
                e
            );
        }
        self.enforce_queue_window(st);
    }

    /// `PlaybackQueueController.prepareSmartNextForDj`: let Smart Shuffle pick
    /// the following song when a new song starts under DJ Mode, before planning.
    async fn prepare_smart_next_for_dj(&mut self, st: &mut PlaybackState, profile_id: i64) {
        if st.shuffle_mode != ShuffleMode::SmartShuffle {
            return;
        }
        if st.cue.is_empty() || st.cue_index < 0 {
            return;
        }
        self.find_and_prepare_next_smart_song(st, false, profile_id, true)
            .await;
        let mut cue = st.cue.clone();
        self.enforce_max_consecutive_by_artist_in_cue(st, &mut cue)
            .await;
        st.cue = cue;
        if let Some(current) = st.current_song_id
            && let Some(relocated) = st.cue.iter().position(|x| *x == current)
        {
            st.cue_index = relocated as i32;
        }
    }

    /// `PlaybackController.planDjTransitionForNewSong`: a new song just
    /// started under DJ Mode — prepare the Smart Shuffle next pick, then plan.
    async fn plan_dj_transition_for_new_song(&mut self, st: &mut PlaybackState, profile_id: i64) {
        if !st.dj_mode_active {
            return;
        }
        if st.repeat_mode != RepeatMode::One {
            self.prepare_smart_next_for_dj(st, profile_id).await;
        }
        self.plan_next_dj_transition(st, profile_id).await;
    }

    /// `PlaybackController.planNextDjTransition`.
    async fn plan_next_dj_transition(&mut self, st: &mut PlaybackState, profile_id: i64) {
        if !st.dj_mode_active {
            tracing::debug!("[DJ] planNextDjTransition: DJ Mode not active, skipping");
            return;
        }
        if st.repeat_mode == RepeatMode::One {
            st.clear_dj_transition_plan();
            return;
        }
        let cue = st.cue.clone();
        let cue_index = st.cue_index;
        if cue.is_empty() || cue_index < 0 || cue_index >= cue.len() as i32 - 1 {
            tracing::info!(
                "[DJ] planNextDjTransition: No next song in queue (cueIndex={}, size={})",
                cue_index,
                cue.len()
            );
            st.clear_dj_transition_plan();
            return;
        }
        let next_song_id = cue[(cue_index + 1) as usize];
        let current_song = match st.current_song_id {
            Some(id) => self.find_song(id).await,
            None => None,
        };
        let next_song = self.find_song(next_song_id).await;
        let (Some(current_song), Some(next_song)) = (current_song, next_song) else {
            tracing::info!(
                "[DJ] planNextDjTransition: Song not found (current={:?}, next={})",
                st.current_song_id,
                next_song_id
            );
            st.clear_dj_transition_plan();
            return;
        };

        let current_analyzed =
            match audio_analysis::is_song_analyzed(&self.music, current_song.id).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(
                        "DJ plan: analysis lookup failed for song {}: {}",
                        current_song.id,
                        e
                    );
                    false
                }
            };
        let next_analyzed = match audio_analysis::is_song_analyzed(&self.music, next_song.id).await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(
                    "DJ plan: analysis lookup failed for song {}: {}",
                    next_song.id,
                    e
                );
                false
            }
        };
        tracing::info!(
            "[DJ] planNextDjTransition: '{}' → '{}'",
            current_song.title.as_deref().unwrap_or("null"),
            next_song.title.as_deref().unwrap_or("null")
        );
        tracing::info!(
            "[DJ]   Current analyzed: {}, Next analyzed: {}",
            current_analyzed,
            next_analyzed
        );

        if !next_analyzed {
            let tail = &cue[cue_index as usize..];
            if let Err(e) =
                audio_analysis::ensure_upcoming_songs_analyzed_pool(&self.music, tail, 3).await
            {
                tracing::error!(
                    "DJ lookahead analysis queueing failed for profile {}: {}",
                    profile_id,
                    e
                );
            }
        }

        if !current_analyzed || !next_analyzed {
            tracing::info!(
                "[DJ] planNextDjTransition: Songs not yet analyzed, keeping transition unplanned"
            );
            // Keep dj_next_song_id so the analysis callback can find it.
            if st.dj_next_song_id.is_none() {
                st.dj_next_song_id = Some(next_song_id);
            }
            st.dj_entry_time = None;
            st.dj_exit_time = None;
            st.dj_transition_planned = None;
            st.dj_transition_confidence = None;
            st.dj_transition_crossfade = None;
            st.dj_transition_rate = None;
            st.dj_transition_reason = None;
            return;
        }

        let transition_result = dj_transition::calculate_transition(
            &self.music,
            &current_song,
            &next_song,
            st.crossfade_duration,
            Some(st.dj_crossfade_override),
            Some(st.dj_strictness.as_str()),
        )
        .await;
        let transition = match transition_result {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(
                    "DJ transition calculation failed for profile {} (song {} -> {}): {}",
                    profile_id,
                    current_song.id,
                    next_song.id,
                    e
                );
                None
            }
        };

        if let Some(transition) = transition {
            let latest_useful_exit =
                current_song.duration_seconds as f64 - transition.crossfade_seconds as f64 - 0.25;
            if st.current_time >= latest_useful_exit || transition.exit_time <= st.current_time {
                tracing::info!(
                    "[DJ] Transition arrived too late; using normal end-of-song playback"
                );
                st.clear_dj_transition_plan();
                return;
            }
            st.dj_next_song_id = Some(next_song_id);
            st.dj_entry_time = Some(transition.entry_time);
            // Keep a future exit floor so a plan created mid-song always leaves
            // the frontend response window instead of firing on the next tick.
            let exit_floor = st.current_time + 1.0;
            st.dj_exit_time = Some(transition.exit_time.max(exit_floor));
            st.dj_transition_planned = Some(true);
            st.dj_transition_confidence = Some(transition.confidence);
            st.dj_transition_crossfade = Some(transition.crossfade_seconds);
            st.dj_transition_rate = Some(transition.rate);
            st.dj_transition_reason = Some(transition.reason.clone());
            tracing::info!(
                "[DJ] === TRANSITION PLANNED === Exit: '{}' at {:.2}s, Entry: '{}' at {:.2}s, crossfade: {}s, confidence: {:.2}, rate: {:.3}, reason: {}",
                current_song.title.as_deref().unwrap_or("null"),
                transition.exit_time,
                next_song.title.as_deref().unwrap_or("null"),
                transition.entry_time,
                transition.crossfade_seconds,
                transition.confidence,
                transition.rate,
                transition.reason
            );
            tracing::info!(
                "DJ Mode: Planned transition to '{}' at exit={:.1}s, entry={:.1}s, fade={}s (confidence={:.2})",
                next_song.title.as_deref().unwrap_or("null"),
                transition.exit_time,
                transition.entry_time,
                transition.crossfade_seconds,
                transition.confidence
            );
        } else {
            // Do not clear dj_next_song_id: it identifies the planned target.
            st.dj_next_song_id = Some(next_song_id);
            st.dj_entry_time = None;
            st.dj_exit_time = None;
            st.dj_transition_planned = Some(false);
            st.dj_transition_confidence = None;
            st.dj_transition_crossfade = None;
            st.dj_transition_rate = None;
            st.dj_transition_reason = Some("No beat-aligned transition available".to_string());
            tracing::info!("[DJ] planNextDjTransition: Could not calculate transition");
            tracing::debug!("DJ Mode: Could not calculate transition, using normal playback");
        }
    }

    /// `PlaybackController.replanDjTransitionsForAnalyzedSong`: re-plan every
    /// active DJ profile whose planned next song just finished analysis.
    async fn replan_dj_transitions_for_analyzed_song(
        &mut self,
        song_id: i64,
    ) -> Result<(), String> {
        let profile_ids: Vec<i64> = self.states.keys().copied().collect();
        for profile_id in profile_ids {
            let Some(mut st) = self.states.get(&profile_id).cloned() else {
                continue;
            };
            if st.dj_mode_active && st.dj_next_song_id == Some(song_id) {
                tracing::info!(
                    "[DJ] Song {} just analyzed, re-planning transition for profile {}",
                    song_id,
                    profile_id
                );
                self.plan_next_dj_transition(&mut st, profile_id).await;
                self.states.insert(profile_id, st);
            }
        }
        Ok(())
    }

    /// `PlaybackQueueController.resolveNextDjSong`.
    async fn resolve_next_dj_song(
        &self,
        st: &mut PlaybackState,
        cue: &[i64],
        start_index: usize,
        fallback: Option<i64>,
        manual_advance: bool,
    ) -> Option<i64> {
        let Some(fallback) = fallback else {
            tracing::warn!(
                "DJ resolve skipped: fallback song id is null (cueSize={}, index={})",
                cue.len(),
                start_index
            );
            return None;
        };
        if manual_advance || !has_dj_restriction(st) || cue.is_empty() {
            return Some(fallback);
        }
        if let Some(fallback_song) = self.find_song(fallback).await
            && song_genre_allowed(&fallback_song, st)
        {
            return Some(fallback);
        }
        let songs = match music_repo::find_songs_by_ids(&self.music, cue).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!("DJ resolve song lookup failed: {}", e);
                Vec::new()
            }
        };
        let songs_by_id: HashMap<i64, SongRow> = songs.into_iter().map(|s| (s.id, s)).collect();
        for i in 0..cue.len() {
            let idx = (start_index + i) % cue.len();
            if let Some(candidate) = songs_by_id.get(&cue[idx])
                && song_genre_allowed(candidate, st)
            {
                st.cue_index = idx as i32;
                return Some(candidate.id);
            }
        }
        None
    }

    async fn find_and_prepare_next_smart_song(
        &mut self,
        st: &mut PlaybackState,
        skipped_early: bool,
        profile_id: i64,
        at_song_start: bool,
    ) {
        // A manual selection asks for one smart re-target even in mixed mode.
        let retarget_manual = st.smart_shuffle_retarget_pending;
        if retarget_manual {
            st.smart_shuffle_retarget_pending = false;
        }
        // A natural advance (song ended on its own) breaks any consecutive-skip streak.
        if !skipped_early && !at_song_start {
            st.dj_genre_skip_count = 0;
        }
        // Respect a transition the DJ has already aligned.
        if !at_song_start
            && !skipped_early
            && st.dj_transition_planned == Some(true)
            && st.dj_next_song_id.is_some()
        {
            tracing::info!(
                "[DJ] Respecting already planned transition to song ID: {:?}",
                st.dj_next_song_id
            );
            return;
        }
        // The queue was already built with perceived-random spacing. Keep that
        // order for normal playback / DJ lookahead; only re-target when the user
        // manually selected a track or explicitly skipped early.
        if !retarget_manual && !skipped_early {
            tracing::debug!("[smart] keeping spaced queue order for next song");
            return;
        }
        // songsPerGenre = 0 is mixed mode: keep the interleaved order unless a
        // manual selection asks for a one-shot re-target.
        let mixed_mode = st.dj_songs_per_genre <= 0;
        if mixed_mode && !retarget_manual {
            if skipped_early {
                st.dj_genre_skip_count = 0;
            }
            return;
        }
        let Some(current_id) = st.current_song_id else {
            tracing::debug!("[smart] no current song to re-target; leaving the queue order alone");
            return;
        };
        let Some(current_song) = self.find_song(current_id).await else {
            return;
        };

        let mut cue = st.cue.clone();
        let dj_active = st.dj_mode_active;
        let mut song_pool: Vec<i64> = if cue.len() > 1 {
            cue.clone()
        } else {
            Vec::new()
        };
        let using_queue = !song_pool.is_empty();
        if !using_queue {
            if !dj_active {
                return;
            }
            song_pool = self.library_pool(st).await;
            if song_pool.is_empty() {
                return;
            }
        }

        let apply_selection_filters = true;
        let current_genre_blank = current_song
            .genre
            .as_deref()
            .map(|g| g.trim().is_empty())
            .unwrap_or(true);
        let force_different_genre = apply_selection_filters
            && st.dj_songs_per_genre > 0
            && !current_genre_blank
            && self
                .count_consecutive_same_genre(profile_id, &current_song, st.dj_songs_per_genre)
                .await
                >= st.dj_songs_per_genre;

        let skips_before = st.dj_skips_before_genre_change;
        let mut switch_genre_on_skip = false;
        if skipped_early && apply_selection_filters && skips_before > 0 && !current_genre_blank {
            st.dj_genre_skip_count += 1;
            switch_genre_on_skip = st.dj_genre_skip_count >= skips_before;
        }

        let target_genre: String;
        if switch_genre_on_skip || force_different_genre {
            st.dj_genre_skip_count = 0;
            let pool_songs = match music_repo::find_songs_by_ids(&self.music, &song_pool).await {
                Ok(songs) => songs,
                Err(e) => {
                    tracing::error!(
                        "Smart Shuffle genre-switch song lookup failed for profile {}: {}",
                        profile_id,
                        e
                    );
                    Vec::new()
                }
            };
            let mut songs_by_genre: HashMap<String, Vec<SongRow>> = HashMap::new();
            for song in pool_songs {
                songs_by_genre
                    .entry(genre_key(song.genre.as_deref()))
                    .or_default()
                    .push(song);
            }
            let current_genre = genre_key(current_song.genre.as_deref());
            let mut other_genres: Vec<String> = songs_by_genre
                .keys()
                .filter(|g| g.as_str() != current_genre.as_str())
                .cloned()
                .collect();
            if other_genres.is_empty() {
                target_genre = current_genre;
            } else {
                shuffle_slice(&mut other_genres);
                target_genre = other_genres[0].clone();
            }
        } else {
            target_genre = genre_key(current_song.genre.as_deref());
        }
        if target_genre.trim().is_empty() {
            return;
        }

        let bpm_tolerance = self.effective_bpm_tolerance(st, &target_genre).await;
        let recent =
            match playback_repo::recently_played_song_ids(&self.music, 12, profile_id).await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::error!(
                        "Smart Shuffle recent history lookup failed for profile {}: {}",
                        profile_id,
                        e
                    );
                    Vec::new()
                }
            };
        let mut exclusions = recent;
        exclusions.push(current_song.id);

        let mut candidates = self
            .query_smart_candidates(
                &current_song,
                &target_genre,
                bpm_tolerance,
                &exclusions,
                &song_pool,
            )
            .await;
        candidates = Self::apply_bpm_range(st, apply_selection_filters, candidates);

        if candidates.is_empty() && using_queue {
            let library = self.library_pool(st).await;
            if !library.is_empty() {
                tracing::debug!(
                    "[smart] no compatible song in the queue for genre '{}'; falling back to the library pool",
                    target_genre
                );
                song_pool = library;
                candidates = self
                    .query_smart_candidates(
                        &current_song,
                        &target_genre,
                        bpm_tolerance,
                        &exclusions,
                        &song_pool,
                    )
                    .await;
                candidates = Self::apply_bpm_range(st, apply_selection_filters, candidates);
            }
        }
        if candidates.is_empty() {
            return;
        }
        candidates = self
            .exclude_same_artist_at_cap(st, profile_id, candidates, current_song.artist.as_deref())
            .await;
        if candidates.is_empty() {
            return;
        }
        let Some(next_song) = Self::select_best_candidate(candidates, st, &current_song) else {
            return;
        };
        Self::update_consecutive_tracking(st, &current_song, &next_song);

        let next_song_id = next_song.id;
        let current_song_index_in_cue = st.cue_index;
        let next_song_current_index = cue
            .iter()
            .position(|x| *x == next_song_id)
            .map(|i| i as i32);
        match next_song_current_index {
            None => {
                let insertion_point = if current_song_index_in_cue + 1 < 0 {
                    0
                } else {
                    ((current_song_index_in_cue + 1) as usize).min(cue.len())
                };
                cue.insert(insertion_point, next_song_id);
            }
            Some(idx) if idx != current_song_index_in_cue + 1 => {
                let song_to_move = cue.remove(idx as usize);
                let refreshed_current = st
                    .current_song_id
                    .and_then(|cur| cue.iter().position(|x| *x == cur))
                    .map(|i| i as i32);
                let anchor = refreshed_current.unwrap_or(current_song_index_in_cue);
                let insertion_point = if anchor + 1 < 0 {
                    0
                } else {
                    ((anchor + 1) as usize).min(cue.len())
                };
                cue.insert(insertion_point, song_to_move);
            }
            _ => {}
        }
        if let Some(current) = st.current_song_id
            && let Some(refreshed) = cue.iter().position(|x| *x == current)
        {
            st.cue_index = refreshed as i32;
        }
        st.cue = cue;
        self.enforce_queue_window(st);
    }

    async fn query_smart_candidates(
        &self,
        current_song: &SongRow,
        target_genre: &str,
        bpm_tolerance: i64,
        exclusions: &[i64],
        pool: &[i64],
    ) -> Vec<SongRow> {
        let result = if current_song.bpm > 0 {
            music_repo::find_candidates_by_genre_and_bpm(
                &self.music,
                target_genre,
                current_song.bpm,
                bpm_tolerance,
                exclusions,
                pool,
                50,
            )
            .await
        } else {
            music_repo::find_candidates_by_genre(&self.music, target_genre, exclusions, pool, 50)
                .await
        };
        match result {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(
                    "Smart Shuffle candidate lookup failed for genre '{}': {}",
                    target_genre,
                    e
                );
                Vec::new()
            }
        }
    }

    fn apply_bpm_range(
        st: &PlaybackState,
        apply_selection_filters: bool,
        candidates: Vec<SongRow>,
    ) -> Vec<SongRow> {
        if !apply_selection_filters {
            return candidates;
        }
        let min_bpm = st.dj_bpm_min.max(0) as i64;
        let max_bpm = st.dj_bpm_max.max(0) as i64;
        if min_bpm <= 0 && max_bpm <= 0 {
            return candidates;
        }
        candidates
            .into_iter()
            .filter(|s| s.bpm >= min_bpm && (max_bpm <= 0 || s.bpm <= max_bpm))
            .collect()
    }

    async fn count_consecutive_same_genre(
        &self,
        profile_id: i64,
        current_song: &SongRow,
        limit: i32,
    ) -> i32 {
        if limit <= 1 {
            return 1;
        }
        let current_genre = genre_key(current_song.genre.as_deref());
        let recent = match playback_repo::recently_played_song_ids(
            &self.music,
            (limit - 1) as i64,
            profile_id,
        )
        .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(
                    "Consecutive-genre history lookup failed for profile {}: {}",
                    profile_id,
                    e
                );
                return 1;
            }
        };
        if recent.is_empty() {
            return 1;
        }
        let songs = match music_repo::find_songs_by_ids(&self.music, &recent).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!(
                    "Consecutive-genre song lookup failed for profile {}: {}",
                    profile_id,
                    e
                );
                return 1;
            }
        };
        let recent_by_id: HashMap<i64, SongRow> = songs.into_iter().map(|s| (s.id, s)).collect();
        consecutive_same_genre_streak(&current_genre, &recent, &recent_by_id)
    }

    async fn count_consecutive_same_artist_from_history(
        &self,
        profile_id: i64,
        artist: &str,
    ) -> i32 {
        if artist.trim().is_empty() {
            return 0;
        }
        let recent =
            match playback_repo::recently_played_song_ids(&self.music, 12, profile_id).await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::error!(
                        "Consecutive-artist history lookup failed for profile {}: {}",
                        profile_id,
                        e
                    );
                    return 0;
                }
            };
        if recent.is_empty() {
            return 0;
        }
        let songs = match music_repo::find_songs_by_ids(&self.music, &recent).await {
            Ok(songs) => songs,
            Err(e) => {
                tracing::error!(
                    "Consecutive-artist song lookup failed for profile {}: {}",
                    profile_id,
                    e
                );
                return 0;
            }
        };
        let recent_by_id: HashMap<i64, SongRow> = songs.into_iter().map(|s| (s.id, s)).collect();
        consecutive_same_artist_count(artist, &recent, &recent_by_id)
    }

    async fn exclude_same_artist_at_cap(
        &self,
        st: &PlaybackState,
        profile_id: i64,
        candidates: Vec<SongRow>,
        current_artist: Option<&str>,
    ) -> Vec<SongRow> {
        let cap = st.dj_max_consecutive_by_artist;
        let Some(current_artist) = current_artist.filter(|a| !a.trim().is_empty()) else {
            return candidates;
        };
        if cap <= 0 || candidates.is_empty() {
            return candidates;
        }
        if self
            .count_consecutive_same_artist_from_history(profile_id, current_artist)
            .await
            < cap
        {
            return candidates;
        }
        let filtered: Vec<SongRow> = candidates
            .iter()
            .filter(|candidate| match candidate.artist.as_deref() {
                None => true,
                Some(artist) if artist.trim().is_empty() => true,
                Some(artist) => !current_artist.eq_ignore_ascii_case(artist),
            })
            .cloned()
            .collect();
        if filtered.is_empty() {
            candidates
        } else {
            filtered
        }
    }

    fn select_best_candidate(
        candidates: Vec<SongRow>,
        state: &PlaybackState,
        current_song: &SongRow,
    ) -> Option<SongRow> {
        if candidates.is_empty() {
            return None;
        }
        if candidates.len() == 1 {
            return candidates.into_iter().next();
        }
        let mut shuffled_candidates = candidates.clone();
        shuffle_slice(&mut shuffled_candidates);
        let last_album = state.last_played_album.as_deref();
        let last_artist = state.last_played_artist.as_deref();
        let consecutive_albums = state.consecutive_album_plays;
        let mut scored: Vec<(SongRow, i32)> = shuffled_candidates
            .into_iter()
            .map(|candidate| {
                let score = smart_candidate_score(
                    &candidate,
                    last_album,
                    last_artist,
                    consecutive_albums,
                    current_song,
                );
                (candidate, score)
            })
            .collect();
        scored.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
        scored.truncate(5);
        if scored.is_empty() {
            return candidates.into_iter().next();
        }
        let total_weight: i32 = scored.iter().map(|(_, score)| (*score + 5).max(1)).sum();
        if total_weight <= 0 {
            return scored.into_iter().next().map(|(song, _)| song);
        }
        let random_weight = (next_random() % total_weight as u64) as i32;
        let mut current_weight = 0i32;
        let mut fallback: Option<SongRow> = None;
        for (song, score) in scored {
            if fallback.is_none() {
                fallback = Some(song.clone());
            }
            let weight = (score + 5).max(1);
            current_weight += weight;
            if random_weight < current_weight {
                return Some(song);
            }
        }
        fallback
    }

    fn update_consecutive_tracking(
        state: &mut PlaybackState,
        current_song: &SongRow,
        next_song: &SongRow,
    ) {
        let same_album = match (current_song.album.as_deref(), next_song.album.as_deref()) {
            (Some(current_album), Some(next_album)) => {
                current_album.eq_ignore_ascii_case(next_album)
            }
            _ => false,
        };
        if same_album {
            state.consecutive_album_plays += 1;
        } else {
            state.consecutive_album_plays = 1;
        }
        state.last_played_album = next_song.album.clone();

        let same_artist = match (current_song.artist.as_deref(), next_song.artist.as_deref()) {
            (Some(current_artist), Some(next_artist)) => {
                current_artist.eq_ignore_ascii_case(next_artist)
            }
            _ => false,
        };
        if same_artist {
            state.consecutive_artist_plays += 1;
        } else {
            state.consecutive_artist_plays = 1;
        }
        state.last_played_artist = next_song.artist.clone();
    }

    async fn effective_bpm_tolerance(&self, st: &PlaybackState, target_genre: &str) -> i64 {
        let settings = match settings_repo::get_or_create_settings(
            &self.settings,
            &self.config.default_music_path,
            &self.config.default_video_path,
        )
        .await
        {
            Ok(settings) => Some(settings),
            Err(e) => {
                tracing::error!(
                    "Smart Shuffle settings lookup failed for BPM tolerance: {}",
                    e
                );
                None
            }
        };
        let (base_tolerance, overrides, dj_mode_tolerance) = match &settings {
            Some(settings) => (
                settings.bpm_tolerance,
                settings.bpm_tolerance_overrides.as_deref(),
                settings.dj_mode_bpm_tolerance,
            ),
            None => (Some(10), None, Some(5)),
        };
        let genre_tolerance = bpm_tolerance_for_genre(base_tolerance, overrides, target_genre);
        apply_strictness_bpm_tolerance(genre_tolerance, &st.dj_strictness, dj_mode_tolerance)
    }

    /// `PlaybackQueueController.advance` (depth-guarded).
    async fn queue_advance(
        &mut self,
        st: &mut PlaybackState,
        forward: bool,
        skipped_early: bool,
        manual_advance: bool,
        profile_id: i64,
        depth: i32,
    ) -> Option<i64> {
        if depth > DJ_PLAN_DEPTH_GUARD {
            tracing::warn!(
                "Playback advance recursion exceeded depth {} (repeat={:?}); stopping instead of looping",
                depth,
                st.repeat_mode
            );
            st.playing = false;
            return None;
        }
        tracing::info!(
            "[advance] depth={} forward={} manual={} cueSize={} cueIndex={} repeat={:?} shuffle={:?}",
            depth,
            forward,
            manual_advance,
            st.cue.len(),
            st.cue_index,
            st.repeat_mode,
            st.shuffle_mode
        );
        if st.cue.is_empty() {
            let continuous_selection = forward && st.shuffle_mode != ShuffleMode::Off;
            if st.repeat_mode == RepeatMode::All
                || (manual_advance && forward)
                || continuous_selection
            {
                self.refill_cue_from_pool(st, profile_id, manual_advance)
                    .await;
            } else {
                tracing::info!(
                    "Queue empty on natural end: not refilling (repeat={:?}, manualAdvance={}, shuffle={:?})",
                    st.repeat_mode,
                    manual_advance,
                    st.shuffle_mode
                );
                st.playing = false;
                return None;
            }
        }
        if st.cue.is_empty() {
            st.playing = false;
            return None;
        }
        if st.cue_index < 0
            && let Some(current) = st.current_song_id
            && let Some(found) = st.cue.iter().position(|x| *x == current)
        {
            st.cue_index = found as i32;
        }
        if st.cue.len() == 1 {
            if st.shuffle_mode == ShuffleMode::SmartShuffle
                && has_dj_restriction(st)
                && st.repeat_mode == RepeatMode::All
            {
                let all_songs = self.load_all_songs().await;
                let unrestricted: Vec<i64> = all_songs.iter().map(|s| s.id).collect();
                if unrestricted.len() > 1 {
                    st.cue = unrestricted;
                    st.original_cue = Vec::new();
                    st.cue_index = -1;
                    match st.shuffle_mode {
                        ShuffleMode::Shuffle => self.init_shuffle(st).await,
                        ShuffleMode::SmartShuffle => self.init_smart_shuffle(st, profile_id).await,
                        ShuffleMode::Off => {
                            shuffle_slice(&mut st.cue);
                            if let Some(current_id) = st.current_song_id
                                && let Some(pos) = st.cue.iter().position(|x| *x == current_id)
                            {
                                st.cue.remove(pos);
                                st.cue.insert(0, current_id);
                            }
                            st.cue_index = 0;
                        }
                    }
                    self.enforce_queue_window(st);
                    if st.cue.len() > 1 {
                        return self
                            .advance_in_queue(
                                st,
                                forward,
                                skipped_early,
                                manual_advance,
                                profile_id,
                                depth,
                            )
                            .await;
                    }
                }
            }
            return self
                .handle_single_song_cue(
                    st,
                    forward,
                    skipped_early,
                    manual_advance,
                    profile_id,
                    depth,
                )
                .await;
        }
        let result = self
            .advance_in_queue(
                st,
                forward,
                skipped_early,
                manual_advance,
                profile_id,
                depth,
            )
            .await;
        self.enforce_queue_window(st);
        result
    }

    async fn handle_single_song_cue(
        &mut self,
        st: &mut PlaybackState,
        forward: bool,
        skipped_early: bool,
        manual_advance: bool,
        profile_id: i64,
        depth: i32,
    ) -> Option<i64> {
        let single = st.cue[0];
        if !forward {
            if st.repeat_mode == RepeatMode::All {
                st.cue_index = 0;
                st.current_song_id = Some(single);
                self.enforce_queue_window(st);
                let cue = st.cue.clone();
                return self
                    .resolve_next_dj_song(st, &cue, 0, Some(single), manual_advance)
                    .await;
            }
            return None;
        }
        if matches!(st.repeat_mode, RepeatMode::One | RepeatMode::All) {
            st.cue_index = 0;
            st.current_song_id = Some(single);
            self.enforce_queue_window(st);
            let cue = st.cue.clone();
            return self
                .resolve_next_dj_song(st, &cue, 0, Some(single), manual_advance)
                .await;
        }
        st.cue.remove(0);
        st.cue_index = -1;
        let continuous_selection = forward && st.shuffle_mode != ShuffleMode::Off;
        if manual_advance || continuous_selection {
            self.enforce_queue_window(st);
            return Box::pin(self.queue_advance(
                st,
                true,
                skipped_early,
                manual_advance,
                profile_id,
                depth + 1,
            ))
            .await;
        }
        st.playing = false;
        self.enforce_queue_window(st);
        None
    }

    async fn advance_in_queue(
        &mut self,
        st: &mut PlaybackState,
        forward: bool,
        skipped_early: bool,
        manual_advance: bool,
        profile_id: i64,
        depth: i32,
    ) -> Option<i64> {
        if forward {
            self.ensure_queue_window(st).await;
        }
        if st.cue.is_empty() {
            tracing::warn!(
                "[advance] STOP reason=cue-null-or-empty manual={}",
                manual_advance
            );
            self.enforce_queue_window(st);
            return None;
        }
        if !forward {
            let mut prev_index = st.cue_index - 1;
            if prev_index < 0 {
                if st.repeat_mode == RepeatMode::All {
                    prev_index = st.cue.len() as i32 - 1;
                } else {
                    self.enforce_queue_window(st);
                    return None;
                }
            }
            st.cue_index = prev_index;
            let result = st.cue.get(prev_index as usize).copied();
            self.enforce_queue_window(st);
            return result;
        }

        if st.cue_index < 0 {
            let first = st.cue[0];
            if Some(first) == st.current_song_id {
                st.cue.remove(0);
                if st.cue.is_empty() {
                    st.cue_index = -1;
                    let result = Box::pin(self.queue_advance(
                        st,
                        true,
                        skipped_early,
                        manual_advance,
                        profile_id,
                        depth + 1,
                    ))
                    .await;
                    self.enforce_queue_window(st);
                    return result;
                }
            }
            if st.cue.is_empty() {
                st.cue_index = -1;
                tracing::warn!(
                    "[advance] STOP reason=index-reset-empty-cue manual={} repeat={:?}",
                    manual_advance,
                    st.repeat_mode
                );
                self.enforce_queue_window(st);
                return None;
            }
            st.cue_index = 0;
            let cue = st.cue.clone();
            let first = cue[0];
            let result = self
                .resolve_next_dj_song(st, &cue, 0, Some(first), manual_advance)
                .await;
            self.enforce_queue_window(st);
            return result;
        }

        if st.shuffle_mode == ShuffleMode::SmartShuffle {
            self.find_and_prepare_next_smart_song(st, skipped_early, profile_id, false)
                .await;
            let mut cue_snapshot = st.cue.clone();
            self.enforce_max_consecutive_by_artist_in_cue(st, &mut cue_snapshot)
                .await;
            st.cue = cue_snapshot;
            let relocated = st
                .current_song_id
                .and_then(|cur| st.cue.iter().position(|x| *x == cur))
                .map(|i| i as i32);
            if let Some(relocated) = relocated {
                st.cue_index = relocated;
            }
        }

        if st.repeat_mode == RepeatMode::Off {
            if st.cue_index >= st.cue.len() as i32 - 1 {
                // End of a non-repeating queue. A manual next (or continuous
                // shuffle) starts a fresh pool; do not re-locate the consumed
                // current song in the refilled pool, or ending up on the pool
                // tail would re-enter this branch forever (stack overflow).
                let previous_current = st.current_song_id;
                st.cue.clear();
                st.cue_index = -1;
                if manual_advance || st.shuffle_mode != ShuffleMode::Off {
                    st.current_song_id = None;
                }
                let result = Box::pin(self.queue_advance(
                    st,
                    true,
                    skipped_early,
                    manual_advance,
                    profile_id,
                    depth + 1,
                ))
                .await;
                st.current_song_id = previous_current;
                self.enforce_queue_window(st);
                return result;
            }
            let cue_index = st.cue_index.max(0) as usize;
            st.cue.remove(cue_index);
            st.cue_index = cue_index as i32;
            let cue = st.cue.clone();
            let picked = cue.get(cue_index).copied();
            let result = self
                .resolve_next_dj_song(st, &cue, cue_index, picked, manual_advance)
                .await;
            tracing::info!(
                "[advance] index={} picked={:?} manual={} djMode={} cueSize={}",
                cue_index,
                result,
                manual_advance,
                st.dj_mode_active,
                st.cue.len()
            );
            self.enforce_queue_window(st);
            return result;
        }

        let next_index = ((st.cue_index + 1) as usize) % st.cue.len();
        st.cue_index = next_index as i32;
        let cue = st.cue.clone();
        let picked = cue.get(next_index).copied();
        let result = self
            .resolve_next_dj_song(st, &cue, next_index, picked, manual_advance)
            .await;
        self.enforce_queue_window(st);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genre_pool_matching() {
        let mut st = PlaybackState::default_for(1, "b");
        assert!(is_genre_allowed(&st, Some("Jazz")));
        st.dj_genre_pool = vec!["Rock".to_string()];
        assert!(is_genre_allowed(&st, Some("rock")));
        assert!(is_genre_allowed(&st, Some("Alternative Rock")));
        assert!(!is_genre_allowed(&st, Some("Jazz")));
        assert!(!is_genre_allowed(&st, None));
    }

    #[test]
    fn year_bounds_are_strict() {
        let mut st = PlaybackState::default_for(1, "b");
        assert!(is_year_allowed(&st, None));
        st.dj_year_min = 2000;
        st.dj_year_max = 2010;
        assert!(is_year_allowed(&st, Some("2005-04-01")));
        assert!(!is_year_allowed(&st, Some("1999")));
        assert!(!is_year_allowed(&st, None));
        assert!(!is_year_allowed(&st, Some("abcd")));
    }

    #[test]
    fn shuffle_preserves_current_head() {
        let songs: Vec<SongRow> = (1..=20)
            .map(|id| {
                song_row(
                    id,
                    Some(&format!("Artist {}", id % 5)),
                    Some(&format!("Album {}", id % 7)),
                    120,
                )
            })
            .collect();
        let tracks: Vec<ShuffleTrack> = songs.iter().map(shuffle_track_for_song).collect();
        let order = perceived_shuffle_order(
            &tracks,
            Some(7),
            fresh_shuffle_seed(),
            &ShuffleOptions::standard(),
        );
        assert_eq!(order[0], 7);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (1..=20).collect::<Vec<i64>>());
    }

    fn song_row(id: i64, artist: Option<&str>, album: Option<&str>, bpm: i64) -> SongRow {
        SongRow {
            id,
            title: Some(format!("Song {id}")),
            artist: artist.map(str::to_string),
            album: album.map(str::to_string),
            bpm,
            duration_seconds: 200,
            ..SongRow::default()
        }
    }

    #[test]
    fn smart_bpm_tolerance_overrides_match_java() {
        assert_eq!(bpm_tolerance_for_genre(Some(10), None, "rock"), 10);
        assert_eq!(bpm_tolerance_for_genre(None, None, "rock"), 10);
        assert_eq!(bpm_tolerance_for_genre(Some(12), None, ""), 12);
        assert_eq!(
            bpm_tolerance_for_genre(Some(10), Some(r#"{"rock": 7}"#), "rock"),
            7
        );
        assert_eq!(
            bpm_tolerance_for_genre(Some(10), Some(r#"{"rock": 7}"#), "ROCK"),
            7
        );
        // Partial match: genre contains override key.
        assert_eq!(
            bpm_tolerance_for_genre(Some(10), Some(r#"{"electronic": 5}"#), "electronic-dance"),
            5
        );
        // Partial match: override key contains genre.
        assert_eq!(
            bpm_tolerance_for_genre(Some(10), Some(r#"{"rockabilly": 4}"#), "rock"),
            4
        );
        // Invalid / non-object / non-integer overrides fall back to defaults.
        assert_eq!(
            bpm_tolerance_for_genre(Some(10), Some("{not json"), "rock"),
            10
        );
        assert_eq!(bpm_tolerance_for_genre(Some(10), Some("[]"), "rock"), 10);
        assert_eq!(
            bpm_tolerance_for_genre(Some(10), Some(r#"{"rock": 1.5}"#), "rock"),
            10
        );
        assert_eq!(bpm_tolerance_for_genre(Some(10), Some("{}"), "rock"), 10);
    }

    #[test]
    fn smart_strictness_bpm_tolerance_matches_java() {
        assert_eq!(apply_strictness_bpm_tolerance(10, "LOW", Some(5)), 15);
        assert_eq!(apply_strictness_bpm_tolerance(10, "low", Some(5)), 15);
        assert_eq!(apply_strictness_bpm_tolerance(10, "HIGH", Some(5)), 3);
        assert_eq!(apply_strictness_bpm_tolerance(10, "high", Some(9)), 3);
        assert_eq!(apply_strictness_bpm_tolerance(10, "MEDIUM", Some(5)), 5);
        assert_eq!(apply_strictness_bpm_tolerance(10, "MEDIUM", Some(9)), 9);
        assert_eq!(apply_strictness_bpm_tolerance(10, "MEDIUM", None), 5);
        assert_eq!(apply_strictness_bpm_tolerance(10, "", None), 5);
    }

    #[test]
    fn bpm_range_filter_matches_java() {
        let mut st = PlaybackState::default_for(1, "b");
        let candidates = vec![
            song_row(1, Some("A"), None, 90),
            song_row(2, Some("A"), None, 100),
            song_row(3, Some("A"), None, 110),
            song_row(4, Some("A"), None, 120),
            song_row(5, Some("A"), None, 130),
        ];
        assert_eq!(
            Actor::apply_bpm_range(&st, true, candidates.clone())
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        st.dj_bpm_min = 100;
        st.dj_bpm_max = 120;
        assert_eq!(
            Actor::apply_bpm_range(&st, true, candidates.clone())
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        st.dj_bpm_max = 0;
        assert_eq!(
            Actor::apply_bpm_range(&st, true, candidates.clone())
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
        st.dj_bpm_min = 0;
        st.dj_bpm_max = 110;
        assert_eq!(
            Actor::apply_bpm_range(&st, true, candidates.clone())
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(Actor::apply_bpm_range(&st, false, candidates).len(), 5);
    }

    #[test]
    fn year_bounds_handle_non_ascii_safely() {
        let mut st = PlaybackState::default_for(1, "b");
        st.dj_year_min = 2000;
        assert!(is_year_allowed(&st, Some("2005-01-01")));
        assert!(is_year_allowed(&st, Some("2005")));
        assert!(!is_year_allowed(&st, Some("205")));
        assert!(!is_year_allowed(&st, Some("20é5")));
        assert!(!is_year_allowed(&st, Some(" 2005")));
    }

    #[test]
    fn smart_candidate_scoring_penalizes_repeats_and_rewards_bpm() {
        let current = song_row(1, Some("Artist A"), Some("Album A"), 120);
        let same_artist_album = song_row(2, Some("artist a"), Some("album a"), 122);
        // Same artist (-4) + same album (-2) + close BPM (+2) = -4.
        assert_eq!(
            smart_candidate_score(
                &same_artist_album,
                Some("album a"),
                Some("artist a"),
                3,
                &current
            ),
            -4
        );
        // Long consecutive album run adds another -1.
        assert_eq!(
            smart_candidate_score(
                &same_artist_album,
                Some("album a"),
                Some("artist a"),
                4,
                &current
            ),
            -5
        );
        let same_artist_different_album = song_row(3, Some("artist a"), Some("Album B"), 128);
        // Same artist (-4) + close BPM (+1) = -3.
        assert_eq!(
            smart_candidate_score(
                &same_artist_different_album,
                Some("album a"),
                Some("artist a"),
                0,
                &current
            ),
            -3
        );
        let no_tags = song_row(4, None, None, 120);
        // No metadata conflicts + exact BPM (+2) = 2.
        assert_eq!(
            smart_candidate_score(&no_tags, Some("album"), Some("artist"), 0, &current),
            2
        );
        let different_artist_same_album = song_row(5, Some("Artist B"), Some("album a"), 140);
        // Same album (-2) + 20 BPM jump (0) = -2.
        assert_eq!(
            smart_candidate_score(
                &different_artist_same_album,
                Some("album a"),
                Some("artist a"),
                0,
                &current
            ),
            -2
        );
        let different_everything = song_row(6, Some("Artist C"), Some("Album C"), 80);
        // Big BPM jump (>30) is penalized by -1.
        assert_eq!(
            smart_candidate_score(
                &different_everything,
                Some("album a"),
                Some("artist a"),
                0,
                &current
            ),
            -1
        );
    }

    #[test]
    fn consecutive_tracking_uses_adjacent_songs() {
        let mut st = PlaybackState::default_for(1, "b");
        let current = song_row(1, Some("Artist A"), Some("Album A"), 120);
        let next = song_row(2, Some("artist a"), Some("album a"), 120);
        Actor::update_consecutive_tracking(&mut st, &current, &next);
        assert_eq!(st.consecutive_album_plays, 1);
        assert_eq!(st.consecutive_artist_plays, 1);
        assert_eq!(st.last_played_album.as_deref(), Some("album a"));
        assert_eq!(st.last_played_artist.as_deref(), Some("artist a"));

        let third = song_row(3, Some("artist a"), Some("album a"), 120);
        Actor::update_consecutive_tracking(&mut st, &next, &third);
        assert_eq!(st.consecutive_album_plays, 2);
        assert_eq!(st.consecutive_artist_plays, 2);

        let fourth = song_row(4, None, None, 120);
        Actor::update_consecutive_tracking(&mut st, &third, &fourth);
        assert_eq!(st.consecutive_album_plays, 1);
        assert_eq!(st.consecutive_artist_plays, 1);
        assert_eq!(st.last_played_album, None);
        assert_eq!(st.last_played_artist, None);
    }

    #[test]
    fn artist_cap_swaps_case_insensitively_and_accepts_blank() {
        let mut st = PlaybackState::default_for(1, "b");
        st.dj_max_consecutive_by_artist = 1;
        let songs: HashMap<i64, SongRow> = [
            (1, song_row(1, Some("A"), None, 120)),
            (2, song_row(2, Some("a"), None, 120)),
            (3, song_row(3, None, None, 120)),
            (4, song_row(4, Some("B"), None, 120)),
        ]
        .into_iter()
        .collect();
        let mut cue = vec![1, 2, 3, 4];
        enforce_artist_cap_in_cue(&st, &mut cue, &songs);
        assert_eq!(cue, vec![1, 3, 2, 4]);

        let mut no_alternative = vec![1, 2];
        enforce_artist_cap_in_cue(&st, &mut no_alternative, &songs);
        assert_eq!(no_alternative, vec![1, 2]);

        let mut blank_state = PlaybackState::default_for(1, "b");
        blank_state.dj_max_consecutive_by_artist = 1;
        let blank_songs: HashMap<i64, SongRow> = [
            (1, song_row(1, Some("  "), None, 120)),
            (2, song_row(2, Some("  "), None, 120)),
        ]
        .into_iter()
        .collect();
        let mut blank_cue = vec![1, 2];
        enforce_artist_cap_in_cue(&blank_state, &mut blank_cue, &blank_songs);
        assert_eq!(blank_cue, vec![1, 2]);
    }

    #[test]
    fn extend_cue_from_source_appends_and_wraps() {
        let mut st = PlaybackState::default_for(1, "b");
        st.original_cue = vec![1, 2, 3, 4];
        st.cue = vec![1, 2];
        st.current_song_id = Some(2);
        assert!(Actor::extend_cue_from_source(&mut st, false));
        assert_eq!(st.cue, vec![1, 2, 3, 4]);

        let mut end = PlaybackState::default_for(1, "b");
        end.original_cue = vec![1, 2, 3];
        end.cue = vec![3];
        end.current_song_id = Some(3);
        assert!(!Actor::extend_cue_from_source(&mut end, false));
        assert!(Actor::extend_cue_from_source(&mut end, true));
        assert_eq!(end.cue, vec![3, 1, 2]);

        let mut outside = PlaybackState::default_for(1, "b");
        outside.original_cue = vec![1, 2];
        outside.cue = vec![9];
        outside.current_song_id = Some(9);
        assert!(!Actor::extend_cue_from_source(&mut outside, true));
    }

    #[test]
    fn consecutive_genre_and_artist_history_scans() {
        let genre_song = |id: i64, genre: &str| SongRow {
            id,
            genre: Some(genre.to_string()),
            ..SongRow::default()
        };
        let recent_genres: HashMap<i64, SongRow> = [
            (1, genre_song(1, "Jazz")),
            (2, genre_song(2, "jazz")),
            (3, genre_song(3, "Rock")),
            (4, genre_song(4, "Jazz")),
        ]
        .into_iter()
        .collect();
        let current_genre = genre_key(Some("Jazz"));
        assert_eq!(
            consecutive_same_genre_streak(&current_genre, &[1, 2, 3, 4], &recent_genres),
            3
        );
        assert_eq!(
            consecutive_same_genre_streak(&current_genre, &[1, 99, 4], &recent_genres),
            2
        );
        assert_eq!(
            consecutive_same_genre_streak(&current_genre, &[3], &recent_genres),
            1
        );

        let artists: HashMap<i64, SongRow> = [
            (1, song_row(1, Some("artist a"), None, 120)),
            (2, song_row(2, Some("ARTIST A"), None, 120)),
            (3, song_row(3, Some("B"), None, 120)),
            (4, song_row(4, Some("artist a"), None, 120)),
            (5, song_row(5, None, None, 120)),
            (6, song_row(6, Some("  "), None, 120)),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            consecutive_same_artist_count("Artist A", &[1, 2, 3, 4], &artists),
            2
        );
        assert_eq!(
            consecutive_same_artist_count("Artist A", &[1, 99], &artists),
            1
        );
        assert_eq!(
            consecutive_same_artist_count("Artist A", &[5, 1], &artists),
            0
        );
        assert_eq!(
            consecutive_same_artist_count("Artist A", &[6, 1], &artists),
            0
        );
    }
}
