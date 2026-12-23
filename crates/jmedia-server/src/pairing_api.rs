//! QR pairing for TV clients.
//!
//! Port of `API/Rest/PairingAPI.java` + `Services/PairingService.java`:
//!  - `POST /api/pairing/start`      (TV, unauthenticated, rate-limited 10/hour/IP)
//!  - `GET  /api/pairing/land/{code}` (TV poll: handover payload once claimed)
//!  - `POST /api/pairing/claim`      (signed-in phone; requires session)
//!  - `POST /api/pairing/redeem`     (TV, unauthenticated; single-use token -> session cookie)
//!
//! All state lives in short-lived `pairing_claim` rows (settings DB) swept
//! opportunistically on start/land. Tokens are never logged.
//!
//! Lifecycle: PENDING -> CLAIMED -> REDEEMED, or EXPIRED. Code TTL 5 minutes,
//! token TTL 120 seconds, 400 polls per code.

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use jmedia_db::{pairing_repo, repo};
use rand::{Rng, RngCore};
use serde_json::{Value, json};
use tracing::{error, info};

use crate::http::{err, ok, session_set_cookie};
use crate::middleware::{AuthContext, ClientIp, is_local_network};
use crate::{AppState, now_rfc3339};

const PENDING: &str = "PENDING";
const CLAIMED: &str = "CLAIMED";
const REDEEMED: &str = "REDEEMED";
const EXPIRED: &str = "EXPIRED";

/// Claim codes live 5 minutes.
const CODE_TTL_MINUTES: i64 = 5;
/// Tokens live 2 minutes and die on first use.
const TOKEN_TTL_SECONDS: i64 = 120;
/// Poll guard: a stuck TV polling every 2s trips this after ~13 minutes.
const MAX_POLLS_PER_CODE: i64 = 400;

/// Unambiguous alphabet: no O/0, I/1, L.
const CODE_ALPHABET: &str = "ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LENGTH: usize = 6;

enum PairingErr {
    Http(StatusCode, String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for PairingErr {
    fn from(e: sqlx::Error) -> Self {
        PairingErr::Db(e)
    }
}

fn http_err(status: StatusCode, message: &str) -> PairingErr {
    PairingErr::Http(status, message.to_string())
}

enum LandOutcome {
    NotClaimed,
    Expired,
    Handover(Value),
}

struct Redemption {
    session_id: String,
    username: String,
    profile_id: Option<i64>,
    profile_name: Option<String>,
}

// ---------------------------------------------------------------- helpers

fn fmt_ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_ts(raw: Option<&str>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn random_code() -> String {
    let mut rng = rand::rng();
    let mut code = String::with_capacity(CODE_LENGTH);
    for _ in 0..CODE_LENGTH {
        let idx = rng.random_range(0..CODE_ALPHABET.len());
        code.push(CODE_ALPHABET.as_bytes()[idx] as char);
    }
    code
}

fn random_token() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// `String.valueOf(Object)` for JSON map values from the claim/redeem bodies.
fn java_string_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn normalize_code(raw: &str) -> String {
    raw.trim().to_uppercase()
}

fn valid_target_url(url: Option<&str>) -> Option<&str> {
    let url = url?;
    let len = url.encode_utf16().count();
    if !(url.starts_with("http://") || url.starts_with("https://")) || len > 256 {
        return None;
    }
    Some(url)
}

fn normalize_device_name(device_name: Option<String>) -> String {
    match device_name {
        Some(name) if name.encode_utf16().count() <= 64 => name,
        _ => "Apple TV".to_string(),
    }
}

// ---------------------------------------------------------------- service

async fn sweep_expired(state: &AppState) -> Result<u64, sqlx::Error> {
    pairing_repo::sweep_expired_claims(&state.settings, &now_rfc3339()).await
}

async fn unique_code(state: &AppState) -> Result<String, PairingErr> {
    for _ in 0..20 {
        let code = random_code();
        if pairing_repo::find_by_code(&state.settings, &code)
            .await?
            .is_none()
        {
            return Ok(code);
        }
    }
    Err(http_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "Could not issue a pairing code. Try again.",
    ))
}

async fn service_start(state: &AppState, ip: &str) -> Result<Value, PairingErr> {
    if state.rate_limiter.is_pairing_limited(ip) {
        return Err(http_err(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pairing attempts. Try again later.",
        ));
    }
    sweep_expired(state).await?;
    let code = unique_code(state).await?;
    let now = Utc::now();
    let expires = now + chrono::Duration::minutes(CODE_TTL_MINUTES);
    pairing_repo::insert_pairing_claim(
        &state.settings,
        &code,
        PENDING,
        &fmt_ts(now),
        &fmt_ts(expires),
    )
    .await?;
    state.rate_limiter.record_pairing_start(ip);
    info!("Pairing started: code={} from ip={}", code, ip);
    Ok(json!({ "code": code, "expiresIn": CODE_TTL_MINUTES * 60 }))
}

async fn service_land(state: &AppState, raw_code: &str) -> Result<LandOutcome, PairingErr> {
    sweep_expired(state).await?;
    let code = normalize_code(raw_code);
    let Some(claim) = pairing_repo::find_by_code(&state.settings, &code).await? else {
        return Ok(LandOutcome::NotClaimed);
    };
    let status = claim.status.clone().unwrap_or_default();
    if status != PENDING && status != CLAIMED {
        return Ok(if status == EXPIRED || status == REDEEMED {
            LandOutcome::Expired
        } else {
            // Unknown status: Java's resource falls through to the handover branch.
            LandOutcome::Handover(handover_payload(state, &claim, Utc::now()).await?)
        });
    }
    let now = Utc::now();
    if let Some(expires_at) = parse_ts(claim.expires_at.as_deref())
        && now > expires_at
    {
        pairing_repo::update_claim_status(&state.settings, claim.id, EXPIRED).await?;
        return Ok(LandOutcome::Expired);
    }
    let poll_count = claim.poll_count + 1;
    if poll_count > MAX_POLLS_PER_CODE {
        pairing_repo::update_claim_land(&state.settings, claim.id, EXPIRED, poll_count).await?;
        return Ok(LandOutcome::Expired);
    }
    pairing_repo::update_claim_land(&state.settings, claim.id, &status, poll_count).await?;
    if status == PENDING {
        return Ok(LandOutcome::NotClaimed);
    }
    Ok(LandOutcome::Handover(
        handover_payload(state, &claim, now).await?,
    ))
}

async fn handover_payload(
    state: &AppState,
    claim: &pairing_repo::PairingClaimRow,
    now: DateTime<Utc>,
) -> Result<Value, PairingErr> {
    let seconds_left = match parse_ts(claim.token_expires_at.as_deref()) {
        Some(exp) => std::cmp::max(0, (exp - now).num_seconds()),
        None => 0,
    };
    let profile_name = match claim.profile_id {
        Some(pid) => repo::find_profile_by_id(&state.settings, pid)
            .await?
            .map(|p| p.name),
        None => None,
    };
    Ok(json!({
        "targetUrl": claim.target_url,
        "token": claim.token,
        "expiresIn": seconds_left,
        "profileId": claim.profile_id,
        "profileName": profile_name,
        "username": claim.username,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn service_claim(
    state: &AppState,
    code: &str,
    user_id: i64,
    username: &str,
    target_url: Option<String>,
    profile_id: Option<i64>,
    device_name: Option<String>,
) -> Result<(), PairingErr> {
    let Some(claim) = pairing_repo::find_by_code(&state.settings, code).await? else {
        return Err(http_err(
            StatusCode::GONE,
            "Pairing code expired. Get a new one on the TV.",
        ));
    };
    let status = claim.status.clone().unwrap_or_default();
    if status == EXPIRED || status == REDEEMED {
        return Err(http_err(
            StatusCode::GONE,
            "Pairing code expired. Get a new one on the TV.",
        ));
    }
    if status != PENDING {
        return Err(http_err(
            StatusCode::CONFLICT,
            "Pairing code was already claimed.",
        ));
    }
    let Some(url) = valid_target_url(target_url.as_deref()) else {
        return Err(http_err(
            StatusCode::BAD_REQUEST,
            "targetUrl must be an http(s) URL.",
        ));
    };
    let profile = match profile_id {
        Some(pid) => repo::find_profile_by_id(&state.settings, pid).await?,
        None => None,
    };
    let Some(profile) = profile else {
        return Err(http_err(StatusCode::BAD_REQUEST, "Unknown profile."));
    };
    if profile.user_id != Some(user_id) {
        return Err(http_err(
            StatusCode::FORBIDDEN,
            "That profile does not belong to your account.",
        ));
    }

    let token = random_token();
    let clean_url = url.trim_end_matches('/').to_string();
    let device = normalize_device_name(device_name);
    let token_expires_at = fmt_ts(Utc::now() + chrono::Duration::seconds(TOKEN_TTL_SECONDS));
    pairing_repo::update_claim_claimed(
        &state.settings,
        claim.id,
        &clean_url,
        profile.id,
        &device,
        &user_id.to_string(),
        username,
        &token,
        &token_expires_at,
    )
    .await?;
    info!(
        "Pairing claimed: code={} by user={} for profile={}",
        code, username, profile.id
    );
    Ok(())
}

async fn service_redeem(
    state: &AppState,
    token: &str,
    ip: &str,
    user_agent: Option<&str>,
) -> Result<Redemption, PairingErr> {
    let Some(claim) = pairing_repo::find_live_token(&state.settings, token).await? else {
        return Err(http_err(
            StatusCode::UNAUTHORIZED,
            "Invalid or expired pairing token.",
        ));
    };
    let now = Utc::now();
    let token_expires_at = parse_ts(claim.token_expires_at.as_deref());
    if token_expires_at.is_none() || token_expires_at.is_some_and(|exp| now > exp) {
        pairing_repo::update_claim_expired_clear_token(&state.settings, claim.id).await?;
        return Err(http_err(
            StatusCode::UNAUTHORIZED,
            "Pairing token expired. Claim the code again.",
        ));
    }

    let session_id = jmedia_core::auth::new_session_id();
    let now_str = now_rfc3339();
    let user_id = claim.user_id.clone().unwrap_or_default();
    let username = claim.username.clone().unwrap_or_default();
    repo::create_session(
        &state.settings,
        &session_id,
        &user_id,
        &username,
        ip,
        user_agent,
        &now_str,
    )
    .await?;
    let ua_log: String = match user_agent {
        Some(ua) if ua.chars().count() > 80 => ua.chars().take(80).collect(),
        Some(ua) => ua.to_string(),
        None => "null".to_string(),
    };
    info!(
        "Created session {} for user {} from IP {} ({})",
        session_id, username, ip, ua_log
    );

    let profile_name = match claim.profile_id {
        Some(pid) => repo::find_profile_by_id(&state.settings, pid)
            .await?
            .map(|p| p.name),
        None => None,
    };
    pairing_repo::update_claim_redeemed_clear_token(&state.settings, claim.id).await?;
    info!(
        "Pairing redeemed: user={} profile={} device={}",
        username,
        claim
            .profile_id
            .map(|p| p.to_string())
            .unwrap_or_else(|| "null".to_string()),
        claim.device_name.as_deref().unwrap_or("null")
    );
    Ok(Redemption {
        session_id,
        username,
        profile_id: claim.profile_id,
        profile_name,
    })
}

// ---------------------------------------------------------------- handlers

/// `POST /api/pairing/start`
pub async fn start(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
) -> Response {
    match service_start(&state, &ip).await {
        Ok(data) => ok(data),
        Err(PairingErr::Http(status, message)) => err(status, message),
        Err(PairingErr::Db(e)) => {
            error!("Pairing start failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Could not start pairing")
        }
    }
}

/// `GET /api/pairing/land/{code}`
pub async fn land(State(state): State<AppState>, Path(code): Path<String>) -> Response {
    match service_land(&state, &code).await {
        Ok(LandOutcome::NotClaimed) => err(StatusCode::NOT_FOUND, "Not claimed yet"),
        Ok(LandOutcome::Expired) => err(StatusCode::GONE, "Pairing code expired"),
        Ok(LandOutcome::Handover(data)) => ok(data),
        Err(PairingErr::Http(status, message)) => err(status, message),
        Err(PairingErr::Db(e)) => {
            error!("Pairing land failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check pairing status",
            )
        }
    }
}

/// `POST /api/pairing/claim` (signed-in phone)
pub async fn claim(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let parsed: Option<Value> = if body.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<Option<Value>>(&body).ok().flatten()
    };
    let Some(obj) = parsed.as_ref().and_then(|v| v.as_object()) else {
        return err(StatusCode::BAD_REQUEST, "code is required");
    };
    let Some(code_value) = obj.get("code").filter(|v| !v.is_null()) else {
        return err(StatusCode::BAD_REQUEST, "code is required");
    };
    let code = normalize_code(&java_string_value(code_value));
    let target_url = obj
        .get("targetUrl")
        .filter(|v| !v.is_null())
        .map(java_string_value);
    let profile_id = match obj.get("profileId").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)) {
            Some(pid) => Some(pid),
            None => {
                error!("Pairing claim failed: profileId is not a number");
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not claim pairing code",
                );
            }
        },
    };
    let device_name = obj
        .get("deviceName")
        .filter(|v| !v.is_null())
        .map(java_string_value);

    match service_claim(
        &state,
        &code,
        ctx.user_id,
        &ctx.username,
        target_url,
        profile_id,
        device_name,
    )
    .await
    {
        Ok(()) => ok(json!({ "message": "TV paired" })),
        Err(PairingErr::Http(status, message)) => err(status, message),
        Err(PairingErr::Db(e)) => {
            error!("Pairing claim failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not claim pairing code",
            )
        }
    }
}

/// `POST /api/pairing/redeem` (TV: single-use token -> session cookie)
pub async fn redeem(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    let parsed: Option<Value> = if body.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<Option<Value>>(&body).ok().flatten()
    };
    let Some(obj) = parsed.as_ref().and_then(|v| v.as_object()) else {
        return err(StatusCode::BAD_REQUEST, "token is required");
    };
    let Some(token_value) = obj.get("token").filter(|v| !v.is_null()) else {
        return err(StatusCode::BAD_REQUEST, "token is required");
    };
    let token = java_string_value(token_value);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());

    match service_redeem(&state, &token, &ip, user_agent).await {
        Ok(redemption) => {
            let payload = json!({
                "message": "Pairing complete",
                "username": redemption.username,
                "profileId": redemption.profile_id,
                "profileName": redemption.profile_name,
            });
            let mut resp = ok(payload);
            let secure = !is_local_network(&state, &ip);
            let cookie = session_set_cookie(&redemption.session_id, secure);
            if let Ok(value) = header::HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, value);
            }
            resp
        }
        Err(PairingErr::Http(status, message)) => err(status, message),
        Err(PairingErr::Db(e)) => {
            error!("Pairing redeem failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not redeem pairing token",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_alphabet_is_six_unambiguous_chars() {
        assert_eq!(CODE_ALPHABET.len(), 31);
        for bad in ['O', '0', 'I', '1', 'L'] {
            assert!(!CODE_ALPHABET.contains(bad));
        }
        for _ in 0..50 {
            let code = random_code();
            assert_eq!(code.len(), CODE_LENGTH);
            assert!(code.chars().all(|c| CODE_ALPHABET.contains(c)));
        }
        assert_eq!(normalize_code("  ab2cde "), "AB2CDE");
    }

    #[test]
    fn tokens_are_43_urlsafe_chars() {
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 43);
        assert_eq!(b.len(), 43);
        assert_ne!(a, b);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn target_url_and_device_name_validation() {
        assert_eq!(
            valid_target_url(Some("http://10.0.0.2:8080/")),
            Some("http://10.0.0.2:8080/")
        );
        assert_eq!(
            valid_target_url(Some("https://tv.example")),
            Some("https://tv.example")
        );
        assert_eq!(valid_target_url(Some("ftp://x")), None);
        assert_eq!(valid_target_url(None), None);
        let long = format!("https://{}", "a".repeat(250));
        assert_eq!(valid_target_url(Some(&long)), None);
        assert_eq!(normalize_device_name(None), "Apple TV");
        assert_eq!(normalize_device_name(Some("x".repeat(65))), "Apple TV");
        assert_eq!(
            normalize_device_name(Some("Living Room TV".into())),
            "Living Room TV"
        );
        assert_eq!(normalize_device_name(Some("x".repeat(64))), "x".repeat(64));
    }

    #[test]
    fn java_string_value_conversion() {
        assert_eq!(java_string_value(&json!("abc")), "abc");
        assert_eq!(java_string_value(&json!(123)), "123");
        assert_eq!(java_string_value(&json!(true)), "true");
    }
}
