//! Domain types and pure logic for JMedia (Rust port).
//!
//! Port target: Java `Models/*`, `Utils/*`, and pure algorithms from
//! `Services` (SmartNamingService, SeasonLayoutService, SubtitleMatcher, ...).

/// API error envelope matching `API/ApiResponse` (`{success, data, error}`).
pub mod api;

/// Authentication helpers: password policy/hashing, CIDR matching, session ids.
pub mod auth;

/// Audio-track auto-selection (`Services/AudioPreferenceEngine.java`).
pub mod audio_preferences;

/// Request/response DTOs shared by the HTTP handlers.
pub mod dto;

/// Genre normalization + curated genre families (`Utils/GenreNormalizer`, `Utils/GenreFamilies`).
pub mod genre;

/// Music playback state types and queue window helpers (`Models/Music/PlaybackState`).
pub mod playback;

/// Perceived-random shuffle ordering (artist/album/genre spacing with jitter).
pub mod shuffle;

/// Video naming + season-layout pure logic (`SmartNamingService`, `SeasonLayoutService`).
pub mod video;

/// Full port of `Services/SmartNamingService.java`.
pub mod smart_naming;

/// Subtitle conversion, offsetting, language tagging and preference scoring
/// (`SubtitleFormatConverter`, `EnhancedSubtitleMatcher`, `SubtitlePreferenceEngine`).
pub mod subtitle;

/// HLS session helpers (`HlsService` static logic, `TranscodingService` capability checks).
pub mod hls;
pub mod split;

/// Media filename / artwork path resolution (`Utils/MediaPathResolver`).
pub mod media_paths;

/// Crate version from Cargo metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
