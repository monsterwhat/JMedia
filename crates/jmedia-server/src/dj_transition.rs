//! Beat-aligned DJ transition planning — port of
//! `Services/DjTransitionService.java` and `Services/DjScoring.java`.
//!
//! `scoring` holds the pure rule functions (`DjScoring`). The rest of the module
//! loads `SongAnalysis` rows (gzip-encoded JSON blobs, same format as
//! `GzipJsonConverter`), scores candidate beat pairs in the outgoing track's
//! exit window against the incoming track's first 40 %, applies strictness and
//! returns a `DjTransition` plan with the same reason strings and fallback
//! policy as Java.

use jmedia_db::music_repo::SongRow;
use serde::Deserialize;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::audio_analysis::is_analysis_ready;
use crate::sync_exchange::gzip_convert_decode;

/// Minimum BPM difference ratio for considering songs mixable (informational).
const MAX_BPM_RATIO_DIFF: f64 = 0.15;
/// Minimum number of beats needed in the exit window for meaningful matching.
const MIN_EXIT_BEATS: usize = 2;
/// Upper bound for an unmatched fade.
const DEFAULT_MAX_CROSSFADE: i32 = 2;
/// Longer fades are only allowed when the incoming deck can be tempo-matched.
const MATCHED_MAX_CROSSFADE: i32 = 6;
const MAX_TEMPO_NUDGE: f64 = 0.06;

/// Pure scoring rules for DJ transitions (`DjScoring.java`).
pub mod scoring {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    pub const MAX_RAW_SCORE: f64 = 3.50;
    pub const EXIT_WINDOW_START: f64 = 0.70;
    pub const EXIT_WINDOW_END: f64 = 0.92;
    pub const MIN_TAIL_SECONDS: f64 = 0.3;

    /// Phrase bonus for a 0-based bar index (bars 0, 4, 8... and 0, 8, 16...).
    pub fn phrase_bonus(bar_number: i32) -> f64 {
        if bar_number < 0 {
            return 0.0;
        }
        let mut score = 0.0;
        if bar_number % 4 == 0 {
            score += 0.15;
        }
        if bar_number % 8 == 0 {
            score += 0.10;
        }
        score
    }

    /// Downbeat bonus for a 4/4 beat position (1-based).
    pub fn downbeat_bonus(beat_in_bar: i32) -> f64 {
        if beat_in_bar == 1 { 0.2 } else { 0.0 }
    }

    /// Where in the outgoing track the fade starts.
    pub fn exit_position_score(exit_position: f64) -> f64 {
        if (0.78..=0.92).contains(&exit_position) {
            0.45
        } else if exit_position >= 0.70 {
            0.20
        } else if exit_position >= 0.55 {
            -0.15
        } else {
            -0.60
        }
    }

    /// Where in the incoming track it starts playing.
    pub fn entry_position_score(entry_seconds: f64, entry_position: f64) -> f64 {
        if entry_seconds < 2.0 {
            -0.5
        } else if entry_seconds < 5.0 {
            -0.2
        } else if entry_position > 0.05 && entry_position < 0.40 {
            0.2
        } else if (0.40..0.55).contains(&entry_position) {
            0.05
        } else {
            0.0
        }
    }

    /// Level continuity: two similar-energy beats score higher.
    pub fn energy_bonus(exit_strength: f64, entry_strength: f64) -> f64 {
        let diff = (exit_strength - entry_strength).abs();
        (0.2 - diff * 0.2).max(0.0)
    }

    /// Turns a raw pair score into a 0-1 confidence, then applies the BPM penalty.
    /// A 30 % tempo gap halves confidence; the penalty caps at 80 %.
    pub fn normalize_confidence(raw_score: f64, bpm_ratio_diff: f64) -> f64 {
        let base = (raw_score / MAX_RAW_SCORE).clamp(0.0, 1.0);
        let penalty = 1.0 - (bpm_ratio_diff.clamp(0.0, 1.0) / 0.30).min(0.8);
        (base * penalty).clamp(0.0, 1.0)
    }

    /// Keeps the fade from running past the end of the file.
    pub fn clamp_exit(exit_seconds: f64, duration_seconds: f64, fade_seconds: i32) -> f64 {
        let latest = (duration_seconds - fade_seconds as f64 - MIN_TAIL_SECONDS).max(0.0);
        exit_seconds.min(latest)
    }

    /// True when a beat's position is inside the exit window.
    pub fn inside_exit_window(exit_position: f64) -> bool {
        (EXIT_WINDOW_START..=EXIT_WINDOW_END).contains(&exit_position)
    }

    fn camelot_major() -> &'static HashMap<&'static str, i32> {
        static MAP: OnceLock<HashMap<&'static str, i32>> = OnceLock::new();
        MAP.get_or_init(|| {
            HashMap::from([
                ("C", 8),
                ("C#", 3),
                ("DB", 3),
                ("D", 10),
                ("D#", 5),
                ("EB", 5),
                ("E", 12),
                ("F", 7),
                ("F#", 2),
                ("GB", 2),
                ("G", 9),
                ("G#", 4),
                ("AB", 4),
                ("A", 11),
                ("A#", 6),
                ("BB", 6),
                ("B", 1),
            ])
        })
    }

    fn camelot_minor() -> &'static HashMap<&'static str, i32> {
        static MAP: OnceLock<HashMap<&'static str, i32>> = OnceLock::new();
        MAP.get_or_init(|| {
            HashMap::from([
                ("A", 8),
                ("A#", 3),
                ("BB", 3),
                ("B", 10),
                ("C", 5),
                ("C#", 12),
                ("DB", 12),
                ("D", 7),
                ("D#", 2),
                ("EB", 2),
                ("E", 9),
                ("F", 4),
                ("F#", 11),
                ("GB", 11),
                ("G", 6),
                ("G#", 1),
                ("AB", 1),
            ])
        })
    }

    fn is_blank(value: Option<&str>) -> bool {
        match value {
            None => true,
            Some(s) => s.trim().is_empty(),
        }
    }

    fn is_minor(scale: Option<&str>) -> bool {
        scale
            .map(|s| s.trim().to_lowercase())
            .map(|s| s.starts_with("min"))
            .unwrap_or(false)
    }

    /// `DjScoring.camelotNumber`.
    pub fn camelot_number(key: Option<&str>, scale: Option<&str>) -> Option<i32> {
        if is_blank(key) || is_blank(scale) {
            return None;
        }
        let normalized = key
            .unwrap_or("")
            .trim()
            .to_uppercase()
            .replace('♯', "#")
            .replace('♭', "B")
            .replace(' ', "");
        let table = if is_minor(scale) {
            camelot_minor()
        } else {
            camelot_major()
        };
        table.get(normalized.as_str()).copied()
    }

    /// Harmonic-mixing bonus, 0 to 0.15.
    pub fn key_bonus(
        key_a: Option<&str>,
        scale_a: Option<&str>,
        key_b: Option<&str>,
        scale_b: Option<&str>,
    ) -> f64 {
        let Some(number_a) = camelot_number(key_a, scale_a) else {
            return 0.0;
        };
        let Some(number_b) = camelot_number(key_b, scale_b) else {
            return 0.0;
        };
        let same_letter = is_minor(scale_a) == is_minor(scale_b);
        let diff = (number_a - number_b).abs();
        let circular = diff.min(12 - diff);
        let distance = if same_letter {
            circular
        } else {
            (circular + 1).min(6)
        };
        0.15 * (1.0 - distance as f64 / 6.0).max(0.0)
    }
}

/// `SongAnalysis.BeatInfo` (keys are camelCase in `beat_metadata_json`).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BeatInfo {
    pub index: i32,
    pub time: f64,
    #[serde(default)]
    pub beat_in_bar: i32,
    #[serde(default)]
    pub bar_number: i32,
    #[serde(default)]
    pub strength: f64,
    #[serde(default)]
    pub relative_position: f64,
}

/// `SongAnalysis` data needed by transition planning.
#[derive(Debug, Clone, Default)]
pub struct SongAnalysisData {
    /// `SongAnalysis.isReady()` — COMPLETED with beat times, similar beats, BPM and beats > 0.
    pub ready: bool,
    pub average_bpm: Option<f64>,
    /// Decoded `beatMetadataJson` text.
    pub beat_metadata_json: Option<String>,
    /// Decoded `segmentFeaturesJson` text.
    pub segment_features_json: Option<String>,
}

/// Result of a DJ transition calculation (`DjTransitionService.DjTransition`).
#[derive(Debug, Clone, PartialEq)]
pub struct DjTransition {
    /// Where to exit the current song (seconds).
    pub exit_time: f64,
    /// Where to enter the next song (seconds).
    pub entry_time: f64,
    /// Recommended crossfade duration.
    pub crossfade_seconds: i32,
    /// 0.0-1.0 how good this match is.
    pub confidence: f64,
    /// Human-readable explanation.
    pub reason: String,
    /// Playback rate for the incoming deck (1.0 = none).
    pub rate: f64,
}

impl std::fmt::Display for DjTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DjTransition{{exit={:.2}s, entry={:.2}s, crossfade={}s, confidence={:.2}, rate={:.3}, reason='{}'}}",
            self.exit_time,
            self.entry_time,
            self.crossfade_seconds,
            self.confidence,
            self.rate,
            self.reason
        )
    }
}

impl DjTransition {
    pub fn new(
        exit_time: f64,
        entry_time: f64,
        crossfade_seconds: i32,
        confidence: f64,
        reason: impl Into<String>,
        rate: f64,
    ) -> Self {
        Self {
            exit_time,
            entry_time,
            crossfade_seconds,
            confidence,
            reason: reason.into(),
            rate,
        }
    }
}

/// Fade length policy for a planned transition (`resolveCrossfadeSeconds`).
///
/// `override_` is the explicit user override in seconds; `None` or a negative
/// value means unset. An explicit override is honoured but never escapes the
/// 1 s floor or the matched ceiling, and an unmatched pair is capped at 2 s.
pub fn resolve_crossfade_seconds(override_: Option<i32>, next_bpm: f64, rate: f64) -> i32 {
    let mut base = match override_ {
        Some(v) if v >= 0 => v,
        _ if next_bpm > 120.0 => 1,
        _ => 2,
    };
    base = base.clamp(1, MATCHED_MAX_CROSSFADE);
    if rate != 1.0 {
        base
    } else {
        base.min(DEFAULT_MAX_CROSSFADE)
    }
}

/// HIGH strictness rejects any plan below 0.4 confidence; other levels accept all.
pub fn passes_strictness(transition: Option<&DjTransition>, strictness: Option<&str>) -> bool {
    match transition {
        None => true,
        Some(t) => {
            !strictness
                .map(|s| s.eq_ignore_ascii_case("HIGH"))
                .unwrap_or(false)
                || t.confidence >= 0.4
        }
    }
}

/// Clamp the fallback entry into the next song (`clampFallbackEntryTime`).
pub fn clamp_fallback_entry_time(entry_time: f64, next_duration: f64) -> f64 {
    let maximum = if next_duration > 0.0 {
        45.0_f64.min(next_duration * scoring::EXIT_WINDOW_END)
    } else {
        45.0
    };
    entry_time.min(maximum).max(0.0)
}

#[derive(Debug, Clone)]
struct TransitionCandidate {
    exit_time: f64,
    entry_time: f64,
    score: f64,
}

fn parse_beat_metadata(json: Option<&str>) -> Vec<BeatInfo> {
    let Some(text) = json else {
        return Vec::new();
    };
    if text.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<BeatInfo>>(text) {
        Ok(beats) => beats,
        Err(e) => {
            tracing::warn!("DJ transition: could not parse beat metadata: {}", e);
            Vec::new()
        }
    }
}

fn parse_features(json: Option<&str>) -> Vec<Value> {
    let Some(text) = json else {
        return Vec::new();
    };
    if text.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<Value>>(text) {
        Ok(features) => features,
        Err(e) => {
            tracing::debug!(
                "DJ transition: ignoring unparseable segment features JSON: {}",
                e
            );
            Vec::new()
        }
    }
}

fn compute_mean_strength(features: &[Value], index: i32, beat_time: f64) -> f64 {
    if features.is_empty() {
        return 0.5;
    }
    let last = features.len() as i32 - 1;
    let center = index.clamp(0, last);
    let from = (center - 8).max(0);
    let to = (center + 8).min(last);
    let mut sum = 0.0;
    let mut count = 0usize;
    for i in from..=to {
        let feature = &features[i as usize];
        if feature.is_null() {
            continue;
        }
        let time = feature
            .get("time")
            .and_then(Value::as_f64)
            .unwrap_or(beat_time);
        if (time - beat_time).abs() > 2.0 {
            continue;
        }
        if let Some(strength) = feature.get("strength").and_then(Value::as_f64) {
            sum += strength;
            count += 1;
        }
    }
    if count > 0 { sum / count as f64 } else { 0.5 }
}

fn extract_spectral_vector(feature: &Value) -> Option<Vec<f64>> {
    let spectral = feature.get("spectral")?;
    let list = spectral.as_array()?;
    let mut vector = Vec::with_capacity(list.len());
    for value in list {
        vector.push(value.as_f64().unwrap_or(0.0));
    }
    Some(vector)
}

fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        norm_a += a[i] * a[i];
        norm_b += b[i] * b[i];
    }
    let denominator = norm_a.sqrt() * norm_b.sqrt();
    if denominator == 0.0 {
        return 0.0;
    }
    (dot / denominator + 1.0) / 2.0
}

fn spectral_similarity_optimized(
    exit_beat: &BeatInfo,
    entry_beat: &BeatInfo,
    current_features: &[Value],
    next_features: &[Value],
) -> f64 {
    let exit_idx = usize::try_from(exit_beat.index).ok();
    let entry_idx = usize::try_from(entry_beat.index).ok();
    let (Some(exit_idx), Some(entry_idx)) = (exit_idx, entry_idx) else {
        return 0.5;
    };
    if exit_idx >= current_features.len() || entry_idx >= next_features.len() {
        return 0.5;
    }
    let exit_spectral = extract_spectral_vector(&current_features[exit_idx]);
    let entry_spectral = extract_spectral_vector(&next_features[entry_idx]);
    match (exit_spectral, entry_spectral) {
        (Some(a), Some(b)) => cosine_similarity(&a, &b),
        _ => 0.5,
    }
}

fn beats_compatible(exit_beat: &BeatInfo, entry_beat: &BeatInfo) -> bool {
    if exit_beat.beat_in_bar == entry_beat.beat_in_bar {
        return true;
    }
    if exit_beat.beat_in_bar == 1 && entry_beat.beat_in_bar == 1 {
        return true;
    }
    if exit_beat.beat_in_bar == 3 && entry_beat.beat_in_bar == 3 {
        return true;
    }
    false
}

fn score_beat_alignment(exit_beat: &BeatInfo, entry_beat: &BeatInfo) -> f64 {
    let mut score = 0.0;
    score += scoring::downbeat_bonus(exit_beat.beat_in_bar);
    score += scoring::downbeat_bonus(entry_beat.beat_in_bar);
    score += scoring::phrase_bonus(exit_beat.bar_number - 1);
    score += scoring::phrase_bonus(entry_beat.bar_number - 1);
    if exit_beat.beat_in_bar == entry_beat.beat_in_bar {
        score += 0.1;
    }
    score
}

fn score_position(
    exit_beat: &BeatInfo,
    entry_beat: &BeatInfo,
    current_duration: f64,
    next_duration: f64,
) -> f64 {
    let mut score = 0.0;
    let entry_time = entry_beat.time;
    let entry_position = if next_duration != 0.0 {
        entry_time / next_duration
    } else if entry_time > 0.0 {
        f64::INFINITY
    } else if entry_time < 0.0 {
        f64::NEG_INFINITY
    } else {
        f64::NAN
    };
    score += scoring::entry_position_score(entry_time, entry_position);
    let exit_position = exit_beat.time / current_duration;
    score += scoring::exit_position_score(exit_position);
    score
}

fn java_round_0(value: f64) -> i64 {
    if value >= 0.0 {
        (value + 0.5).floor() as i64
    } else {
        (value - 0.5).ceil() as i64
    }
}

fn build_reason_string(
    exit_beats: &[BeatInfo],
    best: &TransitionCandidate,
    current_bpm: f64,
    next_bpm: f64,
) -> String {
    let mut reason = format!(
        "BPM: {} → {}",
        java_round_0(current_bpm),
        java_round_0(next_bpm)
    );
    for exit_beat in exit_beats {
        if (exit_beat.time - best.exit_time).abs() < 0.01 {
            if exit_beat.beat_in_bar == 1 {
                reason.push_str(", downbeat match");
            } else {
                reason.push_str(&format!(", beat {} match", exit_beat.beat_in_bar));
            }
            break;
        }
    }
    reason
}

#[allow(clippy::too_many_arguments)]
fn create_fallback_transition(
    current_beats: &[BeatInfo],
    next_beats: &[BeatInfo],
    crossfade_override: Option<i32>,
    next_bpm: f64,
    reason: &str,
    current_duration: f64,
    next_duration: f64,
) -> Option<DjTransition> {
    if current_beats.is_empty() || next_beats.is_empty() {
        tracing::warn!("Cannot create fallback: empty beat lists");
        return None;
    }
    let mut exit_beat: Option<&BeatInfo> = None;
    for beat in current_beats {
        let exit_position = beat.time / current_duration;
        if scoring::inside_exit_window(exit_position) {
            exit_beat = Some(beat);
        }
    }
    if exit_beat.is_none() {
        for beat in current_beats {
            if beat.time <= current_duration * scoring::EXIT_WINDOW_END {
                exit_beat = Some(beat);
            }
        }
    }
    let exit_beat = match exit_beat.or_else(|| current_beats.last()) {
        Some(beat) => beat,
        None => {
            tracing::warn!("Cannot create fallback: empty beat lists");
            return None;
        }
    };

    let fade_seconds = resolve_crossfade_seconds(crossfade_override, next_bpm, 1.0);
    let exit_time = scoring::clamp_exit(exit_beat.time, current_duration, fade_seconds);

    let mut first_beat = &next_beats[0];
    for beat in next_beats {
        if beat.beat_in_bar == 1 {
            first_beat = beat;
            break;
        }
    }
    if first_beat.time < 2.0 {
        for beat in next_beats {
            if beat.time >= 2.0 {
                first_beat = beat;
                break;
            }
        }
        if first_beat.time < 2.0 && !next_beats.is_empty() {
            first_beat = &next_beats[0];
        }
    }

    let entry_time = clamp_fallback_entry_time(first_beat.time, next_duration);
    tracing::info!(
        "Fallback transition: exit at {:.2}s → entry at {:.2}s ({})",
        exit_time,
        entry_time,
        reason
    );
    Some(DjTransition::new(
        exit_time,
        entry_time,
        fade_seconds,
        0.3,
        reason,
        1.0,
    ))
}

/// Pure transition planner (`DjTransitionService.planTransition`).
pub fn plan_transition(
    current_song: &SongRow,
    next_song: &SongRow,
    current_analysis: Option<&SongAnalysisData>,
    next_analysis: Option<&SongAnalysisData>,
    crossfade_override: Option<i32>,
) -> Option<DjTransition> {
    let current_analysis = match current_analysis {
        Some(a) if a.ready && a.average_bpm.is_some() => a,
        _ => {
            tracing::info!(
                "Current song {} not analyzed or has no BPM data, cannot calculate transition",
                current_song.title.as_deref().unwrap_or("null")
            );
            return None;
        }
    };
    let next_analysis = match next_analysis {
        Some(a) if a.ready && a.average_bpm.is_some() => a,
        _ => {
            tracing::info!(
                "Next song {} not analyzed or has no BPM data, cannot calculate transition",
                next_song.title.as_deref().unwrap_or("null")
            );
            return None;
        }
    };

    let current_beats = parse_beat_metadata(current_analysis.beat_metadata_json.as_deref());
    let next_beats = parse_beat_metadata(next_analysis.beat_metadata_json.as_deref());
    if current_beats.is_empty() || next_beats.is_empty() {
        tracing::warn!("Beat metadata empty for one or both songs");
        return None;
    }

    let current_duration = current_song.duration_seconds as f64;
    if current_duration <= 0.0 {
        tracing::warn!("Current song has no duration");
        return None;
    }
    let next_duration = next_song.duration_seconds as f64;
    let next_bpm = next_analysis.average_bpm.unwrap_or(0.0);

    let exit_beats: Vec<BeatInfo> = current_beats
        .iter()
        .filter(|beat| scoring::inside_exit_window(beat.time / current_duration))
        .cloned()
        .collect();
    if exit_beats.len() < MIN_EXIT_BEATS {
        tracing::info!(
            "Too few beats ({}) for song {}",
            exit_beats.len(),
            current_song.title.as_deref().unwrap_or("null")
        );
        return create_fallback_transition(
            &current_beats,
            &next_beats,
            crossfade_override,
            next_bpm,
            "Too few exit beats, using fallback",
            current_duration,
            next_duration,
        );
    }

    let current_bpm = current_analysis.average_bpm.unwrap_or(0.0);
    let bpm_ratio_diff = (current_bpm - next_bpm).abs() / current_bpm.max(1.0);
    if bpm_ratio_diff > MAX_BPM_RATIO_DIFF {
        tracing::info!(
            "BPM difference too large: {:.1} vs {:.1} (ratio diff: {:.2}%)",
            current_bpm,
            next_bpm,
            bpm_ratio_diff * 100.0
        );
    }

    let current_features = parse_features(current_analysis.segment_features_json.as_deref());
    let next_features = parse_features(next_analysis.segment_features_json.as_deref());
    let entry_window_end = next_duration * 0.40;
    let limited_next_beats: Vec<BeatInfo> = next_beats
        .iter()
        .filter(|beat| beat.time <= entry_window_end)
        .cloned()
        .collect();

    let mut best_candidate: Option<TransitionCandidate> = None;
    let mut best_score = -1.0_f64;
    for exit_beat in &exit_beats {
        let exit_strength =
            compute_mean_strength(&current_features, exit_beat.index, exit_beat.time);
        for entry_beat in &limited_next_beats {
            if !beats_compatible(exit_beat, entry_beat) {
                continue;
            }
            let mut score = 0.0;
            score += score_beat_alignment(exit_beat, entry_beat);
            score += spectral_similarity_optimized(
                exit_beat,
                entry_beat,
                &current_features,
                &next_features,
            );
            let entry_strength =
                compute_mean_strength(&next_features, entry_beat.index, entry_beat.time);
            score += scoring::energy_bonus(exit_strength, entry_strength);
            score += score_position(exit_beat, entry_beat, current_duration, next_duration);
            if score > best_score {
                best_score = score;
                best_candidate = Some(TransitionCandidate {
                    exit_time: exit_beat.time,
                    entry_time: entry_beat.time,
                    score,
                });
            }
        }
    }

    let Some(best) = best_candidate else {
        return create_fallback_transition(
            &current_beats,
            &next_beats,
            crossfade_override,
            next_bpm,
            "No compatible beat pair found",
            current_duration,
            next_duration,
        );
    };

    let bpm_ratio = if current_bpm > 0.0 {
        next_bpm / current_bpm
    } else {
        1.0
    };
    let mut rate = 1.0;
    if current_bpm > 0.0 && next_bpm > 0.0 && (bpm_ratio - 1.0).abs() <= MAX_TEMPO_NUDGE {
        rate = (1.0 / bpm_ratio).clamp(1.0 - MAX_TEMPO_NUDGE, 1.0 + MAX_TEMPO_NUDGE);
    }
    let adjusted_crossfade = resolve_crossfade_seconds(crossfade_override, next_bpm, rate);
    let clamped_exit_time =
        scoring::clamp_exit(best.exit_time, current_duration, adjusted_crossfade);

    let harmonic_bonus = scoring::key_bonus(
        current_song.musical_key.as_deref(),
        current_song.key_scale.as_deref(),
        next_song.musical_key.as_deref(),
        next_song.key_scale.as_deref(),
    );
    let confidence_raw = best.score + (1.0 - bpm_ratio_diff) * 0.5 + harmonic_bonus;
    let confidence = scoring::normalize_confidence(confidence_raw, bpm_ratio_diff);
    let reason = build_reason_string(&exit_beats, &best, current_bpm, next_bpm);

    tracing::info!(
        "Calculated transition: {} → {} (confidence: {:.2})",
        current_song.title.as_deref().unwrap_or("null"),
        next_song.title.as_deref().unwrap_or("null"),
        confidence
    );

    Some(DjTransition::new(
        clamped_exit_time,
        best.entry_time,
        adjusted_crossfade,
        confidence,
        reason,
        rate,
    ))
}

/// Load the `song_analysis` row for a song and decode the JSON blobs.
pub async fn load_analysis(
    pool: &SqlitePool,
    song_id: i64,
) -> Result<Option<SongAnalysisData>, sqlx::Error> {
    type Row = (
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<f64>,
        Option<i64>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT status, beat_times_json, similar_beats_json, average_bpm, beat_count, \
         beat_metadata_json, segment_features_json \
         FROM song_analysis WHERE song_id = ?1 LIMIT 1",
    )
    .bind(song_id)
    .fetch_optional(pool)
    .await?;
    let Some((
        status,
        beat_times,
        similar,
        average_bpm,
        beat_count,
        beat_metadata_blob,
        segment_features_blob,
    )) = row
    else {
        return Ok(None);
    };
    let ready = is_analysis_ready(
        &status,
        beat_times.as_ref(),
        similar.as_ref(),
        average_bpm,
        beat_count,
    );
    Ok(Some(SongAnalysisData {
        ready,
        average_bpm,
        beat_metadata_json: gzip_convert_decode(beat_metadata_blob.as_ref()),
        segment_features_json: gzip_convert_decode(segment_features_blob.as_ref()),
    }))
}

/// Calculate the optimal beat-aligned transition between two songs
/// (`DjTransitionService.calculateTransition`). Returns `None` when either
/// song is not analyzed or when HIGH strictness rejects the plan.
pub async fn calculate_transition(
    pool: &SqlitePool,
    current_song: &SongRow,
    next_song: &SongRow,
    crossfade_seconds: i32,
    crossfade_override: Option<i32>,
    strictness: Option<&str>,
) -> Result<Option<DjTransition>, sqlx::Error> {
    // Kept for signature parity with Java; the fade is chosen by the
    // override/bpm policy inside planTransition, like Java.
    let _ = crossfade_seconds;
    let current_analysis = load_analysis(pool, current_song.id).await?;
    let next_analysis = load_analysis(pool, next_song.id).await?;
    let transition = plan_transition(
        current_song,
        next_song,
        current_analysis.as_ref(),
        next_analysis.as_ref(),
        crossfade_override,
    );
    if !passes_strictness(transition.as_ref(), strictness) {
        let confidence = transition.as_ref().map(|t| t.confidence).unwrap_or(0.0);
        tracing::info!(
            "DJ strictness HIGH rejected low-confidence transition (confidence: {:.2})",
            confidence
        );
        return Ok(None);
    }
    Ok(transition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn song(id: i64, duration: i64, key: Option<&str>, scale: Option<&str>) -> SongRow {
        SongRow {
            id,
            title: Some(format!("Song {id}")),
            duration_seconds: duration,
            musical_key: key.map(str::to_string),
            key_scale: scale.map(str::to_string),
            ..SongRow::default()
        }
    }

    fn beat_json(beats: &[(i32, f64, i32, i32)]) -> String {
        let values: Vec<Value> = beats
            .iter()
            .map(|(index, time, beat_in_bar, bar_number)| {
                json!({
                    "index": index,
                    "time": time,
                    "beatInBar": beat_in_bar,
                    "barNumber": bar_number,
                    "strength": 0.8,
                    "relativePosition": 0.0,
                })
            })
            .collect();
        serde_json::to_string(&values).expect("beat json")
    }

    fn analysis(bpm: f64, beats: String, features: Option<String>) -> SongAnalysisData {
        SongAnalysisData {
            ready: true,
            average_bpm: Some(bpm),
            beat_metadata_json: Some(beats),
            segment_features_json: features,
        }
    }

    #[test]
    fn scoring_boundaries_match_java() {
        assert_eq!(scoring::phrase_bonus(-1), 0.0);
        assert_eq!(scoring::phrase_bonus(0), 0.25);
        assert_eq!(scoring::phrase_bonus(4), 0.15);
        assert_eq!(scoring::phrase_bonus(8), 0.25);
        assert_eq!(scoring::downbeat_bonus(1), 0.2);
        assert_eq!(scoring::downbeat_bonus(2), 0.0);
        assert_eq!(scoring::exit_position_score(0.92), 0.45);
        assert_eq!(scoring::exit_position_score(0.78), 0.45);
        assert_eq!(scoring::exit_position_score(0.70), 0.20);
        assert_eq!(scoring::exit_position_score(0.55), -0.15);
        assert_eq!(scoring::exit_position_score(0.54), -0.60);
        assert_eq!(scoring::entry_position_score(1.9, 0.02), -0.5);
        assert_eq!(scoring::entry_position_score(3.0, 0.02), -0.2);
        assert_eq!(scoring::entry_position_score(6.0, 0.10), 0.2);
        assert_eq!(scoring::entry_position_score(6.0, 0.45), 0.05);
        assert_eq!(scoring::entry_position_score(6.0, 0.60), 0.0);
        assert_eq!(scoring::energy_bonus(0.5, 0.5), 0.2);
        assert_eq!(scoring::energy_bonus(0.0, 1.0), 0.0);
        assert!(scoring::inside_exit_window(0.70));
        assert!(scoring::inside_exit_window(0.92));
        assert!(!scoring::inside_exit_window(0.93));
        assert_eq!(scoring::normalize_confidence(3.5, 0.0), 1.0);
        assert!((scoring::normalize_confidence(3.5, 0.30) - 0.2).abs() < 1e-9);
        assert_eq!(scoring::clamp_exit(9.5, 10.0, 2), 7.7);
        assert_eq!(scoring::clamp_exit(1.0, 0.5, 2), 0.0);
    }

    #[test]
    fn camelot_key_bonus_matches_java() {
        assert_eq!(scoring::camelot_number(Some("C"), Some("major")), Some(8));
        assert_eq!(scoring::camelot_number(Some("c"), Some("MAJOR")), Some(8));
        assert_eq!(scoring::camelot_number(Some("C♯"), Some("maj")), Some(3));
        assert_eq!(scoring::camelot_number(Some("Db"), Some("major")), Some(3));
        assert_eq!(scoring::camelot_number(Some("A"), Some("minor")), Some(8));
        assert_eq!(scoring::camelot_number(Some("B♭"), Some("min")), Some(3));
        assert_eq!(scoring::camelot_number(Some("H"), Some("major")), None);
        assert_eq!(scoring::camelot_number(None, Some("major")), None);
        assert_eq!(
            scoring::key_bonus(Some("C"), Some("major"), Some("C"), Some("major")),
            0.15
        );
        assert!(
            (scoring::key_bonus(Some("C"), Some("major"), Some("A"), Some("minor")) - 0.125).abs()
                < 1e-9
        );
        assert!(
            (scoring::key_bonus(Some("C"), Some("major"), Some("G"), Some("major")) - 0.125).abs()
                < 1e-9
        );
        assert_eq!(
            scoring::key_bonus(Some("C"), Some("major"), Some("X"), Some("major")),
            0.0
        );
    }

    #[test]
    fn crossfade_policy_and_strictness() {
        assert_eq!(resolve_crossfade_seconds(None, 130.0, 1.0), 1);
        assert_eq!(resolve_crossfade_seconds(None, 100.0, 1.0), 2);
        assert_eq!(resolve_crossfade_seconds(Some(-1), 100.0, 1.0), 2);
        assert_eq!(resolve_crossfade_seconds(Some(0), 100.0, 1.0), 1);
        assert_eq!(resolve_crossfade_seconds(Some(6), 100.0, 1.0), 2);
        assert_eq!(resolve_crossfade_seconds(Some(6), 100.0, 0.98), 6);
        assert_eq!(resolve_crossfade_seconds(Some(9), 100.0, 0.98), 6);
        assert_eq!(resolve_crossfade_seconds(Some(0), 100.0, 0.98), 1);

        let low = DjTransition::new(1.0, 1.0, 2, 0.39, "x", 1.0);
        let ok = DjTransition::new(1.0, 1.0, 2, 0.4, "x", 1.0);
        assert!(passes_strictness(None, Some("HIGH")));
        assert!(!passes_strictness(Some(&low), Some("HIGH")));
        assert!(!passes_strictness(Some(&low), Some("high")));
        assert!(passes_strictness(Some(&ok), Some("HIGH")));
        assert!(passes_strictness(Some(&low), Some("MEDIUM")));
        assert!(passes_strictness(Some(&low), None));
    }

    #[test]
    fn fallback_entry_clamp() {
        assert_eq!(clamp_fallback_entry_time(90.0, 0.0), 45.0);
        assert_eq!(clamp_fallback_entry_time(-3.0, 100.0), 0.0);
        assert!((clamp_fallback_entry_time(50.0, 30.0) - 27.6).abs() < 1e-9);
        assert_eq!(clamp_fallback_entry_time(10.0, 300.0), 10.0);
    }

    fn features_for(count: usize, entries: &[(usize, f64, f64, &[f64])]) -> String {
        let mut values: Vec<Value> = (0..count)
            .map(|i| json!({"time": -1000.0 - i as f64, "strength": 0.5, "spectral": [0.0, 0.0]}))
            .collect();
        for &(index, time, strength, spectral) in entries {
            values[index] = json!({"time": time, "strength": strength, "spectral": spectral});
        }
        serde_json::to_string(&values).expect("features")
    }

    #[test]
    fn plan_primary_transition() {
        let current = song(1, 200, Some("C"), Some("major"));
        let next = song(2, 200, Some("G"), Some("major"));
        // Two exit beats in window: 150s (0.75, beat 2, bar 38) and 180s (0.90, beat 1, bar 45).
        let current_beats = beat_json(&[(30, 150.0, 2, 38), (31, 180.0, 1, 45)]);
        // Entry beats: 10s downbeat (0.05), 30s (0.15) beat 1 bar 8.
        let next_beats = beat_json(&[(0, 10.0, 1, 0), (8, 30.0, 1, 8)]);
        let cur_features = features_for(
            32,
            &[
                (30, 150.0, 0.8, &[1.0, 0.0, 1.0]),
                (31, 180.0, 0.8, &[1.0, 0.0, 1.0]),
            ],
        );
        let next_features = features_for(
            9,
            &[
                (0, 10.0, 0.8, &[1.0, 0.0, 1.0]),
                (8, 30.0, 0.8, &[1.0, 0.0, 1.0]),
            ],
        );
        let cur_a = analysis(120.0, current_beats, Some(cur_features));
        let next_a = analysis(121.0, next_beats, Some(next_features));
        let t = plan_transition(&current, &next, Some(&cur_a), Some(&next_a), None).expect("plan");
        // 180s (0.90) wins: exit score 0.45 vs 0.20 for 0.75, both downbeat.
        assert_eq!(t.exit_time, 180.0);
        // 30s entry: position 0.15 => +0.2 entry score, bpm nudge 120/121 within 6%.
        assert_eq!(t.entry_time, 30.0);
        assert!(t.rate < 1.0 && t.rate >= 0.94);
        assert_eq!(t.crossfade_seconds, 1); // next bpm > 120 default base 1
        assert!(t.reason.starts_with("BPM: 120 → 121"));
        assert!(t.reason.ends_with(", downbeat match"));
        assert!(t.confidence > 0.5 && t.confidence <= 1.0);
    }

    #[test]
    fn plan_too_few_exit_beats_falls_back() {
        let current = song(1, 200, None, None);
        let next = song(2, 100, None, None);
        let current_beats = beat_json(&[(0, 10.0, 1, 0)]);
        let next_beats = beat_json(&[(0, 0.5, 1, 0), (1, 25.0, 1, 6)]);
        let cur_a = analysis(120.0, current_beats, None);
        let next_a = analysis(110.0, next_beats, None);
        let t = plan_transition(&current, &next, Some(&cur_a), Some(&next_a), Some(4))
            .expect("fallback");
        assert_eq!(t.reason, "Too few exit beats, using fallback");
        assert_eq!(t.confidence, 0.3);
        assert_eq!(t.rate, 1.0);
        assert_eq!(t.crossfade_seconds, 2); // fallback rate 1.0 caps override at 2
        // Last beat with position <= 0.92: 10s.
        assert_eq!(t.exit_time, 10.0);
        // First downbeat is 0.5s (<2s) -> first beat >=2s is 25s, clamped to
        // min(45, 100*0.92)=45 -> 25s.
        assert_eq!(t.entry_time, 25.0);
    }

    #[test]
    fn plan_no_compatible_pair_falls_back() {
        let current = song(1, 100, None, None);
        let next = song(2, 100, None, None);
        let current_beats = beat_json(&[(70, 75.0, 2, 18), (71, 90.0, 2, 22)]);
        let next_beats = beat_json(&[(0, 5.0, 4, 1), (1, 20.0, 3, 5)]);
        let cur_a = analysis(120.0, current_beats, None);
        let next_a = analysis(120.0, next_beats, None);
        let t =
            plan_transition(&current, &next, Some(&cur_a), Some(&next_a), None).expect("fallback");
        assert_eq!(t.reason, "No compatible beat pair found");
        // Exit beat last inside window: 90s (0.90), fade 2 => latest 97.7 no clamp.
        assert_eq!(t.exit_time, 90.0);
        // First downbeat: beatInBar 1? none -> nextBeats[0]=5s (>=2) so entry 5s.
        assert_eq!(t.entry_time, 5.0);
        assert_eq!(t.confidence, 0.3);
    }

    #[test]
    fn high_strictness_rejects_fallback() {
        let cur = song(1, 100, None, None);
        let next = song(2, 100, None, None);
        let cur_a = analysis(120.0, beat_json(&[(0, 1.0, 1, 0)]), None);
        let next_a = analysis(120.0, beat_json(&[(0, 1.0, 1, 0)]), None);
        let t = plan_transition(&cur, &next, Some(&cur_a), Some(&next_a), None).unwrap();
        assert_eq!(t.confidence, 0.3);
        assert!(!passes_strictness(Some(&t), Some("HIGH")));
        assert!(passes_strictness(Some(&t), Some("LOW")));
    }

    #[test]
    fn unready_analysis_returns_none() {
        let cur = song(1, 100, None, None);
        let next = song(2, 100, None, None);
        let cur_a = SongAnalysisData {
            ready: false,
            average_bpm: Some(120.0),
            beat_metadata_json: Some(beat_json(&[(0, 1.0, 1, 0)])),
            segment_features_json: None,
        };
        let next_a = analysis(120.0, beat_json(&[(0, 1.0, 1, 0)]), None);
        assert!(plan_transition(&cur, &next, Some(&cur_a), Some(&next_a), None).is_none());
        assert!(plan_transition(&cur, &next, None, Some(&next_a), None).is_none());
        let no_bpm = analysis(120.0, beat_json(&[(0, 1.0, 1, 0)]), None);
        let no_bpm = SongAnalysisData {
            average_bpm: None,
            ..no_bpm
        };
        assert!(plan_transition(&cur, &next, Some(&no_bpm), Some(&next_a), None).is_none());
    }

    #[test]
    fn plan_clamps_exit_to_file_tail() {
        let current = song(1, 10, None, None);
        let next = song(2, 100, None, None);
        // Exit beats at 7.5 and 9.2; fade 2 => latest exit = 10-2-0.3 = 7.7.
        let current_beats = beat_json(&[(7, 7.5, 1, 4), (8, 9.2, 1, 2)]);
        let next_beats = beat_json(&[(0, 10.0, 1, 2)]);
        let cur_a = analysis(100.0, current_beats, None);
        let next_a = analysis(100.0, next_beats, None);
        let t = plan_transition(&current, &next, Some(&cur_a), Some(&next_a), None).unwrap();
        assert_eq!(t.exit_time, 7.7);
        assert_eq!(t.crossfade_seconds, 2);
    }

    #[test]
    fn plan_matches_beat_in_bar_and_spectral_scoring() {
        let current = song(1, 100, None, None);
        let next = song(2, 100, None, None);
        // exit beat 3 at 80s, entry beats 2 (incompatible) and 3 (compatible).
        let current_beats = beat_json(&[(3, 75.0, 2, 18), (4, 80.0, 3, 19)]);
        let next_beats = beat_json(&[(0, 10.0, 2, 2), (4, 20.0, 3, 4)]);
        let cur_features = features_for(
            5,
            &[(3, 75.0, 0.5, &[1.0, 0.0]), (4, 80.0, 0.5, &[1.0, 0.0])],
        );
        let next_features = features_for(
            5,
            &[(0, 10.0, 0.5, &[-1.0, 0.0]), (4, 20.0, 0.5, &[1.0, 0.0])],
        );
        let cur_a = analysis(120.0, current_beats, Some(cur_features));
        let next_a = analysis(120.0, next_beats, Some(next_features));
        let t = plan_transition(&current, &next, Some(&cur_a), Some(&next_a), None).unwrap();
        assert_eq!(t.exit_time, 80.0);
        assert_eq!(t.entry_time, 20.0);
        assert!(t.reason.ends_with(", beat 3 match"));
    }
}
