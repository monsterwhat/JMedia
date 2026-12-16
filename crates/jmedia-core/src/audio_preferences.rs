//! Audio track auto-selection (`Services/AudioPreferenceEngine.java`).
//!
//! Pure logic shared by the HTTP API, HLS session creation and the video
//! scanner's audio-track persistence.

/// Minimal view of an audio track needed by the preference engine.
#[derive(Debug, Clone, Copy)]
pub struct AudioPreferenceTrack<'a> {
    pub id: i64,
    pub language_code: Option<&'a str>,
    pub channels: Option<i64>,
    pub is_default: bool,
    pub title: Option<&'a str>,
    pub display_name: Option<&'a str>,
}

/// Java `AudioPreferenceEngine.TWO_LETTER_MAP` (3-letter and 2-letter keys).
const TWO_LETTER_MAP: &[(&str, &str)] = &[
    ("eng", "en"),
    ("fre", "fr"),
    ("spa", "es"),
    ("deu", "de"),
    ("ita", "it"),
    ("por", "pt"),
    ("rus", "ru"),
    ("jpn", "ja"),
    ("kor", "ko"),
    ("chi", "zh"),
    ("en", "en"),
    ("es", "es"),
    ("fr", "fr"),
    ("de", "de"),
    ("it", "it"),
    ("pt", "pt"),
    ("ru", "ru"),
    ("ja", "ja"),
    ("ko", "ko"),
    ("zh", "zh"),
];

fn two_letter(code: &str) -> Option<&'static str> {
    TWO_LETTER_MAP
        .iter()
        .find(|(key, _)| *key == code)
        .map(|(_, value)| *value)
}

fn normalize_language(lang: Option<&str>) -> String {
    let Some(raw) = lang else {
        return "eng".to_string();
    };
    let trimmed = raw.trim().to_lowercase();
    if trimmed.is_empty() {
        return "eng".to_string();
    }
    if trimmed.chars().count() == 2 {
        // Java maps a known 2-letter code to its 3-letter key.
        if let Some((three, _)) = TWO_LETTER_MAP
            .iter()
            .find(|(key, value)| key.chars().count() == 3 && *value == trimmed)
        {
            return (*three).to_string();
        }
    }
    trimmed
}

fn is_preferred_language(track_lang: Option<&str>, pref_lang: &str) -> bool {
    let Some(track_lang) = track_lang else {
        return false;
    };
    let tl = track_lang.trim().to_lowercase();
    let pl = pref_lang.trim().to_lowercase();
    if tl == pl {
        return true;
    }
    match (two_letter(&tl), two_letter(&pl)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn is_unknown_language(code: Option<&str>) -> bool {
    let Some(raw) = code else {
        return true;
    };
    let trimmed = raw.trim().to_lowercase();
    trimmed.is_empty() || matches!(trimmed.as_str(), "und" | "unknown")
}

/// Java checks `title + " " + displayName` against these exact phrases, so
/// e.g. "description" alone is not treated as descriptive.
fn is_descriptive_variant(track: &AudioPreferenceTrack<'_>) -> bool {
    let title = track.title.unwrap_or("").to_lowercase();
    let display = track.display_name.unwrap_or("").to_lowercase();
    let haystack = format!("{title} {display}");
    haystack.contains("commentary")
        || haystack.contains("descriptive")
        || haystack.contains("audio description")
        || haystack.contains(" visually impaired")
        || haystack.contains(" descriptive")
}

/// `AudioPreferenceEngine.selectBestAudioTrack`: returns the index into
/// `tracks` of the selected track.
///
/// 1) preferred-language stereo, 2) preferred-language any channels,
/// 3) container default, 4) first audible track (known language and
///    non-descriptive first within each tier).
///
/// Tracks with zero/null channels are only used when every track is silent.
pub fn select_best_audio_track_index(
    tracks: &[AudioPreferenceTrack<'_>],
    preferred_language: Option<&str>,
) -> Option<usize> {
    if tracks.is_empty() {
        return None;
    }
    let pref_lang = normalize_language(preferred_language);
    let audible: Vec<usize> = tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.channels.is_some_and(|c| c > 0))
        .map(|(i, _)| i)
        .collect();
    let candidates: Vec<usize> = if audible.is_empty() {
        (0..tracks.len()).collect()
    } else {
        audible
    };
    let sort_key = |i: &usize| {
        let t = &tracks[*i];
        (
            is_unknown_language(t.language_code),
            is_descriptive_variant(t),
        )
    };

    // Priority 1: preferred-language stereo.
    let mut stereo: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|i| {
            let t = &tracks[*i];
            is_preferred_language(t.language_code, &pref_lang) && t.channels == Some(2)
        })
        .collect();
    if !stereo.is_empty() {
        stereo.sort_by_key(sort_key);
        return stereo.first().copied();
    }

    // Priority 2: preferred-language any channels.
    let mut lang_matches: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|i| is_preferred_language(tracks[*i].language_code, &pref_lang))
        .collect();
    if !lang_matches.is_empty() {
        lang_matches.sort_by_key(sort_key);
        return lang_matches.first().copied();
    }

    // Priority 3: container default flag among audible candidates.
    let mut defaults: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|i| tracks[*i].is_default)
        .collect();
    if !defaults.is_empty() {
        defaults.sort_by_key(sort_key);
        return defaults.first().copied();
    }

    // Priority 4: first audible track, known language / non-descriptive first.
    let mut sorted = candidates;
    sorted.sort_by_key(|i| {
        let t = &tracks[*i];
        (
            is_unknown_language(t.language_code),
            is_descriptive_variant(t),
        )
    });
    sorted.first().copied()
}

/// Selects the best track id from the candidate list.
pub fn select_best_audio_track_id(
    tracks: &[AudioPreferenceTrack<'_>],
    preferred_language: Option<&str>,
) -> Option<i64> {
    select_best_audio_track_index(tracks, preferred_language).map(|i| tracks[i].id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select<'a>(tracks: &'a [AudioPreferenceTrack<'a>], pref: Option<&str>) -> Option<i64> {
        select_best_audio_track_id(tracks, pref)
    }

    #[test]
    fn prefers_stereo_then_known_language_then_non_descriptive() {
        let tracks = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("spa"),
                channels: Some(6),
                is_default: true,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("eng"),
                channels: Some(6),
                is_default: false,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 3,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: Some("Director's Commentary"),
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 4,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: None,
                display_name: None,
            },
        ];
        assert_eq!(select(&tracks, Some("en")), Some(4));

        let only_desc = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: None,
                display_name: Some("Descriptive Audio"),
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: Some("Commentary"),
                display_name: None,
            },
        ];
        assert_eq!(select(&only_desc, Some("eng")), Some(1));
    }

    #[test]
    fn descriptive_phrase_matching_matches_java() {
        let tracks = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: Some("Description"),
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: None,
                display_name: Some("Audio Description"),
            },
        ];
        assert_eq!(select(&tracks, Some("eng")), Some(1));

        let visually_impaired = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: None,
                display_name: Some("Visually Impaired"),
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("eng"),
                channels: Some(2),
                is_default: false,
                title: None,
                display_name: None,
            },
        ];
        assert_eq!(select(&visually_impaired, Some("eng")), Some(2));
    }

    #[test]
    fn prefers_any_preferred_language_then_default_then_first_audible() {
        let tracks = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("spa"),
                channels: Some(6),
                is_default: false,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: None,
                channels: Some(6),
                is_default: true,
                title: None,
                display_name: None,
            },
        ];
        assert_eq!(select(&tracks, Some("spa")), Some(1));
        assert_eq!(select(&tracks, Some("fra")), Some(2));

        let defaults = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("und"),
                channels: Some(6),
                is_default: true,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("eng"),
                channels: Some(6),
                is_default: true,
                title: None,
                display_name: None,
            },
        ];
        assert_eq!(select(&defaults, Some("fra")), Some(2));
    }

    #[test]
    fn skips_silent_tracks_when_any_audible_track_exists() {
        let tracks = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("eng"),
                channels: Some(0),
                is_default: true,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("eng"),
                channels: None,
                is_default: false,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 3,
                language_code: Some("spa"),
                channels: Some(6),
                is_default: false,
                title: None,
                display_name: None,
            },
        ];
        assert_eq!(select(&tracks, Some("eng")), Some(3));

        let silent = [
            AudioPreferenceTrack {
                id: 1,
                language_code: Some("eng"),
                channels: Some(0),
                is_default: false,
                title: None,
                display_name: None,
            },
            AudioPreferenceTrack {
                id: 2,
                language_code: Some("spa"),
                channels: None,
                is_default: false,
                title: None,
                display_name: None,
            },
        ];
        assert_eq!(select(&silent, Some("eng")), Some(1));
    }
}
