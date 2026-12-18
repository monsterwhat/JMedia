//! Perceived-random shuffle ordering.
//!
//! Pure random (Fisher-Yates) order is statistically fair but humans notice
//! clusters of the same artist or album as "broken shuffle". This module builds
//! a listener-friendly order:
//!
//! 1. Each artist receives evenly spaced target slots on a circle with a
//!    random phase, random jitter inside each slot, and randomly shuffled
//!    tracks within the artist.
//! 2. A local improvement pass reduces nearby same-artist, same-album and (for
//!    smart shuffle) same-genre pairs while optionally smoothing tempo jumps.
//!
//! Every call takes a fresh seed, so repeated shuffles of the same playlist
//! produce different valid orderings.

use std::collections::{BTreeMap, HashMap};

/// Minimal track metadata used by the perceived-random shuffle.
#[derive(Debug, Clone, Default)]
pub struct ShuffleTrack {
    pub id: i64,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub bpm: i64,
}

/// Weights and mode for the perceived-random shuffle.
#[derive(Debug, Clone, Copy)]
pub struct ShuffleOptions {
    pub smart: bool,
    pub artist_weight: i64,
    pub album_weight: i64,
    pub genre_weight: i64,
    pub tempo_weight: i64,
    pub bpm_tolerance: i64,
}

impl ShuffleOptions {
    /// Standard shuffle: strong artist spacing, album spacing, light genre
    /// spacing. No BPM preference.
    pub fn standard() -> Self {
        Self {
            smart: false,
            artist_weight: 12,
            album_weight: 5,
            genre_weight: 1,
            tempo_weight: 0,
            bpm_tolerance: 0,
        }
    }

    /// Smart shuffle: artist/album/genre spacing plus a soft tempo-continuity
    /// preference within the configured BPM tolerance.
    pub fn smart(bpm_tolerance: i64) -> Self {
        Self {
            smart: true,
            artist_weight: 12,
            album_weight: 6,
            genre_weight: 4,
            tempo_weight: 4,
            bpm_tolerance: bpm_tolerance.max(1),
        }
    }
}

const ARTIST_WINDOW: usize = 8;
const ALBUM_WINDOW: usize = 6;
const GENRE_WINDOW_STANDARD: usize = 2;
const GENRE_WINDOW_SMART: usize = 4;
const MAX_PAIR_WINDOW: usize = ARTIST_WINDOW;

#[derive(Debug, Clone, Copy)]
struct NormTrack {
    artist: Option<u32>,
    album: Option<u32>,
    genre: Option<u32>,
    bpm: i64,
}

struct ShuffleRng {
    state: u64,
}

impl ShuffleRng {
    fn new(seed: u64) -> Self {
        let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
        if state == 0 {
            state = 0x2545_F491_4F6C_DD1D;
        }
        Self { state }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform float in `[0, 1)`.
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() % (i as u64 + 1)) as usize;
            slice.swap(i, j);
        }
    }
}

fn normalize_key(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    let collapsed = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    (!collapsed.is_empty()).then_some(collapsed)
}

fn intern(map: &mut HashMap<String, u32>, key: Option<String>) -> Option<u32> {
    key.map(|value| {
        let next = map.len() as u32;
        *map.entry(value).or_insert(next)
    })
}

fn normalize_tracks(tracks: &[ShuffleTrack]) -> Vec<NormTrack> {
    let mut artists: HashMap<String, u32> = HashMap::new();
    let mut albums: HashMap<String, u32> = HashMap::new();
    let mut genres: HashMap<String, u32> = HashMap::new();
    let mut out = Vec::with_capacity(tracks.len());
    for track in tracks {
        let artist_key = normalize_key(track.artist.as_deref());
        let album_key = normalize_key(track.album.as_deref());
        let genre_key = normalize_key(track.genre.as_deref());
        out.push(NormTrack {
            artist: intern(&mut artists, artist_key),
            album: intern(&mut albums, album_key),
            genre: intern(&mut genres, genre_key),
            bpm: track.bpm,
        });
    }
    out
}

fn window_decay(window: usize, dist: usize) -> i64 {
    // Convex decay: close repeats are punished disproportionately more than
    // merely nearby ones, so an adjacent duplicate is never "cheaper" than a
    // slightly closer pair two slots away.
    let remaining = (window + 1 - dist) as i64;
    remaining * remaining
}

fn penalty_between(a: &NormTrack, b: &NormTrack, dist: usize, options: &ShuffleOptions) -> i64 {
    let mut penalty = 0i64;
    if options.artist_weight > 0
        && dist <= ARTIST_WINDOW
        && a.artist.is_some()
        && a.artist == b.artist
    {
        penalty += options.artist_weight * window_decay(ARTIST_WINDOW, dist);
    }
    if options.album_weight > 0 && dist <= ALBUM_WINDOW && a.album.is_some() && a.album == b.album {
        penalty += options.album_weight * window_decay(ALBUM_WINDOW, dist);
    }
    let genre_window = if options.smart {
        GENRE_WINDOW_SMART
    } else {
        GENRE_WINDOW_STANDARD
    };
    if options.genre_weight > 0 && dist <= genre_window && a.genre.is_some() && a.genre == b.genre {
        penalty += options.genre_weight * window_decay(genre_window, dist);
    }
    if options.smart && options.tempo_weight > 0 && dist == 1 && a.bpm > 0 && b.bpm > 0 {
        let diff = (a.bpm - b.bpm).abs();
        let tolerance = options.bpm_tolerance.max(1);
        if diff > tolerance {
            penalty += options.tempo_weight * (((diff - tolerance) / 8).min(11) + 1);
        }
    }
    penalty
}

/// Creates a randomized zone/dither order for artists: one evenly spaced slot
/// per song of each artist on a circle, with random phase + jitter and shuffled
/// tracks within each artist group. Missing-artist tracks get random positions.
fn zoned_artist_order(indices: &[usize], tracks: &[NormTrack], rng: &mut ShuffleRng) -> Vec<usize> {
    let mut groups: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut ungrouped: Vec<usize> = Vec::new();
    for &idx in indices {
        match tracks[idx].artist {
            Some(artist) => groups.entry(artist).or_default().push(idx),
            None => ungrouped.push(idx),
        }
    }

    let mut positioned: Vec<(f64, u64, usize)> = Vec::with_capacity(indices.len());
    for (_, mut group) in groups {
        rng.shuffle(&mut group);
        let count = group.len() as f64;
        let interval = 1.0 / count;
        let phase = rng.next_f64() * interval;
        for (slot, idx) in group.into_iter().enumerate() {
            let jitter = (rng.next_f64() - 0.5) * 0.4 * interval;
            let mut pos = phase + (slot as f64 + 0.5) * interval + jitter;
            pos -= pos.floor();
            positioned.push((pos, rng.next_u64(), idx));
        }
    }

    rng.shuffle(&mut ungrouped);
    for idx in ungrouped {
        positioned.push((rng.next_f64(), rng.next_u64(), idx));
    }

    positioned.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    positioned.into_iter().map(|(_, _, idx)| idx).collect()
}

fn local_penalty_excluding(
    order: &[usize],
    pos: usize,
    excluded: usize,
    tracks: &[NormTrack],
    options: &ShuffleOptions,
) -> i64 {
    let n = order.len();
    let lo = pos.saturating_sub(MAX_PAIR_WINDOW);
    let hi = (pos + MAX_PAIR_WINDOW + 1).min(n);
    let mut sum = 0i64;
    for neighbor in lo..hi {
        if neighbor == pos || neighbor == excluded {
            continue;
        }
        let (a, b) = if neighbor < pos {
            (neighbor, pos)
        } else {
            (pos, neighbor)
        };
        sum += penalty_between(&tracks[order[a]], &tracks[order[b]], b - a, options);
    }
    sum
}

fn swap_delta(
    order: &mut [usize],
    i: usize,
    j: usize,
    tracks: &[NormTrack],
    options: &ShuffleOptions,
) -> i64 {
    let before = local_penalty_excluding(order, i, j, tracks, options)
        + local_penalty_excluding(order, j, i, tracks, options);
    order.swap(i, j);
    let after = local_penalty_excluding(order, i, j, tracks, options)
        + local_penalty_excluding(order, j, i, tracks, options);
    order.swap(i, j);
    after - before
}

fn optimize_order(
    order: &mut [usize],
    tracks: &[NormTrack],
    options: &ShuffleOptions,
    fixed_prefix: usize,
    rng: &mut ShuffleRng,
) {
    let n = order.len();
    if n < 3 {
        return;
    }
    let passes = if options.smart { 4 } else { 3 };
    let lookahead = if n > 4000 {
        10
    } else if n > 1000 {
        12
    } else {
        16
    };
    let mut indices: Vec<usize> = (fixed_prefix..n).collect();
    for _ in 0..passes {
        rng.shuffle(&mut indices);
        let mut changed = 0usize;
        for &i in &indices {
            if i < fixed_prefix || i >= n {
                continue;
            }
            let lo = i.saturating_sub(lookahead).max(fixed_prefix);
            let hi = (i + lookahead + 1).min(n);
            let mut best_j: Option<usize> = None;
            let mut best_delta = 0i64;
            let mut plateau_j: Option<usize> = None;
            let mut plateau_seen = 0u64;
            for j in lo..hi {
                if j == i {
                    continue;
                }
                let delta = swap_delta(order, i, j, tracks, options);
                if delta < best_delta
                    || (delta == best_delta && delta < 0 && rng.next_u64().is_multiple_of(2))
                {
                    best_delta = delta;
                    best_j = Some(j);
                } else if delta == 0 && best_j.is_none() {
                    // Reservoir-sample a zero-delta plateau neighbor. Accepting
                    // an occasional neutral swap lets the search drift across
                    // plateaus instead of stopping at the first local minimum.
                    plateau_seen += 1;
                    if rng.next_u64().is_multiple_of(plateau_seen) {
                        plateau_j = Some(j);
                    }
                }
            }
            if best_j.is_none() && plateau_j.is_some() && rng.next_u64().is_multiple_of(2) {
                best_j = plateau_j;
            }
            if let Some(j) = best_j {
                order.swap(i, j);
                changed += 1;
            }
        }
        if changed == 0 {
            break;
        }
    }
}

/// Produces a perceived-random ordering of `tracks`.
///
/// If `pinned_id` matches a track, that track is kept at position 0 (used to
/// keep the currently playing song first when shuffle is toggled) and the
/// remaining tracks are optimized around it. Different `seed` values produce
/// different valid permutations.
pub fn perceived_shuffle_order(
    tracks: &[ShuffleTrack],
    pinned_id: Option<i64>,
    seed: u64,
    options: &ShuffleOptions,
) -> Vec<i64> {
    let n = tracks.len();
    if n == 0 {
        return Vec::new();
    }
    let normalized = normalize_tracks(tracks);
    let mut rng = ShuffleRng::new(seed);
    let pinned_idx = pinned_id.and_then(|id| tracks.iter().position(|track| track.id == id));

    let (mut order, fixed_prefix) = match pinned_idx {
        Some(pinned) => {
            let rest: Vec<usize> = (0..n).filter(|&idx| idx != pinned).collect();
            let rest_order = zoned_artist_order(&rest, &normalized, &mut rng);
            let mut full = Vec::with_capacity(n);
            full.push(pinned);
            full.extend(rest_order);
            (full, 1usize)
        }
        None => {
            let all: Vec<usize> = (0..n).collect();
            (zoned_artist_order(&all, &normalized, &mut rng), 0usize)
        }
    };
    optimize_order(&mut order, &normalized, options, fixed_prefix, &mut rng);
    order.into_iter().map(|idx| tracks[idx].id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(
        id: i64,
        artist: Option<&str>,
        album: Option<&str>,
        genre: Option<&str>,
        bpm: i64,
    ) -> ShuffleTrack {
        ShuffleTrack {
            id,
            artist: artist.map(str::to_string),
            album: album.map(str::to_string),
            genre: genre.map(str::to_string),
            bpm,
        }
    }

    fn ids(order: &[i64]) -> Vec<i64> {
        let mut sorted = order.to_vec();
        sorted.sort_unstable();
        sorted
    }

    #[test]
    fn preserves_all_tracks_and_pins_current_first() {
        let tracks: Vec<_> = (1..=30)
            .map(|id| {
                track(
                    id,
                    Some(&format!("Artist {}", id % 5)),
                    Some(&format!("Album {}", id % 7)),
                    Some(&format!("Genre {}", id % 3)),
                    100 + (id % 20),
                )
            })
            .collect();
        let order =
            perceived_shuffle_order(&tracks, Some(14), 0x1234_5678, &ShuffleOptions::standard());
        assert_eq!(order.len(), tracks.len());
        assert_eq!(order[0], 14);
        assert_eq!(ids(&order), (1..=30).collect::<Vec<i64>>());
    }

    #[test]
    fn different_seeds_produce_different_orders() {
        let tracks: Vec<_> = (1..=40)
            .map(|id| {
                track(
                    id,
                    Some(&format!("Artist {}", id % 6)),
                    Some(&format!("Album {}", id % 9)),
                    Some(&format!("Genre {}", id % 4)),
                    100 + (id % 10) * 4,
                )
            })
            .collect();
        let standard = ShuffleOptions::standard();
        let s1 = perceived_shuffle_order(&tracks, None, 1, &standard);
        let s2 = perceived_shuffle_order(&tracks, None, 2, &standard);
        let s3 = perceived_shuffle_order(&tracks, None, 3, &standard);
        assert_ne!(s1, s2);
        assert_ne!(s2, s3);
        assert_ne!(s1, s3);

        let smart = ShuffleOptions::smart(10);
        let a = perceived_shuffle_order(&tracks, None, 11, &smart);
        let b = perceived_shuffle_order(&tracks, None, 12, &smart);
        assert_ne!(a, b);
        assert_eq!(ids(&a), (1..=40).collect::<Vec<i64>>());
    }

    #[test]
    fn spaces_frequent_artists() {
        // Four artists, ten tracks each.
        let tracks: Vec<_> = (0..40)
            .map(|id| {
                track(
                    id + 1,
                    Some(&format!("Artist {}", id % 4)),
                    Some(&format!("Album {id}")),
                    Some("Rock"),
                    120,
                )
            })
            .collect();
        let opts = ShuffleOptions::standard();
        for seed in 1..=10 {
            let order = perceived_shuffle_order(&tracks, None, seed, &opts);
            assert_eq!(ids(&order), (1..=40).collect::<Vec<i64>>());
            for pair in order.windows(2) {
                let a = &tracks[(pair[0] - 1) as usize];
                let b = &tracks[(pair[1] - 1) as usize];
                assert_ne!(
                    a.artist, b.artist,
                    "seed {seed} produced adjacent same-artist tracks"
                );
            }
        }
    }

    #[test]
    fn spaces_dominant_artist_across_playlist() {
        // 10 tracks by A and 30 tracks by distinct artists.
        let mut tracks = Vec::new();
        for id in 0..10 {
            tracks.push(track(
                100 + id,
                Some("Artist A"),
                Some(&format!("A Album {id}")),
                Some("Rock"),
                120,
            ));
        }
        for id in 0..30 {
            tracks.push(track(
                id + 1,
                Some(&format!("Other {id}")),
                Some(&format!("Other Album {id}")),
                Some("Jazz"),
                110,
            ));
        }
        let opts = ShuffleOptions::standard();
        let order = perceived_shuffle_order(&tracks, None, 7, &opts);
        let a_positions: Vec<usize> = order
            .iter()
            .enumerate()
            .filter(|(_, id)| **id >= 100)
            .map(|(idx, _)| idx)
            .collect();
        assert_eq!(a_positions.len(), 10);
        for pair in a_positions.windows(2) {
            assert!(
                pair[1] - pair[0] >= 2,
                "dominant artist clustered at positions {pair:?}"
            );
        }
    }

    #[test]
    fn spaces_albums_and_genres() {
        // 20 tracks across 2 albums and 2 genres with unique artists.
        let tracks: Vec<_> = (0..20)
            .map(|id| {
                track(
                    id + 1,
                    Some(&format!("Artist {id}")),
                    Some(if id % 2 == 0 { "Album A" } else { "Album B" }),
                    Some(if id < 10 { "Genre A" } else { "Genre B" }),
                    120,
                )
            })
            .collect();
        let order = perceived_shuffle_order(&tracks, None, 99, &ShuffleOptions::smart(10));
        assert_eq!(ids(&order), (1..=20).collect::<Vec<i64>>());
        let adjacent_same_album = order
            .windows(2)
            .filter(|pair| {
                let a = &tracks[(pair[0] - 1) as usize];
                let b = &tracks[(pair[1] - 1) as usize];
                a.album == b.album
            })
            .count();
        let adjacent_same_genre = order
            .windows(2)
            .filter(|pair| {
                let a = &tracks[(pair[0] - 1) as usize];
                let b = &tracks[(pair[1] - 1) as usize];
                a.genre == b.genre
            })
            .count();
        assert!(
            adjacent_same_album <= 4,
            "too many adjacent same-album pairs: {adjacent_same_album}"
        );
        assert!(
            adjacent_same_genre <= 6,
            "too many adjacent same-genre pairs: {adjacent_same_genre}"
        );
    }

    #[test]
    fn smart_shuffle_smooths_bpm_transitions() {
        // Unique artists/albums and one genre so only tempo continuity can
        // distinguish smart chaining from plain shuffle order.
        let tracks: Vec<_> = (0..40)
            .map(|id| {
                track(
                    id + 1,
                    Some(&format!("Artist {id}")),
                    Some(&format!("Album {id}")),
                    Some("Electronic"),
                    if id % 2 == 0 { 90 } else { 150 },
                )
            })
            .collect();
        let average_jump = |order: &[i64]| -> f64 {
            let total: i64 = order
                .windows(2)
                .map(|pair| {
                    let a = tracks[(pair[0] - 1) as usize].bpm;
                    let b = tracks[(pair[1] - 1) as usize].bpm;
                    (a - b).abs()
                })
                .sum();
            total as f64 / (order.len().saturating_sub(1).max(1) as f64)
        };
        let standard = perceived_shuffle_order(&tracks, None, 42, &ShuffleOptions::standard());
        let smart = perceived_shuffle_order(&tracks, None, 42, &ShuffleOptions::smart(10));
        assert_eq!(ids(&standard), (1..=40).collect::<Vec<i64>>());
        assert_eq!(ids(&smart), (1..=40).collect::<Vec<i64>>());
        assert!(
            average_jump(&smart) + 8.0 < average_jump(&standard),
            "smart order should have smoother BPM transitions (smart={:.1}, standard={:.1})",
            average_jump(&smart),
            average_jump(&standard)
        );
    }

    #[test]
    fn handles_edge_cases() {
        assert!(perceived_shuffle_order(&[], None, 1, &ShuffleOptions::standard()).is_empty());

        let one = vec![track(42, Some("A"), Some("B"), Some("C"), 100)];
        assert_eq!(
            perceived_shuffle_order(&one, None, 1, &ShuffleOptions::standard()),
            vec![42]
        );
        assert_eq!(
            perceived_shuffle_order(&one, Some(42), 1, &ShuffleOptions::standard()),
            vec![42]
        );

        // Missing metadata and one repeated artist/album/genre must not panic.
        let repeated: Vec<_> = (1..=8)
            .map(|id| {
                track(
                    id,
                    Some("Same Artist"),
                    Some("Same Album"),
                    Some("Same Genre"),
                    120,
                )
            })
            .collect();
        let order = perceived_shuffle_order(&repeated, None, 5, &ShuffleOptions::smart(5));
        assert_eq!(ids(&order), (1..=8).collect::<Vec<i64>>());

        let missing = vec![track(1, None, None, None, 0), track(2, None, None, None, 0)];
        let order = perceived_shuffle_order(&missing, Some(2), 9, &ShuffleOptions::standard());
        assert_eq!(order.len(), 2);
        assert_eq!(order[0], 2);
        assert_eq!(ids(&order), vec![1, 2]);
    }
}
