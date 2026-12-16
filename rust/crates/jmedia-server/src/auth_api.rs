//! `/api/auth` endpoints — port of `API/Rest/EnhancedAuthAPI.java`.

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_core::api::ApiResponse;
use jmedia_core::auth::{
    hash_password, meets_policy, new_session_id, policy_message, verify_password,
};
use jmedia_core::dto::{ChangePasswordRequest, LoginRequest};
use jmedia_db::{repo, settings_repo};

use crate::AppState;
use crate::http::{err, ok, session_clear_cookie, session_cookie, session_set_cookie};
use crate::middleware::{ClientIp, is_local_network, validate_session};

/// `POST /api/auth/login`
pub async fn login(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    Json(body): Json<LoginRequest>,
) -> Response {
    let (Some(username), Some(password)) = (body.username, body.password) else {
        return err(
            StatusCode::BAD_REQUEST,
            "Username and password are required",
        );
    };

    if state.rate_limiter.is_blocked(&ip, Some(&username)) {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many failed login attempts. Try again later.",
        );
    }

    let user = repo::find_user_by_username(&state.settings, &username)
        .await
        .ok()
        .flatten();

    let mut authenticated = None;
    if let Some(candidate) = user
        && let Some(hash) = candidate.password_hash.clone()
    {
        let pw = password.clone();
        let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &hash))
            .await
            .unwrap_or(false);
        if ok {
            authenticated = Some(candidate);
        }
    }

    let Some(user) = authenticated else {
        state.rate_limiter.record_failed(&ip, &username);
        tracing::warn!(
            "Failed login attempt for user '{}' from IP {} - Invalid credentials",
            username,
            ip
        );
        return err(StatusCode::UNAUTHORIZED, "Invalid username or password");
    };

    state.rate_limiter.record_success(&ip, &username);

    let session_id = new_session_id();
    let now = crate::now_rfc3339();
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());

    if let Err(e) = repo::create_session(
        &state.settings,
        &session_id,
        &user.id.to_string(),
        &user.username,
        &ip,
        user_agent,
        &now,
    )
    .await
    {
        tracing::error!("Failed to create session for '{}': {}", user.username, e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create session",
        );
    }
    let _ = repo::set_last_login(&state.settings, user.id, &now).await;

    tracing::info!(
        "Created session {} for user {} from IP {}",
        session_id,
        user.username,
        ip
    );

    let secure = !is_local_network(&state, &ip);
    let is_admin = user.is_admin();
    let needs_setup = is_admin
        && settings_repo::first_time_setup(&state.settings)
            .await
            .unwrap_or(false);

    let payload = serde_json::json!({
        "message": "Login successful",
        "needsSetup": needs_setup,
        "mustChangePassword": user.password_change_required(),
    });
    let mut resp = ok(payload);
    if let Ok(value) = HeaderValue::from_str(&session_set_cookie(&session_id, secure)) {
        resp.headers_mut().insert(header::SET_COOKIE, value);
    }
    resp
}

/// `POST /api/auth/logout`
pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(session_id) = session_cookie(&headers) {
        let _ = repo::delete_session(&state.settings, &session_id).await;
        tracing::info!("Invalidated session {}", session_id);
    }

    let body = r#"{"data":{"message":"Logout successful"}}"#;
    let mut resp = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response();
    resp.headers_mut().insert(
        "clear-site-data",
        HeaderValue::from_static(r#""cache", "cookies", "storage", "executionContexts""#),
    );
    if let Ok(value) = HeaderValue::from_str(&session_clear_cookie()) {
        resp.headers_mut().insert(header::SET_COOKIE, value);
    }
    resp
}

/// `GET /api/auth/status`
pub async fn status(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    let Some(session_id) = session_cookie(&headers) else {
        return ok(ApiResponse::<()>::error("No active session"));
    };
    match validate_session(&state, &session_id, &ip).await {
        Some((session, _user)) => ok(session),
        None => err(StatusCode::UNAUTHORIZED, "Invalid or expired session"),
    }
}

/// `GET /api/auth/current-user`
pub async fn current_user(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let logged_out = || ok(serde_json::json!({ "loggedIn": false }));
    let Some(session_id) = session_cookie(&headers) else {
        return logged_out();
    };
    let Ok(Some(session)) = repo::find_session(&state.settings, &session_id).await else {
        return logged_out();
    };
    if !session.active {
        return logged_out();
    }
    let Some(username) = session.username else {
        return logged_out();
    };
    let Ok(Some(user)) = repo::find_user_by_username(&state.settings, &username).await else {
        return logged_out();
    };
    let is_admin = user.is_admin();
    ok(serde_json::json!({
        "loggedIn": true,
        "username": user.username,
        "isAdmin": is_admin,
        "groupName": user.group_name.clone().unwrap_or_default(),
    }))
}

/// `GET /api/auth/is-admin`
pub async fn is_admin(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let no = || ok(serde_json::json!({ "isAdmin": false }));
    let Some(session_id) = session_cookie(&headers) else {
        return no();
    };
    let Ok(Some(session)) = repo::find_session(&state.settings, &session_id).await else {
        return no();
    };
    if !session.active {
        return no();
    }
    let Some(username) = session.username else {
        return no();
    };
    let Ok(Some(user)) = repo::find_user_by_username(&state.settings, &username).await else {
        return no();
    };
    ok(serde_json::json!({ "isAdmin": user.is_admin() }))
}

/// `POST /api/auth/change-password`
pub async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ChangePasswordRequest>,
) -> Response {
    let (Some(current_password), Some(new_password)) = (body.current_password, body.new_password)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "Current and new password are required",
        );
    };
    let Some(session_id) = session_cookie(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "Authentication required");
    };
    let Ok(Some(session)) = repo::find_session(&state.settings, &session_id).await else {
        return err(StatusCode::UNAUTHORIZED, "Invalid or expired session");
    };
    if !session.active {
        return err(StatusCode::UNAUTHORIZED, "Invalid or expired session");
    }
    let Some(username) = session.username.clone() else {
        return err(StatusCode::UNAUTHORIZED, "Invalid or expired session");
    };
    let Ok(Some(user)) = repo::find_user_by_username(&state.settings, &username).await else {
        tracing::warn!(
            "Password change requested for missing user '{}' (session {})",
            username,
            session_id
        );
        return err(StatusCode::UNAUTHORIZED, "Invalid or expired session");
    };

    // Verify the current password (bcrypt is blocking CPU work).
    let check_pw = current_password.clone();
    let hash = user.password_hash.clone().unwrap_or_default();
    let matches = tokio::task::spawn_blocking(move || verify_password(&check_pw, &hash))
        .await
        .unwrap_or(false);
    if !matches {
        tracing::warn!(
            "Rejected password change for '{}': current password did not match",
            username
        );
        return err(StatusCode::FORBIDDEN, "Current password is incorrect");
    }

    if !meets_policy(Some(&new_password)) {
        return err(StatusCode::BAD_REQUEST, policy_message());
    }
    if new_password == current_password {
        return err(
            StatusCode::BAD_REQUEST,
            "The new password must be different from the current one",
        );
    }

    let new_hash = match tokio::task::spawn_blocking(move || hash_password(&new_password)).await {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            tracing::error!("Password hashing failed for '{}': {}", username, e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update password",
            );
        }
        Err(e) => {
            tracing::error!("Password hashing task failed for '{}': {}", username, e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update password",
            );
        }
    };

    match repo::change_password(&state.settings, &username, &new_hash).await {
        Ok(true) => {
            tracing::info!(
                "Password changed for user '{}' (bootstrap flag cleared).",
                username
            );
            ok(serde_json::json!({ "message": "Password updated" }))
        }
        Ok(false) => err(
            StatusCode::CONFLICT,
            "The account changed while the request was processed; sign in again",
        ),
        Err(e) => {
            tracing::error!("Password change DB error for '{}': {}", username, e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update password",
            )
        }
    }
}
