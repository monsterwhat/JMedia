//! Request middleware: CSRF origin check + session auth (port of `Filters/JMediaAuthFilter.java`
//! and `Filters/CsrfOriginFilter.java`), plus client IP resolution
//! (`Utils/IpResolutionUtils.java`).

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jmedia_core::auth::is_in_any_cidr;
use jmedia_db::repo::{self, SessionRow, UserRow};

use crate::AppState;
use crate::http::session_cookie;

/// Client IP resolved by the middleware and stored in request extensions.
#[derive(Clone, Debug)]
pub struct ClientIp(pub String);

/// Authenticated session/user stored in request extensions for handlers.
#[derive(Clone, Debug)]
pub struct AuthContext {
    pub session_id: String,
    pub user_id: i64,
    pub username: String,
    pub group_name: Option<String>,
    pub is_admin: bool,
}

// Lists ported verbatim from JMediaAuthFilter / AuthGateFilter.
const PUBLIC_ENDPOINTS: &[&str] = &[
    "/api/auth/login",
    "/api/auth/logout",
    "/api/pairing/start",
    "/api/pairing/land/",
    "/api/pairing/redeem",
    "/player_api.php",
    "/xmltv.php",
    "/get.php",
    "/api/epg/",
    // SmallRye Health is served by Quarkus outside the JAX-RS auth filter.
    "/q/health",
    // Java `ImportStatusSocket` has no WebSocketAuthConfigurator: the endpoint is
    // reachable without a session cookie.
    "/ws/import-status/",
];

const STATIC_RESOURCES: &[&str] = &[
    "/css/",
    "/js/",
    "/lib/",
    "/images/",
    "/icons/",
    "/views/",
    "/logo.png",
    "/manifest.json",
    "/login.html",
];

const STREAMING_ENDPOINTS: &[&str] = &[
    "/movie/",
    "/series/",
    "/live/",
    "/timeshift/",
    "/streaming/timeshift.php",
    "/art/",
    "/api/hls/master/",
    "/api/hls/playlist/",
    "/api/hls/media/",
];

const PASSWORD_CHANGE_ALLOWED: &[&str] = &[
    "/api/auth/",
    "/change-password",
    "/login.html",
    "/css/",
    "/js/",
    "/logo.png",
    "/manifest.json",
];

fn starts_any(path: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| path.starts_with(p))
}

/// Routes served by application handlers that still go through auth/redirect
/// logic. Java serves static resources with Vert.x before the JAX-RS filter, so
/// unknown non-API paths fall through to the static handler (404) instead of a
/// login redirect.
fn is_app_route(path: &str) -> bool {
    matches!(
        path,
        "/" | "/music"
            | "/music-classic"
            | "/settings"
            | "/import"
            | "/video"
            | "/video-test"
            | "/video-classic"
            | "/setup"
            | "/classic"
            | "/login.html"
            | "/change-password.html"
    ) || path.starts_with("/music/")
        || path.starts_with("/music-classic/")
        || path.starts_with("/video/")
        || path.starts_with("/wasm/")
}

/// Resolve the client IP: direct peer address, or the first `X-Forwarded-For` hop
/// when the peer is a trusted local proxy (loopback), matching `IpResolutionUtils`.
pub fn resolve_client_ip(peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    let remote = peer
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    // `IpResolutionUtils.TRUSTED_PROXIES` contains only IPv4 loopback.
    let trusted = remote == "127.0.0.1";
    if !trusted {
        return remote;
    }
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        let first = xff.split(',').next().unwrap_or("").trim();
        if is_valid_ip_literal(first) {
            return first.to_string();
        }
    }
    if let Some(real) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
    {
        let ip = real.trim();
        if is_valid_ip_literal(ip) {
            return ip.to_string();
        }
    }
    remote
}

fn is_valid_ip_literal(ip: &str) -> bool {
    !ip.is_empty()
        && ip
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next()?;
    Some(strip_port(hostport).to_ascii_lowercase())
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[')
        && let Some(idx) = host.find(']')
    {
        return &host[..=idx];
    }
    match host.rfind(':') {
        Some(idx) if host[idx + 1..].chars().all(|c| c.is_ascii_digit()) => &host[..idx],
        _ => host,
    }
}

/// Origin/Referer must reference the same host as the request `Host` header for
/// unsafe methods; if both are absent the request is allowed (OWASP posture).
fn csrf_allowed(headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(host) = host else {
        // No Host header: only allow when neither Origin nor Referer is present.
        return headers.get("origin").is_none() && headers.get("referer").is_none();
    };
    let expected = strip_port(host).to_ascii_lowercase();

    if let Some(origin) = headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
    {
        return host_of(origin).is_some_and(|h| h == expected);
    }
    if let Some(referer) = headers
        .get("referer")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
    {
        return host_of(referer).is_some_and(|h| h == expected);
    }
    true
}

/// Validate a session id: active, not expired (30-day inactivity), touch activity, load user.
pub async fn validate_session(
    state: &AppState,
    session_id: &str,
    ip: &str,
) -> Option<(SessionRow, UserRow)> {
    let session = match repo::find_session(&state.settings, session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("Session lookup failed for {}: {}", session_id, e);
            return None;
        }
    };
    if !session.active {
        return None;
    }
    let now = chrono::Utc::now();
    if let Some(last) = session.last_activity.as_deref() {
        let parsed = chrono::DateTime::parse_from_rfc3339(last)
            .map(|dt| dt.timestamp())
            .or_else(|_| {
                chrono::NaiveDateTime::parse_from_str(last, "%Y-%m-%dT%H:%M:%S%.f")
                    .or_else(|_| {
                        chrono::NaiveDateTime::parse_from_str(last, "%Y-%m-%d %H:%M:%S%.f")
                    })
                    .map(|naive| naive.and_utc().timestamp())
            });
        if let Ok(last_ts) = parsed {
            let elapsed = now.timestamp() - last_ts;
            if elapsed > state.config.session_timeout_secs {
                if let Err(e) = repo::delete_session(&state.settings, session_id).await {
                    tracing::warn!(
                        "Session {} expired for user {:?} but could not be deleted: {}",
                        session_id,
                        session.username,
                        e
                    );
                }
                tracing::info!(
                    "Session {} expired for user {:?}",
                    session_id,
                    session.username
                );
                return None;
            }
        }
    }
    let now_str = crate::now_rfc3339();
    if let Err(e) = repo::touch_session(&state.settings, session_id, &now_str).await {
        tracing::warn!("Session activity update failed for {}: {}", session_id, e);
        return None;
    }
    let username = session.username.as_deref()?;
    let user = repo::find_user_by_username(&state.settings, username)
        .await
        .ok()??;
    tracing::debug!(
        "Session {} validated for {} from {}",
        session_id,
        username,
        ip
    );
    Some((session, user))
}

/// Global middleware: IP resolution, CSRF check, session auth + bootstrap-password gate.
/// JAX-RS converts `@PathParam` values before invoking a resource method and
/// answers 404 when conversion fails. Axum's `Path` extractor produces a
/// `400 text/plain` response starting with `Invalid URL: ` instead.
pub async fn map_path_rejection_to_not_found(req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    if resp.status() != StatusCode::BAD_REQUEST {
        return resp;
    }
    let is_plain = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().starts_with("text/plain"))
        .unwrap_or(false);
    if !is_plain {
        return resp;
    }
    let (parts, body) = resp.into_parts();
    match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(bytes) => {
            if bytes.starts_with(b"Invalid URL: ")
                || bytes.starts_with(b"Failed to deserialize query string")
            {
                StatusCode::NOT_FOUND.into_response()
            } else {
                Response::from_parts(parts, axum::body::Body::from(bytes))
            }
        }
        Err(e) => {
            tracing::warn!(
                "Could not inspect 400 response body for path rejection mapping: {}",
                e
            );
            Response::from_parts(parts, axum::body::Body::empty())
        }
    }
}

pub async fn auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let headers = req.headers().clone();

    // Resolve client IP once and expose it to handlers.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    let ip = resolve_client_ip(peer, &headers);
    req.extensions_mut().insert(ClientIp(ip.clone()));

    // CSRF protection for unsafe methods.
    if matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && !csrf_allowed(&headers)
    {
        tracing::warn!("Cross-origin request not allowed: {} {}", method, path);
        // Java CsrfOriginFilter aborts with a raw JSON object (no envelope).
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": "Cross-origin request not allowed" })),
        )
            .into_response();
    }

    // JMediaAuthFilter blocks a rate-limited login IP before JAX-RS parses the
    // request body, with a raw JSON error object.
    if method == Method::POST
        && path == "/api/auth/login"
        && state.rate_limiter.is_blocked(&ip, None)
    {
        tracing::warn!("Blocked login request from rate-limited IP {}", ip);
        return (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({
                "error": "Too many failed login attempts. IP temporarily blocked."
            })),
        )
            .into_response();
    }

    // Public / static / streaming endpoints pass straight through.
    if method == Method::OPTIONS
        || starts_any(&path, PUBLIC_ENDPOINTS)
        || starts_any(&path, STATIC_RESOURCES)
        || starts_any(&path, STREAMING_ENDPOINTS)
    {
        return next.run(req).await;
    }

    // Non-API paths that are not application page/route handlers fall through
    // to the static ServeDir fallback (existing assets were already allowed
    // above; everything else becomes Java's static 404 rather than a redirect).
    if !path.starts_with("/api/") && !is_app_route(&path) {
        return next.run(req).await;
    }

    // Valid session?
    if let Some(session_id) = session_cookie(&headers)
        && let Some((session, user)) = validate_session(&state, &session_id, &ip).await
    {
        // Bootstrap-password gate: everything except the password-change flow is blocked.
        if user.password_change_required() && !starts_any(&path, PASSWORD_CHANGE_ALLOWED) {
            tracing::info!(
                "Blocking '{}' for {} until the bootstrap password is changed",
                path,
                ip
            );
            if path.starts_with("/api/") {
                return (
                    StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({
                        "error": "Password change required",
                        "code": "PASSWORD_CHANGE_REQUIRED"
                    })),
                )
                    .into_response();
            }
            return password_change_redirect_response("/change-password.html");
        }

        let ctx = AuthContext {
            session_id,
            user_id: user.id,
            username: user.username.clone(),
            group_name: user.group_name.clone(),
            is_admin: user.is_admin(),
        };
        req.extensions_mut().insert(ctx);
        let _ = session.id;
        return next.run(req).await;
    }

    // Peer instances authenticate with a header, not a cookie. Keep this to
    // the two endpoints a peer actually calls: everything else under /api/sync
    // (settings, servers, trigger, logs) stays session-only.
    if path == "/api/sync/exchange" || path == "/api/sync/ping" {
        let sync_key = headers
            .get("x-jmedia-sync-key")
            .and_then(|v| v.to_str().ok());
        let settings_row: Option<(i64, Option<String>)> =
            match sqlx::query_as("SELECT id, sync_api_key FROM settings ORDER BY id LIMIT 1")
                .fetch_optional(&state.settings)
                .await
            {
                Ok(row) => row,
                Err(e) => {
                    tracing::warn!("Sync key check could not load settings: {}", e);
                    None
                }
            };
        let (stored_key, settings_id) = match settings_row {
            Some((id, key)) => (key, id.to_string()),
            None => (None, "no settings row".to_string()),
        };
        if let (Some(stored), Some(request_key)) = (stored_key.as_deref(), sync_key)
            && stored == request_key
        {
            tracing::debug!("Allowing sync API request with valid key from {}", ip);
            return next.run(req).await;
        }
        let header_desc = match sync_key {
            Some(k) => format!("{} chars", k.len()),
            None => "absent".to_string(),
        };
        let stored_desc = match stored_key {
            Some(k) => format!("{} chars", k.len()),
            None => "absent".to_string(),
        };
        tracing::info!(
            "Sync key rejected for '{}': header={} stored={} settingsId={}",
            path,
            header_desc,
            stored_desc,
            settings_id
        );
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({ "error": "Authentication required" })),
        )
            .into_response();
    }

    // Unauthenticated. Java's JMediaAuthFilter aborts API requests with a
    // plain `{"error":"Authentication required"}` body (not the ApiResponse
    // envelope).
    tracing::info!("Unauthenticated request from {} - path: '{}'", ip, path);
    if path.starts_with("/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({ "error": "Authentication required" })),
        )
            .into_response();
    }

    let original = match req.uri().query() {
        Some(q) => format!("{}?{}", path, q),
        None => path.clone(),
    };
    redirect_response(&format!(
        "/login.html?redirect={}",
        percent_encode(&original)
    ))
}

fn password_change_redirect_response(location: &str) -> Response {
    let mut resp = StatusCode::TEMPORARY_REDIRECT.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, value);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    resp
}

fn redirect_response(location: &str) -> Response {
    let mut resp = password_change_redirect_response(location);
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp.headers_mut()
        .insert(header::EXPIRES, HeaderValue::from_static("0"));
    resp
}

fn is_static_revalidated_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.starts_with("/js/")
        || lower.starts_with("/css/")
        || lower.starts_with("/views/")
        || lower.ends_with(".js")
        || lower.ends_with(".css")
        || lower.ends_with(".html")
}

/// Port of `UiFragmentCacheFilter` + `StaticAssetCacheFilter`: rendered UI
/// fragments are `no-store`, JS/CSS/HTML assets require revalidation.
pub async fn cache_headers_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let mut response = next.run(req).await;
    if path.starts_with("/api/video/ui/") {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    } else if is_static_revalidated_path(&path) {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, must-revalidate"),
        );
    }
    response
}

fn accepts_supported_encoding(raw: &str) -> bool {
    for part in raw.split(',') {
        let mut segments = part.split(';');
        let name = segments.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut q = 1.0_f64;
        for param in segments {
            let param = param.trim();
            if let Some(v) = param
                .strip_prefix("q=")
                .or_else(|| param.strip_prefix("Q="))
                && let Ok(parsed) = v.trim().parse::<f64>()
            {
                q = parsed;
            }
        }
        if q <= 0.0 {
            continue;
        }
        if matches!(name.as_str(), "gzip" | "deflate" | "identity" | "*") {
            return true;
        }
    }
    false
}

/// Quarkus/Vert.x ignores unsupported encodings (e.g. `br` or `zstd`) and
/// serves identity bytes when no supported encoding is acceptable. tower-http
/// 0.7 instead answers 406 when `Accept-Encoding` lists only encodings whose
/// compression features are disabled, so strip such headers before the
/// compression layer sees them.
pub async fn normalize_accept_encoding(mut req: Request, next: Next) -> Response {
    let should_strip = req
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| !accepts_supported_encoding(raw));
    if should_strip {
        req.headers_mut().remove(header::ACCEPT_ENCODING);
    }
    next.run(req).await
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// True when the IP belongs to one of the configured local-network CIDRs.
pub fn is_local_network(state: &AppState, ip: &str) -> bool {
    is_in_any_cidr(ip, &state.config.local_network_cidrs)
}

/// Count bytes that actually pass through JMedia's HTTP layer so the Activity
/// board's Bandwidth tile reports this app's traffic, not other processes on
/// the host. Request bodies are counted as download (received by the app),
/// response bodies as upload (sent by the app).
pub async fn track_app_network(req: Request, next: Next) -> Response {
    use futures_util::StreamExt;

    let (parts, body) = req.into_parts();
    let counted_request_body = Body::from_stream(body.into_data_stream().map(|chunk| {
        if let Ok(bytes) = &chunk {
            crate::network_stats::record_download_bytes(bytes.len() as u64);
        }
        chunk
    }));
    let req = Request::from_parts(parts, counted_request_body);

    let response = next.run(req).await;

    let (parts, body) = response.into_parts();
    let counted_response_body = Body::from_stream(body.into_data_stream().map(|chunk| {
        if let Ok(bytes) = &chunk {
            crate::network_stats::record_upload_bytes(bytes.len() as u64);
        }
        chunk
    }));
    Response::from_parts(parts, counted_response_body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_are_served_as_static_resources() {
        // Quarkus serves META-INF/resources through Vert.x before the JAX-RS
        // JMediaAuthFilter runs, so `/views/*.html` are reachable without a
        // session and must not be blocked by the auth middleware. The SPA
        // fetches these fragments for music, video, settings and import.
        assert!(starts_any("/views/music.html", STATIC_RESOURCES));
        assert!(starts_any("/views/video.html", STATIC_RESOURCES));
        assert!(starts_any("/views/settings.html", STATIC_RESOURCES));
        assert!(starts_any("/views/import.html", STATIC_RESOURCES));
        assert!(starts_any("/views/video-classic.html", STATIC_RESOURCES));
        assert!(!starts_any("/views", STATIC_RESOURCES));
    }
}
