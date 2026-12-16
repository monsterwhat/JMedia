//! Media filename resolution — port of `Utils/MediaPathResolver.java` plus the
//! width-variant / image content-type helpers used by the thumbnail endpoints.

use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

pub const THUMBNAIL_DIR: &str = "thumbnails";
pub const STORYBOARD_DIR: &str = "storyboards";
pub const MAX_SLUG_LENGTH: usize = 100;

/// Whitelisted resized-variant widths (`ThumbnailService.VARIANT_WIDTHS`).
pub const VARIANT_WIDTHS: &[i64] = &[144, 288, 400, 780];

fn technical_noise() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(720p|1080p|2160p|4k|bluray|bdrip|dvdrip|web-dl|webrip|hdtv|x264|x265|hevc|aac|ac3|dts)\b")
            .expect("valid technical-noise regex")
    })
}

fn non_ascii() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9]+").expect("valid non-ascii regex"))
}

fn leading_trailing_underscore() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^_+|_+$").expect("valid trim-underscore regex"))
}

/// `MediaPathResolver.slugify`.
pub fn slugify(input: &str) -> Option<String> {
    if input.trim().is_empty() {
        return None;
    }
    let decomposed: String = input.nfd().filter(|c| !is_combining_mark(*c)).collect();
    let lower = decomposed.to_lowercase();
    let stripped = technical_noise().replace_all(&lower, "");
    let mut cleaned = if stripped.trim().is_empty() {
        lower
    } else {
        stripped.into_owned()
    };
    cleaned = non_ascii().replace_all(&cleaned, "_").into_owned();
    cleaned = leading_trailing_underscore()
        .replace_all(&cleaned, "")
        .into_owned();
    if cleaned.len() > MAX_SLUG_LENGTH {
        cleaned.truncate(MAX_SLUG_LENGTH);
        cleaned = leading_trailing_underscore()
            .replace_all(&cleaned, "")
            .into_owned();
    }
    if cleaned.trim().is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Columns of a video row needed to derive canonical artwork filenames.
#[derive(Debug, Clone, Default)]
pub struct MediaNaming {
    pub video_id: i64,
    pub media_type: Option<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<String>,
    pub tvdb_id: Option<String>,
    pub title: Option<String>,
    pub series_title: Option<String>,
    pub episode_title: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub release_year: Option<i64>,
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.trim().is_empty())
}

impl MediaNaming {
    fn is_type(&self, kind: &str) -> bool {
        self.media_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case(kind))
            .unwrap_or(false)
    }

    /// `MediaPathResolver.getPrimaryId`.
    pub fn primary_id(&self) -> Option<String> {
        if let Some(id) = non_blank(self.imdb_id.as_deref()) {
            return Some(id.to_string());
        }
        if let Some(id) = non_blank(self.tmdb_id.as_deref()) {
            return Some(format!("tmdb_{id}"));
        }
        if let Some(id) = non_blank(self.tvdb_id.as_deref()) {
            return Some(format!("tvdb_{id}"));
        }
        None
    }

    fn base_title(&self) -> Option<&str> {
        if self.is_type("episode")
            && let Some(series) = non_blank(self.series_title.as_deref())
        {
            return Some(series);
        }
        if let Some(title) = non_blank(self.title.as_deref()) {
            return Some(title);
        }
        if let Some(series) = non_blank(self.series_title.as_deref()) {
            return Some(series);
        }
        non_blank(self.episode_title.as_deref())
    }

    fn build_name(&self) -> String {
        let episode_suffix = |base: &str| {
            let season = self
                .season_number
                .map(|s| format!("S{s:02}"))
                .unwrap_or_else(|| "S00".to_string());
            format!("{base}_{season}E{:02}", self.episode_number.unwrap_or(0))
        };
        if let Some(id) = self.primary_id() {
            if self.is_type("episode") && self.episode_number.is_some() {
                return episode_suffix(&id);
            }
            return id;
        }
        if let Some(title) = self.base_title() {
            let Some(slug) = slugify(title) else {
                return format!("video_{}", self.video_id);
            };
            let slug = if self.is_type("episode") && self.episode_number.is_some() {
                episode_suffix(&slug)
            } else if self.is_type("movie") && self.release_year.is_some() {
                format!("{slug}_{}", self.release_year.unwrap_or(0))
            } else {
                slug
            };
            return slug;
        }
        format!("video_{}", self.video_id)
    }

    /// `MediaPathResolver.resolveThumbnailName` (canonical `.webp` filename).
    pub fn thumbnail_name(&self) -> String {
        format!("{}.webp", self.build_name())
    }

    /// `MediaPathResolver.resolveStoryboardName` (same canonical name, `.webp`).
    pub fn storyboard_name(&self) -> String {
        format!("{}.webp", self.build_name())
    }
}

/// `MediaPathResolver.legacyThumbnailName` (used for legacy thumbnails and storyboards).
pub fn legacy_thumbnail_name(video_id: i64) -> String {
    format!("video_{video_id}.webp")
}

/// Cached width-variant filename: `{cache_base}_{width}.{ext}`.
pub fn variant_file_name(cache_base: &str, width: i64, ext: &str) -> String {
    format!("{cache_base}_{width}.{ext}")
}

/// Normalize a file extension (trim whitespace and a single leading dot).
pub fn normalize_ext(ext: &str) -> String {
    let trimmed = ext.trim();
    trimmed.strip_prefix('.').unwrap_or(trimmed).to_string()
}

/// Content type for `{id}_{imageType}` thumbnail-dir candidates (`imageContentTypeForPath`).
pub fn image_content_type_for_path(path: &str) -> &'static str {
    let lower = path.to_lowercase();
    if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".avif") {
        "image/avif"
    } else {
        "image/jpeg"
    }
}

/// Content type by filename extension (`VideoAPI.getImageContentType`).
pub fn image_content_type(filename: &str) -> &'static str {
    let lower = filename.to_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".avif") {
        "image/avif"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".bmp") {
        "image/bmp"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else {
        "application/octet-stream"
    }
}

/// Sniff the MIME type from magic bytes (`ThumbnailService.detectContentType`).
pub fn detect_image_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 8
        && bytes[0] == 0x89
        && bytes[1] == b'P'
        && bytes[2] == b'N'
        && bytes[3] == b'G'
    {
        return Some("image/png");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"GIF8" {
        return Some("image/gif");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_rules() {
        assert_eq!(slugify("Amélie").as_deref(), Some("amelie"));
        assert_eq!(
            slugify("Blade Runner 2049 2160p BluRay x265").as_deref(),
            Some("blade_runner_2049")
        );
        assert_eq!(
            slugify("The Matrix (1999)").as_deref(),
            Some("the_matrix_1999")
        );
        assert_eq!(slugify("  "), None);
        assert_eq!(slugify("!!!"), None);
        let long = "a".repeat(120);
        assert_eq!(slugify(&long).map(|s| s.len()), Some(100));
    }

    #[test]
    fn thumbnail_and_storyboard_names() {
        let movie = MediaNaming {
            video_id: 7,
            media_type: Some("movie".into()),
            title: Some("Blade Runner 2049".into()),
            release_year: Some(2017),
            ..Default::default()
        };
        assert_eq!(movie.thumbnail_name(), "blade_runner_2049_2017.webp");
        assert_eq!(movie.storyboard_name(), "blade_runner_2049_2017.webp");
        // Episode with external id → id_SEEE
        let ep = MediaNaming {
            video_id: 8,
            media_type: Some("episode".into()),
            imdb_id: Some("tt0903747".into()),
            series_title: Some("Breaking Bad".into()),
            season_number: Some(1),
            episode_number: Some(2),
            ..Default::default()
        };
        assert_eq!(ep.thumbnail_name(), "tt0903747_S01E02.webp");
        // Episode without id → slug_SEEE
        let ep2 = MediaNaming {
            media_type: Some("episode".into()),
            series_title: Some("Dark".into()),
            season_number: None,
            episode_number: Some(3),
            ..Default::default()
        };
        assert_eq!(ep2.thumbnail_name(), "dark_S00E03.webp");
        // tmdb / tvdb ids
        let tmdb = MediaNaming {
            media_type: Some("movie".into()),
            title: Some("Dune".into()),
            tmdb_id: Some("438631".into()),
            ..Default::default()
        };
        assert_eq!(tmdb.thumbnail_name(), "tmdb_438631.webp");
        let tvdb = MediaNaming {
            media_type: Some("episode".into()),
            title: Some("Pilot".into()),
            tvdb_id: Some("349232".into()),
            season_number: Some(2),
            episode_number: Some(10),
            ..Default::default()
        };
        assert_eq!(tvdb.thumbnail_name(), "tvdb_349232_S02E10.webp");
        // No title → video_{id}
        let untitled = MediaNaming {
            video_id: 42,
            ..Default::default()
        };
        assert_eq!(untitled.thumbnail_name(), "video_42.webp");
        assert_eq!(legacy_thumbnail_name(42), "video_42.webp");
    }

    #[test]
    fn variant_and_content_types() {
        assert_eq!(
            variant_file_name("poster_1", 400, "webp"),
            "poster_1_400.webp"
        );
        assert_eq!(normalize_ext(".jpg"), "jpg");
        assert_eq!(normalize_ext(" png "), "png");
        assert!(VARIANT_WIDTHS.contains(&144));
        assert!(!VARIANT_WIDTHS.contains(&200));
        assert_eq!(image_content_type_for_path("a/b/c_400.WEBP"), "image/webp");
        assert_eq!(image_content_type_for_path("x.png"), "image/png");
        assert_eq!(image_content_type_for_path("x.jpg"), "image/jpeg");
        assert_eq!(image_content_type("logo.svg"), "image/svg+xml");
        assert_eq!(
            detect_image_content_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_content_type(b"\x89PNG\r\n\x1a\n"),
            Some("image/png")
        );
        assert_eq!(
            detect_image_content_type(b"RIFF1234WEBP"),
            Some("image/webp")
        );
        assert_eq!(detect_image_content_type(b"GIF89a"), Some("image/gif"));
        assert_eq!(detect_image_content_type(b"nope"), None);
    }
}
