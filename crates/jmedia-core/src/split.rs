//! Pure decision logic for splitting a file that holds two episodes
//! (port of `Services/EpisodeSplitPlanner.java`).
//!
//! A real episode break in a concatenated file shows three things at once:
//! a fade to black, an audio gap overlapping that black, and a position near
//! the middle of the file. Any one of them alone is not enough — a single
//! episode also fades to black, and a quiet scene also produces silence.
//! Requiring all three keeps this from cutting a normal episode in half.

use std::sync::LazyLock;

use regex::Regex;

/// Only look for the break in this fraction of the file.
pub const WINDOW_START_FRACTION: f64 = 0.30;
pub const WINDOW_END_FRACTION: f64 = 0.65;

/// Shortest black stretch worth considering (filters scene-transition noise).
pub const MIN_BLACK_SECONDS: f64 = 0.50;
/// Minimum audio-gap overlap with a black run.
pub const MIN_SILENCE_OVERLAP_SECONDS: f64 = 0.20;
/// Weight of the midpoint prior, in score units per second of distance.
pub const MIDPOINT_PENALTY: f64 = 0.02;
/// Do not snap to a keyframe further back than this.
pub const MAX_KEYFRAME_GAP_SECONDS: f64 = 8.0;
/// Nearest keyframe may sit on either side of the boundary, up to this far.
pub const NEAREST_KEYFRAME_GAP_SECONDS: f64 = 3.0;
/// A next-episode preview between the two episodes is this long, roughly.
pub const MIN_PREVIEW_SECONDS: f64 = 10.0;
pub const MAX_PREVIEW_SECONDS: f64 = 180.0;
/// Ignore anything this close to the first cut: it is part of the same fade.
pub const TRAILING_SEARCH_GAP_SECONDS: f64 = 15.0;

static RANGE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.*?[sS]\d{1,2}[\s._-]*[eE])(\d{1,3})(\s*[-\u{2013}]\s*[eE]?)(\d{1,3})(.*)$")
        .expect("valid episode range regex")
});

/// Half-open time range in seconds, offset from the start of the file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeRange {
    pub start: f64,
    pub end: f64,
}

impl TimeRange {
    pub fn new(start: f64, end: f64) -> Self {
        Self { start, end }
    }

    pub fn length(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    pub fn overlap(&self, other: &TimeRange) -> f64 {
        (self.end.min(other.end) - self.start.max(other.start)).max(0.0)
    }
}

/// A candidate break: the end of the black run, plus what supported it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub boundary_seconds: f64,
    pub black_seconds: f64,
    pub silence_seconds: f64,
    pub midpoint_distance_seconds: f64,
    pub score: f64,
}

/// The episode numbers the filename declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeRange {
    pub first: i32,
    pub last: i32,
}

impl EpisodeRange {
    pub fn new(first: i32, last: i32) -> Self {
        Self { first, last }
    }
}

/// Reads the `SxxEaa-bb` range out of a filename. Returns `None` when the name
/// declares a single episode, which means the file must not be split.
pub fn episode_range(filename: Option<&str>) -> Option<EpisodeRange> {
    let filename = filename?;
    if filename.trim().is_empty() {
        return None;
    }
    let caps = RANGE_PATTERN.captures(filename)?;
    let first = caps.get(2)?.as_str().parse::<i32>().ok()?;
    let last = caps.get(4)?.as_str().parse::<i32>().ok()?;
    if last <= first {
        return None;
    }
    Some(EpisodeRange { first, last })
}

/// Picks the best break. A black run qualifies only when it is long enough,
/// sits inside the search window, and overlaps an audio gap. Ties and near
/// ties are settled by distance from the midpoint.
pub fn choose_candidate(
    blacks: &[TimeRange],
    silences: &[TimeRange],
    duration: f64,
) -> Option<Candidate> {
    if duration <= 0.0 {
        return None;
    }
    let midpoint = duration / 2.0;
    let window_start = duration * WINDOW_START_FRACTION;
    let window_end = duration * WINDOW_END_FRACTION;
    let mut best: Option<Candidate> = None;
    for black in blacks {
        if black.length() < MIN_BLACK_SECONDS {
            continue;
        }
        if black.start < window_start || black.end > window_end {
            continue;
        }
        let mut silence = 0.0;
        for gap in silences {
            silence += black.overlap(gap);
        }
        if silence < MIN_SILENCE_OVERLAP_SECONDS {
            continue;
        }
        let distance = (black.end - midpoint).abs();
        let score = black.length() + silence - MIDPOINT_PENALTY * distance;
        let candidate = Candidate {
            boundary_seconds: black.end,
            black_seconds: black.length(),
            silence_seconds: silence,
            midpoint_distance_seconds: distance,
            score,
        };
        if best.map(|b| candidate.score > b.score).unwrap_or(true) {
            best = Some(candidate);
        }
    }
    best
}

/// Finds a second break shortly after the first, which marks the end of a
/// next-episode preview. Returns `None` when there is only one break.
pub fn choose_trailing_candidate(
    blacks: &[TimeRange],
    silences: &[TimeRange],
    duration: f64,
    after_seconds: f64,
) -> Option<Candidate> {
    if duration <= 0.0 || after_seconds <= 0.0 {
        return None;
    }
    let window_start = after_seconds + TRAILING_SEARCH_GAP_SECONDS;
    let window_end = duration * 0.80;
    let mut best: Option<Candidate> = None;
    for black in blacks {
        if black.length() < MIN_BLACK_SECONDS {
            continue;
        }
        if black.start < window_start || black.end > window_end {
            continue;
        }
        let gap = black.end - after_seconds;
        if !(MIN_PREVIEW_SECONDS..=MAX_PREVIEW_SECONDS).contains(&gap) {
            continue;
        }
        let mut silence = 0.0;
        for silence_range in silences {
            silence += black.overlap(silence_range);
        }
        if silence < MIN_SILENCE_OVERLAP_SECONDS {
            continue;
        }
        let candidate = Candidate {
            boundary_seconds: black.end,
            black_seconds: black.length(),
            silence_seconds: silence,
            midpoint_distance_seconds: gap,
            score: -gap,
        };
        if best.map(|b| candidate.score > b.score).unwrap_or(true) {
            best = Some(candidate);
        }
    }
    best
}

/// Snaps to whichever keyframe is closest, before or after the boundary.
/// Used for the trailing cut of a preview.
pub fn snap_to_nearest_keyframe(boundary: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() {
        return boundary;
    }
    let mut best = -1.0;
    let mut best_distance = f64::MAX;
    for keyframe in keyframes {
        let distance = (keyframe - boundary).abs();
        if distance < best_distance {
            best_distance = distance;
            best = *keyframe;
        }
    }
    if best < 0.0 || best_distance > NEAREST_KEYFRAME_GAP_SECONDS {
        return snap_to_keyframe(boundary, keyframes);
    }
    best
}

/// A stream-copy cut must start on a keyframe. The last keyframe at or before
/// the boundary keeps the cut inside the black run.
pub fn snap_to_keyframe(boundary: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() {
        return boundary;
    }
    let mut best = -1.0;
    for keyframe in keyframes {
        if *keyframe <= boundary + 0.05 && *keyframe > best {
            best = *keyframe;
        }
    }
    if best < 0.0 || boundary - best > MAX_KEYFRAME_GAP_SECONDS {
        return boundary;
    }
    best
}

/// Builds the two output filenames by replacing the range with each episode
/// number, preserving the original zero padding and everything after it.
pub fn part_names(filename: &str, range: &EpisodeRange) -> Option<[String; 2]> {
    let caps = RANGE_PATTERN.captures(filename)?;
    let first_raw = caps.get(2)?.as_str();
    let width = first_raw.len().max(2);
    let first = format!("{:0width$}", range.first, width = width);
    let last = format!("{:0width$}", range.last, width = width);
    Some([
        format!(
            "{}{}{}",
            caps.get(1)?.as_str(),
            first,
            caps.get(5)?.as_str()
        ),
        format!("{}{}{}", caps.get(1)?.as_str(), last, caps.get(5)?.as_str()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: f64, end: f64) -> TimeRange {
        TimeRange::new(start, end)
    }

    #[test]
    fn reads_the_declared_episode_range() {
        let r = episode_range(Some("Steven Universe - S01E01-02 - [x265.AAC].mp4")).unwrap();
        assert_eq!((r.first, r.last), (1, 2));
    }

    #[test]
    fn reads_the_range_with_an_explicit_second_episode_marker() {
        let r = episode_range(Some("Show - S02E14-E15 - Title.mkv")).unwrap();
        assert_eq!((r.first, r.last), (14, 15));
    }

    #[test]
    fn reads_the_range_with_en_dash() {
        let r = episode_range(Some("Show - S02E14–15 - Title.mkv")).unwrap();
        assert_eq!((r.first, r.last), (14, 15));
        let r = episode_range(Some("Show - s1e03-e4.mkv")).unwrap();
        assert_eq!((r.first, r.last), (3, 4));
    }

    #[test]
    fn refuses_a_single_episode_file() {
        assert!(episode_range(Some("Steven Universe - S04E08 - [x265.AAC].mp4")).is_none());
        assert!(episode_range(Some("Some Movie (2019).mkv")).is_none());
        assert!(episode_range(None).is_none());
        assert!(episode_range(Some("  ")).is_none());
        assert!(episode_range(Some("Show S01E05-05.mkv")).is_none());
        assert!(episode_range(Some("Show S01E05-04.mkv")).is_none());
    }

    #[test]
    fn builds_part_names_preserving_padding_and_suffix() {
        let range = episode_range(Some("Steven Universe - S01E01-02 - [x265.AAC].mp4")).unwrap();
        let names = part_names("Steven Universe - S01E01-02 - [x265.AAC].mp4", &range).unwrap();
        assert_eq!(
            names,
            [
                "Steven Universe - S01E01 - [x265.AAC].mp4".to_string(),
                "Steven Universe - S01E02 - [x265.AAC].mp4".to_string()
            ]
        );
        let range = episode_range(Some("Show - S1E3-4.mkv")).unwrap();
        let names = part_names("Show - S1E3-4.mkv", &range).unwrap();
        assert_eq!(
            names,
            [
                "Show - S1E03.mkv".to_string(),
                "Show - S1E04.mkv".to_string()
            ]
        );
    }

    #[test]
    fn picks_the_break_that_has_both_black_and_silence() {
        let candidate =
            choose_candidate(&[range(671.59, 672.38)], &[range(671.90, 672.43)], 1352.98).unwrap();
        assert!((candidate.boundary_seconds - 672.38).abs() < 0.01);
    }

    #[test]
    fn rejects_black_without_an_audio_gap() {
        assert!(choose_candidate(&[range(671.59, 672.38)], &[], 1352.98).is_none());
    }

    #[test]
    fn rejects_a_short_black_run() {
        assert!(
            choose_candidate(&[range(684.39, 684.60)], &[range(684.40, 684.70)], 1352.98).is_none()
        );
    }

    #[test]
    fn rejects_a_break_outside_the_middle_window() {
        assert!(
            choose_candidate(&[range(673.01, 676.68)], &[range(673.51, 678.90)], 696.17).is_none()
        );
    }

    #[test]
    fn prefers_the_longest_supported_run_over_an_earlier_short_one() {
        let candidate = choose_candidate(
            &[range(673.88, 674.72), range(677.72, 683.22)],
            &[
                range(674.04, 674.80),
                range(677.75, 679.09),
                range(679.95, 680.46),
            ],
            1360.79,
        )
        .unwrap();
        assert!((candidate.boundary_seconds - 683.22).abs() < 0.01);
    }

    #[test]
    fn the_midpoint_breaks_a_tie() {
        let candidate = choose_candidate(
            &[range(674.67, 677.68), range(711.92, 714.92)],
            &[range(674.21, 677.75), range(711.90, 714.90)],
            1386.86,
        )
        .unwrap();
        assert!((candidate.boundary_seconds - 677.68).abs() < 0.01);
    }

    #[test]
    fn snaps_to_the_last_keyframe_at_or_before_the_boundary() {
        let cut = snap_to_keyframe(672.38, &[661.08, 671.50, 675.20]);
        assert!((cut - 671.50).abs() < 0.001);
    }

    #[test]
    fn ignores_a_keyframe_that_is_too_far_back() {
        let cut = snap_to_keyframe(672.38, &[660.00]);
        assert!((cut - 672.38).abs() < 0.001);
    }

    #[test]
    fn keeps_the_boundary_when_there_are_no_keyframes() {
        assert!((snap_to_keyframe(672.38, &[]) - 672.38).abs() < 0.001);
    }

    #[test]
    fn snaps_the_trailing_cut_forward_when_that_is_closer() {
        let cut = snap_to_nearest_keyframe(714.92, &[710.208, 715.042]);
        assert!((cut - 715.042).abs() < 0.001);
    }

    #[test]
    fn falls_back_to_the_previous_keyframe_when_none_is_close() {
        let cut = snap_to_nearest_keyframe(714.92, &[700.00, 730.00]);
        assert!((cut - 714.92).abs() < 0.001);
    }

    #[test]
    fn finds_the_preview_between_two_episodes() {
        let trailing = choose_trailing_candidate(
            &[range(674.67, 677.68), range(711.92, 714.92)],
            &[range(674.21, 677.75), range(711.90, 715.00)],
            1386.86,
            677.68,
        )
        .unwrap();
        assert!((trailing.boundary_seconds - 714.92).abs() < 0.01);
    }

    #[test]
    fn a_normal_pair_has_no_preview() {
        assert!(
            choose_trailing_candidate(
                &[range(671.59, 672.38), range(684.39, 684.60)],
                &[range(671.90, 672.43), range(684.40, 684.70)],
                1352.98,
                671.50,
            )
            .is_none()
        );
    }

    #[test]
    fn rejects_a_trailing_run_that_is_too_close_or_too_far() {
        assert!(
            choose_trailing_candidate(
                &[range(677.68, 683.00)],
                &[range(677.75, 683.10)],
                1386.86,
                677.68,
            )
            .is_none()
        );
        assert!(
            choose_trailing_candidate(
                &[range(900.00, 903.00)],
                &[range(900.10, 903.10)],
                1386.86,
                677.68,
            )
            .is_none()
        );
    }

    #[test]
    fn prefers_the_nearest_trailing_run() {
        let trailing = choose_trailing_candidate(
            &[range(695.00, 698.00), range(711.92, 714.92)],
            &[range(695.10, 698.10), range(711.90, 715.00)],
            1386.86,
            677.68,
        )
        .unwrap();
        assert!((trailing.boundary_seconds - 698.00).abs() < 0.01);
    }

    #[test]
    fn reproduces_the_measured_cut_for_a_standard_pair() {
        let candidate = choose_candidate(
            &[range(671.59, 672.38), range(684.39, 684.60)],
            &[range(671.21, 671.64), range(671.90, 672.43)],
            1352.98,
        )
        .unwrap();
        assert!((candidate.boundary_seconds - 672.38).abs() < 0.01);
        let cut = snap_to_keyframe(candidate.boundary_seconds, &[661.08, 671.50]);
        assert!((cut - 671.50).abs() < 0.001);
    }

    #[test]
    fn reproduces_the_measured_cut_for_the_late_pair() {
        let candidate = choose_candidate(
            &[range(674.67, 677.68), range(711.92, 714.92)],
            &[range(674.21, 677.75)],
            1386.86,
        )
        .unwrap();
        let cut = snap_to_keyframe(candidate.boundary_seconds, &[674.67, 677.68]);
        assert!((cut - 677.68).abs() < 0.001);
    }
}
