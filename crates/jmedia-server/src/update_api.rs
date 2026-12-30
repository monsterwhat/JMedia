//! `/api/update/*` endpoints + GitHub release check (port of
//! `API/Rest/UpdateAPI.java`, `Services/UpdateService.java` and
//! `Utils/VersionComparator.java`).
//!
//! The GitHub API base defaults to `https://api.github.com`; setting the
//! `JMEDIA_UPDATE_API_URL` environment variable overrides it for local/offline
//! verification.

use std::time::Duration;

use axum::extract::State;
use axum::response::Response;
use jmedia_core::VERSION;
use jmedia_db::settings_repo;
use serde_json::{Map, Value, json};
use tracing::{error, warn};

use crate::AppState;
use crate::http::ok;

const GITHUB_OWNER: &str = "monsterwhat";
const GITHUB_REPO: &str = "JMusic";

fn api_base() -> String {
    std::env::var("JMEDIA_UPDATE_API_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.github.com".to_string())
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn field(obj: &Map<String, Value>, camel: &str, snake: &str) -> Option<String> {
    obj.get(camel)
        .or_else(|| obj.get(snake))
        .filter(|v| !v.is_null())
        .and_then(value_to_string)
}

fn parse_asset(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    Some(json!({
        "name": field(obj, "name", "name"),
        "contentType": field(obj, "contentType", "content_type"),
        "size": obj.get("size").and_then(Value::as_i64).unwrap_or(0),
        "browserDownloadUrl": field(obj, "browserDownloadUrl", "browser_download_url"),
        "downloadCount": field(obj, "downloadCount", "download_count"),
        "createdAt": field(obj, "createdAt", "created_at"),
        "updatedAt": field(obj, "updatedAt", "updated_at"),
    }))
}

/// Normalizes one GitHub API release object (snake_case or camelCase input)
/// into the Java `GitHubRelease` JSON shape.
fn parse_release(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let assets = match obj.get("assets") {
        Some(Value::Array(items)) => {
            Value::Array(items.iter().filter_map(parse_asset).collect::<Vec<Value>>())
        }
        Some(Value::Null) | None => Value::Null,
        Some(_) => Value::Null,
    };
    Some(json!({
        "url": field(obj, "url", "url"),
        "htmlUrl": field(obj, "htmlUrl", "html_url"),
        "id": field(obj, "id", "id"),
        "tagName": field(obj, "tagName", "tag_name"),
        "name": field(obj, "name", "name"),
        "draft": obj.get("draft").and_then(Value::as_bool).unwrap_or(false),
        "prerelease": obj.get("prerelease").and_then(Value::as_bool).unwrap_or(false),
        "createdAt": field(obj, "createdAt", "created_at"),
        "publishedAt": field(obj, "publishedAt", "published_at"),
        "body": field(obj, "body", "body"),
        "assets": assets,
    }))
}

async fn fetch_releases() -> Option<Vec<Value>> {
    let url = format!("{}/repos/{GITHUB_OWNER}/{GITHUB_REPO}/releases", api_base());
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(format!("JMedia-Rust/{VERSION}"))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Error fetching releases: {}", e);
            return None;
        }
    };
    let response = match client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("Error fetching releases: {}", e);
            return None;
        }
    };
    let status = response.status();
    if !status.is_success() {
        warn!("Error fetching releases: HTTP {}", status);
        return None;
    }
    let body = match response.text().await {
        Ok(text) => text,
        Err(e) => {
            warn!("Error fetching releases: {}", e);
            return None;
        }
    };
    match serde_json::from_str::<Value>(&body) {
        Ok(Value::Array(items)) => Some(items.iter().filter_map(parse_release).collect()),
        Ok(_) => {
            warn!("Error fetching releases: response is not a JSON array");
            None
        }
        Err(e) => {
            warn!("Error fetching releases: {}", e);
            None
        }
    }
}

// ---------------------------------------------------------------- version comparator

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn parse_semver(value: &str) -> Option<(i64, i64, i64)> {
    let mut parts = value.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !all_digits(major) || !all_digits(minor) || !all_digits(patch) {
        return None;
    }
    Some((
        major.parse::<i64>().ok()?,
        minor.parse::<i64>().ok()?,
        patch.parse::<i64>().ok()?,
    ))
}

fn parse_alpha(value: &str) -> Option<i64> {
    let rest = value.strip_prefix("Alpha-")?;
    if !all_digits(rest) {
        return None;
    }
    rest.parse::<i64>().ok()
}

/// `VersionComparator.isNewerVersion`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    if let (Some(c), Some(l)) = (parse_semver(current), parse_semver(latest)) {
        return c < l;
    }
    if let (Some(c), Some(l)) = (parse_alpha(current), parse_alpha(latest)) {
        return c < l;
    }
    if parse_semver(latest).is_some() && parse_alpha(current).is_some() {
        return true;
    }
    if parse_alpha(latest).is_some() && parse_semver(current).is_some() {
        return false;
    }
    current < latest
}

fn find_latest_semantic_release(releases: &[Value]) -> Option<Value> {
    let mut best: Option<(Value, (i64, i64, i64))> = None;
    for release in releases {
        if release
            .get("draft")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || release
                .get("prerelease")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        let Some(tag) = release.get("tagName").and_then(Value::as_str) else {
            continue;
        };
        let Some(version) = parse_semver(tag) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((_, best_version)) => version > *best_version,
        };
        if replace {
            best = Some((release.clone(), version));
        }
    }
    best.map(|(release, _)| release)
}

// ---------------------------------------------------------------- UpdateInfo

fn format_file_size(bytes: i64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn format_release_date(published_at: Option<&str>) -> String {
    match published_at.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) {
        Some(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%B %d, %Y")
            .to_string(),
        None => "Unknown".to_string(),
    }
}

fn preferred_asset(latest: &Value) -> Option<&Value> {
    let assets = latest.get("assets")?.as_array()?;
    assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .map(|n| n.ends_with(".exe"))
                .unwrap_or(false)
        })
        .or_else(|| {
            assets.iter().find(|a| {
                a.get("name")
                    .and_then(Value::as_str)
                    .map(|n| n.ends_with(".jar"))
                    .unwrap_or(false)
            })
        })
}

fn download_size(latest: Option<&Value>) -> String {
    match preferred_asset(latest.unwrap_or(&Value::Null))
        .and_then(|a| a.get("size"))
        .and_then(Value::as_i64)
    {
        Some(bytes) => format_file_size(bytes),
        None => "Unknown".to_string(),
    }
}

fn download_url(latest: Option<&Value>) -> Value {
    let Some(latest) = latest else {
        return Value::Null;
    };
    let Some(assets) = latest.get("assets").and_then(Value::as_array) else {
        return Value::Null;
    };
    let exe = assets.iter().find(|a| {
        a.get("name")
            .and_then(Value::as_str)
            .map(|n| n.ends_with(".exe"))
            .unwrap_or(false)
    });
    let chosen = match exe {
        Some(asset) => Some(asset),
        None => assets.iter().find(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .map(|n| n.ends_with(".jar"))
                .unwrap_or(false)
        }),
    };
    chosen
        .and_then(|a| a.get("browserDownloadUrl"))
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(Value::Null)
}

fn update_info(
    update_available: bool,
    message: &str,
    latest_release: Option<Value>,
    current_version: Option<&str>,
) -> Value {
    let formatted_date = format_release_date(
        latest_release
            .as_ref()
            .and_then(|r| r.get("publishedAt"))
            .and_then(Value::as_str),
    );
    let size = download_size(latest_release.as_ref());
    let url = download_url(latest_release.as_ref());
    json!({
        "updateAvailable": update_available,
        "message": message,
        "latestRelease": latest_release.unwrap_or(Value::Null),
        "currentVersion": current_version,
        "formattedReleaseDate": formatted_date,
        "downloadSize": size,
        "downloadUrl": url,
    })
}

async fn check_for_updates(state: &AppState) -> Value {
    let mut settings = match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            error!("Error checking for updates: {}", e);
            return update_info(
                false,
                &format!("Error checking for updates: {e}"),
                None,
                Some(VERSION),
            );
        }
    };
    // Compare against the built version, not the persisted field: installs
    // upgraded from older builds carry a stale default ("0.9.0"). Re-align it.
    if settings.current_version.as_deref() != Some(VERSION) {
        settings.current_version = Some(VERSION.to_string());
        if let Err(e) = settings_repo::save_settings(&state.settings, &settings).await {
            error!("Error checking for updates: {}", e);
            return update_info(
                false,
                &format!("Error checking for updates: {e}"),
                None,
                Some(VERSION),
            );
        }
    }

    let Some(releases) = fetch_releases().await else {
        return update_info(
            false,
            "Unable to fetch release information",
            None,
            Some(VERSION),
        );
    };
    if releases.is_empty() {
        return update_info(
            false,
            "Unable to fetch release information",
            None,
            Some(VERSION),
        );
    }
    let Some(latest_release) = find_latest_semantic_release(&releases) else {
        return update_info(false, "No stable releases found", None, Some(VERSION));
    };
    let latest_version = latest_release
        .get("tagName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if is_newer_version(VERSION, &latest_version) {
        update_info(
            true,
            "Update available",
            Some(latest_release),
            Some(VERSION),
        )
    } else {
        update_info(
            false,
            "You are using the latest version",
            None,
            Some(VERSION),
        )
    }
}

/// `GET /api/update/check`
pub async fn check_for_updates_handler(State(state): State<AppState>) -> Response {
    ok(check_for_updates(&state).await)
}

/// `GET /api/update/latest`
pub async fn get_latest_info(State(state): State<AppState>) -> Response {
    ok(check_for_updates(&state).await)
}

/// `GET /api/update/version`
pub async fn get_version(State(_state): State<AppState>) -> Response {
    ok(json!({
        "version": VERSION,
        "currentVersion": VERSION,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparator_matches_java() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("1.53.6", "1.54.0"));
        assert!(is_newer_version("1.9.9", "1.10.0"));
        assert!(!is_newer_version("1.10.0", "1.9.9"));
        assert!(!is_newer_version("1.53.6", "1.53.6"));
        assert!(is_newer_version("Alpha-7", "Alpha-8"));
        assert!(!is_newer_version("Alpha-8", "Alpha-7"));
        assert!(is_newer_version("Alpha-9", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "Alpha-9"));
        assert!(is_newer_version("abc", "abd"));
        assert!(parse_semver("1.2.3").is_some());
        assert!(parse_semver("1.2").is_none());
        assert!(parse_semver("1.2.x").is_none());
        assert!(parse_semver("v1.2.3").is_none());
    }

    #[test]
    fn release_normalization_and_latest_selection() {
        let raw = json!([{
            "tag_name": "1.53.6",
            "name": "JMedia 1.53.6",
            "draft": false,
            "prerelease": false,
            "html_url": "https://example.com/release",
            "published_at": "2026-01-05T12:00:00Z",
            "assets": [{
                "name": "JMedia-1.53.6.exe",
                "size": 12_345_678,
                "browser_download_url": "https://example.com/JMedia.exe",
                "content_type": "application/octet-stream",
                "download_count": 42
            }]
        }]);
        let normalized: Vec<Value> = raw
            .as_array()
            .unwrap()
            .iter()
            .filter_map(parse_release)
            .collect();
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0]["tagName"], "1.53.6");
        assert_eq!(normalized[0]["htmlUrl"], "https://example.com/release");
        assert_eq!(
            normalized[0]["assets"][0]["browserDownloadUrl"],
            "https://example.com/JMedia.exe"
        );
        assert_eq!(normalized[0]["assets"][0]["downloadCount"], "42");
        assert_eq!(normalized[0]["assets"][0]["size"], 12_345_678);
    }

    #[test]
    fn release_selection_skips_draft_prerelease_and_non_semver() {
        let releases = vec![
            json!({"tagName": "9.9.9", "draft": true, "prerelease": false, "assets": null}),
            json!({"tagName": "8.8.8", "draft": false, "prerelease": true, "assets": null}),
            json!({"tagName": "nightly", "draft": false, "prerelease": false, "assets": null}),
            json!({"tagName": "1.2.0", "draft": false, "prerelease": false, "assets": null}),
            json!({"tagName": "1.10.0", "draft": false, "prerelease": false, "assets": null}),
        ];
        let latest = find_latest_semantic_release(&releases).expect("latest exists");
        assert_eq!(latest["tagName"], "1.10.0");
        let none = find_latest_semantic_release(&releases[..3]);
        assert!(none.is_none());
    }

    #[test]
    fn size_and_asset_preference() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2.0 KB");
        assert_eq!(format_file_size(12_345_678), "11.8 MB");
        assert_eq!(format_file_size(2_500_000), "2.4 MB");
        assert_eq!(format_file_size(3 * 1024 * 1024 * 1024), "3.0 GB");
        let latest = json!({
            "assets": [
                {"name": "a.jar", "size": 2_500_000, "browserDownloadUrl": "https://x/a.jar"},
                {"name": "a.exe", "size": 12_345_678, "browserDownloadUrl": "https://x/a.exe"}
            ]
        });
        assert_eq!(download_size(Some(&latest)), "11.8 MB");
        assert_eq!(download_url(Some(&latest)), "https://x/a.exe");
        let jar_only = json!({
            "assets": [{"name": "a.jar", "size": 2_500_000, "browserDownloadUrl": "https://x/a.jar"}]
        });
        assert_eq!(download_size(Some(&jar_only)), "2.4 MB");
        assert_eq!(download_url(Some(&jar_only)), "https://x/a.jar");
        assert_eq!(download_size(None), "Unknown");
        assert!(download_url(None).is_null());
        assert_eq!(format_release_date(Some("not-a-date")), "Unknown");
    }
}
