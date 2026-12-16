//! DB-row adapters for `jmedia_core::audio_preferences`
//! (`Services/AudioPreferenceEngine.java`).

use jmedia_core::audio_preferences::{AudioPreferenceTrack, select_best_audio_track_index};
use jmedia_db::video_repo::{AudioTrackRow, VideoRow};

fn track_view(track: &AudioTrackRow) -> AudioPreferenceTrack<'_> {
    AudioPreferenceTrack {
        id: track.id,
        language_code: track.language_code.as_deref(),
        channels: track.channels,
        is_default: track.is_default,
        title: track.title.as_deref(),
        display_name: track.display_name.as_deref(),
    }
}

/// Java `AudioPreferenceEngine.selectBestAudioTrack` over DB rows.
pub fn select_best_audio_track<'a>(
    tracks: &'a [AudioTrackRow],
    preferred_language: Option<&str>,
) -> Option<&'a AudioTrackRow> {
    let views: Vec<AudioPreferenceTrack<'_>> = tracks.iter().map(track_view).collect();
    select_best_audio_track_index(&views, preferred_language).map(|index| &tracks[index])
}

/// `VideoService.getEffectiveDefaultAudioTrackId`: a stored per-video
/// preference wins absolutely (even before checking the track list); otherwise
/// apply the automatic preference engine using `preferredAudioLanguage ?: "eng"`.
pub fn effective_default_audio_track_id(video: &VideoRow, tracks: &[AudioTrackRow]) -> Option<i64> {
    if let Some(id) = video.default_audio_track_id {
        return Some(id);
    }
    if tracks.is_empty() {
        return None;
    }
    let preferred = video
        .preferred_audio_language
        .as_deref()
        .filter(|v| !v.trim().is_empty());
    select_best_audio_track(tracks, preferred).map(|track| track.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(
        id: i64,
        language: Option<&str>,
        channels: Option<i64>,
        is_default: bool,
        title: Option<&str>,
        display: Option<&str>,
    ) -> AudioTrackRow {
        AudioTrackRow {
            id,
            video_id: Some(1),
            filename: None,
            full_path: None,
            format: None,
            language_code: language.map(str::to_string),
            language_name: None,
            display_name: display.map(str::to_string),
            is_default,
            is_embedded: true,
            track_index: Some(id),
            codec: None,
            channels,
            bitrate: None,
            sample_rate: None,
            title: title.map(str::to_string),
            is_active: true,
        }
    }

    #[test]
    fn prefers_stereo_then_known_language_then_non_descriptive() {
        let tracks = vec![
            track(1, Some("spa"), Some(6), true, None, None),
            track(2, Some("eng"), Some(6), false, None, None),
            track(
                3,
                Some("eng"),
                Some(2),
                false,
                Some("Director's Commentary"),
                None,
            ),
            track(4, Some("eng"), Some(2), false, None, None),
        ];
        let pick = select_best_audio_track(&tracks, Some("en")).expect("pick");
        assert_eq!(pick.id, 4);
    }

    #[test]
    fn skips_silent_tracks_when_any_audible_track_exists() {
        let tracks = vec![
            track(1, Some("eng"), Some(0), true, None, None),
            track(2, Some("eng"), None, false, None, None),
            track(3, Some("spa"), Some(6), false, None, None),
        ];
        assert_eq!(
            select_best_audio_track(&tracks, Some("eng"))
                .expect("pick")
                .id,
            3
        );
    }

    #[test]
    fn default_audio_track_helper_matches_precedence() {
        let video_with_default = VideoRow {
            default_audio_track_id: Some(99),
            ..VideoRow::default()
        };
        let tracks = vec![track(1, Some("eng"), Some(2), false, None, None)];
        assert_eq!(
            effective_default_audio_track_id(&video_with_default, &tracks),
            Some(99)
        );
        let video_no_default = VideoRow {
            default_audio_track_id: None,
            preferred_audio_language: Some("spa".to_string()),
            ..VideoRow::default()
        };
        let tracks = vec![
            track(1, Some("eng"), Some(2), false, None, None),
            track(2, Some("spa"), Some(6), false, None, None),
        ];
        assert_eq!(
            effective_default_audio_track_id(&video_no_default, &tracks),
            Some(2)
        );
    }
}
